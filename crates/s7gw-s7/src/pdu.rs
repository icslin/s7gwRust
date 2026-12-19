//! S7comm 协议数据单元（PDU）的构造与解析。
//!
//! ## S7 头（10 字节，所有报文通用）
//!
//! ```text
//! 0x32 | ROSCTR | 冗余标识(2B) | PDU引用(2B) | 参数长度(2B) | 数据长度(2B)
//! ```
//! - ROSCTR：0x01=Job（请求）、0x03=Ack_Data（应答）
//! - PDU 引用：请求与应答必须一致，用来识别"回包是不是我这条请求的"
//!
//! ## 读请求参数段（每个变量 12 字节）
//!
//! ```text
//! 0x12 0x0A 0x10 | 传输尺寸 | 长度(2B) | DB号(2B) | 区域 | 字节偏移(3B)
//! ```
//! 传输尺寸固定 0x02（BYTE），长度按字节数填。
//!
//! ## 读应答数据段
//!
//! ```text
//! 错误类 | 错误码 | [ 返回码 传输尺寸 位长度(2B) 数据(补偶数) ] × N
//! ```
//! 返回码 0xFF = 成功；0x0A = 对象不存在（DB 没建）；0x05 = 地址越界。
//!
//! ## 写请求数据段（每项 4 字节头 + 数据）
//!
//! ```text
//! 0x00 | 传输尺寸 0x04 | 位长度(2B) | 数据(补偶数)
//! ```

use s7gw_core::Area;

use crate::error::{read_error_text, write_error_text, Result, S7Error};

/// S7 协议标识
pub const PROTOCOL_ID: u8 = 0x32;
/// 请求（Job）
pub const ROSCTR_JOB: u8 = 0x01;
/// 应答（Ack_Data）
pub const ROSCTR_ACK_DATA: u8 = 0x03;
/// 功能码：建立通讯（协商 PDU 长度）
pub const FUNC_SETUP_COMM: u8 = 0xF0;
/// 功能码：读变量
pub const FUNC_READ_VAR: u8 = 0x04;
/// 功能码：写变量
pub const FUNC_WRITE_VAR: u8 = 0x05;

/// 传输尺寸：BIT
const TS_BIT: u8 = 0x03;
/// 传输尺寸：BYTE/WORD/DWORD（按位数计长）
const TS_BYTE_WORD_DWORD: u8 = 0x04;
/// 读请求里的传输尺寸：BYTE（按字节数计长）
const REQ_TS_BYTE: u8 = 0x02;

/// S7 头长度
pub const HEADER_LEN: usize = 10;
/// ACK_DATA 头部之后的"错误类 + 错误码"字节数（不计入 ParamLength）
pub const ACK_ERR_LEN: usize = 2;

/// 单个变量的地址描述
#[derive(Debug, Clone, Copy)]
pub struct VarSpec {
    /// 区域编码（0x81 I / 0x82 Q / 0x83 M / 0x84 DB）
    pub area_code: u8,
    /// DB 号（非 DB 区填 0）
    pub db: u16,
    /// 字节偏移（**外部单位：字节**）
    pub byte: u32,
    /// 长度（元素个数，BYTE 传输下即为字节数）
    pub len: u16,
}

impl VarSpec {
    /// 由区域 + 偏移 + 长度构造，并在本地做范围校验（不合格不发报文）
    pub fn new(area: Area, byte: u32, len: u16) -> Result<Self> {
        if len == 0 {
            return Err(S7Error::Address("读取长度不能为 0".to_string()));
        }
        if byte > 0x00FF_FFFF || byte as u64 + len as u64 > 0x0100_0000 {
            return Err(S7Error::Address(format!(
                "地址越界: {area} 起始 {byte} 长度 {len}（S7 单区域最大 16MB）"
            )));
        }
        Ok(Self {
            area_code: area.s7_code(),
            db: area.db_number(),
            byte,
            len,
        })
    }

    /// 报文字段里的地址是**位地址**（`字节偏移 × 8`），不是字节偏移。
    ///
    /// 这是最容易踩的一脚：按字节填地址时，偏移 0 的点位（bool、byte0）一切正常，
    /// 一旦偏移不是 0，PLC 会把地址当位数解释，写/读到 `字节/8` 的位置去——
    /// 表现就是"写入返回成功、但值出现在别的地方或根本没有"。
    pub fn bit_address(&self) -> u32 {
        self.byte * 8
    }

    /// 三字节地址（大端）
    fn addr_bytes(&self) -> [u8; 3] {
        let a = self.bit_address();
        [
            ((a >> 16) & 0xFF) as u8,
            ((a >> 8) & 0xFF) as u8,
            (a & 0xFF) as u8,
        ]
    }
}

/// S7 头解析结果
#[derive(Debug, Clone, Copy)]
pub struct Header {
    /// ROSCTR
    pub rosctr: u8,
    /// PDU 引用
    pub pdu_ref: u8,
    /// 参数段长度
    pub param_len: usize,
    /// 数据段长度
    pub data_len: usize,
}

/// 写头部
fn push_header(out: &mut Vec<u8>, rosctr: u8, pdu_ref: u8, param_len: u16, data_len: u16) {
    out.push(PROTOCOL_ID);
    out.push(rosctr);
    out.extend_from_slice(&[0x00, 0x00]); // 冗余标识
    out.extend_from_slice(&(pdu_ref as u16).to_be_bytes());
    out.extend_from_slice(&param_len.to_be_bytes());
    out.extend_from_slice(&data_len.to_be_bytes());
}

fn be16(buf: &[u8]) -> u16 {
    u16::from_be_bytes([buf[0], buf[1]])
}

/// 解析 S7 头（`pdu` 为 COTP 之后的完整 S7 报文）
pub fn parse_header(pdu: &[u8]) -> Result<Header> {
    if pdu.len() < HEADER_LEN {
        return Err(S7Error::Protocol(format!(
            "S7 报文过短: {} 字节（至少 10 字节）",
            pdu.len()
        )));
    }
    if pdu[0] != PROTOCOL_ID {
        return Err(S7Error::Protocol(format!(
            "S7 协议标识异常: 0x{:02x}",
            pdu[0]
        )));
    }
    let param_len = be16(&pdu[6..8]) as usize;
    let data_len = be16(&pdu[8..10]) as usize;
    // ACK_DATA 在 10 字节头之后还有 2 字节"错误类/错误码"，这两字节不计入 param_len，
    // 所以长度自检和取段都要把额外 2 字节算进去（见 `param_start`）。
    let extra = if pdu[1] == ROSCTR_ACK_DATA { ACK_ERR_LEN } else { 0 };
    if HEADER_LEN + extra + param_len + data_len > pdu.len() {
        return Err(S7Error::Protocol(format!(
            "S7 报文长度自相矛盾: 头 10 + 错误 {extra} + 参数 {param_len} + 数据 {data_len} > 实际 {}",
            pdu.len()
        )));
    }
    Ok(Header {
        rosctr: pdu[1],
        pdu_ref: pdu[5],
        param_len,
        data_len,
    })
}

/// 参数段的起始偏移：ACK_DATA 要跳过 2 字节错误类/码
fn param_start(pdu: &[u8], hdr: &Header) -> usize {
    if hdr.rosctr == ROSCTR_ACK_DATA && pdu.len() >= HEADER_LEN + ACK_ERR_LEN {
        HEADER_LEN + ACK_ERR_LEN
    } else {
        HEADER_LEN
    }
}

/// 取整体错误类/错误码（仅 ACK_DATA 有；JOB/ACK 视为 0）
pub fn ack_error(pdu: &[u8]) -> (u8, u8) {
    if pdu.len() >= HEADER_LEN + ACK_ERR_LEN && pdu[1] == ROSCTR_ACK_DATA {
        (pdu[HEADER_LEN], pdu[HEADER_LEN + 1])
    } else {
        (0, 0)
    }
}

/// 取参数段
fn param<'a>(pdu: &'a [u8], hdr: &Header) -> &'a [u8] {
    let s = param_start(pdu, hdr);
    let e = (s + hdr.param_len).min(pdu.len());
    &pdu[s..e]
}

/// 取数据段
fn data<'a>(pdu: &'a [u8], hdr: &Header) -> &'a [u8] {
    let start = param_start(pdu, hdr) + hdr.param_len;
    let end = (start + hdr.data_len).min(pdu.len());
    if start >= end {
        return &[];
    }
    &pdu[start..end]
}

// =====================================================================
// 建立通讯（协商 PDU 长度）
// =====================================================================

/// 构造 Setup Communication 请求
///
/// `requested_pdu` 一般填 960（S7-1200/1500 常见），PLC 会回它自己支持的值（300/400 多为 240）
pub fn build_setup_communication(pdu_ref: u8, requested_pdu: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(18);
    push_header(&mut out, ROSCTR_JOB, pdu_ref, 8, 0);
    out.push(FUNC_SETUP_COMM);
    out.push(0x00); // 保留
    out.extend_from_slice(&1u16.to_be_bytes()); // MaxAmqCaller
    out.extend_from_slice(&1u16.to_be_bytes()); // MaxAmqCallee
    out.extend_from_slice(&requested_pdu.to_be_bytes());
    out
}

/// 解析 Setup Communication 应答，返回 `(PDU 长度, MaxAmqCaller, MaxAmqCallee)`
pub fn parse_setup_communication(pdu: &[u8]) -> Result<(u16, u16, u16)> {
    let hdr = parse_header(pdu)?;
    let p = param(pdu, &hdr);
    if p.len() < 8 || p[0] != FUNC_SETUP_COMM {
        return Err(S7Error::Protocol(
            "Setup Communication 应答格式异常".to_string(),
        ));
    }
    let pdu_len = be16(&p[6..8]);
    if pdu_len < 64 {
        return Err(S7Error::Protocol(format!(
            "PLC 协商出的 PDU 长度异常: {pdu_len}"
        )));
    }
    Ok((pdu_len, be16(&p[2..4]), be16(&p[4..6])))
}

// =====================================================================
// 读变量
// =====================================================================

/// 构造 Read Var 请求（支持一条请求多个变量，本实现固定 1 个）
pub fn build_read(pdu_ref: u8, items: &[VarSpec]) -> Vec<u8> {
    let param_len = 2 + 12 * items.len();
    let mut out = Vec::with_capacity(HEADER_LEN + param_len);
    push_header(&mut out, ROSCTR_JOB, pdu_ref, param_len as u16, 0);
    out.push(FUNC_READ_VAR);
    out.push(items.len() as u8);
    for it in items {
        out.push(0x12); // 变量规格
        out.push(0x0A); // 长度
        out.push(0x10); // 语法 S7ANY
        out.push(REQ_TS_BYTE);
        out.extend_from_slice(&it.len.to_be_bytes());
        out.extend_from_slice(&it.db.to_be_bytes());
        out.push(it.area_code);
        out.extend_from_slice(&it.addr_bytes()); // 位地址（字节偏移 × 8）
    }
    out
}

/// 解析 Read Var 应答
///
/// 返回与请求项等长的结果列表：**单点错误不影响同批其它点**，
/// 这样"某个 DB 没建"不会导致整轮采集失败（旧版的 break 行为）。
pub fn parse_read(pdu: &[u8], expect_items: usize) -> Result<Vec<Result<Vec<u8>>>> {
    let hdr = parse_header(pdu)?;
    // 先看整体错误类/错误码（在头后 2 字节，不属于参数段）
    let (ec, ecod) = ack_error(pdu);
    if ec != 0 {
        return Err(S7Error::Item(format!(
            "读请求被 PLC 拒绝（错误类 0x{ec:02x} 错误码 0x{ecod:02x}），常见原因：DB 号不存在或访问权限不足"
        )));
    }
    let p = param(pdu, &hdr);
    if p.len() < 2 || p[0] != FUNC_READ_VAR {
        return Err(S7Error::Protocol("Read Var 应答参数段异常".to_string()));
    }
    let d = data(pdu, &hdr);
    if d.len() < 4 && expect_items > 0 {
        return Err(S7Error::Protocol("Read Var 应答缺少数据段".to_string()));
    }

    // 数据段：每项 `返回码 传输尺寸 位长(2) 数据…`，奇数长度按偶数补齐
    let mut pos = 0usize;
    let mut results = Vec::with_capacity(expect_items);
    for _ in 0..expect_items {
        if pos + 4 > d.len() {
            return Err(S7Error::Protocol(format!(
                "读应答数据段截断（已解析 {pos} 字节，共 {} 字节）",
                d.len()
            )));
        }
        let ret = d[pos];
        let _ts = d[pos + 1];
        let bit_len = be16(&d[pos + 2..pos + 4]);
        pos += 4;

        if ret != 0xFF {
            results.push(Err(S7Error::Item(read_error_text(ret))));
            continue;
        }
        let nbytes = (bit_len as usize + 7) / 8;
        if pos + nbytes > d.len() {
            return Err(S7Error::Protocol(format!(
                "读应答数据长度超出报文（需要 {nbytes} 字节，剩余 {}）",
                d.len() - pos
            )));
        }
        results.push(Ok(d[pos..pos + nbytes].to_vec()));
        // 数据按偶数补齐：[00 00] 填充位
        pos += nbytes + (nbytes & 1);
    }
    Ok(results)
}

// =====================================================================
// 写变量
// =====================================================================

/// 构造 Write Var 请求
pub fn build_write(pdu_ref: u8, items: &[(VarSpec, Vec<u8>)]) -> Result<Vec<u8>> {
    let param_len = 2 + 12 * items.len();
    let mut data_len = 0usize;
    for (_, payload) in items {
        data_len += 4 + payload.len() + (payload.len() & 1);
    }
    let mut out = Vec::with_capacity(HEADER_LEN + param_len + data_len);
    push_header(
        &mut out,
        ROSCTR_JOB,
        pdu_ref,
        param_len as u16,
        data_len as u16,
    );
    // 参数段
    out.push(FUNC_WRITE_VAR);
    out.push(items.len() as u8);
    for (spec, _payload) in items {
        out.push(0x12);
        out.push(0x0A);
        out.push(0x10);
        out.push(REQ_TS_BYTE);
        out.extend_from_slice(&spec.len.to_be_bytes());
        out.extend_from_slice(&spec.db.to_be_bytes());
        out.push(spec.area_code);
        out.extend_from_slice(&spec.addr_bytes()); // 位地址（字节偏移 × 8）
    }
    // 数据段
    for (spec, payload) in items {
        if spec.len as usize != payload.len() {
            return Err(S7Error::Address(format!(
                "写请求长度不一致: 描述符 {} 字节，数据 {} 字节",
                spec.len,
                payload.len()
            )));
        }
        out.push(0x00); // 返回码占位
        out.push(TS_BYTE_WORD_DWORD);
        out.extend_from_slice(&((payload.len() as u16) * 8).to_be_bytes());
        out.extend_from_slice(payload);
        if payload.len() & 1 == 1 {
            out.push(0x00); // 奇数长度补齐
        }
    }
    Ok(out)
}

/// 解析 Write Var 应答
pub fn parse_write(pdu: &[u8], expect_items: usize) -> Result<Vec<Result<()>>> {
    let hdr = parse_header(pdu)?;
    let (ec, ecod) = ack_error(pdu);
    if ec != 0 {
        return Err(S7Error::Item(format!(
            "写请求被 PLC 拒绝（错误类 0x{ec:02x} 错误码 0x{ecod:02x}）"
        )));
    }
    let p = param(pdu, &hdr);
    if p.len() < 2 || p[0] != FUNC_WRITE_VAR {
        return Err(S7Error::Protocol("Write Var 应答参数段异常".to_string()));
    }
    let d = data(pdu, &hdr);
    // 数据段：每项 1 字节返回码（0xFF 成功），奇数项补齐 1 字节
    let mut results = Vec::with_capacity(expect_items);
    for i in 0..expect_items {
        match d.get(i) {
            Some(0xFF) => results.push(Ok(())),
            Some(code) => results.push(Err(S7Error::Item(write_error_text(*code)))),
            None => {
                return Err(S7Error::Protocol(format!(
                    "写应答数据段截断（期望 {expect_items} 项返回码，实际 {} 字节）",
                    d.len()
                )))
            }
        }
    }
    Ok(results)
}

/// 供 `TS_BIT` 使用的最小位写请求（当前点位模型用不上，保留给后续"只写某一位"的优化）
#[allow(dead_code)]
pub fn bit_transport_size() -> u8 {
    TS_BIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_comm_is_18_bytes() {
        let pdu = build_setup_communication(1, 960);
        assert_eq!(pdu.len(), 18);
        assert_eq!(pdu[0], PROTOCOL_ID);
        assert_eq!(pdu[1], ROSCTR_JOB);
        assert_eq!(&pdu[6..8], &[0x00, 0x08]); // 参数长度 8
    }

    #[test]
    fn read_request_layout() {
        let spec = VarSpec::new(Area::Db(1), 0, 8).unwrap();
        let pdu = build_read(7, &[spec]);
        assert_eq!(pdu.len(), HEADER_LEN + 14);
        assert_eq!(pdu[5], 7); // pdu 引用
        assert_eq!(pdu[10], FUNC_READ_VAR);
        assert_eq!(pdu[11], 1); // 变量个数
        assert_eq!(&pdu[12..15], &[0x12, 0x0A, 0x10]); // 变量规格
        assert_eq!(&pdu[15..18], &[0x02, 0x00, 0x08]); // 传输尺寸 BYTE + 长度 8
        assert_eq!(&pdu[18..22], &[0x00, 0x01, 0x84, 0x00]); // DB1 + 区域 0x84 + 偏移高字节
        assert_eq!(pdu[23], 0x00); // 偏移低字节
    }

    #[test]
    fn address_must_be_bit_offset() {
        // 字节 6 必须编码成位地址 48 = 0x000030；若误填 0x000006，
        // PLC 会写到"第 6 位"（同字节 0 内），表现为"写入成功但值不在该位置"
        let spec = VarSpec::new(Area::Db(1), 6, 2).unwrap();
        let pdu = build_read(9, &[spec]);
        assert_eq!(&pdu[16..18], &[0x00, 0x02]); // 长度 2 字节
        assert_eq!(&pdu[18..20], &[0x00, 0x01]); // DB1
        assert_eq!(pdu[20], 0x84); // DB 区
        assert_eq!(&pdu[21..24], &[0x00, 0x00, 0x30]); // 位地址 = 6*8

        let w = build_write(9, &[(spec, vec![0x10, 0xE1])]).unwrap();
        assert_eq!(&w[21..24], &[0x00, 0x00, 0x30]);
    }

    #[test]
    fn write_request_pads_odd_payload() {
        let spec = VarSpec::new(Area::Merker, 5, 3).unwrap();
        let pdu = build_write(2, &[(spec, vec![1, 2, 3])]).unwrap();
        // 参数 14 字节 + 数据 4(项头) + 3(数据) + 1(补齐) = 8
        assert_eq!(&pdu[6..8], &[0x00, 0x0E]);
        assert_eq!(&pdu[8..10], &[0x00, 0x08]);
    }

    // -------- 下面三条是"实录报文"回归测试 --------
    // 报文来源：本机 snap7 serverdemo（127.0.0.1:102）实测抓包，
    // 用来锁死 ACK_DATA "头后 2 字节错误类/错误码不计入 ParamLength" 这个易错点。

    #[test]
    fn parse_real_setup_ack() {
        // 03 00 00 1b | 02 f0 80 | 32 03 0000 0001 0008 0000 | 0000 | f0 00 0001 0001 01e0
        let pdu: Vec<u8> = vec![
            0x32, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0xF0, 0x00,
            0x00, 0x01, 0x00, 0x01, 0x01, 0xE0,
        ];
        let (pdu_len, caller, callee) = parse_setup_communication(&pdu).unwrap();
        assert_eq!(pdu_len, 480);
        assert_eq!((caller, callee), (1, 1));
    }

    #[test]
    fn parse_real_read_ack() {
        // 32 03 0000 0002 0002 000c | 0000 | 0401 | ff 04 0040 <8 字节数据>
        let pdu: Vec<u8> = vec![
            0x32, 0x03, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x0C, 0x00, 0x00, 0x04, 0x01,
            0xFF, 0x04, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let items = parse_read(&pdu, 1).unwrap();
        assert_eq!(items.len(), 1);
        let bytes = items[0].as_ref().expect("读取项应成功");
        assert_eq!(bytes.len(), 8);
        assert_eq!(bytes, &[0u8; 8]);
    }

    #[test]
    fn parse_write_ack_item_code() {
        // 32 03 0000 0003 0002 0001 | 0000 | 0501 | ff
        let pdu: Vec<u8> = vec![
            0x32, 0x03, 0x00, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x05, 0x01,
            0xFF,
        ];
        let items = parse_write(&pdu, 1).unwrap();
        assert!(items[0].is_ok());
    }

    #[test]
    fn parse_read_ack_rejects_overall_error() {
        // 整体错误类 0x81（应用关系）/ 错误码 0x04
        let pdu: Vec<u8> = vec![
            0x32, 0x03, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x81, 0x04, 0x04, 0x01,
        ];
        let err = parse_read(&pdu, 1).unwrap_err();
        assert!(err.is_item_error(), "整体错误应归类为点位类错误");
    }
}
