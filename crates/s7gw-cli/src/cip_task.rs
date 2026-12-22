//! CIP 采集任务与写任务（v0.10.0）。
//!
//! 与 S7 侧（`collector.rs` + `main.rs::writer_loop`）一一对应，只是协议换成 EtherNet/IP：
//!
//! | 环节 | S7 | CIP |
//! |------|----|-----|
//! | 一轮读什么 | `PointTable::blocks`（合并的字节区间） | `plan_reads()`（按标签合并的元素区间） |
//! | 解码 | `PointTable::decode_all()` | `plan::decode_block()`（按设备回复的类型码） |
//! | 写 | `app::apply_value()`（Bool 读-改-写） | `write_value()`（标签写 / 属性写，Bool 不需要读-改-写） |
//!
//! 为什么 CIP 的 Bool 不需要"读-改-写"：S7 的位藏在字节里，CIP 的 BOOL 是独立标签，
//! 写一个 BOOL 只影响它自己。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use s7gw_cip::{plan_reads, CipClient, CipConfig, TagRead};
use s7gw_core::point::PointDef;
use s7gw_core::{diff, now_ms, PointTable, Snapshot, Value, WriteRequest};

use crate::collector::Cycle;

/// 同一个标签的同一个错误，多少秒内只报一次（v0.10.3）
///
/// 现场踩过：9 个标签全被改名 → 每秒 9 条 WARN 无限刷。真正要看的是"第一个"，
/// 而不是同一句话第 9000 次。
const ERR_MUTE_SECS: u64 = 300;

/// 是否为"链路坏了、该断开重连"的错误（v0.10.3）
///
/// 反过来说：**不含这些关键词的错误（CIP 状态 0x04/0x05 等）说明设备答复了**，
/// 链路是通的，只是这条指令/这个标签名有问题——不该把整台设备判成掉线。
fn is_link_err(e: &str) -> bool {
    e.contains("网络错误")
        || e.contains("未连接")
        || e.contains("封装层状态")
        || e.contains("报文异常")
}

/// 同一个 key 的同一句话在 [`ERR_MUTE_SECS`] 内只打一次
fn warn_muted(
    map: &mut HashMap<String, (String, Instant)>,
    key: &str,
    msg: String,
) {
    let now = Instant::now();
    if let Some((prev, t)) = map.get(key) {
        if *prev == msg && now.duration_since(*t).as_secs() < ERR_MUTE_SECS {
            return;
        }
    }
    warn!("{msg}");
    map.insert(key.to_string(), (msg, now));
}

/// 把一次读取结果按计划拆给各点位
fn decode_read(
    table: &PointTable,
    plan: &TagRead,
    code: u16,
    bytes: &[u8],
    values: &mut [Option<Value>],
) {
    for (i, r) in s7gw_cip::decode_block(&table.points, plan, code, bytes) {
        match r {
            Ok(v) => values[i] = Some(v),
            Err(e) => warn!("[{}] 点位 {} 解析失败: {e}", table.plc_name, table.points[i].name),
        }
    }
}

/// 一条读取计划在设备上取数（标签 or 对象属性）
async fn execute(
    client: &mut CipClient,
    plan: &TagRead,
) -> Result<(u16, Vec<u8>), String> {
    match plan.object {
        Some((c, i, a)) => {
            let data = client
                .read_attribute(c, i, a)
                .await
                .map_err(|e| e.to_string())?;
            // 对象属性没有"类型码"，用点表配置的类型当类型码（元素大小一致）
            Ok((0, data))
        }
        None => client
            .read_tag(&plan.tag, plan.start, plan.count.min(u16::MAX as u32) as u16)
            .await
            .map_err(|e| e.to_string()),
    }
}

/// CIP 采集主循环
///
/// 参数语义与 `collector::poller` 完全一致（连接失败按 `retry` 重试、在线↔离线跳变各打一条）。
/// `pdu_len` 字段对 CIP 没有意义，这里固定写 0；`read_requests` 记本轮实际发了几条标签读取。
#[allow(clippy::too_many_arguments)]
pub async fn poller(
    name: String,
    table: Arc<PointTable>,
    cfg: CipConfig,
    max_elements: u32,
    freq: Duration,
    retry: Duration,
    tx: mpsc::Sender<Cycle>,
    mut stop: watch::Receiver<bool>,
    once: bool,
) {
    let mut client = CipClient::new(cfg);
    let plans = plan_reads(&table.points, max_elements);
    let mut prev: Vec<Option<Value>> = vec![None; table.len()];
    let mut seq = 0u64;
    let mut fail_streak = 0u32;
    let mut was_online = false;
    // v0.10.3：标签名 → (上次错误, 打印时刻)，用于"同错 5 分钟只报一次"
    let mut warned: HashMap<String, (String, Instant)> = HashMap::new();

    loop {
        if *stop.borrow() {
            client.disconnect().await;
            return;
        }
        let started = Instant::now();
        seq += 1;

        let mut note: Option<String> = None;
        let mut online = false;
        let mut values: Vec<Option<Value>> = vec![None; table.len()];
        let mut requests = 0usize;

        if !client.is_connected() {
            match client.connect().await {
                Ok(()) => {
                    // 路由信息一并打出来：现场"连得上但读不到任何标签"十有八九是没配背板
                    let route = match client.config().route {
                        Some((p, s)) => format!("背板路由 端口{p} 槽{s}"),
                        None => "直连（无背板路由）".to_string(),
                    };
                    info!(
                        "[{name}] CIP 已连接 {}:{}，{route}，读取计划 {} 条",
                        client.config().ip,
                        client.config().port,
                        plans.len()
                    )
                }
                Err(e) => note = Some(format!("连接失败: {e}")),
            }
        }

        if client.is_connected() {
            let mut ok_any = false;
            // v0.10.3：只要设备**答复**过（哪怕是 CIP 状态错误），链路就是通的
            let mut replied = false;
            let mut fail_cnt = 0usize;
            let mut first_err: Option<String> = None;
            for plan in &plans {
                requests += 1;
                match execute(&mut client, plan).await {
                    Ok((code, bytes)) => {
                        ok_any = true;
                        replied = true;
                        // 这条恢复正常了：清掉它的静默记录，下次再坏能立刻看到
                        warned.remove(&plan.label());
                        if plan.object.is_some() {
                            // 对象属性：按点表类型解码，长度不足按 0 字节处理（由 decode 报错）
                            let p = &table.points[plan.points[0]];
                            let n = p.dtype.size() as usize;
                            let mut buf = bytes.clone();
                            buf.resize(n, 0);
                            match s7gw_cip::types::decode_value(
                                s7gw_cip::types::code_of(p.dtype),
                                &buf,
                                p.dtype,
                            ) {
                                Ok(v) => values[p.index] = Some(v),
                                Err(e) => warn!("[{name}] 点位 {} 解析失败: {e}", p.name),
                            }
                        } else {
                            decode_read(&table, plan, code, &bytes, &mut values);
                        }
                    }
                    Err(e) => {
                        // 单条失败不影响其它标签：现场最常见就是某几个标签被改名/删掉了
                        fail_cnt += 1;
                        if first_err.is_none() {
                            first_err = Some(format!("读取 {} 失败: {e}", plan.label()));
                        }
                        // v0.10.3：同一标签同一错误 5 分钟只报一次，否则 9 点全错时每秒 9 条
                        warn_muted(
                            &mut warned,
                            &plan.label(),
                            format!("[{name}] 读取 {} 失败: {e}", plan.label()),
                        );
                        if is_link_err(&e) {
                            // 链路类错误：断开重连，这一轮剩下的不用再试
                            client.disconnect().await;
                            note = Some(format!("链路断开: {e}"));
                            break;
                        }
                        // 服务类错误（0x04 标签名写错、0x05 目标不存在…）：
                        // 设备答复了 = 在线，绝不能因为标签名错就把整台设备踢下线
                        replied = true;
                    }
                }
            }
            if ok_any {
                online = true;
                fail_streak = 0;
            } else if replied && fail_cnt > 0 {
                // 连着但所有点位都读不到：算在线（值留空），note 里写清原因供页面显示
                online = true;
                fail_streak = 0;
                note = Some(format!(
                    "{fail_cnt}/{requests} 条点位读取失败（设备在线，检查标签名/点表）: {}",
                    first_err.as_deref().unwrap_or("")
                ));
            }
        }

        if !online {
            fail_streak += 1;
            if fail_streak == 1 {
                warn!(
                    "[{name}] CIP 设备连接失败（{}），每 {} 秒重试一次",
                    note.as_deref().unwrap_or("未知原因"),
                    retry.as_secs()
                );
            }
        }
        if was_online && !online {
            warn!(
                "[{name}] CIP 设备连接断开（{}），{} 秒后重连",
                note.as_deref().unwrap_or("未知原因"),
                retry.as_secs()
            );
        }
        was_online = online;

        let changed = diff(&prev, &values);
        let snap = Snapshot {
            plc: name.clone(),
            seq,
            ts_ms: now_ms(),
            online,
            pdu_len: 0,
            read_requests: requests,
            values: values.clone(),
            changed,
            note,
        };
        let cycle = Cycle {
            snap,
            prev: std::mem::replace(&mut prev, values),
        };
        if tx.send(cycle).await.is_err() {
            client.disconnect().await;
            return;
        }
        if once {
            client.disconnect().await;
            return;
        }

        let wait = if fail_streak > 0 {
            retry.max(freq)
        } else {
            freq.saturating_sub(started.elapsed())
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stop.changed() => {
                client.disconnect().await;
                return;
            }
        }
    }
}

/// 按点位写一次（标签 or 对象属性），返回"实际写入的值"
pub async fn write_value(
    client: &mut CipClient,
    point: &PointDef,
    value: Value,
) -> Result<Value, String> {
    let Some(target) = &point.cip else {
        return Err(format!("点位 `{}` 不是 CIP 点位", point.name));
    };
    match target.object {
        Some((c, i, a)) => {
            // v0.10.2：对象属性同样要小端（以前直接用 core::encode 的大端字节写进去，
            // 设备收到的值是字节反转后的，等于写坏数据）
            let bytes = s7gw_cip::types::encode_value(point.dtype, &value)
                .map(|(_, b)| b)
                .map_err(|e| format!("编码 `{}` 失败: {e}", point.name))?;
            client
                .write_attribute(c, i, a, &bytes)
                .await
                .map_err(|e| e.to_string())?;
            Ok(value)
        }
        None => {
            client
                .write_tag(&target.tag, target.index, point.dtype, &value)
                .await
                .map_err(|e| e.to_string())?;
            Ok(value)
        }
    }
}

/// CIP 单写任务（一条连接串行下发，理由同 S7：一问一答不能并发）
pub async fn writer_loop(
    name: String,
    table: Arc<PointTable>,
    cfg: CipConfig,
    mut rx: mpsc::Receiver<WriteRequest>,
    state: Arc<s7gw_core::PlcState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut client = CipClient::new(cfg);
    info!("[{name}] CIP 写任务已就绪");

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

        // 与 S7 一致：掉线期间攒的"启动/开阀"不补发
        if req.at.elapsed() > crate::WRITE_STALE {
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
                Ok(()) => info!("[{name}] CIP 写入前已建立会话"),
                Err(e) => {
                    error!("[{name}] 写入 `{}` 失败：设备连接不上（{e}）", point.name);
                    continue;
                }
            }
        }

        let target = point
            .cip
            .as_ref()
            .map(|t| t.label())
            .unwrap_or_else(|| "-".to_string());
        match write_value(&mut client, &point, req.value).await {
            Ok(written) => {
                state.patch_value(point.index, written.clone());
                state.push_write_back(point.index, written.clone());
                // write.log：协议字段是 v0.10.0 新增的，CIP 设备的"区域"其实是标签
                info!(
                    target: "write",
                    "[{name}] {point} ｜协议 cip ｜设备 {ip} ｜标签 {target} ｜类型 {dtype} ｜值 {value}",
                    point = point.name,
                    ip = client.config().ip,
                    dtype = point.dtype.as_str(),
                    value = written.display()
                );
            }
            Err(e) => {
                error!(
                    "[{name}] 写入 {} 失败（CIP 设备 {}，标签 {}）: {e}",
                    point.name,
                    client.config().ip,
                    target
                );
                info!(
                    target: "write",
                    "[{name}] {point} 写入失败 ｜协议 cip ｜设备 {ip} ｜标签 {target} ｜类型 {dtype} ｜原因 {e}",
                    point = point.name,
                    ip = client.config().ip,
                    dtype = point.dtype.as_str()
                );
                // 写失败通常意味着会话已坏（设备侧超时回收），断开让下次重新注册
                client.disconnect().await;
            }
        }
    }

    client.disconnect().await;
}

/// 浏览设备标签（PLC 设备用；`s7gw cip-tags` 命令与启动诊断共用）
pub async fn browse(cfg: CipConfig) -> Result<Vec<s7gw_cip::TagInfo>, String> {
    let mut client = CipClient::new(cfg);
    client.connect().await.map_err(|e| e.to_string())?;
    let r = client.list_tags().await.map_err(|e| e.to_string());
    client.disconnect().await;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_error_vs_service_error() {
        // v0.10.3：只有链路类错误才该断开重连
        assert!(is_link_err("网络错误: Connection reset by peer"));
        assert!(is_link_err("未连接（尚未建立 EtherNet/IP 会话）"));
        assert!(is_link_err("封装层状态 0x00000064（会话句柄无效）"));
        assert!(is_link_err("报文异常: 长度不符"));
        // CIP 状态类（0x04 标签名错、0x05 目标不存在）设备是答复了的 → 不是链路问题
        assert!(!is_link_err(
            "CIP 状态 0x04（路径段错误（标签名写错／大小写不符／未加 Program: 作用域／标签未开放外部访问））"
        ));
        assert!(!is_link_err("CIP 状态 0x05（路径目标不存在）"));
        assert!(!is_link_err("CIP 扩展状态 0x2107（标签不存在）"));
    }

    #[test]
    fn warn_muted_suppresses_same_sentence_only() {
        let mut map = HashMap::new();
        warn_muted(&mut map, "run_status", "读取 run_status 失败: 0x04".to_string());
        assert_eq!(map.len(), 1);
        // 同一标签同一句话：记一次，不再重复入队（实际打印已由 tracing 输出，这里看状态）
        warn_muted(&mut map, "run_status", "读取 run_status 失败: 0x04".to_string());
        assert_eq!(map.len(), 1);
        // 错误换了内容：必须立刻重新记录（换成新错误）
        warn_muted(&mut map, "run_status", "读取 run_status 失败: 网络错误".to_string());
        assert!(map.get("run_status").unwrap().0.contains("网络错误"));
    }
}
