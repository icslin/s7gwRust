//! Modbus TCP 帧（MBAP 头 + PDU）的编解码。
//!
//! ## 帧结构（Modbus TCP / 端口 502）
//!
//! ```text
//! | 事务号 2 | 协议号 2 | 长度 2 | 单元号 1 | 功能码 1 | 数据 ... |
//! ```
//!
//! - 协议号固定 0，否则视为不是 Modbus 报文（直接断链，避免把 HTTP 请求当 Modbus 解析）；
//! - 长度 = 单元号(1) + 功能码(1) + 数据，**不含**前面 6 字节，这是最容易写错的一处；
//! - 一条报文最大 260 字节（MBAP 7 + PDU 253），超了直接拒绝。
//!
//! 这里只做"拆帧/装帧"和功能码常量，业务处理在 `server.rs`。

/// MBAP 头长度
pub const MBAP_LEN: usize = 7;
/// PDU 最大长度（功能码 + 数据）
pub const MAX_PDU: usize = 253;

// ---- 功能码 ----
/// 读线圈
pub const FC_READ_COILS: u8 = 0x01;
/// 读离散输入
pub const FC_READ_DISCRETE: u8 = 0x02;
/// 读保持寄存器
pub const FC_READ_HOLDING: u8 = 0x03;
/// 读输入寄存器
pub const FC_READ_INPUT: u8 = 0x04;
/// 写单个线圈
pub const FC_WRITE_COIL: u8 = 0x05;
/// 写单个寄存器
pub const FC_WRITE_REG: u8 = 0x06;
/// 写多个线圈
pub const FC_WRITE_COILS: u8 = 0x0F;
/// 写多个寄存器
pub const FC_WRITE_REGS: u8 = 0x10;

// ---- 异常码 ----
/// 非法功能码
pub const EX_ILLEGAL_FUNCTION: u8 = 0x01;
/// 非法数据地址（寄存器/线圈越界，或该点不允许写）
pub const EX_ILLEGAL_ADDRESS: u8 = 0x02;
/// 非法数据值（数量越界、值超出类型范围）
pub const EX_ILLEGAL_VALUE: u8 = 0x03;
/// 从站设备故障
pub const EX_SLAVE_FAILURE: u8 = 0x04;
/// 网关目标设备无响应（对应本实现里的"PLC 离线"）
pub const EX_GATEWAY_NO_RESPONSE: u8 = 0x0B;

/// 一条请求帧
#[derive(Debug, Clone)]
pub struct Request {
    /// 事务号（原样回给主站，主站靠它配对）
    pub tid: u16,
    /// 单元号（本实现里就是 PLC 的 Modbus ID）
    pub unit: u8,
    /// PDU（功能码 + 数据）
    pub pdu: Vec<u8>,
}

impl Request {
    /// 功能码
    pub fn fc(&self) -> u8 {
        self.pdu.first().copied().unwrap_or(0)
    }
}

/// 解析 MBAP 头，返回 `(事务号, 单元号, PDU 长度)`；`pdu_len` 是后面还要读的字节数
pub fn parse_header(hdr: &[u8; MBAP_LEN]) -> Result<(u16, u8, usize), String> {
    let tid = u16::from_be_bytes([hdr[0], hdr[1]]);
    let pid = u16::from_be_bytes([hdr[2], hdr[3]]);
    let len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    let unit = hdr[6];

    if pid != 0 {
        return Err(format!("协议号 {pid} 不为 0，不是 Modbus TCP 报文"));
    }
    // 长度至少要包含单元号 + 功能码
    if len < 2 {
        return Err(format!("MBAP 长度字段 {len} 过小"));
    }
    if len - 1 > MAX_PDU {
        return Err(format!("PDU 长度 {} 超过上限 {MAX_PDU}", len - 1));
    }
    Ok((tid, unit, len - 1))
}

/// 组装应答帧（不含异常，异常也用同一函数，PDU 自己带 0x80）
pub fn build_frame(tid: u16, unit: u8, pdu: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MBAP_LEN + pdu.len());
    out.extend_from_slice(&tid.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // 协议号
    out.extend_from_slice(&((pdu.len() + 1) as u16).to_be_bytes()); // 长度 = 单元号 + PDU
    out.push(unit);
    out.extend_from_slice(pdu);
    out
}

/// 构造异常应答 PDU
pub fn exception(fc: u8, code: u8) -> Vec<u8> {
    vec![fc | 0x80, code]
}

/// 取 u16 大端（越界返回 None，避免到处写 `unwrap`）
pub fn u16_at(pdu: &[u8], off: usize) -> Option<u16> {
    let hi = *pdu.get(off)?;
    let lo = *pdu.get(off + 1)?;
    Some(u16::from_be_bytes([hi, lo]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_length_excludes_itself() {
        // 读保持寄存器，单元号 1，PDU 长 5 → 长度字段 = 6
        let hdr: [u8; MBAP_LEN] = [0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x01];
        let (tid, unit, pdu_len) = parse_header(&hdr).unwrap();
        assert_eq!(tid, 1);
        assert_eq!(unit, 1);
        assert_eq!(pdu_len, 5);
    }

    #[test]
    fn reject_non_modbus() {
        let hdr: [u8; MBAP_LEN] = [0, 1, 0x00, 0x50, 0x00, 0x06, 0x01];
        assert!(parse_header(&hdr).is_err());
    }

    #[test]
    fn frame_roundtrip() {
        let f = build_frame(0x1234, 5, &[0x03, 0x02, 0x00, 0x2A]);
        assert_eq!(&f[0..2], &[0x12, 0x34]);
        assert_eq!(u16::from_be_bytes([f[4], f[5]]), 5); // 1 + pdu 4
        assert_eq!(f[6], 5);
    }
}
