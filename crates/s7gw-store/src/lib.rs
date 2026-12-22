//! SQLite 历史归档（M3），对应原版 `tool/Sqlite_OP.py` + `record_thread()`。
//!
//! ## 数据结构沿用原版的那一刻就定了
//!
//! 原版的层级是 `{库名: {表名: {测点: 值}}}`，落到磁盘就是：
//! - **库 = PLC 名**（一个 PLC 一个 `.db` 文件，IO 互不干扰、备份单独拷）
//! - **表 = 点表 CSV 第 7 列**（`数据库表名`；同一列名归到同一张表）
//! - **列 = 点位名** + 固定的 `id / record_date / record_time`
//!
//! 这样现场已经建好的库不用迁移，本版能直接读。字段名允许带 `.`、空格、`#`，
//! 所以建表/插入/查询全部走**双引号转义**（原版 `escape_col()` 的等价做法）。
//!
//! ## 分月归档
//!
//! 每个库里最老一条记录的月份 ≠ 当前月份 → 把整个 `.db` 挪到
//! `归档/YYYYMM/<库名>_YYYYMM.db`，新数据自然落到新的空库。
//! 这样单库体积不随时间无限增长，查询近一个月也永远只扫小文件。
//!
//! ## 落库节奏：最小 1 分钟（v0.9.0 起对齐原版）
//!
//! 原版是"内存缓存 / 60 秒落盘"：`归档周期` 再小也不会一秒一条 INSERT。
//! 本版从 v0.9.0 起同样如此：
//!
//! - `归档周期 >= 60`：每轮 `record()` 攒一行，攒满 60 秒一次事务写库（等价老行为）；
//! - `归档周期 < 60`（例如 1 秒）：每秒的数据只进**内存缓存** `pending`，
//!   到 60 秒才用**一个事务**把这一分钟的 60 行一起写进库；
//! - PLC 掉线 / 关闭归档 / 进程退出（Ctrl+C、重启、被托管重启）**之前**先把缓存落库，
//!   再断连接——"先写缓存，后断开"。
//!
//! 代价：进程被强杀（kill -9 / 任务管理器结束）时最多丢最后一个 60 秒窗口的数据。
//! 这是原版同样的取舍，换来的是 SQLite 每秒一次 fsync 的开销和 WAL 的疯狂增长。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Local;
use rusqlite::{params_from_iter, Connection, OpenFlags};
use tracing::{debug, info, warn};

use s7gw_core::{Gateway, Value};

/// 归档配置
#[derive(Debug, Clone)]
pub struct StoreConfig {
    /// 数据库根目录
    pub root: PathBuf,
    /// 归档周期（秒）
    pub cycle_secs: u64,
}

impl StoreConfig {
    /// 从 config.ini 组装；`归档使能 != 1` 时返回 `None`
    pub fn from_app(cfg: &s7gw_core::AppConfig) -> Option<Self> {
        let enabled = cfg.get("归档使能").map(|v| v.trim() == "1").unwrap_or(false);
        if !enabled {
            return None;
        }
        let cycle = cfg
            .get("归档周期")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 1)
            .unwrap_or(60);
        Some(Self {
            root: cfg.base_dir.join("sqlite_data"),
            cycle_secs: cycle,
        })
    }
}

/// 一个库（= 一台 PLC）的概况
#[derive(Debug, Clone)]
pub struct DbInfo {
    /// 库名（PLC 名）
    pub name: String,
    /// 文件路径
    pub path: PathBuf,
    /// 文件大小（字节）
    pub size: u64,
    /// 表名列表
    pub tables: Vec<String>,
}

/// 图表聚合结果（列式：`times[i]` 对应 `values[列][i]`）
///
/// 列式而不是行式，是因为前端画多条线时按列取数组最省事。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChartData {
    /// 参与聚合的列名（顺序与 `values` 一致）
    pub fields: Vec<String>,
    /// 时间桶标签 `YYYY-MM-DD HH:MM:SS`
    pub times: Vec<String>,
    /// 每个字段一个数组，与 `times` 等长
    pub values: Vec<Vec<Option<f64>>>,
    /// 原始行数（前端提示"已从 N 条降采样"）
    pub total: usize,
    /// 实际使用的桶宽（秒），自动模式下由后端算出，前端用它显示颗粒度
    pub bucket_secs: i64,
}

/// 自动桶宽：挑一个"整数感"的步长，让点数落在 60~`max_points` 之间
fn auto_bucket(span_secs: i64, max_points: usize) -> i64 {
    const STEPS: [i64; 16] = [
        1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 21600, 86400,
    ];
    let want = (span_secs as f64 / max_points.max(10) as f64).ceil() as i64;
    for s in STEPS {
        if s >= want {
            return s;
        }
    }
    // 超过一天：按整天往上取
    ((want + 86399) / 86400) * 86400
}

/// 最小落库间隔（秒）：`归档周期` 比它小，就先攒在内存里（与原版一致）
pub const MIN_FLUSH_SECS: u64 = 60;

/// 内存缓存最多攒多少行就强制落库
///
/// 正常情况下 60 秒内最多是"PLC 数 × 60 行"（周期 1 秒、10 台 PLC 也就 600 行）。
/// 这个上限是兜底：写库连续失败、或者有人把周期配成 1 秒又挂了 50 台 PLC 时，
/// 不能让 `pending` 无限吃内存。
const MAX_PENDING: usize = 2000;

/// 一行待落库的归档数据（采集那一刻就定型，落库时不再看网关状态）
///
/// 为什么先转成文本再缓存：写入时不需要再持有 `Gateway` / `Value` 的引用，
/// 缓存可以独立于采集线程的锁存在；对 TEXT 列的落库结果与直接写 `Value` 完全一致。
struct PendingRow {
    /// 库名（= PLC 名）
    db: String,
    /// 采集时的日期 `YYYY-MM-DD`
    date: String,
    /// 采集时的时刻 `HH:MM:SS`
    time: String,
    /// 表名 → (字段名, 文本值)，空串＝该点这一轮没读到
    tables: Vec<(String, Vec<(String, String)>)>,
}

/// 当前 Unix 秒（落库节拍只需要秒级精度）
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 归档/查询入口
pub struct Archiver {
    root: PathBuf,
    /// 库名 → 连接（`rusqlite::Connection` 不实现 Sync，统一放在同一个锁里）
    conns: Mutex<HashMap<String, Connection>>,
    /// 运行期开关（Web 页改 `归档使能` 时热生效，不用重启进程）
    enabled: std::sync::atomic::AtomicBool,
    /// 还没落库的行（`归档周期 < 60` 时就是"一分钟的内存缓存"）
    pending: Mutex<Vec<PendingRow>>,
    /// 上一次真正落库的 Unix 秒（用于判断"攒够 60 秒没有"）
    last_flush_secs: std::sync::atomic::AtomicU64,
    /// 写库错误的去重状态（v0.10.3）
    ///
    /// 现场踩过：库文件变只读后，每轮归档 2001 行 → 每行一条 WARN → 每秒几十条，
    /// `run.log` 20MB × 5 几分钟就被刷满，真正的原因反而被淹掉。
    /// 规则：同一句话只打印一次，之后每 [`ERR_REPEAT_SECS`] 秒汇总一次；
    /// 写成功后打一条"已恢复"，并把去重状态清掉，下次出问题能立刻看到。
    err: Mutex<ErrState>,
    /// 因为一直写不进库而丢弃的行数（汇总进上一条错误，避免每丢一行刷一条）
    dropped: std::sync::atomic::AtomicU64,
}

/// 写库失败的去重状态
#[derive(Default)]
struct ErrState {
    /// 上一次打印过的错误原文（空 = 当前没有错误）
    last: String,
    /// 同一句话被压掉的次数
    repeats: u32,
    /// 上一次打印的 Unix 秒
    last_secs: u64,
}

/// 同一句错误之间至少间隔多久才再打一条（秒）
const ERR_REPEAT_SECS: u64 = 300;

/// 排序：历史页要"时间早的排在最前"，导出 CSV 也一样（v0.9.2）
///
/// 以前是 `ORDER BY id DESC`（最新在前）。现在按 `(record_date, record_time)` 升序，
/// 末尾再带 `id` 兜底——补写历史数据时 id 顺序可能和时间不一致，只按 id 排会窜行。
/// 索引见 `ensure_table` 里的 `idx_time_*`。
fn order_clause() -> &'static str {
    " ORDER BY record_date ASC, record_time ASC, id ASC"
}

/// 时间条件补齐到"整秒/整分钟/整天"，否则字符串比较会把边界算错
///
/// 现场现象：结束时间只填到分钟（`2026-12-19 11:44`）时，
/// `(record_date||' '||record_time) <= '2026-12-19 11:44'` 只匹配该分钟的 00 秒，
/// 这一分钟里后面的数据全被漏掉，看上去像"没按选中的时间段查"。
/// 规则：`end = true` 补到区间末尾（:59 / 23:59:59），否则补到起点（:00 / 00:00:00）。
fn norm_time(s: &str, end: bool) -> String {
    let s = s.replace('T', " ");
    let s = s.trim();
    let tail = if end { "59" } else { "00" };
    let n = s.chars().count();
    match n {
        // YYYY-MM-DD
        10 => format!(
            "{s} {}",
            if end { "23:59:59" } else { "00:00:00" }
        ),
        // YYYY-MM-DD HH:MM
        16 => format!("{s}:{tail}"),
        // YYYY-MM-DD HH:MM:SS（原样）
        _ => s.to_string(),
    }
}

impl Archiver {
    /// 新建（自动建根目录与 `归档` 子目录）
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        // 去掉 `\\?\`：同一进程里"写入连接"和"查询用的只读连接"必须走同一种路径，
        // 否则 WAL 索引共享不上，页面会查不到刚归档的数据
        let root = s7gw_core::config::strip_verbatim(root.as_ref());
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(root.join("归档"))?;
        Ok(Self {
            root,
            conns: Mutex::new(HashMap::new()),
            enabled: std::sync::atomic::AtomicBool::new(true),
            pending: Mutex::new(Vec::new()),
            // 以"启动这一刻"为节拍起点：周期 1 秒时，第一笔落库发生在 60 秒后，
            // 而不是启动瞬间先写一条、之后才按分钟走
            last_flush_secs: std::sync::atomic::AtomicU64::new(now_secs()),
            // v0.10.3：写库错误去重
            err: Mutex::new(ErrState::default()),
            dropped: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// 报告一条写库错误（带去重），并给出"该改什么"的提示
    ///
    /// - 与上一条完全相同且不到 [`ERR_REPEAT_SECS`] 秒：只累加计数，不打印；
    /// - 到点了：打印一条，带上"这段时间被压掉了多少次 + 丢弃了多少行"；
    /// - 错误换了内容：立刻打印（换了原因通常是换了问题，必须看见）。
    fn report_err(&self, db: &str, e: &str) {
        let now = now_secs();
        let mut st = match self.err.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let same = st.last == e;
        if same && now.saturating_sub(st.last_secs) < ERR_REPEAT_SECS {
            st.repeats += 1;
            return;
        }
        let suppressed = if same { st.repeats } else { 0 };
        let dropped = self
            .dropped
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        st.last = e.to_string();
        st.repeats = 0;
        st.last_secs = now;
        drop(st);

        let tail = {
            let mut t = String::new();
            if suppressed > 0 {
                t.push_str(&format!("（同类错误已连续 {} 次被合并）", suppressed + 1));
            }
            if dropped > 0 {
                t.push_str(&format!("（此间因缓存满已丢弃 {dropped} 行最老数据）"));
            }
            t
        };
        warn!("[{db}] 归档写库失败: {e}{tail}{}", self.err_hint(e));
    }

    /// 针对"库打不开/只读"这类错误给出可直接执行的排查提示（只在打印错误时调用）
    fn err_hint(&self, e: &str) -> &'static str {
        let low = e.to_ascii_lowercase();
        if low.contains("readonly") || low.contains("read-only") {
            // 最常见：systemd 曾以 root 跑过，db 与 -wal/-shm 归 root，改成普通用户后写不进去
            "　→ 库文件不可写：确认 sqlite_data 目录及 *.db / *.db-wal / *.db-shm 的属主是当前运行用户\
             （例：sudo chown -R $USER:$USER sqlite_data），并确认磁盘未满、未被只读挂载"
        } else if low.contains("disk") && (low.contains("full") || low.contains("no space")) {
            "　→ 磁盘已满：清理 sqlite_data/归档 下的旧库或扩容"
        } else if low.contains("locked") || low.contains("busy") {
            "　→ 库被占用：检查是否有另一个进程/工具（DB Browser 等）正开着同一个 .db"
        } else {
            ""
        }
    }

    /// 热开关：`false` 时 `record()` 直接返回 0（查询不受影响，历史数据照样能看）
    pub fn set_enabled(&self, on: bool) {
        self.enabled
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// 关闭归档并立刻断开所有已打开的库连接（v0.8.8）
    ///
    /// 只 `set_enabled(false)` 是不够的：`record()` 只是"不再写"，缓存里的
    /// `Connection` 还攥着文件句柄，`xx.db-wal` / `xx.db-shm` 会一直留在磁盘上，
    /// 现场看着就是"归档关了、数据库没断"。返回真正关掉的连接数。
    pub fn disable(&self) -> usize {
        self.set_enabled(false);
        self.close_all()
    }

    /// 当前是否在记录
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 数据库根目录
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 归档一轮（每个在线 PLC 收一行，进缓存；攒够 60 秒才真正写库）
    ///
    /// 返回**本轮真正写进数据库的行数**（多数轮次是 0——数据还在内存缓存里）。
    /// 没有可归档字段时既不建库也不缓存。
    pub fn record(&self, gw: &Gateway) -> Result<usize, String> {
        // 开关关掉时什么都不做（包括不建库），页面上改一下立刻停写
        //
        // v0.8.8 兜底：正常路径上"关归档"会立刻 `disable()`（标志 + 关库一起做），
        // 但万一那一刻正好有一轮归档在写、`close_all()` 之后它又把连接建了回来，
        // 这里每一轮 tick 补一次关库，保证"关掉归档 = 磁盘上不留 -wal / -shm"，
        // 而不是一直等到进程退出。没有连接时 `close_all()` 什么也不做，不会刷日志。
        //
        // v0.9.0：`close_all()` 内部会先把缓存落库再断连接，
        // 所以"关归档"不会把最后不到 60 秒的数据丢掉。
        if !self.is_enabled() {
            let n = self.close_all();
            if n > 0 {
                info!("归档已关闭，缓存已落库并关闭 {n} 个历史库连接（WAL 已合并回主库）");
            }
            return Ok(0);
        }
        let (date, time) = (
            Local::now().format("%Y-%m-%d").to_string(),
            Local::now().format("%H:%M:%S").to_string(),
        );
        let mut batch: Vec<PendingRow> = Vec::new();
        for st in gw.plcs() {
            let snap = st.snapshot();
            // 离线不写：断线期间的所有点都是 None，写进去只会污染历史曲线
            if !snap.online {
                // v0.9.0：断连接**之前**先把该库缓存里的行写进数据库——
                // 否则 PLC 一掉线，最后不到 60 秒的数据就永远留在内存里了
                match self.flush_db(st.name()) {
                    Ok(0) => {}
                    Ok(n) => info!("[{}] PLC 离线上报前已落库 {n} 行缓存", st.name()),
                    Err(e) => warn!("[{}] PLC 掉线前的缓存落库失败: {e}", st.name()),
                }
                // 同时把这个库的连接断掉：PLC 掉线期间没人会查它的历史，
                // 留着一个打开的空库只会占文件句柄，还会挡住"按月归档"挪文件（Windows 上尤其明显）
                if self.close(st.name()) {
                    debug!("[{}] PLC 离线，已关闭其历史库连接", st.name());
                }
                continue;
            }
            // 表名 → (字段, 值)
            let mut table_data: Vec<(&str, Vec<(&str, Option<Value>)>)> = Vec::new();
            let mut index_of: HashMap<&str, usize> = HashMap::new();
            for (i, p) in st.table().points.iter().enumerate() {
                let Some(table) = p.archive_table.as_deref() else {
                    continue;
                };
                if !p.access.can_read() {
                    continue;
                }
                let slot = match index_of.get(table) {
                    Some(s) => *s,
                    None => {
                        index_of.insert(table, table_data.len());
                        table_data.push((table, Vec::new()));
                        table_data.len() - 1
                    }
                };
                let v = snap.values.get(i).copied().flatten();
                table_data[slot].1.push((p.name.as_str(), v));
            }
            if table_data.is_empty() {
                continue;
            }
            // 采集这一刻就把值转成文本，缓存里不再引用网关
            batch.push(PendingRow {
                db: st.name().to_string(),
                date: date.clone(),
                time: time.clone(),
                tables: table_data
                    .into_iter()
                    .map(|(t, fields)| {
                        (
                            t.to_string(),
                            fields
                                .into_iter()
                                .map(|(n, v)| {
                                    (
                                        n.to_string(),
                                        // 空串＝本轮该点失败，与"值为 0"区分开
                                        v.map(|v| v.display()).unwrap_or_default(),
                                    )
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            });
        }

        // 进内存缓存
        let mut pend = self.lock_pending();
        pend.extend(batch);
        let pending_n = pend.len();
        drop(pend);

        // 攒够 60 秒（或缓存过多）才写库：这是"最小写入时间 1 分钟"的落地
        let last = self
            .last_flush_secs
            .load(std::sync::atomic::Ordering::Relaxed);
        let due = now_secs().saturating_sub(last) >= MIN_FLUSH_SECS;
        if !due && pending_n < MAX_PENDING {
            return Ok(0);
        }
        let written = self.flush()?;
        if pending_n >= MAX_PENDING {
            // 到量提前落库是设计行为，不是告警（v0.10.3 从 WARN 降为 DEBUG）
            debug!("归档缓存达到 {MAX_PENDING} 行，已提前落库");
        }
        Ok(written)
    }

    /// 把内存缓存里的**全部**行写进数据库（退出、关归档、攒满 60 秒时调用）
    ///
    /// 返回真正写成功的行数。写失败的行会留在缓存里，等下一轮再试，
    /// 不会因为一次磁盘错误就丢数据。
    pub fn flush(&self) -> Result<usize, String> {
        let rows = {
            let mut p = self.lock_pending();
            std::mem::take(&mut *p)
        };
        // 空缓存也推进节拍：否则"周期 300 秒"的配置会因为 last 一直不变而每次 tick 都写
        self.last_flush_secs
            .store(now_secs(), std::sync::atomic::Ordering::Relaxed);
        if rows.is_empty() {
            return Ok(0);
        }
        let n = rows.len();
        let (written, failed) = self.write_rows(rows);
        if !failed.is_empty() {
            if !self.is_enabled() {
                // 归档已经关掉（或进程正在退出）：再缓存下去只会一直重试、一直刷日志，
                // 这里明确丢弃并记一条 warn，让现场知道这批数据没进库
                warn!("归档已关闭，丢弃 {} 行落库失败的数据", failed.len());
                return Ok(written);
            }
            // 行级错误已由 write_rows → report_err 报过，这里只记调试信息
            debug!("归档 {}/{} 行写库失败，已放回缓存等待重试", failed.len(), n);
            // 放回缓存最前面：保持时间顺序，且失败的行优先重试
            let mut p = self.lock_pending();
            let mut back = failed;
            back.extend(std::mem::take(&mut *p));
            if back.len() > MAX_PENDING {
                let drop_n = back.len() - MAX_PENDING;
                // v0.10.3：丢数据是严重事件，但不该每丢一行刷一条。
                // 这里只累加，等下次打印错误时一并写进那条 WARN（见 report_err）
                self.dropped
                    .fetch_add(drop_n as u64, std::sync::atomic::Ordering::Relaxed);
                debug!("归档缓存超过 {MAX_PENDING} 行，丢弃最老的 {drop_n} 行");
                back.drain(..drop_n);
            }
            *p = back;
        }
        Ok(written)
    }

    /// 只落某一个库的缓存（PLC 掉线、或单库要关连接之前调用）
    pub fn flush_db(&self, db: &str) -> Result<usize, String> {
        let rows = {
            let mut p = self.lock_pending();
            let mut mine = Vec::new();
            let mut rest = Vec::with_capacity(p.len());
            for r in p.drain(..) {
                if r.db == db {
                    mine.push(r);
                } else {
                    rest.push(r);
                }
            }
            *p = rest;
            mine
        };
        if rows.is_empty() {
            return Ok(0);
        }
        let n = rows.len();
        let (written, failed) = self.write_rows(rows);
        if !failed.is_empty() {
            debug!("[{db}] 归档 {}/{} 行写库失败，已放回缓存等待重试", failed.len(), n);
            let mut p = self.lock_pending();
            let mut back = failed;
            back.extend(std::mem::take(&mut *p));
            if back.len() > MAX_PENDING {
                let drop_n = back.len() - MAX_PENDING;
                self.dropped
                    .fetch_add(drop_n as u64, std::sync::atomic::Ordering::Relaxed);
                debug!("归档缓存超过 {MAX_PENDING} 行，丢弃最老的 {drop_n} 行");
                back.drain(..drop_n);
            }
            *p = back;
        }
        Ok(written)
    }

    /// 当前缓存里有多少行（页面/日志观察用）
    pub fn pending_len(&self) -> usize {
        self.lock_pending().len()
    }

    /// 真正执行 INSERT：每个库一个事务，要么全进要么全退
    ///
    /// 返回 `(写成功的行数, 失败的行)`；失败的行由调用方放回缓存。
    fn write_rows(&self, rows: Vec<PendingRow>) -> (usize, Vec<PendingRow>) {
        let mut written = 0usize;
        let mut failed = Vec::new();
        {
            let mut guard = self.lock();
            for row in rows {
                match self.write_one(&mut guard, &row) {
                    Ok(n) => written += n,
                    Err(e) => {
                        // v0.10.3：这里原来每行一条 WARN，2000 行就是 2000 条。
                        // 改成统一走 report_err（同一句话只打一次，其余计数合并）
                        self.report_err(&row.db, &e);
                        failed.push(row);
                    }
                }
            }
        }
        // 跨月检查放在写完之后：先保证数据落地，再动文件（在 conns 锁之外调，避免自锁）
        if written > 0 {
            self.archive_by_month();
            // 从"一直失败"恢复过来时说一句：否则现场只看到一串旧错误，以为还在坏
            let recovered = {
                let mut st = match self.err.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if st.last.is_empty() {
                    None
                } else {
                    let n = st.repeats;
                    st.last.clear();
                    st.repeats = 0;
                    Some(n)
                }
            };
            if let Some(n) = recovered {
                info!("归档写库已恢复正常（此前同类错误被合并 {n} 次）");
            }
        }
        (written, failed)
    }

    /// 把不属于当前月份的库文件挪到 `归档/YYYYMM/`
    pub fn archive_by_month(&self) {
        let cur = Local::now().format("%Y%m").to_string();
        let mut guard = self.lock();
        let names: Vec<String> = guard.keys().cloned().collect();
        for name in names {
            let oldest = first_record_date(&guard, &name);
            let Some(date) = oldest else { continue };
            let month = date.get(0..7).map(|s| s.replace('-', "")).unwrap_or_default();
            if month.is_empty() || month == cur {
                continue;
            }
            // 关闭连接 → 移动文件 → 下次访问自动新建
            if let Some(conn) = guard.remove(&name) {
                drop(conn);
            }
            let src = self.root.join(format!("{name}.db"));
            let dir = self.root.join("归档").join(&month);
            let _ = std::fs::create_dir_all(&dir);
            let dst = dir.join(format!("{name}_{month}.db"));
            match std::fs::rename(&src, &dst) {
                Ok(()) => {
                    // WAL 伴生文件一起挪，否则归档库会读不到最后几条
                    for ext in ["-wal", "-shm"] {
                        let s = self.root.join(format!("{name}.db{ext}"));
                        if s.exists() {
                            let _ = std::fs::rename(&s, dir.join(format!("{name}_{month}.db{ext}")));
                        }
                    }
                    info!("归档完成：{name}.db → {}", dst.display());
                }
                Err(e) => warn!("归档移动失败（{name} → {}）: {e}", dst.display()),
            }
        }
    }

    /// 列出根目录与归档目录里的所有库
    pub fn list_dbs(&self) -> Vec<DbInfo> {
        let mut out = Vec::new();
        let mut push = |path: PathBuf| {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("-")
                .to_string();
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let tables = table_list(&path).unwrap_or_default();
            out.push(DbInfo {
                name,
                path,
                size,
                tables,
            });
        };
        if let Ok(rd) = std::fs::read_dir(&self.root) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("db") {
                    push(p);
                }
            }
        }
        let arch = self.root.join("归档");
        if let Ok(rd) = std::fs::read_dir(&arch) {
            for e in rd.flatten() {
                let sub = e.path();
                if sub.is_dir() {
                    if let Ok(rd2) = std::fs::read_dir(&sub) {
                        for f in rd2.flatten() {
                            let p = f.path();
                            if p.extension().and_then(|s| s.to_str()) == Some("db") {
                                push(p);
                            }
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// 回收"当前没有写连接"的历史库（v0.10.4）
    ///
    /// ## 为什么需要它
    ///
    /// Web 历史页的查询走 [`Self::open_existing`]：每次新开一个**只读**连接，查完就 drop。
    /// 连接确实关掉了，但 SQLite 在 WAL 模式下**只读连接不是"清理者"**——
    /// 它既不 checkpoint，也不会在关闭时删 `-wal` / `-shm`。于是现场看到：
    /// 只在页面上查过一次的库（从没被采集写入过），`sqlite_data/` 下也多出一对缓存文件，
    /// 看着像"没连设备也建了数据库连接"。
    ///
    /// 这里在"离开历史页 / 退出登录"时统一收尾：对每个当前没有写连接的库，
    /// 用一个普通连接做 `wal_checkpoint(TRUNCATE)`，关闭后 SQLite 会把 `-wal` / `-shm` 删干净。
    /// 有写连接的库（正在归档的 PLC）一律跳过，绝不打断采集。
    ///
    /// 返回处理了几个库（0 表示没有空闲库需要收尾）。
    pub fn close_idle(&self) -> usize {
        // 先取一份"正在写"的库名，之后就不再持有 conns 锁（checkpoint 可能慢）
        let busy: std::collections::HashSet<String> = {
            let g = self.lock();
            g.keys().cloned().collect()
        };
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return 0;
        };
        let mut n = 0usize;
        for e in rd.flatten() {
            let p = e.path();
            // 只处理根目录的当月库；`归档/YYYYMM/` 里的历史月不动（读写都可能踩到它）
            if p.extension().and_then(|s| s.to_str()) != Some("db") {
                continue;
            }
            let name = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() || busy.contains(&name) {
                continue;
            }
            let Ok(conn) = Connection::open(&p) else {
                continue;
            };
            // TRUNCATE：把 -wal 截成 0 字节；连接关闭时 SQLite 才会真正删掉它和 -shm
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            drop(conn);
            n += 1;
        }
        if n > 0 {
            info!("历史查询：已回收 {n} 个空闲库连接（WAL 已合并回主库）");
        }
        n
    }

    /// 查询历史数据：返回 (列名, 行)
    ///
    /// `from` / `to` 为空表示不限；时间格式 `YYYY-MM-DD HH:MM:SS`（秒可省）。
    pub fn query(
        &self,
        db: &str,
        table: &str,
        from: &str,
        to: &str,
        limit: usize,
    ) -> Result<(Vec<String>, Vec<Vec<Option<String>>>), String> {
        self.query_page(db, table, from, to, limit, 0)
    }

    /// 分页查询（`data` 页每页 100 行就是靠它，别一次拉几万行把浏览器卡死）
    pub fn query_page(
        &self,
        db: &str,
        table: &str,
        from: &str,
        to: &str,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<String>, Vec<Vec<Option<String>>>), String> {
        let conn = self.open_existing(db)?;
        let cols = columns_of(&conn, table)?;
        let mut sql = format!("SELECT * FROM {}", quote(table));
        let (where_sql, vals) = self.filter(from, to);
        if !where_sql.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_sql);
        }
        sql.push_str(order_clause());
        sql.push_str(&format!(
            " LIMIT {} OFFSET {}",
            limit.clamp(1, 100_000),
            offset
        ));

        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params_from_iter(vals.iter()), |r| {
                let mut out = Vec::with_capacity(cols.len());
                for i in 0..cols.len() {
                    out.push(cell_to_text(r, i)?);
                }
                Ok(out)
            })
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();
        Ok((cols, rows))
    }

    /// 符合条件的总行数（前端算总页数、显示"共 N 条"）
    pub fn count(&self, db: &str, table: &str, from: &str, to: &str) -> Result<usize, String> {
        let conn = self.open_existing(db)?;
        let mut sql = format!("SELECT COUNT(*) FROM {}", quote(table));
        let (where_sql, vals) = self.filter(from, to);
        if !where_sql.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_sql);
        }
        let n: i64 = conn
            .query_row(&sql, params_from_iter(vals.iter()), |r| r.get(0))
            .map_err(|e| e.to_string())?;
        Ok(n.max(0) as usize)
    }

    /// 图表聚合：按 `bucket_secs` 秒分桶，每桶每列取平均值
    ///
    /// 为什么在 SQL 里聚合而不是把原始行丢给前端：
    /// 1152 行还好，但一个月的秒级归档是 260 万行，浏览器画不了。
    /// 这里先按桶降采样成最多 `max_points` 个点，前端只管画。
    ///
    /// `bucket_secs = 0` 表示自动：由查询区间长度算出"整数感"的步长
    /// （1s/5s/10s/1min/5min/15min/1h/1d…），保证点数在 60~`max_points` 之间。
    pub fn chart(
        &self,
        db: &str,
        table: &str,
        from: &str,
        to: &str,
        fields: &[String],
        bucket_secs: i64,
        max_points: usize,
    ) -> Result<ChartData, String> {
        let conn = self.open_existing(db)?;
        let cols = columns_of(&conn, table)?;
        // 只保留真实存在的列，并挡住 record_date/record_time/id 被当数据列
        let fixed = ["id", "record_date", "record_time"];
        let fields: Vec<String> = if fields.is_empty() {
            cols.iter()
                .filter(|c| !fixed.contains(&c.as_str()))
                .cloned()
                .collect()
        } else {
            fields
                .iter()
                .filter(|f| cols.iter().any(|c| c == *f) && !fixed.contains(&f.as_str()))
                .cloned()
                .collect()
        };
        if fields.is_empty() {
            return Err("没有可画图的数据列（该表只有 id/日期/时间）".to_string());
        }

        let (where_sql, vals) = self.filter(from, to);
        // 区间长度：用库里的 MIN/MAX 时间算，避免"没传时间范围"时步长退化成 1 秒
        let mut span_sql = format!(
            "SELECT CAST(strftime('%s', MIN(record_date || ' ' || record_time)) AS INTEGER), \
             CAST(strftime('%s', MAX(record_date || ' ' || record_time)) AS INTEGER) FROM {}",
            quote(table)
        );
        if !where_sql.is_empty() {
            span_sql.push_str(" WHERE ");
            span_sql.push_str(&where_sql);
        }
        let (min_ts, max_ts): (i64, i64) = conn
            .query_row(&span_sql, params_from_iter(vals.iter()), |r| {
                Ok((r.get::<_, Option<i64>>(0)?.unwrap_or(0), r.get::<_, Option<i64>>(1)?.unwrap_or(0)))
            })
            .map_err(|e| e.to_string())?;
        let span = (max_ts - min_ts).max(1);
        let bucket = if bucket_secs > 0 {
            bucket_secs
        } else {
            auto_bucket(span, max_points.max(10))
        };

        let mut select = String::from(
            "SELECT strftime('%Y-%m-%d %H:%M:%S', \
             (CAST(strftime('%s', record_date || ' ' || record_time) / ? AS INTEGER)) * ?, 'unixepoch') AS t",
        );
        for f in &fields {
            select.push_str(&format!(", AVG(CAST({} AS REAL))", quote(f)));
        }
        let mut sql = format!(
            "{} FROM {}",
            select,
            quote(table)
        );
        if !where_sql.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_sql);
        }
        sql.push_str(" GROUP BY t ORDER BY t");

        // 参数顺序：两个 bucket 占位 → 再是时间过滤
        let mut bind: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(2 + vals.len());
        bind.push(Box::new(bucket));
        bind.push(Box::new(bucket));
        for v in &vals {
            bind.push(Box::new(v.clone()));
        }
        let bind_refs: Vec<&dyn rusqlite::ToSql> = bind.iter().map(|b| b.as_ref()).collect();

        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut times = Vec::new();
        let mut values: Vec<Vec<Option<f64>>> = vec![Vec::new(); fields.len()];
        let mut rows = stmt.query(bind_refs.as_slice()).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            times.push(r.get::<_, Option<String>>(0).ok().flatten().unwrap_or_default());
            for i in 0..fields.len() {
                values[i].push(r.get::<_, Option<f64>>(i + 1).ok().flatten());
            }
        }

        let total = self.count(db, table, from, to).unwrap_or(0);
        Ok(ChartData {
            fields,
            times,
            values,
            total,
            bucket_secs: bucket,
        })
    }

    /// 时间过滤条件（跟列拼接方式一致：`record_date || ' ' || record_time`）
    fn filter(&self, from: &str, to: &str) -> (String, Vec<String>) {
        let mut conds = Vec::new();
        let mut vals: Vec<String> = Vec::new();
        if !from.trim().is_empty() {
            conds.push("(record_date || ' ' || record_time) >= ?");
            vals.push(norm_time(from.trim(), false));
        }
        if !to.trim().is_empty() {
            conds.push("(record_date || ' ' || record_time) <= ?");
            vals.push(norm_time(to.trim(), true));
        }
        (conds.join(" AND "), vals)
    }

    /// 导出 CSV 文本（UTF-8，含 BOM 让 Excel 正确识别中文）
    ///
    /// `fields` 为空 = 导出全部列；非空时**只导出这些列**（按表结构顺序，不按传入顺序）。
    /// v0.9.1：页面上只勾了几个字段却导出整张表，现场没法直接用，加了这个过滤。
    /// 过滤放在内存里做而不是拼进 SQL：列名可能带 `.`、空格、`#`，拼 SQL 反而更容易出错，
    /// 而且 `query()` 本来就要读全行，少几列对内存没有意义。
    pub fn export_csv(
        &self,
        db: &str,
        table: &str,
        from: &str,
        to: &str,
        fields: &[String],
        limit: usize,
    ) -> Result<String, String> {
        let (cols, rows) = self.query(db, table, from, to, limit)?;
        // 选中列在结果集里的下标（保持表结构顺序）
        let keep: Vec<usize> = if fields.is_empty() {
            (0..cols.len()).collect()
        } else {
            cols.iter()
                .enumerate()
                .filter(|(_, c)| fields.iter().any(|f| f.as_str() == c.as_str()))
                .map(|(i, _)| i)
                .collect()
        };
        let out_cols: Vec<&str> = keep.iter().map(|i| cols[*i].as_str()).collect();
        let mut s = String::from("\u{feff}");
        s.push_str(&out_cols.join(","));
        s.push_str("\r\n");
        for row in rows {
            let line: Vec<String> = keep
                .iter()
                .map(|i| row.get(*i).cloned().flatten().unwrap_or_default())
                .map(|c| {
                    if c.contains(',') || c.contains('"') || c.contains('\n') || c.contains('\r') {
                        format!("\"{}\"", c.replace('"', "\"\""))
                    } else {
                        c
                    }
                })
                .collect();
            s.push_str(&line.join(","));
            s.push_str("\r\n");
        }
        Ok(s)
    }

    // ---------------- 内部 ----------------

    /// 关闭**所有**库连接（进程退出、或配置改完要重启之前调用）
    ///
    /// 为什么要显式关：SQLite 的 `-wal` / `-shm` 伴生文件是**最后一个连接正常关闭**时才清理的。
    /// 进程被强杀、或者连接一直被攥着不放，磁盘上就留下 `模拟1.db-wal`、`模拟1.db-shm`，
    /// 现场看着就像"数据库没关干净"；被停用的 PLC 更糟——下次启动根本不打开它，这两个文件会一直留着。
    ///
    /// 关之前先做一次 `wal_checkpoint(TRUNCATE)`：把 WAL 里还没并回主库的内容写回去、把 wal 截成 0 字节，
    /// 然后 drop 连接（SQLite 自己删掉 -wal / -shm）。返回真正关掉的连接数。
    ///
    /// v0.9.0：**先把内存缓存落库，再断连接**——"先写缓存、后断开"。
    /// 这样 Ctrl+C、托管重启、关归档、PLC 掉线这几个收尾路径都不会丢最后不到 60 秒的数据。
    /// 这里用阻塞锁（不是 close() 里的 try_lock）：调用点都是"马上要退出/重启"，
    /// 宁可等一轮归档事务写完（毫秒级），也不能漏关一个库。
    pub fn close_all(&self) -> usize {
        // 先落库（内部自己管 pending 锁与 conns 锁，不能在本函数的 conns 锁里调）
        match self.flush() {
            Ok(0) => {}
            Ok(n) => info!("归档    关闭前已落库缓存 {n} 行"),
            Err(e) => warn!("归档    关闭前落库缓存失败（继续关闭连接）: {e}"),
        }
        let mut guard = self.lock();
        let n = guard.len();
        for (name, conn) in guard.drain() {
            // TRUNCATE 模式：合并 WAL 并截断。失败也只记日志——数据已经在库里，
            // 不能因为合并失败就不关连接（那不关更糟）。
            if let Err(e) = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())) {
                debug!("[{name}] 关闭前 WAL 合并失败（不影响已有数据）: {e}");
            }
            drop(conn); // 正常 close → SQLite 删掉 -wal / -shm
        }
        n
    }

    /// 关闭某个库的连接（PLC 离线时调用）。返回是否真的关掉了一个已开的连接。
    ///
    /// 用 `try_lock`：正在查询时拿不到锁就跳过，下次离线再来关，
    /// 不为了"一定要关"去阻塞采集或前端查询。
    pub fn close(&self, db: &str) -> bool {
        let mut guard = match self.conns.try_lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        guard.remove(db).is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Connection>> {
        match self.conns.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        }
    }

    /// 缓存锁。中毒（某一轮 panic）时继续用里面的数据——丢了就是真丢采到的数据
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, Vec<PendingRow>> {
        match self.pending.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        }
    }

    /// 写一行（一个库一个事务：要么整行进，要么一行不进）
    ///
    /// 注意调用方必须已经持有 `conns` 锁，且不能在持锁期间再调 `lock()` / `close_all()`。
    fn write_one(
        &self,
        guard: &mut HashMap<String, Connection>,
        row: &PendingRow,
    ) -> Result<usize, String> {
        let conn = self.conn(&row.db, guard)?;
        conn.execute_batch("BEGIN").map_err(|e| e.to_string())?;
        let mut written = 0usize;
        for (table, fields) in &row.tables {
            let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
            if let Err(e) = ensure_table(conn, table, &names) {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(format!("建表/补列失败（{table}）: {e}"));
            }
            let mut cols = vec!["record_date".to_string(), "record_time".to_string()];
            cols.extend(names.iter().map(|n| quote(n)));
            let sql = format!(
                "INSERT INTO {} ({}) VALUES ({})",
                quote(table),
                cols.join(","),
                vec!["?"; cols.len()].join(",")
            );
            let mut vals: Vec<String> = vec![row.date.clone(), row.time.clone()];
            vals.extend(fields.iter().map(|(_, v)| v.clone()));
            if let Err(e) = conn.execute(&sql, params_from_iter(vals.iter())) {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(format!("写入失败（{table}）: {e}"));
            }
            written += 1;
        }
        if let Err(e) = conn.execute_batch("COMMIT") {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(format!("提交失败: {e}"));
        }
        Ok(written)
    }

    fn conn<'a>(
        &self,
        db: &str,
        guard: &'a mut HashMap<String, Connection>,
    ) -> Result<&'a mut Connection, String> {
        if !guard.contains_key(db) {
            let path = self.root.join(format!("{db}.db"));
            let conn = Connection::open(&path).map_err(|e| format!("打开 {} 失败: {e}", path.display()))?;
            // WAL + NORMAL：写入吞吐够用，断电最多丢最后一个事务（原版同样的取舍）
            let _ = conn.pragma_update(None, "journal_mode", "WAL");
            let _ = conn.pragma_update(None, "synchronous", "NORMAL");
            let _ = conn.pragma_update(None, "cache_size", -20000i64);
            let _ = conn.pragma_update(None, "temp_store", "MEMORY");
            guard.insert(db.to_string(), conn);
        }
        Ok(guard.get_mut(db).expect("刚插入"))
    }

    fn open_existing(&self, db: &str) -> Result<Connection, String> {
        let path = self.find_db(db).ok_or_else(|| format!("数据库 `{db}` 不存在"))?;
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("打开 {} 失败: {e}", path.display()))?;
        Ok(conn)
    }

    fn find_db(&self, db: &str) -> Option<PathBuf> {
        let direct = self.root.join(format!("{db}.db"));
        if direct.exists() {
            return Some(direct);
        }
        self.list_dbs()
            .into_iter()
            .find(|d| d.name == db)
            .map(|d| d.path)
    }
}

/// 建表（不存在才建）并补齐缺失字段；同时建时间索引
fn ensure_table(conn: &Connection, table: &str, fields: &[&str]) -> rusqlite::Result<()> {
    let mut ddl = format!(
        "CREATE TABLE IF NOT EXISTS {} (id INTEGER PRIMARY KEY AUTOINCREMENT, record_date TEXT, record_time TEXT",
        quote(table)
    );
    for f in fields {
        ddl.push_str(&format!(", {} TEXT", quote(f)));
    }
    ddl.push(')');
    conn.execute_batch(&ddl)?;

    // 补列：点表新增点位后，老库也要能继续写
    let existing = match columns_of(conn, table) {
        Ok(v) => v,
        Err(e) => {
            // 查不到现有字段就不动表结构（宁可这个月少一列，也不要 ALTER 到坏库）
            tracing::warn!("读取表 `{table}` 字段失败，跳过补列: {e}");
            Vec::new()
        }
    };
    for f in fields {
        if !existing.iter().any(|c| c == f) {
            let _ = conn.execute_batch(&format!(
                "ALTER TABLE {} ADD COLUMN {} TEXT",
                quote(table),
                quote(f)
            ));
        }
    }
    let _ = conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS {} ON {} (record_date, record_time)",
        quote(&format!("idx_{}_dt", sanitize_idx(table))),
        quote(table)
    ));
    Ok(())
}

/// 表的字段名
fn columns_of(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let cols: Vec<String> = {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({})", quote(table)))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(|e| e.to_string())?;
        rows.filter_map(|r| r.ok()).collect()
    };
    if cols.is_empty() {
        return Err(format!("表 `{table}` 不存在或没有字段"));
    }
    Ok(cols)
}

/// 库里最老一条记录的日期（没有表/没有数据返回 None）
fn first_record_date(guard: &HashMap<String, Connection>, db: &str) -> Option<String> {
    let conn = guard.get(db)?;
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok();
    let table = table?;
    conn.query_row(
        &format!("SELECT record_date FROM {} ORDER BY id ASC LIMIT 1", quote(&table)),
        [],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
}

/// 列出某个 `.db` 文件里的业务表
fn table_list(path: &Path) -> Result<Vec<String>, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let names: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        rows.filter_map(|r| r.ok()).collect()
    };
    Ok(names)
}

/// 把一个单元格读成文本
///
/// 为什么不直接 `r.get::<_, Option<String>>(i)`：`id` 是 INTEGER 列，rusqlite 的
/// `String` 只接受 TEXT，遇到 INTEGER 会报 InvalidColumnType，而外层又是
/// `filter_map(|r| r.ok())`——结果是**每一行都被静默丢掉**，页面显示"没数据"。
fn cell_to_text(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(i)? {
        ValueRef::Null => None,
        ValueRef::Integer(v) => Some(v.to_string()),
        ValueRef::Real(v) => Some(v.to_string()),
        ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
    })
}

/// SQLite 标识符转义（字段名可能含 `.`、空格、`#`）
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sanitize_idx(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '_' { c } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_all_drops_every_connection() {
        let dir = std::env::temp_dir().join("s7gw_store_close_all");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        {
            let mut guard = arch.lock();
            arch.conn("PLC1", &mut guard).unwrap();
            arch.conn("PLC2", &mut guard).unwrap();
        }
        // 第一次关掉 2 个，第二次没有可关的（幂等，退出路径重复调用也不会出错）
        assert_eq!(arch.close_all(), 2);
        assert_eq!(arch.close_all(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disable_closes_connections_and_stops_recording() {
        // v0.8.8：关归档必须"标志 + 断库"一起做，否则 -wal/-shm 要等到进程退出才消失
        let dir = std::env::temp_dir().join("s7gw_store_disable");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        {
            let mut guard = arch.lock();
            arch.conn("PLC1", &mut guard).unwrap();
            arch.conn("PLC2", &mut guard).unwrap();
        }
        assert!(arch.is_enabled());
        assert_eq!(arch.disable(), 2); // 关掉并断开 2 个连接
        assert!(!arch.is_enabled());
        assert_eq!(arch.disable(), 0); // 幂等
        // 断开后缓存应为空：再来一轮 tick 也不会重建连接（没有可归档的网关，直接返回 0）
        assert_eq!(arch.close_all(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_is_flushed_before_connections_close() {
        // v0.9.0：缓存里的行必须在断连接**之前**写进库（先写缓存，后断开）
        let dir = std::env::temp_dir().join("s7gw_store_pending_close");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        {
            let mut p = arch.lock_pending();
            p.push(PendingRow {
                db: "PLC1".to_string(),
                date: "2026-12-19".to_string(),
                time: "10:00:01".to_string(),
                tables: vec![(
                    "表1".to_string(),
                    vec![("温度".to_string(), "18.6".to_string())],
                )],
            });
        }
        assert_eq!(arch.pending_len(), 1);
        // close_all 内部：flush → WAL 合并 → drop 连接
        arch.close_all();
        assert_eq!(arch.pending_len(), 0);
        let (_cols, rows) = arch.query("PLC1", "表1", "", "", 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1].as_deref(), Some("2026-12-19")); // record_date
        assert_eq!(rows[0][3].as_deref(), Some("18.6")); // 第一个归档字段
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_db_only_takes_that_plc() {
        // PLC 掉线时只落它自己的缓存，别的 PLC 的缓存不受影响
        let dir = std::env::temp_dir().join("s7gw_store_flush_db");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        {
            let mut p = arch.lock_pending();
            for db in ["PLC1", "PLC2"] {
                p.push(PendingRow {
                    db: db.to_string(),
                    date: "2026-12-19".to_string(),
                    time: "10:00:02".to_string(),
                    tables: vec![(
                        "表1".to_string(),
                        vec![("温度".to_string(), "20".to_string())],
                    )],
                });
            }
        }
        assert_eq!(arch.flush_db("PLC1").unwrap(), 1);
        assert_eq!(arch.pending_len(), 1); // PLC2 的还在缓存
        assert!(arch.find_db("PLC2").is_none()); // 没落库就不应该建文件
        assert_eq!(arch.flush_db("PLC1").unwrap(), 0); // 幂等
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quote_escapes_double_quote() {
        assert_eq!(quote("a.b"), "\"a.b\"");
        assert_eq!(quote("he said \"x\""), "\"he said \"\"x\"\"\"");
    }

    #[test]
    fn create_insert_query_roundtrip() {
        let dir = std::env::temp_dir().join("s7gw_store_test");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        {
            let mut guard = arch.lock();
            let conn = arch.conn("PLC1", &mut guard).unwrap();
            let fields = ["温度.主机", "流量#进水"];
            ensure_table(conn, "制冷主机", &fields).unwrap();
            conn.execute(
                "INSERT INTO \"制冷主机\" (record_date, record_time, \"温度.主机\", \"流量#进水\") VALUES ('2026-12-17','10:00:00','18.6','225')",
                [],
            )
            .unwrap();
        }
        let (cols, rows) = arch.query("PLC1", "制冷主机", "", "", 10).unwrap();
        assert_eq!(cols[0], "id");
        assert_eq!(cols.len(), 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1].as_deref(), Some("2026-12-17"));
        assert_eq!(rows[0][3].as_deref(), Some("18.6"));
        // CSV 带 BOM，Excel 打开不乱码
        let csv = arch
            .export_csv("PLC1", "制冷主机", "", "", &[], 10)
            .unwrap();
        assert!(csv.starts_with('\u{feff}'));
        assert!(csv.contains("温度.主机"));
        // v0.9.1：只导出勾选的列（含 id，页面上"只看时间"就是这三列）
        let csv = arch
            .export_csv(
                "PLC1",
                "制冷主机",
                "",
                "",
                &["record_time".to_string(), "流量#进水".to_string()],
                10,
            )
            .unwrap();
        let head = csv.lines().next().unwrap().trim_start_matches('\u{feff}');
        assert_eq!(head, "record_time,流量#进水");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_and_export_are_ascending() {
        // v0.9.2：历史页与导出都要求"时间早的在前"
        let dir = std::env::temp_dir().join("s7gw_store_asc");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        {
            let mut guard = arch.lock();
            let conn = arch.conn("PLC1", &mut guard).unwrap();
            ensure_table(conn, "表1", &["温度"]).unwrap();
            for t in ["10:00:03", "10:00:01", "10:00:02"] {
                conn.execute(
                    &format!("INSERT INTO \"表1\" (record_date, record_time, \"温度\") VALUES ('2026-12-19','{t}','1')"),
                    [],
                )
                .unwrap();
            }
        }
        let (_, rows) = arch.query("PLC1", "表1", "", "", 10).unwrap();
        let times: Vec<&str> = rows.iter().map(|r| r[2].as_deref().unwrap_or("")).collect();
        assert_eq!(times, vec!["10:00:01", "10:00:02", "10:00:03"]);
        let csv = arch.export_csv("PLC1", "表1", "", "", &[], 10).unwrap();
        let first = csv.lines().nth(1).unwrap();
        assert!(first.contains("10:00:01"), "导出的第一行应该是最早的数据：{first}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn norm_time_fills_missing_seconds() {
        // 只填到分钟/日期时补齐边界，否则字符串比较会漏掉区间内后面的数据
        assert_eq!(norm_time("2026-12-19 11:44", false), "2026-12-19 11:44:00");
        assert_eq!(norm_time("2026-12-19 11:44", true), "2026-12-19 11:44:59");
        assert_eq!(norm_time("2026-12-19", false), "2026-12-19 00:00:00");
        assert_eq!(norm_time("2026-12-19", true), "2026-12-19 23:59:59");
        assert_eq!(norm_time("2026-12-19 11:44:36", true), "2026-12-19 11:44:36");
        // 前端 datetime-local 传的是 T 分隔，这里顺手兼容
        assert_eq!(norm_time("2026-12-19T11:44", true), "2026-12-19 11:44:59");
    }

    #[test]
    fn report_err_mutes_repeated_sentence() {
        // v0.10.3：同一句话只报一次（现场 2000 行/轮 → 2000 条 WARN 把日志刷满）
        let dir = std::env::temp_dir().join("s7gw_store_err_mute");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();

        arch.report_err("PLC1", "写入失败（t）: attempt to write a readonly database");
        let first = {
            let st = arch.err.lock().unwrap();
            (st.last.clone(), st.last_secs, st.repeats)
        };
        // 再报 100 次同一句：时间戳不动（不再打印），只累加被压掉的次数
        for _ in 0..100 {
            arch.report_err("PLC1", "写入失败（t）: attempt to write a readonly database");
        }
        let again = {
            let st = arch.err.lock().unwrap();
            (st.last.clone(), st.last_secs, st.repeats)
        };
        assert_eq!(again.0, first.0);
        assert_eq!(again.1, first.1, "同一句话不该再打印（时间戳不变）");
        assert_eq!(again.2, 100, "被压掉的次数要能累计出来");

        // 错误内容变了（换了原因）必须立刻打印
        arch.report_err("PLC1", "写入失败（t）: database is locked");
        let changed = {
            let st = arch.err.lock().unwrap();
            (st.last.clone(), st.repeats)
        };
        assert!(changed.0.contains("locked"));
        assert_eq!(changed.1, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn err_hint_explains_readonly_database() {
        // 只读库是现场最常踩的坑：提示必须给出可执行的处理办法
        let dir = std::env::temp_dir().join("s7gw_store_err_hint");
        let _ = std::fs::remove_dir_all(&dir);
        let arch = Archiver::new(&dir).unwrap();
        let h = arch.err_hint("写入失败（t）: attempt to write a readonly database");
        assert!(h.contains("chown"), "只读库提示要告诉现场怎么改属主：{h}");
        let h = arch.err_hint("写入失败（t）: disk I/O error: No space left on device");
        assert!(h.contains("磁盘"), "磁盘满要有单独提示：{h}");
        assert_eq!(arch.err_hint("写入失败（t）: 别的错误"), "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
