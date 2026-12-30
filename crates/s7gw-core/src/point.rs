//! 点位表（CSV）解析与"按区域合并读取区间"。
//!
//! ## CSV 列定义（与原版完全一致，GBK 编码）
//!
//! ```csv
//! 名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址,BACnet实例
//! 布尔0,bool,0,1,读写,1,布尔表,,,101
//! 浮点0,real,2,1,读写,10,,,,1
//! ```
//!
//! 第 10 列「BACnet实例」= BACnet 对象实例号（v0.12.4）；留空时沿用第 6 列 IEC104 地址，
//! 第 6、10 列都空则该点不上 BACnet。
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

/// CIP（EtherNet/IP）点位目标（v0.10.0）
///
/// 一个 CIP 点位要么是**标签**（PLC 设备），要么是**对象属性**（非 PLC 设备）。
/// 两者互斥，`object` 有值就按对象寻址走 Get/Set Attribute Single。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CipTarget {
    /// 标签名（对象寻址时为空串）
    ///
    /// 支持 Logix 的层级写法：`Program:Main.Speed`、`Motor1.Cmd.Start`。
    pub tag: String,
    /// 数组元素下标（0 = 标量或首元素）
    pub index: u32,
    /// 对象寻址 `(类, 实例, 属性)`（非 PLC 设备）
    pub object: Option<(u32, u32, u32)>,
}

impl CipTarget {
    /// 标签点位
    pub fn tag(name: impl Into<String>, index: u32) -> Self {
        Self {
            tag: name.into(),
            index,
            object: None,
        }
    }

    /// 对象属性点位
    pub fn object(class: u32, instance: u32, attribute: u32) -> Self {
        Self {
            tag: String::new(),
            index: 0,
            object: Some((class, instance, attribute)),
        }
    }

    /// 日志/导出用的地址文本
    pub fn label(&self) -> String {
        match self.object {
            Some((c, i, a)) => format!("0x{c:02X}/0x{i:02X}/0x{a:02X}"),
            None if self.index > 0 => format!("{}[{}]", self.tag, self.index),
            None => self.tag.clone(),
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
    /// BACnet 对象实例号（v0.12.4，点表第 10 列）
    ///
    /// 留空时表示"沿用第 6 列 IEC104 地址"（老点表零改动）；第 10 列和第 6 列都空则不上 BACnet。
    pub bacnet: Option<u32>,
    /// 归档表名（M3 用）
    pub archive_table: Option<String>,
    /// CIP 目标（v0.10.0）；S7 点位为 `None`
    pub cip: Option<CipTarget>,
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
            // 数据类型非法 → 跳过。表尾的说明行 / # 注释行不算错，保持安静；
            // 但**看着像点位**（有名称、不是注释）却类型不认识时必须留一行日志，
            // 否则现场只看到"少了个点"，不知道该改哪里（v0.12.7）
            let Some(dtype) = DataType::parse(cols[1]) else {
                if !cols[0].trim().is_empty() && !raw_line.trim_start().starts_with('#') {
                    warn!(
                        "{}",
                        type_unknown_hint(&file_label, line_no, cols[0].trim(), cols[1].trim())
                    );
                }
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
            // 第 10 列：BACnet 对象实例号（留空则沿用第 6 列，兼容老点表）
            let bacnet = cols.get(9).copied().and_then(parse_bacnet_col);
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

                bacnet,
                archive_table,
                // S7 点位不带 CIP 目标
                cip: None,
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

    /// 从 CSV 解析 **CIP** 点位表（v0.10.0）
    ///
    /// 列定义沿用 S7 点表，只是含义变了两列（其余完全一致，一张表两种协议不再有两套模板）：
    ///
    /// ```csv
    /// 名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址
    /// 主轴转速,real,0,0,读写,10,,Program:Main.SpindleSpeed,
    /// 料仓料位[3],int,3,0,读写,11,,Level,          # 第 8 列标签名 + 第 3 列下标=数组元素
    /// 变频器频率,real,0,0,读写,12,,,0x04/0x64/0x03 # 第 9 列 = 对象寻址（非 PLC 设备）
    /// ```
    ///
    /// - 「起始位置」= **数组元素下标**（CIP 没有字节偏移），可空；
    /// - 「DB块地址」= **忽略**（留 0 或空都行，CIP 没这个概念）；
    /// - 第 8 列「标签名」= 可选，为空就用「名称」本身当标签名（大多数现场这样最省事）；
    /// - 第 9 列「对象寻址」= 可选，`类/实例/属性`（支持 `0x04` 十六进制写法）。
    ///
    /// 为什么不让「起始位置」当字节偏移：CIP 读的是"标签 + 元素下标"，没有连续字节空间，
    /// 强行映射成字节偏移会让点表看起来像 S7 而行为完全不同，反而更容易配错。
    pub fn from_csv_cip(plc_name: &str, mb_id: u8, path: impl AsRef<Path>) -> Result<Self> {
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
        // v0.10.1：记录前几条"被跳过"的原因，全部跳过时拼进错误信息，
        // 否则现场只看到"没有任何有效 CIP 点位"，完全不知道该改哪一行
        let mut skips: Vec<String> = Vec::new();

        for (line_no, raw_line) in text.lines().enumerate() {
            let line_no = line_no + 1;
            if line_no == 1 || raw_line.trim().is_empty() {
                continue;
            }
            let cols: Vec<&str> = raw_line.split(',').map(|c| c.trim()).collect();
            if cols.len() < 4 {
                continue;
            }
            let Some(dtype) = DataType::parse(cols[1]) else {
                // 第 2 列不是合法类型：说明行、注释行都走这里，不算错；
                // 有名称又不是注释行的，要在日志里点名（v0.12.7）
                if !cols[0].trim().is_empty() && !raw_line.trim_start().starts_with('#') {
                    let hint = type_unknown_hint(&file_label, line_no, cols[0].trim(), cols[1].trim());
                    warn!("{hint}");
                    skips.push(hint);
                }
                continue;
            };
            let name = cols[0].to_string();
            if name.is_empty() {
                warn!("[{file_label}:{line_no}] 点位名称为空，已跳过");
                skips.push(format!("第 {line_no} 行：点位名称为空"));
                continue;
            }
            if !seen.insert(name.clone()) {
                warn!("[{file_label}:{line_no}] 点位名称 `{name}` 重复，保留首条定义");
                continue;
            }

            // 「起始位置」= 数组下标（空 → 0）；写成 `3.1` 这种带位号的形式只取整数部分并提示
            let idx_text = cols[2].trim();
            let index = if idx_text.is_empty() {
                0
            } else {
                let head = idx_text.split('.').next().unwrap_or("").trim();
                match head.parse::<u32>() {
                    Ok(v) => {
                        if idx_text.contains('.') {
                            warn!(
                                "[{file_label}:{line_no}] CIP 点位 `{name}` 的「起始位置」按数组下标处理，位号部分被忽略"
                            );
                        }
                        v
                    }
                    Err(_) => {
                        warn!(
                            "[{file_label}:{line_no}] CIP 点位 `{name}` 的「起始位置」`{idx_text}` 不是数组下标，按 0 处理"
                        );
                        0
                    }
                }
            };

            // 第 9 列：对象寻址（非 PLC 设备）
            //
            // v0.10.1 容错：现场大量点表是从 S7 点表改过来的，最后一列常常是行内说明文字，
            // 甚至标签名被写到了这一列。所以这里只认"形状像对象寻址"的内容（3 段数字），
            // 其余一律当说明文字丢掉，绝不因此把整条点位跳过。
            let mut object: Option<(u32, u32, u32)> = None;
            for (ci, label) in [(8usize, "第 9 列"), (9usize, "第 10 列")] {
                let Some(raw) = cols.get(ci).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if !looks_like_object(raw) {
                    continue;
                }
                match parse_object_path(raw) {
                    Ok(t) => {
                        object = Some(t);
                        break;
                    }
                    Err(e) => {
                        // 形状像但解析不了（例如 `0xZZ/1/2`）：提示后忽略这一列，点位继续按标签名处理
                        warn!("[{file_label}:{line_no}] {label} 点位 `{name}` {e}，已忽略该列");
                        skips.push(format!("第 {line_no} 行：{label} {e}"));
                    }
                }
            }

            // 第 8 列：标签名（空则用点位名称）
            //
            // v0.10.1 容错：① 去掉 Excel/复制粘贴带进来的引号与制表符；
            // ② 第 8 列为空时，看第 9 列是不是"被错放过来的标签名"（不是对象寻址就认它）。
            let tag7 = cols.get(7).map(|s| clean_tag(s)).unwrap_or_default();
            let tag = if !tag7.is_empty() {
                tag7
            } else if object.is_none() {
                let tag8 = cols.get(8).map(|s| clean_tag(s)).unwrap_or_default();
                if !tag8.is_empty() {
                    // 说明文字通常很长且含标点，这里只做长度兜底：超过 64 个字符当成说明
                    if tag8.chars().count() <= 64 {
                        tag8
                    } else {
                        name.clone()
                    }
                } else {
                    name.clone()
                }
            } else {
                name.clone()
            };
            if object.is_none() && tag.is_empty() {
                warn!("[{file_label}:{line_no}] 点位 `{name}` 没有标签名，已跳过");
                continue;
            }

            let access = Access::parse(cols.get(4).copied().unwrap_or("读写"));
            // 第 10 列：BACnet 对象实例号（留空则沿用第 6 列，兼容老点表）
            let bacnet = cols.get(9).copied().and_then(parse_bacnet_col);
            let ioa = cols.get(5).and_then(|v| if v.is_empty() { None } else { v.parse().ok() });
            let archive_table = cols
                .get(6)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());

            let cip = match object {
                Some((c, i, a)) => CipTarget::object(c, i, a),
                None => CipTarget::tag(tag, index),
            };
            let index = points.len();
            points.push(PointDef {
                index,
                name,
                dtype,
                // CIP 点位的 `addr` 只用于"地址列显示"和通用校验：区域 CIP、byte=元素下标
                addr: Address {
                    area: Area::Cip,
                    byte: cip.index,
                    bit: None,
                },
                access,
                ioa,

                bacnet,
                archive_table,
                cip: Some(cip),
            });
        }

        if points.is_empty() {
            // 把跳过原因带出去：现场面对"0 个点位"时最想知道的是"哪一列写错了"
            let hint = if skips.is_empty() {
                "没有任何有效 CIP 点位（检查第 1 行表头是否为 `名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址`，以及数据类型是否在支持范围内）".to_string()
            } else {
                format!(
                    "没有任何有效 CIP 点位。跳过原因：{}",
                    skips.iter().take(3).cloned().collect::<Vec<_>>().join("；")
                )
            };
            return Err(CoreError::Csv {
                file: file_label,
                line: 0,
                msg: hint,
            });
        }

        Ok(Self {
            plc_name: plc_name.to_string(),
            mb_id,
            points,
            // CIP 不用"字节块"，读取计划由 s7gw-cip 按标签合并；这里保持空
            blocks: Vec::new(),
            block_limit: 0,
            source: path.to_path_buf(),
        })
    }

    /// 从 CSV 解析 **三菱 MC** 点位表（v0.11.0）
    ///
    /// 列定义继续沿用同一张 9 列表，只是"地址"两列换了含义：
    ///
    /// ```csv
    /// 名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址
    /// 回风温度,real,100,D,读写,10,,,
    /// 风机运行,bool,20,M,读写,11,,,
    /// 急停输入,bool,1F,X,只读,12,,,
    /// 压缩机使能,bool,100.3,D,读写,13,,,# D100 的第 3 位
    /// ```
    ///
    /// | 列 | MC 下的含义 |
    /// |----|-------------|
    /// | 第 3 列「起始位置」 | **软元件编号**；X/Y/B/W 按十六进制解析；可写 `编号.位`（字软元件取位，位号 0~15） |
    /// | 第 4 列「DB块地址」 | **软元件代号**：`D`/`W`/`R`/`Z`/`TN`/`CN`/`SD`/`M`/`X`/`Y`/`B`/`L`/`S`/`SM` |
    /// | 第 8/9 列 | 忽略（当备注） |
    ///
    /// 两条硬约束（现场配错最容易踩）：
    /// 1. **非 bool 点位不能配位软元件**（M/X/Y/B/L/S/SM）——位软元件按 16 点/字打包，
    ///    一个 int 没有对应语义。要读字就用 D/W/R。
    /// 2. **bool 点位配字软元件时必须指定位号**（`100.3`），否则按位 0 处理并在启动时提示
    ///    ——和 S7 的 `0.1` 写法保持一致，现场不用记两套规则。
    pub fn from_csv_mc(plc_name: &str, mb_id: u8, path: impl AsRef<Path>) -> Result<Self> {
        use crate::address::{parse_address_mc, McKind};

        let path = path.as_ref();
        if !path.exists() {
            return Err(CoreError::io(
                path,
                std::io::Error::new(std::io::ErrorKind::NotFound, "点位表文件不存在"),
            ));
        }
        let text = read_text(path)?;
        let mut points: Vec<PointDef> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let file_label = path.display().to_string();
        let mut skips: Vec<String> = Vec::new();

        for (line_no, raw_line) in text.lines().enumerate() {
            let line_no = line_no + 1;
            if line_no == 1 || raw_line.trim().is_empty() {
                continue;
            }
            let cols: Vec<&str> = raw_line.split(',').map(|c| c.trim()).collect();
            if cols.len() < 4 {
                continue;
            }
            let Some(dtype) = DataType::parse(cols[1]) else {
                // 第 2 列不是合法类型：说明行/注释行都走这里，不算错；
                // 有名称又不是注释行的，要在日志里点名（v0.12.7）
                if !cols[0].trim().is_empty() && !raw_line.trim_start().starts_with('#') {
                    let hint = type_unknown_hint(&file_label, line_no, cols[0].trim(), cols[1].trim());
                    warn!("{hint}");
                    skips.push(hint);
                }
                continue;
            };
            let name = cols[0].to_string();
            if name.is_empty() {
                warn!("[{file_label}:{line_no}] 点位名称为空，已跳过");
                skips.push(format!("第 {line_no} 行：点位名称为空"));
                continue;
            }
            if !seen.insert(name.clone()) {
                warn!("[{file_label}:{line_no}] 点位名称 `{name}` 重复，保留首条定义");
                continue;
            }

            // 第 4 列 = 软元件代号
            let kind_text = cols[3].trim();
            let Some(kind) = McKind::parse(kind_text) else {
                let msg = format!(
                    "「DB块地址」列应为 MC 软元件代号（如 D/M/X/Y），实际是 `{kind_text}`"
                );
                warn!("[{file_label}:{line_no}] 点位 `{name}` {msg}，已跳过");
                skips.push(format!("第 {line_no} 行：{msg}"));
                continue;
            };

            // 第 3 列 = 软元件编号（可带 .位）
            let addr = match parse_address_mc(kind, cols[2]) {
                Ok(a) => a,
                Err(e) => {
                    warn!("[{file_label}:{line_no}] 点位 `{name}` {e}，已跳过");
                    skips.push(format!("第 {line_no} 行：{e}"));
                    continue;
                }
            };

            // 非 bool 配位软元件：直接拒绝并说清怎么改
            if dtype != DataType::Bool && kind.is_bit() {
                let msg = format!(
                    "点位 `{name}` 是 {} 类型却配了位软元件 `{}`（位软元件只能配 bool；要读字请改用 D/W/R）",
                    dtype.as_str(),
                    kind.label()
                );
                warn!("[{file_label}:{line_no}] {msg}，已跳过");
                skips.push(format!("第 {line_no} 行：{msg}"));
                continue;
            }
            // bool 配位软元件却又写了 `.位`：位软元件本身就是"点"，没有字内位
            if dtype == DataType::Bool && kind.is_bit() && addr.bit.is_some() {
                let msg = format!(
                    "点位 `{name}` 是位软元件 `{}`，不能再带位号（写成 `{}{}` 即可）",
                    kind.label(),
                    kind.label(),
                    addr.byte
                );
                warn!("[{file_label}:{line_no}] {msg}，已跳过");
                skips.push(format!("第 {line_no} 行：{msg}"));
                continue;
            }

            let access = Access::parse(cols.get(4).copied().unwrap_or("读写"));
            // 第 10 列：BACnet 对象实例号（留空则沿用第 6 列，兼容老点表）
            let bacnet = cols.get(9).copied().and_then(parse_bacnet_col);
            let ioa = cols
                .get(5)
                .and_then(|v| if v.is_empty() { None } else { v.parse().ok() });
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

                bacnet,
                archive_table,
                // CIP 专用字段，MC 点位留空
                cip: None,
            });
        }

        if points.is_empty() {
            let hint = if skips.is_empty() {
                "没有任何有效 MC 点位（检查第 1 行表头是否为 `名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址`；第 4 列写软元件代号 D/M/X/Y…；数据类型是否在支持范围内）".to_string()
            } else {
                format!(
                    "没有任何有效 MC 点位。跳过原因：{}",
                    skips.iter().take(3).cloned().collect::<Vec<_>>().join("；")
                )
            };
            return Err(CoreError::Csv {
                file: file_label,
                line: 0,
                msg: hint,
            });
        }

        Ok(Self {
            plc_name: plc_name.to_string(),
            mb_id,
            points,
            // MC 的读取计划由 s7gw-mc 按"软元件 + 连续编号"合并，这里同样保持空
            blocks: Vec::new(),
            block_limit: 0,
            source: path.to_path_buf(),
        })
    }

    /// 按名称查点位
    pub fn point(&self, name: &str) -> Option<&PointDef> {
        self.points.iter().find(|p| p.name == name)
    }    /// 点位数量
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

/// 点表第 2 列类型不认识时的统一提示（v0.12.7）
///
/// 原来这种情况是静默 `continue`，现场只看到"点少了"，没有任何线索。
/// 现在保留安静跳过（表尾说明行不能被刷屏），但把具体行号、点位名、写错的值
/// 和支持的类型清单一次性说清楚。
fn type_unknown_hint(file: &str, line_no: usize, name: &str, raw: &str) -> String {
    format!(
        "[{file}:{line_no}] 点位 `{name}` 的类型 `{raw}` 不认识，已跳过（支持 bool/byte/int/word/uint/dint/dword/udint/real，大小写与全角不敏感）"
    )
}

/// 清洗 CSV 单元格里的标签名
///
/// 现场点表多数是 Excel 编辑后另存为 CSV 的，从 S7 点表复制粘贴时常带上：
/// 前导制表符、成对的英文/中文引号、不间断空格（U+00A0）。这些都留着会让 CIP
/// 按"精确符号名"匹配时全部读不到，报的还是设备侧 0x2107（符号不存在）——
/// 排查方向会被彻底带偏，所以在这里一次性洗干净。
/// 解析点表第 10 列「BACnet实例」：Excel 另存 CSV 时可能给单元格加英文/中文引号、
/// 带全角空格，这些都先洗掉再按十进制解析；空串 / 洗不出来 → None（走回退逻辑）
fn parse_bacnet_col(raw: &str) -> Option<u32> {
    let t = raw.trim().trim_matches(|c| {
        matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’' | '\u{3000}')
    });
    if t.is_empty() {
        None
    } else {
        t.parse::<u32>().ok()
    }
}

fn clean_tag(raw: &str) -> String {
    // 两端所有引号类字符（含中文引号）一起去掉，避免按字节切片踩到 UTF-8 边界
    let s = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’'));
    s.chars()
        .filter(|c| !matches!(c, '\t' | '\u{00A0}' | '\u{FEFF}'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// 是否"形状像"对象寻址（`类/实例/属性`，3 段且每段是十进制或 0x 十六进制）
///
/// 只做形状判断，不做取值校验：形状对了才调用 `parse_object_path` 去解析，
/// 形状不对的一律当行内说明文字忽略（S7 点表沿用的习惯）。
fn looks_like_object(raw: &str) -> bool {
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.len() != 3 {
        return false;
    }
    parts.iter().all(|p| {
        let t = p.trim().replace('_', "");
        if t.is_empty() {
            return false;
        }
        match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            Some(hex) => u32::from_str_radix(hex, 16).is_ok(),
            None => t.parse::<u32>().is_ok(),
        }
    })
}

/// 解析 CIP 对象寻址文本：`类/实例/属性`，每段支持十进制或 `0x` 十六进制
fn parse_object_path(raw: &str) -> std::result::Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = raw.split('/').map(|s| s.trim()).collect();
    if parts.len() != 3 {
        return Err(format!("对象寻址应为 `类/实例/属性`，实际 `{raw}`"));
    }
    let mut v = [0u32; 3];
    for (i, p) in parts.iter().enumerate() {
        let t = p.replace('_', "");
        let parsed = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16)
        } else {
            t.parse::<u32>()
        };
        v[i] = parsed.map_err(|_| format!("对象寻址第 {} 段不是整数: `{p}`", i + 1))?;
    }
    Ok((v[0], v[1], v[2]))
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
            bacnet: None,
            archive_table: None,
            cip: None,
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

    /// 写一个临时点表文件（testing 用）
    fn write_csv(name: &str, text: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(name);
        std::fs::write(&p, text.as_bytes()).unwrap();
        p
    }

    #[test]
    fn cip_csv_tolerates_tag_in_ninth_column_and_inline_notes() {
        // v0.10.1 现场真实文件形态：从 S7 点表改过来，
        // 表头多一个尾逗号、标签名错位到第 9 列（带引号和制表符）、第 10 列是行内说明
        let text = concat!(
            "名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址,\n",
            "布尔0,bool,0,1,读写,4000,表A,,Program:Main.Run,\n",
            "浮点0,real,0.1,1,读写,4001,表A,,\"\tProgram:Main.Temp\",类型：bool、byte、int\n",
            "浮点2,real,6,1,读写,4002,表A,,Program:Main.ValvePos,起始位置：数组下标\n",
            "整数0,int,0,-1,读写,4003,表A,,\"\tpoint_6\",DB块地址：CIP 忽略\n",
        );
        let p = write_csv("s7gw_cip_misaligned.csv", text);
        let t = PointTable::from_csv_cip("L36ERM", 21, &p).expect("应能解析");
        assert_eq!(t.len(), 4);
        // 标签名取自第 9 列，且引号/制表符被清掉
        assert_eq!(t.points[0].cip.as_ref().unwrap().tag, "Program:Main.Run");
        assert_eq!(t.points[1].cip.as_ref().unwrap().tag, "Program:Main.Temp");
        assert_eq!(t.points[2].cip.as_ref().unwrap().tag, "Program:Main.ValvePos");
        assert_eq!(t.points[3].cip.as_ref().unwrap().tag, "point_6");
        // 说明文字不能被当成对象寻址
        assert!(t.points[3].cip.as_ref().unwrap().object.is_none());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn cip_csv_reads_tag_and_object_columns() {
        // 标准 9 列：第 8 列标签名、第 9 列对象寻址，两者都认出
        let text = concat!(
            "名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址\n",
            "温度,real,3,0,读写,10,表B,Program:Main.温度,\n",
            "版本,word,0,0,只读,0,,,0x04/0x64/0x03\n",
            "温度2,int,0,0,读写,11,表B,,\n",
        );
        let p = write_csv("s7gw_cip_standard.csv", text);
        let t = PointTable::from_csv_cip("L36ERM", 21, &p).expect("应能解析");
        assert_eq!(t.len(), 3);
        // 下标 3 → addr.byte = 3
        assert_eq!(t.points[0].addr.byte, 3);
        assert_eq!(t.points[0].cip.as_ref().unwrap().tag, "Program:Main.温度");
        assert_eq!(
            t.points[1].cip.as_ref().unwrap().object,
            Some((0x04, 0x64, 0x03))
        );
        // 标签名留空 → 回退点名称
        assert_eq!(t.points[2].cip.as_ref().unwrap().tag, "温度2");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn cip_csv_all_invalid_reports_reason() {
        // 全是非法行时，错误信息要带"为什么"，不能只说 0 个点位
        let text = "名称,数据类型,起始位置\n,,\n,,,\n";
        let p = write_csv("s7gw_cip_invalid.csv", text);
        let e = PointTable::from_csv_cip("L36ERM", 21, &p).unwrap_err().to_string();
        assert!(e.contains("没有任何有效 CIP 点位"), "实际: {e}");
        let _ = std::fs::remove_file(&p);
    }

    /// v0.12.4：第 10 列「BACnet实例」独立于第 6 列 IEC104 地址
    #[test]
    fn tenth_column_bacnet_instance_is_independent() {
        let text = concat!(
            "名称,数据类型,起始位置,块地址,权限,IEC104地址,数据库表名,标签名,对象寻址,BACnet实例\n",
            "供水温度,real,100,1,只读,1,,,,\"7\"\n",
            "回水温度,real,102,1,只读,2,,,,\n",
            "总电耗,real,130,1,只读,,,,,,\n",
            "不上BACnet,real,132,1,只读,9,,,,0\n",
        );
        let p = write_csv("s7gw_bacnet_col.csv", text);
        let t = PointTable::from_csv("PLC1", 1, &p)
            .unwrap_or_else(|e| panic!("应能解析，实际报错: {e}"));
        assert_eq!(t.len(), 4);
        // 填了第 10 列（带 Excel 引号也要认）
        assert_eq!(t.points[0].bacnet, Some(7));
        assert_eq!(t.points[0].ioa, Some(1));
        // 第 10 列留空 → None（BACnet 侧回退用 ioa）
        assert_eq!(t.points[1].bacnet, None);
        assert_eq!(t.points[1].ioa, Some(2));
        // 两列都空 → 两个协议都不上
        assert_eq!((t.points[2].bacnet, t.points[2].ioa), (None, None));
        // 第 10 列写 0 → 明确不上，但 ioa 仍有效
        assert_eq!(t.points[3].bacnet, Some(0));
        assert_eq!(t.points[3].ioa, Some(9));
        let _ = std::fs::remove_file(&p);
    }
}
