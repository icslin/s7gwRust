# s7gw

**Siemens S7 / Mitsubishi MC / Rockwell CIP → Modbus TCP / IEC 60870-5-104 / BACnet/IP / MQTT / HTTP industrial protocol gateway, written in Rust**

English | [简体中文](README.md)

[![version](https://img.shields.io/badge/version-0.12.12-blue.svg)](#version-history)
[![rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](#build)
[![license](https://img.shields.io/badge/license-MIT-green.svg)](#license)

`s7gw` is a Rust rewrite of the `siemens-s7-convert` project (Python + python-snap7). It polls
Siemens S7 PLCs (S7-200 SMART / S7-1200 / S7-1500), Mitsubishi MC devices (Q / L / iQ-R / FX5U, 3E frame) and Rockwell CIP devices (EtherNet/IP,
CompactLogix / ControlLogix) and republishes the data over Modbus TCP (slave), IEC 60870-5-104
(slave), MQTT and HTTP, with a built-in web UI, SQLite history archiving and remote operations.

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
| **CIP acquisition** (v0.10.0) | Pure Rust EtherNet/IP encapsulation + CIP over TCP 44818; symbolic tag read/write and object attribute read/write; `cip-tags` browses a PLC's tag list and generates a point-table skeleton; non-PLC devices use preset tag names; one independent task per device |
| **MC acquisition** (v0.11.0 / v0.11.1) | Pure Rust Mitsubishi MC protocol (MELSEC 3E frame, binary, TCP 5007); batch read/write of devices; supports D/W/R/Z/TN/CN/SD (word) and M/X/Y/B/L/S/SM (bit); bit-in-word access (`D100.3`); merged into blocks by "device + contiguous number" with a configurable words-per-request limit; configurable 16/32-bit byte order (`MC字节序`); bit devices decoded per the fixed 3E bit-map rule; one independent task per PLC |
| **Point-table driven** | CSV (GBK or UTF-8, auto-detected); bool / byte / int / word / dint / dword / real; S7 merges read ranges per area with an optional per-block byte cap, CIP merges reads per tag with an optional element cap |
| **Modbus TCP slave** | Hand-written MBAP/PDU, no third-party Modbus crate; FC 01/02/03/04/05/06/0F/10; one unit ID per PLC on a single port 502 |
| **IEC 60870-5-104 slave** | Hand-written APDU/ASDU; general interrogation, spontaneous change reporting, command / setpoint downlink; bool→M_SP_NA_1, int→M_ME_NB_1, real→M_ME_NC_1 |
| **MQTT** | Full publish on an interval (`> 0`) or change-only publish (`上报间隔 = 0`); heartbeat every 30 s in both modes; **successful writes are echoed immediately** (all points of one batch packed into a single frame); `SetProperty` downlink; automatic payload fragmentation for large point tables; exponential reconnect backoff; per-device topics and a remote-admin channel |
| **HTTP / WebAPI** | `/get` `/set` `/post` `/points` `/health` `/ws`; accepts JSON, form data, query strings, GBK bodies; real-time WebSocket push |
| **Web UI** | Login (PBKDF2 hashes, configurable session lifetime); welcome / config / realtime / history pages in vanilla JS, no external assets |
| **Live configuration** | Saving the config is classified into *hot* (apply now), *service* (restart only that service) or *restart* (restart the process), so changing one port never interrupts acquisition |
| **SQLite archiving** | One database per PLC, one table per point-table column 7, monthly rotation; batch commit at most once per minute (in-memory buffer); buffer is flushed before the DB is closed on exit / disable / PLC drop |
| **Point-table export** | Export a Modbus point table ready for SCADA / HMI import |
| **Logging** | `logs/run.log` and `logs/write.log` separated; **every write record carries `｜协议 s7/cip ｜` so you can tell which protocol performed the write** (v0.10.0); 20 MB × 5 rotation, colorized console with a persistent banner |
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
   ├──────────────────────────┤        │  s7gw-mqtt    client     │
   │ s7gw-cip   CIP stack     │        │  s7gw-web     HTTP + WS  │
   │  encap → epath → cip     │        └───────────┬──────────────┘
   │  CipClient::read_tag/... │                    │
   ├──────────────────────────┤                    │
   │ s7gw-mc    MC stack      │                    │
   │  3E frame (binary)       │                    │
   │  batch read / write      │                    │
   └────────────┬─────────────┘                    │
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
| `s7gw-cip` | Rockwell CIP stack (EtherNet/IP encapsulation + EPATH + CIP read/write/browse) | Plain TCP 44818, no FFI; symbolic tag and object-attribute addressing; per-tag merged reads |
| `s7gw-mc` | Mitsubishi MC stack (MELSEC 3E frame, binary) | Plain TCP 5007, no FFI; batch read 0x0401 / batch write 0x1401 (word unit); per-device merged reads |
| `s7gw-modbus` | Modbus TCP slave | Hand-written MBAP/PDU, same exception codes as the original (`0B` = PLC offline) |
| `s7gw-iec104` | IEC 60870-5-104 slave | Hand-written APDU/ASDU |
| `s7gw-bacnet` | BACnet/IP slave (v0.12.0) | Hand-written BVLC / NPDU / APDU; Who-Is/I-Am, ReadProperty, ReadPropertyMultiple, WriteProperty; object instance = point-table column 6 |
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
| M4/M5 | Rockwell CIP, Mitsubishi MC | Done (v0.10.0 / v0.11.0) |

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
| v0.9.1 | `上报间隔 = 0` means change-only publish; history page fixes (time-only columns, chart refresh, export respects selection) and column panel moved above the chart; config errors pause instead of flashing away; exe icon embedded and a one-command Windows packer |
| v0.9.2 | MQTT write echo (points just written are published immediately, batched); history page: mandatory time range, ascending list and export, per-table memory of columns and time range, 8-line chart cap with notice, table switch only prepares columns, ticking a column no longer re-queries; session expiry returns to the login page; password inputs match other fields |
| **v0.10.0** | **Write log records the protocol used (`｜协议 s7/cip ｜`); new CIP (EtherNet/IP) southbound protocol: PLC vs non-PLC device switch, tag browsing that generates a point table, preset tag names, per-tag merged reads, CIP point tables reusing the S7 column layout** |
| v0.10.1 | CIP point-table tolerance (trailing commas, tag in column 9, quotes/tabs, inline notes, readable skip reasons); protocol dropdown in the web PLC list; `check` totals split per protocol |
| v0.10.2 | CIP 16/32-bit byte order fixed (device little-endian ↔ gateway big-endian, read and write); object-attribute writes also encoded little-endian |
| v0.10.3 | Log noise cut for archive write failures (same error printed once, then summarised every 5 min, with read-only / disk-full / file-lock hints); CIP no longer marks a device offline when only tag names are wrong (any reply means the link is alive), and identical per-tag errors are muted for 5 min |
| v0.10.4 | `logs\*.log` deleted at runtime is recreated within a second (on Linux unlink of an open file succeeds, so the old "recreate on write error" path never fired); scanning unconfigured Modbus unit IDs no longer fills `run.log` (downgraded to DEBUG); idle archive DB connections are released and `-wal` merged when leaving the history page or logging out; empty trend queries clear the previous granularity/point info; deleted remote devices are persisted to an ignore list so retained heartbeats no longer resurrect them after a restart; toasts moved to the top with stacked, slide-down animation |
| **v0.11.0** | **New Mitsubishi MC protocol (MELSEC 3E frame, binary, TCP 5007): batch read 0x0401 / batch write 0x1401, devices D/W/R/Z/TN/CN/SD (word) and M/X/Y/B/L/S/SM (bit), bit-in-word access (`D100.3`), merged blocks by "device + contiguous number"; protocol column accepts `mc`, IP may carry a port and a global `MC端口` provides the default; product renamed to "industrial protocol gateway"** |
| v0.11.2 | Bit-device response length diagnostic: when a device returns more bytes than "requested words × 2" the gateway warns once and states it decodes the first N bytes as a bit map (never triggers on a conforming PLC; helps spot simulators with non-standard replies) |
| v0.11.1 | Configurable byte order for MC values (new `MC字节序` with `le` / `le-hi` / `be` / `be-hi`, shared by reads and writes); **fixed bit-device decoding** (a 3E bit map always puts bits 0–7 in the low byte; the old big-endian read shifted every bit, so M20 came back as M28 and booleans looked garbled); `check` and the connection log print the effective byte order |
| **v0.12.12** | **Property IDs corrected (critical)**: `all=8`, `required=105`, `optional=80`, `property-list=371` (were wrongly 4194303 / 4194302 / 4194301 and 87). YABE asks for a whole object with `ReadPropertyMultiple + all(8)`, so the expansion never matched and the properties pane showed only `ERROR_CLASS_PROPERTY` — no `Present_Value` row, hence "cannot write". Third-party clients can now read and write; `Property_List` is served under the standard 371 instead of 87 (priority-array) |
| **v0.12.11** | **Unknown property IDs are logged**: when a client asks for a property the gateway does not implement, one WARN line names the object, the property number (decimal + hex) and the array index, throttled to 30 s so polling cannot flood the disk |
| **v0.12.3** | **Diagnosed "discovered but unreadable"**: when the client and the gateway share host **and** port (BACnet Explorer bound to 127.0.0.1:47808, gateway to 0.0.0.0:47808), the ReadProperty the client sends to 127.0.0.1 is delivered to its own socket, the gateway never sees it, and the client reports `Failed to read property PROP_OBJECT_LIST` after a timeout; a loopback peer now triggers a WARN telling you to move the gateway to port 47809 and target `127.0.0.1:<new port>`. The object-list ACK itself was verified correct with raw UDP frames |
| **v0.12.2** | **BACnet is now diagnosable in the field**: answering a Who-Is logs one INFO line (throttled to 2 s) with the instance number and the requested range, so "is the request even reaching the gateway" is visible; when `bacnet地址` is set to a concrete NIC IP, a WARN reminds that only that NIC is served (the most common multi-NIC trap); the broadcast I-Am now uses the standard BVLC function `0x0B` |
| **v0.12.1** | **Fixed "BACnet scanner cannot find the device"**: the listening socket now sets `SO_REUSEADDR` (plus `SO_REUSEPORT` on Linux) and `SO_BROADCAST`, so the gateway can share UDP 47808 with scanners/YABE/BMS; I-Am is sent both unicast and broadcast, so a co-bound scanner socket no longer swallows the reply |
| **v0.12.0** | **BACnet/IP slave added** (UDP 47808): Who-Is/I-Am discovery, ReadProperty, ReadPropertyMultiple, WriteProperty. Objects reuse point-table column 6 as the instance number (`bool`→BI/BV, numeric→AI/AV, writable points become Value objects); offline points set the `fault` bit in status-flags. **History trend chart has a zoomable Y axis** (wheel zooms around the cursor, double-click resets, buttons for phones); **mobile layout fixed** (the realtime table no longer squeezes the value column to zero width, nav and charts scroll horizontally). **MQTT remote-console reconnect logging quieted**: a failing broker is reported once per outage, and only re-reported after a successful connection |
| v0.11.3 | **`控制器参数 = [ ]` is now valid** (zero PLCs): only the admin UI starts — no Modbus / IEC104 listener, no MQTT data publishing — and both the console and the welcome page point to the config page; saving a device restarts the process and publishing resumes. The config page can now delete the last device. **MQTT client ID is always prefixed `s7gw`** (`s7gw-<6 random hex>`); **an empty / `default` `设备ID` becomes `<hostname>-<6 random hex>` and is written back to config.ini** (host names may collide; topics must be unique *and* stable); full-report mode no longer emits empty frames |

### Evolution by feature

| Feature | Introduced | Enhanced in |
|---|---|---|
| S7 acquisition | v0.1 | v0.8.9 block cap |
| CIP acquisition (EtherNet/IP) | v0.10.0 | symbolic tags + object attributes, tag browse to point table |
| MC acquisition (MELSEC 3E) | v0.11.0 | word-unit batch access, bit-in-word, block merge with word cap |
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

> **You may start with zero PLCs** (v0.11.3): `控制器参数 = [ ]` is valid. Only the admin UI comes up —
> open `http://127.0.0.1:5008/` → Configuration → "新增一台" (add IP and point table) → Save.
> The gateway restarts itself and starts acquiring/forwarding. With an empty list it never listens on
> Modbus / IEC104 and never publishes MQTT data.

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

**CIP point table (v0.10.0)** keeps the same columns but with different meaning, plus two optional
trailing columns:

```csv
名称,数据类型,起始位置,DB块地址,权限,IEC104地址,数据库表名,标签名,对象寻址
压力,int,0,0,读写,10,表2,Program:Main.压力,
温度,real,0,0,读写,11,表2,,
配方,real,3,0,读写,12,表2,Program:Main.配方,
版本,word,0,0,只读,0,,,0x04/0x64/0x03
```

- `起始位置`: **array index** (for `REAL[10]`, `3` means the 4th element); empty = 0
- `DB块地址`: **unused for CIP**; any value is ignored (kept so one layout serves both protocols)
- `标签名` (column 8): symbolic tag; empty falls back to the point name. Use the full name for
  program-scoped tags like `Program:Main.xxx`
- `对象寻址` (column 9): for non-PLC devices (drives, remote IO, gateways), format `class/instance/attribute`,
  hex accepted (`0x04/0x64/0x03`); when present it wins over the tag name
- PLC vs non-PLC is decided by column 7 of `控制器参数` (`cip` / `cip-np`); the point table is identical

CIP point tables are **lenient** (v0.10.1, learned from real files converted from S7 tables):

| What the site file looks like | How it is handled |
|---|---|
| Extra trailing comma in the header and in every row | Accepted; extra empty columns are ignored |
| Tag name placed in column 9 (the object-address column) | When column 8 is empty, column 9 is taken as the tag name |
| Tag wrapped in quotes/tabs copied from Excel (`"\tProgram:Main.Temp"`) | Cleaned to `Program:Main.Temp` |
| Inline notes in columns 9/10 ("type: bool, byte …") | Only `class/instance/attribute` shapes are treated as object addressing; the rest is ignored as a note — **the point is not dropped** |
| Not a single valid row | The error lists the skip reasons (which line, which column) instead of just "0 points" |

> **Byte order (v0.10.2)**: CIP/EtherNet/IP tag data is **little-endian** while S7 is big-endian.
> The gateway converts automatically on the CIP side (16- and 32-bit, both read and write); there is no
> byte-order option in the point table. bool/byte (1 byte) are unaffected. When a CIP point is exposed
> through the Modbus slave it is still emitted in standard Modbus order (high byte first).

> Note: CIP's `起始位置` is an **array index**. Byte offsets copied from an S7 table (`0.1`, `2`, `6`) mean
> something completely different here. Use `0` (or leave it empty) for scalar tags; only fill it for arrays
> such as `REAL[10]`.

### 2. Configuration

Copy `config.sample.ini` to `config.ini` (or keep your existing site config) and edit at least
these keys:

```ini
控制器参数 = [
        ('192.168.1.15',1,'SR21','pointTable/ztest.csv',0,0),
        ('192.168.1.30',1,'L36ERM','pointTable/cip.csv',1,0,'cip'),
        ]

mbtcp使能 = 1
MQTT使能 = 0
webApi使能 = 1
webApi端口 = 5000
管理服务端口 = 5008
归档使能 = 0
```

`控制器参数` tuple: `(IP, unit id, name, point-table path, rack, slot[, protocol])`. Omitting the 7th
field means `s7`:

| Column 7 | Meaning | rack / slot |
|---|---|---|
| `s7` (default) | Siemens S7 | rack / slot; `0,0` for 200 SMART, 1200, 1500 |
| `cip` | Rockwell PLC device (tags can be browsed) | backplane port / CPU slot, usually `1,0` on ControlLogix; `0,0` = direct (CompactLogix, soft PLC) |
| `cip-np` | Rockwell non-PLC device (preset tags or object addressing only) | same as above |
| `mc` (v0.11.0) | Mitsubishi MC protocol (MELSEC 3E frame) | network number / target station number, `0,0` = direct CPU |

**Three MC-specific differences** (they only affect `mc` devices):

1. **Port**: TCP `5007` by default. FX5U often uses `5562`; either write `'192.168.1.50:5562'` in the
   IP field, or add a global `MC端口 = 5562` (a port inside the IP wins).
2. **Point table**: the same 9-column CSV, but column 4 holds the **device code** and column 3 the
   **device number**:

   ```csv
   name,type,start,db,access,iec104,table,tag,object
   supply_temp,real,100,D,rw,10,MC1,,
   status_word,word,0,W,rw,17,MC1,,
   fan_run,bool,20,M,rw,13,MC1,,
   comp_enable,bool,106.0,D,rw,15,MC1,,
   estop_in,bool,1F,X,ro,16,MC1,,
   ```

   | Item | Rule |
   |---|---|
   | Device codes | word: `D` `W` `R` `Z` `TN` `CN` `SD`; bit: `M` `X` `Y` `B` `L` `S` `SM` |
   | Number base | `X` `Y` `B` `W` are **hexadecimal** (`X1F` = point 31, `0x1F` also accepted); others decimal |
   | Bit in word | `100.3` = bit 3 of D100 (bit 0~15), must be typed `bool` |
   | Bit devices | `bool` only (1 point = 1 bit); pairing them with `real`/`int` fails the check |
   | Access | `X` (inputs) is read-only; writes are rejected |
   | `读取块大小` | unit is **words** (1 word = 2 bytes = 16 bit-device points); `0` = auto-split at the 960-word 3E limit |

3. **Batch access**: one 3E frame can only touch one device type, so the gateway merges by "device
   type + contiguous number" and also swallows gaps ≤ 8 words (one fewer request beats 16 fewer
   bytes). `check` prints how many batch reads are generated and which ranges they cover.

4. **Byte order** (v0.11.1): one line in `config.ini` — `MC字节序 = le` — decides how 16-bit and
   32-bit values are assembled. If readings are obviously wrong, try these in order:

   | Value | 16-bit (word / int) | 32-bit (dword / real) | When it fits |
   |---|---|---|---|
   | `le` (default) | low byte first | low word first, low byte first | most common for Mitsubishi devices |
   | `le-hi` | low byte first | **high word first**, low byte first | low byte first but words swapped |
   | `be` | high byte first | low word first, high byte first | high byte first |
   | `be-hi` | high byte first | **high word first**, high byte first | high byte first and words swapped |

   `check` prints the effective byte order and the connection log carries a readable description.
   Reads and writes share the same conversion, so once reads look right, writes are too.
   **Bit devices (M/X/Y/B/L/S/SM) are not affected by this setting**: in a 3E frame they are a bit
   map where the low byte holds bits 0–7 and the high byte holds bits 8–15. The gateway always
   decodes it that way (fixed in v0.11.1 — earlier builds read M20 as M28 and showed garbled booleans).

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
| PLC | `控制器参数` | Tuple list: `(address, unit id, name, point-table path, rack, slot[, protocol])`; S7 uses `0,0` for 200 SMART / 1200 / 1500; CIP in section 2 |
| Polling | `读取频率` | Poll period in seconds |
| Polling | `读取块大小` | S7: max bytes per read block; CIP: max array elements per read; `0` = unlimited |
| Modbus | `mbtcp使能` / `mbtcp地址` / `mbtcp端口` | Default `0.0.0.0:502` |
| MQTT | `MQTT使能` / `地址` / `端口` / `账户` / `密码` / `ID` / `设备ID` | Connection and identity |
| MQTT | `发布主题` / `订阅主题` / `上报间隔` / `上报格式模板` | `@@@` is the payload placeholder |
| MQTT | `MQTT单包上限` / `MQTT分片字节` | Fragmentation thresholds |
| MQTT | `远程管理使能` / `远程密码` / `重启主题` | Remote administration channel |
| IEC104 | `iec104使能` / `iec104端口` / `iec104站地址` | Default port 2404 |
| BACnet | `bacnet使能` / `bacnet地址` / `bacnet端口` / `bacnet设备实例` / `bacnet设备名` / `bacnet厂商ID` | v0.12.0; UDP 47808; object instance comes from point-table column 6 (shared with the IEC104 IOA column) |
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
| `s7gw cip-tags -c config.ini --plc L36ERM -o cip.csv` | Browse a CIP device's tags and generate a point-table skeleton (v0.10.0) |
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
├─ crates/{core,s7,cip,mc,modbus,iec104,mqtt,web,store,cli}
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
5. Rockwell CIP uses unconnected explicit messaging only (no ForwardOpen implicit I/O); 64-bit
   types (LINT / LREAL) are not supported.
6. Mitsubishi MC is **3E frame binary only**: no ASCII frame, no 1E/2E/4E. Access always uses the
   **word unit** (the bit-unit subcommand is not implemented), and there is no random read or
   multi-block batch read. If the PLC has a remote password set, clear it in GX Works (`0xC200`).
7. The `read` / `watch` / `write` subcommands support S7 only; CIP / MC devices are collected with
   `serve` (the web real-time page shows them the same way).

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
