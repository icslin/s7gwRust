//! 命令行入口。
//!
//! ```text
//! s7gw check  -c config.ini                   # 只校验配置与点位表，不连 PLC
//! s7gw read   -c config.ini [--plc SR20]      # 读一轮，打印全部点位（可 --json 输出）
//! s7gw watch  -c config.ini [--all]           # 周期采集，打印变化点位
//! s7gw write  -c config.ini -s "SR20@布尔0=1"  # 写入点位（Bool 走读-改-写）
//! ```
//!
//! 全局参数：`--trace` 打印收发报文十六进制；`-v/-vv` 提升日志等级。

mod app;
mod banner;
mod cip_task;
mod collector;
mod logging;
mod mc_task;
mod render;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use tokio::sync::{watch, Notify};
use tracing::{error, info, warn};

use s7gw_core::{diff, now_ms, AppConfig, Gateway, PlcState, PointTable, Snapshot, Value, WriteRequest, WriteSink};
use s7gw_s7::S7Client;

use collector::{poller, Cycle};

/// CLI 统一错误类型（CoreError / S7Error 都能直接 `?`）
type Res<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Parser, Debug)]
#[command(name = "s7gw", version, about = "工业协议转换网关：S7 / MC / CIP → Modbus TCP / IEC 104 / MQTT / HTTP")]
struct Cli {
    /// 配置文件路径
    #[arg(short = 'c', long, global = true, default_value = "config.ini", value_name = "FILE")]
    config: PathBuf,

    /// 打印收发报文十六进制（相当于用 Wireshark 看 S7 报文，现场排查用）
    #[arg(long, global = true)]
    trace: bool,

    /// 日志详细程度：默认 info；-v 也是 info（只打日志），-vv 调试，-vvv 跟踪
    #[arg(short = 'v', long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 校验配置与点位表（不连 PLC，启动前必跑）
    Check(CheckArgs),
    /// 连接 PLC 读一轮，打印全部点位
    Read(ReadArgs),
    /// 周期采集，打印变化点位
    Watch(WatchArgs),
    /// 写入点位
    Write(WriteArgs),
    /// 启动网关：周期采集 + Modbus 从站 + MQTT + WebAPI（M2 主程序）
    Serve(ServeArgs),
    /// 远程管理台：不采 PLC、不开任何转换协议，只用 MQTT + 网页去管理别的网关
    Remote(RemoteArgs),
    /// 看门狗：盯着网关进程，退出就自动拉起（Windows 上替代 systemd）
    Watchdog(WatchdogArgs),
    /// 生成（可选安装）systemd 服务，按当前用户（Linux）
    Service(ServiceArgs),
    /// 浏览 CIP 设备里的标签（PLC 设备），并可直接生成点表 CSV 骨架
    CipTags(CipTagsArgs),
}

#[derive(Args, Debug)]
struct CipTagsArgs {
    /// 只浏览指定设备（默认全部 CIP 设备）
    #[arg(short = 'p', long)]
    plc: Option<String>,
    /// 把扫描结果写成点表 CSV（列顺序与 serve 用的一致，可直接拿来改）
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,
    /// 每个数组标签最多生成几个元素行（默认 16，0 = 只生成首元素）
    #[arg(long, value_name = "N", default_value_t = 16)]
    elements: u32,
    /// 只列标签名（一行一个），不打印表格
    #[arg(long)]
    quiet: bool,
}

#[derive(Args, Debug)]
struct WatchdogArgs {
    /// 拉起网关时额外传给 `serve` 的参数（放在 `--` 后面）
    #[arg(last = true, value_name = "ARGS")]
    extra: Vec<String>,
    /// 子进程退出后等多久再拉起（秒）
    #[arg(long, value_name = "SEC", default_value_t = 2)]
    delay: u64,
    /// 拉起哪种形态：`serve`（网关，默认）或 `remote`（远程管理台）
    ///
    /// 远程台也要 7×24 挂着，同样需要看门狗；换形态只要改这个参数，不用装两套程序。
    #[arg(long = "as", value_name = "MODE", default_value = "serve")]
    as_mode: String,
}

#[derive(Args, Debug)]
struct ServiceArgs {
    /// 只打印 unit 内容，不落盘、不执行 systemctl
    #[arg(long)]
    print: bool,
    /// 装成系统级服务（/etc/systemd/system，需要 root）
    #[arg(long)]
    system: bool,
    /// 只写 unit 文件，不执行 systemctl enable/start
    #[arg(long)]
    no_enable: bool,
    /// 可执行文件路径（默认当前 exe）
    #[arg(long, value_name = "PATH")]
    exe: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct CheckArgs {
    /// 只检查指定 PLC
    #[arg(short = 'p', long)]
    plc: Option<String>,
}

#[derive(Args, Debug)]
struct ReadArgs {
    /// 只读指定 PLC
    #[arg(short = 'p', long)]
    plc: Option<String>,
    /// 结果另存为 JSON（结构与原版 WebAPI /get 一致）
    #[arg(long, value_name = "FILE")]
    json: Option<PathBuf>,
    /// 不打印表格，只输出 JSON 到标准输出
    #[arg(long)]
    quiet: bool,
}

#[derive(Args, Debug)]
struct WatchArgs {
    /// 只采集指定 PLC
    #[arg(short = 'p', long)]
    plc: Option<String>,
    /// 读取周期（秒），默认取 config.ini 的 `读取频率`
    #[arg(short = 'f', long, value_name = "SEC")]
    freq: Option<f64>,
    /// 每轮都打印完整点位表（默认只打变化的点）
    #[arg(long)]
    all: bool,
    /// 只跑一轮就退出（自测用）
    #[arg(long)]
    once: bool,
}

#[derive(Args, Debug)]
struct WriteArgs {
    /// 目标 PLC（当赋值里没写 `plc@` 前缀时使用）
    #[arg(short = 'p', long)]
    plc: Option<String>,
    /// 赋值，格式 `plc@点位名=值`，可多次指定
    #[arg(short = 's', long = "set", value_name = "PLC@POINT=VALUE", required = true)]
    sets: Vec<String>,
    /// 只打印将要写入的内容，不真正写
    #[arg(long)]
    dry_run: bool,
    /// 写完后回读校验
    #[arg(long)]
    verify: bool,
}

#[derive(Args, Debug)]
struct ServeArgs {
    /// 只采集指定 PLC（默认全部）
    #[arg(short = 'p', long)]
    plc: Option<String>,
    /// 读取周期（秒），默认取 config.ini 的 `读取频率`
    #[arg(short = 'f', long, value_name = "SEC")]
    freq: Option<f64>,
    /// 只跑采集，不启动任何协议服务（用来压测采集/联调）
    #[arg(long)]
    no_services: bool,
}

#[derive(Args, Debug)]
struct RemoteArgs {
    /// 不起本地网页（纯后台，只当 MQTT 转发/操作通道用）
    #[arg(long)]
    no_web: bool,
    /// 网页监听地址（覆盖 config.ini 的 `管理服务地址`，只影响本次运行）
    #[arg(long, value_name = "IP")]
    bind: Option<String>,
    /// 网页监听端口（覆盖 config.ini 的 `管理服务端口`，只影响本次运行）
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
}

fn main() {
    let cli = Cli::parse();
    // 日志目录跟着 config.ini 走：现场把 exe + config.ini + logs 打包在一个文件夹里，
    // 双击运行也不会因为"当前目录是桌面"把日志写得到处都是
    let log_dir = cli
        .config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("logs");
    // 日志开关要在初始化订阅器之前就知道，所以先轻量读一次配置：
    // 读不到（文件还没建 / 格式坏）就按默认值走，不能因为日志配置把程序卡住
    let early = s7gw_core::load_config_no_plc(&cli.config).ok();
    let write_log = early
        .as_ref()
        .map(|c| c.get("写入日志使能").map(|v| v.trim() != "0").unwrap_or(true))
        .unwrap_or(true);
    // 控制台行数：0 = 不限（默认，行为和以前一致）；>0 = 只保留最近 N 行
    let console_lines = early
        .as_ref()
        .and_then(|c| c.get("控制台行数"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    // 相同 WARN/ERROR 多久允许重复一次：0 = 同一句话只报一次（默认 30 分钟）
    let dedup_minutes = early
        .as_ref()
        .and_then(|c| c.get("日志重复抑制分钟"))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(30);

    logging::init(
        &log_dir,
        cli.verbose,
        cli.trace,
        write_log,
        console_lines,
        dedup_minutes,
    );

    // 横幅：控制台做成常驻头部（行数限制清屏后仍在最上面），
    // run.log / write.log 顶部各写一份纯文本——作者信息不再用 info! 重复打
    // 输出被重定向到文件时用无颜色版本，免得把颜色码写进文本
    let banner_text = if logging::on_console() {
        banner::console_text()
    } else {
        banner::plain_text()
    };
    logging::set_banner(&banner_text);
    logging::log_banner(&banner::plain_text());

    // 主逻辑放进自建的 32MB 栈线程里跑。两个原因：
    // 1. Windows 主线程栈默认只有 1MB，而 `run()` 里所有子命令共用同一个 `block_on`，
    //    这个 future 的栈帧按**最大的那个分支**算（serve/remote 的状态机都不小），
    //    以后再加子命令很容易把 1MB 顶穿（现场表现就是刚打完启动日志就
    //    `thread 'main' has overflowed its stack`，看着像配置/日志坏了）；
    // 2. 线程名 `s7gw-main` 会出现在崩溃信息里，一眼能分清是主逻辑还是 tokio 工作线程。
    // 启动失败时还要知道配置在哪，暂停后才能提示"改哪个文件"、才能轮询"是否已修好"
    let cfg_path = cli.config.clone();
    let (code, fatal) = {
        let spawned = std::thread::Builder::new()
            .name("s7gw-main".to_string())
            .stack_size(MAIN_STACK)
            // `Res<()>` 里是 `Box<dyn Error>`（非 Send），出线程前先转成 String
            .spawn(move || run(cli).map_err(|e| e.to_string()));
        match spawned {
            Ok(h) => match h.join() {
                Ok(Ok(())) => (0, None),
                Ok(Err(e)) => {
                    error!("{e}");
                    logging::console_print(&format!("错误: {e}\n"));
                    (1, Some(e))
                }
                Err(_) => {
                    // 子线程 panic：tracing 已经把 panic 信息打到 run.log 了
                    let msg = "运行线程异常退出（panic），详见 logs/run.log".to_string();
                    logging::console_print(&format!("错误: {msg}\n"));
                    (2, Some(msg))
                }
            },
            Err(e) => {
                let msg = format!("创建运行线程失败: {e}");
                error!("{msg}");
                logging::console_print(&format!("错误: {msg}\n"));
                (3, Some(msg))
            }
        }
    };
    // 致命错误不直接退：控制台停住给现场看，托管场景挂起等配置修好（v0.9.1）
    match fatal {
        Some(msg) => std::process::exit(hold_on_error(&msg, &cfg_path)),
        None => std::process::exit(code),
    }
}

/// 启动期致命错误时"暂停"而不是直接退出（v0.9.1）
///
/// 现场两个痛点：
/// 1. 双击 exe 运行时，配置/点表写错 → 窗口一闪就没了，屏幕上什么也看不到，
///    只能靠人去翻 logs/run.log；
/// 2. 被看门狗（`s7gw watchdog`）或 systemd 托管时，进程退出就会被立刻拉起，
///    配置一直错就变成"每 3 秒重启一次"的刷屏循环，日志滚得飞快。
///
/// 所以分两条路：
/// - **有控制台**（双击、在 cmd 里跑）：错误留在屏幕上，按回车才退出；
/// - **无控制台**（服务、看门狗、输出重定向）：进程保持存活（看门狗看到它活着就不会
///   再拉一个），每 15 秒校验一次"配置 + 点表"是否能读通，修好后退出 0 交给托管者
///   重新拉起——现场改完 config.ini 自动恢复，不用手动干预，也不刷日志。
fn hold_on_error(msg: &str, cfg: &std::path::Path) -> i32 {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if interactive {
        logging::console_print(&format!(
            "\n程序启动失败，窗口先不关闭。\n  错误: {msg}\n  修改 {} 后按回车键退出（再运行一次即可）。\n",
            cfg.display()
        ));
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        return 1;
    }
    logging::console_print(&format!(
        "程序已暂停（不退出），等待配置修正后自动重启：{msg}\n"
    ));
    let mut waited = 0u64;
    loop {
        std::thread::sleep(Duration::from_secs(15));
        waited += 15;
        if startup_probe_ok(cfg) {
            logging::console_print(&format!(
                "配置已修正（等待 {waited} 秒），退出以便看门狗 / systemd 拉起\n"
            ));
            return 0;
        }
        // 每 5 分钟提示一次，避免"暂停"本身又把日志刷满
        if waited % 300 == 0 {
            logging::console_print(&format!(
                "配置仍有错误，已暂停 {waited} 秒（修好后自动重启）：{msg}\n"
            ));
        }
    }
}

/// 校验"配置 + 点表"是否能读通——暂停期间用它判断现场是否已经改好
///
/// 远程管理台允许不配 PLC（`控制器参数 = [ ]`），所以先按网关形态校验，
/// 不行再按"无 PLC"形态校验，两种都算通。
fn startup_probe_ok(cfg: &std::path::Path) -> bool {
    if let Ok(c) = s7gw_core::load_config(cfg) {
        if app::load_tables(&c, None).is_ok() {
            return true;
        }
    }
    s7gw_core::load_config_no_plc(cfg).is_ok()
}

/// 主逻辑线程栈大小（32MB）
const MAIN_STACK: usize = 32 * 1024 * 1024;

fn run(cli: Cli) -> Res<()> {
    // 看门狗 / 服务生成这两件事**不读配置、不碰 PLC**：
    // 配置写坏了、点位表丢了，恰恰最需要它们（看门狗拉起、服务重新拉一次）。
    match &cli.cmd {
        Some(Cmd::Watchdog(a)) => return cmd_watchdog(&cli, a),
        Some(Cmd::Service(a)) => return cmd_service(&cli, a),
        _ => {}
    }

    // 远程管理台允许 `控制器参数 = [ ]`（那台机器通常不接 PLC）；
    // v0.11.3 起网关形态（serve）也允许空列表：新机到手先起管理页面、在 Web 上新增第一台。
    // 空列表时下面会跳过所有转发服务，并在控制台/欢迎页提示去配置。
    let mut cfg = s7gw_core::load_config_no_plc(&cli.config)?;
    // 设备ID 留空/`default` → 生成 `<主机名>-<随机6位>` 并写回 config.ini 固定（v0.11.3）
    app::ensure_device_id(&mut cfg);
    info!(
        "配置已加载: {} 台 PLC, 读取频率 {} 秒",
        cfg.plcs.len(),
        cfg.read_freq
    );
    // 空列表不是错误，但必须一眼看出来"现在什么都没在转发"，否则现场会以为配好了
    if cfg.plcs.is_empty() {
        warn!(
            "未配置 PLC：本次只启动管理页面，不启用 Modbus / IEC104 / MQTT 数据转发；\
             请打开管理页面 → 参数配置 → 新增一台（含点位表），保存后程序自动重启并开始转发"
        );
    }
    // 程序目录（基准目录）：点位表、logs、sqlite_data、远程管理根目录都按它解析。
    // 现场排查"读不到根目录"第一眼看这一行就够了——它必须是绝对路径。
    info!("程序目录 {}", cfg.base_dir.display());
    // 运行模式必须一开始就说清楚：它决定"页面上改完保存，会不会自动重启"
    //   - 有托管者（看门狗/systemd）：退出后会被拉回来，所以保存即重启是安全的
    //   - 独立运行：退出了就没人管，所以只能提示"请手动重启"
    info!("运行模式 {}", supervised_desc(&supervised_mode()));
    // tokio 只在这里建一次运行时；check 命令实际不需要异步，但共用一套入口更简单
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        match cli.cmd {
            // 不带子命令 = `serve`：现场双击 exe 就该开始采集、拉服务，
            // 不该先弹一屏 help 让人学命令（谁天天敲 `s7gw serve -c config.ini`）
            None => {
                let args = ServeArgs {
                    plc: None,
                    freq: None,
                    no_services: false,
                };
                cmd_serve(&cfg, args, cli.trace).await
            }
            Some(Cmd::Check(args)) => cmd_check(&cfg, args),
            Some(Cmd::Read(args)) => cmd_read(&cfg, args, cli.trace).await,
            Some(Cmd::Watch(args)) => cmd_watch(&cfg, args, cli.trace).await,
            Some(Cmd::Write(args)) => cmd_write(&cfg, args, cli.trace).await,
            Some(Cmd::Serve(args)) => cmd_serve(&cfg, args, cli.trace).await,
            Some(Cmd::Remote(args)) => cmd_remote(&cfg, args).await,
            Some(Cmd::CipTags(args)) => cmd_cip_tags(&cfg, args).await,
            // 上面两个分支已经提前返回了
            Some(Cmd::Watchdog(_)) | Some(Cmd::Service(_)) => Ok(()),
        }
    })
}

// =====================================================================
// cip-tags —— 浏览 CIP 设备标签 / 生成点表骨架（v0.10.0）
// =====================================================================

/// 点表 CSV 的表头（CIP 版：第 8/9 列是标签名与对象寻址）
const CIP_CSV_HEADER: &str = "名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址";

async fn cmd_cip_tags(cfg: &AppConfig, args: CipTagsArgs) -> Res<()> {
    let selected = cfg.select(args.plc.as_deref())?;
    let targets: Vec<&s7gw_core::PlcConfig> = selected
        .iter()
        .copied()
        .filter(|p| p.protocol.is_cip())
        .collect();
    if targets.is_empty() {
        println!("配置里没有 `协议 = cip` 的设备（第 7 个字段写 'cip' 或 'cip-np'）");
        return Ok(());
    }

    let mut csv = String::new();
    csv.push_str(CIP_CSV_HEADER);
    csv.push('\n');
    let mut rows = 0usize;

    for plc in targets {
        println!("== [{}] {} ({})", plc.name, plc.ip, plc.protocol.label());
        if plc.protocol.is_cip_plc() {
            // PLC 设备：标签由 PLC 自己暴露，直接浏览
            match cip_task::browse(app::cip_config(plc)).await {
                Ok(tags) => {
                    println!("   共 {} 个数值/布尔标签", tags.len());
                    for t in &tags {
                        let dt = s7gw_cip::types::dtype_of(t.type_code)
                            .map(|d| d.as_str())
                            .unwrap_or("?");
                        if !args.quiet {
                            println!(
                                "   {:<44} {:<8} 元素 {}",
                                t.name,
                                t.type_name(),
                                t.elements()
                            );
                        } else {
                            println!("{}", t.name);
                        }
                        // 数组按 `--elements` 生成多行（0 = 只生成首元素）
                        let n = if args.elements == 0 {
                            1
                        } else {
                            t.elements().min(args.elements)
                        };
                        for i in 0..n {
                            csv.push_str(&format!(
                                "{name},{dt},{i},0,读写,,,{name},\n",
                                name = t.name,
                                dt = dt,
                                i = i
                            ));
                            rows += 1;
                        }
                    }
                }
                Err(e) => {
                    println!("   浏览失败: {e}");
                    println!("   （非 PLC 设备没有标签表，请在点表里直接写预置标签名）");
                }
            }
        } else {
            // 非 PLC 设备：没有标签表，只能按全局预置标签写点表
            println!("   非 PLC 设备：不提供标签浏览。请在点表里写预置标签名，");
            println!("   或者第 9 列写对象寻址（如 0x04/0x64/0x03）用 Get/Set Attribute Single 访问。");
        }
    }

    if let Some(out) = &args.out {
        // 带 BOM：现场多用 Excel 打开，UTF-8 无 BOM 会显示乱码
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(csv.as_bytes());
        std::fs::write(out, bytes)?;
        println!();
        println!("点表骨架已写出: {}（{} 行）", out.display(), rows);
        println!("提示：改完「权限」「IEC104地址」「数据库表名」三列就能直接给 serve 用");
    }
    Ok(())
}

// =====================================================================
// check
// =====================================================================

fn cmd_check(cfg: &AppConfig, args: CheckArgs) -> Res<()> {
    let loaded = app::load_tables(cfg, args.plc.as_deref())?;
    println!("配置文件: {}", cfg.path.display());
    println!("读取频率: {} 秒", cfg.read_freq);
    println!("PLC 数量: {}", loaded.len());
    println!();

    let mut total_bytes = 0u32;
    let mut total_points = 0usize;
    // v0.10.0：CIP 设备没有"字节块"概念，单独统计标签读取条数
    let mut total_cip_reqs = 0usize;
    // v0.11.0：MC 按"软元件字区间"合并，单独统计批量读条数与字数
    let mut total_mc_blocks = 0usize;
    let mut total_mc_words = 0u32;
    for lp in &loaded {
        let t = &lp.table;
        println!(
            "[{}] {}  协议={}  机架/卡槽={}/{}  ModbusID={}",
            t.plc_name,
            lp.cfg.ip,
            lp.cfg.protocol.label(),
            lp.cfg.rack,
            lp.cfg.slot,
            lp.cfg.mb_id
        );
        println!("  点位表: {}", t.source.display());
        if lp.cfg.protocol.is_mc() {
            // v0.11.0：MC 的「读取块大小」单位是**字**（1 字 = 2 字节 = 位软元件 16 点）
            let max_words = cfg
                .get("读取块大小")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            let blocks = s7gw_mc::plan_reads(&t.points, max_words);
            let words: u32 = blocks.iter().map(|b| b.count).sum();
            println!("  点位 {} 个，批量读 {} 条（合计 {} 字）", t.len(), blocks.len(), words);
            // v0.11.1：把字节序列出来，现场核对"显示不对"时先看这一行
            println!("  字节序: {}", app::mc_order(cfg).label());
            total_mc_blocks += blocks.len();
            total_mc_words += words;
            for b in blocks.iter().take(20) {
                println!("    {}", b.label());
            }
            if blocks.len() > 20 {
                println!("    …（共 {} 条）", blocks.len());
            }
        } else if lp.cfg.protocol.is_cip() {
            let plans = s7gw_cip::plan_reads(
                &t.points,
                cfg.get("读取块大小")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .unwrap_or(0),
            );
            println!("  点位 {} 个，标签读取 {} 条", t.len(), plans.len());
            total_cip_reqs += plans.len();
            for p in plans.iter().take(20) {
                println!("    {}", p.label());
            }
            if plans.len() > 20 {
                println!("    …（共 {} 条）", plans.len());
            }
        } else {
            println!(
                "  点位 {} 个，读取块 {} 个，单轮字节 {}，Modbus 寄存器 {}",
                t.len(),
                t.blocks.len(),
                t.total_bytes(),
                t.mb_reg_count()
            );
        }
        for b in &t.blocks {
            // 按最保守 PDU=240 估算分片数，真实值连接后由 PLC 协商决定
            let per_req = 240usize.saturating_sub(32);
            let reqs = (b.len as usize + per_req - 1) / per_req;
            println!(
                "    {} 起始 {} 长度 {} 字节 → 约 {} 次读请求（按 PDU=240 估算）",
                b.area, b.start, b.len, reqs
            );
        }
        for w in app::lint_table(t) {
            println!("  注意: {w}");
        }
        // 类型分布，便于快速核对点表是否贴错
        let mut by_type: HashMap<&'static str, usize> = HashMap::new();
        for p in &t.points {
            *by_type.entry(p.dtype.as_str()).or_insert(0) += 1;
        }
        let mut dist: Vec<String> = by_type.iter().map(|(k, v)| format!("{k}×{v}")).collect();
        dist.sort();
        println!("  类型分布: {}", dist.join(", "));
        println!();

        total_bytes += t.total_bytes();
        total_points += t.len();
    }
    // 合计行按实际构成打印：CIP 只讲"标签读取几条"、MC 只讲"批量读几条/多少字"，
    // 避免出现"单轮读取 0 字节"的误导（这两种协议都没有 S7 那种字节块）
    let mut parts: Vec<String> = Vec::new();
    if total_bytes > 0 {
        parts.push(format!("S7 单轮读取 {total_bytes} 字节（未压缩）"));
    }
    if total_cip_reqs > 0 {
        parts.push(format!("CIP 标签读取 {total_cip_reqs} 条"));
    }
    if total_mc_blocks > 0 {
        parts.push(format!(
            "MC 批量读 {total_mc_blocks} 条（{total_mc_words} 字）"
        ));
    }
    if parts.is_empty() {
        println!("合计: {total_points} 个点位（无读取项）");
    } else {
        println!("合计: {} 个点位，{}", total_points, parts.join("，"));
    }
    Ok(())
}

// =====================================================================
// read
// =====================================================================

async fn cmd_read(cfg: &AppConfig, args: ReadArgs, trace: bool) -> Res<()> {
    let loaded = app::load_tables(cfg, args.plc.as_deref())?;
    let mut json_out = serde_json::Map::new();
    let mut failures = 0usize;

    for lp in &loaded {
        let mut client = S7Client::new(lp.s7_config(trace));
        let snap = match client.connect().await {
            Ok(()) => {
                println!(
                    "已连接 {} ({}) TSAP={:?} PDU={}",
                    lp.table.plc_name,
                    lp.cfg.ip,
                    client.tsap_used(),
                    client.pdu_len()
                );
                collect_once(&mut client, &lp.table).await
            }
            Err(e) => {
                error!("[{}] {} 连接失败: {e}", lp.table.plc_name, lp.cfg.ip);
                failures += 1;
                Snapshot {
                    plc: lp.table.plc_name.clone(),
                    seq: 1,
                    ts_ms: now_ms(),
                    online: false,
                    pdu_len: 0,
                    read_requests: 0,
                    values: vec![None; lp.table.len()],
                    changed: vec![false; lp.table.len()],
                    note: Some(format!("连接失败: {e}")),
                }
            }
        };
        client.disconnect().await;

        if !args.quiet {
            print!("{}", render::render_all(&lp.table, &snap));
            println!();
        }
        for (k, v) in render::to_json_map(&lp.table, &snap) {
            json_out.insert(k, v);
        }
    }

    let text = serde_json::to_string_pretty(&serde_json::Value::Object(json_out))?;
    match args.json {
        Some(path) => {
            std::fs::write(&path, &text)?;
            println!("JSON 已写入 {}", path.display());
        }
        None if args.quiet => println!("{text}"),
        None => {}
    }

    if failures == loaded.len() {
        return Err("所有 PLC 连接失败".into());
    }
    Ok(())
}

/// 读一轮并生成快照（单点失败只标 None，不影响整轮）
async fn collect_once(client: &mut S7Client, table: &PointTable) -> Snapshot {
    client.reset_read_requests();
    match client.read_blocks(&table.blocks).await {
        Ok(data) => {
            let decoded = table.decode_all(&data);
            let mut values: Vec<Option<Value>> = Vec::with_capacity(decoded.len());
            for (i, r) in decoded.into_iter().enumerate() {
                match r {
                    Ok(v) => values.push(Some(v)),
                    Err(e) => {
                        warn!("点位解析失败（{}）: {e}", table.points[i].name);
                        values.push(None);
                    }
                }
            }
            // 首轮没有上一轮，按“上轮全空”处理 → 所有点都算变化，与原版首轮上报一致
            let changed = diff(&vec![None; values.len()], &values);
            Snapshot {
                plc: table.plc_name.clone(),
                seq: 1,
                ts_ms: now_ms(),
                online: true,
                pdu_len: client.pdu_len(),
                read_requests: client.read_requests(),
                values,
                changed,
                note: None,
            }
        }
        Err(e) => {
            let mut note = format!("读取失败: {e}");
            if e.is_item_error() {
                note = format!("{note}（点位配置问题，重连无效，请检查 DB 号/偏移/数据类型）");
            }
            Snapshot {
                plc: table.plc_name.clone(),
                seq: 1,
                ts_ms: now_ms(),
                online: false,
                pdu_len: client.pdu_len(),
                read_requests: client.read_requests(),
                values: vec![None; table.len()],
                changed: vec![false; table.len()],
                note: Some(note),
            }
        }
    }
}

// =====================================================================
// watch
// =====================================================================

async fn cmd_watch(cfg: &AppConfig, args: WatchArgs, trace: bool) -> Res<()> {
    let loaded = app::load_tables(cfg, args.plc.as_deref())?;
    let freq = Duration::from_secs_f64(args.freq.unwrap_or(cfg.read_freq).max(0.05));
    // watch 也用同一个重连间隔，行为和 serve 保持一致
    let retry = Duration::from_secs_f64(secs_key(cfg, "重连间隔", 10.0, 1.0));

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Cycle>(128);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    // 先按 PLC 建好共享点位表（Arc 与采集任务共用，避免重复解析 CSV）
    let mut table_map: HashMap<String, Arc<PointTable>> = HashMap::new();
    let mut jobs: Vec<(s7gw_core::PlcConfig, Arc<PointTable>)> = Vec::new();
    for lp in loaded {
        let table = Arc::new(lp.table);
        table_map.insert(table.plc_name.clone(), Arc::clone(&table));
        jobs.push((lp.cfg, table));
    }

    for (plc_cfg, table) in jobs {
        let s7cfg = app::s7_config(&plc_cfg, trace);
        let name = table.plc_name.clone();
        let tx = tx.clone();
        let stop = stop_rx.clone();
        let once = args.once;
        let table_for_task = Arc::clone(&table);
        tokio::spawn(async move {
            poller(name, table_for_task, s7cfg, freq, retry, tx, stop, once).await;
        });
    }
    drop(tx);

    if args.once {
        // --once：等每台 PLC 各来一轮就退出
        let expect = table_map.len();
        let mut got = 0usize;
        while got < expect {
            match rx.recv().await {
                Some(cycle) => {
                    got += 1;
                    print_cycle(&table_map, &cycle, args.all);
                }
                None => break,
            }
        }
        return Ok(());
    }

    println!("开始周期采集（Ctrl+C 退出）…");
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Some(cycle) => print_cycle(&table_map, &cycle, args.all),
                    None => break,
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("\n收到 Ctrl+C，正在停止…");
                let _ = stop_tx.send(true);
                break;
            }
        }
    }
    // 给采集任务一点时间收尾（对应原版“优雅结束程序”）
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

fn print_cycle(table_map: &HashMap<String, Arc<PointTable>>, cycle: &Cycle, all: bool) {
    let Some(table) = table_map.get(&cycle.snap.plc) else {
        return;
    };
    if all {
        print!("{}", render::render_all(table.as_ref(), &cycle.snap));
        return;
    }
    match render::render_changes(table.as_ref(), &cycle.snap, &cycle.prev) {
        Some(line) => println!("{line}"),
        None => {
            if cycle.snap.note.is_some() {
                println!("{}", render::render_heartbeat(table.as_ref(), &cycle.snap));
            }
        }
    }
}

// =====================================================================
// write
// =====================================================================

async fn cmd_write(cfg: &AppConfig, args: WriteArgs, trace: bool) -> Res<()> {
    let loaded = app::load_tables(cfg, args.plc.as_deref())?;
    let mut conns: Vec<Option<S7Client>> = (0..loaded.len()).map(|_| None).collect();

    for assignment in &args.sets {
        // 定位目标 PLC：优先用赋值里的前缀，其次用 --plc，最后用唯一的一台
        let want_plc = match assignment.split_once('@') {
            Some((p, _)) => Some(p.trim().to_string()),
            None => args.plc.clone(),
        };
        let idx = match &want_plc {
            Some(p) => loaded
                .iter()
                .position(|lp| &lp.table.plc_name == p)
                .ok_or_else(|| format!("找不到 PLC `{p}`"))?,
            None if loaded.len() == 1 => 0,
            None => {
                return Err("有多台 PLC，请在赋值里写 `plc@点位=值` 或用 --plc 指定".into())
            }
        };

        // 演练模式：只做本地校验（点位是否存在、权限、值是否合法），不连 PLC
        if args.dry_run {
            let plan = app::plan_write(&loaded[idx].table, assignment, Some(&loaded[idx].table.plc_name.clone()))?;
            println!(
                "[演练] {} ({}) ← {}（未连接 PLC，未下发）",
                plan.full_name,
                plan.point.dtype.as_str(),
                plan.value.display()
            );
            continue;
        }

        if conns[idx].is_none() {
            let mut client = S7Client::new(loaded[idx].s7_config(trace));
            client.connect().await.map_err(|e| {
                format!(
                    "连接 PLC `{}` ({}) 失败: {e}",
                    loaded[idx].table.plc_name, loaded[idx].cfg.ip
                )
            })?;
            println!(
                "已连接 {} ({}) PDU={}",
                loaded[idx].table.plc_name,
                loaded[idx].cfg.ip,
                client.pdu_len()
            );
            conns[idx] = Some(client);
        }

        let plc_name = loaded[idx].table.plc_name.clone();
        let client = conns[idx].as_mut().expect("连接已建立");
        let outcome =
            app::apply_write(client, &loaded[idx].table, assignment, Some(&plc_name)).await?;

        match &outcome.old {
            Some(old) => println!(
                "✔ {} ({}) {} → {}",
                outcome.full_name,
                outcome.dtype.as_str(),
                old.display(),
                outcome.new.display()
            ),
            None => println!(
                "✔ {} ({}) = {}",
                outcome.full_name,
                outcome.dtype.as_str(),
                outcome.new.display()
            ),
        }

        if args.verify {
            let point_name = outcome
                .full_name
                .split_once('@')
                .map(|(_, n)| n)
                .unwrap_or("")
                .to_string();
            if let Some(p) = loaded[idx].table.point(&point_name).cloned() {
                let bytes = client.read_area(p.addr.area, p.addr.byte, p.dtype.size()).await?;
                let back = s7gw_core::decode(p.dtype, &bytes, p.addr.bit)?;
                if back.same_as(&outcome.new) {
                    println!("  回读校验通过: {}", back.display());
                } else {
                    warn!(
                        "  回读校验不一致: 期望 {}，实际 {}（可能被 PLC 程序改写）",
                        outcome.new.display(),
                        back.display()
                    );
                }
            }
        }
    }

    for c in conns.iter_mut().flatten() {
        c.disconnect().await;
    }
    Ok(())
}

// =====================================================================
// serve —— M2 主程序：采集 + Modbus 从站 + MQTT + WebAPI
// =====================================================================

/// 写请求出口：有界通道，满了直接拒绝（v0.8.3）
///
/// 以前是无界通道：契约上写着"满了报错"，实际永不报错。PLC 掉线时每条写请求先吃满
/// 5 秒连接超时，上位机持续下发就无限积压；更危险的是恢复后会把一小时前的
/// "启动泵/开阀"照单补发。现在上限 256 条，满了让调用方看到"网关忙"；
/// 超过 30 秒的陈旧指令由 `writer_loop` 丢弃。
const WRITE_QUEUE: usize = 256;

struct QueueSink {
    tx: tokio::sync::mpsc::Sender<WriteRequest>,
}

impl WriteSink for QueueSink {
    fn submit(&self, req: WriteRequest) -> Result<(), String> {
        match self.tx.try_send(req) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(
                "写队列已满（PLC 可能离线或响应慢），本次写入已拒绝，请稍后重试".to_string(),
            ),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err("写队列已关闭（网关正在退出）".to_string())
            }
        }
    }
}

/// 读 config.ini 的开关型键（`1` 为开）
fn flag(cfg: &AppConfig, key: &str) -> bool {
    cfg.get(key).map(|v| v.trim() == "1").unwrap_or(false)
}

/// 读字符串型键
fn text_key(cfg: &AppConfig, key: &str, default: &str) -> String {
    cfg.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// 读秒级配置（带下限保护：0 或负数会让循环空转）
fn secs_key(cfg: &AppConfig, key: &str, default: f64, min: f64) -> f64 {
    cfg.get(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
        .max(min)
}

/// 规范化 Web 路由前缀：`""` / `"/"` → 空（页面直接挂根路径），
/// `"gw"` / `"/gw/"` → `"/gw"`（补前导斜杠、去掉尾部斜杠）
fn norm_prefix(raw: &str) -> String {
    let t = raw.trim().trim_matches('/');
    if t.is_empty() {
        String::new()
    } else {
        format!("/{t}")
    }
}

// ---- 管理服务的配置读取（新键优先，兼容 M3 的老键）----
//
// 老配置里只有 `数据查询服务使能`（M3 时代历史页是并进 WebAPI 的），
// 为了不逼现场改配置：新键不存在时读老键，两个都没有就按"开"处理（页面是主要交付物）。

/// 管理界面是否启用
fn admin_enabled(cfg: &AppConfig) -> bool {
    if cfg.get("管理服务使能").is_some() {
        return flag(cfg, "管理服务使能");
    }
    if cfg.get("数据查询服务使能").is_some() {
        return flag(cfg, "数据查询服务使能");
    }
    true
}

/// 管理界面监听地址（没配就跟随 `webApi地址`，都没有则 0.0.0.0）
fn admin_bind(cfg: &AppConfig) -> String {
    let own = text_key(cfg, "管理服务地址", "");
    if !own.is_empty() {
        return own;
    }
    text_key(cfg, "webApi地址", "0.0.0.0")
}

/// 管理界面端口：默认 5008（与原版 Python 的 data_viewer 一致，现场防火墙多半已放行）
fn admin_port(cfg: &AppConfig) -> u16 {
    cfg.get("管理服务端口")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(5008)
}

/// 管理界面路由前缀（没配就跟随老的 `webApi路由`）
fn admin_prefix(cfg: &AppConfig) -> String {
    let own = text_key(cfg, "管理服务路由", "");
    if !own.is_empty() {
        return own;
    }
    text_key(cfg, "webApi路由", "/")
}

/// 管理界面的登录鉴权（v0.7.9 / 密码哈希 v0.8.0）
///
/// 账户/密码取 `Web账户` / `Web密码`，都没写就是出厂值 **admin / admin**。
/// 页面里改密码会写回 `Web密码` 并同时替换内存里这份——所以**不要**把这里做成
/// "每次读配置"：那会让运行期改的密码在下一次读配置时被旧文件覆盖回去。
///
/// v0.8.0：`Web密码` 只认哈希（`pbkdf2-sha256$…`）。如果读到的是明文
/// （v0.7.9 及以前的老配置、或者现场手改过），这里**就地转成哈希写回一次**，
/// 只改这一个键，注释和 PLC 列表原样保留；登录还是用原来那个明文密码。
fn web_auth(cfg: &AppConfig) -> Arc<s7gw_web::WebAuth> {
    let user = text_key(cfg, "Web账户", "");
    let pass = text_key(cfg, "Web密码", "");
    let raw = pass.trim().to_string();
    // 会话有效期：`Web会话时长`（小时），0 = 永不过期，不写 = 12 小时
    let ttl = {
        let hours: u64 = text_key(cfg, "Web会话时长", "")
            .trim()
            .parse()
            .unwrap_or(12);
        if hours == 0 {
            None
        } else {
            // 上限 8760 小时（一年），再大就当一年，防止写错数字撑爆 Max-Age
            Some(std::time::Duration::from_secs(hours.min(8760) * 3600))
        }
    };
    let auth = s7gw_web::WebAuth::with_ttl(&user, &raw, ttl);

    // 老明文 → 哈希（只做一次；四个 WebContext 共享同一个 Arc，不会写四遍）
    if !raw.is_empty() && !s7gw_web::is_password_hash(&raw) {
        let hash = s7gw_web::hash_password(&raw);
        match s7gw_core::save_config(&cfg.path, &[("Web密码".to_string(), hash)], None) {
            Ok(()) => info!(
                "管理界面 `Web密码` 原来是明文，已改成 PBKDF2 哈希写回 config.ini（登录仍用原密码）"
            ),
            Err(e) => warn!(
                "管理界面 `Web密码` 是明文，转哈希写回 config.ini 失败（本次运行仍可用原密码）: {e}"
            ),
        }
    }

    // 把当前会话策略打出来：现场看到"12 小时"就知道为什么过一夜要重登
    match ttl {
        Some(d) => info!(
            "管理界面 会话时长 {} 小时（{} 分钟没有操作才过期；改 `Web会话时长` 需重启程序）",
            d.as_secs() / 3600,
            d.as_secs() / 60
        ),
        None => warn!(
            "管理界面 会话永不过期（`Web会话时长 = 0`）：只要浏览器还留着 Cookie 就一直有效，\
             管理端口请不要映射到公网"
        ),
    }

    if auth.uses_default_password() {
        warn!(
            "管理界面 还在用默认账户 admin / admin：能进到这个端口的人都能改配置、重启网关，\
             请登录后到「参数配置 → 登录账户」改掉密码"
        );
    }
    auth
}

async fn cmd_serve(cfg: &AppConfig, args: ServeArgs, trace: bool) -> Res<()> {
    use tokio::sync::{mpsc, watch};

    // 退出信号：MQTT 远程重启（以及将来的 Web 侧）都往这里发"请求退出"，
    // 由下面的主 select 统一收尾（断开 S7、关监听），而不是 process::exit 硬切
    let (exit, mut exit_rx) = s7gw_mqtt::ExitHandle::channel();
    // 托管方式：Web 保存配置后要不要"自动重启"全看它
    let supervised = supervised_mode();
    // 登录鉴权只建一次：几个 WebContext（管理端口/合并端口/WebAPI）共享同一个 Arc，
    // 否则登录态不互通、改密码只影响其中一个监听（v0.8.0 顺手修掉）
    let auth = web_auth(cfg);
    let mqtt_env = s7gw_mqtt::MqttEnv {
        config_path: cfg.path.clone(),
        base_dir: cfg.base_dir.clone(),
        exit: exit.clone(),
        supervised: supervised.clone(),
    };
    // Web 配置页触发重启用的回调（与 MQTT 远程重启走同一个 ExitHandle，收尾逻辑一致）
    let restart_req: Option<Arc<dyn Fn() + Send + Sync>> = {
        let ex = exit.clone();
        Some(Arc::new(move || {
            warn!("收到重启请求（Web 配置保存），准备退出并等托管者拉起");
            ex.request();
        }))
    };
    // 远程操作台：MQTT 没开就没有（页面上显示"未启用"）
    //
    // v0.7.4：再受 `远程操作台使能` 控制。操作台要额外占一条 MQTT 连接并订阅
    // `<订阅主题>/+/state`——纯网关形态没必要替别人收心跳，所以默认关，要用
    // `/remote` 页面再打开。远程专机（`s7gw remote`）恒开，见 cmd_remote。
    let console_on = flag(cfg, "远程操作台使能");
    let remote_hub: Option<Arc<s7gw_mqtt::RemoteHub>> = if console_on {
        s7gw_mqtt::MqttConfig::from_app(cfg, &mqtt_env)
            .ok()
            .flatten()
            .map(|mq| {
                let hub = Arc::new(s7gw_mqtt::RemoteHub::new(&mq));
                hub.start(&mq);
                hub
            })
    } else {
        None
    };

    let loaded = app::load_tables(cfg, args.plc.as_deref())?;
    let freq = Duration::from_secs_f64(args.freq.unwrap_or(cfg.read_freq).max(0.05));
    // 重连间隔：PLC 掉线后不要每 1 秒狂敲一次（会把小型 PLC 的连接资源占满，
    // 现场表现是"网关一开，触摸屏就连不上了"）。默认 10 秒。
    let retry = Duration::from_secs_f64(secs_key(cfg, "重连间隔", 10.0, 1.0));
    // v0.10.0：`读取块大小` 对 CIP 复用为"单次最多读几个数组元素"（0 = 不限）
    let block_limit = cfg
        .get("读取块大小")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0);

    // ---- 1) 装配运行态：每台 PLC 一条写队列 + 一份共享状态 ----
    let mut jobs = Vec::with_capacity(loaded.len());
    let mut states = Vec::with_capacity(loaded.len());
    for lp in loaded {
        let table = Arc::new(lp.table);
        let (tx, rx) = mpsc::channel::<WriteRequest>(WRITE_QUEUE);
        let sink: Arc<dyn WriteSink> = Arc::new(QueueSink { tx });
        let state = Arc::new(PlcState::new(Arc::clone(&table), sink));
        jobs.push((lp.cfg, Arc::clone(&table), rx, Arc::clone(&state)));
        states.push(state);
    }
    let gw = Arc::new(Gateway::new(states));

    // ---- 2) 启动摘要（只进日志，不刷屏：几十上百个点位一行行的明细不该占满控制台） ----
    for st in gw.plcs() {
        let map = st.mb_map();
        let t = st.table();
        // CIP 设备没有"字节块"概念：按标签条数与读取计划条数报，别打出"读取块 0 个"
        if t.points.iter().any(|p| p.cip.is_some()) {
            let plans = s7gw_cip::plan_reads(&t.points, cfg.get("读取块大小")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0));
            info!(
                target: "detail",
                "[{}] 协议 CIP，点位 {} 个，标签读取 {} 条 → 保持寄存器 {}（线圈 {}），Modbus ID {}，来源 {}",
                st.name(),
                t.len(),
                plans.len(),
                map.reg_count,
                map.coil_count,
                st.mb_id(),
                t.source.file_name().and_then(|s| s.to_str()).unwrap_or("-")
            );
            continue;
        }
        info!(
            target: "detail",
            "[{}] 点位 {} 个，读取块 {} 个，单轮 {} 字节 → 保持寄存器 {}（线圈 {}），Modbus ID {}，来源 {}",
            st.name(),
            t.len(),
            t.blocks.len(),
            t.total_bytes(),
            map.reg_count,
            map.coil_count,
            st.mb_id(),
            t.source.file_name().and_then(|s| s.to_str()).unwrap_or("-")
        );
        for i in &map.overflow {
            // 真错误才上控制台
            warn!(
                "点位 `{}` 的 Modbus 寄存器地址超出 65535，已不分配（点表太大或起点过高）",
                t.points[*i].name
            );
        }
    }

    // ---- 2.5) 导出上位机点表（组态时直接照抄，不用手数寄存器地址）----
    let table_dir = cfg.base_dir.join("point_tables");
    let mb_ip = text_key(cfg, "mbtcp地址", "0.0.0.0");
    let mb_port: u16 = cfg
        .get("mbtcp端口")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(502);
    for st in gw.plcs() {
        match s7gw_core::export_modbus_table(st.table(), st.mb_map(), &table_dir, &mb_ip, mb_port) {
            Ok(r) => info!(
                target: "detail",
                "[{}] 上位机点表已导出：{}（{} 个点位）",
                st.name(),
                r.csv.display(),
                r.points
            ),
            Err(e) => warn!("[{}] 上位机点表导出失败: {e}", st.name()),
        }
    }

    // ---- 3) 每台设备：一个采集任务 + 一个写任务（按协议分派，v0.10.0 起支持 CIP） ----
    let (stop_tx, stop_rx) = watch::channel(false);
    for (plc_cfg, table, rx, state) in jobs {
        // 采集任务只管发，消费任务把快照换进共享状态
        let (ctx, mut crx) = mpsc::channel::<Cycle>(8);
        let state_for_consumer = Arc::clone(&state);
        tokio::spawn(async move {
            while let Some(cycle) = crx.recv().await {
                state_for_consumer.set_snapshot(cycle.snap);
            }
        });

        let name = plc_cfg.name.clone();
        if plc_cfg.protocol.is_mc() {
            // MC：一条连接串行批量读写，读取按"软元件 + 连续编号"合并（v0.11.0）
            let mc_port = cfg
                .get("MC端口")
                .and_then(|v| v.trim().parse::<u16>().ok());
            let mc_order = app::mc_order(&cfg);
            let mccfg = app::mc_config(&plc_cfg, mc_port, mc_order);
            let table_for_poll = Arc::clone(&table);
            let stop = stop_rx.clone();
            let poll_name = name.clone();
            tokio::spawn(async move {
                mc_task::poller(
                    poll_name,
                    table_for_poll,
                    mccfg,
                    block_limit,
                    freq,
                    retry,
                    ctx,
                    stop,
                    false,
                )
                .await;
            });

            let mccfg = app::mc_config(&plc_cfg, mc_port, mc_order);
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                mc_task::writer_loop(name, table, mccfg, rx, state, stop).await;
            });
            continue;
        }

        if plc_cfg.protocol.is_cip() {
            // CIP：一条连接串行读写标签，读取按"标签 + 元素区间"合并
            let cipcfg = app::cip_config(&plc_cfg);
            let table_for_poll = Arc::clone(&table);
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                cip_task::poller(
                    name,
                    table_for_poll,
                    cipcfg,
                    block_limit,
                    freq,
                    retry,
                    ctx,
                    stop,
                    false,
                )
                .await;
            });

            let cipcfg = app::cip_config(&plc_cfg);
            let name = plc_cfg.name.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                cip_task::writer_loop(name, table, cipcfg, rx, state, stop).await;
            });
            continue;
        }

        let s7cfg = app::s7_config(&plc_cfg, trace);
        let name_for_poll = name.clone();
        let table_for_poll = Arc::clone(&table);
        let stop = stop_rx.clone();
        tokio::spawn(async move {
            poller(name_for_poll, table_for_poll, s7cfg, freq, retry, ctx, stop, false).await;
        });

        let s7cfg = app::s7_config(&plc_cfg, trace);
        let stop = stop_rx.clone();
        tokio::spawn(async move {
            writer_loop(name, table, s7cfg, rx, state, stop).await;
        });
    }

    // ---- 4) 按配置启停协议服务 ----
    // 归档：**无论使能与否都建 Archiver**，用运行期开关控制写不写。
    // 这样 Web 页上拨 `归档使能` 可以热生效（不用重启进程），关掉后历史页照样能查旧数据。
    let recycle = cfg
        .get("归档周期")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(60);
    let archiver = {
        let root = cfg.base_dir.join("sqlite_data");
        match s7gw_store::Archiver::new(&root) {
            Ok(a) => {
                let a = Arc::new(a);
                a.set_enabled(flag(cfg, "归档使能"));
                if flag(cfg, "归档使能") {
                    // 每种协议一行，格式统一：日期时间 级别 服务名 参数
                    // v0.9.0：周期 < 60 秒时数据先攒内存，满 60 秒一次事务落库（与原版一致）
                    let flush = if recycle < s7gw_store::MIN_FLUSH_SECS {
                        format!("采样 {recycle} 秒、每 {} 秒批量落库（内存缓存）", s7gw_store::MIN_FLUSH_SECS)
                    } else {
                        format!("每 {recycle} 秒采样并落库")
                    };
                    info!("归档    {}（{flush}）", root.display());
                } else {
                    info!("归档    未启用（`归档使能 = 0`），Web 页上可随时打开，无需重启");
                }
                let a2 = Arc::clone(&a);
                let gw2 = Arc::clone(&gw);
                tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(recycle));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        ticker.tick().await;
                        // 成功不记日志（一分钟一条"归档写入 N 行"只会把有用信息冲掉），
                        // 只在真出错时记——出错才需要人看
                        if let Err(e) = a2.record(&gw2) {
                            error!("归档失败: {e}");
                        }
                    }
                });
                Some(a)
            }
            Err(e) => {
                error!("归档目录创建失败（{}）: {e}", root.display());
                None
            }
        }
    };

    // ---- WebAPI / 管理界面：两个服务各自一套地址与端口 ----
    //
    // VC 0.6 拆开的原因见 s7gw-web 的模块注释：以前"关掉 WebAPI"会连页面一起关掉，
    // "给页面换端口"又得连组态那边的接口一起改。现在：
    //   WebAPI  → /get /post /set /points /health（给机器）
    //   管理界面 → / /config /realtime /history /api/* /ws（给人）
    // 两者配成同一个地址+端口时自动合并回单个服务，老配置不用动。
    let api_on = flag(cfg, "webApi使能");
    let api_bind = text_key(cfg, "webApi地址", "0.0.0.0");
    let api_port: u16 = cfg
        .get("webApi端口")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(5000);
    let mgr_on = admin_enabled(cfg);
    let mgr_bind = admin_bind(cfg);
    let mgr_port = admin_port(cfg);
    // 同端口 → 合并成一个服务（老配置兼容），否则各占各的
    let merged = api_on && mgr_on && api_port == mgr_port && api_bind == mgr_bind;

    // ---- 4) 协议服务：每个都套一层守护壳（热重启 + 崩溃自愈）----
    //
    // 为什么不是"启动一次就撒手"：
    // ① 现场改端口/开关，不该为了一个 MQTT broker 地址重启整个网关（采集会断一次，
    //    上位机那边会看到一堆"通讯中断"报警）；
    // ② 端口被占用、broker 拒连这类失败是**可恢复**的，隔几秒重试往往就好了。
    //
    // 每个服务一个 Notify：Web 保存配置后只通知"相关键真的变了"的那一个。
    let mb_notify = Arc::new(Notify::new());
    let mqtt_notify = Arc::new(Notify::new());
    let iec_notify = Arc::new(Notify::new());
    // v0.12.0：BACnet/IP 从站，改 bacnet* 键只重启它自己
    let bac_notify = Arc::new(Notify::new());
    let web_notify = Arc::new(Notify::new());
    // 合并模式下两个开关其实是一个服务：共用一个 Notify，
    // 否则改了 webApi端口，管理界面那份还得再重启一次才生效
    let mgr_notify = if merged {
        Arc::clone(&web_notify)
    } else {
        Arc::new(Notify::new())
    };
    let switches: Vec<s7gw_web::ServiceSwitch> = if args.no_services {
        Vec::new()
    } else {
        vec![
            s7gw_web::ServiceSwitch {
                label: "Modbus".to_string(),
                keys: vec![
                    "mbtcp使能".to_string(),
                    "mbtcp地址".to_string(),
                    "mbtcp端口".to_string(),
                ],
                notify: Arc::clone(&mb_notify),
            },
            s7gw_web::ServiceSwitch {
                label: "MQTT".to_string(),
                keys: vec![
                    "MQTT使能".to_string(),
                    "地址".to_string(),
                    "端口".to_string(),
                    "发布主题".to_string(),
                    "订阅主题".to_string(),
                    "上报间隔".to_string(),
                    "上报格式模板".to_string(),
                    "是否使用加密".to_string(),
                    // v0.7.0：远程重启、分包、远程管理都挂在 MQTT 上，改完一起热重启
                    "重启主题".to_string(),
                    "设备ID".to_string(),
                    "远程密码".to_string(),
                    "MQTT单包上限".to_string(),
                    "MQTT分片字节".to_string(),
                    "远程管理使能".to_string(),
                    "远程管理主题".to_string(),
                    "远程管理应答主题".to_string(),
                    "远程管理允许写".to_string(),
                    "远程管理根目录".to_string(),
                    "远程管理最大文件".to_string(),
                    "远程管理分块字节".to_string(),
                ],
                notify: Arc::clone(&mqtt_notify),
            },
            s7gw_web::ServiceSwitch {
                label: "IEC104".to_string(),
                keys: vec![
                    "iec104使能".to_string(),
                    "iec104端口".to_string(),
                    "iec104站地址".to_string(),
                ],
                notify: Arc::clone(&iec_notify),
            },
            s7gw_web::ServiceSwitch {
                label: "BACnet".to_string(),
                keys: vec![
                    "bacnet使能".to_string(),
                    "bacnet地址".to_string(),
                    "bacnet端口".to_string(),
                    "bacnet设备实例".to_string(),
                    "bacnet设备名".to_string(),
                    "bacnet厂商ID".to_string(),
                ],
                notify: Arc::clone(&bac_notify),
            },
            s7gw_web::ServiceSwitch {
                label: "WebAPI".to_string(),
                keys: vec![
                    "webApi使能".to_string(),
                    "webApi地址".to_string(),
                    "webApi端口".to_string(),
                ],
                notify: Arc::clone(&web_notify),
            },
            s7gw_web::ServiceSwitch {
                label: "管理界面".to_string(),
                keys: vec![
                    "管理服务使能".to_string(),
                    "数据查询服务使能".to_string(),
                    "管理服务地址".to_string(),
                    "管理服务端口".to_string(),
                    "管理服务路由".to_string(),
                ],
                notify: Arc::clone(&mgr_notify),
            },
        ]
    };

    if !args.no_services {
        // MQTT
        {
            let gw2 = Arc::clone(&gw);
            let cfg_path = cfg.path.clone();
            let env = mqtt_env.clone();
            tokio::spawn(supervise(
                "MQTT",
                Arc::clone(&mqtt_notify),
                cfg_path,
                move |cfg, shut| match s7gw_mqtt::MqttConfig::from_app(cfg, &env) {
                    Ok(Some(mq)) => {
                        // v0.11.3：0 台 PLC 时不启用数据转发（没有点位可发）；
                        // 但远程管理 / 远程操作台是"配置这台机器"的入口，保留——
                        // 新机到手经常只能远程下发配置，砍掉就自断了后路。
                        if cfg.plcs.is_empty() && mq.admin.is_none() && !flag(cfg, "远程操作台使能") {
                            warn!("MQTT    未配置 PLC，跳过数据上报（要远程配置请打开 `远程管理使能`）");
                            return None;
                        }
                        info!(
                            "MQTT    {}:{}  客户端 {}  发布 {}  订阅 {}  间隔 {} 秒{}",
                            mq.host,
                            mq.port,
                            mq.client_id,
                            mq.pub_topic,
                            mq.sub_topic,
                            mq.interval.as_secs_f64(),
                            if mq.tls {
                                "  （要求 TLS：本版只提示不加密，请自行加隧道）"
                            } else {
                                ""
                            }
                        );
                        if let Some(a) = &mq.admin {
                            info!(
                                "MQTT    远程管理已启用：{} → {}，根目录 {}，{}",
                                a.req_topic,
                                a.res_topic,
                                a.ctx.root.display(),
                                if a.ctx.allow_write {
                                    format!("允许写（单文件上限 {} MB）", a.ctx.max_file / 1024 / 1024)
                                } else {
                                    "只读".to_string()
                                }
                            );
                            // 没有 `远程密码` 就等于"谁连上 broker 谁就能改这台机器"，
                            // 必须在控制台上说清楚，否则很容易一直当它是安全的。
                            if a.ctx.password.is_none() {
                                warn!(
                                    "MQTT    远程管理没有配置 `远程密码`：任何能连上 broker 的客户端都能操作本机文件与配置，建议在 config.ini 里设置"
                                );
                            }
                        }
                        let gw3 = Arc::clone(&gw2);
                        let env2 = env.clone();
                        Some(async move {
                            s7gw_mqtt::run(mq, gw3, env2, shut).await;
                            Ok::<(), String>(())
                        })
                    }
                    Ok(None) => None,
                    Err(e) => {
                        error!("MQTT 配置有误，不启动: {e}");
                        None
                    }
                },
            ));
        }

        // Modbus TCP 从站
        {
            let gw2 = Arc::clone(&gw);
            let cfg_path = cfg.path.clone();
            tokio::spawn(supervise(
                "Modbus",
                Arc::clone(&mb_notify),
                cfg_path,
                move |cfg, shut| {
                    if !flag(cfg, "mbtcp使能") {
                        return None;
                    }
                    // v0.11.3：0 台 PLC 时不上位机转发，端口都不监听——
                    // 让上位机"连不上"比"连上但每个点都回异常码"清楚得多
                    if cfg.plcs.is_empty() {
                        warn!("Modbus  未配置 PLC，不启用 Modbus TCP 从站（配置好后重启自动开始）");
                        return None;
                    }
                    let bind = text_key(cfg, "mbtcp地址", "0.0.0.0");
                    let port: u16 = cfg
                        .get("mbtcp端口")
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(502);
                    // 点位映射总数（Modbus 主站最关心"我该读 0~几"）
                    let (regs, coils) =
                        gw2.plcs().iter().fold((0usize, 0usize), |(r, c), st| {
                            let m = st.mb_map();
                            (r + m.reg_count as usize, c + m.coil_count as usize)
                        });
                    info!("Modbus  {bind}:{port}  {regs} 个寄存器 / {coils} 个线圈");
                    let gw3 = Arc::clone(&gw2);
                    let b = bind.clone();
                    Some(async move {
                        s7gw_modbus::serve(&b, port, gw3, shut).await.map_err(|e| {
                            format!(
                                "监听 {b}:{port} 失败: {e}\n\
                                 提示：端口被别的程序占用或被防火墙拦截时都会失败；\
                                 调试阶段可先改成 5020 之类的高位端口"
                            )
                        })
                    })
                },
            ));
        }

        // IEC104 从站
        {
            let gw2 = Arc::clone(&gw);
            let cfg_path = cfg.path.clone();
            tokio::spawn(supervise(
                "IEC104",
                Arc::clone(&iec_notify),
                cfg_path,
                move |cfg, shut| match s7gw_iec104::Iec104Config::from_app(cfg) {
                    Ok(Some(iec)) => {
                        // v0.11.3：0 台 PLC 时不上送，端口不监听（同上位机侧的取舍一致）
                        if cfg.plcs.is_empty() {
                            warn!("IEC104  未配置 PLC，不启用 IEC104 从站（配置好后重启自动开始）");
                            return None;
                        }
                        info!(
                            "IEC104  {}:{}  公共地址 {}  遥控按下发类型自动收窄",
                            iec.bind, iec.port, iec.coa
                        );
                        let gw3 = Arc::clone(&gw2);
                        Some(async move {
                            s7gw_iec104::serve(iec.clone(), gw3, shut).await.map_err(|e| {
                                format!(
                                    "监听 {}:{} 失败: {e}\n\
                                     提示：端口被别的采集程序占用时换端口或先停掉对方",
                                    iec.bind, iec.port
                                )
                            })
                        })
                    }
                    Ok(None) => None,
                    Err(e) => {
                        error!("IEC104 配置有误，不启动: {e}");
                        None
                    }
                },
            ));
        }

        // BACnet/IP 从站（v0.12.0）
        {
            let gw2 = Arc::clone(&gw);
            let cfg_path = cfg.path.clone();
            tokio::spawn(supervise(
                "BACnet",
                Arc::clone(&bac_notify),
                cfg_path,
                move |cfg, shut| match s7gw_bacnet::BacnetConfig::from_app(cfg) {
                    Ok(Some(bac)) => {
                        // 和 Modbus / IEC104 保持一致：0 台 PLC 不开端口，
                        // 免得 BMS 读到一堆永远 0 的假点
                        if cfg.plcs.is_empty() {
                            warn!("BACnet  未配置 PLC，不启用 BACnet/IP 从站（配置好后重启自动开始）");
                            return None;
                        }
                        let gw3 = Arc::clone(&gw2);
                        let addr = format!("{}:{}", bac.bind, bac.port);
                        Some(async move {
                            s7gw_bacnet::serve(bac, gw3, shut).await.map_err(|e| {
                                format!(
                                    "监听 {addr} 失败: {e}\n\
                                     提示：UDP 47808 被别的 BACnet 软件（如 YABE 的模拟设备、\
                                     现场 BMS 采集端）占用时，换端口或先停掉对方"
                                )
                            })
                        })
                    }
                    Ok(None) => None,
                    Err(e) => {
                        error!("BACnet 配置有误，不启动: {e}");
                        None
                    }
                },
            ));
        }

        // ---- WebAPI（只给机器用）与管理界面（给人看）----
        // 两者地址+端口相同 → 合并成一个服务（老配置兼容）；否则各起一个
        // 三个分支（合并/WebAPI/管理界面）都要这三个值，统一在这里取一次
        let hub = remote_hub.clone();
        let rq = restart_req.clone();
        let sup = supervised.clone();
        if merged {
            let gw2 = Arc::clone(&gw);
            let cfg_path = cfg.path.clone();
            let arch = archiver.clone();
            let sw = switches.clone();
            let hub = hub.clone();
            let rq = rq.clone();
            let sup = sup.clone();
            tokio::spawn(supervise(
                "Web",
                Arc::clone(&web_notify),
                cfg_path.clone(),
                move |cfg, shut| {
                    let api = flag(cfg, "webApi使能");
                    let mgr = admin_enabled(cfg);
                    if !api && !mgr {
                        return None;
                    }
                    let bind = admin_bind(cfg);
                    let port = admin_port(cfg);
                    let prefix = norm_prefix(&admin_prefix(cfg));
                    info!(
                        "Web      http://{}:{}{}   页面 /config /realtime /history /remote ｜ 接口 /get /post /set /points /health",
                        bind, port, prefix
                    );
                    let gw3 = Arc::clone(&gw2);
                    let ctx = s7gw_web::WebContext {
                        config_path: cfg_path.clone(),
                        archiver: arch.clone(),
                        prefix,
                        services: sw.clone(),
                        shut: shut.clone(),
                        supervised: sup.clone(),
                        restart_req: rq.clone(),
                        remote: hub.clone(),
                        remote_password: cfg
                            .get("远程密码")
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty()),
                        remote_only: false,
                        auth: auth.clone(),
                    };
                    let b = bind.clone();
                    Some(async move {
                        s7gw_web::serve_all(&b, port, gw3, ctx, shut)
                            .await
                            .map_err(|e| format!("监听 {b}:{port} 失败: {e}"))
                    })
                },
            ));
        } else {
            // WebAPI：只有数据接口，可以单独关掉
            {
                let gw2 = Arc::clone(&gw);
                let cfg_path = cfg.path.clone();
                let arch = archiver.clone();
                let sw = switches.clone();
                let hub = hub.clone();
                let rq = rq.clone();
                let sup = sup.clone();
                let auth_api = auth.clone();   // 闭包要 move，先克隆一份共享的鉴权句柄
                tokio::spawn(supervise(
                    "WebAPI",
                    Arc::clone(&web_notify),
                    cfg_path.clone(),
                    move |cfg, shut| {
                        if !flag(cfg, "webApi使能") {
                            return None;
                        }
                        let bind = text_key(cfg, "webApi地址", "0.0.0.0");
                        let port: u16 = cfg
                            .get("webApi端口")
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(5000);
                        info!("WebAPI   http://{}:{}  /get /post /set /points /health", bind, port);
                        let gw3 = Arc::clone(&gw2);
                        let ctx = s7gw_web::WebContext {
                            config_path: cfg_path.clone(),
                            archiver: arch.clone(),
                            prefix: String::new(),
                            services: sw.clone(),
                            shut: shut.clone(),
                            supervised: sup.clone(),
                            restart_req: rq.clone(),
                            remote: hub.clone(),
                            remote_password: cfg
                                .get("远程密码")
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty()),
                            remote_only: false,
                            auth: auth_api.clone(),
                        };
                        let b = bind.clone();
                        Some(async move {
                            s7gw_web::serve_api(&b, port, gw3, ctx, shut)
                                .await
                                .map_err(|e| format!("监听 {b}:{port} 失败: {e}"))
                        })
                    },
                ));
            }

            // 管理界面：页面 + /api/* + /ws
            {
                let gw2 = Arc::clone(&gw);
                let cfg_path = cfg.path.clone();
                let arch = archiver.clone();
                let sw = switches.clone();
                let hub = hub.clone();
                let rq = rq.clone();
                let sup = sup.clone();
                let auth_mgr = auth.clone();   // 同上：管理端口各一份
                tokio::spawn(supervise(
                    "管理界面",
                    Arc::clone(&mgr_notify),
                    cfg_path.clone(),
                    move |cfg, shut| {
                        if !admin_enabled(cfg) {
                            return None;
                        }
                        let bind = admin_bind(cfg);
                        let port = admin_port(cfg);
                        let prefix = norm_prefix(&admin_prefix(cfg));
                        info!(
                            "管理界面 http://{}:{}{}/   配置 /config  实时 /realtime  历史 /history",
                            bind, port, prefix
                        );
                        let gw3 = Arc::clone(&gw2);
                        let ctx = s7gw_web::WebContext {
                            config_path: cfg_path.clone(),
                            archiver: arch.clone(),
                            prefix,
                            services: sw.clone(),
                            shut: shut.clone(),
                            supervised: sup.clone(),
                            restart_req: rq.clone(),
                            remote: hub.clone(),
                            remote_password: cfg
                                .get("远程密码")
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty()),
                            remote_only: false,
                            auth: auth_mgr.clone(),
                        };
                        let b = bind.clone();
                        Some(async move {
                            s7gw_web::serve_admin(&b, port, gw3, ctx, shut)
                                .await
                                .map_err(|e| format!("监听 {b}:{port} 失败: {e}"))
                        })
                    },
                ));
            }
        }
    }

    // 启动清单（各协议已各自占一行，这里只给结论）
    // 以前这里按"开关表长度"数，全关掉也报"已启动服务 5 个"——数的是候选，不是真起来的。
    let svc_on = |on: bool| usize::from(on);
    let started_n = if args.no_services {
        0
    } else {
        svc_on(flag(cfg, "mbtcp使能"))
            + svc_on(flag(cfg, "MQTT使能"))
            + svc_on(flag(cfg, "iec104使能"))
            + svc_on(flag(cfg, "bacnet使能"))
            + svc_on(api_on)
            + svc_on(mgr_on)
    };
    // 一行总览（各协议已经在上面各占一行，这里不再重复参数，只给结论）
    info!(
        "就绪    {} 台 PLC，采集周期 {} 秒，已启动服务 {} 个（Ctrl+C 结束）",
        gw.plcs().len(),
        freq.as_secs_f64(),
        started_n
    );

    // Ctrl+C 或者 MQTT 远程重启 —— 两条路都走同一套收尾，
    // 这样远程重启后 PLC 那边看到的是正常断开，不会挂着半开连接
    tokio::select! {
        r = tokio::signal::ctrl_c() => {
            r?;
            info!("退出    收到 Ctrl+C，正在停止…");
        }
        _ = exit_rx.changed() => {
            info!("退出    收到重启请求（MQTT 指令或 Web 保存配置），正在停止…");
        }
    }
    let _ = stop_tx.send(true);
    // 给采集任务时间断开 TCP（对应原版的"优雅结束"）
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 优雅断开历史库（v0.8.6）：先停归档，再关连接。
    // 不这么做的话，Ctrl+C/重启退出后磁盘上会留下 `xx.db-wal`、`xx.db-shm`，
    // 看着就是"数据库没关干净"；被停用的 PLC 更是永远留在这两个文件上。
    if let Some(a) = archiver.as_ref() {
        // v0.9.0：最小 60 秒才落库，退出时缓存里可能还压着不到一分钟的数据——
        // 先写库、再停归档、最后断连接（"先写缓存，后断开"）
        match a.flush() {
            Ok(0) => {}
            Ok(n) => info!("归档    退出前已落库缓存 {n} 行"),
            Err(e) => warn!("归档    退出前落库缓存失败: {e}"),
        }
        a.set_enabled(false);
        let n = a.close_all();
        if n > 0 {
            info!("归档    已关闭 {n} 个历史库连接（WAL 已合并回主库）");
        }
    }
    // 对看门狗/systemd 来说"退出码 0"就是"请把我再拉起来"
    info!("退出    已停止；若由看门狗/systemd 托管，3 秒内会自动重启");
    Ok(())
}

// =====================================================================
// remote —— 只做远程管理台（不采集、不转协议）
// =====================================================================

/// 远程管理台：本机只挂两样东西
///
/// 1. 一条**独立**的 MQTT 连接（`RemoteHub`）：给别的网关发指令、收应答；
/// 2. 本地管理网页（`/remote` 操作台）：人在这台电脑上点点点就行。
///
/// 为什么不直接 `serve` 把五个开关全关掉：
/// - `serve` 先读点表，远程台那台机器上通常根本没有 `pointTable/`，日志会刷一堆"文件不存在"；
/// - `serve` 的 MQTT 会话会订阅 `<订阅主题>/#` 并应答指令，远程台不该收指令（两台互相操作会绕成环）；
/// - 现场需要"这台就是配置机"这种一眼看懂的模式，而不是"五个开关全 0 的网关"。
///
/// 所以这是**按参数启动的第三种形态**（另两种是 `serve` 与 `watchdog`），互不干扰。
async fn cmd_remote(cfg: &AppConfig, args: RemoteArgs) -> Res<()> {
    let (exit, mut exit_rx) = s7gw_mqtt::ExitHandle::channel();
    let supervised = supervised_mode();
    // 远程台的管理界面同样要登录，鉴权实例只建一次（与 serve 一致）
    let auth = web_auth(cfg);
    let mqtt_env = s7gw_mqtt::MqttEnv {
        config_path: cfg.path.clone(),
        base_dir: cfg.base_dir.clone(),
        exit: exit.clone(),
        supervised: supervised.clone(),
    };
    // 远程台不看 `MQTT使能`：敲了 remote 就是要用 MQTT，缺 `地址` 才报错
    let mq = s7gw_mqtt::MqttConfig::for_remote(cfg, &mqtt_env)
        .map_err(|e| format!("远程模式必须能连 MQTT：{e}（请在 config.ini 里填好 `地址`）"))?;

    info!("远程模式  不采集 PLC、不开 Modbus/IEC104/WebAPI、不参加 MQTT 上报；只做远程配置与文件管理");
    info!(
        "远程管理台 broker {}:{}  客户端 {}  设备ID {}  订阅前缀 {}/#  密码 {}",
        mq.host,
        mq.port,
        mq.client_id,
        mq.device_id,
        mq.sub_topic,
        if mq.password.is_some() {
            "已配置"
        } else {
            "未配置（操作别的设备时不带 auth）"
        }
    );
    let hub = Arc::new(s7gw_mqtt::RemoteHub::new(&mq));
    hub.start(&mq);
    // 远程专机就是要当操作台，`远程操作台使能` 在这里不生效（也就不必为它写一个键）
    info!("远程操作台  已启用（remote 专机恒开，不看 `远程操作台使能`）");

    // 空 Gateway：页面照样能开（PLC 列表为空、实时/历史为空），
    // 但绝不 spawn 采集/写任务，也不碰任何 PLC 连接
    let gw = Arc::new(Gateway::new(Vec::new()));
    let (stop_tx, stop_rx) = watch::channel(false);

    if args.no_web {
        info!("管理界面 未启动（`--no-web`），只走 MQTT");
    } else {
        let bind = args.bind.clone().unwrap_or_else(|| admin_bind(cfg));
        let port = args.port.unwrap_or_else(|| admin_port(cfg));
        let prefix = norm_prefix(&admin_prefix(cfg));
        let restart_req: Option<Arc<dyn Fn() + Send + Sync>> = {
            let ex = exit.clone();
            Some(Arc::new(move || {
                warn!("收到重启请求（远程台保存配置），准备退出并等托管者拉起");
                ex.request();
            }))
        };
        let ctx = s7gw_web::WebContext {
            config_path: cfg.path.clone(),
            archiver: None,
            prefix: prefix.clone(),
            // 远程台没有本地协议服务，热重启句柄给空表，页面上不会出现"重启中"的假象
            services: Vec::new(),
            shut: stop_rx.clone(),
            supervised: supervised.clone(),
            restart_req,
            remote: Some(Arc::clone(&hub)),
            remote_password: mq.password.clone(),
            remote_only: true,
            auth: auth.clone(),
        };
        info!(
            "管理界面 http://{}:{}{}/   欢迎 /   远程设备 /remote",
            bind, port, prefix
        );
        let gw2 = Arc::clone(&gw);
        let shut = stop_rx.clone();
        tokio::spawn(async move {
            // 端口被占用等错误：只记一条，不影响 MQTT 那条腿继续干活
            if let Err(e) = s7gw_web::serve_admin(&bind, port, gw2, ctx, shut).await {
                error!("管理界面启动失败（{bind}:{port}）: {e}（MQTT 远程管理仍然可用）");
            }
        });
    }

    info!(
        "就绪    远程管理台（{} 台本地 PLC），Ctrl+C 结束",
        gw.plcs().len()
    );

    tokio::select! {
        r = tokio::signal::ctrl_c() => {
            r?;
            info!("退出    收到 Ctrl+C，正在停止…");
        }
        _ = exit_rx.changed() => {
            info!("退出    收到重启请求（Web 保存配置），正在停止…");
        }
    }
    let _ = stop_tx.send(true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    info!("退出    已停止；若由看门狗/systemd 托管，3 秒内会自动重启");
    Ok(())
}

/// 谁在托管本进程
///
/// 判定顺序（从可靠到宽松）：
/// 1. `S7GW_SUPERVISED` 环境变量——看门狗拉子进程时注入，systemd unit 里也写了一份；
/// 2. `INVOCATION_ID`——systemd 给每个服务实例都设，手工 `systemctl start` 也能识别；
/// 3. 都没有 → 独立运行（前台手跑 / 双击 exe）。
fn supervised_mode() -> String {
    if let Ok(v) = std::env::var("S7GW_SUPERVISED") {
        let v = v.trim().to_lowercase();
        if !v.is_empty() {
            return v;
        }
    }
    if std::env::var_os("INVOCATION_ID").is_some() {
        return "systemd".to_string();
    }
    String::new()
}

/// 运行模式的一句话（控制台打印、页面提示共用同一套说法）
fn supervised_desc(mode: &str) -> String {
    match mode {
        "watchdog" => "看门狗托管（Web 保存配置后自动重启）".to_string(),
        "systemd" => "systemd 托管（Web 保存配置后自动重启）".to_string(),
        _ => "独立运行（Web 保存配置后需手动重启；建议用 `s7gw watchdog -c config.ini`）".to_string(),
    }
}

/// 看门狗：盯着网关进程，退出就自动拉起
/// 为什么需要：Linux 上有 systemd 管着（进程退出服务会再拉起来），Windows 上双击 exe
/// 跑起来就没人管了——现场远程发一条"重启"指令，程序退出就再也不启动，只能等下次去现场。
///
/// 为什么要"等 2 秒"再拉起：重启往往伴随配置里端口/点位表刚改完，
/// 立刻拉起容易撞上"上一个进程的端口还没释放"（TCP TIME_WAIT）。
fn cmd_watchdog(cli: &Cli, args: &WatchdogArgs) -> Res<()> {
    let exe = std::env::current_exe()?;
    let cfg = cli.config.clone();
    // 形态：serve（网关）/ remote（远程管理台）。写错就直接退出，别拉一堆无意义子进程
    let mode = args.as_mode.trim().to_lowercase();
    if mode != "serve" && mode != "remote" {
        return Err(format!("`--as` 只支持 serve / remote，收到 `{}`", args.as_mode).into());
    }
    // 子进程参数：等价于用户在命令行敲 `s7gw serve -c config.ini`（或 `s7gw remote -c ...`）
    let mut child_args: Vec<String> = vec![
        mode.clone(),
        "-c".to_string(),
        cfg.display().to_string(),
    ];
    if cli.trace {
        child_args.push("--trace".to_string());
    }
    for _ in 0..cli.verbose {
        child_args.push("-v".to_string());
    }
    child_args.extend(args.extra.iter().cloned());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        println!(
            "看门狗已启动：{}\n  监视配置：{}\n  子进程参数：{}\n  退出后 {} 秒拉起（Ctrl+C 结束看门狗并停掉网关）",
            exe.display(),
            cfg.display(),
            child_args.join(" "),
            args.delay
        );
        let mut round = 0u64;
        loop {
            round += 1;
            let mut cmd = tokio::process::Command::new(&exe);
            cmd.args(&child_args);
            // 告诉子进程"你被看门狗托管"：它据此决定"Web 保存配置后能不能自动重启"
            cmd.env("S7GW_SUPERVISED", "watchdog");
            // 工作目录跟着 config.ini 走：日志、点表、sqlite 都在那边
            if let Some(dir) = cfg.parent().filter(|p| !p.as_os_str().is_empty()) {
                cmd.current_dir(dir);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    error!("看门狗拉起失败（第 {round} 次）: {e}，{} 秒后重试", args.delay);
                    tokio::time::sleep(Duration::from_secs(args.delay)).await;
                    continue;
                }
            };
            // 日志里写清楚拉的是什么形态：远程台的日志里出现"启动网关"会让人误判
            let what = if mode == "remote" { "远程管理台" } else { "网关" };
            info!("看门狗：第 {round} 次启动{what}（pid {}）", child.id().unwrap_or(0));

            tokio::select! {
                st = child.wait() => {
                    match st {
                        Ok(s) => {
                            // 退出码 0 有两种：远程重启指令、Ctrl+C 优雅退出。
                            // 两种都应该重新拉起（Ctrl+C 的情况下面那个分支会先命中并 break）。
                            info!(
                                "看门狗：{what}退出（{}），{} 秒后重新拉起",
                                s.code().map(|c| format!("退出码 {c}")).unwrap_or_else(|| "被信号结束".to_string()),
                                args.delay
                            );
                        }
                        Err(e) => error!("看门狗：等待子进程失败: {e}"),
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    // 用户按了 Ctrl+C：给网关收尾时间（断开 PLC、关历史库），然后连看门狗一起退
                    info!("看门狗收到 Ctrl+C，等待网关退出（期间它会断开 PLC、关闭历史库）…");
                    let _ = tokio::time::timeout(Duration::from_secs(8), child.wait()).await;
                    let _ = child.kill().await;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_secs(args.delay)).await;
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    Ok(())
}

/// 判断"装服务的人"是谁：sudo 时取 SUDO_USER，否则取当前登录用户
///
/// 为什么不用 `uid == 0 ? "root"`：现场都是 `sudo s7gw service --system`，
/// 这时候 geteuid 也是 0，直接写死 root 正是"数据全变 root 的"根因。
fn install_user() -> String {
    if let Ok(v) = std::env::var("SUDO_USER") {
        let v = v.trim();
        if !v.is_empty() && v != "root" {
            return v.to_string();
        }
    }
    for k in ["USER", "LOGNAME"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    "root".to_string()
}

/// 生成 systemd unit（Linux），也可顺手 enable
///
/// 现场两种装法：
/// - 用户级（默认）：`~/.config/systemd/user/s7gw.service`，不用 root，
///   配 `loginctl enable-linger` 后开机（不登录）也能跑；
/// - 系统级（`--system`）：`/etc/systemd/system/s7gw.service`，需要 root，开机就跑。
fn cmd_service(cli: &Cli, args: &ServiceArgs) -> Res<()> {
    let exe = match &args.exe {
        Some(p) => p.clone(),
        None => std::env::current_exe()?,
    };
    let cfg_path = std::path::absolute(&cli.config)?;
    let workdir = cfg_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| cfg_path.clone());
    let want = if args.system {
        "multi-user.target"
    } else {
        "default.target"
    };
    // v0.8.9：系统级 unit 默认以 root 跑，logs/、sqlite_data/、config.ini.bak 全会变成 root 的，
    // 本地用户既读不了也删不掉（现场最常见的抱怨）。这里显式写 `User=`，
    // 取"发起安装的那个用户"（sudo 时是 SUDO_USER），数据自然归他所有。
    let run_user = if args.system {
        Some(install_user())
    } else {
        None
    };
    // 非 root 跑不了 502（Modbus）/2404（IEC104）这类 <1024 的端口：
    // 只授这一个 capability，不给整个 root 身份。
    let user_lines = match run_user.as_deref() {
        Some(u) if u != "root" => format!(
            "User={u}\n\
             # 502/2404 这类 <1024 的端口普通用户绑不了；只给这一个能力，不给 root 身份\n\
             AmbientCapabilities=CAP_NET_BIND_SERVICE\n\
             CapabilityBoundingSet=CAP_NET_BIND_SERVICE\n"
        ),
        _ => String::new(),
    };
    let unit = format!(
        "[Unit]\n\
         Description=s7gw 工业协议转换网关\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         WorkingDirectory={dir}\n\
         {user_lines}\
         ExecStart=\"{exe}\" serve -c \"{cfg}\"\n\
         # 告诉网关「你被 systemd 托管」：Web 保存配置后会自动重启（而不是提示手动重启）\n\
         Environment=S7GW_SUPERVISED=systemd\n\
         Restart=always\n\
         RestartSec=3\n\
         # 程序自己写 logs/run.log，这里只把启动期的崩溃信息留给 journal\n\
         StandardOutput=journal\n\
         StandardError=journal\n\
         \n\
         [Install]\n\
         WantedBy={want}\n",
        dir = workdir.display(),
        user_lines = user_lines,
        exe = exe.display(),
        cfg = cfg_path.display(),
        want = want,
    );

    let (path, enable_cmds) = if args.system {
        (
            PathBuf::from("/etc/systemd/system/s7gw.service"),
            vec![
                "systemctl daemon-reload".to_string(),
                "systemctl enable --now s7gw".to_string(),
            ],
        )
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
        (
            PathBuf::from(format!("{home}/.config/systemd/user/s7gw.service")),
            vec![
                "systemctl --user daemon-reload".to_string(),
                "systemctl --user enable --now s7gw".to_string(),
                "# 想让它不登录也常驻：loginctl enable-linger $USER".to_string(),
            ],
        )
    };

    if args.print {
        println!("{unit}");
        return Ok(());
    }
    if cfg!(windows) {
        // Windows 没有 systemd：直接把 unit 打出来，拷到 Linux 上就能用
        println!("当前是 Windows，没有 systemd。下面是 unit 内容（拷到 Linux 的 {path:?} 即可）：\n");
        println!("{unit}");
        println!("Windows 上请用看门狗代替：s7gw watchdog -c {}", cli.config.display());
        return Ok(());
    }

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, unit)?;
    println!("已写入 {}", path.display());
    if let Some(u) = run_user.as_deref() {
        if u != "root" {
            println!("  service 以用户 `{u}` 运行（数据文件归 {u} 所有）");
            println!(
                "  目录若已有 root 的文件，先改归属：sudo chown -R {u}: {}",
                workdir.display()
            );
        } else {
            println!("  注意：没识别到发起安装的普通用户，按 root 运行（数据文件会归 root）");
            println!("  想改成某个用户：编辑 unit 增加 User=<用户名> 后 systemctl daemon-reload");
        }
    }
    println!("\n接下来执行：");
    for c in &enable_cmds {
        println!("  {c}");
    }

    if !args.no_enable && !args.system {
        // 用户级服务：直接帮着 enable + start（不需要 root，失败了把原因打出来就行）
        for c in &enable_cmds[..2] {
            let parts: Vec<&str> = c.split_whitespace().collect();
            let out = std::process::Command::new(parts[0]).args(&parts[1..]).output();
            match out {
                Ok(o) if o.status.success() => println!("✔ {c}"),
                Ok(o) => println!("✘ {c}\n  {}", String::from_utf8_lossy(&o.stderr).trim()),
                Err(e) => println!("✘ {c}（{e}）"),
            }
        }
    }
    Ok(())
}

///
/// 每一轮都做三件事：
/// 1. **重新读 config.ini** —— 端口、开关改了，重启后立刻生效，不用重启整个程序；
/// 2. 用 `make(cfg, shut)` 造服务 future；返回 `None` 表示"当前是关闭状态"，就安静地等信号；
/// 3. 服务退出（端口被占、broker 拒连、任务 panic）→ 隔 3 秒再试，而不是整个网关躺平。
///
/// ## `shut` 这个停止信号为什么必须有
///
/// 早先的做法是热重启时直接 `abort()`。abort 只结束**监听循环**这个 future，
/// 每条连接是 `tokio::spawn` 出来的独立任务——它们不受影响，继续用旧配置应答。
/// 现场看到的就是"端口已经改到 5020 了，但 Modbus Poll 那边一直显示正常连接"，
/// 必须手动断开再连才刷新。现在热重启分两步：先 `shut.send(true)` 让每个服务
/// 主动断开自己的存量连接（对端立刻看到 FIN），等 600ms 收尾，再 abort 兜底。
///
/// 为什么不用 `tokio::select!` 直接写四个服务的循环：四个服务的配置结构、错误类型都不同，
/// 抽成这个泛型壳以后，每个协议只需实现"怎么从配置里造出 future"这一件事。
async fn supervise<F, Fut>(label: &'static str, notify: Arc<Notify>, cfg_path: PathBuf, make: F)
where
    F: Fn(&AppConfig, watch::Receiver<bool>) -> Option<Fut> + Send + 'static,
    Fut: std::future::Future<Output = std::result::Result<(), String>> + Send + 'static,
{
    loop {
        // v0.11.3：用宽松版读配置。`控制器参数 = [ ]` 是合法状态（0 台 PLC），
        // 用严格版会当成"读配置失败"每 3 秒刷一条 warning；各服务内部再按
        // `cfg.plcs.is_empty()` 自己决定不启动。
        let cfg = match s7gw_core::load_config_no_plc(&cfg_path) {
            Ok(c) => c,
            Err(e) => {
                // 配置文件正被编辑器写到一半也会走到这里，不算故障
                warn!("[{label}] 读配置失败，3 秒后重试: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };

        // 每轮一个独立的停止通道（重启后新服务拿到的是"未停止"的新通道）
        let (shut_tx, shut_rx) = watch::channel(false);

        let Some(fut) = make(&cfg, shut_rx) else {
            // 未启用：不打印、不占端口，安静等 Web 页把它打开
            info!(target: "detail", "[{label}] 当前未启用，等待热启用");
            notify.notified().await;
            continue;
        };

        let mut handle = tokio::spawn(fut);
        tokio::select! {
            joined = &mut handle => {
                match joined {
                    Ok(Ok(())) => warn!("[{label}] 服务意外结束，3 秒后重启"),
                    Ok(Err(e)) => error!("[{label}] 服务异常退出：{e}（3 秒后重启）"),
                    Err(e) if e.is_cancelled() => {}         // 我们自己 abort 的，正常
                    Err(e) => error!("[{label}] 任务崩溃：{e}（3 秒后重启）"),
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            _ = notify.notified() => {
                info!("[{label}] 收到热重启请求，按新配置重新启动");
                // ① 先发停止信号：各服务关监听 + 断开存量连接（客户端会看到断开）
                let _ = shut_tx.send(true);
                tokio::time::sleep(Duration::from_millis(600)).await;
                // ② 兜底：还没退出的（比如卡在写应答）强制结束并释放监听端口
                handle.abort();
                // 让内核把旧监听套接字真正释放掉，否则紧接着 bind 会偶发 AddrInUse
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

/// 单写任务：独占一条 S7 连接，串行下发写请求///
/// 为什么必须串行：S7 是"一问一答 + PDU 引用号"的协议，同一个连接上并发发两条请求，
/// 应答可能张冠李戴（引用号校验会报错，但现场表现为随机写失败）。
/// 所以一个 PLC 只允许一个任务持有连接：采集读、写请求分两条连接，各自串行。
/// 写请求最大滞留时间：超过就不下发了
///
/// 取 30 秒：够等一次 PLC 重连（默认 10 秒），又远小于"人已经走开"的时间尺度。
pub(crate) const WRITE_STALE: Duration = Duration::from_secs(30);

async fn writer_loop(
    name: String,
    table: Arc<PointTable>,
    s7cfg: s7gw_s7::S7Config,
    mut rx: tokio::sync::mpsc::Receiver<WriteRequest>,
    state: Arc<PlcState>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut client = S7Client::new(s7cfg);
    info!("[{name}] 写任务已就绪");

    loop {
        if *stop.borrow() {
            break;
        }
        let req = tokio::select! {
            r = rx.recv() => match r {
                Some(r) => r,
                None => break,
            },
            _ = stop.changed() => break,
        };

        // 过期指令直接丢：掉线期间排队的"启动/开阀"在恢复后补发是危险动作
        if req.at.elapsed() > WRITE_STALE {
            warn!(
                "[{name}] 写请求 `{}` 已在队列里等了 {} 秒，已丢弃（避免补发过期指令）",
                req.point,
                req.at.elapsed().as_secs()
            );
            continue;
        }

        let Some(point) = table.point(&req.point).cloned() else {
            warn!("[{name}] 写请求的点位 `{}` 不在点表中，已丢弃", req.point);
            continue;
        };

        if !client.is_connected() {
            match client.connect().await {
                Ok(()) => info!("[{name}] 写入前已建立连接 PDU={}", client.pdu_len()),
                Err(e) => {
                    error!("[{name}] 写入 `{}` 失败：PLC 连接不上（{e}）", point.name);
                    continue;
                }
            }
        }

        match app::apply_value(&mut client, &point, req.value).await {
            Ok(written) => {
                // 把 PLC 确认过的值写回快照（Bool 场景这里就是实际写入的位）
                state.patch_value(point.index, written.clone());
                // v0.9.2：写成功就记一笔，MQTT 下一拍单独上送这个点（同拍多点打包成一帧）
                state.push_write_back(point.index, written.clone());
                // 只进 logs/write.log，不进 run.log：写入流水单独一个文件才好复盘。
                // 字段拆开写，现场对着组态/点表一列一列看，别糊成一个 "DB1.6"：
                //   设备 192.168.2.10 ｜ 区域 DB1 ｜ 偏移 6 ｜ 位 - ｜ 类型 int ｜ 值 4321
                info!(
                    target: "write",
                    "[{name}] {point} ｜协议 s7 ｜设备 {ip} ｜区域 {area} ｜偏移 {offset} ｜位 {bit} ｜类型 {dtype} ｜值 {value}",
                    point = point.name,
                    ip = client.config().ip,
                    area = point.addr.area.label(),
                    offset = point.addr.byte,
                    bit = point.addr.bit.map(|b| b.to_string()).unwrap_or_else(|| "-".to_string()),
                    dtype = point.dtype.as_str(),
                    value = written.display()
                );
            }
            Err(e) => {
                // 失败必须两边都留：run.log 说明链路坏了，write.log 说明哪条指令没下去
                error!(
                    "[{name}] 写入 {} 失败（设备 {}，{} 偏移 {}）: {e}",
                    point.name,
                    client.config().ip,
                    point.addr.area.label(),
                    point.addr.byte
                );
                info!(
                    target: "write",
                    "[{name}] {point} 写入失败 ｜协议 s7 ｜设备 {ip} ｜区域 {area} ｜偏移 {offset} ｜位 {bit} ｜类型 {dtype} ｜原因 {e}",
                    point = point.name,
                    ip = client.config().ip,
                    area = point.addr.area.label(),
                    offset = point.addr.byte,
                    bit = point.addr.bit.map(|b| b.to_string()).unwrap_or_else(|| "-".to_string()),
                    dtype = point.dtype.as_str()
                );
                // 写失败通常意味着连接已坏，断开让下次写入重新握手，别带病重试
                client.disconnect().await;
            }
        }
    }

    client.disconnect().await;
    info!("[{name}] 写任务已退出");
}
