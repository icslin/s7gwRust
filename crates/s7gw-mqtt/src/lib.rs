//! MQTT 上报 / 下发 / 远程管理（对应原版 `Mqtt_Server.py`，另加远程运维）。
//!
//! ## 行为（与原版对齐）
//!
//! | 项 | 行为 |
//! |---|---|
//! | 上报内容 | `{"plc名@点位名": 值}`，Bool 为 1/0，Real 保留 3 位小数 |
//! | 上报周期 | `config.ini` 的 `上报间隔`（秒），全量 |
//! | 上报模板 | `上报格式模板`，其中 `@@@` 替换成上面的 JSON；模板不是 JSON 时原样发送 |
//! | 下发 | 订阅 `订阅主题`，接受 `{"SetProperty":{...}}` 或直接的 `{...}`，逐点写入 PLC |
//!
//! ## 本版新增（v0.7.1：设备级主题 + 密码鉴权 + 远程操作台）
//!
//! | 功能 | 开关 / 键 | 说明 |
//! |---|---|---|
//! | 远程重启 | `重启主题`（默认 `<订阅主题>/restart`）+ `远程密码` | 收到 `restart@密码` 才退出进程，交给看门狗或 systemd 拉起 |
//! | 远程管理 | `远程管理使能` 等 | 主题按设备分层：`<订阅主题>/<设备ID>/cmd` ←→ `.../resp`，见 [`admin`] |
//! | 远程操作台 | 复用上面的键 | [`remote::RemoteHub`]：本机网关充当操作台，去操作其它网关（Web 页 `/remote`） |
//! | 大点表分包 | `MQTT单包上限`、`MQTT分片字节` | 上千点位的一帧 JSON 会超过 broker 限包（NanoMQ/EMQX 常见 1MB，rumqttc 默认只给 10KB），按阈值切成多包 |
//!
//! ## 订阅关系（v0.7.1 起只订阅一条通配符）
//!
//! ```text
//! <订阅主题>/#            ← 一条通配符覆盖：
//!      <订阅主题>              老下发（{"SetProperty":{...}} 逐点写 PLC）
//!      <订阅主题>/restart      远程重启（restart@密码）
//!      <订阅主题>/<设备ID>/cmd  远程管理请求（本机 ID 才处理）
//!      <订阅主题>/<设备ID>/resp 应答（别的设备的，主连接忽略）
//!      <订阅主题>/<设备ID>/state 心跳（retained，操作台用）
//! ```
//!
//! 只订阅 `<订阅主题>/#` 而不是分别订阅，是因为 MQTT 规范的 `a/#` 本身就包含 `a`，
//! 分开订阅同一条消息可能被投递两次（主连接会重复写 PLC）。
//!
//! ## 连接管理
//!
//! broker 断开、网络抖动都靠**外层重连**：任何 `poll()` 错误都退出内层循环，5 秒后重连。
//! 重连成功后重新订阅（`ConnAck` 到达时补订阅），否则 broker 重启后会永久收不到下发。

pub mod admin;
pub mod remote;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde_json::Value;
use tracing::{debug, info, warn};

use s7gw_core::{AppConfig, Gateway};

pub use admin::AdminCtx;
pub use remote::RemoteHub;

/// 发布循环的 tick 间隔（只用来判断"到没到上报时刻"，不等于上报频率）
const TICK: Duration = Duration::from_millis(100);
/// 变化上报模式（`上报间隔 = 0`）下在线心跳的固定周期
///
/// 间隔为 0 时没有"定时全量"这个节拍了，但心跳不能停：操作台的在线判断靠 retained
/// 心跳刷新，停发会被当成离线。固定 30 秒足够（原版变化上报也是这个量级）。
const STATE_GAP: Duration = Duration::from_secs(30);
/// 断线后**首次**重连等待（之后每次翻倍，见 [`backoff`]）
const RECONNECT_MIN: Duration = Duration::from_secs(5);
/// 退避上限：链路长时间不通时最多每分钟试一次，别每 5 秒刷两条日志
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// 会话活过这么久算"链路已恢复"，退避与告警计数复位
const STABLE: Duration = Duration::from_secs(60);
/// 握手 / flush 超时（秒）
///
/// rumqttc 默认 5 秒，而且**同一个值**既管"DNS + 建链 + CONNACK 握手"，也管"把待发数据写进 socket"。
/// 现场链路丢一个包，重传就要 1~3 秒；34KB 的全量帧碰上拥塞，5 秒很容易不够，
/// 于是日志里成片出现 `Network timeout` / `Flush timeout`（都被当成致命错误断开）。
/// 放宽到 15 秒后，只有真正断掉的链路才会判定失败。
const NET_TIMEOUT_SECS: u64 = 15;

/// 一次会话的结局：重连循环据此决定退避多久、该打什么日志
struct SessionEnd {
    /// 结束原因（rumqttc 原文错误）
    why: String,
    /// 这次会话有没有连上过（连上过再断 = 掉线；一直没连上 = 连不上）
    connected: bool,
    /// 会话存活时长（判断这次算不算"稳定"）
    alive: Duration,
}

/// 指数退避：5s → 10s → 20s → 40s → 60s（封顶）
fn backoff(fails: u32) -> Duration {
    let shift = fails.saturating_sub(1).min(4);
    let secs = RECONNECT_MIN.as_secs().saturating_mul(1u64 << shift);
    Duration::from_secs(secs).min(RECONNECT_MAX)
}

/// 把 rumqttc 的英文错误翻成现场能照做的提示
fn why_hint(err: &str) -> &'static str {
    let e = err.to_ascii_lowercase();
    if e.contains("network timeout") {
        "握手超时：建链或 CONNACK 超过 15 秒，多为丢包、拥塞或域名解析慢"
    } else if e.contains("flush timeout") {
        "发送超时：待发数据 15 秒没写进 socket，链路丢包/拥塞（可把 `MQTT分片字节` 调到 8192）"
    } else if e.contains("closed by peer") {
        "broker 主动断开：broker 重启、同一 client_id 被顶替、或包超限被拒"
    } else if e.contains("refused") {
        "broker 拒绝连接：端口、白名单或鉴权不对"
    } else {
        "链路或 broker 异常"
    }
}

/// "整个程序该退出了"的信号（MQTT 远程重启 / Web 侧将来也能用）
///
/// 为什么不做成 `std::process::exit`：退出前要让采集任务断开 S7 连接、协议服务关监听，
/// 直接 exit 会让 PLC 侧挂着半开连接（小型 PLC 的连接资源很紧张）。
/// 所以这里是"请求"，真正的收尾在 `cmd_serve` 里做。
#[derive(Clone)]
pub struct ExitHandle(Arc<tokio::sync::watch::Sender<bool>>);

impl ExitHandle {
    /// 建一对：handle 交给各服务，receiver 给主流程 `select!`
    pub fn channel() -> (Self, tokio::sync::watch::Receiver<bool>) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (Self(Arc::new(tx)), rx)
    }

    /// 请求退出（重复请求无副作用）
    pub fn request(&self) {
        let _ = self.0.send(true);
    }
}

/// 跑 MQTT 需要的环境信息（配置里读不出来的东西从这儿给）
#[derive(Clone)]
pub struct MqttEnv {
    /// config.ini 路径（远程 cfg 命令读写它）
    pub config_path: PathBuf,
    /// 程序目录（远程管理默认根目录）
    pub base_dir: PathBuf,
    /// 退出信号
    pub exit: ExitHandle,
    /// 谁在托管本进程（`watchdog` / `systemd` / 空=独立运行），只用于日志与心跳展示
    pub supervised: String,
}

/// MQTT 配置（全部来自 `config.ini`，键名与原版一致）
#[derive(Debug, Clone)]
pub struct MqttConfig {
    /// broker 地址
    pub host: String,
    /// broker 端口
    pub port: u16,
    /// 客户端 ID
    pub client_id: String,
    /// 用户名（可选）
    pub user: Option<String>,
    /// 密码（可选）
    pub pass: Option<String>,
    /// 发布主题
    pub pub_topic: String,
    /// 订阅主题（下发）
    pub sub_topic: String,
    /// 全量上报间隔
    pub interval: Duration,
    /// 上报格式模板（`@@@` 为数据占位符）
    pub template: String,
    /// 是否要求 TLS
    pub tls: bool,
    /// 本机设备 ID（默认取主机名，用于设备级子主题）
    pub device_id: String,
    /// 远程密码（`远程密码`；None = 不校验，兼容老现场）
    pub password: Option<String>,
    /// 远程重启主题（`<订阅主题>/restart`，或显式 `重启主题`）
    pub restart_topic: Option<String>,
    /// 远程管理请求主题（`<订阅主题>/<设备ID>/cmd`）
    pub cmd_topic: String,
    /// 远程管理应答主题（`<订阅主题>/<设备ID>/resp`）
    pub resp_topic: String,
    /// 心跳主题（`<订阅主题>/<设备ID>/state`，retained）
    pub state_topic: String,
    /// 单包上限（同时是 rumqttc 的发送上限，默认 256KB）
    pub max_packet: usize,
    /// 分片阈值（0 = 不分片，按最大包走）
    pub chunk_bytes: usize,
    /// 远程管理（None = 不启用）
    pub admin: Option<AdminCfg>,
}

/// 远程管理的开关与地址
#[derive(Debug, Clone)]
pub struct AdminCfg {
    /// 请求主题
    pub req_topic: String,
    /// 应答主题
    pub res_topic: String,
    /// 处理上下文
    pub ctx: AdminCtx,
}

impl MqttConfig {
    /// 从 config.ini 读取；`MQTT使能` 不为 1 时返回 `None`（不启动服务）
    pub fn from_app(cfg: &AppConfig, env: &MqttEnv) -> Result<Option<Self>, String> {
        if !flag(cfg, "MQTT使能") {
            return Ok(None);
        }
        Ok(Some(Self::build(cfg, env)?))
    }

    /// 远程管理台（`s7gw remote`）用的连接参数
    ///
    /// 与 [`from_app`](Self::from_app) 的两点差别：
    /// 1. **不看 `MQTT使能`**——敲了 `remote` 就是明确要用 MQTT 去操作别的设备，
    ///    再要求"顺便把网关上报也打开"很别扭（远程台本机不采 PLC，没有东西可上报）；
    /// 2. `admin = None`——本机是"发指令的那一头"，不该反过来收指令，
    ///    否则同一个 broker 上两台机器互相操作会绕成环。
    pub fn for_remote(cfg: &AppConfig, env: &MqttEnv) -> Result<Self, String> {
        let mut c = Self::build(cfg, env)?;
        c.admin = None;
        Ok(c)
    }

    /// 真正的解析逻辑（`from_app` 与 `for_remote` 共用，避免两份字段表漂移）
    fn build(cfg: &AppConfig, env: &MqttEnv) -> Result<Self, String> {
        let host = text(cfg, "地址").ok_or("MQTT 已启用但缺少 `地址`")?;
        let port = number(cfg, "端口").unwrap_or(1883);
        let sub_topic = text(cfg, "订阅主题").unwrap_or_else(|| "s7gw/cmd".to_string());
        // 设备 ID：配置优先；空、或填了 `default` 占位 → `<主机名>-<随机6位>`（v0.11.3）
        //
        // 为什么不再直接用主机名：多台机器的计算机名可能撞（出厂台台都叫 DESKTOP-XXXX），
        // 撞了就会在 broker 上共用一套 `<订阅主题>/<设备ID>/*` 主题、远程台里也分成一台，
        // 两台互相顶替。加一段随机串保证唯一。
        // 注意：CLI 启动时会把生成的 ID **写回 config.ini** 固定下来（见 app::ensure_device_id），
        // 所以这段兜底（没走 CLI、直接调库）不应该改变每台设备已经定下来的主题。
        let device_id = match text(cfg, "设备ID") {
            Some(v) if !v.trim().is_empty() && !v.eq_ignore_ascii_case("default") => {
                remote::sanitize_id(&v)
            }
            _ => auto_device_id(),
        };
        // 客户端 ID：`ID` 空、或填了 `default` 占位，就自动生成 `s7gw-随机6位`（v0.11.3）
        //
        // 为什么必须随机：MQTT 规范里"同一个 client_id 再次连接会把前一个踢下线"。
        // 同一台电脑上开两个实例（一个网关 + 一个远程台）都写死 `s7gw` 时，
        // 表现就是两边互相踢、日志里"下发通道关闭，5 秒后重连"永远停不下来。
        // 前缀固定 `s7gw`：在 broker 的会话列表里一眼看出这是哪一类客户端；
        // 设备身份靠主题里的 `设备ID` 区分，不再和客户端 ID 混在一起。
        let client_id = match text(cfg, "ID") {
            Some(v) if !v.eq_ignore_ascii_case("default") => v,
            _ => format!("s7gw-{}", short_rand()),
        };
        // 上报间隔：**0 = 只做变化上报**（不再定时全量），>0 = 按该秒数定时全量（v0.9.1）
        //
        // 以前这里 `.max(0.2)` 会把 0 抬成 0.2 秒，等于"每 200ms 发一帧全量"，
        // 千点位点表在弱网下直接把 broker 打爆。现在 0 有了明确语义：
        // 只在本轮快照里确实有点位变化时才发一帧（原版 `Mqtt_Server` 的"变化即发"）。
        let raw_interval = text(cfg, "上报间隔")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(5.0);
        let interval = if raw_interval <= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(raw_interval.max(0.2))
        };
        // 单包上限：rumqttc 自带 10KB 的发送上限，点表上千个点位时一帧就 30KB+，
        // 会报 "greater than the broker's maximum packet size of: 10240"（其实是客户端自己的限制）。
        let max_packet = cfg
            .get("MQTT单包上限")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v >= 1024)
            .unwrap_or(256 * 1024)
            .min(8 * 1024 * 1024);
        let chunk_bytes = cfg
            .get("MQTT分片字节")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v >= 512)
            .unwrap_or(0)
            .min(max_packet);
        // 远程重启主题：显式配置优先；否则挂在订阅主题下面一层（`<订阅主题>/restart`）
        let restart_topic = match text(cfg, "重启主题") {
            Some(v) if v == "0" || v.eq_ignore_ascii_case("off") => None,
            Some(v) => Some(v),
            None => Some(format!("{sub_topic}/restart")),
        };
        let password = text(cfg, "远程密码");
        let admin = if flag(cfg, "远程管理使能") {
            let root = match text(cfg, "远程管理根目录") {
                Some(p) if !p.trim().is_empty() => {
                    let p = PathBuf::from(p);
                    if p.is_absolute() {
                        p
                    } else {
                        env.base_dir.join(p)
                    }
                }
                _ => env.base_dir.clone(),
            };
            // 兜底：base_dir 再怎么异常也不能是空路径——空 root 会让 `ls` 根目录
            // 变成 `read_dir("")`（os error 3），而 `put` 又因为拼成相对路径"看起来正常"
            let root = if root.as_os_str().is_empty() {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            } else {
                root
            };
            let mb = cfg
                .get("远程管理最大文件")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v >= 1)
                .unwrap_or(8);
            Some(AdminCfg {
                // 主题按设备分层：ACL 才能做到"一台设备只能操作自己"
                req_topic: text(cfg, "远程管理主题")
                    .unwrap_or_else(|| format!("{sub_topic}/{device_id}/cmd")),
                res_topic: text(cfg, "远程管理应答主题")
                    .unwrap_or_else(|| format!("{sub_topic}/{device_id}/resp")),
                ctx: AdminCtx {
                    root,
                    allow_write: flag(cfg, "远程管理允许写"),
                    config_path: env.config_path.clone(),
                    max_file: mb * 1024 * 1024,
                    chunk: cfg
                        .get("远程管理分块字节")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .filter(|v| *v >= 256)
                        .unwrap_or(6000)
                        .min(max_packet),
                    device_id: device_id.clone(),
                    password: password.clone(),
                },
            })
        } else {
            None
        };
        Ok(Self {
            host,
            port,
            client_id,
            user: text(cfg, "账户"),
            pass: text(cfg, "密码"),
            pub_topic: text(cfg, "发布主题").unwrap_or_else(|| "s7gw/data".to_string()),
            sub_topic: sub_topic.clone(),
            interval,
            template: text(cfg, "上报格式模板").unwrap_or_else(|| "@@@".to_string()),
            tls: flag(cfg, "是否使用加密"),
            state_topic: format!("{sub_topic}/{device_id}/state"),
            cmd_topic: format!("{sub_topic}/{device_id}/cmd"),
            resp_topic: format!("{sub_topic}/{device_id}/resp"),
            device_id,
            password,
            restart_topic,
            max_packet,
            chunk_bytes,
            admin,
        })
    }

    /// 分片阈值：配置了 `MQTT分片字节` 就用它，否则按单包上限
    fn chunk_limit(&self) -> usize {
        if self.chunk_bytes > 0 {
            self.chunk_bytes
        } else {
            self.max_packet
        }
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "s7gw".to_string())
}

/// 自动生成设备 ID：`<主机名>-<随机6位>`（v0.11.3）
///
/// 对外公开是给 CLI 用的：启动时若 `设备ID` 留空/`default`，CLI 调它生成一次
/// 并写回 config.ini，之后主题就固定了；命令行的 `remote` 模式也用它兜底。
pub fn auto_device_id() -> String {
    remote::sanitize_id(&format!("{}-{}", hostname(), short_rand()))
}

/// 6 位十六进制随机串（拼进 client_id，保证同机多实例不互相踢）
///
/// 不用 `rand` crate：这里只要"够用不撞车"，拿系统时间 + 进程号 + 地址做个简易散列即可，
/// 少引一个依赖（现场离线环境重装依赖很麻烦）。
fn short_rand() -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut h);
    std::process::id().hash(&mut h);
    (&h as *const _ as usize).hash(&mut h);
    format!("{:06x}", h.finish() & 0x00ff_ffff)
}

fn flag(cfg: &AppConfig, key: &str) -> bool {
    cfg.get(key).map(|v| v.trim() == "1").unwrap_or(false)
}

fn text(cfg: &AppConfig, key: &str) -> Option<String> {
    cfg.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn number(cfg: &AppConfig, key: &str) -> Option<u16> {
    text(cfg, key).and_then(|v| v.parse().ok())
}

/// 取出事件循环记下的结束原因（拿不到就给个通用说法）
fn take_why(slot: &Arc<std::sync::Mutex<Option<String>>>) -> String {
    slot.lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "连接已断开".to_string())
}

/// 启动 MQTT 服务（永不返回：内部自带重连）
pub async fn run(
    cfg: MqttConfig,
    gw: Arc<Gateway>,
    env: MqttEnv,
    mut shut: tokio::sync::watch::Receiver<bool>,
) {
    if cfg.tls {
        // 明确报错，不静默降级成明文——现场"以为加密了其实没加密"是事故级问题。
        // 说明：依赖里 rustls 已随 rumqttc 编译进来，但本版还没接"证书校验 + SNI 配置"，
        // 所以这里仍按不支持处理，等 M3 把 CA 配置项补齐再放开。
        warn!(
            "config.ini 里 `是否使用加密 = 1`，但本版 MQTT 还没接 TLS 证书校验，MQTT 不启动。\
             需要加密请先用 1883 明文 + 内网隔离，或等 M3 的 TLS 支持"
        );
        return;
    }
    // ---- 重连节流与日志降噪（v0.8.5）----
    // fails：本轮故障里连续失败了几次（用于指数退避 + 决定该不该出声）
    // down_at：本轮故障起点；None = 现在是好的（还没断，或已稳定恢复）
    let mut fails: u32 = 0;
    let mut down_at: Option<Instant> = None;
    let mut first = true; // 首次启动才打那两行"开始发布/设备 ID"，重连时不再刷

    loop {
        // 热重启：watch 只报"新变化"，所以每轮先自己查一次
        if *shut.borrow() {
            info!("MQTT 收到热重启信号，已断开");
            return;
        }
        // 连上后要打的横幅：正常首连 / 抖动后的"已恢复（断开多久）"
        let announce = match down_at {
            None => "已连接".to_string(),
            Some(t) => format!(
                "已恢复连接（本轮第 {} 次重连，断开约 {} 秒）",
                fails.max(1),
                t.elapsed().as_secs()
            ),
        };
        let end = tokio::select! {
            end = session(&cfg, &gw, &env, first, announce) => end,
            _ = shut.changed() => {
                info!("MQTT 收到热重启信号，已断开");
                return;
            }
        };
        first = false;

        let stable = end.alive >= STABLE;
        let first_fail = fails == 0; // 本轮故障的第一条：只有它值得 WARN
        // 本轮第一次出问题就开始计时（不管"连不上"还是"连上又掉"），恢复横幅用它报断开多久
        if down_at.is_none() {
            down_at = Some(Instant::now());
        }
        if stable {
            // 连上并稳定活过 STABLE：本轮故障结束，退避从最短重新开始
            fails = 0;
            down_at = None;
        }
        fails = fails.saturating_add(1);
        let wait = if stable { RECONNECT_MIN } else { backoff(fails) };

        // 日志降噪：本轮只报第一条 WARN，其后同类重试降到 DEBUG。
        // 网络差时不再每 5 秒刷两行，日志里照样能看出"几点开始断、断了几次、试了多久"。
        if first_fail {
            // 区分"连上过又掉"与"一直连不上"：前者多为链路抖动，后者多是地址/端口/白名单
            warn!(
                "MQTT {}：{}（{}），{} 秒后重连",
                if end.connected { "掉线" } else { "连不上" },
                end.why,
                why_hint(&end.why),
                wait.as_secs()
            );
        } else {
            let down_secs = down_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            debug!(
                "MQTT 仍在重连：{}（第 {} 次失败，本轮已断 {} 秒），{} 秒后再试",
                end.why,
                fails,
                down_secs,
                wait.as_secs()
            );
        }

        // 重连等待也要能被热重启打断，否则改完 broker 地址要干等
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shut.changed() => {
                info!("MQTT 收到热重启信号，已断开");
                return;
            }
        }
    }
}

/// 事件循环任务的"随会话一起结束"包装
///
/// 为什么需要：热重启时 supervisor 会 abort 整个服务 future，`session` 的局部变量
/// 会被 drop，但 `tokio::spawn` 出来的事件循环任务是**独立**的——不 abort 它，
/// 那条 TCP 连接就会一直挂在 broker 上，broker 侧看起来"客户端还在线"。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 启动时要订阅的全部主题
///
/// v0.7.1 起只订阅 `<订阅主题>/#`（MQTT 规范的 `a/#` 包含 `a` 本身），
/// 这样下发、重启、远程管理、心跳全在一个订阅里，也不会重复投递。
/// 例外：如果用户把 `重启主题` 显式配到订阅前缀之外，就额外订阅它（否则永远收不到）。
fn topics(cfg: &MqttConfig) -> Vec<String> {
    let mut v = vec![format!("{}/#", cfg.sub_topic)];
    if let Some(t) = &cfg.restart_topic {
        let inside = *t == cfg.sub_topic || t.starts_with(&format!("{}/", cfg.sub_topic));
        if !inside {
            v.push(t.clone());
        }
    }
    v
}

/// 一次完整会话：连接 → 订阅 → 发布循环；返回即代表连接失效
///
/// `first`：是否首次启动（决定要不要打那两行启动信息，重连时不再刷屏）；
/// `announce`：连上后要打的横幅（首连是"已连接"，抖动恢复是"已恢复连接（断开 N 秒）"）。
async fn session(
    cfg: &MqttConfig,
    gw: &Arc<Gateway>,
    env: &MqttEnv,
    first: bool,
    announce: String,
) -> SessionEnd {
    let started = Instant::now();
    // 这次会话有没有连上过 / 结束时该怎么说明原因，都从事件循环任务里带出来
    let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let why_slot: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let mut opts = MqttOptions::new(&cfg.client_id, &cfg.host, cfg.port);
    opts.set_keep_alive(Duration::from_secs(30));
    opts.set_clean_session(true);
    // 收发上限都抬到配置值：rumqttc 默认各 10KB，点表上千个点位时
    // 一帧 30KB+ 的 JSON 会被它自己在本地就拦下来（错误信息却写"broker 的上限"）
    opts.set_max_packet_size(cfg.max_packet, cfg.max_packet);
    if let (Some(u), Some(p)) = (&cfg.user, &cfg.pass) {
        opts.set_credentials(u, p);
    }
    let (client, mut eventloop) = AsyncClient::new(opts, 64);
    // 网络层超时（v0.8.5）：默认 5 秒既管握手也管 flush，丢一个包就判死。
    // 现场链路 34KB 一帧 + 偶发丢包时，这正是 "Network timeout / Flush timeout" 的来源。
    // 放宽到 15 秒，并打开 TCP_NODELAY（心跳、下发这些小包不等待合并，flush 更快完成）。
    let mut net = eventloop.network_options();
    net.set_connection_timeout(NET_TIMEOUT_SECS);
    net.set_tcp_nodelay(true);
    eventloop.set_network_options(net);

    // 事件循环独立成任务：rumqttc 的 poll() 不适合放进 select!（被取消有丢包风险）
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(32);
    let sub_topics = topics(cfg);
    let sub_for_ev = sub_topics.clone();
    let client_for_ev = client.clone();
    let admin_cfg = cfg.admin.clone();
    let res_topic = admin_cfg.as_ref().map(|a| a.res_topic.clone());
    let req_topic = admin_cfg.as_ref().map(|a| a.req_topic.clone());
    let restart_topic = cfg.restart_topic.clone();
    let password = cfg.password.clone();
    // 自己的应答主题：主连接收到就丢掉（应答由操作台那条连接消费）
    let own_resp = cfg.resp_topic.clone();
    let sub_topic = cfg.sub_topic.clone();
    let exit_for_ev = env.exit.clone();
    let chunk_for_admin = cfg.chunk_limit();
    let up_ev = up.clone();
    let why_ev = why_slot.clone();
    let announce_ev = announce.clone();
    let mut ev_task = AbortOnDrop(tokio::spawn(async move {
        // 结束原因记到槽里，由外层统一打一行（别再这里 warn 一次、外层再 warn 一次）
        let note = |slot: &Arc<std::sync::Mutex<Option<String>>>, s: String| {
            if let Ok(mut g) = slot.lock() {
                *g = Some(s);
            }
        };
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    up_ev.store(true, std::sync::atomic::Ordering::Relaxed);
                    info!("MQTT {}，订阅 {}", announce_ev, sub_for_ev.join(" / "));
                    for t in &sub_for_ev {
                        if let Err(e) = client_for_ev.subscribe(t, QoS::AtLeastOnce).await {
                            warn!("MQTT 订阅 {t} 失败: {e}");
                        }
                    }
                }
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    let topic = p.topic.clone();
                    debug!("MQTT 收到报文（{topic}，{} 字节）", p.payload.len());
                    // ① 远程重启：`<订阅主题>/restart` 上收到 `restart@密码`
                    if restart_topic.as_deref() == Some(topic.as_str()) {
                        let raw = String::from_utf8_lossy(&p.payload).trim().to_string();
                        match parse_restart(&raw, password.as_deref()) {
                            Ok(()) => {
                                warn!("MQTT 收到远程重启指令（含密码校验通过），准备退出");
                                exit_for_ev.request();
                            }
                            Err(e) => warn!("MQTT 重启指令被拒: {e}"),
                        }
                        continue;
                    }
                    // ② 远程管理：主题按设备分层，只有本机 ID 的那条才处理
                    if req_topic.as_deref() == Some(topic.as_str()) {
                        if let (Some(ad), Some(res)) = (admin_cfg.clone(), res_topic.clone()) {
                            let payload = p.payload.to_vec();
                            let cli = client_for_ev.clone();
                            let ex = exit_for_ev.clone();
                            let lim = chunk_for_admin;
                            tokio::spawn(async move {
                                let req: Value = match serde_json::from_str(
                                    &String::from_utf8_lossy(&payload),
                                ) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        warn!("远程管理请求不是合法 JSON: {e}");
                                        return;
                                    }
                                };
                                // 密码校验：`远程密码` 配了就必须带 `auth`
                                if let Some(pw) = ad.ctx.password.as_deref() {
                                    let given = req.get("auth").and_then(|v| v.as_str()).unwrap_or("");
                                    if given != pw {
                                        warn!("远程管理请求密码不对，已拒绝（来自 {topic}）");
                                        let id = req.get("id").cloned().unwrap_or(Value::Null);
                                        let mut v = serde_json::json!({"ok":false,"error":"密码不对或无权限"});
                                        if !id.is_null() {
                                            v["id"] = id;
                                        }
                                        let _ = publish_json(&cli, &res, &v, lim).await;
                                        return;
                                    }
                                }
                                let want_restart = req.get("cmd").and_then(|v| v.as_str())
                                    == Some("restart");
                                let resp = admin::handle(&req, &ad.ctx).await;
                                // 被管端也留一行：这一侧到底收到没有、回了什么
                                // （排查"操作台超时"时，两端日志一对就知道是谁的问题）
                                info!(
                                    "远程管理 收到 cmd={} path={:?} → ok={} {}B",
                                    req.get("cmd").and_then(|v| v.as_str()).unwrap_or("?"),
                                    req.get("path").and_then(|v| v.as_str()).unwrap_or(""),
                                    resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
                                    resp.to_string().len()
                                );
                                if want_restart && resp.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                    // 先把应答发出去再退，不然远端只看到断线
                                    let _ = publish_json(&cli, &res, &resp, lim).await;
                                    warn!("MQTT 远程管理请求退出进程");
                                    ex.request();
                                    return;
                                }
                                if let Err(e) = publish_json(&cli, &res, &resp, lim).await {
                                    warn!("远程管理应答发布失败: {e}");
                                }
                            });
                        }
                        continue;
                    }
                    // ③ 自己的应答主题：主连接不处理（操作台有独立连接在收）
                    if topic == own_resp {
                        continue;
                    }
                    // ④ 子主题（别的设备的 cmd/resp/state）：一律不当下发处理
                    if topic != sub_topic && topic.starts_with(&format!("{sub_topic}/")) {
                        debug!("忽略子主题报文: {topic}");
                        continue;
                    }
                    // ⑤ 普通下发：写 PLC
                    let text = String::from_utf8_lossy(&p.payload).to_string();
                    if tx.send(text).await.is_err() {
                        note(&why_ev, "下发通道关闭".to_string());
                        return;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    // 只记原因，日志由外层按"本轮第一次"的节奏打，避免断线时刷屏
                    note(&why_ev, e.to_string());
                    return;
                }
            }
        }
    }));

    let mut tick = tokio::time::interval(TICK);
    // 首轮立即发：全量模式下 last_full 回拨一个周期；变化模式下这两个值只用于心跳
    let mut last_full = Instant::now() - cfg.interval; // 首轮立即全量
    let mut last_state = Instant::now()
        - if cfg.interval.is_zero() {
            STATE_GAP
        } else {
            cfg.interval
        }; // 首轮立即发心跳
    // 启动信息只在首次连的时候打一次；重连时改成 DEBUG，否则网络差时两行一刷
    let banner = format!(
        "MQTT 开始发布：{}:{} 发布 {}，订阅 {}，{}，单包上限 {}B{}",
        cfg.host,
        cfg.port,
        cfg.pub_topic,
        sub_topics.join(" / "),
        if cfg.interval.is_zero() {
            "仅变化上报（上报间隔 = 0）".to_string()
        } else {
            format!("全量间隔 {:?}", cfg.interval)
        },
        cfg.max_packet,
        if cfg.chunk_bytes > 0 {
            format!("，超过 {}B 自动分片", cfg.chunk_bytes)
        } else {
            String::new()
        }
    );
    let banner2 = format!(
        "MQTT    设备 ID `{}`，管理主题 {} ↔ {}，重启主题 {}，心跳 {}",
        cfg.device_id,
        cfg.cmd_topic,
        cfg.resp_topic,
        cfg.restart_topic.as_deref().unwrap_or("（已关闭）"),
        cfg.state_topic
    );
    if first {
        info!("{banner}");
        info!("{banner2}");
    } else {
        debug!("{banner}");
        debug!("{banner2}");
    }
    // 发布失败也只在本轮第一次 WARN，之后降级（链路差时每 30 秒一条 warn 同样会刷屏）
    let mut pub_warned = false;
    // 会话结束的统一出口：原因 + 有没有连上过 + 活了多久
    let finish = |why: String| SessionEnd {
        why,
        connected: up.load(std::sync::atomic::Ordering::Relaxed),
        alive: started.elapsed(),
    };

    loop {
        tokio::select! {
            // 事件循环退出 → 连接失效，交给外层重连
            _ = &mut ev_task.0 => return finish(take_why(&why_slot)),

            msg = rx.recv() => {
                match msg {
                    Some(text) => handle_downlink(gw, &text),
                    None => return finish("下发通道关闭".to_string()),
                }
            }

            _ = tick.tick() => {
                // 两种上报节奏（v0.9.1）：
                // - `上报间隔 > 0`：按该节奏发**全量**帧，订阅端时序稳定，这是原版语义；
                // - `上报间隔 = 0`：只发**变化**帧——本轮快照里确实有点位变了才发，
                //   报文只带变了的点位（`json_values(true)`），点表大、变化少时能省掉
                //   绝大部分流量；没有任何变化时 `json_values(true)` 返回 `{}`，直接不发。
                // 两种模式下**心跳**固定 STATE_GAP 一次，避免间隔配成 0 后心跳僵在那一刻、
                // 操作台把在线设备误判成离线。
                let now = Instant::now();
                // 写成功回执（v0.9.2）：与上报间隔无关——PLC 一确认就把被写的点单独发一帧，
                // 同拍内多个点、多台 PLC 会打包进同一帧。上位机据此能确认"确实写进去了"。
                let wb = gw.take_write_backs();
                if wb.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                    emit(&client, cfg, &wb, &mut pub_warned).await;
                }
                if cfg.interval.is_zero() {
                    let body = gw.json_values(true);
                    if body != "{}" {
                        emit(&client, cfg, &body, &mut pub_warned).await;
                    }
                } else if now.duration_since(last_full) >= cfg.interval {
                    last_full = now;
                    let body = gw.json_values(false);
                    // v0.11.3：允许 0 台 PLC。空点表时 `json_values` 就是 `{}`，
                    // 以前照样按周期发出去，订阅端会收到一串没有内容的空帧；
                    // 现在和"变化上报"一致：没有点位就不发（心跳仍然照发，操作台能看到在线）。
                    if body != "{}" {
                        emit(&client, cfg, &body, &mut pub_warned).await;
                    }
                }
                // 在线心跳（retained）：操作台一订阅就知道有哪些设备、谁在线
                let state_gap = if cfg.interval.is_zero() {
                    STATE_GAP
                } else {
                    cfg.interval
                };
                if now.duration_since(last_state) >= state_gap {
                    last_state = now;
                    // admin：本机是否开放远程管理。心跳与这个开关无关（不开也能被看到在线），
                    // 带上它，操作台就能把"在线但不可管"直接标在列表里，而不是等 8 秒超时。
                    let state = serde_json::json!({
                        "id": cfg.device_id,
                        "version": env!("CARGO_PKG_VERSION"),
                        "mode": env.supervised,
                        "admin": cfg.admin.is_some(),
                        "points": gw.plcs().iter().map(|p| p.table().len()).sum::<usize>(),
                        "ts": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                    });
                    if let Err(e) = client
                        .publish(&cfg.state_topic, QoS::AtMostOnce, true, state.to_string())
                        .await
                    {
                        debug!("心跳发布失败: {e}");
                    }
                }
            }
        }
    }
}

/// 解析重启指令：`restart` / `restart@密码` / `reboot@密码` / `1` / `exit`
///
/// 配了 `远程密码` 就必须带密码；没配则保持老行为（空 payload 也算重启）。
fn parse_restart(raw: &str, pw: Option<&str>) -> Result<(), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return match pw {
            Some(_) => Err("重启指令需要密码（应写成 restart@密码）".to_string()),
            None => Ok(()),
        };
    }
    let (word, given) = match raw.split_once('@') {
        Some((w, p)) => (w.trim(), Some(p.trim())),
        None => (raw, None),
    };
    let w = word.to_lowercase();
    if !matches!(w.as_str(), "restart" | "reboot" | "1" | "exit") {
        return Err(format!("指令 `{word}` 不认识（用 restart / reboot / 1 / exit）"));
    }
    if let Some(pw) = pw {
        let given = given.ok_or("缺少密码（应写成 restart@密码）")?;
        if given != pw {
            return Err("密码不对".to_string());
        }
    }
    Ok(())
}

/// 发布一帧全量数据；超过阈值就切成多包
///
/// 现场痛点：点位一千多个时一帧 JSON 30KB+，broker 限包（NanoMQ 10KB / EMQX 1MB 都可配），
/// rumqttc 自己也有 10KB 的发送上限。切包后的形状：
///
/// ```json
/// {"__chunk":{"i":1,"n":3},"data":{"SR20@布尔0":1,"SR20@布尔1":0}}
/// ```
///
/// 订阅端按 `i` 拼回去即可（`n` 是这一帧的总包数）；只有一包时仍然是原来的扁平 JSON，
/// 老的上位机不改也不会坏。
/// 发一帧数据，并把"发布失败"的日志降噪
///
/// 链路差时发布失败会连续出现，本轮第一次 WARN、之后 DEBUG（和会话层的降噪一致）。
async fn emit(client: &AsyncClient, cfg: &MqttConfig, body: &Value, warned: &mut bool) {
    if let Err(e) = publish_snapshot(client, cfg, body).await {
        if *warned {
            debug!("MQTT 发布仍失败: {e}");
        } else {
            warn!("MQTT 发布失败: {e}");
            *warned = true;
        }
    }
}

async fn publish_snapshot(client: &AsyncClient, cfg: &MqttConfig, body: &Value) -> Result<(), String> {
    let limit = cfg.chunk_limit();
    let flat = render(&cfg.template, body);
    if flat.len() <= limit {
        return client
            .publish(&cfg.pub_topic, QoS::AtMostOnce, false, flat)
            .await
            .map_err(|e| e.to_string());
    }

    let chunks = split_object(body, limit.saturating_sub(64));
    let n = chunks.len();
    debug!("上报分片：{} 字节 → {} 包（阈值 {}）", flat.len(), n, limit);
    for (i, part) in chunks.into_iter().enumerate() {
        let envelope = serde_json::json!({
            "__chunk": { "i": i + 1, "n": n },
            "data": part,
        });
        let text = render(&cfg.template, &envelope);
        client
            .publish(&cfg.pub_topic, QoS::AtMostOnce, false, text)
            .await
            .map_err(|e| format!("第 {} 包发送失败: {e}", i + 1))?;
    }
    Ok(())
}

/// 按字节预算把 `{点位: 值}` 切成若干份（至少一个键一份，单个键超大也不拆）
fn split_object(body: &Value, budget: usize) -> Vec<Value> {
    let Some(map) = body.as_object() else {
        return vec![body.clone()];
    };
    let mut out = Vec::new();
    let mut cur = serde_json::Map::new();
    let mut size = 0usize;
    for (k, v) in map {
        // 估算这一对的长度：键 + 引号冒号 + 值的序列化
        let pair = serde_json::to_string(&serde_json::json!({ k: v })).unwrap_or_default();
        let add = pair.len().saturating_sub(2); // 去掉外层花括号
        if !cur.is_empty() && size + add > budget {
            out.push(Value::Object(std::mem::take(&mut cur)));
            size = 0;
        }
        cur.insert(k.clone(), v.clone());
        size += add;
    }
    if !cur.is_empty() {
        out.push(Value::Object(cur));
    }
    if out.is_empty() {
        out.push(Value::Object(Default::default()));
    }
    out
}

/// 发布一条 JSON（远程管理应答用）：超长也按阈值切开，避免应答自己把包撑爆
async fn publish_json(
    client: &AsyncClient,
    topic: &str,
    value: &Value,
    limit: usize,
) -> Result<(), String> {
    let text = value.to_string();
    if text.len() <= limit {
        return client
            .publish(topic, QoS::AtLeastOnce, false, text)
            .await
            .map_err(|e| e.to_string());
    }
    // 超长一般只有 get 文件一条（base64）：调用方已经把单块控制得很小，
    // 真到这儿就退化成"整条发不出去"，明确报错比发半截强
    warn!(
        "远程管理应答 {} 字节，超过单包上限 {}，请把 `远程管理分块字节` 调小",
        text.len(),
        limit
    );
    let err = client.publish(topic, QoS::AtLeastOnce, false, text).await;
    match err {
        Ok(()) => Ok(()),
        Err(e) => {
            // rumqttc 会照 broker 广播的 Maximum Packet Size 拒发（NanoMQ/EMQX 默认 10240），
            // 这个错原文只有 "Cannot send packet of size …"，现场看不出该改什么，补一句
            let s = e.to_string();
            if s.contains("maximum packet size") {
                Err(format!(
                    "{s}（broker 限包；把 `远程管理分块字节` 调小到 4000，或调大 broker 的 max_packet_size）"
                ))
            } else {
                Err(s)
            }
        }
    }
}

/// 处理一条下发报文
fn handle_downlink(gw: &Gateway, text: &str) {
    let parsed: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            warn!("MQTT 下发不是合法 JSON（{e}）: {text}");
            return;
        }
    };
    // 兼容两种写法：{"SetProperty":{...}} 与原版的直接字典
    let body = parsed.get("SetProperty").cloned().unwrap_or(parsed);
    for (key, result) in gw.apply_json(&body) {
        match result {
            Ok(()) => info!("MQTT 下发写入 {key} 成功（已入队）"),
            Err(e) => warn!("MQTT 下发写入 {key} 失败: {e}"),
        }
    }
}

/// 套用上报模板：`@@@` → JSON 文本
pub fn render(template: &str, body: &serde_json::Value) -> String {
    let json = body.to_string();
    if template.contains("@@@") {
        template.replace("@@@", &json)
    } else {
        json
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        // 5 → 10 → 20 → 40 → 60（封顶），再往后一直 60
        assert_eq!(backoff(1).as_secs(), 5);
        assert_eq!(backoff(2).as_secs(), 10);
        assert_eq!(backoff(3).as_secs(), 20);
        assert_eq!(backoff(4).as_secs(), 40);
        assert_eq!(backoff(5).as_secs(), 60);
        assert_eq!(backoff(9).as_secs(), 60);
    }

    #[test]
    fn template_replaces_placeholder() {
        let body = serde_json::json!({"plc1@布尔0": 1});
        assert_eq!(
            render("{\"properties\":@@@}", &body),
            "{\"properties\":{\"plc1@布尔0\":1}}"
        );
        // 模板里没有占位符 → 直接发 JSON，避免发出半截字符串
        assert_eq!(render("x", &body), "{\"plc1@布尔0\":1}");
    }

    #[test]
    fn split_keeps_all_keys() {
        let mut m = serde_json::Map::new();
        for i in 0..100 {
            m.insert(format!("PLC@点位{i}"), serde_json::json!(i));
        }
        let body = Value::Object(m);
        let parts = split_object(&body, 200);
        assert!(parts.len() > 1, "应该被切成多片");
        let total: usize = parts
            .iter()
            .map(|p| p.as_object().map(|o| o.len()).unwrap_or(0))
            .sum();
        assert_eq!(total, 100, "切包不能丢点位");
        for p in &parts {
            assert!(p.to_string().len() <= 260, "单片应接近预算: {}", p.to_string().len());
        }
    }

    #[test]
    fn single_huge_key_still_one_piece() {
        let body = serde_json::json!({"a": "x".repeat(500)});
        let parts = split_object(&body, 10);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].as_object().unwrap().len(), 1);
    }
}
