//! Add Tags 对话框内容：左侧懒加载分支树（点击行选中并加载叶，点击 ▸ 展开子分支）+
//! 右侧叶列表（虚拟化 + 多选 + 过滤 + All / None）。对应 `opc-da-desktop` 的 TagBrowserModal。
//!
//! 规模：一个分支下可能有上万个叶（sim `count = 10000` → 每类 10 000 个），所以叶列表只渲染
//! 可见行（`v_virtual_list`），过滤结果缓存、勾选用集合判重，避免每帧 O(n) 克隆 / O(n²) 扫描。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, VirtualListScrollHandle,
    WindowExt as _, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, ElementId, Entity, EventEmitter, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, ScrollStrategy, Size,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, size,
};
use opc_da_client::{BranchNode, LeafNode};

use crate::i18n::tr;
use crate::opc::OpcService;
use crate::runtime::run_opc;

/// 对话框向宿主发出的结果。
pub enum TagBrowserEvent {
    /// 确认加入所选 tag。
    Add(Vec<String>),
}

/// 命名空间节点键：根用 `None`。
type NodeKey = Option<String>;

/// 分支树的一行（由 `expanded` 集合 DFS 展开得到）。
struct BranchRow {
    id: String,
    name: String,
    depth: usize,
    expanded: bool,
}

/// 叶行尺寸（虚拟列表按行高定位）。
fn leaf_row_size() -> Size<Pixels> {
    size(px(320.), px(28.))
}

/// Add Tags 对话框视图。
pub struct TagBrowser {
    service: Arc<OpcService>,
    prog_id: String,
    filter: Entity<InputState>,
    /// 过滤词（小写；随过滤框 Change 事件更新）。
    filter_text: String,
    /// 节点 → 子分支。
    branches: HashMap<NodeKey, Vec<BranchNode>>,
    /// 节点 → 直接叶。
    leaves: HashMap<NodeKey, Vec<LeafNode>>,
    expanded: HashSet<String>,
    /// 当前选中节点（右侧叶列表来源）。
    selected: NodeKey,
    /// 当前节点经过滤后的叶（缓存：节点 / 过滤词 / 加载完成时重建）。
    filtered: Vec<LeafNode>,
    /// 与 `filtered` 等长的行尺寸（虚拟列表需要）。
    leaf_sizes: Rc<Vec<Size<Pixels>>>,
    scroll: VirtualListScrollHandle,
    /// 已勾选 tag（勾选顺序）。
    checked: Vec<String>,
    /// `checked` 的集合视图（O(1) 判重）。
    checked_set: HashSet<String>,
    /// 在途的节点加载（`HashSet`：多个节点可同时加载，完成时各清各的）。
    loading: HashSet<NodeKey>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TagBrowserEvent> for TagBrowser {}

impl TagBrowser {
    /// 创建并加载根节点的子分支 / 叶。
    pub fn new(
        service: Arc<OpcService>,
        prog_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("过滤标签…", "Filter leaves…")));
        let filter_sub =
            cx.subscribe_in(&filter, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.filter_text = state.read(cx).value().trim().to_lowercase();
                    this.refresh_filtered();
                    // 过滤后行数可能变少：回到顶部，避免停在越界位置显示空白。
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            });
        let mut browser = Self {
            service,
            prog_id,
            filter,
            filter_text: String::new(),
            branches: HashMap::new(),
            leaves: HashMap::new(),
            expanded: HashSet::new(),
            selected: None,
            filtered: Vec::new(),
            leaf_sizes: Rc::new(Vec::new()),
            scroll: VirtualListScrollHandle::new(),
            checked: Vec::new(),
            checked_set: HashSet::new(),
            loading: HashSet::new(),
            error: None,
            _subscriptions: vec![filter_sub],
        };
        browser.load_children(None, cx);
        browser
    }

    /// 添加：发出当前勾选结果并清空勾选，**不关闭对话框**（方便继续选其它节点下的 tag）。
    pub fn add_selected(&mut self, cx: &mut Context<Self>) {
        if self.checked.is_empty() {
            return;
        }
        let tags = std::mem::take(&mut self.checked);
        self.checked_set.clear();
        cx.emit(TagBrowserEvent::Add(tags));
        cx.notify();
    }

    /// 取消当前勾选（不关闭对话框）。
    pub fn cancel_selection(&mut self, cx: &mut Context<Self>) {
        self.checked.clear();
        self.checked_set.clear();
        cx.notify();
    }

    /// 懒加载一个节点的直接子分支 / 叶（已加载或在途则 no-op）。
    fn load_children(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        if self.leaves.contains_key(&key) || self.loading.contains(&key) {
            return;
        }
        self.loading.insert(key.clone());
        self.error = None;
        cx.notify();
        let service = Arc::clone(&self.service);
        let prog_id = self.prog_id.clone();
        let branch = key.clone();
        cx.spawn(async move |this, cx| {
            let result =
                run_opc(async move { service.browse_children(&prog_id, branch).await }).await;
            this.update(cx, |this, cx| {
                this.loading.remove(&key);
                match result {
                    Ok(children) => {
                        let count = children.leaves.len();
                        this.leaves.insert(key.clone(), children.leaves);
                        this.branches.insert(key.clone(), children.branches);
                        if this.selected == key {
                            this.refresh_filtered();
                        }
                        tracing::debug!(node = ?key, leaves = count, "browsed children");
                    }
                    Err(e) => {
                        this.error = Some(format!("{}: {e}", tr("浏览失败", "browse failed")));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn select_node(&mut self, key: NodeKey, cx: &mut Context<Self>) {
        if self.selected != key {
            self.selected.clone_from(&key);
            self.refresh_filtered();
            // 换节点后回到列表顶部：新节点的行数通常更少，旧滚动位置会越界。
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.error = None;
        }
        self.load_children(key, cx);
        cx.notify();
    }

    fn toggle_expand(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id.clone());
        }
        self.load_children(Some(id), cx);
        cx.notify();
    }

    /// 按当前节点 + 过滤词重建叶缓存。
    fn refresh_filtered(&mut self) {
        let filter = self.filter_text.clone();
        let leaves = self.leaves.get(&self.selected).cloned().unwrap_or_default();
        self.filtered = if filter.is_empty() {
            leaves
        } else {
            leaves
                .into_iter()
                .filter(|l| {
                    l.name.to_lowercase().contains(&filter)
                        || l.item_id.to_lowercase().contains(&filter)
                })
                .collect()
        };
        self.leaf_sizes = Rc::new(self.filtered.iter().map(|_| leaf_row_size()).collect());
    }

    fn set_checked(&mut self, item_id: &str, checked: bool, cx: &mut Context<Self>) {
        let changed = if checked {
            if self.checked_set.insert(item_id.to_string()) {
                self.checked.push(item_id.to_string());
                true
            } else {
                false
            }
        } else if self.checked_set.remove(item_id) {
            self.checked.retain(|id| id != item_id);
            true
        } else {
            false
        };
        if changed {
            cx.notify();
        }
    }

    fn select_all_visible(&mut self, cx: &mut Context<Self>) {
        for leaf in &self.filtered {
            if self.checked_set.insert(leaf.item_id.clone()) {
                self.checked.push(leaf.item_id.clone());
            }
        }
        cx.notify();
    }

    fn select_none(&mut self, cx: &mut Context<Self>) {
        self.checked.clear();
        self.checked_set.clear();
        cx.notify();
    }

    /// 按 `expanded` DFS 展开可见分支行。
    fn visible_branch_rows(&self) -> Vec<BranchRow> {
        fn walk(
            out: &mut Vec<BranchRow>,
            branches: &HashMap<NodeKey, Vec<BranchNode>>,
            expanded: &HashSet<String>,
            key: &NodeKey,
            depth: usize,
        ) {
            let Some(children) = branches.get(key) else {
                return;
            };
            for branch in children {
                let is_expanded = expanded.contains(&branch.id);
                out.push(BranchRow {
                    id: branch.id.clone(),
                    name: branch.name.clone(),
                    depth,
                    expanded: is_expanded,
                });
                if is_expanded {
                    walk(out, branches, expanded, &Some(branch.id.clone()), depth + 1);
                }
            }
        }
        let mut rows = Vec::new();
        walk(&mut rows, &self.branches, &self.expanded, &None, 0);
        rows
    }

    fn render_tree(&self, cx: &Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let rows = self.visible_branch_rows();

        v_flex()
            .w(px(320.))
            .flex_none()
            .h_full()
            .gap_1()
            .p_2()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(border)
            .bg(cx.theme().secondary)
            .child(self.render_root_row(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_0p5()
                    .overflow_y_scrollbar()
                    .children(rows.into_iter().map(|row| self.render_branch_row(row, cx))),
            )
    }

    fn render_root_row(&self, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let ink = cx.theme().foreground;
        let hover = cx.theme().list_hover;
        let selected_bg = cx.theme().list_active;
        let root_selected = self.selected.is_none();
        div()
            .id("branch-root")
            .w_full()
            .px_2()
            .py_1()
            .rounded(cx.theme().radius)
            .cursor_pointer()
            .when(root_selected, |this| this.bg(selected_bg))
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(|this, _, _, cx| this.select_node(None, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Globe).size_4().text_color(muted))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(ink)
                            .truncate()
                            .child(self.prog_id.clone()),
                    ),
            )
    }

    fn render_branch_row(&self, row: BranchRow, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let ink = cx.theme().foreground;
        let hover = cx.theme().list_hover;
        let selected_bg = cx.theme().list_active;
        let accent = cx.theme().primary;
        let selected = self.selected.as_deref() == Some(row.id.as_str());
        let id_toggle = row.id.clone();
        let id_select = row.id.clone();
        let id_dbl = row.id.clone();
        let row_key = row.id;
        let depth = u16::try_from(row.depth).unwrap_or(u16::MAX);
        let indent = px(f32::from(depth).mul_add(16., 4.));
        let expanded = row.expanded;
        let name = row.name;
        let is_loading = self.loading.contains(&Some(row_key.clone()));
        div()
            .id(ElementId::Name(format!("branch-{row_key}").into()))
            .w_full()
            .pl(indent)
            .pr_2()
            .py_1()
            .rounded(cx.theme().radius)
            .cursor_pointer()
            .when(selected, |this| this.bg(selected_bg))
            .hover(move |style| style.bg(hover))
            .on_click(
                cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                    this.select_node(Some(id_select.clone()), cx);
                    if event.click_count() >= 2 {
                        this.toggle_expand(id_dbl.clone(), cx);
                    }
                }),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .child(Self::render_twist(id_toggle, expanded, cx))
                    .child(
                        Icon::new(if expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        })
                        .size_4()
                        .text_color(if selected { accent } else { muted }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(ink)
                            .truncate()
                            .child(name),
                    )
                    .when(is_loading, |this| {
                        this.child(Icon::new(IconName::LoaderCircle).size_4().text_color(muted))
                    }),
            )
    }

    /// 展开箭头：独立可点区域，单击只切换展开（不冒泡到行选择）。
    fn render_twist(id: String, expanded: bool, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let hover = cx.theme().list_hover;
        div()
            .id(ElementId::Name(format!("twist-{id}").into()))
            .flex()
            .items_center()
            .justify_center()
            .size_6()
            .flex_none()
            .rounded(cx.theme().radius)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_expand(id.clone(), cx);
            }))
            .child(
                Icon::new(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size_4()
                .text_color(muted),
            )
    }

    /// 叶列表工具栏：过滤框 + All / None + 数量。
    fn render_leaf_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let count = self.filtered.len();
        h_flex()
            .gap_2()
            .items_center()
            .child(Input::new(&self.filter).small())
            .child(
                Button::new("select-all-leaves")
                    .small()
                    .outline()
                    .label(tr("全选", "All"))
                    .disabled(count == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.select_all_visible(cx))),
            )
            .child(
                Button::new("select-none-leaves")
                    .small()
                    .outline()
                    .label(tr("清空", "None"))
                    .disabled(self.checked.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| this.select_none(cx))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child(format!("{count} {}", tr("tags", "tags"))),
            )
    }

    fn render_leaves(&self, cx: &Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let loading = self.loading.contains(&self.selected);
        let count = self.filtered.len();
        let scroll = self.scroll.clone();
        let sizes = self.leaf_sizes.clone();
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .p_2()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(self.render_leaf_toolbar(cx))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .child(
                div().flex_1().min_h_0().child(
                    v_flex()
                        .id("leaf-list")
                        .relative()
                        .size_full()
                        .when(loading, |this| {
                            this.child(
                                div()
                                    .p_2()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(tr("加载中…", "Loading…")),
                            )
                        })
                        .when(!loading && count == 0, |this| {
                            this.child(
                                div()
                                    .p_2()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(tr("此节点下没有标签。", "No tags under this node.")),
                            )
                        })
                        .when(count > 0, |this| {
                            this.child(
                                v_virtual_list(
                                    cx.entity(),
                                    "leaves",
                                    sizes,
                                    |browser, visible_range, _, cx| {
                                        visible_range
                                            .map(|ix| {
                                                let leaf = &browser.filtered[ix];
                                                let checked =
                                                    browser.checked_set.contains(&leaf.item_id);
                                                let item_id = leaf.item_id.clone();
                                                Checkbox::new(ElementId::Name(
                                                    leaf.item_id.clone().into(),
                                                ))
                                                .label(leaf.name.clone())
                                                .checked(checked)
                                                .disabled(false)
                                                .on_change(cx.listener(
                                                    move |this, value: &bool, _, cx| {
                                                        this.set_checked(&item_id, *value, cx);
                                                    },
                                                ))
                                            })
                                            .collect::<Vec<_>>()
                                    },
                                )
                                .track_scroll(&scroll),
                            )
                        })
                        .scrollbar(&scroll, ScrollbarAxis::Vertical),
                ),
            )
    }
}

impl Render for TagBrowser {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let count = self.checked.len();
        v_flex()
            .size_full()
            .gap_2()
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .items_stretch()
                    .child(self.render_tree(cx))
                    .child(self.render_leaves(cx)),
            )
            .child(
                h_flex()
                    .w_full()
                    .pt_2()
                    .gap_2()
                    .items_center()
                    .border_t_1()
                    .border_color(border)
                    .child(div().text_sm().text_color(muted).child(format!(
                        "{} {}",
                        count,
                        tr("已选", "selected")
                    )))
                    .child(div().flex_1())
                    .child(
                        Button::new("tags-cancel")
                            .label(tr("取消选择", "Cancel selection"))
                            .disabled(count == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_selection(cx))),
                    )
                    .child(
                        Button::new("tags-add")
                            .primary()
                            .label(if count == 0 {
                                tr("添加", "Add").to_string()
                            } else {
                                format!("{} ({count})", tr("添加", "Add"))
                            })
                            .disabled(count == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.add_selected(cx))),
                    )
                    .child(
                        Button::new("tags-close")
                            .label(tr("关闭", "Close"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    }
}
