//! 日志落盘（M3）：`logs/run.log`（运行/错误）+ `logs/write.log`（写入记录）双文件。
//!
//! ## 为什么分两个文件
//!
//! 现场复盘是两种完全不同的场景：
//! 1. **掉线/读不到** → 翻"运行日志"，看连接、PDU、错误码；
//! 2. **"谁把阀门打开了"** → 翻"写入日志"，只要一行一条的写入流水。
//!
//! 混在一个文件里，写入记录会被心跳日志淹没，所以按 **tracing target** 分流：
//! 写日志统一用 `tracing::info!(target: "write", ...)`。
//!
//! ## 为什么不用 tracing-appender
//!
//! 它按**时间**滚动，而工控现场更关心"文件别长到几个 G"。这里自己实现按**大小**滚动，
//! 也不多引一个依赖：一个 `io::Write` + `Mutex` 就够了。滚动规则：
//! `run.log` → `run.log.1` → ... → `run.log.5`（最老的丢弃）。

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// 单文件上限：20MB（超过就滚一份）
const MAX_BYTES: u64 = 20 * 1024 * 1024;
/// 保留份数
const KEEP: usize = 5;

/// 控制台写出口的全局句柄（横幅等 `println!` 之外的内容也要走同一套行数限制）
static CONSOLE: OnceLock<ConsoleWriter> = OnceLock::new();

/// 当前控制台是否真的支持 ANSI/VT 转义（Win7 的 conhost 不支持）
///
/// 不限行数（`控制台行数 = 0`）时是直通写，没法用原生绘制，只能靠转义序列上色；
/// 这个标记为 `false` 时就把颜色码去掉，免得屏幕上出现一堆 `←[36m`。
static VT_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// =====================================================================
// 重复抑制：同一句话在窗口期内只输出一次（v0.12.4 改成按指纹缓存）
// =====================================================================
//
// 现场最常见的日志垃圾不是"内容多"，而是"同一句话每 3 秒一句"：
// PLC 掉线重连、broker 连不上、某个端口被占用……一晚上能刷出几十兆同样的行，
// 把真正有用的那几行冲得找不见。
//
// **v0.12.4 之前的做法有漏洞**：只跟"上一条"比。只要中间插进来任何一条别的日志
// （采集摘要、Web 请求、另一台 PLC 的告警），比较基准就被顶掉，
// 于是"端口被占用"照样每 3 秒落一行 —— 现场看到的就是"疯狂写日志"。
//
// 现在的规则（控制台与 run.log 各自独立计数，互不影响）：
// 1. 每行算一个**指纹**（去掉 ANSI 颜色与行首时间戳），在缓存里查：
//    同一个指纹在窗口期内出现过 → 丢弃，只累加次数（中间插别的日志不影响）；
// 2. 窗口期按级别分开：WARN / ERROR 用 `日志重复抑制分钟`（默认 30 分钟，0 = 只报一次），
//    INFO / DEBUG 固定 60 秒；
// 3. 新内容输出前，如果它之前被抑制过 N 次，先补一行「（重复 N 次，已省略）」。

/// INFO/DEBUG 的抑制窗口（这类日志本来就不该刷屏）
const DEDUP_WINDOW_INFO: Duration = Duration::from_secs(60);

/// WARN/ERROR 的抑制窗口，`init` 时按配置覆盖（默认 30 分钟；0 = 永不重复）
static DEDUP_WINDOW_WARN: OnceLock<Duration> = OnceLock::new();

/// 缓存上限：现场日志内容种类不会太多，超了按最久没出现的淘汰
const DEDUP_MAX_ENTRIES: usize = 512;

/// 当前 WARN/ERROR 的抑制窗口
fn warn_window() -> Duration {
    *DEDUP_WINDOW_WARN.get().unwrap_or(&Duration::from_secs(30 * 60))
}

/// 日志行指纹：去掉 ANSI 颜色序列和行首时间戳，剩下的内容才算"同一句话"
fn fingerprint(line: &str) -> String {
    // 去掉 ANSI：`\x1b[2m` / `\x1b[0m` 这类
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI 是 `ESC [` + 参数 + 一个 0x40~0x7E 的终止字节（`m`/`H`/`J` 等）。
            // 注意 `'['` 本身落在 0x40~0x7E 里，必须先把它吃掉再去等终止字节，
            // 否则 `\x1b[2m` 会被剥成 `2m` 留在指纹里（彩色/无色两种输出的指纹就对不上了）。
            if let Some(first) = chars.next() {
                if first == '[' {
                    for c2 in chars.by_ref() {
                        if ('@'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
                // 其它转义（`ESC x`）只占一个字符，已随 first 一起丢掉
            }
        } else {
            plain.push(c);
        }
    }
    // 去掉行首 `YYYY-MM-DD HH:MM:SS`：tracing 的 `SecondTimer` 就是这个格式
    let trimmed = plain.trim_start();
    let bytes = trimmed.as_bytes();
    let looks_like_time = bytes.len() > 19
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b' '
        && bytes[13] == b':'
        && bytes[16] == b':';
    let body = if looks_like_time {
        trimmed[19..].trim_start()
    } else {
        trimmed
    };
    body.to_string()
}

/// 一行日志该不该输出
#[derive(Debug)]
enum Verdict {
    /// 新内容，正常输出
    Print,
    /// 与上一条相同（窗口内），丢弃
    Drop,
    /// 这条内容之前被抑制过 N 次，先补一行说明再输出本行
    PrintAfter(u32),
}

/// 单个输出方向的重复抑制状态（按指纹缓存，不看"上一条"是谁）
#[derive(Default)]
struct Dedup {
    /// 指纹 → 该内容上次真正输出的时间 + 期间被抑制的次数
    seen: std::collections::HashMap<String, Seen>,
}

/// 一条内容的历史
struct Seen {
    /// 上次真正输出的时刻
    last: Instant,
    /// 从那次输出到现在被丢弃了多少行
    repeats: u32,
}

impl Dedup {
    fn check(&mut self, line: &str) -> Verdict {
        let fp = fingerprint(line);
        // WARN / ERROR 的窗口更长：现场"一直坏着"的状态不该每 5 分钟再写一遍
        // 注意指纹已经剥掉行首时间戳，级别词可能落在最开头，所以两边补空格再比
        let probe = format!(" {fp} ");
        let is_alert = probe.contains(" WARN ") || probe.contains(" ERROR ");
        let window = if is_alert {
            warn_window()
        } else {
            DEDUP_WINDOW_INFO
        };
        let now = Instant::now();

        let mut emit_now = true;
        let mut repeats = 0;
        match self.seen.get_mut(&fp) {
            Some(s) => {
                let fresh = now.duration_since(s.last) >= window;
                if !fresh {
                    // 窗口内：丢弃本行，只记次数
                    s.repeats = s.repeats.saturating_add(1);
                    emit_now = false;
                } else {
                    repeats = std::mem::take(&mut s.repeats);
                    s.last = now;
                }
            }
            None => {
                // 缓存满了淘汰"最久没出现"的那条，防止常驻进程无限增长
                if self.seen.len() >= DEDUP_MAX_ENTRIES {
                    if let Some(k) = self
                        .seen
                        .iter()
                        .min_by_key(|(_, v)| v.last)
                        .map(|(k, _)| k.clone())
                    {
                        self.seen.remove(&k);
                    }
                }
                self.seen.insert(fp, Seen { last: now, repeats: 0 });
            }
        }
        if !emit_now {
            return Verdict::Drop;
        }
        if repeats > 0 {
            Verdict::PrintAfter(repeats)
        } else {
            Verdict::Print
        }
    }
}

/// 说明行（带时间戳）：重复结束、出一条新内容之前补的一行
fn note_line(n: u32) -> String {
    format!(
        "{}  （上一条相同内容重复 {n} 次，已省略）",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    )
}


// =====================================================================
// 控制台输出（行数限制 + 颜色）
// =====================================================================

/// 控制台缓冲状态
struct ConsoleState {
    /// 0 = 不限行数（直通输出）；>0 = 只保留最近 N 行
    limit: usize,
    /// 常驻头部（横幅）：清屏重画时永远排在最前面，不参与行数淘汰
    header: Vec<String>,
    /// 已输出的行（超过 limit 时最老的丢掉）
    lines: VecDeque<String>,
    /// 还没凑满一行的半截内容
    pending: String,
    /// 与上一条比是否重复（同一句话不重复刷屏）
    dedup: Dedup,
}

/// 控制台 writer：`limit = 0` 时等价于 `std::io::stdout()`，
/// `limit > 0` 时自己做"滚动窗口"——超过 N 行就清屏重画最后 N 行。
///
/// 为什么不用系统的 `mode con lines=`：那会改掉用户整个 CMD 窗口的缓冲区，
/// 程序退出后不恢复；这里只在程序自己输出时控制，退出即还原。
#[derive(Clone)]
pub struct ConsoleWriter {
    state: Arc<Mutex<ConsoleState>>,
}

impl ConsoleWriter {
    fn new(limit: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(ConsoleState {
                limit,
                header: Vec::new(),
                lines: VecDeque::new(),
                pending: String::new(),
                dedup: Dedup::default(),
            })),
        }
    }

    /// 整屏重画：**清屏** → 横幅 → 最后 N 行明细
    ///
    /// 现场反馈过三个毛病：
    /// 1. 每次打印是重画整屏，但往上滚还能看到旧的历史行；
    /// 2. 明细行数比窗口高时整屏上翻，横幅被顶出可视区，看起来"横幅没了"；
    /// 3. **每打一条日志就多一个横幅**——`\x1b[2J` 在没开 VT 的 conhost 里不生效，
    ///    清屏没发生，只是在往下接着写。
    ///
    /// 所以 v0.7.7 起，Windows 上不再用转义序列清屏，直接调 Console API 绘制
    /// （见 `wincon` 模块）：缩缓冲区 → 整屏填空格 → 光标回左上 → 逐行写+属性。
    /// 只有拿不到控制台（重定向/管道）或非 Windows 时才退回转义序列。
    fn draw(st: &ConsoleState) -> io::Result<()> {
        let rows = console_rows();
        // 留给明细的行数：窗口高度 - 横幅 - 1（留一行余量）；拿不到窗口高度就按配置来
        let max_body = rows
            .map(|r| r.saturating_sub(st.header.len() + 1))
            .unwrap_or(usize::MAX);
        let keep = st.limit.min(max_body.max(1));
        let skip = st.lines.len().saturating_sub(keep);

        // ---- 首选：Windows 原生绘制（不依赖 VT，Win7/10/11 CMD 都行）----
        #[cfg(windows)]
        {
            if let Some(con) = wincon::Console::open() {
                let mut buf: Vec<Vec<(String, u16)>> =
                    Vec::with_capacity(st.header.len() + st.lines.len() - skip);
                // v0.7.9：横幅与日志行都改成"分段着色"——
                // 横幅里"仓库/博客/邮箱"的标签一个色、值另一个色；日志的时间戳灰、
                // INFO/WARN/ERROR 标签各自一色、正文默认色。层次全靠这里解析 ANSI 得到。
                for l in &st.header {
                    buf.push(segments_for(l));
                }
                for l in st.lines.iter().skip(skip) {
                    buf.push(segments_for(l));
                }
                return con.paint(&buf);
            }
        }

        // ---- 退回：非 Windows / 拿不到控制台时用转义序列 ----
        shrink_scrollback(rows);
        let mut buf = String::from("\x1b[2J\x1b[H");
        let mut first = true;
        for l in st.header.iter().chain(st.lines.iter().skip(skip)) {
            if !first {
                buf.push_str("\r\n");
            }
            first = false;
            buf.push_str(l);
            // 每行擦到行尾：新旧内容长度不同时不会留下上一屏的残字
            buf.push_str("\x1b[K");
        }
        buf.push_str("\x1b[J");
        let out = io::stdout();
        let mut out = out.lock();
        out.write_all(buf.as_bytes())?;
        out.flush()
    }

    /// 设置常驻头部（横幅）：立即重画；之后每次重画都会先画它，永不被行数淘汰
    fn set_header(&self, text: &str) {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        st.header = text.lines().map(|l| l.to_string()).collect();
        if st.limit > 0 {
            let _ = Self::draw(&st);
            return;
        }
        drop(st);
        // 不限行数：横幅只打印一次，之后靠终端自己的滚动（与以前行为一致）
        console_print(text);
    }

    /// 输出一段文本（可能包含多行，也可能只有半行）
    fn emit(&self, text: &str) -> io::Result<()> {
        let mut st = match self.state.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };

        // 先按行拆（日志一条一行；横幅是多行块），再逐行做"相同内容只留一条"
        st.pending.push_str(text);
        let mut ready: Vec<String> = Vec::new();
        while let Some(pos) = st.pending.find('\n') {
            let line: String = st.pending.drain(..=pos).collect();
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            match st.dedup.check(&line) {
                Verdict::Drop => {}
                Verdict::Print => ready.push(line),
                Verdict::PrintAfter(n) => {
                    ready.push(note_line(n));
                    ready.push(line);
                }
            }
        }

        // 不限行数：直通（半行也立刻吐出去，横幅之类整块文本最后不一定带换行）
        if st.limit == 0 {
            // 控制台不认 VT（如 Win7 conhost）时去掉颜色码，否则会看到 `←[36m` 这类乱码
            let strip = !VT_OK.load(std::sync::atomic::Ordering::Relaxed);
            let out = io::stdout();
            let mut out = out.lock();
            for l in &ready {
                if strip {
                    out.write_all(strip_ansi(l).as_bytes())?;
                } else {
                    out.write_all(l.as_bytes())?;
                }
                out.write_all(b"\n")?;
            }
            if !st.pending.is_empty() {
                out.write_all(st.pending.as_bytes())?;
                st.pending.clear();
            }
            out.flush()?;
            return Ok(());
        }

        if ready.is_empty() {
            return Ok(()); // 这一行还没写完 / 全是被抑制的重复行
        }
        for l in ready {
            st.lines.push_back(l);
        }
        while st.lines.len() > st.limit {
            st.lines.pop_front();
        }
        Self::draw(&st)
    }
}

impl Write for ConsoleWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        self.emit(&text)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

impl<'a> MakeWriter<'a> for ConsoleWriter {
    type Writer = ConsoleWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// 往控制台写一段非日志文本（横幅、协议服务清单这类多行块）
///
/// 走同一个 writer，才能和日志行一样受"控制台行数"限制，
/// 否则横幅会被下一次清屏擦掉，或者把缓冲区算错。
pub fn console_print(text: &str) {
    match CONSOLE.get() {
        Some(w) => {
            let _ = w.emit(text);
        }
        None => {
            print!("{text}");
            let _ = io::stdout().flush();
        }
    }
}

/// 日志目录（`init` 里记下来，`log_banner` 用）
static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();
/// 是否记录写入流水（决定要不要往 write.log 写横幅，避免开关关掉还建文件）
static WRITE_LOG_ON: OnceLock<bool> = OnceLock::new();
/// 日志文件顶部的纯文本横幅（**只在文件是新建/空的时候**写一次）
///
/// 现场把日志拷来拷去，横幅写一次就够；每启动一次都插一段"==== 启动 ===="
/// 会把真正有用的记录往后顶（清一色都是标题行），翻日志还得先跳过一片分隔线。
static LOG_HEADER: OnceLock<String> = OnceLock::new();

/// 设置常驻横幅：清屏重画时永远排在最上面，不会被"控制台行数"淘汰
pub fn set_banner(text: &str) {
    match CONSOLE.get() {
        Some(w) => w.set_header(text),
        None => console_print(text),
    }
}

/// 当前 stdout 是不是真的控制台窗口
///
/// 重定向到文件/管道时为 `false`：此时横幅要用无颜色版本，否则 `\x1b[36m`
/// 这些颜色码会被当成普通字符写进文件。
pub fn on_console() -> bool {
    console_rows().is_some()
}

/// 把横幅（纯文本、无颜色）登记为"日志文件新建时写在最前面的一段"
///
/// 注意语义变了：**不再每次启动都往文件里插一段**。文件已存在（有历史记录）就只追加记录；
/// 只有 run.log / write.log 被删、被滚走、或第一次创建时才把横幅写进去。
pub fn log_banner(plain: &str) {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    // 横幅末尾补一行启动时间：一个文件可能跨很多天，第一行就能看出这份日志从什么时候开始记
    let _ = LOG_HEADER.set(format!("{plain}\n启动时间：{stamp}\n"));
}

/// Windows 控制台打开 ANSI/VT 处理（`\x1b[2J` 这类序列才会生效，颜色也靠它）
///
/// 直接用 kernel32 的两个函数，不引入 `windows-sys`：
/// 只为两个 FFI 声明拖一个依赖不划算。
#[cfg(windows)]
fn enable_vt() -> bool {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetConsoleMode(h: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h as isize == -1 {
            return false;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(h, &mut mode) != 0 {
            // 输出被重定向到文件时这里会失败，失败就保持原样（不影响程序）
            if SetConsoleMode(
                h,
                mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            ) == 0
            {
                return false;
            }
            // Win7 的 conhost 没有 VT：GetConsoleMode 能过但设置后仍不认序列，
            // 所以再取一次模式确认标记真的置上了
            let mut after: u32 = 0;
            if GetConsoleMode(h, &mut after) != 0 {
                return after & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0;
            }
        }
        false
    }
}

#[cfg(not(windows))]
fn enable_vt() -> bool {
    // 类 Unix 终端默认就吃 ANSI 序列
    true
}

#[cfg(windows)]
mod wincon {
    //! Windows 控制台原生绘制（不依赖 ANSI/VT）
    //!
    //! ## 为什么不能用转义序列清屏
    //!
    //! `\x1b[2J` 只在"VT 处理已打开"的控制台里生效：
    //! Win10 1511 之前的 conhost 根本没有；Win10/11 的 conhost 默认也是关的，
    //! 只有 Windows Terminal 默认开。现场反馈"每打一条日志就多一个横幅"，
    //! 就是序列被当成普通字符/被忽略造成的——清屏没发生，只是在往下接着写。
    //!
    //! 所以限行模式改成**直接调 Console API**：
    //! 缩缓冲区（物理清掉滚动历史）→ 整屏填空格 + 默认属性 → 光标回左上 → 逐行写。
    //! Win7 / Win10 / Win11 的 CMD 都支持这几个函数。

    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct Coord {
        pub x: i16,
        pub y: i16,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct SmallRect {
        pub left: i16,
        pub top: i16,
        pub right: i16,
        pub bottom: i16,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct BufferInfo {
        pub size: Coord,
        pub cursor: Coord,
        pub attributes: u16,
        pub window: SmallRect,
        pub max_size: Coord,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n: u32) -> *mut c_void;
        fn GetConsoleScreenBufferInfo(h: *mut c_void, info: *mut BufferInfo) -> i32;
        fn SetConsoleScreenBufferSize(h: *mut c_void, size: Coord) -> i32;
        fn SetConsoleCursorPosition(h: *mut c_void, pos: Coord) -> i32;
        fn FillConsoleOutputCharacterW(
            h: *mut c_void,
            c: u16,
            n: u32,
            pos: Coord,
            written: *mut u32,
        ) -> i32;
        fn FillConsoleOutputAttribute(
            h: *mut c_void,
            attr: u16,
            n: u32,
            pos: Coord,
            written: *mut u32,
        ) -> i32;
        fn WriteConsoleW(
            h: *mut c_void,
            buf: *const u16,
            n: u32,
            written: *mut u32,
            reserved: *mut c_void,
        ) -> i32;
        fn SetConsoleTextAttribute(h: *mut c_void, attr: u16) -> i32;
    }

    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    /// 黑底灰白（conhost 默认）
    pub const ATTR_DEFAULT: u16 = 0x07;
    /// 黑底亮黄：WARN / 链接值
    pub const ATTR_WARN: u16 = 0x0E;
    /// 黑底亮红：ERROR / Ctrl+C 提示
    pub const ATTR_ERROR: u16 = 0x0C;
    /// 黑底灰：时间戳、"作者："这类标签（层次里的"底"）
    pub const ATTR_DIM: u16 = 0x08;

    pub struct Console {
        h: *mut c_void,
    }

    impl Console {
        /// 拿到当前进程的标准输出控制台；不是控制台（重定向/管道）时返回 `None`
        pub fn open() -> Option<Self> {
            unsafe {
                let h = GetStdHandle(STD_OUTPUT_HANDLE);
                if h.is_null() || h as isize == -1 {
                    return None;
                }
                let mut info = BufferInfo::default();
                if GetConsoleScreenBufferInfo(h, &mut info) == 0 {
                    return None;
                }
                Some(Console { h })
            }
        }

        /// 窗口可见高度（行）
        pub fn rows(&self) -> Option<usize> {
            unsafe {
                let mut info = BufferInfo::default();
                if GetConsoleScreenBufferInfo(self.h, &mut info) == 0 {
                    return None;
                }
                let rows = (info.window.bottom - info.window.top + 1).max(0) as usize;
                (rows > 0).then_some(rows)
            }
        }

        /// 清屏 + 逐行逐段写（每段自带属性）
        ///
        /// `lines`：每行是若干 `(文字, 控制台属性)` 段。分段是为了"一条线里几种颜色"——
        /// 时间戳灰、级别标签绿/黄/红、正文默认色，一眼就能分出层次。
        ///
        /// 顺序很关键：先把光标挪回左上，再缩缓冲区（光标不能落在新边界外），
        /// 再整屏填空白，最后才写内容。
        pub fn paint(&self, lines: &[Vec<(String, u16)>]) -> std::io::Result<()> {
            unsafe {
                let mut info = BufferInfo::default();
                if GetConsoleScreenBufferInfo(self.h, &mut info) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let width = (info.window.right - info.window.left + 1).max(1) as i32;
                let height = (info.window.bottom - info.window.top + 1).max(1) as i32;

                let _ = SetConsoleCursorPosition(self.h, Coord { x: 0, y: 0 });
                // 缓冲区 = 窗口高度：等于把"上面"的历史行直接砍掉，上拉也没东西可看
                if info.size.y != height as i16 {
                    let _ = SetConsoleScreenBufferSize(
                        self.h,
                        Coord {
                            x: info.size.x.max(width as i16),
                            y: height as i16,
                        },
                    );
                }

                let mut written: u32 = 0;
                let cells = (width * height) as u32;
                let _ = FillConsoleOutputCharacterW(
                    self.h,
                    b' ' as u16,
                    cells,
                    Coord { x: 0, y: 0 },
                    &mut written,
                );
                let _ = FillConsoleOutputAttribute(
                    self.h,
                    ATTR_DEFAULT,
                    cells,
                    Coord { x: 0, y: 0 },
                    &mut written,
                );
                let _ = SetConsoleCursorPosition(self.h, Coord { x: 0, y: 0 });

                let n = lines.len().min(height as usize);
                for (i, segs) in lines.iter().take(n).enumerate() {
                    // 行底色：用第一段的属性铺满整行（空格子跟着这个前景色，看起来是整块）
                    let base = segs.first().map(|(_, a)| *a).unwrap_or(ATTR_DEFAULT);
                    let _ = FillConsoleOutputAttribute(
                        self.h,
                        base,
                        width as u32,
                        Coord { x: 0, y: i as i16 },
                        &mut written,
                    );
                    // 按显示宽度截断后再写：超宽换行会把整屏顶乱
                    for (text, attr) in fit_segments(segs, width as usize - 1) {
                        // 关键：WriteConsoleW 写入的字符用的是**当前文本属性**，
                        // 不是格子里的旧属性，所以每段都要显式设一次
                        let _ = SetConsoleTextAttribute(self.h, attr);
                        let wide: Vec<u16> = text.encode_utf16().collect();
                        let mut w: u32 = 0;
                        let _ = WriteConsoleW(
                            self.h,
                            wide.as_ptr(),
                            wide.len() as u32,
                            &mut w,
                            std::ptr::null_mut(),
                        );
                    }
                    if i + 1 < n {
                        let _ = SetConsoleTextAttribute(self.h, ATTR_DEFAULT);
                        let crlf = [b'\r' as u16, b'\n' as u16];
                        let mut w: u32 = 0;
                        let _ = WriteConsoleW(
                            self.h,
                            crlf.as_ptr(),
                            2,
                            &mut w,
                            std::ptr::null_mut(),
                        );
                    }
                }
                // 收尾复位成默认属性，别把颜色留给后面的输出
                let _ = SetConsoleTextAttribute(self.h, ATTR_DEFAULT);
                Ok(())
            }
        }
    }

    /// 按"显示宽度"截断一串分段（中文/全角算 2 列），返回还要写的段
    ///
    /// 截断必须**跨段**算总宽度：不能每段各自截一刀，否则一整行会比窗口更宽。
    fn fit_segments(segs: &[(String, u16)], cols: usize) -> Vec<(String, u16)> {
        let mut used = 0usize;
        let mut out: Vec<(String, u16)> = Vec::new();
        for (text, attr) in segs {
            let mut keep = String::new();
            for c in text.chars() {
                let w = if is_wide(c) { 2 } else { 1 };
                if used + w > cols {
                    break;
                }
                used += w;
                keep.push(c);
            }
            if !keep.is_empty() {
                out.push((keep, *attr));
            }
            if used >= cols {
                break;
            }
        }
        out
    }

    fn is_wide(c: char) -> bool {
        matches!(c as u32,
            0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 |
            0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 |
            0xFFE0..=0xFFE6 | 0x1F300..=0x1FAFF)
    }
}

/// 去掉 ANSI 颜色/控制序列（原生绘制时颜色由属性决定，文字里不能带转义符）
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // CSI：ESC [ 参数... 终止字节(0x40..=0x7E)；其它转义直接吃掉下一个字符
        if it.peek() == Some(&'[') {
            it.next();
            for c2 in it.by_ref() {
                if ('\x40'..='\x7e').contains(&c2) {
                    break;
                }
            }
        } else {
            it.next();
        }
    }
    out
}

/// 把一行带 ANSI 颜色码的文本拆成"分段 + 控制台属性"（原生绘制用）
///
/// ## 为什么原生模式不能直接剥掉颜色码
///
/// 以前 `strip_ansi` 一剥，整行只剩一个属性（横幅全青、日志全白），
/// 屏幕上一片同一个颜色，看不出哪里是重点。v0.7.9 起改成把 ANSI 的 SGR
/// 参数**翻译**成 conhost 的 16 色属性：
///
/// | ANSI | 含义 | conhost 属性 |
/// |---|---|---|
/// | 30–37 | 标准前景 | 0–7 |
/// | 90–97 | 亮前景 | 8–15 |
/// | 1 | 加粗 | 前景 +8（黑底上等价于"亮"） |
/// | 2 | 变暗 | 白 → 灰（0x08） |
/// | 0 / 39 | 复位 | 默认 0x07 |
///
/// 没有颜色码的行（去重说明之类）按关键字整行上色，保住"WARN 一眼看到"。
#[cfg(windows)]
fn segments_for(line: &str) -> Vec<(String, u16)> {
    let mut out: Vec<(String, u16)> = Vec::new();
    let mut buf = String::new();
    let mut fg: u16 = 7;
    let mut bold = false;
    let mut dim = false;
    let mut saw = false;
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            buf.push(c);
            continue;
        }
        if it.peek() != Some(&'[') {
            // 非 CSI 转义（`ESC x`）：吃掉一个字符，别让它进屏幕
            it.next();
            continue;
        }
        it.next();
        let mut params = String::new();
        let mut end = '\0';
        for c2 in it.by_ref() {
            if ('\x40'..='\x7e').contains(&c2) {
                end = c2;
                break;
            }
            params.push(c2);
        }
        if end != 'm' {
            continue; // 只关心 SGR（颜色/加粗），光标之类的位置控制直接扔
        }
        saw = true;
        if !buf.is_empty() {
            out.push((std::mem::take(&mut buf), color_attr(fg, bold, dim)));
        }
        for p in params.split(';') {
            match p.trim().parse::<u16>().unwrap_or(0) {
                0 => {
                    fg = 7;
                    bold = false;
                    dim = false;
                }
                1 => bold = true,
                2 => dim = true,
                22 => {
                    bold = false;
                    dim = false;
                }
                30..=37 => fg = p.trim().parse::<u16>().unwrap_or(0) - 30,
                39 => fg = 7,
                90..=97 => fg = p.trim().parse::<u16>().unwrap_or(0) - 90 + 8,
                _ => {}
            }
        }
    }
    if !buf.is_empty() {
        out.push((buf, color_attr(fg, bold, dim)));
    }
    if !saw {
        let a = if line.contains(" ERROR ") {
            wincon::ATTR_ERROR
        } else if line.contains(" WARN ") {
            wincon::ATTR_WARN
        } else {
            wincon::ATTR_DEFAULT
        };
        return vec![(line.to_string(), a)];
    }
    out
}

/// ANSI 前景/粗体/变暗 → conhost 文本属性（黑底）
#[cfg(windows)]
fn color_attr(fg: u16, bold: bool, dim: bool) -> u16 {
    let mut a = fg & 0x0F;
    if bold && a < 8 {
        a += 8; // 加粗 = 亮色
    }
    if dim && a == 7 {
        a = wincon::ATTR_DIM; // 白变暗 = 灰
    }
    a
}

/// 控制台可见高度（行数）：拿不到（输出被重定向到文件/管道）时返回 `None`
///
/// 为什么需要它：用户把"控制台行数"配成 100，窗口却只有 30 行时，
/// 硬画 100 行会把整屏顶上去——横幅被挤出可视区，看起来像"横幅丢了"。
#[cfg(windows)]
fn console_rows() -> Option<usize> {
    wincon::Console::open().and_then(|c| c.rows())
}

#[cfg(not(windows))]
fn console_rows() -> Option<usize> {
    None
}

/// 把控制台**缓冲区**缩到窗口高度，物理上不留滚动历史
///
/// `\x1b[3J` 在 Windows Terminal / 新 conhost 上有效，老 conhost（Win7/2012 常见）不认，
/// 上拉还是能看到旧行。缩缓冲区是等效手段：缓冲区高度 = 窗口高度时，根本没有"上面"可滚。
/// 只影响本程序所在的这个控制台窗口，退出窗口即恢复（不动注册表里的默认值）。
#[cfg(windows)]
fn shrink_scrollback(rows: Option<usize>) {
    #[repr(C)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[repr(C)]
    struct Info {
        size: Coord,
        cursor: Coord,
        attrs: u16,
        window: SmallRect,
        max_window: Coord,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n: u32) -> *mut std::ffi::c_void;
        fn GetConsoleScreenBufferInfo(h: *mut std::ffi::c_void, info: *mut Info) -> i32;
        fn SetConsoleScreenBufferSize(h: *mut std::ffi::c_void, size: Coord) -> i32;
        fn SetConsoleCursorPosition(h: *mut std::ffi::c_void, pos: Coord) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    let Some(rows) = rows else { return };
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h as isize == -1 {
            return;
        }
        let mut info: Info = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(h, &mut info) == 0 {
            return;
        }
        // 缓冲区已经不高于窗口：没什么可清的
        if info.size.y <= rows as i16 || info.size.y <= 0 {
            return;
        }
        let width = info.size.x.max(1);
        // 先把光标挪到左上：缓冲区缩小时光标不能落在新边界之外
        let _ = SetConsoleCursorPosition(h, Coord { x: 0, y: 0 });
        // 失败很正常（老系统限制最小高度、其它进程正在写），失败就继续用 3J 兜底
        let _ = SetConsoleScreenBufferSize(
            h,
            Coord {
                x: width,
                y: rows as i16,
            },
        );
    }
}

#[cfg(not(windows))]
fn shrink_scrollback(_rows: Option<usize>) {}

/// 按大小滚动的日志文件
struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    /// 这个文件还是"空文件"：下次写入前得先把横幅写进去
    ///
    /// 三种情况会把它置 true：① 启动时文件不存在 / 长度为 0；② 滚动出新文件；
    /// ③ 运行中文件被人删了、写失败后重建。已经在写的旧文件一律为 false（只追加记录）。
    need_header: bool,
    /// 上次检查"路径还在不在"的时刻（v0.10.4）
    ///
    /// 见 [`Self::ensure_exists`]：Linux 上删掉正在写的日志文件不会让写入报错，
    /// 光靠"写失败再重建"永远等不到那个错误。
    last_check: Instant,
}

/// 多久 stat 一次日志路径（秒级足够：删除日志是人工动作，晚 1 秒重建也能接受）
const CHECK_EVERY: Duration = Duration::from_secs(1);

impl RotatingFile {
    fn open(path: PathBuf) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            file,
            size,
            need_header: size == 0,
            last_check: Instant::now(),
        })
    }

    /// 日志文件（或 `logs` 目录）被删掉后重建（v0.10.4）
    ///
    /// ## 为什么必须做这一步
    ///
    /// Windows 上删一个正在写的文件会失败（句柄独占），但 **Linux / macOS 上 `rm` 会成功**：
    /// 目录项没了，进程手里的句柄还指着那个已摘链的 inode——之后每次 `write` 都返回成功，
    /// 内容写进一个没人能打开的文件，磁盘上再也看不到 `run.log` / `write.log`。
    /// 老代码只在"写入报错"时才 `reopen()`，于是这个分支在 Linux 上永远进不去，
    /// 现场表现就是"删了日志文件，之后再也不生成"。
    ///
    /// 所以改成定期 stat 路径本身：不存在就重新 open（顺手把 `logs` 目录建回来）。
    fn ensure_exists(&mut self) {
        if self.last_check.elapsed() < CHECK_EVERY {
            return;
        }
        self.last_check = Instant::now();
        if self.path.exists() {
            return;
        }
        // 重建失败的下一轮还会再试（每 1 秒最多一次，不会打爆磁盘）
        let _ = self.reopen();
    }

    fn rotate(&mut self) -> io::Result<()> {
        // run.log.5 丢掉，其余依次后移
        let _ = std::fs::remove_file(self.path.with_extension(format!("log.{KEEP}")));
        for i in (1..KEEP).rev() {
            let from = self.path.with_extension(format!("log.{i}"));
            let to = self.path.with_extension(format!("log.{}", i + 1));
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
        let first = self.path.with_extension("log.1");
        let _ = std::fs::rename(&self.path, &first);
        self.file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.size = 0;
        // 新滚出来的文件是空的：横幅再来一份，单独看 run.log.1 也知道是哪版
        self.need_header = true;
        Ok(())
    }

    /// 写正文；如果这是空文件，先把横幅顶上去
    ///
    /// 横幅只在**文件新建时**写一次：日志文件是"持续追加"的东西，每次启动都插一段标题
    /// 会把记录顶得老远。删掉文件后下一次写入会自动重建（`create(true)`），并补回横幅。
    fn write_body(&mut self, buf: &[u8]) -> io::Result<usize> {
        // v0.10.4：先确认路径还在（Linux 上文件被删后 write 不会报错）
        self.ensure_exists();
        if self.need_header {
            // 横幅还没登记（init 之后、log_banner 之前）就先不写，等下一次
            if let Some(h) = LOG_HEADER.get() {
                self.file.write_all(h.as_bytes())?;
                self.size += h.len() as u64;
                self.need_header = false;
            }
        }
        let n = self.file.write(buf)?;
        self.size += n as u64;
        Ok(n)
    }

    /// 文件被外部删掉/改名后重建（Windows 上删一个正在写的文件会失败，
    /// 但 Linux 上 `rm` 会成功——句柄还在，写进去的内容谁也看不见，所以必须能重建）
    fn reopen(&mut self) -> io::Result<()> {
        // v0.10.4：`logs` 目录被一起删掉也要能回来
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let size = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        self.size = size;
        self.last_check = Instant::now();
        if size == 0 {
            self.need_header = true;
        }
        Ok(())
    }
}

/// 共享句柄（tracing 每写一条都要一个 `MakeWriter` 产物，靠这个克隆）
///
/// 除了文件句柄，还带**每个文件独立的**重复抑制状态与行缓冲：
/// 控制台那边抑制了不让重复刷屏，文件这边同样不该一晚上写几十兆同一句话。
#[derive(Clone)]
struct SharedFile {
    file: Arc<Mutex<RotatingFile>>,
    /// 未凑满一行的半截内容（tracing 一般一条一次 write，但不能假定）
    pending: Arc<Mutex<String>>,
    /// 重复抑制（与控制台各自独立计数）
    dedup: Arc<Mutex<Dedup>>,
}

impl SharedFile {
    fn new(f: RotatingFile) -> Self {
        Self {
            file: Arc::new(Mutex::new(f)),
            pending: Arc::new(Mutex::new(String::new())),
            dedup: Arc::new(Mutex::new(Dedup::default())),
        }
    }

    /// 真正落盘（带滚动与"文件被删自动重建"）
    ///
    /// **名字不能叫 `write_all`**：`SharedFile` 同时实现了 `std::io::Write`，
    /// 而 `Write::write_all(&mut self, ...)` 在 `&mut self` 上比固有方法
    /// `write_all(&self, ...)` 的自动借用更"贴"，方法解析会挑中 trait 那个 →
    /// `write` 里调 `self.write_all(...)` 就变成自己调自己，无限递归把栈撑爆
    /// （现场表现：打完"运行模式"就 `has overflowed its stack`）。
    fn write_raw(&self, buf: &[u8]) -> io::Result<()> {
        let mut f = match self.file.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if f.size + buf.len() as u64 > MAX_BYTES {
            // 滚不动就继续往原文件写，绝不能因为日志把业务搞挂
            let _ = f.rotate();
        }
        match f.write_body(buf) {
            Ok(_) => Ok(()),
            Err(_) => {
                // 写失败最常见的原因：日志文件/目录被外部删了（Linux 上句柄还握着旧 inode）。
                // 重建一次再写，日志断了现场就没得查了。
                f.reopen()?;
                f.write_body(buf).map(|_| ())
            }
        }
    }
}

impl Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        // 1) 攒行
        let mut ready: Vec<String> = Vec::new();
        {
            let mut pending = match self.pending.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            pending.push_str(&text);
            while let Some(pos) = pending.find('\n') {
                let line: String = pending.drain(..=pos).collect();
                ready.push(line);
            }
        }
        // 2) 逐行去重（重复的直接不写）
        let mut out = String::new();
        {
            let mut dedup = match self.dedup.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            for line in &ready {
                let body = line.trim_end_matches(['\r', '\n']);
                match dedup.check(body) {
                    Verdict::Drop => {}
                    Verdict::Print => {
                        out.push_str(line);
                    }
                    Verdict::PrintAfter(n) => {
                        out.push_str(&note_line(n));
                        out.push('\n');
                        out.push_str(line);
                    }
                }
            }
        }
        if !out.is_empty() {
            self.write_raw(out.as_bytes())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // 半行也冲出去，别让"最后一条没有换行"的日志留在缓冲里丢失
        let rest = {
            let mut pending = match self.pending.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            std::mem::take(&mut *pending)
        };
        if !rest.is_empty() {
            self.write_raw(rest.as_bytes())?;
        }
        match self.file.lock() {
            Ok(mut g) => g.file.flush(),
            Err(e) => e.into_inner().file.flush(),
        }
    }
}

impl<'a> MakeWriter<'a> for SharedFile {
    type Writer = SharedFile;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// 日志时间格式：`2026-12-17 04:40:09`（**秒级、无小数**）
///
/// tracing 默认打 RFC3339 带 6 位微秒（`2026-12-17T04:40:09.123456Z`），
/// 现场排错时要的是"几点几分几秒"、能直接和 PLC 程序里的时间对照，
/// 微秒既没用又让每行都变长、还得多按一次眼睛去对齐列。
#[derive(Clone, Copy, Debug)]
struct SecondTimer;

impl tracing_subscriber::fmt::time::FormatTime for SecondTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"))
    }
}

/// 初始化日志：控制台 + `logs/run.log` + `logs/write.log`
///
/// `verbose` 与 `trace` 的语义和 M1/M2 一致（0=warn / 1=info / 2=debug / 3+=trace）；
/// `write_log` 来自配置 `写入日志使能`，关掉时**连控制台也不打**写入流水。
pub fn init(
    log_dir: &Path,
    verbose: u8,
    trace: bool,
    write_log: bool,
    console_lines: usize,
    dedup_minutes: u32,
) {
    // 相同 WARN/ERROR 的抑制窗口：0 = 只报一次（窗口无限长），否则按配置分钟数
    let w = if dedup_minutes == 0 {
        Duration::from_secs(u64::MAX / 2)
    } else {
        Duration::from_secs(dedup_minutes as u64 * 60)
    };
    let _ = DEDUP_WINDOW_WARN.set(w);
    // 先打开 ANSI（不限行数模式下的颜色靠它），再决定任何输出
    // 返回值=true 表示这个控制台真的认 VT（Win7 的 conhost 不认，见 enable_vt）
    VT_OK.store(enable_vt(), std::sync::atomic::Ordering::Relaxed);
    // 控制台默认就显示 info：现场要能直接看到"哪个协议起在哪个端口"，
    // 只有 -v 才是"别刷屏、只留警告"的调试场景（-vv 调试、-vvv 跟踪）
    let level = match verbose.max(if trace { 2 } else { 0 }) {
        0 => "info",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    // write 目标是否放行（开关关闭时全局 write=off，一条都不产生）
    let write_dir = if write_log { "info" } else { "off" };
    let default = format!(
        "s7gw={level},s7gw_cli={level},s7gw_s7={level},s7gw_core={level},\
         s7gw_modbus={level},s7gw_mqtt={level},s7gw_web={level},\
         s7gw_iec104={level},s7gw_store={level},write={write_dir},\
         detail=off"
    );
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));

    // 文件分两份：run.log 收全部运行日志（不含写入流水），write.log 只收写入流水
    // 级别固定 info 起，现场排查够用，也不至于把磁盘写爆。
    // `detail` 目标（点表规划/导出明细）只进 run.log，不刷控制台。
    let run_level: EnvFilter = EnvFilter::new(
        "s7gw=info,s7gw_cli=info,s7gw_s7=info,s7gw_core=info,\
         s7gw_modbus=info,s7gw_mqtt=info,s7gw_web=info,\
         s7gw_iec104=info,s7gw_store=info,write=off,detail=info",
    );
    // 只给 write 目标放行；EnvFilter 没写全局级别时其它 target 默认 off
    let write_level: EnvFilter = EnvFilter::new("write=info");

    let run_path = log_dir.join("run.log");
    let write_path = log_dir.join("write.log");
    let run_writer = match RotatingFile::open(run_path.clone()) {
        Ok(f) => SharedFile::new(f),
        Err(e) => {
            eprintln!("日志文件 {} 打不开（{e}），本次只输出到控制台", run_path.display());
            SharedFile::new(
                RotatingFile::open(std::env::temp_dir().join("s7gw_run.log")).expect("临时日志也打不开"),
            )
        }
    };
    let write_writer = SharedFile::new(RotatingFile::open(write_path).unwrap_or_else(|_| {
        RotatingFile::open(std::env::temp_dir().join("s7gw_write.log")).expect("临时日志也打不开")
    }));

    // 控制台：按 -v 决定级别；文件：固定 info
    // 注意控制台里也要能看到写入记录（现场第一反应就是盯屏幕），所以不做 target 排除。
    // `with_ansi(true)`：颜色和清屏序列都依赖 VT，init 开头已打开。
    // 输出被重定向/接管道时（`s7gw.exe > out.txt`）根本拿不到窗口高度，
    // "限行重画"就退化成"每来一行就把整屏再追加一遍"，日志文件里全是重复快照和转义符。
    // 这种情况强制按 0（直通）处理：横幅打一次，之后老实一行一行往后写。
    let on_console = console_rows().is_some();
    let console_lines = if on_console { console_lines } else { 0 };
    let console = ConsoleWriter::new(console_lines);
    let _ = CONSOLE.set(console.clone());
    let _ = LOG_DIR.set(log_dir.to_path_buf());
    let _ = WRITE_LOG_ON.set(write_log);
    let console_layer = tracing_subscriber::fmt::layer()
        .with_timer(SecondTimer)
        .with_target(false)
        // 不在真控制台里（重定向到文件/接管道）就别带颜色：那些 `\x1b[2m` 会被
        // 原样写进文本，现场把 out.txt 发给别人时满屏乱码
        .with_ansi(on_console)
        .with_writer(console)
        .with_filter(filter);

    // 运行日志：把 write 目标关掉，避免同一个写入动作在两个文件里各写一遍
    let run_layer = tracing_subscriber::fmt::layer()
        .with_timer(SecondTimer)
        .with_target(true)
        .with_ansi(false)
        .with_writer(run_writer)
        .with_filter(run_level);

    // 写入日志：只留 write 目标（其它 target 默认 off）
    let write_layer = tracing_subscriber::fmt::layer()
        .with_timer(SecondTimer)
        .with_target(false)
        .with_ansi(false)
        .with_writer(write_writer)
        .with_filter(write_level);

    let registry = tracing_subscriber::registry()
        .with(console_layer)
        .with(run_layer);
    if write_log {
        // 开关关闭时干脆不挂这一层：write.log 里不会多出一条写入记录
        let _ = registry.with(write_layer).try_init();
    } else {
        let _ = registry.try_init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_suppresses_consecutive_same_lines() {
        let mut d = Dedup::default();
        assert!(matches!(d.check("甲"), Verdict::Print));
        assert!(matches!(d.check("甲"), Verdict::Drop));
        assert!(matches!(d.check("甲"), Verdict::Drop));
        // 换内容：新内容照常输出（不再"借"别人的重复计数）
        assert!(matches!(d.check("乙"), Verdict::Print));
        assert!(matches!(d.check("乙"), Verdict::Drop));
        // 回到旧内容：仍在窗口内，继续抑制
        assert!(matches!(d.check("甲"), Verdict::Drop));
    }

    #[test]
    fn fingerprint_ignores_timestamp_and_ansi() {
        let a = fingerprint("\u{1b}[2m2026-12-18 10:00:01  WARN 连接失败\u{1b}[0m");
        let b = fingerprint("2026-12-18 10:00:09  WARN 连接失败");
        assert_eq!(a, b);
        assert!(a.contains("连接失败"));
    }

    /// v0.12.4 的关键行为：中间插了别的日志，也要继续抑制同一句话
    /// （老实现只跟"上一条"比，插一条就被顶掉，于是每 3 秒照样落一行）
    #[test]
    fn dedup_survives_interleaved_lines() {
        let mut d = Dedup::default();
        let alert = "2026-12-18 10:00:01  ERROR [Modbus] 服务异常退出：端口被占用";
        let info = "2026-12-18 10:00:02  INFO 采集完成";
        assert!(matches!(d.check(alert), Verdict::Print));
        for i in 0..5 {
            // INFO 每 60 秒才允许重复一次，这里换着花样插别的日志
            let other = format!("{info}#{i}");
            assert!(matches!(d.check(&other), Verdict::Print));
            assert!(matches!(d.check(alert), Verdict::Drop));
        }
        // 窗口到期（把时间拨旧 31 分钟）：补一行"重复 5 次"，再打告警
        for (_, v) in d.seen.iter_mut() {
            v.last = Instant::now() - Duration::from_secs(31 * 60);
        }
        match d.check(alert) {
            Verdict::PrintAfter(n) => assert_eq!(n, 5),
            other => panic!("应补一行重复说明，实际 {other:?}"),
        }
    }

    /// WARN/ERROR 走配置窗口（默认 30 分钟），INFO 只有 60 秒
    #[test]
    fn dedup_window_differs_by_level() {
        let _ = DEDUP_WINDOW_WARN.set(Duration::from_secs(30 * 60));
        let mut d = Dedup::default();
        let alert = "2026-12-18 10:00:01  WARN 端口被占用";
        assert!(matches!(d.check(alert), Verdict::Print));
        // 手动把它"放旧"到 5 分钟前：INFO 会重新输出，WARN 还在抑制中
        let mut d2 = Dedup::default();
        let info = "2026-12-18 10:00:01  INFO 采集完成";
        d2.check(info);
        for (k, v) in d2.seen.iter_mut() {
            assert!(k.contains("INFO"));
            v.last = Instant::now() - Duration::from_secs(120);
        }
        assert!(matches!(d2.check(info), Verdict::Print));
        for (_, v) in d.seen.iter_mut() {
            v.last = Instant::now() - Duration::from_secs(120);
        }
        assert!(matches!(d.check(alert), Verdict::Drop));
    }
}
