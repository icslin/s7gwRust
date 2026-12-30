//! # s7gw-mc
//!
//! 三菱 MC 协议（MELSEC Communication Protocol，**3E 帧二进制**）客户端，纯 Rust 实现，无 FFI。
//! 定位与 `s7gw-s7` / `s7gw-cip` 一致：**只负责"把软元件读回来 / 写下去"这一层**，
//! 点位换算、块合并、上报、归档都在上层复用。
//!
//! ## 支持范围（v0.11.0 首版）
//!
//! | 能力 | 实现 | 说明 |
//! |------|------|------|
//! | 传输 | TCP（默认端口 5007） | `config.ini` 的 IP 可写 `ip:端口` 覆盖 |
//! | 帧格式 | 3E 帧，二进制 | ASCII 帧 / 1E、2E、4E 帧暂不做 |
//! | 批量读 | 0x0401，子指令 0x0000（字单位） | 单次最多 960 字 |
//! | 批量写 | 0x1401，子指令 0x0000（字单位） | 单次最多 960 字 |
//! | 软元件 | D/W/R/Z/TN/CN/SD（字）+ M/X/Y/B/L/S/SM（位） | 位软元件按 16 点/字打包访问 |
//! | 位操作 | `D100.3` 写法读/写某一位 | 写是"读字 → 改位 → 写回" |
//!
//! ## 未实现（明确列出，避免误以为支持）
//!
//! - **ASCII 帧**：现场调试软件常用二进制，ASCII 只是把字节换成 ASCII 十六进制，暂不做；
//! - **1E / 2E / 4E 帧**：老 FX、以及走多网络系统时才需要；
//! - **远程口令解锁**：PLC 设了远程口令时会返回 `0xC200`，需要先在 GX Works 里清掉；
//! - **随机读（0x0403）/ 多块批量读（0x0406）**：本实现的块合并已经能把常见点表压到
//!   几条请求，随机读的收益不明显，反而多一条编解码路径要维护；
//! - **位单位访问（子指令 0x0001）**：统一走字单位，见 `frame.rs` 里的说明。
//!
//! ## 帧格式速查
//!
//! ```text
//! 请求：50 00 | 网络号 | PLC号 | IO号(2) | 站号 | 数据长(2) | 定时器(2) | 指令(2) | 子指令(2) | 数据
//! 响应：D0 00 | 网络号 | PLC号 | IO号(2) | 站号 | 数据长(2) | 结束代码(2) | 数据
//! 数据：软元件首地址(3) | 软元件代码(1) | 点数(2) [+ 写入数据]
//! ```
//!
//! 全部多字节字段都是**小端**，只有软元件数据本身是**大端**（一个字 0x1234 → `12 34`）。

pub mod client;
pub mod error;
pub mod frame;
pub mod plan;

pub use client::{split_host_port, McClient, McConfig};
pub use error::{McError, Result};
pub use frame::{McHeader, MC_PORT, MAX_WORDS_PER_REQ};
pub use plan::{
    apply_order, decode_block, decode_into, plan_reads, span, swap_word_order, McBlock, McDataOrder,
};

#[cfg(test)]
mod version_tests {
    #[test]
    fn crate_version_matches_workspace() {
        // 防止 crate 版本号忘了跟 workspace 一起升
        assert_eq!(env!("CARGO_PKG_VERSION"), "0.12.12");
    }
}
