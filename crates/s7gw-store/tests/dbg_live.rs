//! 排查用的小工具（保留但默认空跑）：设置 `S7GW_DBG_ROOT` 才会执行
//!
//! 用法：`$env:S7GW_DBG_ROOT="D:\gw\sqlite_data"; cargo test -p s7gw-store --test dbg_live -- --nocapture`
//! 用途：打印每个库的表与行数，用来确认"归档写了但页面查不到"这类问题。

use s7gw_store::Archiver;

#[test]
fn dbg_live() {
    let Ok(root) = std::env::var("S7GW_DBG_ROOT") else {
        return; // 没设环境变量就什么也不做，正常 `cargo test` 不会红
    };
    let arch = Archiver::new(std::path::Path::new(&root)).unwrap();
    for db in arch.list_dbs() {
        println!("db={} tables={:?}", db.name, db.tables);
        for t in &db.tables {
            let (cols, rows) = arch.query(&db.name, t, "", "", 100).unwrap();
            println!("  table={t} cols={cols:?} rows={}", rows.len());
        }
    }
}
