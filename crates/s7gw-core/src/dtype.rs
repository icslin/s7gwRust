//! 数据类型定义。
//!
//! 与原版 `Snap7Client.py::convert_size()` 完全一致，支持 7 种基础类型：
//! `real / dint / dword / word / int / byte / bool`。
//!
//! v0.12.7 起按**西门子 S7 的写法**接受一批同义词，且大小写、全角都不敏感：
//!
//! | 西门子类型 | 本工程内部类型 | 说明 |
//! |---|---|---|
//! | `Bool` | `bool` | 1 位 |
//! | `Byte` / `USInt` / `SInt` | `byte` | 8 位 |
//! | `Int` / `SInt16` | `int` | 16 位有符号 |
//! | `Word` / `UInt` | `word` | 16 位无符号 |
//! | `DInt` / `Int32` | `dint` | 32 位有符号 |
//! | `DWord` / `UDInt` / `DUInt` / `UInt32` | `dword` | 32 位无符号 |

use serde::{Deserialize, Serialize};

/// 点位数据类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DataType {
    /// 布尔（占 1 字节中的 1 位）
    Bool,
    /// 无符号 8 位
    Byte,
    /// 有符号 16 位
    Int,
    /// 无符号 16 位
    Word,
    /// 有符号 32 位
    DInt,
    /// 无符号 32 位
    DWord,
    /// IEEE754 单精度
    Real,
}

impl DataType {
    /// 解析 CSV / 命令行的类型字符串；不认识的类型返回 `None`（调用方按原版逻辑跳过该行）
    ///
    /// v0.12.7：先把字符串"洗"成纯 ASCII 小写再比，因此下面这些写法都能认：
    /// - 大小写任意：`REAL` / `Real` / `real`
    /// - 全角字母数字（中文输入法下打出来的）：`ＵＩＮＴ３２`
    /// - 两端空白、制表符、不间断空格（Excel 复制粘贴常带）
    /// - 同义词：`uint`/`uint16`/`u16` = `word`（16 位无符号）、
    ///   `uint32`/`u32`/`udint` = `dword`（32 位无符号）
    ///
    /// 没被任何协议支持的类型（或拼错的类型）由各协议在规划阶段跳过并写日志，
    /// 见 `s7gw-iec104` / `s7gw-bacnet` 的 `Plan::build`。
    pub fn parse(raw: &str) -> Option<Self> {
        let s = normalize_type(raw);
        Some(match s.as_str() {
            "bool" | "bit" | "b" => DataType::Bool,
            "byte" | "usint" | "sint" | "u8" | "i8" => DataType::Byte,
            "int" | "int16" | "short" | "i16" => DataType::Int,
            "word" | "uint" | "uint16" | "u16" | "word16" => DataType::Word,
            "dint" | "int32" | "long" | "i32" => DataType::DInt,
            // 西门子叫 UDInt / DUInt（32 位无符号），博途里也常写 DWord；三种都认
            "dword" | "udint" | "duint" | "uint32" | "u32" | "dword32" => DataType::DWord,
            "real" | "float" | "f32" => DataType::Real,
            _ => return None,
        })
    }

    /// 规范名称（小写，与 CSV 一致）
    pub fn as_str(&self) -> &'static str {
        match self {
            DataType::Bool => "bool",
            DataType::Byte => "byte",
            DataType::Int => "int",
            DataType::Word => "word",
            DataType::DInt => "dint",
            DataType::DWord => "dword",
            DataType::Real => "real",
        }
    }

    /// 占用字节数：32 位类型 4 字节，16 位 2 字节，其余 1 字节
    pub fn size(&self) -> u32 {
        match self {
            DataType::Bool | DataType::Byte => 1,
            DataType::Int | DataType::Word => 2,
            DataType::DInt | DataType::DWord | DataType::Real => 4,
        }
    }

    /// 是否 32 位类型（Modbus 点表按 2 个寄存器拆分，M2 会用到）
    pub fn is_32bit(&self) -> bool {
        matches!(self, DataType::DInt | DataType::DWord | DataType::Real)
    }

    /// 该类型在 Modbus 保持寄存器中占用的数量（供 M2 的 mbtcp 服务端生成点表）
    pub fn mb_regs(&self) -> u16 {
        if self.is_32bit() {
            2
        } else {
            1
        }
    }

    /// 上位机组态软件里对应的数据类型名（对齐原版 `WD_modbus_table()` 第三列）
    pub fn mb_master_type(&self) -> &'static str {
        match self {
            DataType::Bool => "Boolean",
            DataType::Byte | DataType::Int | DataType::Word => "Int",
            DataType::Real => "Float",
            DataType::DInt | DataType::DWord => "Double",
        }
    }
}

impl std::fmt::Display for DataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 数据类型字符串归一化：去空白 → 全角转半角 → 小写
///
/// 现场点表是 Excel 编辑的，中文输入法下很容易打出全角字母（`ＲＥＡＬ`）、
/// 复制粘贴会带制表符和 U+00A0。这些都洗掉再比，省得"看着一模一样却识别不了"。
fn normalize_type(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| match c {
            // 全角 ！..～ 映射到半角 !..~
            '\u{FF01}'..='\u{FF5E}' => {
                Some(char::from_u32(c as u32 - 0xFEE0).unwrap_or(c).to_ascii_lowercase())
            }
            // 全角空格、制表符、不间断空格、BOM：当分隔符丢掉
            '\u{3000}' | '\t' | '\u{00A0}' | '\u{FEFF}' | ' ' => None,
            _ => Some(c.to_ascii_lowercase()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_is_case_and_width_insensitive() {
        // 大小写
        assert_eq!(DataType::parse("REAL"), Some(DataType::Real));
        assert_eq!(DataType::parse("UInt32"), Some(DataType::DWord));
        assert_eq!(DataType::parse("BOOL"), Some(DataType::Bool));
        // 全角（中文输入法）
        assert_eq!(DataType::parse("ＵＩＮＴ"), Some(DataType::Word));
        assert_eq!(DataType::parse("ｕｉｎｔ３２"), Some(DataType::DWord));
        // 两端空白 / 制表符 / 全角空格
        assert_eq!(DataType::parse("  real\t"), Some(DataType::Real));
        assert_eq!(DataType::parse("word\u{3000}"), Some(DataType::Word));
        // 同义词
        assert_eq!(DataType::parse("uint"), Some(DataType::Word));
        assert_eq!(DataType::parse("u32"), Some(DataType::DWord));
        assert_eq!(DataType::parse("udint"), Some(DataType::DWord));
        // 西门子写法：UInt（16 位无符号）/ DUInt、UDInt（32 位无符号）
        assert_eq!(DataType::parse("UInt"), Some(DataType::Word));
        assert_eq!(DataType::parse("DUInt"), Some(DataType::DWord));
        assert_eq!(DataType::parse("UDInt"), Some(DataType::DWord));
        assert_eq!(DataType::parse("ＤＵＩＮＴ"), Some(DataType::DWord));
        // 不认识的仍然返回 None（由各协议规划阶段跳过并记日志）
        assert_eq!(DataType::parse("lreal"), None);
        assert_eq!(DataType::parse("字符"), None);
    }

    #[test]
    fn uint_aliases_are_16_and_32_bit_unsigned() {
        // uint = 16 位无符号（等同 word），uint32 = 32 位无符号（等同 dword）
        assert_eq!(DataType::parse("uint").unwrap().size(), 2);
        assert_eq!(DataType::parse("uint32").unwrap().size(), 4);
        assert_eq!(DataType::parse("uint").unwrap().mb_regs(), 1);
        assert_eq!(DataType::parse("uint32").unwrap().mb_regs(), 2);
        // Modbus 表导出的上位机类型：uint 当 Int 看，uint32 当 Double 看（双寄存器）
        assert_eq!(DataType::parse("uint").unwrap().mb_master_type(), "Int");
        assert_eq!(DataType::parse("uint32").unwrap().mb_master_type(), "Double");
    }
}
