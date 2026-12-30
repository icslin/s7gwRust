//! 点位 → Modbus 寄存器 / 线圈 的地址映射（M2 协议转换的核心）。
//!
//! ## 分配规则（按点表顺序线性分配，和原版 `WD_modbus_table()` 的语义一致）
//!
//! | 数据类型 | 寄存器数 | 说明 |
//! |---|---|---|
//! | `bool`   | 1 | 寄存器里存 0/1；同时**额外**占用一个线圈地址 |
//! | `byte`   | 1 | 低字节有效，范围 0~255 |
//! | `int`    | 1 | 有符号，按二进制补码放寄存器 |
//! | `word`   | 1 | 无符号 |
//! | `dint` / `dword` / `real` | 2 | **高字在前**（big-endian，和 S7 一致） |
//!
//! 线圈区是**独立编号**的：只有 bool 点位占用，序号按 bool 在点表中出现的先后排列。
//! 这样上位机既可以用 FC3 读寄存器，也可以用 FC1 读线圈，两种习惯都能接。
//!
//! ## 为什么映射放在 core
//!
//! 它是纯函数：点表 + 值 → 寄存器数组，不碰 socket、不碰 PLC。这样：
//! 1. 能直接单测（跨类型、跨 32 位字序都验证过）；
//! 2. 以后 CIP / MC 要生成"上位机点表"时，同一套地址规划可以复用，不会各协议算出不同地址。

use crate::codec::{encode, Value};
use crate::dtype::DataType;
use crate::point::PointTable;

/// 一个点位在寄存器区的占用
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegEntry {
    /// 点表下标
    pub point: usize,
    /// 起始寄存器（保持寄存器 4xxxx 的偏移，从 0 开始）
    pub reg: u16,
    /// 占用寄存器数（1 或 2）
    pub regs: u16,
}

/// 一个 bool 点位在线圈区的占用
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoilEntry {
    /// 点表下标
    pub point: usize,
    /// 线圈序号（0 基）
    pub coil: u16,
}

/// 一台 PLC 的完整 Modbus 地址映射
#[derive(Debug, Clone)]
pub struct MbMap {
    /// 寄存器区（按点表顺序）
    pub regs: Vec<RegEntry>,
    /// 寄存器总数
    pub reg_count: u16,
    /// 线圈区（只含 bool 点位）
    pub coils: Vec<CoilEntry>,
    /// 线圈总数
    pub coil_count: u16,
    /// 因为超过 65536 个寄存器而未能分配的点位下标（正常点表不会出现）
    pub overflow: Vec<usize>,
}

impl MbMap {
    /// 按点表生成映射
    ///
    /// 超过 65535 个寄存器的点位会被记入 `overflow` 并在启动时告警，
    /// 而不是静默算错地址——这类错误在现场表现为"上位机读到一片 0"，极难排查。
    pub fn build(table: &PointTable) -> Self {
        let mut regs = Vec::with_capacity(table.points.len());
        let mut coils = Vec::new();
        let mut overflow = Vec::new();
        let mut reg: u32 = 0;
        let mut coil: u32 = 0;

        for (i, p) in table.points.iter().enumerate() {
            let n = p.dtype.mb_regs() as u32;
            if reg + n > u16::MAX as u32 {
                overflow.push(i);
                continue;
            }
            regs.push(RegEntry {
                point: i,
                reg: reg as u16,
                regs: n as u16,
            });
            reg += n;

            if p.dtype == DataType::Bool {
                if coil < u16::MAX as u32 {
                    coils.push(CoilEntry {
                        point: i,
                        coil: coil as u16,
                    });
                    coil += 1;
                }
            }
        }

        Self {
            regs,
            reg_count: reg as u16,
            coils,
            coil_count: coil as u16,
            overflow,
        }
    }

    /// 找覆盖某寄存器地址的映射项
    pub fn reg_at(&self, reg: u16) -> Option<&RegEntry> {
        self.regs
            .iter()
            .find(|e| reg >= e.reg && reg < e.reg + e.regs)
    }

    /// 找某个线圈对应的映射项
    pub fn coil_at(&self, coil: u16) -> Option<&CoilEntry> {
        self.coils.iter().find(|e| e.coil == coil)
    }

    /// 把一轮快照编码进寄存器数组
    ///
    /// `out` 长度应等于 [`MbMap::reg_count`]；本轮失败（`None`）的点位写 0，
    /// 并保持上一次的值由调用方决定（这里选择"不清零历史"会更危险，
    /// 所以统一写 0，让上位机能通过全 0 明显看出异常）。
    pub fn encode_snapshot(&self, table: &PointTable, values: &[Option<Value>], out: &mut [u16]) {
        out.fill(0);
        for e in &self.regs {
            let Some(Some(v)) = values.get(e.point) else {
                continue;
            };
            let dtype = table.points[e.point].dtype;
            let [hi, lo] = value_to_regs(dtype, *v);
            if let Some(slot) = out.get_mut(e.reg as usize) {
                *slot = hi;
            }
            if e.regs == 2 {
                if let Some(slot) = out.get_mut(e.reg as usize + 1) {
                    *slot = lo;
                }
            }
        }
    }
}

/// 单个值 → 寄存器对（高字在前）
///
/// 走 [`encode`] 拿大端字节再拆字，保证"寄存器里的字节序"和"写 PLC 的字节序"完全一致——
/// 否则会出现"上位机看是 1234、PLC 看是 53764"这种字节序错位。
pub fn value_to_regs(dtype: DataType, v: Value) -> [u16; 2] {
    let bytes = match encode(dtype, &v) {
        Ok(b) => b,
        Err(_) => return [0, 0],
    };
    match bytes.len() {
        1 => [bytes[0] as u16, 0],
        2 => [u16::from_be_bytes([bytes[0], bytes[1]]), 0],
        _ => [
            u16::from_be_bytes([bytes[0], bytes[1]]),
            u16::from_be_bytes([bytes[2], bytes[3]]),
        ],
    }
}

/// 寄存器对 → 单个值（[`value_to_regs`] 的逆操作）
pub fn regs_to_value(dtype: DataType, hi: u16, lo: u16) -> Value {
    match dtype {
        DataType::Bool => Value::Bool(hi != 0),
        DataType::Byte => Value::U8((hi & 0xFF) as u8),
        DataType::Int => Value::I16(hi as i16),
        DataType::Word => Value::U16(hi),
        DataType::DInt => Value::I32(((hi as u32) << 16 | lo as u32) as i32),
        DataType::DWord => Value::U32((hi as u32) << 16 | lo as u32),
        DataType::Real => Value::F32(f32::from_bits((hi as u32) << 16 | lo as u32)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::{parse_address, Area};
    use crate::point::{Access, PointDef};
    use std::path::PathBuf;

    fn table_of(items: &[(&str, DataType, Area, u32, Option<u8>)]) -> PointTable {
        let points: Vec<PointDef> = items
            .iter()
            .enumerate()
            .map(|(i, (name, dt, area, byte, bit))| PointDef {
                index: i,
                name: name.to_string(),
                dtype: *dt,
                addr: parse_address(*area, &match bit {
                    Some(b) => format!("{byte}.{b}"),
                    None => byte.to_string(),
                })
                .unwrap(),
                access: Access::ReadWrite,
                ioa: None,

                bacnet: None,
                archive_table: None,
                cip: None,
            })
            .collect();
        PointTable {
            plc_name: "t".to_string(),
            mb_id: 1,
            points,
            blocks: Vec::new(),
            block_limit: 0,
            source: PathBuf::from("memory.csv"),
        }
    }

    #[test]
    fn registers_are_allocated_in_table_order() {
        let t = table_of(&[
            ("b0", DataType::Bool, Area::Db(1), 0, Some(0)),
            ("byte0", DataType::Byte, Area::Db(1), 0, None),
            ("int0", DataType::Int, Area::Db(1), 6, None),
            ("real0", DataType::Real, Area::Db(1), 2, None),
        ]);
        let m = MbMap::build(&t);
        assert_eq!(m.reg_count, 5); // 1 + 1 + 1 + 2
        assert_eq!(m.regs[0].reg, 0);
        assert_eq!(m.regs[3].reg, 3); // real 从寄存器 3 开始
        assert_eq!(m.coil_count, 1);
        assert_eq!(m.coils[0].coil, 0);
    }

    #[test]
    fn encode_and_decode_roundtrip() {
        let t = table_of(&[
            ("int0", DataType::Int, Area::Db(1), 0, None),
            ("real0", DataType::Real, Area::Db(1), 2, None),
            ("dword0", DataType::DWord, Area::Db(1), 6, None),
        ]);
        let m = MbMap::build(&t);
        let values = vec![
            Some(Value::I16(-1234)),
            Some(Value::F32(1.5)),
            Some(Value::U32(0x1234_5678)),
        ];
        let mut regs = vec![0u16; m.reg_count as usize];
        m.encode_snapshot(&t, &values, &mut regs);
        // int -1234 = 0xFB2E
        assert_eq!(regs[0], 0xFB2E);
        // real 1.5 = 0x3FC00000 → 高字 0x3FC0
        assert_eq!(regs[1], 0x3FC0);
        assert_eq!(regs[2], 0x0000);
        // dword 0x12345678
        assert_eq!(regs[3], 0x1234);
        assert_eq!(regs[4], 0x5678);

        assert_eq!(regs_to_value(DataType::Int, regs[0], 0), Value::I16(-1234));
        assert_eq!(regs_to_value(DataType::Real, regs[1], regs[2]), Value::F32(1.5));
        assert_eq!(
            regs_to_value(DataType::DWord, regs[3], regs[4]),
            Value::U32(0x1234_5678)
        );
    }

    #[test]
    fn missing_value_writes_zero() {
        let t = table_of(&[("int0", DataType::Int, Area::Db(1), 0, None)]);
        let m = MbMap::build(&t);
        let mut regs = vec![9u16; 1];
        m.encode_snapshot(&t, &[None], &mut regs);
        assert_eq!(regs[0], 0);
    }
}
