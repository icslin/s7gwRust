//! Modbus TCP 从站（服务端）。
//!
//! ## 为什么自己写而不是用 `tokio-modbus`
//!
//! 服务端只需要 8 个功能码 + MBAP 拆帧，代码量约 300 行；而我们的数据源是**内存快照**
//! （已经有寄存器数组了），用现成框架反而要写一堆适配层，还得跟着它的版本 API 走。
//! 自己写的好处：异常码语义可控（能明确区分"点位只读""PLC 离线""32 位点位要整块写"），
//! 现场用 Modbus Poll 抓异常码就能直接定位到是哪类问题。
//!
//! ## 单元号（Unit ID）的用法
//!
//! 一个 502 端口对外**同时服务多台 PLC**：`config.ini` 里每台 PLC 的第 2 个字段就是它的
//! Modbus ID，主站请求里的单元号决定读的是哪台。单元号 0 表示"唯一那台 PLC"
//! （只配了一台时方便调试）。
//!
//! ## 32 位点位（dint / dword / real）
//!
//! 占两个寄存器、**高字在前**。写必须用 FC16 一次写两个寄存器；
//! 用 FC6 只写其中一个字会被拒绝（返回异常码 02），否则会先写进去半截垃圾值。

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use s7gw_core::{regs_to_value, Gateway, PlcState, Snapshot, Value};

use crate::pdu::*;

/// 单个连接的读超时：主站挂掉后连接不会一直占着
const IO_TIMEOUT: Duration = Duration::from_secs(120);

/// 启动从站
///
/// `shut`：VC 0.6 起的**热重启信号**。热重启时如果只 abort 监听任务，已建立的主站连接会
/// 留在内核里继续用旧配置应答——现场表现是"端口改了、程序说重启了，但 Modbus Poll 那边
/// 还是正常连接的"，必须手动断开重连才刷新状态。所以监听循环和每条连接都监听这个信号，
/// 收到后主动 drop socket（对端立刻看到 FIN），客户端会明确显示"断开"。
pub async fn serve(
    bind: &str,
    port: u16,
    gw: Arc<Gateway>,
    mut shut: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let addr = format!("{bind}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    info!("Modbus TCP 从站已监听 {addr}（从站 ID: {}）", unit_list(&gw));
    loop {
        let (stream, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(v) => v,
                Err(e) => {
                    warn!("Modbus accept 失败: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            _ = shut.changed() => {
                // 返回后 supervisor 会重启本服务；监听套接字随本函数返回而释放
                info!("Modbus 收到热重启信号，关闭监听");
                return Ok(());
            }
        };
        let gw = Arc::clone(&gw);
        let conn_shut = shut.clone();
        tokio::spawn(async move {
            debug!("Modbus 主站接入 {peer}");
            if let Err(e) = handle_conn(stream, gw, peer, conn_shut).await {
                debug!("Modbus 连接 {peer} 结束: {e}");
            }
        });
    }
}

fn unit_list(gw: &Gateway) -> String {
    gw.plcs()
        .iter()
        .map(|p| format!("{}={}", p.mb_id(), p.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 单条连接：循环"读一帧 → 处理 → 回一帧"
///
/// 热重启时会立刻返回（socket 被 drop，主站侧马上显示断开），
/// 而不是等 120 秒读超时——否则改完端口，旧连接还会在新进程里"假装在线"。
async fn handle_conn(
    mut stream: TcpStream,
    gw: Arc<Gateway>,
    peer: std::net::SocketAddr,
    mut shut: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let mut hdr = [0u8; MBAP_LEN];
    let mut frames: u64 = 0;

    loop {
        // 本连接建立得比"停止信号"晚时，changed() 不会触发（watch 只报新变化），先查一次
        if *shut.borrow() {
            return Err("服务热重启，连接已关闭".to_string());
        }
        // 头
        let head = tokio::select! {
            r = tokio::time::timeout(IO_TIMEOUT, stream.read_exact(&mut hdr)) => r,
            _ = shut.changed() => return Err("服务热重启，连接已关闭".to_string()),
        };
        match head {
            Err(_) => return Err("读超时".to_string()),
            Ok(Err(e)) => return Err(format!("读 MBAP 头失败: {e}")),
            Ok(Ok(_)) => {}
        }
        let (tid, unit, pdu_len) = parse_header(&hdr)?;
        // PDU：同样必须有超时。对端发完 7 字节头就消失（网线松、交换机掉电、上位机被强杀）
        // 时，这里不设上限会永久停在 read_exact，一个连接泄漏一个句柄 + 一个任务，
        // 几个月下来句柄耗尽，表现是"程序在跑但新连接连不上"。
        let mut pdu = vec![0u8; pdu_len];
        let body = tokio::select! {
            r = tokio::time::timeout(IO_TIMEOUT, stream.read_exact(&mut pdu)) => Some(r),
            _ = shut.changed() => None,
        };
        match body {
            None => return Err("服务热重启，连接已关闭".to_string()),
            Some(Err(_)) => return Err("读 PDU 超时（对端只发了帧头）".to_string()),
            Some(Ok(Err(e))) => return Err(format!("读 PDU 失败: {e}")),
            // 借用到此结束，pdu 可以安全交出所有权
            Some(Ok(Ok(_))) => {}
        }

        let resp = dispatch(&gw, unit, &pdu);
        stream
            .write_all(&build_frame(tid, unit, &resp))
            .await
            .map_err(|e| format!("写应答失败: {e}"))?;

        frames += 1;
        if frames == 1 {
            debug!(
                "{peer} 首帧: unit={unit} fc=0x{:02x} → 应答 {} 字节",
                pdu.first().copied().unwrap_or(0),
                resp.len()
            );
        }
    }
}

/// 解析单元号 → 目标 PLC
fn resolve(gw: &Gateway, unit: u8) -> Option<Arc<PlcState>> {
    if unit == 0 {
        // 0 号：只有一台 PLC 时兜底，方便调试（多台时必须用真实 ID）
        return gw.plcs().first().cloned();
    }
    gw.by_mb_id(unit)
}

/// 处理一条 PDU，返回应答 PDU（正常或异常）
fn dispatch(gw: &Gateway, unit: u8, pdu: &[u8]) -> Vec<u8> {
    let fc = pdu.first().copied().unwrap_or(0);
    let Some(st) = resolve(gw, unit) else {
        // v0.10.4：单元号没配 PLC 属于"上位机扫站"的常态（扫描工具会从 1 试到 255），
        // 每个号打一条 WARN 会把 run.log 刷满，而且现场无从处理。
        // 只在 -vv（debug）时才输出，方便调试自己确认"到底扫了哪些号"。
        debug!("Modbus 请求的单元号 {unit} 没有对应 PLC（已配置: {}）", unit_list(gw));
        return exception(fc, EX_GATEWAY_NO_RESPONSE);
    };
    let snap = st.snapshot();

    // PLC 离线时读请求返回异常码 0x0B（Gateway Target Device Failed To Respond）。
    //
    // 为什么不按老做法"回一包 0"：很多上位机（组态王、触摸屏、PLC 主站）不会因为你回
    // 0 就认为读失败，它会把 0 当成真实测量值，直接驱动连锁逻辑——现场后果比通讯报错严重得多。
    // 回异常码后主站会显示"通讯失败/读超时"，一眼就知道是网关到 PLC 这段断了。
    let is_read = matches!(
        fc,
        FC_READ_COILS | FC_READ_DISCRETE | FC_READ_HOLDING | FC_READ_INPUT
    );
    if !snap.online && is_read {
        return exception(fc, EX_GATEWAY_NO_RESPONSE);
    }

    match fc {
        FC_READ_COILS | FC_READ_DISCRETE => read_coils(&st, &snap, fc, pdu),
        FC_READ_HOLDING | FC_READ_INPUT => read_regs(&st, &snap, fc, pdu),
        FC_WRITE_COIL => write_coil(&st, &snap, pdu),
        FC_WRITE_REG => write_reg(&st, &snap, pdu),
        FC_WRITE_COILS => write_coils(&st, &snap, pdu),
        FC_WRITE_REGS => write_regs(&st, &snap, pdu),
        _ => {
            warn!("不支持的 Modbus 功能码 0x{fc:02x}");
            exception(fc, EX_ILLEGAL_FUNCTION)
        }
    }
}

// =====================================================================
// 读
// =====================================================================

fn read_coils(st: &PlcState, snap: &Snapshot, fc: u8, pdu: &[u8]) -> Vec<u8> {
    let (Some(addr), Some(qty)) = (u16_at(pdu, 1), u16_at(pdu, 3)) else {
        return exception(fc, EX_ILLEGAL_VALUE);
    };
    if qty == 0 || qty > 2000 {
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    let map = st.mb_map();
    if addr as u32 + qty as u32 > map.coil_count as u32 {
        return exception(fc, EX_ILLEGAL_ADDRESS);
    }

    let mut bits = vec![0u8; ((qty as usize) + 7) / 8];
    for i in 0..qty as u16 {
        let Some(e) = map.coil_at(addr + i) else { continue };
        let on = snap
            .values
            .get(e.point)
            .and_then(|v| *v)
            .map(|v| v.as_bool())
            .unwrap_or(false);
        if on {
            bits[(i / 8) as usize] |= 1u8 << (i % 8);
        }
    }
    let mut resp = Vec::with_capacity(2 + bits.len());
    resp.push(fc);
    resp.push(bits.len() as u8);
    resp.extend_from_slice(&bits);
    resp
}

fn read_regs(st: &PlcState, snap: &Snapshot, fc: u8, pdu: &[u8]) -> Vec<u8> {
    let (Some(addr), Some(qty)) = (u16_at(pdu, 1), u16_at(pdu, 3)) else {
        return exception(fc, EX_ILLEGAL_VALUE);
    };
    if qty == 0 || qty > 125 {
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    let regs = snapshot_regs(st, snap);
    if addr as usize + qty as usize > regs.len() {
        return exception(fc, EX_ILLEGAL_ADDRESS);
    }

    let mut resp = Vec::with_capacity(2 + qty as usize * 2);
    resp.push(fc);
    resp.push((qty * 2) as u8);
    for r in &regs[addr as usize..addr as usize + qty as usize] {
        resp.extend_from_slice(&r.to_be_bytes());
    }
    resp
}

/// 把当前快照编码成寄存器数组（每次请求都从快照重算，保证多主站读到同一轮数据）
fn snapshot_regs(st: &PlcState, snap: &Snapshot) -> Vec<u16> {
    let mut regs = vec![0u16; st.mb_map().reg_count as usize];
    st.mb_map()
        .encode_snapshot(st.table(), &snap.values, &mut regs);
    regs
}

// =====================================================================
// 写
// =====================================================================

/// 写前的统一校验：在线、可写、数值范围
fn precheck(st: &PlcState, snap: &Snapshot, idx: usize, value: &Value) -> Result<(), u8> {
    if !snap.online {
        return Err(EX_GATEWAY_NO_RESPONSE);
    }
    let point = &st.table().points[idx];
    if !point.access.can_write() || !point.addr.area.writable() {
        warn!(
            "上位机试图写只读点位 `{}@{}`，已拒绝",
            st.name(),
            point.name
        );
        return Err(EX_ILLEGAL_ADDRESS);
    }
    if s7gw_core::encode(point.dtype, value).is_err() {
        return Err(EX_ILLEGAL_VALUE);
    }
    Ok(())
}

fn apply(st: &PlcState, idx: usize, value: Value) -> Result<(), u8> {
    st.write_point(idx, value).map_err(|e| {
        warn!("写入 `{}@{}` 入队失败: {e}", st.name(), st.table().points[idx].name);
        EX_SLAVE_FAILURE
    })
}

fn write_coil(st: &PlcState, snap: &Snapshot, pdu: &[u8]) -> Vec<u8> {
    let fc = FC_WRITE_COIL;
    let (Some(addr), Some(raw)) = (u16_at(pdu, 1), u16_at(pdu, 3)) else {
        return exception(fc, EX_ILLEGAL_VALUE);
    };
    if raw != 0xFF00 && raw != 0x0000 {
        // 规范要求只允许这两个值，其它一律认为是主站实现错误
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    let Some(e) = st.mb_map().coil_at(addr).copied() else {
        return exception(fc, EX_ILLEGAL_ADDRESS);
    };
    let value = Value::Bool(raw == 0xFF00);
    if let Err(code) = precheck(st, snap, e.point, &value) {
        return exception(fc, code);
    }
    if let Err(code) = apply(st, e.point, value) {
        return exception(fc, code);
    }
    // 应答原样回显
    let mut resp = Vec::with_capacity(5);
    resp.push(fc);
    resp.extend_from_slice(&addr.to_be_bytes());
    resp.extend_from_slice(&raw.to_be_bytes());
    resp
}

fn write_reg(st: &PlcState, snap: &Snapshot, pdu: &[u8]) -> Vec<u8> {
    let fc = FC_WRITE_REG;
    let (Some(addr), Some(raw)) = (u16_at(pdu, 1), u16_at(pdu, 3)) else {
        return exception(fc, EX_ILLEGAL_VALUE);
    };
    let map = st.mb_map();
    let Some(e) = map.reg_at(addr).copied() else {
        return exception(fc, EX_ILLEGAL_ADDRESS);
    };
    if e.regs == 2 {
        warn!(
            "单元 {} 用 FC6 写 32 位点位 `{}`（寄存器 {}~{}）被拒绝：请用 FC16 一次写两个寄存器",
            st.mb_id(),
            st.table().points[e.point].name,
            e.reg,
            e.reg + 1
        );
        return exception(fc, EX_ILLEGAL_ADDRESS);
    }
    let dtype = st.table().points[e.point].dtype;
    let value = regs_to_value(dtype, raw, 0);
    if let Err(code) = precheck(st, snap, e.point, &value) {
        return exception(fc, code);
    }
    if let Err(code) = apply(st, e.point, value) {
        return exception(fc, code);
    }
    let mut resp = Vec::with_capacity(5);
    resp.push(fc);
    resp.extend_from_slice(&addr.to_be_bytes());
    resp.extend_from_slice(&raw.to_be_bytes());
    resp
}

fn write_coils(st: &PlcState, snap: &Snapshot, pdu: &[u8]) -> Vec<u8> {
    let fc = FC_WRITE_COILS;
    let (Some(addr), Some(qty), Some(byte_count)) = (u16_at(pdu, 1), u16_at(pdu, 3), pdu.get(5).copied())
    else {
        return exception(fc, EX_ILLEGAL_VALUE);
    };
    if qty == 0 || qty > 1968 || byte_count as u16 != (qty + 7) / 8 {
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    let data = &pdu[6..];
    if data.len() < byte_count as usize {
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    let map = st.mb_map();
    if addr as u32 + qty as u32 > map.coil_count as u32 {
        return exception(fc, EX_ILLEGAL_ADDRESS);
    }

    // 先全量校验，再一起下发：避免"前一半写进去、后一半被拒"的残缺状态
    let mut plan: Vec<(usize, Value)> = Vec::with_capacity(qty as usize);
    for i in 0..qty as u16 {
        let on = data[(i / 8) as usize] & (1u8 << (i % 8)) != 0;
        let Some(e) = map.coil_at(addr + i).copied() else { continue };
        let value = Value::Bool(on);
        if let Err(code) = precheck(st, snap, e.point, &value) {
            return exception(fc, code);
        }
        plan.push((e.point, value));
    }
    for (idx, v) in plan {
        if let Err(code) = apply(st, idx, v) {
            return exception(fc, code);
        }
    }

    let mut resp = Vec::with_capacity(5);
    resp.push(fc);
    resp.extend_from_slice(&addr.to_be_bytes());
    resp.extend_from_slice(&qty.to_be_bytes());
    resp
}

fn write_regs(st: &PlcState, snap: &Snapshot, pdu: &[u8]) -> Vec<u8> {
    let fc = FC_WRITE_REGS;
    let (Some(addr), Some(qty), Some(byte_count)) = (u16_at(pdu, 1), u16_at(pdu, 3), pdu.get(5).copied())
    else {
        return exception(fc, EX_ILLEGAL_VALUE);
    };
    if qty == 0 || qty > 123 || byte_count as u16 != qty * 2 {
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    let data = &pdu[6..];
    if data.len() < qty as usize * 2 {
        return exception(fc, EX_ILLEGAL_VALUE);
    }
    // 请求里的寄存器值（按请求顺序）
    let values: Vec<u16> = (0..qty as usize)
        .map(|i| u16::from_be_bytes([data[i * 2], data[i * 2 + 1]]))
        .collect();

    let map = st.mb_map();
    let mut plan: Vec<(usize, Value)> = Vec::new();
    for e in &map.regs {
        let e_end = e.reg + e.regs;
        let req_end = addr + qty;
        // 与本次请求无交集
        if req_end <= e.reg || addr >= e_end {
            continue;
        }
        // 只覆盖了一部分（典型：32 位点位只写了其中一个寄存器）
        if addr > e.reg || req_end < e_end {
            warn!(
                "单元 {} 部分写入点位 `{}`（寄存器 {}~{}，请求 {}~{}）被拒绝",
                st.mb_id(),
                st.table().points[e.point].name,
                e.reg,
                e_end - 1,
                addr,
                req_end - 1
            );
            return exception(fc, EX_ILLEGAL_ADDRESS);
        }
        let hi = values[(e.reg - addr) as usize];
        let lo = if e.regs == 2 {
            values[(e.reg - addr + 1) as usize]
        } else {
            0
        };
        let dtype = st.table().points[e.point].dtype;
        let value = regs_to_value(dtype, hi, lo);
        if let Err(code) = precheck(st, snap, e.point, &value) {
            return exception(fc, code);
        }
        plan.push((e.point, value));
    }

    for (idx, v) in plan {
        if let Err(code) = apply(st, idx, v) {
            return exception(fc, code);
        }
    }

    let mut resp = Vec::with_capacity(5);
    resp.push(fc);
    resp.extend_from_slice(&addr.to_be_bytes());
    resp.extend_from_slice(&qty.to_be_bytes());
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_unit_returns_gateway_error() {
        let gw = Gateway::new(Vec::new());
        // 读保持寄存器，单元号 9（未配置任何 PLC）
        let pdu = [FC_READ_HOLDING, 0x00, 0x00, 0x00, 0x01];
        let resp = dispatch(&gw, 9, &pdu);
        assert_eq!(resp, vec![FC_READ_HOLDING | 0x80, EX_GATEWAY_NO_RESPONSE]);
    }

    #[test]
    fn bad_function_returns_exception() {
        let table = Arc::new(s7gw_core::PointTable {
            plc_name: "p".into(),
            mb_id: 1,
            points: Vec::new(),
            blocks: Vec::new(),
            block_limit: 0,
            source: std::path::PathBuf::from("x.csv"),
        });
        struct S;
        impl s7gw_core::WriteSink for S {
            fn submit(&self, _r: s7gw_core::WriteRequest) -> Result<(), String> {
                Ok(())
            }
        }
        let gw = Gateway::new(vec![Arc::new(PlcState::new(table, Arc::new(S)))]);
        let resp = dispatch(&gw, 1, &[0x2B, 0x0E, 0x01, 0x00]);
        assert_eq!(resp, vec![0x2B | 0x80, EX_ILLEGAL_FUNCTION]);
    }
}
