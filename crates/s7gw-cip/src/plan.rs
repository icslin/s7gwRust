//! 读取计划：把点位表按"同一个标签"合并成少量标签读取，和 S7 的"块读取"是一回事。
//!
//! ## 为什么不能一个点位一条指令
//!
//! 现场点表动辄几百点，逐个 Read Tag 一轮就是几百次往返（每次几毫秒到几十毫秒），
//! 采集周期根本不是自己说了算。S7 侧靠"合并地址区间 + 块上限"解决，CIP 侧同理：
//!
//! - **同一个标签的连续元素**（`MyArray[0]`、`MyArray[1]`…）一次读 `count` 个元素；
//! - `读取块大小` 复用为"单次最多读几个元素"（0 = 不限）：点表里只有 `[0]` 和 `[1000]`
//!   时，配 50 就会拆成两块，不会把中间 999 个没人要的元素也读回来。
//! - **不同标签之间绝不合并**：CIP 的标签是独立对象，名字不相邻，合并没有意义。
//!
//! 对象寻址（非 PLC 设备）的点位一个属性一条指令，不做合并——Get Attribute Single
//! 本来就是单属性服务。

use s7gw_core::point::{CipTarget, PointDef};

use crate::error::{CipError, Result};
use crate::types;

/// 一条标签读取计划
#[derive(Debug, Clone, PartialEq)]
pub struct TagRead {
    /// 标签名（对象寻址点位为空串）
    pub tag: String,
    /// 对象寻址 `(类, 实例, 属性)`（标签点位为 None）
    pub object: Option<(u32, u32, u32)>,
    /// 起始元素下标
    pub start: u32,
    /// 元素个数（≥1）
    pub count: u32,
    /// 这条计划覆盖的点位下标（升序）
    pub points: Vec<usize>,
}

impl TagRead {
    /// 供日志显示的目标描述
    pub fn label(&self) -> String {
        match &self.object {
            Some((c, i, a)) => format!("对象 0x{c:02X}/0x{i:02X}/0x{a:02X}"),
            None => {
                if self.count > 1 {
                    format!("{}[{}..{}]", self.tag, self.start, self.start + self.count - 1)
                } else if self.start > 0 {
                    format!("{}[{}]", self.tag, self.start)
                } else {
                    self.tag.clone()
                }
            }
        }
    }
}

/// 生成读取计划
///
/// `max_elements = 0` 表示不限（整段合并）。
pub fn plan_reads(points: &[PointDef], max_elements: u32) -> Vec<TagRead> {
    // 按 (标签, 对象) 分组，组内按元素下标排序
    let mut groups: Vec<((String, Option<(u32, u32, u32)>), Vec<usize>)> = Vec::new();
    for p in points {
        let Some(t) = &p.cip else { continue };
        let key = (t.tag.clone(), t.object);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(p.index),
            None => groups.push((key, vec![p.index])),
        }
    }

    let mut out = Vec::new();
    for ((tag, object), mut idxs) in groups {
        // 对象寻址不合并
        if let Some(obj) = object {
            for i in idxs {
                out.push(TagRead {
                    tag: String::new(),
                    object: Some(obj),
                    start: 0,
                    count: 1,
                    points: vec![i],
                });
            }
            continue;
        }
        idxs.sort_by_key(|i| points[*i].cip.as_ref().map(|t| t.index).unwrap_or(0));
        let mut cur: Option<TagRead> = None;
        for i in idxs {
            let idx = points[i].cip.as_ref().map(|t| t.index).unwrap_or(0);
            match &mut cur {
                None => {
                    cur = Some(TagRead {
                        tag: tag.clone(),
                        object: None,
                        start: idx,
                        count: 1,
                        points: vec![i],
                    })
                }
                Some(c) => {
                    let end = idx + 1;
                    let span = end - c.start;
                    if max_elements == 0 || span <= max_elements {
                        c.count = span;
                        c.points.push(i);
                    } else {
                        out.push(cur.take().unwrap());
                        cur = Some(TagRead {
                            tag: tag.clone(),
                            object: None,
                            start: idx,
                            count: 1,
                            points: vec![i],
                        });
                    }
                }
            }
        }
        if let Some(c) = cur {
            out.push(c);
        }
    }
    out
}

/// 把一次读取的结果拆给这条计划覆盖的各个点位
///
/// 返回 `(点位下标, 结果)`；单个点位失败不影响同块其它点位（与 S7 的
/// `decode_all` 语义一致，现场能一眼看到是哪一个点坏了）。
pub fn decode_block(
    points: &[PointDef],
    plan: &TagRead,
    code: u16,
    bytes: &[u8],
) -> Vec<(usize, Result<s7gw_core::Value>)> {
    // 元素大小优先按设备回复的类型码算（PLC 里 BOOL 可能不是 1 字节）
    let elem = types::size_of(code)
        .or_else(|| plan.points.first().map(|i| points[*i].dtype.size()))
        .unwrap_or(1) as usize;
    let avail = bytes.len() / elem.max(1);
    plan.points
        .iter()
        .map(|&i| {
            let p = &points[i];
            let idx = p.cip.as_ref().map(|t| t.index).unwrap_or(0);
            let off_elems = idx.saturating_sub(plan.start) as usize;
            if off_elems >= avail {
                return (
                    i,
                    Err(CipError::Protocol(format!(
                        "标签 `{}` 回复 {avail} 个元素，取不到下标 {idx}",
                        plan.label()
                    ))),
                );
            }
            let s = off_elems * elem;
            let e = s + elem;
            if e > bytes.len() {
                return (i, Err(CipError::Protocol("元素数据被截断".to_string())));
            }
            (i, types::decode_value(code, &bytes[s..e], p.dtype))
        })
        .collect()
}

/// 点位对应的 CIP 目标（便于 CLI 打日志）
pub fn target_of(p: &PointDef) -> Option<&CipTarget> {
    p.cip.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use s7gw_core::address::{Address, Area};
    use s7gw_core::codec::Value;
    use s7gw_core::dtype::DataType;
    use s7gw_core::point::Access;

    fn pt(index: usize, tag: &str, arr: u32, dtype: DataType) -> PointDef {
        PointDef {
            index,
            name: format!("p{index}"),
            dtype,
            addr: Address {
                area: Area::Cip,
                byte: arr,
                bit: None,
            },
            access: Access::ReadWrite,
            ioa: None,

            bacnet: None,
            archive_table: None,
            cip: Some(CipTarget {
                tag: tag.to_string(),
                index: arr,
                object: None,
            }),
        }
    }

    #[test]
    fn groups_by_tag_and_merges_elements() {
        let pts = vec![
            pt(0, "Speed", 0, DataType::Real),
            pt(1, "Level[2]", 2, DataType::Int),
            pt(2, "Level[2]", 3, DataType::Int),
        ];
        let plan = plan_reads(&pts, 0);
        assert_eq!(plan.len(), 2);
        let lv = plan.iter().find(|p| p.tag == "Level[2]").unwrap();
        assert_eq!((lv.start, lv.count), (2, 2));
        assert_eq!(lv.points, vec![1, 2]);
    }

    #[test]
    fn max_elements_splits_sparse_arrays() {
        // 只读 [0] 和 [100]，上限 10 → 两块，不会读中间 99 个
        let pts = vec![pt(0, "A", 0, DataType::Int), pt(1, "A", 100, DataType::Int)];
        let plan = plan_reads(&pts, 10);
        assert_eq!(plan.len(), 2);
        assert_eq!((plan[0].start, plan[0].count), (0, 1));
        assert_eq!((plan[1].start, plan[1].count), (100, 1));
    }

    #[test]
    fn decode_slices_elements() {
        let pts = vec![pt(0, "A", 1, DataType::Int), pt(1, "A", 2, DataType::Int)];
        let plan = TagRead {
            tag: "A".into(),
            object: None,
            start: 1,
            count: 2,
            points: vec![0, 1],
        };
        // 两个 INT：7 和 9（CIP 小端，故 07 00 / 09 00）
        let bytes = vec![0x07, 0x00, 0x09, 0x00];
        let r = decode_block(&pts, &plan, types::T_INT, &bytes);
        assert_eq!(r[0].1.as_ref().unwrap(), &Value::I16(7));
        assert_eq!(r[1].1.as_ref().unwrap(), &Value::I16(9));
    }
}
