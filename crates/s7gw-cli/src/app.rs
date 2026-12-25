//! 应用装配层：把 config.ini + 点位表 CSV 装配成可直接采集的运行时对象。

use std::path::Path;
use std::time::Duration;

use s7gw_cip::CipConfig;
use s7gw_core::{parse_value, Access, AppConfig, DataType, PlcConfig, PointTable, Value};
use s7gw_mc::{McConfig, McDataOrder};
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

/// 由 PLC 配置生成 CIP 连接参数（v0.10.0）
///
/// CIP 侧沿用元组里的「机架/卡槽」两列，但含义变成 EtherNet/IP 的背板路由：
/// - `机架` = 背板端口号（ControlLogix 背板是 1）
/// - `卡槽` = CPU 所在槽号
/// - 两列都填 0 = **直连**（CompactLogix 这类 CPU 自带网口，不包 Unconnected Send）
///
/// 这样现场既有配置一个字段都不用改：S7 的 `(0,0)` 正好也是 CIP 最常见的直连写法。
pub fn cip_config(cfg: &PlcConfig) -> CipConfig {
    let mut c = CipConfig::new(cfg.ip.clone());
    if cfg.rack != 0 || cfg.slot != 0 {
        // 端口号 0 没有意义，用户只填了槽号时按背板端口 1 处理
        c.route = Some((cfg.rack.max(1), cfg.slot));
    }
    c.connect_timeout = Duration::from_secs(5);
    c.io_timeout = Duration::from_secs(3);
    c
}

/// 由 PLC 配置生成 MC 连接参数（v0.11.0）
///
/// - IP 字段可以写成 `192.168.1.10:5562`（FX5U 这类默认端口不是 5007 的机型）；
/// - 「机架/卡槽」两列在 MC 下的含义变成 3E 帧头里的**网络号 / 站号**：
///   `机架` = 网络号（0 = 本站网络）、`卡槽` = 请求目标站号（0 = 本站）。
///   两列都填 0（现场绝大多数）就是"直连本机 CPU"，与 S7 的默认写法完全一致；
/// - `MC端口`（config.ini 可选）给一个全局默认端口，IP 里写了端口则以 IP 为准。
pub fn mc_config(cfg: &PlcConfig, default_port: Option<u16>, order: McDataOrder) -> McConfig {
    let mut c = McConfig::new(cfg.ip.clone());
    // 只有 IP 里没显式写端口时，才用 config.ini 的全局默认值
    if !cfg.ip.trim().contains(':') {
        if let Some(p) = default_port.filter(|p| *p != 0) {
            c.port = p;
        }
    }
    c.header.network = cfg.rack;
    c.header.station = cfg.slot;
    c.connect_timeout = Duration::from_secs(5);
    c.io_timeout = Duration::from_secs(3);
    // v0.11.1：数据区字节序（全局键 `MC字节序`，默认 le）
    c.order = order;
    c
}

/// 解析全局键 `MC字节序`（v0.11.1）
///
/// 取值 `le`（默认）/ `le-hi` / `be` / `be-hi`；写错时给一条告警并退回默认，
/// 不让一个拼写错误把整机挡住（现场最怕"改了配置起不来"）。
pub fn mc_order(cfg: &AppConfig) -> McDataOrder {
    let Some(raw) = cfg.get("MC字节序") else {
        return McDataOrder::default();
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return McDataOrder::default();
    }
    match McDataOrder::parse(raw) {
        Some(o) => o,
        None => {
            tracing::warn!(
                "配置 `MC字节序 = {raw}` 无法识别（可选 le / le-hi / be / be-hi），按默认 le 处理"
            );
            McDataOrder::default()
        }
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
        // 按协议选解析器：CIP 点表把「起始位置」当数组下标、第 8/9 列是标签名/对象寻址；
        // MC 点表把「DB块地址」当软元件代号、「起始位置」当软元件编号（v0.11.0）
        let mut table = if plc.protocol.is_mc() {
            PointTable::from_csv_mc(&plc.name, plc.mb_id, &plc.csv)
                .map_err(|e| format!("MC 设备 `{}` 点位表解析失败: {e}", plc.name))?
        } else if plc.protocol.is_cip() {
            PointTable::from_csv_cip(&plc.name, plc.mb_id, &plc.csv)
                .map_err(|e| format!("CIP 设备 `{}` 点位表解析失败: {e}", plc.name))?
        } else {
            PointTable::from_csv(&plc.name, plc.mb_id, &plc.csv)
                .map_err(|e| format!("PLC `{}` 点位表解析失败: {e}", plc.name))?
        };
        if block_limit > 0 && !plc.protocol.is_cip() && !plc.protocol.is_mc() {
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

/// 设备ID 兜底（v0.11.3）：留空或填 `default` → `<主机名>-<随机6位>`，并写回 config.ini
///
/// 为什么必须固定下来：设备ID 是 MQTT 主题 `<订阅主题>/<设备ID>/cmd|resp|state` 的一段。
/// 如果每次启动重新随机，远程操作台里这台设备就会"换名字"，而旧主题下还留着
/// retained 的心跳（表现为一台永远在线、怎么都删不掉的幽灵设备）。
/// 所以第一次生成后立刻落盘，之后每次启动读到的都是同一串。
///
/// 写回失败（配置文件只读 / 目录没权限）不致命：本次运行继续用内存里的值，
/// 只提示一句"下次启动会变，建议手工填"——不能因为配置文件写不了就起不来。
pub fn ensure_device_id(cfg: &mut AppConfig) {
    let cur = cfg
        .get("设备ID")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if !cur.is_empty() && !cur.eq_ignore_ascii_case("default") {
        return;
    }
    // 随机串在 s7gw-mqtt 里（同一套 sanitize 规则，避免主题里出现 / + # 空格）
    let id = s7gw_mqtt::auto_device_id();
    match s7gw_core::save_config(&cfg.path, &[("设备ID".to_string(), id.clone())], None) {
        Ok(()) => {
            tracing::info!("设备ID 未配置，已生成并写回 config.ini：{id}（主题里就用这个名字）");
        }
        Err(e) => {
            tracing::warn!(
                "设备ID 未配置，本次使用 {id}，但写回 config.ini 失败（{e}）；\
                 下次启动会换成新的，建议在 config.ini 里手工填死 `设备ID`"
            );
        }
    }
    // 同步内存：MQTT 构建时读的是 cfg.raw，不能只写文件不回写内存
    match cfg.raw.iter_mut().find(|(k, _)| k == "设备ID") {
        Some(slot) => slot.1 = id,
        None => cfg.raw.push(("设备ID".to_string(), id)),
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
        // CIP 点位没有"位号"概念（BOOL 是独立标签）；
        // MC 的位软元件（M/X/Y/B/L/S/SM）本身就是"一个点"，也没有位号
        let mc_bit = p.addr.area.mc_kind().map_or(false, |k| k.is_bit());
        if p.cip.is_none() && !mc_bit && p.dtype == DataType::Bool && p.addr.bit.is_none() {
            // MC 的位号范围是 0~15（一个字 16 位），提示文案要跟协议对上
            let hint = if p.addr.area.mc_kind().is_some() {
                "按位 0 处理（MC 一个字 16 位，位号 0~15，写成 `100.3` 这种）"
            } else {
                "按位 0 处理"
            };
            warns.push(format!("bool 点位 `{}` 未指定位号，{hint}", p.name));
        }
    }
    warns
}
