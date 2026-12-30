//! IEC 60870-5-104 **从站**（M3）。
//!
//! ## 干什么
//!
//! 把网关采到的点位当成变电站的"遥测/遥信"，让电力调度主站（SCADA、南自/许继一类）
//! 通过 2404 端口来总召唤、订阅变化、下发遥控。原版 `iec104_Server.py` 就是干这个的。
//!
//! ## 点位怎么映射（与原版 `main_iec104()` 一致）
//!
//! | 点表类型 | ASDU 类型 | 说明 |
//! |---|---|---|
//! | `bool` | `0x01` M_SP_NA_1 | 单点遥信，1 字节 SIQ |
//! | `int/word/byte` | `0x0B` M_ME_NB_1 | 标度化遥测，2 字节有符号 + QDS |
//! | `real/dint/dword` | `0x0D` M_ME_NC_1 | 短浮点遥测，4 字节 f32 + QDS |
//!
//! IOA（信息对象地址）取自点表第 6 列；**该列为空或 0 的点不上 104**（原版同样跳过）。
//! 同一个 IOA 重复出现是配置错误：启动时告警并只保留第一个。
//!
//! ## 遥控怎么回来
//!
//! | 下发类型 | 对应点位 | 落地动作 |
//! |---|---|---|
//! | `0x2D` C_SC_NA_1 单点命令 | `bool` | SCO bit0 → 写 PLC |
//! | `0x31` C_SE_NB_1 设定值（标度化） | `int/word/byte` | i16 → 写 PLC |
//! | `0x32` C_SE_NC_1 设定值（短浮点） | `real/dint/dword` | f32 → 写 PLC |
//!
//! 只读点位、I 区点位、IOA 不存在 → 回 COT=47（未知信息对象地址），**不执行写入**。
//!
//! ## 与原版的差异（都是修正，不是偷懒）
//!
//! 1. 原版在遥控确认时先发 `COT=7` 再发一帧 `COT=10`（激活终止）——标准里遥控只有激活确认，
//!    多一帧会让部分主站判为"命令流程异常"。本版只发 `COT=7`。
//! 2. 原版把 S 帧/U 帧按十六进制字符串硬编码比对（`680407000000`）且拒答可变长度 TESTFR。
//!    本版按控制域解析，任何合法 U 帧都应答。
//! 3. 原版变化上报比较的是"上一轮广播时的快照"，多个主站共用一份；本版**每个连接独立记录已发送值**，
//!    新接入的主站不会漏掉接入前的状态（它总召唤就能拿全量，变化也按自己的基线算）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, error, info, warn};

use s7gw_core::{AppConfig, DataType, Gateway, PlcState, Value};

// =====================================================================
// 常量
// =====================================================================

/// 单点遥信
const T_M_SP_NA_1: u8 = 0x01;
/// 标度化遥测
const T_M_ME_NB_1: u8 = 0x0B;
/// 短浮点遥测
const T_M_ME_NC_1: u8 = 0x0D;
/// 单点命令
const T_C_SC_NA_1: u8 = 0x2D;
/// 设定值命令（标度化）
const T_C_SE_NB_1: u8 = 0x31;
/// 设定值命令（短浮点）
const T_C_SE_NC_1: u8 = 0x32;
/// 总召唤
const T_C_IC_NA_1: u8 = 0x64;

/// 传送原因
const COT_SPONT: u8 = 3;
const COT_ACT: u8 = 6;
const COT_ACTCON: u8 = 7;
const COT_ACTTERM: u8 = 10;
const COT_INROGEN: u8 = 20;
const COT_UNKNOWN_IOA: u8 = 47;

/// 每帧最大对象数（保证 ASDU 不超过 249 字节：3 字节 IOA + 信息体）
const CHUNK_SINGLE: usize = 60;
const CHUNK_SCALED: usize = 40;
const CHUNK_FLOAT: usize = 30;

/// 变化上报扫描周期
const TICK: Duration = Duration::from_millis(200);

// =====================================================================
// 配置
// =====================================================================

/// 104 从站配置
#[derive(Debug, Clone)]
pub struct Iec104Config {
    /// 监听地址
    pub bind: String,
    /// 监听端口（标准 2404）
    pub port: u16,
    /// 公共地址（ASDU 的 COA，站地址），默认 1
    pub coa: u16,
}

impl Iec104Config {
    /// 从 config.ini 读取；`iec104使能` 不为 1 时返回 `Ok(None)`
    pub fn from_app(cfg: &AppConfig) -> Result<Option<Self>, String> {
        let enabled = cfg.get("iec104使能").map(|v| v.trim() == "1").unwrap_or(false);
        if !enabled {
            return Ok(None);
        }
        let port: u16 = cfg
            .get("iec104端口")
            .map(|v| v.trim().parse().map_err(|_| format!("`iec104端口` 不是整数: {v}")))
            .transpose()?
            .unwrap_or(2404);
        let bind = cfg.get("iec104地址").map(|v| v.trim().to_string()).unwrap_or_else(|| "0.0.0.0".to_string());
        // 公共地址：原版写死 1，这里允许配；0xFFFF 是广播地址，不能配成站地址
        let coa = cfg
            .get("iec104公共地址")
            .or_else(|| cfg.get("iec104站地址"))
            .map(|v| v.trim().parse::<u16>().map_err(|_| format!("`iec104公共地址` 不是整数: {v}")))
            .transpose()?
            .unwrap_or(1);
        if coa == 0xFFFF {
            return Err("`iec104公共地址` 不能用 0xFFFF（广播地址）".to_string());
        }
        Ok(Some(Self { bind, port, coa }))
    }
}

// =====================================================================
// 点位规划
// =====================================================================

/// 一个 IOA 在 104 上的类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 单点遥信（bool）
    Single,
    /// 标度化遥测（int/word/byte）
    Scaled,
    /// 短浮点遥测（real）
    Float,
}

impl Kind {
    /// 由点表数据类型决定；`None` 表示该类型不上 104。
    ///
    /// **`dint` / `dword` 不上送**：104 的短浮点（M_ME_NC_1）只有 23 位有效数字，
    /// 32 位整数（如 123456789）转成 f32 会变成 123456792，主站显示的数值是错的，
    /// 而且错得不明显（前几位一样），运维很难发现。宁可不上送，让用户改用 real 点位
    /// 或按标度化（int）拆分，也不要给一条"看着对、其实错"的数据。
    pub fn of(dtype: DataType) -> Option<Self> {
        match dtype {
            DataType::Bool => Some(Kind::Single),
            DataType::Int | DataType::Word | DataType::Byte => Some(Kind::Scaled),
            DataType::Real => Some(Kind::Float),
            DataType::DInt | DataType::DWord => None,
        }
    }

    /// 上送用的 ASDU 类型
    fn type_id(self) -> u8 {
        match self {
            Kind::Single => T_M_SP_NA_1,
            Kind::Scaled => T_M_ME_NB_1,
            Kind::Float => T_M_ME_NC_1,
        }
    }

    /// 每帧对象数
    fn chunk(self) -> usize {
        match self {
            Kind::Single => CHUNK_SINGLE,
            Kind::Scaled => CHUNK_SCALED,
            Kind::Float => CHUNK_FLOAT,
        }
    }
}

/// 一个可上送的信息对象
#[derive(Debug, Clone)]
pub struct Obj {
    /// 信息对象地址
    pub ioa: u32,
    /// 104 类型
    pub kind: Kind,
    /// 所属 PLC 在 [`Plan::plcs`] 中的下标
    pub plc: usize,
    /// 点位在点表中的下标
    pub idx: usize,
    /// 是否允许下发
    pub writable: bool,
    /// 点位全名（日志用）
    pub name: String,
    /// 点表数据类型（下发的值要按它转换）
    pub dtype: DataType,
}

/// 全部点位的 104 规划（启动时算一次）
pub struct Plan {
    /// 对象列表（按点表顺序）
    pub objs: Vec<Obj>,
    /// PLC 运行态（与 `plc` 字段对齐）
    pub plcs: Vec<Arc<PlcState>>,
    /// IOA → objs 下标
    by_ioa: HashMap<u32, usize>,
}

impl Plan {
    /// 从网关生成规划
    pub fn build(gw: &Gateway) -> Self {
        let plcs: Vec<Arc<PlcState>> = gw.plcs().to_vec();
        let mut objs = Vec::new();
        let mut by_ioa: HashMap<u32, usize> = HashMap::new();
        for (pi, st) in plcs.iter().enumerate() {
            for (idx, p) in st.table().points.iter().enumerate() {
                let Some(ioa) = p.ioa.filter(|v| *v > 0) else {
                    continue;
                };
                if ioa > 0x00FF_FFFF {
                    warn!("点位 `{}` 的 IOA {ioa} 超过 3 字节范围（16777215），不上 104", p.name);
                    continue;
                }
                if by_ioa.contains_key(&ioa) {
                    warn!(
                        "IOA {ioa} 重复：点位 `{}` 与已注册点位冲突，已忽略（请检查点表第 6 列）",
                        p.name
                    );
                    continue;
                }
                // dint/dword 没有对应的 Kind（转短浮点会丢精度），跳过并提示。
                // dword 与西门子的 UDInt / UInt32 是同一类型，提示里一并写出来，
                // 免得现场以为"我写的是 udint，跟 dword 不一样"（v0.12.7）
                let Some(kind) = Kind::of(p.dtype) else {
                    info!(
                        "点位 `{}`（{}）不上 104：32 位整数（dint / dword·UDInt·UInt32）转短浮点会丢精度，请改用 real 点位或从 104 侧去掉该点",
                        p.name,
                        p.dtype.as_str()
                    );
                    continue;
                };
                by_ioa.insert(ioa, objs.len());
                objs.push(Obj {
                    ioa,
                    kind,
                    plc: pi,
                    idx,
                    writable: p.access.can_write() && p.addr.area.writable(),
                    name: p.full_name(st.name()),
                    dtype: p.dtype,
                });
            }
        }
        objs.sort_by_key(|o| o.ioa);
        by_ioa.clear();
        for (i, o) in objs.iter().enumerate() {
            by_ioa.insert(o.ioa, i);
        }
        Self { objs, plcs, by_ioa }
    }

    /// 按 IOA 找对象
    pub fn find(&self, ioa: u32) -> Option<&Obj> {
        self.by_ioa.get(&ioa).map(|i| &self.objs[*i])
    }

    /// 取某对象的当前值
    fn value_of(&self, obj: &Obj) -> Option<Value> {
        let snap = self.plcs[obj.plc].snapshot();
        snap.values.get(obj.idx).copied().flatten()
    }

    /// 计数（启动日志用）
    pub fn counts(&self) -> (usize, usize, usize) {
        let mut s = (0, 0, 0);
        for o in &self.objs {
            match o.kind {
                Kind::Single => s.0 += 1,
                Kind::Scaled => s.1 += 1,
                Kind::Float => s.2 += 1,
            }
        }
        s
    }
}

// =====================================================================
// 帧编码
// =====================================================================

/// I 帧（带 ASDU）
fn i_frame(tx: u16, rx: u16, asdu: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(asdu.len() + 6);
    v.push(0x68);
    v.push((asdu.len() + 4) as u8);
    let t = tx << 1;
    v.push((t & 0xFF) as u8);
    v.push((t >> 8) as u8);
    let r = rx << 1;
    v.push((r & 0xFF) as u8);
    v.push((r >> 8) as u8);
    v.extend_from_slice(asdu);
    v
}

/// S 帧（只确认接收序号）
fn s_frame(rx: u16) -> Vec<u8> {
    let r = rx << 1;
    vec![0x68, 0x04, 0x01, 0x00, (r & 0xFF) as u8, (r >> 8) as u8]
}

/// U 帧（STARTDT/STOPDT/TESTFR 的 或 应答）
fn u_frame(ctrl: u8) -> Vec<u8> {
    vec![0x68, 0x04, ctrl, 0x00, 0x00, 0x00]
}

/// 组一个 ASDU（SQ=0，逐个带 3 字节 IOA）
fn asdu(type_id: u8, cot: u8, coa: u16, objects: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut v = Vec::with_capacity(6 + objects.len() * 8);
    v.push(type_id);
    v.push(objects.len() as u8);
    v.push(cot & 0x3F); // 低字节：T/PN 置 0，只留原因
    v.push(0x00); // 高字节：源发站地址 O=0
    v.push((coa & 0xFF) as u8);
    v.push((coa >> 8) as u8);
    for (ioa, info) in objects {
        v.push((*ioa & 0xFF) as u8);
        v.push(((*ioa >> 8) & 0xFF) as u8);
        v.push(((*ioa >> 16) & 0xFF) as u8);
        v.extend_from_slice(info);
    }
    v
}

/// 把一个值编成对应类型的信息体（含质量位 QDS/SIQ）
///
/// `None`（本轮读数失败）不是"跳过"，而是**带 IV 位上报**：
/// 主站要能区分"值是 0"和"这个点坏了"，这是 104 的基本要求。
fn encode_info(kind: Kind, v: Option<Value>) -> Vec<u8> {
    match kind {
        Kind::Single => {
            let mut b = vec![0u8];
            match v {
                Some(x) => b[0] = if x.as_bool() { 0x01 } else { 0x00 },
                None => b[0] = 0x80, // IV
            }
            b
        }
        Kind::Scaled => {
            let mut b = Vec::with_capacity(3);
            match v {
                Some(x) => {
                    let n = match x {
                        Value::I16(n) => n,
                        Value::U16(n) => n as i16,
                        Value::U8(n) => n as i16,
                        Value::I32(n) => n.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        Value::U32(n) => n.min(i16::MAX as u32) as i16,
                        Value::F32(n) => n.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                        Value::Bool(b) => b as i16,
                    };
                    b.extend_from_slice(&n.to_le_bytes());
                    b.push(0x00);
                }
                None => {
                    b.extend_from_slice(&[0, 0]);
                    b.push(0x80);
                }
            }
            b
        }
        Kind::Float => {
            let mut b = Vec::with_capacity(5);
            match v {
                Some(x) => {
                    let f = match x {
                        Value::F32(n) => n,
                        Value::I16(n) => n as f32,
                        Value::U16(n) => n as f32,
                        Value::U8(n) => n as f32,
                        Value::I32(n) => n as f32,
                        Value::U32(n) => n as f32,
                        Value::Bool(b) => b as u8 as f32,
                    };
                    b.extend_from_slice(&f.to_le_bytes());
                    b.push(0x00);
                }
                None => {
                    b.extend_from_slice(&[0, 0, 0, 0]);
                    b.push(0x80);
                }
            }
            b
        }
    }
}

// =====================================================================
// 服务主体
// =====================================================================

/// 启动 104 从站（永不返回，除非监听失败）
pub async fn serve(
    cfg: Iec104Config,
    gw: Arc<Gateway>,
    mut shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let plan = Arc::new(Plan::build(&gw));
    let (s, m, f) = plan.counts();
    if plan.objs.is_empty() {
        warn!("IEC104 已启用，但点表里没有配置「IEC104地址」的点位，端口仍监听但无数据可上送");
    } else {
        info!(
            "IEC104 从站规划：单点遥信 {s} / 标度化遥测 {m} / 短浮点遥测 {f}，公共地址 {}",
            cfg.coa
        );
    }

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let listener = TcpListener::bind(&addr).await?;
    info!("IEC104 从站已监听 {addr}");

    let coa = cfg.coa;
    loop {
        let (sock, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(v) => v,
                Err(e) => {
                    // 单次 accept 失败（句柄耗尽等）不该让整个服务退出
                    error!("IEC104 accept 失败: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            // 热重启：先关监听，再把存量主站连接一起断掉（见 session 里的同名分支）
            _ = shut.changed() => {
                info!("IEC104 收到热重启信号，关闭监听");
                return Ok(());
            }
        };
        info!("IEC104 主站接入 {peer}");
        let plan = Arc::clone(&plan);
        let conn_shut = shut.clone();
        tokio::spawn(async move {
            if let Err(e) = session(sock, plan, coa, conn_shut).await {
                debug!("IEC104 连接 {peer} 结束: {e}");
            }
            info!("IEC104 主站断开 {peer}");
        });
    }
}

/// 单个主站连接
async fn session(
    mut sock: TcpStream,
    plan: Arc<Plan>,
    coa: u16,
    mut shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut st = SessionState {
        tx: 0,
        rx: 0,
        started: false,
        last: vec![None; plan.objs.len()],
        coa,
    };
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // 读缓冲（v0.8.3 修复）
    //
    // 原写法把 `read_frame`（内部两次 read_exact）放在 select! 里，每 200ms 的 tick 会把它取消，
    // 而 read_exact 已经读进来的半个帧随 future 一起丢掉 —— 下一次从流中间开始找 0x68，
    // 校验必然失败，连接被关掉。现场表现就是"104 主站时不时掉线"。
    //
    // 现在改成：用 cancel-safe 的 `read` 往缓冲里追加，再从缓冲里切完整帧。
    // 被 tick 打断最多是"这一轮没读到"，绝不丢字节。
    let mut rbuf: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    loop {
        if *shut.borrow() {
            return Ok(()); // 连接建立得比停止信号晚（watch 只报新变化）
        }
        tokio::select! {
            biased;
            r = sock.read(&mut tmp) => {
                let n = r?;
                if n == 0 {
                    return Ok(()); // 主站正常关闭
                }
                rbuf.extend_from_slice(&tmp[..n]);
                // 一次 read 可能带回多帧：把所有完整帧依次处理掉
                while let Some(frame) = take_frame(&mut rbuf)? {
                    st.handle(&frame, &plan, &mut sock).await?;
                }
            }
            _ = ticker.tick() => {
                if st.started {
                    for f in st.changes(&plan) {
                        sock.write_all(&f).await?;
                    }
                }
            }
            // 热重启：直接返回 → socket 被 drop → 主站侧立刻显示连接断开
            _ = shut.changed() => {
                info!("IEC104 热重启，关闭主站连接");
                return Ok(());
            }
        }
    }
}

/// 从读缓冲里取出一个完整 APDU（返回内容不含 0x68 与长度字节）
///
/// 不足一帧返回 `Ok(None)`，等下一次 read 补齐；起始字节不对才报错。
fn take_frame(buf: &mut Vec<u8>) -> std::io::Result<Option<Vec<u8>>> {
    if buf.len() < 2 {
        return Ok(None);
    }
    if buf[0] != 0x68 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("APDU 起始字节不是 0x68 而是 0x{:02X}", buf[0]),
        ));
    }
    let len = buf[1] as usize;
    if buf.len() < 2 + len {
        return Ok(None); // 帧还没收全，留着等下次
    }
    let body: Vec<u8> = buf[2..2 + len].to_vec();
    buf.drain(..2 + len);
    Ok(Some(body))
}

/// 读一个完整 APDU（0x68 + 长度 + 内容）
///
/// v0.8.3 起 session 改用缓冲 + [`take_frame`]（read_exact 被 select! 取消会丢字节），
/// 这个函数只留给单测和外部调用点，别在 select! 里直接 await 它。
#[allow(dead_code)]
async fn read_frame(sock: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut head = [0u8; 2];
    sock.read_exact(&mut head).await?;
    if head[0] != 0x68 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("APDU 起始字节不是 0x68 而是 0x{:02X}", head[0]),
        ));
    }
    let mut body = vec![0u8; head[1] as usize];
    sock.read_exact(&mut body).await?;
    Ok(body)
}

/// 从 APDU 内容（已去掉 `0x68` 与长度字节）里切出 ASDU
///
/// 控制域固定 4 字节，ASDU 从第 5 个字节开始。**这里少算 2 字节就会把总召唤的
/// 类型号 0x64 读成 COT 低位，表现为"主站总召唤后一帧都不回"**，所以单独抽出来测。
fn asdu_of(payload: &[u8]) -> &[u8] {
    if payload.len() <= 4 {
        &[]
    } else {
        &payload[4..]
    }
}

/// 每个连接的收发序号与已发送值
struct SessionState {
    /// 本端发送序号（I 帧计数，0~32767）
    tx: u16,
    /// 期望收到的对端序号
    rx: u16,
    /// 是否已收到 STARTDT 激活
    started: bool,
    /// 上次发给这个主站的值（变化上报的基线）
    last: Vec<Option<Value>>,
    /// 公共地址
    coa: u16,
}

impl SessionState {
    fn next_tx(&mut self) -> u16 {
        let v = self.tx & 0x7FFF;
        self.tx = (self.tx + 1) & 0x7FFF;
        v
    }

    /// 处理一帧（确认帧与本端应答直接写 socket）
    async fn handle(
        &mut self,
        payload: &[u8],
        plan: &Plan,
        sock: &mut TcpStream,
    ) -> std::io::Result<()> {
        if payload.len() < 4 {
            return Ok(());
        }
        let c0 = payload[0];
        // I 帧：控制域最低位为 0
        if c0 & 0x01 == 0 {
            let peer_tx = (((payload[1] as u16) << 8) | payload[0] as u16) >> 1;
            self.rx = (peer_tx + 1) & 0x7FFF;
            let asdu = asdu_of(payload);
            if !asdu.is_empty() {
                self.handle_asdu(asdu, plan, sock).await?;
            }
            // 收到 I 帧必须回 S 帧确认，否则主站侧 k 窗口会堵死（表现为"上送几帧后突然没了"）
            sock.write_all(&s_frame(self.rx)).await?;
            return Ok(());
        }
        // S 帧：只确认，不需要回
        if c0 & 0x03 == 0x01 {
            return Ok(());
        }
        // U 帧
        match c0 {
            0x07 => {
                self.started = true;
                info!("IEC104 收到 STARTDT 激活，开始数据传送");
                sock.write_all(&u_frame(0x0B)).await?;
            }
            0x13 => {
                self.started = false;
                info!("IEC104 收到 STOPDT 激活，暂停数据传送");
                sock.write_all(&u_frame(0x23)).await?;
            }
            0x43 => sock.write_all(&u_frame(0x83)).await?,
            other => debug!("IEC104 未知 U 帧 0x{other:02X}，忽略"),
        }
        Ok(())
    }

    /// 处理 ASDU
    async fn handle_asdu(
        &mut self,
        asdu: &[u8],
        plan: &Plan,
        sock: &mut TcpStream,
    ) -> std::io::Result<()> {
        if asdu.len() < 6 {
            return Ok(());
        }
        let type_id = asdu[0];
        let cot = asdu[2] & 0x3F;
        let coa = u16::from_le_bytes([asdu[4], asdu[5]]);
        if coa != self.coa && coa != 0xFFFF {
            debug!("IEC104 公共地址不匹配（收到 {coa}，本站 {}），忽略", self.coa);
            return Ok(());
        }

        match type_id {
            // 总召唤
            T_C_IC_NA_1 => {
                if cot != COT_ACT || asdu.len() < 9 {
                    return Ok(());
                }
                let ioa = u32::from_le_bytes([asdu[6], asdu[7], asdu[8], 0]);
                info!("IEC104 收到总召唤（IOA {ioa}）");
                // 1) 激活确认
                self.write_raw(sock, asdu, COT_ACTCON, &asdu[6..]).await?;
                // 2) 全量数据
                self.write_all_points(sock, plan).await?;
                // 3) 激活终止
                self.write_raw(sock, asdu, COT_ACTTERM, &asdu[6..]).await?;
            }
            // 遥控 / 设定值
            T_C_SC_NA_1 | T_C_SE_NB_1 | T_C_SE_NC_1 => {
                if cot != COT_ACT || asdu.len() < 10 {
                    return Ok(());
                }
                let ioa = u32::from_le_bytes([asdu[6], asdu[7], asdu[8], 0]);
                let info = &asdu[9..];
                let Some(obj) = plan.find(ioa) else {
                    warn!("IEC104 遥控 IOA {ioa} 不存在，回未知地址");
                    self.write_raw(sock, asdu, COT_UNKNOWN_IOA, &asdu[6..]).await?;
                    return Ok(());
                };
                if !obj.writable {
                    warn!("IEC104 遥控 IOA {ioa}（{}）不可写，拒绝", obj.name);
                    self.write_raw(sock, asdu, COT_UNKNOWN_IOA, &asdu[6..]).await?;
                    return Ok(());
                }
                // SELECT（选择）只回确认，不执行
                let select = info.first().map(|b| b & 0x80 != 0).unwrap_or(false);
                self.write_raw(sock, asdu, COT_ACTCON, &asdu[6..]).await?;
                if select {
                    debug!("IEC104 IOA {ioa} 是选择命令，只确认不执行");
                    return Ok(());
                }
                match decode_command(type_id, obj.dtype, info) {
                    Some(v) => {
                        let st = &plan.plcs[obj.plc];
                        match st.write_point(obj.idx, v) {
                            Ok(()) => info!(
                                target: "write",
                                "IEC104 下发 {} = {}",
                                obj.name,
                                v.display()
                            ),
                            Err(e) => warn!("IEC104 下发 {} 失败: {e}", obj.name),
                        }
                    }
                    None => warn!("IEC104 遥控 IOA {ioa} 命令体长度不足，已忽略"),
                }
            }
            _ => debug!("IEC104 未处理的 ASDU 类型 0x{type_id:02X}，忽略"),
        }
        Ok(())
    }

    /// 按原请求的类型/对象回一帧（确认与错误原因都用它）
    async fn write_raw(
        &mut self,
        sock: &mut TcpStream,
        orig_asdu: &[u8],
        cot: u8,
        objects_bytes: &[u8],
    ) -> std::io::Result<()> {
        let mut v = Vec::with_capacity(objects_bytes.len() + 8);
        v.push(orig_asdu[0]); // 类型
        v.push(orig_asdu[1]); // VSQ 原样
        v.push(cot & 0x3F);
        v.push(0x00);
        v.push(orig_asdu[4]);
        v.push(orig_asdu[5]);
        v.extend_from_slice(objects_bytes);
        let tx = self.next_tx();
        sock.write_all(&i_frame(tx, self.rx, &v)).await
    }

    /// 变化上报：与本连接上次发送值比较
    fn changes(&mut self, plan: &Plan) -> Vec<Vec<u8>> {
        let mut per_kind: [Vec<(u32, Vec<u8>)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for (i, obj) in plan.objs.iter().enumerate() {
            let cur = plan.value_of(obj);
            let changed = match (&self.last[i], &cur) {
                (Some(a), Some(b)) => !a.same_as(b),
                (None, Some(_)) => true,
                // 从有值变成无值（采集中断）：也报一次，带 IV 位
                (Some(_), None) => true,
                (None, None) => false,
            };
            if !changed {
                continue;
            }
            self.last[i] = cur;
            let slot = match obj.kind {
                Kind::Single => 0,
                Kind::Scaled => 1,
                Kind::Float => 2,
            };
            per_kind[slot].push((obj.ioa, encode_info(obj.kind, cur)));
        }

        let mut out = Vec::new();
        for (slot, items) in per_kind.iter().enumerate() {
            if items.is_empty() {
                continue;
            }
            let kind = match slot {
                0 => Kind::Single,
                1 => Kind::Scaled,
                _ => Kind::Float,
            };
            for chunk in items.chunks(kind.chunk()) {
                let a = asdu(kind.type_id(), COT_SPONT, self.coa, chunk);
                out.push(i_frame(self.next_tx(), self.rx, &a));
            }
        }
        out
    }

    /// 全量上送（总召唤用）
    async fn write_all_points(&mut self, sock: &mut TcpStream, plan: &Plan) -> std::io::Result<()> {
        let mut per_kind: [Vec<(u32, Vec<u8>)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for (i, obj) in plan.objs.iter().enumerate() {
            let cur = plan.value_of(obj);
            self.last[i] = cur;
            let slot = match obj.kind {
                Kind::Single => 0,
                Kind::Scaled => 1,
                Kind::Float => 2,
            };
            per_kind[slot].push((obj.ioa, encode_info(obj.kind, cur)));
        }
        for (slot, items) in per_kind.iter().enumerate() {
            if items.is_empty() {
                continue;
            }
            let kind = match slot {
                0 => Kind::Single,
                1 => Kind::Scaled,
                _ => Kind::Float,
            };
            for chunk in items.chunks(kind.chunk()) {
                let a = asdu(kind.type_id(), COT_INROGEN, self.coa, chunk);
                let tx = self.next_tx();
                sock.write_all(&i_frame(tx, self.rx, &a)).await?;
            }
        }
        Ok(())
    }
}

/// 把命令体解码成点位值（按点表类型收窄）
fn decode_command(type_id: u8, dtype: DataType, info: &[u8]) -> Option<Value> {
    match type_id {
        T_C_SC_NA_1 => info.first().map(|b| Value::Bool(b & 0x01 != 0)),
        T_C_SE_NB_1 => {
            if info.len() < 2 {
                return None;
            }
            let raw = i16::from_le_bytes([info[0], info[1]]);
            Some(match dtype {
                DataType::Word => Value::U16(raw as u16),
                DataType::Byte => Value::U8(raw.clamp(0, 255) as u8),
                _ => Value::I16(raw),
            })
        }
        T_C_SE_NC_1 => {
            if info.len() < 4 {
                return None;
            }
            let f = f32::from_le_bytes([info[0], info[1], info[2], info[3]]);
            Some(match dtype {
                DataType::DInt => Value::I32(f.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32),
                DataType::DWord => Value::U32(f.round().clamp(0.0, u32::MAX as f32) as u32),
                DataType::Real => Value::F32(f),
                _ => Value::F32(f),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i_frame_layout() {
        let f = i_frame(5, 3, &[0x01, 0x01, 0x14, 0x00, 0x01, 0x00]);
        assert_eq!(f[0], 0x68);
        assert_eq!(f[1] as usize, f.len() - 2);
        // tx=5 → 0x000A；rx=3 → 0x0006
        assert_eq!(&f[2..4], &[0x0A, 0x00]);
        assert_eq!(&f[4..6], &[0x06, 0x00]);
    }

    #[test]
    fn asdu_has_3_byte_ioa() {
        let a = asdu(T_M_SP_NA_1, COT_SPONT, 1, &[(0x010203, vec![0x01])]);
        assert_eq!(a[0], T_M_SP_NA_1);
        assert_eq!(a[1], 1); // 1 个对象
        assert_eq!(a[2], COT_SPONT);
        assert_eq!(&a[4..6], &[0x01, 0x00]); // COA=1
        assert_eq!(&a[6..9], &[0x03, 0x02, 0x01]); // IOA 小端 3 字节
        assert_eq!(a[9], 0x01);
    }

    #[test]
    fn scaled_and_float_info_sizes() {
        assert_eq!(encode_info(Kind::Single, Some(Value::Bool(true))), vec![0x01]);
        let s = encode_info(Kind::Scaled, Some(Value::I16(-2)));
        assert_eq!(s, vec![0xFE, 0xFF, 0x00]);
        let f = encode_info(Kind::Float, Some(Value::F32(1.5)));
        assert_eq!(f.len(), 5);
        assert_eq!(&f[..4], &1.5f32.to_le_bytes());
        assert_eq!(f[4], 0x00);
    }

    #[test]
    fn invalid_value_sets_iv() {
        assert_eq!(encode_info(Kind::Single, None), vec![0x80]);
        assert_eq!(encode_info(Kind::Scaled, None)[2], 0x80);
        assert_eq!(encode_info(Kind::Float, None)[4], 0x80);
    }

    #[test]
    fn asdu_starts_after_4_byte_control() {
        // 真实的"总召唤激活"APDU 内容（68 0D 之后的部分）
        let payload = [0x01, 0x00, 0x06, 0x00, 0x64, 0x01, 0x06, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];
        let asdu = asdu_of(&payload);
        assert_eq!(asdu[0], T_C_IC_NA_1); // 类型号，不是 COT
        assert_eq!(asdu[2] & 0x3F, COT_ACT);
        // 只有控制域（U 帧/S 帧）时不返回 ASDU
        assert!(asdu_of(&[0x07, 0x00, 0x00, 0x00]).is_empty());
    }

    #[test]
    fn command_decoding() {
        assert_eq!(
            decode_command(T_C_SC_NA_1, DataType::Bool, &[0x01, 0x00]),
            Some(Value::Bool(true))
        );
        assert_eq!(
            decode_command(T_C_SE_NB_1, DataType::Int, &[0x38, 0xFF, 0x00]),
            Some(Value::I16(-200))
        );
        let bytes = 12.5f32.to_le_bytes();
        assert_eq!(
            decode_command(T_C_SE_NC_1, DataType::Real, &[bytes[0], bytes[1], bytes[2], bytes[3], 0]),
            Some(Value::F32(12.5))
        );
        // 长度不足不 panic
        assert_eq!(decode_command(T_C_SE_NC_1, DataType::Real, &[0x00]), None);
    }

    #[test]
    fn kind_mapping() {
        assert_eq!(Kind::of(DataType::Bool), Some(Kind::Single));
        assert_eq!(Kind::of(DataType::Word), Some(Kind::Scaled));
        assert_eq!(Kind::of(DataType::Real), Some(Kind::Float));
        // 32 位整数不上 104（短浮点只有 23 位有效数字，会静默丢精度）
        assert_eq!(Kind::of(DataType::DWord), None);
        assert_eq!(Kind::of(DataType::DInt), None);
    }
}
