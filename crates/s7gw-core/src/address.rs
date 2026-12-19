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

/// 数据区域：DB 块 / M 区 / I 区 / Q 区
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
        }
    }

    /// S7 协议 Area 编码（Read Var / Write Var 的地址描述符第三段）
    pub fn s7_code(&self) -> u8 {
        match self {
            Area::Input => 0x81,
            Area::Output => 0x82,
            Area::Merker => 0x83,
            Area::Db(_) => 0x84,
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
        }
    }

    /// 该区域是否允许写入（I 区由 PLC 扫描刷新，写不进去）
    pub fn writable(&self) -> bool {
        !matches!(self, Area::Input)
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

    /// 检查地址是否在 S7 可寻址范围内
    pub fn validate(&self) -> Result<()> {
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
