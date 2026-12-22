//! MC 协议 TCP 客户端（3E 帧，二进制）。
//!
//! 只做"连接 + 一问一答"，与 `s7gw-s7` / `s7gw-cip` 的定位一致：
//! **点位换算、块合并、上报、归档都在上层复用**。
//!
//! ## 为什么不用 UDP
//!
//! 三菱以太网模块同时支持 TCP 与 UDP。TCP 在网关这种"几十毫秒一轮、长期运行"的场景更省心：
//! 不用自己做丢包重传，PLC 侧也不会因为 UDP 端口会话过期莫名其妙断掉。代价是每条请求
//! 多一个来回的 ACK，可以忽略。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use s7gw_core::McKind;

use crate::error::{McError, Result};
use crate::frame::{
    build_request, element_body, frame_total_len, McHeader, CMD_BATCH_READ, CMD_BATCH_WRITE,
    MAX_WORDS_PER_REQ, MC_PORT, SUB_WORD,
};
use crate::plan::McDataOrder;

/// MC 连接参数
#[derive(Debug, Clone)]
pub struct McConfig {
    /// PLC IP（可以写成 `192.168.1.10:5008` 指定端口）
    pub ip: String,
    /// TCP 端口
    pub port: u16,
    /// 3E 帧头部站信息
    pub header: McHeader,
    /// 建连超时
    pub connect_timeout: Duration,
    /// 单条请求等待应答的超时
    pub io_timeout: Duration,
    /// v0.11.1：数据区字节序方案（现场型号/网关不同，显示不对时改 `MC字节序`）
    pub order: McDataOrder,
}

impl McConfig {
    /// 由 `ip`（可带 `:port`）生成默认配置
    pub fn new(ip: impl Into<String>) -> Self {
        let raw: String = ip.into();
        let (host, port) = split_host_port(&raw);
        Self {
            ip: host,
            port,
            header: McHeader::default(),
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(3),
            order: McDataOrder::default(),
        }
    }
}

/// 拆 `ip:port`；没写端口就用默认 5007
pub fn split_host_port(raw: &str) -> (String, u16) {
    let t = raw.trim();
    // IPv6 的 `[::1]:5007` 这里不处理——工业现场全是 IPv4
    match t.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => match p.parse::<u16>() {
            Ok(port) => (h.to_string(), port),
            Err(_) => (t.to_string(), MC_PORT),
        },
        _ => (t.to_string(), MC_PORT),
    }
}

/// MC 客户端
pub struct McClient {
    cfg: McConfig,
    stream: Option<TcpStream>,
    /// 复用读缓冲（每轮都新建 Vec 会在长跑时产生大量小分配）
    buf: Vec<u8>,
}

impl McClient {
    /// 新建（不连接）
    pub fn new(cfg: McConfig) -> Self {
        Self {
            cfg,
            stream: None,
            buf: Vec::with_capacity(2048),
        }
    }

    /// 当前配置
    pub fn config(&self) -> &McConfig {
        &self.cfg
    }

    /// 是否已连接
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// 建立 TCP 连接（MC 协议没有"注册会话"这一步，连上就能发帧）
    pub async fn connect(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }
        let addr = format!("{}:{}", self.cfg.ip, self.cfg.port);
        let s = tokio::time::timeout(self.cfg.connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| {
                McError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("连接 {addr} 超时（{} 秒）", self.cfg.connect_timeout.as_secs()),
                ))
            })??;
        // 关掉 Nagle：每轮几十条小帧，攒包会让周期抖动
        let _ = s.set_nodelay(true);
        self.stream = Some(s);
        Ok(())
    }

    /// 断开连接
    pub async fn disconnect(&mut self) {
        if let Some(mut s) = self.stream.take() {
            let _ = s.shutdown().await;
        }
    }

    /// 发一条请求并取回"结束代码之后"的数据
    async fn request(&mut self, cmd: u16, body: &[u8]) -> Result<Vec<u8>> {
        let stream = self.stream.as_mut().ok_or(McError::NotConnected)?;
        let frame = build_request(&self.cfg.header, cmd, SUB_WORD, body);

        let io_timeout = self.cfg.io_timeout;
        let buf = &mut self.buf;
        let fut = async {
            stream.write_all(&frame).await?;
            // 先读固定 9 字节前缀（副标题头 + 站信息 + 数据长度）
            let mut head = [0u8; 9];
            stream.read_exact(&mut head).await?;
            let total = frame_total_len(&head).ok_or_else(|| {
                McError::Protocol("响应头不足 9 字节".to_string())
            })?;
            if total < 11 || total > 9 + 2 + 2 * (MAX_WORDS_PER_REQ as usize + 8) {
                // 上限留一点余量给写请求回显；离谱的长度说明对端不是 MC 或流已错位
                return Err(McError::Protocol(format!("响应数据长度异常: {}", total - 9)));
            }
            buf.clear();
            buf.extend_from_slice(&head);
            let mut rest = vec![0u8; total - 9];
            stream.read_exact(&mut rest).await?;
            buf.extend_from_slice(&rest);
            Ok::<(), McError>(())
        };

        match tokio::time::timeout(io_timeout, fut).await {
            Ok(Ok(())) => Ok(crate::frame::parse_response(&self.buf)?.to_vec()),
            Ok(Err(e)) => {
                // 读写出错说明 TCP 流已经不可用，直接丢掉句柄让上层重连
                self.stream = None;
                Err(e)
            }
            Err(_) => {
                // 超时同样视作链路不可用：这一帧的应答可能还在路上，留着会错位
                self.stream = None;
                Err(McError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("等待 MC 应答超时（{} 秒）", io_timeout.as_secs()),
                )))
            }
        }
    }

    /// 批量读（字单位）：返回 `count * 2` 字节，每字大端
    ///
    /// `count` 是**字数**。位软元件按 16 点/字折算，起始地址用位号。
    /// 超过 960 字会自动分片（正常调用走 `plan_reads()` 就不会超过）。
    pub async fn read_words(&mut self, kind: McKind, start: u32, count: u32) -> Result<Vec<u8>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if count <= MAX_WORDS_PER_REQ {
            let body = element_body(start, kind.code(), count as u16);
            return self.request(CMD_BATCH_READ, &body).await;
        }
        let mut out = Vec::with_capacity(count as usize * 2);
        let mut done = 0u32;
        // 位软元件的"起始地址"是位号：每多读 1 字就要往后走 16 个位号
        let addr_step = if kind.is_bit() { 16 } else { 1 };
        while done < count {
            let n = (count - done).min(MAX_WORDS_PER_REQ);
            let body = element_body(start + done * addr_step, kind.code(), n as u16);
            out.extend_from_slice(&self.request(CMD_BATCH_READ, &body).await?);
            done += n;
        }
        Ok(out)
    }

    /// 批量写（字单位）
    ///
    /// `words` 是**字的字节序列**（每字 2 字节大端），长度必须是偶数。
    pub async fn write_words(&mut self, kind: McKind, start: u32, words: &[u8]) -> Result<()> {
        if words.is_empty() {
            return Ok(());
        }
        if words.len() % 2 != 0 {
            return Err(McError::Protocol(format!(
                "写入数据长度必须是偶数（整字），实际 {} 字节",
                words.len()
            )));
        }
        let count = (words.len() / 2) as u32;
        if count > MAX_WORDS_PER_REQ {
            return Err(McError::Protocol(format!(
                "单次写入 {count} 字超出上限 {MAX_WORDS_PER_REQ} 字"
            )));
        }
        let mut body = element_body(start, kind.code(), count as u16);
        body.extend_from_slice(words);
        self.request(CMD_BATCH_WRITE, &body).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_port_defaults_and_override() {
        assert_eq!(split_host_port("192.168.1.10"), ("192.168.1.10".into(), 5007));
        assert_eq!(
            split_host_port("192.168.1.10:5562"),
            ("192.168.1.10".into(), 5562)
        );
        // 端口写错不该把整条地址当端口
        assert_eq!(split_host_port("192.168.1.10:abc"), ("192.168.1.10:abc".into(), 5007));
    }

    #[test]
    fn config_keeps_header_defaults() {
        let c = McConfig::new("10.1.1.5");
        assert_eq!(c.port, 5007);
        assert_eq!(c.header.pc, 0xFF);
        assert_eq!(c.header.io, 0x03FF);
    }
}
