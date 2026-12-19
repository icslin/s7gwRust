//! 采集任务：连 PLC → 读块 → 解析 → 发一轮结果（`watch` 与 `serve` 共用）。
//!
//! 这里只管"把一轮数据取回来并交出去"，怎么用（打印 / 存进 Gateway）由调用方决定。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use s7gw_core::{diff, now_ms, PointTable, Snapshot, Value};
use s7gw_s7::{S7Client, S7Config};

/// 采集任务 → 消费方的一轮消息
pub struct Cycle {
    /// 本轮快照
    pub snap: Snapshot,
    /// 上一轮的值（`watch` 打印变化用；`serve` 不需要）
    pub prev: Vec<Option<Value>>,
}

/// 采集主循环：连接 → 读块 → 解析 → 发快照 → 周期等待
///
/// - 连接失败不退出，按 `retry`（配置 `重连间隔`）重试，**不随着失败次数缩短**；
/// - 连接类错误立刻断开，等 `retry` 再重连（避免把小型 PLC 的连接资源敲满）；
/// - 在线 → 离线的跳变会打一条 WARN（"断开"要能看见、也要能事后翻到）；
/// - `once = true` 只跑一轮（自测用）。
#[allow(clippy::too_many_arguments)]
pub async fn poller(
    name: String,
    table: Arc<PointTable>,
    s7cfg: S7Config,
    freq: Duration,
    retry: Duration,
    tx: mpsc::Sender<Cycle>,
    mut stop: watch::Receiver<bool>,
    once: bool,
) {
    let mut client = S7Client::new(s7cfg);
    let mut prev: Vec<Option<Value>> = vec![None; table.len()];
    let mut seq = 0u64;
    let mut fail_streak = 0u32;
    // 上一轮是否在线：用来识别"刚掉线"这个跳变，只在那一次打提示，不刷屏
    let mut was_online = false;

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

        if !client.is_connected() {
            match client.connect().await {
                Ok(()) => {
                    info!(
                        "[{name}] 已连接 {} TSAP={:?} PDU={}",
                        client.config().ip,
                        client.tsap_used(),
                        client.pdu_len()
                    );
                }
                Err(e) => {
                    note = Some(format!("连接失败: {e}"));
                }
            }
        }

        if client.is_connected() {
            client.reset_read_requests();
            match client.read_blocks(&table.blocks).await {
                Ok(data) => {
                    let decoded = table.decode_all(&data);
                    for (i, r) in decoded.into_iter().enumerate() {
                        match r {
                            Ok(v) => values[i] = Some(v),
                            Err(e) => warn!("[{name}] 点位 {} 解析失败: {e}", table.points[i].name),
                        }
                    }
                    online = true;
                    fail_streak = 0;
                }
                Err(e) => {
                    note = Some(if e.is_item_error() {
                        format!("{e}（点位配置问题，请检查点表）")
                    } else {
                        format!("读取失败: {e}")
                    });
                    if e.is_connection_error() {
                        client.disconnect().await;
                    }
                }
            }
        }

        if !online {
            fail_streak += 1;
            // 启动时就连不上也要留痕：现场第一反应是翻 run.log 看"到底是 IP 错了还是网断了"
            if fail_streak == 1 {
                warn!(
                    "[{name}] PLC 连接失败（{}），每 {} 秒重试一次",
                    note.as_deref().unwrap_or("未知原因"),
                    retry.as_secs()
                );
            }
        }
        // 在线 → 离线：打一条明确的提示（现场第一时间想知道"什么时候掉的、为什么掉"）
        if was_online && !online {
            warn!(
                "[{name}] PLC 连接断开（{}），{} 秒后重连",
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
            pdu_len: if online { client.pdu_len() } else { 0 },
            read_requests: client.read_requests(),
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

        // 周期等待：
        // - 在线：按采集周期（扣掉本轮耗时，保证节奏均匀）
        // - 离线：等 `重连间隔`（配置项，默认 10 秒），不按次数递增也不缩短，
        //   免得 PLC 还没恢复就被每 1 秒一次的握手敲到连触摸屏都连不上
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
