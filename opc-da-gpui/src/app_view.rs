//! 顶层视图：连接条 / 组侧栏 / 组编辑条 / 过滤 / 实时表格 / 状态栏。
//!
//! 所有权：`AppView` 是 [`GroupsModel`]、各组 `TableState`、数据流票据（`StreamTicket`）的唯一
//! 所有者；子视图（连接面板 / 侧栏 / 编辑条 / 浏览对话框）只持有展示快照，经事件把意图交回来。
//! 订阅事件由一个前台任务（事件泵）从 tokio 通道取出，按组批量写进表格 delegate。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    Subscription, Task, Window, div, px,
};
use opc_da_client::{TagValue, WriteResult};
use tokio::sync::mpsc;

use crate::connection_panel::{ConnectionPanel, PanelEvent};
use crate::group_editor::{EditorEvent, EditorState, GroupEditor};
use crate::group_sidebar::{GroupSidebar, SidebarEvent, SidebarRow};
use crate::groups::{Group, GroupId, GroupsModel, StreamHandle};
use crate::i18n::tr;
use crate::opc::{
    EVENT_CHANNEL_CAPACITY, OpcService, StreamEvent, StreamMetrics, StreamRequest, StreamTicket,
    start_stream,
};
use crate::runtime::run_opc;
use crate::tag_browser::{TagBrowser, TagBrowserEvent};
use crate::tag_table::{TableChange, TagTableDelegate};
use crate::write_dialog::open_write_dialog;

/// 事件泵单次最多打包的事件数（避免一次 update 持有过多数据）。
const EVENT_BATCH_LIMIT: usize = 65_536;
/// 事件泵单帧最多连续拉取事件的时长，避免持续高流量下永不进入渲染。
const EVENT_DRAIN_BUDGET: Duration = Duration::from_millis(16);

/// 应用主视图。
pub struct AppView {
    service: Arc<OpcService>,
    groups: GroupsModel,
    tables: HashMap<GroupId, Entity<TableState<TagTableDelegate>>>,
    /// 每组表格的 TableEvent 订阅（随组删除一起释放，避免长期运行后只增不减）。
    table_subs: HashMap<GroupId, Subscription>,
    tickets: HashMap<GroupId, StreamTicket>,
    events_tx: mpsc::Sender<StreamEvent>,
    /// UI 通道丢包计数（多组共享，状态栏展示）。
    metrics: Arc<StreamMetrics>,
    prog_id: Option<String>,
    /// 当前各组 tag 列表所属的 DA Server ProgID。连接不同 server 时据此清空旧 tag / 数据；
    /// 断开后重连同一 server 则保留 tag 配置。
    tags_server: Option<String>,
    connection: Entity<ConnectionPanel>,
    sidebar: Entity<GroupSidebar>,
    editor: Entity<GroupEditor>,
    filter: Entity<InputState>,
    /// 最近一次写值结果（状态栏展示）。
    write_result: Option<String>,
    _pump: Task<()>,
    /// 核心子视图订阅（仅作保活，不直接读取）。
    #[allow(dead_code)]
    subscriptions: Vec<Subscription>,
    /// 当前 Add Tags 对话框的订阅（仅作保活；下一次打开时替换释放）。
    #[allow(dead_code)]
    tag_browser_sub: Option<Subscription>,
}

impl AppView {
    /// 组装全部子视图并启动订阅事件泵。
    pub fn new(service: Arc<OpcService>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // 有界通道：UI 跟不上时由生产端丢 Data 并计数，内存不会无限增长。
        let (events_tx, events_rx) = mpsc::channel::<StreamEvent>(EVENT_CHANNEL_CAPACITY);
        let connection = cx.new(|cx| ConnectionPanel::new(Arc::clone(&service), window, cx));
        let sidebar = cx.new(|_| GroupSidebar::new());
        let editor = cx.new(|cx| GroupEditor::new(window, cx));
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("过滤标签…", "Filter tags…")));

        let subscriptions = vec![
            cx.subscribe(&connection, |this, _, event: &PanelEvent, cx| {
                this.on_panel_event(event, cx);
            }),
            cx.subscribe_in(
                &sidebar,
                window,
                |this, _, event: &SidebarEvent, window, cx| {
                    this.on_sidebar_event(event, window, cx);
                },
            ),
            cx.subscribe_in(
                &editor,
                window,
                |this, _, event: &EditorEvent, window, cx| {
                    this.on_editor_event(event, window, cx);
                },
            ),
            cx.subscribe_in(&filter, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = state.read(cx).value().to_string();
                    this.set_filter(&text, cx);
                }
            }),
        ];

        // 事件泵：tokio 侧 runner → 有界 Receiver → 按组批量写表。
        let pump = cx.spawn(async move |this, cx| {
            let mut rx = events_rx;
            while let Some(event) = rx.recv().await {
                let mut batch = vec![event];
                // 拉取到时间预算或批量上限为止：100k tag 的一整帧尽量一次提交，
                // 避免每个 4096 小批都触发一次全表重排。
                let deadline = Instant::now() + EVENT_DRAIN_BUDGET;
                while let Ok(next) = rx.try_recv() {
                    batch.push(next);
                    if batch.len() >= EVENT_BATCH_LIMIT || Instant::now() >= deadline {
                        break;
                    }
                }
                if this
                    .update(cx, |this, cx| this.apply_stream_events(batch, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        Self {
            service,
            groups: GroupsModel::new(),
            tables: HashMap::new(),
            table_subs: HashMap::new(),
            tickets: HashMap::new(),
            events_tx,
            metrics: Arc::new(StreamMetrics::default()),
            prog_id: None,
            tags_server: None,
            connection,
            sidebar,
            editor,
            filter,
            write_result: None,
            _pump: pump,
            subscriptions,
            tag_browser_sub: None,
        }
    }

    // ── 子视图同步 ─────────────────────────────────────────────────────────

    /// 把组列表推给侧栏。
    fn push_sidebar(&self, cx: &mut Context<Self>) {
        let active = self.groups.active_id();
        let rows: Vec<SidebarRow> = self
            .groups
            .groups()
            .iter()
            .map(|g| SidebarRow {
                id: g.id,
                name: g.name.clone(),
                running: g.is_running(),
                mode: g.mode,
                tag_count: g.tag_ids.len(),
                active: active == Some(g.id),
            })
            .collect();
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_rows(rows, cx));
    }

    /// 把活动组状态推给编辑条。
    fn push_editor(&self, cx: &mut Context<Self>) {
        let state = self.groups.active().map(|g| EditorState {
            name: g.name.clone(),
            rate_ms: g.rate_ms,
            mode: g.mode,
            tag_count: g.tag_ids.len(),
            running: g.is_running(),
            busy: g.busy,
            error: g.error.clone(),
            fusion_status: g.fusion_status.clone(),
            connected: self.prog_id.is_some(),
        });
        self.editor
            .update(cx, |editor, cx| editor.set_state(state, cx));
    }

    /// 活动组变化：同步侧栏 + 编辑条（含输入框回填）+ 过滤词。
    fn sync_active_group(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.push_sidebar(cx);
        self.push_editor(cx);
        self.editor
            .update(cx, |editor, cx| editor.sync_inputs(window, cx));
        if let Some(table) = self.active_table() {
            let filter = self.filter.read(cx).value().to_string();
            table.update(cx, |state, cx| {
                state.delegate_mut().set_filter(&filter);
                state.refresh(cx);
            });
        }
        cx.notify();
    }

    fn active_table(&self) -> Option<Entity<TableState<TagTableDelegate>>> {
        self.groups
            .active_id()
            .and_then(|id| self.tables.get(&id).cloned())
    }

    /// 为组创建表格实体（已存在则复用），并订阅双击行 → 写值对话框。
    fn ensure_table(&mut self, id: GroupId, window: &mut Window, cx: &mut Context<Self>) {
        if self.tables.contains_key(&id) {
            return;
        }
        let tags = self
            .groups
            .get(id)
            .map_or_else(Vec::new, |g| g.tag_ids.clone());
        let table = cx.new(|cx| {
            TableState::new(TagTableDelegate::new(tags), window, cx)
                .row_selectable(true)
                .multiple(true)
        });
        let sub = cx.subscribe_in(
            &table,
            window,
            |this, table, event: &TableEvent, window, cx| {
                match event {
                    TableEvent::SelectRow(_) | TableEvent::ClearSelection => {
                        // 选中变化只影响工具栏"删除选中"按钮的可用状态，重绘即可。
                        cx.notify();
                    }
                    _ => {}
                }
                if let TableEvent::DoubleClickedRow(row_ix) = event {
                    let picked = {
                        let state = table.read(cx);
                        let delegate = state.delegate();
                        delegate.row_tag_id(*row_ix).map(|tag| {
                            (
                                tag.to_string(),
                                delegate
                                    .row_value(*row_ix)
                                    .map_or_else(String::new, |v| v.value.clone()),
                            )
                        })
                    };
                    if let Some((tag_id, current)) = picked {
                        this.open_write_dialog(tag_id, current, window, cx);
                    }
                }
            },
        );
        self.table_subs.insert(id, sub);
        self.tables.insert(id, table);
    }

    // ── 子视图事件 ─────────────────────────────────────────────────────────

    fn on_panel_event(&mut self, event: &PanelEvent, cx: &mut Context<Self>) {
        match event {
            PanelEvent::Connected(server) => {
                // 换到另一台 server（或 host/凭据变更后重连）：停掉旧订阅并清空旧 tag / 数据。
                // 断开后重连同一 server 时保留各组的 tag 配置。
                let switched = self.tags_server.as_deref() != Some(server.prog_id.as_str());
                if switched {
                    tracing::info!(
                        from = ?self.tags_server,
                        to = %server.prog_id,
                        "server changed; stopping old streams and clearing group tags/data"
                    );
                    self.stop_all_streams(cx);
                    self.groups.clear_running();
                    self.groups.clear_tags();
                    for table in self.tables.values() {
                        table.update(cx, |state, cx| {
                            state.delegate_mut().set_tag_ids(Vec::new());
                            state.clear_selection(cx);
                            state.refresh(cx);
                        });
                    }
                    self.tags_server = Some(server.prog_id.clone());
                }
                self.prog_id = Some(server.prog_id.clone());
                if switched {
                    // 旧 server 的写值结果已无意义。
                    self.write_result = None;
                }
                // 编辑条的"可浏览"状态取自 prog_id：必须在更新之后推快照。
                self.push_sidebar(cx);
                self.push_editor(cx);
            }
            PanelEvent::Disconnected => {
                self.prog_id = None;
                self.write_result = None;
                self.stop_all_streams(cx);
                self.groups.clear_running();
                self.push_sidebar(cx);
                self.push_editor(cx);
            }
            PanelEvent::Rebinding => {
                // host / 凭据变更：旧连接作废，下次连接任何 server 都按"切换"清空旧 tag。
                self.prog_id = None;
                self.tags_server = None;
                self.write_result = None;
                self.stop_all_streams(cx);
                self.groups.clear_running();
                self.push_sidebar(cx);
                self.push_editor(cx);
            }
        }
        cx.notify();
    }

    fn on_sidebar_event(
        &mut self,
        event: &SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SidebarEvent::Add => {
                let id = self.groups.add_group();
                self.ensure_table(id, window, cx);
                self.sync_active_group(window, cx);
            }
            SidebarEvent::Select(id) => {
                self.groups.select(*id);
                self.sync_active_group(window, cx);
            }
            SidebarEvent::Remove(id) => {
                self.stop_group(*id, cx);
                self.groups.remove_group(*id);
                self.tables.remove(id);
                self.table_subs.remove(id);
                self.sync_active_group(window, cx);
            }
        }
    }

    fn on_editor_event(
        &mut self,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.groups.active_id() else {
            return;
        };
        match event {
            EditorEvent::NameChanged(name) => {
                self.groups.set_name(id, name.clone());
                self.push_sidebar(cx);
            }
            EditorEvent::RateChanged(rate) => {
                self.groups.set_rate(id, *rate);
                self.push_editor(cx);
            }
            EditorEvent::ModeChanged(mode) => {
                if self.groups.active().is_some_and(Group::is_running) {
                    self.stop_group(id, cx);
                }
                self.groups.set_mode(id, *mode);
                self.push_editor(cx);
            }
            EditorEvent::AddTags => self.open_tag_browser(window, cx),
            EditorEvent::Start => self.start_group(id, cx),
            EditorEvent::Stop => self.stop_group(id, cx),
        }
        cx.notify();
    }

    fn set_filter(&self, filter: &str, cx: &mut Context<Self>) {
        if let Some(table) = self.active_table() {
            table.update(cx, |state, cx| {
                if state.delegate_mut().set_filter(filter) {
                    state.refresh(cx);
                }
            });
        }
    }

    // ── Add Tags 对话框 ─────────────────────────────────────────────────────

    fn open_tag_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prog_id) = self.prog_id.clone() else {
            return;
        };
        let browser =
            cx.new(|cx| TagBrowser::new(Arc::clone(&self.service), prog_id.clone(), window, cx));
        let sub = cx.subscribe(&browser, |this, _, event: &TagBrowserEvent, cx| {
            let TagBrowserEvent::Add(tags) = event;
            this.add_tags_to_active(tags.clone(), cx);
        });
        // 只保留最新对话框的订阅：避免每次打开对话框都往 Vec 里留下一条永不释放的句柄。
        self.tag_browser_sub = Some(sub);
        let browser_for_dialog = browser.clone();
        window.open_dialog(cx, move |dialog, _window, _cx| {
            dialog
                .title(format!("{} {prog_id}", tr("添加标签 —", "Add Tags from")))
                .w(px(960.))
                .keyboard(true)
                .child(div().h(px(560.)).child(browser_for_dialog.clone()))
        });
    }

    /// 把对话框选中的 tag 合并进活动组（去重），并更新其表格的 tag 列表。
    fn add_tags_to_active(&mut self, tags: Vec<String>, cx: &mut Context<Self>) {
        let Some(id) = self.groups.active_id() else {
            return;
        };
        let added = self.groups.add_tags(id, tags);
        if added == 0 {
            return;
        }
        tracing::info!(group = id, added, "tags added to group");
        if let Some(table) = self.tables.get(&id) {
            let tag_ids = self
                .groups
                .get(id)
                .map_or_else(Vec::new, |g| g.tag_ids.clone());
            table.update(cx, |state, cx| {
                state.delegate_mut().set_tag_ids(tag_ids);
                state.refresh(cx);
            });
        }
        // 组正在接收数据时，用完整 tag 列表自动重启订阅，让新加的 tag 立即纳入订阅。
        self.restart_if_running(id, cx);
        self.push_sidebar(cx);
        self.push_editor(cx);
        cx.notify();
    }

    /// 从活动组移除当前表格中选中的 tag；正在订阅时用剩余 tag 重启订阅。
    fn remove_selected_tags(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.groups.active_id() else {
            return;
        };
        let Some(table) = self.tables.get(&id).cloned() else {
            return;
        };
        let tags: Vec<String> = {
            let state = table.read(cx);
            let delegate = state.delegate();
            state
                .selected_rows(cx)
                .into_iter()
                .filter_map(|ix| delegate.row_tag_id(ix).map(str::to_string))
                .collect()
        };
        if tags.is_empty() {
            return;
        }
        let removed = self.groups.remove_tags(id, &tags);
        if removed == 0 {
            return;
        }
        tracing::info!(group = id, removed, "tags removed from group");
        let tag_ids = self
            .groups
            .get(id)
            .map_or_else(Vec::new, |g| g.tag_ids.clone());
        table.update(cx, |state, cx| {
            state.delegate_mut().set_tag_ids(tag_ids);
            state.clear_selection(cx);
            state.refresh(cx);
            cx.notify();
        });
        // tag 集合变了：运行中用新集合重启订阅。
        self.restart_if_running(id, cx);
        self.push_sidebar(cx);
        self.push_editor(cx);
        cx.notify();
    }

    // ── 数据流 ─────────────────────────────────────────────────────────────

    fn start_group(&mut self, id: GroupId, cx: &mut Context<Self>) {
        let Some(prog_id) = self.prog_id.clone() else {
            self.groups
                .set_error(id, Some(tr("未连接", "not connected").to_string()));
            self.push_editor(cx);
            cx.notify();
            return;
        };
        let Some(start) = self.groups.begin_start(id) else {
            return;
        };
        let epoch = start.epoch;
        let (tags, rate, mode) = (start.tag_ids, start.rate_ms, start.mode);
        self.push_editor(cx);
        cx.notify();

        let service = Arc::clone(&self.service);
        let tx = self.events_tx.clone();
        let metrics = Arc::clone(&self.metrics);
        cx.spawn(async move |this, cx| {
            let request = StreamRequest {
                group: id,
                epoch,
                mode,
                prog_id,
                tag_ids: tags,
                rate_ms: rate,
                metrics,
            };
            let result = run_opc(async move { start_stream(service, request, tx).await }).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((handle_id, ticket)) => {
                        let handle = StreamHandle {
                            id: handle_id,
                            mode,
                        };
                        if this.groups.mark_started(id, handle, epoch) {
                            this.tickets.insert(id, ticket);
                            tracing::info!(group = id, handle = handle_id, mode = ?mode, "stream started");
                        } else {
                            // 启动期间用户已 Stop / 重启：这条迟到的流立即停掉。
                            drop(ticket);
                            tracing::info!(group = id, handle = handle_id, "stale stream dropped");
                        }
                    },
                    Err(e) => {
                        this.groups
                            .mark_start_failed(id, epoch, format!("{}: {e}", tr("启动失败", "start failed")));
                        tracing::warn!(group = id, error = %e, "stream start failed");
                    },
                }
                this.push_editor(cx);
                this.push_sidebar(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn stop_group(&mut self, id: GroupId, cx: &mut Context<Self>) {
        // Drop 票据 → runner 退出并退订（server 端 group + 回调 sink 立即释放）。
        if let Some(ticket) = self.tickets.remove(&id) {
            drop(ticket);
        }
        self.groups.mark_stopped(id);
        self.groups.set_error(id, None);
        if let Some(table) = self.tables.get(&id) {
            table.update(cx, |state, cx| {
                state.delegate_mut().clear_rows();
                state.refresh(cx);
            });
        }
        // 立即同步编辑条 / 侧栏：否则 Stop 按钮会一直显示到下一条数据事件到来。
        self.push_sidebar(cx);
        self.push_editor(cx);
        cx.notify();
    }

    fn stop_all_streams(&mut self, cx: &mut Context<Self>) {
        for (_, ticket) in self.tickets.drain() {
            drop(ticket);
        }
        for table in self.tables.values() {
            table.update(cx, |state, cx| {
                state.delegate_mut().clear_rows();
                state.refresh(cx);
            });
        }
    }

    /// 组正在接收数据时，用当前 tag 集合重启订阅（加 / 删 tag 后调用）。
    fn restart_if_running(&mut self, id: GroupId, cx: &mut Context<Self>) {
        if !self.groups.get(id).is_some_and(Group::is_running) {
            return;
        }
        if let Some(ticket) = self.tickets.remove(&id) {
            drop(ticket);
        }
        self.groups.mark_stopped(id);
        self.start_group(id, cx);
    }

    /// 事件泵回调：按组批量写表 + 状态变化。只接受仍属于当前这次启动的事件。
    fn apply_stream_events(&mut self, events: Vec<StreamEvent>, cx: &mut Context<Self>) {
        let mut values_by_group: HashMap<GroupId, Vec<TagValue>> = HashMap::new();
        // 纯 Data 批次不改变侧栏 / 编辑条快照，跳过每批的字符串克隆。
        let mut state_changed = false;
        for event in events {
            if !self.groups.is_stream_current(event.group(), event.epoch()) {
                continue;
            }
            match event {
                StreamEvent::Data { group, value, .. } => {
                    values_by_group.entry(group).or_default().push(value);
                }
                StreamEvent::Fusion { group, status, .. } => {
                    self.groups.set_fusion_status(group, Some(status.label()));
                    state_changed = true;
                }
                StreamEvent::Error { group, message, .. } => {
                    tracing::warn!(group, message = %message, "subscription error");
                    self.groups.set_error(group, Some(message));
                    state_changed = true;
                }
                StreamEvent::Ended { group, .. } => {
                    self.tickets.remove(&group);
                    self.groups.mark_stopped(group);
                    // runner panic / 订阅错误已经给出更具体的原因时不要用通用文案覆盖。
                    if self.groups.get(group).is_none_or(|g| g.error.is_none()) {
                        self.groups.set_error(
                            group,
                            Some(tr("服务器已结束数据流", "stream ended by server").to_string()),
                        );
                    }
                    state_changed = true;
                }
            }
        }
        for (group, values) in values_by_group {
            if let Some(table) = self.tables.get(&group) {
                table.update(cx, |state, cx| {
                    // 只有值变化：重绘即可；`refresh` 会重算列组 / 选择模型，每秒多次调用会卡。
                    match state.delegate_mut().apply_updates(values) {
                        TableChange::Values => cx.notify(),
                        TableChange::Rows => state.refresh(cx),
                    }
                });
            }
        }
        if state_changed {
            self.push_sidebar(cx);
            self.push_editor(cx);
        }
        cx.notify();
    }

    // ── 写值 ───────────────────────────────────────────────────────────────

    fn open_write_dialog(
        &self,
        tag_id: String,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prog_id) = self.prog_id.clone() else {
            return;
        };
        let service = Arc::clone(&self.service);
        let view = cx.weak_entity();
        open_write_dialog(
            service,
            prog_id,
            tag_id,
            current,
            window,
            cx,
            move |result: WriteResult, cx: &mut App| {
                let _ = view.update(cx, |this, cx| this.on_write_result(result, cx));
            },
        );
    }

    fn on_write_result(&mut self, result: WriteResult, cx: &mut Context<Self>) {
        let text = if result.success {
            format!("{} {} = OK", tr("写入", "write"), result.tag_id)
        } else {
            format!(
                "{} {} FAILED: {}",
                tr("写入", "write"),
                result.tag_id,
                result.error.unwrap_or_default()
            )
        };
        if !result.success {
            tracing::warn!(tag = %result.tag_id, "write failed");
        }
        self.write_result = Some(text);
        cx.notify();
    }

    fn render_status_bar(&self, cx: &App) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let connection = self
            .prog_id
            .clone()
            .unwrap_or_else(|| tr("未连接", "not connected").to_string());
        let write = self.write_result.clone();
        let error = self.groups.active().and_then(|g| g.error.clone());
        let dropped = self.metrics.dropped();
        h_flex()
            .w_full()
            .h(px(28.))
            .px_3()
            .items_center()
            .gap_3()
            .text_sm()
            .border_t_1()
            .border_color(border)
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(if self.prog_id.is_some() {
                                cx.theme().success
                            } else {
                                muted
                            }),
                    )
                    .child(div().text_color(muted).child(connection)),
            )
            .child(div().flex_1().min_w_0())
            .when(dropped > 0, |this| {
                // UI 消费不过来时生产端丢掉的 Data 数（内存有界，用值新鲜度换稳定）。
                this.child(
                    div()
                        .text_color(muted)
                        .child(format!("{} {dropped}", tr("丢弃", "dropped"))),
                )
            })
            .when_some(error, |this, error| {
                this.child(div().text_color(cx.theme().danger).child(error))
            })
            .when_some(write, |this, write| {
                this.child(div().text_color(muted).child(write))
            })
    }
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;
        let table = self.active_table();
        let has_groups = !self.groups.groups().is_empty();
        let active_tags = self.groups.active().map_or(0, |g| g.tag_ids.len());
        let selected_count = table
            .as_ref()
            .map_or(0, |t| t.read(cx).selected_row_count(cx));

        let main = match table {
            Some(table) => v_flex()
                .flex_1()
                .min_h_0()
                .child(DataTable::new(&table).stripe(false))
                .into_any_element(),
            None => v_flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(muted)
                .child(
                    Icon::new(IconName::Inbox)
                        .size_10()
                        .text_color(cx.theme().muted_foreground.opacity(0.6)),
                )
                .child(if has_groups {
                    tr(
                        "在左侧选择一个订阅组。",
                        "Select a group in the left sidebar.",
                    )
                } else {
                    tr(
                        "还没有订阅组。请在左侧新建。",
                        "No group yet. Create one in the left sidebar.",
                    )
                })
                .into_any_element(),
        };

        v_flex()
            .size_full()
            .bg(background)
            .text_color(foreground)
            .child(self.connection.clone())
            .child(
                v_flex().flex_1().min_h_0().child(
                    h_resizable("main-split")
                        .child(resizable_panel().size(px(248.)).child(self.sidebar.clone()))
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .min_w_0()
                                    .child(self.editor.clone())
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .gap_2()
                                            .items_center()
                                            .px_3()
                                            .pb_2()
                                            .child(
                                                Input::new(&self.filter)
                                                    .small()
                                                    .prefix(Icon::new(IconName::Search).small()),
                                            )
                                            .child(div().text_sm().text_color(muted).child(
                                                format!("{active_tags} {}", tr("tags", "tags")),
                                            ))
                                            .child(div().flex_1())
                                            .child(
                                                Button::new("remove-selected-tags")
                                                    .small()
                                                    .outline()
                                                    .label(if selected_count == 0 {
                                                        tr("删除选中", "Remove selected")
                                                            .to_string()
                                                    } else {
                                                        format!(
                                                            "{} ({selected_count})",
                                                            tr("删除选中", "Remove selected")
                                                        )
                                                    })
                                                    .disabled(selected_count == 0)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.remove_selected_tags(cx);
                                                    })),
                                            ),
                                    )
                                    .child(v_flex().flex_1().min_h_0().px_3().pb_2().child(main)),
                            ),
                        ),
                ),
            )
            .child(self.render_status_bar(cx))
    }
}
