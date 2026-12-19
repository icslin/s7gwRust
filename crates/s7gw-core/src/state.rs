//! 采集快照与变化判断。
//!
//! 原版是"一个全局字典 `SNAP7_RD_TMP` + 4 个协议线程各自去读"，靠锁和标志位保证一致。
//! Rust 版改成**不可变快照**：采集任务每轮生成一个新的 [`Snapshot`]，
//! 4 个协议服务（M2~M3）只持有最新快照的 `Arc`，读不到半更新的中间态，也不需要锁。
//!
//! 变化判断（原版 v3.6.2 的"变化下发判断"）也在这里做：`changed[i] == true` 表示该点
//! 本轮相对上一轮发生了变化，IEC104 突发上送、MQTT 变化上报都直接用它。

use crate::codec::Value;

/// 某台 PLC 一轮采集的结果快照
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// PLC 名称
    pub plc: String,
    /// 轮次序号（从 1 开始递增）
    pub seq: u64,
    /// 采集完成时间（Unix 毫秒）
    pub ts_ms: i64,
    /// 本轮是否在线（连接 + 至少一个块读取成功）
    pub online: bool,
    /// 协商到的 PDU 长度（离线时为 0）
    pub pdu_len: usize,
    /// 本轮实际发出的读取请求数（用于观察分片是否异常膨胀）
    pub read_requests: usize,
    /// 点位值，下标与 `PointTable::points` 一一对应；`None` 表示该点本轮失败
    pub values: Vec<Option<Value>>,
    /// 变化标记，与 `values` 等长
    pub changed: Vec<bool>,
    /// 本轮异常摘要（在线=false 时通常有值）
    pub note: Option<String>,
}

impl Snapshot {
    /// 本轮发生变化的点位下标
    pub fn changed_indices(&self) -> Vec<usize> {
        self.changed
            .iter()
            .enumerate()
            .filter_map(|(i, c)| if *c { Some(i) } else { None })
            .collect()
    }

    /// 成功解析的点位数量
    pub fn ok_count(&self) -> usize {
        self.values.iter().filter(|v| v.is_some()).count()
    }
}

/// 对比两轮值，得出变化标记
///
/// 规则：
/// - 上轮为 `None`（首次或上轮失败）→ 视为"变化"，让订阅方拿到初值；
/// - 本轮为 `None`（本轮失败）→ 不算变化，避免失败瞬间把坏值推下去；
/// - 其余按 [`Value::same_as`] 比较。
pub fn diff(prev: &[Option<Value>], cur: &[Option<Value>]) -> Vec<bool> {
    cur.iter()
        .enumerate()
        .map(|(i, now)| match now {
            None => false,
            Some(v) => match prev.get(i).and_then(|p| p.as_ref()) {
                None => true,
                Some(old) => !old.same_as(v),
            },
        })
        .collect()
}

/// 当前 Unix 毫秒时间戳
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
