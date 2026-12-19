//! 点位表（CSV）解析与"按区域合并读取区间"。
//!
//! ## CSV 列定义（与原版完全一致，GBK 编码）
//!
//! ```csv
//! 名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名
//! 布尔0,bool,0,1,读写,1,布尔表
//! 浮点0,real,2,1,读写,10,
//! ```
//!
//! ## 合并读取区间（对应原版 `max_min_size()`）
//!
//! 同一区域内所有点位覆盖的 `[最小字节, 最大字节+类型长度)` 合成一个块，
//! 每轮采集对该块做**一次（或按 PDU 分片几次）**读取，再在本地按偏移切片解析。
//! 例：DB1 里有点位在 0(byte)、2(real)、6(int) → 块 = DB1 起始 0，长度 8 字节。
//!
//! ## 读取块大小上限（v0.8.9，`读取块大小`）
//!
//! 默认（0 = 不限）仍是"最大减最小"整段合并：稀疏点表比如只在 0 和 1000 各有一个点，
//! 就会一次读 1004 字节——把中间上千个没人要的字节也拉回来。
//!
//! 配成 N 字节后，同一区域内按地址顺序**贪心合并**：一个块的跨度不超过 N，
//! 超了就从下一个点位另起一块。上面那个例子配 `读取块大小 = 50` 就是两块、两条读指令，
//! 而互相挨着（跨度 ≤ 50）的点仍然一次读完。
//!

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tracing::warn;

use crate::address::{parse_address, Address, Area};
use crate::config::read_text;
use crate::dtype::DataType;
use crate::error::{CoreError, Result};
use crate::codec::Value;

/// 点位读写权限
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// 读写
    ReadWrite,
    /// 只读
    ReadOnly,
    /// 只写
    WriteOnly,
}

impl Access {
    /// 解析 CSV「权限」列；无法识别时按"只读"处理并告警（宁可不写，不可误写）
    pub fn parse(raw: &str) -> Self {
        let s = raw.trim();
        let has_read = s.contains('读');
        let has_write = s.contains('写');
        match (has_read, has_write) {
            (true, true) => Access::ReadWrite,
            (true, false) => Access::ReadOnly,
            (false, true) => Access::WriteOnly,
            (false, false) => Access::ReadOnly,
        }
    }

    /// 是否允许上位机读取
    pub fn can_read(&self) -> bool {
        !matches!(self, Access::WriteOnly)
    }

    /// 是否允许上位机写入
    pub fn can_write(&self) -> bool {
        !matches!(self, Access::ReadOnly)
    }

    /// 中文标签
    pub fn label(&self) -> &'static str {
        match self {
            Access::ReadWrite => "读写",
            Access::ReadOnly => "只读",
            Access::WriteOnly => "只写",
        }
    }
}

/// 单个点位定义
#[derive(Debug, Clone)]
pub struct PointDef {
    /// 在点位表中的下标（快照用下标对齐，避免 HashMap 开销）
    pub index: usize,
    /// 点位名称（全局唯一，最终对外标识为 `plc名@点位名`）
    pub name: String,
    /// 数据类型
    pub dtype: DataType,
    /// 物理地址
    pub addr: Address,
    /// 权限
    pub access: Access,
    /// IEC104 信息对象地址（M3 用）
    pub ioa: Option<u32>,
    /// 归档表名（M3 用）
    pub archive_table: Option<String>,
}

impl PointDef {
    /// 对外完整标识 `plc1@布尔0`，与原版 WebAPI/MQTT 的键一致
    pub fn full_name(&self, plc: &str) -> String {
        format!("{plc}@{}", self.name)
    }
}

/// 一个需要周期性读取的字节区间
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    /// 区域
    pub area: Area,
    /// 起始字节
    pub start: u32,
    /// 长度（字节）
    pub len: u32,
}

impl Block {
    /// 结束字节（不含）
    pub fn end(&self) -> u32 {
        self.start + self.len
    }

    /// 覆盖判断
    pub fn covers(&self, addr: &Address, size: u32) -> bool {
        self.area == addr.area && addr.byte >= self.start && addr.byte + size <= self.end()
    }
}

/// 一轮采集拿到的某个块的原始字节
#[derive(Debug, Clone)]
pub struct BlockData {
    /// 区域
    pub area: Area,
    /// 起始字节
    pub start: u32,
    /// 原始数据
    pub bytes: Vec<u8>,
}

impl BlockData {
    /// 构造
    pub fn new(area: Area, start: u32, bytes: Vec<u8>) -> Self {
        Self { area, start, bytes }
    }
}

/// 一台 PLC 的完整点位表
#[derive(Debug, Clone)]
pub struct PointTable {
    /// PLC 名称
    pub plc_name: String,
    /// Modbus 从站 ID
    pub mb_id: u8,
    /// 点位列表（下标即 index）
    pub points: Vec<PointDef>,
    /// 合并后的读取块（按区域有序）
    pub blocks: Vec<Block>,
    /// 单块最大字节数（0 = 不限，保持"最大减最小"整段合并）
    pub block_limit: u32,
    /// 来源文件
    pub source: PathBuf,
}

impl PointTable {
    /// 从 CSV 解析点位表
    ///
    /// 行为与原版 `convert_list()` 一致：数据类型非法的行直接跳过（记 warn），
    /// 不会因为一行写错就整体启动失败。
    pub fn from_csv(plc_name: &str, mb_id: u8, path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(CoreError::io(path, std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "点位表文件不存在",
            )));
        }
        let text = read_text(path)?;

        let mut points: Vec<PointDef> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let file_label = path.display().to_string();

        for (line_no, raw_line) in text.lines().enumerate() {
            let line_no = line_no + 1;
            // 跳过表头（第 1 行）与空行
            if line_no == 1 || raw_line.trim().is_empty() {
                continue;
            }
            let cols: Vec<&str> = raw_line.split(',').map(|c| c.trim()).collect();
            if cols.len() < 4 {
                continue;
            }
            // 数据类型非法 → 跳过（原版同样跳过，用于容忍表尾的说明行）
            let Some(dtype) = DataType::parse(cols[1]) else {
                continue;
            };
            let name = cols[0].to_string();
            if name.is_empty() {
                warn!("[{file_label}:{line_no}] 点位名称为空，已跳过");
                continue;
            }
            let db_col: i32 = match cols[3].parse() {
                Ok(v) => v,
                Err(_) => {
                    warn!("[{file_label}:{line_no}] 「DB块地址」不是整数: {}", cols[3]);
                    continue;
                }
            };
            let area = match Area::from_db_column(db_col) {
                Ok(a) => a,
                Err(e) => {
                    warn!("[{file_label}:{line_no}] {e}");
                    continue;
                }
            };
            let mut addr = match parse_address(area, cols[2]) {
                Ok(a) => a,
                Err(e) => {
                    warn!("[{file_label}:{line_no}] 点位 `{name}` 地址非法: {e}");
                    continue;
                }
            };

            // Bool 必须有位号；其它类型出现位号视为地址错误（避免把 2.3 当成字节 2.3）
            if dtype == DataType::Bool && addr.bit.is_none() {
                // 现场点表里 `布尔0,0` 这种写法很常见（取整字节的第 0 位），
                // 这里直接把位号补成 0：/points、点表导出、日志里都显示成 0.0，
                // 行为确定，不再每次提醒——只在真出错时才打扰人。
                addr.bit = Some(0);
            }
            if dtype != DataType::Bool && addr.bit.is_some() {
                warn!(
                    "[{file_label}:{line_no}] 点位 `{name}` 是 {} 类型，地址中的位号被忽略",
                    dtype.as_str()
                );
            }

            if !seen.insert(name.clone()) {
                warn!("[{file_label}:{line_no}] 点位名称 `{name}` 重复，保留首条定义");
                continue;
            }

            let access = Access::parse(cols.get(4).copied().unwrap_or("读写"));
            let ioa = cols.get(5).and_then(|v| if v.is_empty() { None } else { v.parse().ok() });
            let archive_table = cols
                .get(6)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());

            let index = points.len();
            points.push(PointDef {
                index,
                name,
                dtype,
                addr,
                access,
                ioa,
                archive_table,
            });
        }

        if points.is_empty() {
            return Err(CoreError::Csv {
                file: file_label,
                line: 0,
                msg: "没有任何有效点位（检查数据类型列是否为 real/int/word/dint/dword/byte/bool）"
                    .to_string(),
            });
        }

        let blocks = build_blocks(&points, 0);
        Ok(Self {
            plc_name: plc_name.to_string(),
            mb_id,
            points,
            blocks,
            block_limit: 0,
            source: path.to_path_buf(),
        })
    }

    /// 设置单块最大字节数并立刻重建读取块（v0.8.9）
    ///
    /// `limit = 0` 表示不限（老行为）。这里只重算 `blocks`，点位表与其它字段不动，
    /// 所以装载完点表再按 config.ini 调一次就行。
    pub fn set_block_limit(&mut self, limit: u32) {
        self.block_limit = limit;
        self.blocks = build_blocks(&self.points, limit);
    }

    /// 按名称查点位
    pub fn point(&self, name: &str) -> Option<&PointDef> {
        self.points.iter().find(|p| p.name == name)
    }

    /// 点位数量
    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// 是否无点位
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// 找到覆盖某地址的块
    pub fn block_for(&self, addr: &Address, size: u32) -> Option<&Block> {
        self.blocks.iter().find(|b| b.covers(addr, size))
    }

    /// 本轮采集字节总量（等于各块长度之和，用于日志/性能观察）
    pub fn total_bytes(&self) -> u32 {
        self.blocks.iter().map(|b| b.len).sum()
    }

    /// Modbus 保持寄存器总数（M2 的 mbtcp 服务端点表长度）
    pub fn mb_reg_count(&self) -> u32 {
        self.points.iter().map(|p| p.dtype.mb_regs() as u32).sum()
    }

    /// 把各块原始字节解析为点位值
    ///
    /// 返回与 `points` 等长的结果数组：单点失败不影响其它点位，
    /// 这是原版"读失败就整轮放弃"的一个改进（现场更容易定位到具体点位）。
    pub fn decode_all(&self, data: &[BlockData]) -> Vec<Result<Value>> {
        self.points
            .iter()
            .map(|p| {
                let size = p.dtype.size();
                let Some(block) = data
                    .iter()
                    .find(|b| b.area == p.addr.area && p.addr.byte >= b.start && p.addr.byte + size <= b.start + b.bytes.len() as u32)
                else {
                    return Err(CoreError::codec(
                        p.name.clone(),
                        format!("地址 {} 不在本轮读取区间内", p.addr),
                    ));
                };
                let off = (p.addr.byte - block.start) as usize;
                let end = off + size as usize;
                crate::codec::decode(p.dtype, &block.bytes[off..end], p.addr.bit)
                    .map_err(|e| CoreError::codec(p.name.clone(), e.to_string()))
            })
            .collect()
    }
}

/// 按区域合并点位，生成读取块集合
///
/// `limit = 0`：每个区域合成**一整块**（原版"最大减最小"行为，兼容老配置）；
/// `limit = N`：按地址顺序贪心合并，一块跨度不超过 N 字节，超了另起一块（v0.8.9）。
///
/// 为什么要有上限：稀疏点表里"只读 0 和 1000 两个点"会被整段合并成 1004 字节，
/// 中间全是没人要的地址；限块之后同样的表只读两小段，PLC 侧扫描量和网络字节都降下来。
/// 单个点位本身比 N 大时（极限情况，例如 N=1 而点位是 4 字节 real），该点独占一块——
/// 点位是不可分割的最小单位，这里不再硬切。
fn build_blocks(points: &[PointDef], limit: u32) -> Vec<Block> {
    // 按区域收集 [起始, 结束) 区间，区域内按起始地址排序后再合并
    let mut by_area: BTreeMap<Area, Vec<(u32, u32)>> = BTreeMap::new();
    for p in points {
        by_area
            .entry(p.addr.area)
            .or_default()
            .push((p.addr.byte, p.addr.byte + p.dtype.size()));
    }

    let mut out = Vec::new();
    for (area, mut spans) in by_area {
        spans.sort_unstable();
        // 当前正在累积的块：(起始, 结束)
        let mut cur: Option<(u32, u32)> = None;
        for (start, end) in spans {
            match cur {
                None => cur = Some((start, end)),
                Some((cs, ce)) => {
                    let merged_end = ce.max(end);
                    // limit == 0 表示不限：整段合并，保持老行为
                    if limit == 0 || merged_end - cs <= limit {
                        cur = Some((cs, merged_end));
                    } else {
                        out.push(Block {
                            area,
                            start: cs,
                            len: (ce - cs).max(1),
                        });
                        cur = Some((start, end));
                    }
                }
            }
        }
        if let Some((cs, ce)) = cur {
            out.push(Block {
                area,
                start: cs,
                len: (ce - cs).max(1),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtype::DataType;

    /// 造一个只关心"地址 + 大小"的点位
    fn pt(byte: u32, dtype: DataType) -> PointDef {
        PointDef {
            index: 0,
            name: format!("p{byte}"),
            dtype,
            addr: Address::byte(Area::Db(1), byte),
            access: Access::ReadOnly,
            ioa: None,
            archive_table: None,
        }
    }

    #[test]
    fn block_limit_zero_keeps_single_span() {
        // 不限块大小：0 与 1000 两点仍合成一整块（旧行为，不能把老配置搞坏）
        let pts = vec![pt(0, DataType::Int), pt(1000, DataType::Int)];
        let b = build_blocks(&pts, 0);
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].start, b[0].len), (0, 1002));  // Int = 2 字节
    }

    #[test]
    fn block_limit_splits_sparse_points() {
        // 配 50 字节：0 和 1000 相距太远 → 两块、两条读指令，各只读该点自身 2 字节
        let pts = vec![pt(0, DataType::Int), pt(1000, DataType::Int)];
        let b = build_blocks(&pts, 50);
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].start, b[0].len), (0, 2));
        assert_eq!((b[1].start, b[1].len), (1000, 2));
    }

    #[test]
    fn block_limit_merges_nearby_points() {
        // 跨度在 50 以内的点仍合并成一块
        let pts = vec![pt(0, DataType::Int), pt(10, DataType::Real), pt(40, DataType::Byte)];
        let b = build_blocks(&pts, 50);
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].start, b[0].len), (0, 41));  // 0..41：Int(0..2)+Real(10..14)+Byte(40..41)
    }

    #[test]
    fn block_limit_is_span_not_gap() {
        // 判定依据是"整块跨度"，不是"相邻点的间隙"：
        // 0、30、60 三点配 50 → 0~34 一块，60 另起一块
        let pts = vec![pt(0, DataType::Int), pt(30, DataType::Int), pt(60, DataType::Int)];
        let b = build_blocks(&pts, 50);
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].start, b[0].len), (0, 32));
        assert_eq!((b[1].start, b[1].len), (60, 2));
    }

    #[test]
    fn block_limit_smaller_than_point_keeps_point_whole() {
        // 上限比单个点位还小：点位不可切，独占一块
        let pts = vec![pt(0, DataType::Real)];
        let b = build_blocks(&pts, 2);
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].start, b[0].len), (0, 4));
    }

    #[test]
    fn block_limit_keeps_areas_apart() {
        // 不同区域永远不合并（DB1 与 M 区是两条地址空间）
        let mut a = pt(0, DataType::Int);
        let mut b0 = pt(0, DataType::Int);
        b0.addr = Address::byte(Area::Merker, 0);
        a.index = 0;
        let b = build_blocks(&[a, b0], 50);
        assert_eq!(b.len(), 2);
    }
}
