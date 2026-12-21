# s7gw

**西门子 S7 → Modbus TCP / IEC 60870-5-104 / MQTT / HTTP 协议转换网关（Rust 实现）**

[English](README.en.md) | 简体中文

[![version](https://img.shields.io/badge/version-0.9.0-blue.svg)](#版本演进)
[![rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](#编译)
[![license](https://img.shields.io/badge/license-MIT-green.svg)](#许可)

`s7gw` 是开源项目 `siemens-s7-convert`（Python + python-snap7）的 Rust 重构：把西门子 S7 系列 PLC
（S7-200 SMART / 1200 / 1500）的点位采上来，同时以 Modbus TCP 从站、IEC104 从站、MQTT、HTTP 接口
对外提供，附带 Web 组态页面、SQLite 历史归档和远程运维能力。

单文件可执行，**不需要 snap7.dll**，纯 Rust 协议栈；同一份二进制可跑在 Windows x86-64、
Linux x86-64 与 Linux arm64（静态链接，目标机无需 glibc）。

---

## 目录

- [一、功能一览](#一功能一览)
- [二、架构](#二架构)
- [三、版本演进](#三版本演进)
- [四、编译](#四编译)
- [五、快速上手](#五快速上手)
- [六、配置说明](#六配置说明)
- [七、命令速查](#七命令速查)
- [八、目录与运行产物](#八目录与运行产物)
- [九、已知限制](#九已知限制)
- [十、许可](#十许可)

---

## 一、功能一览

| 能力 | 说明 |
|---|---|
| **S7 采集** | 纯 Rust 实现 ISO-on-TCP / COTP / S7comm；多台 PLC 并行采集，每台一个独立任务；只读、读写、写后读一致 |
| **点表驱动** | CSV 点表（GBK/UTF-8 自识别），支持 bool / byte / int / word / dint / dword / real；自动按区域合并读取块，可设单块上限 |
| **Modbus TCP 从站** | 手写 MBAP/PDU，无第三方 Modbus 依赖；FC 01/02/03/04/05/06/0F/10；每台 PLC 一个从站单元号，一个 502 端口服务多台 |
| **IEC 60870-5-104 从站** | 手写 APDU/ASDU；总召唤、变化上送、遥控/设定值下发；bool→遥信、int→标度化遥测、real→短浮点 |
| **MQTT** | 定时全量（间隔 > 0）/ 只变化上报（间隔 = 0）；**写点位成功立即回送被写的点**（同批多点打包一帧）；`SetProperty` 下发；大点表自动分包；断线指数退避重连；设备级主题与远程管理通道 |
| **HTTP / WebAPI** | `/get` `/set` `/post` `/points` `/health` `/ws`；请求体兼容 JSON / 表单 / 查询串 / GBK；`/ws` 实时推送 |
| **Web 管理界面** | 登录鉴权（PBKDF2 哈希 + 可配会话有效期）；欢迎页 / 配置页 / 实时页 / 历史页四个页面，原生 JS 无外网依赖 |
| **配置热更新** | 保存配置时按影响面分三类：运行期生效 / 只热重启对应协议服务 / 整个进程重启，避免为一个端口改动断掉全部采集 |
| **SQLite 归档** | 一 PLC 一库、点表第 7 列做表名、按月归档；最小 1 分钟批量落库（内存缓存），退出/关闭/掉线前先落库再断连接 |
| **点表导出** | 一键导出上位机（组态王 / 昆仑通态 / Modbus Poll）可导入的 Modbus 点表 CSV |
| **日志** | `logs/run.log` 与 `logs/write.log` 分文件；20 MB × 5 滚动；控制台分层配色、横幅常驻 |
| **开机自启** | Windows `watchdog` 子命令；Linux `service` 子命令生成 systemd unit（系统级以普通用户运行 + 仅授 `CAP_NET_BIND_SERVICE`） |
| **远程运维** | `remote` 模式：把本机当操作台，通过 MQTT 管理其它网关（远程改配置、传文件、重启、看日志） |

---

## 二、架构

### 2.1 分层与 crate 划分

```
┌──────────────────────────────────────────────────────────────────────┐
│  s7gw-cli      命令行：check / read / watch / write / serve          │
│                          remote / watchdog / service                 │
│                （采集调度 supervisor、控制台渲染、日志初始化）        │
└───────────────┬──────────────────────────────────┬───────────────────┘
                │                                  │
   ┌────────────▼─────────────┐        ┌───────────▼──────────────┐
   │ s7gw-s7    S7 协议栈     │        │ 协议服务（各自 tokio 任务）│
   │  tpkt → cotp → pdu       │        │  s7gw-modbus  从站 502    │
   │  S7Client::read/write    │        │  s7gw-iec104  从站 2404   │
   └────────────┬─────────────┘        │  s7gw-mqtt    客户端      │
                │                      │  s7gw-web     HTTP+WS     │
                │                      └───────────┬──────────────┘
                │                                  │
   ┌────────────▼──────────────────────────────────▼─────────────┐
   │  s7gw-core   与协议无关的内核（无 IO，纯数据转换，好测）      │
   │  dtype 地址解析 codec 编解码 point 点表与块合并               │
   │  config 配置解析 config_write 原位改配置 diff 变更分类        │
   │  mbmap Modbus 地址映射 runtime 共享快照与单写队列             │
   │  export 上位机点表导出 state 变化判定                         │
   └────────────────────────────┬────────────────────────────────┘
                                │
                   ┌────────────▼─────────────┐
                   │  s7gw-store  SQLite 归档  │
                   │  分库/分表/按月/批量落库  │
                   └──────────────────────────┘
```

| crate | 职责 | 关键点 |
|---|---|---|
| `s7gw-core` | 点位模型、地址解析、字节编解码、配置解析与回写、变更分类、Modbus 地址映射、共享运行态、点表导出 | **不含任何 IO**，协议层只负责"读一段字节 / 写一段字节" |
| `s7gw-s7` | 西门子 S7 协议栈（T PKT / COTP / S7comm） | 自动按协商 PDU 分片；无 FFI、无 DLL |
| `s7gw-modbus` | Modbus TCP 从站 | 手写 MBAP/PDU；异常码与原版一致（`0B` 表示 PLC 离线） |
| `s7gw-iec104` | IEC 60870-5-104 从站 | 手写 APDU/ASDU；总召唤 + 变化上送 + 遥控 |
| `s7gw-mqtt` | MQTT 上报/下发/远程管理 | 设备级主题、单包上限分包、退避重连 |
| `s7gw-web` | WebAPI + 四个页面 | axum；登录鉴权；配置保存三分类；`/ws` 推送 |
| `s7gw-store` | SQLite 归档与查询、图表聚合、CSV 导出 | WAL、一 PLC 一库、按月归档、最小 1 分钟批量落库 |
| `s7gw-cli` | 命令行入口与服务编排 | 采集任务、协议服务守护（热重启 + 崩溃自愈）、看门狗、systemd |

### 2.2 数据流

```
                    ┌─────────── 采集侧 ───────────┐
  PLC ──S7──▶ poller(每台一个任务) ──▶ Arc<Snapshot>（不可变快照，秒级替换）
                    └───────────────┬──────────────┘
                                    │ 零锁读取
        ┌───────────────┬───────────┼────────────┬──────────────┐
        ▼               ▼           ▼            ▼              ▼
   Modbus 从站     IEC104 从站   MQTT 上报    WebAPI /ws    归档 record()
   （寄存器/线圈）  （ASDU）      （JSON）     （JSON 推送）  （进内存缓存，
                                                             满 1 分钟批量落库）

                    ┌─────────── 写入侧 ───────────┐
  上位机 / MQTT / Web ──▶ 改快照（写后读一致）+ 入单写队列
                                    │
                                    ▼
                          每台 PLC 一个写任务（串行）
                                    │
                                    ▼
                              S7 write_area ──▶ PLC
```

**为什么写入要串行**：S7 是"一问一答"协议，同一条连接并发写会导致应答错位——写 A 点收到 B 点的应答，
值就写错位了。所以所有写请求按 PLC 排队，由单写任务逐条执行；失败打 ERROR 日志，下一轮采集把真实值刷回来。

### 2.3 五个关键设计

| 设计 | 解决什么 | 怎么做的 |
|---|---|---|
| **不可变快照** | 多协议并发读同一份数据，加锁就是互相拖慢 | 采集完构造新的 `Arc<Snapshot>` 整体替换，读者拿 `Arc::clone` 零锁读 |
| **单写队列** | S7 同连接并发写导致应答错位 | 每 PLC 一个写任务 + mpsc 队列 |
| **配置保存三分类** | 改一个端口就重启整个进程，采集全断、上位机一堆通讯中断报警 | `classify_changes()` 把改动分成 `hot`（运行期生效）/ `service`（只重启对应服务）/ `restart`（整进程重启，Web 遮罩后回登录页） |
| **归档最小 1 分钟** | 秒级 INSERT 让 WAL 疯长、磁盘持续唤醒 | 周期 < 60 秒时数据先进内存缓存，满 1 分钟一个事务批量写；退出/关归档/掉线前先落库再断连接 |
| **读取块合并 + 上限** | 稀疏点表按"最小~最大"整段读，白读上千字节 | 按区域贪心合并，块跨度可设上限（`读取块大小`），相距远的点自动拆成多条读指令 |

---

## 三、版本演进

### 3.1 里程碑

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M1 | S7 协议栈、点位表、配置解析、`check/read/watch/write` | 已完成 |
| M2 | `serve` 网关：周期采集 + Modbus TCP 从站 + MQTT + WebAPI | 已完成 |
| M3 | 点表导出、双文件日志、IEC104 从站、SQLite 归档、Web 配置/实时/历史页 | 已完成 |
| M4/M5 | 罗克韦尔 CIP、三菱 MC | 未开始 |

### 3.2 版本汇总

| 版本 | 主题 |
|---|---|
| v0.1 ~ v0.3 | M1/M2 落地：S7 读写、点表解析、Modbus 从站、MQTT 上报下发、WebAPI 与首版监控页 |
| v0.4.x | M3 落地：IEC104 从站、SQLite 归档、上位机点表导出、双文件日志；控制台与 Web 页面细节修正 |
| v0.5.0 | PLC 启停开关（配置注释/恢复）、协议服务热重启、实时页全选、历史页图表、双击即跑 |
| v0.6.0 | 管理服务与 WebAPI 拆成独立端口；热重启时主动断开存量连接；控制台真正清屏；页面细节 |
| v0.7.0 | 日志文件删除后自动重建；MQTT 远程重启；Windows 看门狗；远程文件管理；大点表分包 |
| v0.7.1 | 保存即判断"要不要重启"；设备级 MQTT 主题 + 密码鉴权；Web 远程操作台 |
| v0.7.2 | `s7gw remote`：只做远程管理台，不采 PLC、不开转换协议 |
| v0.7.3 | 重复日志抑制；MQTT client_id 自动生成；配置瘦身 |
| v0.7.4 | MQTT 卡片补 `ID`/`设备ID`；远程台密码框；`远程操作台使能` |
| v0.7.5 | 远程 `ls` 分页；网关形态不挂远程台 |
| v0.7.6 | 根目录 `os error 3` 根治；控制台不再重画重复行 |
| v0.7.7 | 控制台改用 Console API 绘制，Win7/10/11 都能真正清屏 |
| v0.7.8 | 远程操作台强制手工密码；选设备后自动列根目录 |
| v0.7.9 | 管理界面登录；离线设备可删除；控制台分层配色 |
| v0.8.0 | Web 密码改存 PBKDF2 哈希；参数卡片分层排版 |
| v0.8.1 | 会话有效期可配置（含"永不过期"） |
| v0.8.2 | 修复"账户识别不到 / 改密码没反应" |
| v0.8.3 | 代码审查 14 条落地：并发、资源、长跑稳定性；登录页错误提示 |
| v0.8.4 | 历史页曲线/柱状图按实际数据类型显示（整数不再显示小数点） |
| v0.8.5 | MQTT 网络抖动降噪：超时收敛、TCP_NODELAY、指数退避（10/20/40/60 秒）、稳定 60 秒才复位计数 |
| v0.8.6 | 优雅断开历史库：Ctrl+C / 重启退出前 `wal_checkpoint` 并关闭连接，不再残留 `-wal`/`-shm` |
| v0.8.7 | 配置保存按影响面分流（hot / service / restart），只有真需要才重启进程；重启后 Web 回登录页 |
| v0.8.8 | 关闭"归档使能"时真正断开数据库连接（含"关闭后保存"路径） |
| v0.8.9 | systemd 系统级服务以普通用户身份运行（数据不再归 root）；S7 读取块大小上限 |
| **v0.9.0** | **归档落库对齐原版：最小 1 分钟 + 内存缓存；退出/关归档/PLC 掉线前先落库再断连接** |
| v0.9.1 | 上报间隔 = 0 即"只变化上报"；历史页修"只看时间/图表不刷新/导出忽略勾选"、显示列上移；配置文件错误改为暂停不闪退；exe 嵌图标 + 一键打 Windows 包 |
| v0.9.2 | MQTT 写成功回执（被写的点即时上送，多点打包）；历史页：时间范围必填、列表与导出改升序、列与时间按库表记忆、图表最多 8 条并提示、切表只备列不查数、勾字段不自动重查；会话到期自动回登录页；密码框样式对齐 |

### 3.3 按功能域看演进

| 功能域 | 从哪一版起 | 后续增强 |
|---|---|---|
| S7 采集 | v0.1 | v0.8.9 块大小上限 |
| Modbus 从站 | v0.2 | v0.5.0 热重启断连 |
| MQTT | v0.2 | v0.7.1 设备级主题/密码、v0.7.x 分包、v0.8.5 退避降噪 |
| WebAPI + 页面 | v0.2 | v0.6.0 端口拆分、v0.8.0 鉴权哈希、v0.8.4 图表类型、v0.8.7 重启遮罩 |
| IEC104 | v0.4 | v0.5.0 热重启 |
| 归档 | v0.4 | v0.8.6 优雅关闭、v0.8.8 关归档断库、v0.9.0 批量落库 |
| 远程运维 | v0.7.0 | v0.7.x 操作台逐步完善 |
| 服务托管 | v0.7.0（Windows 看门狗） | v0.8.9（systemd 用户归属 + 端口能力） |

> 逐版本的现象、根因、修法与验证记录在 [`docs/开发日志-M1到v0.9.0.md`](docs/开发日志-M1到v0.9.0.md)，
> 设计取舍在 [`docs/架构与流程图.md`](docs/架构与流程图.md)，上机步骤在 [`docs/自测清单.md`](docs/自测清单.md)。

---

## 四、编译

### 4.1 依赖

Rust 1.75+（stable），依赖：tokio、clap、serde / serde_json、encoding_rs、tracing、chrono、
rumqttc、axum、rusqlite（bundled SQLite）、rustls。

### 4.2 Windows

```powershell
cd s7gw
$env:CARGO_PROFILE_RELEASE_LTO="false"   # 若遇到 bitcode os error 32
cargo build --release
# 产物：target\release\s7gw.exe（单文件，不需要 snap7.dll）
```

exe 会自动带上 `icons\s7gwLogo.ico` 作为程序图标（`crates/s7gw-cli/build.rs` 调 mingw 的
`windres` 把它编进资源节，只在 Windows 目标生效；找不到 `windres` 时只警告、照常编译）。

一键打 Windows 发布包（exe + 示例配置 + `icons` + 示例点表 + 启动脚本 + README → `dist\s7gw-win64\` 与同名 zip）：

```powershell
.\pack-windows.ps1              # 编译 + 打包
.\pack-windows.ps1 -SkipBuild   # 已编译，只打包
```

> `config.ini` 是现场真实配置（含密码），**不会**打进包；现场把 `config.sample.ini` 拷一份改名即可。

### 4.3 Linux（本机直接编）

```bash
cargo build --release        # 产物：target/release/s7gw
```

### 4.4 Linux 静态二进制（交叉编译，amd64 + arm64）

用 `cargo-zigbuild`，不需要容器、不需要 1.2 GB 的 cross 镜像：

```powershell
cargo install cargo-zigbuild --locked
python -m pip install --target C:\Users\<you>\zigpy ziglang
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
.\build-linux.ps1
# 产物：dist\s7gw-linux-amd64、dist\s7gw-linux-arm64（真静态：无 PT_INTERP）
```

上机：

```bash
scp dist/s7gw-linux-arm64 user@host:/opt/s7gw/s7gw
ssh user@host 'chmod +x /opt/s7gw/s7gw && /opt/s7gw/s7gw --version'
file /opt/s7gw/s7gw     # ELF 64-bit ... statically linked
ldd  /opt/s7gw/s7gw     # not a dynamic executable
```

### 4.5 自测

```bash
cargo test --workspace
```

---

## 五、快速上手

### 5.1 准备目录

```
s7gw/
├─ s7gw.exe（或 s7gw）
├─ config.ini
├─ pointTable/
│  ├─ ztest.csv       点位表（GBK 或 UTF-8 均可）
│  └─ ztest3.csv
└─ logs/ sqlite_data/  （首次运行自动创建）
```

点位表列序（表头固定，GBK 编码与原版一致）：

```csv
名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,,
布尔0,bool,0.0,1,读写,1,表1,,
整数0,int,6,1,读写,2,表1,,
浮点0,real,2,1,读写,3,表1,,
```

- `起始位置`：字节偏移，可选位号（`12.1`）；`DB块地址`：区域编号（DB1 填 `1`，M 区填 `M`）
- `数据类型`：bool / byte / int / word / dint / dword / real
- `IEC104地址`：IOA，空或 0 表示不上 104
- `数据库表名`：归档表名，空表示不归档

### 5.2 配置

复制 `config.sample.ini` 为 `config.ini`（现场已有配置文件则直接用），至少改这几处：

```ini
控制器参数 = [
        ('192.168.1.15',1,'SR21','pointTable/ztest.csv',0,0),
        ]

mbtcp使能 = 1
MQTT使能 = 0
webApi使能 = 1
webApi端口 = 5000
管理服务端口 = 5008
归档使能 = 0
```

### 5.3 校验 → 启动

```bash
./s7gw check -c config.ini     # 不连 PLC，先看地址规划对不对
./s7gw serve -c config.ini     # 采集 + 各协议服务
```

启动会打印每台 PLC 的地址规划（点位数 / 读取块 / 寄存器数 / 线圈数 / Modbus ID）、
实际启动的服务与监听地址；`Ctrl+C` 优雅退出（先落库缓存、再断 PLC、再关历史库）。

**启动失败不会闪退**（v0.9.1）：

| 运行方式 | 行为 |
|---|---|
| 有控制台（双击 exe、在 cmd 里跑） | 错误留在屏幕上并停住，按回车才退出，方便看清是哪一行配置坏了 |
| 无控制台（`watchdog` / systemd / 输出重定向） | 进程保持存活（看门狗不会再拉一个、也不刷重启），每 15 秒校验一次配置与点表，改好后自动退出交给托管者重新拉起 |

### 5.4 对接上位机

| 上位机 | 怎么接 |
|---|---|
| Modbus 主站（Modbus Poll / 组态王 / 昆仑通态 / 触摸屏） | 连 `本机IP:502`，从站号用 `控制器参数` 第 2 列；寄存器按点表顺序线性分配，32 位点位占 2 个寄存器、高字在前 |
| 电力 SCADA / 调度主站 | 连 `本机IP:2404`；IOA 取点表第 6 列；bool→M_SP_NA_1、int→M_ME_NB_1、real→M_ME_NC_1 |
| MQTT 平台 | 订阅 `发布主题`，格式 `{"plc@点位": 值}`，外层可用 `上报格式模板` 包裹；下发往 `订阅主题` 发 `{"SetProperty":{"plc@点位":值}}` |
| 自研系统 | `GET /get` 取全量、`POST /set` 写入、`GET /points` 取点表结构 + 寄存器地址、`GET /ws` 实时推送 |

> 32 位点位必须用 FC16 一次写两个寄存器；用 FC6 写一半会被拒绝（异常码 `02`），
> 因为那样会先往 PLC 写进去半截值。

### 5.5 Web 管理界面

浏览器打开 `http://<ip>:5008/`（`管理服务端口`，与 WebAPI 端口相同时自动合并）：

| 页面 | 做什么 |
|---|---|
| 欢迎页 | 服务存活、在线 PLC、各服务状态、接口清单 |
| 配置页 | 协议卡片开关 + 通用参数 + PLC 列表；保存时按影响面决定是热生效、只重启该服务还是重启进程 |
| 实时页 | WebSocket 推送（约 2 次/秒），自选点位、列宽可调 |
| 历史页 | 先选时间再查询（不选会提示）；分页列表按时间升序；列自选（"显示列"在选择区下方，按库表记忆勾选与时间范围）；折线/柱状图按真实数据类型显示、最多 8 条（超出会提示）、仅导出勾选的列 |

默认账号 `admin`，密码在配置页改（存 PBKDF2 哈希）。登录保持时间由 `Web会话时长`（小时，`0` = 永不过期）控制，到期后任何操作都会自动退回登录页（页面开着不动也会被踢）；改密码会立即踢掉所有已登录的浏览器。

### 5.6 历史归档

```ini
归档使能 = 1
归档周期 = 60      # 采样周期；小于 60 时数据先进内存缓存，满 1 分钟批量落库
```

- 数据落在 `sqlite_data/<PLC名>.db`，一 PLC 一库；表名取点表第 7 列；
- 跨月自动把旧库挪到 `sqlite_data/归档/YYYYMM/`；
- 退出、关闭归档、PLC 掉线之前都会先把缓存写库再断连接；
- 进程被强杀时最多丢最后一个 60 秒窗口。

### 5.7 开机自启

**Windows**：

```powershell
.\s7gw.exe watchdog -c config.ini       # 盯着网关进程，退出就拉起
```

**Linux（推荐用户级）**：

```bash
./s7gw service -c /opt/s7gw/config.ini
loginctl enable-linger $USER            # 不登录也常驻
```

**Linux 系统级**（`sudo` 安装，unit 里自动写 `User=<你的用户>`，数据不会变成 root 的）：

```bash
sudo ./s7gw service --system -c /opt/s7gw/config.ini
sudo systemctl daemon-reload && sudo systemctl enable --now s7gw
sudo chown -R $USER: /opt/s7gw          # 若目录里已有 root 文件
```

unit 同时授 `CAP_NET_BIND_SERVICE`，保证 502 / 2404 这类 <1024 端口能绑定，但不给 root 身份。

### 5.8 远程运维

```bash
./s7gw remote -c config.ini      # 只做操作台：不采 PLC、不开转换协议
```

浏览器开 `/remote`，选设备后可远程看状态、改配置、传文件、重启、看日志。网关侧需要打开
`远程管理使能` 并设置 `远程密码`。

---

## 六、配置说明

### 6.1 关键键

| 分类 | 键 | 说明 |
|---|---|---|
| PLC | `控制器参数` | 元组列表：`(地址, 从站ID, PLC名, 点表路径, 机架号, 卡槽号)`；200 SMART/1200/1500 用 `0,0` |
| 采集 | `读取频率` | 采集周期（秒） |
| 采集 | `读取块大小` | 单次读取块的字节上限，`0` = 不限；稀疏点表填 50 之类可显著减少读取量 |
| Modbus | `mbtcp使能` / `mbtcp地址` / `mbtcp端口` | 默认 `0.0.0.0:502` |
| MQTT | `MQTT使能` / `地址` / `端口` / `账户` / `密码` / `ID` / `设备ID` | 连接与身份 |
| MQTT | `发布主题` / `订阅主题` / `上报间隔` / `上报格式模板` | `@@@` 为数据占位；**`上报间隔 = 0` 表示只做变化上报**（有点位变化才发、只带变化的点），`> 0` 为按秒定时发全量；两种模式心跳都固定 30 秒 |
| MQTT | `MQTT单包上限` / `MQTT分片字节` | 大点表分包 |
| MQTT | `远程管理使能` / `远程密码` / `重启主题` | 远程运维通道 |
| IEC104 | `iec104使能` / `iec104端口` / `iec104站地址` | 默认 2404 |
| Web | `webApi使能` / `webApi地址` / `webApi端口` / `webApi路由` | 对外接口 |
| Web | `管理服务使能` / `管理服务地址` / `管理服务端口` | 管理界面（与 WebAPI 同端口时合并） |
| Web | `Web密码` / `Web会话有效期` | 登录鉴权（PBKDF2 哈希存储） |
| 归档 | `归档使能` / `归档周期` | 最小落库间隔 60 秒 |
| 运行 | `重连间隔` / `写入日志使能` | PLC 掉线重连等待；是否记 `logs/write.log` |
| 运维 | `看门狗延迟` 等 | `watchdog` 行为 |

键名与原 Python 版一致，现有现场配置可直接沿用；未识别的键不会导致启动失败。

### 6.2 配置保存的三分类

| 分类 | 例子 | 保存后发生什么 |
|---|---|---|
| `hot` | `归档使能` | 立即生效，不重启任何东西 |
| `service` | `mbtcp端口`、`地址`、`上报间隔` | 只热重启对应服务，采集不断 |
| `restart` | `读取频率`、`读取块大小`、`控制器参数` | 弹遮罩 → 进程重启 → 回登录页 |

---

## 七、命令速查

| 命令 | 用途 |
|---|---|
| `s7gw check -c config.ini` | 校验配置与点表，打印地址规划（启动前必跑） |
| `s7gw read -c config.ini --plc SR21` | 连 PLC 读一轮，打印全部点位；`--json out.json` 导出 |
| `s7gw watch -c config.ini -f 0.5` | 周期采集，只打印变化的点 |
| `s7gw write -c config.ini -s "SR21@整数0=1234" --verify` | 写入点位并可回读校验 |
| `s7gw serve -c config.ini` | 网关主程序 |
| `s7gw serve --no-services` | 只采集，不起任何协议服务（压测） |
| `s7gw remote -c config.ini` | 远程管理台 |
| `s7gw watchdog -c config.ini` | 看门狗（Windows 替代 systemd） |
| `s7gw service [--system] -c config.ini` | 生成（可选安装）systemd 服务 |

全局参数：`-c/--config`、`--trace`（打印报文十六进制）、`-v/-vv/-vvv`。

---

## 八、目录与运行产物

```
运行期自动创建（都在 config.ini 同级）
├─ logs/run.log          运行日志（20MB × 5 滚动）
├─ logs/write.log        写 PLC 流水
├─ sqlite_data/<PLC>.db  历史库（WAL 模式）
├─ sqlite_data/归档/YYYYMM/   跨月归档的库
├─ point_tables/*.csv    导出的上位机 Modbus 点表
└─ config.ini.bak        每次保存配置前的备份
```

源码目录：

```
s7gw/
├─ Cargo.toml / Cargo.lock
├─ config.sample.ini          示例配置（复制为 config.ini 后按现场改）
├─ ztest.csv                  示例点位表
├─ build-linux.ps1            Linux 双架构静态交叉编译脚本
├─ crates/{core,s7,modbus,iec104,mqtt,web,store,cli}
├─ docs/                      架构、自测清单、开发日志、代码审查报告
└─ tools/                     MQTT 探测、管理小脚本（Python）
```

---

## 九、已知限制

1. MQTT 只支持明文 TCP（TLS 依赖已编入，缺证书配置项）；`是否使用加密 = 1` 时明确告警不启动，不静默降级。
2. Modbus 只做从站；一帧只服务一个单元号。
3. IEC104 只做服务端；不支持文件传输、时钟同步、电度读；`dint/dword` 不上 104（32 位整数转短浮点会静默丢精度）。
4. 归档是同步 SQLite 调用；进程被强杀最多丢最后一个 60 秒窗口。
5. CIP（罗克韦尔）、MC（三菱）尚未实现，接口已按"只实现 `read_area` / `write_area`"预留。

---

## 十、许可

MIT，与原项目 `siemens-s7-convert` 一致。

---

## 文档

| 文档 | 内容 |
|---|---|
| [`docs/架构与流程图.md`](docs/架构与流程图.md) | 分层设计、协议实现细节、各版本设计取舍 |
| [`docs/自测清单.md`](docs/自测清单.md) | 逐版本上机自测步骤与期望结果 |
| [`docs/开发日志-M1到v0.9.0.md`](docs/开发日志-M1到v0.9.0.md) | 每个版本的现象 / 根因 / 修法 / 验证 |
| [`docs/代码审查报告-v0.8.2.md`](docs/代码审查报告-v0.8.2.md) | 全项目代码审查（逻辑、并发、安全、性能） |
