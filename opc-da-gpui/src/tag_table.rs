//! 实时标签表格：`DataTable` 的 delegate 即表格模型——持有行数据、过滤与排序状态。
//!
//! 行数据按 tag 存在 `HashMap`，展示顺序为组内 tag 加入顺序；过滤 / 排序结果缓存在 `visible`
//! （tag id 列表），只在过滤词、排序键、tag 集合或（按可变列排序时的）数据批量更新后重建，
//! 避免每帧重算。

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, SelectionKey, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div, px,
};
use opc_da_client::TagValue;

use crate::i18n::tr;

/// 表格列（兼作排序键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    /// Tag ID 列。
    TagId,
    /// 数据类型列。
    DataType,
    /// 值列（随更新变化）。
    Value,
    /// 时间戳列（随更新变化）。
    Timestamp,
    /// 质量列。
    Quality,
}

impl SortKey {
    fn from_column_ix(col_ix: usize) -> Self {
        match col_ix {
            0 => Self::TagId,
            1 => Self::DataType,
            2 => Self::Value,
            3 => Self::Timestamp,
            _ => Self::Quality,
        }
    }

    /// 该列的值是否随数据更新变化（决定批量更新后是否需要重排）。
    fn is_mutable(self) -> bool {
        matches!(self, Self::Value | Self::Timestamp)
    }
}

/// 取一行在某列的文本；无值的行按空串参与比较 / 排序。
fn cell_of(row: Option<&TagValue>, key: SortKey) -> &str {
    row.map_or("", |v| match key {
        SortKey::TagId => &v.tag_id,
        SortKey::DataType => &v.data_type,
        SortKey::Value => &v.value,
        SortKey::Timestamp => &v.timestamp,
        SortKey::Quality => &v.quality,
    })
}

/// 数值优先比较：双方都能解析为 f64 时按数值，否则按字符串（大小写不敏感）。
fn numeric_or_text_cmp(a: &str, b: &str) -> Ordering {
    match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
        (Ok(x), Ok(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => a.to_lowercase().cmp(&b.to_lowercase()),
    }
}

/// 排序状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortState {
    /// 排序键。
    pub key: SortKey,
    /// 是否降序。
    pub descending: bool,
}

/// 列数固定 5：Tag ID | Data Type | Value | Timestamp | Quality。
const COLUMN_COUNT: usize = 5;

/// 按可变列（Value / Timestamp）排序时，两次全表重排的最小间隔。
///
/// 大组（10 万 tag）每批数据都重排会占满 UI 线程；500 ms 的显示延迟对实时监控可接受。
const MUTABLE_SORT_INTERVAL: Duration = Duration::from_millis(500);

/// [`TagTableDelegate::apply_updates`] 之后表格需要做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableChange {
    /// 只有单元格值变化：表格 `notify` 重绘即可。
    Values,
    /// 行集合 / 顺序变化：需要 `TableState::refresh`。
    Rows,
}

/// 表格模型 + `TableDelegate`。
pub struct TagTableDelegate {
    /// 组内 tag 加入顺序。
    tag_ids: Vec<String>,
    /// `tag_ids` 的集合视图（O(1) 判重，避免每批更新 O(n²) 扫描）。
    tag_set: HashSet<String>,
    /// 行数据（tag_id → 最新值）。
    rows: HashMap<String, TagValue>,
    /// 当前可见行（过滤 + 排序后的 tag id）。
    visible: Vec<String>,
    filter: String,
    sort: Option<SortState>,
    /// tag id → 稳定选择键（单调分配；排序 / 数据更新都不改变）。
    tag_keys: HashMap<String, u64>,
    /// 下一个可用键。
    next_key: u64,
    /// 与 `visible` 平行的稳定键，供 `TableDelegate::row_key` O(1) 读取。
    visible_keys: Vec<SelectionKey>,
    /// 上次重建可见行的时刻（可变列排序节流用）。
    last_rebuild: Instant,
    /// 可变列排序的节流间隔（测试可调为 0）。
    sort_interval: Duration,
}

impl TagTableDelegate {
    /// 以组的 tag 集合创建空表（尚未有值）。
    #[must_use]
    pub fn new(tag_ids: Vec<String>) -> Self {
        let tag_set = tag_ids.iter().cloned().collect();
        let mut this = Self {
            tag_ids,
            tag_set,
            rows: HashMap::new(),
            visible: Vec::new(),
            filter: String::new(),
            sort: None,
            tag_keys: HashMap::new(),
            next_key: 0,
            visible_keys: Vec::new(),
            last_rebuild: Instant::now(),
            // 单测要验证“立即重排”的旧行为；生产环境才节流。
            sort_interval: if cfg!(test) {
                Duration::ZERO
            } else {
                MUTABLE_SORT_INTERVAL
            },
        };
        this.rebuild_visible();
        this
    }

    /// 当前可见行数（单测用）。
    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.visible.len()
    }

    /// 已收到值的行数（单测用）。
    #[cfg(test)]
    #[must_use]
    pub fn rows_with_value(&self) -> usize {
        self.rows.len()
    }

    /// 第 `row_ix` 个可见行的 tag id。
    #[must_use]
    pub fn row_tag_id(&self, row_ix: usize) -> Option<&str> {
        self.visible.get(row_ix).map(String::as_str)
    }

    /// 第 `row_ix` 个可见行的稳定选择键（`row_key` 与单测共用）。
    #[must_use]
    pub fn stable_row_key(&self, row_ix: usize) -> Option<SelectionKey> {
        self.visible_keys.get(row_ix).cloned()
    }

    /// 取 / 分配 tag 的稳定键。
    fn key_for(&mut self, tag_id: &str) -> u64 {
        if let Some(&key) = self.tag_keys.get(tag_id) {
            return key;
        }
        let key = self.next_key;
        self.next_key += 1;
        self.tag_keys.insert(tag_id.to_string(), key);
        key
    }

    /// 第 `row_ix` 个可见行的值。
    #[must_use]
    pub fn row_value(&self, row_ix: usize) -> Option<&TagValue> {
        self.visible.get(row_ix).and_then(|id| self.rows.get(id))
    }

    /// 设置过滤词（大小写不敏感子串匹配 tag id）；返回可见行是否变化。
    pub fn set_filter(&mut self, filter: &str) -> bool {
        let filter = filter.trim().to_lowercase();
        if filter == self.filter {
            return false;
        }
        self.filter = filter;
        self.rebuild_visible();
        true
    }

    /// 替换 tag 集合（组增删 tag 后）；返回可见行是否变化。
    pub fn set_tag_ids(&mut self, tag_ids: Vec<String>) -> bool {
        if tag_ids == self.tag_ids {
            return false;
        }
        self.tag_set = tag_ids.iter().cloned().collect();
        self.tag_ids = tag_ids;
        // 被移除 tag 的键一起丢弃，避免长期运行后无限增长。
        self.tag_keys.retain(|id, _| self.tag_set.contains(id));
        // 被移除 tag 的旧值一并丢弃，避免残留数据在重新加入时短暂显示。
        self.rows.retain(|id, _| self.tag_set.contains(id));
        self.rebuild_visible();
        true
    }

    /// 设置排序；`None` 恢复加入顺序。
    pub fn set_sort(&mut self, sort: Option<SortState>) {
        self.sort = sort;
        self.rebuild_visible();
    }

    /// 应用一批订阅更新。只有新增 tag 或按可变列排序时才重排行列表，否则仅重绘。
    pub fn apply_updates(&mut self, values: impl IntoIterator<Item = TagValue>) -> TableChange {
        let mut membership_changed = false;
        for value in values {
            if !self.tag_set.contains(&value.tag_id) {
                self.tag_set.insert(value.tag_id.clone());
                self.tag_ids.push(value.tag_id.clone());
                membership_changed = true;
            }
            self.rows.insert(value.tag_id.clone(), value);
        }
        if membership_changed {
            self.rebuild_visible();
            TableChange::Rows
        } else if self.sort.is_some_and(|s| s.key.is_mutable()) {
            // 可变列排序：最多每 500 ms 重排一次；中间批次只更新单元格值（顺序短暂滞后）。
            if self.last_rebuild.elapsed() >= self.sort_interval {
                self.rebuild_visible();
                TableChange::Rows
            } else {
                TableChange::Values
            }
        } else {
            TableChange::Values
        }
    }

    /// 清空行数据（停止订阅 / 断开时）；tag 列表保留。
    pub fn clear_rows(&mut self) {
        self.rows.clear();
        self.rebuild_visible();
    }

    /// 过滤 + 排序，重建可见行列表。
    fn rebuild_visible(&mut self) {
        let filter = self.filter.clone();
        let mut ids: Vec<String> = self
            .tag_ids
            .iter()
            .filter(|id| filter.is_empty() || id.to_lowercase().contains(&filter))
            .cloned()
            .collect();
        if let Some(sort) = self.sort {
            ids.sort_by(|a, b| {
                let ord = self.compare(sort.key, a, b);
                if sort.descending { ord.reverse() } else { ord }
            });
        }
        let mut keys = Vec::with_capacity(ids.len());
        for id in &ids {
            keys.push(SelectionKey::from(self.key_for(id)));
        }
        self.visible_keys = keys;
        self.visible = ids;
        self.last_rebuild = Instant::now();
    }

    /// 测试专用：调整可变列排序节流间隔。
    #[cfg(test)]
    pub fn set_sort_interval(&mut self, interval: Duration) {
        self.sort_interval = interval;
    }

    /// 按列比较两行：可变列数值优先，其余按字符串；同值时按 tag id 稳定排序，避免抖动。
    fn compare(&self, key: SortKey, a: &str, b: &str) -> Ordering {
        let ord = match key {
            // 无值的行没有 `TagValue`：必须直接比较 tag id，否则无值行会被当成空串排到最前。
            SortKey::TagId => a.cmp(b),
            _ => {
                let a_text = cell_of(self.rows.get(a), key);
                let b_text = cell_of(self.rows.get(b), key);
                if key.is_mutable() {
                    numeric_or_text_cmp(a_text, b_text)
                } else {
                    a_text.cmp(b_text)
                }
            }
        };
        ord.then_with(|| a.cmp(b))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize) -> SharedString {
        let key = SortKey::from_column_ix(col_ix);
        match self.visible.get(row_ix) {
            // 未开始订阅 / 尚无值时：Tag ID 列仍显示 tag 名，其余列为空。
            Some(id) => match key {
                SortKey::TagId => id.clone(),
                _ => cell_of(self.rows.get(id), key).to_string(),
            },
            None => String::new(),
        }
        .into()
    }
}

impl TableDelegate for TagTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        COLUMN_COUNT
    }

    fn rows_count(&self, _: &App) -> usize {
        self.visible.len()
    }

    fn row_key(&self, row_ix: usize, _cx: &App) -> Option<SelectionKey> {
        self.stable_row_key(row_ix)
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let make =
            |key: &str, name: &str, width: f32| Column::new(key, name).width(px(width)).sortable();
        match col_ix {
            0 => make("tag_id", tr("标签 ID", "Tag ID"), 280.),
            1 => make("data_type", tr("数据类型", "Data Type"), 110.),
            2 => make("value", tr("值", "Value"), 150.),
            3 => make("timestamp", tr("时间戳", "Timestamp"), 200.),
            _ => make("quality", tr("质量", "Quality"), 100.),
        }
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) {
        let key = SortKey::from_column_ix(col_ix);
        let descending = matches!(sort, ColumnSort::Descending);
        self.set_sort(Some(SortState { key, descending }));
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let text = self.cell_text(row_ix, col_ix);
        let key = SortKey::from_column_ix(col_ix);
        let theme = cx.theme();
        let mono = matches!(key, SortKey::TagId | SortKey::Value);
        let color = match key {
            SortKey::TagId => theme.foreground,
            SortKey::Value => theme.primary,
            _ => theme.muted_foreground,
        };
        let quality_good = key == SortKey::Quality && text.as_ref() == "Good";
        let color = if quality_good { theme.success } else { color };
        div()
            .h_full()
            .flex()
            .items_center()
            .text_sm()
            .text_color(color)
            .when(mono, |this| {
                this.font_family(theme.mono_font_family.clone())
            })
            .when(key == SortKey::Value, |this| {
                this.font_weight(gpui_kit::FontWeight::MEDIUM)
            })
            .child(text)
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _cx: &App) -> Option<SharedString> {
        Some(self.cell_text(row_ix, col_ix))
    }

    fn render_empty(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        h_flex()
            .size_full()
            .justify_center()
            .text_color(cx.theme().muted_foreground)
            .child(tr(
                "组内还没有标签。点击“添加标签…”添加。",
                "No tags in this group yet. Use \"Add tags…\" to add some.",
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(tag: &str, v: &str) -> TagValue {
        TagValue {
            tag_id: tag.to_string(),
            value: v.to_string(),
            data_type: "Float".to_string(),
            quality: "Good".to_string(),
            timestamp: "2026/12/22 10:00:00.000".to_string(),
        }
    }

    #[test]
    fn filter_is_case_insensitive_substring_on_tag_id() {
        let mut d = TagTableDelegate::new(vec!["Random.Int4.1".into(), "Square.Real8.2".into()]);
        assert!(d.set_filter("random"));
        assert_eq!(d.len(), 1);
        assert_eq!(d.row_tag_id(0), Some("Random.Int4.1"));
        assert!(
            !d.set_filter("RANDOM"),
            "same filter after trim/lowercase is a no-op"
        );
        assert!(d.set_filter(""));
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn updates_add_unknown_tags_and_numeric_sort_works() {
        let mut d = TagTableDelegate::new(vec![]);
        assert_eq!(
            d.apply_updates([value("a", "10"), value("b", "9")]),
            TableChange::Rows
        );
        assert_eq!(d.len(), 2);
        // 未排序：按加入顺序
        assert_eq!(d.row_tag_id(0), Some("a"));

        d.set_sort(Some(SortState {
            key: SortKey::Value,
            descending: false,
        }));
        // 9 < 10（数值比较，不是字符串 "10" < "9"）
        assert_eq!(d.row_tag_id(0), Some("b"));

        // 按可变列排序时，新一批数据要重排
        assert_eq!(d.apply_updates([value("a", "2")]), TableChange::Rows);
        assert_eq!(d.row_tag_id(0), Some("a"));

        d.set_sort(Some(SortState {
            key: SortKey::TagId,
            descending: true,
        }));
        assert_eq!(d.row_tag_id(0), Some("b"));
        // 按不可变列排序时，数据更新不重排
        assert_eq!(d.apply_updates([value("b", "100")]), TableChange::Values);
    }

    #[test]
    fn set_tag_ids_rebuilds_and_clear_rows_keeps_rows_visible() {
        let mut d = TagTableDelegate::new(vec!["x".into()]);
        // x 已在 tag 集合里：只有值变化，不重排行列表。
        assert_eq!(d.apply_updates([value("x", "1")]), TableChange::Values);
        assert_eq!(d.rows_with_value(), 1);
        assert!(d.set_tag_ids(vec!["x".into(), "y".into()]));
        assert_eq!(d.len(), 2);
        assert_eq!(d.row_value(1), None, "y has no value yet");
        assert!(
            !d.set_tag_ids(vec!["x".into(), "y".into()]),
            "same tags is a no-op"
        );
        d.clear_rows();
        assert_eq!(d.rows_with_value(), 0);
        assert_eq!(d.len(), 2, "rows stay listed (empty cells) after clear");
    }

    #[test]
    fn tag_id_is_visible_before_any_value_arrives() {
        let d = TagTableDelegate::new(vec!["Random.Int4.1".into()]);
        assert_eq!(d.len(), 1);
        assert_eq!(d.row_value(0), None);
        assert_eq!(d.cell_text(0, 0), "Random.Int4.1");
        assert_eq!(d.cell_text(0, 2), "");
        assert_eq!(d.cell_text(0, 4), "");
    }

    #[test]
    fn row_key_stays_with_tag_when_rows_resort() {
        let mut d = TagTableDelegate::new(vec!["b".into(), "a".into()]);
        let key_a = d.stable_row_key(1).expect("a has a key");
        let key_b = d.stable_row_key(0).expect("b has a key");
        assert_ne!(key_a, key_b);

        assert_eq!(
            d.apply_updates([value("a", "1"), value("b", "2")]),
            TableChange::Values
        );
        d.set_sort(Some(SortState {
            key: SortKey::Value,
            descending: false,
        }));
        // 行顺序变了，但每一行仍返回该 tag 原来的键（选择跟随 tag，而不是行号）。
        assert_eq!(d.row_tag_id(0), Some("a"));
        assert_eq!(d.stable_row_key(0), Some(key_a));
        assert_eq!(d.stable_row_key(1), Some(key_b));
    }

    #[test]
    fn tag_id_sort_ignores_missing_values() {
        // c 没有值、b 有值：按 Tag ID 排序必须仍按 id 顺序（b < c）。
        let mut d = TagTableDelegate::new(vec!["c".into()]);
        assert_eq!(d.apply_updates([value("b", "1")]), TableChange::Rows);
        d.set_sort(Some(SortState {
            key: SortKey::TagId,
            descending: false,
        }));
        assert_eq!(d.row_tag_id(0), Some("b"));
        assert_eq!(d.row_tag_id(1), Some("c"));
    }

    #[test]
    fn mutable_sort_is_throttled_while_values_keep_updating() {
        let mut d = TagTableDelegate::new(vec![]);
        d.apply_updates([value("a", "10"), value("b", "9")]);
        d.set_sort(Some(SortState {
            key: SortKey::Value,
            descending: false,
        }));
        assert_eq!(d.row_tag_id(0), Some("b"));

        // 1 小时内不再重排：返回 Values、顺序保持，但单元格值已更新。
        d.set_sort_interval(Duration::from_secs(3600));
        assert_eq!(d.apply_updates([value("a", "1")]), TableChange::Values);
        assert_eq!(d.row_tag_id(0), Some("b"));
        assert_eq!(d.row_value(1).map(|v| v.value.as_str()), Some("1"));

        // 间隔归零后下一批立即重排。
        d.set_sort_interval(Duration::ZERO);
        assert_eq!(d.apply_updates([value("a", "1")]), TableChange::Rows);
        assert_eq!(d.row_tag_id(0), Some("a"));
    }

    #[test]
    fn non_numeric_values_fall_back_to_text_compare() {
        let mut d = TagTableDelegate::new(vec![]);
        assert_eq!(
            d.apply_updates([value("a", "abc"), value("b", "ABD")]),
            TableChange::Rows
        );
        d.set_sort(Some(SortState {
            key: SortKey::Value,
            descending: false,
        }));
        assert_eq!(d.row_tag_id(0), Some("a"));
    }
}
