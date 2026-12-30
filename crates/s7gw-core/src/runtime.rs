//! 多协议共享运行态（M2）。
//!
//! ## 为什么需要这一层
//!
//! M1 时每条命令各干各的：读一次、打完就退出。M2 起是**一个进程里同时跑 4 件事**：
//! 采集线程持续刷 PLC、Modbus 从站被上位机轮询、MQTT 定时上报、WebAPI 被浏览器点。
//! 它们必须看到**同一份数据**，且不能互相阻塞。
//!
//! 做法：
//! - **读**：每轮采集生成不可变 [`Snapshot`]，用 `Arc` 换进 `RwLock`；所有服务只拿到 `Arc` 的拷贝，
//!   读的是完整一致的一轮结果，不存在"读到半更新的中间态"，也不持有锁去做 IO。
//! - **写**：所有服务都只能通过 [`PlcState::write_point`] 提交，由 CLI 里的**单写任务**串行下发。
//!   一个 S7 连接只允许一个任务持有（协议是一问一答，两个任务同时写会把应答张冠李戴），
//!   所以写必须排队，这是硬约束，不是设计偏好。
//!
//! 本层不依赖 tokio：写出口是 [`WriteSink`] trait，由 CLI 用 tokio 通道实现。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use crate::codec::Value;
use crate::mbmap::MbMap;
use crate::point::PointTable;
use crate::state::{now_ms, Snapshot};

/// 一次写请求
#[derive(Debug, Clone)]
pub struct WriteRequest {
    /// PLC 名称
    pub plc: String,
    /// 点位名称（不含 `plc@` 前缀）
    pub point: String,
    /// 目标值
    pub value: Value,
    /// 进入队列的时刻（v0.8.3）
    ///
    /// PLC 长时间离线时队列里会攒一批指令；恢复后把这些"半小时前的启动/开阀"
    /// 补发下去是危险动作。单写任务据此丢弃过期指令（见 `writer_loop`）。
    pub at: std::time::Instant,
}

impl WriteRequest {
    /// 常规构造：时间戳取当下
    pub fn new(plc: impl Into<String>, point: impl Into<String>, value: Value) -> Self {
        Self {
            plc: plc.into(),
            point: point.into(),
            value,
            at: std::time::Instant::now(),
        }
    }
}

/// 写请求出口（由 CLI 实现：塞进 tokio 通道，交给单写任务）
pub trait WriteSink: Send + Sync {
    /// 提交一个写请求；队列满或已关闭时返回错误文本
    fn submit(&self, req: WriteRequest) -> Result<(), String>;
}

/// 一台 PLC 的共享运行态
pub struct PlcState {
    table: Arc<PointTable>,
    mb: MbMap,
    snap: RwLock<Arc<Snapshot>>,
    sink: Arc<dyn WriteSink>,
    /// 写入成功、等待上送的点位：`(点位下标, PLC 实际写入的值)`
    ///
    /// 现场痛点（v0.9.2）：组态/上位机发下去一条写指令，MQTT 侧可能**一帧都没有**——
    /// 定时全量模式下要等下一周期，变化上报模式下新值恰好等于旧值时永远不发，
    /// 于是"到底写进去没有"只能跑现场看。这里在写成功后记一笔，MQTT 发布循环下一拍
    /// 就单独发一帧只含被写的点；同一次批量写入的多个点会被打包进同一帧。
    write_back: Mutex<Vec<(usize, Value)>>,
}

/// 待上送写回的队列上限
///
/// MQTT 没连上时没人来取，队列会一直涨。256 条已经远超"一次批量写"的量，
/// 超了就丢最旧的——写回只是回执，丢了不影响 PLC 里的值。
const WRITE_BACK_MAX: usize = 256;

impl PlcState {
    /// 构造（初始快照为"离线、全 None"）
    pub fn new(table: Arc<PointTable>, sink: Arc<dyn WriteSink>) -> Self {
        let mb = MbMap::build(&table);
        let snap = Arc::new(Snapshot {
            plc: table.plc_name.clone(),
            seq: 0,
            ts_ms: now_ms(),
            online: false,
            pdu_len: 0,
            read_requests: 0,
            values: vec![None; table.len()],
            changed: vec![false; table.len()],
            note: Some("尚未开始采集".to_string()),
        });
        Self {
            table,
            mb,
            snap: RwLock::new(snap),
            sink,
            write_back: Mutex::new(Vec::new()),
        }
    }

    /// 点位表
    pub fn table(&self) -> &Arc<PointTable> {
        &self.table
    }

    /// Modbus 地址映射
    pub fn mb_map(&self) -> &MbMap {
        &self.mb
    }

    /// PLC 名称
    pub fn name(&self) -> &str {
        &self.table.plc_name
    }

    /// Modbus 从站 ID
    pub fn mb_id(&self) -> u8 {
        self.table.mb_id
    }

    /// 取最新快照（`Arc` 拷贝，零数据复制）
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snap.read().map(|g| Arc::clone(&g)).unwrap_or_else(|e| {
            // 锁中毒只可能发生在"持有锁时 panic"，这里降级读回内部值，不让采集线程被带崩
            Arc::clone(&e.into_inner())
        })
    }

    /// 换入新一轮快照（采集任务每轮调用一次）
    pub fn set_snapshot(&self, snap: Snapshot) {
        match self.snap.write() {
            Ok(mut g) => *g = Arc::new(snap),
            Err(e) => *e.into_inner() = Arc::new(snap),
        }
    }

    /// 本地改写单个点位值（写入成功后立刻反映给上位机，不必等下一轮采集）
    pub fn patch_value(&self, idx: usize, value: Value) {
        // 锁中毒时降级继续用内部值，不让一个 panic 把整个网关带停
        let mut guard = match self.snap.write() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let snap = Arc::make_mut(&mut guard);
        if let Some(slot) = snap.values.get_mut(idx) {
            *slot = Some(value);
        }
    }

    /// 记下"这个点写成功了"（由 CLI 的单写任务在 PLC 确认后调用）
    pub fn push_write_back(&self, idx: usize, value: Value) {
        let mut g = match self.write_back.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g.push((idx, value));
        if g.len() > WRITE_BACK_MAX {
            let extra = g.len() - WRITE_BACK_MAX;
            g.drain(0..extra);
        }
    }

    /// 取走待上送的写回记录（取完即清空）
    pub fn take_write_back(&self) -> Vec<(usize, Value)> {
        let mut g = match self.write_back.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        std::mem::take(&mut *g)
    }

    /// 提交一次写（权限、区域、数值范围都在这里先拦一遍，再入队）
    ///
    /// 注意：**先写快照再入队**。这样上位机写完立刻回读能读到自己的值（写后读一致），
    /// 若 PLC 侧最终失败，下一轮采集会把真实值刷回来，属于"乐观更新"。
    pub fn write_point(&self, idx: usize, value: Value) -> Result<(), String> {
        let point = self
            .table
            .points
            .get(idx)
            .ok_or_else(|| format!("点位下标 {idx} 越界"))?;
        if !point.access.can_write() {
            return Err(format!(
                "点位 `{}` 权限为「{}」，不允许写入",
                point.name,
                point.access.label()
            ));
        }
        if !point.addr.area.writable() {
            return Err(format!(
                "点位 `{}` 位于 I 区（输入区），PLC 会持续刷新，无法写入",
                point.name
            ));
        }
        // 借一次编码做范围校验（byte 写 300 这种必须当场拒绝，不能静默截断）
        crate::codec::encode(point.dtype, &value)
            .map_err(|e| format!("点位 `{}` 的值非法: {e}", point.name))?;

        self.patch_value(idx, value);
        // 用 new() 构造：顺手打上入队时间（过期指令在单写任务里会被丢弃）
        self.sink
            .submit(WriteRequest::new(self.table.plc_name.clone(), point.name.clone(), value))
    }
}

/// 全部 PLC 的共享运行态（各协议服务只持有它）
pub struct Gateway {
    plcs: Vec<Arc<PlcState>>,
    by_name: HashMap<String, usize>,
    by_mb: HashMap<u8, usize>,
}

impl Gateway {
    /// 装配
    pub fn new(plcs: Vec<Arc<PlcState>>) -> Self {
        let mut by_name = HashMap::new();
        let mut by_mb = HashMap::new();
        for (i, p) in plcs.iter().enumerate() {
            by_name.insert(p.name().to_string(), i);
            by_mb.insert(p.mb_id(), i);
        }
        Self {
            plcs,
            by_name,
            by_mb,
        }
    }

    /// 全部 PLC
    pub fn plcs(&self) -> &[Arc<PlcState>] {
        &self.plcs
    }

    /// 按名称查
    pub fn by_name(&self, name: &str) -> Option<Arc<PlcState>> {
        self.by_name.get(name).map(|i| Arc::clone(&self.plcs[*i]))
    }

    /// 按 Modbus 从站 ID 查
    pub fn by_mb_id(&self, id: u8) -> Option<Arc<PlcState>> {
        self.by_mb.get(&id).map(|i| Arc::clone(&self.plcs[*i]))
    }

    /// 按 `plc@点位` 找点位下标
    pub fn find_point(&self, full_name: &str) -> Option<(Arc<PlcState>, usize)> {
        let (plc, point) = full_name.split_once('@')?;
        let st = self.by_name(plc)?;
        let idx = st.table().points.iter().position(|p| p.name == point)?;
        Some((st, idx))
    }

    /// 汇总成 `{"plc@点位": 值}`（MQTT / WebAPI 的对外格式，与原版一致）
    ///
    /// `only_changed = true` 时只输出本轮变化的点（变化上报）；
    /// 否则输出全部可读点位（全量上报，`--` 只写点位不参与）。
    pub fn json_values(&self, only_changed: bool) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for st in &self.plcs {
            let snap = st.snapshot();
            for (i, p) in st.table().points.iter().enumerate() {
                if !p.access.can_read() {
                    continue;
                }
                if only_changed && !snap.changed.get(i).copied().unwrap_or(false) {
                    continue;
                }
                if let Some(Some(v)) = snap.values.get(i) {
                    map.insert(p.full_name(&st.table.plc_name), v.to_json());
                }
            }
        }
        serde_json::Value::Object(map)
    }

    /// 取出所有 PLC 累积的"写成功待上送"点位，拼成一帧 `{"plc@点位": 值}`
    ///
    /// 一次 take 就把全部清空：同一拍内**多台 PLC、多个点**的写回会打包成一帧发出，
    /// 而不是一个点一帧。没有待发内容时返回空对象，调用方据此跳过发包。
    pub fn take_write_backs(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for st in &self.plcs {
            for (idx, v) in st.take_write_back() {
                if let Some(p) = st.table().points.get(idx) {
                    map.insert(p.full_name(&st.table.plc_name), v.to_json());
                }
            }
        }
        serde_json::Value::Object(map)
    }

    /// 是否所有 PLC 都离线（健康检查用）
    pub fn online_count(&self) -> (usize, usize) {
        let online = self
            .plcs
            .iter()
            .filter(|p| p.snapshot().online)
            .count();
        (online, self.plcs.len())
    }

    /// 批量下发 `{"plc@点位": 值}`（MQTT 下发、WebAPI /set 共用）
    ///
    /// 逐条返回结果，**一条失败不影响其它条**——现场最常见的失败是"某台 PLC 掉线"，
    /// 不该因此把发往其它 PLC 的指令一起丢掉。
    ///
    /// 值按点位类型解析：`true/false`、数字、数字字符串都接受，
    /// 范围检查在 [`PlcState::write_point`] 里做（byte 写 300 会被拒绝）。
    pub fn apply_json(&self, obj: &serde_json::Value) -> Vec<(String, Result<(), String>)> {
        let Some(map) = obj.as_object() else {
            return vec![("*".to_string(), Err("下发内容必须是 JSON 对象".to_string()))];
        };
        let mut out = Vec::with_capacity(map.len());
        for (key, raw) in map {
            let text = match raw {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let result = match self.find_point(key) {
                None => Err(format!("点位 `{key}` 不存在（格式应为 plc@点位名）")),
                Some((st, idx)) => {
                    let dtype = st.table().points[idx].dtype;
                    match crate::codec::parse_value(dtype, text.trim_matches('"')) {
                        Ok(v) => st.write_point(idx, v),
                        Err(e) => Err(format!("`{key}` 的值 {text} 非法: {e}")),
                    }
                }
            };
            out.push((key.clone(), result));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullSink;
    impl WriteSink for NullSink {
        fn submit(&self, _req: WriteRequest) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn patch_reflects_immediately() {
        let table = Arc::new(PointTable {
            plc_name: "p1".to_string(),
            mb_id: 1,
            points: Vec::new(),
            blocks: Vec::new(),
            block_limit: 0,
            source: std::path::PathBuf::from("x.csv"),
        });
        let st = PlcState::new(table, Arc::new(NullSink));
        // 空点表只验证快照换入不崩、Arc 共享引用计数正确
        let a = st.snapshot();
        let b = st.snapshot();
        assert_eq!(Arc::strong_count(&a), 3); // 锁里一份 + a + b
        assert!(!b.online);
    }

    /// v0.9.2：写成功的点要攒起来，一次 take 打包成 `{"plc@点位": 值}` 并清空
    #[test]
    fn write_back_is_batched_and_drained() {
        use crate::address::{Address, Area};
        use crate::dtype::DataType;
        use crate::point::{Access, PointDef};
        let table = Arc::new(PointTable {
            plc_name: "p1".to_string(),
            mb_id: 1,
            points: vec![
                PointDef {
                    index: 0,
                    name: "整数0".to_string(),
                    dtype: DataType::Int,
                    addr: Address {
                        area: Area::Db(1),
                        byte: 0,
                        bit: None,
                    },
                    access: Access::ReadWrite,
                    ioa: None,

                    bacnet: None,
                    archive_table: None,
                    cip: None,
                },
                PointDef {
                    index: 1,
                    name: "布尔0".to_string(),
                    dtype: DataType::Bool,
                    addr: Address {
                        area: Area::Db(1),
                        byte: 2,
                        bit: Some(0),
                    },
                    access: Access::ReadWrite,
                    ioa: None,

                    bacnet: None,
                    archive_table: None,
                    cip: None,
                },
            ],
            blocks: Vec::new(),
            block_limit: 0,
            source: std::path::PathBuf::from("x.csv"),
        });
        let st = Arc::new(PlcState::new(table, Arc::new(NullSink)));
        let gw = Gateway::new(vec![Arc::clone(&st)]);

        st.push_write_back(0, Value::I16(4321));
        st.push_write_back(1, Value::Bool(true));
        let frame = gw.take_write_backs();
        assert_eq!(frame["p1@整数0"], serde_json::json!(4321));
        // 布尔对外一直是 1/0（和全量帧、原版一致，不是 true/false）
        assert_eq!(frame["p1@布尔0"], serde_json::json!(1));
        // 取完即清空：下一拍不会再发一遍
        assert_eq!(gw.take_write_backs().as_object().unwrap().len(), 0);
    }
}
