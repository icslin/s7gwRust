//! 上位机点表导出（M3）。
//!
//! ## 为什么要在程序里生成点表
//!
//! 现场做组态时要逐个手抄"点位名 → 寄存器地址"，一份 200 点的表能抄到眼花，
//! 抄错一位就是"读到的值一直不对"。所以每轮启动按 [`MbMap`] 的**真实分配结果**
//! 直接导出一份 CSV，组态软件那边照抄甚至可以直接导入。
//!
//! ## 产物
//!
//! | 文件 | 编码 | 用途 |
//! |---|---|---|
//! | `point_tables/<PLC>_modbus点位表.csv` | **GBK** | 给组态/上位机看，列与原版 `WD_modbus_table()` 完全一致 |
//! | `point_tables/<PLC>_点位表.json` | UTF-8 | 给本项目 Web 页面/其它程序读，含寄存器、线圈、IEC104 地址与归档表 |
//!
//! 为什么 CSV 一定要 GBK：Excel 双击打开 UTF-8 的中文 CSV 会乱码，
//! 现场普遍是这种"双击打开"的用法；JSON 则相反，必须 UTF-8。

use std::path::{Path, PathBuf};

use crate::dtype::DataType;
use crate::error::{CoreError, Result};
use crate::mbmap::MbMap;
use crate::point::PointTable;

/// 上位机数据类型（原版 `WD_modbus_table()` 的映射，组态软件按这套选寄存器格式）
pub fn host_data_type(dtype: DataType) -> &'static str {
    match dtype {
        DataType::Bool => "Boolean",
        DataType::Byte | DataType::Int | DataType::Word => "Int",
        DataType::Real => "Float",
        DataType::DInt | DataType::DWord => "Double",
    }
}

/// 导出结果
#[derive(Debug, Clone)]
pub struct ExportResult {
    /// 生成的 CSV 路径
    pub csv: PathBuf,
    /// 生成的 JSON 路径
    pub json: PathBuf,
    /// 写出的点位数
    pub points: usize,
}

/// 导出单台 PLC 的上位机点表
///
/// `mb_ip` / `mb_port` 写进 CSV 头部三行，方便现场直接看到"该连哪个地址"。
pub fn export_modbus_table(
    table: &PointTable,
    map: &MbMap,
    dir: impl AsRef<Path>,
    mb_ip: &str,
    mb_port: u16,
) -> Result<ExportResult> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir).map_err(|e| CoreError::io(dir, e))?;

    // ---- 1) CSV（GBK）----
    let mut text = String::new();
    text.push_str(&format!("Modbus服务端地址：{mb_ip}\r\n"));
    text.push_str(&format!("Modbus服务端端口：{mb_port}\r\n"));
    text.push_str(&format!("Modbus服务端ID：{}\r\n", table.mb_id));
    // 表头末尾的逗号是刻意保留的：原版就是这么导出的，现场模板可能按列数做过匹配
    text.push_str("名称,地址,长度,数据类型,权限,上位机数据标识,上位机数据类型,IEC104地址,\r\n");

    let mut written = 0usize;
    for e in &map.regs {
        let p = &table.points[e.point];
        let ioa = p
            .ioa
            .filter(|v| *v > 0)
            .map(|v| v.to_string())
            .unwrap_or_default();
        text.push_str(&format!(
            "{},{},{},{},{},{}@{},{},{},\r\n",
            p.name,
            e.reg,
            e.regs,
            p.dtype.as_str(),
            p.access.label(),
            table.plc_name,
            p.name,
            host_data_type(p.dtype),
            ioa,
        ));
        written += 1;
    }
    let csv_path = dir.join(format!("{}_modbus点位表.csv", sanitize(&table.plc_name)));
    let (gbk, _, _) = encoding_rs::GBK.encode(&text);
    std::fs::write(&csv_path, gbk.as_ref()).map_err(|e| CoreError::io(&csv_path, e))?;

    // ---- 2) JSON（UTF-8，供 Web 页面与其它程序消费）----
    let mut points = Vec::with_capacity(table.points.len());
    for (i, p) in table.points.iter().enumerate() {
        let reg = map.regs.iter().find(|e| e.point == i);
        let coil = map.coils.iter().find(|e| e.point == i);
        points.push(serde_json::json!({
            "name": p.name,
            "dtype": p.dtype.as_str(),
            "host_type": host_data_type(p.dtype),
            "area": p.addr.area.to_string(),
            "byte": p.addr.byte,
            "bit": p.addr.bit,
            "address": p.addr.to_string(),
            "access": p.access.label(),
            "mb_reg": reg.map(|e| e.reg),
            "mb_regs": reg.map(|e| e.regs),
            "mb_coil": coil.map(|e| e.coil),
            "ioa": p.ioa,
            "bacnet": p.bacnet,
            "archive_table": p.archive_table,
        }));
    }
    let json = serde_json::json!({
        "plc": table.plc_name,
        "mb_id": table.mb_id,
        "mb_ip": mb_ip,
        "mb_port": mb_port,
        "reg_count": map.reg_count,
        "coil_count": map.coil_count,
        "source": table.source.display().to_string(),
        "points": points,
    });
    let json_path = dir.join(format!("{}_点位表.json", sanitize(&table.plc_name)));
    let text = serde_json::to_string_pretty(&json)
        .map_err(|e| CoreError::Config(format!("点表 JSON 序列化失败: {e}")))?;
    std::fs::write(&json_path, text).map_err(|e| CoreError::io(&json_path, e))?;

    Ok(ExportResult {
        csv: csv_path,
        json: json_path,
        points: written,
    })
}

/// 文件名安全化：去掉 Windows 不允许的字符（PLC 名可能是中文，保留）
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::{parse_address, Area};
    use crate::point::{Access, PointDef};

    fn table() -> PointTable {
        let mk = |i: usize, name: &str, dt: DataType, addr: &str| PointDef {
            index: i,
            name: name.to_string(),
            dtype: dt,
            addr: parse_address(Area::Db(1), addr).unwrap(),
            access: Access::ReadWrite,
            ioa: Some(i as u32 + 1),

            bacnet: None,
            archive_table: Some("表1".to_string()),
            cip: None,
        };
        PointTable {
            plc_name: "PLC1".to_string(),
            mb_id: 1,
            points: vec![
                mk(0, "布尔0", DataType::Bool, "0.0"),
                mk(1, "整数0", DataType::Int, "6"),
                mk(2, "浮点0", DataType::Real, "2"),
            ],
            blocks: Vec::new(),
            block_limit: 0,
            source: PathBuf::from("x.csv"),
        }
    }

    #[test]
    fn csv_has_original_columns_and_gbk_encoding() {
        let t = table();
        let m = MbMap::build(&t);
        let dir = std::env::temp_dir().join("s7gw_export_test");
        let r = export_modbus_table(&t, &m, &dir, "0.0.0.0", 502).unwrap();
        let bytes = std::fs::read(&r.csv).unwrap();
        let (text, _, _) = encoding_rs::GBK.decode(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("Modbus服务端地址"));
        assert_eq!(lines[3], "名称,地址,长度,数据类型,权限,上位机数据标识,上位机数据类型,IEC104地址,");
        // 布尔0 → 寄存器 0（1 个），整数0 → 1，浮点0 → 2（从 2 开始）
        assert_eq!(lines[4], "布尔0,0,1,bool,读写,PLC1@布尔0,Boolean,1,");
        assert_eq!(lines[5], "整数0,1,1,int,读写,PLC1@整数0,Int,2,");
        assert_eq!(lines[6], "浮点0,2,2,real,读写,PLC1@浮点0,Float,3,");
        assert!(std::fs::read_to_string(&r.json).unwrap().contains("\"mb_reg\": 2"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
