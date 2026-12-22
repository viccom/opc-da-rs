//! 顶部连接区：左（Server 选择）/ 中（Connection 信息）/ 右（运行状态）三张等高卡片，
//! 固定高度、内容超出时各自滚动。
//!
//! 对应 `opc-da-desktop` 的 ServerPanel + Connection 面板。面板直接调用 [`OpcService`]，
//! 连接状态变化通过 [`PanelEvent`] 通知宿主（`AppView`）去启停数据流。

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use opc_da_client::{AuthCredentials, OpcError, ServerDesc, ServerStatus};

use crate::i18n::tr;
use crate::opc::OpcService;
use crate::runtime::run_opc;

/// 连接面板向宿主发出的事件。
pub enum PanelEvent {
    /// 已绑定 ProgID（连接）。
    Connected(ServerDesc),
    /// 已断开，或 host / 凭据切换导致连接失效。
    Disconnected,
    /// 即将重建 OPC client（host / 凭据变化）：宿主须先停掉所有数据流。
    Rebinding,
}

/// `IOPCServer::GetStatus` 的展示模型。
#[derive(Debug, Clone)]
pub struct ServerStatusDto {
    /// Running / Failed / Suspended ...
    pub server_state: String,
    /// Server 启动时间（本地）。
    pub start_time: String,
    /// Server 当前时间（本地）。
    pub current_time: String,
    /// 最后数据更新时间（本地）。
    pub last_update_time: String,
    /// 当前 group 数。
    pub group_count: u32,
    /// 带宽利用率（-1 = 无限制 / 不支持）。
    pub band_width: i32,
    /// `major.minor Build build`。
    pub version: String,
    /// 厂商信息。
    pub vendor_info: String,
}

impl From<ServerStatus> for ServerStatusDto {
    #[allow(clippy::cast_possible_wrap)] // OPC band_width 的 u32 "-1"（无限）按约定 wrap 成 i32
    fn from(s: ServerStatus) -> Self {
        let fmt = |t: Option<std::time::SystemTime>| match t {
            Some(t) => chrono::DateTime::<chrono::Local>::from(t)
                .format("%Y/%m/%d %H:%M:%S")
                .to_string(),
            None => "N/A".to_string(),
        };
        Self {
            server_state: format!("{:?}", s.server_state),
            start_time: fmt(s.start_time),
            current_time: fmt(s.current_time),
            last_update_time: fmt(s.last_update_time),
            group_count: s.group_count,
            band_width: s.band_width as i32,
            version: format!(
                "{}.{} Build {}",
                s.major_version, s.minor_version, s.build_number
            ),
            vendor_info: s.vendor_info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    None,
    Refresh,
    Status,
}

/// 顶部连接区视图（Server / Connection / Status 三张等高卡片）。
pub struct ConnectionPanel {
    service: Arc<OpcService>,
    host: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    domain: Entity<InputState>,
    /// 已绑定到 client 的 `host\0user\0password\0domain` 签名（去重）。
    bound_sig: String,
    servers: Vec<ServerDesc>,
    connected: Option<ServerDesc>,
    status: Option<ServerStatusDto>,
    /// 最近一次“刷新状态”请求的错误（与服务器/凭据错误分开显示）。
    status_error: Option<String>,
    busy: Busy,
    error: Option<String>,
}

impl EventEmitter<PanelEvent> for ConnectionPanel {}

/// 空 host 回退为 localhost（与 `OpcService::rebind` 的行为一致）。
fn effective_host(host: &str) -> String {
    if host.is_empty() {
        "localhost".to_string()
    } else {
        host.to_string()
    }
}

/// 绑定签名：host / 凭据任一变化都需要重建 client。
fn input_signature(host: &str, user: &str, password: &str, domain: &str) -> String {
    format!("{host}\0{user}\0{password}\0{domain}")
}

impl ConnectionPanel {
    /// 创建面板并自动列一次本机服务器。
    pub fn new(service: Arc<OpcService>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let host = cx.new(|cx| InputState::new(window, cx).default_value("localhost"));
        let user = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr("当前登录用户", "Current user")));
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr("当前登录用户", "Current user"))
        });
        let domain = cx.new(|cx| InputState::new(window, cx).placeholder(tr("可选", "Optional")));
        let mut panel = Self {
            service,
            host,
            user,
            password,
            domain,
            bound_sig: "localhost\0\0\0".to_string(),
            servers: Vec::new(),
            connected: None,
            status: None,
            status_error: None,
            busy: Busy::None,
            error: None,
        };
        panel.refresh(cx);
        panel
    }

    fn text(input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    /// 读取四个输入框，组装 `(host, 凭据, 签名)`。
    fn inputs(&self, cx: &App) -> (String, Option<AuthCredentials>, String) {
        // 空 host 与显式 localhost 等价：签名按回退后的 host 计算，避免无意义的 Rebinding
        // （那会清掉宿主的 tags_server，导致重连同一 server 时误清组内 tag）。
        let host = effective_host(&Self::text(&self.host, cx));
        let user = Self::text(&self.user, cx);
        let password = Self::text(&self.password, cx);
        let domain = Self::text(&self.domain, cx);
        let creds = (!user.is_empty()).then(|| AuthCredentials {
            user: user.clone(),
            password: password.clone(),
            domain: domain.clone(),
        });
        let sig = input_signature(&host, &user, &password, &domain);
        (host, creds, sig)
    }

    /// 当前绑定的 ProgID。
    #[must_use]
    pub fn connected_prog_id(&self) -> Option<&str> {
        self.connected.as_ref().map(|s| s.prog_id.as_str())
    }

    /// Refresh：host / 凭据变了先重建 client（宿主会收到 Rebinding），再列服务器。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let (host, creds, sig) = self.inputs(cx);
        let need_rebind = sig != self.bound_sig;
        self.busy = Busy::Refresh;
        self.error = None;
        self.status_error = None;
        cx.notify();

        let service = Arc::clone(&self.service);
        let host_for_list = host.clone();
        cx.spawn(async move |this, cx| {
            if need_rebind {
                // 新 client 的构造与旧 client 的 Drop（可能 join COM worker 5 s）都放到
                // blocking 线程，避免卡住 GPUI 的 UI 线程。
                let service_for_rebind = Arc::clone(&service);
                let host_for_rebind = host.clone();
                let result = run_opc(async move {
                    tokio::task::spawn_blocking(move || {
                        service_for_rebind.rebind(&host_for_rebind, creds)
                    })
                    .await
                    .map_err(|e| OpcError::Internal(format!("rebind task failed: {e}")))?
                })
                .await;
                match result {
                    Ok(_) => {
                        let updated = this.update(cx, |this, cx| {
                            // 只有成功后才记录签名 / 清空旧连接并通知宿主。
                            this.bound_sig = sig;
                            this.servers.clear();
                            this.connected = None;
                            this.status = None;
                            this.status_error = None;
                            cx.emit(PanelEvent::Rebinding);
                            cx.notify();
                        });
                        if updated.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        this.update(cx, |this, cx| {
                            this.busy = Busy::None;
                            this.error =
                                Some(format!("{}: {e}", tr("设置主机失败", "set host failed")));
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            }

            let result = run_opc(async move { service.list_servers(&host_for_list).await }).await;
            this.update(cx, |this, cx| {
                this.busy = Busy::None;
                match result {
                    Ok(list) => {
                        tracing::info!(count = list.len(), host = %host, "servers listed");
                        this.servers = list;
                    }
                    Err(e) => {
                        this.error = Some(format!(
                            "{}: {e}",
                            tr("列服务器失败", "list servers failed")
                        ));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn connect(&mut self, server: ServerDesc, cx: &mut Context<Self>) {
        if self.connected.as_ref() == Some(&server) {
            return;
        }
        tracing::info!(prog_id = %server.prog_id, "server selected");
        self.connected = Some(server.clone());
        self.status = None;
        self.status_error = None;
        self.error = None;
        cx.emit(PanelEvent::Connected(server));
        cx.notify();
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if self.connected.take().is_none() {
            return;
        }
        self.status = None;
        self.status_error = None;
        cx.emit(PanelEvent::Disconnected);
        cx.notify();
    }

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        let Some(prog_id) = self.connected_prog_id().map(str::to_string) else {
            return;
        };
        self.busy = Busy::Status;
        self.status_error = None;
        cx.notify();
        let service = Arc::clone(&self.service);
        cx.spawn(async move |this, cx| {
            let result = run_opc(async move { service.server_status(&prog_id).await }).await;
            this.update(cx, |this, cx| {
                this.busy = Busy::None;
                match result {
                    Ok(status) => this.status = Some(ServerStatusDto::from(status)),
                    Err(e) => {
                        this.status_error =
                            Some(format!("{}: {e}", tr("获取状态失败", "get status failed")));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 卡片标题行（图标 + 标题）。
    fn card_header(icon: IconName, title: &'static str, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        h_flex()
            .gap_2()
            .items_center()
            .child(Icon::new(icon).small().text_color(muted))
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(title),
            )
    }

    /// 左：主机 / 凭据 + 服务器列表。
    fn render_picker(&self, cx: &Context<Self>, busy: bool) -> impl IntoElement {
        let disabled = busy;
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let field_row = |label: &'static str, input: Input| {
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .w(px(56.))
                        .flex_none()
                        .text_xs()
                        .text_color(muted)
                        .child(label),
                )
                .child(input.flex_1().min_w_0())
        };
        v_flex()
            .flex_basis(px(0.))
            .flex_grow(1.2)
            .min_w_0()
            .h_full()
            .gap_2()
            .p_3()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(Self::card_header(
                        IconName::Network,
                        tr("服务器", "Server"),
                        cx,
                    ))
                    .child(div().flex_1())
                    .child(
                        Button::new("refresh-servers")
                            .small()
                            .ghost()
                            .label(if self.busy == Busy::Refresh {
                                tr("刷新中…", "Refreshing…")
                            } else {
                                tr("刷新", "Refresh")
                            })
                            .disabled(disabled)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .gap(px(6.))
                            .overflow_y_scrollbar()
                            .child(field_row(
                                tr("主机", "Host"),
                                Input::new(&self.host).small().disabled(disabled),
                            ))
                            .child(field_row(
                                tr("域", "Domain"),
                                Input::new(&self.domain).small().disabled(disabled),
                            ))
                            .child(field_row(
                                tr("用户", "User"),
                                Input::new(&self.user).small().disabled(disabled),
                            ))
                            .child(field_row(
                                tr("密码", "Password"),
                                Input::new(&self.password).small().disabled(disabled),
                            ))
                            .when_some(self.error.clone(), |this, error| {
                                this.child(
                                    div().text_sm().text_color(cx.theme().danger).child(error),
                                )
                            }),
                    )
                    .child(self.render_server_list(cx, disabled, muted)),
            )
    }

    /// 服务器列表（左卡右侧，铺满卡片高度并独立滚动）。
    fn render_server_list(
        &self,
        cx: &Context<Self>,
        disabled: bool,
        muted: gpui_kit::Hsla,
    ) -> impl IntoElement {
        let border = cx.theme().border;
        let hover = cx.theme().list_hover;
        let selected_bg = cx.theme().list_active;
        let accent = cx.theme().primary;
        v_flex()
            .flex_1()
            .max_w(px(220.))
            .min_w_0()
            .min_h_0()
            .gap_1()
            .p_1()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(border)
            .overflow_y_scrollbar()
            .when(self.servers.is_empty(), |this| {
                this.child(div().p_2().text_sm().text_color(muted).child(
                    if self.busy == Busy::Refresh {
                        tr("加载中…", "Loading…")
                    } else {
                        tr("（无服务器）", "(no servers)")
                    },
                ))
            })
            .children(self.servers.iter().enumerate().map(|(ix, server)| {
                let label = server.prog_id.clone();
                let picked = server.clone();
                let selected = self.connected.as_ref() == Some(server);
                let item_hover = hover;
                div()
                    .id(("server", u64::try_from(ix).unwrap_or(u64::MAX)))
                    .w_full()
                    .h(px(26.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_2()
                    .rounded(cx.theme().radius)
                    .text_sm()
                    .truncate()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(selected_bg).text_color(accent))
                    .hover(move |style| style.bg(item_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !disabled {
                            this.connect(picked.clone(), cx);
                        }
                    }))
                    .child(label)
            }))
    }

    /// 中：当前连接信息 + 操作。
    fn render_connection(&self, cx: &Context<Self>, busy: bool) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .p_3()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(Self::card_header(
                IconName::Info,
                tr("连接", "Connection"),
                cx,
            ))
            .child(self.render_connection_body(cx, busy, muted))
    }

    /// 中卡内容：当前连接字段 + 操作按钮。
    fn render_connection_body(
        &self,
        cx: &Context<Self>,
        busy: bool,
        muted: gpui_kit::Hsla,
    ) -> impl IntoElement {
        let server = self.connected.as_ref();
        let success_color = cx.theme().success;
        let field_block = |label: &'static str, value: String, mono: bool, success: bool| {
            v_flex()
                .gap(px(2.))
                .min_w_0()
                .child(div().text_xs().text_color(muted).child(label))
                .child(
                    div()
                        .text_sm()
                        .min_w_0()
                        .truncate()
                        .when(mono, |this| this.font_family("Consolas"))
                        .when(success, |this| this.text_color(success_color))
                        .child(value),
                )
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .gap_2()
            .overflow_y_scrollbar()
            .child(field_block(
                tr("服务器", "Server"),
                self.connected_prog_id()
                    .unwrap_or_else(|| tr("（未连接）", "(not connected)"))
                    .to_string(),
                false,
                server.is_some(),
            ))
            .when_some(server, |this, server| {
                this.child(field_block(
                    tr("CLSID", "CLSID"),
                    server.clsid.clone(),
                    true,
                    false,
                ))
                .child(field_block(
                    tr("类型", "Type"),
                    server.user_type.clone().unwrap_or_else(|| "—".to_string()),
                    false,
                    false,
                ))
            })
            .when(server.is_none(), |this| {
                this.child(div().text_sm().text_color(muted).child(tr(
                    "在左侧选择一个服务器并点击连接。",
                    "Pick a server on the left to connect.",
                )))
            })
            .when_some(self.status_error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("refresh-status")
                            .small()
                            .outline()
                            .label(if self.busy == Busy::Status {
                                "…"
                            } else {
                                tr("刷新状态", "Refresh status")
                            })
                            .disabled(busy || server.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_status(cx))),
                    )
                    .when(server.is_some(), |this| {
                        this.child(
                            Button::new("disconnect")
                                .small()
                                .danger()
                                .label(tr("断开", "Disconnect"))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
                        )
                    }),
            )
    }

    /// 右：服务器运行状态（`IOPCServer::GetStatus`）。
    fn render_status_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let field_cell = |label: &'static str, value: String| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(div().text_xs().text_color(muted).child(label))
                .child(div().text_sm().min_w_0().truncate().child(value))
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .p_3()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(Self::card_header(
                IconName::ChartPie,
                tr("服务器状态", "Status"),
                cx,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(6.))
                    .overflow_y_scrollbar()
                    .when_some(self.status.as_ref(), |this, status| {
                        this.child(
                            h_flex()
                                .w_full()
                                .gap_3()
                                .items_start()
                                .child(field_cell(tr("状态", "State"), status.server_state.clone()))
                                .child(field_cell(
                                    tr("厂商", "Vendor"),
                                    status.vendor_info.clone(),
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .gap_3()
                                .items_start()
                                .child(field_cell(tr("版本", "Version"), status.version.clone()))
                                .child(field_cell(
                                    tr("启动时间", "Start"),
                                    status.start_time.clone(),
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .gap_3()
                                .items_start()
                                .child(field_cell(
                                    tr("当前时间", "Current"),
                                    status.current_time.clone(),
                                ))
                                .child(field_cell(
                                    tr("最后更新", "Last update"),
                                    status.last_update_time.clone(),
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .gap_3()
                                .items_start()
                                .child(field_cell(
                                    tr("组数", "Groups"),
                                    status.group_count.to_string(),
                                ))
                                .child(field_cell(
                                    tr("带宽", "Bandwidth"),
                                    status.band_width.to_string(),
                                )),
                        )
                    })
                    .when(self.status.is_none(), |this| {
                        this.child(div().text_sm().text_color(muted).child(tr(
                            "连接后点击“刷新状态”查询服务器运行信息。",
                            "Connect, then click \"Refresh status\" to query server runtime info.",
                        )))
                    }),
            )
    }
}

impl Render for ConnectionPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy != Busy::None;
        // 固定高度：内容变化（如刷新状态）不撑大顶部区域，超出部分在卡片内滚动。
        h_flex()
            .w_full()
            .h(px(232.))
            .items_stretch()
            .gap_3()
            .p_3()
            .child(self.render_picker(cx, busy))
            .child(self.render_connection(cx, busy))
            .child(self.render_status_panel(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_host_signature_equals_localhost() {
        let blank = input_signature(&effective_host(""), "", "", "");
        let localhost = input_signature(&effective_host("localhost"), "", "", "");
        assert_eq!(blank, localhost, "empty host must not trigger a rebind");
        assert_ne!(
            blank,
            input_signature("127.0.0.1", "", "", ""),
            "a real host change must still change the signature"
        );
    }

    #[test]
    fn status_dto_renders_missing_times_as_na() {
        let dto = ServerStatusDto::from(ServerStatus {
            start_time: None,
            current_time: None,
            last_update_time: None,
            server_state: opc_da_client::ServerState::Running,
            group_count: 0,
            band_width: 0,
            major_version: 1,
            minor_version: 2,
            build_number: 3,
            vendor_info: String::new(),
        });
        assert_eq!(dto.start_time, "N/A");
        assert_eq!(dto.current_time, "N/A");
        assert_eq!(dto.last_update_time, "N/A");
        assert_eq!(dto.version, "1.2 Build 3");
    }
}
