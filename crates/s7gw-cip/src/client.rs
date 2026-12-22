//! CIP 客户端：连上设备 → 读写标签 / 读写对象属性 / 浏览标签。
//!
//! ## 为什么全部走"未连接显式消息"
//!
//! 连接型（ForwardOpen + SendUnitData）吞吐更高，但要多维护一套连接 ID、看门狗、
//! 超时倍率，出问题时现场只看得到"连接断了"。网关每轮读几十个标签、一问一答就够了，
//! 所以这里只用 UCMM（Unconnected），**少一层状态就少一类故障**。
//!
//! ## 两种寻址
//!
//! - **Logix 标签**：`Read Tag(0x4C)` / `Write Tag(0x4D)`，路径里放标签名 + 可选元素段；
//! - **对象属性**：`Get Attribute Single(0x0E)` / `Set Attribute Single(0x10)`，
//!   路径里放 类/实例/属性（第三方适配器、变频器、远程 IO 常用这种）。
//!
//! ## 背板路由
//!
//! CompactLogix 这类 CPU 自带网口：直接发未连接消息即可（`route = None`）。
//! ControlLogix 机架上的 CPU 要走背板：整条消息再包一层 `Unconnected Send(0x52)`，
//! 末尾带上路由路径 `[背板端口, 槽号]`（config.ini 的机架/卡槽字段）。

use std::time::Duration;

use tokio::time::Instant;

use crate::encap::{Encap, CIP_PORT};
use crate::error::{CipError, Result};
use crate::path;
use crate::types::{self, name_of};

/// 失败重试次数：一条指令遇到"链路类"错误时，重开会话再试一次
const RETRY: u8 = 1;

/// 连接参数
#[derive(Debug, Clone)]
pub struct CipConfig {
    /// 设备 IP
    pub ip: String,
    /// 端口（默认 44818）
    pub port: u16,
    /// 背板路由 `(端口, 槽号)`；`None` = 直连 CPU 自带网口，不包 Unconnected Send
    pub route: Option<(u8, u8)>,
    /// 建链超时
    pub connect_timeout: Duration,
    /// 单条指令超时
    pub io_timeout: Duration,
}

impl CipConfig {
    /// 按 IP 构造默认参数（44818 / 5 秒 / 3 秒）
    pub fn new(ip: impl Into<String>) -> Self {
        Self {
            ip: ip.into(),
            port: CIP_PORT,
            route: None,
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(3),
        }
    }
}

/// 一个可浏览到的标签
#[derive(Debug, Clone)]
pub struct TagInfo {
    /// 标签名（可能含 `.` 层级）
    pub name: String,
    /// CIP 类型码
    pub type_code: u16,
    /// 数组维度（空 = 标量）
    pub dims: Vec<u32>,
}

impl TagInfo {
    /// 类型名
    pub fn type_name(&self) -> &'static str {
        name_of(self.type_code)
    }

    /// 元素总数（标量为 1）
    pub fn elements(&self) -> u32 {
        self.dims.iter().copied().product::<u32>().max(1)
    }
}

/// 客户端
pub struct CipClient {
    cfg: CipConfig,
    enc: Option<Encap>,
}

impl CipClient {
    /// 构造（不连接）
    pub fn new(cfg: CipConfig) -> Self {
        Self { cfg, enc: None }
    }

    /// 连接参数
    pub fn config(&self) -> &CipConfig {
        &self.cfg
    }

    /// 是否已有会话
    pub fn is_connected(&self) -> bool {
        self.enc.is_some()
    }

    /// 建立连接 + 注册会话
    pub async fn connect(&mut self) -> Result<()> {
        if self.enc.is_some() {
            return Ok(());
        }
        let mut enc = Encap::connect(&self.cfg.ip, self.cfg.port, self.cfg.connect_timeout).await?;
        enc.register(self.cfg.io_timeout).await?;
        self.enc = Some(enc);
        Ok(())
    }

    /// 注销会话 + 断开（失败不报错：本来就要断了）
    pub async fn disconnect(&mut self) {
        if let Some(mut enc) = self.enc.take() {
            enc.unregister(self.cfg.io_timeout).await;
        }
    }

    /// 发一条 CIP 消息（按需包 Unconnected Send），返回回复的正文
    ///
    /// 链路类错误会**重开一次会话再试**：现场最常见的是设备侧超时回收了会话，
    /// 而 TCP 看着还在，此时不重注册就会一直报"会话句柄无效"。
    async fn request(&mut self, cip: &[u8]) -> Result<Vec<u8>> {
        let mut attempt = 0u8;
        loop {
            match self.request_once(cip).await {
                Ok(reply) => return Ok(reply),
                Err(e) if e.is_connection() && attempt < RETRY => {
                    attempt += 1;
                    tracing::warn!("[{ip}] CIP 链路错误，重开会话后重试: {e}", ip = self.cfg.ip);
                    self.disconnect().await;
                    self.connect().await?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn request_once(&mut self, cip: &[u8]) -> Result<Vec<u8>> {
        if self.enc.is_none() {
            self.connect().await?;
        }
        let framed = match self.cfg.route {
            Some((port, slot)) => unconnected_send(cip, port, slot),
            None => cip.to_vec(),
        };
        let timeout = self.cfg.io_timeout;
        let reply = self
            .enc
            .as_mut()
            .ok_or(CipError::NotConnected)?
            .send_rr(&framed, timeout)
            .await?;
        parse_reply(&reply)
    }

    // ---------------- 标签 ----------------

    /// 读标签（`count` 个元素），返回 `(设备类型码, 数据)`
    ///
    /// `tag` 支持 `Program:Main.Speed` 这种层级名，`index` 是数组下标（0 = 标量/首元素）。
    pub async fn read_tag(&mut self, tag: &str, index: u32, count: u16) -> Result<(u16, Vec<u8>)> {
        let mut p = path::symbolic(tag)?;
        path::push_index(&mut p, index);
        let mut msg = Vec::with_capacity(p.len() + 4);
        msg.push(0x4C); // Read Tag
        msg.push(path::words(&p));
        msg.extend_from_slice(&p);
        msg.extend_from_slice(&count.to_le_bytes());
        let data = self.request(&msg).await?;
        if data.len() < 2 {
            return Err(CipError::Protocol("Read Tag 回复缺少类型码".into()));
        }
        let code = u16::from_le_bytes([data[0], data[1]]);
        Ok((code, data[2..].to_vec()))
    }

    /// 写标签（按点表类型编码），成功返回写入的字节长度
    pub async fn write_tag(
        &mut self,
        tag: &str,
        index: u32,
        dtype: s7gw_core::DataType,
        value: &s7gw_core::Value,
    ) -> Result<usize> {
        let (code, bytes) = types::encode_value(dtype, value)?;
        let mut p = path::symbolic(tag)?;
        path::push_index(&mut p, index);
        let mut msg = Vec::with_capacity(p.len() + 8 + bytes.len());
        msg.push(0x4D); // Write Tag
        msg.push(path::words(&p));
        msg.extend_from_slice(&p);
        msg.extend_from_slice(&code.to_le_bytes());
        msg.extend_from_slice(&1u16.to_le_bytes()); // 写 1 个元素
        msg.extend_from_slice(&bytes);
        self.request(&msg).await?;
        Ok(bytes.len())
    }

    // ---------------- 对象属性（非 PLC 设备） ----------------

    /// Get Attribute Single → 原始字节
    pub async fn read_attribute(&mut self, class: u32, instance: u32, attribute: u32) -> Result<Vec<u8>> {
        let p = path::object_path(class, instance, attribute);
        let mut msg = Vec::with_capacity(p.len() + 2);
        msg.push(0x0E);
        msg.push(path::words(&p));
        msg.extend_from_slice(&p);
        self.request(&msg).await
    }

    /// Set Attribute Single ← 原始字节
    pub async fn write_attribute(
        &mut self,
        class: u32,
        instance: u32,
        attribute: u32,
        data: &[u8],
    ) -> Result<()> {
        let p = path::object_path(class, instance, attribute);
        let mut msg = Vec::with_capacity(p.len() + 2 + data.len());
        msg.push(0x10);
        msg.push(path::words(&p));
        msg.extend_from_slice(&p);
        msg.extend_from_slice(data);
        self.request(&msg).await?;
        Ok(())
    }

    // ---------------- 标签浏览（仅 PLC 设备） ----------------

    /// 浏览设备里的标签表
    ///
    /// 两步走（Logix Symbol Object，类 0x6B 实例 1）：
    /// 1. `Get Attribute List(0x03)` 读属性 2 → 拿到全部标签实例号；
    /// 2. `Get Instance Attribute List(0x55)` 按实例号批量取 名称/类型/维度。
    ///
    /// 非 PLC 的 EtherNet/IP 设备通常没有 0x6B 对象，会返回"服务不支持"，
    /// 这时应在点表里直接写预置标签名，不要依赖浏览。
    pub async fn list_tags(&mut self) -> Result<Vec<TagInfo>> {
        let class = 0x6Bu32;
        let instance = 1u32;
        // ---- 1) 实例号列表 ----
        let p = path::object_path(class, instance, 2);
        let mut msg = vec![0x03u8, path::words(&p)];
        msg.extend_from_slice(&p);
        msg.extend_from_slice(&1u16.to_le_bytes()); // 取 1 个属性
        msg.extend_from_slice(&2u16.to_le_bytes()); // 属性 2 = 实例 ID 列表
        let data = self.request(&msg).await?;
        if data.len() < 2 {
            return Err(CipError::Protocol("属性列表回复过短".into()));
        }
        let n = u16::from_le_bytes([data[0], data[1]]) as usize;
        let mut ids = Vec::with_capacity(n);
        for i in 0..n {
            let off = 2 + i * 4;
            if off + 4 > data.len() {
                break;
            }
            ids.push(u32::from_le_bytes([
                data[off],
                data[off + 1],
                data[off + 2],
                data[off + 3],
            ]));
        }
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        // ---- 2) 分批读名称/类型/维度 ----
        // 每批 16 个：应答里要装下所有标签名，批太大容易被设备按"回复数据过大"拒绝
        let mut out = Vec::new();
        for chunk in ids.chunks(16) {
            let p = path::object_path(class, instance, 0);
            let mut msg = vec![0x55u8, path::words(&p)];
            msg.extend_from_slice(&p);
            msg.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            for id in chunk {
                msg.extend_from_slice(&id.to_le_bytes());
            }
            msg.extend_from_slice(&3u16.to_le_bytes()); // 3 个属性
            for a in [1u16, 2, 3] {
                msg.extend_from_slice(&a.to_le_bytes());
            }
            let data = self.request(&msg).await?;
            out.extend(parse_tag_list(&data, chunk.len())?);
        }
        // 只保留本网关认得的数值/布尔标签（结构体、STRING 等暂时不支持）
        out.retain(|t| types::size_of(t.type_code).is_some());
        Ok(out)
    }
}

/// 解析 `Get Instance Attribute List` 的回复
///
/// 布局：实例数(u16) + 实例号(u32×n) + 属性数(u16) + 属性号(u16×m) + 每个实例每个属性：
/// `属性号(u16) 状态(u16) 值`。值的长度按属性号推断（1=名称、2=类型、3=维度）。
fn parse_tag_list(buf: &[u8], expect: usize) -> Result<Vec<TagInfo>> {
    let short = |what: &str| CipError::Protocol(format!("标签列表回复异常：{what}"));
    if buf.len() < 2 {
        return Err(short("过短"));
    }
    let n = u16::from_le_bytes([buf[0], buf[1]]) as usize;
    let mut pos = 2 + n * 4;
    if pos + 2 > buf.len() {
        return Err(short("实例号区越界"));
    }
    let m = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
    pos += 2 + m * 2;
    let mut out = Vec::with_capacity(n.min(expect));
    for _ in 0..n {
        let mut name = String::new();
        let mut code = 0u16;
        let mut dims: Vec<u32> = Vec::new();
        for _ in 0..m {
            if pos + 4 > buf.len() {
                return Err(short("属性头越界"));
            }
            let attr = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
            let status = u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]);
            pos += 4;
            if status != 0 {
                // 该属性读失败：跳过它的值（长度未知，只能整体放弃这一批）
                return Err(CipError::Protocol(format!(
                    "标签列表里属性 {attr} 状态 0x{status:04X}"
                )));
            }
            match attr {
                1 => {
                    // 名称：u16 长度 + 字符（奇数长度补 1 字节）
                    if pos + 2 > buf.len() {
                        return Err(short("名称长度越界"));
                    }
                    let len = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
                    pos += 2;
                    if pos + len > buf.len() {
                        return Err(short("名称越界"));
                    }
                    name = String::from_utf8_lossy(&buf[pos..pos + len]).into_owned();
                    pos += len + (len % 2);
                }
                2 => {
                    if pos + 2 > buf.len() {
                        return Err(short("类型越界"));
                    }
                    code = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
                    pos += 2;
                }
                3 => {
                    if pos + 2 > buf.len() {
                        return Err(short("维度越界"));
                    }
                    let d = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
                    pos += 2;
                    for _ in 0..d {
                        if pos + 4 > buf.len() {
                            return Err(short("维度值越界"));
                        }
                        dims.push(u32::from_le_bytes([
                            buf[pos],
                            buf[pos + 1],
                            buf[pos + 2],
                            buf[pos + 3],
                        ]));
                        pos += 4;
                    }
                }
                _ => {
                    return Err(short("出现未请求的属性"));
                }
            }
        }
        if !name.is_empty() {
            out.push(TagInfo {
                name,
                type_code: code,
                dims,
            });
        }
    }
    Ok(out)
}

/// 把一条 CIP 消息包成 Unconnected Send（走背板）
///
/// 报文：`52 [路径字数=2] 20 06 24 01 | PADD=0 | 超时 tick | 内嵌长度 | 内嵌消息 | 路由字数 | 路由`
///
/// 路由路径是 `[背板端口, 槽号]`：ControlLogix 的背板是端口 1，槽号就是 CPU 所在槽。
fn unconnected_send(cip: &[u8], port: u8, slot: u8) -> Vec<u8> {
    let route = [port, slot];
    let mut m = Vec::with_capacity(cip.len() + 16);
    m.push(0x52);
    m.push(0x02); // 请求路径 2 个字：20 06 24 01（类 6 实例 1 = 消息路由对象）
    m.extend_from_slice(&[0x20, 0x06, 0x24, 0x01]);
    m.push(0x00); // PADD，固定 0
    m.push(0x0A); // 超时 tick（十进制的 10；现场实测 3 秒 IO 超时够用）
    m.extend_from_slice(&(cip.len() as u16).to_le_bytes());
    m.extend_from_slice(cip);
    m.push((route.len() / 2) as u8); // 路由路径字数
    m.extend_from_slice(&route);
    m
}

/// 解析 CIP 回复头：service / 通用状态 / 扩展状态，返回正文
fn parse_reply(buf: &[u8]) -> Result<Vec<u8>> {
    if buf.len() < 4 {
        return Err(CipError::Protocol("CIP 回复过短（不足 4 字节）".into()));
    }
    let status = buf[2];
    let ext_words = buf[3] as usize;
    let ext_end = 4 + ext_words * 2;
    if buf.len() < ext_end {
        return Err(CipError::Protocol("CIP 回复扩展状态区越界".into()));
    }
    let ext: Vec<u16> = (0..ext_words)
        .map(|i| u16::from_le_bytes([buf[4 + i * 2], buf[5 + i * 2]]))
        .collect();
    if status != 0 {
        // 有扩展状态时优先报扩展状态：Logix 的"标签不存在 / 元素越界"都在这里，
        // 只报 0x1E/0xFF 之类的通用码现场根本不知道该改什么
        if let Some(code) = ext.first().copied() {
            return Err(CipError::ExtStatus {
                code,
                text: ext_text(code),
            });
        }
        return Err(CipError::Status {
            code: status,
            text: CipError::status_text(status),
        });
    }
    Ok(buf[ext_end..].to_vec())
}

/// Logix 常见扩展状态的中文说明
fn ext_text(code: u16) -> String {
    let s = match code {
        0x0100 => "连接失败（设备拒绝建立连接）",
        0x0106 => "连接超时",
        0x0107 => "连接已丢失",
        0x0203 => "连接忙",
        0x0204 => "连接数已满",
        0x0205 => "会话不匹配",
        0x0206 => "会话未注册",
        0x2002 => "参数不支持",
        0x2101 => "地址越界",
        0x2102 => "数据类型不匹配",
        0x2104 => "标签不存在",
        0x2105 => "元素数量越界（数组长度不够或下标太大）",
        0x2106 => "无法写只读标签",
        0x2107 => "标签不存在或不可访问",
        0x2108 => "参数错误（标签路径写法不对）",
        0x0000 => "未提供详细信息",
        _ => "",
    };
    if s.is_empty() {
        format!("扩展状态 0x{code:04X}（未收录，请对照设备手册）")
    } else {
        s.to_string()
    }
}

/// 一条指令的耗时（供采集统计用）
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// 起始时刻
    pub start: Instant,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_parses_extended_status() {
        // service|0x80, reserved, status=0x1E, ext size=1 word, ext=0x2107
        let buf = [0xD9u8, 0x00, 0x1E, 0x01, 0x07, 0x21];
        let e = parse_reply(&buf).unwrap_err();
        match e {
            CipError::ExtStatus { code, .. } => assert_eq!(code, 0x2107),
            other => panic!("期望扩展状态，实际 {other:?}"),
        }
    }

    #[test]
    fn reply_returns_body_on_success() {
        let buf = [0xCCu8, 0x00, 0x00, 0x00, 0xC4, 0x00, 0x05];
        assert_eq!(parse_reply(&buf).unwrap(), vec![0xC4, 0x00, 0x05]);
    }

    #[test]
    fn unconnected_send_layout() {
        let m = unconnected_send(&[0x4C, 0x02, 0x91, 0x01, b'A', 0x00, 0x01, 0x00], 1, 2);
        assert_eq!(m[0], 0x52);
        assert_eq!(m[1], 0x02);
        assert_eq!(&m[2..6], &[0x20, 0x06, 0x24, 0x01]);
        assert_eq!(m[6], 0x00);
        let len = u16::from_le_bytes([m[8], m[9]]) as usize;
        assert_eq!(len, 8);
        // 末尾：路由字数 1 + [端口 1, 槽 2]
        assert_eq!(&m[m.len() - 3..], &[0x01, 0x01, 0x02]);
    }
}
