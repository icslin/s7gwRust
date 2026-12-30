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

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// 被手工删掉的设备 ID 落盘文件名（v0.10.4）
///
/// 心跳是 **retained** 报文：操作台一重连，broker 就把所有历史心跳补发一遍，
/// 于是"删掉的报废设备"重启后又冒出来、再等一分钟变离线。
/// 只删内存没用，必须把"这台我不要了"落到磁盘上。
const IGNORE_FILE: &str = "remote_ignored.json";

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
    /// 各设备最近一次心跳（**Unix 秒**，不是 Instant，见 `devices()`）
    ///
    /// v0.10.4 从 `Instant` 改成 Unix 秒：retained 心跳是"几分钟前甚至几天前"的，
    /// 只有绝对时间才能把它算成"离线"，用 Instant 只能记成"刚刚"，于是重启后
    /// 一堆早就关掉的设备全显示在线。
    devices: Mutex<HashMap<String, (u64, Value)>>,
    /// 被手工删掉的设备 ID（落盘，见 [`IGNORE_FILE`]）
    ignored: Mutex<HashSet<String>>,
    /// 上面那个文件的位置（程序目录）
    ignore_path: PathBuf,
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
        let ignore_path = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(IGNORE_FILE);
        // 落盘的"已删除设备"名单：读不出来就当空的（文件损坏也不该让远程页起不来）
        let ignored: HashSet<String> = std::fs::read_to_string(&ignore_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();
        Self(Arc::new(Inner {
            base: cfg.sub_topic.clone(),
            self_id: cfg.device_id.clone(),
            max_packet: cfg.max_packet,
            pending: Mutex::new(HashMap::new()),
            devices: Mutex::new(HashMap::new()),
            ignored: Mutex::new(ignored),
            ignore_path,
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
            // v0.12.0：连不上只提示一次。`quiet` = "本段连续失败已经提示过"，
            // 一旦收到 ConnAck 就复位——于是"连上之后又断"会再提示一次，
            // 而 broker 没起、地址写错这类持续失败不会每 5 秒刷屏。
            let mut quiet = false;
            loop {
                // 每次重连都重新建 client：rumqttc 的 client 与 eventloop 是配对的
                let (client, mut ev) = AsyncClient::new(opts.clone(), 64);
                *lock(&inner.client) = Some(client.clone());
                let resp_filter = format!("{}/+/resp", inner.base);
                let state_filter = format!("{}/+/state", inner.base);
                let mut subbed = false;
                loop {
                    match ev.poll().await {
                        Ok(Event::Incoming(Packet::ConnAck(_))) => {
                            // 订阅信息挪到"连上之后"打：以前放在重连循环顶部，
                            // 连不上时每 5 秒打一条，看着像反复连上
                            info!(
                                "远程操作台 已连上  客户端 {client_id}  订阅 {resp_filter} ／ {state_filter}"
                            );
                            if quiet {
                                info!("远程操作台 连接已恢复");
                                quiet = false;
                            }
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
                            handle_publish(&inner, &p.topic, &p.payload, p.retain);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            // 首次失败通常是账号/端口/网络问题，值得 warn；
                            // 之后每 5 秒重试只走 debug，等连上再出问题才会重新 warn
                            if !quiet {
                                warn!("远程操作台连接失败: {e}（5 秒后重试，连上之前不再重复提示）");
                                quiet = true;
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
        let now = now_secs();
        let mut out: Vec<Value> = map
            .iter()
            .map(|(id, (at, payload))| {
                // v0.10.4：`at` 是 Unix 秒。retained 心跳带的是**设备当时**的时间戳，
                // 于是重启后老设备的 ago 是真实值（比如 86400），自然显示离线。
                let ago = now.saturating_sub(*at);
                let mut v = payload.clone();
                v["id"] = json!(id);
                v["ago"] = json!(ago);
                v["online"] = json!(ago < OFFLINE_AFTER.as_secs());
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

    /// 把一台**已离线**的设备从本地列表里删掉（v0.7.9，v0.10.4 起落盘）
    ///
    /// ## 为什么要限定"离线"
    ///
    /// 在线的设备下一秒心跳就会把它加回来，删了等于没删——与其让用户困惑
    /// "为什么删不掉"，不如直接拒绝并说明原因。
    ///
    /// ## 为什么要落盘（v0.10.4）
    ///
    /// 心跳是 **retained** 报文：操作台每次重连（包括整个程序重启），broker 都会把
    /// 所有历史心跳补发一遍。只删内存的话，报废设备会在重启后重新出现在列表里、
    /// 等一分钟再变离线——现场看到的就是"删了又回来"。
    /// 所以这里把 ID 记进 `remote_ignored.json`，收到 retained 心跳时直接忽略；
    /// 但那台设备**真的又活过来**（发了非 retained 的实时心跳）时会自动解除忽略，
    /// 不会出现"设备换了网重新上线却永远看不到"的情况。
    pub fn forget(&self, id: &str) -> Result<(), String> {
        let id = sanitize_id(id);
        if id.is_empty() {
            return Err("设备 ID 不能为空".to_string());
        }
        let mut map = lock(&self.0.devices);
        let Some((at, _)) = map.get(&id) else {
            return Err(format!("列表里没有设备 {id}（可能已经被删了）"));
        };
        if now_secs().saturating_sub(*at) < OFFLINE_AFTER.as_secs() {
            return Err(format!(
                "{} 现在还在线（{} 秒前的心跳），删了它马上就会重新出现；等它离线后再删",
                id,
                now_secs().saturating_sub(*at)
            ));
        }
        map.remove(&id);
        drop(map);
        // 记进忽略名单并立刻落盘：重启后 retained 心跳不会再把它带回来
        {
            let mut ig = lock(&self.0.ignored);
            ig.insert(id.clone());
            save_ignored(&self.0.ignore_path, &ig);
        }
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
                            } else if {
                                // v0.10.4：`at` 改成了 Unix 秒，这里也要跟着算差值
                                now_secs().saturating_sub(*at) >= OFFLINE_AFTER.as_secs()
                            } {
                                format!(
                                    "对端心跳已过期 {} 秒{ver}，像是掉线了",
                                    now_secs().saturating_sub(*at)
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
///
/// `retain` 是 MQTT 报文自带的保留标志（v0.10.4 起传入）：
/// 操作台刚连上时 broker 会把 `state` 主题上的最后一条 retained 报文补发一遍，
/// 那**不是**"设备刚刚心跳"，只是它最后一次留下的字条。
fn handle_publish(inner: &Arc<Inner>, topic: &str, payload: &[u8], retain: bool) {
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
            // v0.10.4：IGNORE_LIST 里的设备，只在"它真的又发了实时心跳"时复活
            {
                let mut ig = lock(&inner.ignored);
                if ig.contains(&device) {
                    if retain {
                        // broker 补发的历史心跳（设备早就关了）：不复活、也不显示
                        debug!("远程设备 {device} 在忽略名单里，跳过 retained 心跳");
                        return;
                    }
                    // 非 retained = 这台设备此刻真的在发心跳（换网/重启后回来了）→ 解除忽略
                    ig.remove(&device);
                    save_ignored(&inner.ignore_path, &ig);
                    info!("远程设备 {device} 重新上线，已从忽略名单移除");
                }
            }
            // 心跳时间：非 retained 就是"现在"；retained 用报文里的 `ts`，
            // 这样重启后历史心跳显示的是真实的"多久以前"，而不是"刚刚"
            let at = if retain {
                v.get("ts")
                    .and_then(|x| x.as_str())
                    .and_then(parse_ts)
                    // 连时间戳都没有的 retained 心跳：保守当成"早就过期"，不假装在线
                    .unwrap_or_else(|| now_secs().saturating_sub(OFFLINE_AFTER.as_secs() + 1))
            } else {
                now_secs()
            };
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
            map.insert(device, (at, v));
        }
        _ => {}
    }
}

/// 当前 Unix 秒（心跳时效判断用；时钟回拨按 0 处理，不会 panic）
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 解析心跳里的 `ts`（`2026-12-21 20:36:14`，本地时间）成 Unix 秒
///
/// 用本地时区解析：心跳是网关自己写的本地时间，操作台和网关在现场通常是同一个时区。
/// 解析失败返回 `None`，调用方会按"早就过期"处理（宁可显示离线，也不要假装在线）。
fn parse_ts(s: &str) -> Option<u64> {
    chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|t| t.and_local_timezone(chrono::Local).single())
        .map(|t| t.timestamp().max(0) as u64)
}

/// 把忽略名单写回磁盘（失败只记日志：写不进去最坏是重启后设备又出现，不影响功能）
fn save_ignored(path: &std::path::Path, set: &HashSet<String>) {
    let mut v: Vec<&String> = set.iter().collect();
    v.sort();
    let text = match serde_json::to_string_pretty(&v) {
        Ok(t) => t,
        Err(e) => {
            warn!("远程设备忽略名单序列化失败: {e}");
            return;
        }
    };
    if let Err(e) = std::fs::write(path, text) {
        warn!("远程设备忽略名单写入 {} 失败: {e}", path.display());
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
