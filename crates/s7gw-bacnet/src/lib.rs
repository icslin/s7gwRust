//! BACnet/IP **从站**（v0.12.0）
//!
//! ## 干什么
//!
//! 把网关采到的点位当成楼宇自控里的 BACnet 对象，让 BMS / 冷热站群控 / 能耗平台
//! 通过 UDP 47808 来 Who-Is 发现、读属性、写设定值。返回值来自网关的实时快照，
//! 写入照样走 PLC 单写队列（和 MQTT 下发、104 遥控是同一条路）。
//!
//! ## 点位怎么映射（沿用现有 CSV 点表，不加新文件、不加新列）
//!
//! | 点表情况 | BACnet 对象 | 可写 |
//! |---|---|---|
//! | `bool` + 只读 | Binary Input（BI，3） | ✘ |
//! | `bool` + 读写 | Binary Value（BV，5） | ✔ |
//! | 数值 + 只读 | Analog Input（AI，0） | ✘ |
//! | 数值 + 读写 | Analog Value（AV，2） | ✔ |
//!
//! **对象实例号取点表第 6 列**（就是原来写「IEC104 地址」的那一列，两种协议共用
//! "对外对象号"这个概念，同一个点位上 104 和 BACnet 都叫 10 号，现场对号最省事）。
//! 该列为空或 0 的点位不上 BACnet。
//!
//! 为什么不新增「BACnet 实例」列：一列 = 一套编号，现场改一处要同步三四个文件，
//! 错一位就是"读不到值"。共用第 6 列后，改点表只改一处，104 与 BACnet 同步生效。
//!
//! ## 支持的服务（够 BMS 做常规监控）
//!
//! | 服务 | 说明 |
//! |---|---|
//! | Who-Is / I-Am | 设备发现（带 low/high 范围时按实例号过滤） |
//! | ReadProperty | 读对象属性（Device / AI / AV / BI / BV） |
//! | ReadPropertyMultiple | 一次读多个对象的多个属性（组态软件基本都用它） |
//! | WriteProperty | 写 AV / BV 的 present-value，落到 PLC 单写队列 |
//!
//! 不支持：COV 订阅、分段（segmentation）、跨网段路由（DNET）、文件/日历/调度类服务。
//! 请求带分段标志时回 Reject，客户端会退化成不分段，不影响读值。
//!
//! ## 与 IEC104 从站的取舍一致
//!
//! - 0 台 PLC 时不监听端口（见 CLI 侧的门禁）；
//! - 点位离线（本轮没读到）时 present-value 照发（保持上一次/0），
//!   但 status-flags 的 **fault 位置 1**，BMS 能区分"值是 0"和"这个点坏了"。

use std::collections::HashMap;
use std::sync::Arc;

use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use s7gw_core::{AppConfig, DataType, Gateway, PlcState, Value};

mod codec;

pub use codec::MAX_APDU;
use codec::*;

/// 标准 BACnet/IP 端口
pub const DEFAULT_PORT: u16 = 47808;

// =====================================================================
// 配置
// =====================================================================

/// BACnet/IP 从站配置
#[derive(Debug, Clone)]
pub struct BacnetConfig {
    /// 监听地址
    pub bind: String,
    /// 监听端口（标准 47808 = 0xBAC0）
    pub port: u16,
    /// 本机设备实例号（全网唯一，0~4194302）
    pub device: u32,
    /// 本机设备名（显示在 BMS 的设备树里）
    pub name: String,
    /// 厂商 ID（BACnet 联盟分配号；自用填 999 之类不会冲突的本地值）
    pub vendor: u16,
    /// 中文（非 ASCII）文本的字符集：`codec::CHARSET_UCS2` / `CHARSET_ANSI`
    pub charset: u8,
}

impl BacnetConfig {
    /// 从 config.ini 读取；`bacnet使能` 不为 1 时返回 `Ok(None)`
    pub fn from_app(cfg: &AppConfig) -> Result<Option<Self>, String> {
        let enabled = cfg.get("bacnet使能").map(|v| v.trim() == "1").unwrap_or(false);
        if !enabled {
            return Ok(None);
        }
        let port: u16 = cfg
            .get("bacnet端口")
            .map(|v| {
                v.trim()
                    .parse()
                    .map_err(|_| format!("`bacnet端口` 不是整数: {v}"))
            })
            .transpose()?
            .unwrap_or(DEFAULT_PORT);
        if port == 0 {
            return Err("`bacnet端口` 不能为 0".to_string());
        }
        let device: u32 = cfg
            .get("bacnet设备实例")
            .map(|v| {
                v.trim()
                    .parse()
                    .map_err(|_| format!("`bacnet设备实例` 不是整数: {v}"))
            })
            .transpose()?
            .unwrap_or(1001);
        if device > 0x3F_FFFE {
            return Err(format!(
                "`bacnet设备实例` {device} 超出范围 0~4194302（4194303 是广播地址）"
            ));
        }
        let bind = cfg
            .get("bacnet地址")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string());
        let name = cfg
            .get("bacnet设备名")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "s7gw-gateway".to_string());
        let vendor: u16 = cfg
            .get("bacnet厂商ID")
            .map(|v| {
                v.trim()
                    .parse()
                    .map_err(|_| format!("`bacnet厂商ID` 不是整数: {v}"))
            })
            .transpose()?
            .unwrap_or(999);
        // 中文点位名/设备名的字符集：各家客户端差别很大，默认 UCS-2（兼容面最广）
        // ucs2 = 字符集 5 + UTF-16BE；gbk = 字符集 1 + GBK（国内扫描工具常用）；utf8 = 字符集 0 + UTF-8
        // 留空或写错一律按默认处理，不因为一个显示问题把网关卡住起不来
        let charset = match cfg
            .get("bacnet中文编码")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("utf8") | Some("utf-8") => crate::codec::CHARSET_ANSI,
            Some("gbk") | Some("gb2312") | Some("dbcs") => crate::codec::CHARSET_DBCS,
            _ => crate::codec::CHARSET_UCS2,
        };
        Ok(Some(Self {
            bind,
            port,
            device,
            name,
            vendor,
            charset,
        }))
    }
}

// =====================================================================
// 点位规划
// =====================================================================

/// 一个 BACnet 对象
#[derive(Debug, Clone)]
pub struct Obj {
    /// 对象类型
    pub otype: u16,
    /// 对象实例号（= 点表第 6 列）
    pub inst: u32,
    /// 所属 PLC 在 [`Plan::plcs`] 中的下标
    pub plc: usize,
    /// 点位在点表中的下标
    pub idx: usize,
    /// 是否允许写入
    pub writable: bool,
    /// 点表数据类型
    pub dtype: DataType,
    /// 对象名（`PLC@点位`，跨 PLC 唯一）
    pub name: String,
}

impl Obj {
    /// 布尔类对象（BI / BV）：present-value 是枚举 0/1
    fn is_binary(&self) -> bool {
        matches!(self.otype, OT_BINARY_INPUT | OT_BINARY_VALUE)
    }
}

/// 全部点位的 BACnet 规划（启动时算一次）
pub struct Plan {
    /// 对象列表（按点表顺序）
    pub objs: Vec<Obj>,
    /// PLC 运行态（与 `plc` 字段对齐）
    pub plcs: Vec<Arc<PlcState>>,
    /// (对象类型, 实例号) → objs 下标
    by_key: HashMap<(u16, u32), usize>,

    /// 回退到第 6 列 IEC104 地址当实例号的点位数（第 10 列没填）

    fallback_ioa: usize,
}

impl Plan {
    /// 从网关生成规划
    pub fn build(gw: &Gateway) -> Self {
        let plcs: Vec<Arc<PlcState>> = gw.plcs().to_vec();
        let mut objs: Vec<Obj> = Vec::new();
        // 有多少点位是"第 10 列留空、回退第 6 列"（启动日志提示用）
        let mut fallback_ioa = 0usize;
        let mut by_key: HashMap<(u16, u32), usize> = HashMap::new();
        for (pi, st) in plcs.iter().enumerate() {
            for (idx, p) in st.table().points.iter().enumerate() {
                // 实例号优先取点表第 10 列（BACnet实例）；留空则回退第 6 列（IEC104地址），
                // 两列都空就不上 BACnet —— 老点表不用改一个字也能继续用。
                let inst = match (p.bacnet, p.ioa) {
                    (Some(v), _) if v > 0 => v,
                    (Some(_), _) => continue, // 第 10 列写了 0：明确不上 BACnet
                    (None, Some(v)) if v > 0 => v,
                    _ => continue,
                };
                if inst > 0x3F_FFFE {
                    warn!(
                        "点位 `{}` 的对象实例号 {inst} 超出 BACnet 范围（1~4194302），不上 BACnet",
                        p.name
                    );
                    continue;
                }
                if p.bacnet.filter(|v| *v > 0).is_none() && p.ioa.filter(|v| *v > 0).is_some() {

                    fallback_ioa += 1;

                }

                let writable = p.access.can_write();
                // 可读性差的点（只写）上 BACnet 只能给 0，没有意义，跳过并提示
                if !p.access.can_read() {
                    info!("点位 `{}` 是只写点，不上 BACnet（读不到值）", p.name);
                    continue;
                }
                let otype = match (p.dtype == DataType::Bool, writable) {
                    (true, true) => OT_BINARY_VALUE,
                    (true, false) => OT_BINARY_INPUT,
                    (false, true) => OT_ANALOG_VALUE,
                    (false, false) => OT_ANALOG_INPUT,
                };
                if by_key.contains_key(&(otype, inst)) {
                    warn!(
                        "对象 {}:{inst} 重复：点位 `{}` 与已注册点位冲突，已忽略（请检查点表第 6 列）",
                        type_label(otype),
                        p.name
                    );
                    continue;
                }
                by_key.insert((otype, inst), objs.len());
                objs.push(Obj {
                    otype,
                    inst,
                    plc: pi,
                    idx,
                    writable,
                    dtype: p.dtype,
                    name: p.full_name(st.name()),
                });
            }
        }
        Self {
            objs,
            plcs,
            by_key,
            fallback_ioa,
        }
    }

    /// 按类型 + 实例找对象
    pub fn find(&self, otype: u16, inst: u32) -> Option<&Obj> {
        self.by_key.get(&(otype, inst)).map(|i| &self.objs[*i])
    }

    /// 取某对象的当前值（离线/未采集返回 None）
    fn value_of(&self, obj: &Obj) -> Option<Value> {
        let snap = self.plcs[obj.plc].snapshot();
        snap.values.get(obj.idx).copied().flatten()
    }

    /// 各类对象数量（启动日志用）
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut c = (0, 0, 0, 0);
        for o in &self.objs {
            match o.otype {
                OT_ANALOG_INPUT => c.0 += 1,
                OT_ANALOG_VALUE => c.1 += 1,
                OT_BINARY_INPUT => c.2 += 1,
                _ => c.3 += 1,
            }
        }
        c
    }
}

/// 对象类型的中文名（日志/报错用）
fn type_label(otype: u16) -> &'static str {
    match otype {
        OT_ANALOG_INPUT => "AI",
        OT_ANALOG_VALUE => "AV",
        OT_BINARY_INPUT => "BI",
        OT_BINARY_VALUE => "BV",
        OT_DEVICE => "Device",
        _ => "obj",
    }
}

// =====================================================================
// 属性读
// =====================================================================

/// 把任意值收敛成 f32（模拟量 present-value 用）
fn to_f32(v: &Value) -> f32 {
    match v {
        Value::F32(x) => *x,
        Value::I16(x) => *x as f32,
        Value::U16(x) => *x as f32,
        Value::U8(x) => *x as f32,
        Value::I32(x) => *x as f32,
        Value::U32(x) => *x as f32,
        Value::Bool(b) => u8::from(*b) as f32,
    }
}

/// 读一个属性，返回已经编码好的应用数据（不含 0x3E/0x3F 包装）
fn read_prop(
    cfg: &BacnetConfig,
    plan: &Plan,
    otype: u16,
    inst: u32,
    prop: u32,
    index: Option<u32>,
) -> Result<Vec<u8>, (u32, u32)> {
    // ---- 设备对象 ----
    if otype == OT_DEVICE {
        if inst != cfg.device {
            return Err((ERR_CLASS_OBJECT, ERR_UNKNOWN_OBJECT));
        }
        return device_prop(cfg, plan, prop, index);
    }
    // ---- 点位对象 ----
    let Some(obj) = plan.find(otype, inst) else {
        return Err((ERR_CLASS_OBJECT, ERR_UNKNOWN_OBJECT));
    };
    let v = plan.value_of(obj);
    match prop {
        PROP_OBJECT_IDENTIFIER => Ok(app_objid(otype, inst)),
        PROP_OBJECT_NAME => Ok(app_char(&obj.name)),
        PROP_OBJECT_TYPE => Ok(app_enum(otype as u32)),
        PROP_DESCRIPTION => Ok(app_char(&obj.name)),
        PROP_PRESENT_VALUE => {
            if obj.is_binary() {
                Ok(app_enum(match &v {
                    Some(x) => u32::from(x.as_bool()),
                    None => 0,
                }))
            } else {
                Ok(app_real(v.as_ref().map(to_f32).unwrap_or(0.0)))
            }
        }
        PROP_STATUS_FLAGS => {
            // 位序：in-alarm / fault / overridden / out-of-service
            // 离线时 fault 置 1：BMS 能区分"值是 0"和"这个点坏了"
            let fault = v.is_none();
            Ok(app_bitstr(&[false, fault, false, false]))
        }
        PROP_EVENT_STATE => Ok(app_enum(0)),
        PROP_OUT_OF_SERVICE => Ok(app_bool(false)),
        PROP_POLARITY => Ok(app_enum(0)),
        PROP_UNITS => Ok(app_enum(95)), // 95 = no-units，具体工程量纲由点位名说明
        _ => Err((ERR_CLASS_PROPERTY, ERR_UNKNOWN_PROPERTY)),
    }
}

/// 设备对象的属性
fn device_prop(
    cfg: &BacnetConfig,
    plan: &Plan,
    prop: u32,
    index: Option<u32>,
) -> Result<Vec<u8>, (u32, u32)> {
    match prop {
        PROP_OBJECT_IDENTIFIER => Ok(app_objid(OT_DEVICE, cfg.device)),
        PROP_OBJECT_NAME => Ok(app_char(&cfg.name)),
        PROP_OBJECT_TYPE => Ok(app_enum(OT_DEVICE as u32)),
        PROP_DESCRIPTION => Ok(app_char("s7gw 工业协议转换网关（BACnet/IP 从站）")),
        PROP_OBJECT_LIST => {
            let total = plan.objs.len() as u32 + 1; // 含设备对象自身
            match index {
                // 不带下标 / 全量下标 → 整个列表
                None | Some(0xFFFF_FFFF) => {
                    let mut v = app_objid(OT_DEVICE, cfg.device);
                    for o in &plan.objs {
                        v.extend(app_objid(o.otype, o.inst));
                    }
                    Ok(v)
                }
                // 下标 0 是数组长度，BACnet 的固定约定
                Some(0) => Ok(app_unsigned(total)),
                Some(i) => {
                    let n = i as usize;
                    if n > plan.objs.len() {
                        return Err((ERR_CLASS_PROPERTY, ERR_UNKNOWN_PROPERTY));
                    }
                    if n == 1 {
                        Ok(app_objid(OT_DEVICE, cfg.device))
                    } else {
                        let o = &plan.objs[n - 2];
                        Ok(app_objid(o.otype, o.inst))
                    }
                }
            }
        }
        PROP_MAX_APDU_LENGTH_ACCEPTED => Ok(app_unsigned(MAX_APDU as u32)),
        PROP_SEGMENTATION_SUPPORTED => Ok(app_enum(SEGMENTATION_NONE as u32)),
        PROP_PROTOCOL_VERSION => Ok(app_unsigned(1)),
        PROP_PROTOCOL_REVISION => Ok(app_unsigned(24)),
        PROP_VENDOR_IDENTIFIER => Ok(app_unsigned(cfg.vendor as u32)),
        PROP_VENDOR_NAME => Ok(app_char("s7gw")),
        PROP_MODEL_NAME => Ok(app_char("s7gw-gateway")),
        PROP_APPLICATION_SOFTWARE_VERSION => Ok(app_char(env!("CARGO_PKG_VERSION"))),
        PROP_FIRMWARE_REVISION => Ok(app_char(env!("CARGO_PKG_VERSION"))),
        PROP_SYSTEM_STATUS => Ok(app_enum(0)), // 0 = operational
        PROP_APDU_TIMEOUT => Ok(app_unsigned(3000)),
        PROP_NUMBER_OF_APDU_RETRIES => Ok(app_unsigned(3)),
        _ => Err((ERR_CLASS_PROPERTY, ERR_UNKNOWN_PROPERTY)),
    }
}

// =====================================================================
// APDU 处理（纯函数，便于单测）
// =====================================================================

/// 组一个 BVLC 帧（Original-Unicast-NPDU）
fn bvlc(apdu: &[u8]) -> Vec<u8> {
    let mut npdu = vec![0x01, 0x00]; // 版本 1，控制字节 0（不期待应答、无目的地址）
    npdu.extend_from_slice(apdu);
    let len = npdu.len() + 4;
    let mut out = vec![0x81, 0x0A, (len >> 8) as u8, (len & 0xFF) as u8];
    out.extend_from_slice(&npdu);
    out
}

fn complex_ack(invoke: u8, service: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0x30, invoke, service];
    v.extend_from_slice(payload);
    v
}

fn simple_ack(invoke: u8, service: u8) -> Vec<u8> {
    vec![0x20, invoke, service]
}

fn error_pdu(invoke: u8, service: u8, class: u32, code: u32) -> Vec<u8> {
    let mut v = vec![0x50, invoke, service];
    v.extend(app_enum(class));
    v.extend(app_enum(code));
    v
}

fn reject_pdu(invoke: u8, reason: u8) -> Vec<u8> {
    vec![0x60, invoke, reason]
}

/// 处理一个 UDP 报文，返回要发回去的完整 BVLC 帧（不需要回就不返回）
pub fn handle_datagram(cfg: &BacnetConfig, plan: &Plan, req: &[u8]) -> Option<Vec<u8>> {
    // ---- BVLC ----
    if req.len() < 6 || req[0] != 0x81 {
        return None;
    }
    let body: &[u8] = match req[1] {
        // 0x0A 原始单播 / 0x0B 原始广播（分发）
        0x0A | 0x0B => &req[4..],
        // 0x04 转发 NPDU：BVLC 头 4 字节 + 原始 B/IP 地址 6 字节
        0x04 => {
            if req.len() < 10 {
                return None;
            }
            &req[10..]
        }
        _ => return None,
    };
    // ---- NPDU ----
    if body.len() < 2 || body[0] != 0x01 {
        return None;
    }
    let ctrl = body[1];
    if ctrl & 0x80 != 0 {
        // 网络层消息（Who-Is-Router、路由表…）：不做路由，忽略
        debug!("BACnet 收到网络层消息，忽略");
        return None;
    }
    let mut pos = 2usize;
    if ctrl & 0x20 != 0 {
        // 目的地址：DNET(2) + DLEN(1) + DADR(DLEN) + 跳数(1)
        if body.len() < pos + 4 {
            return None;
        }
        let dlen = body[pos + 2] as usize;
        pos += 3 + dlen + 1;
        if body.len() < pos {
            return None;
        }
    }
    let apdu = &body[pos..];
    if apdu.len() < 2 {
        return None;
    }
    let out = match apdu[0] >> 4 {
        0 => handle_confirmed(cfg, plan, apdu)?,
        1 => handle_unconfirmed(cfg, plan, apdu)?,
        _ => return None,
    };
    Some(bvlc(&out))
}

/// 有应答请求（Confirmed-Request）
fn handle_confirmed(cfg: &BacnetConfig, plan: &Plan, apdu: &[u8]) -> Option<Vec<u8>> {
    if apdu.len() < 4 {
        return None;
    }
    let invoke = apdu[2];
    // 不支持分段：带分段标志的请求直接拒，客户端会退化成整包请求
    if apdu[0] & 0x08 != 0 {
        return Some(reject_pdu(invoke, 0));
    }
    let service = apdu[3];
    let payload = &apdu[4..];
    let resp = match service {
        // ReadProperty
        12 => {
            let Some((otype, inst, prop, index)) = parse_read_property(payload) else {
                return Some(reject_pdu(invoke, 5)); // 缺必需参数
            };
            match read_prop(cfg, plan, otype, inst, prop, index) {
                Ok(value) => {
                    let mut body = ctx_objid(0, otype, inst);
                    body.extend(ctx_enum(1, prop));
                    if let Some(i) = index {
                        body.extend(ctx_unsigned(2, i));
                    }
                    body.push(opening(3));
                    body.extend(value);
                    body.push(closing(3));
                    complex_ack(invoke, 12, &body)
                }
                Err((class, code)) => error_pdu(invoke, 12, class, code),
            }
        }
        // ReadPropertyMultiple
        14 => {
            let Some(specs) = parse_rpm(payload) else {
                return Some(reject_pdu(invoke, 5));
            };
            match build_rpm_ack(cfg, plan, &specs) {
                Some(body) => complex_ack(invoke, 14, &body),
                None => reject_pdu(invoke, 5),
            }
        }
        // WriteProperty
        15 => {
            let Some(req) = parse_write_property(payload) else {
                return Some(reject_pdu(invoke, 5));
            };
            match write_prop(cfg, plan, &req) {
                Ok(()) => simple_ack(invoke, 15),
                Err((class, code)) => error_pdu(invoke, 15, class, code),
            }
        }
        _ => reject_pdu(invoke, REJECT_UNRECOGNIZED_SERVICE),
    };
    Some(resp)
}

/// 无应答请求（Who-Is → I-Am）
fn handle_unconfirmed(cfg: &BacnetConfig, _plan: &Plan, apdu: &[u8]) -> Option<Vec<u8>> {
    let service = apdu[1];
    if service != 0x08 {
        return None; // 其他无应答服务（COV、TimeSync…）一律不理
    }
    // Who-Is 可以带 low/high 两个实例号范围，超出范围不回
    let rest = &apdu[2..];
    let mut rng = None;
    if let Ok(Some(lo)) = decode_app_number(rest) {
        // high 紧跟在 low 后面，长度由标签头决定
        if let Some(t) = codec::read_tag(rest, 0) {
            if let Ok(Some(hi)) = decode_app_number(&rest[t.total..]) {
                rng = Some((lo, hi));
                let d = cfg.device as f64;
                if d < lo || d > hi {
                    debug!("BACnet 收到 Who-Is 范围 {lo}~{hi}，本机 {} 不在范围内，不回", cfg.device);
                    return None;
                }
            }
        }
    }
    // 现场排障用：确实回了 I-Am 才打一行 INFO（限流 2 秒一次，免得 BMS 轮询刷屏）
    WHOIS_LOG.info(cfg.device, rng);
    let mut v = vec![0x10, 0x00]; // Unconfirmed-Request，服务 0 = I-Am
    v.extend(app_objid(OT_DEVICE, cfg.device));
    v.extend(app_unsigned(MAX_APDU as u32));
    v.extend(app_enum(SEGMENTATION_NONE as u32));
    v.extend(app_unsigned(cfg.vendor as u32));
    Some(v)
}

/// Who-Is 日志限流器（2 秒最多一行）
struct WhoisLog {
    last: std::sync::atomic::AtomicU64,
}

impl WhoisLog {
    const fn new() -> Self {
        Self {
            last: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn info(&self, device: u32, rng: Option<(f64, f64)>) {
        use std::sync::atomic::Ordering;
        // 拿系统单调时间步进（毫秒）：不用 Instant 是为了能塞进静态变量
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let prev = self.last.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 2000 {
            return;
        }
        self.last.store(now, Ordering::Relaxed);
        match rng {
            Some((lo, hi)) => info!("BACnet 收到 Who-Is（范围 {lo}~{hi}），已回 I-Am 设备实例 {device}"),
            None => info!("BACnet 收到 Who-Is（全网广播），已回 I-Am 设备实例 {device}"),
        }
    }

    /// 通用一次性提示（30 秒限流），用于「只提醒一次、别刷屏」的诊断信息
    fn notice<F: FnOnce()>(&self, f: F) {
        use std::sync::atomic::Ordering;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let prev = self.last.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 30_000 {
            return;
        }
        self.last.store(now, Ordering::Relaxed);
        f();
    }
}

/// Who-Is 已应答日志的限流状态
static WHOIS_LOG: WhoisLog = WhoisLog::new();

/// ReadProperty 请求体：(对象类型, 实例, 属性, 可选下标)
fn parse_read_property(p: &[u8]) -> Option<(u16, u32, u32, Option<u32>)> {
    let t0 = codec::read_tag(p, 0)?;
    if !(t0.context && t0.number == 0 && t0.len == 4) {
        return None;
    }
    let raw = u32::from_be_bytes([
        p[t0.data],
        p[t0.data + 1],
        p[t0.data + 2],
        p[t0.data + 3],
    ]);
    let otype = (raw >> 22) as u16;
    let inst = raw & 0x3F_FFFF;
    let t1 = codec::read_tag(p, t0.total)?;
    if !(t1.context && t1.number == 1) {
        return None;
    }
    let mut prop: u32 = 0;
    for b in &p[t1.data..t1.data + t1.len] {
        prop = (prop << 8) | *b as u32;
    }
    let mut index = None;
    if let Some(t2) = codec::read_tag(p, t0.total + t1.total) {
        if t2.context && t2.number == 2 {
            let mut v: u32 = 0;
            for b in &p[t2.data..t2.data + t2.len] {
                v = (v << 8) | *b as u32;
            }
            index = Some(v);
        }
    }
    Some((otype, inst, prop, index))
}

/// 一个「读多个属性」的请求项
struct ReadSpec {
    otype: u16,
    inst: u32,
    props: Vec<(u32, Option<u32>)>,
}

/// 解析 ReadPropertyMultiple 请求体
fn parse_rpm(p: &[u8]) -> Option<Vec<ReadSpec>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < p.len() {
        let t0 = codec::read_tag(p, pos)?;
        if !(t0.context && t0.number == 0 && t0.len == 4) {
            return None;
        }
        let raw = u32::from_be_bytes([
            p[t0.data],
            p[t0.data + 1],
            p[t0.data + 2],
            p[t0.data + 3],
        ]);
        pos += t0.total;
        let t1 = codec::read_tag(p, pos)?;
        if !(t1.context && t1.number == 1 && t1.lvt == 6) {
            return None;
        }
        pos += t1.total;
        let mut props = Vec::new();
        // 逐条属性，直到遇到 tag 1 的结束标签
        loop {
            let t = codec::read_tag(p, pos)?;
            pos += t.total;
            if t.context && t.number == 1 && t.lvt == 7 {
                break;
            }
            if !(t.context && t.number == 0) {
                continue;
            }
            let mut prop: u32 = 0;
            for b in &p[t.data..t.data + t.len] {
                prop = (prop << 8) | *b as u32;
            }
            let mut index = None;
            if let Some(tn) = codec::read_tag(p, pos) {
                // 注意：结束标签也是 tag 1（LVT=7），不能把它当数组下标吃掉
                if tn.context && tn.number == 1 && tn.lvt != 7 {
                    let mut v: u32 = 0;
                    for b in &p[tn.data..tn.data + tn.len] {
                        v = (v << 8) | *b as u32;
                    }
                    index = Some(v);
                    pos += tn.total;
                }
            }
            props.push((prop, index));
        }
        out.push(ReadSpec {
            otype: (raw >> 22) as u16,
            inst: raw & 0x3F_FFFF,
            props,
        });
    }
    Some(out)
}

/// 组 ReadPropertyMultiple 应答体
fn build_rpm_ack(cfg: &BacnetConfig, plan: &Plan, specs: &[ReadSpec]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    for s in specs {
        body.extend(ctx_objid(0, s.otype, s.inst));
        body.push(opening(1));
        for (prop, index) in &s.props {
            body.extend(ctx_enum(2, *prop));
            if let Some(i) = index {
                body.extend(ctx_unsigned(3, *i));
            }
            match read_prop(cfg, plan, s.otype, s.inst, *prop, *index) {
                Ok(v) => {
                    body.push(opening(4));
                    body.extend(v);
                    body.push(closing(4));
                }
                Err((class, code)) => {
                    body.push(opening(5));
                    body.extend(app_enum(class));
                    body.extend(app_enum(code));
                    body.push(closing(5));
                }
            }
        }
        body.push(closing(1));
    }
    Some(body)
}

/// 一个解析好的写请求
struct WriteReq {
    otype: u16,
    inst: u32,
    prop: u32,
    /// 值（None = Null，表示松手）
    value: Option<f64>,
    /// 客户端发来的值不是数值类型（比如往模拟量写字符串）：按"数据类型不符"回错
    bad_type: bool,
    priority: Option<u32>,
}

/// 解析 WriteProperty 请求体
fn parse_write_property(p: &[u8]) -> Option<WriteReq> {
    let t0 = codec::read_tag(p, 0)?;
    if !(t0.context && t0.number == 0 && t0.len == 4) {
        return None;
    }
    let raw = u32::from_be_bytes([
        p[t0.data],
        p[t0.data + 1],
        p[t0.data + 2],
        p[t0.data + 3],
    ]);
    let mut pos = t0.total;
    let t1 = codec::read_tag(p, pos)?;
    if !(t1.context && t1.number == 1) {
        return None;
    }
    let mut prop: u32 = 0;
    for b in &p[t1.data..t1.data + t1.len] {
        prop = (prop << 8) | *b as u32;
    }
    pos += t1.total;
    let mut index = false;
    if let Some(t2) = codec::read_tag(p, pos) {
        if t2.context && t2.number == 2 {
            index = true;
            pos += t2.total;
        }
    }
    let _ = index;
    let t3 = codec::read_tag(p, pos)?;
    if !(t3.context && t3.number == 3 && t3.lvt == 6) {
        return None;
    }
    pos += t3.total;
    // 值本身：Null = 松手；数值型才认；其它类型（字符串等）明确回"数据类型不符"
    let value_tag = codec::read_tag(p, pos)?;
    let is_null = !value_tag.context && value_tag.number == TAG_NULL;
    let value = match decode_app_number(&p[pos..]) {
        Ok(v) => v,
        Err(()) => None,
    };
    let bad_type = value.is_none() && !is_null;
    // 跳过值本身，找结束标签 / 优先级
    let mut depth_probe = pos;
    let mut priority = None;
    loop {
        let t = codec::read_tag(p, depth_probe)?;
        if t.context && t.number == 3 && t.lvt == 7 {
            depth_probe += t.total;
            break;
        }
        depth_probe += t.total;
        if depth_probe >= p.len() {
            break;
        }
    }
    if let Some(t4) = codec::read_tag(p, depth_probe) {
        if t4.context && t4.number == 4 {
            let mut v: u32 = 0;
            for b in &p[t4.data..t4.data + t4.len] {
                v = (v << 8) | *b as u32;
            }
            priority = Some(v);
        }
    }
    Some(WriteReq {
        otype: (raw >> 22) as u16,
        inst: raw & 0x3F_FFFF,
        prop,
        value,
        bad_type,
        priority,
    })
}

/// 执行写（落 PLC 单写队列）
fn write_prop(cfg: &BacnetConfig, plan: &Plan, req: &WriteReq) -> Result<(), (u32, u32)> {
    if req.otype == OT_DEVICE {
        // 设备对象属性一律不给写（改设备名/实例号请改 config.ini）
        let _ = cfg;
        return Err((ERR_CLASS_PROPERTY, ERR_WRITE_ACCESS_DENIED));
    }
    let Some(obj) = plan.find(req.otype, req.inst) else {
        return Err((ERR_CLASS_OBJECT, ERR_UNKNOWN_OBJECT));
    };
    if req.prop != PROP_PRESENT_VALUE {
        return Err((ERR_CLASS_PROPERTY, ERR_WRITE_ACCESS_DENIED));
    }
    if !obj.writable {
        warn!(
            "BACnet 拒绝写入 {}:{}（{}）：该对象是只读的",
            type_label(obj.otype),
            obj.inst,
            obj.name
        );
        return Err((ERR_CLASS_PROPERTY, ERR_WRITE_ACCESS_DENIED));
    }
    if req.bad_type {
        warn!("BACnet 写入 {} 的值类型不对（只认数值 / Null）", obj.name);
        return Err((ERR_CLASS_PROPERTY, ERR_INVALID_DATA_TYPE));
    }
    // 找结束标签 / 优先级
    let Some(num) = req.value else {
        // Null = 客户端"松手"；本网关没有优先级数组，直接确认，不写 PLC
        debug!("BACnet 写 {} 松开（Null），忽略", obj.name);
        return Ok(());
    };
    let value = to_typed(obj.dtype, num);
    let st = &plan.plcs[obj.plc];
    match st.write_point(obj.idx, value.clone()) {
        Ok(()) => info!(
            target: "write",
            "BACnet 下发 {} = {}（{}:{}，优先级 {}）",
            obj.name,
            value.display(),
            type_label(obj.otype),
            obj.inst,
            req.priority.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string())
        ),
        Err(e) => {
            warn!("BACnet 下发 {} 失败: {e}", obj.name);
            return Err((ERR_CLASS_PROPERTY, ERR_WRITE_ACCESS_DENIED));
        }
    }
    Ok(())
}

/// f64 → 点表类型的值（越界钳位；真正的范围检查在 write_point 里再做一遍）
fn to_typed(dtype: DataType, num: f64) -> Value {
    match dtype {
        DataType::Bool => Value::Bool(num != 0.0),
        DataType::Byte => Value::U8(num.clamp(0.0, 255.0).round() as u8),
        DataType::Int => Value::I16(num.clamp(-32768.0, 32767.0).round() as i16),
        DataType::Word => Value::U16(num.clamp(0.0, 65535.0).round() as u16),
        DataType::DInt => Value::I32(num.clamp(i32::MIN as f64, i32::MAX as f64).round() as i32),
        DataType::DWord => Value::U32(num.clamp(0.0, u32::MAX as f64).round() as u32),
        DataType::Real => Value::F32(num as f32),
    }
}

// =====================================================================
// 服务主体
// =====================================================================

/// 建 UDP 监听 socket。
///
/// 一定要 `SO_REUSEADDR`：BACnet/IP 全世界的工具都默认绑 47808，Windows 上
/// 若网关先绑且没开这个选项，后来者（讯饶 BACnetScan、YABE、BMS）绑定会直接
/// 失败或收不到回包，表现为"扫不到设备"。`SO_BROADCAST` 用来回广播 I-Am。
fn bind_reuse(addr: &str) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let sa: std::net::SocketAddr = addr.parse().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("`bacnet地址` 不是合法地址: {addr}"),
        )
    })?;
    let domain = if sa.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
    let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    // Linux/macOS 要 SO_REUSEPORT 才能真正多进程共绑同一端口；Windows 无此选项
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.set_broadcast(true)?;
    s.bind(&sa.into())?;
    s.set_nonblocking(true)?;
    let std_sock: std::net::UdpSocket = s.into();
    UdpSocket::from_std(std_sock)
}

/// 启动 BACnet/IP 从站（永不返回，除非监听失败）
pub async fn serve(
    cfg: BacnetConfig,
    gw: Arc<Gateway>,
    mut shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let plan = Plan::build(&gw);
    let (ai, av, bi, bv) = plan.counts();
    if plan.fallback_ioa > 0 {

        info!(

            "BACnet {n} 个点位没填第 10 列（BACnet实例），已回退用第 6 列 IEC104 地址当实例号；想分开编号就在第 10 列填 BACnet 实例号",

            n = plan.fallback_ioa

        );

    }

    if plan.objs.is_empty() {
        warn!(
            "BACnet 已启用，但点表里没有配置第 6 列（对象实例号）的点位，端口仍监听但无对象可读"
        );
    } else {
        info!(
            "BACnet 对象规划：AI {ai} / AV {av} / BI {bi} / BV {bv}，设备实例 {}（{}）",
            cfg.device, cfg.name
        );
    }
    // UDP：绑定 0.0.0.0 时才能收到广播的 Who-Is
    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let sock = bind_reuse(&addr)?;
    // 中文文本用哪种字符集（UCS-2 / UTF-8）在发报文前就要定好
    crate::codec::set_text_charset(cfg.charset);
    info!(
        "BACnet  {addr}  设备实例 {}  厂商 {}  中文字符集 {}",
        cfg.device,
        cfg.vendor,
        match cfg.charset {
            crate::codec::CHARSET_UCS2 => "UCS-2",
            crate::codec::CHARSET_DBCS => "GBK",
            _ => "UTF-8",
        }
    );
    // 现场最容易踩的坑：把 `bacnet地址` 写成某张网卡的 IP 后，只在那张网卡上监听，
    // 扫描工具的"网口"选了别的网卡就永远扫不到（多网卡机器尤其常见）
    if cfg.bind != "0.0.0.0" && cfg.bind != "::" {
        warn!(
            "BACnet 只在网卡 {} 上监听；扫描工具的网口要选同一张网卡，或把 `bacnet地址` 改回 0.0.0.0（所有网卡）",
            cfg.bind
        );
    }
    // Who-Is 的应答取广播地址；与扫描工具共用同一端口时只有广播能被所有 socket 收到
    let bcast = std::net::SocketAddr::from(([255, 255, 255, 255], cfg.port));
    let mut buf = vec![0u8; 1500];
    loop {
        tokio::select! {
            _ = shut.changed() => {
                if *shut.borrow() {
                    info!("BACnet  停止监听");
                    return Ok(());
                }
            }
            r = sock.recv_from(&mut buf) => {
                let (n, peer) = match r {
                    Ok(v) => v,
                    Err(e) => {
                        // 单次收包失败不该把服务带停（客户端乱发包、网卡抖动都可能）
                        warn!("BACnet 收包失败: {e}");
                        continue;
                    }
                };
                reply_to(&sock, &bcast, &cfg, &plan, &buf[..n], peer).await;
            }
        }
    }
}

/// 回环客户端提醒的限流器：30 秒最多一行
static LOOPBACK_LOG: WhoisLog = WhoisLog::new();

/// 处理一个报文并回包（单播给请求方，I-Am 另广播一份）
async fn reply_to(
    sock: &UdpSocket,
    bcast: &std::net::SocketAddr,
    cfg: &BacnetConfig,
    plan: &Plan,
    data: &[u8],
    peer: std::net::SocketAddr,
) {
    let Some(resp) = handle_datagram(cfg, plan, data) else {
        return;
    };
    // 客户端与本网关同机、又从 127.0.0.1 发请求：单播回包会被它自己绑的 socket 接走，
    // 它后续发往 127.0.0.1:端口的读写也到不了网关（实测：同机同端口时请求被自己吃掉，
    // 客户端只表现为 "Failed to read property ..." 超时）。这里只提醒，不改协议行为。
    if peer.ip().is_loopback() {
        let port = cfg.port;
        LOOPBACK_LOG.notice(|| {
            warn!(
                "BACnet 客户端从 127.0.0.1 请求（与本网关同机）。同机同端口时，客户端发往 127.0.0.1:{port} 的请求会落到它自己的 socket 上，网关收不到。\
                 请把网关 `bacnet端口` 改成 47809 之类后重启，并在客户端把目标地址填 127.0.0.1:47809（改成你实际用的端口）；或直接把客户端放到另一台机器。"
            )
        });
    }
    // 先单播回给请求方（标准做法）
    if let Err(e) = sock.send_to(&resp, peer).await {
        debug!("BACnet 回包失败 {peer}: {e}");
    }
    // I-Am 再广播一份：BMS/扫描工具与网关共绑同一端口时，
    // 单播只会落到"最具体的那个 socket"，广播才会人人有份。
    // 广播帧的 BVLC 功能码必须是 0x0B（Original-Broadcast-NPDU），
    // 用 0x0A 发给广播地址有些工具会直接丢掉。
    if resp.len() > 6 && resp[6] == 0x10 && resp[7] == 0x00 {
        let mut b = resp.clone();
        b[1] = 0x0B;
        // 广播就走同一个 socket：它已开 SO_BROADCAST，绑 0.0.0.0 时能正常发出去
        if let Err(e) = sock.send_to(&b, bcast).await {
            debug!("BACnet 广播 I-Am 失败（{bcast}）: {e}");
        }
    }
}

// =====================================================================
// 单测（不依赖真实网关/网卡）
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BacnetConfig {
        BacnetConfig {
            bind: "0.0.0.0".to_string(),
            port: DEFAULT_PORT,
            device: 1001,
            name: "s7gw-test".to_string(),
            vendor: 999,
            charset: crate::codec::CHARSET_UCS2,
        }
    }

    fn empty_plan() -> Plan {
        Plan {
            objs: Vec::new(),
            plcs: Vec::new(),
            by_key: HashMap::new(),

            fallback_ioa: 0,
        }
    }

    /// 组一个 ReadProperty 请求帧
    fn read_req(otype: u16, inst: u32, prop: u32) -> Vec<u8> {
        let mut apdu = vec![0x00, 0x05, 0x01, 12];
        apdu.extend(ctx_objid(0, otype, inst));
        apdu.extend(ctx_enum(1, prop));
        let mut v = vec![0x81, 0x0A, 0x00, 0x00, 0x01, 0x04];
        v.extend(apdu);
        let len = v.len();
        v[2] = (len >> 8) as u8;
        v[3] = (len & 0xFF) as u8;
        v
    }

    #[test]
    fn read_device_object_identifier() {
        let c = cfg();
        let p = empty_plan();
        let resp = handle_datagram(&c, &p, &read_req(OT_DEVICE, 1001, PROP_OBJECT_IDENTIFIER))
            .expect("应当回包");
        // BVLC 头：功能码 0x0A，长度字段与整帧一致
        assert_eq!(resp[0], 0x81);
        assert_eq!(resp[1], 0x0A);
        assert_eq!(
            u16::from_be_bytes([resp[2], resp[3]]) as usize,
            resp.len()
        );
        assert_eq!(resp[4], 0x01);
        assert_eq!(resp[5], 0x00);
        // ComplexACK，invoke 回显 1，服务 12
        assert_eq!(&resp[6..9], &[0x30, 0x01, 0x0C]);
        // 值被 0x3E / 0x3F 包住，里面是设备对象标识
        let pos = resp.iter().position(|b| *b == 0x3E).expect("要有起始标签");
        assert_eq!(resp[pos + 1], 0xC4);
        let raw = u32::from_be_bytes([resp[pos + 2], resp[pos + 3], resp[pos + 4], resp[pos + 5]]);
        assert_eq!(raw >> 22, OT_DEVICE as u32);
        assert_eq!(raw & 0x3F_FFFF, 1001);
        assert_eq!(*resp.last().unwrap(), 0x3F);
    }

    #[test]
    fn read_unknown_object_gives_error() {
        let c = cfg();
        let p = empty_plan();
        let resp = handle_datagram(&c, &p, &read_req(OT_ANALOG_INPUT, 7, PROP_PRESENT_VALUE))
            .expect("应当回包");
        assert_eq!(resp[6], 0x50, "错误 PDU");
        assert_eq!(&resp[6..9], &[0x50, 0x01, 0x0C]);
        // 错误类别 = OBJECT(1)，错误码 = UNKNOWN_OBJECT(31)
        assert_eq!(&resp[9..11], &[0x91, 1]);
        assert_eq!(&resp[11..13], &[0x91, 31]);
    }

    #[test]
    fn who_is_gives_i_am() {
        let c = cfg();
        let p = empty_plan();
        // 无应答请求 1 0（Who-Is），NPDU 里不期待应答
        let req = vec![0x81, 0x0B, 0x00, 0x08, 0x01, 0x00, 0x10, 0x08];
        let resp = handle_datagram(&c, &p, &req).expect("应当回 I-Am");
        assert_eq!(&resp[6..8], &[0x10, 0x00]);
        // I-Am：对象标识（0xC4 后 4 字节）
        assert_eq!(resp[8], 0xC4);
        let raw = u32::from_be_bytes([resp[9], resp[10], resp[11], resp[12]]);
        assert_eq!(raw >> 22, OT_DEVICE as u32);
        assert_eq!(raw & 0x3F_FFFF, 1001);
    }

    #[test]
    fn who_is_out_of_range_is_silent() {
        let c = cfg();
        let p = empty_plan();
        // low=2000 high=3000，本机 1001 不在范围 → 不回
        let mut req = vec![0x81, 0x0B, 0x00, 0x00, 0x01, 0x00, 0x10, 0x08];
        req.extend(app_unsigned(2000));
        req.extend(app_unsigned(3000));
        let len = req.len();
        req[2] = (len >> 8) as u8;
        req[3] = (len & 0xFF) as u8;
        assert!(handle_datagram(&c, &p, &req).is_none());
    }

    #[test]
    fn unknown_service_is_rejected() {
        let c = cfg();
        let p = empty_plan();
        // 服务 0x1E（Flow 之类），我们没实现
        let mut apdu = vec![0x00, 0x05, 0x02, 0x1E];
        apdu.extend(ctx_objid(0, OT_DEVICE, 1001));
        let mut req = vec![0x81, 0x0A, 0x00, 0x00, 0x01, 0x00];
        req.extend(apdu);
        let len = req.len();
        req[2] = (len >> 8) as u8;
        req[3] = (len & 0xFF) as u8;
        let resp = handle_datagram(&c, &p, &req).expect("应当回 Reject");
        assert_eq!(&resp[6..9], &[0x60, 0x02, REJECT_UNRECOGNIZED_SERVICE]);
    }

    #[test]
    fn write_device_is_denied() {
        let c = cfg();
        let p = empty_plan();
        let mut apdu = vec![0x00, 0x05, 0x03, 15];
        apdu.extend(ctx_objid(0, OT_DEVICE, 1001));
        apdu.extend(ctx_enum(1, PROP_OBJECT_NAME));
        apdu.push(opening(3));
        apdu.extend(app_char("x"));
        apdu.push(closing(3));
        let mut req = vec![0x81, 0x0A, 0x00, 0x00, 0x01, 0x04];
        req.extend(apdu);
        let len = req.len();
        req[2] = (len >> 8) as u8;
        req[3] = (len & 0xFF) as u8;
        let resp = handle_datagram(&c, &p, &req).expect("应当回错误");
        assert_eq!(resp[6], 0x50);
        assert_eq!(&resp[11..13], &[0x91, ERR_WRITE_ACCESS_DENIED as u8]);
    }

    #[test]
    fn rpm_reads_two_properties() {
        let c = cfg();
        let p = empty_plan();
        // 请求：设备 1001 的 75（对象标识）与 77（对象名）
        let mut apdu = vec![0x00, 0x05, 0x07, 14];
        apdu.extend(ctx_objid(0, OT_DEVICE, 1001));
        apdu.push(opening(1));
        apdu.extend(ctx_enum(0, PROP_OBJECT_IDENTIFIER));
        apdu.extend(ctx_enum(0, PROP_OBJECT_NAME));
        apdu.push(closing(1));
        let mut req = vec![0x81, 0x0A, 0x00, 0x00, 0x01, 0x00];
        req.extend(apdu);
        let len = req.len();
        req[2] = (len >> 8) as u8;
        req[3] = (len & 0xFF) as u8;
        let resp = handle_datagram(&c, &p, &req).expect("应当回 RPM 应答");
        assert_eq!(&resp[6..9], &[0x30, 0x07, 14]);
        // 每条属性的值都用 tag 4 包（RPM 里 propertyValue 是 [4] → 0x4E/0x4F）
        assert_eq!(resp.iter().filter(|b| **b == 0x4E).count(), 2);
        assert_eq!(resp.iter().filter(|b| **b == 0x4F).count(), 2);
        // 对象名是 s7gw-test
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("s7gw-test"), "应答里应带设备名");
    }

    #[test]
    fn typed_conversion() {
        assert!(matches!(to_typed(DataType::Bool, 1.0), Value::Bool(true)));
        assert!(matches!(to_typed(DataType::Int, -3.2), Value::I16(-3)));
        assert!(matches!(to_typed(DataType::Word, 70000.0), Value::U16(65535)));
    }
}
