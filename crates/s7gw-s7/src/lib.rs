//! # s7gw-s7
//!
//! 西门子 S7 通讯协议栈（纯 Rust，无 FFI、无 snap7.dll）。
//!
//! ## 分层
//!
//! ```text
//! S7Client::read_area / write_area          ← 业务用（自动按 PDU 分片）
//!   ├── pdu   : S7comm 头 / Read Var / Write Var 的组包与解包
//!   ├── cotp  : 连接请求(CR) / 数据(DT)
//!   └── tpkt  : 4 字节帧头 + 收发
//! ```
//!
//! ## 最小用法
//!
//! ```no_run
//! use s7gw_core::Area;
//! use s7gw_s7::{S7Client, S7Config};
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let mut c = S7Client::new(S7Config::new("192.168.2.10", 0, 1));
//! c.connect().await?;
//! let bytes = c.read_area(Area::Db(1), 0, 8).await?;
//! println!("DB1.DBB0 起 8 字节: {:02x?}", bytes);
//! # Ok(()) }
//! ```

pub mod client;
pub mod cotp;
pub mod error;
pub mod pdu;
pub mod tpkt;

pub use client::{tsap_candidates, S7Client, S7Config};
pub use error::{read_error_text, write_error_text, S7Error};
pub use pdu::VarSpec;

/// 生成十六进制转储文本（每行 16 字节，便于与 Wireshark 对照）
pub fn hexdump(dir: &str, buf: &[u8]) -> String {
    let mut out = String::with_capacity(buf.len() * 3 + 32);
    out.push_str(&format!("---- {dir} ({} 字节) ----", buf.len()));
    for chunk in buf.chunks(16) {
        out.push('\n');
        out.push_str(&format!("{:04x}  ", 0));
        for b in chunk {
            out.push_str(&format!("{b:02x} "));
        }
    }
    out
}
