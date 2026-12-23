# Architecture Diagram

> **TL;DR**: 一张图 + 一棵树 + 两条流。说明 crate 分层、模块归属、请求路径。
>
> 技术真相源在 [`opc-da-client/architecture.md`](opc-da-client/architecture.md)；
> 行为契约真相源在 [`opc-da-client/spec.md`](opc-da-client/spec.md)。
> 本文件只做**导航**，不重复细节。最后核对：2026-12-23。

---

## 1. Workspace 总览

工作区 7 个 crate，覆盖 OPC DA 的**客户端**与**服务器**两侧：

```
                        ┌──────────────────────────────────────────────────┐
                        │            Cargo Workspace (7 members)           │
                        │     Cargo.toml (exclude = ["compat/*"])          │
                        └────────────────────────┬─────────────────────────┘
                                                 │
        ┌───────────────┬────────────────┬───────┴────────┬──────────────────┐
        │  client 侧    │                │                │   server 侧      │
        ▼               ▼                ▼                ▼                  ▼
 ┌────────────┐ ┌──────────────┐ ┌──────────────┐ ┌──────────────┐ ┌─────────────────┐
 │  opc-cli   │ │opc-da-desktop│ │ opc-da-gpui  │ │opc-da-server │ │opc-da-server-sim│
 │  TUI 终端  │ │ Tauri 2 GUI  │ │ GPUI 原生 GUI│ │  服务器库    │ │  仿真服务器     │
 │ ratatui +  │ │ React 18/TS  │ │  gpui-kit    │ │ DA 2.0/3.0   │ │ (Matrikon 对标) │
 │ crossterm  │ │  + Rust 后端 │ │  纯 Rust     │ │ Custom 接口  │ │                 │
 │forbid unsafe││             │ │  仅 x64      │ │              │ │                 │
 └─────┬──────┘ └──────┬───────┘ └──────┬───────┘ └──────┬───────┘ └────────┬────────┘
       │               │                │                │                  │
       └───────────────┴────────────────┘                │                  │
                       │                                 │                  │
                       ▼                                 ▼                  │
              ┌─────────────────┐              ┌─────────────────┐          │
              │  opc-da-client  │              │  opc-da-server  │◄─────────┘
              │   客户端库      │              │   (被 sim 复用) │
              │ OpcProvider(20) │              │  DataSource 注入│
              └────────┬────────┘              └────────┬────────┘
                       │                                │
                       ▼                                ▼
              ┌─────────────────────────────────────────────────┐
              │      Windows COM / DCOM（本机或跨机器 RPC）      │
              │   客户端与服务器在同一协议两端，可互相对接        │
              └─────────────────────────────────────────────────┘

              ┌──────────────────────┐
              │  opc-da-client-test  │  驱动 opc-da-client 对接
              │ e2e / matrix / stress│  opc-da-server(-sim)，
              └──────────────────────┘  并管理与注册 server 进程
```

**三条关键约束**：

- 客户端 crate **永远不**直接碰 COM 指针——所有 OPC 调用经 `OpcProvider`。
- `OpcProvider` 是稳定 API；`OpcDaClient` 是可替换实现（泛型 `ServerConnector`）。
- 服务器 crate 通过 `DataSource` trait 注入业务数据；`opc-da-server-sim` 是参考实现。

---

## 2. 目录树（不含 `target/` / `.git/` / `node_modules/`）

```
opc-cli/                                      # 工作区根
├── .cargo/config.toml                        # MSVC linker（x64 + i686）
│                                             #   x64 rustflags: /STACK:8000000（gpui-kit）
├── CLAUDE.md                                 # 项目 AI 指令（规范：项目地图→…→交付格式）
├── README.md / README.zh-CN.md               # 项目门面（英文 / 中文）
├── ARCHITECTURE_DIAGRAM.md                   # 本文件
├── DCOM_GUIDE.md                             # 同步/异步/订阅 × DCOM 通讯与认证详解
├── ROADMAP.md                                # 客户端完整化计划（Phase 1-3 已完成，历史追踪）
├── THIRD_PARTY_LICENSES.md
├── Cargo.toml / Cargo.lock                   # members = 7 crate；exclude = ["compat/*"]
├── Makefile                                  # debug/test/verify/desktop-*/package/commit
├── verify.sh                                 # bash 入口 → pwsh scripts/verify.ps1
├── rustfmt.toml                              # max_width=100, 4 空格, Unix LF
│
├── docs/
│   ├── archive/PRODUCTION_READINESS_AUDIT.md # 2026-07-30 v0.3.0 审计（已归档，P0 均已修复）
│   └── superpowers/
│       ├── specs/                            # 历史设计文档（DCOM/Fusion/Server/Scale/Sim）
│       └── plans/                            # 历史实现计划（client-test e2e / server-sim）
│
├── scripts/
│   ├── verify.ps1                            # fmt→clippy→doctest→test→compat→e2e 32 探针→matrix 75 探针
│   ├── commit.ps1                            # verify 后 commit + push
│   ├── check-logs.ps1
│   ├── package.ps1 / package-win7.ps1        # 现代 Win10+ 与遗留 Win7/2008 R2 打包
│   └── Merge-ToMain.ps1
│
├── logs/                                     # 各应用按日滚动日志（gitignored）
├── vendor/redist/README.md                   # 可再分发说明（不 commit 实体 dll/msi）
│
├── opc-cli/                                  # ① TUI 客户端（forbid unsafe）
│   ├── Cargo.toml                            # 依赖 opc-da-client + ratatui/crossterm
│   ├── logfile_format.md                     # 日志行格式规范
│   └── src/{main.rs, app.rs, ui.rs}          # 事件循环 / App 状态机 / 渲染
│
├── opc-da-client/                            # ② 客户端库（version = 0.3.1）
│   ├── Cargo.toml                            # features: opc-da-backend / test-support / e2e
│   ├── README.md / README.zh-CN.md / CHANGELOG.md
│   ├── architecture.md                       # 技术真相源
│   ├── spec.md                               # 行为契约真相源
│   ├── .winmd/                               # OPCDA.winmd + OPCCOMN.winmd（bindgen 输入）
│   ├── examples/
│   │   ├── remote_list.rs                    # 远程 DCOM 枚举诊断 CLI
│   │   └── verify_dcom_auth.rs               # DCOM 凭据验证 CLI
│   ├── tests/e2e.rs                          # 真实服务器端到端（feature = e2e）
│   └── src/
│       ├── lib.rs                            # 公开导出面（prelude + re-exports）
│       ├── provider.rs                       # async trait OpcProvider（20 方法契约）
│       ├── subscription.rs                   # SubscriptionHandle + IOPCDataCallback/Shutdown sink
│       ├── fusion_reader.rs                  # FusionReader（推送优先 + 同步轮询兜底）
│       ├── com_guard.rs                      # RAII：CoInitializeEx(MTA)
│       ├── com_worker.rs                     # 专用 COM 线程 + mpsc/oneshot + 池化重连 + 订阅健康监测
│       ├── helpers.rs                        # friendly_com_hint() / format_hresult()
│       ├── backend/
│       │   ├── opc_da.rs                     # OpcDaClient<C: ServerConnector>
│       │   └── connector.rs                  # ServerConnector trait + ComConnector（持 host/凭据）
│       ├── bindings/                         # ⚠ 冻结的 winmd bindgen 产物（勿手改）
│       │   ├── comn/{mod.rs, bindings.rs}    # IOPCCommon / IOPCShutdown 等
│       │   └── da/{mod.rs, bindings.rs}      # 全部 OPC DA 接口
│       └── opc_da/                           # COM 类型化封装
│           ├── com_utils.rs                  # VariantClear / RemotePointer / clear_variant_array
│           ├── errors.rs                     # OpcError + From<HRESULT>
│           ├── typedefs.rs                   # ServerStatus/AuthInfo/ServerInfo + Bridge（Box 持有）
│           └── client/
│               ├── mod.rs / iterator.rs      # ComServer/ComGroup 聚合；StringIterator（OPC-BUG-001 已修）
│               ├── v1/ v2/ v3/               # DA 版本入口
│               └── traits/                   # 每个 COM 接口一文件（server/common/browse*/
│                                             #   item_*/group_*/sync_io*/async_io*/client.rs…）
│
├── opc-da-desktop/                           # ③ Tauri 2 桌面 GUI
│   ├── src/{main.rs, lib.rs, app.rs, state.rs, error.rs}
│   ├── src/commands/{servers,browse,read,write,subscription}.rs   # #[tauri::command]
│   ├── src/ipc/{subscription_runner,fusion_runner}.rs             # rx → Channel<TagUpdate>
│   └── ui/                                   # React 18 + TypeScript（Vite；dist/node_modules 被 gitignore）
│
├── opc-da-gpui/                              # ④ 原生 GPUI 桌面 GUI（仅 x64）
│   ├── assets/                               # 图标（winresource 编译进 exe）
│   └── src/
│       ├── main.rs                           # 入口：日志 + tokio runtime + open_window
│       ├── runtime.rs                        # tokio ↔ GPUI executor 桥接
│       ├── opc.rs                            # OpcService + 订阅/融合 runner → StreamEvent
│       ├── groups.rs                         # GroupsModel 纯状态机（单测）
│       ├── app_view.rs                       # 顶层视图 + 事件泵
│       └── connection_panel / group_sidebar / group_editor /
│           tag_browser / tag_table / write_dialog / theme / i18n .rs
│
├── opc-da-server/                            # ⑤ 服务器库（OPC DA 2.0/3.0 Custom）
│   └── src/
│       ├── lib.rs / runtime.rs               # 对外入口：DataSource trait + serve
│       ├── class_factory.rs / registry.rs    # COM 类厂 / 注册表（/RegServer 双视图）
│       ├── data_source.rs / shutdown.rs      # 数据源契约 / 关停广播
│       ├── bin/opc-da-server.rs              # 可执行入口
│       └── objects/                          # COM 对象实现
│           ├── server.rs / public_groups.rs / item_properties.rs
│           ├── browse.rs / browse_da3.rs / browse_filter.rs / enumerators.rs
│           ├── connection_point.rs / publisher.rs / scheduler.rs / opc_error.rs
│           └── group/{mod.rs, impl_sync_io.rs, impl_async_io.rs,
│                      impl_item_mgt.rs, impl_item_ext.rs,
│                      impl_group_state.rs, impl_connection_point.rs, tests.rs}
│
├── opc-da-server-sim/                        # ⑥ 仿真服务器（Matrikon 对标）
│   └── src/{main.rs, runtime.rs, data_source.rs, tags.rs, waveform.rs}
│
└── opc-da-client-test/                       # ⑦ 测试程序（publish = false）
    └── src/
        ├── main.rs                           # 子命令：e2e（默认）/ matrix / stress
        ├── e2e.rs / interface_matrix.rs / stress.rs
        ├── server_proc.rs                    # server 进程管理与注册
        └── report.rs                         # 结果汇总输出
```

> ⚠ `bindings/` 是 `#[allow(warnings)]` 冻结产物——**不要手改**；改 OPC 类型层请改 `opc_da/` 之上的封装。

---

## 3. 请求路径

### 3.1 客户端读（一次 `read_tag_values` 调用到底层 COM）

```
opc-cli / opc-da-desktop / opc-da-gpui（UI 层）
   │
   │  start_read(...) / invoke("read_tag_values") / OpcService 调用
   ▼
OpcProvider::read_tag_values     ←── async trait（20 方法契约的入口）
   │
   ▼
OpcDaClient<C>::read_tag_values  ←── backend/opc_da.rs
   │  1. 选/建连接（dispatch_with_retry，按 ProgID 池化）
   │  2. 把请求包成 ComRequest::Read
   │  3. tokio::mpsc::Sender.send(req)
   ▼
ComWorker（专用 std::thread，唯一 CoInitializeEx(MTA) 处）
   │  match ComRequest → 调用对应 ComServer/ComGroup 方法
   │  读取 IOPCSyncIO::Read
   │  ↓
   │  RemoteArray<tagOPCITEMSTATE> 到手后：
   │  clear_item_states(&mut arr)        ←── VariantClear 每个 vDataValue
   │  然后再交给 RemotePointer::drop     ←── CoTaskMemFree 数组缓冲
   │  结果打包进 oneshot::Sender
   ▼
回到 async 调用方
   oneshot::Receiver.await → TagValue 列表 → 投递给 UI
```

**为什么这层重要**：`RemotePointer::drop` 只 `CoTaskMemFree` 数组缓冲，**不**做 `VariantClear`——
若不显式遍历清理，嵌入的 BSTR/SafeArray 会在每次读/写时泄漏。`com_utils.rs::clear_variant_array` / `clear_item_states` 是这条路径唯一的兜底点。

### 3.2 服务器推送（订阅数据从 `DataSource` 到客户端）

```
opc-da-server-sim（或自研 server）
   │  DataSource::read()（业务数据）
   ▼
objects/scheduler.rs（全局推送调度器，按组 update_rate 轮询）
   │  检测值变化 / deadband → 生成 OnDataChange 批次
   ▼
objects/publisher.rs + group/impl_connection_point.rs
   │  经 Global Interface Table（GIT）跨 apartment 编组
   │  回调 IOPCDataCallback::OnDataChange（STA 客户端安全）
   ▼
opc-da-client：subscription.rs DataCallbackSink
   │  tx.try_send(TagValue)（非阻塞，不冻结 COM worker）
   ▼
SubscriptionHandle.rx ──► FusionReader（可选：订阅 + 同步轮询兜底）
   │
   ▼
opc-cli 自动刷新 / Tauri Channel<TagUpdate> / GPUI 事件泵批量写表
```

### 3.3 订阅自愈（P0-1）

```
com_worker.rs 健康监测线程（HealthMonitorConfig）
   │  观察每个订阅的 last_update；超过阈值判定 callback 静默死亡
   ▼
ComRequest::RebuildSubscription
   │  unadvise 旧 sink → 重新 advise → 重新 add_items
   │  失败则指数退避，最终经 error 通道通知客户端
   ▼
SubscriptionHandle.rx 不中断（原 mpsc sender 保活，跨重建复用）
```

---

## 4. 关键不变量（违反 = 设计破坏）

| 不变量 | 守护位置 |
| --- | --- |
| COM 指针只在专用线程接触（客户端侧） | `com_worker.rs`（唯一 `CoInitializeEx`） |
| COM 回调经 GIT 编组（服务器侧） | `opc-da-server/objects/publisher.rs` + `connection_point.rs` |
| `OpcProvider` 是稳定 API（不动 trait 旧签名） | `provider.rs`（扩展走新方法） |
| 生产代码不 panic | workspace `clippy::all = deny` + `unwrap_used = deny`（见根 `Cargo.toml`） |
| 每个 `unsafe` 块必须有 `// SAFETY:` | `clippy::undocumented_unsafe_blocks = deny` |
| `bindings/` 不可手改 | `#[allow(warnings)]` + 项目约定 |
| 跨平台测试可跑 | `ServerConnector` trait 让 `MockServerConnector` 注入；CI 无需真 OPC |
| 服务器数据源与协议解耦 | `DataSource` trait（`opc-da-server/src/data_source.rs`） |
| `compat/` 不进工作区 | 根 `Cargo.toml` 的 `exclude`；`verify.ps1` 仅在目录存在时兜底构建 |

---

## 5. 维护备忘

- 新增 OPC 操作 → 在 `OpcProvider` 加方法 + 在 `ComRequest` 加枚举分支 + 在 worker `match` 加处理 + 在 `OpcDaClient` 加分发。
- 新增 COM 接口（客户端）→ 在 `bindings/` 生成 → 在 `opc_da/client/traits/` 加 trait 文件 → 在 `v1/v2/v3/mod.rs` 选择挂载版本。
- 新增 COM 接口（服务器）→ 在 `opc-da-server/src/objects/` 实现对应 `#[implement]` 对象 → 在 `class_factory.rs`/`server.rs` 挂接 → `opc-da-client-test matrix` 加探针。
- 远程 DCOM 改动 → 注意 `COSERVERINFO`/`COAUTHINFO`/`COAUTHIDENTITY` 全由 Bridge `Box` 持有（`typedefs.rs`）；空 `user` → `pAuthInfo: null`（当前登录用户）。现场排障见 `DCOM_GUIDE.md`。
- 测试金字塔：unit（mockall）+ workspace `cargo test` + `make verify`（e2e 32 探针 + matrix 75 探针）+ 真机 `cargo test -p opc-da-client --features e2e`（Windows + 真实 OPC 服务器）。
