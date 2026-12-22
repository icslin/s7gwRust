//! 三菱 MC 采集任务与写任务（v0.11.0）。
//!
//! 与 CIP 侧（`cip_task.rs`）结构一一对应：
//!
//! | 环节 | S7 | CIP | MC |
//! |------|----|-----|----|
//! | 一轮读什么 | `PointTable::blocks`（字节区间） | `plan_reads()`（标签元素区间） | `plan_reads()`（软元件字区间） |
//! | 解码 | `decode_all()` | `plan::decode_block()` | `plan::decode_block()` |
//! | 写 | `apply_value()`（Bool 读-改-写） | `write_value()` | `write_value()`（Bool 读-改-写） |
//!
//! MC 的 Bool 为什么也要"读-改-写"：位软元件在 PLC 里是 16 点一个字的位，
//! 3E 帧的字单位写会把**整字**覆盖掉，只写一个 M 点会把同字另外 15 点一起清零。
//! 所以先读回整字、只改目标位、再整字写回——和 S7 处理字节里的位是同一个道理。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use s7gw_core::point::PointDef;
use s7gw_core::{diff, now_ms, DataType, McKind, PointTable, Snapshot, Value, WriteRequest};
use s7gw_mc::{plan_reads, McClient, McConfig, McDataOrder, McError};

use crate::collector::Cycle;

/// 同一条块的同一个错误，多少秒内只报一次（与 CIP 侧保持一致）
///
/// 现场踩过：整片点表地址写错 → 每秒 N 条结束代码错误。真正要看的是第一条。
const ERR_MUTE_SECS: u64 = 300;

/// 同一个 key 的同一句话在 [`ERR_MUTE_SECS`] 内只打一次
fn warn_muted(map: &mut HashMap<String, (String, Instant)>, key: &str, msg: String) {
    let now = Instant::now();
    if let Some((prev, t)) = map.get(key) {
        if *prev == msg && now.duration_since(*t).as_secs() < ERR_MUTE_SECS {
            return;
        }
    }
    warn!("{msg}");
    map.insert(key.to_string(), (msg, now));
}

/// 这条错误是不是"链路坏了、该断开重连"
///
/// 结束代码（`MC 结束代码 0x....`）说明 PLC 答复了，链路是通的，只是这条请求有问题。
fn is_link_err(e: &McError) -> bool {
    e.is_connection()
}

/// MC 采集主循环
///
/// 参数语义与 `cip_task::poller` 完全一致。`pdu_len` 对 MC 没有意义，固定写 0；
/// `read_requests` 记本轮实际发了几条批量读。
#[allow(clippy::too_many_arguments)]
pub async fn poller(
    name: String,
    table: Arc<PointTable>,
    cfg: McConfig,
    max_words: u32,
    freq: Duration,
    retry: Duration,
    tx: mpsc::Sender<Cycle>,
    mut stop: watch::Receiver<bool>,
    once: bool,
) {
    // v0.11.1：字节序方案先取出来（cfg 随后被 move 进 client）
    let order = cfg.order;
    let mut client = McClient::new(cfg);
    let plans = plan_reads(&table.points, max_words);
    let mut prev: Vec<Option<Value>> = vec![None; table.len()];
    let mut seq = 0u64;
    let mut fail_streak = 0u32;
    let mut was_online = false;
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
                Ok(()) => info!(
                    "[{name}] MC 已连接 {}:{}，读取计划 {} 条，字节序 {}",
                    client.config().ip,
                    client.config().port,
                    plans.len(),
                    order.label()
                ),
                Err(e) => note = Some(format!("连接失败: {e}")),
            }
        }

        if client.is_connected() {
            let mut ok_cnt = 0usize;
            let mut replied = false;
            let mut fail_cnt = 0usize;
            let mut first_err: Option<String> = None;

            for plan in &plans {
                requests += 1;
                match client.read_words(plan.kind, plan.start, plan.count).await {
                    Ok(bytes) => {
                        ok_cnt += 1;
                        replied = true;
                        warned.remove(&plan.label());
                        // v0.11.2：位软元件规范应答是"每 16 点 1 字"（请求 N 字就回 N 字 = 2N 字节）。
                        // 个别设备/模拟器会按"每点 1 字"或补齐到更大长度应答，这里提示一次，
                        // 免得现场把"设备应答长度不规范"误判成"布尔读不出来"。
                        if plan.kind.is_bit() && bytes.len() > plan.count as usize * 2 {
                            warn_muted(
                                &mut warned,
                                &format!("len:{}", plan.label()),
                                format!(
                                    "[{name}] {} 应答 {} 字节，规范应为 {} 字节（每 16 点 1 字）；已按前 {} 字节位图解析",
                                    plan.label(),
                                    bytes.len(),
                                    plan.count * 2,
                                    plan.count * 2
                                ),
                            );
                        }
                        s7gw_mc::decode_into(
                            &table.points,
                            plan,
                            &bytes,
                            &mut values,
                            &name,
                            order,
                        );
                    }
                    Err(e) => {
                        fail_cnt += 1;
                        if first_err.is_none() {
                            first_err = Some(format!("读取 {} 失败: {e}", plan.label()));
                        }
                        warn_muted(
                            &mut warned,
                            &plan.label(),
                            format!("[{name}] 读取 {} 失败: {e}", plan.label()),
                        );
                        if is_link_err(&e) {
                            client.disconnect().await;
                            note = Some(format!("链路断开: {e}"));
                            break;
                        }
                        // 结束代码错误：PLC 答复了 → 设备在线
                        replied = true;
                    }
                }
            }

            if ok_cnt > 0 {
                online = true;
                fail_streak = 0;
            } else if replied && fail_cnt > 0 {
                // 连着但所有块都读不到：算在线（值留空），note 写清原因
                online = true;
                fail_streak = 0;
                note = Some(format!(
                    "{fail_cnt}/{requests} 条块读取失败（设备在线，检查软元件代号/编号/权限）: {}",
                    first_err.as_deref().unwrap_or("")
                ));
            }
            if ok_cnt > 0 && fail_cnt > 0 {
                note = Some(format!(
                    "{fail_cnt}/{requests} 条块读取失败（其余正常）: {}",
                    first_err.as_deref().unwrap_or("")
                ));
            }
        }

        if !online {
            fail_streak += 1;
            if fail_streak == 1 {
                warn!(
                    "[{name}] MC 设备连接失败（{}），每 {} 秒重试一次",
                    note.as_deref().unwrap_or("未知原因"),
                    retry.as_secs()
                );
            }
        }
        if was_online && !online {
            warn!(
                "[{name}] MC 设备连接断开（{}），{} 秒后重连",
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

/// 读回一个字（用于 Bool 的读-改-写）
///
/// v0.11.1：
/// - **位软元件**（M/X/Y…）是位图，3E 帧固定"低字节在前"，不跟 `MC字节序` 走；
/// - **字软元件**（D100.3 这种取位）按配置的字节序归一。
async fn read_word(
    client: &mut McClient,
    kind: McKind,
    at: u32,
    order: McDataOrder,
) -> Result<u16, String> {
    let b = client
        .read_words(kind, at, 1)
        .await
        .map_err(|e| e.to_string())?;
    if b.len() < 2 {
        return Err(format!("读取 {}{} 返回 {} 字节（不足 1 字）", kind.label(), at, b.len()));
    }
    if kind.is_bit() {
        return Ok(u16::from_le_bytes([b[0], b[1]]));
    }
    let mut w = [b[0], b[1]];
    s7gw_mc::apply_order(&mut w, order);
    Ok(u16::from_be_bytes(w))
}

/// 把归一后的 u16 转回 PLC 侧的两字节（`apply_order` 是自反的，正反同一套）
fn word_to_wire(w: u16, kind: McKind, order: McDataOrder) -> [u8; 2] {
    if kind.is_bit() {
        // 位图：低字节在前，与 `MC字节序` 无关
        return w.to_le_bytes();
    }
    let mut b = w.to_be_bytes();
    s7gw_mc::apply_order(&mut b, order);
    b
}

/// 按点位写一次，返回"实际写入的值"
///
/// 三条路径：
/// 1. **位软元件 + bool**：读所在整字 → 改位 → 写回整字；
/// 2. **字软元件 + bool**：同上，但位号来自点表（`D100.3`）；
/// 3. **字软元件 + 数值**：按类型编码后整字（或双字）写入。
pub async fn write_value(
    client: &mut McClient,
    point: &PointDef,
    value: Value,
) -> Result<Value, String> {
    let Some(kind) = point.addr.area.mc_kind() else {
        return Err(format!("点位 `{}` 不是 MC 点位", point.name));
    };

    if point.dtype == DataType::Bool {
        let on = value.as_bool();
        // 位软元件：位号就是软元件编号；字软元件：编号 + 点表里的位号
        let (word_addr, bit) = if kind.is_bit() {
            (point.addr.byte / 16 * 16, (point.addr.byte % 16) as u8)
        } else {
            (point.addr.byte, point.addr.bit.unwrap_or(0))
        };
        let order = client.config().order;
        let mut w = read_word(client, kind, word_addr, order).await?;
        if on {
            w |= 1u16 << bit;
        } else {
            w &= !(1u16 << bit);
        }
        client
            .write_words(kind, word_addr, &word_to_wire(w, kind, order))
            .await
            .map_err(|e| e.to_string())?;
        return Ok(Value::Bool(on));
    }

    // core::encode 出的是大端（字内大端、32 位高字在前），写出前按配置换成 PLC 侧字节序。
    // v0.11.1：16 位（Int/Word）也要过一遍——字内小端的现场就靠这一步。
    let mut bytes = s7gw_core::encode(point.dtype, &value)
        .map_err(|e| format!("编码 `{}` 失败: {e}", point.name))?;
    s7gw_mc::apply_order(&mut bytes, client.config().order);
    client
        .write_words(kind, point.addr.byte, &bytes)
        .await
        .map_err(|e| format!("写入 `{}` 失败: {e}", point.name))?;
    Ok(value)
}

/// MC 单写任务（一条连接串行下发，理由同 S7/CIP：一问一答不能并发）
pub async fn writer_loop(
    name: String,
    table: Arc<PointTable>,
    cfg: McConfig,
    mut rx: mpsc::Receiver<WriteRequest>,
    state: Arc<s7gw_core::PlcState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut client = McClient::new(cfg);
    info!("[{name}] MC 写任务已就绪");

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

        // 与 S7/CIP 一致：掉线期间攒的"启动/开阀"不补发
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
                Ok(()) => info!("[{name}] MC 写入前已建立连接"),
                Err(e) => {
                    error!("[{name}] 写入 `{}` 失败：设备连接不上（{e}）", point.name);
                    continue;
                }
            }
        }

        match write_value(&mut client, &point, req.value).await {
            Ok(written) => {
                state.patch_value(point.index, written.clone());
                state.push_write_back(point.index, written.clone());
                info!(
                    target: "write",
                    "[{name}] {point} ｜协议 mc ｜设备 {ip} ｜软元件 {addr} ｜类型 {dtype} ｜值 {value}",
                    point = point.name,
                    ip = client.config().ip,
                    addr = point.addr,
                    dtype = point.dtype.as_str(),
                    value = written.display()
                );
            }
            Err(e) => {
                error!(
                    "[{name}] 写入 {} 失败（MC 设备 {}，软元件 {}）: {e}",
                    point.name,
                    client.config().ip,
                    point.addr
                );
                info!(
                    target: "write",
                    "[{name}] {point} 写入失败 ｜协议 mc ｜设备 {ip} ｜软元件 {addr} ｜类型 {dtype} ｜原因 {e}",
                    point = point.name,
                    ip = client.config().ip,
                    addr = point.addr,
                    dtype = point.dtype.as_str()
                );
                // 写失败通常意味着连接已坏，断开让下次重建
                client.disconnect().await;
            }
        }
    }

    client.disconnect().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_code_is_service_error_not_link_error() {
        // 结束代码：PLC 答复了，链路通，不该断链
        let e = McError::EndCode {
            code: 0xC055,
            text: "软元件编号超出范围",
        };
        assert!(!is_link_err(&e));
        // 未连接 / 超时：该断链重连
        assert!(is_link_err(&McError::NotConnected));
        assert!(is_link_err(&McError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "x"
        ))));
    }
}
