//! WebAPI + 四个内置页面（欢迎 / 配置 / 实时 / 历史）。
//!
//! ## 对外接口（根路径，组态与老客户端用，**不受 `webApi路由` 影响**）
//!
//! | 方法 | 路径 | 说明 |
//! |---|---|---|
//! | GET | `/` | 欢迎页（服务是否活着、接口清单） |
//! | GET | `/get` | 全量数据 `{"plc@点位": 值}`（与原版一致，键名同 MQTT 上报） |
//! | POST/GET | `/set`、`/post` | 下发写入（不校验 Content-Type，JSON/表单/查询串都认） |
//! | GET | `/points` | 点表结构（类型/地址/权限/寄存器地址），组态时对照用 |
//! | GET | `/health` | 在线 PLC 数、各自轮次与 PDU |
//! | GET | `/ws` | **WebSocket** 实时推送（约 2 次/秒） |
//!
//! ## 页面与页面接口（挂在 `webApi路由` 前缀下，默认即根路径）
//!
//! | 方法 | 路径 | 说明 |
//! |---|---|---|
//! | GET | `{前缀}/` | 欢迎页（前缀为空时与 `/` 是同一页） |
//! | GET | `{前缀}/config` | 配置页（协议卡片开关 + 通用参数 + PLC 列表） |
//! | GET | `{前缀}/realtime` | 实时数据页（WebSocket + 自选点位） |
//! | GET | `{前缀}/history` | 历史查询页（分页 100 行 + 列自选 + 导出） |
//! | GET | `{前缀}/api/config` | 返回配置文件路径、原文、可编辑键值、PLC 列表 |
//! | POST | `{前缀}/api/config` | 保存配置：`{"entries":{...},"plcs":[...]}` 或 `{"text":"..."}` |
//! | GET | `{前缀}/api/dbs` | 列出库（PLC）与表 |
//! | GET | `{前缀}/api/tables?db=` | 列出某库的表 |
//! | GET | `{前缀}/api/history?db=&table=&from=&to=&limit=&offset=&count=1` | 历史数据（分页） |
//! | GET | `{前缀}/api/export.csv?...` | 同条件导出 CSV（UTF-8 带 BOM，Excel 直接打开） |
//!
//! 无鉴权：**默认只监听内网地址**（`config.ini` 的 `webApi地址`），
//! 要暴露公网请自己在前面加反向代理与认证。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, RawQuery, Request, State,
    },
    http::{header, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::json;
use tracing::{debug, info, warn};

use s7gw_core::{Gateway, PlcRow, PlcState};
use s7gw_store::Archiver;

pub mod auth;
pub mod hashpass;
pub mod pages;

pub use auth::WebAuth;
/// 明文 → 可写进 config.ini 的密码哈希（v0.8.0，`main` 迁移老明文配置时用）
pub use hashpass::hash_password;
/// 判断 config.ini 里 `Web密码` 的值是不是已经是哈希格式
pub use hashpass::is_hash as is_password_hash;

/// 一个"可热重启的协议服务"句柄
///
/// 配置页保存后，若与这个服务相关的键变了，就 `notify` 一下：
/// 对应的 supervisor 会把旧任务 abort 掉、按新配置重新监听端口。
/// 这样改端口/开关不需要重启整个程序（现场上位机不会看到长时间断线）。
#[derive(Clone)]
pub struct ServiceSwitch {
    /// 页面显示名（"Modbus" / "MQTT" / "IEC104" / "WebAPI"）
    pub label: String,
    /// 与这个服务相关的配置键：任一发生变化就重启它
    pub keys: Vec<String>,
    /// 重启信号
    pub notify: Arc<tokio::sync::Notify>,
}

/// 页面之外的运行时上下文（配置页与数据页要用）
#[derive(Clone)]
pub struct WebContext {
    /// config.ini 的绝对路径
    pub config_path: PathBuf,
    /// 历史归档（可热开关：即使启动时 `归档使能 = 0` 也会传进来，页面上能随时打开）
    pub archiver: Option<Arc<Archiver>>,
    /// 页面与 `/api/*` 的路由前缀：`""` 表示根路径，`"/gw"` 表示挂在 /gw 下
    pub prefix: String,
    /// 各协议服务的热重启句柄（空 = 不提供热重启，只做保存）
    pub services: Vec<ServiceSwitch>,
    /// 热重启信号：WebSocket 长连接也要跟着断开，否则页面在新进程里"假装还连着"
    pub shut: tokio::sync::watch::Receiver<bool>,
    /// 谁在托管本进程：`watchdog` / `systemd` / 空 = 独立运行
    ///
    /// 保存配置后要不要"自动重启"就看它：托管中才敢退出（有人会拉起来），
    /// 独立运行退出了就没人管，只能提示用户手动重启。
    pub supervised: String,
    /// 请求进程重启（等价于 MQTT 远程重启指令：干净退出，交给托管者拉起）
    pub restart_req: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 远程操作台（MQTT 未启用时为空，页面显示"未启用"）
    pub remote: Option<Arc<s7gw_mqtt::RemoteHub>>,
    /// 本机配置里的 `远程密码`
    ///
    /// v0.7.8 起**不再**用它给远程请求自动填 `auth`（那样"不输密码也能操作"）。
    /// 现在只用于页面提示："本机配置里有一份密码，但操作别的设备仍要在页面单独输入"。
    pub remote_password: Option<String>,
    /// 是否"只做远程管理台"（`s7gw remote` 启动）
    ///
    /// 真：本机不采集 PLC、不开 Modbus/IEC104/WebAPI，实时页与历史页必然是空的，
    /// 欢迎页会顶一条说明，免得现场以为"网关坏了"。
    pub remote_only: bool,
    /// 管理界面的登录鉴权（v0.7.9）
    ///
    /// 账户/密码来自 config.ini 的 `Web账户` / `Web密码`（缺省 admin/admin）；
    /// 页面里改密码会写回配置文件并**立刻生效**，不需要重启。
    pub auth: Arc<WebAuth>,
}

/// axum 的共享状态
#[derive(Clone)]
struct AppState {
    gw: Arc<Gateway>,
    ctx: Arc<WebContext>,
}

// =====================================================================
// 服务装配
//
// VC 0.6：把"给机器用的 WebAPI"和"给人看的管理界面"**拆成两个独立服务**。
//
// 为什么拆：以前页面和 `/get` `/post` 挤在同一个端口上，导致两个现场问题——
//   ① `webApi使能 = 0` 想关掉对外接口，结果人也没页面可看了；
//   ② 想给页面换端口，必须连组态那边一起改。拆开以后各管各的：
//      WebAPI 管数据接口，管理服务管页面。
// 老配置（只有一个端口）也不用改：两者配成同一个地址+端口时自动合并成一个服务。
// =====================================================================

fn state_of(gw: Arc<Gateway>, ctx: WebContext) -> AppState {
    AppState {
        gw,
        ctx: Arc::new(ctx),
    }
}

/// 两个服务都要的只读接口：顶栏在线数、点表结构（页面直接用，组态也常拿它对照）
fn r_common() -> Router<AppState> {
    Router::new()
        .route("/points", get(points))
        .route("/health", get(health))
}

/// 对外 WebAPI：**只有数据接口，没有任何页面**
fn r_api() -> Router<AppState> {
    r_common()
        .route("/", get(api_root))
        .route("/get", get(get_values))
        .route("/post", post(post_set).get(get_set))
        .route("/set", post(post_set).get(get_set))
}

/// 管理界面：页面 + 页面接口 + WebSocket
fn r_admin(prefix: &str) -> Router<AppState> {
    let p = prefix.to_string();
    let route = |suffix: &str| format!("{p}{suffix}");
    let history_path = route("/history");
    let mut r = r_common()
        .route("/", get(page_welcome))
        .route("/ws", get(ws_handler))
        // v0.7.9：登录 / 登出 / 改密码（管理界面才要登录，数据接口不要）
        .route(&route("/login"), get(page_login))
        .route(&route("/api/login"), post(api_login))
        .route(&route("/logout"), get(page_logout))
        .route(&route("/api/me"), get(api_me))
        .route(&route("/api/password"), post(api_password))
        .route(&route("/config"), get(page_config))
        .route(&route("/realtime"), get(page_realtime))
        .route(&route("/history"), get(page_history))
        // v0.7.1：远程设备（通过 MQTT 操作别的网关）
        .route(&route("/remote"), get(page_remote))
        .route(&route("/api/remote/devices"), get(api_remote_devices))
        .route(&route("/api/remote/call"), post(api_remote_call))
        // v0.7.9：离线设备可以手工从列表里删掉（retained 心跳删不掉，只能本机遗忘）
        .route(&route("/api/remote/forget"), post(api_remote_forget))
        // 老书签 /data 直接转到新页面
        .route(
            &route("/data"),
            get({
                let to = history_path.clone();
                move || {
                    let to = to.clone();
                    async move { Redirect::temporary(&to) }
                }
            }),
        )
        .route(
            &route("/api/config"),
            get(api_config_get).post(api_config_post),
        )
        .route(&route("/api/dbs"), get(api_dbs))
        .route(&route("/api/tables"), get(api_tables))
        .route(&route("/api/history"), get(api_history))
        // v0.10.4：离开历史页 / 退出登录时回收查询连接（合并 WAL、删 -shm）
        .route(&route("/api/history/close"), get(api_history_close))
        .route(&route("/api/chart"), get(api_chart))
        .route(&route("/api/export.csv"), get(api_export));

    // 前缀非空时再加一个 `{前缀}/`，避免与根路径的 `/` 路由重复注册（axum 会 panic）；
    // 同时把不带尾斜杠的 `{前缀}` 重定向过去，手工敲地址少打一个斜杠也不会 404
    if !p.is_empty() {
        r = r.route(&route("/"), get(page_welcome));
        let to = format!("{p}/");
        r = r.route(
            &p,
            get(move || {
                let to = to.clone();
                async move { Redirect::temporary(&to) }
            }),
        );
    }
    r
}

/// 统一的监听 + 优雅关闭
///
/// `with_graceful_shutdown`：热重启时不硬 abort，先让 axum 停止 accept 并关闭存量连接——
/// 现场表现是浏览器上的"实时数据"会自己重连，Modbus/组态客户端会看到明确的断开。
async fn run_server(
    bind: &str,
    port: u16,
    app: Router,
    mut shut: tokio::sync::watch::Receiver<bool>,
    what: &'static str,
    hint: &'static str,
) -> std::io::Result<()> {
    let addr = format!("{bind}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("{what} 已监听 http://{addr}{hint}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shut.changed().await;
            info!("{what} 收到热重启信号，停止监听并断开存量连接");
        })
        .await
}

/// 启动**对外 WebAPI**（`/get` `/post` `/set` `/points` `/health`）
pub async fn serve_api(
    bind: &str,
    port: u16,
    gw: Arc<Gateway>,
    ctx: WebContext,
    shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let app = r_api()
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .with_state(state_of(gw, ctx));
    run_server(
        bind,
        port,
        app,
        shut,
        "WebAPI",
        "  /get /post /set /points /health（只提供数据接口，页面不在这里）",
    )
    .await
}

/// 启动**管理界面**（欢迎 / 配置 / 实时 / 历史 + `/api/*` + `/ws`）
pub async fn serve_admin(
    bind: &str,
    port: u16,
    gw: Arc<Gateway>,
    ctx: WebContext,
    shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let prefix = normalize(&ctx.prefix);
    let hint: &'static str = if prefix.is_empty() {
        "  /  （欢迎）/config /realtime /history（需登录）"
    } else {
        "  （页面带前缀，见 config.ini 的 管理服务路由）"
    };
    let st = state_of(gw, ctx);
    let app = r_admin(&prefix)
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(st.clone(), gate))
        .with_state(st);
    run_server(bind, port, app, shut, "管理界面", hint).await
}

/// 启动**合并服务**（老配置：WebAPI 与管理界面配成了同一个地址+端口）
pub async fn serve_all(
    bind: &str,
    port: u16,
    gw: Arc<Gateway>,
    ctx: WebContext,
    shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let prefix = normalize(&ctx.prefix);
    let st = state_of(gw, ctx);
    let app = r_admin(&prefix)
        .route("/get", get(get_values))
        .route("/post", post(post_set).get(get_set))
        .route("/set", post(post_set).get(get_set))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(st.clone(), gate))
        .with_state(st);
    run_server(bind, port, app, shut, "Web服务(合并)", "  页面 + /get /post /set 同端口（页面需登录）").await
}

/// WebAPI 根路径：告诉现场"服务活着、接口在哪"，不返回页面
async fn api_root() -> Json<serde_json::Value> {
    Json(json!({
        "service": "s7gw",
        "ok": true,
        "msg": "欢迎使用 s7gw（西门子 S7 / Modbus / MQTT / IEC104 协议转换网关）",
        "endpoints": {
            "GET /get": "全量数据 {\"PLC@点位\": 值}",
            "POST /post": "下发写入（也支持 GET /set?PLC@点位=值）",
            "GET /points": "点表结构",
            "GET /health": "在线状态",
        },
        "pages": "管理界面在 `管理服务端口`（默认 5008），页面：/ /config /realtime /history"
    }))
}

/// 规范化前缀：`""`/`"/"` → 空；`"gw"`/`"/gw/"` → `"/gw"`
fn normalize(raw: &str) -> String {
    let t = raw.trim().trim_matches('/');
    if t.is_empty() {
        String::new()
    } else {
        format!("/{t}")
    }
}

// =====================================================================
// 登录鉴权（v0.7.9）
//
// 只保护**管理界面**（页面 + 页面接口 + WebSocket）。
// `/get` `/post` `/set` `/points` `/health` 这些组态用的数据接口必须免登录：
// 组态软件、PLC 触摸屏没有"会话"这一说，加了登录等于让全现场一起改地址。
// =====================================================================

/// 免登录的路径（相对页面前缀之后）：
/// 登录/登出本身当然要放行，否则没法登录；
/// `/health` `/points` 只是只读状态，顶栏每 3 秒拉一次，拦了页面就没法显示在线数。
const OPEN_PATHS: [&str; 8] = [
    "/login",
    "/api/login",
    "/logout",
    "/health",
    "/points",
    "/get",
    "/post",
    "/set",
];

/// 判定某个请求路径是否免登录
///
/// 带前缀（`管理服务路由 = /gw`）时先剥前缀再比；不在前缀下的路径（合并服务的
/// `/get` 之类）一律放行——它们走的是数据接口那套契约。
fn is_open_path(prefix: &str, path: &str) -> bool {
    let rel = if prefix.is_empty() {
        path
    } else {
        match path.strip_prefix(prefix) {
            Some(r) if r.is_empty() || r.starts_with('/') => r,
            // 不在页面前缀下：数据接口，免登录
            _ => return true,
        }
    };
    OPEN_PATHS.contains(&rel)
}

/// 登录门：没有有效会话就拦下
///
/// - 页面（`Accept: text/html` 或非 `/api/` 路径）→ 302 到登录页，附 `next` 便于登完回原页；
/// - 接口（`/api/*`）→ 401 JSON，前端 `jget` 会把它当"接口异常"弹出来。
async fn gate(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if is_open_path(&st.ctx.prefix, &path) {
        return next.run(req).await;
    }
    let token = auth::cookie_token(
        req.headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok()),
    );
    if st.ctx.auth.valid(&token) {
        return next.run(req).await;
    }
    let rel = if st.ctx.prefix.is_empty() {
        path.clone()
    } else {
        path.strip_prefix(&st.ctx.prefix).unwrap_or(&path).to_string()
    };
    if rel.starts_with("/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "未登录或登录已过期，请刷新页面重新登录" })),
        )
            .into_response();
    }
    let mut to = format!("{}/login", st.ctx.prefix);
    if !rel.is_empty() && rel != "/" {
        to.push_str("?next=");
        to.push_str(&url_encode(&rel));
    }
    Redirect::temporary(&to).into_response()
}

/// 登录页（`?next=` 带上"登完去哪"）
async fn page_login(State(st): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let next = q.get("next").cloned().unwrap_or_default();
    let bad = q.get("bad").map(|v| v == "1").unwrap_or(false);
    let html = pages::login(
        &st.ctx.prefix,
        &next,
        bad,
        st.ctx.auth.uses_default_password(),
    );
    // 登录页不能缓存：否则退出登录后浏览器还从缓存里翻出来，看起来"退不掉"
    ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response()
}

/// 登录：`{"user":"admin","password":"admin"}` → 发 Cookie
async fn api_login(State(st): State<AppState>, body: Bytes) -> Response {
    let v = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return Json(json!({ "ok": false, "error": e })).into_response(),
    };
    let user = v.get("user").and_then(|x| x.as_str()).unwrap_or("");
    let pass = v.get("password").and_then(|x| x.as_str()).unwrap_or("");
    match st.ctx.auth.login(user, pass) {
        Some(token) => {
            info!("管理界面登录成功：{user}");
            (
                [(header::SET_COOKIE, auth::set_cookie(&token, st.ctx.auth.session_ttl()))],
                Json(json!({ "ok": true, "user": user, "next": format!("{}/", st.ctx.prefix) })),
            )
                .into_response()
        }
        None => {
            warn!("管理界面登录失败（账户或密码不对）：{user}");
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "ok": false, "error": "账户或密码不对" })),
            )
                .into_response()
        }
    }
}

/// 登出：清 Cookie 回登录页
async fn page_logout(State(st): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    let token = auth::cookie_token(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()));
    st.ctx.auth.logout(&token);
    // v0.10.4：退出登录时顺手回收历史查询留下的连接（合并 WAL、删 -shm）。
    // 正在归档的库会被 close_idle 跳过，不会打断采集。
    if let Some(a) = st.ctx.archiver.as_ref() {
        let _ = a.close_idle();
    }
    (
        [(header::SET_COOKIE, auth::clear_cookie())],
        Redirect::temporary(&format!("{}/login", st.ctx.prefix)),
    )
        .into_response()
}

/// 当前登录信息（页面用来显示账户、提示"还是默认密码"）
async fn api_me(State(st): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "user": st.ctx.auth.user(),
        "default_password": st.ctx.auth.uses_default_password(),
        "supervised": st.ctx.supervised,
    }))
}

/// 改密码：`{"old":"admin","new":"xxx"}` —— **必须带对原密码**
///
/// 新密码**只以哈希形式**写回 config.ini 的 `Web密码`（v0.8.0：PBKDF2-HMAC-SHA256，
/// 明文既不落盘也不出这个处理链）；内存里的哈希同时替换，所以不重启即生效。
/// 改完所有会话作废，页面要跳回登录页，用新密码重新登。
async fn api_password(State(st): State<AppState>, body: Bytes) -> Response {
    let v = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return Json(json!({ "ok": false, "error": e })).into_response(),
    };
    let old = v.get("old").and_then(|x| x.as_str()).unwrap_or("");
    let new = v.get("new").and_then(|x| x.as_str()).unwrap_or("");
    match st.ctx.auth.change_password(old, new) {
        // Ok 里的值就是"新的哈希串"，直接原样写进配置文件
        Ok(hash) => {
            // 写回 config.ini：只改这一个键，其余键、注释、PLC 列表原样保留
            let saved = s7gw_core::save_config(
                &st.ctx.config_path,
                &[("Web密码".to_string(), hash)],
                None,
            );
            match saved {
                Ok(()) => {
                    info!("管理界面密码已修改，已把新密码的哈希写回 config.ini 的 `Web密码`（所有会话已失效，请用新密码重新登录）");
                    (
                        [(header::SET_COOKIE, auth::clear_cookie())],
                        Json(json!({
                            "ok": true,
                            "relogin": true,
                            "msg": "密码已修改，请用新密码重新登录",
                        })),
                    )
                        .into_response()
                }
                Err(e) => {
                    // 内存里已经改了但落盘失败：告诉用户"本次有效、重启会回退"，
                    // 比回一个"成功"然后重启后密码又变回去要好
                    warn!("密码已改但写回 config.ini 失败: {e}");
                    (
                        [(header::SET_COOKIE, auth::clear_cookie())],
                        Json(json!({
                            "ok": true,
                            "relogin": true,
                            "warning": format!("本次运行内已生效，但写回 config.ini 失败：{e}（重启后会变回原密码）"),
                        })),
                    )
                        .into_response()
                }
            }
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e }))).into_response(),
    }
}

// =====================================================================
// 页面
// =====================================================================

async fn page_welcome(State(st): State<AppState>) -> Html<String> {
    Html(pages::welcome(&st.ctx.prefix, st.ctx.remote_only, st.ctx.remote.is_some()))
}

async fn page_config(State(st): State<AppState>) -> Html<String> {
    Html(pages::config(&st.ctx.prefix, st.ctx.remote.is_some()))
}

async fn page_realtime(State(st): State<AppState>) -> Html<String> {
    Html(pages::realtime(&st.ctx.prefix, st.ctx.remote.is_some()))
}

async fn page_history(State(st): State<AppState>) -> Html<String> {
    Html(pages::history(&st.ctx.prefix, st.ctx.remote.is_some()))
}

async fn page_remote(State(st): State<AppState>) -> Html<String> {
    Html(pages::remote(
        &st.ctx.prefix,
        st.ctx.remote.is_some(),
        &st.ctx.supervised,
    ))
}

/// 已知的远端网关列表（含在线判断），页面每 3 秒拉一次
async fn api_remote_devices(State(st): State<AppState>) -> Json<serde_json::Value> {
    match &st.ctx.remote {
        Some(h) => Json(json!({
            "ok": true,
            "self_id": h.self_id(),
            "base": h.base(),
            "supervised": st.ctx.supervised,
            "devices": h.devices(),
        })),
        None => Json(json!({
            "ok": false,
            "error": "远程操作台未启用：config.ini 里要 `MQTT使能 = 1` 且 `远程操作台使能 = 1`（改完需重启）",
        })),
    }
}

/// 转发一条远程命令：`{"device":"PC-01","cmd":"ls","path":"."}` → 目标网关
///
/// 页面拿到的就是目标网关的原始应答（`{"ok":..,"data":..}` 或 `{"ok":false,"error":..}`），
/// 出错也算"正常返回"，HTTP 状态码统一 200，前端只看 `ok`。
async fn api_remote_call(State(st): State<AppState>, body: Bytes) -> Json<serde_json::Value> {
    let Some(hub) = st.ctx.remote.clone() else {
        return Json(json!({ "ok": false, "error": "远程操作台未启用：config.ini 里要 `MQTT使能 = 1` 且 `远程操作台使能 = 1`（改完需重启）" }));
    };
    let value = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return Json(json!({ "ok": false, "error": e })),
    };
    let device = value
        .get("device")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // v0.7.8：**只认页面填的密码**，不再拿本机 config.ini 的 `远程密码` 兜底。
    //
    // 原来的兜底很危险：操作台自己的配置里也有一份 `远程密码`（现场通常两边写成一样），
    // 于是"没输密码"也能看配置、传文件、重启设备——等于把鉴权做成了摆设。
    // 现在的规则：页面没填 → 直接拒绝，一个字节都不往 broker 发。
    let page_pw = value
        .get("password")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let Some(page_pw) = page_pw else {
        return Json(json!({
            "ok": false,
            "error": "请先填写目标设备的远程密码（对端 config.ini 里的 `远程密码`）",
        }));
    };
    let mut req = value.clone();
    if let Some(obj) = req.as_object_mut() {
        obj.remove("device");
        obj.remove("password");
        // 页面填的密码永远覆盖请求里可能带的 auth，避免绕过
        obj.insert("auth".to_string(), json!(page_pw));
    }
    match hub.call(&device, req).await {
        Ok(v) => Json(v),
        Err(e) => Json(json!({ "ok": false, "error": e })),
    }
}

/// 从设备列表里删掉一台**已经离线**的设备（v0.7.9）
///
/// 为什么需要它：心跳是 broker 上的 **retained** 报文，对端只要发过一次，
/// 这台设备就会永远留在所有操作台的列表里（哪怕它早就报废/换机了）。
/// 操作台本地把它忘掉即可（下次对端真的再上线还会重新出现）；
/// 顺带提醒一句：要彻底清掉 retained，得在对端的 broker 上清，或者对端用同一个 ID 再发一版。
async fn api_remote_forget(State(st): State<AppState>, body: Bytes) -> Json<serde_json::Value> {
    let Some(hub) = st.ctx.remote.clone() else {
        return Json(json!({ "ok": false, "error": "远程操作台未启用" }));
    };
    let v = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return Json(json!({ "ok": false, "error": e })),
    };
    let device = v.get("device").and_then(|x| x.as_str()).unwrap_or("");
    match hub.forget(device) {
        Ok(()) => {
            info!("远程设备列表：已删除离线设备 {device}");
            Json(json!({ "ok": true }))
        }
        Err(e) => Json(json!({ "ok": false, "error": e })),
    }
}

// =====================================================================
// WebSocket：实时数据推送
// =====================================================================

async fn ws_handler(ws: WebSocketUpgrade, State(st): State<AppState>) -> Response {
    let shut = st.ctx.shut.clone();
    ws.on_upgrade(move |socket| ws_loop(socket, st.gw, shut))
}

/// 每 500ms 推一帧完整快照。
///
/// 为什么不"变化才推"：PLC 断线/恢复、点位解析失败这些状态变化也必须让页面看到，
/// 只推变化值反而要前端自己补状态。500ms 一帧全量（几十上百个点也就几十 KB）更省心。
///
/// `shut`：热重启时要主动给页面发 Close 帧——否则服务已经重启了，页面上的推送还在
/// 收旧进程的最后一帧，看起来"一切正常"，实际数据早就不动了。
async fn ws_loop(
    mut socket: WebSocket,
    gw: Arc<Gateway>,
    mut shut: tokio::sync::watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shut.changed() => {
                let _ = socket
                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: 1001, // going away：浏览器会自动重连
                        reason: "服务热重启".into(),
                    })))
                    .await;
                return;
            }
        }
        let mut plcs = Vec::new();
        for st in gw.plcs() {
            let snap = st.snapshot();
            let mut values = serde_json::Map::new();
            for (i, p) in st.table().points.iter().enumerate() {
                if let Some(Some(v)) = snap.values.get(i) {
                    values.insert(p.name.clone(), v.to_json());
                }
            }
            plcs.push(json!({
                "name": st.name(),
                "online": snap.online,
                "pdu": snap.pdu_len,
                "values": values,
            }));
        }
        let frame = json!({
            "type": "snapshot",
            "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
            "plcs": plcs,
        })
        .to_string();
        if socket.send(Message::Text(frame.into())).await.is_err() {
            return; // 页面关掉了
        }
    }
}

// =====================================================================
// 实时数据接口（M2 原有契约，不要改）
// =====================================================================

/// 全量数据
async fn get_values(State(st): State<AppState>) -> Json<serde_json::Value> {
    Json(st.gw.json_values(false))
}

/// 下发写入（POST）
///
/// **故意不使用 `Json<T>` 提取器**：它要求 `Content-Type: application/json`，
/// 否则直接回 415 Unsupported Media Type。现场的组态软件、易语言 HTTP 客户端
/// 根本不带 Content-Type。所以这里收原始字节自己解析：UTF-8 优先、GBK 兜底。
async fn post_set(State(st): State<AppState>, body: Bytes) -> impl IntoResponse {
    debug!("收到 /set 请求，{} 字节", body.len());
    finish_response(&st.gw, &body)
}

/// 下发写入（GET + 查询串）
async fn get_set(State(st): State<AppState>, RawQuery(q): RawQuery) -> impl IntoResponse {
    let raw = q.unwrap_or_default();
    debug!("收到 /set GET 请求: {raw}");
    finish_response(&st.gw, raw.as_bytes())
}

/// 解析请求体 → 下发 → 统一格式化应答
fn finish_response(gw: &Gateway, body: &[u8]) -> (StatusCode, Json<serde_json::Value>) {
    let payload = match parse_body(body) {
        Ok(v) => v.get("SetProperty").cloned().unwrap_or(v),
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": {},
                    "errors": { "*": e },
                    "failed": 1,
                    "hint": "支持三种写法：{\"plc@点位\":值} / {\"SetProperty\":{...}} / plc@点位=值&..."
                })),
            );
        }
    };

    let results = gw.apply_json(&payload);
    let failed = results.iter().filter(|(_, r)| r.is_err()).count();
    let mut ok_map = serde_json::Map::new();
    let mut err_map = serde_json::Map::new();
    for (key, r) in results {
        match r {
            Ok(()) => {
                ok_map.insert(key, json!(true));
            }
            Err(e) => {
                err_map.insert(key, json!(e));
            }
        }
    }
    let body = json!({
        "ok": ok_map,
        "errors": err_map,
        "failed": failed,
    });
    if failed > 0 {
        (StatusCode::BAD_REQUEST, Json(body))
    } else {
        (StatusCode::OK, Json(body))
    }
}

/// 点表结构
async fn points(State(st): State<AppState>) -> Json<serde_json::Value> {
    let list: Vec<serde_json::Value> = st.gw.plcs().iter().map(plc_points).collect();
    Json(json!({ "plcs": list }))
}

fn plc_points(st: &Arc<PlcState>) -> serde_json::Value {
    let table = st.table();
    let map = st.mb_map();
    let list: Vec<serde_json::Value> = table
        .points
        .iter()
        .map(|p| {
            let entry = map.regs.iter().find(|e| e.point == p.index);
            let coil = map.coils.iter().find(|e| e.point == p.index);
            json!({
                "name": p.name,
                "full_name": p.full_name(&table.plc_name),
                "type": p.dtype.as_str(),
                "addr": p.addr.to_string(),
                "area": p.addr.area.label(),
                "byte": p.addr.byte,
                "bit": p.addr.bit,
                "access": p.access.label(),
                "mb_reg": entry.map(|e| e.reg),
                "mb_regs": entry.map(|e| e.regs),
                "mb_coil": coil.map(|e| e.coil),
                "ioa": p.ioa,
                // BACnet 实例号：点表第 10 列；留空时实际用的是 ioa（前端照此显示即可）
                "bacnet": p.bacnet.or(p.ioa),
                "bacnet_from_column": p.bacnet.is_some(),
                "archive_table": p.archive_table,
            })
        })
        .collect();
    json!({
        "plc": table.plc_name,
        "modbus_id": table.mb_id,
        "reg_count": map.reg_count,
        "coil_count": map.coil_count,
        "points": list,
    })
}

/// 健康检查
async fn health(State(st): State<AppState>) -> Json<serde_json::Value> {
    let (online, total) = st.gw.online_count();
    let detail: Vec<serde_json::Value> = st
        .gw
        .plcs()
        .iter()
        .map(|st| {
            let snap = st.snapshot();
            json!({
                "plc": st.name(),
                "online": snap.online,
                "seq": snap.seq,
                "pdu": snap.pdu_len,
                "read_requests": snap.read_requests,
                "ok_points": snap.ok_count(),
                "points": st.table().len(),
                "note": snap.note,
            })
        })
        .collect();
    Json(json!({
        "ok": total > 0 && online == total,
        "online": online,
        "total": total,
        "plcs": detail,
    }))
}

// =====================================================================
// 配置页接口
// =====================================================================

/// 读配置：原文 + 可编辑键值 + PLC 列表
async fn api_config_get(State(st): State<AppState>) -> Json<serde_json::Value> {
    let path = &st.ctx.config_path;
    let text = s7gw_core::config::read_text(path).unwrap_or_default();
    let view = s7gw_core::config::soft_view(path);
    Json(json!({
        "path": path.display().to_string(),
        "text": text,
        "entries": view.entries,
        "plcs": view.plcs,
        "note": view.note,
        "prefix": st.ctx.prefix,
        "archiving": st.ctx.archiver.as_ref().map(|a| a.is_enabled()),
    }))
}

/// 保存配置：`{"text": "..."}` 整份覆盖，或 `{"entries": {...}, "plcs": [...]}` 定点改
async fn api_config_post(State(st): State<AppState>, body: Bytes) -> impl IntoResponse {
    let value = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e }))),
    };
    let path = st.ctx.config_path.clone();

    // ---- 1) 整份原文覆盖 ----
    if let Some(text) = value.get("text").and_then(|v| v.as_str()) {
        let before = s7gw_core::load_config_no_plc(&path).ok();
        return match save_raw(&path, text) {
            Ok(()) => {
                info!("配置文件已被 Web 页整份改写（备份 config.ini.bak）");
                // 整份改写同样走"有没有真变化"的判断，避免点了保存就白重启一次
                let after = s7gw_core::load_config_no_plc(&path).ok();
                let diff = match (&before, &after) {
                    (Some(b), Some(a)) => s7gw_core::diff_config(b, a),
                    _ => s7gw_core::ConfigDiff::default(),
                };
                // 整份改写也可能只动了 `归档使能`：它同样是运行期键，要立刻生效（关闭时连带断库）
                let archive_closed = match &after {
                    Some(a) if diff.changed.iter().any(|k| k == "归档使能") => apply_archive_switch(
                        &st,
                        a.get("归档使能").map(|v| v.trim() == "1").unwrap_or(false),
                    ),
                    _ => None,
                };
                let supervised = st.ctx.supervised.clone();
                if diff.is_empty() {
                    info!("配置整份保存：内容与运行中的配置一致，不重启");
                    return (StatusCode::OK, Json(json!({
                        "ok": true, "action": "none", "supervised": supervised,
                        "note": "内容与当前配置一致，未做任何重启",
                    })));
                }
                // 与定点改走同一套分类（v0.8.7）：只改服务参数时不该重启整个进程
                let (need_proc, svc_keys) = classify_changes(&st, &diff);
                if need_proc {
                    // 要重启进程了：先把历史库连接关干净再退（理由见 store::Archiver::close_all）
                    close_archive_conns(&st, "整份改写需要重启进程");
                    if !supervised.is_empty() {
                        info!("配置整份改写需要重启进程：{}（托管者：{}）", diff.summary(), supervised);
                        if let Some(req) = st.ctx.restart_req.clone() {
                            tokio::spawn(async move {
                                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                                req();
                            });
                        }
                        return (StatusCode::OK, Json(json!({
                            "ok": true, "action": "restart", "supervised": supervised,
                            "changed": diff.changed, "plcs_changed": diff.plcs_changed,
                            "note": format!("{} 需要重启进程；已请求重启，几秒后请重新登录", diff.summary()),
                        })));
                    }
                    warn!("配置整份改写需要重启进程：{}，当前独立运行，请手动重启", diff.summary());
                }
                // 只要涉及服务键，就把对应服务热重启一次（整份改写的兜底）
                let mut restarted: Vec<String> = Vec::new();
                for svc in &st.ctx.services {
                    if svc.keys.iter().any(|k| svc_keys.iter().any(|c| c == k)) {
                        svc.notify.notify_waiters();
                        restarted.push(svc.label.clone());
                    }
                }
                (StatusCode::OK, Json(json!({
                    "ok": true,
                    "action": if need_proc { "manual" } else if !restarted.is_empty() { "service" } else { "hot" },
                    "supervised": supervised,
                    "changed": diff.changed,
                    "plcs_changed": diff.plcs_changed,
                    "restarted": restarted,
                    "archive_closed": archive_closed,
                })))
            }
            Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e }))),
        };
    }

    // ---- 2) 键值 + PLC 列表定点改 ----
    let mut scalars: Vec<(String, String)> = Vec::new();
    if let Some(entries) = value.get("entries").and_then(|v| v.as_object()) {
        for (k, v) in entries {
            let s = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if k.trim().is_empty() {
                continue;
            }
            scalars.push((k.clone(), s));
        }
    }
    let mut plcs: Option<Vec<PlcRow>> = None;
    if let Some(arr) = value.get("plcs").and_then(|v| v.as_array()) {
        let mut rows = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            let get = |k: &str| item.get(k).map(|v| v.clone());
            let name = get("name")
                .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| Some(v.to_string())))
                .unwrap_or_default();
            let ip = get("ip")
                .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| Some(v.to_string())))
                .unwrap_or_default();
            let csv = get("csv")
                .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| Some(v.to_string())))
                .unwrap_or_default();
            if name.trim().is_empty() || ip.trim().is_empty() || csv.trim().is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": format!("第 {} 台 PLC 的名称/IP/点位表不能为空", i + 1) })),
                );
            }
            let num = |k: &str| item.get(k).and_then(|v| v.as_u64()).unwrap_or(0) as u8;
            // 启用开关：缺省视为启用（老页面/老客户端不带这个字段时行为不变）
            let enabled = match item.get("enabled") {
                Some(serde_json::Value::Bool(b)) => *b,
                Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(1) != 0,
                Some(serde_json::Value::String(s)) => s.trim() != "0" && !s.trim().is_empty(),
                _ => true,
            };
            rows.push(PlcRow {
                ip: ip.replace(' ', ""),
                mb_id: num("mb_id"),
                name,
                csv,
                rack: num("rack"),
                slot: num("slot"),
                // v0.10.0：南向协议。空 = s7（写回时不多出第 7 个字段，老配置格式不变）
                protocol: item
                    .get("protocol")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                enabled,
            });
        }
        // v0.11.3：允许 PLC 列表为空（现场把最后一台删掉 / 新机还没配），
        // 空列表保存后按“PLC 列表变更”走进程重启，重启后只开管理页面。
        // 以前这里直接 400 拒绝，等于“删不掉最后一台”。
        plcs = Some(rows);
    }

    // 保存前的快照：用来判断"端口/开关"有没有变，变了才好决定重启哪个服务
    let before = s7gw_core::load_config_no_plc(&path).ok();

    match s7gw_core::save_config(&path, &scalars, plcs.as_deref()) {
        Ok(()) => {
            info!(
                "配置文件已更新（{} 项参数{}）",
                scalars.len(),
                if plcs.is_some() { "，PLC 列表已重写" } else { "" }
            );
            // 归档开关可热生效：写完立刻改运行期标志，页面不用等重启
            // 关掉时要顺手把已打开的库连接关干净（v0.8.8）——否则 `xx.db-wal` / `xx.db-shm`
            // 会一直挂在磁盘上占着句柄，直到进程退出，看着就像"归档关了但数据库没断"。
            let mut archive_closed: Option<usize> = None;
            for (k, v) in &scalars {
                if k == "归档使能" {
                    archive_closed = apply_archive_switch(&st, v.trim() == "1");
                }
            }
            // 写回后立刻回读校验：写坏了要当场告诉用户，而不是等下次启动
            let after = match s7gw_core::load_config_no_plc(&path) {
                Ok(c) => c,
                Err(e) => {
                    return (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "warning": format!("已保存，但重新解析失败：{e}") })),
                    )
                }
            };
            // ---- 变化判定：没变化就不动，有变化就按"能不能热生效"分流 ----
            // 现场原话："我改完点了保存，到底生不生效？" —— 所以这里每一条都要在控制台留痕。
            let diff = match &before {
                Some(b) => s7gw_core::diff_config(b, &after),
                None => s7gw_core::ConfigDiff::default(),
            };
            // ---- 变化分类（v0.8.7）----
            // ① 运行期键（`HOT_KEYS`，目前只有 `归档使能`）→ 直接改标志，不重启任何东西；
            // ② 命中某个服务的键表（Modbus / MQTT / IEC104 / WebAPI / 管理界面）→ 只热重启那个服务；
            // ③ PLC 列表、采集频率、其余通用参数 → 只能重启进程。
            //
            // 之前这里用的是 `diff.needs_restart()`：只要不是 `归档使能` 就重启进程，
            // 结果改个 broker 地址、改个 Modbus 端口也把整个网关重启一遍（采集要断一次），
            // 现场反馈"现在什么都要重启"——分类就是修这个。
            let (need_proc, svc_keys) = classify_changes(&st, &diff);
            let supervised = st.ctx.supervised.clone();
            if diff.is_empty() {
                info!("配置保存：值没有变化，不重启、不热重启（{} 项参数已比对）", scalars.len());
                return (StatusCode::OK, Json(json!({
                    "ok": true,
                    "action": "none",
                    "supervised": supervised,
                    "note": "参数没有变化，未做任何重启",
                })));
            }
            if need_proc {
                // 需要重启进程：PLC 列表 / 采集周期 / 通用参数
                //
                // 先把历史库连接关干净（v0.8.6）：被停用的那台 PLC 下次启动不会再打开它，
                // 若这里不关，它的 `xx.db-wal` / `xx.db-shm` 会永远留在磁盘上。
                close_archive_conns(
                    &st,
                    if diff.plcs_changed {
                        "PLC 列表变更（有 PLC 被停用/改动）"
                    } else {
                        "通用参数变更（采集周期等）"
                    },
                );
                if !supervised.is_empty() {
                    info!(
                        "配置变更需要重启进程：{}（托管者：{}，约 3 秒后自动拉回）",
                        diff.summary(),
                        supervised
                    );
                    if let Some(req) = st.ctx.restart_req.clone() {
                        // 先让 HTTP 响应发出去，再退出——否则页面只会看到"连接被重置"
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                            req();
                        });
                    }
                    return (StatusCode::OK, Json(json!({
                        "ok": true,
                        "action": "restart",
                        "supervised": supervised,
                        "changed": diff.changed,
                        "plcs_changed": diff.plcs_changed,
                        "note": format!("{} 需要重启进程才能生效；已请求重启，{} 会在几秒内把网关拉回来，之后请重新登录",
                                        diff.summary(), supervised),
                    })));
                }
                // 独立运行：退了就没人拉起，只能"尽力热生效 + 明确告知"
                warn!(
                    "配置变更需要重启进程才能完全生效：{}。当前是独立运行（无看门狗/systemd），\
                     所以只做了协议服务热重启；请手动重启，或改用 `s7gw watchdog -c config.ini` 启动",
                    diff.summary()
                );
            } else {
                info!("配置变更可在运行期生效：{}", diff.summary());
            }
            // ---- 协议服务热重启 ----
            // 只重启"相关键真的变了"的服务：改 MQTT 的 broker 不该把 Modbus 主站踢下线。
            // 走到这里的只有两种：③ 的独立运行兜底、② 的服务级改动。
            let mut restarted: Vec<String> = Vec::new();
            for svc in &st.ctx.services {
                // 只认"确实属于服务键"的那些变化，`归档使能` 之类的运行期键不触发服务重启
                let changed = svc.keys.iter().any(|k| svc_keys.iter().any(|c| c == k));
                if changed {
                    svc.notify.notify_waiters();
                    restarted.push(svc.label.clone());
                }
            }
            if !restarted.is_empty() {
                info!("配置变更，热重启协议服务：{}", restarted.join("、"));
            }
            let mut body = json!({ "ok": true, "supervised": supervised });
            body["changed"] = json!(diff.changed);
            body["plcs_changed"] = json!(diff.plcs_changed);
            if !restarted.is_empty() {
                body["restarted"] = json!(restarted);
            }
            // 归档关闭时关了几个库连接：前端要能明确告诉现场"库确实断了"
            if let Some(n) = archive_closed {
                body["archive_closed"] = json!(n);
            }
            if need_proc {
                body["action"] = json!("manual");
                body["note"] = json!(format!(
                    "{} 需要重启进程才能生效。当前是独立运行（没有看门狗/systemd），请手动重启",
                    diff.summary()
                ));
            } else if !restarted.is_empty() {
                // 服务级热重启：采集和 PLC 连接不断，上位机只会看到该协议服务重连一次
                body["action"] = json!("service");
                body["note"] = json!(format!(
                    "{}；已热重启 {}（其它服务未动）",
                    diff.summary(),
                    restarted.join("、")
                ));
            } else {
                body["action"] = json!("hot");
                body["note"] = json!(format!("{} 已在运行期生效", diff.summary()));
            }
            (StatusCode::OK, Json(body))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": e.to_string() }))),
    }
}

/// 整份原文覆盖（先写临时文件校验，通过才替换，并备份原文件）
fn save_raw(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("ini.new");
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("写临时文件失败: {e}"))?;
    // 用真正的解析器校验：格式错、括号没闭合、PLC 重复都会在这里被拦下
    if let Err(e) = s7gw_core::load_config(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("配置校验失败：{e}"));
    }
    let bak = path.with_extension("ini.bak");
    let _ = std::fs::copy(path, &bak);
    std::fs::rename(&tmp, path).map_err(|e| format!("替换 config.ini 失败: {e}"))?;
    Ok(())
}

// =====================================================================
// 历史数据接口
// =====================================================================

/// 把一次配置变化分成三类（v0.8.7）
///
/// 返回 `(是否必须重启进程, 属于某个服务的键)`：
/// - 命中 `HOT_KEYS`（目前只有 `归档使能`）→ 两边都不收，直接运行期生效；
/// - 命中某个服务的键表 → 收进 `svc_keys`，只热重启那个服务（采集、PLC 连接不断）；
/// - 都不命中，或 PLC 列表变了 → 必须重启进程。
///
/// 为什么不再用 `diff.needs_restart()`：那是"非热生效键即重启进程"的一刀切，
/// 改 broker 地址、改 Modbus 端口都会把整个网关重启一遍，现场体感就是"保存一下全断"。
fn classify_changes(st: &AppState, diff: &s7gw_core::ConfigDiff) -> (bool, Vec<String>) {
    let mut need_proc = diff.plcs_changed;
    let mut svc_keys: Vec<String> = Vec::new();
    for k in &diff.changed {
        if s7gw_core::HOT_KEYS.contains(&k.as_str()) {
            continue;
        }
        if st.ctx.services.iter().any(|s| s.keys.iter().any(|x| x == k)) {
            svc_keys.push(k.clone());
        } else {
            need_proc = true;
        }
    }
    (need_proc, svc_keys)
}

/// 把 `归档使能` 立刻生效（v0.8.8）
///
/// - 打开：只改标志，下一轮归档周期就开始写库；
/// - 关闭：`disable()` 一起把已打开的库连接全关掉（WAL 合并回主库、`-wal`/`-shm` 删掉）。
///   只 `set_enabled(false)` 会让连接一直挂在缓存里，磁盘上那些 `-wal`/`-shm` 得到进程退出才消失。
///
/// 返回（关闭时）真正断开的库连接数，供页面提示用。
fn apply_archive_switch(st: &AppState, on: bool) -> Option<usize> {
    let a = st.ctx.archiver.as_ref()?;
    if on {
        a.set_enabled(true);
        info!("归档已被 Web 页切换为 开启（下一轮归档周期开始写库）");
        None
    } else {
        let n = a.disable();
        info!("归档已被 Web 页切换为 关闭，已断开 {n} 个历史库连接（WAL 已合并回主库）");
        Some(n)
    }
}

/// 重启进程前把历史库连接关干净
///
/// SQLite 的 `-wal` / `-shm` 是"最后一个连接正常关闭"时才清理的。配置保存后进程要重启，
/// 若此时连接还开着（尤其是刚被停用的那台 PLC），新进程不会再打开它，
/// 磁盘上就永远留着 `xx.db-wal` / `xx.db-shm`——现场看起来就是"数据库没优雅断开"。
fn close_archive_conns(st: &AppState, why: &str) {
    if let Some(a) = st.ctx.archiver.as_ref() {
        let n = a.close_all();
        if n > 0 {
            info!("归档    关闭 {n} 个历史库连接（WAL 已合并回主库）：{why}");
        }
    }
}

fn archiver(st: &AppState) -> Result<&Arc<Archiver>, (StatusCode, Json<serde_json::Value>)> {
    st.ctx.archiver.as_ref().ok_or_else(|| {
        (
            StatusCode::OK,
            Json(json!({ "error": "历史归档不可用（sqlite_data 目录创建失败），请查看 logs/run.log" })),
        )
    })
}

async fn api_dbs(State(st): State<AppState>) -> Response {
    let Ok(arch) = archiver(&st) else {
        return Json(json!({ "error": "历史归档不可用" })).into_response();
    };
    let dbs: Vec<serde_json::Value> = arch
        .list_dbs()
        .into_iter()
        .map(|d| {
            json!({
                "name": d.name,
                "path": d.path.display().to_string(),
                "size": d.size,
                "tables": d.tables,
            })
        })
        .collect();
    Json(json!({
        "root": arch.root().display().to_string(),
        "enabled": arch.is_enabled(),
        "dbs": dbs,
    }))
    .into_response()
}

async fn api_tables(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok(arch) = archiver(&st) else {
        return Json(json!({ "tables": [] })).into_response();
    };
    let db = q.get("db").cloned().unwrap_or_default();
    let tables = arch
        .list_dbs()
        .into_iter()
        .find(|d| d.name == db)
        .map(|d| d.tables)
        .unwrap_or_default();
    Json(json!({ "tables": tables })).into_response()
}

/// 离开历史页 / 退出登录时回收查询用的库连接（v0.10.4）
///
/// 前端在 `pagehide`（关页、切页、刷新）和点"退出"时各调一次。
/// 返回 `closed` = 收尾了几个空闲库；正在归档的库会被跳过，不影响采集。
async fn api_history_close(State(st): State<AppState>) -> Response {
    let Ok(arch) = archiver(&st) else {
        return Json(json!({ "ok": false, "error": "历史归档不可用" })).into_response();
    };
    let n = arch.close_idle();
    Json(json!({ "ok": true, "closed": n })).into_response()
}

async fn api_history(
    State(st): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok(arch) = archiver(&st) else {
        return Json(json!({ "error": "历史归档不可用" })).into_response();
    };
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    let limit = get("limit").parse::<usize>().unwrap_or(100).clamp(1, 5000);
    let offset = get("offset").parse::<usize>().unwrap_or(0);
    let (db, table, from, to) = (get("db"), get("table"), get("from"), get("to"));

    // 先算总数（页面要"共 N 条"和总页数）；算失败不影响拿数据。
    // v0.9.2：历史页切表时只要列名（`count=0`），不必为一次列表问价去扫全表。
    let total = if get("count").trim() == "0" {
        None
    } else {
        arch.count(&db, &table, &from, &to).ok()
    };
    match arch.query_page(&db, &table, &from, &to, limit, offset) {
        Ok((columns, rows)) => Json(json!({
            "columns": columns,
            "rows": rows,
            "total": total,
            "limit": limit,
            "offset": offset,
        }))
        .into_response(),
        Err(e) => Json(json!({ "error": e })).into_response(),
    }
}

/// 图表聚合：`?db=&table=&from=&to=&fields=a,b&bucket=auto|秒&points=最大点数`
async fn api_chart(State(st): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Ok(arch) = archiver(&st) else {
        return Json(json!({ "error": "历史归档不可用" })).into_response();
    };
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    let fields: Vec<String> = get("fields")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let bucket_raw = get("bucket");
    let bucket = if bucket_raw.is_empty() || bucket_raw == "auto" {
        0
    } else {
        bucket_raw.parse::<i64>().unwrap_or(0).clamp(0, 31_536_000)
    };
    let points = get("points").parse::<usize>().unwrap_or(240).clamp(20, 2000);
    match arch.chart(
        &get("db"),
        &get("table"),
        &get("from"),
        &get("to"),
        &fields,
        bucket,
        points,
    ) {
        Ok(data) => {
            // v0.8.3：告诉前端每一列"到底是什么数"
            //
            // 归档库里所有数据列都建成了 TEXT（见 store::ensure_table），存的又是
            // `Value::display()` 的文本，所以 SQL 层分不出 int 和 real；这边按点表
            // 里的 dtype 回填，前端才知道该显示 12 还是 12.00。点表里找不到（点被改名、
            // 查的是老库）就退回 "real"，宁可多显示小数，也不要把浮点截成整数。
            let db = get("db");
            let table = get("table");
            let kinds: Vec<&str> = data
                .fields
                .iter()
                .map(|f| chart_kind(&st.gw, &db, &table, f))
                .collect();
            Json(json!({
                "fields": data.fields,
                "times": data.times,
                "values": data.values,
                "total": data.total,
                "bucket_secs": data.bucket_secs,
                "kinds": kinds,
            }))
            .into_response()
        }
        Err(e) => Json(json!({ "error": e })).into_response(),
    }
}

/// 一列该按整数还是小数显示：`"int"` / `"real"`
///
/// `plc` 是库名（= PLC 名），`table` 是归档表名（= 点位上的 `archive_table`）。
/// Bool/Byte/Int/Word/DInt/DWord 都算整数；只有 Real 是浮点。
fn chart_kind(gw: &Gateway, plc: &str, table: &str, field: &str) -> &'static str {
    let Some(st) = gw.by_name(plc) else {
        return "real";
    };
    for p in st.table().points.iter() {
        if p.name != field {
            continue;
        }
        // 点位可能只归档到某一张表；表名对不上就说明是另一个点（同名不同表）
        if let Some(t) = p.archive_table.as_deref() {
            if t != table {
                continue;
            }
        }
        return match p.dtype {
            s7gw_core::DataType::Real => "real",
            _ => "int",
        };
    }
    "real"
}

async fn api_export(State(st): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {    let Ok(arch) = archiver(&st) else {
        return (StatusCode::OK, "历史归档不可用").into_response();
    };
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    let limit = get("limit").parse::<usize>().unwrap_or(100_000);
    // v0.9.1：只导出页面上勾选的列；`fields` 缺省/空 = 全部列（兼容旧链接与手工调用）
    let fields: Vec<String> = get("fields")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    match arch.export_csv(
        &get("db"),
        &get("table"),
        &get("from"),
        &get("to"),
        &fields,
        limit,
    ) {
        Ok(csv) => {
            let name = format!(
                "{}_{}.csv",
                get("db").replace(['/', '\\'], "_"),
                get("table").replace(['/', '\\'], "_")
            );
            (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename*=UTF-8''{}", url_encode(&name)),
                    ),
                ],
                csv,
            )
                .into_response()
        }
        Err(e) => {
            warn!("导出 CSV 失败: {e}");
            (StatusCode::BAD_REQUEST, e).into_response()
        }
    }
}

/// 最小百分号编码（文件名里可能有中文）
fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// =====================================================================
// 宽松解析（与 M2 一致：不依赖 Content-Type）
// =====================================================================

/// 宽松解析请求体：JSON 对象 / `a=1&b=2` 表单 / `d={...}` 包一层
fn parse_body(bytes: &[u8]) -> Result<serde_json::Value, String> {
    let text = decode_text(bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("请求体为空（POST 需要带 JSON 或表单内容）".to_string());
    }

    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed)
            .map_err(|e| format!("JSON 解析失败: {e}（原文前 120 字符: {}）", head(trimmed, 120)));
    }

    if trimmed.contains('=') {
        let mut map = serde_json::Map::new();
        for pair in trimmed.split('&') {
            if pair.trim().is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = url_decode(k.trim());
            let val = url_decode(v.trim());
            if key.is_empty() {
                continue;
            }
            if matches!(key.as_str(), "d" | "data" | "json") && val.trim_start().starts_with('{') {
                if let Ok(inner) = serde_json::from_str::<serde_json::Value>(val.trim()) {
                    return Ok(inner);
                }
            }
            map.insert(key, serde_json::Value::String(val));
        }
        if map.is_empty() {
            return Err(format!("表单内容为空: {}", head(trimmed, 120)));
        }
        return Ok(serde_json::Value::Object(map));
    }

    Err(format!(
        "无法识别的请求体（前 120 字符）: {}",
        head(trimmed, 120)
    ))
}

fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 请求体解码：UTF-8 优先，失败回退 GBK（易语言/部分组态默认 GBK）
fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (cow, _, _) = encoding_rs::GBK.decode(bytes);
            cow.into_owned()
        }
    }
}

/// 最小 URL 解码（`%XX` 与 `+`），按字节处理，遇到非法序列原样保留
fn url_decode(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_json_body() {
        let v = parse_body(br#"{"SR21@int0":123}"#).unwrap();
        assert_eq!(v["SR21@int0"], serde_json::json!(123));
    }

    #[test]
    fn parse_form_body() {
        let v = parse_body(b"SR21@int0=777&SR21@bool0=1").unwrap();
        assert_eq!(v["SR21@int0"], serde_json::json!("777"));
        assert_eq!(v["SR21@bool0"], serde_json::json!("1"));
    }

    #[test]
    fn parse_form_with_json_in_d() {
        let v = parse_body(br#"d={"SR21@int0":5}"#).unwrap();
        assert_eq!(v["SR21@int0"], serde_json::json!(5));
    }

    #[test]
    fn parse_gbk_body() {
        // "SR21@整数0=1" 的 GBK 编码：整=D5FB 数=CAFD
        let mut raw = b"SR21@".to_vec();
        raw.extend_from_slice(&[0xD5, 0xFB, 0xCA, 0xFD]);
        raw.extend_from_slice(b"0=1");
        let v = parse_body(&raw).unwrap();
        assert_eq!(v["SR21@整数0"], serde_json::json!("1"));
    }

    #[test]
    fn empty_body_is_error() {
        assert!(parse_body(b"   ").is_err());
        assert!(parse_body(b"hello").is_err());
    }

    #[test]
    fn url_decode_works() {
        assert_eq!(url_decode("%E4%B8%AD"), "中");
        assert_eq!(url_decode("a+b"), "a b");
        assert_eq!(url_decode("%zz"), "%zz");
    }

    #[test]
    fn prefix_is_normalized() {
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("/"), "");
        assert_eq!(normalize(" gw "), "/gw");
        assert_eq!(normalize("/gw/"), "/gw");
    }
}
