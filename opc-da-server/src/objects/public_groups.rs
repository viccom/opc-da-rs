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
    /// client 可见的 server group handle（`RemovePublicGroup` 用）。
    h_server_group: u32,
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
pub fn register(sched_key: u32, name: String, h_server_group: u32, unk: IUnknown) {
    locked(registry()).insert(
        sched_key,
        Entry {
            name,
            h_server_group,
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
/// 返回 `false` 表示该 group 未登记（例如 `CloneGroup` 的产物——它不经过 `AddGroup`）。
pub fn make_public(sched_key: u32) -> bool {
    match locked(registry()).get_mut(&sched_key) {
        Some(entry) => {
            entry.public = true;
            true
        }
        None => false,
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

/// 按 handle 移除 public group 登记（`IOPCServerPublicGroups::RemovePublicGroup` 用）。
///
/// 仅移除 registry 中的登记（public 可见性结束）；group 对象本身仍由持有它的 client 与
/// 创建方 `ServerObj` 的引用维持。返回是否命中。
pub fn remove_public_by_handle(h_server_group: u32) -> bool {
    let mut reg = locked(registry());
    let Some(key) = reg
        .iter()
        .find(|(_, e)| e.public && e.h_server_group == h_server_group)
        .map(|(k, _)| *k)
    else {
        return false;
    };
    reg.remove(&key);
    true
}
