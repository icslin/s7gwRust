//! `config.ini` 解析（与原版格式 100% 兼容，现有现场配置文件可直接拿来用）。
//!
//! 原版把 PLC 列表写成一个 **Python 元组列表字面量**：
//!
//! ```ini
//! 控制器参数 = [
//!         ('127.0.0.1',1,'SR20','ztest.csv',0,0),  # 自用PLC
//!         ]
//! 读取频率 = 1
//! ```
//!
//! Python 直接 `eval()` 就能用，Rust 没有 eval，所以这里写了一个**极小且安全**的字面量解析器：
//! 只认 `[ ] ( ) ,`、单双引号字符串、十进制整数/浮点数，其它一律报错——
//! 绝不执行任何表达式（这也是顺便解决掉 `eval` 带来的注入风险）。
//!
//! 其它键（MQTT / Modbus / IEC104 / WebAPI / 归档等）本层只做**保留不解析**，
//! 等 M2 各协议模块起来后各自取用，避免一次性大改。

use std::path::{Path, PathBuf};

use tracing::warn;

use crate::error::{CoreError, Result};

/// 南向协议（v0.10.0 起可多协议混跑；v0.11.0 加三菱 MC）
///
/// 同一台网关里可以混跑：一边连西门子 S7，一边连 EtherNet/IP 设备，一边连三菱 MC。
/// CIP 再分两种，区别只在"标签从哪来"：
///
/// | 取值 | 含义 | 地址来源 |
/// |------|------|----------|
/// | `s7`（默认） | 西门子 S7 | 点表 + 地址（区域/偏移/位） |
/// | `cip` / `cip-plc` | CIP **PLC** 设备（Logix 系列） | 点表 + 标签名；可 `browse` 自动列出 PLC 内部标签 |
/// | `cip-np` / `cip-dev` | CIP **非 PLC** 设备（变频器、远程 IO、扫码枪等） | **只能用预置标签**（点表里写好，或引用全局预置标签表） |
/// | `mc` | 三菱 MC 协议（MELSEC，3E 帧） | 点表 + 软元件（D/M/X/Y/W/R…）+ 软元件编号 |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// 西门子 S7（ISO-on-TCP）
    S7,
    /// EtherNet/IP PLC（可浏览内部标签）
    CipPlc,
    /// EtherNet/IP 非 PLC 设备（无标签表，必须预置）
    CipDevice,
    /// 三菱 MC 协议（MELSEC Communication，3E 帧二进制）
    Mc,
}

impl Default for Protocol {
    fn default() -> Self {
        Protocol::S7
    }
}

impl Protocol {
    /// 解析配置里的协议字符串（大小写、空格不敏感）
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Some(match s.as_str() {
            "" | "s7" | "siemens" | "iso-tcp" => Protocol::S7,
            "cip" | "cip-plc" | "plc" | "enip" | "ethernet-ip" | "ethernet/ip" => Protocol::CipPlc,
            "cip-np" | "cip-dev" | "dev" | "device" | "cip-device" => Protocol::CipDevice,
            // 三菱：mc 是正式写法，其余是现场口头叫法
            "mc" | "mc-3e" | "melsec" | "mitsubishi" | "qna-3e" | "slmp" => Protocol::Mc,
            _ => return None,
        })
    }

    /// 是否走 CIP
    pub fn is_cip(&self) -> bool {
        matches!(self, Protocol::CipPlc | Protocol::CipDevice)
    }

    /// 是否是"CIP PLC 设备"（可浏览标签）
    pub fn is_cip_plc(&self) -> bool {
        matches!(self, Protocol::CipPlc)
    }

    /// 是否走三菱 MC
    pub fn is_mc(&self) -> bool {
        matches!(self, Protocol::Mc)
    }

    /// 日志用的短名（写入日志里的「协议」字段）
    pub fn short(&self) -> &'static str {
        match self {
            Protocol::S7 => "s7",
            Protocol::CipPlc | Protocol::CipDevice => "cip",
            Protocol::Mc => "mc",
        }
    }

    /// 配置页/启动摘要用的中文说明
    pub fn label(&self) -> &'static str {
        match self {
            Protocol::S7 => "S7（西门子）",
            Protocol::CipPlc => "CIP（PLC 设备，可浏览标签）",
            Protocol::CipDevice => "CIP（非 PLC 设备，预置标签）",
            Protocol::Mc => "MC（三菱 MELSEC 3E）",
        }
    }
}

/// 单台 PLC 的连接参数（对应原版元组 6 个字段，第 7 个字段可选 = 协议）
#[derive(Debug, Clone)]
pub struct PlcConfig {
    /// PLC IP
    pub ip: String,
    /// Modbus 从站 ID（唯一，M2 起用于 mbtcp 服务端区分从站）
    pub mb_id: u8,
    /// PLC 名称（唯一，点位命名 `plc1@点位名` 的前缀）
    pub name: String,
    /// 点位表 CSV 路径（相对路径按 config.ini 所在目录解析）
    pub csv: PathBuf,
    /// 机架号（S7）／**背板端口号**（CIP，ControlLogix 一般是 1）
    pub rack: u8,
    /// 卡槽号（S7）／**CPU 所在槽号**（CIP）
    pub slot: u8,
    /// 南向协议（v0.10.0）
    pub protocol: Protocol,
}

/// 应用配置
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// config.ini 的绝对路径
    pub path: PathBuf,
    /// config.ini 所在目录（相对路径基准）
    pub base_dir: PathBuf,
    /// PLC 列表
    pub plcs: Vec<PlcConfig>,
    /// 读取周期（秒）
    pub read_freq: f64,
    /// 原样保留的其它键值，M2 各协议模块取用
    pub raw: Vec<(String, String)>,
}

impl AppConfig {
    /// 按名称过滤出要操作的 PLC；`None` 表示全部
    pub fn select(&self, name: Option<&str>) -> Result<Vec<&PlcConfig>> {
        match name {
            None => Ok(self.plcs.iter().collect()),
            Some(n) => {
                let hit: Vec<&PlcConfig> = self.plcs.iter().filter(|p| p.name == n).collect();
                if hit.is_empty() {
                    let names: Vec<&str> = self.plcs.iter().map(|p| p.name.as_str()).collect();
                    return Err(CoreError::Config(format!(
                        "找不到 PLC `{n}`，可用: {}",
                        names.join(", ")
                    )));
                }
                Ok(hit)
            }
        }
    }

    /// 取一个原始键值（忽略大小写与空白）
    pub fn get(&self, key: &str) -> Option<&str> {
        self.raw
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// 配置页用的"宽松视图"：解析不出来也不报错，尽量把能看到的给前端
///
/// 为什么要宽松：现场手改配置手滑一下（少个引号），配置页本身不应该打不开——
/// 否则用户连"错在哪一行"都没法在网页上改，只能去翻文件。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SoftConfig {
    /// 非列表型键值（按原顺序，含注释掉的？不含——注释行解析时已丢弃）
    pub entries: Vec<SoftEntry>,
    /// PLC 列表（尽力解析）
    pub plcs: Vec<crate::config_write::PlcRow>,
    /// 解析失败的提示（有内容说明 plc 列表可能不完整）
    pub note: Option<String>,
}

/// 一个可编辑的键值
#[derive(Debug, Clone, serde::Serialize)]
pub struct SoftEntry {
    /// 键名
    pub key: String,
    /// 键值（原样字符串）
    pub value: String,
}

/// 生成宽松视图
pub fn soft_view(path: &Path) -> SoftConfig {
    let text = match read_text(path) {
        Ok(t) => t,
        Err(e) => {
            return SoftConfig {
                entries: Vec::new(),
                plcs: Vec::new(),
                note: Some(format!("读取配置失败: {e}")),
            }
        }
    };
    let entries_raw = parse_ini(&text).unwrap_or_default();
    let mut entries = Vec::new();
    let mut plc_raw: Option<String> = None;
    for (k, v) in entries_raw {
        if k == "控制器参数" {
            plc_raw = Some(v);
        } else {
            entries.push(SoftEntry { key: k, value: v });
        }
    }

    let mut plcs = Vec::new();
    let mut note = None;
    if plc_raw.is_some() {
        // 用"保留注释行"的版本：停用的设备在文件里是被 `#` 注释掉的元组，
        // 配置页要能看到它们并允许一键恢复，所以这里不能走 parse_ini（它会把注释吃掉）
        plcs = soft_plc_rows(&text);
        if plcs.is_empty() {
            note = Some("`控制器参数` 里没有可解析的 PLC 行".to_string());
        }
    } else {
        note = Some("配置里没有 `控制器参数` 键".to_string());
    }

    SoftConfig {
        entries,
        plcs,
        note,
    }
}

/// 从原文里抽出 PLC 行（**含被 `#` 注释掉的停用行**），`enabled` 标明是否启用
///
/// 为什么单独写一个：`parse_ini` 会先剥掉 `#` 之后的注释，注释掉的元组就彻底消失了；
/// 而配置页必须把"停用的设备"也列出来，否则用户点一下停用，那台设备就从页面上蒸发，
/// 再也启用不回来。
pub fn soft_plc_rows(text: &str) -> Vec<crate::config_write::PlcRow> {
    let mut rows = Vec::new();
    let mut inside = false;
    let mut depth = 0i32;

    for line in text.lines() {
        let t = line.trim();
        if !inside {
            if t.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() != "控制器参数" {
                    continue;
                }
                depth = bracket_delta(v);
                if depth <= 0 {
                    // 单行写法：`控制器参数 = [ ('ip',1,'A','a.csv',0,0), ]`
                    if let Ok(list) = parse_tuple_list(v) {
                        for fields in list {
                            if let Some(r) = row_from_fields(&fields, true) {
                                rows.push(r);
                            }
                        }
                    }
                } else {
                    inside = true;
                }
            }
            continue;
        }

        // ---- 块内：一行一个元组，可能是注释掉的 ----
        let commented = t.starts_with('#');
        let body = if commented {
            t.trim_start_matches('#').trim()
        } else {
            t
        };
        let body = strip_comment(body);
        let body = body.trim();
        if !body.is_empty() && body != "]" {
            if let Ok(list) = parse_tuple_list(&format!("[{body}]")) {
                for fields in list {
                    if let Some(r) = row_from_fields(&fields, !commented) {
                        rows.push(r);
                    }
                }
            }
        }
        depth += bracket_delta(line);
        if depth <= 0 {
            inside = false;
        }
    }
    rows
}

fn row_from_fields(fields: &[Literal], enabled: bool) -> Option<crate::config_write::PlcRow> {
    if fields.len() < 4 {
        return None;
    }
    let s = |i: usize| fields.get(i).map(|f| f.as_str("-", 0).unwrap_or_default()).unwrap_or_default();
    let n = |i: usize| {
        fields
            .get(i)
            .and_then(|f| f.as_u8("-", 0).ok())
            .unwrap_or(0)
    };
    Some(crate::config_write::PlcRow {
        ip: s(0),
        mb_id: n(1),
        name: s(2),
        csv: s(3),
        rack: n(4),
        slot: n(5),
        // 第 7 个字段是协议（v0.10.0）：留空表示 s7，写回时不会多出这一列
        protocol: {
            let p = s(6);
            if p.is_empty() || p.eq_ignore_ascii_case("s7") {
                String::new()
            } else {
                p
            }
        },
        enabled,
    })
}

/// 去掉 Windows 的 `\\?\`（verbatim）前缀
///
/// `canonicalize()` 在 Windows 上会返回 `\\?\C:\...` 形式。这个前缀对 `std::fs` 无害，
/// 但会让 SQLite 把同一个库文件当成另一条路径处理，WAL 索引（-shm）共享不上——
/// 结果是写入连接能看到数据、另开的只读连接一条都读不到。
pub fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        // 网络路径：\\?\UNC\server\share → \\server\share
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

#[cfg(test)]
mod strip_verbatim_tests {
    use super::strip_verbatim;
    use std::path::PathBuf;

    #[test]
    fn verbatim_prefix_is_removed() {
        assert_eq!(
            strip_verbatim(&PathBuf::from(r"\\?\C:\data\cfg")),
            PathBuf::from(r"C:\data\cfg")
        );
        assert_eq!(
            strip_verbatim(&PathBuf::from(r"\\?\UNC\srv\share\x")),
            PathBuf::from(r"\\srv\share\x")
        );
        // 普通路径不动
        assert_eq!(
            strip_verbatim(&PathBuf::from(r"C:\data\cfg")),
            PathBuf::from(r"C:\data\cfg")
        );
    }
}

/// 读取并解析 config.ini
pub fn load_config(path: impl AsRef<Path>) -> Result<AppConfig> {
    load_with(path.as_ref(), false)
}

/// 允许 `控制器参数 = [ ]` 的宽松版（v0.11.3 起 `serve` 也用它）
///
/// 允许空列表的理由：新机到手时现场还没有 PLC 台账，先起管理页面、在 Web 配置页
/// 新增第一台设备是最顺的路径。空列表时 CLI 只开管理页面，不起 Modbus/IEC104/MQTT
/// 上报（见 `main.rs` 的 `plcs.is_empty()` 分支），并在控制台/欢迎页提示去配置。
///
/// 严格版 [`load_config`] 仍然保留，给"必须至少一台"的场景（例如单元测试里的校验断言）。
pub fn load_config_no_plc(path: impl AsRef<Path>) -> Result<AppConfig> {
    load_with(path.as_ref(), true)
}

fn load_with(path: &Path, allow_empty_plcs: bool) -> Result<AppConfig> {
    let text = read_text(path)?;
    // 基准目录（程序目录）——**必须**是绝对路径。
    //
    // 现场踩过的坑：用相对路径启 `s7gw serve -c config.ini` 时，
    // `Path::new("config.ini").parent()` 是 `Some("")`，空路径 canonicalize 失败后
    // 就留下一个空 base_dir。后果很隐蔽：
    //   · 远程管理根目录变成 ""，`ls` 根目录 → `read_dir("")` → os error 3（找不到路径），
    //     但 `put`/`mkdir` 因为 `"".join("a.txt")` = 相对当前工作目录，反而"能用"；
    //   · 点位表、sqlite_data、logs 也都跟着按进程 cwd 解析，换个快捷方式启动就全错位。
    // 所以这里按优先级取：
    //   1) `-c config.ini` 这种**只有文件名**的写法：先拼进程当前目录成绝对路径再 canonicalize，
    //      取到的就是"配置文件真实所在目录"（不会再出现 `parent() == Some("")` 的空目录）；
    //   2) 带目录的写法（绝对或相对）：配置文件本身 canonicalize 后的父目录；
    //   3) 上面的父目录（配置文件存在但 canonicalize 失败时的兜底）；
    //   4) 进程当前目录。
    let base_dir = {
        let abs_cfg = if path.is_absolute() {
            Some(path.to_path_buf())
        } else {
            std::env::current_dir().ok().map(|cwd| cwd.join(path))
        };
        let from_canon = abs_cfg
            .and_then(|p| std::fs::canonicalize(p).ok())
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let from_parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let dir = from_canon
            .or(from_parent)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::canonicalize(&dir).unwrap_or(dir)
    };
    // 必须去掉 Windows 的 `\\?\` 前缀：SQLite 用 verbatim 路径打开同一个库文件时，
    // 独立的"只读查询连接"会看不到 WAL 里已提交的数据（表现为"归档有数据，页面查不到"）
    let base_dir = strip_verbatim(&base_dir);

    let entries = parse_ini(&text)?;

    // ---- 控制器参数 ----
    let raw_list = entries
        .iter()
        .find(|(k, _)| k == "控制器参数")
        .map(|(_, v)| v.clone())
        .ok_or_else(|| CoreError::Config("config.ini 缺少 `控制器参数` 键".to_string()))?;

    let tuples = parse_tuple_list(&raw_list)?;
    if tuples.is_empty() && !allow_empty_plcs {
        return Err(CoreError::Config(
            "`控制器参数` 为空，至少配置一台 PLC".to_string(),
        ));
    }

    let mut plcs = Vec::with_capacity(tuples.len());
    for (idx, fields) in tuples.iter().enumerate() {
        let no = idx + 1;
        if fields.len() < 4 {
            return Err(CoreError::Config(format!(
                "控制器参数第 {no} 项字段不足，至少需要 (IP, ModbusID, PLC名称, 点位CSV)"
            )));
        }
        let ip = fields[0].as_str("IP", no)?;
        let mb_id = fields[1].as_u8("ModbusID", no)?;
        let name = fields[2].as_str("PLC名称", no)?;
        let csv_raw = fields[3].as_str("点位CSV", no)?;
        // 机架号 / 卡槽号，允许省略（缺省 0,0）
        let rack = match fields.get(4) {
            Some(f) => f.as_u8("机架号", no)?,
            None => 0,
        };
        let slot = match fields.get(5) {
            Some(f) => f.as_u8("卡槽号", no)?,
            None => 0,
        };
        // v0.10.0：第 7 个字段是南向协议（可省略，省略 = s7，老配置完全不受影响）
        let protocol = match fields.get(6) {
            Some(f) => {
                let raw = f.as_str("协议", no)?;
                Protocol::parse(&raw).ok_or_else(|| {
                    CoreError::Config(format!(
                        "控制器参数第 {no} 项「协议」无法识别: `{raw}`\
                         （可用 s7 / cip（PLC 设备）/ cip-np（非 PLC 设备）/ mc（三菱 MC））"
                    ))
                })?
            }
            None => Protocol::S7,
        };
        if fields.len() > 7 {
            warn!("控制器参数第 {no} 项字段多于 7 个，多余字段被忽略");
        }

        let csv_path = PathBuf::from(&csv_raw);
        let csv = if csv_path.is_absolute() {
            csv_path
        } else {
            base_dir.join(csv_path)
        };

        if plcs.iter().any(|p: &PlcConfig| p.name == name) {
            return Err(CoreError::Config(format!("PLC 名称 `{name}` 重复")));
        }
        if plcs.iter().any(|p: &PlcConfig| p.mb_id == mb_id) {
            return Err(CoreError::Config(format!(
                "Modbus ID `{mb_id}` 重复（必须全局唯一）"
            )));
        }

        plcs.push(PlcConfig {
            ip,
            mb_id,
            name,
            csv,
            rack,
            slot,
            protocol,
        });
    }

    // ---- 读取频率 ----
    let read_freq = match entries.iter().find(|(k, _)| k == "读取频率") {
        Some((_, v)) => {
            let f: f64 = v
                .trim()
                .parse()
                .map_err(|_| CoreError::Config(format!("`读取频率` 不是合法数字: {v}")))?;
            if !(0.05..=3600.0).contains(&f) {
                return Err(CoreError::Config(format!(
                    "`读取频率` 建议在 0.05~3600 秒之间，实际为 {f}"
                )));
            }
            f
        }
        None => 1.0,
    };

    Ok(AppConfig {
        path: strip_verbatim(
            &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        ),
        base_dir,
        plcs,
        read_freq,
        raw: entries,
    })
}

// =====================================================================
// 文本读取：UTF-8 优先，失败回退 GBK（点位表 CSV 是 GBK，配置是 UTF-8）
// =====================================================================

/// 读取文本文件：自动识别 UTF-8(BOM) / UTF-8 / GBK
pub fn read_text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|e| CoreError::io(path, e))?;
    Ok(decode_text(&bytes, &path.display().to_string()))
}

/// 字节转文本：UTF-8 优先，失败回退 GBK（含乱码告警）
pub fn decode_text(bytes: &[u8], hint: &str) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (cow, _, had_errors) = encoding_rs::GBK.decode(bytes);
    if had_errors {
        warn!("[{hint}] 按 GBK 解码仍有非法字符，已用替换符兜底");
    }
    cow.into_owned()
}

// =====================================================================
// INI 词法：支持 # 注释、多行值（方括号/圆括号未闭合时续行）
// =====================================================================

/// 解析出 `(键, 值)` 列表，保持原顺序
fn parse_ini(text: &str) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let line = strip_comment(lines[i]);
        let trimmed = line.trim();
        i += 1;
        if trimmed.is_empty() {
            continue;
        }
        let (key, value) = match trimmed.split_once('=') {
            Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
            None => {
                // 形如 [Section] 的行直接忽略，Chart 式配置不需要
                continue;
            }
        };

        // 多行值：值以 [ 或 ( 开头时，持续累加直到括号配平
        let mut value = value;
        if starts_multiline(&value) {
            let mut depth = bracket_delta(&value);
            while depth > 0 && i < lines.len() {
                let next = strip_comment(lines[i]);
                i += 1;
                depth += bracket_delta(&next);
                value.push('\n');
                value.push_str(next.trim_end());
            }
            if depth != 0 {
                return Err(CoreError::Config(format!(
                    "键 `{key}` 的列表括号未闭合（缺少 `]` 或 `)`）"
                )));
            }
        }
        out.push((key, value));
    }
    Ok(out)
}

fn starts_multiline(v: &str) -> bool {
    matches!(v.chars().next(), Some('[') | Some('('))
}

/// 统计一行中 ( [ 与 ) ] 的净深度，引号内的括号不计
fn bracket_delta(s: &str) -> i32 {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                _ => {}
            },
        }
    }
    depth
}

/// 去掉行内 `#` 注释（引号内的 # 保留）
fn strip_comment(line: &str) -> String {
    let mut quote: Option<char> = None;
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match quote {
            Some(q) => {
                out.push(c);
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                    out.push(c);
                } else if c == '#' {
                    break;
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

// =====================================================================
// Python 字面量列表解析：[('ip',1,'name','csv',0,0), ...]
// =====================================================================

/// 字面量取值
#[derive(Debug, Clone)]
enum Literal {
    Str(String),
    Num(f64),
    Int(i64),
}

impl Literal {
    /// 取字符串：数字字面量也允许（如 IP 写成 '10.1.1.1' 或裸数字）
    fn as_str(&self, _field: &str, _idx: usize) -> Result<String> {
        match self {
            Literal::Str(s) => Ok(s.clone()),
            Literal::Int(v) => Ok(v.to_string()),
            Literal::Num(v) => Ok(v.to_string()),
        }
    }

    fn as_u8(&self, field: &str, idx: usize) -> Result<u8> {
        let v = match self {
            Literal::Int(v) => *v,
            Literal::Num(v) => *v as i64,
            Literal::Str(s) => s.trim().parse::<i64>().map_err(|_| {
                CoreError::Config(format!("控制器参数第 {idx} 项 {field} 不是整数: `{s}`"))
            })?,
        };
        u8::try_from(v).map_err(|_| {
            CoreError::Config(format!("控制器参数第 {idx} 项 {field} 超出 0~255: {v}"))
        })
    }
}

/// 解析 `[('a',1,'b','c.csv',0,0), ...]`，返回每项的字段列表
fn parse_tuple_list(raw: &str) -> Result<Vec<Vec<Literal>>> {
    let tokens = tokenize(raw)?;
    let mut p = Parser { tokens, pos: 0 };
    p.expect_open('[')?;
    let mut rows = Vec::new();
    loop {
        p.skip_commas();
        match p.peek() {
            Some(Token::Close(']')) => {
                p.pos += 1;
                break;
            }
            Some(Token::Open('(')) => {
                p.pos += 1;
                let mut fields = Vec::new();
                loop {
                    p.skip_commas();
                    match p.peek() {
                        Some(Token::Close(')')) => {
                            p.pos += 1;
                            break;
                        }
                        Some(Token::Str(_)) | Some(Token::Int(_)) | Some(Token::Num(_)) => {
                            let t = p.next().unwrap();
                            fields.push(match t {
                                Token::Str(s) => Literal::Str(s),
                                Token::Int(v) => Literal::Int(v),
                                Token::Num(v) => Literal::Num(v),
                                _ => unreachable!(),
                            });
                        }
                        None => {
                            return Err(CoreError::Config(
                                "控制器参数：元组缺少右括号 `)`".to_string(),
                            ))
                        }
                        Some(_) => {
                            return Err(CoreError::Config(
                                "控制器参数：元组内出现非法字符".to_string(),
                            ))
                        }
                    }
                }
                rows.push(fields);
            }
            None => {
                return Err(CoreError::Config(
                    "控制器参数：列表缺少右方括号 `]`".to_string(),
                ))
            }
            Some(_) => {
                return Err(CoreError::Config(
                    "控制器参数：列表内应为元组 `(...)`".to_string(),
                ))
            }
        }
    }
    // 允许尾部多余逗号
    if p.pos != p.tokens.len() {
        return Err(CoreError::Config(format!(
            "控制器参数：列表结束后存在多余字符（第 {} 个 token 之后）",
            p.pos
        )));
    }
    Ok(rows)
}

/// 极简词法单元
#[derive(Debug, Clone)]
enum Token {
    Open(char),
    Close(char),
    Comma,
    Str(String),
    Int(i64),
    Num(f64),
}

fn tokenize(raw: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '(' | '[' => {
                out.push(Token::Open(c));
                i += 1;
            }
            ')' | ']' => {
                out.push(Token::Close(c));
                i += 1;
            }
            '\'' | '"' => {
                let quote = c;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == quote {
                        closed = true;
                        i += 1;
                        break;
                    }
                    s.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err(CoreError::Config(format!("字符串缺少结束引号: `{raw}`")));
                }
                out.push(Token::Str(s));
            }
            c if c.is_ascii_digit() || c == '-' || c == '+' || c == '.' => {
                let start = i;
                let mut has_dot = false;
                while i < chars.len() {
                    let d = chars[i];
                    if d.is_ascii_digit() {
                        i += 1;
                    } else if d == '.' && !has_dot {
                        has_dot = true;
                        i += 1;
                    } else if (d == '-' || d == '+') && i == start {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let text: String = chars[start..i].iter().collect();
                if has_dot {
                    let v: f64 = text.parse().map_err(|_| {
                        CoreError::Config(format!("浮点数非法: `{text}`"))
                    })?;
                    out.push(Token::Num(v));
                } else {
                    let v: i64 = text.parse().map_err(|_| {
                        CoreError::Config(format!("整数非法: `{text}`"))
                    })?;
                    out.push(Token::Int(v));
                }
            }
            other => {
                return Err(CoreError::Config(format!(
                    "控制器参数中出现无法识别的内容 `{other}`（只支持字符串、数字、括号、逗号）"
                )))
            }
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn skip_commas(&mut self) {
        while matches!(self.peek(), Some(Token::Comma)) {
            self.pos += 1;
        }
    }

    fn expect_open(&mut self, c: char) -> Result<()> {
        match self.peek() {
            Some(Token::Open(x)) if *x == c => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(CoreError::Config(format!(
                "控制器参数应以 `{c}` 开头，例如 [( '127.0.0.1',1,'plc1','ztest.csv',0,0 )]"
            ))),
        }
    }
}
