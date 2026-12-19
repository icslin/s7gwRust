//! 远程设备操作台（RemoteHub）：让**一台网关**去操作**另一台网关**
//!
//! ## 为什么需要它
//!
//! 现场拓扑几乎总是这样：边缘网关只出不进（运营商 NAT、5G、客户网络不给开端口），
//! 所以"远程看文件、传文件、改配置"只能走**网关自己已经连着的 MQTT**。
//!
//! 但直接在云上跑一个脚本，运维得记每台设备的主题、还得装 Python。
//! 本模块让**本地那台网关**充当"操作台"：
//!
//! ```text
//! 浏览器 ─────▶ 本地网关 :5008/remote        （现有 Web 管理页面，新增一页）
//!                     │
//!                     │  RemoteHub（独立一条 MQTT 连接，client_id 加 -ops 后缀）
//!                     ▼
//!               broker ──▶ <订阅主题>/<设备ID>/cmd    {"id":"..","cmd":"ls","path":".","auth":".."}
//!               broker ◀── <订阅主题>/<设备ID>/resp   {"id":"..","ok":true,"data":{..}}
//! ```
//!
//! ## 主题为什么按设备 ID 分层（而不是"每台机器随便配一个主题"）
//!
//! 因为 **broker 的 ACL 只能按主题前缀授权**。`/sys/dev/pub/PC-01/#` 可以只授权给
//! PC-01 那台设备，换成"每台随便配"就退化成一条 ACL 管所有设备——一台被拿下等于全部被拿下。
//!
//! 设备 ID 默认取主机名，一般不用配；两台机器同名时才需要手工在 `config.ini` 里写 `设备ID`。
//!
//! ## 在线状态
//!
//! 每台网关按 `上报间隔` 往 `<订阅主题>/<设备ID>/state` 发一条 **retained** 心跳，
//! 新连上来的操作台立刻就能看到所有设备（retained 由 broker 保存）。
//! 操作台按"最后心跳距今多久"判断在线，不依赖 broker 的遗嘱机制（NanoMQ/EMQX 对遗嘱的
//! 支持没问题，但"卡住的连接"常常不会触发遗嘱，心跳超时反而更真实）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use crate::MqttConfig;

/// 应答超时（一次 call 等多久）
pub const CALL_TIMEOUT: Duration = Duration::from_secs(8);
/// 心跳超过这么久没更新就认为离线
const OFFLINE_AFTER: Duration = Duration::from_secs(60);
/// 最多记住多少台设备的心跳（防止狂发不同 device id 把表撑爆）
const MAX_DEVICES: usize = 512;

/// 取锁：中毒也继续用内部数据
///
/// 这些表都是"缓存 + 在途请求路由"，不是账本；中毒后最多丢一条在途请求，
/// 比整进程 panic 退出（边缘机上没人看着）好得多。与 web::auth 的处理保持一致。
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

struct Inner {
    /// 订阅主题前缀（`/sys/dev/pub`）
    base: String,
    /// 本机设备 ID
    self_id: String,
    /// 发送上限（超过就别发，避免 broker 拒包）
    max_packet: usize,
    /// 在途请求：id → (目标设备, 应答通道)
    ///
    /// 存目标设备是为了校验"这条应答到底是谁回的"：MQTT 上任何有发布权限的客户端
    /// 都能往 `<前缀>/<任意设备>/resp` 发报文，只认目标设备的回话才不会被伪造应答带偏。
    pending: Mutex<HashMap<String, (String, oneshot::Sender<Value>)>>,
    /// 各设备最近一次心跳
    devices: Mutex<HashMap<String, (Instant, Value)>>,
    /// 请求 id 自增
    seq: AtomicU64,
    /// 发送端（连接建立后填入）
    client: Mutex<Option<AsyncClient>>,
}

/// 远程操作台句柄（克隆很便宜，Web 层直接持有）
#[derive(Clone)]
pub struct RemoteHub(Arc<Inner>);

impl RemoteHub {
    /// 按 MQTT 配置建一个句柄（不连接，`start()` 才连）
    pub fn new(cfg: &MqttConfig) -> Self {
        Self(Arc::new(Inner {
            base: cfg.sub_topic.clone(),
            self_id: cfg.device_id.clone(),
            max_packet: cfg.max_packet,
            pending: Mutex::new(HashMap::new()),
            devices: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(1),
            client: Mutex::new(None),
        }))
    }

    /// 订阅主题前缀（页面展示用）
    pub fn base(&self) -> &str {
        &self.0.base
    }

    /// 本机设备 ID
    pub fn self_id(&self) -> &str {
        &self.0.self_id
    }

    /// 后台连接 + 收应答；重复调用无副作用
    pub fn start(&self, cfg: &MqttConfig) {
        // 自己这一端的 client_id 加 `-ops` 后缀：不能和网关主会话撞（撞了会互踢）
        let client_id = format!("{}-ops", cfg.client_id);
        let mut opts = MqttOptions::new(client_id.clone(), cfg.host.clone(), cfg.port);
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_clean_session(true);
        opts.set_max_packet_size(cfg.max_packet, cfg.max_packet);
        if let (Some(u), Some(p)) = (&cfg.user, &cfg.pass) {
            opts.set_credentials(u, p);
        }
        let inner = Arc::clone(&self.0);
        tokio::spawn(async move {
            let mut first = true;
            loop {
                // 每次重连都重新建 client：rumqttc 的 client 与 eventloop 是配对的
                let (client, mut ev) = AsyncClient::new(opts.clone(), 64);
                *lock(&inner.client) = Some(client.clone());
                let resp_filter = format!("{}/+/resp", inner.base);
                let state_filter = format!("{}/+/state", inner.base);
                info!("远程操作台 客户端 {client_id}  订阅 {resp_filter} ／ {state_filter}");
                let mut subbed = false;
                loop {
                    match ev.poll().await {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            for f in [&resp_filter, &state_filter] {
                                if let Err(e) = client.subscribe(f.as_str(), QoS::AtLeastOnce).await
                                {
                                    warn!("远程操作台订阅 {f} 失败: {e}");
                                }
                            }
                            subbed = true;
                        }
                        Ok(Event::Incoming(Packet::Publish(p))) => {
                            if !subbed {
                                continue;
                            }
                            handle_publish(&inner, &p.topic, &p.payload);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            // 第一次就失败通常是账号/端口问题，值得 warn；之后每 5 秒刷一条太吵
                            if first {
                                warn!("远程操作台连接失败: {e}（5 秒后重试）");
                                first = false;
                            } else {
                                debug!("远程操作台连接中断: {e}");
                            }
                            break;
                        }
                    }
                }
                // 连接断了：把在途请求全部失败掉，别让页面干等到超时
                if let Ok(mut p) = inner.pending.lock() {
                    p.clear();
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    /// 当前已知设备（含在线判断与"心跳多少秒前"）
    pub fn devices(&self) -> Vec<Value> {
        let map = lock(&self.0.devices);
        let mut out: Vec<Value> = map
            .iter()
            .map(|(id, (at, payload))| {
                let ago = at.elapsed().as_secs();
                let mut v = payload.clone();
                v["id"] = json!(id);
                v["ago"] = json!(ago);
                v["online"] = json!(at.elapsed() < OFFLINE_AFTER);
                v["self"] = json!(*id == self.0.self_id);
                v
            })
            .collect();
        // 自己排最前（操作台一般先操作自己这台做对照），其余按 id
        out.sort_by(|a, b| {
            let sa = a["self"].as_bool().unwrap_or(false);
            let sb = b["self"].as_bool().unwrap_or(false);
            sb.cmp(&sa).then_with(|| {
                a["id"].as_str().unwrap_or("").cmp(b["id"].as_str().unwrap_or(""))
            })
        });
        out
    }

    /// 把一台**已离线**的设备从本地列表里删掉（v0.7.9）
    ///
    /// ## 为什么要限定"离线"
    ///
    /// 在线的设备下一秒心跳就会把它加回来，删了等于没删——与其让用户困惑
    /// "为什么删不掉"，不如直接拒绝并说明原因。
    ///
    /// ## 只删本地，不动 broker
    ///
    /// 心跳是 retained 报文，真正的"清除"要在 broker 上做（或者对端换 ID）。
    /// 这里只让操作台界面干净：报废设备、重复 ID 的旧记录不再一直挂着。
    pub fn forget(&self, id: &str) -> Result<(), String> {
        let id = sanitize_id(id);
        if id.is_empty() {
            return Err("设备 ID 不能为空".to_string());
        }
        let mut map = lock(&self.0.devices);
        let Some((at, _)) = map.get(&id) else {
            return Err(format!("列表里没有设备 {id}（可能已经被删了）"));
        };
        if at.elapsed() < OFFLINE_AFTER {
            return Err(format!(
                "{} 现在还在线（{} 秒前的心跳），删了它马上就会重新出现；等它离线后再删",
                id,
                at.elapsed().as_secs()
            ));
        }
        map.remove(&id);
        Ok(())
    }

    /// 给某台设备发一条命令并等应答
    ///
    /// `device` 是目标设备 ID；请求体里 `cmd`/`path`/… 由调用方填，`id` 与本机 `auth` 由这里补。
    ///
    /// 每次请求/应答都打一行 INFO：现场排查"到底发没发出去、对端回没回、回了什么"
    /// 只看控制台就够了，不用猜是超时还是对端压根没订阅。
    pub async fn call(&self, device: &str, mut req: Value) -> Result<Value, String> {
        let device = sanitize_id(device);
        if device.is_empty() {
            return Err("目标设备 ID 不能为空".to_string());
        }
        let client = lock(&self.0.client)
            .clone()
            .ok_or("远程操作台还没连上 broker（看网关控制台有没有 MQTT 报错）")?;
        let id = format!(
            "{}-{}",
            self.0.seq.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        req["id"] = json!(id);
        let body = req.to_string();
        let cmd = req.get("cmd").and_then(|v| v.as_str()).unwrap_or("?").to_string();
        let at = std::time::Instant::now();
        info!(
            "远程请求 → {device} cmd={cmd} id={id} {}B{}",
            body.len(),
            req.get("path")
                .and_then(|v| v.as_str())
                .map(|p| format!(" path='{p}'"))
                .unwrap_or_default()
        );
        if body.len() > self.0.max_packet {
            return Err(format!(
                "请求 {} 字节，超过单包上限 {}（把 `远程管理分块字节` 调小）",
                body.len(),
                self.0.max_packet
            ));
        }
        let (tx, rx) = oneshot::channel();
        // 记下目标设备：应答必须来自它（否则视为伪造，见 handle_publish）
        lock(&self.0.pending).insert(id.clone(), (device.clone(), tx));
        let topic = format!("{}/{}/cmd", self.0.base, device);
        if let Err(e) = client.publish(&topic, QoS::AtLeastOnce, false, body).await {
            lock(&self.0.pending).remove(&id);
            return Err(format!("发布到 {topic} 失败: {e}"));
        }
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(v)) => {
                info!(
                    "远程应答 ← {device} cmd={cmd} ok={} {}B {}ms",
                    v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false),
                    v.to_string().len(),
                    at.elapsed().as_millis()
                );
                Ok(v)
            }
            Ok(Err(_)) => Err("连接中断，请求被取消".to_string()),
            Err(_) => {
                lock(&self.0.pending).remove(&id);
                warn!(
                    "远程应答超时 ← {device} cmd={cmd} 已等 {}ms（{} 秒上限）",
                    at.elapsed().as_millis(),
                    CALL_TIMEOUT.as_secs()
                );
                // 超时只说"超时"最难查。这里用手上已有的心跳信息把三种常见原因分开：
                // 没心跳（主题/ID 不对）· 有心跳但没开远程管理 · 开着但密码不一致。
                let note = {
                    let map = self.0.devices.lock().unwrap();
                    match map.get(&device) {
                        None => "broker 上还没收到这台设备的心跳：设备 ID 或主题前缀和它不一致？"
                            .to_string(),
                        Some((at, p)) => {
                            // 带上对端自报的版本：`ls` 分页是 v0.7.5 才有，
                            // 对端还是旧版时"根目录读不出来"就是限包，不是权限
                            let ver = p
                                .get("version")
                                .and_then(|v| v.as_str())
                                .map(|v| format!("（对端 v{v}）"))
                                .unwrap_or_default();
                            if p.get("admin").and_then(|v| v.as_bool()) == Some(false) {
                                format!("对端在线{ver}，但它的 `远程管理使能 = 0`：只能被看到在线，不能看配置/传文件。去对端配置页打开这个开关再重启。")
                            } else if at.elapsed() >= OFFLINE_AFTER {
                                format!(
                                    "对端心跳已过期 {} 秒{ver}，像是掉线了",
                                    at.elapsed().as_secs()
                                )
                            } else {
                                format!("对端在线{ver}且在跑远程管理：多半是密码不一致；若密码正确，多半是对端版本旧（v0.7.5 起 `ls` 才分页，旧版根目录条目多会被 broker 限包挡掉）。")
                            }
                        }
                    }
                };
                Err(format!(
                    "等 {device} 应答超时（{} 秒）：{note}",
                    CALL_TIMEOUT.as_secs()
                ))
            }
        }
    }
}

/// 处理一条从 broker 来的报文（应答或心跳）
fn handle_publish(inner: &Arc<Inner>, topic: &str, payload: &[u8]) {
    let Some(rest) = topic.strip_prefix(inner.base.as_str()) else {
        return;
    };
    // 前缀必须按"层"匹配：base=/sys/dev/pub 时，/sys/dev/pubX/... 不该被当成自己的主题
    if !(rest.is_empty() || rest.starts_with('/')) {
        return;
    }
    let rest = rest.trim_start_matches('/');
    let mut parts = rest.split('/');
    let device = parts.next().unwrap_or("").to_string();
    let kind = parts.next().unwrap_or("").to_string();
    let text = String::from_utf8_lossy(payload).to_string();
    match kind.as_str() {
        "resp" => {
            let Ok(v) = serde_json::from_str::<Value>(&text) else {
                warn!("远程应答不是合法 JSON（来自 {device}）: {}", head(&text, 200));
                return;
            };
            let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            match lock(&inner.pending).remove(&id) {
                // 应答必须来自被请求的那台设备，否则丢弃并告警
                Some((want, tx)) if want == device => {
                    let _ = tx.send(v);
                }
                Some((want, _tx)) => {
                    warn!(
                        "远程应答来源不符：请求发给 {want}，却由 {device} 回复（id={id}），已丢弃"
                    );
                }
                None => debug!("远程应答 {id} 没有等待者（可能已超时）"),
            }
        }
        "state" => {
            let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
            let mut map = lock(&inner.devices);
            // 上限保护：能发心跳的客户端可以随意起新 device id，表不能无限长
            if map.len() >= MAX_DEVICES && !map.contains_key(&device) {
                match map
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
                {
                    Some(old) => {
                        map.remove(&old);
                    }
                    None => return,
                }
            }
            map.insert(device, (Instant::now(), v));
        }
        _ => {}
    }
}

/// 设备 ID 清洗：只清掉会破坏主题层级的字符，中文等 UTF-8 原样保留
///
/// 主题里出现 `+` `#` `/` 空格（以及控制字符）会直接把订阅关系搞乱，所以宁可改名也不放行。
/// 中文在 MQTT 主题里是合法 UTF-8，没必要砍掉——现场设备名基本都写中文。
pub fn sanitize_id(raw: &str) -> String {
    let s: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_whitespace() || c.is_control() || matches!(c, '+' | '#' | '/' | '\\' | '$') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "s7gw".to_string()
    } else {
        s
    }
}

fn head(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        // 按字符切，别把 UTF-8 切碎
        s.chars().take(n).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_sanitized() {
        assert_eq!(sanitize_id("PC-01"), "PC-01");
        assert_eq!(sanitize_id("车间/网关 #1"), "车间-网关--1");
        assert_eq!(sanitize_id("  "), "s7gw");
    }
}
