//! 读取计划与解码。
//!
//! ## 为什么要"合并块"
//!
//! 点表是一行一行写的，PLC 的软元件是连续的。如果 20 个 D 寄存器点位分散在 D100~D120，
//! 逐点读要发 20 条请求；合并成一块只发 1 条。这和 S7 侧 `build_blocks()` 是同一个思路，
//! 区别只在单位：S7 是**字节**，MC 是**字**（1 字 = 2 字节，位软元件 1 字 = 16 点）。
//!
//! ## 合并规则
//!
//! 1. 按软元件类型分组（D 与 M 永远不在同一块里——3E 帧一条请求只能访问一种软元件）；
//! 2. 组内按起始编号排序，区间相接或空隙不超过 [`GAP_MERGE_WORDS`] 字就并成一块；
//! 3. 单块不超过 `max_words`（现场配的「读取块大小」，0 或 >960 都按 960 上限处理）。
//!
//! 空隙容忍是为了省请求数：两个点位之间只空 3 个字，多读 6 字节远比多发一条请求划算。

use s7gw_core::{DataType, McKind, PointDef, Value};

use crate::frame::MAX_WORDS_PER_REQ;

/// 两块之间允许的空隙（字）。超过这个值就分成两条请求
pub const GAP_MERGE_WORDS: u32 = 8;

/// 一条读取计划：一种软元件、一个起始编号、一段连续字数
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McBlock {
    /// 软元件类型
    pub kind: McKind,
    /// 起始编号（位软元件是**已按 16 对齐**的位号）
    pub start: u32,
    /// 字数
    pub count: u32,
}

/// 软元件编号的展示形式（X/Y/B/W 用十六进制，其余十进制），与点表写法一致
fn num(kind: McKind, v: u32) -> String {
    if kind.is_hex_addr() {
        format!("{v:X}")
    } else {
        v.to_string()
    }
}

impl McBlock {
    /// 日志/`check` 展示用
    ///
    /// 位软元件显示成**位区间**（`M16~M31`），因为块起点是按 16 对齐的，
    /// 只写 `M16 起 1 字` 现场不容易看出"到底覆盖了哪几个 M 点"。
    pub fn label(&self) -> String {
        let k = self.kind.label();
        if self.kind.is_bit() {
            let last = self.start + self.count * 16 - 1;
            format!(
                "{k}{}~{k}{}（{} 点 / {} 字）",
                num(self.kind, self.start),
                num(self.kind, last),
                self.count * 16,
                self.count
            )
        } else {
            format!(
                "{k}{} 起 {} 字（{} 点）",
                num(self.kind, self.start),
                self.count,
                self.count
            )
        }
    }

    /// 该块覆盖的"字区间"末尾（不含）
    pub fn end(&self) -> u32 {
        self.start + self.count
    }
}

/// 一个点位占用的软元件区间（软元件类型、起始、字数）
///
/// 位软元件：起止都折算到"16 对齐的字"，单点占 1 字。
/// 字软元件：`Bool`/`Word`/`Int`/`Byte` 占 1 字，`DInt`/`Real`/`DWord` 占 2 字。
pub fn span(p: &PointDef) -> Option<(McKind, u32, u32)> {
    let kind = p.addr.area.mc_kind()?;
    if kind.is_bit() {
        // 位点：落在这个位所在的字里
        let word = p.addr.byte / 16 * 16;
        return Some((kind, word, 1));
    }
    let words = match p.dtype {
        DataType::Bool | DataType::Byte | DataType::Word | DataType::Int => 1,
        DataType::DWord | DataType::DInt | DataType::Real => 2,
    };
    Some((kind, p.addr.byte, words))
}

/// 生成读取计划
///
/// `max_words` = 单块字数上限；传 0 或不合理值时按 3E 帧上限 960 处理。
pub fn plan_reads(points: &[PointDef], max_words: u32) -> Vec<McBlock> {
    let limit = if max_words == 0 || max_words > MAX_WORDS_PER_REQ {
        MAX_WORDS_PER_REQ
    } else {
        max_words
    };

    let mut spans: Vec<(McKind, u32, u32)> = points.iter().filter_map(span).collect();
    // 按软元件 + 起始编号排序，保证合并是"扫一遍就好"
    spans.sort_by_key(|(k, s, _)| (*k as u8, *s));

    let mut out: Vec<McBlock> = Vec::new();
    let mut cur: Option<McBlock> = None;
    for (kind, start, words) in spans {
        match cur {
            None => {
                cur = Some(McBlock {
                    kind,
                    start,
                    count: words,
                });
            }
            Some(mut b) if b.kind == kind => {
                let end = start + words;
                let new_end = b.end().max(end);
                let gap = start.saturating_sub(b.end());
                // 相接/重叠/空隙够小，且合并后不超上限 → 并块
                if gap <= GAP_MERGE_WORDS && new_end - b.start <= limit {
                    b.count = new_end - b.start;
                    cur = Some(b);
                } else {
                    out.push(b);
                    cur = Some(McBlock {
                        kind,
                        start,
                        count: words,
                    });
                }
            }
            Some(b) => {
                out.push(b);
                cur = Some(McBlock {
                    kind,
                    start,
                    count: words,
                });
            }
        }
    }
    if let Some(b) = cur {
        out.push(b);
    }
    out
}

/// 把一个多字节值在三菱字序与网关大端之间互转（同一个函数正反都能用）。
///
/// 三菱 PLC 的**多字数据是"低字在前"**：DInt/Real 占 D100、D101 时，D100 放低 16 位、
/// D101 放高 16 位；而 `s7gw-core` 的 `encode`/`decode` 统一按大端（高字在前、字内大端）。
/// 所以 4 字节要在**字**这一级把顺序倒过来（0↔3、1↔2 的字节对调），**不是整段字节反转**——
/// 单字内部的字节序本身就是大端，动它会错。
///
/// 16 位（Int/Word）不受影响，也不该调用本函数。
pub fn swap_word_order(buf: &mut [u8]) {
    let n = buf.len() / 2; // 字数
    if n < 2 {
        return;
    }
    for i in 0..n / 2 {
        let a = i * 2;
        let b = (n - 1 - i) * 2;
        buf.swap(a, b);
        buf.swap(a + 1, b + 1);
    }
}

/// MC 数据区的字节序方案（v0.11.1）
///
/// 现场同一个"MC 协议"的数据落地顺序并不统一，取决于 PLC 型号 / 以太网模块 / 中间网关：
/// 有的字内是低字节在前（小端），有的 32 位是低字在前（三菱手册标准）或高字在前。
/// 所以这里把两件事拆成两个开关，用一个配置键 `MC字节序` 组合出来，
/// 现场显示不对时换一个取值即可，不用改代码。
///
/// | 配置值 | 字内字节序 | 32 位字序 | 典型场景 |
/// |---|---|---|---|
/// | `le`（默认） | 低字节在前 | 低字在前 | 与 CIP 修复后的现场一致；多数 FX5U / 网关 |
/// | `le-hi` | 低字节在前 | 高字在前 | 字是小端、但双字按高字在前存放 |
/// | `be` | 高字节在前 | 低字在前 | 三菱手册标准（Q/L/iQ-R 直连） |
/// | `be-hi` | 高字节在前 | 高字在前 | 完全大端，等同 S7 的处理 |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McDataOrder {
    /// 字内是否低字节在前（`true` = 小端字）
    pub word_le: bool,
    /// 32 位数据是否低字在前（`true` = 三菱标准：D100 低 16 位、D101 高 16 位）
    pub dword_low_first: bool,
}

impl Default for McDataOrder {
    /// 默认按"与 CIP 修复后一致"的方案：字内低字节在前 + 32 位低字在前
    fn default() -> Self {
        Self {
            word_le: true,
            dword_low_first: true,
        }
    }
}

impl McDataOrder {
    /// 从配置值解析；无法识别时返回 `None`（由调用方给默认值并告警）
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "le" | "l" | "little" | "小端" | "低字节在前" => Some(Self::default()),
            "le-hi" | "le-high" | "leh" => Some(Self {
                word_le: true,
                dword_low_first: false,
            }),
            "be" | "b" | "big" | "大端" | "高字节在前" => Some(Self {
                word_le: false,
                dword_low_first: true,
            }),
            "be-hi" | "be-high" | "beh" => Some(Self {
                word_le: false,
                dword_low_first: false,
            }),
            _ => None,
        }
    }

    /// `check` / 启动日志里的展示文本
    pub fn label(&self) -> &'static str {
        match (self.word_le, self.dword_low_first) {
            (true, true) => "le（字内低字节在前 / 32 位低字在前）",
            (true, false) => "le-hi（字内低字节在前 / 32 位高字在前）",
            (false, true) => "be（字内高字节在前 / 32 位低字在前）",
            (false, false) => "be-hi（字内高字节在前 / 32 位高字在前）",
        }
    }
}

/// 按字节序方案对一段 MC 数据做原地调整（读取后、写入前都调用它，正反同一套）
///
/// 顺序：先处理 32 位的**字序**（只在 4 字节时才有意义），再处理**字内字节序**。
/// 两级互不影响，所以先后无所谓，这里固定先字序后字内。
pub fn apply_order(buf: &mut [u8], order: McDataOrder) {
    if buf.len() >= 4 && order.dword_low_first {
        swap_word_order(buf);
    }
    if order.word_le {
        for w in buf.chunks_exact_mut(2) {
            w.swap(0, 1);
        }
    }
}

/// 把一个块的原始字节解成各点位的值
///
/// 返回 `(点位在 PointTable.points 里的下标, 结果)`。不属于该块的点位不会出现在结果里。
///
/// 数据布局：
/// - 字软元件：`偏移 = (编号 - 块起始) * 2`，长度按类型（Real/DInt 跨 2 字）；
///   取出后先按 [`McDataOrder`] 归一成大端（字序 + 字内），再交给 `core::decode`；
/// - 字软元件取位（`D100.3`）：先把该字归一成大端 u16，再看第 3 位；
/// - 位软元件：`偏移 = ((位号 - 块起始) / 16) * 2`，取归一后 u16 的第 `(位号-块起始)%16` 位。
pub fn decode_block(
    points: &[PointDef],
    block: &McBlock,
    bytes: &[u8],
    order: McDataOrder,
) -> Vec<(usize, std::result::Result<Value, String>)> {
    let mut out = Vec::new();
    for p in points {
        let Some((kind, start, words)) = span(p) else {
            continue;
        };
        if kind != block.kind || start < block.start || start + words > block.end() {
            continue;
        }
        // 区间内的相对位置（按字）
        let rel = start - block.start;
        let off = rel as usize * 2;

        if kind.is_bit() {
            // 位软元件：位号相对块起始
            let bit_in_block = p.addr.byte - block.start;
            let word_off = (bit_in_block / 16) as usize * 2;
            let bit = (bit_in_block % 16) as u8;
            let r = match bytes.get(word_off..word_off + 2) {
                Some(b) => {
                    // v0.11.1 修正：位软元件是**位图**，3E 帧规定第 1 个字节放位 0~7、
                    // 第 2 个字节放位 8~15（低字节在前），与"字数据是哪个字节序"无关。
                    // 所以这里固定按小端取字，**不能**套 `McDataOrder.word_le`——
                    // v0.11.0 用 `from_be_bytes` 解析，M20 会被读成 M28，表现为布尔值全乱。
                    Ok(Value::Bool(
                        u16::from_le_bytes([b[0], b[1]]) & (1u16 << bit) != 0,
                    ))
                }
                None => Err(format!(
                    "数据长度不足：块 {} 需要 {} 字节，实际 {} 字节",
                    block.label(),
                    block.count as usize * 2,
                    bytes.len()
                )),
            };
            out.push((p.index, r));
            continue;
        }

        let need = if p.dtype == DataType::Bool {
            // 字软元件取位：Bool 的 size() 是 1 字节（S7 语义），MC 这里要整字 2 字节
            2
        } else {
            p.dtype.size() as usize
        };
        let Some(slice) = bytes.get(off..off + need) else {
            out.push((
                p.index,
                Err(format!(
                    "数据长度不足：点位 `{}` 需要 {}~{} 字节，块里只有 {} 字节",
                    p.name,
                    off,
                    off + need,
                    bytes.len()
                )),
            ));
            continue;
        };

        // v0.11.1：不管 16 位还是 32 位，统一先按配置把字节序归一成大端，再解码
        let mut tmp = [0u8; 4];
        tmp[..need].copy_from_slice(slice);
        apply_order(&mut tmp[..need], order);

        let r = if p.dtype == DataType::Bool {
            // 字软元件取位：bit 号已由点表校验过 0~15
            let w = u16::from_be_bytes([tmp[0], tmp[1]]);
            let bit = p.addr.bit.unwrap_or(0);
            Ok(Value::Bool(w & (1u16 << bit) != 0))
        } else {
            s7gw_core::decode(p.dtype, &tmp[..need], None).map_err(|e| e.to_string())
        };
        out.push((p.index, r));
    }
    out
}

/// 把一条回包按"块 → 点位"分发给 `values`
pub fn decode_into(
    points: &[PointDef],
    block: &McBlock,
    bytes: &[u8],
    values: &mut [Option<Value>],
    plc: &str,
    order: McDataOrder,
) -> usize {
    let mut ok = 0usize;
    for (i, r) in decode_block(points, block, bytes, order) {
        match r {
            Ok(v) => {
                values[i] = Some(v);
                ok += 1;
            }
            Err(e) => {
                tracing::warn!("[{plc}] 点位 {} 解析失败: {e}", points[i].name);
            }
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use s7gw_core::{Access, Address, Area};

    fn pt(index: usize, name: &str, dtype: DataType, area: Area, byte: u32, bit: Option<u8>) -> PointDef {
        PointDef {
            index,
            name: name.to_string(),
            dtype,
            addr: Address {
                area,
                byte,
                bit,
            },
            access: Access::ReadWrite,
            ioa: None,
            bacnet: None,
            archive_table: None,
            cip: None,
        }
    }

    #[test]
    fn merge_close_points_split_far_points() {
        let points = vec![
            pt(0, "a", DataType::Real, Area::Mc(McKind::D), 100, None),
            pt(1, "b", DataType::Word, Area::Mc(McKind::D), 102, None),
            // 空隙 3 字：应并进同一块
            pt(2, "c", DataType::Word, Area::Mc(McKind::D), 106, None),
            // 空隙 100 字：另起一块
            pt(3, "d", DataType::Word, Area::Mc(McKind::D), 206, None),
            // 位软元件：必须单独成块
            pt(4, "e", DataType::Bool, Area::Mc(McKind::M), 20, None),
            pt(5, "f", DataType::Bool, Area::Mc(McKind::M), 21, None),
        ];
        let blocks = plan_reads(&points, 0);
        assert_eq!(blocks.len(), 3, "D 区两块 + M 区一块，实际 {blocks:?}");
        assert_eq!(blocks[0].kind, McKind::D);
        assert_eq!(blocks[0].start, 100);
        // 100..107（Real 占 100~101，Word 102，106 收尾）
        assert_eq!(blocks[0].count, 7);
        assert_eq!(blocks[1].start, 206);
        assert_eq!(blocks[2].kind, McKind::M);
        // M20 / M21 都在 16~31 这一字里
        assert_eq!(blocks[2].start, 16);
        assert_eq!(blocks[2].count, 1);
    }

    #[test]
    fn respect_max_words() {
        let points: Vec<PointDef> = (0..5)
            .map(|i| {
                pt(
                    i,
                    &format!("p{i}"),
                    DataType::Word,
                    Area::Mc(McKind::D),
                    i as u32 * 2,
                    None,
                )
            })
            .collect();
        // 上限 3 字：相邻点必须切块
        let blocks = plan_reads(&points, 3);
        assert!(blocks.iter().all(|b| b.count <= 3));
        assert!(blocks.len() >= 3);
    }

    #[test]
    fn decode_word_int_real_and_bits() {
        // 本用例构造的是"字内大端 + 32 位高字在前"的原始字节，故显式指定 be-hi
        let order = McDataOrder {
            word_le: false,
            dword_low_first: false,
        };
        let points = vec![
            pt(0, "w", DataType::Word, Area::Mc(McKind::D), 100, None),
            pt(1, "r", DataType::Real, Area::Mc(McKind::D), 101, None),
            pt(2, "bit3", DataType::Bool, Area::Mc(McKind::D), 103, Some(3)),
        ];
        let blocks = plan_reads(&points, 0);
        assert_eq!(blocks.len(), 1);
        // D100 = 0x1234, D101..102 = 1.5f32, D103 = 0x0008（第 3 位=1）
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x1234u16.to_be_bytes());
        bytes.extend_from_slice(&1.5f32.to_be_bytes());
        bytes.extend_from_slice(&0x0008u16.to_be_bytes());
        let got = decode_block(&points, &blocks[0], &bytes, order);
        let mut vals: Vec<(usize, Value)> = got.into_iter().map(|(i, r)| (i, r.unwrap())).collect();
        vals.sort_by_key(|(i, _)| *i);
        assert_eq!(vals[0].1.display(), "4660");
        assert_eq!(vals[1].1.display(), "1.5");
        // Value::Bool 的 display 是 "1"/"0"（与上报格式一致）
        assert_eq!(vals[2].1.display(), "1");
    }

    #[test]
    fn decode_bit_elements() {
        // M16=1, M17=0, M18=1 → 位图字 0x0005，线上是"低字节在前"：`05 00`
        let order = McDataOrder {
            word_le: false,
            dword_low_first: false,
        };
        let points = vec![
            pt(0, "m16", DataType::Bool, Area::Mc(McKind::M), 16, None),
            pt(1, "m17", DataType::Bool, Area::Mc(McKind::M), 17, None),
            pt(2, "m18", DataType::Bool, Area::Mc(McKind::M), 18, None),
        ];
        let blocks = plan_reads(&points, 0);
        let bytes = 0x0005u16.to_le_bytes();
        // 位软元件固定按位图（低字节在前）解析，与 word_le 配置无关：
        // 两种 order 都必须解出同一结果，这是 v0.11.0 的 bug 所在。
        for o in [order, McDataOrder::default()] {
            let got = decode_block(&points, &blocks[0], &bytes, o);
            let mut map = std::collections::HashMap::new();
            for (i, r) in got {
                map.insert(points[i].name.clone(), r.unwrap().as_bool());
            }
            assert!(map["m16"], "M16 应为 1（order={o:?}）");
            assert!(!map["m17"], "M17 应为 0（order={o:?}）");
            assert!(map["m18"], "M18 应为 1（order={o:?}）");
        }
    }

    /// v0.11.1：位软元件的"跨字节"位也不能错
    ///
    /// 位图 `00 01` 表示位 8 为 1（M24），若误按大端解析会读成位 0。
    #[test]
    fn bit_map_high_byte_is_bit8_and_above() {
        let points = vec![
            pt(0, "m24", DataType::Bool, Area::Mc(McKind::M), 24, None),
            pt(1, "m31", DataType::Bool, Area::Mc(McKind::M), 31, None),
        ];
        let blocks = plan_reads(&points, 0);
        let bytes = [0x00u8, 0x80u8]; // 第 2 字节 bit7 = 位 15 = M31
        let got = decode_block(&points, &blocks[0], &bytes, McDataOrder::default());
        let mut map = std::collections::HashMap::new();
        for (i, r) in got {
            map.insert(points[i].name.clone(), r.unwrap().as_bool());
        }
        assert!(!map["m24"]);
        assert!(map["m31"]);
    }

    /// v0.11.1：默认 le 方案下，16 位与 32 位都要解对
    ///
    /// PLC 侧（le + 低字在前）：
    /// - D100 = 0x1234 → 线上 `34 12`
    /// - D101/D102 = 1.5f32 → 低字 0x0000 先发 `00 00`，高字 0x3FC0 后发 `C0 3F`
    /// - D103 = 0x0008 → 线上 `08 00`
    #[test]
    fn decode_little_word_order_16_and_32() {
        let order = McDataOrder::default();
        assert_eq!(order.label(), "le（字内低字节在前 / 32 位低字在前）");
        let points = vec![
            pt(0, "w", DataType::Word, Area::Mc(McKind::D), 100, None),
            pt(1, "r", DataType::Real, Area::Mc(McKind::D), 101, None),
            pt(2, "d", DataType::DInt, Area::Mc(McKind::D), 103, None),
        ];
        let blocks = plan_reads(&points, 0);
        assert_eq!(blocks.len(), 1);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x34, 0x12]); // D100
        bytes.extend_from_slice(&[0x00, 0x00, 0xC0, 0x3F]); // D101 低字 + D102 高字
        bytes.extend_from_slice(&[0x64, 0x00, 0x01, 0x00]); // D103 低字 100 + D104 高字 1 → 65636
        let got = decode_block(&points, &blocks[0], &bytes, order);
        let mut map = std::collections::HashMap::new();
        for (i, r) in got {
            map.insert(points[i].name.clone(), r.unwrap().display());
        }
        assert_eq!(map["w"], "4660");
        assert_eq!(map["r"], "1.5");
        assert_eq!(map["d"], "65636");
    }

    /// 四个配置值必须能解析回来，且互不相同
    #[test]
    fn parse_all_orders() {
        let cases = ["le", "le-hi", "be", "be-hi"];
        let mut seen = Vec::new();
        for c in cases {
            let o = McDataOrder::parse(c).unwrap_or_else(|| panic!("{c} 解析失败"));
            assert!(!seen.contains(&o), "{c} 与其它取值重复");
            seen.push(o);
        }
        assert_eq!(McDataOrder::parse("BE"), Some(McDataOrder { word_le: false, dword_low_first: true }));
        assert_eq!(McDataOrder::parse("小端"), Some(McDataOrder::default()));
        assert!(McDataOrder::parse("xyz").is_none());
    }
}
