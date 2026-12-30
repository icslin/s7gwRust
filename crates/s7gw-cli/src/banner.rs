//! 启动横幅与作者信息。
//!
//! 两套文本，同一份常量：
//! - [`console_text`]：控制台彩色版，作为**常驻头部**（清屏重画时永远在最上面，不会被行数淘汰）；
//! - [`plain_text`]：写进 `run.log` / `write.log` 的纯文本版（无转义序列，免得 grep 变难）。
//!
//! 作者/版本/仓库这些信息只放在横幅里，**不再另外 `info!` 打一遍**——
//! 否则控制台上横幅一段、日志里又一段，重复且难认。

/// 版本号取自 Cargo.toml，发版时只改一处
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// 首发日期（M1 交付日）
pub const FIRST_RELEASE: &str = "2026年12月17日";
/// 更新日期：每次发版手改这一行（编译期拿不到构建日期，除非加 build.rs，不值得）
pub const UPDATE_DATE: &str = "2026年12月29日";

/// 仓库地址 / 博客 / 邮箱 / 声明
const REPO: &str = "https://gitee.com/icsteam/siemens-s7-convert";
const BLOG: &str = "https://blog.icsteam.cn";
const MAIL: &str = "i@icssteam.cn";
const DECL: &str = "使用 tokio / axum / rusqlite / rumqttc 等开源库";
/// 一句话功能：现场贴图问"这是干嘛的"时能自证
const WHAT: &str = "S7 / MC / CIP -> Modbus TCP / IEC 104 / MQTT / HTTP / BACnet";

/// 控制台横幅（3 行标题 + 信息区，颜色分层；原生绘制与 VT 终端都能显示）
///
/// ## 配色规则（v0.7.9）
///
/// 以前的横幅整块一个颜色，屏幕上一片青，看不出哪里是"要看的东西"。现在按
/// **标签灰、值彩、警告红**分成三层：
///
/// | 元素 | 颜色 | 为什么 |
/// |---|---|---|
/// | `s7gw` / 功能名 | 亮青 / 青 | 第一眼先认出这是什么程序 |
/// | `作者/首发/更新/仓库/博客/邮箱/声明` 标签 | 灰(90) | 退到背景里，不抢内容 |
/// | 作者名 | 亮白(97) | 唯一一个"人" |
/// | 仓库 | 亮黄(93) | 常要复制去 Gitee |
/// | 博客 | 亮青(96) | 和仓库区分开 |
/// | 邮箱 | 亮品红(95) | 再区分一种，三种链接不会混 |
/// | 声明 | 暗灰(2;90) | 最次要的信息 |
/// | Ctrl+C 提示 | 亮红加粗 | 唯一的"操作提示"，要显眼 |
///
/// ANSI 序列由 `logging::segments_for()` 翻译成 conhost 属性（Win7/10/11 都认），
/// Linux 终端则直接吃 ANSI，两边表现一致。
pub fn console_text() -> String {
    // 小工具：`ESC[<码>m文字ESC[0m`，省得每行都手写转义
    let c = |code: &str, text: &str, reset: bool| -> String {
        if reset {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            format!("\x1b[{code}m{text}")
        }
    };
    let mut s = String::new();
    // ---- 标题区：亮青品牌名 + 青色功能名 + 灰色版本 ----
    s.push_str(&format!(
        " {}  {}  {}\r\n",
        c("1;96", "s7gw", true),
        c("96", "工业协议转换网关", true),
        c("90", &format!("v{VERSION}"), true)
    ));
    s.push_str(&format!(" {}\r\n", c("90", WHAT, true)));
    s.push_str(&format!(" {}\r\n", c("90", &"─".repeat(48), true)));

    // ---- 信息区：标签灰、值彩 ----
    // 作者：唯一一个"人"，给亮白
    s.push_str(&format!(
        " {}{}\r\n",
        c("90", "作者：", true),
        c("97", "工控万金油", true)
    ));
    // 首发表：暗灰（历史信息，不重要但要留档）
    s.push_str(&format!(
        " {}{}  {}{}\r\n",
        c("90", "首发：", true),
        c("2;90", FIRST_RELEASE, true),
        c("90", "更新：", true),
        c("2;90", UPDATE_DATE, true)
    ));
    // 三种"链接"各给一个色，扫一眼就能分开
    s.push_str(&format!(
        " {}{}\r\n",
        c("90", "仓库：", true),
        c("93", REPO, true)
    ));
    s.push_str(&format!(
        " {}{}\r\n",
        c("90", "博客：", true),
        c("96", BLOG, true)
    ));
    s.push_str(&format!(
        " {}{}\r\n",
        c("90", "邮箱：", true),
        c("95", MAIL, true)
    ));
    // 声明：最次要
    s.push_str(&format!(
        " {}{}\r\n",
        c("90", "声明：", true),
        c("2;90", DECL, true)
    ));
    // 唯一的操作提示：亮红加粗
    s.push_str(&format!(
        " 📢 {}\r\n",
        c("1;91", "Ctrl+C 结束程序", true)
    ));
    s
}

/// 写进日志的横幅（纯文本，去掉所有颜色）
pub fn plain_text() -> String {
    let lines = [
        format!(" s7gw  工业协议转换网关  v{VERSION}"),
        format!(" {WHAT}"),
        " --------------------------------------------------".to_string(),
        " 作者：工控万金油".to_string(),
        format!(" 首发：{FIRST_RELEASE} / 更新 {UPDATE_DATE}"),
        format!(" 仓库：{REPO}"),
        format!(" 博客：{BLOG}"),
        format!(" 邮箱：{MAIL}"),
        format!(" 声明：{DECL}"),
    ];
    // 末尾补一个换行：重定向到文件/后面的输出不会黏在"等开源库"这行后面
    lines.join("\n") + "\n"
}
