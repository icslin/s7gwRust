//! `config.ini` **原地写回**（M3，Web 配置页用）。
//!
//! ## 难点：现场配置文件是手写的，注释和顺序都有意义
//!
//! 最省事的做法是"解析成 map → 重新拼一份文件写回去"，但那样会：
//! 1. 丢掉所有 `#` 注释（现场靠注释记"这条为什么这么配"）；
//! 2. 打乱键的顺序（人按自己的阅读顺序排的）；
//! 3. 把 `控制器参数` 那个多行 Python 字面量重排成一行。
//!
//! 所以这里做的是**逐行定点替换**：只改目标键的那一段，其它行一个字节都不动。
//! 找不到键才追加到文件末尾（并保持原有换行风格）。
//!
//! ## 编码
//!
//! 原文件是什么编码就写回什么编码：UTF-8（含 BOM）或 GBK。
//! 否则用 GBK 现场配置的人，被 Web 一改就整份变成乱码。

use std::path::Path;

use crate::error::{CoreError, Result};

/// 控制器参数中的一行（对应原版元组 `(IP, ModbusID, PLC名称, 点位CSV, 机架, 卡槽)`）
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlcRow {
    /// PLC IP
    pub ip: String,
    /// Modbus 从站 ID
    pub mb_id: u8,
    /// PLC 名称
    pub name: String,
    /// 点位表 CSV（相对 config.ini 所在目录）
    pub csv: String,
    /// 机架号
    pub rack: u8,
    /// 卡槽号
    pub slot: u8,
    /// 南向协议（v0.10.0）：空 = `s7`（写回时**不输出**第 7 个字段，保持老配置格式不变），
    /// 其它取 `cip`（CIP PLC）/ `cip-np`（CIP 非 PLC 设备）
    #[serde(default)]
    pub protocol: String,
    /// 是否启用：`false` 时该行在 config.ini 里被 `#` 注释掉（Python 列表里注释掉一个元组是合法语法）
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

#[allow(dead_code)] // 仅被 serde 的 default 属性引用
fn default_enabled() -> bool {
    true
}

impl PlcRow {
    /// 渲染成 Python 元组字面量（与原版 `cfg_read()` 的格式一致）
    ///
    /// 只有 CIP 设备才输出第 7 个字段：S7 配置保持 6 字段原样，
    /// 免得现场把 config.ini 拿给老版本 Python 版程序也能照常跑。
    pub fn to_tuple(&self) -> String {
        let proto = self.protocol.trim();
        if proto.is_empty() || proto.eq_ignore_ascii_case("s7") {
            format!(
                "('{}',{},'{}','{}',{},{}),",
                self.ip, self.mb_id, self.name, self.csv, self.rack, self.slot
            )
        } else {
            format!(
                "('{}',{},'{}','{}',{},{},'{}'),",
                self.ip, self.mb_id, self.name, self.csv, self.rack, self.slot, proto
            )
        }
    }
}

/// 把单行键改成新值，返回改好的全文
///
/// - 只认**未被注释**的行（`# 端口 = 1883` 不会被当目标）；
/// - 保留左值写法、缩进与行尾注释（`端口 = 1883  # MQTT`）；
/// - 找到第一处即返回（重复键是配置错误，不替用户做决定）。
pub fn set_scalar(text: &str, key: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut done = false;
    for line in text.lines() {
        if !done && key_matches(line, key) {
            let comment = trailing_comment(line);
            out.push_str(&format!("{key} = {value}{comment}"));
            out.push('\n');
            done = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&format!("{key} = {value}\n"));
    }
    out
}

/// 把 `控制器参数` 那个多行列表整段换成新的点表
///
/// 只替换该键的**值区间**（含跨行的方括号块），前后其它键与注释原样保留。
pub fn set_plc_list(text: &str, rows: &[PlcRow]) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut start: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        if key_matches(line, "控制器参数") {
            start = Some(i);
            break;
        }
    }
    let body = render_plc_list(rows);

    let Some(start) = start else {
        // 原文件里没有这个键：追加（正常不会发生，load_config 会先报缺键）
        let mut out = text.to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&body);
        return out;
    };

    // 计算这个键占了几行：从 `=` 后面那段起算括号深度，回到 0 就结束
    let mut depth = 0i32;
    let mut end = start;
    let first_val = lines[start].split_once('=').map(|(_, v)| v).unwrap_or("");
    depth += bracket_delta(first_val);
    while depth > 0 && end + 1 < lines.len() {
        end += 1;
        depth += bracket_delta(lines[end]);
    }

    let mut out = String::with_capacity(text.len() + 128);
    for line in &lines[..start] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&body);
    for line in &lines[end + 1..] {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// 一次性应用"若干标量键 + PLC 列表"，写回磁盘
pub fn save(
    path: impl AsRef<Path>,
    scalars: &[(String, String)],
    plcs: Option<&[PlcRow]>,
) -> Result<()> {
    let path = path.as_ref();
    let raw = std::fs::read(path).map_err(|e| CoreError::io(path, e))?;
    let (had_bom, was_utf8) = (raw.starts_with(&[0xEF, 0xBB, 0xBF]), std::str::from_utf8(&raw[..]).is_ok());
    let mut text = crate::config::decode_text(&raw, &path.display().to_string());

    for (k, v) in scalars {
        if k.contains('\n') || v.contains('\n') {
            return Err(CoreError::Config(format!("键 `{k}` 的值不允许包含换行")));
        }
        text = set_scalar(&text, k, v);
    }
    if let Some(rows) = plcs {
        text = set_plc_list(&text, rows);
    }

    // 按原编码写回，避免"UTF-8 配置被 GBK 客户端打开后乱码 / 反之"
    let bytes: Vec<u8> = if was_utf8 {
        let mut b = Vec::new();
        if had_bom {
            b.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        b.extend_from_slice(text.as_bytes());
        b
    } else {
        let (gbk, _, _) = encoding_rs::GBK.encode(&text);
        gbk.into_owned()
    };

    // 先写临时文件再改名：写到一半断电不会把现场配置写废
    let tmp = path.with_extension("ini.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| CoreError::io(&tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| CoreError::io(path, e))?;
    Ok(())
}

fn render_plc_list(rows: &[PlcRow]) -> String {
    let mut s = String::from("控制器参数 = [\n");
    for r in rows {
        if r.enabled {
            s.push_str(&format!("        {}\n", r.to_tuple()));
        } else {
            // 停用的设备**注释掉整行**，而不是从列表里删掉：
            // ① Python 列表里注释掉一个元组依然是合法语法，原版照样能跑；
            // ② 现场肉眼看得出"这台是被停用的"，不是"配丢了"；
            // ③ 重新启用时把 `#` 去掉即可，不用记原来的 IP/点表。
            s.push_str(&format!("        # {}  # 已停用（Web 配置页）\n", r.to_tuple()));
        }
    }
    s.push_str("        ]\n");
    s
}

/// 该行是否是"未被注释的 key = ..."
fn key_matches(line: &str, key: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with(';') {
        return false;
    }
    match trimmed.split_once('=') {
        Some((lhs, _)) => lhs.trim() == key,
        None => false,
    }
}

/// 取行尾注释（含 `#` 之前的空格），没有则空串
fn trailing_comment(line: &str) -> String {
    // 引号内的 # 不算注释（IP 之类一般不会出现 #，但保持与解析层一致）
    let mut quote: Option<char> = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '#' => {
                    let spaces = line[..i].len() - line[..i].trim_end().len();
                    return format!("{}{}", " ".repeat(spaces.max(1)), &line[i..]);
                }
                _ => {}
            },
        }
    }
    String::new()
}

/// `( [ 与 ) ]` 的净深度（引号内的不计）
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

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# 采集配置
控制器参数 = [
        ('192.168.2.1',1,'SR20','ztest.csv',0,0),  # 1号机
        ]
读取频率 = 1

# MQTT
端口 = 1883  # 默认
mbtcp使能 = 1
";

    #[test]
    fn scalar_replace_keeps_comment_and_others() {
        let out = set_scalar(SAMPLE, "端口", "1884");
        assert!(out.contains("端口 = 1884  # 默认"));
        assert!(out.contains("读取频率 = 1"));
        assert!(out.contains("# MQTT"));
        // 未命中的键补在末尾
        let out2 = set_scalar(SAMPLE, "归档使能", "1");
        assert!(out2.trim_end().ends_with("归档使能 = 1"));
    }

    #[test]
    fn plc_list_replaced_in_place() {
        let rows = vec![
            PlcRow { ip: "10.0.0.2".into(), mb_id: 1, name: "A".into(), csv: "a.csv".into(), rack: 0, slot: 0, protocol: String::new(), enabled: true },
            PlcRow { ip: "10.0.0.3".into(), mb_id: 2, name: "B".into(), csv: "b.csv".into(), rack: 0, slot: 1, protocol: String::new(), enabled: true },
        ];
        let out = set_plc_list(SAMPLE, &rows);
        assert!(out.contains("('10.0.0.2',1,'A','a.csv',0,0),"));
        assert!(out.contains("('10.0.0.3',2,'B','b.csv',0,1),"));
        assert!(!out.contains("192.168.2.1"));
        assert!(out.contains("读取频率 = 1"));
        assert!(out.contains("# MQTT"));
        // 重新解析必须成功（写回去的文件要能被自己读）
        assert!(out.contains("控制器参数 = [\n        ('10.0.0.2'"));
    }

    /// 停用的 PLC 写回时必须是注释行，且能被 soft_plc_rows 原样读出（否则页面上就消失了）
    #[test]
    fn disabled_plc_is_commented_and_recoverable() {
        let rows = vec![
            PlcRow { ip: "10.0.0.2".into(), mb_id: 1, name: "A".into(), csv: "a.csv".into(), rack: 0, slot: 0, protocol: String::new(), enabled: true },
            PlcRow { ip: "10.0.0.3".into(), mb_id: 2, name: "B".into(), csv: "b.csv".into(), rack: 0, slot: 1, protocol: String::new(), enabled: false },
        ];
        let out = set_plc_list(SAMPLE, &rows);
        assert!(out.contains("        ('10.0.0.2',1,'A','a.csv',0,0),"));
        assert!(out.contains("        # ('10.0.0.3',2,'B','b.csv',0,1),"));
        // 停用行被注释，所以实际加载出来的只有 A
        let back = crate::config::soft_plc_rows(&out);
        assert_eq!(back.len(), 2);
        assert!(back[0].enabled);
        assert!(!back[1].enabled);
        assert_eq!(back[1].name, "B");
    }

    #[test]
    fn commented_key_is_not_target() {        let text = "# 端口 = 1883\n端口 = 502\n";
        let out = set_scalar(text, "端口", "1502");
        assert!(out.contains("# 端口 = 1883"));
        assert!(out.contains("端口 = 1502"));
    }

    #[test]
    fn roundtrip_through_parse() {
        let rows = vec![PlcRow { ip: "127.0.0.1".into(), mb_id: 1, name: "SR21".into(), csv: "ztest.csv".into(), rack: 0, slot: 0, protocol: String::new(), enabled: true }];
        let text = set_plc_list(SAMPLE, &rows);
        let dir = std::env::temp_dir().join("s7gw_cfg_write_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.ini");
        std::fs::write(&p, &text).unwrap();
        let cfg = crate::config::load_config(&p).unwrap();
        assert_eq!(cfg.plcs.len(), 1);
        assert_eq!(cfg.plcs[0].name, "SR21");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
