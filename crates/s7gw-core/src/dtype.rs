//! 数据类型定义。
//!
//! 与原版 `Snap7Client.py::convert_size()` 完全一致，只支持 7 种类型：
//! `real / dint / dword / word / int / byte / bool`。
//! 另外接受常见别名（float、int16、uint32 等），大小写不敏感。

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
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        Some(match s.as_str() {
            "bool" | "bit" | "b" => DataType::Bool,
            "byte" | "usint" | "sint" => DataType::Byte,
            "int" | "int16" | "short" => DataType::Int,
            "word" | "uint" | "uint16" => DataType::Word,
            "dint" | "int32" | "long" => DataType::DInt,
            "dword" | "udint" | "uint32" => DataType::DWord,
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
