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
//! 与 `Write`（VARIANT → DataSource::write）；未知 handle 返回 `E_INVALIDARG`。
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
use crate::objects::ConnectionPoint;
use crate::objects::enumerators::{
    ConnectionPointEnum, ItemAttributesEnum, ItemAttributesSnapshot,
};

/// OPC item 访问权限掩码（OPC DA 规范 §2.3）。
const OPC_READABLE: u32 = 0x1;
const OPC_WRITEABLE: u32 = 0x2;

/// 服务端最小更新周期（ms）。`AddGroup` 与 `SetState` 都按此下限修订请求值。
pub const MIN_UPDATE_RATE_MS: u32 = 100;

/// OPC DA 错误码：item ID 不存在（`OPC_BASE=0xC0040000` + 7）。bindings 未导出，按规范值定义。
#[allow(clippy::cast_possible_wrap)] // HRESULT 失败码用负 i32 表示（COM 约定）
const OPC_E_INVALIDITEMID: HRESULT = HRESULT(0xC004_0007u32 as i32);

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
        // data_cp 未 attach container（见 ConnectionPoint::GetConnectionPointContainer 注释）。
        // sinks_arc 共享给 scheduler（推送免 QI 取 sink 快照，见 publisher::typed_sinks）。
        let cp = ConnectionPoint::<IOPCDataCallback>::new();
        let data_sinks = cp.sinks_arc();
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
            data_sinks,
            txns: Arc::new(Mutex::new(HashMap::new())),
            pending_writes: Arc::new(Mutex::new(HashMap::new())),
            next_cancel_id: AtomicU32::new(1),
            sched_key,
        }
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

impl IOPCItemMgt_Impl for GroupObj_Impl {
    fn AddItems(
        &self,
        dwcount: u32,
        pitemarray: *const tagOPCITEMDEF,
        ppaddresults: *mut *mut tagOPCITEMRESULT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_item_results(dwcount, pitemarray, ppaddresults, pperrors)?;
        tracing::debug!(method = "AddItems", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: pitemarray 含 dwcount 个 OPCITEMDEF（调用方保证）；i < n = dwcount。
            let def = unsafe { &*pitemarray.add(i) };
            let item_id = pwstr_to_string(def.szItemID);
            match self.data_source.item_meta(&item_id) {
                Some(meta) => {
                    tracing::debug!(method = "AddItems", item = %item_id, result = "ok");
                    let h_server = inner.alloc_handle();
                    inner.items.insert(
                        h_server,
                        ItemEntry {
                            item_id: Arc::from(item_id),
                            h_client: def.hClient,
                            active: def.bActive.as_bool(),
                            data_type: meta.data_type,
                            last_pushed: None,
                            deadband: None,
                            sampling_rate_ms: None,
                            last_eval: None,
                            buffer_enabled: true,
                        },
                    );
                    // SAFETY: ppaddresults 由 prealloc 的 CoTaskMemAlloc 分配（未初始化裸内存）；i < n。
                    // ptr::write 不读/不 drop 旧值——对未初始化内存安全（OPCITEMRESULT 当前无 Drop，
                    // 但统一 ptr::write 防未来加字段引入 Drop 类 UB）。
                    unsafe {
                        std::ptr::write(
                            (*ppaddresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: h_server,
                                vtCanonicalDataType: meta.data_type.0,
                                wReserved: 0,
                                dwAccessRights: if meta.writable {
                                    OPC_READABLE | OPC_WRITEABLE
                                } else {
                                    OPC_READABLE
                                },
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = S_OK;
                    }
                }
                None => {
                    tracing::debug!(method = "AddItems", item = %item_id, result = "invalid");
                    // SAFETY: 同上；ptr::write 写零结果到未初始化槽 + INVALIDITEMID。
                    unsafe {
                        std::ptr::write(
                            (*ppaddresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: 0,
                                vtCanonicalDataType: 0,
                                wReserved: 0,
                                dwAccessRights: 0,
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = OPC_E_INVALIDITEMID;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }

    fn ValidateItems(
        &self,
        dwcount: u32,
        pitemarray: *const tagOPCITEMDEF,
        _bblobupdate: BOOL,
        ppvalidationresults: *mut *mut tagOPCITEMRESULT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 与 AddItems 同结构，但不注册（不分配 hServer / 不写 inner）。
        let n = prealloc_item_results(dwcount, pitemarray, ppvalidationresults, pperrors)?;
        for i in 0..n {
            // SAFETY: pitemarray 含 dwcount 个 OPCITEMDEF；i < n。
            let def = unsafe { &*pitemarray.add(i) };
            let item_id = pwstr_to_string(def.szItemID);
            match self.data_source.item_meta(&item_id) {
                Some(meta) => {
                    // SAFETY: ppvalidationresults 由 prealloc 的 CoTaskMemAlloc 分配（未初始化裸内存）；
                    // i < n。ptr::write 不读/不 drop 旧值——对未初始化内存安全（OPCITEMRESULT 当前无
                    // Drop，但统一 ptr::write 防未来加字段引入 Drop 类 UB）。
                    unsafe {
                        std::ptr::write(
                            (*ppvalidationresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: 0,
                                vtCanonicalDataType: meta.data_type.0,
                                wReserved: 0,
                                dwAccessRights: if meta.writable {
                                    OPC_READABLE | OPC_WRITEABLE
                                } else {
                                    OPC_READABLE
                                },
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = S_OK;
                    }
                }
                None => {
                    // SAFETY: 同上；ptr::write 写零结果到未初始化槽 + INVALIDITEMID。
                    unsafe {
                        std::ptr::write(
                            (*ppvalidationresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: 0,
                                vtCanonicalDataType: 0,
                                wReserved: 0,
                                dwAccessRights: 0,
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = OPC_E_INVALIDITEMID;
                    }
                }
            }
        }
        Ok(())
    }

    fn RemoveItems(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 个 u32；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = if inner.items.remove(&h).is_some() {
                S_OK
            } else {
                E_INVALIDARG
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    fn SetActiveState(
        &self,
        dwcount: u32,
        phserver: *const u32,
        bactive: BOOL,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let active = bactive.as_bool();
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 个 u32；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.active = active;
                    S_OK
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    fn SetClientHandles(
        &self,
        dwcount: u32,
        phserver: *const u32,
        phclient: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / phclient 各含 dwcount 个 u32；i < n。
            let (h, c) = unsafe { (*phserver.add(i), *phclient.add(i)) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.h_client = c;
                    S_OK
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `SetDatatypes`：按 item 把请求的数据类型改为指定值。
    ///
    /// 本 server 的数据源不做类型转换（`DataSource::read` 返回 canonical 类型），因此只在
    /// 「请求 0（VT_EMPTY，保持 canonical）」或「请求与 canonical 相同」时接受，否则逐项
    /// 返回 `E_INVALIDARG`（规范允许 server 拒绝无法转换的请求）。
    fn SetDatatypes(
        &self,
        dwcount: u32,
        phserver: *const u32,
        prequesteddatatypes: *const u16,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, prequesteddatatypes, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SetDatatypes", count = n);
        let inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / prequesteddatatypes 各含 dwcount 项（n>0 时已判非 null）；i < n。
            let (h, requested) = unsafe { (*phserver.add(i), *prequesteddatatypes.add(i)) };
            let hr = match inner.items.get(&h) {
                Some(entry) if requested == 0 || requested == entry.data_type.0 => S_OK,
                // 未知 handle 或需要转换的类型：拒绝（数据源不做强制转换）。
                Some(_) | None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `CreateEnumerator`：返回本 group 内 item 的属性枚举器（`IEnumOPCItemAttributes`）。
    ///
    /// 只支持 `IID_IEnumOPCItemAttributes`（规范唯一合法 riid），其他返回 `E_NOINTERFACE`。
    fn CreateEnumerator(&self, riid: *const GUID) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        // SAFETY: riid 非空（上面校验）。
        let iid = unsafe { *riid };
        if iid != IEnumOPCItemAttributes::IID {
            tracing::debug!(method = "CreateEnumerator", riid = ?iid, "unsupported riid");
            return Err(Error::from(E_NOINTERFACE));
        }
        let snapshots: Vec<ItemAttributesSnapshot> = {
            let inner = locked(&self.inner);
            inner
                .items
                .iter()
                .map(|(h, e)| {
                    let writable = self
                        .data_source
                        .item_meta(&e.item_id)
                        .is_some_and(|m| m.writable);
                    ItemAttributesSnapshot {
                        item_id: e.item_id.to_string(),
                        h_client: e.h_client,
                        h_server: *h,
                        active: e.active,
                        access_rights: if writable {
                            OPC_READABLE | OPC_WRITEABLE
                        } else {
                            OPC_READABLE
                        },
                        data_type: e.data_type.0,
                    }
                })
                .collect()
        };
        tracing::debug!(method = "CreateEnumerator", count = snapshots.len());
        let iter: IEnumOPCItemAttributes = ItemAttributesEnum::new(snapshots).into();
        iter.cast()
    }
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

impl IOPCGroupStateMgt_Impl for GroupObj_Impl {
    fn GetState(
        &self,
        pupdaterate: *mut u32,
        pactive: *mut BOOL,
        ppname: *mut PWSTR,
        ptimebias: *mut i32,
        ppercentdeadband: *mut f32,
        plcid: *mut u32,
        phclientgroup: *mut u32,
        phservergroup: *mut u32,
    ) -> Result<()> {
        if pupdaterate.is_null()
            || pactive.is_null()
            || ppname.is_null()
            || ptimebias.is_null()
            || ppercentdeadband.is_null()
            || plcid.is_null()
            || phclientgroup.is_null()
            || phservergroup.is_null()
        {
            return Err(Error::from(E_POINTER));
        }
        // 锁内读出标量 + 构造 name wide（encode 后 Vec 独立，锁可释放）。
        let name_wide = {
            let inner = locked(&self.inner);
            // SAFETY: 8 个 out 指针非空（上面校验）；从锁内 state 读标量写入。
            unsafe {
                *pupdaterate = inner.update_rate;
                *pactive = BOOL::from(inner.active);
                *ptimebias = inner.time_bias;
                *ppercentdeadband = inner.percent_deadband;
                *plcid = inner.locale;
                *phclientgroup = inner.h_client_group;
                *phservergroup = inner.h_server_group;
            }
            inner
                .name
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        // name: CoTaskMemAlloc wide string（所有权交 client，client CoTaskMemFree）。
        // SAFETY: 分配 name_wide.len()*2 字节；失败返回 null。
        let name_ptr = unsafe { CoTaskMemAlloc(name_wide.len() * 2) }.cast::<u16>();
        if name_ptr.is_null() {
            return Err(Error::from(E_OUTOFMEMORY));
        }
        // SAFETY: name_ptr 刚分配足够空间；拷贝 name_wide（含 null 终止）。
        unsafe {
            std::ptr::copy_nonoverlapping(name_wide.as_ptr(), name_ptr, name_wide.len());
            *ppname = PWSTR(name_ptr);
        }
        Ok(())
    }

    fn SetState(
        &self,
        prequestedupdaterate: *const u32,
        previsedupdaterate: *mut u32,
        pactive: *const BOOL,
        ptimebias: *const i32,
        ppercentdeadband: *const f32,
        plcid: *const u32,
        phclientgroup: *const u32,
    ) -> Result<()> {
        // 各 in 指针 null = 不改该字段（OPC DA 语义）。as_ref() null → None。
        let (revised, rate_changed) = {
            let mut inner = locked(&self.inner);
            let old_rate = inner.update_rate;
            // SAFETY: 6 个 in 指针由调用方提供（COM 契约：指向有效 T 或 null）。
            // as_ref null → None（不改字段）；非 null 读值赋字段。
            unsafe {
                if let Some(&rate) = prequestedupdaterate.as_ref() {
                    // 与 `AddGroup` 相同的下限修订（旧实现直接采纳 → 可设 1ms）。
                    inner.update_rate = rate.max(MIN_UPDATE_RATE_MS);
                }
                if let Some(&a) = pactive.as_ref() {
                    inner.active = a.as_bool();
                }
                if let Some(&tb) = ptimebias.as_ref() {
                    inner.time_bias = tb;
                }
                if let Some(&pd) = ppercentdeadband.as_ref() {
                    inner.percent_deadband = pd;
                }
                if let Some(&lc) = plcid.as_ref() {
                    inner.locale = lc;
                }
                if let Some(&hc) = phclientgroup.as_ref() {
                    inner.h_client_group = hc;
                }
                (inner.update_rate, inner.update_rate != old_rate)
            }
        };
        if rate_changed {
            // 只改字段不会移动调度桶——必须显式改注册，否则推送仍按旧周期（旧实现缺陷）。
            self.apply_update_rate(revised);
        }
        if !previsedupdaterate.is_null() {
            // SAFETY: previsedupdaterate 非空时为调用方 out 值。
            unsafe { *previsedupdaterate = revised };
        }
        Ok(())
    }

    /// `SetName`：改 group 名。
    ///
    /// 若本 group 已 public，且新名字已被另一个 public group 占用 → `E_INVALIDARG`
    ///（保持 public 注册表"按名字唯一"的不变量）。改名后同步更新 public 注册表；
    /// `ServerObj` 按名字查找是实时读 `GroupInner.name`，无需额外通知。
    fn SetName(&self, szname: &PCWSTR) -> Result<()> {
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        if crate::objects::public_groups::name_taken_by_other(self.sched_key, &name) {
            tracing::debug!(method = "SetName", name = %name, "public group 重名，拒绝改名");
            return Err(Error::from(E_INVALIDARG));
        }
        locked(&self.inner).name.clone_from(&name);
        crate::objects::public_groups::rename(self.sched_key, &name);
        Ok(())
    }

    /// `CloneGroup`：按本 group 的 state + items 复制出一个独立 group。
    ///
    /// 新 group 有自己的调度任务与推送 sink 表，item 的 `last_pushed` 一并复制（首次推送
    /// 行为与原 group 一致）。
    ///
    /// **已知偏差**：新 group 不登记到 `ServerObj` 的 group 表（`GroupObj` 无 server 反向
    /// 引用），因此不出现在 `GetStatus::dwGroupCount` / `GetGroupByName` /
    /// `CreateGroupEnumerator` 中，也不能用 `IOPCServer::RemoveGroup` 删除——client 释放
    /// 接口后由 `Drop` 回收（退订调度 + 撤销 GIT cookie）。
    fn CloneGroup(&self, szname: &PCWSTR, riid: *const GUID) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        // 快照源 group state + items（两次短锁，之间无外部调用）。
        let (active, rate, time_bias, deadband, locale, h_client, keep_alive, enabled) = {
            let inner = locked(&self.inner);
            (
                inner.active,
                inner.update_rate,
                inner.time_bias,
                inner.percent_deadband,
                inner.locale,
                inner.h_client_group,
                inner.keep_alive,
                inner.enabled,
            )
        };
        let items: Vec<ClonedItem> = {
            let inner = locked(&self.inner);
            inner
                .items
                .values()
                .map(|e| ClonedItem {
                    item_id: Arc::clone(&e.item_id),
                    h_client: e.h_client,
                    active: e.active,
                    data_type: e.data_type,
                    last_pushed: e.last_pushed,
                    deadband: e.deadband,
                    sampling_rate_ms: e.sampling_rate_ms,
                    last_eval: e.last_eval,
                    buffer_enabled: e.buffer_enabled,
                })
                .collect()
        };
        let h_server = NEXT_CLONE_HANDLE.fetch_add(1, Ordering::Relaxed);
        let cloned = GroupObj::new(
            Arc::clone(&self.data_source),
            name.clone(),
            active,
            rate,
            time_bias,
            deadband,
            locale,
            h_client,
            h_server,
        );
        {
            let mut inner = locked(&cloned.inner);
            inner.keep_alive = keep_alive;
            inner.enabled = enabled;
            for item in items {
                let h = inner.alloc_handle();
                inner.items.insert(
                    h,
                    ItemEntry {
                        item_id: item.item_id,
                        h_client: item.h_client,
                        active: item.active,
                        data_type: item.data_type,
                        last_pushed: item.last_pushed,
                        deadband: item.deadband,
                        sampling_rate_ms: item.sampling_rate_ms,
                        last_eval: item.last_eval,
                        buffer_enabled: item.buffer_enabled,
                    },
                );
            }
        }
        tracing::debug!(
            method = "CloneGroup",
            name = %name,
            h_server_group = h_server,
            item_count = locked(&cloned.inner).items.len()
        );
        let unknown: IUnknown = cloned.into();
        let mut raw: *mut core::ffi::c_void = core::ptr::null_mut();
        // SAFETY: riid 非空（上面校验）；query 成功填 raw + AddRef。
        let hr = unsafe { unknown.query(riid, &raw mut raw) };
        if hr != S_OK || raw.is_null() {
            return Err(Error::from(E_NOINTERFACE));
        }
        // SAFETY: query 成功返回 AddRef 过的接口指针。
        Ok(unsafe { IUnknown::from_raw(raw) })
    }
}

impl IOPCGroupStateMgt2_Impl for GroupObj_Impl {
    /// 设 keep-alive 间隔（ms，0 = 禁用），返回 server 采纳值。
    ///
    /// 本 server 直接采纳请求值（不做最小值修正）。间隔生效后，若某周期内没有变化帧，
    /// 调度器会补发一次 `dwcount=0` 的 `OnDataChange`，让 client 能据此判定链路存活
    /// （见 `scheduler::push_one`）。
    fn SetKeepAlive(&self, dwkeepalivetime: u32) -> Result<u32> {
        locked(&self.inner).keep_alive = dwkeepalivetime;
        tracing::debug!(
            method = "GroupStateMgt2::SetKeepAlive",
            keep_alive_ms = dwkeepalivetime
        );
        Ok(dwkeepalivetime)
    }

    fn GetKeepAlive(&self) -> Result<u32> {
        Ok(locked(&self.inner).keep_alive_ms())
    }
}

impl IOPCPublicGroupStateMgt_Impl for GroupObj_Impl {
    /// `GetState`：本 group 是否已转为 public。
    fn GetState(&self) -> Result<BOOL> {
        Ok(BOOL::from(crate::objects::public_groups::is_public(
            self.sched_key,
        )))
    }

    /// `MoveToPublic`：把本 group 标记为 public，供其他 client 经
    /// `IOPCServerPublicGroups::GetPublicGroupByName` 按名字获取。
    ///
    /// 返回 `E_FAIL` 的情况：group 未经 `IOPCServer::AddGroup` 创建（例如
    /// `CloneGroup` 的产物——它不登记到 public 注册表）。
    fn MoveToPublic(&self) -> Result<()> {
        if crate::objects::public_groups::make_public(self.sched_key) {
            tracing::debug!(method = "MoveToPublic", sched_key = self.sched_key);
            Ok(())
        } else {
            tracing::warn!(
                method = "MoveToPublic",
                sched_key = self.sched_key,
                "group not registered (CloneGroup product?)"
            );
            Err(Error::from(E_FAIL))
        }
    }
}

impl IOPCSyncIO_Impl for GroupObj_Impl {
    fn Read(
        &self,
        dwsource: tagOPCDATASOURCE,
        dwcount: u32,
        phserver: *const u32,
        ppitemvalues: *mut *mut tagOPCITEMSTATE,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // dwsource 忽略：SimDataSource 无 cache/device 之分，统一 read-time 现算
        //（等价 device 读）。真 cache 语义待 publisher 引擎（§10）维护缓存后区分。
        let n = prealloc_item_states(dwcount, phserver, ppitemvalues, pperrors)?;
        tracing::debug!(method = "SyncIO::Read", source = dwsource.0, count = n);
        // 锁内取每个 handle 对应的 (hClient, item_id)；未知 handle 记 None。
        // 短持锁：仅查表 clone，DataSource::read 在锁外执行（避免长持锁期间做 IO）。
        let lookups: Vec<(u32, Option<Arc<str>>)> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                    let h = unsafe { *phserver.add(i) };
                    let entry = inner.items.get(&h);
                    (
                        entry.map_or(0, |e| e.h_client),
                        entry.map(|e| e.item_id.clone()),
                    )
                })
                .collect()
        };
        for (i, (h_client, maybe_id)) in lookups.into_iter().enumerate() {
            // SAFETY: ppitemvalues / pperrors 各含 n 个槽（prealloc 的 CoTaskMemAlloc 分配，未初始化
            // 裸内存）；i < n。ptr::write 不读/不 drop 旧值——对未初始化内存安全。
            // tagOPCITEMSTATE 含 VARIANT（有 Drop）：`*ptr=val` 会先隐式 drop 旧值（垃圾）→
            // VariantClear 读垃圾 vt → 间歇 SEH access violation → COM 报 0x80010105。
            unsafe {
                match maybe_id {
                    Some(item_id) => {
                        let (v, q, ts) = self.data_source.read(&item_id);
                        std::ptr::write(
                            (*ppitemvalues).add(i),
                            tagOPCITEMSTATE {
                                hClient: h_client,
                                ftTimeStamp: ts,
                                wQuality: q,
                                wReserved: 0,
                                vDataValue: v,
                            },
                        );
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        // 未知 handle：空 ITEMSTATE（vDataValue=VT_EMPTY）+ E_INVALIDARG。
                        std::ptr::write((*ppitemvalues).add(i), tagOPCITEMSTATE::default());
                        *(*pperrors).add(i) = E_INVALIDARG;
                    }
                }
            }
        }
        Ok(())
    }

    fn Write(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvalues: *const VARIANT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SyncIO::Write", count = n);
        let lookups: Vec<Option<Arc<str>>> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32；i < n。
                    let h = unsafe { *phserver.add(i) };
                    inner.items.get(&h).map(|e| e.item_id.clone())
                })
                .collect()
        };
        for (i, maybe_id) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvalues 含 dwcount 个 VARIANT（调用方保证）；i < n。
                    let v = unsafe { &*pitemvalues.add(i) };
                    self.data_source.write(&item_id, v)
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        Ok(())
    }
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

impl IOPCSyncIO2_Impl for GroupObj_Impl {
    /// 带最大年龄约束的同步读：返回 3 个并行数组（值 / 质量 / 时间戳）+ 逐项 `HRESULT`。
    ///
    /// `pdwMaxAge` 的语义是"缓存值超过该年龄才回设备读"。本 server 的数据源无缓存
    /// （每次 `read` 都是即时生成，age≈0 ≤ 任意 maxAge），故总是返回新读值——满足
    /// "返回值不旧于 maxAge" 的契约。
    fn ReadMaxAge(
        &self,
        dwcount: u32,
        phserver: *const u32,
        _pdwmaxage: *const u32,
        ppvvalues: *mut *mut VARIANT,
        ppwqualities: *mut *mut u16,
        ppfttimestamps: *mut *mut FILETIME,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_read_max_age(
            dwcount,
            phserver,
            ppvvalues,
            ppwqualities,
            ppfttimestamps,
            pperrors,
        )?;
        tracing::debug!(method = "SyncIO2::ReadMaxAge", count = n);
        // 锁内查表（短持锁），DataSource::read 在锁外（同 SyncIO::Read）。
        let lookups: Vec<Option<Arc<str>>> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                    let h = unsafe { *phserver.add(i) };
                    inner.items.get(&h).map(|e| Arc::clone(&e.item_id))
                })
                .collect()
        };
        for (i, maybe_id) in lookups.into_iter().enumerate() {
            // SAFETY: 4 个 out 数组各含 n 个槽（prealloc 分配的未初始化裸内存）；i < n。
            // VARIANT 含 Drop——必须 ptr::write，`*p = v` 会先 drop 未初始化旧值（VariantClear
            // 读垃圾 vt → 间歇 SEH，同 SyncIO::Read 的既有修复）。
            unsafe {
                match maybe_id {
                    Some(item_id) => {
                        let (v, q, ts) = self.data_source.read(&item_id);
                        std::ptr::write((*ppvvalues).add(i), v);
                        *(*ppwqualities).add(i) = q;
                        *(*ppfttimestamps).add(i) = ts;
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        // 未知 handle：空值 + BAD 质量 + 零时间戳 + E_INVALIDARG。
                        std::ptr::write((*ppvvalues).add(i), VARIANT::default());
                        *(*ppwqualities).add(i) = OPC_QUALITY_BAD;
                        *(*ppfttimestamps).add(i) = FILETIME::default();
                        *(*pperrors).add(i) = E_INVALIDARG;
                    }
                }
            }
        }
        Ok(())
    }

    /// 写值 + 可选 quality/timestamp（转发给 [`DataSource::write_vqt`]，默认退化为 `write`）。
    fn WriteVQT(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvqt: *const tagOPCITEMVQT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pitemvqt, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SyncIO2::WriteVQT", count = n);
        let lookups: Vec<Option<Arc<str>>> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32；i < n。
                    let h = unsafe { *phserver.add(i) };
                    inner.items.get(&h).map(|e| Arc::clone(&e.item_id))
                })
                .collect()
        };
        for (i, maybe_id) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvqt 含 dwcount 个 tagOPCITEMVQT（上一段已判非 null）；i < n。
                    let vqt = unsafe { &*pitemvqt.add(i) };
                    let quality = vqt.bQualitySpecified.as_bool().then_some(vqt.wQuality);
                    let timestamp = vqt.bTimeStampSpecified.as_bool().then_some(vqt.ftTimeStamp);
                    self.data_source
                        .write_vqt(&item_id, &vqt.vDataValue, quality, timestamp)
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        Ok(())
    }
}

impl IOPCAsyncIO2_Impl for GroupObj_Impl {
    /// `AsyncIO2::Read`：异步读（后台线程读全部 → GIT 取 sink → `OnReadComplete` 回调）。
    ///
    /// `dwTransactionID` 由 client 提供（回调透传）；`pdwCancelID` 返回本 server 分配的事务
    /// 取消号；`ppErrors` 填 `E_PENDING`（异步进行中）。事务存 [`GroupObj::txns`]，worker
    /// 完成时清理（幂等——`Cancel2` 先删则 worker 不再回调）。
    fn Read(
        &self,
        dwcount: u32,
        phserver: *const u32,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 入参校验在分配 pperrors 前——prealloc 后再失败会泄漏已分配数组（client 拿到失败
        // HRESULT 不读 out、不释放）。0-item 写 null out（client 握手探测）。
        if dwcount == 0 {
            if !pperrors.is_null() {
                // SAFETY: 调用方 out 指针；写 null（空操作）。
                unsafe { *pperrors = core::ptr::null_mut() };
            }
            return Ok(());
        }
        if phserver.is_null() || pperrors.is_null() || pdwcancelid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // checked_mul 防 32 位 wrapping 溢出（client 可控 dwcount）。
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
        // SAFETY: pperrors 非空（上面校验）；写分配的数组基址（所有权交 client）。
        unsafe { *pperrors = errors_ptr };
        // 快照已知 handle 的 frames + 填 per-item pperrors：已知 handle = E_PENDING（异步进行
        // 中），未知 = E_INVALIDARG（OPC DA v2 §4.13：server 不为该项发起读取）。frames 只含
        // 已知（OnReadComplete 回调只含已知项）。
        let mut frames: Vec<(u32, Arc<str>)> = Vec::with_capacity(n);
        {
            let inner = locked(&self.inner);
            for i in 0..n {
                // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                let h = unsafe { *phserver.add(i) };
                // SAFETY: errors_ptr 含 n 槽（上面分配）；i < n。
                match inner.items.get(&h) {
                    Some(e) => {
                        unsafe { *errors_ptr.add(i) = E_PENDING };
                        frames.push((e.h_client, Arc::clone(&e.item_id)));
                    }
                    None => {
                        unsafe { *errors_ptr.add(i) = E_INVALIDARG };
                    }
                }
            }
        }
        if frames.is_empty() {
            // 全未知 handle：per-item E_INVALIDARG 已填，返回 S_OK（per-item 错误告知 client，
            // client 不等回调）。pdwcancelid=0（无有效事务）。pperrors 已交 client，不泄漏。
            // SAFETY: pdwcancelid 非空（上面校验）。
            unsafe { *pdwcancelid = 0 };
            tracing::debug!(method = "AsyncIO2::Read", count = 0usize, "全未知 handle");
            return Ok(());
        }
        let cancel_id = self.next_cancel_id.fetch_add(1, Ordering::Relaxed);
        let valid_count = frames.len();
        // frames move 进 txn 表（worker 经 remove 取 owned，不再需要 clone/传参）。
        locked(&self.txns).insert(dwtransactionid, (cancel_id, frames));
        // SAFETY: pdwcancelid 非空（上面校验）。
        unsafe { *pdwcancelid = cancel_id };
        let h_group = locked(&self.inner).h_client_group;
        tracing::debug!(
            method = "AsyncIO2::Read",
            count = n,
            valid = valid_count,
            trans_id = dwtransactionid,
            cancel_id
        );
        async_read_worker(
            Arc::clone(&self.data_source),
            Arc::clone(&self.data_sinks),
            Arc::clone(&self.txns),
            Arc::clone(&self.inner),
            h_group,
            dwtransactionid,
            cancel_id,
        );
        Ok(())
    }

    /// `AsyncIO2::Write`：异步写。值在调用内同步写入数据源（内存实现，写很快），随后由
    /// 独立线程投递 `OnWriteComplete`；`ppErrors` 各项先回 `E_PENDING`，完成结果走回调。
    ///
    /// `Cancel2` 可抢走待回调事务从而抑制 `OnWriteComplete`（数据已写入，不回滚——与
    /// 规范一致：取消只影响通知，不撤销已提交的写）。
    fn Write(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvalues: *const VARIANT,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pitemvalues, pperrors)?;
        require_in_ptr(dwcount, pdwcancelid, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(
            method = "AsyncIO2::Write",
            count = n,
            trans_id = dwtransactionid
        );
        if n == 0 {
            if !pdwcancelid.is_null() {
                // SAFETY: 调用方 out 指针（已判非 null）。
                unsafe { *pdwcancelid = 0 };
            }
            return Ok(());
        }
        // 锁内查表（同 SyncIO::Write），写在锁外。
        let lookups: Vec<(u32, Option<Arc<str>>)> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                    let h = unsafe { *phserver.add(i) };
                    let entry = inner.items.get(&h);
                    (
                        entry.map_or(0, |e| e.h_client),
                        entry.map(|e| Arc::clone(&e.item_id)),
                    )
                })
                .collect()
        };
        let mut hclients = Vec::with_capacity(n);
        let mut errors = Vec::with_capacity(n);
        for (i, (h_client, maybe_id)) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvalues 含 dwcount 个 VARIANT（上面已判非 null）；i < n。
                    let v = unsafe { &*pitemvalues.add(i) };
                    self.data_source.write(&item_id, v)
                }
                None => E_INVALIDARG,
            };
            hclients.push(h_client);
            errors.push(hr);
        }
        self.finish_async_write(hclients, errors, dwtransactionid, pdwcancelid, pperrors);
        Ok(())
    }

    /// `Refresh2`：异步全量刷新（绕过 deadband）。
    ///
    /// 登记事务（`txns`，与 `Read` 共用表，key 是 client 的 `dwTransactionID`）后由后台
    /// worker 读全部 active item 并投递 `OnDataChange(trans_id, ...)`；返回的 cancel id 可被
    /// `Cancel2` 取消（抢到事务则不再投递回调、改发 `OnCancelComplete`）。
    ///
    /// `dwSource`（CACHE/DEVICE）忽略：数据源无缓存之分。
    fn Refresh2(&self, _dwsource: tagOPCDATASOURCE, dwtransactionid: u32) -> Result<u32> {
        // 全推（绕过 deadband）：snapshot active → 交给 worker 读 + push。client 主动刷新要当前全量。
        let (h_group, frames) = {
            let inner = locked(&self.inner);
            // OPC DA 规范：非活动组 / 回调被 SetEnable(FALSE) 关闭时 Refresh2 返回 E_FAIL。
            if !inner.is_active() || !inner.is_enabled() {
                return Err(Error::from(E_FAIL));
            }
            inner.snapshot_active_for_publish()
        };
        let cancel_id = self.next_cancel_id.fetch_add(1, Ordering::Relaxed);
        if frames.is_empty() {
            return Ok(cancel_id);
        }
        locked(&self.txns).insert(dwtransactionid, (cancel_id, frames));
        async_refresh_worker(
            Arc::clone(&self.data_source),
            Arc::clone(&self.data_sinks),
            Arc::clone(&self.txns),
            Arc::clone(&self.inner),
            h_group,
            dwtransactionid,
            cancel_id,
        );
        Ok(cancel_id)
    }

    /// `Cancel2`：取消未完成 async 事务（`dwcancelid` 为 `Read`/`Refresh2` 返回的 CancelID）。
    ///
    /// 删除事务（worker 完成时不再回调）+ 调 `OnCancelComplete(dwcancelid, hGroup)`。
    /// 无匹配事务返 `E_INVALIDARG`（规范：未知 cancel id）。
    fn Cancel2(&self, dwcancelid: u32) -> Result<()> {
        // 单次锁内按 cancel_id 找并 remove（抢所有权）。remove 成功 = 抢到此事务（worker 不再
        // 回调 OnReadComplete，由我回调 OnCancelComplete）；未找到 = 已完成/不存在 → E_INVALIDARG。
        // 与 async_read_worker 的 remove 互斥（HashMap::remove 同 key 一个 Some），消除双重通知。
        let cancelled_tid: Option<u32> = {
            let mut t = locked(&self.txns);
            let tid_opt = t
                .iter()
                .find(|(_, (cid, _))| *cid == dwcancelid)
                .map(|(tid, _)| *tid);
            if let Some(tid) = tid_opt {
                t.remove(&tid);
            }
            tid_opt
        };
        // 写事务（数据已写、只待回调）同样按 cancel_id 抢所有权：抢到则不发 OnWriteComplete。
        let cancelled_write: Option<u32> = {
            let mut w = locked(&self.pending_writes);
            let tid_opt = w
                .iter()
                .find(|(_, p)| p.cancel_id == dwcancelid)
                .map(|(tid, _)| *tid);
            if let Some(tid) = tid_opt {
                w.remove(&tid);
            }
            tid_opt
        };
        let Some(tid) = cancelled_tid.or(cancelled_write) else {
            return Err(Error::from(E_INVALIDARG));
        };
        // 调 OnCancelComplete（GIT 取 sink；本线程可调）。
        let sinks = crate::objects::publisher::typed_sinks(&self.data_sinks);
        let h_group = locked(&self.inner).h_client_group;
        for sink in &sinks {
            // SAFETY: sink 是 GIT 取的 proxy（当前线程可调）；参数为标量。
            let _ = unsafe { sink.OnCancelComplete(dwcancelid, h_group) };
        }
        tracing::debug!(method = "Cancel2", cancel_id = dwcancelid, trans_id = tid);
        Ok(())
    }

    /// `SetEnable`：回调总开关。`FALSE` 期间暂停周期推送、异步读写回调；`Refresh2` 失败。
    fn SetEnable(&self, benable: BOOL) -> Result<()> {
        locked(&self.inner).enabled = benable.as_bool();
        tracing::debug!(method = "AsyncIO2::SetEnable", enable = benable.as_bool());
        Ok(())
    }

    fn GetEnable(&self) -> Result<BOOL> {
        Ok(BOOL::from(locked(&self.inner).is_enabled()))
    }
}

impl IOPCItemDeadbandMgt_Impl for GroupObj_Impl {
    /// `SetItemDeadband`：设置 per-item deadband 百分比（覆盖 group 级 `percent_deadband`）。
    ///
    /// 百分比钳到 `[0, 100]`（规范外的值按端点处理，不报错）；未知 handle 返回
    /// `E_INVALIDARG`。生效点是调度器的推送过滤（见 `scheduler::push_one`）。
    fn SetItemDeadband(
        &self,
        dwcount: u32,
        phserver: *const u32,
        ppercentdeadband: *const f32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, ppercentdeadband, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SetItemDeadband", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / ppercentdeadband 各含 dwcount 项（n>0 时已判非 null）；i < n。
            let (h, pct) = unsafe { (*phserver.add(i), *ppercentdeadband.add(i)) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    // NaN 不是合法百分比（clamp 对 NaN 仍返回 NaN）→ 逐项拒绝。
                    if pct.is_nan() {
                        E_INVALIDARG
                    } else {
                        entry.deadband = Some(pct.clamp(0.0, 100.0));
                        S_OK
                    }
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `GetItemDeadband`：读 per-item deadband；未单独设置时返回 group 级百分比。
    fn GetItemDeadband(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pppercentdeadband: *mut *mut f32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 失败/空操作路径也写 null out，防 client 读未初始化指针。
        if dwcount == 0 {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !pppercentdeadband.is_null() {
                    *pppercentdeadband = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
            return Ok(());
        }
        if phserver.is_null() || pppercentdeadband.is_null() || pperrors.is_null() {
            // SAFETY: 同上（仅写非 null 的那些）。
            unsafe {
                if !pppercentdeadband.is_null() {
                    *pppercentdeadband = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分（CoTaskMemFree 容忍 null）。
        unsafe {
            let pct_ptr =
                CoTaskMemAlloc(size_of::<f32>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<f32>();
            let err_ptr = CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                .cast::<HRESULT>();
            if pct_ptr.is_null() || err_ptr.is_null() {
                CoTaskMemFree(Some(pct_ptr.cast()));
                CoTaskMemFree(Some(err_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *pppercentdeadband = pct_ptr;
            *pperrors = err_ptr;
        }
        let inner = locked(&self.inner);
        let group_pct = inner.percent_deadband;
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；out 数组各 n 个槽；i < n。
            let h = unsafe { *phserver.add(i) };
            // SAFETY: 同上。
            unsafe {
                match inner.items.get(&h) {
                    Some(entry) => {
                        *(*pppercentdeadband).add(i) = entry.deadband.unwrap_or(group_pct);
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        *(*pppercentdeadband).add(i) = group_pct;
                        *(*pperrors).add(i) = E_INVALIDARG;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }

    /// `ClearItemDeadband`：撤销 per-item deadband，回落 group 级百分比。
    fn ClearItemDeadband(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "ClearItemDeadband", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.deadband = None;
                    S_OK
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }
}

impl IOPCAsyncIO3_Impl for GroupObj_Impl {
    /// `ReadMaxAge`（DA 3.0）：异步读 + 每项最大年龄。
    ///
    /// 数据源无缓存（读取即生成当前值，age≈0 ≤ 任意 maxAge），语义与 `AsyncIO2::Read`
    /// 完全一致，故直接复用。
    fn ReadMaxAge(
        &self,
        dwcount: u32,
        phserver: *const u32,
        _pdwmaxage: *const u32,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        IOPCAsyncIO2_Impl::Read(
            self,
            dwcount,
            phserver,
            dwtransactionid,
            pdwcancelid,
            pperrors,
        )
    }

    /// `WriteVQT`（DA 3.0）：异步写 + 每项 quality/timestamp。
    ///
    /// 写同步完成后走与 `AsyncIO2::Write` 相同的回调投递路径（`finish_async_write`）。
    fn WriteVQT(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvqt: *const tagOPCITEMVQT,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pitemvqt, pperrors)?;
        require_in_ptr(dwcount, pdwcancelid, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(
            method = "AsyncIO3::WriteVQT",
            count = n,
            trans_id = dwtransactionid
        );
        if n == 0 {
            if !pdwcancelid.is_null() {
                // SAFETY: 调用方 out 指针（已判非 null）。
                unsafe { *pdwcancelid = 0 };
            }
            return Ok(());
        }
        let lookups: Vec<(u32, Option<Arc<str>>)> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 项；i < n。
                    let h = unsafe { *phserver.add(i) };
                    let entry = inner.items.get(&h);
                    (
                        entry.map_or(0, |e| e.h_client),
                        entry.map(|e| Arc::clone(&e.item_id)),
                    )
                })
                .collect()
        };
        let mut hclients = Vec::with_capacity(n);
        let mut errors = Vec::with_capacity(n);
        for (i, (h_client, maybe_id)) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvqt 含 dwcount 项（上面已判非 null）；i < n。
                    let vqt = unsafe { &*pitemvqt.add(i) };
                    let quality = vqt.bQualitySpecified.as_bool().then_some(vqt.wQuality);
                    let timestamp = vqt.bTimeStampSpecified.as_bool().then_some(vqt.ftTimeStamp);
                    self.data_source
                        .write_vqt(&item_id, &vqt.vDataValue, quality, timestamp)
                }
                None => E_INVALIDARG,
            };
            hclients.push(h_client);
            errors.push(hr);
        }
        self.finish_async_write(hclients, errors, dwtransactionid, pdwcancelid, pperrors);
        Ok(())
    }

    /// `RefreshMaxAge`（DA 3.0）：带最大年龄的全量刷新；无缓存的数据源下等价 `Refresh2`。
    fn RefreshMaxAge(&self, _dwmaxage: u32, dwtransactionid: u32) -> Result<u32> {
        IOPCAsyncIO2_Impl::Refresh2(self, OPC_DS_DEVICE, dwtransactionid)
    }
}

impl IOPCItemSamplingMgt_Impl for GroupObj_Impl {
    /// `SetItemSamplingRate`：设置 per-item 采样率（ms），返回 server 采纳值（逐项数组）。
    ///
    /// `0` 表示"沿用 group 的 update_rate"（存为 `None`）。调度器推送时按该间隔跳过未到期
    /// 的 tick（见 `scheduler::push_one`）。未知 handle 返回 `E_INVALIDARG`。
    fn SetItemSamplingRate(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pdwrequestedsamplingrate: *const u32,
        ppdwrevisedsamplingrate: *mut *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let null_out = || {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !ppdwrevisedsamplingrate.is_null() {
                    *ppdwrevisedsamplingrate = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
        };
        if dwcount == 0 {
            null_out();
            return Ok(());
        }
        if phserver.is_null()
            || pdwrequestedsamplingrate.is_null()
            || ppdwrevisedsamplingrate.is_null()
            || pperrors.is_null()
        {
            null_out();
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分。
        unsafe {
            let revised_ptr =
                CoTaskMemAlloc(size_of::<u32>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<u32>();
            let errors_ptr =
                CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                    .cast::<HRESULT>();
            if revised_ptr.is_null() || errors_ptr.is_null() {
                CoTaskMemFree(Some(revised_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *ppdwrevisedsamplingrate = revised_ptr;
            *pperrors = errors_ptr;
        }
        tracing::debug!(method = "SetItemSamplingRate", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / pdwrequestedsamplingrate 各含 dwcount 项；out 数组各 n 槽；i < n。
            let (h, requested) = unsafe { (*phserver.add(i), *pdwrequestedsamplingrate.add(i)) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.sampling_rate_ms = (requested != 0).then_some(requested);
                    // SAFETY: out 数组含 n 槽；i < n。
                    unsafe {
                        *(*ppdwrevisedsamplingrate).add(i) = requested;
                    }
                    S_OK
                }
                None => {
                    // SAFETY: 同上。
                    unsafe {
                        *(*ppdwrevisedsamplingrate).add(i) = 0;
                    }
                    E_INVALIDARG
                }
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `GetItemSamplingRate`：读 per-item 采样率；未单独设置时返回 0（= 沿用 group 周期）。
    fn GetItemSamplingRate(
        &self,
        dwcount: u32,
        phserver: *const u32,
        ppdwsamplingrate: *mut *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let null_out = || {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !ppdwsamplingrate.is_null() {
                    *ppdwsamplingrate = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
        };
        if dwcount == 0 {
            null_out();
            return Ok(());
        }
        if phserver.is_null() || ppdwsamplingrate.is_null() || pperrors.is_null() {
            null_out();
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分。
        unsafe {
            let rates_ptr =
                CoTaskMemAlloc(size_of::<u32>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<u32>();
            let errors_ptr =
                CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                    .cast::<HRESULT>();
            if rates_ptr.is_null() || errors_ptr.is_null() {
                CoTaskMemFree(Some(rates_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *ppdwsamplingrate = rates_ptr;
            *pperrors = errors_ptr;
        }
        let inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；out 数组各 n 槽；i < n。
            let h = unsafe { *phserver.add(i) };
            // SAFETY: 同上。
            unsafe {
                match inner.items.get(&h) {
                    Some(entry) => {
                        *(*ppdwsamplingrate).add(i) = entry.sampling_rate_ms.unwrap_or(0);
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        *(*ppdwsamplingrate).add(i) = 0;
                        *(*pperrors).add(i) = E_INVALIDARG;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }

    /// `ClearItemSamplingRate`：撤销 per-item 采样率，回落到 group 周期。
    fn ClearItemSamplingRate(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "ClearItemSamplingRate", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.sampling_rate_ms = None;
                    S_OK
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `SetItemBufferEnable`：保存 per-item 缓冲开关。
    ///
    /// 本 server 没有独立的 item 缓冲（每次读取即取当前值），该开关只做如实保存/回读，
    /// 不影响推送行为。
    fn SetItemBufferEnable(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pbenable: *const BOOL,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pbenable, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SetItemBufferEnable", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / pbenable 各含 dwcount 项；i < n。
            let (h, enable) = unsafe { (*phserver.add(i), (*pbenable.add(i)).as_bool()) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.buffer_enabled = enable;
                    S_OK
                }
                None => E_INVALIDARG,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `GetItemBufferEnable`：回读 per-item 缓冲开关。
    fn GetItemBufferEnable(
        &self,
        dwcount: u32,
        phserver: *const u32,
        ppbenable: *mut *mut BOOL,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let null_out = || {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !ppbenable.is_null() {
                    *ppbenable = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
        };
        if dwcount == 0 {
            null_out();
            return Ok(());
        }
        if phserver.is_null() || ppbenable.is_null() || pperrors.is_null() {
            null_out();
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分。
        unsafe {
            let flags_ptr = CoTaskMemAlloc(size_of::<BOOL>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                .cast::<BOOL>();
            let errors_ptr =
                CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                    .cast::<HRESULT>();
            if flags_ptr.is_null() || errors_ptr.is_null() {
                CoTaskMemFree(Some(flags_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *ppbenable = flags_ptr;
            *pperrors = errors_ptr;
        }
        let inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；out 数组各 n 槽；i < n。
            let h = unsafe { *phserver.add(i) };
            // SAFETY: 同上。
            unsafe {
                match inner.items.get(&h) {
                    Some(entry) => {
                        *(*ppbenable).add(i) = BOOL::from(entry.buffer_enabled);
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        *(*ppbenable).add(i) = BOOL::from(false);
                        *(*pperrors).add(i) = E_INVALIDARG;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }
}

impl IConnectionPointContainer_Impl for GroupObj_Impl {
    /// `EnumConnectionPoints`：本 group 只有一个连接点（`IOPCDataCallback`）。
    fn EnumConnectionPoints(&self) -> Result<IEnumConnectionPoints> {
        Ok(ConnectionPointEnum::new(vec![self.data_cp.clone()]).into())
    }

    fn FindConnectionPoint(&self, riid: *const GUID) -> Result<IConnectionPoint> {
        if riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        // SAFETY: riid 非空（上面校验）；调用方提供的有效 GUID。
        let iid = unsafe { *riid };
        if iid == <IOPCDataCallback as Interface>::IID {
            // data_cp 是 IConnectionPoint 接口；clone = AddRef，返回独立指针指向同一
            // ConnectionPoint 对象，所有权交 client（client Unadvise/Release 时减 ref）。
            Ok(self.data_cp.clone())
        } else {
            Err(Error::from(E_NOINTERFACE))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_source::{OPC_QUALITY_GOOD, SimDataSource};
    use opc_da_client::bindings::comn::IOPCShutdown;
    use opc_da_client::bindings::da::{
        IOPCAsyncIO2, IOPCDataCallback, IOPCDataCallback_Impl, IOPCItemMgt, IOPCSyncIO,
        OPC_DS_DEVICE,
    };
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};

    /// 测试线程入 MTA（`Advise` 经 GIT 注册 sink 需 COM 初始化；幂等）。
    fn init_mta() {
        // SAFETY: CoIncrementMTAUsage 幂等（多次调用累加计数，无害）。
        unsafe { CoIncrementMTAUsage() }.expect("CoIncrementMTAUsage");
    }
    use windows::Win32::System::Variant::{VARIANT, VT_I4, VT_R8};
    use windows::core::{IUnknown, Interface};

    /// 构造测试用 `OPCITEMDEF`（`szItemID` 借用 `wide` 的内存，`wide` 须在 AddItems 期间存活）。
    fn make_def(wide: &[u16], h_client: u32, active: bool) -> tagOPCITEMDEF {
        tagOPCITEMDEF {
            szAccessPath: PWSTR(core::ptr::null_mut()),
            szItemID: PWSTR(wide.as_ptr().cast_mut()),
            bActive: BOOL::from(active),
            hClient: h_client,
            dwBlobSize: 0,
            pBlob: core::ptr::null_mut(),
            vtRequestedDataType: 0, // 0 = 让 server 决定 canonical 类型
            wReserved: 0,
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn new_group() -> IOPCItemMgt {
        let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
        GroupObj::new(ds, String::new(), true, 1000, 0, 0.0, 0, 0, 0).into()
    }

    /// AddItems 核心：有效 item 注册成功，返回非 0 hServer + canonical 类型 + S_OK。
    #[test]
    fn add_items_valid_returns_handle() {
        let g = new_group();
        let id = wide("Random.Int4");
        let defs = [make_def(&id, 100, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 是同进程 implement 对象；defs/results/errors 指针有效。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems");
        }
        // SAFETY: AddItems 成功写入 results[0] / errors[0]。
        unsafe {
            let r = &*results;
            assert_ne!(r.hServer, 0, "有效 item 应得非 0 hServer");
            assert_eq!(
                r.vtCanonicalDataType, VT_I4.0,
                "Random.Int4 canonical=VT_I4"
            );
            assert_eq!(*errors, S_OK);
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));
        }
    }

    /// AddItems 核心：未知 item 拒收（OPC_E_INVALIDITEMID）。
    #[test]
    fn add_items_unknown_rejected() {
        let g = new_group();
        let id = wide("nope.nope");
        let defs = [make_def(&id, 1, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems 调用本身成功");
        }
        // SAFETY: AddItems 写入 errors[0]（即使 item 无效）。
        unsafe {
            assert_eq!(*errors, OPC_E_INVALIDITEMID, "未知 item 应 INVALIDITEMID");
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));
        }
    }

    /// 0-item 请求（client 握手/测试常见）：必须返回 Ok 且 out=null——绝不能留垃圾指针让
    /// client 读（Prosys 实测：0-item Read 若返回 E_POINTER 且不写 out，client 读未初始化
    /// out → 进程内 access violation）。Read / AddItems / RemoveItems 三路径全覆盖。
    #[test]
    fn zero_count_requests_succeed_with_null_out() {
        let g = new_group();

        // Read(0) → S_OK + ppitemvalues=null + pperrors=null。
        // 先把 out 预置为垃圾指针（模拟 client 未初始化栈变量），验证 server 一定覆盖为 null。
        // SAFETY: 同进程 implement 对象同 CLSID 内 QI 必然成功；cast 失败 expect 不 panic（测试）。
        let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
        let mut values: *mut tagOPCITEMSTATE = 0x1000usize as *mut tagOPCITEMSTATE;
        let mut errors: *mut HRESULT = 0x1000usize as *mut HRESULT;
        // SAFETY: sync 是同进程 implement 对象；out 指针有效。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                0,
                core::ptr::null_mut(),
                &raw mut values,
                &raw mut errors,
            )
            .expect("0-item Read 应成功");
        }
        assert!(values.is_null(), "0-item Read ppitemvalues 必须 null");
        assert!(errors.is_null(), "0-item Read pperrors 必须 null");

        // AddItems(0) → S_OK + out null。
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors2: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            g.AddItems(0, core::ptr::null_mut(), &raw mut results, &raw mut errors2)
                .expect("0-item AddItems 应成功");
        }
        assert!(results.is_null(), "0-item AddItems 结果必须 null");
        assert!(errors2.is_null(), "0-item AddItems errors 必须 null");

        // RemoveItems(0) → S_OK + out null。
        let mut errors3: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            g.RemoveItems(0, core::ptr::null_mut(), &raw mut errors3)
                .expect("0-item RemoveItems 应成功");
        }
        assert!(errors3.is_null(), "0-item RemoveItems errors 必须 null");
    }

    /// 5 接口 QI 共存仍成立（重构后不破坏）。
    #[test]
    fn multi_interface_qi_succeeds() {
        let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
        let obj: IUnknown = GroupObj::new(ds, String::new(), true, 1000, 0, 0.0, 0, 0, 0).into();
        use opc_da_client::bindings::da::IOPCGroupStateMgt;
        use windows::Win32::System::Com::IConnectionPointContainer;
        assert!(obj.cast::<IOPCItemMgt>().is_ok());
        assert!(obj.cast::<IOPCGroupStateMgt>().is_ok());
        assert!(obj.cast::<IOPCSyncIO>().is_ok());
        assert!(obj.cast::<IOPCAsyncIO2>().is_ok());
        assert!(obj.cast::<IConnectionPointContainer>().is_ok());
    }

    /// RemoveItems 核心：已注册 item 可移除（S_OK），再移除同 handle 失败（E_INVALIDARG）。
    #[test]
    fn remove_items_after_add() {
        let g = new_group();
        let id = wide("Bucket Brigade.Int4");
        let defs = [make_def(&id, 1, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同 add 测试。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems");
            let h_server = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));

            // 第一次移除：S_OK。
            let handles = [h_server];
            let mut errs1: *mut HRESULT = core::ptr::null_mut();
            g.RemoveItems(1, handles.as_ptr(), &raw mut errs1)
                .expect("RemoveItems");
            assert_eq!(*errs1, S_OK, "已注册 item 移除应 S_OK");
            CoTaskMemFree(Some(errs1.cast()));

            // 再移除同 handle：E_INVALIDARG（已不存在）。
            let mut errs2: *mut HRESULT = core::ptr::null_mut();
            g.RemoveItems(1, handles.as_ptr(), &raw mut errs2)
                .expect("RemoveItems 2");
            assert_eq!(*errs2, E_INVALIDARG, "已移除 item 再移除应 E_INVALIDARG");
            CoTaskMemFree(Some(errs2.cast()));
        }
    }

    /// SetActiveState 核心：改 active 状态（S_OK）；未知 handle 拒绝。
    #[test]
    fn set_active_state_toggles() {
        let g = new_group();
        let id = wide("Random.Real8");
        let defs = [make_def(&id, 5, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems");
            let h = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));

            let handles = [h];
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            g.SetActiveState(1, handles.as_ptr(), false, &raw mut errs)
                .expect("SetActiveState");
            assert_eq!(*errs, S_OK, "已知 handle 改 active 应 S_OK");
            CoTaskMemFree(Some(errs.cast()));

            let mut errs_bad: *mut HRESULT = core::ptr::null_mut();
            g.SetActiveState(1, [9999u32].as_ptr(), true, &raw mut errs_bad)
                .expect("SetActiveState bad");
            assert_eq!(*errs_bad, E_INVALIDARG, "未知 handle 应 E_INVALIDARG");
            CoTaskMemFree(Some(errs_bad.cast()));
        }
    }

    /// SetClientHandles 核心：改 hClient（S_OK）。
    #[test]
    fn set_client_handles_updates() {
        let g = new_group();
        let id = wide("Square Waves.Real8");
        let defs = [make_def(&id, 1, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems");
            let h = (*results).hServer;
            assert_eq!((*results).vtCanonicalDataType, VT_R8.0);
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));

            let handles = [h];
            let clients = [777u32];
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            g.SetClientHandles(1, handles.as_ptr(), clients.as_ptr(), &raw mut errs)
                .expect("SetClientHandles");
            assert_eq!(*errs, S_OK);
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// 构造 `VT_I4` VARIANT（测试用，集中 unsafe；镜像 `data_source::variant_i4`）。
    fn variant_i4(value: i32) -> VARIANT {
        let mut var = VARIANT::default();
        // SAFETY: 设 vt 判别 + lVal 字段；var 按值返回，无并发/别名。
        unsafe {
            (*var.Anonymous.Anonymous).vt = VT_I4;
            (*var.Anonymous.Anonymous).Anonymous.lVal = value;
        }
        var
    }

    /// `IOPCSyncIO::Read` 核心：已注册 item 读出正确类型 + GOOD quality + hClient 回传。
    #[test]
    fn sync_read_returns_value_quality_and_client_handle() {
        let g = new_group();
        let id = wide("Random.Int4");
        let defs = [make_def(&id, 100, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut add_errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程 implement；指针有效。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut add_errs)
                .expect("AddItems");
        }
        let h_server;
        // SAFETY: AddItems 成功写入 results[0]。
        unsafe {
            h_server = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(add_errs.cast()));
        }
        // 同一对象 QI 到 IOPCSyncIO（多接口 implement）。
        let sync: IOPCSyncIO = g.cast::<IOPCSyncIO>().expect("QI IOPCSyncIO");
        let handles = [h_server];
        let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync 同进程；handles/states/errs 指针有效。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                1,
                handles.as_ptr(),
                &raw mut states,
                &raw mut errs,
            )
            .expect("Read");
        }
        // SAFETY: Read 成功写入 states[0]/errs[0]；vDataValue 是 VT_I4 纯标量，按位读安全。
        unsafe {
            let s = &*states;
            assert_eq!(*errs, S_OK, "Read 已注册 item 应 S_OK");
            assert_eq!(s.hClient, 100, "hClient 回传 AddItems 时的值");
            assert_eq!(s.wQuality, OPC_QUALITY_GOOD, "quality GOOD");
            assert_eq!(
                (*s.vDataValue.Anonymous.Anonymous).vt,
                VT_I4,
                "vDataValue 应 VT_I4"
            );
            CoTaskMemFree(Some(states.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// `IOPCSyncIO::Read` 核心：未知 handle 返回 E_INVALIDARG（不 panic）。
    #[test]
    fn sync_read_unknown_handle_is_invalid_arg() {
        let g = new_group();
        let sync: IOPCSyncIO = g.cast::<IOPCSyncIO>().expect("QI IOPCSyncIO");
        let handles = [9999u32];
        let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync 同进程；指针有效。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                1,
                handles.as_ptr(),
                &raw mut states,
                &raw mut errs,
            )
            .expect("Read 调用本身成功");
        }
        // SAFETY: Read 写入 errs[0]（即使 handle 无效）。
        unsafe {
            assert_eq!(*errs, E_INVALIDARG, "未知 handle 应 E_INVALIDARG");
            CoTaskMemFree(Some(states.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// `IOPCSyncIO::Write` + `Read` round-trip 核心：写可写 tag 后读反映写入值。
    #[test]
    fn sync_write_then_read_round_trip() {
        let g = new_group();
        let id = wide("Bucket Brigade.Int4");
        let defs = [make_def(&id, 1, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut add_errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut add_errs)
                .expect("AddItems");
        }
        let h_server;
        // SAFETY: AddItems 成功。
        unsafe {
            h_server = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(add_errs.cast()));
        }
        let sync: IOPCSyncIO = g.cast::<IOPCSyncIO>().expect("QI IOPCSyncIO");
        let handles = [h_server];

        // Write 42。
        let write_val = variant_i4(42);
        let mut werrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync 同进程；write_val/handles/werrs 有效。
        unsafe {
            sync.Write(1, handles.as_ptr(), &raw const write_val, &raw mut werrs)
                .expect("Write");
        }
        // SAFETY: Write 写入 werrs[0]。
        unsafe {
            assert_eq!(*werrs, S_OK, "写 Bucket Brigade 应 S_OK");
            CoTaskMemFree(Some(werrs.cast()));
        }

        // Read 回 → 应为 42（round trip）。
        let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
        let mut rerrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync 同进程；指针有效。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                1,
                handles.as_ptr(),
                &raw mut states,
                &raw mut rerrs,
            )
            .expect("Read");
        }
        // SAFETY: Read 写入 states[0]/rerrs[0]；vDataValue VT_I4 标量，按位读安全。
        unsafe {
            let s = &*states;
            assert_eq!(*rerrs, S_OK);
            assert_eq!(
                (*s.vDataValue.Anonymous.Anonymous).vt,
                VT_I4,
                "read 回应 VT_I4"
            );
            assert_eq!(
                (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
                42,
                "read 应反映写入的 42（round trip）"
            );
            CoTaskMemFree(Some(states.cast()));
            CoTaskMemFree(Some(rerrs.cast()));
        }
    }

    /// `IOPCGroupStateMgt::SetState` + `GetState` round-trip 核心：SetState 改 update_rate/
    /// active 后，GetState 反映新值（其余 in 指针 null = 不改）。
    #[test]
    fn set_state_then_get_state_reflects() {
        let g = new_group(); // 初值 update_rate=1000, active=true
        let mgt: IOPCGroupStateMgt = g.cast::<IOPCGroupStateMgt>().expect("QI IOPCGroupStateMgt");
        let requested_rate = 250u32;
        let active_false = BOOL::from(false);
        let mut revised = 0u32;
        // SAFETY: mgt 同进程；requested_rate/active_false/out 指针有效；其余 in 指针 null=不改。
        unsafe {
            mgt.SetState(
                &raw const requested_rate,
                &raw mut revised,
                &raw const active_false,
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null(),
            )
            .expect("SetState");
        }
        assert_eq!(revised, 250, "revised = requested（250 ≥ 最小周期 100）");

        // GetState 验证 update_rate/active 已改。
        let mut rate = 0u32;
        let mut active = BOOL::default();
        let mut name = PWSTR::null();
        let mut tb = 0i32;
        let mut pd = 0.0f32;
        let mut lcid = 0u32;
        let mut hc = 0u32;
        let mut hs = 0u32;
        // SAFETY: mgt 同进程；8 个 out 指针有效。
        unsafe {
            mgt.GetState(
                &raw mut rate,
                &raw mut active,
                &raw mut name,
                &raw mut tb,
                &raw mut pd,
                &raw mut lcid,
                &raw mut hc,
                &raw mut hs,
            )
            .expect("GetState");
        }
        assert_eq!(rate, 250, "GetState update_rate 反映 SetState");
        assert!(!active.as_bool(), "GetState active=false 反映 SetState");
        // SAFETY: name 由 GetState CoTaskMemAlloc 分配，调用方释放。
        unsafe {
            CoTaskMemFree(Some(name.as_ptr() as *const _));
        }
    }

    /// `IOPCGroupStateMgt::SetName` + `GetState` 核心：SetName 后 GetState 的 name 反映。
    #[test]
    fn set_name_then_get_state_reflects() {
        let g = new_group(); // 初值 name=""
        let mgt: IOPCGroupStateMgt = g.cast::<IOPCGroupStateMgt>().expect("QI IOPCGroupStateMgt");
        let name_wide = wide("my-group");
        // SAFETY: mgt 同进程；PCWSTR 借用 name_wide（0 结尾 UTF-16）。
        unsafe {
            mgt.SetName(PCWSTR(name_wide.as_ptr())).expect("SetName");
        }
        let mut rate = 0u32;
        let mut active = BOOL::default();
        let mut name = PWSTR::null();
        let mut tb = 0i32;
        let mut pd = 0.0f32;
        let mut lcid = 0u32;
        let mut hc = 0u32;
        let mut hs = 0u32;
        // SAFETY: 同上。
        unsafe {
            mgt.GetState(
                &raw mut rate,
                &raw mut active,
                &raw mut name,
                &raw mut tb,
                &raw mut pd,
                &raw mut lcid,
                &raw mut hc,
                &raw mut hs,
            )
            .expect("GetState");
        }
        assert_eq!(
            pwstr_to_string(name),
            "my-group",
            "SetName 后 GetState name 反映"
        );
        // SAFETY: name CoTaskMemAlloc 分配。
        unsafe {
            CoTaskMemFree(Some(name.as_ptr() as *const _));
        }
    }

    /// `IConnectionPointContainer::FindConnectionPoint(IOPCDataCallback::IID)` 返回 data_cp
    /// 的 IConnectionPoint，其 `GetConnectionInterface` == IOPCDataCallback::IID。
    #[test]
    fn find_connection_point_returns_data_cp_for_datacallback() {
        let g = new_group();
        let cpc: IConnectionPointContainer = g
            .cast::<IConnectionPointContainer>()
            .expect("QI IConnectionPointContainer");
        // SAFETY: cpc 同进程 implement 对象；iid_dc 有效 GUID。
        let iid_dc = IOPCDataCallback::IID;
        let cp = unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }
            .expect("FindConnectionPoint IOPCDataCallback");
        // SAFETY: cp 同进程；GetConnectionInterface 返回 cp 注册的 sink IID。
        let iid = unsafe { cp.GetConnectionInterface() }.expect("GetConnectionInterface");
        assert_eq!(
            iid,
            IOPCDataCallback::IID,
            "data_cp 的连接接口应是 IOPCDataCallback"
        );
    }

    /// `FindConnectionPoint` 不支持的 sink IID（IOPCShutdown）返回 E_NOINTERFACE。
    #[test]
    fn find_connection_point_unsupported_iid_returns_nointerface() {
        let g = new_group();
        let cpc: IConnectionPointContainer = g
            .cast::<IConnectionPointContainer>()
            .expect("QI IConnectionPointContainer");
        // SAFETY: cpc 同进程。
        let iid_shutdown = IOPCShutdown::IID;
        let err = unsafe { cpc.FindConnectionPoint(&raw const iid_shutdown) }.unwrap_err();
        assert_eq!(
            err.code(),
            E_NOINTERFACE,
            "Group 不支持 IOPCShutdown（那是 Server 的 cp），应 E_NOINTERFACE"
        );
    }

    /// 测试用 `IOPCDataCallback` sink：捕获 `OnDataChange` / `OnReadComplete` 的
    /// `(trans_id, h_group, count)`，经共享 `Arc<Mutex>` 让测试同步读取（同进程 COM 调用
    /// 直接进回调；AsyncIO2 worker 跨线程写，测试轮询读取）。
    #[implement(IOPCDataCallback)]
    struct CapturingSink {
        last: Arc<Mutex<Option<(u32, u32, u32)>>>,
        last_read: Arc<Mutex<Option<(u32, u32, u32)>>>,
    }

    // IOPCDataCallback 4 方法：OnDataChange/OnReadComplete 记录；其余 no-op。
    #[allow(clippy::too_many_arguments)] // COM vtable 签名固定（bindings 生成）
    impl IOPCDataCallback_Impl for CapturingSink_Impl {
        fn OnDataChange(
            &self,
            dwtransid: u32,
            hgroup: u32,
            _hrmasterquality: HRESULT,
            _hrmastererror: HRESULT,
            dwcount: u32,
            _phclientitems: *const u32,
            _pvvalues: *const VARIANT,
            _pwqualities: *const u16,
            _pfttimestamps: *const FILETIME,
            _perrors: *const HRESULT,
        ) -> Result<()> {
            *locked(&self.last) = Some((dwtransid, hgroup, dwcount));
            Ok(())
        }

        fn OnReadComplete(
            &self,
            dwtransid: u32,
            hgroup: u32,
            _hrmasterquality: HRESULT,
            _hrmastererror: HRESULT,
            dwcount: u32,
            _phclientitems: *const u32,
            _pvvalues: *const VARIANT,
            _pwqualities: *const u16,
            _pfttimestamps: *const FILETIME,
            _perrors: *const HRESULT,
        ) -> Result<()> {
            *locked(&self.last_read) = Some((dwtransid, hgroup, dwcount));
            Ok(())
        }

        fn OnWriteComplete(
            &self,
            _dwtransid: u32,
            _hgroup: u32,
            _hrmastererr: HRESULT,
            _dwcount: u32,
            _pclienthandles: *const u32,
            _perrors: *const HRESULT,
        ) -> Result<()> {
            Ok(())
        }

        fn OnCancelComplete(&self, _dwtransid: u32, _hgroup: u32) -> Result<()> {
            Ok(())
        }
    }

    /// `GroupInner::snapshot_active_for_publish`：只含 active items（inactive 过滤）。
    #[test]
    fn snapshot_active_for_publish_filters_inactive() {
        let mut inner = GroupInner {
            items: HashMap::new(),
            next_handle: 1,
            update_rate: 500,
            active: true,
            name: "test".into(),
            time_bias: 0,
            percent_deadband: 0.0,
            locale: 0,
            h_client_group: 42,
            h_server_group: 7,
            keep_alive: 0,
            enabled: true,
        };
        inner.items.insert(
            1,
            ItemEntry {
                item_id: Arc::from("Random.Int4"),
                h_client: 100,
                active: true,
                data_type: VT_I4,
                last_pushed: None,
                deadband: None,
                sampling_rate_ms: None,
                last_eval: None,
                buffer_enabled: true,
            },
        );
        inner.items.insert(
            2,
            ItemEntry {
                item_id: Arc::from("Random.Real8"),
                h_client: 200,
                active: false,
                data_type: VT_R8,
                last_pushed: None,
                deadband: None,
                sampling_rate_ms: None,
                last_eval: None,
                buffer_enabled: true,
            },
        );
        let (h_group, frames) = inner.snapshot_active_for_publish();
        assert_eq!(h_group, 42, "h_client_group 回传");
        assert_eq!(frames.len(), 1, "只 1 个 active item（inactive 过滤）");
        assert_eq!(
            frames[0],
            (100, Arc::from("Random.Int4")),
            "active item 的 h_client + item_id"
        );
    }

    /// `IOPCAsyncIO2::Refresh2` 核心：触发一次 `OnDataChange`，带 client 的 dwTransactionID，
    /// 且只推 active items。验证 Refresh2 意图——client 主动刷新拿当前全量快照。
    #[test]
    fn refresh2_pushes_ondatachange_with_transaction_id() {
        use windows::Win32::System::Com::{IConnectionPoint, IConnectionPointContainer};

        let g = new_group();
        // AddItems：1 active + 1 inactive（验证 Refresh 只推 active）。
        let id_active = wide("Random.Int4");
        let id_inactive = wide("Random.Real8");
        let defs = [
            make_def(&id_active, 100, true),
            make_def(&id_inactive, 200, false),
        ];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程 implement；defs/results/errs 指针有效。
        unsafe {
            g.AddItems(2, defs.as_ptr(), &raw mut results, &raw mut errs)
                .expect("AddItems");
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }

        // Advise 捕获 sink（共享 Arc 让测试读 OnDataChange 记录）。
        let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let sink: IOPCDataCallback = CapturingSink {
            last: Arc::clone(&last),
            last_read: Arc::clone(&last_read),
        }
        .into();
        let cpc: IConnectionPointContainer = g.cast::<IConnectionPointContainer>().expect("QI CPC");
        let iid_dc = IOPCDataCallback::IID;
        // SAFETY: cpc 同进程；iid_dc 有效 GUID。
        let cp: IConnectionPoint =
            unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
        let sink_unk: IUnknown = sink.cast::<IUnknown>().expect("cast IUnknown");
        // SAFETY: cp 同进程；sink_unk 有效 IUnknown。返回 cookie（测试不验证，仅确认 Advise 成功）。
        let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

        // Refresh2(dwTransactionID=12345)——异步：worker 线程投递 OnDataChange（轮询 ≤2s）。
        let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
        // SAFETY: async2 同进程；参数为标量。
        let cancel_id = unsafe { async2.Refresh2(OPC_DS_DEVICE, 12345) }.expect("Refresh2");
        assert!(cancel_id >= 1, "cancel id 应非 0（从 1 起）");

        // 验证 sink 收到 OnDataChange(12345, count=1 active only)。
        let mut captured = None;
        for _ in 0..100 {
            let c = *locked(&last);
            if c.is_some() {
                captured = c;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (tid, _hgroup, count) = captured.expect("Refresh2 应触发 OnDataChange");
        assert_eq!(tid, 12345, "dwTransactionID 应透传到 OnDataChange");
        assert_eq!(count, 1, "只推 1 个 active item（inactive 过滤）");
    }

    /// `AsyncIO2::Read`：异步读——返回 cancelID + errors=E_PENDING，后台线程读完后
    /// `OnReadComplete(trans_id, h_group, count)` 回调（轮询等待 ≤2s）。
    #[test]
    fn async_read_completes_with_callback() {
        init_mta();
        let g = new_group();
        // AddItems 1 个 active item。
        let id = wide("Random.Int4");
        let defs = [make_def(&id, 7, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；指针有效。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errs)
                .expect("AddItems");
            let h_server = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errs.cast()));

            // Advise 捕获 sink。
            let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
            let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
            let sink: IOPCDataCallback = CapturingSink {
                last: Arc::clone(&last),
                last_read: Arc::clone(&last_read),
            }
            .into();
            let cpc: IConnectionPointContainer =
                g.cast::<IConnectionPointContainer>().expect("QI CPC");
            let iid_dc = IOPCDataCallback::IID;
            let cp: IConnectionPoint = cpc
                .FindConnectionPoint(&raw const iid_dc)
                .expect("FindConnectionPoint");
            let sink_unk: IUnknown = sink.cast::<IUnknown>().expect("cast");
            let _cookie = cp.Advise(&sink_unk).expect("Advise");

            // AsyncIO2::Read(dwTransactionID=8888)。
            let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
            let handles = [h_server];
            let mut cancel_id = 0u32;
            let mut perrors: *mut HRESULT = core::ptr::null_mut();
            async2
                .Read(
                    1,
                    handles.as_ptr(),
                    8888,
                    &raw mut cancel_id,
                    &raw mut perrors,
                )
                .expect("AsyncIO2::Read 应成功");
            assert!(cancel_id >= 1, "cancel id 应非 0");
            assert_eq!(*perrors, E_PENDING, "ppErrors 应填 E_PENDING（异步进行中）");
            CoTaskMemFree(Some(perrors.cast()));

            // 轮询等待 OnReadComplete（worker 线程异步回调，≤2s）。
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut captured: Option<(u32, u32, u32)> = None;
            while captured.is_none() {
                // 先取出（guard 在此语句末释放）。
                let cur = *locked(&last_read);
                if cur.is_some() {
                    captured = cur;
                    break;
                }
                assert!(
                    std::time::Instant::now() <= deadline,
                    "2s 内未收到 OnReadComplete——异步回调断"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let captured = captured.expect("OnReadComplete");
            assert_eq!(captured.0, 8888, "dwTransactionID 应透传到 OnReadComplete");
            assert_eq!(captured.2, 1, "回调 count=1（1 个 item）");
        }
    }

    /// `AsyncIO2::Read` per-item 错误契约（回归）：已知 handle → `E_PENDING`（异步进行中），
    /// 未知 handle → `E_INVALIDARG`（OPC DA v2 §4.13：server 不为该项发起读取）。修复前未知
    /// handle 也填 `E_PENDING`（client 误以为该项会被读、空等 `OnReadComplete`）。
    #[test]
    fn async_read_per_item_errors_pending_and_invalidarg() {
        init_mta();
        let g = new_group();
        let id = wide("Random.Int4");
        let defs = [make_def(&id, 7, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；指针有效。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errs)
                .expect("AddItems");
            let h_valid = (*results).hServer;
            assert_ne!(h_valid, 0, "valid item 应得非 0 handle");
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errs.cast()));

            let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
            // [valid, 0xDEAD（未知 handle）]。
            let handles = [h_valid, 0xDEAD_u32];
            let mut cancel_id = 0u32;
            let mut perrors: *mut HRESULT = core::ptr::null_mut();
            async2
                .Read(
                    2,
                    handles.as_ptr(),
                    42,
                    &raw mut cancel_id,
                    &raw mut perrors,
                )
                .expect("Read 应 S_OK");
            assert!(cancel_id >= 1, "有有效 item → cancel_id 非 0（分配事务）");
            // SAFETY: perrors 含 2 槽（Read 分配）。
            assert_eq!(*perrors, E_PENDING, "ppErrors[0]（valid）应 E_PENDING");
            assert_eq!(
                *perrors.add(1),
                E_INVALIDARG,
                "ppErrors[1]（未知 handle）应 E_INVALIDARG"
            );
            CoTaskMemFree(Some(perrors.cast()));
        }
    }

    /// `AsyncIO2::Read` 全未知 handle → `S_OK` + per-item `E_INVALIDARG` + `cancel_id=0`（无有效
    /// 事务，不 spawn worker）。修复前返 `E_INVALIDARG` 整体失败且泄漏已分配 `pperrors`。
    #[test]
    fn async_read_all_unknown_handles_returns_s_ok() {
        init_mta();
        let g = new_group();
        let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
        let handles = [0xDEAD_u32, 0xBEEF_u32];
        let mut cancel_id = 999u32; // 预置非 0，验证被置 0
        let mut perrors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；handles/out 指针有效。
        unsafe {
            async2
                .Read(
                    2,
                    handles.as_ptr(),
                    99,
                    &raw mut cancel_id,
                    &raw mut perrors,
                )
                .expect("全未知应 S_OK（per-item E_INVALIDARG，非整体失败）");
            assert_eq!(
                cancel_id, 0,
                "全未知 → cancel_id=0（无事务，不 spawn worker）"
            );
            assert_eq!(*perrors, E_INVALIDARG, "ppErrors[0]（未知）应 E_INVALIDARG");
            assert_eq!(
                *perrors.add(1),
                E_INVALIDARG,
                "ppErrors[1]（未知）应 E_INVALIDARG"
            );
            CoTaskMemFree(Some(perrors.cast()));
        }
    }

    /// `Cancel2`：取消未完成事务——删事务 + `OnCancelComplete`；未知 cancel id 返 E_INVALIDARG。
    #[test]
    fn cancel2_removes_txn_and_callbacks() {
        let g = new_group();
        // AddItems 1 个。
        let id = wide("Random.Int4");
        let defs = [make_def(&id, 7, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；指针有效。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errs)
                .expect("AddItems");
            let h_server = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errs.cast()));

            let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
            let handles = [h_server];
            let mut cancel_id = 0u32;
            let mut perrors: *mut HRESULT = core::ptr::null_mut();
            async2
                .Read(
                    1,
                    handles.as_ptr(),
                    999,
                    &raw mut cancel_id,
                    &raw mut perrors,
                )
                .expect("AsyncIO2::Read");
            CoTaskMemFree(Some(perrors.cast()));

            // Cancel2 成功（txn 存在）。
            async2.Cancel2(cancel_id).expect("Cancel2 应成功");
            // 未知 cancel id → E_INVALIDARG。
            let err = async2.Cancel2(u32::MAX).expect_err("未知 cancel id 应失败");
            assert_eq!(err.code(), E_INVALIDARG, "未知 cancel id 应 E_INVALIDARG");
        }
    }

    /// GroupKey 分配器：连续分配从 1 起、不重复（回归：曾用 `h_server_group` 作 key，跨
    /// ServerObj 重复 → 多 client 时 unregister 误删他人 job，周期推送停但手动刷新正常）。
    #[test]
    fn sched_key_allocator_is_unique() {
        let a = NEXT_SCHED_KEY.fetch_add(1, Ordering::Relaxed);
        let b = NEXT_SCHED_KEY.fetch_add(1, Ordering::Relaxed);
        assert_ne!(a, 0, "key 从 1 起（0 无效）");
        assert_ne!(b, 0, "key 从 1 起（0 无效）");
        assert_ne!(a, b, "连续分配必须唯一");
    }

    /// 订阅组二次 AddItems（回归：Prosys 实测"第一次加点 OK，向已订阅组加点必崩"——
    /// server 无 AddItems 日志 = 请求未达 server，client 进程内崩；本测试验证 server 端
    /// 对"组非空 + 有 sink"的二次 AddItems 完全正确：两批都 S_OK、hServer 唯一、
    /// 订阅仍可推全部 item）。
    #[test]
    fn add_items_second_batch_on_subscribed_group() {
        init_mta();
        let g = new_group();
        // 先订阅（Advise sink）——复现"订阅组"状态。
        let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let sink: IOPCDataCallback = CapturingSink {
            last: Arc::clone(&last),
            last_read: Arc::clone(&last_read),
        }
        .into();
        let cpc: IConnectionPointContainer = g.cast::<IConnectionPointContainer>().expect("QI CPC");
        let iid_dc = IOPCDataCallback::IID;
        // SAFETY: cpc 同进程；iid_dc 有效 GUID。
        let cp: IConnectionPoint =
            unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
        let sink_unk: IUnknown = sink.cast::<IUnknown>().expect("cast IUnknown");
        // SAFETY: cp 同进程；sink_unk 有效 IUnknown。
        let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

        // 两批 AddItems（第一批 1 个 = "第一次加点"；第二批 2 个 = "新增点到订阅组"）。
        // 注：new_group 用库的 flat SimDataSource（id 无 .N 后缀）。
        let mut hs = Vec::new();
        for batch in [
            &["Random.Int4"][..],
            &["Random.Real8", "Square Waves.Real8"][..],
        ] {
            // 先建宽串并保证其在 AddItems 期间存活——`szItemID` 借用其内存，不能对
            // `wide(id)` 的临时量取址（临时量在该语句末 drop → szItemID 悬垂）。
            let wides: Vec<Vec<u16>> = batch.iter().map(|id| wide(id)).collect();
            let defs: Vec<tagOPCITEMDEF> = wides
                .iter()
                .enumerate()
                .map(|(i, w)| make_def(w, 100 + u32::try_from(i).unwrap_or(u32::MAX), true))
                .collect();
            let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
            let mut errors: *mut HRESULT = core::ptr::null_mut();
            // SAFETY: g 同进程；defs/results/errors 指针有效。
            unsafe {
                g.AddItems(
                    u32::try_from(defs.len()).unwrap_or(u32::MAX),
                    defs.as_ptr(),
                    &raw mut results,
                    &raw mut errors,
                )
                .expect("AddItems 调用本身成功");
                for i in 0..defs.len() {
                    assert_eq!(*errors.add(i), S_OK, "批次 item {i} 应 S_OK");
                    let h = (*results.add(i)).hServer;
                    assert_ne!(h, 0, "批次 item {i} hServer 非 0");
                    assert!(!hs.contains(&h), "hServer 不得重复");
                    hs.push(h);
                }
                CoTaskMemFree(Some(results.cast()));
                CoTaskMemFree(Some(errors.cast()));
            }
        }
        assert_eq!(hs.len(), 3, "两批共 3 个 item 全部注册");

        // 订阅仍有效：Refresh2 应推全部 3 个 active item（新点也进推送集合）。
        let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
        // SAFETY: async2 同进程；参数为标量。
        let _ = unsafe { async2.Refresh2(OPC_DS_DEVICE, 999) }.expect("Refresh2");
        // 异步投递：轮询等待（≤2s）。
        let mut captured = None;
        for _ in 0..100 {
            let c = *locked(&last);
            if c.is_some() {
                captured = c;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (tid, _hgroup, count) = captured.expect("Refresh2 应触发 OnDataChange");
        assert_eq!(tid, 999, "dwTransactionID 透传");
        assert_eq!(count, 3, "两批 item 都应被推送");
    }

    /// `Scheduler` register/unregister 计数（P0）：注册增、注销减、跨 rate 桶、幂等。
    #[test]
    fn scheduler_register_unregister_updates_count() {
        use crate::objects::scheduler::Scheduler;
        let s = Scheduler::new();
        assert_eq!(s.registered_count(), 0, "初始 0");
        let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
        let inner = Arc::new(Mutex::new(GroupInner {
            items: HashMap::new(),
            next_handle: 1,
            update_rate: 100,
            active: true,
            name: "t".into(),
            time_bias: 0,
            percent_deadband: 0.0,
            locale: 0,
            h_client_group: 0,
            h_server_group: 1,
            keep_alive: 0,
            enabled: true,
        }));
        let cp = ConnectionPoint::<IOPCDataCallback>::new();
        let data_sinks = cp.sinks_arc();
        s.register(
            1,
            Arc::clone(&inner),
            Arc::clone(&ds),
            data_sinks.clone(),
            100,
        );
        assert_eq!(s.registered_count(), 1, "注册 1 个后 1");
        // 不同 rate → 进不同桶（验证多桶注册/注销）。ds/data_sinks 最后一次用，move 避免 redundant clone。
        s.register(2, Arc::clone(&inner), ds, data_sinks, 250);
        assert_eq!(s.registered_count(), 2, "注册第 2 个（不同 rate）后 2");
        s.unregister(1);
        assert_eq!(s.registered_count(), 1, "注销 1 后 1");
        s.unregister(2);
        assert_eq!(s.registered_count(), 0, "全注销后 0");
        s.unregister(999); // 幂等：不存在的 key no-op。
        assert_eq!(s.registered_count(), 0, "注销不存在 key 幂等");
    }

    // ── IOPCSyncIO2 / IOPCGroupStateMgt2 / 组 active ─────────────────────────

    /// AddItems 一个 item 并返回 hServer，顺手释放两个 out 数组（测试辅助）。
    fn add_item_raw(g: &IOPCItemMgt, item: &str, h_client: u32) -> u32 {
        let id = wide(item);
        let defs = [make_def(&id, h_client, true)];
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程 implement；defs/results/errors 指针有效。
        unsafe {
            g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems");
            let h = (*results).hServer;
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));
            h
        }
    }

    /// `IOPCSyncIO2::ReadMaxAge`：3 个并行数组全部写入，已知 handle 为 S_OK。
    #[test]
    fn read_max_age_returns_value_quality_and_timestamp() {
        let g = new_group();
        let h = add_item_raw(&g, "Random.Int4", 3);
        let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
        let handles = [h];
        let ages = [0u32];
        let mut values: *mut VARIANT = core::ptr::null_mut();
        let mut qualities: *mut u16 = core::ptr::null_mut();
        let mut timestamps: *mut FILETIME = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync2 同进程；全部 out 指针有效。
        unsafe {
            sync2
                .ReadMaxAge(
                    1,
                    handles.as_ptr(),
                    ages.as_ptr(),
                    &raw mut values,
                    &raw mut qualities,
                    &raw mut timestamps,
                    &raw mut errs,
                )
                .expect("ReadMaxAge");
            assert_eq!(*errs, S_OK, "已知 handle 应 S_OK");
            assert_eq!(*qualities, OPC_QUALITY_GOOD, "quality 应 GOOD");
            let v = &*values;
            assert_eq!((*v.Anonymous.Anonymous).vt, VT_I4, "Random.Int4 应 VT_I4");
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(qualities.cast()));
            CoTaskMemFree(Some(timestamps.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// `ReadMaxAge` 未知 handle：E_INVALIDARG + BAD 质量（不 panic、不返回垃圾）。
    #[test]
    fn read_max_age_unknown_handle_is_invalid_arg() {
        let g = new_group();
        let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
        let handles = [9999u32];
        let ages = [0u32];
        let mut values: *mut VARIANT = core::ptr::null_mut();
        let mut qualities: *mut u16 = core::ptr::null_mut();
        let mut timestamps: *mut FILETIME = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            sync2
                .ReadMaxAge(
                    1,
                    handles.as_ptr(),
                    ages.as_ptr(),
                    &raw mut values,
                    &raw mut qualities,
                    &raw mut timestamps,
                    &raw mut errs,
                )
                .expect("ReadMaxAge");
            assert_eq!(*errs, E_INVALIDARG, "未知 handle 应 E_INVALIDARG");
            assert_eq!(*qualities, OPC_QUALITY_BAD, "未知 handle 质量应 BAD");
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(qualities.cast()));
            CoTaskMemFree(Some(timestamps.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// `WriteVQT` → 同步回读：值生效（sim 用默认 `write_vqt`，不保留 QVT）。
    #[test]
    fn write_vqt_then_read_round_trip() {
        let g = new_group();
        let h = add_item_raw(&g, "Bucket Brigade.Int4", 1);
        let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
        let mut value = VARIANT::default();
        // SAFETY: 构造 VT_I4 标量 VARIANT（无堆资源，无需 VariantClear）。
        unsafe {
            (*value.Anonymous.Anonymous).vt = VT_I4;
            (*value.Anonymous.Anonymous).Anonymous.lVal = 77;
        }
        let vqt = [tagOPCITEMVQT {
            vDataValue: value,
            bQualitySpecified: BOOL::from(false),
            wQuality: 0,
            wReserved: 0,
            bTimeStampSpecified: BOOL::from(false),
            dwReserved: 0,
            ftTimeStamp: FILETIME::default(),
        }];
        let handles = [h];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync2 同进程；vqt/handles/errs 指针有效。
        unsafe {
            sync2
                .WriteVQT(1, handles.as_ptr(), vqt.as_ptr(), &raw mut errs)
                .expect("WriteVQT");
            assert_eq!(*errs, S_OK, "WriteVQT 已注册 item 应 S_OK");
            CoTaskMemFree(Some(errs.cast()));
        }
        // 回读校验值已写入。
        let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
        let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
        let mut rerrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上；states[0] 由 Read 写入。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                1,
                handles.as_ptr(),
                &raw mut states,
                &raw mut rerrs,
            )
            .expect("Read");
            let s = &*states;
            assert_eq!((*s.vDataValue.Anonymous.Anonymous).vt, VT_I4);
            assert_eq!(
                (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
                77,
                "WriteVQT 写入的值应可回读"
            );
            CoTaskMemFree(Some(states.cast()));
            CoTaskMemFree(Some(rerrs.cast()));
        }
    }

    /// `SetKeepAlive` / `GetKeepAlive` 往返（server 采纳请求值）。
    #[test]
    fn keep_alive_set_then_get() {
        let g = new_group();
        let gs2: IOPCGroupStateMgt2 = g.cast().expect("QI IOPCGroupStateMgt2");
        // SAFETY: gs2 是同进程 implement 对象，指向存活的 GroupObj。
        unsafe {
            assert_eq!(gs2.GetKeepAlive().expect("GetKeepAlive"), 0, "默认禁用");
            assert_eq!(
                gs2.SetKeepAlive(5000).expect("SetKeepAlive"),
                5000,
                "server 采纳请求值"
            );
            assert_eq!(gs2.GetKeepAlive().expect("GetKeepAlive"), 5000);
        }
    }

    /// 非活动组 `Refresh2` 返回 E_FAIL（OPC DA 规范：非活动组不产生回调）。
    #[test]
    fn refresh2_on_inactive_group_fails() {
        let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
        let obj = GroupObj::new(ds, String::new(), false, 1000, 0, 0.0, 0, 0, 0);
        let aio2: IOPCAsyncIO2 = obj.into();
        // SAFETY: aio2 是同进程 implement 对象，指向存活的 GroupObj。
        let result = unsafe { aio2.Refresh2(OPC_DS_DEVICE, 1) };
        assert!(result.is_err(), "非活动组 Refresh2 应失败");
    }

    /// `SetState` 改 update_rate 必须移动调度桶（旧实现只改字段 → 运行期改周期无效）。
    #[test]
    fn update_rate_change_moves_scheduler_bucket() {
        crate::objects::scheduler::init(1);
        let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
        let obj = GroupObj::new(ds, String::new(), true, 1000, 0, 0.0, 0, 0, 0);
        let sched = crate::objects::scheduler::global().expect("scheduler inited");
        assert_eq!(
            sched.registered_rate(obj.sched_key),
            Some(std::time::Duration::from_secs(1)),
            "初始注册周期应为 1000ms"
        );
        obj.apply_update_rate(250);
        assert_eq!(
            sched.registered_rate(obj.sched_key),
            Some(std::time::Duration::from_millis(250)),
            "改周期后应移到 250ms 桶"
        );
    }

    // ── IOPCAsyncIO2::Write / SetEnable / IOPCItemMgt::SetDatatypes ───────────

    /// `IOPCAsyncIO2::Write`：值同步落库、`ppErrors` 回 `E_PENDING`，随后 sink 收到
    /// `OnWriteComplete`（逐项 `S_OK`）。
    #[test]
    #[allow(clippy::too_many_lines)] // 端到端脚本式测试：Advise → Write → 等回调 → 回读
    fn async_write_completes_with_callback() {
        use windows::Win32::System::Com::CoIncrementMTAUsage;
        use windows::core::implement;

        /// 捕获到的 `OnWriteComplete`：`(trans_id, h_group, 逐项 HRESULT)`。
        type WriteCapture = Arc<Mutex<Option<(u32, u32, Vec<i32>)>>>;

        /// 只关心 `OnWriteComplete` 的 sink。
        #[implement(IOPCDataCallback)]
        struct WriteSink {
            got: WriteCapture,
        }

        #[allow(clippy::too_many_arguments)] // COM vtable 签名固定
        impl IOPCDataCallback_Impl for WriteSink_Impl {
            fn OnDataChange(
                &self,
                _: u32,
                _: u32,
                _: HRESULT,
                _: HRESULT,
                _: u32,
                _: *const u32,
                _: *const VARIANT,
                _: *const u16,
                _: *const FILETIME,
                _: *const HRESULT,
            ) -> Result<()> {
                Ok(())
            }

            fn OnReadComplete(
                &self,
                _: u32,
                _: u32,
                _: HRESULT,
                _: HRESULT,
                _: u32,
                _: *const u32,
                _: *const VARIANT,
                _: *const u16,
                _: *const FILETIME,
                _: *const HRESULT,
            ) -> Result<()> {
                Ok(())
            }

            fn OnWriteComplete(
                &self,
                dwtransid: u32,
                hgroup: u32,
                _hrmastererr: HRESULT,
                dwcount: u32,
                _pclienthandles: *const u32,
                perrors: *const HRESULT,
            ) -> Result<()> {
                // SAFETY: perrors 含 dwcount 个 HRESULT（COM 回调契约）。
                let errs: Vec<i32> = (0..dwcount as usize)
                    .map(|i| unsafe { (*perrors.add(i)).0 })
                    .collect();
                *locked(&self.got) = Some((dwtransid, hgroup, errs));
                Ok(())
            }

            fn OnCancelComplete(&self, _: u32, _: u32) -> Result<()> {
                Ok(())
            }
        }

        // SAFETY: CoIncrementMTAUsage 幂等；Advise 经 GIT 注册 sink 需 MTA。
        unsafe { CoIncrementMTAUsage() }.expect("CoIncrementMTAUsage");
        let g = new_group();
        let h = add_item_raw(&g, "Bucket Brigade.Int4", 9);
        let got: WriteCapture = Arc::new(Mutex::new(None));
        let sink: IOPCDataCallback = WriteSink {
            got: Arc::clone(&got),
        }
        .into();
        let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
        let iid_dc = IOPCDataCallback::IID;
        // SAFETY: cpc 同进程；iid_dc 有效 GUID。
        let cp =
            unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
        let sink_unk: IUnknown = sink.cast().expect("cast IUnknown");
        // SAFETY: cp/sink_unk 均为有效 COM 接口。
        let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

        let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
        let values = [crate::data_source::variant_i4(55)];
        let handles = [h];
        let mut cancel_id = 0u32;
        let mut perrors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: async2 同进程；数组/out 指针有效。
        unsafe {
            async2
                .Write(
                    1,
                    handles.as_ptr(),
                    values.as_ptr(),
                    4242,
                    &raw mut cancel_id,
                    &raw mut perrors,
                )
                .expect("Write");
            assert_ne!(cancel_id, 0, "cancel id 应非 0");
            assert_eq!(*perrors, E_PENDING, "异步写 ppErrors 应为 E_PENDING");
            CoTaskMemFree(Some(perrors.cast()));
        }
        // 等 worker 投递回调（跨线程，最多 2s）。
        let mut received = None;
        for _ in 0..100 {
            // 先取（锁在本语句末释放），再判断——避免 if let 把 guard 延长到整个分支。
            let captured = locked(&got).take();
            if let Some(v) = captured {
                received = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (trans, group_h, errs) = received.expect("应收到 OnWriteComplete");
        assert_eq!(trans, 4242, "事务 id 透传");
        assert_eq!(group_h, 0, "hClientGroup 透传");
        assert_eq!(errs, vec![S_OK.0], "逐项 S_OK");

        // 值已落库：同步回读 55。
        let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
        let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
        let mut rerrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync 同进程；states/rerrs 由 Read 写入。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                1,
                handles.as_ptr(),
                &raw mut states,
                &raw mut rerrs,
            )
            .expect("Read");
            let s = &*states;
            assert_eq!(
                (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
                55,
                "异步写的值应已落库"
            );
            CoTaskMemFree(Some(states.cast()));
            CoTaskMemFree(Some(rerrs.cast()));
        }
    }

    /// `SetEnable(FALSE)`：GetEnable 回读 false、`Refresh2` 失败；恢复后正常。
    #[test]
    fn set_enable_gates_callbacks() {
        let g = new_group();
        let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
        // SAFETY: async2 同进程；参数为标量。
        unsafe {
            assert!(
                async2.GetEnable().expect("GetEnable").as_bool(),
                "默认应启用回调"
            );
            async2.SetEnable(false).expect("SetEnable(false)");
            assert!(
                !async2.GetEnable().expect("GetEnable").as_bool(),
                "关闭后 GetEnable 应为 false"
            );
            assert!(
                async2.Refresh2(OPC_DS_DEVICE, 1).is_err(),
                "回调关闭时 Refresh2 应失败"
            );
            async2.SetEnable(true).expect("SetEnable(true)");
            assert!(async2.GetEnable().expect("GetEnable").as_bool());
        }
    }

    /// `SetDatatypes`：请求 0 或 canonical 类型接受，需要转换的类型/未知 handle 拒绝。
    #[test]
    fn set_datatypes_accepts_canonical_rejects_conversion() {
        let g = new_group();
        let h = add_item_raw(&g, "Random.Int4", 1);
        let handles = [h, h, h, 9999u32];
        // 0(VT_EMPTY) → 保持 canonical；VT_I4 → 相同；VT_R8 → 需转换；未知 handle → 拒绝。
        let requested = [0u16, VT_I4.0, VT_R8.0, 0u16];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；数组/out 指针有效。
        unsafe {
            g.SetDatatypes(4, handles.as_ptr(), requested.as_ptr(), &raw mut errs)
                .expect("SetDatatypes");
            assert_eq!(*errs.add(0), S_OK, "VT_EMPTY 保持 canonical");
            assert_eq!(*errs.add(1), S_OK, "与 canonical 相同");
            assert_eq!(*errs.add(2), E_INVALIDARG, "需转换的类型拒绝");
            assert_eq!(*errs.add(3), E_INVALIDARG, "未知 handle 拒绝");
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    // ── CreateEnumerator / CloneGroup / EnumConnectionPoints ───────────────

    /// `IOPCItemMgt::CreateEnumerator`：枚举 group 内 item 的 id / 句柄 / canonical 类型。
    #[test]
    fn create_enumerator_returns_item_attributes() {
        use opc_da_client::bindings::da::tagOPCITEMATTRIBUTES;
        let g = new_group();
        let h1 = add_item_raw(&g, "Random.Int4", 11);
        let h2 = add_item_raw(&g, "Random.Real8", 22);
        let iid = IEnumOPCItemAttributes::IID;
        // SAFETY: g 同进程；iid 有效。
        let unk = unsafe { g.CreateEnumerator(&raw const iid) }.expect("CreateEnumerator");
        let iter: IEnumOPCItemAttributes = unk.cast().expect("QI IEnumOPCItemAttributes");

        let mut arr: *mut tagOPCITEMATTRIBUTES = core::ptr::null_mut();
        let mut fetched = 0u32;
        // SAFETY: Next 返回 CoTaskMemAlloc 数组（本测试负责逐项释放）。
        unsafe {
            iter.Next(10, &raw mut arr, &raw mut fetched).expect("Next");
            assert_eq!(fetched, 2, "应枚举到 2 个 item");
            let mut got: Vec<(u32, String, u16)> = Vec::new();
            for i in 0..fetched as usize {
                let a = &*arr.add(i);
                got.push((
                    a.hServer,
                    pwstr_to_string(a.szItemID),
                    a.vtCanonicalDataType,
                ));
                CoTaskMemFree(Some(a.szItemID.0.cast()));
            }
            CoTaskMemFree(Some(arr.cast()));
            assert!(
                got.iter()
                    .any(|(h, id, vt)| *h == h1 && id == "Random.Int4" && *vt == VT_I4.0),
                "应含 Random.Int4（VT_I4）: {got:?}"
            );
            assert!(
                got.iter()
                    .any(|(h, id, vt)| *h == h2 && id == "Random.Real8" && *vt == VT_R8.0),
                "应含 Random.Real8（VT_R8）: {got:?}"
            );

            // Reset 后重新枚举应仍得到 2 个。
            iter.Reset().expect("Reset");
            iter.Next(10, &raw mut arr, &raw mut fetched)
                .expect("Next after Reset");
            assert_eq!(fetched, 2, "Reset 后应从头枚举");
            for i in 0..fetched as usize {
                CoTaskMemFree(Some((*arr.add(i)).szItemID.0.cast()));
            }
            CoTaskMemFree(Some(arr.cast()));
        }
    }

    /// `CloneGroup`：复制 group state（周期）与 items 到独立新 group。
    #[test]
    fn clone_group_copies_state_and_items() {
        use opc_da_client::bindings::da::tagOPCITEMATTRIBUTES;
        let g = new_group();
        let _h = add_item_raw(&g, "Bucket Brigade.Int4", 5);
        let name: Vec<u16> = "copy\0".encode_utf16().collect();
        let gs: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
        let iid = IOPCGroupStateMgt::IID;
        // SAFETY: gs 同进程；name/iid 有效。
        let cloned_unk =
            unsafe { gs.CloneGroup(PCWSTR(name.as_ptr()), &raw const iid) }.expect("CloneGroup");
        let cloned_gs: IOPCGroupStateMgt = cloned_unk.cast().expect("QI IOPCGroupStateMgt");
        let mut rate = 0u32;
        let mut active = BOOL::default();
        let mut nm = PWSTR::null();
        let mut tb = 0i32;
        let mut db = 0.0f32;
        let mut lc = 0u32;
        let mut hc = 0u32;
        let mut hs = 0u32;
        // SAFETY: cloned_gs 同进程；8 个 out 指针有效。
        unsafe {
            cloned_gs
                .GetState(
                    &raw mut rate,
                    &raw mut active,
                    &raw mut nm,
                    &raw mut tb,
                    &raw mut db,
                    &raw mut lc,
                    &raw mut hc,
                    &raw mut hs,
                )
                .expect("GetState");
            assert_eq!(rate, 1000, "周期应被复制");
            assert_eq!(pwstr_to_string(nm), "copy", "name 用 CloneGroup 的参数");
            CoTaskMemFree(Some(nm.0.cast()));
        }

        // items 也复制：克隆 group 的枚举器看到同一个 item。
        let im: IOPCItemMgt = cloned_unk.cast().expect("QI IOPCItemMgt");
        let iid_enum = IEnumOPCItemAttributes::IID;
        // SAFETY: im 同进程；iid_enum 有效。
        let unk =
            unsafe { im.CreateEnumerator(&raw const iid_enum) }.expect("CreateEnumerator on clone");
        let iter: IEnumOPCItemAttributes = unk.cast().expect("QI IEnumOPCItemAttributes");
        let mut arr: *mut tagOPCITEMATTRIBUTES = core::ptr::null_mut();
        let mut fetched = 0u32;
        // SAFETY: Next 分配数组，本测试释放。
        unsafe {
            iter.Next(10, &raw mut arr, &raw mut fetched).expect("Next");
            assert_eq!(fetched, 1, "克隆 group 应含 1 个 item");
            assert_eq!(
                pwstr_to_string((*arr).szItemID),
                "Bucket Brigade.Int4",
                "item id 应被复制"
            );
            CoTaskMemFree(Some((*arr).szItemID.0.cast()));
            CoTaskMemFree(Some(arr.cast()));
        }
    }

    /// `EnumConnectionPoints`：group 只暴露 1 个连接点（`IOPCDataCallback`）。
    #[test]
    fn group_enum_connection_points_lists_data_cp() {
        let g = new_group();
        let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
        // SAFETY: cpc 同进程。
        let en = unsafe { cpc.EnumConnectionPoints() }.expect("EnumConnectionPoints");
        let mut buf: [Option<IConnectionPoint>; 4] = std::array::from_fn(|_| None);
        let mut fetched = 0u32;
        // SAFETY: en 同进程；buf 容量 4。
        let hr = unsafe { en.Next(&mut buf, &raw mut fetched) };
        assert!(hr.is_ok(), "Next 应成功");
        assert_eq!(fetched, 1, "group 只有 1 个连接点");
        assert!(buf[0].is_some(), "应返回有效连接点");
    }

    // ── IOPCItemDeadbandMgt / IOPCAsyncIO3 ────────────────────────────────

    /// `IOPCItemDeadbandMgt`：设置 / 读取 / 清除 per-item deadband；未设置时回退 group 值。
    #[test]
    fn item_deadband_set_get_clear() {
        let g = new_group();
        let h1 = add_item_raw(&g, "Random.Int4", 1);
        let h2 = add_item_raw(&g, "Random.Real8", 2);
        let db: IOPCItemDeadbandMgt = g.cast().expect("QI IOPCItemDeadbandMgt");

        // 设 h1 = 12.5%。
        let pcts = [12.5f32];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: db 同进程；数组/out 指针有效。
        unsafe {
            db.SetItemDeadband(1, [h1].as_ptr(), pcts.as_ptr(), &raw mut errs)
                .expect("SetItemDeadband");
            assert_eq!(*errs, S_OK);
            CoTaskMemFree(Some(errs.cast()));
        }

        // 读 [h1, h2]：h1=12.5，h2 回退 group 值（new_group 的 percent_deadband = 0.0）。
        let handles = [h1, h2];
        let mut got: *mut f32 = core::ptr::null_mut();
        let mut errs2: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上；out 数组由 GetItemDeadband 分配。
        unsafe {
            db.GetItemDeadband(2, handles.as_ptr(), &raw mut got, &raw mut errs2)
                .expect("GetItemDeadband");
            assert_eq!(*errs2.add(0), S_OK);
            assert_eq!(*errs2.add(1), S_OK);
            assert!((*got.add(0) - 12.5).abs() < f32::EPSILON, "h1 应为 12.5%");
            assert!((*got.add(1) - 0.0).abs() < f32::EPSILON, "h2 回退 group 值");
            CoTaskMemFree(Some(got.cast()));
            CoTaskMemFree(Some(errs2.cast()));
        }

        // 未知 handle → E_INVALIDARG。
        let mut errs3: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            db.SetItemDeadband(1, [9999u32].as_ptr(), pcts.as_ptr(), &raw mut errs3)
                .expect("SetItemDeadband unknown");
            assert_eq!(*errs3, E_INVALIDARG);
            CoTaskMemFree(Some(errs3.cast()));
        }

        // 清除后再读：回退 group 值。
        let mut errs4: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            db.ClearItemDeadband(1, [h1].as_ptr(), &raw mut errs4)
                .expect("ClearItemDeadband");
            assert_eq!(*errs4, S_OK);
            CoTaskMemFree(Some(errs4.cast()));
        }
        let mut got2: *mut f32 = core::ptr::null_mut();
        let mut errs5: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            db.GetItemDeadband(1, [h1].as_ptr(), &raw mut got2, &raw mut errs5)
                .expect("GetItemDeadband after clear");
            assert!((*got2 - 0.0).abs() < f32::EPSILON, "清除后应回退 group 值");
            CoTaskMemFree(Some(got2.cast()));
            CoTaskMemFree(Some(errs5.cast()));
        }
    }

    /// `IOPCAsyncIO3::WriteVQT`：写同步完成、`ppErrors` 全 `E_PENDING`、值已落库。
    #[test]
    fn async_io3_write_vqt_writes_value() {
        let g = new_group();
        let h = add_item_raw(&g, "Bucket Brigade.Int4", 3);
        let aio3: IOPCAsyncIO3 = g.cast().expect("QI IOPCAsyncIO3");
        let mut value = VARIANT::default();
        // SAFETY: 构造 VT_I4 标量 VARIANT（无堆资源）。
        unsafe {
            (*value.Anonymous.Anonymous).vt = VT_I4;
            (*value.Anonymous.Anonymous).Anonymous.lVal = 88;
        }
        let vqt = [tagOPCITEMVQT {
            vDataValue: value,
            bQualitySpecified: BOOL::from(false),
            wQuality: 0,
            wReserved: 0,
            bTimeStampSpecified: BOOL::from(false),
            dwReserved: 0,
            ftTimeStamp: FILETIME::default(),
        }];
        let handles = [h];
        let mut cancel_id = 0u32;
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: aio3 同进程；数组/out 指针有效。
        unsafe {
            aio3.WriteVQT(
                1,
                handles.as_ptr(),
                vqt.as_ptr(),
                555,
                &raw mut cancel_id,
                &raw mut errs,
            )
            .expect("AsyncIO3::WriteVQT");
            assert_ne!(cancel_id, 0, "cancel id 应非 0");
            assert_eq!(*errs, E_PENDING, "异步写 ppErrors 应为 E_PENDING");
            CoTaskMemFree(Some(errs.cast()));
        }
        // 值已写入：同步回读 88。
        let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
        let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
        let mut rerrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sync 同进程；states/rerrs 由 Read 写入。
        unsafe {
            sync.Read(
                OPC_DS_DEVICE,
                1,
                handles.as_ptr(),
                &raw mut states,
                &raw mut rerrs,
            )
            .expect("Read");
            let s = &*states;
            assert_eq!(
                (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
                88,
                "WriteVQT 的值应已落库"
            );
            CoTaskMemFree(Some(states.cast()));
            CoTaskMemFree(Some(rerrs.cast()));
        }
    }

    /// `IOPCAsyncIO3::RefreshMaxAge`：等价 `Refresh2`，返回非 0 cancel id。
    #[test]
    fn async_io3_refresh_max_age_returns_cancel_id() {
        let g = new_group();
        let _h = add_item_raw(&g, "Random.Int4", 1);
        let aio3: IOPCAsyncIO3 = g.cast().expect("QI IOPCAsyncIO3");
        // SAFETY: aio3 同进程；参数为标量。
        let cancel_id = unsafe { aio3.RefreshMaxAge(500, 777) }.expect("RefreshMaxAge");
        assert_ne!(cancel_id, 0, "应返回非 0 cancel id");
    }

    /// `IOPCItemSamplingMgt`：采样率设置/读取/清除、缓冲开关往返、未知 handle 拒绝。
    #[test]
    fn item_sampling_rate_and_buffer_enable() {
        let g = new_group();
        let h1 = add_item_raw(&g, "Random.Int4", 1);
        let sm: IOPCItemSamplingMgt = g.cast().expect("QI IOPCItemSamplingMgt");

        // 设置 250ms：revised 回传请求值。
        let requested = [250u32];
        let mut revised: *mut u32 = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: sm 同进程；数组/out 指针有效。
        unsafe {
            sm.SetItemSamplingRate(
                1,
                [h1].as_ptr(),
                requested.as_ptr(),
                &raw mut revised,
                &raw mut errs,
            )
            .expect("SetItemSamplingRate");
            assert_eq!(*errs, S_OK);
            assert_eq!(*revised, 250, "revised = requested");
            CoTaskMemFree(Some(revised.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }

        // 读取：250ms。
        let mut got: *mut u32 = core::ptr::null_mut();
        let mut errs2: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上；out 数组由 GetItemSamplingRate 分配。
        unsafe {
            sm.GetItemSamplingRate(1, [h1].as_ptr(), &raw mut got, &raw mut errs2)
                .expect("GetItemSamplingRate");
            assert_eq!(*errs2, S_OK);
            assert_eq!(*got, 250, "应回读 250ms");
            CoTaskMemFree(Some(got.cast()));
            CoTaskMemFree(Some(errs2.cast()));
        }

        // 未知 handle → E_INVALIDARG。
        let mut revised_bad: *mut u32 = core::ptr::null_mut();
        let mut errs3: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            sm.SetItemSamplingRate(
                1,
                [9999u32].as_ptr(),
                requested.as_ptr(),
                &raw mut revised_bad,
                &raw mut errs3,
            )
            .expect("SetItemSamplingRate unknown");
            assert_eq!(*errs3, E_INVALIDARG);
            CoTaskMemFree(Some(revised_bad.cast()));
            CoTaskMemFree(Some(errs3.cast()));
        }

        // 清除 → 读回 0（= 沿用 group 周期）。
        let mut errs4: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            sm.ClearItemSamplingRate(1, [h1].as_ptr(), &raw mut errs4)
                .expect("ClearItemSamplingRate");
            assert_eq!(*errs4, S_OK);
            CoTaskMemFree(Some(errs4.cast()));
        }
        let mut got2: *mut u32 = core::ptr::null_mut();
        let mut errs5: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            sm.GetItemSamplingRate(1, [h1].as_ptr(), &raw mut got2, &raw mut errs5)
                .expect("GetItemSamplingRate after clear");
            assert_eq!(*got2, 0, "清除后应为 0");
            CoTaskMemFree(Some(got2.cast()));
            CoTaskMemFree(Some(errs5.cast()));
        }

        // 缓冲开关往返：默认 true → 关 → 读 false。
        let mut berrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            sm.SetItemBufferEnable(
                1,
                [h1].as_ptr(),
                [BOOL::from(false)].as_ptr(),
                &raw mut berrs,
            )
            .expect("SetItemBufferEnable");
            assert_eq!(*berrs, S_OK);
            CoTaskMemFree(Some(berrs.cast()));
        }
        let mut flags: *mut BOOL = core::ptr::null_mut();
        let mut berrs2: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            sm.GetItemBufferEnable(1, [h1].as_ptr(), &raw mut flags, &raw mut berrs2)
                .expect("GetItemBufferEnable");
            assert_eq!(*berrs2, S_OK);
            assert!(!(*flags).as_bool(), "关闭后应回读 false");
            CoTaskMemFree(Some(flags.cast()));
            CoTaskMemFree(Some(berrs2.cast()));
        }
    }

    // ── A 类修复回归 ──────────────────────────────────────────────────────

    /// A3：`SetState` 请求低于服务端下限的周期 → 按 `MIN_UPDATE_RATE_MS` 修订并回读。
    #[test]
    fn set_state_clamps_update_rate_to_minimum() {
        let g = new_group();
        let mgt: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
        let requested = 1u32;
        let mut revised = 0u32;
        // SAFETY: mgt 同进程；指针有效；其余 in 指针 null=不改。
        unsafe {
            mgt.SetState(
                &raw const requested,
                &raw mut revised,
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null(),
            )
            .expect("SetState");
        }
        assert_eq!(revised, MIN_UPDATE_RATE_MS, "1ms 请求应被修订为最小周期");
        let mut rate = 0u32;
        let mut active = BOOL::default();
        let mut name = PWSTR::null();
        let mut tb = 0i32;
        let mut pd = 0.0f32;
        let mut lc = 0u32;
        let mut hc = 0u32;
        let mut hs = 0u32;
        // SAFETY: mgt 同进程；8 个 out 指针有效。
        unsafe {
            mgt.GetState(
                &raw mut rate,
                &raw mut active,
                &raw mut name,
                &raw mut tb,
                &raw mut pd,
                &raw mut lc,
                &raw mut hc,
                &raw mut hs,
            )
            .expect("GetState");
            assert_eq!(rate, MIN_UPDATE_RATE_MS, "GetState 应回读修订后的周期");
            CoTaskMemFree(Some(name.0.cast()));
        }
    }

    /// A5：`CloneGroup` 复制 `keep_alive` 与 `enabled`。
    #[test]
    fn clone_group_copies_keep_alive_and_enabled() {
        let g = new_group();
        let _h = add_item_raw(&g, "Random.Int4", 1);
        let gs2: IOPCGroupStateMgt2 = g.cast().expect("QI IOPCGroupStateMgt2");
        let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
        // SAFETY: 同进程；标量参数。
        unsafe {
            gs2.SetKeepAlive(5000).expect("SetKeepAlive");
            async2.SetEnable(false).expect("SetEnable(false)");
        }
        let gs: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
        let name: Vec<u16> = "copy-ka ".encode_utf16().collect();
        // SAFETY: gs 同进程；name/riid 有效。
        let cloned = unsafe { gs.CloneGroup(PCWSTR(name.as_ptr()), &IOPCGroupStateMgt::IID) }
            .expect("CloneGroup");
        let c_gs2: IOPCGroupStateMgt2 = cloned.cast().expect("QI cloned IOPCGroupStateMgt2");
        let c_async2: IOPCAsyncIO2 = cloned.cast().expect("QI cloned IOPCAsyncIO2");
        // SAFETY: 同上。
        unsafe {
            assert_eq!(
                c_gs2.GetKeepAlive().expect("GetKeepAlive"),
                5000,
                "keep_alive 应被复制"
            );
            assert!(
                !c_async2.GetEnable().expect("GetEnable").as_bool(),
                "enabled 应被复制"
            );
        }
    }

    /// A2：`Refresh2` 返回的 cancel id 可被 `Cancel2` 取消（取消成功则不再投递回调）。
    #[test]
    fn cancel2_cancels_refresh2() {
        use windows::Win32::System::Com::IConnectionPointContainer;
        let g = new_group();
        let _h = add_item_raw(&g, "Random.Int4", 1);
        let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let sink: IOPCDataCallback = CapturingSink {
            last: Arc::clone(&last),
            last_read: Arc::clone(&last_read),
        }
        .into();
        let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
        let iid_dc = IOPCDataCallback::IID;
        // SAFETY: cpc 同进程；iid_dc 有效 GUID。
        let cp =
            unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
        let sink_unk: IUnknown = sink.cast().expect("cast IUnknown");
        // SAFETY: cp/sink_unk 有效。
        let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

        let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
        // SAFETY: async2 同进程；标量参数。
        let cancel_id = unsafe { async2.Refresh2(OPC_DS_DEVICE, 4242) }.expect("Refresh2");
        let cancelled = unsafe { async2.Cancel2(cancel_id) };
        if cancelled.is_ok() {
            // 取消成功：确认没有迟到回调。
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(
                locked(&last).is_none(),
                "已取消的 Refresh2 不应再投递 OnDataChange"
            );
        } else {
            // worker 先完成（极端竞态）：应能等到回调。
            let mut got = false;
            for _ in 0..100 {
                if locked(&last).is_some() {
                    got = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(got, "未取消成功的 Refresh2 应投递 OnDataChange");
        }
    }

    // ── B 类修复回归 ──────────────────────────────────────────────────────

    /// B2/B3：额外 in 指针缺失时返回 E_POINTER，且不写出（泄漏）任何 out 数组。
    #[test]
    fn missing_required_in_pointers_leave_out_null() {
        let g = new_group();
        let h = add_item_raw(&g, "Random.Int4", 1);
        let handles = [h];
        // SAFETY: 下面各调用均传 null 的必需 in 指针（应被拒）；out 指针有效。
        unsafe {
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let r = g.SetDatatypes(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
            assert!(r.is_err());
            assert!(errs.is_null(), "SetDatatypes: 失败时 pperrors 应置 null");

            let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let r = sync2.WriteVQT(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
            assert!(r.is_err());
            assert!(errs.is_null(), "WriteVQT: 失败时 pperrors 应置 null");

            let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let mut cancel = 0u32;
            let r = async2.Write(
                1,
                handles.as_ptr(),
                core::ptr::null(),
                7,
                &raw mut cancel,
                &raw mut errs,
            );
            assert!(r.is_err());
            assert!(errs.is_null(), "AsyncIO2::Write: 失败时 pperrors 应置 null");

            let aio3: IOPCAsyncIO3 = g.cast().expect("QI IOPCAsyncIO3");
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let mut cancel = 0u32;
            let r = aio3.WriteVQT(
                1,
                handles.as_ptr(),
                core::ptr::null(),
                8,
                &raw mut cancel,
                &raw mut errs,
            );
            assert!(r.is_err());
            assert!(
                errs.is_null(),
                "AsyncIO3::WriteVQT: 失败时 pperrors 应置 null"
            );

            let db: IOPCItemDeadbandMgt = g.cast().expect("QI IOPCItemDeadbandMgt");
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let r = db.SetItemDeadband(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
            assert!(r.is_err());
            assert!(errs.is_null(), "SetItemDeadband: 失败时 pperrors 应置 null");

            let sm: IOPCItemSamplingMgt = g.cast().expect("QI IOPCItemSamplingMgt");
            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let mut revised: *mut u32 = core::ptr::null_mut();
            let r = sm.SetItemSamplingRate(
                1,
                handles.as_ptr(),
                core::ptr::null(),
                &raw mut revised,
                &raw mut errs,
            );
            assert!(r.is_err());
            assert!(errs.is_null() && revised.is_null());

            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let r =
                sm.GetItemSamplingRate(1, handles.as_ptr(), core::ptr::null_mut(), &raw mut errs);
            assert!(r.is_err());
            assert!(errs.is_null());

            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let r = sm.SetItemBufferEnable(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
            assert!(r.is_err());
            assert!(errs.is_null());

            let mut errs: *mut HRESULT = core::ptr::null_mut();
            let r =
                sm.GetItemBufferEnable(1, handles.as_ptr(), core::ptr::null_mut(), &raw mut errs);
            assert!(r.is_err());
            assert!(errs.is_null());
        }
    }

    /// B6：NaN deadband 被逐项拒绝（E_INVALIDARG），不写入。
    #[test]
    fn item_deadband_rejects_nan() {
        let g = new_group();
        let h = add_item_raw(&g, "Random.Int4", 1);
        let db: IOPCItemDeadbandMgt = g.cast().expect("QI IOPCItemDeadbandMgt");
        let pcts = [f32::NAN];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；数组/out 指针有效。
        unsafe {
            db.SetItemDeadband(1, [h].as_ptr(), pcts.as_ptr(), &raw mut errs)
                .expect("SetItemDeadband");
            assert_eq!(*errs, E_INVALIDARG, "NaN 应被拒");
            CoTaskMemFree(Some(errs.cast()));
        }
        let mut got: *mut f32 = core::ptr::null_mut();
        let mut errs2: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上。
        unsafe {
            db.GetItemDeadband(1, [h].as_ptr(), &raw mut got, &raw mut errs2)
                .expect("GetItemDeadband");
            assert!(
                (*got - 0.0).abs() < f32::EPSILON,
                "NaN 不应写入（仍为 group 值）"
            );
            CoTaskMemFree(Some(got.cast()));
            CoTaskMemFree(Some(errs2.cast()));
        }
    }
}
