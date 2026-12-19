//! 字节 ↔ 数值编解码（S7 统一大端 / Big-Endian）。
//!
//! 与原版 `Snap7Client.bytearray_to_data()` / `data_to_bytearray()` 一一对应，
//! 差别只有两点，都是为了更好用：
//! 1. Real 解码后仍保留 3 位小数（与原版 `round(x, 3)` 一致，避免浮点噪声导致"变化"误报）；
//! 2. Bool 的写不再走"读整字节 → 改位 → 写回"的隐式流程，而是显式拆成
//!    [`set_bit`]（纯函数）由调用方落盘，方便单测与复用（写流程见 s7gw-cli）。

use crate::dtype::DataType;
use crate::error::{CoreError, Result};

/// 点位数值
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    /// 布尔
    Bool(bool),
    /// 无符号 8 位
    U8(u8),
    /// 有符号 16 位
    I16(i16),
    /// 无符号 16 位
    U16(u16),
    /// 有符号 32 位
    I32(i32),
    /// 无符号 32 位
    U32(u32),
    /// 单精度浮点
    F32(f32),
}

impl Value {
    /// 转 JSON。**Bool 输出 0/1**，与原版 WebAPI/MQTT 上报格式保持一致。
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Bool(b) => serde_json::json!(if *b { 1 } else { 0 }),
            Value::U8(v) => serde_json::json!(v),
            Value::I16(v) => serde_json::json!(v),
            Value::U16(v) => serde_json::json!(v),
            Value::I32(v) => serde_json::json!(v),
            Value::U32(v) => serde_json::json!(v),
            Value::F32(v) => serde_json::json!((*v as f64 * 1000.0).round() / 1000.0),
        }
    }

    /// 供人阅读的短文本（控制台表格用）
    pub fn display(&self) -> String {
        match self {
            Value::Bool(b) => (if *b { "1" } else { "0" }).to_string(),
            Value::U8(v) => v.to_string(),
            Value::I16(v) => v.to_string(),
            Value::U16(v) => v.to_string(),
            Value::I32(v) => v.to_string(),
            Value::U32(v) => v.to_string(),
            Value::F32(v) => {
                // 去掉多余的小数 0：0.980 → 0.98，1.000 → 1
                format!("{}", (*v * 1000.0).round() / 1000.0)
            }
        }
    }

    /// 变化判断：数值相等即视为未变化。
    /// 浮点按 1e-6 容差比较（解码时已按 3 位小数取整，这里只是防御）。
    pub fn same_as(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::U8(a), Value::U8(b)) => a == b,
            (Value::I16(a), Value::I16(b)) => a == b,
            (Value::U16(a), Value::U16(b)) => a == b,
            (Value::I32(a), Value::I32(b)) => a == b,
            (Value::U32(a), Value::U32(b)) => a == b,
            (Value::F32(a), Value::F32(b)) => (a - b).abs() < 1e-6,
            _ => false,
        }
    }

    /// 当作 bool 用（写入 Bool 点位时）
    pub fn as_bool(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::U8(v) => *v != 0,
            Value::I16(v) => *v != 0,
            Value::U16(v) => *v != 0,
            Value::I32(v) => *v != 0,
            Value::U32(v) => *v != 0,
            Value::F32(v) => *v != 0.0,
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display())
    }
}

/// 从原始字节解码一个点位值
///
/// - `dtype`：数据类型
/// - `buf`：从**该点位起始字节**开始的数据切片（长度至少 `dtype.size()`）
/// - `bit`：Bool 用位号，其它类型忽略
pub fn decode(dtype: DataType, buf: &[u8], bit: Option<u8>) -> Result<Value> {
    let need = dtype.size() as usize;
    if buf.len() < need {
        return Err(CoreError::codec(
            "-",
            format!("数据长度不足：需要 {need} 字节，实际 {} 字节", buf.len()),
        ));
    }
    Ok(match dtype {
        DataType::Bool => {
            let b = bit.unwrap_or(0);
            if b > 7 {
                return Err(CoreError::codec("-", format!("位号越界: {b}")));
            }
            Value::Bool(buf[0] & (1u8 << b) != 0)
        }
        DataType::Byte => Value::U8(buf[0]),
        DataType::Int => Value::I16(i16::from_be_bytes([buf[0], buf[1]])),
        DataType::Word => Value::U16(u16::from_be_bytes([buf[0], buf[1]])),
        DataType::DInt => Value::I32(i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])),
        DataType::DWord => Value::U32(u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])),
        DataType::Real => {
            let raw = f32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
            // 与原版 round(x, 3) 一致；同时把 NaN/Inf 归一为 0，避免上报非法 JSON
            let v = if raw.is_finite() {
                (raw * 1000.0).round() / 1000.0
            } else {
                0.0
            };
            Value::F32(v)
        }
    })
}

/// 把数值编码为写入 PLC 的字节（大端）
///
/// Bool 只能用来修改单个位，无法单独表达"位"这层含义，
/// 因此 Bool 返回 `[0x00]` 或 `[0x01]`，真正落盘请配合 [`set_bit`]。
pub fn encode(dtype: DataType, value: &Value) -> Result<Vec<u8>> {
    Ok(match dtype {
        DataType::Bool => vec![if value.as_bool() { 1 } else { 0 }],
        DataType::Byte => vec![value_to_u8(value)?],
        DataType::Int => value_to_i16(value)?.to_be_bytes().to_vec(),
        DataType::Word => value_to_u16(value)?.to_be_bytes().to_vec(),
        DataType::DInt => value_to_i32(value)?.to_be_bytes().to_vec(),
        DataType::DWord => value_to_u32(value)?.to_be_bytes().to_vec(),
        DataType::Real => value_to_f32(value)?.to_be_bytes().to_vec(),
    })
}

/// 位操作：把 `byte` 的第 `bit` 位置 1 或清 0，其余位保持不变
pub fn set_bit(byte: u8, bit: u8, on: bool) -> u8 {
    if bit > 7 {
        return byte;
    }
    if on {
        byte | (1u8 << bit)
    } else {
        byte & !(1u8 << bit)
    }
}

/// 解析命令行/接口传入的字符串值为对应类型的数值
///
/// 兼容写法：Bool 接受 `1/0/true/false/on/off`；数值类型接受十进制（Real 还接受小数与科学计数）。
pub fn parse_value(dtype: DataType, raw: &str) -> Result<Value> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(CoreError::codec("-", "值为空"));
    }
    let bad = || CoreError::codec("-", format!("无法把 `{s}` 解析为 {}", dtype.as_str()));
    Ok(match dtype {
        DataType::Bool => match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => Value::Bool(true),
            "0" | "false" | "off" | "no" => Value::Bool(false),
            _ => return Err(bad()),
        },
        DataType::Byte => Value::U8(s.parse().map_err(|_| bad())?),
        DataType::Int => Value::I16(s.parse().map_err(|_| bad())?),
        DataType::Word => Value::U16(s.parse().map_err(|_| bad())?),
        DataType::DInt => Value::I32(s.parse().map_err(|_| bad())?),
        DataType::DWord => Value::U32(s.parse().map_err(|_| bad())?),
        DataType::Real => Value::F32(s.parse().map_err(|_| bad())?),
    })
}

// ---------------- 内部：数值 ↔ 目标类型的带范围检查转换 ----------------
// 目的是"越界就报错"，而不是像 Python 那样静默截断或抛到协议层才发现异常。

fn value_to_u8(v: &Value) -> Result<u8> {
    let x = match v {
        Value::U8(v) => return Ok(*v),
        Value::Bool(b) => return Ok(if *b { 1 } else { 0 }),
        Value::I16(v) => *v as i64,
        Value::U16(v) => *v as i64,
        Value::I32(v) => *v as i64,
        Value::U32(v) => *v as i64,
        Value::F32(v) => *v as i64,
    };
    u8::try_from(x).map_err(|_| CoreError::codec("-", format!("{x} 超出 byte 范围 0~255")))
}

fn value_to_i16(v: &Value) -> Result<i16> {
    let x = match v {
        Value::I16(v) => return Ok(*v),
        Value::U8(v) => *v as i64,
        Value::U16(v) => *v as i64,
        Value::I32(v) => *v as i64,
        Value::U32(v) => *v as i64,
        Value::Bool(b) => {
            return Ok(if *b { 1 } else { 0 });
        }
        Value::F32(v) => *v as i64,
    };
    i16::try_from(x).map_err(|_| CoreError::codec("-", format!("{x} 超出 int 范围 -32768~32767")))
}

fn value_to_u16(v: &Value) -> Result<u16> {
    let x = match v {
        Value::U16(v) => return Ok(*v),
        Value::U8(v) => *v as i64,
        Value::I16(v) => *v as i64,
        Value::I32(v) => *v as i64,
        Value::U32(v) => *v as i64,
        Value::Bool(b) => {
            return Ok(if *b { 1 } else { 0 });
        }
        Value::F32(v) => *v as i64,
    };
    u16::try_from(x).map_err(|_| CoreError::codec("-", format!("{x} 超出 word 范围 0~65535")))
}

fn value_to_i32(v: &Value) -> Result<i32> {
    let x = match v {
        Value::I32(v) => return Ok(*v),
        Value::U32(v) => *v as i64,
        Value::I16(v) => *v as i64,
        Value::U16(v) => *v as i64,
        Value::U8(v) => *v as i64,
        Value::Bool(b) => {
            return Ok(if *b { 1 } else { 0 });
        }
        Value::F32(v) => *v as i64,
    };
    i32::try_from(x).map_err(|_| CoreError::codec("-", format!("{x} 超出 dint 范围")))
}

fn value_to_u32(v: &Value) -> Result<u32> {
    let x = match v {
        Value::U32(v) => return Ok(*v),
        Value::I32(v) => *v as i64,
        Value::I16(v) => *v as i64,
        Value::U16(v) => *v as i64,
        Value::U8(v) => *v as i64,
        Value::Bool(b) => {
            return Ok(if *b { 1 } else { 0 });
        }
        Value::F32(v) => *v as i64,
    };
    u32::try_from(x).map_err(|_| CoreError::codec("-", format!("{x} 超出 dword 范围")))
}

fn value_to_f32(v: &Value) -> Result<f32> {
    Ok(match v {
        Value::F32(v) => *v,
        Value::I32(v) => *v as f32,
        Value::U32(v) => *v as f32,
        Value::I16(v) => *v as f32,
        Value::U16(v) => *v as f32,
        Value::U8(v) => *v as f32,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
    })
}
