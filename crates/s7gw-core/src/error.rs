//! 核心层错误类型。
//!
//! 分三类，方便上层分别决定"跳过/告警/退出"：
//! - `Config` / `Csv`：配置与点位表问题（启动阶段发现，应当拒绝启动）
//! - `Codec`：单点值转换失败（只影响该点，不应打断整轮采集）
//! - `Io`：文件读写失败

/// 核心层统一 Result 别名
pub type Result<T> = std::result::Result<T, CoreError>;

/// 核心层错误
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// 配置文件语法或取值错误
    #[error("配置错误: {0}")]
    Config(String),

    /// 点位表 CSV 解析错误
    #[error("点位表错误[{file}:{line}]: {msg}")]
    Csv {
        /// 文件路径
        file: String,
        /// 行号（从 1 开始）
        line: usize,
        /// 具体原因
        msg: String,
    },

    /// 数值转换错误（长度不足、位号越界、超范围等）
    #[error("数值转换错误[{point}]: {msg}")]
    Codec {
        /// 点位名称
        point: String,
        /// 具体原因
        msg: String,
    },

    /// 文件读取失败
    #[error("文件读写失败[{path}]: {source}")]
    Io {
        /// 文件路径
        path: String,
        /// 底层错误
        #[source]
        source: std::io::Error,
    },
}

impl CoreError {
    /// 快速构造点位转换错误
    pub fn codec(point: impl Into<String>, msg: impl Into<String>) -> Self {
        CoreError::Codec {
            point: point.into(),
            msg: msg.into(),
        }
    }

    /// 快速构造 IO 错误（带路径，便于现场定位是哪个 csv 没找到）
    pub fn io(path: impl AsRef<std::path::Path>, source: std::io::Error) -> Self {
        CoreError::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }
}
