//! Group 对象。
//!
//! [`GroupObj`] 实现 `IOPCItemMgt` + `IOPCItemMgt::CreateEnumerator` + `IOPCSyncIO` +
//! `IOPCSyncIO2` + `IOPCGroupStateMgt` + `IOPCGroupStateMgt2` + `IOPCAsyncIO2` +
//! `IConnectionPointContainer`（`FindConnectionPoint` / `EnumConnectionPoints`）。
//! 订阅推送由全局 `scheduler` 周期调 `publisher::push_data_change` → `OnDataChange`
//!（`GroupObj::new` 注册 job 到调度器）。
//! `IOPCItemMgt`：`AddItems` / `ValidateItems` / `RemoveItems` / `SetActiveState` /
//! `SetClientHandles` / `SetDatatypes` / `CreateEnumerator`，负责 item 注册表
//!（[`GroupInner`]）、DataSource 元数据与 COM 内存管理。
//! `IOPCSyncIO`：`Read`（DataSource::read → OPCITEMSTATE[]{hClient,ft,quality,vDataValue}）
//! 与 `Write`（VARIANT → DataSource::write）；未知 handle 返回 `OPC_E_INVALIDHANDLE`。
//! `IOPCGroupStateMgt`：`GetState`（读 group state + name wide）/ `SetState`（null=不改；
//! 改 `update_rate` 会同步重新注册调度桶）/ `SetName` / `CloneGroup`。
//! `IOPCGroupStateMgt2`：`SetKeepAlive` / `GetKeepAlive`（keep-alive 间隔，0 = 禁用）；
//! 调度器在无变化帧时按该间隔补发 `dwcount=0` 的 `OnDataChange`（client 链路存活判定）。
//! `IOPCSyncIO2`：`ReadMaxAge`（3 并行数组 + errors）与 `WriteVQT`（值 + 可选
//! quality/timestamp，经 `DataSource::write_vqt`）。
//! `IOPCAsyncIO2`：`Read` / `Write` / `Refresh2` / `Cancel2` / `SetEnable` / `GetEnable`。
//! `IOPCAsyncIO3`：`ReadMaxAge` / `WriteVQT` / `RefreshMaxAge`（无缓存数据源下等价
//! AsyncIO2 的对应方法）。
//! `IOPCItemDeadbandMgt`：per-item deadband（覆盖 group 百分比，调度器推送过滤时生效）。
//! `IOPCItemSamplingMgt`：per-item 采样率（调度器跳过未到期 tick）与缓冲开关（仅保存/回读）。
//!
//! 组级 `active=false` 或 `SetEnable(FALSE)` 时调度器不推送、`Refresh2` 返回 `E_FAIL`
//!（OPC DA 规范：非活动组 / 回调关闭时不产生 data-change 回调）。

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, FILETIME, S_OK,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree, CoUninitialize,
    IConnectionPoint, IConnectionPointContainer, IConnectionPointContainer_Impl,
    IEnumConnectionPoints,
};
use windows::Win32::System::Variant::{VARENUM, VARIANT};
use windows::core::{
    BOOL, Error, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Result, implement,
};

use opc_da_client::bindings::da::{
    IEnumOPCItemAttributes, IOPCAsyncIO2, IOPCAsyncIO2_Impl, IOPCAsyncIO3, IOPCAsyncIO3_Impl,
    IOPCDataCallback, IOPCGroupStateMgt, IOPCGroupStateMgt_Impl, IOPCGroupStateMgt2,
    IOPCGroupStateMgt2_Impl, IOPCItemDeadbandMgt, IOPCItemDeadbandMgt_Impl, IOPCItemMgt,
    IOPCItemMgt_Impl, IOPCItemSamplingMgt, IOPCItemSamplingMgt_Impl, IOPCPublicGroupStateMgt,
    IOPCPublicGroupStateMgt_Impl, IOPCSyncIO, IOPCSyncIO_Impl, IOPCSyncIO2, IOPCSyncIO2_Impl,
    OPC_DS_DEVICE, OPC_QUALITY_BAD, tagOPCDATASOURCE, tagOPCITEMDEF, tagOPCITEMRESULT,
    tagOPCITEMSTATE, tagOPCITEMVQT,
};

use crate::data_source::DataSource;
use crate::objects::enumerators::{
    ConnectionPointEnum, ItemAttributesEnum, ItemAttributesSnapshot,
};
use crate::objects::{ConnectionPoint, ConnectionPointContainerHandle};

/// OPC item 访问权限掩码（OPC DA 规范 §2.3）。
const OPC_READABLE: u32 = 0x1;
const OPC_WRITEABLE: u32 = 0x2;

/// 服务端最小更新周期（ms）。`AddGroup` 与 `SetState` 都按此下限修订请求值。
pub const MIN_UPDATE_RATE_MS: u32 = 100;

/// group 级 deadband 百分比规整：钳到 `[0, 100]`；NaN 视为非法（返回 `None`）。
pub fn clamp_deadband_pct(pct: f32) -> Option<f32> {
    (!pct.is_nan()).then(|| pct.clamp(0.0, 100.0))
}

/// AsyncIO2 事务表条目：`(cancel_id, items 快照)`。
type AsyncTxn = (u32, Vec<(u32, Arc<str>)>);
/// AsyncIO2 事务表：`client dwTransactionID → AsyncTxn`。
type AsyncTxnTable = Arc<Mutex<HashMap<u32, AsyncTxn>>>;

/// AsyncIO2 写事务的待回调结果。
///
/// 写本身在 `IOPCAsyncIO2::Write` 内同步完成（数据源是内存实现，写很快），事务只负责
/// "回调是否发得出去"（`Cancel2` 可抢走它来抑制回调）。因此不需要跨线程持有 `VARIANT`
/// ——避免 `VARIANT` 浅拷贝/双重释放的风险。
struct PendingWrite {
    cancel_id: u32,
    hclients: Vec<u32>,
    errors: Vec<HRESULT>,
}

/// 写事务表：`client dwTransactionID → PendingWrite`。
type PendingWriteTable = Arc<Mutex<HashMap<u32, PendingWrite>>>;

/// `CloneGroup` 产物登记到创建方 `ServerObj` 的信息。
///
/// `GroupObj` 不持有 server 的强引用（避免环）；创建方在 `AddGroup` 时注入一个注册回调，
/// `CloneGroup` 完成 QI 后把 clone 交给回调，使其进入 server 的 group 表（可枚举/按名查找/
/// RemoveGroup/计入 GetStatus）。
pub struct ClonedGroupRegistration {
    pub name: String,
    pub h_server_group: u32,
    pub sched_key: u32,
    pub inner: Arc<Mutex<GroupInner>>,
    pub unk: IUnknown,
}

/// clone 注册回调（创建方 `ServerObj` 注入；无回调时 clone 保持独立/不可 server 管理）。
pub type CloneRegistrar = Arc<dyn Fn(ClonedGroupRegistration) + Send + Sync>;

/// 异步操作进行中（`AsyncIO2::Read` 的 `ppErrors` 填此值）。windows-rs 未导出，按标准值定义。
#[allow(clippy::cast_possible_wrap)] // HRESULT 失败码用负 i32 表示（COM 约定）
const E_PENDING: HRESULT = HRESULT(0x8000_000Au32 as i32);

/// 取锁；mutex poison 时返回 guard（不 panic）。poison 表示持锁线程曾 panic；本模块锁内
/// 不执行会 panic 的操作，故继续而非传播 panic（遵循 CLAUDE.md "禁止 panic"）。
fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 读 `PWSTR`（0 结尾 UTF-16）→ `String`。null 指针返回空串。
pub fn pwstr_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let ptr = p.as_ptr();
    // SAFETY: 调用方保证 p 指向 0 结尾 UTF-16 串；循环到 null 终止，len 不越界。
    unsafe {
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(core::slice::from_raw_parts(ptr, len))
    }
}

/// 已注册 item 的服务端记录。
pub struct ItemEntry {
    /// item 全路径 id（`Arc<str>` clone 廉价——snapshot/推送路径避免 String clone，P3.1）。
    pub item_id: Arc<str>,
    pub h_client: u32,
    pub active: bool,
    #[allow(dead_code)] // 规范类型记录；当前 read 经 DataSource 按 item_id，未直接读此字段
    data_type: VARENUM,
    /// 上次推送状态（deadband 用，P1）。`None` = 未推过（首次必推）。
    pub last_pushed: Option<crate::data_source::PushState>,
    /// per-item deadband 百分比（`IOPCItemDeadbandMgt`）。`None` = 沿用 group 的
    /// `percent_deadband`；`Some` 时覆盖之（调度器推送过滤用）。
    pub deadband: Option<f32>,
    /// per-item 采样率（ms，`IOPCItemSamplingMgt`）。`None` = 每个 group tick 都评估；
    /// `Some` 时调度器按该间隔跳过未到期的 tick。
    pub sampling_rate_ms: Option<u32>,
    /// 上次评估时刻（per-item 采样率判期用；`None` = 从未评估 → 立即到期）。
    pub last_eval: Option<std::time::Instant>,
    /// per-item 缓冲开关（`IOPCItemSamplingMgt`）。语义占位：本 server 无独立 item 缓冲，
    /// 仅如实保存/回读客户端设置。
    pub buffer_enabled: bool,
}

/// Group 的可变状态（item 注册表 + handle 分配器 + group state）。`Mutex` 守护，跨 COM 调用线程。
pub struct GroupInner {
    pub items: HashMap<u32, ItemEntry>,
    next_handle: u32,
    // —— IOPCGroupStateMgt 状态（GetState/SetState/SetName 读写）——
    update_rate: u32,
    active: bool,
    name: String,
    time_bias: i32,
    pub percent_deadband: f32,
    locale: u32,
    pub h_client_group: u32,
    h_server_group: u32,
    /// keep-alive 间隔（ms，`IOPCGroupStateMgt2::SetKeepAlive` 设；0 = 禁用）。调度器在
    /// 无变化帧时按该间隔补发 `dwcount=0` 的 `OnDataChange`。
    keep_alive: u32,
    /// 回调总开关（`IOPCAsyncIO2::SetEnable`）。`false` 时暂停周期推送、`Refresh2` 失败、
    /// 异步读/写不再回调（事务仍被消费，只是不发通知）。
    enabled: bool,
}

impl GroupInner {
    /// 分配下一个未用的 server handle（0 永不返回——0 = 无效）。
    fn alloc_handle(&mut self) -> u32 {
        loop {
            let h = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1);
            if h != 0 && !self.items.contains_key(&h) {
                return h;
            }
        }
    }

    /// `Refresh2` 用：快照 active items 的 `(h_client_group, [(h_client, item_id)])`。
    /// 与 `snapshot_for_publish` 区别：只含 `active` 的 item（OPC DA 规范：Refresh 只推 active）。
    pub fn snapshot_active_for_publish(&self) -> (u32, Vec<(u32, Arc<str>)>) {
        let frames = self
            .items
            .values()
            .filter(|e| e.active)
            .map(|e| (e.h_client, Arc::clone(&e.item_id)))
            .collect();
        (self.h_client_group, frames)
    }

    /// 组是否 active。`false` = 调度器不推送、`Refresh2` 返回 `E_FAIL`（OPC DA 规范）。
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// keep-alive 间隔（ms，0 = 禁用）。
    pub fn keep_alive_ms(&self) -> u32 {
        self.keep_alive
    }

    /// 回调总开关是否打开（`IOPCAsyncIO2::SetEnable`）。`false` → 不推送、不回调。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 当前 group 名（`SetName` 可改；`ServerObj` 按名字查找时实时读取）。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 当前更新周期（ms；`ServerObj::GetStatus` 估算带宽用）。
    pub fn update_rate_ms(&self) -> u32 {
        self.update_rate
    }
}

/// scheduler GroupKey 分配器（进程内全局自增）。`h_server_group` 是 client 分配的句柄，
/// 跨 ServerObj 必然重复（每个 client 的 ServerObj 都从 1 起分配）——直接作 GroupKey 会
/// 让多 client 时 `unregister` 误删他人 job（现场：PsOPCClient 断开后另一 client 周期
/// 推送停止、手动刷新正常）。GroupKey 只需进程内唯一标识 job，故用自增计数。
static NEXT_SCHED_KEY: AtomicU32 = AtomicU32::new(1);

/// `CloneGroup` 产出的新 group 的 `hServerGroup` 分配器（从 `0x8000_0000` 起，避开
/// `ServerObj` 从 1 起的 handle 序列）。
static NEXT_CLONE_HANDLE: AtomicU32 = AtomicU32::new(0x8000_0000);

/// `CloneGroup` 的 item 快照（含 per-item deadband）。
struct ClonedItem {
    item_id: Arc<str>,
    h_client: u32,
    active: bool,
    data_type: VARENUM,
    last_pushed: Option<crate::data_source::PushState>,
    deadband: Option<f32>,
    sampling_rate_ms: Option<u32>,
    last_eval: Option<std::time::Instant>,
    buffer_enabled: bool,
}

/// OPC DA Group COM 对象。
///
/// 持有 item 注册表（`inner`）+ 数据源引用（`data_source`，`AddItems` 查 meta / 后续
/// `Read`/`Write` 取值）+ 订阅连接点（`data_cp`，client `Advise` `IOPCDataCallback`）。
#[implement(
    IOPCItemMgt,
    IOPCGroupStateMgt,
    IOPCGroupStateMgt2,
    IOPCPublicGroupStateMgt,
    IOPCSyncIO,
    IOPCSyncIO2,
    IOPCItemDeadbandMgt,
    IOPCItemSamplingMgt,
    IOPCAsyncIO2,
    IOPCAsyncIO3,
    IConnectionPointContainer
)]
pub struct GroupObj {
    inner: Arc<Mutex<GroupInner>>,
    data_source: Arc<dyn DataSource>,
    /// 订阅 sink 连接点（`IConnectionPoint` 接口，指向 `ConnectionPoint<IOPCDataCallback>`
    /// COM 对象，refcount 由 COM 自管）。`FindConnectionPoint(IOPCDataCallback)` 返回它的
    /// clone（AddRef）。
    pub(crate) data_cp: IConnectionPoint,
    /// `data_cp` 的 container 弱引用槽（构造后回填，供 `GetConnectionPointContainer` 反向查询）。
    data_cp_container: ConnectionPointContainerHandle,
    /// 订阅表共享句柄（`data_cp` 内部 sinks 的 `Arc`，`cookie → GIT cookie`）。`Refresh2` /
    /// scheduler 推送经 `publisher::typed_sinks` → GIT 取 proxy 调 `OnDataChange`——免 STA
    /// client sink 跨线程 `RPC_E_WRONG_THREAD`（0x8001010E）。
    data_sinks: Arc<Mutex<HashMap<u32, u32>>>,
    /// `IOPCAsyncIO2` 事务表：`client dwTransactionID → (cancel_id, items 快照)`。
    /// `AsyncIO2::Read` 存、后台 worker 完成时删、`Cancel2` 取消时删（幂等）。`Arc`
    /// 共享给 worker 线程（完成后清理自身事务）。
    txns: AsyncTxnTable,
    /// `IOPCAsyncIO2::Write` 的待回调表（写已同步完成，只剩 `OnWriteComplete` 未发）。
    pending_writes: PendingWriteTable,
    /// `IOPCAsyncIO2` 事务 CancelID 分配器（从 1 起，0 = 无效）。
    next_cancel_id: AtomicU32,
    /// scheduler GroupKey（[`NEXT_SCHED_KEY`] 分配，进程内唯一）。不能复用 client 的
    /// `h_server_group`——跨 ServerObj 重复，注销时误删他人 job。
    sched_key: u32,
    /// clone 注册回调（`AddGroup` 由创建方注入；测试直接构造时为空）。
    clone_registrar: Option<CloneRegistrar>,
}

impl GroupObj {
    /// 新建 Group（空 item 注册表 + 初始 group state，绑定 DataSource）。
    ///
    /// group state 由 `IOPCServer::AddGroup` 的参数初始化（name/active/update_rate/
    /// time_bias/percent_deadband/locale/h_client/h_server）；后续 `IOPCGroupStateMgt`
    /// 的 `GetState`/`SetState`/`SetName` 读写。
    #[allow(clippy::too_many_arguments)] // COM AddGroup 参数集，作 group state 初值
    pub(crate) fn new(
        data_source: Arc<dyn DataSource>,
        name: String,
        active: bool,
        update_rate: u32,
        time_bias: i32,
        percent_deadband: f32,
        locale: u32,
        h_client_group: u32,
        h_server_group: u32,
    ) -> Self {
        let inner = Arc::new(Mutex::new(GroupInner {
            items: HashMap::new(),
            next_handle: 1,
            update_rate,
            active,
            name,
            time_bias,
            percent_deadband,
            locale,
            h_client_group,
            h_server_group,
            keep_alive: 0,
            enabled: true,
        }));
        // sinks_arc 共享给 scheduler（推送免 QI 取 sink 快照，见 publisher::typed_sinks）。
        let cp = ConnectionPoint::<IOPCDataCallback>::new();
        let data_sinks = cp.sinks_arc();
        let data_cp_container = cp.container_handle();
        let data_cp: IConnectionPoint = cp.into();
        // 注册全局推送调度器（替代旧 per-group spawn；Scheduler 未 init 时 global() 返
        // None 跳过——兼容单测）。GroupKey 用全局唯一 sched_key——h_server_group 跨
        // ServerObj 重复（各 client 从 1 起分配），直接作 key 会 unregister 误删他人 job。
        let sched_key = NEXT_SCHED_KEY.fetch_add(1, Ordering::Relaxed);
        if let Some(sched) = crate::objects::scheduler::global() {
            sched.register(
                sched_key,
                Arc::clone(&inner),
                data_source.clone(),
                data_sinks.clone(),
                update_rate,
            );
        }
        Self {
            inner,
            data_source,
            data_cp,
            data_cp_container,
            data_sinks,
            txns: Arc::new(Mutex::new(HashMap::new())),
            pending_writes: Arc::new(Mutex::new(HashMap::new())),
            next_cancel_id: AtomicU32::new(1),
            sched_key,
            clone_registrar: None,
        }
    }

    /// 注入 clone 注册回调（`ServerObj::AddGroup` 调；测试直接构造时无需）。
    pub(crate) fn set_clone_registrar(&mut self, registrar: CloneRegistrar) {
        self.clone_registrar = Some(registrar);
    }

    /// 把新的 `update_rate` 同步给调度器（`SetState` 改周期时调）。
    ///
    /// 只改 `GroupInner::update_rate` 不会影响已注册的调度桶——推送仍按旧周期跑
    /// （旧实现的缺陷）。调度器未 init（单测环境）时 no-op。
    fn apply_update_rate(&self, rate_ms: u32) {
        if let Some(sched) = crate::objects::scheduler::global() {
            sched.set_rate(self.sched_key, rate_ms);
        }
    }

    /// 本 group 的进程内唯一键（public group 注册表主键；`ServerObj::AddGroup` 登记用）。
    pub(crate) fn sched_key(&self) -> u32 {
        self.sched_key
    }

    /// 共享的内部状态句柄（`ServerObj` 用于按实时名字查找与带宽估算）。
    pub(crate) fn inner_arc(&self) -> Arc<Mutex<GroupInner>> {
        Arc::clone(&self.inner)
    }

    /// `data_cp` 的 container 弱引用槽句柄（`AddGroup`/`CloneGroup` 在 group 转成
    /// `IConnectionPointContainer` 后回填）。
    pub(crate) fn data_cp_container_handle(&self) -> ConnectionPointContainerHandle {
        self.data_cp_container.clone()
    }

    /// 异步写公共尾部（`IOPCAsyncIO2::Write` 与 `IOPCAsyncIO3::WriteVQT` 共用）。
    ///
    /// 写本身已由调用方同步完成（内存数据源写很快）；这里只负责：`ppErrors` 全填
    /// `E_PENDING`、分配 cancel id、登记待回调事务、起投递线程。`Cancel2` 可抢走事务从而
    /// 抑制 `OnWriteComplete`。
    fn finish_async_write(
        &self,
        hclients: Vec<u32>,
        errors: Vec<HRESULT>,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) {
        for i in 0..hclients.len() {
            // SAFETY: pperrors 含 hclients.len() 个槽（调用方按 COM 契约分配）；异步语义：
            // 完成结果随后经回调送达。
            unsafe {
                *(*pperrors).add(i) = E_PENDING;
            }
        }
        let cancel_id = self.next_cancel_id.fetch_add(1, Ordering::Relaxed);
        // SAFETY: pdwcancelid 非空（调用方保证）。
        unsafe { *pdwcancelid = cancel_id };
        locked(&self.pending_writes).insert(
            dwtransactionid,
            PendingWrite {
                cancel_id,
                hclients,
                errors,
            },
        );
        let h_group = locked(&self.inner).h_client_group;
        async_write_complete_worker(
            Arc::clone(&self.data_sinks),
            Arc::clone(&self.pending_writes),
            Arc::clone(&self.inner),
            h_group,
            dwtransactionid,
            cancel_id,
        );
    }
}

/// GroupObj 释放时：从调度器注销推送任务 + 兜底撤销残留 GIT cookie（幂等；Scheduler/GIT
/// 未 init 时跳过）。
impl Drop for GroupObj {
    fn drop(&mut self) {
        if let Some(sched) = crate::objects::scheduler::global() {
            sched.unregister(self.sched_key);
        }
        // 兜底撤销残留 GIT cookie：正常 Unadvise 已撤销并从 sinks 移除；但 client 崩溃/网络
        // 断开未 Unadvise 时，sinks 里的 git cookie 不会被撤销 → 进程生命周期内 GIT 插槽 +
        // sink/marshaling-stub 引用累积泄漏。drop 时遍历撤销剩余 cookie（worker 若正用它，
        // GetInterfaceFromGlobal 失败 → 不推送，安全降级）。
        if let Some(git) = crate::objects::connection_point::global_git() {
            let cookies: Vec<u32> = locked(&self.data_sinks).values().copied().collect();
            for c in cookies {
                // SAFETY: git 是进程级 GIT（free-threaded）；c 是经同一 GIT 注册的有效 cookie。
                let _ = unsafe { git.RevokeInterfaceFromGlobal(c) };
            }
        }
    }
}

/// 读 frames 的全部 item → 4 并行数组（`Refresh2` 全推用，绕过 deadband）。
fn read_frames(
    frames: &[(u32, Arc<str>)],
    data_source: &dyn DataSource,
) -> (Vec<u32>, Vec<VARIANT>, Vec<u16>, Vec<FILETIME>) {
    let mut hclients = Vec::with_capacity(frames.len());
    let mut values = Vec::with_capacity(frames.len());
    let mut qualities = Vec::with_capacity(frames.len());
    let mut timestamps = Vec::with_capacity(frames.len());
    for (hc, id) in frames {
        let (v, q, ts) = data_source.read(id);
        hclients.push(*hc);
        values.push(v);
        qualities.push(q);
        timestamps.push(ts);
    }
    (hclients, values, qualities, timestamps)
}

/// `AsyncIO2::Read` 的后台 worker：抢事务所有权 → 读 → GIT 取 sink → `OnReadComplete`。
///
/// 独立线程（`DataSource::read` 纯计算无 IO，读很快；client 不会高频调 AsyncRead）。线程入
/// MTA 以便调 GIT / sink proxy（free-threaded）。
///
/// **所有权竞争**（修事务竞态）：单次锁内原子 `remove(dwtransactionid)` + `cancel_id` 校验
/// 抢所有权。抢到 = 此事务归本 worker 完成（回调 `OnReadComplete`）；抢不到（`Cancel2` 已
/// 删 / client 复用 `txn_id` 被新 `Read` 覆盖）则不回调。`HashMap::remove` 对同一 key 只有
/// 一个调用返回 `Some`，与 `Cancel2` 的 remove 天然互斥——消除旧实现两个竞态：(1) 旧 check
/// -then-remove 两步，client 复用 `txn_id` 时误删新事务致其永远收不到回调；(2) alive 检查
/// 后 `Cancel2` 删除，worker 与 Cancel2 都回调的双重通知。
fn async_read_worker(
    data_source: Arc<dyn DataSource>,
    data_sinks: Arc<Mutex<HashMap<u32, u32>>>,
    txns: AsyncTxnTable,
    inner: Arc<Mutex<GroupInner>>,
    h_group: u32,
    dwtransactionid: u32,
    cancel_id: u32,
) {
    thread::spawn(move || {
        // SAFETY: 线程入 MTA（GIT / sink proxy 调用需 COM 线程上下文）；失败忽略（GIT 仍可调用）。
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // 单次锁内 remove 抢所有权（校验 cancel_id）。owned 含 frames（txn 表存的快照）。
        let owned = locked(&txns)
            .remove(&dwtransactionid)
            .filter(|(cid, _)| *cid == cancel_id);
        if let Some((_, frames)) = owned {
            let (hclients, values, qualities, timestamps) = read_frames(&frames, &*data_source);
            // `SetEnable(FALSE)` 期间不发异步回调（事务仍被消费，避免堆积）。
            let enabled = locked(&inner).is_enabled();
            let sinks = crate::objects::publisher::typed_sinks(&data_sinks);
            if enabled && !sinks.is_empty() {
                crate::objects::publisher::push_read_complete(
                    &sinks,
                    h_group,
                    dwtransactionid,
                    &hclients,
                    &values,
                    &qualities,
                    &timestamps,
                );
            }
        }
        // SAFETY: 匹配 CoInitializeEx。
        unsafe { CoUninitialize() };
    });
}

/// `AsyncIO2::Refresh2` 的后台 worker：抢事务所有权 → 读全部 active items →
/// `OnDataChange(trans_id, ...)`。
///
/// 与 `async_read_worker` 同构，只是回调方法不同（Refresh 走 `OnDataChange`）。`Cancel2`
/// 先抢到事务则不再投递回调（改发 `OnCancelComplete`）。
fn async_refresh_worker(
    data_source: Arc<dyn DataSource>,
    data_sinks: Arc<Mutex<HashMap<u32, u32>>>,
    txns: AsyncTxnTable,
    inner: Arc<Mutex<GroupInner>>,
    h_group: u32,
    dwtransactionid: u32,
    cancel_id: u32,
) {
    thread::spawn(move || {
        // SAFETY: 线程入 MTA（GIT / sink proxy 调用需 COM 线程上下文）；失败忽略。
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let owned = locked(&txns)
            .remove(&dwtransactionid)
            .filter(|(cid, _)| *cid == cancel_id);
        if let Some((_, frames)) = owned {
            let (hclients, values, qualities, timestamps) = read_frames(&frames, &*data_source);
            let enabled = locked(&inner).is_enabled();
            let sinks = crate::objects::publisher::typed_sinks(&data_sinks);
            if enabled && !sinks.is_empty() {
                crate::objects::publisher::push_data_change(
                    &sinks,
                    h_group,
                    &hclients,
                    &values,
                    &qualities,
                    &timestamps,
                    dwtransactionid,
                );
            }
        }
        // SAFETY: 匹配 CoInitializeEx。
        unsafe { CoUninitialize() };
    });
}

/// `AsyncIO2::Write` 的回调投递线程：抢写事务所有权 → `OnWriteComplete`。
///
/// 写本身已在 `Write` 调用内同步完成，本线程只负责投递回调；`Cancel2` 先抢到事务则不发。
fn async_write_complete_worker(
    data_sinks: Arc<Mutex<HashMap<u32, u32>>>,
    pending_writes: PendingWriteTable,
    inner: Arc<Mutex<GroupInner>>,
    h_group: u32,
    dwtransactionid: u32,
    cancel_id: u32,
) {
    thread::spawn(move || {
        // SAFETY: 线程入 MTA（GIT / sink proxy 调用需 COM 线程上下文）；失败忽略。
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let owned = locked(&pending_writes)
            .remove(&dwtransactionid)
            .filter(|p| p.cancel_id == cancel_id);
        if let Some(p) = owned {
            let enabled = locked(&inner).is_enabled();
            let sinks = crate::objects::publisher::typed_sinks(&data_sinks);
            if enabled && !sinks.is_empty() {
                crate::objects::publisher::push_write_complete(
                    &sinks,
                    h_group,
                    dwtransactionid,
                    &p.hclients,
                    &p.errors,
                );
            }
        }
        // SAFETY: 匹配 CoInitializeEx。
        unsafe { CoUninitialize() };
    });
}

/// `AddItems` / `ValidateItems` 公共前置：校验指针 + 分配 `OPCITEMRESULT[]` 与 `HRESULT[]`
///（`CoTaskMemAlloc`，所有权交 client）。返回元素数 `n`。
fn prealloc_item_results(
    dwcount: u32,
    pitemarray: *const tagOPCITEMDEF,
    poutresults: *mut *mut tagOPCITEMRESULT,
    pperrors: *mut *mut HRESULT,
) -> Result<usize> {
    // dwcount==0：空操作成功——写 out=null 再返回 S_OK。部分 client（Prosys 等）会发
    // 0-item 请求做连接握手，且失败时仍读 out；若此处不写 out 返回 E_POINTER，client 读
    // 到未初始化垃圾指针 → 进程内 access violation。
    if dwcount == 0 {
        if !poutresults.is_null() {
            // SAFETY: 调用方提供的 out 指针；写 null 表示无结果数组（空操作）。
            unsafe { *poutresults = core::ptr::null_mut() };
        }
        if !pperrors.is_null() {
            // SAFETY: 同上。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Ok(0);
    }
    if pitemarray.is_null() || poutresults.is_null() || pperrors.is_null() {
        // E_POINTER 路径也把 out 置 null：client 若不查 HRESULT 直接读 out，至少拿到 null
        // 而非栈垃圾（避免访问非法地址）。
        if !poutresults.is_null() {
            // SAFETY: 同上。
            unsafe { *poutresults = core::ptr::null_mut() };
        }
        if !pperrors.is_null() {
            // SAFETY: 同上。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Err(Error::from(E_POINTER));
    }
    let n = dwcount as usize;
    // SAFETY: CoTaskMemAlloc 分配 size_of* n 字节；失败返回 null。checked_mul 防 32 位 wrapping
    // 溢出（client 可控 dwcount → size_of*n 在 u32 域可能 wrap 成小值 → 越界写堆破坏）。
    let results_ptr = unsafe {
        CoTaskMemAlloc(
            size_of::<tagOPCITEMRESULT>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
    }
    .cast::<tagOPCITEMRESULT>();
    let errors_ptr = unsafe {
        CoTaskMemAlloc(
            size_of::<HRESULT>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
    }
    .cast::<HRESULT>();
    if results_ptr.is_null() || errors_ptr.is_null() {
        // SAFETY: 已分配的那个释放（可能 null，CoTaskMemFree 容忍 null）。
        unsafe {
            CoTaskMemFree(Some(results_ptr.cast()));
            CoTaskMemFree(Some(errors_ptr.cast()));
        }
        return Err(Error::from(E_OUTOFMEMORY));
    }
    // SAFETY: 调用方提供的 out 指针，写入分配的数组基址。
    unsafe {
        *poutresults = results_ptr;
        *pperrors = errors_ptr;
    }
    Ok(n)
}

/// 校验 `dwcount > 0` 时必需的额外 in 指针；失败时把 `*pperrors` 置 null（防 client 读垃圾）
/// 并直接返回 `E_POINTER`——必须在 `prealloc_errors` **之前**调用，否则已分配的数组会泄漏。
fn require_in_ptr<T>(dwcount: u32, ptr: *const T, pperrors: *mut *mut HRESULT) -> Result<()> {
    if dwcount > 0 && ptr.is_null() {
        if !pperrors.is_null() {
            // SAFETY: 调用方 out 指针（非 null）。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Err(Error::from(E_POINTER));
    }
    Ok(())
}

/// `RemoveItems` / `SetActiveState` / `SetClientHandles` 公共前置：校验 + 分配 `HRESULT[]`。
fn prealloc_errors(
    dwcount: u32,
    phserver: *const u32,
    pperrors: *mut *mut HRESULT,
) -> Result<usize> {
    // dwcount==0：空操作成功（同 `prealloc_item_results`——写 null + S_OK，防 client 读垃圾 out）。
    if dwcount == 0 {
        if !pperrors.is_null() {
            // SAFETY: 调用方提供的 out 指针；写 null 表示无错误数组（空操作）。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Ok(0);
    }
    if phserver.is_null() || pperrors.is_null() {
        if !pperrors.is_null() {
            // SAFETY: 同上；失败路径也置 null，防 client 读未初始化 out。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Err(Error::from(E_POINTER));
    }
    let n = dwcount as usize;
    // SAFETY: CoTaskMemAlloc 分配 size_of*n 字节。checked_mul 防 32 位溢出。
    let errors_ptr = unsafe {
        CoTaskMemAlloc(
            size_of::<HRESULT>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
    }
    .cast::<HRESULT>();
    if errors_ptr.is_null() {
        return Err(Error::from(E_OUTOFMEMORY));
    }
    // SAFETY: 调用方 out 指针。
    unsafe {
        *pperrors = errors_ptr;
    }
    Ok(n)
}

/// `IOPCSyncIO::Read` 前置：校验指针 + 分配 `OPCITEMSTATE[]` 与 `HRESULT[]`
///（`CoTaskMemAlloc`，所有权交 client）。返回元素数 `n`。
fn prealloc_item_states(
    dwcount: u32,
    phserver: *const u32,
    ppitemvalues: *mut *mut tagOPCITEMSTATE,
    pperrors: *mut *mut HRESULT,
) -> Result<usize> {
    // dwcount==0：空操作成功（同 `prealloc_item_results`——写 null + S_OK，防 client 读垃圾 out）。
    if dwcount == 0 {
        if !ppitemvalues.is_null() {
            // SAFETY: 调用方提供的 out 指针；写 null 表示无值数组（空操作）。
            unsafe { *ppitemvalues = core::ptr::null_mut() };
        }
        if !pperrors.is_null() {
            // SAFETY: 同上。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Ok(0);
    }
    if phserver.is_null() || ppitemvalues.is_null() || pperrors.is_null() {
        // E_POINTER 路径也把 out 置 null（同 `prealloc_item_results`）。
        if !ppitemvalues.is_null() {
            // SAFETY: 同上。
            unsafe { *ppitemvalues = core::ptr::null_mut() };
        }
        if !pperrors.is_null() {
            // SAFETY: 同上。
            unsafe { *pperrors = core::ptr::null_mut() };
        }
        return Err(Error::from(E_POINTER));
    }
    let n = dwcount as usize;
    // SAFETY: CoTaskMemAlloc 分配 size_of*n 字节；失败返回 null。checked_mul 防 32 位溢出。
    let values_ptr = unsafe {
        CoTaskMemAlloc(
            size_of::<tagOPCITEMSTATE>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
    }
    .cast::<tagOPCITEMSTATE>();
    let errors_ptr = unsafe {
        CoTaskMemAlloc(
            size_of::<HRESULT>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
    }
    .cast::<HRESULT>();
    if values_ptr.is_null() || errors_ptr.is_null() {
        // SAFETY: 已分配的释放（可能 null，CoTaskMemFree 容忍 null）。
        unsafe {
            CoTaskMemFree(Some(values_ptr.cast()));
            CoTaskMemFree(Some(errors_ptr.cast()));
        }
        return Err(Error::from(E_OUTOFMEMORY));
    }
    // SAFETY: 调用方提供的 out 指针，写入分配的数组基址。
    unsafe {
        *ppitemvalues = values_ptr;
        *pperrors = errors_ptr;
    }
    Ok(n)
}

/// `IOPCSyncIO2::ReadMaxAge` 前置：校验指针 + 分配 3 个并行数组（`VARIANT` / `u16` /
/// `FILETIME`）与 `HRESULT[]`（`CoTaskMemAlloc`，所有权交 client）。返回元素数 `n`。
fn prealloc_read_max_age(
    dwcount: u32,
    phserver: *const u32,
    ppvalues: *mut *mut VARIANT,
    ppqualities: *mut *mut u16,
    pptimestamps: *mut *mut FILETIME,
    pperrors: *mut *mut HRESULT,
) -> Result<usize> {
    // 空出参数：写 null（防 client 不查 HRESULT 直接读 out 拿到栈垃圾）。
    let null_out = || {
        // SAFETY: 调用方提供的 out 指针，可能为 null；逐个判空后写入 null。
        unsafe {
            if !ppvalues.is_null() {
                *ppvalues = core::ptr::null_mut();
            }
            if !ppqualities.is_null() {
                *ppqualities = core::ptr::null_mut();
            }
            if !pptimestamps.is_null() {
                *pptimestamps = core::ptr::null_mut();
            }
            if !pperrors.is_null() {
                *pperrors = core::ptr::null_mut();
            }
        }
    };
    if dwcount == 0 {
        null_out();
        return Ok(0);
    }
    if phserver.is_null()
        || ppvalues.is_null()
        || ppqualities.is_null()
        || pptimestamps.is_null()
        || pperrors.is_null()
    {
        null_out();
        return Err(Error::from(E_POINTER));
    }
    let n = dwcount as usize;
    // SAFETY: CoTaskMemAlloc 分配 size_of*n 字节；checked_mul 防 32 位 wrapping 溢出
    //（client 可控 dwcount → size_of*n 可能在 u32 域 wrap 成小值 → 越界写堆破坏）。
    unsafe {
        let values = CoTaskMemAlloc(
            size_of::<VARIANT>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
        .cast::<VARIANT>();
        let qualities = CoTaskMemAlloc(
            size_of::<u16>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
        .cast::<u16>();
        let timestamps = CoTaskMemAlloc(
            size_of::<FILETIME>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
        .cast::<FILETIME>();
        let errors = CoTaskMemAlloc(
            size_of::<HRESULT>()
                .checked_mul(n)
                .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
        )
        .cast::<HRESULT>();
        if values.is_null() || qualities.is_null() || timestamps.is_null() || errors.is_null() {
            // 释放已分配的部分（CoTaskMemFree 容忍 null）。
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(qualities.cast()));
            CoTaskMemFree(Some(timestamps.cast()));
            CoTaskMemFree(Some(errors.cast()));
            return Err(Error::from(E_OUTOFMEMORY));
        }
        *ppvalues = values;
        *ppqualities = qualities;
        *pptimestamps = timestamps;
        *pperrors = errors;
    }
    Ok(n)
}

mod impl_async_io;
mod impl_connection_point;
mod impl_group_state;
mod impl_item_ext;
mod impl_item_mgt;
mod impl_sync_io;

#[cfg(test)]
mod tests;
