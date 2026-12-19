//! 应用装配层：把 config.ini + 点位表 CSV 装配成可直接采集的运行时对象。

use std::path::Path;
use std::time::Duration;

use s7gw_core::{parse_value, Access, AppConfig, DataType, PlcConfig, PointTable, Value};
use s7gw_s7::{S7Client, S7Config};

/// 一台 PLC 的运行时装配结果
pub struct LoadedPlc {
    /// 连接参数
    pub cfg: PlcConfig,
    /// 点位表
    pub table: PointTable,
}

impl LoadedPlc {
    /// 生成 S7 连接配置（沿用 config.ini 的机架/卡槽，超时与 trace 走命令行）
    pub fn s7_config(&self, trace: bool) -> S7Config {
        s7_config(&self.cfg, trace)
    }
}

/// 由 PLC 配置生成 S7 连接参数（超时值集中在这里，便于统一调）
pub fn s7_config(cfg: &PlcConfig, trace: bool) -> S7Config {
    S7Config {
        ip: cfg.ip.clone(),
        port: s7gw_core::consts::S7_PORT,
        rack: cfg.rack,
        slot: cfg.slot,
        connect_timeout: Duration::from_secs(5),
        io_timeout: Duration::from_secs(3),
        trace,
        requested_pdu: 960,
    }
}

/// 装载所有（或用 --plc 指定的）PLC 的点位表
pub fn load_tables(config: &AppConfig, only: Option<&str>) -> Result<Vec<LoadedPlc>, String> {
    let selected = config.select(only).map_err(|e| e.to_string())?;
    // v0.8.9：`读取块大小`（字节，0/空 = 不限）——同一区域按它贪心切块，
    // 稀疏点表就不会因为"最小~最大"跨度过大而白读中间一大段。
    let block_limit = config
        .get("读取块大小")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let mut out = Vec::with_capacity(selected.len());
    for plc in selected {
        if !Path::new(&plc.csv).exists() {
            return Err(format!(
                "PLC `{}` 的点位表不存在: {}（相对路径按 config.ini 所在目录解析）",
                plc.name,
                plc.csv.display()
            ));
        }
        let mut table = PointTable::from_csv(&plc.name, plc.mb_id, &plc.csv)
            .map_err(|e| format!("PLC `{}` 点位表解析失败: {e}", plc.name))?;
        if block_limit > 0 {
            table.set_block_limit(block_limit);
        }
        out.push(LoadedPlc {
            cfg: plc.clone(),
            table,
        });
    }
    Ok(out)
}

/// 一次写操作的结果
pub struct WriteOutcome {
    /// 完整点位名 `plc1@布尔0`
    pub full_name: String,
    /// 数据类型
    pub dtype: DataType,
    /// 写入前的值（Bool 会读回原字节，其它类型不读，故为 None）
    pub old: Option<Value>,
    /// 写入后的值
    pub new: Value,
}

/// 解析 `plc1@布尔0=1` 形式的赋值
fn split_assignment(raw: &str) -> Option<(Option<String>, String, String)> {
    let (target, value) = raw.split_once('=')?;
    let target = target.trim();
    let value = value.trim().to_string();
    if target.is_empty() {
        return None;
    }
    match target.split_once('@') {
        Some((plc, name)) => Some((Some(plc.trim().to_string()), name.trim().to_string(), value)),
        None => Some((None, target.to_string(), value)),
    }
}

/// 写入计划（不连 PLC 就能算出来）
pub struct WritePlan {
    /// 点位全名 `plc@点位`
    pub full_name: String,
    /// 目标点位（克隆一份，避免借用冲突）
    pub point: s7gw_core::PointDef,
    /// 要写入的值
    pub value: Value,
}

/// 只做校验与解析，不碰 PLC（`--dry-run` 与真正写入共用这段逻辑）
pub fn plan_write(
    table: &PointTable,
    assignment: &str,
    default_plc: Option<&str>,
) -> Result<WritePlan, String> {
    let (plc, name, value_text) = split_assignment(assignment)
        .ok_or_else(|| format!("赋值格式应为 `plc@点位=值`，实际: {assignment}"))?;

    if let (Some(p), Some(d)) = (plc.as_deref(), default_plc) {
        if p != d {
            return Err(format!("赋值里的 PLC `{p}` 与 --plc `{d}` 不一致"));
        }
    }
    let plc_name = plc
        .or_else(|| default_plc.map(|s| s.to_string()))
        .unwrap_or_else(|| table.plc_name.clone());
    if plc_name != table.plc_name {
        return Err(format!(
            "点位表属于 `{}`，与赋值中的 `{plc_name}` 不一致",
            table.plc_name
        ));
    }

    let point = table
        .point(&name)
        .ok_or_else(|| format!("点位表中不存在点位 `{name}`"))?;

    if !point.access.can_write() {
        return Err(format!(
            "点位 `{name}` 权限为「{}」，不允许写入",
            point.access.label()
        ));
    }
    if point.addr.area == s7gw_core::Area::Input {
        return Err(format!("点位 `{name}` 位于 I 区（输入区），PLC 会持续刷新，无法写入"));
    }

    let value = parse_value(point.dtype, &value_text)
        .map_err(|e| format!("点位 `{name}` 的值 `{value_text}` 非法: {e}"))?;

    Ok(WritePlan {
        full_name: point.full_name(&table.plc_name),
        point: point.clone(),
        value,
    })
}

/// 执行一次写操作
///
/// ## Bool 的写入为什么要"读-改-写"
///
/// S7 没有"只写某一位"的简单路径（虽然协议支持 BIT 传输，但不同 CPU 支持程度不一致）。
/// 原版做法：先读该字节 → 改位 → 整字节写回。这里保持同样语义，但**从 PLC 现读**而不是
/// 用缓存值，避免缓存滞后把同一字节里的其它位写坏。
pub async fn apply_write(
    client: &mut S7Client,
    table: &PointTable,
    assignment: &str,
    default_plc: Option<&str>,
) -> Result<WriteOutcome, String> {
    let plan = plan_write(table, assignment, default_plc)?;
    let new = apply_value(client, &plan.point, plan.value).await?;
    Ok(WriteOutcome {
        full_name: plan.full_name,
        dtype: plan.point.dtype,
        old: None,
        new,
    })
}

/// 按已知点位与值下发一次写（M2 起协议服务统一走这里）
///
/// 与 [`apply_write`] 的区别：不再解析 `plc@点位=值` 字符串，也不做权限判断
/// （权限在 [`s7gw_core::PlcState::write_point`] 里已经拦过一遍）。
/// 返回值是**真正写进去的值**，Bool 场景用于把实际写入的位告诉调用方。
pub async fn apply_value(
    client: &mut S7Client,
    point: &s7gw_core::PointDef,
    value: s7gw_core::Value,
) -> Result<s7gw_core::Value, String> {
    let name = &point.name;
    match point.dtype {
        DataType::Bool => {
            let bit = point.addr.bit.unwrap_or(0);
            // 1) 读原字节
            let mut cur = client
                .read_area(point.addr.area, point.addr.byte, 1)
                .await
                .map_err(|e| format!("读取 `{name}` 所在字节失败: {e}"))?;
            if cur.is_empty() {
                return Err(format!("读取 `{name}` 所在字节返回空数据"));
            }
            // 2) 改位
            cur[0] = s7gw_core::set_bit(cur[0], bit, value.as_bool());
            // 3) 写回整字节
            client
                .write_area(point.addr.area, point.addr.byte, &cur)
                .await
                .map_err(|e| format!("写入 `{name}` 失败: {e}"))?;
            Ok(Value::Bool(value.as_bool()))
        }
        _ => {
            let bytes =
                s7gw_core::encode(point.dtype, &value).map_err(|e| format!("编码 `{name}` 失败: {e}"))?;
            client
                .write_area(point.addr.area, point.addr.byte, &bytes)
                .await
                .map_err(|e| format!("写入 `{name}` 失败: {e}"))?;
            Ok(value)
        }
    }
}

/// 校验权限配置是否自相矛盾（只写点位无法用于上报，提前提示）
pub fn lint_table(table: &PointTable) -> Vec<String> {
    let mut warns = Vec::new();
    let write_only: Vec<&str> = table
        .points
        .iter()
        .filter(|p| p.access == Access::WriteOnly)
        .map(|p| p.name.as_str())
        .collect();
    if !write_only.is_empty() {
        warns.push(format!(
            "有 {} 个「只写」点位，它们不会出现在 read/watch 输出中: {}",
            write_only.len(),
            write_only.join(", ")
        ));
    }
    for p in &table.points {
        if p.dtype == DataType::Bool && p.addr.bit.is_none() {
            warns.push(format!("bool 点位 `{}` 未指定位号，按位 0 处理", p.name));
        }
    }
    warns
}
