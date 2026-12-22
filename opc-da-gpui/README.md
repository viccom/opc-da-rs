# opc-da-gpui

基于 [gpui-kit](https://gpui-kit.com)（Longbridge 的 GPUI 桌面框架）的 **原生 Rust** OPC DA 客户端，
与 [`opc-da-desktop`](../opc-da-desktop)（Tauri 2 + React）信息架构一一对应：列服务器 / 连接 / 状态 →
多订阅组 → 树形 Add Tags → 虚拟化实时表格（过滤 / 排序 / 双击写值）→ 融合模式（订阅 + 同步兜底）。
整条链路都在 Rust 内，没有 WebView / IPC 层：GPUI 视图直接调用 [`opc-da-client`](../opc-da-client)。

- **Windows-only**（OPC DA 基于 COM/DCOM；非 Windows 由 `compile_error!` 拒编译）。
- 仅 x64（gpui-kit 不提供 32 位 Windows 构建）。

## 架构

```
opc-da-gpui/src/
├── main.rs              # 入口：日志、tokio runtime、gpui_kit::application → open_window(AppView)
├── runtime.rs           # tokio 桥接：opc-da-client 的 async API 依赖 tokio，GPUI 用自己的 executor
├── opc.rs               # OpcService（host/凭据绑定的 OpcDaClient）+ 订阅/融合 runner → StreamEvent
├── groups.rs            # GroupsModel：订阅组纯状态机（无 GPUI 依赖，单测）
├── app_view.rs          # 顶层视图 + 事件泵（tokio 通道 → 按组批量写表）+ 启停流 / 写值
├── connection_panel.rs  # 顶部：host/凭据、Refresh、服务器列表、连接/断开、CLSID/状态
├── group_sidebar.rs     # 左侧：组列表（新建 / 选中 / 删除）
├── group_editor.rs      # 活动组：名称 / 刷新率 / 模式 / Add Tags… / Start / Stop
├── tag_browser.rs       # Add Tags 对话框：懒加载分支树 + 叶列表多选
├── tag_table.rs         # DataTable delegate：行数据 + 过滤 + 排序
└── write_dialog.rs      # 写值对话框（true/false / 整数 / 浮点 / 文本）
```

**所有权**：`AppView` 是 `GroupsModel`、各组 `TableState`、数据流票据的唯一所有者；子视图只持有展示
快照，经事件把意图交回。订阅数据流：tokio runner → `UnboundedSender<StreamEvent>` → 前台事件泵批量写表。

## 构建 / 运行

```powershell
cargo run -p opc-da-gpui                 # debug（有控制台 + stderr 日志）
cargo build --release -p opc-da-gpui     # release：GUI 子系统，无控制台
```

- 首次构建需编译 GPUI 依赖树，约 5–10 分钟；之后增量。
- Windows x64 链接带 `/STACK:8000000`（见仓库 `.cargo/config.toml`，gpui-kit 的要求）。
- 日志：`<exe 同目录>\logs\opc-da-gpui.log.YYYY-MM-DD`（每日滚动，保留 7 份；`RUST_LOG` 可覆盖级别）。

## 使用

1. **Select the OPC Server**：填 host（默认 `localhost`）与可选 DCOM 凭据 → *Refresh* 列出服务器 →
   点列表项连接；*Disconnect* 断开（会停掉全部订阅）。
2. **New group** 新建订阅组 → *Add Tags…* 在树里选 tag（左侧分支树按需加载，右侧叶列表可过滤 / All / None）→
   *Start* 开始接收数据；表格支持过滤、点列头排序、双击行写值。
3. *Mode* 切换 **订阅 / 融合**：融合模式订阅不通时自动同步兜底，编辑条显示 `推送模式` / `同步兜底：原因`。

## 测试

```powershell
cargo test -p opc-da-gpui
```

纯逻辑单测：组状态机（`groups.rs`）、表格过滤 / 排序（`tag_table.rs`）、写值解析（`write_dialog.rs`）。
端到端用标准 OPC DA server 手测（browse / subscribe / write / fusion）。

## 已知限制

- 不做 UA / Automation 接口；只走 DA 2.0/3.0 Custom（由 `opc-da-client` 决定）。
- 表格双击行即打开写值对话框（Tauri 版是双击值单元格）。
- 无连接配置持久化；重启后重新输入。
