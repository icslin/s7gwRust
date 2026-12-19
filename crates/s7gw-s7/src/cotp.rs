//! COTP 封装（ISO 8073 Class 0）。
//!
//! 只会用到两种报文：
//!
//! 1. **连接请求 CR**（11 字节 COTP + 4 字节 TPKT = 22 字节）
//!
//! ```text
//! 11 E0 00 00 00 01 00 C1 02 01 00 C2 02 <dst_hi> <dst_lo> C0 01 0A
//! │  │                 │        │        │        │        └ TPDU 大小 0x0A = 1024
//! │  │                 │        │        │        └ 目标 TSAP（按机架/卡槽算）
//! │  │                 │        │        └ 源 TSAP 0x0100
//! │  │                 │        └ 参数码 C2 = 目标 TSAP
//! │  │                 └ 参数码 C1 = 源 TSAP
//! │  └ CR 码 0xE0
//! └ 长度 0x11
//! ```
//!
//! 2. **数据传输 DT**：`02 F0 80` + S7 PDU
//!
//! ## TSAP 计算（与原版 snap7 一致）
//!
//! ```text
//! dst_tsap = 0x0100 | ((rack & 0x07) << 5) | (slot & 0x1F)
//! 例：机架 0 卡槽 2 → 0x0102；机架 0 卡槽 1 → 0x0101；机架 0 卡槽 0 → 0x0100
//! ```
//! 200SMART / 1200 / 1500 现场常用 (0,0) 或 (0,1)，两者都试一遍最稳（见 `client::tsap_candidates`）。

use crate::error::{Result, S7Error};

/// 由机架号/卡槽号计算目标 TSAP
pub fn target_tsap(rack: u8, slot: u8) -> u16 {
    0x0100 | (((rack & 0x07) as u16) << 5) | ((slot & 0x1F) as u16)
}

/// 构造 COTP 连接请求（不含 TPKT 头）
pub fn build_connection_request(rack: u8, slot: u8) -> Vec<u8> {
    let tsap = target_tsap(rack, slot);
    vec![
        0x11, // 长度
        0xE0, // CR
        0x00,
        0x00, // 目标引用
        0x00,
        0x01, // 源引用
        0x00, // class 0
        0xC1,
        0x02,
        0x01,
        0x00, // 源 TSAP = 0x0100
        0xC2,
        0x02,
        (tsap >> 8) as u8,
        (tsap & 0xFF) as u8, // 目标 TSAP
        0xC0,
        0x01,
        0x0A, // TPDU 大小 1024
    ]
}

/// 解析 COTP 连接确认（CC）
///
/// ## 回包布局（注意不是从第 0 字节读 PDU 类型）
///
/// ```text
/// 0x11 | 0xD0 | dst-ref(2) | src-ref(2) | class(1) | 参数...
///  │      └ PDU 类型在这里（索引 1）
///  └ LI = 长度 - 1
/// ```
/// 之前误把 `payload[5]` 当 PDU 类型，导致真实的 CC 被判成拒绝，全部 TSAP 候选都被枪毙。
pub fn parse_connection_confirm(payload: &[u8]) -> Result<(u8, u8)> {
    if payload.len() < 7 {
        return Err(S7Error::Protocol("COTP CC 报文过短".to_string()));
    }
    // LI 给出本 TPDU 的实际长度（不含 LI 自身），用它兜住解析边界
    let li = payload[0] as usize;
    let end = (li + 1).min(payload.len());
    let pdu_type = payload[1];
    match pdu_type {
        0xD0 => {}
        // DR：PLC 明确拒绝（TSAP 不存在、连接资源满、PUT/GET 未允许都会走到这里）
        0x80 => {
            let reason = payload.get(7).copied().unwrap_or(0);
            return Err(S7Error::ConnectRejected(format!(
                "PLC 拒绝连接（COTP DR，原因码 0x{reason:02x}）。常见原因：机架/卡槽(TSAP)不对、\
                 PLC 连接资源已满、S7-1200/1500 未勾选「允许来自远程伙伴的 PUT/GET 访问」"
            )));
        }
        0x70 => {
            return Err(S7Error::ConnectRejected(
                "PLC 返回 COTP 错误（ER）".to_string(),
            ));
        }
        other => {
            return Err(S7Error::Protocol(format!(
                "非 COTP 连接确认（PDU 类型 0x{other:02x}）"
            )));
        }
    }
    // 回包里的目标 TSAP 便于现场确认到底用了哪个（调试日志会打印）
    let mut tsap = (0u8, 0u8);
    let mut i = 7;
    while i + 1 < end {
        let param = payload[i];
        let len = payload[i + 1] as usize;
        if i + 2 + len > end {
            break;
        }
        if param == 0xC2 && len == 2 {
            tsap = (payload[i + 2], payload[i + 3]);
        }
        i += 2 + len;
    }
    Ok(tsap)
}

/// 把 S7 PDU 包装成 COTP DT
pub fn build_data(s7_pdu: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s7_pdu.len() + 3);
    out.push(0x02); // 长度
    out.push(0xF0); // DT，EOT=1
    out.push(0x80); // TPDU 号 0
    out.extend_from_slice(s7_pdu);
    out
}

/// 从 COTP DT 中取出 S7 PDU
pub fn strip_data(payload: &[u8]) -> Result<&[u8]> {
    if payload.len() < 3 {
        return Err(S7Error::Protocol("COTP 报文过短".to_string()));
    }
    if payload[0] != 0x02 {
        return Err(S7Error::Protocol(format!(
            "非 DT 报文（长度字节 0x{:02x}）",
            payload[0]
        )));
    }
    if payload[1] & 0xF0 != 0xF0 {
        return Err(S7Error::Protocol(format!(
            "非 DT 报文（PDU 类型 0x{:02x}）",
            payload[1]
        )));
    }
    // 分片报文（EOT=0）本项目不会出现：典型读取不超过 1 个 PDU
    if payload[1] & 0x80 == 0 {
        return Err(S7Error::Protocol(
            "收到分片的 COTP DT（EOT=0），当前实现不支持多段重组".to_string(),
        ));
    }
    Ok(&payload[3..])
}
