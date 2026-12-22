//! CIP 数据类型码 ↔ 本工程的 7 种数据类型。
//!
//! ## 映射表
//!
//! | 点表类型 | CIP 类型码 | CIP 名称 | 字节数 |
//! |---------|-----------|---------|--------|
//! | bool  | 0x00C1 | BOOL  | 1 |
//! | byte  | 0x00C2 | SINT  | 1 |
//! | int   | 0x00C3 | INT   | 2 |
//! | word  | 0x00C7 | UINT  | 2 |
//! | dint  | 0x00C4 | DINT  | 4 |
//! | dword | 0x00C8 | UDINT | 4 |
//! | real  | 0x00CA | REAL  | 4 |
//!
//! 读回来时**以设备回复的类型码为准**（PLC 里 BOOL 有时以 DINT 存储、第三方设备的
//! 属性只有 USINT 之类），所以这里同时提供"码 → 本工程类型"的反查。
//! 64 位类型（LINT/LREAL）本工程的值模型没有，明确报不支持而不是静默截断。

use s7gw_core::{decode, dtype::DataType, encode, CoreError, Value};

use crate::error::{CipError, Result};

/// BOOL
pub const T_BOOL: u16 = 0x00C1;
/// SINT（8 位有符号）
pub const T_SINT: u16 = 0x00C2;
/// INT（16 位有符号）
pub const T_INT: u16 = 0x00C3;
/// DINT（32 位有符号）
pub const T_DINT: u16 = 0x00C4;
/// USINT（8 位无符号）
pub const T_USINT: u16 = 0x00C6;
/// UINT（16 位无符号）
pub const T_UINT: u16 = 0x00C7;
/// UDINT（32 位无符号）
pub const T_UDINT: u16 = 0x00C8;
/// REAL（IEEE754 单精度）
pub const T_REAL: u16 = 0x00CA;
/// LREAL（64 位浮点，本工程不支持）
pub const T_LREAL: u16 = 0x00CB;

/// 点表类型 → 写入时使用的 CIP 类型码
pub fn code_of(dtype: DataType) -> u16 {
    match dtype {
        DataType::Bool => T_BOOL,
        DataType::Byte => T_SINT,
        DataType::Int => T_INT,
        DataType::Word => T_UINT,
        DataType::DInt => T_DINT,
        DataType::DWord => T_UDINT,
        DataType::Real => T_REAL,
    }
}

/// CIP 类型码 → 本工程类型（不认识的返回 None）
pub fn dtype_of(code: u16) -> Option<DataType> {
    Some(match code {
        T_BOOL => DataType::Bool,
        T_SINT | T_USINT => DataType::Byte,
        T_INT | T_UINT => {
            if code == T_UINT {
                DataType::Word
            } else {
                DataType::Int
            }
        }
        T_DINT | T_UDINT => {
            if code == T_UDINT {
                DataType::DWord
            } else {
                DataType::DInt
            }
        }
        T_REAL => DataType::Real,
        _ => return None,
    })
}

/// CIP 类型码 → 单元素字节数
pub fn size_of(code: u16) -> Option<u32> {
    Some(match code {
        T_BOOL | T_SINT | T_USINT => 1,
        T_INT | T_UINT => 2,
        T_DINT | T_UDINT | T_REAL => 4,
        _ => return None,
    })
}

/// CIP 类型码 → 名字（日志/点表导出用）
pub fn name_of(code: u16) -> &'static str {
    match code {
        T_BOOL => "BOOL",
        T_SINT => "SINT",
        T_INT => "INT",
        T_DINT => "DINT",
        T_USINT => "USINT",
        T_UINT => "UINT",
        T_UDINT => "UDINT",
        T_REAL => "REAL",
        T_LREAL => "LREAL",
        _ => "UNKNOWN",
    }
}

/// 按设备回复的类型码解码一个值
///
/// **字节序**（v0.10.2 修）：CIP/EtherNet/IP 的标签数据是 **little-endian**（设备侧
/// 原样吐内存字节，Logix 是 x86 小端机器），而本工程 `core::codec` 按 S7 的习惯是
/// 大端。以前直接把 CIP 字节喂给 `decode()`，REAL 会变成 1e12 这种乱值、
/// INT/DINT 会高低字节互换——现场表现为"实时页数值完全不对"。
/// 所以这里先把 16/32 位元素反转成网络字节序再交给 `decode()`；单字节类型不受影响。
pub fn decode_value(rsp_code: u16, buf: &[u8], expect: DataType) -> Result<Value> {
    let dtype = match dtype_of(rsp_code) {
        Some(d) => d,
        None if rsp_code == T_LREAL => {
            return Err(CipError::Protocol("设备类型是 LREAL（64 位），本网关不支持".into()))
        }
        // 结构体 / STRING / 未定义类型：按点表配置解析，长度不够会由 decode 报错
        None => expect,
    };
    // little-endian → big-endian：只反转该类型自己的长度，长度不够时交给 decode 报错
    let n = (dtype.size() as usize).min(buf.len());
    let mut be = buf[..n].to_vec();
    if n > 1 {
        be.reverse();
    }
    decode(dtype, &be, if dtype == DataType::Bool { Some(0) } else { None })
        .map_err(|e: CoreError| CipError::Protocol(e.to_string()))
}

/// 编码一个值（写入用），返回 (类型码, 字节)
///
/// 与 `decode_value` 对称：`core::encode` 产出大端字节，这里再反转成 CIP 要求的
/// little-endian。写错字节序的后果比读错更严重——PLC 里会存进一个完全不同的值。
pub fn encode_value(dtype: DataType, value: &Value) -> Result<(u16, Vec<u8>)> {
    let code = code_of(dtype);
    let mut bytes = encode(dtype, value).map_err(|e: CoreError| CipError::Protocol(e.to_string()))?;
    if bytes.len() > 1 {
        bytes.reverse();
    }
    Ok((code, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bool_is_one_byte_and_round_trips() {
        let (code, bytes) = encode_value(DataType::Bool, &Value::Bool(true)).unwrap();
        assert_eq!(code, T_BOOL);
        assert_eq!(bytes, vec![1]);
        let v = decode_value(T_BOOL, &bytes, DataType::Bool).unwrap();
        assert_eq!(v, Value::Bool(true));
    }

    #[test]
    fn real_round_trips_little_endian() {
        // CIP 报文里 12.5 的 REAL 是 00 00 48 41（小端），不是 41 48 00 00
        let (code, bytes) = encode_value(DataType::Real, &Value::F32(12.5)).unwrap();
        assert_eq!(code, T_REAL);
        assert_eq!(bytes, vec![0x00, 0x00, 0x48, 0x41]);
        assert_eq!(decode_value(T_REAL, &bytes, DataType::Real).unwrap(), Value::F32(12.5));
    }

    #[test]
    fn uint_reply_maps_to_word() {
        // 设备回 UINT，点表写的是 int：按设备类型解析，避免 -1 被当成 65535
        let v = decode_value(T_UINT, &[0xFF, 0xFF], DataType::Int).unwrap();
        assert_eq!(v, Value::U16(65535));
    }

    #[test]
    fn sixteen_bit_little_endian() {
        // 现场值 1234 = 0x04D2，报文里是 D2 04
        assert_eq!(
            decode_value(T_INT, &[0xD2, 0x04], DataType::Int).unwrap(),
            Value::I16(1234)
        );
        let (_, b) = encode_value(DataType::Int, &Value::I16(1234)).unwrap();
        assert_eq!(b, vec![0xD2, 0x04]);
    }

    #[test]
    fn thirty_two_bit_little_endian() {
        // 142.544f = 43 0E 8B 44（大端）→ 报文 44 8B 0E 43
        let v = decode_value(T_REAL, &[0x44, 0x8B, 0x0E, 0x43], DataType::Real).unwrap();
        let f = match v {
            Value::F32(f) => f,
            other => panic!("应为 F32，实际 {other:?}"),
        };
        assert!((f - 142.544).abs() < 0.01, "实际 {f}");
        // DINT 100000 = 0x000186A0 → 报文 A0 86 01 00
        assert_eq!(
            decode_value(T_DINT, &[0xA0, 0x86, 0x01, 0x00], DataType::DInt).unwrap(),
            Value::I32(100000)
        );
    }
}
