//! 订阅组模型——纯状态，无 GPUI 依赖，状态转换可单测。
//!
//! 每个组持有自己的 tag 集合、刷新率、订阅模式与运行句柄；实时行数据不在模型里，
//! 而由该组对应的表格 delegate（`tag_table::TagTableDelegate`）持有，避免高频更新经过这里。

/// 组 id（进程内单调递增，兼作订阅事件路由键）。
pub type GroupId = u64;

/// 订阅模式：纯订阅（`OnDataChange`）或融合（订阅优先 + 同步兜底）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 纯订阅：server 端 `IOPCDataCallback` 推送。
    Subscription,
    /// 融合：订阅不通自动切同步轮询（`FusionReader`）。
    Fusion,
}

impl Mode {
    /// 下拉 / 单选框用的显示名。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Subscription => {
                crate::i18n::tr("订阅（OnDataChange）", "Subscription (OnDataChange)")
            }
            Self::Fusion => crate::i18n::tr("融合（订阅+同步兜底）", "Fusion (sub + polling)"),
        }
    }
}

/// 运行中的数据流句柄：`id` 为订阅 cookie（纯订阅）或 fusion 句柄 id。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHandle {
    /// 订阅 cookie 或 fusion 句柄 id。
    pub id: u32,
    /// 启动时的模式（停止时据此选择退订路径，这里只做记录）。
    pub mode: Mode,
}

/// 一个订阅组的配置与运行状态。
#[derive(Debug, Clone)]
pub struct Group {
    /// 组 id。
    pub id: GroupId,
    /// 显示名。
    pub name: String,
    /// 刷新率（毫秒）。
    pub rate_ms: u32,
    /// 订阅模式。
    pub mode: Mode,
    /// 组内 tag（加入顺序，去重）。
    pub tag_ids: Vec<String>,
    /// 运行中数据流的句柄；`None` = 未运行。
    pub handle: Option<StreamHandle>,
    /// 正在启动 / 停止（按钮禁用）。
    pub busy: bool,
    /// 最近一次错误（启动失败 / 订阅错误流）。
    pub error: Option<String>,
    /// 融合模式状态（"推送模式" / "同步兜底：原因"）；纯订阅为 `None`。
    pub fusion_status: Option<String>,
    /// 启动代数：每次 Start +1。数据流事件携带启动时的代数，UI 据此丢弃已停止 / 已重启的旧流事件。
    pub epoch: u64,
}

impl Group {
    /// 是否正在接收数据。
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}

/// 一次启动所需的参数（[`GroupsModel::begin_start`] 返回）。
#[derive(Debug, Clone)]
pub struct StreamStart {
    /// 要订阅的 tag。
    pub tag_ids: Vec<String>,
    /// 刷新率（毫秒）。
    pub rate_ms: u32,
    /// 订阅模式。
    pub mode: Mode,
    /// 本次启动的代数（事件回传时用于识别过期流）。
    pub epoch: u64,
}

/// 多订阅组模型：保持插入顺序，记录当前活动组。
#[derive(Debug, Default)]
pub struct GroupsModel {
    groups: Vec<Group>,
    active: Option<GroupId>,
    next_id: GroupId,
}

impl GroupsModel {
    /// 空模型（活动组为空）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 全部组（插入顺序）。
    #[must_use]
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    /// 活动组 id。
    #[must_use]
    pub fn active_id(&self) -> Option<GroupId> {
        self.active
    }

    /// 按 id 查组。
    #[must_use]
    pub fn get(&self, id: GroupId) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    /// 按 id 查组（可变）。
    fn get_mut(&mut self, id: GroupId) -> Option<&mut Group> {
        self.groups.iter_mut().find(|g| g.id == id)
    }

    /// 活动组。
    #[must_use]
    pub fn active(&self) -> Option<&Group> {
        self.active.and_then(|id| self.get(id))
    }

    /// 新建组并选中，返回 id。默认名 `Group N`（N 取 id + 1，删除后不重名）、1000 ms、纯订阅。
    pub fn add_group(&mut self) -> GroupId {
        let id = self.next_id;
        self.next_id += 1;
        let name = format!("Group {}", id + 1);
        self.groups.push(Group {
            id,
            name,
            rate_ms: 1000,
            mode: Mode::Subscription,
            tag_ids: Vec::new(),
            handle: None,
            busy: false,
            error: None,
            fusion_status: None,
            epoch: 0,
        });
        self.active = Some(id);
        id
    }

    /// 删除组，返回其运行句柄（调用方负责停止数据流）。删除活动组时选中相邻组。
    pub fn remove_group(&mut self, id: GroupId) -> Option<StreamHandle> {
        let ix = self.groups.iter().position(|g| g.id == id)?;
        let group = self.groups.remove(ix);
        if self.active == Some(id) {
            self.active = self
                .groups
                .get(ix)
                .or_else(|| self.groups.last())
                .map(|g| g.id);
        }
        group.handle
    }

    /// 选中组。
    pub fn select(&mut self, id: GroupId) {
        if self.get(id).is_some() {
            self.active = Some(id);
        }
    }

    /// 改名。
    pub fn set_name(&mut self, id: GroupId, name: String) {
        if let Some(g) = self.get_mut(id) {
            g.name = name;
        }
    }

    /// 设置刷新率；非法值（0）钳到 1 ms。
    pub fn set_rate(&mut self, id: GroupId, rate_ms: u32) {
        if let Some(g) = self.get_mut(id) {
            g.rate_ms = rate_ms.max(1);
        }
    }

    /// 切换模式；返回 `true` 表示有变化。运行中切模式需要先停流，由调用方处理
    /// （模型不做副作用，只记录）。
    pub fn set_mode(&mut self, id: GroupId, mode: Mode) -> bool {
        let Some(g) = self.get_mut(id) else {
            return false;
        };
        if g.mode == mode {
            return false;
        }
        g.mode = mode;
        g.fusion_status = None;
        true
    }

    /// 合并 tag（去重、保持顺序），返回新增数量。
    ///
    /// 用集合判重（O(n)）：一次可能合并上万个 tag，`Vec::contains` 的 O(n²) 会卡住 UI 线程。
    pub fn add_tags(&mut self, id: GroupId, tag_ids: Vec<String>) -> usize {
        let Some(g) = self.get_mut(id) else {
            return 0;
        };
        let before = g.tag_ids.len();
        let mut seen: std::collections::HashSet<String> = g.tag_ids.iter().cloned().collect();
        for tag in tag_ids {
            if seen.insert(tag.clone()) {
                g.tag_ids.push(tag);
            }
        }
        g.tag_ids.len() - before
    }

    /// 从组中移除若干 tag，返回移除数量。
    pub fn remove_tags(&mut self, id: GroupId, tags: &[String]) -> usize {
        let Some(g) = self.get_mut(id) else {
            return 0;
        };
        let before = g.tag_ids.len();
        let drop: std::collections::HashSet<&str> = tags.iter().map(String::as_str).collect();
        g.tag_ids.retain(|t| !drop.contains(t.as_str()));
        before - g.tag_ids.len()
    }

    /// 开始启动：校验前置条件（有 tag、未在跑、不忙），进入 busy 并递增代数。
    /// 返回订阅参数；条件不满足返回 `None`。
    pub fn begin_start(&mut self, id: GroupId) -> Option<StreamStart> {
        let g = self.get_mut(id)?;
        if g.tag_ids.is_empty() || g.is_running() || g.busy {
            return None;
        }
        g.epoch += 1;
        g.busy = true;
        g.error = None;
        g.fusion_status = None;
        Some(StreamStart {
            tag_ids: g.tag_ids.clone(),
            rate_ms: g.rate_ms,
            mode: g.mode,
            epoch: g.epoch,
        })
    }

    /// `epoch` 是否仍是该组当前这次启动（且尚未停止）——用于丢弃旧流的迟到事件。
    #[must_use]
    pub fn is_stream_current(&self, id: GroupId, epoch: u64) -> bool {
        self.get(id)
            .is_some_and(|g| g.epoch == epoch && (g.is_running() || g.busy))
    }

    /// 记录错误（`None` 清除）。
    pub fn set_error(&mut self, id: GroupId, error: Option<String>) {
        if let Some(g) = self.get_mut(id) {
            g.error = error;
        }
    }

    /// 记录融合模式状态（`None` 清除）。
    pub fn set_fusion_status(&mut self, id: GroupId, status: Option<String>) {
        if let Some(g) = self.get_mut(id) {
            g.fusion_status = status;
        }
    }

    /// 启动成功：记录句柄、清 busy / error / 旧 fusion 状态。`epoch` 已过期（期间用户 Stop /
    /// 重启）则不改状态并返回 `false`，调用方应立即停掉这条迟到的流。
    pub fn mark_started(&mut self, id: GroupId, handle: StreamHandle, epoch: u64) -> bool {
        let Some(g) = self.get_mut(id) else {
            return false;
        };
        if g.epoch != epoch {
            return false;
        }
        g.handle = Some(handle);
        g.busy = false;
        g.error = None;
        g.fusion_status = None;
        true
    }

    /// 启动失败：若 `epoch` 仍是当前这次启动，则回到停止态并记录错误。
    pub fn mark_start_failed(&mut self, id: GroupId, epoch: u64, error: String) {
        if let Some(g) = self.get_mut(id)
            && g.epoch == epoch
        {
            g.handle = None;
            g.busy = false;
            g.error = Some(error);
        }
    }

    /// 已停止：清句柄 / busy / fusion 状态。
    pub fn mark_stopped(&mut self, id: GroupId) {
        if let Some(g) = self.get_mut(id) {
            g.handle = None;
            g.busy = false;
            g.fusion_status = None;
            // 任何停止都让在途的启动结果与迟到事件过期。
            g.epoch += 1;
        }
    }

    /// 切换 DA Server 后：清掉所有组的 tag 列表（旧 server 的地址空间对新 server 无效）。
    pub fn clear_tags(&mut self) {
        for g in &mut self.groups {
            g.tag_ids.clear();
        }
    }

    /// 断开 / 切 host 后：清掉所有组的运行状态（数据流已由调用方停止），保留 tag 配置。
    pub fn clear_running(&mut self) {
        for g in &mut self.groups {
            g.handle = None;
            g.busy = false;
            g.fusion_status = None;
            g.error = None;
            g.epoch += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(id: GroupId) -> StreamHandle {
        StreamHandle {
            id: u32::try_from(id).unwrap_or(1),
            mode: Mode::Subscription,
        }
    }

    #[test]
    fn add_group_names_and_selects_it() {
        let mut m = GroupsModel::new();
        assert_eq!(m.active_id(), None);
        let a = m.add_group();
        let b = m.add_group();
        assert_eq!(m.active_id(), Some(b));
        assert_eq!(m.get(a).map(|g| g.name.as_str()), Some("Group 1"));
        assert_eq!(m.get(b).map(|g| g.name.as_str()), Some("Group 2"));
    }

    #[test]
    fn group_names_stay_unique_after_removal() {
        let mut m = GroupsModel::new();
        let a = m.add_group();
        let b = m.add_group();
        assert_eq!(m.remove_group(a), None);
        let c = m.add_group();
        assert_ne!(
            m.get(b).map(|g| g.name.clone()),
            m.get(c).map(|g| g.name.clone()),
            "new group must not reuse an existing name"
        );
    }

    #[test]
    fn remove_active_group_picks_neighbor_and_reports_handle() {
        let mut m = GroupsModel::new();
        let a = m.add_group();
        let b = m.add_group();
        let c = m.add_group();
        m.select(b);
        m.add_tags(b, vec!["t".into()]);
        assert!(m.begin_start(b).is_some());
        m.mark_started(b, running(b), 1);
        assert_eq!(m.remove_group(b), Some(running(b)));
        assert_eq!(m.active_id(), Some(c));
        m.select(a);
        assert_eq!(m.remove_group(a), None);
        assert_eq!(m.active_id(), Some(c));
        m.remove_group(c);
        assert!(m.groups().is_empty());
        assert_eq!(m.active_id(), None);
    }

    #[test]
    fn add_tags_dedups_and_keeps_order() {
        let mut m = GroupsModel::new();
        let id = m.add_group();
        assert_eq!(m.add_tags(id, vec!["a".into(), "b".into()]), 2);
        assert_eq!(m.add_tags(id, vec!["b".into(), "c".into()]), 1);
        assert_eq!(
            m.get(id).map(|g| g.tag_ids.clone()),
            Some(vec!["a".to_string(), "b".into(), "c".into()])
        );
    }

    #[test]
    fn mode_change_reports_and_clears_fusion_status() {
        let mut m = GroupsModel::new();
        let id = m.add_group();
        m.set_fusion_status(id, Some("推送模式".into()));
        assert!(!m.set_mode(id, Mode::Subscription));
        assert!(m.set_mode(id, Mode::Fusion));
        assert_eq!(m.get(id).and_then(|g| g.fusion_status.clone()), None);
        assert_eq!(m.get(id).map(|g| g.rate_ms), Some(1000));
        m.set_rate(id, 0);
        assert_eq!(m.get(id).map(|g| g.rate_ms), Some(1));
    }

    #[test]
    fn begin_start_validates_and_bumps_epoch() {
        let mut m = GroupsModel::new();
        let id = m.add_group();
        assert!(m.begin_start(id).is_none(), "no tags");
        m.add_tags(id, vec!["a".into()]);
        let first = m.begin_start(id).expect("start");
        assert_eq!(first.epoch, 1);
        assert_eq!(first.rate_ms, 1000);
        assert!(m.begin_start(id).is_none(), "busy");
        assert!(m.is_stream_current(id, 1));
        assert!(!m.is_stream_current(id, 0));
        // 启动期间用户 Stop（epoch → 2）→ 迟到的启动结果按过期处理
        m.mark_stopped(id);
        assert!(!m.mark_started(id, running(id), 1));
        assert!(!m.is_stream_current(id, 1));
        let second = m.begin_start(id).expect("start again");
        assert_eq!(second.epoch, 3);
        m.mark_start_failed(id, 1, "stale".into());
        assert_eq!(
            m.get(id).and_then(|g| g.error.clone()),
            None,
            "stale failure ignored"
        );
        m.mark_start_failed(id, 3, "boom".into());
        assert_eq!(m.get(id).and_then(|g| g.error.clone()), Some("boom".into()));
        assert!(!m.get(id).is_some_and(Group::is_running));
    }

    #[test]
    fn remove_tags_removes_only_listed_tags() {
        let mut m = GroupsModel::new();
        let id = m.add_group();
        m.add_tags(id, vec!["a".into(), "b".into(), "c".into()]);
        assert_eq!(m.remove_tags(id, &["b".into()]), 1);
        assert_eq!(
            m.get(id).map(|g| g.tag_ids.clone()),
            Some(vec!["a".to_string(), "c".into()])
        );
        assert_eq!(m.remove_tags(id, &["x".into()]), 0);
    }

    #[test]
    fn clear_tags_empties_tag_lists_but_keeps_groups() {
        let mut m = GroupsModel::new();
        let id = m.add_group();
        m.add_tags(id, vec!["a".into(), "b".into()]);
        m.clear_tags();
        let g = m.get(id).expect("group kept");
        assert_eq!(g.tag_ids.len(), 0);
        assert_eq!(g.name, "Group 1");
    }

    #[test]
    fn clear_running_keeps_tags_but_drops_handles() {
        let mut m = GroupsModel::new();
        let id = m.add_group();
        m.add_tags(id, vec!["x".into()]);
        assert!(m.begin_start(id).is_some());
        m.mark_started(id, running(id), 1);
        m.set_error(id, Some("boom".into()));
        m.clear_running();
        let g = m.get(id).expect("group");
        assert!(!g.is_running());
        assert_eq!(g.error, None);
        assert_eq!(g.tag_ids, vec!["x".to_string()]);
    }
}
