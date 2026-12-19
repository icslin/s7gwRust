# =====================================================================
# 交叉编译 Linux 静态二进制（amd64 / arm64），产物放 dist\
#
# 方案：cargo-zigbuild（zig 自带 musl 交叉工具链）
#   - 不依赖容器，不用下载 cross 的 1.2GB 镜像
#   - 产物是真正静态的 ELF：无 PT_INTERP，目标机器不需要装 glibc/musl
#
# 一次性准备（只需做一次）：
#   cargo install cargo-zigbuild --locked
#   python -m pip install --target C:\Users\kikis\zigpy ziglang
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
#   # 若 rustup 下载卡住：手动下 rust-std-<版本>-<target>.tar.xz，解压后把
#   #   rust-std-*/lib/rustlib/<target>  拷到  ~\.rustup\toolchains\<host>\lib\rustlib\
#
# 为什么要关掉 LTO：zig 的 lld 做 thin LTO 很慢，且现场不需要那点体积收益。
# =====================================================================
$ErrorActionPreference = "Stop"
$root = $PSScriptRoot
Set-Location $root

# zig 放在 pip 的 --target 目录里，临时加进 PATH（cargo-zigbuild 找 `zig` 命令）
$zigDir = "C:\Users\kikis\zigpy\ziglang"
if (Test-Path $zigDir) { $env:PATH = "$zigDir;$env:PATH" }

$env:CARGO_PROFILE_RELEASE_LTO = "false"

$targets = @(
    @{ triple = "x86_64-unknown-linux-musl";  name = "s7gw-linux-amd64" },
    @{ triple = "aarch64-unknown-linux-musl"; name = "s7gw-linux-arm64" }
)

New-Item -ItemType Directory -Force "$root\dist" | Out-Null

foreach ($t in $targets) {
    Write-Host "==> 编译 $($t.triple)"
    cargo zigbuild --release --target $t.triple -p s7gw-cli
    if ($LASTEXITCODE -ne 0) { throw "编译失败：$($t.triple)" }

    $out = "$root\target\$($t.triple)\release\s7gw"
    $dst = "$root\dist\$($t.name)"
    Copy-Item $out $dst -Force
    $mb = [math]::Round((Get-Item $dst).Length / 1MB, 2)
    Write-Host "    产物：dist\$($t.name)  ${mb}MB"
}

Write-Host ""
Write-Host "完成。上机：scp dist\s7gw-linux-arm64 user@host:/opt/s7gw/ && chmod +x"
