//! MQTT 远程管理：远程看/传文件、远程改配置、远程重启。
//!
//! ## 为什么用 MQTT 而不是再开一个 HTTP 口
//!
//! 边缘网关往往只放通一个方向（网关 → 云），HTTP 进不来；MQTT 是**已经连着的**那条链路，
//! 复用它就不用在现场再开端口、再配防火墙。
//!
//! ## 协议（一个请求一个应答，靠 `id` 对上）
//!
//! ```text
//! 请求  →  <远程管理主题>            {"id":"1","cmd":"ls","path":"logs"}
//! 应答  →  <远程管理应答主题>        {"id":"1","ok":true,"data":{...}}
//! ```
//!
//! | cmd | 参数 | 说明 |
//! |---|---|---|
//! | `ping` | - | 探活，回版本、根目录、是否允许写 |
//! | `ls` | `path`、`offset`、`limit` | 列目录（分页：默认 ≤100 条且 ≤8KB，避开 broker 限包） |
//! | `get` | `path`、`offset`、`max` | 读一段，回 base64（默认 6KB 一段，避开 broker 限包） |
//! | `put` | `path`、`offset`、`b64`、`eof` | 写一段，`offset=0` 覆盖建新文件 |
//! | `rm` | `path` | 删文件（要 `远程管理允许写 = 1`） |
//! | `mv` | `from`、`to` | 改名/移动 |
//! | `mkdir` | `path` | 建目录 |
//! | `cfg` | `op=get|set`、`entries`、`plcs` | 读/改 config.ini（改完由调用方决定是否 restart） |
//! | `restart` | - | 退出进程，交给看门狗 / systemd 拉起 |
//!
//! ## 安全边界（现场最容易被忽略的一条）
//!
//! 所有路径都被**钉在 `远程管理根目录` 里面**：绝对路径、`..`、软链接跳出都不认。
//! 宁可让运维多敲一层目录，也不能让一条 MQTT 报文把 C 盘删了。

use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

/// `ls` 一页最多多少条（再大的目录靠翻页看）
pub const LIST_MAX: usize = 100;
/// `ls` 一页的字节预算：broker 默认限包 10240B，留出主题名与固定字段的空间。
/// 超了就切成下一页——否则应答发不出去，操作台只能看到"超时"。
pub const LIST_BUDGET: usize = 8000;

/// 远程管理的一次调用上下文（每条请求都带一份，值是 Arc 里的内容，克隆很便宜）
#[derive(Clone, Debug)]
pub struct AdminCtx {
    /// 允许操作的根目录（一般是程序目录）
    pub root: PathBuf,
    /// 是否允许写：删除/移动/新建/上传都要开
    pub allow_write: bool,
    /// config.ini 的路径（`cfg` 命令用）
    pub config_path: PathBuf,
    /// 单文件上传上限（字节）
    pub max_file: u64,
    /// 读文件时单次返回的最大字节（base64 前）
    pub chunk: usize,
    /// 本机设备 ID（`ping` 回给操作台，页面用来对号）
    pub device_id: String,
    /// 远程密码（`远程密码`；None = 不校验）
    ///
    /// 密码校验在 MQTT 事件循环里做（拿到请求就先验），这里保留一份是为了 `ping`
    /// 能告诉调用方"这台要不要密码"，省得运维反复猜。
    pub password: Option<String>,
}

/// 把客户端给的相对路径解析成"根目录下的真实路径"
///
/// 三类东西直接拒绝：绝对路径、含 `..`、解析后跑出根目录。
fn resolve(root: &Path, rel: &str) -> Result<PathBuf, String> {
    // 兜底：root 为空时后面所有操作都会变成"相对进程当前目录"，
    // `read_dir("")` 还会直接报 os error 3（找不到路径）。与其让人猜，不如明说。
    if root.as_os_str().is_empty() {
        return Err(
            "远程管理根目录为空（配置里的 `远程管理根目录` 没填，且程序目录没解析出来）。\
             用 `s7gw serve -c 绝对路径\\config.ini` 启动，或在 config.ini 里把 `远程管理根目录` 填成绝对路径"
                .to_string(),
        );
    }
    let rel = rel.trim();
    // 允许用 / 开头，但含义仍是"相对根目录"（运维习惯写 /logs/run.log）
    let rel = rel.trim_start_matches(['/', '\\']);
    if rel.is_empty() {
        return Ok(root.to_path_buf());
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err("不允许绝对路径，请写相对根目录的路径（如 logs/run.log）".to_string());
    }
    for c in p.components() {
        match c {
            Component::ParentDir => return Err("路径里不允许出现 `..`".to_string()),
            Component::Prefix(_) | Component::RootDir => {
                return Err("不允许盘符/根路径".to_string())
            }
            _ => {}
        }
    }
    let full = root.join(p);
    // 字符串层兜底：防异常分隔符拼出根目录外的路径
    if !full.starts_with(root) {
        return Err("路径越界".to_string());
    }

    // ---- 真实路径校验（v0.8.3 新增）----
    // 上面那道只是字符串前缀比较，对符号链接 / Windows junction 完全无效：
    // 根目录里放一个指向 C:\Windows 的 junction，`get junction/hosts` 就能读走系统文件。
    // 这里用 canonicalize 把每一段展开，展开后仍在根目录的真实路径下才放行。
    let root_real = root
        .canonicalize()
        .map_err(|e| format!("远程管理根目录 {} 不可用: {e}", root.display()))?;
    // 目标可能还不存在（上传新文件、新建目录）：往上找最近一个真实存在的祖先来校验，
    // 不存在的段本身没有软链可跳，风险全在已存在的部分。
    let mut probe = full.clone();
    loop {
        match probe.canonicalize() {
            Ok(real) => {
                if !real.starts_with(&root_real) {
                    return Err(format!(
                        "路径越界：{} 解析后落在远程管理根目录之外（疑似符号链接）",
                        rel
                    ));
                }
                break;
            }
            Err(_) => {
                let Some(parent) = probe.parent() else {
                    return Err("路径越界".to_string());
                };
                if parent.as_os_str().is_empty() {
                    return Err("路径越界".to_string());
                }
                probe = parent.to_path_buf();
            }
        }
    }
    Ok(full)
}

fn rel_of(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

fn mtime(p: &Path) -> String {
    match std::fs::metadata(p).and_then(|m| m.modified()) {
        Ok(t) => {
            let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            let secs = d.as_secs() as i64;
            chrono::DateTime::from_timestamp(secs, 0)
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default()
        }
        Err(_) => String::new(),
    }
}

/// 处理一条管理请求，返回给对端的应答 JSON
///
/// 不 panic、不返回 Err：任何异常都变成 `{"ok":false,"error":"..."}`，
/// 远端至少能看到"为什么失败"，而不是发完没反应。
pub async fn handle(req: &Value, ctx: &AdminCtx) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let cmd = req.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
    let path_of = |key: &str| req.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();

    let result: Result<Value, String> = match cmd {
        "ping" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "device": ctx.device_id.clone(),
            "root": ctx.root.display().to_string(),
            "allow_write": ctx.allow_write,
            "auth_required": ctx.password.is_some(),
            "chunk": ctx.chunk,
            "host": hostname(),
        })),
        "ls" => list(ctx, &path_of("path"), req),
        "get" => read_chunk(ctx, &path_of("path"), req),
        "put" => write_chunk(ctx, &path_of("path"), req),
        "rm" => remove(ctx, &path_of("path")),
        "mv" => move_path(ctx, &path_of("from"), &path_of("to")),
        "mkdir" => make_dir(ctx, &path_of("path")),
        "cfg" => config(ctx, req),
        "restart" => Ok(json!({ "restart": true })),
        other => Err(format!("未知命令 `{other}`（支持 ping/ls/get/put/rm/mv/mkdir/cfg/restart）")),
    };

    match result {
        Ok(data) => {
            let mut v = json!({ "ok": true, "data": data });
            if !id.is_null() {
                v["id"] = id;
            }
            v
        }
        Err(e) => {
            let mut v = json!({ "ok": false, "error": e });
            if !id.is_null() {
                v["id"] = id;
            }
            v
        }
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "s7gw".to_string())
}

fn list(ctx: &AdminCtx, rel: &str, req: &Value) -> Result<Value, String> {
    let dir = resolve(&ctx.root, rel)?;
    let rd = std::fs::read_dir(&dir).map_err(|e| format!("读目录 {} 失败: {e}", dir.display()))?;
    // 只保留排序与分页真正需要的字段：一个五元组比 serde_json::Value 轻 3~5 倍。
    // logs/ 下攒几万个文件时，全量 Value 的峰值内存很可观（分页只省网络，不省内存）。
    struct Item {
        name: String,
        path: String,
        is_dir: bool,
        size: u64,
        mtime: String,
    }
    let mut items: Vec<Item> = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let Ok(md) = item.metadata() else { continue };
        items.push(Item {
            name: item.file_name().to_string_lossy().to_string(),
            path: rel_of(&ctx.root, &p),
            is_dir: md.is_dir(),
            size: md.len(),
            mtime: mtime(&p),
        });
    }
    // 目录在前、名字升序：跟资源管理器看起来一致，人一眼能找到
    items.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));

    // ---- 分页 ----
    //
    // 为什么要分页：broker（NanoMQ/EMQX 常见 10240）会拒收超过自己限包的报文，
    // rumqttc 直接报 "Cannot send packet of size …"，应答发不出去 → 操作台干等 8 秒超时。
    // 根目录条目一多（几十上百个），一条 ls 应答轻松破 10KB，现场表现就是
    // "能传文件、读不出根目录"。所以这里同时按**条数**和**字节预算**切页。
    let total = items.len();
    let offset = req.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let limit = req
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(LIST_MAX)
        .clamp(1, 500);
    let mut page = Vec::new();
    let mut used = 0usize;
    for it in items.iter().skip(offset) {
        if page.len() >= limit {
            break;
        }
        // 粗略估算这条 entry 序列化后多大（名字 + 路径 + 固定字段 ~90B）
        let cost = it.name.len() + it.path.len() + 90;
        // 第一页允许略微超预算：单个名字就超长时不能返回空页
        if used + cost > LIST_BUDGET && !page.is_empty() {
            break;
        }
        used += cost;
        page.push(json!({
            "name": it.name,
            "path": it.path,
            "dir": it.is_dir,
            "size": it.size,
            "mtime": it.mtime,
        }));
    }
    let count = page.len();
    Ok(json!({
        "path": rel_of(&ctx.root, &dir),
        // 绝对根目录：页面显示出来，现场一眼就能看出"到底进的是哪个目录"
        "root": ctx.root.display().to_string(),
        "total": total,
        "offset": offset,
        "count": count,
        "has_more": offset + count < total,
        "entries": page,
    }))
}

fn read_chunk(ctx: &AdminCtx, rel: &str, req: &Value) -> Result<Value, String> {
    use std::io::{Read, Seek, SeekFrom};
    let p = resolve(&ctx.root, rel)?;
    let md = std::fs::metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if md.is_dir() {
        return Err("这是个目录，用 ls 查看".to_string());
    }
    let offset = req.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
    let max = req
        .get("max")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(ctx.chunk)
        .clamp(256, 256 * 1024);
    let mut f = std::fs::File::open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; max];
    let n = f.read(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(n);
    Ok(json!({
        "path": rel_of(&ctx.root, &p),
        "size": md.len(),
        "offset": offset,
        "len": n,
        "eof": offset + n as u64 >= md.len(),
        "b64": base64_encode(&buf),
    }))
}

/// 上传中的文件锁：同一个目标路径同一时刻只允许一个分块在写
///
/// 分块上传是"多次独立请求拼一个文件"，没有事务；两个 offset=0 同时到达时
/// 后到的 `File::create` 会把先到的内容截掉，最终"大小对了、内容错位"。
/// 与其事后排查"传上去的 exe 打不开"，不如直接拒绝并行。
static UPLOAD_LOCKS: std::sync::Mutex<Option<std::collections::HashSet<std::path::PathBuf>>> =
    std::sync::Mutex::new(None);

fn write_chunk(ctx: &AdminCtx, rel: &str, req: &Value) -> Result<Value, String> {
    use std::io::{Seek, SeekFrom, Write};
    if !ctx.allow_write {
        return Err("远程写未启用（config.ini 里 `远程管理允许写 = 1` 才允许上传/删除/改名）".to_string());
    }
    let p = resolve(&ctx.root, rel)?;
    if rel.trim().is_empty() {
        return Err("必须给文件名".to_string());
    }
    let offset = req.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
    let bytes = base64_decode(req.get("b64").and_then(|v| v.as_str()).unwrap_or(""))?;
    if offset.saturating_add(bytes.len() as u64) > ctx.max_file {
        return Err(format!(
            "超过单文件上限 {} 字节（`远程管理最大文件`，单位 MB 可调）",
            ctx.max_file
        ));
    }

    // 同路径互斥：拿不到就直说"另一个分块在写"，让操作台重试，而不是静默交错
    {
        let mut g = UPLOAD_LOCKS.lock().map_err(|e| e.to_string())?;
        let set = g.get_or_insert_with(std::collections::HashSet::new);
        if !set.insert(p.clone()) {
            return Err(format!(
                "{} 正在被另一个分块写入，请稍后重试（同一文件不要并行上传）",
                rel
            ));
        }
    }
    // 实际写入包一层闭包：无论成功失败都要在下面解锁
    let result = (|| -> Result<(usize, u64), String> {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // offset=0 → 截断重写（新传一个文件）；否则必须"接着已有内容写"
        let mut f = if offset == 0 {
            std::fs::File::create(&p)
        } else {
            // 续写要求文件已存在：不存在说明前一个分块丢了，报错比造空洞好
            std::fs::OpenOptions::new().write(true).open(&p)
        }
        .map_err(|e| format!("{}: {e}", p.display()))?;
        let cur = f.metadata().map(|m| m.len()).unwrap_or(0);
        if offset > cur {
            return Err(format!(
                "offset {} 超过文件当前长度 {}（前一个分块可能没成功，请从头重传）",
                offset, cur
            ));
        }
        f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        Ok((bytes.len(), size))
    })();

    // 解锁（无论成败）
    if let Ok(mut g) = UPLOAD_LOCKS.lock() {
        if let Some(set) = g.as_mut() {
            set.remove(&p);
        }
    }

    let (written, size) = result?;
    Ok(json!({
        "path": rel_of(&ctx.root, &p),
        "written": written,
        "size": size,
        "eof": req.get("eof").and_then(|v| v.as_bool()).unwrap_or(false),
    }))
}

fn remove(ctx: &AdminCtx, rel: &str) -> Result<Value, String> {
    if !ctx.allow_write {
        return Err("远程写未启用（`远程管理允许写 = 1`）".to_string());
    }
    if rel.trim().is_empty() {
        return Err("不允许删除根目录".to_string());
    }
    let p = resolve(&ctx.root, rel)?;
    let md = std::fs::metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if md.is_dir() {
        // 只删空目录：递归删除太危险，远端误发一个 "." 就废了
        std::fs::remove_dir(&p).map_err(|e| format!("删目录 {} 失败（只允许删空目录）: {e}", p.display()))?;
    } else {
        std::fs::remove_file(&p).map_err(|e| format!("删文件 {} 失败: {e}", p.display()))?;
    }
    Ok(json!({ "removed": rel_of(&ctx.root, &p) }))
}

fn move_path(ctx: &AdminCtx, from: &str, to: &str) -> Result<Value, String> {
    if !ctx.allow_write {
        return Err("远程写未启用（`远程管理允许写 = 1`）".to_string());
    }
    if from.trim().is_empty() || to.trim().is_empty() {
        return Err("from/to 都不能为空".to_string());
    }
    let a = resolve(&ctx.root, from)?;
    let b = resolve(&ctx.root, to)?;
    if let Some(dir) = b.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::rename(&a, &b).map_err(|e| format!("{} → {}: {e}", a.display(), b.display()))?;
    Ok(json!({ "from": rel_of(&ctx.root, &a), "to": rel_of(&ctx.root, &b) }))
}

fn make_dir(ctx: &AdminCtx, rel: &str) -> Result<Value, String> {
    if !ctx.allow_write {
        return Err("远程写未启用（`远程管理允许写 = 1`）".to_string());
    }
    // 空路径 = 根目录本身，create_dir_all 会直接成功（root 已存在），
    // 页面上就成了"点了新建目录但什么都没建"，这里明确拒绝
    if rel.trim().is_empty() {
        return Err("目录名不能为空（新建目录请填如 logs 或 logs/2026）".to_string());
    }
    let p = resolve(&ctx.root, rel)?;
    std::fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(json!({ "dir": rel_of(&ctx.root, &p) }))
}

/// 读/改 config.ini
///
/// 改完**不自动重启**：一次上传可能连着发好几条 cfg，最后再发一个 `restart` 才干净。
fn config(ctx: &AdminCtx, req: &Value) -> Result<Value, String> {
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("get");
    match op {
        "get" => {
            let soft = s7gw_core::config::soft_view(&ctx.config_path);
            Ok(json!({
                "entries": soft.entries.iter().map(|e| json!({"key": e.key, "value": e.value})).collect::<Vec<_>>(),
                "plcs": soft.plcs.iter().map(|p| json!({
                    "ip": p.ip, "id": p.mb_id, "name": p.name, "csv": p.csv,
                    "rack": p.rack, "slot": p.slot, "enabled": p.enabled,
                })).collect::<Vec<_>>(),
            }))
        }
        "set" => {
            if !ctx.allow_write {
                return Err("远程写未启用（`远程管理允许写 = 1`）".to_string());
            }
            let mut scalars: Vec<(String, String)> = Vec::new();
            if let Some(obj) = req.get("entries").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    let s = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    scalars.push((k.clone(), s));
                }
            }
            let plcs: Option<Vec<s7gw_core::PlcRow>> = req.get("plcs").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .map(|it| s7gw_core::PlcRow {
                        ip: it.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        mb_id: it.get("id").and_then(|v| v.as_u64()).unwrap_or(1) as u8,
                        name: it.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        csv: it.get("csv").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        rack: it.get("rack").and_then(|v| v.as_u64()).unwrap_or(0) as u8,
                        slot: it.get("slot").and_then(|v| v.as_u64()).unwrap_or(1) as u8,
                        // v0.10.0：协议（空 = s7；`cip` / `cip-np` 写回时才会多出第 7 个字段）
                        protocol: it
                            .get("protocol")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        enabled: it
                            .get("enabled")
                            .map(|v| v.as_bool().unwrap_or(true))
                            .unwrap_or(true),
                    })
                    .collect()
            });
            // 保存前后各读一份，把"到底改了什么、要不要重启"一并告诉调用方：
            // 远程运维最怕的是"点了保存、进程还没重启，以为生效了"
            let before = s7gw_core::load_config_no_plc(&ctx.config_path).ok();
            s7gw_core::save_config(&ctx.config_path, &scalars, plcs.as_deref())
                .map_err(|e| format!("写配置失败: {e}"))?;
            let after = s7gw_core::load_config_no_plc(&ctx.config_path)
                .map_err(|e| format!("已写入但重新解析失败: {e}"))?;
            let d = match &before {
                Some(b) => s7gw_core::diff_config(b, &after),
                None => Default::default(),
            };
            Ok(json!({
                "written": scalars.len(),
                "plcs": plcs.as_ref().map(|p| p.len()),
                "changed": d.changed,
                "plcs_changed": d.plcs_changed,
                "need_restart": d.needs_restart(),
                "note": if d.needs_restart() {
                    "配置已写入；需要发一条 restart（或被 Web 页保存那样自动重启）才生效"
                } else if d.is_empty() {
                    "值没有变化，没有写入任何不同内容"
                } else {
                    "改动可运行期生效"
                },
            }))
        }
        other => Err(format!("未知 op `{other}`（get/set）")),
    }
}

// ---------------------------------------------------------------- base64
// 只为"文件内容过 MQTT"这一件事，自己实现比多引一个 crate 更省心（也少一个依赖要审）

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// 标准 base64 编码
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// 标准 base64 解码（忽略空白，`=` 补位）
pub fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u8;
    for c in s.bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            other => return Err(format!("base64 里有非法字符 0x{other:02x}")),
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64_roundtrip() {
        for s in ["", "a", "ab", "abc", "abcd", "中文测试"] {
            let enc = base64_encode(s.as_bytes());
            assert_eq!(base64_decode(&enc).unwrap(), s.as_bytes(), "往返失败: {enc}");
        }
        // 二进制（含 0x00 / 0xFF）：单独按字节测，字符串字面量里不能写 \xff
        let raw: Vec<u8> = (0u8..=255).collect();
        assert_eq!(base64_decode(&base64_encode(&raw)).unwrap(), raw);
        assert_eq!(base64_encode(b"abc"), "YWJj");
    }

    #[test]
    fn path_escape_rejected() {
        // v0.8.3：resolve 现在会 canonicalize 根目录（防软链逃逸），
        // 所以必须用一个真实存在的根，不能再用 "C:/app" 这种纯字符串路径
        let root = std::env::temp_dir().join(format!("s7gw_resolve_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("logs")).unwrap();
        assert!(resolve(&root, "../etc").is_err());
        assert!(resolve(&root, "C:/Windows").is_err());
        assert!(resolve(&root, "logs/run.log").is_ok());
        assert_eq!(
            resolve(&root, "/logs/x").unwrap(),
            root.join("logs").join("x")
        );
        // 不存在的子路径也要放行（上传新文件、新建目录）
        assert!(resolve(&root, "newdir/a.txt").is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 全链路走一遍：写 → 列 → 读 → 改名 → 删（全在临时目录里，不碰真实程序目录）
    #[tokio::test]
    async fn file_ops_roundtrip() {
        let root = std::env::temp_dir().join(format!("s7gw_admin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ctx = AdminCtx {
            root: root.clone(),
            allow_write: true,
            // 配置文件不存在也没关系：这个用例不测 cfg 命令
            config_path: root.join("config.ini"),
            max_file: 1024 * 1024,
            chunk: 64,
            device_id: "TEST-01".to_string(),
            password: None,
        };
        let b64 = base64_encode("hello 边缘网关".as_bytes());
        let put = json!({"id":"1","cmd":"put","path":"sub/a.txt","offset":0,"b64":b64});
        let r = handle(&put, &ctx).await;
        assert_eq!(r["ok"], true, "{r}");

        let ls = handle(&json!({"id":"2","cmd":"ls","path":""}), &ctx).await;
        assert_eq!(ls["data"]["count"], 1, "{ls}");

        // 文件只有 18 字节，比 ctx.chunk(64) 还小 → 一次读完，eof 为真
        let get = handle(&json!({"id":"3","cmd":"get","path":"sub/a.txt"}), &ctx).await;
        assert_eq!(get["ok"], true, "{get}");
        assert_eq!(get["data"]["eof"], true, "{get}");
        let got = base64_decode(get["data"]["b64"].as_str().unwrap()).unwrap();
        assert_eq!(got, "hello 边缘网关".as_bytes(), "内容要原样取回");

        // 磁盘文件被改名后再 get 必须报错（而不是默默返回空）
        let gone = handle(&json!({"cmd":"get","path":"sub/nope.txt"}), &ctx).await;
        assert_eq!(gone["ok"], false, "{gone}");

        let mv = handle(&json!({"id":"4","cmd":"mv","from":"sub/a.txt","to":"sub/b.txt"}), &ctx).await;
        assert_eq!(mv["ok"], true, "{mv}");

        let rm = handle(&json!({"id":"5","cmd":"rm","path":"sub/b.txt"}), &ctx).await;
        assert_eq!(rm["ok"], true, "{rm}");

        // 只读模式必须挡住写
        let mut ro = ctx.clone();
        ro.allow_write = false;
        let deny = handle(&json!({"cmd":"put","path":"x.txt","b64":"YQ=="}), &ro).await;
        assert_eq!(deny["ok"], false);
        assert!(deny["error"].as_str().unwrap().contains("远程写未启用"), "{deny}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 根目录为空时必须给一句人话，不能漏出 `read_dir("")` 的 os error 3
    #[tokio::test]
    async fn empty_root_gives_clear_error() {
        let ctx = AdminCtx {
            root: PathBuf::new(), // 现场就是这样：base_dir 没解析出来
            allow_write: true,
            config_path: PathBuf::from("config.ini"),
            max_file: 1024 * 1024,
            chunk: 6000,
            device_id: "TEST-01".to_string(),
            password: None,
        };
        let r = handle(&json!({"cmd":"ls","path":""}), &ctx).await;
        assert_eq!(r["ok"], false, "{r}");
        let e = r["error"].as_str().unwrap();
        assert!(e.contains("远程管理根目录为空"), "{e}");
        assert!(!e.contains("os error 3"), "不该把系统错误直接抛给现场: {e}");
    }

    /// `ls` 必须分页：根目录条目一多，一条应答就超 broker 限包（10KB），
    /// 现场表现是"能传文件、读不出根目录、操作台超时"。
    #[tokio::test]
    async fn ls_is_paginated() {
        let root = std::env::temp_dir().join(format!("s7gw_admin_page_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..250 {
            std::fs::write(root.join(format!("f{i:03}.txt")), b"x").unwrap();
        }
        let ctx = AdminCtx {
            root: root.clone(),
            allow_write: false,
            config_path: root.join("config.ini"),
            max_file: 1024 * 1024,
            chunk: 6000,
            device_id: "TEST-01".to_string(),
            password: None,
        };
        let p1 = handle(&json!({"cmd":"ls","path":""}), &ctx).await;
        let d = &p1["data"];
        assert_eq!(p1["ok"], true, "{p1}");
        assert_eq!(d["total"], 250, "{p1}");
        assert!(d["count"].as_u64().unwrap() <= LIST_MAX as u64, "{p1}");
        assert_eq!(d["has_more"], true, "{p1}");
        // 整条应答要落在 broker 默认限包 10240 以内（留出主题名等余量）
        assert!(p1.to_string().len() < 10240, "一页应答 {} 字节，还是太大", p1.to_string().len());

        let p2 = handle(&json!({"cmd":"ls","path":"","offset":d["count"]}), &ctx).await;
        assert_eq!(p2["data"]["offset"], d["count"], "{p2}");
        assert_ne!(p2["data"]["entries"][0]["name"], d["entries"][0]["name"], "翻页要换一批");

        // 空名字建目录必须报错（不能默默"成功"于根目录）
        let mk = handle(&json!({"cmd":"mkdir","path":""}), &ctx).await;
        assert_eq!(mk["ok"], false, "{mk}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
