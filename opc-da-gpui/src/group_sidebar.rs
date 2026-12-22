//! 左侧订阅组列表：新建 / 选中 / 删除。行状态由宿主（`AppView`）每次推送，侧栏本身不持有模型。
//!
//! 视觉：Fluent 导航栏——行是自绘可点 div（两行式：状态点 + 组名 / tag 数 · 模式 · streaming），
//! 选中态强调色 15% 底 + 左侧 3 px 指示条，hover 高亮。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, ElementId, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::groups::{GroupId, Mode};
use crate::i18n::tr;

/// 侧栏向宿主发出的意图。
pub enum SidebarEvent {
    /// 新建组。
    Add,
    /// 选中组。
    Select(GroupId),
    /// 删除组（宿主负责先停流）。
    Remove(GroupId),
}

/// 一行的展示状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRow {
    /// 组 id。
    pub id: GroupId,
    /// 显示名。
    pub name: String,
    /// 正在接收数据。
    pub running: bool,
    /// 订阅模式。
    pub mode: Mode,
    /// tag 数。
    pub tag_count: usize,
    /// 是否为活动组。
    pub active: bool,
}

/// 组侧栏视图。
pub struct GroupSidebar {
    rows: Vec<SidebarRow>,
}

impl EventEmitter<SidebarEvent> for GroupSidebar {}

impl GroupSidebar {
    /// 空侧栏。
    #[must_use]
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    /// 宿主推送全部行。
    pub fn set_rows(&mut self, rows: Vec<SidebarRow>, cx: &mut Context<Self>) {
        if self.rows == rows {
            return;
        }
        self.rows = rows;
        cx.notify();
    }
}

impl Default for GroupSidebar {
    fn default() -> Self {
        Self::new()
    }
}

impl GroupSidebar {
    fn render_row(row: SidebarRow, cx: &Context<Self>) -> impl IntoElement {
        let SidebarRow {
            id: row_id,
            name,
            running,
            mode,
            tag_count,
            active,
        } = row;
        let muted = cx.theme().muted_foreground;
        let ink = cx.theme().foreground;
        let success = cx.theme().success;
        let accent = cx.theme().primary;
        let hover = cx.theme().list_hover;
        let selected = cx.theme().list_active;
        let subtitle = format!(
            "{tag_count} {} · {}{}",
            tr("tags", "tags"),
            match mode {
                Mode::Fusion => tr("融合", "Fusion"),
                Mode::Subscription => tr("订阅", "Subscription"),
            },
            if running {
                tr(" · 接收中", " · streaming")
            } else {
                ""
            }
        );
        let remove_id = row_id;
        h_flex()
            .id(ElementId::Name(format!("group-{row_id}").into()))
            .w_full()
            .gap_2()
            .items_center()
            .px_1()
            .rounded(cx.theme().radius)
            .cursor_pointer()
            .when(active, |this| this.bg(selected))
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(SidebarEvent::Select(row_id));
            }))
            .child(
                div()
                    .w(px(3.))
                    .h(px(28.))
                    .flex_none()
                    .rounded(px(2.))
                    .when(active, |this| this.bg(accent)),
            )
            .child(
                div()
                    .w(px(6.))
                    .h(px(6.))
                    .flex_none()
                    .rounded_full()
                    .when(running, |this| this.bg(success))
                    .when(!running, |this| this.bg(muted)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .py_1()
                    .child(div().text_sm().text_color(ink).truncate().child(name))
                    .child(div().text_xs().text_color(muted).truncate().child(subtitle)),
            )
            .child(
                div()
                    .id(ElementId::Name(format!("group-close-{remove_id}").into()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size_5()
                    .flex_none()
                    .rounded(cx.theme().radius)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(SidebarEvent::Remove(remove_id));
                    }))
                    .child(Icon::new(IconName::Close).xsmall().text_color(muted)),
            )
    }
}

impl Render for GroupSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        v_flex()
            .size_full()
            .gap_2()
            .p_2()
            .border_r_1()
            .border_color(border)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .px_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::LayoutDashboard)
                                    .small()
                                    .text_color(muted),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(tr("订阅组", "Groups")),
                            ),
                    )
                    .child(
                        Button::new("add-group")
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .label(tr("新建", "New"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SidebarEvent::Add))),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_1()
                    .overflow_y_scrollbar()
                    .when(self.rows.is_empty(), |this| {
                        this.child(div().p_2().text_sm().text_color(muted).child(tr(
                            "还没有订阅组。点击“新建”创建一个。",
                            "No groups yet. Click \"New\" to add one.",
                        )))
                    })
                    .children(
                        self.rows
                            .iter()
                            .cloned()
                            .map(|row| Self::render_row(row, cx)),
                    ),
            )
    }
}
