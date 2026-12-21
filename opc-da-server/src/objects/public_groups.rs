//! public group 注册表（进程级）。
//!
//! ## 为什么是进程级
//!
//! DCOM 可能为每个 client 激活独立的 `ServerObj`（`REGCLS_MULTIPLEUSE` 下每次
//! `CreateInstance` 一个实例）。public group 的价值恰恰是**跨 client 共享**，所以注册表
//! 必须活在单个 `ServerObj` 之外。
//!
//! ## 所有权与生命周期（无环）
//!
//! - 注册表持有 group 的 `IUnknown`（AddRef）。**由创建方 `ServerObj` 登记**
//!   （`AddGroup`）**与注销**（`RemoveGroup` / `ServerObj::Drop`）。
//! - `GroupObj` 不知道自己被登记：`MoveToPublic` 只用自身的 `sched_key` 翻转 public 标志。
//!   因此 group ↔ registry ↔ server 之间不存在强引用环，也不需要 group 反向持有 server。
//! - 注销后若仍有 client 持有该 group 接口，group 对象继续存活（COM 引用计数），但按名字
//!   查找不再命中——这符合"public group 的可见性随创建方注销而结束"的语义。
//!
//! ## 键的选择
//!
//! 用 `GroupObj` 的 `sched_key`（进程内全局自增）作主键：`hServerGroup` 跨 `ServerObj`
//! 重复（每个 client 从 1 起分配），不能作主键；group 名字在 OPC 里只要求 server 内唯一，
//! 也不适合跨实例做主键。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use windows::core::IUnknown;

/// 跨线程共享的 `IUnknown`。
///
/// windows-rs 的接口类型默认 `!Send + !Sync`（裸指针）。本 server 全部 COM 对象在 MTA 下
/// 创建（`CoIncrementMTAUsage`），`AddRef`/`Release`/`QueryInterface` 本身线程安全；registry
/// 只在锁内访问这个句柄。用 newtype 把这条不变量**限定在本模块**，不污染全局。
struct SharedUnknown(IUnknown);

// SAFETY: 见上——MTA 下的接口指针可跨线程使用；且本模块只在 `REGISTRY` 锁内触碰它。
// clippy 的 `non_send_fields_in_send_ty` 针对"字段类型本身 !Send"——这里是有意的：
// windows-rs 接口类型都是裸指针，MTA 下跨线程调用由 COM 契约保证。
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for SharedUnknown {}
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Sync for SharedUnknown {}

/// 一条已登记的 group。
struct Entry {
    /// group 名（`GetPublicGroupByName` 按此匹配）。
    name: String,
    /// 是否已被 `IOPCPublicGroupStateMgt::MoveToPublic` 转为 public。
    public: bool,
    /// group 的 `IUnknown`（registry 持有的 AddRef）。
    unk: SharedUnknown,
}

/// 注册表（`sched_key → Entry`）。`OnceLock` 因 `HashMap::new` 非 const。
static REGISTRY: OnceLock<Mutex<HashMap<u32, Entry>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<u32, Entry>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 登记一个 group（`AddGroup` 调；此时它还是 private）。
pub fn register(sched_key: u32, name: String, unk: IUnknown) {
    locked(registry()).insert(
        sched_key,
        Entry {
            name,
            public: false,
            unk: SharedUnknown(unk),
        },
    );
}

/// 注销（`RemoveGroup` / `ServerObj::Drop` 调；幂等）。
pub fn unregister(sched_key: u32) {
    locked(registry()).remove(&sched_key);
}

/// 把 group 标为 public（`IOPCPublicGroupStateMgt::MoveToPublic` 调）。
///
/// 返回 `false` 表示该 group 未登记（例如 `CloneGroup` 的产物——它不经过 `AddGroup`）
/// **或**已有另一个 public group 使用同名（public 名字必须唯一，否则按名查找不确定）。
pub fn make_public(sched_key: u32) -> bool {
    let mut reg = locked(registry());
    let Some(name) = reg.get(&sched_key).map(|e| e.name.clone()) else {
        return false;
    };
    if reg
        .iter()
        .any(|(k, e)| *k != sched_key && e.public && e.name == name)
    {
        return false;
    }
    if let Some(entry) = reg.get_mut(&sched_key) {
        entry.public = true;
        true
    } else {
        false
    }
}

/// 是否已有**其它** public group 占用 `name`（`SetName` / `MoveToPublic` 的唯一性检查用）。
pub fn name_taken_by_other(sched_key: u32, name: &str) -> bool {
    locked(registry())
        .iter()
        .any(|(k, e)| *k != sched_key && e.public && e.name == name)
}

/// 改名（`IOPCGroupStateMgt::SetName` 调）：同步注册表里的名字；未登记则 no-op。
///
/// 调用方（`SetName`）已用 [`name_taken_by_other`] 拒绝与其它 public group 重名，
/// 因此这里直接更新即可。
pub fn rename(sched_key: u32, new_name: &str) {
    if let Some(entry) = locked(registry()).get_mut(&sched_key) {
        entry.name = new_name.to_string();
    }
}

/// group 当前是否为 public（`GetState` 用；未登记视为 private）。
pub fn is_public(sched_key: u32) -> bool {
    locked(registry()).get(&sched_key).is_some_and(|e| e.public)
}

/// 按名字取 public group 的接口（返回独立 AddRef 的 `IUnknown`）。
///
/// 只命中已 `MoveToPublic` 的条目；private group 即使同名也不返回。
pub fn lookup_public(name: &str) -> Option<IUnknown> {
    locked(registry())
        .values()
        .find(|e| e.public && e.name == name)
        .map(|e| e.unk.0.clone())
}

/// 当前全部 public group 的名字（`CreateGroupEnumerator` 的 public/all scope 用）。
pub fn public_names() -> Vec<String> {
    locked(registry())
        .values()
        .filter(|e| e.public)
        .map(|e| e.name.clone())
        .collect()
}

/// 按 `sched_key` 移除 public 登记（`IOPCServerPublicGroups::RemovePublicGroup` 用）。
///
/// 调用方先用本 server 的 `handle → sched_key` 表定位（`hServerGroup` 跨 `ServerObj` 会重复，
/// 不能直接按 handle 在进程级注册表匹配，否则会删到别的 client 的 public group）。
/// 仅移除 registry 中的登记（public 可见性结束）；group 对象本身仍由持有它的 client 与
/// 创建方 `ServerObj` 的引用维持。返回是否命中（未登记或不是 public → `false`）。
pub fn remove_public(sched_key: u32) -> bool {
    let mut reg = locked(registry());
    if reg.get(&sched_key).is_some_and(|e| e.public) {
        reg.remove(&sched_key);
        true
    } else {
        false
    }
}
