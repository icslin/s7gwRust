//! 点位地址模型。
//!
//! ## 与原版 CSV 的映射关系
//!
//! 原版 CSV 有「DB 块地址」和「起始位置」两列，隐含约定：
//!
//! | CSV「DB块地址」 | 实际区域 | 原版调用 |
//! |-----------------|----------|----------|
//! | `0`             | M 区     | `mb_read()` |
//! | `-1`            | I 区     | `eb_read()` |
//! | `-2`            | Q 区     | `ab_read()` |
//! | `n > 0`         | DBn      | `db_read(n)` |
//!
//! 「起始位置」列：Bool 写 `字节.位`（如 `0.1`），其它类型写字节偏移（如 `12`）。
//!
//! ## 与原版的一处刻意差异（修 bug）
//!
//! 原版用 `eval(row[2])` 解析起始位置，`0.1` 会变成浮点 0.1，随后 `int(0.1)` 截断成 0，
//! 于是"位地址"被当成"字节 0"，而 `max_addr - min_addr == 1` 时还要靠一个补丁式判断兜底。
//! 本实现把「字节偏移」与「位号」彻底分开，合并区间直接按 `字节 + 类型长度` 计算，
//! 结果与原版一致但不再有截断隐患。

use crate::consts::MAX_AREA_BYTES;
use crate::error::{CoreError, Result};

/// MC 协议（三菱 MELSEC）软元件类型（v0.11.0）
///
/// 只收现场最常用的那些。**字**软元件按"1 个软元件 = 2 字节"读写，**位**软元件
/// 按"16 点 = 1 字"打包读写（3E 帧子指令 0x0000 字单位访问，位软元件也支持）。
///
/// | 代号 | 名称 | 单位 | 地址进制 | 说明 |
/// |------|------|------|----------|------|
/// | `D`  | 数据寄存器 | 字 | 十进制 | 最常用 |
/// | `W`  | 链接寄存器 | 字 | 十六进制 | CC-Link |
/// | `R`  | 文件寄存器 | 字 | 十进制 | |
/// | `Z`  | 变址寄存器 | 字 | 十进制 | |
/// | `TN` | 定时器当前值 | 字 | 十进制 | |
/// | `CN` | 计数器当前值 | 字 | 十进制 | |
/// | `SD` | 特殊寄存器 | 字 | 十进制 | 系统用，慎写 |
/// | `M`  | 内部继电器 | 位 | 十进制 | 最常用 |
/// | `X`  | 输入 | 位 | **十六进制** | 只读（PLC 扫描刷新） |
/// | `Y`  | 输出 | 位 | **十六进制** | |
/// | `B`  | 链接继电器 | 位 | **十六进制** | |
/// | `L`  | 锁存继电器 | 位 | 十进制 | |
/// | `S`  | 步进继电器 | 位 | 十进制 | |
/// | `SM` | 特殊继电器 | 位 | 十进制 | 系统用 |
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum McKind {
    /// 数据寄存器 D（字）
    D,
    /// 链接寄存器 W（字，十六进制地址）
    W,
    /// 文件寄存器 R（字）
    R,
    /// 变址寄存器 Z（字）
    Z,
    /// 定时器当前值 TN（字）
    Tn,
    /// 计数器当前值 CN（字）
    Cn,
    /// 特殊寄存器 SD（字）
    Sd,
    /// 内部继电器 M（位）
    M,
    /// 输入 X（位，十六进制地址，只读）
    X,
    /// 输出 Y（位，十六进制地址）
    Y,
    /// 链接继电器 B（位，十六进制地址）
    B,
    /// 锁存继电器 L（位）
    L,
    /// 步进继电器 S（位）
    S,
    /// 特殊继电器 SM（位）
    Sm,
}

impl McKind {
    /// 解析软元件代号（大小写不敏感）
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_uppercase();
        Some(match s.as_str() {
            "D" => McKind::D,
            "W" => McKind::W,
            "R" => McKind::R,
            "Z" => McKind::Z,
            "TN" => McKind::Tn,
            "CN" => McKind::Cn,
            "SD" => McKind::Sd,
            "M" => McKind::M,
            "X" => McKind::X,
            "Y" => McKind::Y,
            "B" => McKind::B,
            "L" => McKind::L,
            "S" => McKind::S,
            "SM" => McKind::Sm,
            _ => return None,
        })
    }

    /// 3E 帧里的软元件代码（Q/L/iQ-R 系列二进制代码）
    pub fn code(&self) -> u8 {
        match self {
            McKind::D => 0xA8,
            McKind::W => 0xB4,
            McKind::R => 0xAF,
            McKind::Z => 0xCC,
            McKind::Tn => 0xC2,
            McKind::Cn => 0xC5,
            McKind::Sd => 0xA9,
            McKind::M => 0x90,
            McKind::X => 0x9C,
            McKind::Y => 0x9D,
            McKind::B => 0xA0,
            McKind::L => 0x92,
            McKind::S => 0x98,
            McKind::Sm => 0x91,
        }
    }

    /// 是否位软元件（1 点 = 1 bit，按 16 点/字打包）
    pub fn is_bit(&self) -> bool {
        matches!(
            self,
            McKind::M
                | McKind::X
                | McKind::Y
                | McKind::B
                | McKind::L
                | McKind::S
                | McKind::Sm
        )
    }

    /// 地址是否习惯用十六进制书写（X/Y/B/W）
    ///
    /// 现场写点表就是 `X1F`、`Y2A`、`W10`——**"10" 在 X 区是第 16 点**。
    /// 这里按"该软元件一律十六进制解析"处理，和编程软件里的显示一致。
    pub fn is_hex_addr(&self) -> bool {
        matches!(self, McKind::X | McKind::Y | McKind::B | McKind::W)
    }

    /// 日志/页面上的软元件代号
    pub fn label(&self) -> &'static str {
        match self {
            McKind::D => "D",
            McKind::W => "W",
            McKind::R => "R",
            McKind::Z => "Z",
            McKind::Tn => "TN",
            McKind::Cn => "CN",
            McKind::Sd => "SD",
            McKind::M => "M",
            McKind::X => "X",
            McKind::Y => "Y",
            McKind::B => "B",
            McKind::L => "L",
            McKind::S => "S",
            McKind::Sm => "SM",
        }
    }

    /// 中文说明（配置页/启动摘要用）
    pub fn chinese(&self) -> &'static str {
        match self {
            McKind::D => "数据寄存器",
            McKind::W => "链接寄存器",
            McKind::R => "文件寄存器",
            McKind::Z => "变址寄存器",
            McKind::Tn => "定时器当前值",
            McKind::Cn => "计数器当前值",
            McKind::Sd => "特殊寄存器",
            McKind::M => "内部继电器",
            McKind::X => "输入",
            McKind::Y => "输出",
            McKind::B => "链接继电器",
            McKind::L => "锁存继电器",
            McKind::S => "步进继电器",
            McKind::Sm => "特殊继电器",
        }
    }

    /// 全部支持的软元件（配置页下拉/帮助文本用）
    pub const ALL: [McKind; 14] = [
        McKind::D,
        McKind::W,
        McKind::R,
        McKind::Z,
        McKind::Tn,
        McKind::Cn,
        McKind::Sd,
        McKind::M,
        McKind::X,
        McKind::Y,
        McKind::B,
        McKind::L,
        McKind::S,
        McKind::Sm,
    ];
}

/// 数据区域：DB 块 / M 区 / I 区 / Q 区 / CIP 标签（v0.10.0）/ MC 软元件（v0.11.0）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Area {
    /// 数据块 Db(n)
    Db(u16),
    /// 位存储区 M
    Merker,
    /// 输入区 I（只读）
    Input,
    /// 输出区 Q
    Output,
    /// CIP（EtherNet/IP）标签：没有区域概念，`byte` 复用为数组元素下标
    ///
    /// 单独列一个区域而不是借用 `Db(0)`，是为了让日志/网页上的地址列显示成
    /// `CIP.3`（元素 3）而不是莫名其妙的 `DB0.3`——现场排错第一眼看的就是这一列。
    Cip,
    /// MC 协议（三菱）软元件：`byte` 复用为**软元件编号**（位软元件是位号）
    ///
    /// 和 `Cip` 一样单独列一个区域，地址列才能显示成 `D100` / `M20` / `X1F`
    /// 而不是 `DB0.100` 这种看了会误配的形式。
    Mc(McKind),
}

impl Area {
    /// 由 CSV「DB块地址」列构造区域
    pub fn from_db_column(v: i32) -> Result<Self> {
        Ok(match v {
            0 => Area::Merker,
            -1 => Area::Input,
            -2 => Area::Output,
            n if (1..=65535).contains(&n) => Area::Db(n as u16),
            other => {
                return Err(CoreError::Config(format!(
                    "「DB块地址」列非法: {other}（应为 0=M区, -1=I区, -2=Q区, 正数=DB号）"
                )))
            }
        })
    }

    /// 反算回 CSV「DB块地址」列，便于回写点表
    pub fn db_column(&self) -> i32 {
        match self {
            Area::Merker => 0,
            Area::Input => -1,
            Area::Output => -2,
            Area::Db(n) => *n as i32,
            // CIP / MC 点位不写回 S7 点表，这里给 0 只是让穷举匹配不必返回 Result
            Area::Cip | Area::Mc(_) => 0,
        }
    }

    /// S7 协议 Area 编码（Read Var / Write Var 的地址描述符第三段）
    pub fn s7_code(&self) -> u8 {
        match self {
            Area::Input => 0x81,
            Area::Output => 0x82,
            Area::Merker => 0x83,
            Area::Db(_) => 0x84,
            // CIP / MC 点位永远不会走 S7 编码；0x00 让"万一走错协议"在 PLC 侧直接报错，
            // 而不是被当成某个合法区域悄悄读写到错误地址
            Area::Cip | Area::Mc(_) => 0x00,
        }
    }

    /// 该区域对应的 DB 号（非 DB 区返回 0）
    pub fn db_number(&self) -> u16 {
        match self {
            Area::Db(n) => *n,
            _ => 0,
        }
    }

    /// 人类可读标签，用于日志与点表导出
    pub fn label(&self) -> String {
        match self {
            Area::Db(n) => format!("DB{n}"),
            Area::Merker => "M区".to_string(),
            Area::Input => "I区".to_string(),
            Area::Output => "Q区".to_string(),
            Area::Cip => "CIP".to_string(),
            Area::Mc(k) => k.label().to_string(),
        }
    }

    /// 该区域是否允许写入（I 区由 PLC 扫描刷新，写不进去；MC 的 X 同理）
    pub fn writable(&self) -> bool {
        !matches!(self, Area::Input | Area::Mc(McKind::X))
    }

    /// MC 软元件类型（非 MC 区域返回 None）
    pub fn mc_kind(&self) -> Option<McKind> {
        match self {
            Area::Mc(k) => Some(*k),
            _ => None,
        }
    }
}

impl std::fmt::Display for Area {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// 一个点位的物理地址：区域 + 字节偏移 + 可选位号
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    /// 区域
    pub area: Area,
    /// 字节偏移（DB 内偏移 / M.I.Q 区偏移）
    pub byte: u32,
    /// 位号 0~7（仅 Bool 使用）
    pub bit: Option<u8>,
}

impl Address {
    /// 构造非位地址
    pub fn byte(area: Area, byte: u32) -> Self {
        Self {
            area,
            byte,
            bit: None,
        }
    }

    /// 构造位地址
    pub fn bit(area: Area, byte: u32, bit: u8) -> Result<Self> {
        if bit > 7 {
            return Err(CoreError::Config(format!("位号必须在 0~7 之间，实际为 {bit}")));
        }
        Ok(Self {
            area,
            byte,
            bit: Some(bit),
        })
    }

    /// 实际参与读取的位号（非 Bool 一律按 0 处理）
    pub fn bit_or_zero(&self) -> u8 {
        self.bit.unwrap_or(0)
    }

    /// 检查地址是否在协议可寻址范围内
    pub fn validate(&self) -> Result<()> {
        if let Area::Mc(kind) = self.area {
            // MC 3E 帧的软元件首地址是 3 字节
            if self.byte > 0xFF_FFFF {
                return Err(CoreError::Config(format!(
                    "MC 软元件编号 {} 超出 3 字节可寻址范围（最大 16777215）",
                    self.byte
                )));
            }
            // 字软元件取某个位：位号 0~15（一个字 16 位，不是 S7 的 0~7）
            if let Some(b) = self.bit {
                if b > 15 {
                    return Err(CoreError::Config(format!(
                        "MC 字软元件 `{}` 的位号必须在 0~15 之间，实际为 {b}",
                        kind.label()
                    )));
                }
            }
            return Ok(());
        }
        if self.byte > MAX_AREA_BYTES {
            return Err(CoreError::Config(format!(
                "字节偏移 {} 超出 S7 可寻址范围（最大 {}）",
                self.byte, MAX_AREA_BYTES
            )));
        }
        Ok(())
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // MC 软元件按现场习惯显示：`D100`、`X1F`、`D100.3`（X/Y/B/W 用十六进制）
        if let Area::Mc(kind) = self.area {
            if kind.is_hex_addr() {
                write!(f, "{}{:X}", kind.label(), self.byte)?;
            } else {
                write!(f, "{}{}", kind.label(), self.byte)?;
            }
            return match self.bit {
                Some(b) => write!(f, ".{b}"),
                None => Ok(()),
            };
        }
        let area = self.area.label();
        match self.bit {
            Some(b) => write!(f, "{area}.{}.{}", self.byte, b),
            None => write!(f, "{area}.{}", self.byte),
        }
    }
}

/// 解析 CSV「起始位置」列
///
/// 支持格式：
/// - `12`      → 字节 12
/// - `12.0`    → 字节 12（兼容原版 eval 出来的浮点写法）
/// - `0.1`     → 字节 0，位 1（Bool 用）
pub fn parse_address(area: Area, raw: &str) -> Result<Address> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(CoreError::Config("「起始位置」为空".to_string()));
    }
    let mut parts = text.split('.');
    let byte_text = parts.next().unwrap_or("").trim();
    let byte: u32 = byte_text
        .parse()
        .map_err(|_| CoreError::Config(format!("「起始位置」不是合法字节偏移: {text}")))?;

    let bit = match parts.next() {
        // "12.0" 这种写法：小数位为 0 且不是 Bool 场景，按字节处理
        Some(b) if !b.trim().is_empty() => {
            let v: u8 = b
                .trim()
                .parse()
                .map_err(|_| CoreError::Config(format!("「起始位置」位号非法: {text}")))?;
            if v > 7 {
                return Err(CoreError::Config(format!(
                    "「起始位置」位号必须在 0~7 之间: {text}"
                )));
            }
            Some(v)
        }
        _ => None,
    };

    // 多余的段（如 1.2.3）直接拒绝，避免静默误读
    if parts.next().is_some() {
        return Err(CoreError::Config(format!(
            "「起始位置」格式非法（最多 `字节.位`）: {text}"
        )));
    }

    let addr = Address { area, byte, bit };
    addr.validate()?;
    Ok(addr)
}

/// 解析 MC 点表的「起始位置」列（v0.11.0）
///
/// 支持的写法：
///
/// | 写法 | 含义 |
/// |------|------|
/// | `100`   | D/M/L 等十进制软元件：第 100 点 |
/// | `1F`    | X/Y/B/W 十六进制软元件：第 31 点（也接受 `0x1F`） |
/// | `100.3` | D100 的第 3 位（字软元件取位，只有 bool 点位能用） |
///
/// 注意 `1F` 这种写法只在十六进制软元件上成立——D 区写 `1F` 会报错（不做静默兜底，
/// 免得把"第 1F 点"悄悄读成第 1 点）。
pub fn parse_address_mc(kind: McKind, raw: &str) -> Result<Address> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(CoreError::Config("「起始位置」为空".to_string()));
    }
    let mut parts = text.split('.');
    let num_text = parts.next().unwrap_or("").trim();
    let base = if kind.is_hex_addr() { 16 } else { 10 };
    let cleaned = num_text
        .strip_prefix("0x")
        .or_else(|| num_text.strip_prefix("0X"))
        .unwrap_or(num_text);
    let byte: u32 = u32::from_str_radix(cleaned, base).map_err(|_| {
        CoreError::Config(format!(
            "「起始位置」`{text}` 不是合法的{}软元件编号（{} 区按{}进制解析）",
            kind.label(),
            kind.label(),
            if base == 16 { "十六" } else { "十" }
        ))
    })?;

    let bit = match parts.next() {
        Some(b) if !b.trim().is_empty() => {
            let v: u8 = b
                .trim()
                .parse()
                .map_err(|_| CoreError::Config(format!("「起始位置」位号非法: {text}")))?;
            // MC 一个字 16 位，位号上限 15（不是 S7 的 7）
            if v > 15 {
                return Err(CoreError::Config(format!(
                    "「起始位置」位号必须在 0~15 之间（MC 一个字 16 位）: {text}"
                )));
            }
            Some(v)
        }
        _ => None,
    };

    if parts.next().is_some() {
        return Err(CoreError::Config(format!(
            "「起始位置」格式非法（最多 `编号.位`）: {text}"
        )));
    }

    let addr = Address {
        area: Area::Mc(kind),
        byte,
        bit,
    };
    addr.validate()?;
    Ok(addr)
}
