//! 输出渲染：控制台表格、变化行、JSON。
//!
//! 表格对齐要处理中文宽度（汉字占 2 列），否则 `printf("%-10s")` 会歪。

use s7gw_core::{PointTable, Snapshot, Value};

/// 估算字符串的显示宽度：CJK / 全角字符按 2 列计
fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let cp = c as u32;
            let wide = matches!(cp,
                0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 |
                0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 |
                0xFFE0..=0xFFE6 | 0x20000..=0x3FFFD);
            if wide {
                2
            } else {
                1
            }
        })
        .sum()
}

/// 按显示宽度右侧补空格
fn pad(s: &str, width: usize) -> String {
    let w = display_width(s);
    let mut out = String::from(s);
    for _ in w..width {
        out.push(' ');
    }
    out
}

/// Unix 毫秒 → `HH:MM:SS`
pub fn fmt_time(ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ms).single() {
        Some(t) => t.format("%H:%M:%S").to_string(),
        None => "--:--:--".to_string(),
    }
}

/// 完整点位表（`read` 命令与 `watch --all` 用）
pub fn render_all(table: &PointTable, snap: &Snapshot) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "==== {} ({}) {} 序号{} PDU={} 读请求={} 解析成功={}/{} ====\n",
        table.plc_name,
        table.source.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
        if snap.online { "在线" } else { "离线" },
        snap.seq,
        if snap.pdu_len > 0 { snap.pdu_len.to_string() } else { "-".to_string() },
        snap.read_requests,
        snap.ok_count(),
        table.len()
    ));

    // 异常信息紧贴表头：离线时它是唯一有用的信息，不能压在一堆“读取失败”行下面
    if let Some(note) = &snap.note {
        out.push_str(&format!("异常: {note}\n"));
    }
    if !snap.online {
        // 离线时不逐行打“读取失败”，那是纯噪声；直接给结论
        out.push_str(&format!(
            "（未读到数据，{} 个点位本节跳过；请检查 IP / 机架卡槽 / PUT-GET 权限）\n",
            table.points.iter().filter(|p| p.access.can_read()).count()
        ));
        return out;
    }

    let name_w = table.points.iter().map(|p| display_width(&p.name)).max().unwrap_or(8).max(8);
    let addr_w = table.points.iter().map(|p| display_width(&p.addr.to_string())).max().unwrap_or(10).max(10);

    out.push_str(&format!(
        "{} {} {} {} {}\n",
        pad("名称", name_w + 2),
        pad("类型", 6),
        pad("地址", addr_w + 2),
        pad("权限", 6),
        "值"
    ));
    out.push_str(&"-".repeat(name_w + addr_w + 22));
    out.push('\n');

    for p in &table.points {
        if !p.access.can_read() {
            continue;
        }
        let value = match snap.values.get(p.index).and_then(|v| v.as_ref()) {
            Some(v) => v.display(),
            None => "<读取失败>".to_string(),
        };
        // 本轮有变化就在行尾打个星号，方便肉眼扫
        let mark = if *snap.changed.get(p.index).unwrap_or(&false) {
            " *"
        } else {
            ""
        };
        out.push_str(&format!(
            "{} {} {} {} {}{}\n",
            pad(&p.name, name_w + 2),
            pad(p.dtype.as_str(), 6),
            pad(&p.addr.to_string(), addr_w + 2),
            pad(p.access.label(), 6),
            value,
            mark
        ));
    }
    out
}

/// 只打变化行（`watch` 默认）
pub fn render_changes(table: &PointTable, snap: &Snapshot, prev: &[Option<Value>]) -> Option<String> {
    let mut parts = Vec::new();
    for (i, changed) in snap.changed.iter().enumerate() {
        if !*changed {
            continue;
        }
        let Some(Some(now)) = snap.values.get(i) else {
            continue;
        };
        let p = match table.points.get(i) {
            Some(p) => p,
            None => continue,
        };
        match prev.get(i).and_then(|v| v.as_ref()) {
            Some(old) => parts.push(format!("{}: {}→{}", p.name, old.display(), now.display())),
            None => parts.push(format!("{}: {}", p.name, now.display())),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!(
            "[{}] {}  变化{} 点: {}",
            fmt_time(snap.ts_ms),
            table.plc_name,
            parts.len(),
            parts.join(" | ")
        ))
    }
}

/// 状态行（无变化时也给一条心跳，便于确认采集在跑）
pub fn render_heartbeat(table: &PointTable, snap: &Snapshot) -> String {
    if let Some(note) = &snap.note {
        format!(
            "[{}] {}  离线/异常: {}",
            fmt_time(snap.ts_ms),
            table.plc_name,
            note
        )
    } else {
        format!(
            "[{}] {}  在线 解析 {}/{} 读请求 {} PDU {}",
            fmt_time(snap.ts_ms),
            table.plc_name,
            snap.ok_count(),
            table.len(),
            snap.read_requests,
            snap.pdu_len
        )
    }
}

/// 输出成与原版 WebAPI `/get` 一致的结构：`{"plc1@布尔0": 0, ...}`
pub fn to_json_map(table: &PointTable, snap: &Snapshot) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    for p in &table.points {
        if !p.access.can_read() {
            continue;
        }
        if let Some(Some(v)) = snap.values.get(p.index) {
            map.insert(p.full_name(&table.plc_name), v.to_json());
        }
    }
    map
}
