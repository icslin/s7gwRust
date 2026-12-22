//! CIP / EtherNet/IP 错误类型。
//!
//! 分两类，调用方靠 [`CipError::is_connection`] 区分：
//! - **链路类**（IO / 未连接 / 封装层状态非 0）→ 应该断开重连；
//! - **服务类**（CIP 通用状态 / 扩展状态）→ 说明"这条指令本身有问题"（标签名写错、
//!   类型不匹配、元素数越界），重连没有意义，应该报给点表维护者。

/// CIP 客户端错误
#[derive(Debug, thiserror::Error)]
pub enum CipError {
    /// 套接字层
    #[error("网络错误: {0}")]
    Io(#[from] std::io::Error),

    /// 还没 RegisterSession
    #[error("未连接（尚未建立 EtherNet/IP 会话）")]
    NotConnected,

    /// 报文格式 / 长度不符合预期
    #[error("报文异常: {0}")]
    Protocol(String),

    /// 封装层（Encapsulation）返回的非 0 状态
    #[error("封装层状态 0x{code:08X}（{text}）")]
    Encap { code: u32, text: &'static str },

    /// CIP 通用状态码（回复报文第 3 字节）
    #[error("CIP 状态 0x{code:02X}（{text}）")]
    Status { code: u8, text: &'static str },

    /// CIP 扩展状态（标签不存在、元素数越界这类 Logix 专有错误都在这里）
    #[error("CIP 扩展状态 0x{code:04X}（{text}）")]
    ExtStatus { code: u16, text: String },
}

impl CipError {
    /// 是否属于"链路坏了、断开重连"这一类
    pub fn is_connection(&self) -> bool {
        match self {
            CipError::Io(_) | CipError::NotConnected | CipError::Encap { .. } => true,
            // 0x01 连接失败 / 0x06 部分传输 / 0x07 连接丢失 / 0x0C~0x10 对象状态冲突
            CipError::Status { code, .. } => matches!(code, 0x01 | 0x06 | 0x07 | 0x0C | 0x0D | 0x10),
            // 0x01xx 是 Connection Manager 那一层的错误（0x0100 连接失败等）
            CipError::ExtStatus { code, .. } => *code >> 8 == 0x01,
            CipError::Protocol(_) => false,
        }
    }

    /// CIP 通用状态码的中文说明（现场看日志能直接知道该改什么）
    pub fn status_text(code: u8) -> &'static str {
        match code {
            0x00 => "成功",
            0x01 => "连接失败（目标设备忙或会话已被占用）",
            0x02 => "资源不足",
            0x03 => "参数值非法",
            0x04 => "路径段错误（标签名写错／大小写不符／未加 Program: 作用域／标签未开放外部访问）",
            0x05 => "路径目标不存在（标签不存在，或 PLC 里没有导出该标签）",
            0x06 => "部分数据传输",
            0x07 => "连接已丢失",
            0x08 => "服务不支持",
            0x09 => "属性值非法",
            0x0A => "属性列表错误",
            0x0B => "状态已存在",
            0x0C => "对象状态冲突",
            0x0D => "对象已存在",
            0x0E => "属性不可写",
            0x0F => "权限不足",
            0x10 => "设备状态冲突",
            0x11 => "回复数据过大",
            0x13 => "数据不足",
            0x14 => "属性不支持",
            0x15 => "数据过多",
            0x16 => "对象不存在",
            0x1E => "内嵌服务错误（Unconnected Send 里的真实错误看扩展状态）",
            0xFF => "通用错误",
            _ => "未知状态",
        }
    }

    /// 封装层状态码说明（只列现场能遇到的几个）
    pub fn encap_text(code: u32) -> &'static str {
        match code {
            0x00 => "成功",
            0x01 => "命令无效或不受支持",
            0x02 => "内存不足",
            0x03 => "命令数据错误（长度/内容不对）",
            0x64 => "会话句柄无效",
            0x65 => "会话句柄无效（未注册或已注销）",
            0x69 => "协议版本不支持",
            0x6F => "选项不支持",
            _ => "未知封装状态",
        }
    }
}

/// 统一结果类型
pub type Result<T> = std::result::Result<T, CipError>;
