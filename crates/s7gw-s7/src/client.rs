//! S7 客户端：连接（含 TSAP 自动回退）、按区间读写（自动按 PDU 分片）、断线重连。
//!
//! ## 与 snap7 的对应关系
//!
//! | 原版（python-snap7） | 本实现 |
//! |----------------------|--------|
//! | `client.connect(ip, rack, slot)` | [`S7Client::connect`]，额外带 TSAP 候选回退 |
//! | `client.db_read(db, start, size)` | [`S7Client::read_area`]`(Area::Db(db), start, size)` |
//! | `client.mb_read / eb_read / ab_read` | `read_area(Merker / Input / Output, ...)` |
//! | `client.db_write / mb_write / ...` | [`S7Client::write_area`] |
//! | snap7 内部按 PDU 自动分包 | 本实现显式分片（[`S7Client::max_read_len`]） |
//!
//! ## 分片长度为什么取 `PDU - 32`
//!
//! 一条读应答的真实占用 = 10(头) + 14(参数) + 6(数据段头) + 数据；
//! 要保证整条 PDU ≤ 协商值，数据最多 `PDU - 30`。snap7 用的是 `PDU - 18`（略超但仍被多数
//! PLC 容忍），这里取 **`PDU - 32`**，牺牲几次请求换取 100% 不越界的确定性——
//! 现场"偶发读失败"很多就是踩了 PDU 边界的坑。

use std::time::Duration;

use tokio::net::TcpStream;
use tracing::{debug, warn};

use s7gw_core::{Area, Block, BlockData};

use crate::error::{Result, S7Error};
use crate::{cotp, hexdump, pdu, tpkt};

/// 连接参数
#[derive(Debug, Clone)]
pub struct S7Config {
    /// PLC IP
    pub ip: String,
    /// 端口（默认 102）
    pub port: u16,
    /// 机架号
    pub rack: u8,
    /// 卡槽号
    pub slot: u8,
    /// TCP 连接超时
    pub connect_timeout: Duration,
    /// 单次报文收发超时
    pub io_timeout: Duration,
    /// 是否打印收发报文（十六进制），现场抓包级排查用
    pub trace: bool,
    /// 请求的 PDU 长度（PLC 会按自身能力下调）
    pub requested_pdu: u16,
}

impl Default for S7Config {
    fn default() -> Self {
        Self {
            ip: "127.0.0.1".to_string(),
            port: s7gw_core::consts::S7_PORT,
            rack: 0,
            slot: 0,
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(3),
            trace: false,
            requested_pdu: 960,
        }
    }
}

impl S7Config {
    /// 便捷构造
    pub fn new(ip: impl Into<String>, rack: u8, slot: u8) -> Self {
        Self {
            ip: ip.into(),
            rack,
            slot,
            ..Default::default()
        }
    }
}

/// TSAP 候选列表：先用配置值，再依次回退到常见组合
///
/// 现场经验：1200/1500 多数吃 `(0,1)`，200SMART 吃 `(0,1)` 或 `(0,0)`，
/// 300/400 吃 `(0,2)`。与其让人猜，不如自动试一圈——失败也没副作用。
pub fn tsap_candidates(rack: u8, slot: u8) -> Vec<(u8, u8)> {
    let mut list = vec![(rack, slot)];
    for cand in [(0u8, 1u8), (0, 2), (0, 0), (1, 0)] {
        if !list.contains(&cand) {
            list.push(cand);
        }
    }
    list
}

/// S7 客户端
pub struct S7Client {
    cfg: S7Config,
    stream: Option<TcpStream>,
    /// 协商到的 PDU 长度
    pdu_len: usize,
    /// PDU 引用计数（1~255 循环）
    pdu_ref: u8,
    /// 实际连上的 (rack, slot)
    tsap_used: Option<(u8, u8)>,
    /// 累计发出的读请求数（观察分片是否异常）
    read_requests: usize,
}

impl S7Client {
    /// 新建（不连接）
    pub fn new(cfg: S7Config) -> Self {
        Self {
            cfg,
            stream: None,
            pdu_len: 240,
            pdu_ref: 0,
            tsap_used: None,
            read_requests: 0,
        }
    }

    /// 配置引用
    pub fn config(&self) -> &S7Config {
        &self.cfg
    }

    /// 是否已连接
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// 协商到的 PDU 长度
    pub fn pdu_len(&self) -> usize {
        self.pdu_len
    }

    /// 实际使用的 (机架, 卡槽)
    pub fn tsap_used(&self) -> Option<(u8, u8)> {
        self.tsap_used
    }

    /// 累计读请求数
    pub fn read_requests(&self) -> usize {
        self.read_requests
    }

    /// 重置读请求计数（每轮采集开始时调用）
    pub fn reset_read_requests(&mut self) {
        self.read_requests = 0;
    }

    /// 单次读的最大数据字节数
    pub fn max_read_len(&self) -> usize {
        self.pdu_len.saturating_sub(32).max(1)
    }

    /// 单次写的最大数据字节数
    pub fn max_write_len(&self) -> usize {
        self.pdu_len.saturating_sub(32).max(1)
    }

    /// 建立连接：TCP → COTP CR/CC → Setup Communication
    ///
    /// 失败时会自动尝试其它 TSAP 组合，全部失败才返回最后一个错误。
    pub async fn connect(&mut self) -> Result<()> {
        self.stream = None;
        let mut last: Option<S7Error> = None;
        for (rack, slot) in tsap_candidates(self.cfg.rack, self.cfg.slot) {
            match self.try_connect(rack, slot).await {
                Ok(()) => {
                    self.tsap_used = Some((rack, slot));
                    debug!(
                        "PLC {} 连接成功（rack={rack}, slot={slot}, PDU={}）",
                        self.cfg.ip, self.pdu_len
                    );
                    return Ok(());
                }
                Err(err) => {
                    debug!("PLC {} 用 (rack={rack}, slot={slot}) 连接失败: {err}", self.cfg.ip);
                    last = Some(err);
                }
            }
        }
        self.stream = None;
        Err(last.unwrap_or_else(|| S7Error::Protocol("没有可用的 TSAP 候选".to_string())))
    }

    /// 主动断开
    pub async fn disconnect(&mut self) {
        self.stream = None;
    }

    /// 读一个连续区间，自动按 PDU 分片
    ///
    /// `len` 可以远大于 PDU（例如 2000 字节的 DB 块），内部分成若干次请求。
    pub async fn read_area(&mut self, area: Area, byte: u32, len: u32) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let max = self.max_read_len() as u32;
        let mut out = Vec::with_capacity(len as usize);
        let mut offset = 0u32;

        while offset < len {
            let chunk = (len - offset).min(max) as u16;
            let spec = pdu::VarSpec::new(area, byte + offset, chunk)?;
            let pdu_ref = self.next_ref();
            let body = pdu::build_read(pdu_ref, &[spec]);
            let resp = self.exchange(pdu_ref, &body).await?;
            self.read_requests += 1;

            let mut results = pdu::parse_read(&resp, 1)?;
            match results.pop() {
                Some(Ok(bytes)) => {
                    if bytes.len() < chunk as usize {
                        return Err(S7Error::Protocol(format!(
                            "PLC 返回数据不足: 期望 {chunk} 字节，实际 {}",
                            bytes.len()
                        )));
                    }
                    out.extend_from_slice(&bytes[..chunk as usize]);
                }
                Some(Err(e)) => return Err(e),
                None => return Err(S7Error::Protocol("读应答缺少结果项".to_string())),
            }
            offset += chunk as u32;
        }
        Ok(out)
    }

    /// 写一个连续区间，自动按 PDU 分片
    pub async fn write_area(&mut self, area: Area, byte: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if !area.writable() {
            return Err(S7Error::Address(format!(
                "{area} 为输入区，PLC 每次扫描都会刷新，无法写入"
            )));
        }
        let max = self.max_write_len();
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + max).min(data.len());
            let chunk = &data[offset..end];
            let spec = pdu::VarSpec::new(area, byte + offset as u32, chunk.len() as u16)?;
            let pdu_ref = self.next_ref();
            let body = pdu::build_write(pdu_ref, &[(spec, chunk.to_vec())])?;
            let resp = self.exchange(pdu_ref, &body).await?;
            let mut results = pdu::parse_write(&resp, 1)?;
            match results.pop() {
                Some(Ok(())) => {}
                Some(Err(e)) => return Err(e),
                None => return Err(S7Error::Protocol("写应答缺少结果项".to_string())),
            }
            offset = end;
        }
        Ok(())
    }

    /// 一轮采集：把所有合并块读回来
    ///
    /// 任何一个块失败都会返回错误（由采集层决定"重连"还是"跳过"）。
    pub async fn read_blocks(&mut self, blocks: &[Block]) -> Result<Vec<BlockData>> {
        let mut out = Vec::with_capacity(blocks.len());
        for b in blocks {
            let bytes = self.read_area(b.area, b.start, b.len).await?;
            out.push(BlockData::new(b.area, b.start, bytes));
        }
        Ok(out)
    }

    // ------------------------- 内部实现 -------------------------

    fn next_ref(&mut self) -> u8 {
        self.pdu_ref = self.pdu_ref.wrapping_add(1);
        if self.pdu_ref == 0 {
            self.pdu_ref = 1;
        }
        self.pdu_ref
    }

    /// 建连 + 协商（不含保存到 self 之外的状态）
    async fn try_connect(&mut self, rack: u8, slot: u8) -> Result<()> {
        let addr = format!("{}:{}", self.cfg.ip, self.cfg.port);
        let mut stream = tokio::time::timeout(self.cfg.connect_timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| {
                S7Error::ConnectTimeout(self.cfg.connect_timeout, format!("TCP 连接 {addr} 超时"))
            })??;
        // 工业现场小报文多，禁用 Nagle 才能保证"一问一答"的时延
        let _ = stream.set_nodelay(true);

        // ---- 1) COTP 连接请求 / 确认 ----
        let cr = tpkt::encode(&cotp::build_connection_request(rack, slot));
        if self.cfg.trace {
            debug!("\n{}", hexdump("TX(CR)", &cr));
        }
        tokio::time::timeout(self.cfg.io_timeout, tokio::io::AsyncWriteExt::write_all(&mut stream, &cr))
            .await
            .map_err(|_| S7Error::Timeout(self.cfg.io_timeout, "发送 COTP CR 超时".to_string()))??;

        let cc = tokio::time::timeout(self.cfg.io_timeout, tpkt::read_frame(&mut stream))
            .await
            .map_err(|_| {
                S7Error::ConnectTimeout(self.cfg.connect_timeout, "等待 COTP CC 超时".to_string())
            })??;
        if self.cfg.trace {
            debug!("\n{}", hexdump("RX(CC)", &cc));
        }
        let tsap = cotp::parse_connection_confirm(&cc)?;
        debug!(
            "COTP 连接确认: 目标 TSAP=0x{:02x}{:02x}",
            tsap.0, tsap.1
        );

        // ---- 2) Setup Communication ----
        self.stream = Some(stream);
        let body = pdu::build_setup_communication(1, self.cfg.requested_pdu);
        let resp = self.exchange(1, &body).await?;
        let (pdu_len, amq_caller, amq_callee) = pdu::parse_setup_communication(&resp)?;
        self.pdu_len = pdu_len as usize;
        self.pdu_ref = 1;
        if self.pdu_len < 120 {
            warn!(
                "PLC {} 协商出的 PDU 只有 {} 字节，读取效率会明显下降",
                self.cfg.ip, self.pdu_len
            );
        }
        debug!(
            "PDU 长度 {}，MaxAmqCaller={amq_caller}，MaxAmqCallee={amq_callee}",
            self.pdu_len
        );
        Ok(())
    }

    /// 发送一条请求并校验应答头（PDU 引用 + ROSCTR）
    async fn exchange(&mut self, pdu_ref: u8, body: &[u8]) -> Result<Vec<u8>> {
        let timeout = self.cfg.io_timeout;
        let trace = self.cfg.trace;
        // 取出连接：任何收发错误都会让这条 TCP 连接作废（错误路径直接 drop），
        // 上层看到 is_connection_error 后重连即可，不会带着"半条报文"继续跑。
        let mut stream = self.stream.take().ok_or(S7Error::NotConnected)?;

        let frame = tpkt::encode(&cotp::build_data(body));
        if trace {
            debug!("\n{}", hexdump("TX(PDU)", &frame));
        }

        let io_result: Result<Vec<u8>> = async {
            tokio::time::timeout(
                timeout,
                tokio::io::AsyncWriteExt::write_all(&mut stream, &frame),
            )
            .await
            .map_err(|_| S7Error::Timeout(timeout, "发送请求超时".to_string()))??;

            let payload = tokio::time::timeout(timeout, tpkt::read_frame(&mut stream))
                .await
                .map_err(|_| S7Error::Timeout(timeout, "等待 PLC 应答超时".to_string()))??;

            if trace {
                debug!("\n{}", hexdump("RX(PDU)", &payload));
            }
            Ok(cotp::strip_data(&payload)?.to_vec())
        }
        .await;

        let s7 = match io_result {
            Ok(v) => {
                self.stream = Some(stream);
                v
            }
            Err(e) => return Err(e),
        };

        let hdr = pdu::parse_header(&s7)?;
        if hdr.rosctr != pdu::ROSCTR_ACK_DATA {
            return Err(S7Error::Protocol(format!(
                "应答 ROSCTR 异常: 0x{:02x}（期望 0x03）",
                hdr.rosctr
            )));
        }
        if hdr.pdu_ref != pdu_ref {
            return Err(S7Error::Protocol(format!(
                "PDU 引用不匹配: 发出 {pdu_ref}，收到 {}（报文可能错位）",
                hdr.pdu_ref
            )));
        }
        Ok(s7)
    }
}
