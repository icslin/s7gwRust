//! # s7gw-modbus
//!
//! Modbus TCP **从站**实现：把 `s7gw-core` 的采集快照翻译成寄存器/线圈，供上位机
//! （Modbus Poll、组态王、昆仑通态、PLC 主站）轮询；主站写入则反向落到 PLC。
//!
//! ```no_run
//! # async fn demo() -> std::io::Result<()> {
//! # let gw = std::sync::Arc::new(s7gw_core::Gateway::new(Vec::new()));
//! # let (_tx, shut) = tokio::sync::watch::channel(false);
//! s7gw_modbus::serve("0.0.0.0", 502, gw, shut).await
//! # }
//! ```
//!
//! - `pdu`：MBAP 拆装帧、功能码与异常码常量
//! - `server`：连接循环与各功能码处理

pub mod pdu;
pub mod server;

pub use server::serve;
