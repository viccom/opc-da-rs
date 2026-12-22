//! 活动组编辑条：名称 / 刷新率 / 模式 / Add Tags… / Start / Stop，以及融合状态与错误。
//!
//! 视图只持有输入框状态和一份宿主推送的展示快照（`EditorState`）；意图经 [`EditorEvent`]
//! 交宿主（`AppView`）执行——宿主是 `GroupsModel` 与数据流的唯一所有者。
//!
//! 视觉：Fluent 卡片——图标 + 标题、字段名小号弱化、主操作 Start 用强调色、Stop 用危险色。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::radio::RadioGroup;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Window, div, px,
};

use crate::groups::Mode;
use crate::i18n::tr;

/// 编辑条向宿主发出的意图。
pub enum EditorEvent {
    /// 名称变化。
    NameChanged(String),
    /// 刷新率变化。
    RateChanged(u32),
    /// 模式变化（宿主负责先停流）。
    ModeChanged(Mode),
    /// 打开 Add Tags 对话框。
    AddTags,
    /// 启动订阅。
    Start,
    /// 停止订阅。
    Stop,
}

/// 宿主推送的活动组展示快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorState {
    /// 显示名。
    pub name: String,
    /// 刷新率（毫秒）。
    pub rate_ms: u32,
    /// 订阅模式。
    pub mode: Mode,
    /// tag 数。
    pub tag_count: usize,
    /// 正在接收数据。
    pub running: bool,
    /// 启动 / 停止进行中。
    pub busy: bool,
    /// 最近错误。
    pub error: Option<String>,
    /// 融合模式状态。
    pub fusion_status: Option<String>,
    /// 是否已连接 DA Server（未连接时不能浏览 tag）。
    pub connected: bool,
}

/// 组编辑条视图。
pub struct GroupEditor {
    state: Option<EditorState>,
    name: Entity<InputState>,
    rate: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EditorEvent> for GroupEditor {}

impl GroupEditor {
    /// 创建编辑条（无活动组）。
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("组名", "Group name")));
        let rate = cx.new(|cx| InputState::new(window, cx).default_value("1000"));
        let name_sub = cx.subscribe_in(&name, window, |_, state, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                let value = state.read(cx).value().to_string();
                cx.emit(EditorEvent::NameChanged(value));
            }
        });
        let rate_sub = cx.subscribe_in(&rate, window, |_, state, event, _, cx| {
            if matches!(event, InputEvent::Change)
                && let Ok(value) = state.read(cx).value().trim().parse::<u32>()
            {
                cx.emit(EditorEvent::RateChanged(value));
            }
        });
        Self {
            state: None,
            name,
            rate,
            _subscriptions: vec![name_sub, rate_sub],
        }
    }

    /// 宿主推送活动组状态（不碰输入框）。
    pub fn set_state(&mut self, state: Option<EditorState>, cx: &mut Context<Self>) {
        // 数据流每秒推多次状态；只有真正变化时才重绘编辑条。
        if self.state == state {
            return;
        }
        self.state = state;
        cx.notify();
    }

    /// 切换活动组后把 name / rate 写回输入框。
    pub fn sync_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &self.state else {
            return;
        };
        let (name, rate) = (s.name.clone(), s.rate_ms.to_string());
        self.name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.rate
            .update(cx, |input, cx| input.set_value(rate, window, cx));
    }

    /// 名称 / 刷新率 / 模式三个输入控件。
    fn render_fields(&self, state: &EditorState, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mode_ix = usize::from(state.mode == Mode::Fusion);
        h_flex()
            .w_full()
            .gap_3()
            .items_end()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child(tr("名称", "Name")))
                    .child(Input::new(&self.name).small()),
            )
            .child(
                v_flex()
                    .w(px(112.))
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(tr("刷新率 (ms)", "Rate (ms)")),
                    )
                    .child(Input::new(&self.rate).small()),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child(tr("模式", "Mode")))
                    .child(
                        RadioGroup::new("mode")
                            .children([Mode::Subscription.label(), Mode::Fusion.label()])
                            .selected_index(Some(mode_ix))
                            .on_change(cx.listener(|_, value: &usize, _, cx| {
                                let mode = if *value == 1 {
                                    Mode::Fusion
                                } else {
                                    Mode::Subscription
                                };
                                cx.emit(EditorEvent::ModeChanged(mode));
                            })),
                    ),
            )
    }

    /// 操作按钮行：Add tags / Start / Stop。
    fn render_actions(
        state: &EditorState,
        can_start: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .child(
                Button::new("add-tags")
                    .small()
                    .outline()
                    .icon(IconName::Plus)
                    .label(tr("添加标签…", "Add tags…"))
                    // 未连接时无法浏览地址空间：禁用而不是静默无响应。
                    .disabled(state.busy || !state.connected)
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(EditorEvent::AddTags);
                    })),
            )
            .child(
                Button::new("start-group")
                    .small()
                    .primary()
                    .icon(IconName::Play)
                    .label(if state.busy {
                        "…"
                    } else {
                        tr("开始", "Start")
                    })
                    .disabled(!can_start)
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(EditorEvent::Start);
                    })),
            )
            .when(state.running, |this| {
                this.child(
                    Button::new("stop-group")
                        .small()
                        .danger()
                        .icon(IconName::Square)
                        .label(tr("停止", "Stop"))
                        .disabled(state.busy)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(EditorEvent::Stop);
                        })),
                )
            })
    }
}

impl Render for GroupEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let success = cx.theme().success;
        let radius = cx.theme().radius_lg;
        let Some(state) = self.state.clone() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(muted)
                .child(tr(
                    "未选择订阅组。请在左侧新建。",
                    "No group selected. Create one in the left sidebar.",
                ))
                .into_any_element();
        };

        let can_start = !state.busy && !state.running && state.tag_count > 0;
        let streaming = if state.running {
            format!(
                "{} · {} {}",
                tr("接收中", "Streaming"),
                state.tag_count,
                tr("tags", "tags")
            )
        } else {
            format!("{} {}", state.tag_count, tr("tags", "tags"))
        };

        v_flex()
            .w_full()
            .gap_3()
            .p_3()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(
                        Icon::new(IconName::SquareTerminal)
                            .small()
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(tr("订阅组", "Subscription group")),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when(state.running, |this| {
                                this.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(success))
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if state.running { success } else { muted })
                                    .child(streaming),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .p_3()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .child(self.render_fields(&state, cx))
                    .child(Self::render_actions(&state, can_start, cx))
                    .when_some(state.fusion_status, |this, status| {
                        this.child(div().text_sm().text_color(cx.theme().primary).child(status))
                    })
                    .when_some(state.error, |this, error| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .text_sm()
                                .text_color(cx.theme().danger)
                                .child(Icon::new(IconName::CircleAlert).xsmall())
                                .child(error),
                        )
                    }),
            )
            .into_any_element()
    }
}
