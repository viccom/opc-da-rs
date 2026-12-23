# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目地图

Windows 平台的 OPC DA（Data Access）全栈 Rust 工作区：异步**客户端**（TUI + 两种桌面 GUI）用于浏览 / 读取 / 写入 / 订阅标签，原生 **OPC DA 2.0/3.0 服务器**库，以及对标 Matrikon 的**仿真服务器**。Rust 2024 edition（工具链 ≥ 1.93.1），核心依赖 Windows COM/DCOM，**只能在 Windows 上编译和运行**。

Cargo 工作区包含 7 个 crate（根 `Cargo.toml` 的 `members`）：

| Crate | 版本 | 角色 |
| :--- | :--- | :--- |
| `opc-cli` | 0.1.0 | 交互式 TUI（`ratatui` + `crossterm` + `tokio`），`#![forbid(unsafe_code)]` |
| `opc-da-client` | 0.3.1 | OPC DA 通信库（`windows-rs`）；`OpcProvider` async trait（20 方法）；features: `opc-da-backend`（默认）/ `test-support` / `e2e` |
| `opc-da-desktop` | 0.1.0 | Tauri 2 桌面 GUI（Rust 后端 + React 18/TS 前端，`ui/` 目录） |
| `opc-da-gpui` | 0.1.0 | 原生 GPUI 桌面 GUI（`gpui-kit` 1.1，纯 Rust，无 WebView；仅 x64） |
| `opc-da-server` | 0.1.0 | OPC DA 2.0/3.0 Custom Interfaces 服务器库（out-of-process COM server，含全局推送调度器 + GIT 跨 apartment 回调） |
| `opc-da-server-sim` | 0.1.0 | 仿真服务器（薄包装 `opc-da-server`，对标 `Matrikon.OPC.Simulation`） |
| `opc-da-client-test` | 0.1.0 | 测试程序（`e2e` 默认 / `matrix` / `stress` 子命令，`publish = false`） |

### 目录结构（精简）

```
opc-cli/                                  # Cargo 工作区根
├── .cargo/config.toml                    # MSVC linker（x64 + i686）；x64 rustflags /STACK:8000000（gpui-kit 要求）
├── Cargo.toml                            # members = 上述 7 个；exclude = ["compat/*"]
├── CLAUDE.md / README.md / README.zh-CN.md
├── ARCHITECTURE_DIAGRAM.md               # 高层导航图
├── DCOM_GUIDE.md                         # 同步/异步/订阅 × DCOM 通讯与认证详解
├── ROADMAP.md                            # 2026-07-28 客户端完整化计划（已完成，历史追踪）
├── docs/archive/                         # 历史分析报告（PRODUCTION_READINESS_AUDIT.md）
├── docs/superpowers/{specs,plans}/       # 历史设计与实现计划
├── Makefile / verify.sh / rustfmt.toml
├── scripts/                              # verify.ps1 / commit.ps1 / package*.ps1 …
├── logs/                                 # 各应用按日滚动日志（gitignored）
├── vendor/redist/                        # OPC Core Components 可再分发说明（不 commit 实体 dll/msi）
│
├── opc-cli/src/{main.rs, app.rs, ui.rs}  # TUI 事件循环 / 状态机 / 渲染
│
├── opc-da-client/                        # 客户端库（真相源：architecture.md + spec.md）
│   ├── .winmd/                           # OPCDA.winmd + OPCCOMN.winmd
│   ├── examples/{remote_list.rs, verify_dcom_auth.rs}
│   ├── tests/e2e.rs                      # feature=e2e，真实服务器端到端
│   └── src/
│       ├── lib.rs                        # 公开导出面
│       ├── provider.rs                   # async trait OpcProvider（20 方法契约）
│       ├── subscription.rs               # SubscriptionHandle + IOPCDataCallback sink + 健康监测
│       ├── fusion_reader.rs              # FusionReader（推送优先 + 同步轮询兜底）
│       ├── com_guard.rs                  # RAII：CoInitializeEx(MTA)
│       ├── com_worker.rs                 # 专用 COM 线程 + mpsc/oneshot + 池化重连 + 订阅重建
│       ├── helpers.rs                    # friendly_com_hint() / format_hresult()
│       ├── backend/{mod.rs, opc_da.rs, connector.rs}
│       ├── bindings/                     # ⚠ 冻结的 winmd bindgen 产物（勿手改）
│       └── opc_da/                       # COM 类型化封装
│           ├── com_utils.rs / errors.rs / typedefs.rs
│           └── client/{mod.rs, iterator.rs, v1/, v2/, v3/, traits/*}
│
├── opc-da-server/src/                    # 服务器库
│   ├── lib.rs / class_factory.rs / data_source.rs / registry.rs / runtime.rs / shutdown.rs
│   ├── bin/opc-da-server.rs              # 可执行入口（/RegServer 等）
│   └── objects/                          # COM 对象实现（server/group/browse/enumerators/
│                                         #   connection_point/publisher/scheduler/…）
│
├── opc-da-server-sim/src/{main.rs, data_source.rs, runtime.rs, tags.rs, waveform.rs}
├── opc-da-desktop/src/{main.rs, lib.rs, app.rs, state.rs, error.rs, commands/*, ipc/*}
├── opc-da-gpui/src/{main.rs, app_view.rs, opc.rs, runtime.rs, groups.rs, …}
└── opc-da-client-test/src/{main.rs, e2e.rs, interface_matrix.rs, stress.rs, report.rs, server_proc.rs}
```

更深的技术真相源：`opc-da-client/architecture.md`（技术设计）与 `opc-da-client/spec.md`（行为契约）。

### 核心架构（必读）

1. **稳定 API + 可替换后端**：`OpcProvider`（`opc-da-client/src/provider.rs`）是面向消费者的 async trait（20 方法：list/browse/read/write/subscribe/status/properties/locale 等）。实现 `OpcDaClient` 通过泛型 `ServerConnector`（`backend/connector.rs`）与真实 COM 解耦，单测可在任意 OS 用 mock 跑。`opc-da-backend`（默认 feature）启用真实 COM 后端；`test-support` feature 经 `mockall::automock` 生成 `MockOpcProvider`。
2. **COM 线程模型**：`ComWorker::start()` 起专用 `std::thread`，`CoInitializeEx(MTA)` 并独占所有 COM 指针；async 方法把请求包成 `ComRequest`，经 tokio `mpsc` 发给 worker，结果经 `oneshot` 回传。worker 按 ProgID 池化连接（`HashMap<String, C::Server>`），`dispatch_with_retry` 遇 RPC 失效码驱逐代理、重连并退避重试。订阅由 worker 内健康监测线程（`HealthMonitorConfig`）观察 `last_update`，静默失效时自动 `RebuildSubscription`（指数退避）。
3. **TUI 事件循环**：`opc-cli/src/main.rs` 的 `run_app` 是单线程 tick 循环：`poll_*_result()`（非阻塞 `try_recv`）→ 渲染 → 100ms 内取一键。`app.rs` 的 `App` 是状态机，`CurrentScreen` 枚举驱动渲染与按键路由；每个长操作 `start_*` 设 `Loading` + `tokio::spawn`（带 `timeout`），`poll_*` 收割。
4. **Browse 策略**：`browse_tags` 先 `query_organization()` 判型；hierarchical 优先 `OPC_FLAT` 快速路径，失败/空则递归回退（`browse_recursive`：先 branches 后 leaves，DOWN 后**总是** UP 防位置腐蚀）。`tags_sink` 支持超时收割部分结果；`max_tags`（默认 10000）与 `MAX_DEPTH`（50）硬上限。
5. **服务器侧**：`opc-da-server` 以 out-of-process COM server 暴露 DA 2.0/3.0 Custom 接口（`IOPCServer`/`Group`/`ItemMgt`/`SyncIO`/`AsyncIO2`/`Browse`/`ItemProperties`；不支持 DA 1.0 的 `IOPCAsyncIO`/`IDataObject`），`DataSource` trait 由使用方注入；`opc-da-server-sim` 是参考实现。全局推送调度器（`objects/scheduler.rs`）+ GIT 跨 apartment 回调使 STA 客户端正常收 `OnDataChange`。

## 常用命令

所有命令从**工作区根目录**运行。质量门用 `pwsh`（PowerShell 7），不是 `powershell`。

| 任务 | 命令 |
| :--- | :--- |
| 构建（debug） | `cargo build` 或 `make debug` |
| 运行 TUI | `cargo run --bin opc-cli` |
| 运行 GPUI 客户端 | `cargo run -p opc-da-gpui` |
| 构建 Tauri 桌面端 | `make desktop-build`（先构建 `ui/` 前端，再 release 二进制） |
| 快速测试 | `cargo test --workspace` 或 `make test` |
| **完整质量门** | `pwsh -File scripts/verify.ps1` 或 `make verify` 或 `./verify.sh` |
| 格式检查 | `cargo fmt --all -- --check` |
| Lint | `cargo clippy --workspace --all-targets --all-features -- -D warnings` |
| 文档 | `cargo doc --no-deps --package opc-da-client` |
| e2e 测试程序 | `cargo run -p opc-da-client-test`（默认 `e2e`；另有 `matrix` / `stress`） |
| 注册仿真服务器 | `target\release\opc-da-server-sim.exe /RegServer`（需管理员；会覆盖机器注册） |
| 查看日志 | `make logs` 或 `pwsh -File scripts/check-logs.ps1` |

**跑单个测试**：`cargo test -p <crate> <test_name>`，例如 `cargo test -p opc-cli test_handle_key_event_press_release`。

**提交工作流**（先跑质量门再 commit+push）：`pwsh -File scripts/commit.ps1 -Message "<conventional commit>"`（等价 `make commit MSG="..."`）。

**打包发布**：现代 Win10+ 用 `make package`；遗留 Win7/Server 2008 R2 用 `make package-win7`。**不要绕过这些脚本手搓打包**——Win7 流程包含静态 CRT 链接、polyfill DLL 编译和 PE 导入表二进制 patch（polyfill 源码需在 `compat/` 下，当前仓库未附带，见「已知坑」）。

## 编码约定

- **禁止 panic**：生产代码中**不得**使用 `unwrap()` / `expect()` / 直接 panic。所有可失败函数返回 `OpcResult<T>`。
- **错误传播**：用 `.context()` / `.with_context()` 包裹；传播前用 `map_err(|e| { tracing::error!(...); e })` 先记日志，以保留原始 HRESULT。
- **HRESULT 友好提示**：用 `friendly_com_hint()` / `format_hresult()`（`helpers.rs`）把晦涩的 COM/DCOM HRESULT 翻成可读串。
- **Clippy 极严**：工作区 `clippy::all = deny`、`pedantic`/`cargo`/`nursery = warn`、`undocumented_unsafe_blocks = deny`。部分项已 allow（见根 `Cargo.toml`）。提交前本地跑一遍 `make verify`。
- **unsafe 规则随 crate 而异**：`opc-cli` 与 `opc-da-desktop` 是 `#![forbid(unsafe_code)]`；`opc-da-client` / `opc-da-server` 允许 unsafe（COM 必需），但每个 unsafe 块**必须有 `// SAFETY:` 注释**解释不变量。
- **rustfmt**：`max_width=100`、4 空格、Unix 换行（见 `rustfmt.toml`）。
- **文档**：公开项用 `///`，可失败函数必须有 `# Errors` 段。
- **日志**：`tracing`，各应用写入 `logs/<crate>.log.YYYY-MM-DD`（每日滚动；`RUST_LOG` 可覆盖级别）。格式规范见 `opc-cli/logfile_format.md`，级别约定见 `opc-da-client/architecture.md` §6。
- **新增 OPC 操作**：在 `OpcProvider` 加方法 + `ComRequest` 加枚举分支 + worker `match` 加分发 + `OpcDaClient` 加实现。
- **新增 COM 接口**：`bindings/` 生成 → `opc_da/client/traits/` 加 trait 文件 → `v1/v2/v3/mod.rs` 挂载版本。

## 验证规则

`pwsh -File scripts/verify.ps1` 按顺序串行执行，**任一步非零退出即中止**：

1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
3. `cargo test --doc --workspace`
4. `cargo test --workspace`
5. `compat/*/` polyfill 逐个独立编译（**仅当 `compat/` 目录存在**；它在工作区 `exclude` 中，`cargo test --workspace` 不会覆盖）
6. 构建 `opc-da-server` + `opc-da-server-sim`，必要时 `/RegServer`（ProgID 未注册时；需管理员）
7. `cargo run -p opc-da-client-test`：e2e 全流程 **32 探针**
8. `cargo run -p opc-da-client-test -- matrix`：DA 2.0/3.0 接口覆盖矩阵 **75 探针**

改哪类代码跑什么：

| 改动 | 最低验证 |
| :--- | :--- |
| 任意 Rust 代码 | `cargo fmt --check` + `cargo clippy --workspace --all-targets --all-features -- -D warnings` |
| `opc-da-client` 公共 API / trait | `cargo test --workspace` + 相关 mock 测试；触及 COM 路径时跑 `cargo test -p opc-da-client --features e2e`（需本机 OPC 服务器） |
| `opc-da-server` / `sim` | `make verify`（含 e2e 32 探针 + matrix 75 探针） |
| `opc-da-desktop` 前端 | `cd opc-da-desktop/ui && npm run build` + `cargo build -p opc-da-desktop` |
| `compat/` polyfill（若存在） | `make verify` 第 5 步单独构建；Win7 打包用 `make package-win7` |

## 常见流程

- **远程 DCOM 改动**：注意 `COSERVERINFO`/`COAUTHINFO`/`COAUTHIDENTITY` 三层内存由 `ServerInfoBridge`/`AuthInfoBridge` 以 `Box` 拥有（`typedefs.rs`），不要退回「返回临时再取址」的悬垂写法；`AuthCredentials` 空 `user` 表示当前登录用户（`pAuthInfo: null`）。现场排障见 `DCOM_GUIDE.md`。
- **新增客户端 GUI**：复用 `opc-da-client` 的 `OpcProvider`；订阅用 `subscribe`（推送）或 `FusionReader`（推送 + 轮询兜底）。`opc-da-desktop` 经 Tauri `Channel` 推前端，`opc-da-gpui` 经自有 tokio runtime 桥接 GPUI executor（`src/runtime.rs`）。
- **新增服务器数据源**：实现 `opc-da-server` 的 `DataSource` trait 并调用 `runtime::serve`；参考 `opc-da-server-sim/src/data_source.rs`。
- **改打包脚本**：`scripts/package.ps1`（现代）与 `scripts/package-win7.ps1`（Win7）是唯一入口；Win7 流程依赖 `compat/` 三个 polyfill crate。
- **写设计/计划文档**：放 `docs/superpowers/specs/` 或 `docs/superpowers/plans/`（现有历史文档可参考格式）。

## 安全边界

- **`opc-da-client/src/bindings/` 是冻结的 winmd bindgen 产物**（`#[allow(warnings)]`）——**不要手改**；类型层改动写在 `opc_da/` 之上。
- **`compat/` 被排除在工作区外**（根 `Cargo.toml` 的 `exclude`）——当前仓库**不含**该目录，Win7 打包前需自行提供 polyfill 源码。
- **`.cargo/config.toml` 写死本机 MSVC linker 路径**——换机器构建失败先改这里；CI 会删除 `linker` 行但保留 `rustflags`（`/STACK:8000000` 是 gpui-kit 的硬要求）。
- **`/RegServer` 需管理员权限，且会改写 `HKCR` 下两个 ProgID 的 `LocalServer32` 指向本仓库的 debug/release exe**——覆盖机器上原有安装，谨慎执行。
- **不提交**密钥、凭据、`.env`、实体 `.dll`/`.msi`（`vendor/redist/` 只放说明；`.gitignore` 已忽略 `*.dll`/`*.exe`/`*.msi`）。DCOM 凭据只在运行时经 `AuthCredentials` 传入，不落盘。
- **`target/`、`logs/`、`node_modules/`、`ui/dist/`、`.zcode/`、`.openidea/`** 均被 gitignore。

## 已知坑

- **OPC 位宽（32/64）与 `IOPCServerList` 枚举**：OPC DA 服务器（Matrikon/Kepware）常只把 Implemented Categories(CATID) 注册在 **32位注册表视图**。64位 `IOPCServerList::EnumClassesOfCategories` 枚举 32位 CATID → 返回空（`list_servers` 空）。但 CLSID/ProgID 通常 32+64 位都有，所以 `connect`/`browse`/`read`/`write`（直连路径）正常。远程机的 OPC Core Components 也可能只装 32位。本机 e2e（64位）与远程 e2e（64/32位）均验证：list/browse/read/write 跨位宽工作；`list_servers` 按 CATID 枚举受位宽影响。
- **跨位宽 marshaling 崩溃**：32位客户端连 64位仿真服务器，若 `System32\OPCProxy.dll`（64位）缺失，`OPCITEMDEF` 打包错位可致崩。解法：构建并注册 32位 server（`cargo build --release -p opc-da-server-sim --target i686-pc-windows-msvc`）。`opc-da-gpui` 仅 x64（gpui-kit 不提供 32 位构建）。
- **`AuthInfo`/`ServerInfo` Bridge（已修，现行设计）**：Bridge 以 `native: Box<COAUTHINFO>`/`Box<COAUTHIDENTITY>` 持有全部三层内存，move 后指针仍有效（回归测试 `auth_identity_native_pointers_survive_move`）；`create_server2`/`get_servers` 用 Bridge 构造带凭据 `COSERVERINFO`，空 `user` → `pAuthInfo: null`。历史教训：早期 `try_to_native()` 返回临时再取址导致悬垂（32位 `0x800703E6`），不要再引入该模式。
- **远程订阅（reverse-DCOM callback）**：`subscribe` 的 `IOPCDataCallback` sink 需服务器**反向回调**客户端。本机订阅工作（e2e 验证收到 OnDataChange）；远程订阅的 `Advise` 需客户端机器**允许入站 DCOM** + sink 可编组，否则报 `0x800706BA`（RPC unavailable）。这是 DCOM callback 配置，非库 bug。`FusionReader` 可在回调不通时自动降级为同步轮询。
- **OPC-BUG-001 已修**（`StringIterator` 的 `E_POINTER` 洪流，已在 `next()` 中清缓存修复）；caller 端的 `is_known_iterator_bug()` workaround 已移除，不要再加回来。
- **DCOM 过滤是有意省略的**：`Client` 不过滤 `CATID_OPCDAServer10/20` 以免漏掉注册表元数据不全的服务器，多余的非 OPC GUID 在 `guid_to_progid` 转换阶段过滤。这不是 bug。
- **`ROADMAP.md` 是 2026-07-28 的客户端完整化计划**，Phase 1-3 已全部完成并经真实服务器 e2e 验证（2026-07-29）；后续演进（server/sim/desktop/gpui）不在该文件范围内。

## 交付格式

完成改动后总结：

1. **改了什么**——按文件/模块列出改动要点。
2. **怎么验证的**——列出实际执行的验证命令及结果（`fmt`/`clippy`/`test`/`verify`）；跳过的步骤必须显式说明。
3. **风险与未覆盖点**——注明需要真机（OPC 服务器、远程 DCOM、管理员注册）才能验证的部分，禁止把未验证项报告为完成。
