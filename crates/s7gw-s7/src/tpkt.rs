//! TPKT 封装（RFC 1006 / ISO-on-TCP）。
//!
//! 结构极简，4 字节头 + 负载：
//!
//! ```text
//! +------+------+-------------+-------------+-----------------+
//! | 0x03 | 0x00 |  长度(高字节) |  长度(低字节) |   负载(COTP…)   |
//! +------+------+-------------+-------------+-----------------+
//! ```
//!
//! `长度` 含 4 字节头本身。例如 COTP 连接请求总长 22 → 0x0016。

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedReadHalf;

use crate::error::{Result, S7Error};

/// TPKT 头长度
pub const HEADER_LEN: usize = 4;

/// 单帧最大长度上限（S7 报文不会超过 8KB，超过说明流已错位）
const MAX_FRAME: usize = 8192;

/// 把负载包装成 TPKT 帧
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let total = payload.len() + HEADER_LEN;
    let mut out = Vec::with_capacity(total);
    out.push(0x03); // version
    out.push(0x00); // reserved
    out.extend_from_slice(&(total as u16).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// 从已读出的 4 字节头里取总长度
pub fn frame_len(header: &[u8]) -> Result<usize> {
    if header.len() < HEADER_LEN {
        return Err(S7Error::Protocol("TPKT 头不足 4 字节".to_string()));
    }
    if header[0] != 0x03 {
        return Err(S7Error::Protocol(format!(
            "TPKT 版本号异常: 0x{:02x}（应为 0x03）",
            header[0]
        )));
    }
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    if !(HEADER_LEN..=MAX_FRAME).contains(&len) {
        return Err(S7Error::Protocol(format!("TPKT 长度异常: {len}")));
    }
    Ok(len)
}

/// 从 TCP 流读一整帧，返回**不含 TPKT 头**的负载（即 COTP 层）
pub async fn read_frame<R>(reader: &mut R) -> Result<Vec<u8>>
where
    R: AsyncReadExt + Unpin,
{
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).await?;
    let total = frame_len(&header)?;
    let mut body = vec![0u8; total - HEADER_LEN];
    if !body.is_empty() {
        reader.read_exact(&mut body).await?;
    }
    Ok(body)
}

/// 写一整帧（自动加 TPKT 头）
pub async fn write_frame<W>(writer: &mut W, payload: &[u8]) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let frame = encode(payload);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// 供上层显式指定读半边的辅助函数（预留给"读写分片"场景）
pub async fn read_frame_from_half(half: &mut OwnedReadHalf) -> Result<Vec<u8>> {
    read_frame(half).await
}
