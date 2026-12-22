//! # s7gw-cip
//!
//! EtherNet/IP（CIP）客户端，纯 Rust 实现，无 FFI。定位与 `s7gw-s7` 一致：
//! **只负责"把标签读回来 / 写下去"这一层**，点位换算、上报、归档都在上层复用。
//!
//! ## 支持范围（v0.10.0 首版）
//!
//! | 能力 | 实现 | 说明 |
//! |------|------|------|
//! | 会话 | RegisterSession / UnRegisterSession | TCP 44818 |
//! | 显式消息 | SendRRData（未连接） | 不用 ForwardOpen，少一层状态 |
//! | 标签读 | Read Tag 0x4C | 支持数组元素、结构体成员（`A.B.C`） |
//! | 标签写 | Write Tag 0x4D | 按点表类型编码 |
//! | 对象读/写 | Get/Set Attribute Single 0x0E/0x10 | 非 PLC 设备（变频器、远程 IO） |
//! | 标签浏览 | Symbol Object 0x6B + 0x03/0x55 | **仅 PLC 设备**，非 PLC 设备写预置标签 |
//! | 背板路由 | Unconnected Send 0x52 | ControlLogix 机架：`机架=背板端口`、`卡槽=CPU 槽号` |
//!
//! ## 未实现（明确列出，避免误以为支持）
//!
//! - 连接型消息（ForwardOpen / 周期 I/O 隐式消息）：网关是"轮询 + 显式读写"，不需要；
//! - 64 位类型（LINT / LREAL）：本工程的值模型没有 64 位，遇到会明确报错；
//! - 结构体成员类型展开：结构体整体读取时按点表配置类型解释，建议逐成员建点；
//! - UDP ListIdentity 广播发现：现场 IP 都是手填的，暂不做扫描。

pub mod client;
pub mod encap;
pub mod error;
pub mod path;
pub mod plan;
pub mod types;

pub use client::{CipClient, CipConfig, TagInfo};
pub use encap::CIP_PORT;
pub use error::{CipError, Result};
pub use plan::{decode_block, plan_reads, TagRead};
