//! EtherNet/IP 封装层（Encapsulation Protocol，TCP 44818）。
//!
//! 只实现显式消息（explicit messaging）需要的三个命令：
//!
//! | 命令 | 码 | 作用 |
//! |------|----|------|
//! | RegisterSession   | 0x0065 | 建立会话，拿到 4 字节 session handle |
//! | UnRegisterSession | 0x0066 | 正常关闭会话（不强求，TCP 断开设备也会回收） |
//! | SendRRData        | 0x006F | 发一条"未连接"显式消息（一问一答，够读写标签用） |
//!
//! 报文头固定 24 字节，全部小端：
//!
//! ```text
//! 0  command   u16
//! 2  length    u16      —— 之后负载的字节数
//! 4  session   u32
//! 8  status    u32
//! 12 sender_ctx [u8;8]  —— 原样回传，用来核对应答
//! 20 options   u32
//! ```

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::{CipError, Result};

/// EtherNet/IP 标准端口
pub const CIP_PORT: u16 = 44818;

const CMD_REGISTER: u16 = 0x0065;
const CMD_UNREGISTER: u16 = 0x0066;
const CMD_SEND_RR: u16 = 0x006F;

/// CPF 里"未连接数据"的 item 类型码
const ITEM_UNCONNECTED_DATA: u16 = 0x00B2;

/// 一条封装层连接
pub struct Encap {
    stream: TcpStream,
    /// 会话句柄（RegisterSession 之前是 0）
    session: u32,
    /// 本次连接内递增的发送序号（sender context 用，便于核对乱序应答）
    seq: u64,
}

impl Encap {
    /// 建 TCP 连接（不注册会话）
    pub async fn connect(ip: &str, port: u16, timeout: Duration) -> Result<Self> {
        let addr = format!("{ip}:{port}");
        let stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| CipError::Protocol(format!("连接 {addr} 超时（{} 秒）", timeout.as_secs())))??;
        // 关掉 Nagle：显式消息都是小包一问一答，攒包只会白等 40ms
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            session: 0,
            seq: 0,
        })
    }

    /// 当前会话句柄
    pub fn session(&self) -> u32 {
        self.session
    }

    /// RegisterSession：负载是 `version(u16=1) + options(u32=0)`
    pub async fn register(&mut self, timeout: Duration) -> Result<u32> {
        let payload = [0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
        let reply = self.exchange(CMD_REGISTER, &payload, timeout).await?;
        if reply.len() < 4 {
            return Err(CipError::Protocol("RegisterSession 应答长度不足 4 字节".into()));
        }
        self.session = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
        if self.session == 0 {
            return Err(CipError::Protocol(
                "RegisterSession 返回的会话句柄为 0（设备拒绝建立会话）".into(),
            ));
        }
        Ok(self.session)
    }

    /// UnRegisterSession：失败也不影响后续（TCP 断开设备照样回收会话）
    pub async fn unregister(&mut self, timeout: Duration) {
        if self.session == 0 {
            return;
        }
        let _ = self.exchange(CMD_UNREGISTER, &[], timeout).await;
        self.session = 0;
    }

    /// 发一条未连接显式消息，返回 CIP 回复（从 service 字节开始）
    pub async fn send_rr(&mut self, cip: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        if self.session == 0 {
            return Err(CipError::NotConnected);
        }
        // CPF：interface handle(0) + timeout(0) + item count(2)
        //      + Null Address item（type 0x0000, len 0）
        //      + Unconnected Data item（type 0x00B2, len, CIP 报文）
        let mut payload = Vec::with_capacity(cip.len() + 18);
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&2u16.to_le_bytes());
        payload.extend_from_slice(&0x0000u16.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&ITEM_UNCONNECTED_DATA.to_le_bytes());
        payload.extend_from_slice(&(cip.len() as u16).to_le_bytes());
        payload.extend_from_slice(cip);

        let reply = self.exchange(CMD_SEND_RR, &payload, timeout).await?;
        parse_rr_reply(&reply)
    }

    /// 一次完整往返：写头 + 负载，读头 + 负载
    async fn exchange(&mut self, command: u16, payload: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        self.seq = self.seq.wrapping_add(1);
        let mut frame = Vec::with_capacity(24 + payload.len());
        frame.extend_from_slice(&command.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        frame.extend_from_slice(&self.session.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes()); // status 恒 0
        frame.extend_from_slice(&self.seq.to_le_bytes()); // sender context 低 8 字节
        frame.extend_from_slice(&0u32.to_le_bytes()); // options
        frame.extend_from_slice(payload);

        tokio::time::timeout(timeout, self.stream.write_all(&frame))
            .await
            .map_err(|_| CipError::Protocol(format!("发送超时（{} 秒）", timeout.as_secs())))??;

        let mut head = [0u8; 24];
        tokio::time::timeout(timeout, self.stream.read_exact(&mut head))
            .await
            .map_err(|_| CipError::Protocol(format!("等待应答超时（{} 秒）", timeout.as_secs())))??;

        let rsp_cmd = u16::from_le_bytes([head[0], head[1]]);
        let len = u16::from_le_bytes([head[2], head[3]]) as usize;
        let status = u32::from_le_bytes([head[8], head[9], head[10], head[11]]);
        if rsp_cmd != command {
            return Err(CipError::Protocol(format!(
                "应答命令不符：期望 0x{command:04X}，实际 0x{rsp_cmd:04X}"
            )));
        }
        if status != 0 {
            return Err(CipError::Encap {
                code: status,
                text: CipError::encap_text(status),
            });
        }
        let mut body = vec![0u8; len];
        if len > 0 {
            tokio::time::timeout(timeout, self.stream.read_exact(&mut body))
                .await
                .map_err(|_| CipError::Protocol(format!("读取应答体超时（{} 秒）", timeout.as_secs())))??;
        }
        Ok(body)
    }
}

/// 从 SendRRData 应答里取出 CIP 报文
///
/// 应答 CPF 可能含多项（接口信息、超时等），按 item 遍历找 0x00B2。
fn parse_rr_reply(body: &[u8]) -> Result<Vec<u8>> {
    // CPF：interface handle(4) + timeout(2) + item count(2)，之后才是各个 item
    if body.len() < 8 {
        return Err(CipError::Protocol("SendRRData 应答过短".into()));
    }
    let mut pos = 8usize;
    let item_count = u16::from_le_bytes([body[6], body[7]]) as usize;
    for _ in 0..item_count {
        if pos + 4 > body.len() {
            return Err(CipError::Protocol("CPF item 头越界".into()));
        }
        let kind = u16::from_le_bytes([body[pos], body[pos + 1]]);
        let len = u16::from_le_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if pos + len > body.len() {
            return Err(CipError::Protocol("CPF item 数据越界".into()));
        }
        if kind == ITEM_UNCONNECTED_DATA {
            return Ok(body[pos..pos + len].to_vec());
        }
        pos += len;
    }
    Err(CipError::Protocol("CPF 应答里没有未连接数据项".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rr_reply_picks_unconnected_item() {
        // interface(4) + timeout(2) + count(2) + null item(4) + data item(4 + n)
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&ITEM_UNCONNECTED_DATA.to_le_bytes());
        body.extend_from_slice(&3u16.to_le_bytes());
        body.extend_from_slice(&[0xCC, 0x00, 0x00]);
        let cip = parse_rr_reply(&body).unwrap();
        assert_eq!(cip, vec![0xCC, 0x00, 0x00]);
    }}
