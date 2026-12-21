//! 把 `icons/s7gwLogo.ico` 编进 Windows 可执行文件
//!
//! 目的：`s7gw.exe` 在资源管理器、任务栏、桌面快捷方式里显示自己的图标，
//! 而不是系统默认的空白 exe 图标。
//!
//! 做法：不引入任何 build 依赖（`embed-resource` / `winresource` 都不用），
//! 直接调用 mingw 工具链自带的 `windres` 把 ico 包成 COFF 资源对象，
//! 再用 `cargo:rustc-link-arg` 交给链接器。
//!
//! 三个必须遵守的边界：
//! 1. **只在 Windows 目标上做**：Linux ELF 没有资源节，交叉编译时必须整体跳过；
//! 2. 找不到 `windres`（没装 mingw 或没进 PATH）时只打 warning、不失败——
//!    宁可没有图标也要能编译出来；
//! 3. ico 被换掉要重新链接，所以登记 `rerun-if-changed`。

use std::path::PathBuf;
use std::process::Command;

fn main() {
    // 非 Windows 目标（Linux / macOS）直接跳过
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    // 图标放在仓库根的 icons/ 下，和打包脚本共用一个来源
    let ico = manifest.join("..").join("..").join("icons").join("s7gwLogo.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    if !ico.exists() {
        println!(
            "cargo:warning=图标不存在，exe 不带图标：{}",
            ico.display()
        );
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    // windres 的 .rc 里路径用正斜杠最稳（反斜杠会被当转义）
    let ico_path = ico.display().to_string().replace('\\', "/");
    let rc = out.join("s7gw_icon.rc");
    let res = out.join("s7gw_icon.res");
    if std::fs::write(&rc, format!("IDI_ICON1 ICON \"{ico_path}\"\n")).is_err() {
        println!("cargo:warning=写 .rc 失败，exe 不带图标");
        return;
    }
    let ok = Command::new("windres")
        .arg("-i")
        .arg(&rc)
        .arg("-o")
        .arg(&res)
        .arg("-O")
        .arg("coff")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok && res.exists() {
        println!("cargo:rustc-link-arg={}", res.display());
    } else {
        println!(
            "cargo:warning=windres 不可用或无输出，exe 不带图标（把 mingw 的 bin 加进 PATH 即可）"
        );
    }
}
