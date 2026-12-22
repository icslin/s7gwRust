//! MC 协议 3E 帧（二进制）的组包与解包。
//!
//! 这里只做**纯字节运算**，不碰 socket，便于单测逐字节核对。
//!
//! ## 3E 帧结构（请求）
//!
//! ```text
//! 偏移 长度 含义
//! 0    2    副标题头 0x5000（小端：50 00）
//! 2    1    网络号（通常 0x00）
//! 3    1    PLC 号（通常 0xFF = 自身站）
//! 4    2    请求目标模块 IO 号（通常 0x03FF，小端：FF 03）
//! 6    1    请求目标模块站号（通常 0x00）
//! 7    2    请求数据长度 = 监视定时器(2) + 指令(2) + 子指令(2) + 数据(n)  ← 小端
//! 9    2    监视定时器（单位 250ms，0x0010 = 4 秒）
//! 11   2    指令（0x0401 批量读 / 0x1401 批量写）
//! 13   2    子指令（0x0000 字单位 / 0x0001 位单位）
//! 15   n    数据（软元件首地址 3 字节 + 软元件代码 1 字节 + 点数 2 字节 [+ 写入数据]）
//! ```
//!
//! ## 3E 帧结构（响应）
//!
//! ```text
//! 0    2    副标题头 0xD000
//! 2~6  5    网络号 / PLC 号 / IO 号(2) / 站号
//! 7    2    响应数据长度（= 结束代码 2 + 数据 n，**含结束代码**）
//! 9    2    结束代码（0x0000 正常）
//! 11   n    数据
//! ```
//!
//! ## 为什么一律用**字单位**访问
//!
//! 3E 帧支持"位单位"（子指令 0x0001）直接读写位软元件，但它按 **16 点/2 字节** 回包，
//! 且不同系列对"不足 16 点"的补位处理不一致。本实现统一走**字单位**：
//!
//! - 位软元件 M/X/Y/B/L/S/SM：起始地址 = 位号，点数 = **字数**（16 点 = 1 字），
//!   返回的每个 bit 就是对应的位软元件；
//! - 字软元件 D/W/R/…：起始地址 = 软元件编号，点数 = 字数，每字 2 字节大端。
//!
//! 这样只有一条编解码路径，位与字共用同一套块合并逻辑（见 `plan.rs`）。

use crate::error::{McError, Result};

/// MC 协议 TCP 默认端口（三菱以太网模块 / iQ-R 内置以太网默认值）
///
/// 不同系列可能不同（FX5U 常见 5562），所以 `config.ini` 的 IP 字段支持写 `ip:端口` 覆盖。
pub const MC_PORT: u16 = 5007;

/// 请求副标题头
pub const SUB_HEADER_REQ: u16 = 0x5000;
/// 响应副标题头
pub const SUB_HEADER_RES: u16 = 0xD000;

/// 批量读（0x0401）
pub const CMD_BATCH_READ: u16 = 0x0401;
/// 批量写（0x1401）
pub const CMD_BATCH_WRITE: u16 = 0x1401;

/// 子指令：字单位
pub const SUB_WORD: u16 = 0x0000;

/// 3E 帧单次最多 960 字（`0x03C0`），位软元件即 960×16 = 15360 点
pub const MAX_WORDS_PER_REQ: u32 = 960;

/// 请求头里的站信息（现场基本全是默认值，单独抽出来是为了适配多网络号的大型系统）
#[derive(Debug, Clone, Copy)]
pub struct McHeader {
    /// 网络号（0 = 本站网络）
    pub network: u8,
    /// PLC 号（0xFF = 自身站）
    pub pc: u8,
    /// 请求目标模块 IO 号（0x03FF = 自身 CPU）
    pub io: u16,
    /// 请求目标模块站号（0 = 本站）
    pub station: u8,
    /// 监视定时器（单位 250ms）
    pub timer: u16,
}

impl Default for McHeader {
    fn default() -> Self {
        Self {
            network: 0x00,
            pc: 0xFF,
            io: 0x03FF,
            station: 0x00,
            // 0x0010 × 250ms = 4 秒，够慢速 CPU 应答，又不至于长时间挂住
            timer: 0x0010,
        }
    }
}

/// 组一条请求帧
///
/// `body` 是"软元件首地址 + 软元件代码 + 点数 [+ 写入数据]"。
pub fn build_request(header: &McHeader, cmd: u16, sub: u16, body: &[u8]) -> Vec<u8> {
    let data_len = 2 + 2 + 2 + body.len();
    let mut out = Vec::with_capacity(9 + data_len);
    // 副标题头是帧里少见的"大端外观"字段：文档写 0x5000，线上字节就是 `50 00`
    out.extend_from_slice(&SUB_HEADER_REQ.to_be_bytes());
    out.push(header.network);
    out.push(header.pc);
    out.extend_from_slice(&header.io.to_le_bytes());
    out.push(header.station);
    out.extend_from_slice(&(data_len as u16).to_le_bytes());
    out.extend_from_slice(&header.timer.to_le_bytes());
    out.extend_from_slice(&cmd.to_le_bytes());
    out.extend_from_slice(&sub.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// 批量访问的"软元件首地址 + 代码 + 点数"三段（读请求的 body，写请求的前 6 字节）
pub fn element_body(start: u32, code: u8, count: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(6);
    // 软元件首地址是 3 字节小端
    v.push((start & 0xFF) as u8);
    v.push(((start >> 8) & 0xFF) as u8);
    v.push(((start >> 16) & 0xFF) as u8);
    v.push(code);
    v.extend_from_slice(&count.to_le_bytes());
    v
}

/// 解析一条响应帧，返回**结束代码之后**的数据部分
///
/// 只接受完整到达的帧（`buf` 至少 `9 + len` 字节）；分片读取由客户端负责。
pub fn parse_response(buf: &[u8]) -> Result<&[u8]> {
    if buf.len() < 11 {
        return Err(McError::Protocol(format!(
            "响应帧太短（{} 字节，至少 11 字节）",
            buf.len()
        )));
    }
    // 副标题头同样按大端读（线上是 `D0 00`）
    let sub = u16::from_be_bytes([buf[0], buf[1]]);
    if sub != SUB_HEADER_RES {
        return Err(McError::Protocol(format!(
            "响应副标题头不是 0xD000（实际 0x{sub:04X}）：对端可能不是 MC 协议端口"
        )));
    }
    let len = u16::from_le_bytes([buf[7], buf[8]]) as usize;
    if len < 2 {
        return Err(McError::Protocol(format!("响应数据长度非法: {len}")));
    }
    if buf.len() < 9 + len {
        return Err(McError::Protocol(format!(
            "响应帧不完整：声明 {len} 字节，实际只有 {} 字节",
            buf.len() - 9
        )));
    }
    let code = u16::from_le_bytes([buf[9], buf[10]]);
    if code != 0 {
        return Err(McError::EndCode {
            code,
            text: McError::end_code_text(code),
        });
    }
    Ok(&buf[11..9 + len])
}

/// 一条响应帧的总长度（头部 9 字节 + 声明的数据长度）；不足 9 字节返回 `None`
pub fn frame_total_len(head: &[u8]) -> Option<usize> {
    if head.len() < 9 {
        return None;
    }
    let len = u16::from_le_bytes([head[7], head[8]]) as usize;
    Some(9 + len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_request_bytes() {
        // 读 D100 起 2 个字：最经典的一条 3E 帧，逐字节对标准文档
        let body = element_body(100, 0xA8, 2);
        let f = build_request(&McHeader::default(), CMD_BATCH_READ, SUB_WORD, &body);
        assert_eq!(
            f,
            vec![
                0x50, 0x00, // 副标题头
                0x00, // 网络号
                0xFF, // PLC 号
                0xFF, 0x03, // IO 号 0x03FF 小端
                0x00, // 站号
                0x0C, 0x00, // 数据长度 12 = 定时器2 + 指令2 + 子指令2 + 6
                0x10, 0x00, // 监视定时器 0x0010
                0x01, 0x04, // 指令 0x0401 小端
                0x00, 0x00, // 子指令 0x0000
                0x64, 0x00, 0x00, // 首地址 100 小端 3 字节
                0xA8, // 软元件代码 D
                0x02, 0x00, // 点数 2
            ]
        );
    }

    #[test]
    fn write_request_carries_data() {
        let mut body = element_body(0x10, 0x90, 1); // M16 起 1 个字
        body.extend_from_slice(&[0x12, 0x34]);
        let f = build_request(&McHeader::default(), CMD_BATCH_WRITE, SUB_WORD, &body);
        assert_eq!(&f[15..21], &[0x10, 0x00, 0x00, 0x90, 0x01, 0x00]);
        assert_eq!(&f[21..23], &[0x12, 0x34]);
        // 数据长度 = 6 + 6 + 2
        assert_eq!(u16::from_le_bytes([f[7], f[8]]), 14);
    }

    #[test]
    fn parse_ok_response() {
        // 读 2 字，返回 00 01 与 12 34
        let r = vec![
            0xD0, 0x00, 0x00, 0xFF, 0xFF, 0x03, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x01, 0x12,
            0x34,
        ];
        assert_eq!(parse_response(&r).unwrap(), &[0x00, 0x01, 0x12, 0x34]);
        assert_eq!(frame_total_len(&r), Some(15));
    }

    #[test]
    fn parse_error_response() {
        // 0xC055：软元件编号超范围
        let r = vec![
            0xD0, 0x00, 0x00, 0xFF, 0xFF, 0x03, 0x00, 0x02, 0x00, 0x55, 0xC0,
        ];
        match parse_response(&r) {
            Err(McError::EndCode { code, text }) => {
                assert_eq!(code, 0xC055);
                assert!(text.contains("超出范围"));
            }
            other => panic!("应返回结束代码错误，实际 {other:?}"),
        }
    }

    #[test]
    fn reject_wrong_sub_header() {
        let r = vec![0x50, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(matches!(parse_response(&r), Err(McError::Protocol(_))));
    }
}
