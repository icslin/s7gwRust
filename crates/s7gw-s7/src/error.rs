//! S7 协议栈错误类型。
//!
//! ## 为什么要区分"连接类错误"和"点位类错误"
//!
//! 现场最常见的两类故障完全不同：
//! - **连接类**（网线掉、PLC 重启、TSAP 不匹配、超时）→ 应断开重连，不影响点表；
//! - **点位类**（DB 不存在 0x0a、地址越界 0x05）→ 重连多少次都没用，应告警并提示改点表。
//!
//! 用 [`S7Error::is_connection_error`] 区分，采集循环据此决定"重连"还是"继续轮询"。

use std::time::Duration;

/// S7 协议栈错误
#[derive(Debug, thiserror::Error)]
pub enum S7Error {
    /// 底层网络错误
    #[error("网络错误: {0}")]
    Io(#[from] std::io::Error),

    /// 建立 TCP 连接超时
    #[error("连接超时({0:?}): {1}")]
    ConnectTimeout(Duration, String),

    /// 已连接但等不到 PLC 回应（现场多为 PLC 连接资源耗尽 / 网络丢包）
    #[error("通讯超时({0:?}): {1}")]
    Timeout(Duration, String),

    /// COTP 连接被 PLC 拒绝（TSAP 不对、机架卡槽填错、连接数占满）
    #[error("连接被拒绝: {0}")]
    ConnectRejected(String),

    /// 报文结构异常（流已失步，必须重连）
    #[error("协议异常: {0}")]
    Protocol(String),

    /// 单点位错误，报文文本沿用 snap7 措辞，便于与旧版日志对照
    #[error("{0}")]
    Item(String),

    /// 尚未连接
    #[error("尚未连接 PLC")]
    NotConnected,

    /// 参数/地址非法（本地校验，不会发报文）
    #[error("地址非法: {0}")]
    Address(String),
}

impl S7Error {
    /// 是否属于"应当断开重连"的错误
    pub fn is_connection_error(&self) -> bool {
        matches!(
            self,
            S7Error::Io(_)
                | S7Error::ConnectTimeout(..)
                | S7Error::Timeout(..)
                | S7Error::ConnectRejected(_)
                | S7Error::Protocol(_)
                | S7Error::NotConnected
        )
    }

    /// 是否属于"点位配置问题"（重连无意义）
    pub fn is_item_error(&self) -> bool {
        matches!(self, S7Error::Item(_))
    }
}

/// S7 协议栈 Result 别名
pub type Result<T> = std::result::Result<T, S7Error>;

/// 读操作错误码 → 报文（措辞对齐 snap7，方便把旧版的日志匹配规则直接搬过来）
///
/// 旧版 `Snap7Client.py` 里有两个常量依赖这段文本：
/// ```text
/// PLC_NOT_DB   = 'Read operation failed: Object does not exist (0x0a)'
/// PLC_NOT_ADDR = 'Read operation failed: Invalid address (0x05)'
/// ```
pub fn read_error_text(code: u8) -> String {
    match code {
        0x01 => "Read operation failed: Hardware fault (0x01)".to_string(),
        0x03 => "Read operation failed: Accessing the object not allowed (0x03)".to_string(),
        0x05 => "Read operation failed: Invalid address (0x05)".to_string(),
        0x06 => "Read operation failed: Data type not supported (0x06)".to_string(),
        0x07 => "Read operation failed: Data type inconsistent (0x07)".to_string(),
        0x0A => "Read operation failed: Object does not exist (0x0a)".to_string(),
        other => format!("Read operation failed: Unknown error (0x{other:02x})"),
    }
}

/// 写操作错误码 → 报文
pub fn write_error_text(code: u8) -> String {
    match code {
        0x01 => "Write operation failed: Hardware fault (0x01)".to_string(),
        0x03 => "Write operation failed: Accessing the object not allowed (0x03)".to_string(),
        0x05 => "Write operation failed: Invalid address (0x05)".to_string(),
        0x06 => "Write operation failed: Data type not supported (0x06)".to_string(),
        0x07 => "Write operation failed: Data type inconsistent (0x07)".to_string(),
        0x0A => "Write operation failed: Object does not exist (0x0a)".to_string(),
        other => format!("Write operation failed: Unknown error (0x{other:02x})"),
    }
}
