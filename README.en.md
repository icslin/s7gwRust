# s7gw

**Siemens S7 → Modbus TCP / IEC 60870-5-104 / MQTT / HTTP protocol gateway, written in Rust**

English | [简体中文](README.md)

[![version](https://img.shields.io/badge/version-0.9.2-blue.svg)](#version-history)
[![rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](#build)
[![license](https://img.shields.io/badge/license-MIT-green.svg)](#license)

`s7gw` is a Rust rewrite of the `siemens-s7-convert` project (Python + python-snap7). It polls
Siemens S7 PLCs (S7-200 SMART / S7-1200 / S7-1500) and republishes the data over Modbus TCP
(slave), IEC 60870-5-104 (slave), MQTT and HTTP, with a built-in web UI, SQLite history archiving
and remote operations.

One self-contained binary. **No `snap7.dll`**, pure Rust protocol stack. The same source builds for
Windows x86-64, Linux x86-64 and Linux arm64 (static, no glibc needed on the target machine).

---

## Table of contents

- [Features](#features)
- [Architecture](#architecture)
- [Version history](#version-history)
- [Build](#build)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Command reference](#command-reference)
- [Layout and runtime files](#layout-and-runtime-files)
- [Known limitations](#known-limitations)
- [License](#license)

---

## Features

| Capability | Details |
|---|---|
| **S7 acquisition** | Pure Rust ISO-on-TCP / COTP / S7comm stack. One independent tokio task per PLC, parallel polling, read/write with read-after-write consistency |
| **Point-table driven** | CSV (GBK or UTF-8, auto-detected); bool / byte / int / word / dint / dword / real; read ranges merged per area with an optional per-block byte cap |
| **Modbus TCP slave** | Hand-written MBAP/PDU, no third-party Modbus crate; FC 01/02/03/04/05/06/0F/10; one unit ID per PLC on a single port 502 |
| **IEC 60870-5-104 slave** | Hand-written APDU/ASDU; general interrogation, spontaneous change reporting, command / setpoint downlink; bool→M_SP_NA_1, int→M_ME_NB_1, real→M_ME_NC_1 |
| **MQTT** | Full publish on an interval (`> 0`) or change-only publish (`上报间隔 = 0`); heartbeat every 30 s in both modes; **successful writes are echoed immediately** (all points of one batch packed into a single frame); `SetProperty` downlink; automatic payload fragmentation for large point tables; exponential reconnect backoff; per-device topics and a remote-admin channel |
| **HTTP / WebAPI** | `/get` `/set` `/post` `/points` `/health` `/ws`; accepts JSON, form data, query strings, GBK bodies; real-time WebSocket push |
| **Web UI** | Login (PBKDF2 hashes, configurable session lifetime); welcome / config / realtime / history pages in vanilla JS, no external assets |
| **Live configuration** | Saving the config is classified into *hot* (apply now), *service* (restart only that service) or *restart* (restart the process), so changing one port never interrupts acquisition |
| **SQLite archiving** | One database per PLC, one table per point-table column 7, monthly rotation; batch commit at most once per minute (in-memory buffer); buffer is flushed before the DB is closed on exit / disable / PLC drop |
| **Point-table export** | Export a Modbus point table ready for SCADA / HMI import |
| **Logging** | `logs/run.log` and `logs/write.log` separated, 20 MB × 5 rotation, colorized console with a persistent banner |
| **Service hosting** | Windows `watchdog` subcommand; Linux `service` subcommand generating a systemd unit (system-level runs as a normal user with only `CAP_NET_BIND_SERVICE`) |
| **Remote operations** | `remote` mode turns a PC into a console that manages other gateways over MQTT (edit config, transfer files, restart, read logs) |

---

## Architecture

### Layers and crates

```
┌──────────────────────────────────────────────────────────────────────┐
│  s7gw-cli      check / read / watch / write / serve / remote         │
│                watchdog / service  (polling supervisor, console)     │
└───────────────┬──────────────────────────────────┬───────────────────┘
                │                                  │
   ┌────────────▼─────────────┐        ┌───────────▼──────────────┐
   │ s7gw-s7    S7 stack      │        │ Protocol services        │
   │  tpkt → cotp → pdu       │        │  s7gw-modbus  slave :502 │
   │  S7Client::read/write    │        │  s7gw-iec104  slave :2404│
   └────────────┬─────────────┘        │  s7gw-mqtt    client     │
                │                      │  s7gw-web     HTTP + WS  │
                │                      └───────────┬──────────────┘
   ┌────────────▼──────────────────────────────────▼─────────────┐
   │  s7gw-core   protocol-independent kernel (no IO, pure)      │
   │  dtype  address  codec  point  config  config_write  diff    │
   │  mbmap  runtime  state  export                               │
   └────────────────────────────┬────────────────────────────────┘
                                │
                   ┌────────────▼─────────────┐
                   │  s7gw-store  SQLite      │
                   │  per-PLC db, batch flush │
                   └──────────────────────────┘
```

| Crate | Responsibility | Notes |
|---|---|---|
| `s7gw-core` | Point model, address parsing, codec, config parse/rewrite, change classification, Modbus mapping, shared runtime state, point-table export | **No IO**; protocol crates only "read a byte range / write a byte range" |
| `s7gw-s7` | Siemens S7 stack (TPKT / COTP / S7comm) | Automatic PDU fragmentation; no FFI, no DLL |
| `s7gw-modbus` | Modbus TCP slave | Hand-written MBAP/PDU, same exception codes as the original (`0B` = PLC offline) |
| `s7gw-iec104` | IEC 60870-5-104 slave | Hand-written APDU/ASDU |
| `s7gw-mqtt` | MQTT publish / subscribe / remote admin | Per-device topics, fragmentation, backoff |
| `s7gw-web` | WebAPI + four pages | axum, login, save classification, WebSocket |
| `s7gw-store` | SQLite archiving, queries, chart aggregation, CSV export | WAL, one db per PLC, monthly rotation, 1-minute batch commit |
| `s7gw-cli` | CLI entry and orchestration | Polling tasks, service supervisor (hot restart + crash self-healing), watchdog, systemd |

### Data flow

```
                    ┌──────── acquisition ─────────┐
  PLC ──S7──▶ poller (one task per PLC) ──▶ Arc<Snapshot> (immutable, replaced every cycle)
                    └───────────────┬──────────────┘
                                    │ lock-free reads
        ┌───────────────┬───────────┼────────────┬──────────────┐
        ▼               ▼           ▼            ▼              ▼
   Modbus slave    IEC104 slave  MQTT publish  WebAPI /ws    Archiver
   (registers)     (ASDU)        (JSON)        (push)        (memory buffer,
                                                              flush ≤ 1/min)

                    ┌──────── write path ──────────┐
  HMI / MQTT / Web ──▶ update snapshot (read-after-write) + enqueue
                                    │
                                    ▼
                        one writer task per PLC (serial)
                                    │
                                    ▼
                              S7 write_area ──▶ PLC
```

**Why writes are serialized:** S7 is a request/response protocol over one TCP connection; concurrent
writes would desynchronize replies (write A, receive B's answer, and the value lands in the wrong
place). Every write goes through a per-PLC queue executed by a single writer task. Failures are
logged and the next poll cycle refreshes the real value.

### Five key decisions

| Decision | Problem solved | Implementation |
|---|---|---|
| **Immutable snapshot** | Multiple protocols read the same data; locking slows everyone | Build a new `Arc<Snapshot>` after each cycle and swap it; readers `Arc::clone` and read without locks |
| **Single write queue** | Concurrent writes on one S7 connection corrupt results | Per-PLC writer task + mpsc queue |
| **Three-way config save** | Changing one port used to restart everything and break all acquisition | `classify_changes()` → `hot` / `service` / `restart`; the UI shows an overlay and returns to login after a process restart |
| **1-minute archive flush** | Per-second INSERTs inflate the WAL and keep disks awake | Sub-60 s cycles only buffer in memory; one transaction per minute; buffer flushed before any disconnect |
| **Read-range cap** | Sparse point tables read thousands of unwanted bytes | Greedy merge per area with a configurable byte cap (`读取块大小`) |

---

## Version history

### Milestones

| Milestone | Content | Status |
|---|---|---|
| M1 | S7 stack, point table, config parsing, `check/read/watch/write` | Done |
| M2 | `serve` gateway: polling + Modbus TCP slave + MQTT + WebAPI | Done |
| M3 | Point-table export, split logs, IEC104 slave, SQLite archive, web config/realtime/history pages | Done |
| M4/M5 | Rockwell CIP, Mitsubishi MC | Not started |

### Releases

| Version | Theme |
|---|---|
| v0.1 – v0.3 | M1/M2: S7 read/write, point tables, Modbus slave, MQTT up/down, WebAPI and first monitor page |
| v0.4.x | M3: IEC104 slave, SQLite archive, HMI point-table export, split log files; console and page fixes |
| v0.5.0 | PLC enable/disable switches, hot restart of protocol services, realtime select-all, history charts, double-click to run |
| v0.6.0 | Admin UI split from WebAPI onto its own port; hot restart actively closes existing connections; real console clear |
| v0.7.0 | Log file auto-recreate, MQTT remote restart, Windows watchdog, remote file management, payload fragmentation |
| v0.7.1 | Save-time restart decision, per-device MQTT topics + password auth, web remote console |
| v0.7.2 | `s7gw remote`: console-only mode (no polling, no protocol services) |
| v0.7.3 | Duplicate log suppression, auto MQTT client_id, config slimming |
| v0.7.4 | MQTT card shows ID/device ID; remote console password field; `远程操作台使能` |
| v0.7.5 | Paged `ls` in remote console; gateways don't mount the console |
| v0.7.6 | Root directory `os error 3` fixed; console redraw deduplicated |
| v0.7.7 | Console redrawn via Console API (real clear on Win7/10/11) |
| v0.7.8 | Remote console requires manual password; auto list root on device select |
| v0.7.9 | Admin login, delete offline devices, layered console colors |
| v0.8.0 | Web passwords stored as PBKDF2 hashes; layered parameter cards |
| v0.8.1 | Configurable session lifetime (including "never expire") |
| v0.8.2 | Fixed "account not recognized / password change ignored" |
| v0.8.3 | 14 code-review items: concurrency, resources, long-run stability; login error messages |
| v0.8.4 | History charts render by real data type (integers no longer show a decimal point) |
| v0.8.5 | MQTT noise reduction: shorter timeouts, `TCP_NODELAY`, backoff 10/20/40/60 s, reset only after 60 s stable |
| v0.8.6 | Graceful DB shutdown: checkpoint and close on Ctrl+C / restart, no leftover `-wal` / `-shm` |
| v0.8.7 | Config save classified into hot / service / restart; UI returns to login after a restart |
| v0.8.8 | Disabling archiving really closes the database (including the "save after disable" path) |
| v0.8.9 | systemd system service runs as a normal user (data no longer owned by root); S7 read-block cap |
| **v0.9.0** | **Archive flush aligned with the original: 1-minute minimum with in-memory buffer; flush before exit / disable / PLC drop** |
| v0.9.2 | MQTT write echo (points just written are published immediately, batched); history page: mandatory time range, ascending list and export, per-table memory of columns and time range, 8-line chart cap with notice, table switch only prepares columns, ticking a column no longer re-queries; session expiry returns to the login page; password inputs match other fields |
| v0.9.1 | `上报间隔 = 0` means change-only publish; history page fixes (time-only columns, chart refresh, export respects selection) and column panel moved above the chart; config errors pause instead of flashing away; exe icon embedded and a one-command Windows packer |

### Evolution by feature

| Feature | Introduced | Enhanced in |
|---|---|---|
| S7 acquisition | v0.1 | v0.8.9 block cap |
| Modbus slave | v0.2 | v0.5.0 hot restart |
| MQTT | v0.2 | v0.7.1 topics/password, v0.7.x fragmentation, v0.8.5 backoff |
| WebAPI + pages | v0.2 | v0.6.0 port split, v0.8.0 hashed auth, v0.8.4 chart types, v0.8.7 restart overlay |
| IEC104 | v0.4 | v0.5.0 hot restart |
| Archiving | v0.4 | v0.8.6 graceful close, v0.8.8 close on disable, v0.9.0 batch flush |
| Remote operations | v0.7.0 | refined through v0.7.x |
| Service hosting | v0.7.0 (Windows watchdog) | v0.8.9 (systemd user + capability) |

> Per-release symptoms, root causes, fixes and verification are in
> [`docs/开发日志-M1到v0.9.0.md`](docs/开发日志-M1到v0.9.0.md) (Chinese); design rationale in
> [`docs/架构与流程图.md`](docs/架构与流程图.md); field test steps in
> [`docs/自测清单.md`](docs/自测清单.md).

---

## Build

### Requirements

Rust 1.75+ (stable). Dependencies: tokio, clap, serde / serde_json, encoding_rs, tracing, chrono,
rumqttc, axum, rusqlite (bundled SQLite), rustls.

### Windows

```powershell
cd s7gw
$env:CARGO_PROFILE_RELEASE_LTO="false"   # in case of "bitcode ... os error 32"
cargo build --release
# output: target\release\s7gw.exe (single file, no snap7.dll)
```

The exe embeds `icons\s7gwLogo.ico` as its program icon (`crates/s7gw-cli/build.rs` calls mingw
`windres`; Windows targets only, and a missing `windres` is a warning, not an error).

Build a Windows release folder + zip (`dist\s7gw-win64\`, `dist\s7gw-win64.zip`):

```powershell
.\pack-windows.ps1              # build + pack
.\pack-windows.ps1 -SkipBuild   # pack only
```

> `config.ini` holds real site credentials and is never packed; copy `config.sample.ini` instead.

### Linux (native)

```bash
cargo build --release        # output: target/release/s7gw
```

### Linux static binaries (amd64 + arm64, cross-compiled)

Using `cargo-zigbuild` — no containers, no 1.2 GB `cross` images:

```powershell
cargo install cargo-zigbuild --locked
python -m pip install --target C:\Users\<you>\zigpy ziglang
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
.\build-linux.ps1
# output: dist\s7gw-linux-amd64, dist\s7gw-linux-arm64 (truly static: no PT_INTERP)
```

Deploy:

```bash
scp dist/s7gw-linux-arm64 user@host:/opt/s7gw/s7gw
ssh user@host 'chmod +x /opt/s7gw/s7gw && /opt/s7gw/s7gw --version'
file /opt/s7gw/s7gw     # ELF 64-bit ... statically linked
ldd  /opt/s7gw/s7gw     # not a dynamic executable
```

### Tests

```bash
cargo test --workspace
```

---

## Quick start

### 1. Directory layout

```
s7gw/
├─ s7gw.exe (or s7gw)
├─ config.ini
├─ pointTable/
│  ├─ ztest.csv       point table (GBK or UTF-8)
│  └─ ztest3.csv
└─ logs/ sqlite_data/  (created on first run)
```

Point-table header (fixed column order, same as the Python version):

```csv
名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,,
布尔0,bool,0.0,1,读写,1,表1,,
整数0,int,6,1,读写,2,表1,,
浮点0,real,2,1,读写,3,表1,,
```

- `起始位置`: byte offset, optional bit (e.g. `12.1`)
- `DB块地址`: area number (`1` for DB1, `M` for the M area)
- `数据类型`: bool / byte / int / word / dint / dword / real
- `IEC104地址`: IOA; empty or `0` means "not published to IEC104"
- `数据库表名`: archive table name; empty means "not archived"

### 2. Configuration

Copy `config.sample.ini` to `config.ini` (or keep your existing site config) and edit at least
these keys:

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

### 3. Validate, then run

```bash
./s7gw check -c config.ini     # offline: verify the address plan
./s7gw serve -c config.ini     # polling + protocol services
```

Startup prints the per-PLC address plan (points / read blocks / registers / coils / unit ID) and the
services actually started. `Ctrl+C` shuts down gracefully: flush the archive buffer, disconnect from
PLCs, then close the databases.

### 4. Connecting clients

| Client | How |
|---|---|
| Modbus master (Modbus Poll, SCADA, HMI, touch panels) | Connect to `host:502`, unit ID from column 2 of `控制器参数`. Registers are assigned in point-table order; 32-bit points occupy two registers, high word first |
| Power SCADA / dispatch master | Connect to `host:2404`; IOA = column 6 of the point table |
| MQTT platform | Subscribe to `发布主题`, payload `{"plc@point": value}`; downlink `{"SetProperty":{"plc@point":value}}` to `订阅主题` |
| Custom systems | `GET /get`, `POST /set`, `GET /points`, `GET /ws` |

> 32-bit points must be written with FC16 (two registers at once). Writing only one register with
> FC6 is rejected with exception `02`, otherwise half a value would reach the PLC.

### 5. Web UI

Open `http://<ip>:5008/` (`管理服务端口`; it merges with the WebAPI port if they are the same):

| Page | Purpose |
|---|---|
| Welcome | Liveness, online PLCs, service status, endpoint list |
| Config | Protocol cards, general parameters, PLC list; saving decides hot / service / process restart |
| Realtime | WebSocket push (~2 Hz), selectable points, resizable columns |
| History | Time range is mandatory (a hint is shown otherwise); paged list in ascending time order; column selection and time range remembered per database/table; line/bar charts typed by real data type, at most 8 lines (with a notice); CSV export limited to the selected columns |

Default account `admin`; change the password in the config page (stored as PBKDF2 hash).

### 6. Archiving

```ini
归档使能 = 1
归档周期 = 60      # sampling period; below 60 the data is buffered and flushed once per minute
```

- Data goes to `sqlite_data/<PLC>.db` (one db per PLC), tables from column 7 of the point table;
- Old databases rotate to `sqlite_data/归档/YYYYMM/` at month boundaries;
- The buffer is written to disk before exit, before disabling archiving, and before a PLC
  disconnection closes its database;
- A hard kill loses at most the last 60-second window.

### 7. Autostart

**Windows**

```powershell
.\s7gw.exe watchdog -c config.ini
```

**Linux, per-user (recommended)**

```bash
./s7gw service -c /opt/s7gw/config.ini
loginctl enable-linger $USER
```

**Linux, system-wide** (run with `sudo`; the unit gets `User=<you>` so data is never owned by root)

```bash
sudo ./s7gw service --system -c /opt/s7gw/config.ini
sudo systemctl daemon-reload && sudo systemctl enable --now s7gw
sudo chown -R $USER: /opt/s7gw          # if root-owned files already exist
```

The unit also grants `CAP_NET_BIND_SERVICE` so ports below 1024 (502, 2404) can be bound without
running as root.

### 8. Remote operations

```bash
./s7gw remote -c config.ini      # console mode: no polling, no protocol services
```

Open `/remote` in a browser to manage other gateways (status, config, files, restart, logs). The
gateway side must enable `远程管理使能` and set `远程密码`.

---

## Configuration

| Group | Key | Meaning |
|---|---|---|
| PLC | `控制器参数` | Tuple list: `(address, unit id, name, point-table path, rack, slot)`; use `0,0` for 200 SMART / 1200 / 1500 |
| Polling | `读取频率` | Poll period in seconds |
| Polling | `读取块大小` | Max bytes per read block, `0` = unlimited |
| Modbus | `mbtcp使能` / `mbtcp地址` / `mbtcp端口` | Default `0.0.0.0:502` |
| MQTT | `MQTT使能` / `地址` / `端口` / `账户` / `密码` / `ID` / `设备ID` | Connection and identity |
| MQTT | `发布主题` / `订阅主题` / `上报间隔` / `上报格式模板` | `@@@` is the payload placeholder |
| MQTT | `MQTT单包上限` / `MQTT分片字节` | Fragmentation thresholds |
| MQTT | `远程管理使能` / `远程密码` / `重启主题` | Remote administration channel |
| IEC104 | `iec104使能` / `iec104端口` / `iec104站地址` | Default port 2404 |
| Web | `webApi使能` / `webApi地址` / `webApi端口` / `webApi路由` | Machine-facing API |
| Web | `管理服务使能` / `管理服务地址` / `管理服务端口` | Human-facing UI |
| Web | `Web密码` / `Web会话有效期` | Login (PBKDF2 hash) |
| Archive | `归档使能` / `归档周期` | Minimum flush interval is 60 s |
| MQTT | `上报间隔` | `0` = change-only publish (only changed points are sent); `> 0` = full publish every N seconds |
| Runtime | `重连间隔` / `写入日志使能` | Reconnect delay; write log on/off |

Key names match the original Python project, so existing site configs work unchanged; unknown keys
do not prevent startup.

### Save classification

| Class | Examples | Effect |
|---|---|---|
| `hot` | `归档使能` | Applied immediately |
| `service` | `mbtcp端口`, `地址`, `上报间隔` | Only that service restarts; polling continues |
| `restart` | `读取频率`, `读取块大小`, `控制器参数` | Overlay → process restart → back to login |

---

## Command reference

| Command | Purpose |
|---|---|
| `s7gw check -c config.ini` | Validate config and point table, print the address plan |
| `s7gw read -c config.ini --plc SR21` | Read one cycle from the PLC and print every point (`--json out.json` to export) |
| `s7gw watch -c config.ini -f 0.5` | Continuous polling, print only changed points |
| `s7gw write -c config.ini -s "SR21@整数0=1234" --verify` | Write a point and optionally read it back |
| `s7gw serve -c config.ini` | The gateway |
| `s7gw serve --no-services` | Polling only (load testing) |
| `s7gw remote -c config.ini` | Remote console |
| `s7gw watchdog -c config.ini` | Watchdog (systemd replacement on Windows) |
| `s7gw service [--system] -c config.ini` | Generate (and optionally install) a systemd unit |

Global options: `-c/--config`, `--trace` (hex dump of frames), `-v/-vv/-vvv`.

---

## Layout and runtime files

```
Created at runtime (next to config.ini)
├─ logs/run.log                 run log (20 MB × 5 rotation)
├─ logs/write.log               PLC write trace
├─ sqlite_data/<PLC>.db         archive database (WAL mode)
├─ sqlite_data/归档/YYYYMM/     rotated monthly archives
├─ point_tables/*.csv           exported Modbus point tables
└─ config.ini.bak               backup taken before each save
```

Source tree:

```
s7gw/
├─ Cargo.toml / Cargo.lock
├─ config.sample.ini            sample config (copy to config.ini and edit)
├─ ztest.csv                    sample point table
├─ build-linux.ps1              static cross-build for Linux amd64/arm64
├─ crates/{core,s7,modbus,iec104,mqtt,web,store,cli}
├─ docs/                        architecture, test checklist, dev log, code review
└─ tools/                       MQTT probe and admin scripts (Python)
```

---

## Known limitations

1. MQTT is plain TCP only (TLS is compiled in but has no certificate options yet); with
   `是否使用加密 = 1` the gateway warns and refuses to start instead of silently downgrading.
2. Modbus is slave-only; one frame serves one unit ID.
3. IEC104 is server-only: no file transfer, no time synchronization, no energy counters.
   `dint/dword` are not published to IEC104 (32-bit integers lose precision as short floats).
4. Archiving uses synchronous SQLite calls; a hard kill loses up to the last 60-second window.
5. Rockwell CIP and Mitsubishi MC are not implemented; the interface is already reduced to
   `read_area` / `write_area`.

---

## License

MIT, same as the original `siemens-s7-convert`.

---

## Documentation

| Document | Content |
|---|---|
| [`docs/架构与流程图.md`](docs/架构与流程图.md) | Layering, protocol details, design rationale per release |
| [`docs/自测清单.md`](docs/自测清单.md) | Step-by-step field test checklist |
| [`docs/开发日志-M1到v0.9.0.md`](docs/开发日志-M1到v0.9.0.md) | Symptoms, root causes, fixes and verification per release |
| [`docs/代码审查报告-v0.8.2.md`](docs/代码审查报告-v0.8.2.md) | Full-project code review (logic, concurrency, security, performance) |
