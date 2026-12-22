//! CIP 路径（EPATH）构造。
//!
//! CIP 报文的"路径"就是"到哪个对象/标签"的一串段，长度以**字（2 字节）**计。
//! 标准里段很多，本网关只用四种，够覆盖 Logix 标签与第三方设备的对象属性：
//!
//! | 段 | 编码 | 用途 |
//! |----|------|------|
//! | 符号段（ANSI 扩展） | `0x91 长度 字符…` | 标签名，如 `Motor1.Speed`；按 `.` 拆成多段 |
//! | 元素段 | `0x28 0x01 下标` | 数组元素，如 `MyArray[3]` |
//! | 8 位类/实例/属性 | `0x20 cls 0x24 inst 0x30 attr` | 第三方设备的对象寻址 |
//! | 16 位类/实例/属性 | `0x21 cls 0x25 inst 0x31 attr` | 上面的 16 位版本（号 > 255 时） |
//!
//! 符号段长度是奇数时要补 1 字节 0（路径按字对齐），补的 0 不算进"长度"。

use crate::error::{CipError, Result};

/// 构造标签路径：`Motor1.Speed` → 两个符号段；`Cmd[2]` 由调用方另加元素段
///
/// 返回的字节数一定是偶数（按字对齐），可以直接 `len()/2` 当路径字数。
pub fn symbolic(name: &str) -> Result<Vec<u8>> {
    if name.trim().is_empty() {
        return Err(CipError::Protocol("标签名为空".to_string()));
    }
    let mut out = Vec::with_capacity(name.len() + 4);
    for seg in name.split('.') {
        let seg = seg.trim();
        if seg.is_empty() {
            return Err(CipError::Protocol(format!("标签名 `{name}` 里有空的层级（连续的 `.`）")));
        }
        // Logix 标签名最长 40 字符；这里放到 128 只为容错，超过基本是配置写错了
        if seg.len() > 128 {
            return Err(CipError::Protocol(format!("标签段 `{seg}` 超过 128 字符，疑似配置错误")));
        }
        out.push(0x91);
        out.push(seg.len() as u8);
        out.extend_from_slice(seg.as_bytes());
        if seg.len() % 2 == 1 {
            out.push(0x00); // 奇数长度补 1 字节，保证按字对齐
        }
    }
    Ok(out)
}

/// 追加元素段（数组下标）
///
/// `0x28 0x01 idx` 是"8 位下标、消费 1 个元素"的紧凑写法；
/// 下标 ≥ 256 时用 `0x29 0x01 lo hi`（16 位下标）。
pub fn push_index(path: &mut Vec<u8>, index: u32) {
    if index == 0 {
        // 下标 0 等价于整个标签的第一个元素，加不加元素段设备都认；
        // 不加可以让"标量点位"和"数组第 0 个"走同一条路径，日志里也干净
        return;
    }
    if index < 256 {
        path.extend_from_slice(&[0x28, 0x01, index as u8]);
    } else {
        let lo = (index & 0xFF) as u8;
        let hi = ((index >> 8) & 0xFF) as u8;
        path.extend_from_slice(&[0x29, 0x01, lo, hi]);
    }
}

/// 构造"类/实例/属性"路径（非 PLC 设备走 Get/Set Attribute Single）
///
/// 三段都 ≤ 255 时用 8 位形式（6 字节），否则整条用 16 位形式（12 字节），
/// 两种都是偶数长度，无需补位。
pub fn object_path(class: u32, instance: u32, attribute: u32) -> Vec<u8> {
    let fits8 = class <= 0xFF && instance <= 0xFF && attribute <= 0xFF;
    let mut out = Vec::with_capacity(12);
    if fits8 {
        out.extend_from_slice(&[0x20, class as u8, 0x24, instance as u8, 0x30, attribute as u8]);
    } else {
        out.extend_from_slice(&[0x21]);
        out.extend_from_slice(&(class as u16).to_le_bytes());
        out.extend_from_slice(&[0x25]);
        out.extend_from_slice(&(instance as u16).to_le_bytes());
        out.extend_from_slice(&[0x31]);
        out.extend_from_slice(&(attribute as u16).to_le_bytes());
        // 16 位形式三段共 9 字节（奇数），路径必须按字对齐 → 补 1 字节
        if out.len() % 2 == 1 {
            out.push(0x00);
        }
    }
    out
}

/// 路径字数（CIP 报文里"路径长度"这一字节的含义）
pub fn words(path: &[u8]) -> u8 {
    (path.len() / 2) as u8
}

/// 解析点表里的对象寻址文本：`0x04/0x64/0x03` 或 `4/100/3`
pub fn parse_object(raw: &str) -> std::result::Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = raw.split('/').map(|s| s.trim()).collect();
    if parts.len() != 3 {
        return Err(format!("对象寻址应为 `类/实例/属性`，实际: `{raw}`"));
    }
    let mut v = [0u32; 3];
    for (i, p) in parts.iter().enumerate() {
        let p = p.replace('_', "");
        let n = if let Some(hex) = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16)
        } else {
            p.parse::<u32>()
        };
        v[i] = n.map_err(|_| format!("对象寻址第 {} 段不是整数: `{p}`", i + 1))?;
    }
    Ok((v[0], v[1], v[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbolic_odd_length_is_padded() {
        // "AB" 长度 2 不补；"C" 长度 1 补 1 字节 0
        assert_eq!(symbolic("AB").unwrap(), vec![0x91, 2, b'A', b'B']);
        assert_eq!(symbolic("C").unwrap(), vec![0x91, 1, b'C', 0x00]);
    }

    #[test]
    fn symbolic_splits_struct_members() {
        // Program:Main.Speed → 三段，总长偶数
        let p = symbolic("Program:Main.Speed").unwrap();
        assert_eq!(p.len() % 2, 0);
        assert_eq!(p[0], 0x91);
        assert_eq!(p[1], "Program:Main".len() as u8);
    }

    #[test]
    fn index_zero_is_omitted() {
        let mut p = symbolic("A").unwrap();
        let n = p.len();
        push_index(&mut p, 0);
        assert_eq!(p.len(), n);
        push_index(&mut p, 3);
        assert_eq!(&p[n..], &[0x28, 0x01, 3]);
    }

    #[test]
    fn big_index_uses_16bit_segment() {
        let mut p = Vec::new();
        push_index(&mut p, 300);
        assert_eq!(&p[..], &[0x29, 0x01, 0x2C, 0x01]);
    }

    #[test]
    fn object_path_switches_width() {
        assert_eq!(object_path(4, 100, 3), vec![0x20, 4, 0x24, 100, 0x30, 3]);
        // 16 位形式 9 字节 → 补齐到 10（按字对齐）
        assert_eq!(object_path(0x0100, 1, 3).len(), 10);
        assert_eq!(parse_object("0x04/100/0x03").unwrap(), (4, 100, 3));
        assert!(parse_object("4/100").is_err());
    }
}
