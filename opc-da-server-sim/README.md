# opc-da-server-sim

基于 [`opc-da-server`](../opc-da-server) 库的 **OPC DA Simulation Server** 示例——对标
`Matrikon.OPC.Simulation.1`，作为 workspace 中与 `opc-cli` / `opc-da-desktop` 对等的 server 侧示例，
完整示范「接入自定义 `DataSource` + 注册 + 运行」流程，便于下游照抄改造成自己的协议网关 server
（Modbus / S7 / UA 桥接等）。

- **Windows-only**（OPC DA 基于 COM/DCOM；非 Windows 由本 crate 与 `opc-da-server` 的 `compile_error!` 拒编译）。
- **薄包装**：复用库 `runtime::serve` 的统一 COM 编排（MTA/安全/注册/关停广播），仅替换 ProgID / CLSID / `DataSource`。

## 功能

| 维度 | 说明 |
|---|---|
| ProgID | `opc-da-rs.Sim.1`（Version-Independent `opc-da-rs.Sim`），独立 CLSID（与库 `opc-da-rs.Server.1` 不冲突）|
| tag 集 | 8 类型模板 × `count` + `_System.Time` 单例；默认 `count=100` → 801 tag |
| 命名空间 | hierarchical，按 `.` 自动建树（如 `Random.Int4.7`）|
| 值生成 | read-time 纯计算：random / square / sawtooth / triangle / altbool / systime；`BucketBrigade`/`WriteTag` 可写（write-store / read-load）|
| 规模化 | 配置文件 `opc-da-server-sim.ini` 的 `count = N`（默认 100，上限 100 000）→ 最高 ≈ 80 万 tag，支撑大规模订阅 |
| 数据质量 | 已知 item `OPC_QUALITY_GOOD`（0xC0）；未知 / 越界 index `OPC_QUALITY_BAD`（0x00）|

## 架构

```
opc-da-server-sim/
├── Cargo.toml          # name=opc-da-server-sim；deps: opc-da-server, tracing, tracing-subscriber, tracing-appender-localtime, windows
└── src/
    ├── main.rs         # cfg(target_os=windows) 门控 + args(/RegServer /UnregServer /Stop) + main() + 日志初始化
    ├── runtime.rs      # CLSID/ProgID 常量 + build_registration + ini/env count 解析 + run_server（库 runtime::serve_with_stop_event）
    ├── data_source.rs  # SimDataSource: DataSource trait 实现 + WriteSlot(VQT) + read/write/write_vqt
    ├── tags.rs         # TagType 表 + expand_ids(count)/total_tags + build_namespace_tree（按 '.' Trie 建树）
    └── waveform.rs     # enum TagKind + value() 纯函数生成器
```

**依赖链**：`waveform`（值生成）→ `tags`（类型表 + 命名空间）→ `data_source`（trait 实现）→ `runtime`（COM 编排）→ `main`（装配）。

## 构建

从 workspace 根目录：

```bash
cargo build -p opc-da-server-sim
# 或 release：
cargo build -p opc-da-server-sim --release
```

## OPC DA 协议覆盖

本示例基于 `opc-da-server`，协议范围与库一致：

- **支持**：OPC DA **2.0 / 3.0 Custom Interfaces**（Data Access）。
- **不支持**：OPC DA **1.0** 的 `IOPCAsyncIO` / `IDataObject`；OPC DA Automation / XML DA / A&E 不在范围内。
- 当前注册仍包含 `CATID_OPCDAServer10/20/30`；其中 DA 1.0 CATID 与实际接口不一致（已知注册表问题，不代表 DA 1.0 兼容）。以 DA 2.0/3.0 client 连接为准。
- DA 2.0/3.0 接口方法完整，但仍有语义限制（cache/device、max-age、类型转换、locale 等，详见库 README 的 *Behaviour notes*）。

## 注册（需管理员）

OPC DA server 是 out-of-process COM server，client 经 ProgID/CLSID 通过 SCM 激活，必须先注册：

```powershell
# 管理员终端
target\debug\opc-da-server-sim.exe /RegServer      # 写 HKCR（CLSID/ProgID/CATID/AppID，64+32 双视图）
target\debug\opc-da-server-sim.exe /UnregServer    # 清注册项（幂等）
```

注册后，支持 OPC DA **2.0/3.0** 的标准 OPC client（Kepware / Matrikon / Graybox / Prosys / Takebishi / `opc-cli`）即可枚举到
`opc-da-rs OPC DA Simulation Server` 并 browse / read / write / subscribe。仅 DA 1.0 的 legacy client 不受支持。

## 运行

注册后手动启动 server（client 连接时 SCM 经 `REGCLS_MULTIPLEUSE` 复用已运行实例）：

```powershell
# 默认 count=100（801 tag）
target\debug\opc-da-server-sim.exe

# 大规模（80001 tag，用于压测订阅规模化）——写 exe 同目录配置文件
# opc-da-server-sim.ini 内容：count = 10000
```

启动后写日志并阻塞。**Release 构建使用 Windows GUI 子系统**：手动启动或被 OPC client
经 SCM 拉起都不会创建控制台窗口，启动/运行信息只写 exe 同目录的文件日志。调试构建
（`cargo build`，未启用 `windows_subsystem`）保留控制台，Ctrl+C 会监听 console 控制事件 →
向已 `Advise` `IOPCShutdown` 的 client 广播 `opc-da-server-sim shutting down` → 撤销类对象后
退出（由库 `runtime::serve_with_stop_event` 统一实现；`LockServer` 已接 `CoAddRefServerProcess` /
`CoReleaseServerProcess`）。

### 优雅停止（`/Stop`）

release / SCM 实例没有控制台，用命名停止事件停止（无需管理员、无需强杀）：

```powershell
target\release\opc-da-server-sim.exe /Stop
```

- 事件名 `Local\opc-da-server-sim-stop-x86` / `-x64`，按**目标位数**区分：x86 的 `/Stop`
  只停 32 位实例，x64 只停 64 位实例；同一会话内同位数**所有实例**共享一个事件，一次
  `/Stop` 全部停止（含被 SCM 拉起的实例）。
- 置位后 server 走与控制台信号相同的优雅路径：广播 `IOPCShutdown` → 撤销类对象 → 退出；
  `/Stop` 最多等待 10 s 并输出结果（无实例时输出 `not running`，退出码 0）。
- 只是停止进程，不取消注册：下一个 client 连接时 SCM 仍会重新拉起。不再需要自启请以管理员
  执行 `/UnregServer`。

### tag 数量配置（`opc-da-server-sim.ini`）

**不要用环境变量**——OPC client 经 SCM 按 `LocalServer32` 启动 server 时**不继承 shell 环境变量**
（之前版本实测 `$env:OPC_DA_SIM_COUNT = "10000"` 无效，count 落回 100）。改为读取
**exe 同目录**下的 `opc-da-server-sim.ini`：

```ini
# opc-da-server-sim.ini（与 exe 同目录，如 target\release\）
count = 10000
```

- 解析规则：逐行找 `count = <N>`（key 大小写不敏感，忽略 `#`/`;` 注释与行内注释）。
- 越界值（`1..=100000` 之外）告警并回落默认 100；文件缺失/不可读/值非法时 fallback 环境变量
  `OPC_DA_SIM_COUNT`（非法值同样告警忽略），再 fallback 默认 100。
- **手动启动和 SCM 自动启动都会读 ini**——client 直接拽起的实例同样带 count。

### 日志（`<exe 同目录>\logs\`）

SCM 拽起的 server 无控制台，日志写**文件**（`tracing`，默认 `DEBUG` 级，每日滚动，**最多保留
最近 7 份**）：

```
target\release\logs\opc-da-server-sim.log.YYYY-MM-DD
```

- 内容：库 `opc-da-server` 的 COM 方法日志（`AddGroup` / `AddItems`（含 item_id 与成败）/
  `SyncIO::Read` / `Write` / `Advise` / `Unadvise` / `BrowseOPCItemIDs`（含返回数））+ sim 启动信息。
- Release 构建无控制台，文件是唯一日志出口；调试构建同时把同一份日志写到 stderr（默认
  `DEBUG`；可用 `RUST_LOG` 覆盖级别，如 `RUST_LOG=info`。SCM 不继承 shell env，故 SCM 启动
  恒为默认 `DEBUG`）。
- 日志文件 appender 初始化失败（exe 目录只读 / 磁盘满 / 权限不足）不 panic：调试构建打印告警，
  release 无控制台时静默降级，server 仍可启动。
- `/RegServer`、`/UnregServer`、`/Stop` 不初始化日志（不在 exe 目录创建 `logs/`）。
- 排查 client 互操作问题：看 `AddItems` 行的 `item=` / `result=` 是否 `invalid`（item_id 不在
  命名空间），`BrowseOPCItemIDs` 的 `count=` 是否符合预期。

## tag 类型表

| item_id 模板 | dtype | 波形 | 可写 | EU range |
|---|---|---|---|---|
| `Random.Int4.{i}` | VT_I4 | random 0..=100 | 否 | (0, 100) |
| `Random.Real8.{i}` | VT_R8 | random 0.00..100.00（两位小数） | 否 | (0, 100) |
| `Square.Real8.{i}` | VT_R8 | 方波 0/100 | 否 | (0, 100) |
| `Sawtooth.Real8.{i}` | VT_R8 | 锯齿 0..100 | 否 | (0, 100) |
| `Triangle.Real8.{i}` | VT_R8 | 三角 0..100..0 | 否 | (0, 100) |
| `BucketBrigade.Int4.{i}` | VT_I4 | 计数器（write 设值） | **是** | (0, 100) |
| `WriteTag.Int4.{i}` | VT_I4 | 寄存器（write 覆盖） | **是** | — |
| `AltBool.Bool.{i}` | VT_BOOL | 交替 true/false | 否 | — |
| `_System.Time`（单例，无 `.{i}`） | VT_R8 | UNIX epoch 秒 | 否 | — |

`{i}` = 0..count-1。browse 树形：`Random → Int4 → {0,1,...}`（数字索引叶）。

- **VQT 写**：可写 tag 支持 `IOPCSyncIO2::WriteVQT` / `IOPCAsyncIO3::WriteVQT` 的 quality 与
  timestamp 覆盖（后续 `read` 原样回读）；普通 `Write` 会清除覆盖，回落 `GOOD` + 当前时间。
- **EU range**：仅作为 `item_range` 元数据（供订阅 deadband 计算），写值按原样存储，不截断/拒绝。
  带 range 的 tag 还会在 `IOPCItemProperties` / `IOPCBrowse` 属性块中额外暴露
  `TIMESTAMP`、`SCAN_RATE`、`DESCRIPTION`、`EU_TYPE` / `LOW_EU` / `HIGH_EU`（共 10 个属性；
  无 range 的 tag 为 7 个：4 内置 + timestamp + scan rate + description）。
- **请求类型**：仅接受 canonical 类型（或 0）；请求转换类型/非空 access path/blob 会逐项拒绝
  （`OPC_E_BADTYPE` / `OPC_E_UNKNOWNPATH` / `E_INVALIDARG`）。

## 配置优先级

| 来源 | 说明 |
|---|---|
| `opc-da-server-sim.ini`（exe 同目录）| **首选**。`count = N` 行（大小写不敏感/支持注释）；SCM 自动启动也生效；越界值告警回落默认 100，非法/缺失回退 env |
| `OPC_DA_SIM_COUNT`（环境变量）| ini 缺失/非法时 fallback；仅手动启动（终端继承 env）时可靠 |
| 默认 | 100（801 tag）|

## 测试

```bash
cargo test -p opc-da-server-sim    # 38 单测：waveform(8) + tags(5) + data_source(22) + runtime(3)
```

数据源正确性（值域 / read-write 往返 / 越界语义 / deadband EU）由单测覆盖。端到端互操作用标准
OPC client 手测（browse / read / write / subscribe）。

## 已知限制

- **DA 1.0**：不支持 `IOPCAsyncIO` / `IDataObject`；请使用 DA 2.0/3.0 client。
- **cache/device 语义**：`dwSource` / `dwMaxAge` 当前忽略（read-time 数据源，无服务端缓存）；详见 `opc-da-server` README。
- **远程 DCOM 激活**：跨机连接需 `OPCproxy.dll` + server 以 Windows Service / RunAs 方式运行
  （console EXE 仅本机激活）。本机 e2e 不涉及。
- **`/RegServer` 需管理员**：写 `HKLM` / `HKCR`。
- **0-item 请求**：库对 `AddItems(0)` / `Read(0)` / `RemoveItems(0)` 返回 `S_OK` + out=null（空操作
  成功）。部分 client（如 Prosys）发 0-item 请求做连接握手；旧实现返 `E_POINTER` 且不写 out，
  client 读未初始化 out 会进程内崩溃（`Read of address xxx`）。

## 与 `opc-da-server` 库的关系

`opc-da-server` 是 OPC DA Custom Server **库**（lib + 自带一个最小 demo bin `opc-da-rs.Server.1`，
4 个 tag 的 `SimDataSource`）。本 crate 是基于该库的**独立示例**：

- 独立 ProgID / CLSID（不冲突）；
- 更完整的 Matrikon 风格 tag 集（8 类型 × count）；
- 示范自定义 `DataSource`（`tags.rs` 类型表 + `waveform.rs` 值生成 + `data_source.rs` trait 实现）的完整接入流程。

库的 `DataSource` trait（`opc-da-server/src/data_source.rs`）是扩展点——本 crate 的 `SimDataSource`
即一个参考实现，可作为编写协议网关数据源（Modbus / S7 / UA 桥接）的模板。

---

详见设计 spec：[`docs/superpowers/specs/2026-08-04-opc-da-server-sim-design.md`](../docs/superpowers/specs/2026-08-04-opc-da-server-sim-design.md)。
