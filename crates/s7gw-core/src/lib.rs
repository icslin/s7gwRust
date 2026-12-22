//! # s7gw-core
//!
//! 业务核心层。**不含任何 IO**，只做纯数据转换，便于单元测试与多协议复用：
//!
//! | 模块 | 职责 | 对应的 Python 原实现 |
//! |------|------|----------------------|
//! | `dtype`   | 数据类型与字节长度           | `convert_size()` |
//! | `address` | 区域（DB/M/I/Q）+ 字节偏移 + 位号 | `eval(row[2])` + `db_num` 约定 |
//! | `codec`   | 字节 ↔ 数值（大端、位操作、real 保留 3 位） | `bytearray_to_data()` / `data_to_bytearray()` |
//! | `point`   | CSV 点位表解析、按区域合并读取区间 | `RD_file()` / `max_min_size()` |
//! | `config`  | config.ini 解析（兼容 Python 元组字面量） | `cfg_read()` + `fc_parameter()` |
//! | `state`   | 采集快照与变化判断           | `SNAP7_RD_TMP` + `pub_data()` |
//!
//! 设计原则：协议层（s7gw-s7 等）只负责"读一段原始字节 / 写一段原始字节"，
//! 所有点位换算都留在本层，这样 Modbus / IEC104 / CIP / MC 后续复用同一套模型。

pub mod address;
pub mod codec;
pub mod config;
pub mod config_write;
pub mod diff;
pub mod dtype;
pub mod error;
pub mod export;
pub mod mbmap;
pub mod point;
pub mod runtime;
pub mod state;

pub use address::{parse_address, parse_address_mc, Address, Area, McKind};
pub use codec::{decode, encode, parse_value, set_bit, Value};
pub use config::{load_config, load_config_no_plc, AppConfig, PlcConfig, Protocol};
pub use config_write::{save as save_config, PlcRow};
pub use diff::{diff_config, ConfigDiff, HOT_KEYS};
pub use dtype::DataType;
pub use error::{CoreError, Result};
pub use export::{export_modbus_table, host_data_type, ExportResult};
pub use mbmap::{regs_to_value, value_to_regs, CoilEntry, MbMap, RegEntry};
pub use point::{Access, Block, BlockData, CipTarget, PointDef, PointTable};
pub use runtime::{Gateway, PlcState, WriteRequest, WriteSink};
pub use state::{diff, now_ms, Snapshot};

/// 常用常量
pub mod consts {
    /// S7 协议默认端口
    pub const S7_PORT: u16 = 102;
    /// S7 单次 Byte 传输理论最大长度上限（受 3 字节地址与 PDU 双重限制），仅作防御性校验
    pub const MAX_AREA_BYTES: u32 = 0x00FF_FFFF;
}
