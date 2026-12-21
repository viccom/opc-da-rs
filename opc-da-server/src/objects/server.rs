//! Server 对象——OPC DA Server COM 对象。
//!
//! 实现 OPC DA 2.0/3.0 Server 侧接口：`IOPCServer` / `IOPCCommon` /
//! `IConnectionPointContainer` / `IOPCItemProperties` / `IOPCBrowseServerAddressSpace` /
//! `IOPCServerPublicGroups` / `IOPCItemIO` / `IOPCBrowse`。不实现 DA 1.0 的
//! `IOPCAsyncIO` / `IDataObject`；精确协议覆盖见 crate `README.md` 的 *Protocol coverage*。
//!
//! `IOPCServer`：`AddGroup` / `RemoveGroup` / `GetStatus`（group_count 接实际计数）/
//! `GetGroupByName` / `CreateGroupEnumerator` / `GetErrorString` 已实装。
//! `IOPCServerPublicGroups`：`GetPublicGroupByName` / `RemovePublicGroup`（public 注册表见
//! [`crate::objects::public_groups`]）。`IOPCItemIO`：`Read` / `WriteVQT`（DA 3.0 免建组直读）。
//! `IConnectionPointContainer`：`FindConnectionPoint`（IOPCShutdown）与
//! `EnumConnectionPoints` 均已实装。
//! `IOPCBrowseServerAddressSpace`（M6）：flat 命名空间 browse（`QueryOrganization` /
//! `BrowseOPCItemIDs` / `GetItemID` / `ChangeBrowsePosition` / `BrowseAccessPaths`）已实装。
//! `IOPCItemProperties`（M7a）：`QueryAvailableProperties` / `GetItemProperties` /
//! `LookupItemIDs` 已实装（必需 4 属性 + TIMESTAMP/可选 EU/description/units/scan rate）。
//! `IOPCCommon`（M7b）：`GetErrorString` 已实装（HRESULT→描述串）；
//! `SetLocaleID` / `GetLocaleID` / `QueryAvailableLocaleIDs` / `SetClientName` 简化实装。

use std::collections::HashMap;
use std::mem::size_of;
use std::ptr::copy_nonoverlapping;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FILETIME, S_OK,
};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, CoTaskMemFree, IConnectionPoint, IConnectionPointContainer,
    IConnectionPointContainer_Impl, IEnumConnectionPoints, IEnumString,
};
use windows::Win32::System::Variant::{VARIANT, VariantClear};
use windows::core::{
    BOOL, Error, GUID, HRESULT, IUnknown, Interface, OutRef, PCWSTR, PWSTR, Result, implement,
};

use opc_da_client::bindings::comn::{IOPCCommon, IOPCCommon_Impl, IOPCShutdown};
use opc_da_client::bindings::da::{
    IOPCBrowse, IOPCBrowse_Impl, IOPCBrowseServerAddressSpace, IOPCBrowseServerAddressSpace_Impl,
    IOPCItemIO, IOPCItemIO_Impl, IOPCItemProperties, IOPCItemProperties_Impl, IOPCServer,
    IOPCServer_Impl, IOPCServerPublicGroups, IOPCServerPublicGroups_Impl, OPC_BRANCH,
    OPC_BROWSE_DOWN, OPC_BROWSE_HASCHILDREN, OPC_BROWSE_TO, OPC_BROWSE_UP, OPC_ENUM_ALL,
    OPC_ENUM_ALL_CONNECTIONS, OPC_ENUM_PRIVATE, OPC_ENUM_PRIVATE_CONNECTIONS, OPC_ENUM_PUBLIC,
    OPC_ENUM_PUBLIC_CONNECTIONS, OPC_LEAF, OPC_NS_FLAT, OPC_NS_HIERARCHIAL, OPC_PROPERTY_QUALITY,
    OPC_PROPERTY_VALUE, OPC_READABLE, OPC_STATUS_RUNNING, OPC_WRITEABLE, tagOPCBROWSEDIRECTION,
    tagOPCBROWSEELEMENT, tagOPCBROWSEFILTER, tagOPCBROWSETYPE, tagOPCENUMSCOPE,
    tagOPCITEMPROPERTIES, tagOPCITEMPROPERTY, tagOPCITEMVQT, tagOPCNAMESPACETYPE,
    tagOPCSERVERSTATUS,
};

use crate::data_source::{DataSource, NsNode, NsOrganization, now_filetime};
use crate::objects::group::{
    CloneRegistrar, ClonedGroupRegistration, GroupInner, clamp_deadband_pct,
};
use crate::objects::opc_error::{
    OPC_E_BADRIGHTS, OPC_E_BADTYPE, OPC_E_INVALID_PID, OPC_E_INVALIDCONTINUATIONPOINT,
    OPC_E_INVALIDHANDLE, OPC_E_UNKNOWNITEMID, OPC_E_UNKNOWNPATH, OPC_S_INUSE, map_write_error,
};
use crate::objects::{
    ConnectionPoint, ConnectionPointContainerHandle, GroupObj, StringEnum, pwstr_to_string,
};

/// OPC DA Server COM 对象。
///
/// 持有 group 注册表（`inner`）+ 数据源（`data_source`，`AddGroup` 时克隆给新建 Group）+
/// shutdown 连接点（`shutdown_cp`，client `Advise` `IOPCShutdown` 于此——M5 实装暴露）。
#[implement(
    IOPCServer,
    IOPCCommon,
    IOPCServerPublicGroups,
    IConnectionPointContainer,
    IOPCItemProperties,
    IOPCItemIO,
    IOPCBrowse,
    IOPCBrowseServerAddressSpace
)]
pub struct ServerObj {
    inner: Arc<Mutex<ServerInner>>,
    data_source: Arc<dyn DataSource>,
    /// 进程启动时刻（构造时记录一次；`GetStatus::ftStartTime` 固定填此，client 据此算 uptime）。
    start_time: FILETIME,
    /// shutdown sink 连接点（`IConnectionPoint` 接口，指向 `ConnectionPoint<IOPCShutdown>`
    /// COM 对象，refcount 由 COM 自管）。`FindConnectionPoint(IOPCShutdown)` 返回它的 clone。
    shutdown_cp: IConnectionPoint,
    /// shutdown 连接点的 sink 表共享句柄（`cookie → GIT cookie`）。进程关停时
    /// [`notify_all_shutdown`] 经 GIT 取 proxy 调 `ShutdownRequest`。
    shutdown_sinks: ShutdownSinkMap,
    /// shutdown `IConnectionPoint` 的 container 弱引用槽（构造后回填，供
    /// `GetConnectionPointContainer` 反向查询）。
    shutdown_cp_container: ConnectionPointContainerHandle,
}

/// shutdown sink 表的共享句柄（`cookie → GIT cookie`）。
type ShutdownSinkMap = Arc<Mutex<HashMap<u32, u32>>>;

/// sink 表的弱引用（关停广播遍历用；不延长 ServerObj 生命周期）。
type ShutdownSinkMapWeak = Weak<Mutex<HashMap<u32, u32>>>;

/// 进程内所有 ServerObj 的 shutdown sink 表（`Weak`——不延长对象生命周期）。
///
/// DCOM 可能为每个 client 激活独立的 ServerObj，故关停时需遍历全部；`ServerObj` 析构后
/// 由 [`notify_all_shutdown`] 顺带清理失效项。
static SHUTDOWN_SINKS: Mutex<Vec<ShutdownSinkMapWeak>> = Mutex::new(Vec::new());

/// 向所有已 `Advise` 了 `IOPCShutdown` 的客户端广播关停通知。
///
/// 由进程关停路径（Ctrl+C / service stop）在撤销 class object 前调用；`reason` 会作为
/// `ShutdownRequest` 的 `szReason` 传给每个 sink。无 sink 或 GIT 不可用时静默（降级）。
pub fn notify_all_shutdown(reason: &str) {
    let maps: Vec<ShutdownSinkMap> = {
        let mut reg = locked(&SHUTDOWN_SINKS);
        reg.retain(|w| w.strong_count() > 0);
        reg.iter().filter_map(Weak::upgrade).collect()
    };
    let total: usize = maps.iter().map(|m| locked(m).len()).sum();
    tracing::info!(sinks = total, reason, "broadcasting shutdown notification");
    for map in maps {
        let sinks = crate::objects::publisher::shutdown_sinks(&map);
        crate::objects::publisher::push_shutdown(&sinks, reason);
    }
}

impl ServerObj {
    /// 新建 Server（空 group 注册表 + `SimDataSource` + 空 shutdown cp）。仅测试便捷用。
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_data_source(Arc::new(crate::data_source::SimDataSource::new()))
    }

    /// 新建 Server 并注入指定数据源（测试注入 `GeneratedDataSource` 验 hierarchical browse；
    /// 未来 bin 入口按配置选数据源时复用）。
    pub(crate) fn with_data_source(data_source: Arc<dyn DataSource>) -> Self {
        // sinks 表需在连接点转成 IConnectionPoint 接口前取出（与 GroupObj 同法）。
        let cp = ConnectionPoint::<IOPCShutdown>::new();
        let shutdown_sinks = cp.sinks_arc();
        let shutdown_cp_container = cp.container_handle();
        locked(&SHUTDOWN_SINKS).push(Arc::downgrade(&shutdown_sinks));
        Self {
            inner: Arc::new(Mutex::new(ServerInner::new())),
            data_source,
            start_time: now_filetime(),
            shutdown_cp: cp.into(),
            shutdown_sinks,
            shutdown_cp_container,
        }
    }

    /// shutdown 连接点的 container 弱引用槽句柄（`Factory::CreateInstance` 在对象转成
    /// `IConnectionPointContainer` 后回填）。
    pub(crate) fn shutdown_cp_container_handle(&self) -> ConnectionPointContainerHandle {
        self.shutdown_cp_container.clone()
    }

    /// 只向本 ServerObj 的客户端发关停通知（测试/定制关停路径用）。
    pub fn notify_shutdown(&self, reason: &str) {
        let sinks = crate::objects::publisher::shutdown_sinks(&self.shutdown_sinks);
        crate::objects::publisher::push_shutdown(&sinks, reason);
    }
}

/// IOPCCommon 支持的 locale：0（系统默认）+ en-US(1033)。错误串/属性描述目前仅英文。
const SUPPORTED_LOCALE_IDS: [u32; 2] = [0, 1033];

/// Server 的可变状态（group 注册表 + handle 分配器）。`Mutex` 守护，跨 COM 调用线程。
struct ServerInner {
    /// `hServerGroup -> GroupObj` 的 IUnknown（server 持引用，防 client 释放后过早 drop）。
    groups: HashMap<u32, IUnknown>,
    /// `hServerGroup -> GroupObj` 的共享内部状态（实时读名字 / 估算带宽；`SetName` 改名后
    /// 无需同步索引——旧实现用静态 `name → handle` 表，改名后会陈旧）。
    group_inners: HashMap<u32, Arc<Mutex<GroupInner>>>,
    /// server handle → `GroupObj` 的 sched_key（public group 注册表主键；注销时用）。
    group_keys: HashMap<u32, u32>,
    next_handle: u32,
    /// hierarchical browse 当前位置（分支名栈，root = 空）。`ChangeBrowsePosition` 维护。
    /// `Mutex` 串行化（browse position 是 per-ServerObj 的；browse 非高频，串行可接受）。
    browse_pos: Vec<String>,
    /// `IOPCCommon::SetLocaleID` 设的 locale（0 = 系统默认）。
    locale: u32,
    /// `IOPCCommon::SetClientName` 设的 client 名（诊断用）。
    client_name: String,
}

#[allow(clippy::non_send_fields_in_send_ty)] // IUnknown MTA 句柄（见下方 SAFETY）
// SAFETY: ServerInner 只持有 MTA COM 接口句柄（IUnknown）与纯 Rust 状态；所有访问都在
// `Mutex<ServerInner>` 内。CloneGroup 注册回调需要与 COM 调用线程共享该 Mutex（同一 MTA
// 约定，同 `public_groups::SharedUnknown`），故向编译器显式承诺 Send。
unsafe impl Send for ServerInner {}

/// `ServerObj` 释放时注销它登记过的 public group。
///
/// 注册表持有 group 的 `IUnknown`（AddRef），若不注销，group 对象会因这条引用永不释放
/// （`GroupObj::Drop` 不执行 → 调度任务与 GIT cookie 泄漏）。这里在 `groups` 表 drop 之前
/// 先撤登记，让引用计数能归零。
impl Drop for ServerObj {
    fn drop(&mut self) {
        let keys: Vec<u32> = locked(&self.inner).group_keys.values().copied().collect();
        let count = keys.len();
        for key in keys {
            crate::objects::public_groups::unregister(key);
        }
        tracing::debug!(
            groups = count,
            "ServerObj dropped; public groups unregistered"
        );
    }
}

impl ServerInner {
    fn new() -> Self {
        Self {
            groups: HashMap::new(),
            group_inners: HashMap::new(),
            group_keys: HashMap::new(),
            next_handle: 1,
            browse_pos: Vec::new(),
            locale: 0,
            client_name: String::new(),
        }
    }

    /// 分配下一个未用的 server group handle（0 永不返回——0 = 无效）。
    fn alloc_handle(&mut self) -> u32 {
        loop {
            let h = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1);
            if h != 0 && !self.groups.contains_key(&h) {
                return h;
            }
        }
    }
}

/// 取锁；mutex poison 时返回 guard（不 panic）。poison 表示持锁线程曾 panic；本模块锁内
/// 不执行会 panic 的操作，故继续而非传播 panic（遵循 CLAUDE.md "禁止 panic"）。
fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `HRESULT` → 可读描述串（`IOPCCommon::GetErrorString` 用）。
#[allow(clippy::cast_sign_loss)] // i32→u32 bit 重解释（HRESULT 失败码 hex 显示）
fn error_string(hr: HRESULT) -> String {
    let core = match hr {
        S_OK => "Success",
        E_NOTIMPL => "Not implemented",
        E_INVALIDARG => "Invalid argument",
        E_POINTER => "Invalid pointer",
        E_OUTOFMEMORY => "Out of memory",
        OPC_E_INVALIDHANDLE => "Invalid item/group handle",
        OPC_E_BADTYPE => "Bad data type",
        OPC_E_BADRIGHTS => "Access rights do not allow the operation",
        OPC_E_UNKNOWNITEMID => "Unknown item ID",
        OPC_E_UNKNOWNPATH => "Unknown access path",
        OPC_E_INVALID_PID => "Invalid property ID",
        OPC_E_INVALIDCONTINUATIONPOINT => "Invalid continuation point",
        _ => return format!("HRESULT 0x{:08X}", hr.0 as u32),
    };
    core.to_string()
}

/// `HRESULT` → `CoTaskMemAlloc` wide `PWSTR`（`IOPCServer::GetErrorString` 与
/// `IOPCCommon::GetErrorString` 共用；所有权交 client，client `CoTaskMemFree`）。
fn error_string_pwstr(hr: HRESULT) -> Result<PWSTR> {
    let msg = error_string(hr);
    let w: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: CoTaskMemAlloc w.len()*2 字节；失败 null。
    let ptr = unsafe { CoTaskMemAlloc(w.len() * 2) }.cast::<u16>();
    if ptr.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    // SAFETY: ptr 刚分配足够空间；拷贝描述串 wide（含 null）。
    unsafe {
        copy_nonoverlapping(w.as_ptr(), ptr, w.len());
    }
    Ok(PWSTR(ptr))
}

impl IOPCServer_Impl for ServerObj_Impl {
    fn AddGroup(
        &self,
        szname: &PCWSTR,
        bactive: BOOL,
        dwrequestedupdaterate: u32,
        hclientgroup: u32,
        ptimebias: *const i32,
        ppercentdeadband: *const f32,
        dwlcid: u32,
        phservergroup: *mut u32,
        previsedupdaterate: *mut u32,
        riid: *const GUID,
        ppunk: OutRef<'_, IUnknown>,
    ) -> Result<()> {
        if phservergroup.is_null() || ppunk.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        // group state 初值：name/active 取参数；time_bias/percent_deadband 可选（非 null 取值）。
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        let active = bactive.as_bool();
        // SAFETY: ptimebias / ppercentdeadband 为 COM in 指针（调用方契约：非 null 时有效）。
        let time_bias = unsafe { ptimebias.as_ref().copied() }.unwrap_or(0);
        let percent_deadband = match unsafe { ppercentdeadband.as_ref().copied() } {
            Some(pct) => clamp_deadband_pct(pct).ok_or_else(|| Error::from(E_INVALIDARG))?,
            None => 0.0,
        };
        tracing::debug!(
            method = "AddGroup",
            name = %name,
            active,
            requested_rate_ms = dwrequestedupdaterate,
            deadband_pct = percent_deadband,
            locale = dwlcid,
            h_client_group = hclientgroup,
        );
        let mut raw: *mut core::ffi::c_void = core::ptr::null_mut();
        // 服务端最小更新周期：低于该值的请求按下限修订后返回（OPC DA 规范允许 server 修订）。
        let revised_rate = dwrequestedupdaterate.max(crate::objects::group::MIN_UPDATE_RATE_MS);
        if revised_rate != dwrequestedupdaterate {
            tracing::debug!(
                method = "AddGroup",
                requested_rate_ms = dwrequestedupdaterate,
                revised_rate_ms = revised_rate,
                "requested update rate below server minimum; revised"
            );
        }
        {
            let mut inner = locked(&self.inner);
            let h = inner.alloc_handle();
            // 创建 GroupObj（DataSource + group state 初值，含 h_server=h）。
            let mut group_obj = GroupObj::new(
                self.data_source.clone(),
                name.clone(),
                active,
                revised_rate,
                time_bias,
                percent_deadband,
                dwlcid,
                hclientgroup,
                h,
            );
            // 注入 clone 注册回调：CloneGroup 产物登记回本 ServerObj（可枚举/按名查/RemoveGroup）。
            let server_inner = Arc::downgrade(&self.inner);
            let registrar: CloneRegistrar = Arc::new(move |reg: ClonedGroupRegistration| {
                let Some(server) = server_inner.upgrade() else {
                    return;
                };
                let unk = reg.unk.clone();
                {
                    let mut inner = locked(&server);
                    inner.groups.insert(reg.h_server_group, unk.clone());
                    inner.group_inners.insert(reg.h_server_group, reg.inner);
                    inner.group_keys.insert(reg.h_server_group, reg.sched_key);
                }
                // registry 是独立锁：放在 server inner 锁外（锁序与 AddGroup 一致）。
                crate::objects::public_groups::register(reg.sched_key, reg.name, unk);
            });
            group_obj.set_clone_registrar(registrar);
            // 进程级 public group 注册表的主键（group 内部自增，跨 ServerObj 唯一）。
            let sched_key = group_obj.sched_key();
            let inner_arc = group_obj.inner_arc();
            let data_cp_container = group_obj.data_cp_container_handle();
            let group_unk: IUnknown = group_obj.into();
            // group 已转为 COM 对象：回填 data_cp 的 container 弱引用（GetConnectionPointContainer）。
            if let Ok(container) = group_unk.cast::<IConnectionPointContainer>() {
                data_cp_container.attach(&container);
            }
            // client 传 riid（通常 IID_IOPCItemMgt）——QI 到该接口返回对应 vtable 指针。
            // SAFETY: riid 调用方提供；query 成功填 raw + AddRef，失败 raw 不改。
            let hr = unsafe { group_unk.query(riid, &raw mut raw) };
            if hr != S_OK || raw.is_null() {
                // QI 失败：group_unk drop（未 insert），不占注册表槽。
                // SAFETY: riid 已在上方校验非 null。
                let riid_copy = unsafe { *riid };
                tracing::error!(method = "AddGroup", riid = ?riid_copy, error = "QI failed");
                return Err(E_NOINTERFACE.into());
            }
            // 注册 group：server 持 group_unk（client 释放后仍存活到 RemoveGroup）。
            // `clone` 留给 inner.groups，原值随后给 public 注册表（registry 持 AddRef）。
            inner.groups.insert(h, group_unk.clone());
            inner.group_inners.insert(h, inner_arc);
            inner.group_keys.insert(h, sched_key);
            tracing::debug!(
                method = "AddGroup",
                result = "ok",
                h_server_group = h,
                client = %inner.client_name
            );
            drop(inner);
            // public group 注册表登记放锁外：registry 是独立锁，避免 inner → registry 嵌套
            //（保持「一次只持一把锁」；group 侧 `MoveToPublic` 只翻自己的标志，不反向引用 server）。
            crate::objects::public_groups::register(sched_key, name, group_unk);
            // SAFETY: phservergroup 非空（上面校验）；h 为 u32 副本，锁已释放仍有效。
            unsafe { *phservergroup = h };
        }
        // SAFETY: raw 非 null（上面校验）；from_raw 包成 IUnknown，ABI 指向 riid vtable。
        let requested = unsafe { IUnknown::from_raw(raw) };
        // OutRef::write 用 transmute_copy + forget：把 requested 的 ABI（riid 指针）写入
        // ppunk，forget 避免局部 Release——该引用转交给 client。
        ppunk.write(Some(requested))?;
        if !previsedupdaterate.is_null() {
            // SAFETY: previsedupdaterate 非空时为调用方 out 值。
            unsafe { *previsedupdaterate = revised_rate };
        }
        Ok(())
    }

    fn GetErrorString(&self, dwerror: HRESULT, _dwlocale: u32) -> Result<PWSTR> {
        // 与 IOPCCommon::GetErrorString 一致；dwlocale 忽略（错误串固定英文）。
        error_string_pwstr(dwerror)
    }

    fn GetGroupByName(&self, szname: &PCWSTR, riid: *const GUID) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(E_POINTER.into());
        }
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        // 实时比较各 group 的当前名字（`SetName` 改名后立即生效，不再有陈旧索引）。
        // 锁顺序：server inner → group inner（group 侧从不反向取 server 锁，无环）。
        let group = {
            let inner = locked(&self.inner);
            let mut found: Option<u32> = None;
            for (h, g_inner) in &inner.group_inners {
                if locked(g_inner).name() == name {
                    found = Some(*h);
                    break;
                }
            }
            let Some(h) = found else {
                tracing::debug!(method = "GetGroupByName", name = %name, result = "not found");
                return Err(E_INVALIDARG.into());
            };
            let Some(g) = inner.groups.get(&h) else {
                return Err(E_INVALIDARG.into());
            };
            let cloned = g.clone();
            drop(inner);
            cloned
        };
        let mut raw: *mut core::ffi::c_void = core::ptr::null_mut();
        // SAFETY: riid 非空（上面校验）；query 成功填 raw + AddRef。
        let hr = unsafe { group.query(riid, &raw mut raw) };
        if hr != S_OK || raw.is_null() {
            return Err(E_NOINTERFACE.into());
        }
        // SAFETY: query 成功返回 AddRef 过的接口指针。
        Ok(unsafe { IUnknown::from_raw(raw) })
    }

    fn GetStatus(&self) -> Result<*mut tagOPCSERVERSTATUS> {
        const VENDOR: &str = "opc-da-server (Rust)";
        // 组数 + 带宽估算（bits/s）：各 group 的 active item 数 × 约 32 字节/帧 × 8 bit ÷ 周期。
        let (group_count, bandwidth) = {
            let inner = locked(&self.inner);
            let group_count = u32::try_from(inner.groups.len()).unwrap_or(u32::MAX);
            let mut bps: u64 = 0;
            for g_inner in inner.group_inners.values() {
                // 每次只取所需的两个标量，锁在块末释放。
                let (active, rate) = {
                    let g = locked(g_inner);
                    (
                        g.items.values().filter(|e| e.active).count() as u64,
                        u64::from(g.update_rate_ms().max(1)),
                    )
                };
                bps = bps.saturating_add(active * 32 * 8 * 1000 / rate);
            }
            drop(inner);
            (group_count, u32::try_from(bps).unwrap_or(u32::MAX))
        };
        // SAFETY: CoTaskMemAlloc 分配的内存按 COM 所有权约定转移给 client（client 经
        // CoTaskMemFree 释放结构本身与 szVendorInfo）。wide string 与结构都在 CoTaskMem 堆。
        unsafe {
            let vendor_wide: Vec<u16> = VENDOR.encode_utf16().chain(std::iter::once(0)).collect();
            let vendor_ptr = CoTaskMemAlloc(vendor_wide.len() * 2).cast::<u16>();
            if vendor_ptr.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            std::ptr::copy_nonoverlapping(vendor_wide.as_ptr(), vendor_ptr, vendor_wide.len());

            let status = CoTaskMemAlloc(std::mem::size_of::<tagOPCSERVERSTATUS>())
                .cast::<tagOPCSERVERSTATUS>();
            if status.is_null() {
                CoTaskMemFree(Some(vendor_ptr as *const _));
                return Err(E_OUTOFMEMORY.into());
            }
            // 当前时间（client 解析 FILETIME 需 >= UNIX_EPOCH；零值会被判 before-epoch）。
            let now = now_filetime();
            *status = tagOPCSERVERSTATUS {
                ftStartTime: self.start_time,
                ftCurrentTime: now,
                ftLastUpdateTime: now,
                dwServerState: OPC_STATUS_RUNNING,
                dwGroupCount: group_count,
                dwBandWidth: bandwidth,
                // 本 server 实现 DA 3.0 接口（IOPCBrowse / IOPCItemIO / IOPCSyncIO2 / IOPCAsyncIO3）。
                wMajorVersion: 3,
                wMinorVersion: 0,
                wBuildNumber: 0,
                wReserved: 0,
                szVendorInfo: PWSTR(vendor_ptr),
            };
            Ok(status)
        }
    }

    fn RemoveGroup(&self, hservergroup: u32, bforce: BOOL) -> Result<()> {
        let mut inner = locked(&self.inner);
        // bForce=FALSE 且 group 仍有 item：按规范返回成功码 OPC_S_INUSE，不删除。
        if !bforce.as_bool()
            && inner
                .group_inners
                .get(&hservergroup)
                .is_some_and(|g| !locked(g).items.is_empty())
        {
            return Err(OPC_S_INUSE.into());
        }
        let removed = inner.groups.remove(&hservergroup).is_some();
        inner.group_inners.remove(&hservergroup);
        let sched_key = inner.group_keys.remove(&hservergroup);
        drop(inner);
        if let Some(key) = sched_key {
            crate::objects::public_groups::unregister(key);
        }
        if removed {
            Ok(())
        } else {
            Err(OPC_E_INVALIDHANDLE.into())
        }
    }

    /// `CreateGroupEnumerator`：按 scope 枚举 group 名（`IEnumString`）。
    ///
    /// - private scope：本 `ServerObj` 当前全部 group 的**实时名字**（`SetName` 改名后立即反映）；
    /// - public scope：进程内全部 public group 名（跨 `ServerObj`）；
    /// - all scope：两者并集。
    ///
    /// `riid` 仅支持 `IID_IEnumString`（`IEnumUnknown` 未实现 → `E_NOINTERFACE`）。
    fn CreateGroupEnumerator(
        &self,
        dwscope: tagOPCENUMSCOPE,
        riid: *const GUID,
    ) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(E_POINTER.into());
        }
        let scope = dwscope.0;
        let want_private = scope == OPC_ENUM_PRIVATE_CONNECTIONS.0
            || scope == OPC_ENUM_PRIVATE.0
            || scope == OPC_ENUM_ALL_CONNECTIONS.0
            || scope == OPC_ENUM_ALL.0;
        let want_public = scope == OPC_ENUM_PUBLIC_CONNECTIONS.0
            || scope == OPC_ENUM_PUBLIC.0
            || scope == OPC_ENUM_ALL_CONNECTIONS.0
            || scope == OPC_ENUM_ALL.0;
        if !want_private && !want_public {
            return Err(E_INVALIDARG.into());
        }
        let mut names: Vec<String> = Vec::new();
        if want_private {
            let inner = locked(&self.inner);
            for g_inner in inner.group_inners.values() {
                names.push(locked(g_inner).name().to_string());
            }
        }
        if want_public {
            names.extend(crate::objects::public_groups::public_names());
        }
        names.sort();
        names.dedup();
        // SAFETY: riid 非空（上面校验）。
        let iid = unsafe { *riid };
        if iid != IEnumString::IID {
            tracing::debug!(method = "CreateGroupEnumerator", riid = ?iid, "unsupported riid");
            return Err(E_NOINTERFACE.into());
        }
        let iter: IEnumString = StringEnum::new(names).into();
        iter.cast()
    }
}

impl IOPCServerPublicGroups_Impl for ServerObj_Impl {
    /// `GetPublicGroupByName`：按名字取已 `MoveToPublic` 的 group（跨 client 可见）。
    ///
    /// 未登记或仍是 private 的同名 group 返回 `E_INVALIDARG`（规范：未知 public group）。
    fn GetPublicGroupByName(&self, szname: &PCWSTR, riid: *const GUID) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(E_POINTER.into());
        }
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        let group = crate::objects::public_groups::lookup_public(&name).ok_or_else(|| {
            tracing::debug!(method = "GetPublicGroupByName", name = %name, result = "not public");
            Error::from(E_INVALIDARG)
        })?;
        let mut raw: *mut core::ffi::c_void = core::ptr::null_mut();
        // SAFETY: riid 非空（上面校验）；query 成功填 raw + AddRef。
        let hr = unsafe { group.query(riid, &raw mut raw) };
        if hr != S_OK || raw.is_null() {
            return Err(E_NOINTERFACE.into());
        }
        tracing::debug!(method = "GetPublicGroupByName", name = %name, result = "ok");
        // SAFETY: query 成功返回 AddRef 过的接口指针。
        Ok(unsafe { IUnknown::from_raw(raw) })
    }

    /// `RemovePublicGroup`：结束该 group 的 public 可见性。
    ///
    /// 只删除注册表条目；group 对象仍由持有它的 client 与创建方 `ServerObj` 的引用维持
    /// （COM 引用计数语义）。handle 未命中或该 group 非 public 时返回 `E_INVALIDARG`。
    fn RemovePublicGroup(&self, hservergroup: u32, bforce: BOOL) -> Result<()> {
        // 只允许移除本 ServerObj 拥有的 group：`hServerGroup` 在每个 ServerObj 都从 1 起分配，
        // 直接在进程级注册表按 handle 匹配会误删别的 client 的 public group。
        let (key, in_use) = {
            let inner = locked(&self.inner);
            let key = inner.group_keys.get(&hservergroup).copied();
            let in_use = !bforce.as_bool()
                && inner
                    .group_inners
                    .get(&hservergroup)
                    .is_some_and(|g| !locked(g).items.is_empty());
            drop(inner);
            (key, in_use)
        };
        let Some(key) = key else {
            return Err(OPC_E_INVALIDHANDLE.into());
        };
        if in_use {
            return Err(OPC_S_INUSE.into());
        }
        if crate::objects::public_groups::remove_public(key) {
            tracing::debug!(method = "RemovePublicGroup", h_server_group = hservergroup);
            Ok(())
        } else {
            Err(E_INVALIDARG.into())
        }
    }
}

impl IOPCCommon_Impl for ServerObj_Impl {
    fn SetLocaleID(&self, dwlcid: u32) -> Result<()> {
        if !SUPPORTED_LOCALE_IDS.contains(&dwlcid) {
            return Err(E_INVALIDARG.into());
        }
        // 记下 locale（错误串/属性描述目前仅英文；GetLocaleID 如实回读）。
        locked(&self.inner).locale = dwlcid;
        tracing::debug!(method = "SetLocaleID", lcid = dwlcid);
        Ok(())
    }

    fn GetLocaleID(&self) -> Result<u32> {
        Ok(locked(&self.inner).locale)
    }

    fn QueryAvailableLocaleIDs(&self, pdwcount: *mut u32, pdwlcid: *mut *mut u32) -> Result<()> {
        if pdwcount.is_null() || pdwlcid.is_null() {
            return Err(E_POINTER.into());
        }
        let lcids = SUPPORTED_LOCALE_IDS;
        // SAFETY: CoTaskMemAlloc lcids.len() 个 u32，所有权交 client。
        let lcid_ptr = unsafe { CoTaskMemAlloc(size_of::<u32>() * lcids.len()) }.cast::<u32>();
        if lcid_ptr.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        // SAFETY: lcid_ptr 刚分配足够槽位；2 个 out 指针非空（上面校验）。
        unsafe {
            copy_nonoverlapping(lcids.as_ptr(), lcid_ptr, lcids.len());
            *pdwcount = u32::try_from(lcids.len()).unwrap_or(u32::MAX);
            *pdwlcid = lcid_ptr;
        }
        Ok(())
    }

    fn GetErrorString(&self, dwerror: HRESULT) -> Result<PWSTR> {
        error_string_pwstr(dwerror)
    }

    fn SetClientName(&self, szname: &PCWSTR) -> Result<()> {
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        tracing::info!(method = "SetClientName", client = %name);
        locked(&self.inner).client_name = name;
        Ok(())
    }
}

impl IConnectionPointContainer_Impl for ServerObj_Impl {
    /// `EnumConnectionPoints`：本 server 只有一个连接点（`IOPCShutdown`）。
    fn EnumConnectionPoints(&self) -> Result<IEnumConnectionPoints> {
        Ok(crate::objects::ConnectionPointEnum::new(vec![self.shutdown_cp.clone()]).into())
    }

    fn FindConnectionPoint(&self, riid: *const GUID) -> Result<IConnectionPoint> {
        if riid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: riid 非空（上面校验）；调用方提供的有效 GUID。
        let iid = unsafe { *riid };
        if iid == <IOPCShutdown as Interface>::IID {
            // clone = AddRef，返回独立 IConnectionPoint 指向同一 ConnectionPoint 对象。
            Ok(self.shutdown_cp.clone())
        } else {
            Err(E_NOINTERFACE.into())
        }
    }
}

impl IOPCItemProperties_Impl for ServerObj_Impl {
    fn QueryAvailableProperties(
        &self,
        szitemid: &PCWSTR,
        pdwcount: *mut u32,
        pppropertyids: *mut *mut u32,
        ppdescriptions: *mut *mut PWSTR,
        ppvtdatatypes: *mut *mut u16,
    ) -> Result<()> {
        if pdwcount.is_null()
            || pppropertyids.is_null()
            || ppdescriptions.is_null()
            || ppvtdatatypes.is_null()
        {
            return Err(E_POINTER.into());
        }
        // 错误路径防御：0-item 客户端及 Delphi 客户端忽略 HRESULT 直接读 out；
        // 先把所有 out 置 null，未知 item 时就不会读到未初始化栈指针（AV）。
        unsafe {
            *pdwcount = 0;
            *pppropertyids = core::ptr::null_mut();
            *ppdescriptions = core::ptr::null_mut();
            *ppvtdatatypes = core::ptr::null_mut();
        }
        let item_id = pwstr_to_string(PWSTR(szitemid.as_ptr().cast_mut()));
        let Some(meta) = self.data_source.item_meta(&item_id) else {
            return Err(Error::from(OPC_E_UNKNOWNITEMID));
        };
        // 内置 4 属性 + 数据源声明 EU range 时的 EU_TYPE/LOW_EU/HIGH_EU——元数据单一来源
        // （与 IOPCBrowse 的属性块同源，见 item_properties 模块）。
        let range = self.data_source.item_range(&item_id);
        let props = crate::objects::item_properties::available_specs(meta, range);
        let n = props.len();
        // SAFETY: CoTaskMemAlloc 3 数组（ids/descs/vts），所有权交 client。checked_mul 防
        // 32 位 wrapping 溢出（dwcount 经 client 传入，32 位 usize 下 size_of*n 可能 wrap
        // 成小值 → 后续 .add(i) 越界写堆破坏）。64 位 usize 不溢出（CoTaskMemAlloc 直接失败）。
        let ids_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<u32>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<u32>();
        let descs_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<PWSTR>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<PWSTR>();
        let vts_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<u16>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<u16>();
        if ids_ptr.is_null() || descs_ptr.is_null() || vts_ptr.is_null() {
            // SAFETY: 已分配的释放（可能 null，CoTaskMemFree 容忍）。
            unsafe {
                CoTaskMemFree(Some(ids_ptr.cast()));
                CoTaskMemFree(Some(descs_ptr.cast()));
                CoTaskMemFree(Some(vts_ptr.cast()));
            }
            return Err(E_OUTOFMEMORY.into());
        }
        for (i, spec) in props.iter().enumerate() {
            // SAFETY: ids_ptr / vts_ptr 各 n 槽；i < n。
            unsafe {
                *ids_ptr.add(i) = spec.id;
                *vts_ptr.add(i) = spec.vt;
            }
            // desc → wide（CoTaskMemAlloc，所有权交 client）。
            let w: Vec<u16> = spec
                .description
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: 分配 w.len()*2 字节。
            let dptr = unsafe { CoTaskMemAlloc(w.len() * 2) }.cast::<u16>();
            if dptr.is_null() {
                // 回滚：i>0 时本轮已写入 descs_ptr[0..i] 的 desc 串 + 3 个数组（client 未收到
                // out 指针，无法自己释放）——必须由 server 释放，否则泄漏。
                unsafe {
                    for k in 0..i {
                        CoTaskMemFree(Some((*descs_ptr.add(k)).0.cast()));
                    }
                    CoTaskMemFree(Some(ids_ptr.cast()));
                    CoTaskMemFree(Some(descs_ptr.cast()));
                    CoTaskMemFree(Some(vts_ptr.cast()));
                }
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: dptr 刚分配；拷贝 desc wide（含 null）。
            unsafe {
                copy_nonoverlapping(w.as_ptr(), dptr, w.len());
                *descs_ptr.add(i) = PWSTR(dptr);
            }
        }
        // SAFETY: 4 个 out 指针非空（上面校验）。
        unsafe {
            *pdwcount = u32::try_from(n).unwrap_or(u32::MAX);
            *pppropertyids = ids_ptr;
            *ppdescriptions = descs_ptr;
            *ppvtdatatypes = vts_ptr;
        }
        Ok(())
    }

    fn GetItemProperties(
        &self,
        szitemid: &PCWSTR,
        dwcount: u32,
        pdwpropertyids: *const u32,
        ppvdata: *mut *mut VARIANT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 0-item / 无效指针：out 置 null（防御 Delphi 客户端忽略 HRESULT 读 out → AV）。
        // 注意：即使 out 指针为 null 也不能解引用，故先逐个判空。
        if ppvdata.is_null() || pperrors.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppvdata = core::ptr::null_mut();
            *pperrors = core::ptr::null_mut();
        }
        if dwcount == 0 || pdwpropertyids.is_null() {
            return Err(E_POINTER.into());
        }
        let n = dwcount as usize;
        let item_id = pwstr_to_string(PWSTR(szitemid.as_ptr().cast_mut()));
        let Some(meta) = self.data_source.item_meta(&item_id) else {
            return Err(Error::from(OPC_E_UNKNOWNITEMID));
        };
        // SAFETY: CoTaskMemAlloc values[n] + errors[n]。checked_mul 防 32 位溢出（见上）。
        let values_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<VARIANT>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<VARIANT>();
        let errors_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<HRESULT>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<HRESULT>();
        if values_ptr.is_null() || errors_ptr.is_null() {
            // SAFETY: 已分配的释放。
            unsafe {
                CoTaskMemFree(Some(values_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
            }
            return Err(E_OUTOFMEMORY.into());
        }
        let (read_v, read_q, read_ts) = self.data_source.read(&item_id);
        let range = self.data_source.item_range(&item_id);
        for i in 0..n {
            // SAFETY: pdwpropertyids 含 dwcount 个 u32；i < n。
            let pid = unsafe { *pdwpropertyids.add(i) };
            // 取值与 IOPCBrowse 属性块同源（item_properties）；未知 id → VT_EMPTY + OPC_E_INVALID_PID。
            let (v, hr) = crate::objects::item_properties::property_value(
                pid, meta, &read_v, read_q, read_ts, range,
            );
            // SAFETY: values_ptr / errors_ptr 各 n 槽（CoTaskMemAlloc 未初始化裸内存）；i < n。
            // VARIANT 有 Drop（VariantClear）——必须 ptr::write（纯 memcpy，不 drop 目的地）；
            // 用 `*p = v` 会先对目的地跑 Drop → VariantClear(未初始化垃圾 vt) → 若垃圾 vt 是
            // VT_BSTR/VT_UNKNOWN 则 SysFreeString/Release 野指针 → 堆破坏（长跑偶发崩溃根因）。
            // HRESULT 是 Copy（无 Drop），write/赋值等价，统一 write 保持惯例。
            unsafe {
                values_ptr.add(i).write(v);
                errors_ptr.add(i).write(hr);
            }
        }
        // SAFETY: out 指针非空。
        unsafe {
            *ppvdata = values_ptr;
            *pperrors = errors_ptr;
        }
        Ok(())
    }

    fn LookupItemIDs(
        &self,
        szitemid: &PCWSTR,
        dwcount: u32,
        pdwpropertyids: *const u32,
        ppsznewitemids: *mut *mut PWSTR,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 0-item / 无效指针：out 置 null（防御 Delphi 客户端忽略 HRESULT 读 out → AV）。
        if ppsznewitemids.is_null() || pperrors.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppsznewitemids = core::ptr::null_mut();
            *pperrors = core::ptr::null_mut();
        }
        if dwcount == 0 || pdwpropertyids.is_null() {
            return Err(E_POINTER.into());
        }
        let n = dwcount as usize;
        let item_id = pwstr_to_string(PWSTR(szitemid.as_ptr().cast_mut()));
        if self.data_source.item_meta(&item_id).is_none() {
            return Err(OPC_E_UNKNOWNITEMID.into());
        }
        // SAFETY: CoTaskMemAlloc ids[n] + errors[n]。checked_mul 防 32 位溢出（见上）。
        let ids_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<PWSTR>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<PWSTR>();
        let errors_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<HRESULT>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<HRESULT>();
        if ids_ptr.is_null() || errors_ptr.is_null() {
            // SAFETY: 已分配的释放。
            unsafe {
                CoTaskMemFree(Some(ids_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
            }
            return Err(E_OUTOFMEMORY.into());
        }
        for i in 0..n {
            // SAFETY: pdwpropertyids 含 dwcount 个 u32；i < n。
            let pid = unsafe { *pdwpropertyids.add(i) };
            // flat: VALUE/QUALITY 可作为 item browse → property item id = item_id；
            // 其他 property 非 item → 空串 + OPC_E_INVALID_PID。
            let (id_str, hr) = match pid {
                OPC_PROPERTY_VALUE | OPC_PROPERTY_QUALITY => (item_id.clone(), S_OK),
                _ => (String::new(), OPC_E_INVALID_PID),
            };
            let w: Vec<u16> = id_str.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: 分配 w.len()*2（≥2，含 null）。
            let iptr = unsafe { CoTaskMemAlloc(w.len() * 2) }.cast::<u16>();
            if iptr.is_null() {
                // 回滚：i>0 时本轮已写入 ids_ptr[0..i] 的 id 串 + ids/errors 数组（client 未
                // 收到 out 指针）——必须由 server 释放，否则泄漏。
                unsafe {
                    for k in 0..i {
                        CoTaskMemFree(Some((*ids_ptr.add(k)).0.cast()));
                    }
                    CoTaskMemFree(Some(ids_ptr.cast()));
                    CoTaskMemFree(Some(errors_ptr.cast()));
                }
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: iptr 刚分配；拷贝 wide（含 null）。
            unsafe {
                copy_nonoverlapping(w.as_ptr(), iptr, w.len());
                *ids_ptr.add(i) = PWSTR(iptr);
                *errors_ptr.add(i) = hr;
            }
        }
        // SAFETY: out 指针非空。
        unsafe {
            *ppsznewitemids = ids_ptr;
            *pperrors = errors_ptr;
        }
        Ok(())
    }
}

impl IOPCBrowseServerAddressSpace_Impl for ServerObj_Impl {
    fn QueryOrganization(&self) -> Result<tagOPCNAMESPACETYPE> {
        // 取数据源的命名空间组织方式（SimDataSource=flat，GeneratedDataSource=hierarchical）。
        Ok(match self.data_source.query_organization() {
            NsOrganization::Flat => OPC_NS_FLAT,
            NsOrganization::Hierarchical => OPC_NS_HIERARCHIAL,
        })
    }

    fn ChangeBrowsePosition(
        &self,
        dwbrowsedirection: tagOPCBROWSEDIRECTION,
        szstring: &PCWSTR,
    ) -> Result<()> {
        // flat 命名空间无层级位置——忽略调用（保持 root，幂等 Ok）。
        if self.data_source.query_organization() == NsOrganization::Flat {
            return Ok(());
        }
        let name = pwstr_to_string(PWSTR(szstring.as_ptr().cast_mut()));
        {
            let mut inner = locked(&self.inner);
            if dwbrowsedirection == OPC_BROWSE_UP {
                // UP：弹栈；root 上 UP 留 root（幂等，不报错——client DOWN/UP 配对调用）。
                inner.browse_pos.pop();
            } else if dwbrowsedirection == OPC_BROWSE_DOWN {
                // DOWN：非空名压栈（不校验存在性——不存在分支枚举时返空，client 容错跳过）。
                if !name.is_empty() {
                    inner.browse_pos.push(name);
                }
            } else if dwbrowsedirection == OPC_BROWSE_TO {
                // TO：清栈后按 `.` 分段下钻（空串 → root）。兼容 client 单段 + 规范多段绝对路径。
                inner.browse_pos.clear();
                for seg in name.split('.') {
                    if !seg.is_empty() {
                        inner.browse_pos.push(seg.to_string());
                    }
                }
            }
        }
        // 未知 direction → 幂等 Ok（锁已在块结束释放，不持锁到返回）。
        Ok(())
    }

    fn BrowseOPCItemIDs(
        &self,
        dwbrowsefiltertype: tagOPCBROWSETYPE,
        szfiltercriteria: &PCWSTR,
        vtdatatypefilter: u16,
        dwaccessrightsfilter: u32,
    ) -> Result<IEnumString> {
        let items = self.browse_items(dwbrowsefiltertype);
        let total = items.len();
        let criteria = pwstr_to_string(PWSTR(szfiltercriteria.as_ptr().cast_mut()));
        let items = self.apply_browse_filters(
            dwbrowsefiltertype,
            items,
            &criteria,
            vtdatatypefilter,
            dwaccessrightsfilter,
        );
        tracing::debug!(
            method = "BrowseOPCItemIDs",
            filter_type = dwbrowsefiltertype.0,
            total,
            returned = items.len(),
            criteria = %criteria,
            vt_filter = vtdatatypefilter,
            access_filter = dwaccessrightsfilter,
        );
        Ok(StringEnum::new(items).into())
    }

    fn GetItemID(&self, szitemdataid: &PCWSTR) -> Result<PWSTR> {
        let rel = pwstr_to_string(PWSTR(szitemdataid.as_ptr().cast_mut()));
        // hierarchical：相对名 + browse_pos 拼 full path（client 经此把 browse leaf 名转 full id）。
        // flat 或 root（pos 空）：原样（browse name == full item id）。
        let full = if self.data_source.query_organization() == NsOrganization::Hierarchical {
            let pos = locked(&self.inner).browse_pos.clone();
            if pos.is_empty() {
                rel.clone()
            } else {
                format!("{}.{}", pos.join("."), rel)
            }
        } else {
            rel.clone()
        };
        tracing::debug!(method = "GetItemID", relative = %rel, full = %full);
        let w: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: CoTaskMemAlloc 分配 w.len()*2 字节；失败 null。
        let ptr = unsafe { CoTaskMemAlloc(w.len() * 2) }.cast::<u16>();
        if ptr.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        // SAFETY: ptr 刚分配足够空间；copy 拷贝 w（含 null 终止）。
        unsafe {
            copy_nonoverlapping(w.as_ptr(), ptr, w.len());
        }
        Ok(PWSTR(ptr))
    }

    fn BrowseAccessPaths(&self, _szitemid: &PCWSTR) -> Result<IEnumString> {
        // flat/hierarchical 均无 access path → 空枚举（client 期望枚举器，非 E_NOTIMPL）。
        Ok(StringEnum::new(Vec::new()).into())
    }
}

impl ServerObj_Impl {
    /// 按 namespace 类型 + browse filter 收集要枚举的字符串。
    ///
    /// - flat：`BRANCH` 空；`LEAF`/`FLAT` → 全部 leaf full id。
    /// - hierarchical：`BRANCH` → 当前位置子分支**相对名**；`LEAF` → 当前位置叶子**相对名**
    ///   （client 经 `GetItemID` 转 full id）；`FLAT` → 跨分支全部 leaf full id。
    fn browse_items(&self, browse_type: tagOPCBROWSETYPE) -> Vec<String> {
        match self.data_source.query_organization() {
            NsOrganization::Flat => {
                if browse_type == OPC_BRANCH {
                    Vec::new()
                } else {
                    self.data_source.namespace().leaves().to_vec()
                }
            }
            NsOrganization::Hierarchical => {
                let pos = locked(&self.inner).browse_pos.clone();
                let pos_ref: Vec<&str> = pos.iter().map(String::as_str).collect();
                let children = self.data_source.browse_branch(&pos_ref);
                match browse_type {
                    OPC_BRANCH => children
                        .iter()
                        .filter_map(|n| match n {
                            NsNode::Branch { name, .. } => Some((*name).to_string()),
                            NsNode::Leaf { .. } => None,
                        })
                        .collect(),
                    OPC_LEAF => children
                        .iter()
                        .filter_map(|n| match n {
                            // 相对叶名 = full id 最后一段（'.' 之后）；client 经 GetItemID 拼 full path。
                            NsNode::Leaf { id } => {
                                Some(id.rsplit('.').next().unwrap_or("").to_string())
                            }
                            NsNode::Branch { .. } => None,
                        })
                        .collect(),
                    // FLAT browse（含 OPC_FLAT 及任何未知值）：跨分支全部 leaf full id。
                    _ => self.data_source.namespace().leaves().to_vec(),
                }
            }
        }
    }
    /// 对 `BrowseOPCItemIDs` 的结果应用三个过滤参数（criteria / datatype / access rights）。
    ///
    /// - `criteria`：名称过滤。含 `*` / `?` 时按 OPC 通配符匹配；否则保留子串匹配（忽略大小写）。
    /// - `vt`：canonical 数据类型过滤（0 = 不限）；只作用于叶子（分支类型未知，保留）。
    /// - `access`：访问权限过滤（0 = 不限；要求 item 权限是请求位的超集）。
    fn apply_browse_filters(
        &self,
        browse_type: tagOPCBROWSETYPE,
        items: Vec<String>,
        criteria: &str,
        vt: u16,
        access: u32,
    ) -> Vec<String> {
        if criteria.is_empty() && vt == 0 && access == 0 {
            return items;
        }
        let flat_ns = self.data_source.query_organization() == NsOrganization::Flat;
        let pos = locked(&self.inner).browse_pos.clone();
        items
            .into_iter()
            .filter(|name| {
                // (1) 名称过滤。
                if !super::browse_filter::matches(name, criteria) {
                    return false;
                }
                // (2) 分支：类型/权限未知，只要名称通过就保留。
                if browse_type == OPC_BRANCH {
                    return true;
                }
                // (3) 叶子：先得到 full item id（flat 命名空间 / OPC_FLAT 枚举的结果已是 full id）。
                let full: std::borrow::Cow<'_, str> =
                    if flat_ns || browse_type != OPC_LEAF || pos.is_empty() {
                        std::borrow::Cow::Borrowed(name.as_str())
                    } else {
                        std::borrow::Cow::Owned(format!("{}.{}", pos.join("."), name))
                    };
                let Some(meta) = self.data_source.item_meta(&full) else {
                    // 无法解析的条目（理论上不会出现）：保留，避免静默丢数据。
                    return true;
                };
                if vt != 0 && meta.data_type.0 != vt {
                    return false;
                }
                if access != 0 {
                    let rights = if meta.writable {
                        OPC_READABLE | OPC_WRITEABLE
                    } else {
                        OPC_READABLE
                    };
                    if rights & access != access {
                        return false;
                    }
                }
                true
            })
            .collect()
    }
}

/// 读 `PCWSTR`（const 宽串）→ `String`（只读借用的宽串，复用 [`pwstr_to_string`]）。
fn pcwstr_to_string(p: PCWSTR) -> String {
    pwstr_to_string(PWSTR(p.0.cast_mut()))
}

/// `IOPCItemIO::Read` 前置：校验指针 + 分配 3 个并行数组（VARIANT / u16 / FILETIME）与
/// `HRESULT[]`（`CoTaskMemAlloc`，所有权交 client）。返回元素数。
fn prealloc_read_arrays(
    dwcount: u32,
    items: *const PCWSTR,
    ppvalues: *mut *mut VARIANT,
    ppqualities: *mut *mut u16,
    pptimestamps: *mut *mut FILETIME,
    pperrors: *mut *mut HRESULT,
) -> Result<usize> {
    let null_out = || {
        // SAFETY: 调用方提供的 out 指针（可能 null），逐个判空后写 null。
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
    if items.is_null()
        || ppvalues.is_null()
        || ppqualities.is_null()
        || pptimestamps.is_null()
        || pperrors.is_null()
    {
        null_out();
        return Err(E_POINTER.into());
    }
    let n = dwcount as usize;
    // SAFETY: checked_mul 防 32 位溢出；分配失败释放已分配部分（CoTaskMemFree 容忍 null）。
    unsafe {
        let values = CoTaskMemAlloc(size_of::<VARIANT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
            .cast::<VARIANT>();
        let qualities =
            CoTaskMemAlloc(size_of::<u16>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<u16>();
        let timestamps = CoTaskMemAlloc(size_of::<FILETIME>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
            .cast::<FILETIME>();
        let errors = CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
            .cast::<HRESULT>();
        if values.is_null() || qualities.is_null() || timestamps.is_null() || errors.is_null() {
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(qualities.cast()));
            CoTaskMemFree(Some(timestamps.cast()));
            CoTaskMemFree(Some(errors.cast()));
            return Err(E_OUTOFMEMORY.into());
        }
        *ppvalues = values;
        *ppqualities = qualities;
        *pptimestamps = timestamps;
        *pperrors = errors;
    }
    Ok(n)
}

impl IOPCItemIO_Impl for ServerObj_Impl {
    /// `IOPCItemIO::Read`：按 item id 直接读，不需要 group（DA 3.0）。
    ///
    /// `dwMaxAge` 语义同 `IOPCSyncIO2::ReadMaxAge`：数据源无缓存，总是返回新读值。
    /// 未知 item 逐项返回 `OPC_E_UNKNOWNITEMID`（值为空、质量为 BAD）。
    fn Read(
        &self,
        dwcount: u32,
        pszitemids: *const PCWSTR,
        _pdwmaxage: *const u32,
        ppvvalues: *mut *mut VARIANT,
        ppwqualities: *mut *mut u16,
        ppfttimestamps: *mut *mut FILETIME,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_read_arrays(
            dwcount,
            pszitemids,
            ppvvalues,
            ppwqualities,
            ppfttimestamps,
            pperrors,
        )?;
        tracing::debug!(method = "ItemIO::Read", count = n);
        for i in 0..n {
            // SAFETY: pszitemids 含 dwcount 个 PCWSTR；i < n。
            let item_id = pcwstr_to_string(unsafe { *pszitemids.add(i) });
            // 未知 item 逐项报 OPC_E_UNKNOWNITEMID（规范要求，而不是靠 BAD 质量暗示）。
            let known = self.data_source.item_meta(&item_id).is_some();
            let (v, q, ts) = self.data_source.read(&item_id);
            // SAFETY: 4 个 out 数组各含 n 个槽（prealloc 的未初始化裸内存）；i < n。
            // VARIANT 含 Drop → 必须 ptr::write（`*p = v` 会 drop 未初始化旧值）。
            unsafe {
                std::ptr::write((*ppvvalues).add(i), v);
                *(*ppwqualities).add(i) = q;
                *(*ppfttimestamps).add(i) = ts;
                *(*pperrors).add(i) = if known { S_OK } else { OPC_E_UNKNOWNITEMID };
            }
        }
        Ok(())
    }

    /// `IOPCItemIO::WriteVQT`：按 item id 直接写（值 + 可选 quality/timestamp，DA 3.0）。
    fn WriteVQT(
        &self,
        dwcount: u32,
        pszitemids: *const PCWSTR,
        pitemvqt: *const tagOPCITEMVQT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        if dwcount == 0 {
            if !pperrors.is_null() {
                // SAFETY: 调用方 out 指针；空操作写 null。
                unsafe { *pperrors = core::ptr::null_mut() };
            }
            return Ok(());
        }
        if pszitemids.is_null() || pitemvqt.is_null() || pperrors.is_null() {
            if !pperrors.is_null() {
                // SAFETY: 失败路径也置 null，防 client 读未初始化 out。
                unsafe { *pperrors = core::ptr::null_mut() };
            }
            return Err(E_POINTER.into());
        }
        let n = dwcount as usize;
        // SAFETY: CoTaskMemAlloc size_of*n；checked_mul 防溢出。
        let errors_ptr =
            unsafe { CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?) }
                .cast::<HRESULT>();
        if errors_ptr.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        // SAFETY: pperrors 非空（上面校验）。
        unsafe { *pperrors = errors_ptr };
        tracing::debug!(method = "ItemIO::WriteVQT", count = n);
        for i in 0..n {
            // SAFETY: pszitemids / pitemvqt 各含 dwcount 项；i < n。
            let (item_id, vqt) =
                unsafe { (pcwstr_to_string(*pszitemids.add(i)), &*pitemvqt.add(i)) };
            let quality = vqt.bQualitySpecified.as_bool().then_some(vqt.wQuality);
            let timestamp = vqt.bTimeStampSpecified.as_bool().then_some(vqt.ftTimeStamp);
            let hr = match self.data_source.item_meta(&item_id) {
                None => OPC_E_UNKNOWNITEMID,
                Some(meta) if !meta.writable => OPC_E_BADRIGHTS,
                Some(_) => map_write_error(self.data_source.write_vqt(
                    &item_id,
                    &vqt.vDataValue,
                    quality,
                    timestamp,
                )),
            };
            // SAFETY: errors_ptr 含 n 个槽；i < n。
            unsafe { *errors_ptr.add(i) = hr };
        }
        Ok(())
    }
}

/// 分配一个 0 结尾宽串（`CoTaskMemAlloc`，所有权交 client）；失败返回 null。
fn alloc_wide_str(s: &str) -> PWSTR {
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: CoTaskMemAlloc wide.len()*2 字节；失败返回 null。
    let ptr = unsafe { CoTaskMemAlloc(wide.len() * 2) }.cast::<u16>();
    if ptr.is_null() {
        return PWSTR::null();
    }
    // SAFETY: ptr 刚分配足够空间；拷贝含 null 终止符的宽串。
    unsafe { copy_nonoverlapping(wide.as_ptr(), ptr, wide.len()) };
    PWSTR(ptr)
}

/// 把一个 item 的属性块搬进 COM 内存（`tagOPCITEMPROPERTIES`）。
///
/// - 未知 item / 无属性 → 零化块 + `hrErrorID = OPC_E_UNKNOWNITEMID`；
/// - 分配失败 → 零化块 + `hrErrorID = E_OUTOFMEMORY`（已分配的串先释放）。
fn alloc_property_block(
    ds: &dyn DataSource,
    item_id: &str,
    prop_ids: &[u32],
    with_values: bool,
) -> tagOPCITEMPROPERTIES {
    let props = crate::objects::browse_da3::property_values(ds, item_id, prop_ids, with_values);
    if props.is_empty() {
        return tagOPCITEMPROPERTIES {
            hrErrorID: OPC_E_UNKNOWNITEMID,
            ..Default::default()
        };
    }
    let n = props.len();
    // SAFETY: CoTaskMemAlloc size_of*n（n > 0）。
    let arr = unsafe { CoTaskMemAlloc(size_of::<tagOPCITEMPROPERTY>().saturating_mul(n)) }
        .cast::<tagOPCITEMPROPERTY>();
    if arr.is_null() {
        return tagOPCITEMPROPERTIES {
            hrErrorID: E_OUTOFMEMORY,
            ..Default::default()
        };
    }
    for (built, p) in props.into_iter().enumerate() {
        let item_wide = alloc_wide_str(item_id);
        let desc_wide = alloc_wide_str(p.description);
        if item_wide.is_null() || desc_wide.is_null() {
            // 回滚：本轮已分配的串 + 之前完整元素（含 BSTR VARIANT）+ 数组。
            // SAFETY: built 个元素已完整写入；未写入的槽不读。
            unsafe {
                if !item_wide.is_null() {
                    CoTaskMemFree(Some(item_wide.0.cast()));
                }
                if !desc_wide.is_null() {
                    CoTaskMemFree(Some(desc_wide.0.cast()));
                }
                for k in 0..built {
                    let e = &mut *arr.add(k);
                    let _ = VariantClear(&raw mut e.vValue);
                    CoTaskMemFree(Some(e.szItemID.0.cast()));
                    CoTaskMemFree(Some(e.szDescription.0.cast()));
                }
                CoTaskMemFree(Some(arr.cast()));
            }
            return tagOPCITEMPROPERTIES {
                hrErrorID: E_OUTOFMEMORY,
                ..Default::default()
            };
        }
        // SAFETY: arr 含 n 个未初始化槽；built < n。tagOPCITEMPROPERTY 含 VARIANT（Drop）→ ptr::write。
        unsafe {
            std::ptr::write(
                arr.add(built),
                tagOPCITEMPROPERTY {
                    vtDataType: p.vt,
                    wReserved: 0,
                    dwPropertyID: p.id,
                    szItemID: item_wide,
                    szDescription: desc_wide,
                    vValue: p.value,
                    hrErrorID: p.hr,
                    dwReserved: 0,
                },
            );
        }
    }
    tagOPCITEMPROPERTIES {
        hrErrorID: S_OK,
        dwNumProperties: u32::try_from(n).unwrap_or(u32::MAX),
        pItemProperties: arr,
        dwReserved: 0,
    }
}

/// 释放 [`alloc_property_block`] 分配的内存（中途失败回滚用）。
///
/// # Safety
///
/// `block` 必须是 [`alloc_property_block`] 成功返回的结构（或其零化版本），且此后未被释放。
unsafe fn free_property_block(block: &tagOPCITEMPROPERTIES) {
    if block.pItemProperties.is_null() {
        return;
    }
    // SAFETY: 调用方保证 block 来自 alloc_property_block，数组含 dwNumProperties 个有效元素。
    unsafe {
        for k in 0..block.dwNumProperties as usize {
            let e = &mut *block.pItemProperties.add(k);
            // DESCRIPTION / EU_UNITS 等属性是 VT_BSTR：数组整体 CoTaskMemFree 不会跑 Drop，
            // 必须先 VariantClear 释放 BSTR（VALUE 的 BSTR 也是深拷贝）。
            let _ = VariantClear(&raw mut e.vValue);
            CoTaskMemFree(Some(e.szItemID.0.cast()));
            CoTaskMemFree(Some(e.szDescription.0.cast()));
        }
        CoTaskMemFree(Some(block.pItemProperties.cast()));
    }
}

impl IOPCBrowse_Impl for ServerObj_Impl {
    /// `GetProperties`：批量取 item 属性（DA 3.0；不需要建 group）。
    ///
    /// `dwPropertyCount == 0` 表示"全部内置属性"；未知 item 的那一项 `hrErrorID` 为
    /// `OPC_E_UNKNOWNITEMID`、属性数为 0。
    fn GetProperties(
        &self,
        dwitemcount: u32,
        pszitemids: *const PCWSTR,
        breturnpropertyvalues: BOOL,
        dwpropertycount: u32,
        pdwpropertyids: *const u32,
        ppitemproperties: *mut *mut tagOPCITEMPROPERTIES,
    ) -> Result<()> {
        if ppitemproperties.is_null() {
            return Err(E_POINTER.into());
        }
        if dwitemcount == 0 {
            // SAFETY: 调用方 out 指针；空操作写 null。
            unsafe { *ppitemproperties = core::ptr::null_mut() };
            return Ok(());
        }
        if pszitemids.is_null() || (dwpropertycount > 0 && pdwpropertyids.is_null()) {
            // SAFETY: out 置 null，防 client 读垃圾指针。
            unsafe { *ppitemproperties = core::ptr::null_mut() };
            return Err(E_POINTER.into());
        }
        let n = dwitemcount as usize;
        // SAFETY: pdwpropertyids 含 dwpropertycount 项（上面校验）。
        let prop_ids: Vec<u32> = (0..dwpropertycount as usize)
            .map(|i| unsafe { *pdwpropertyids.add(i) })
            .collect();
        let with_values = breturnpropertyvalues.as_bool();
        // SAFETY: CoTaskMemAlloc blocks[n]（checked_mul 防 32 位溢出）。
        let blocks = unsafe {
            CoTaskMemAlloc(
                size_of::<tagOPCITEMPROPERTIES>()
                    .checked_mul(n)
                    .ok_or(E_OUTOFMEMORY)?,
            )
        }
        .cast::<tagOPCITEMPROPERTIES>();
        if blocks.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        for i in 0..n {
            // SAFETY: pszitemids 含 dwitemcount 项；i < n。
            let id = pcwstr_to_string(unsafe { *pszitemids.add(i) });
            let block = alloc_property_block(&*self.data_source, &id, &prop_ids, with_values);
            if block.hrErrorID == E_OUTOFMEMORY {
                // SAFETY: 前 i 个块已完整写入；数组由本函数分配。
                unsafe {
                    for k in 0..i {
                        free_property_block(&*blocks.add(k));
                    }
                    CoTaskMemFree(Some(blocks.cast()));
                }
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: blocks 含 n 个未初始化槽；i < n。tagOPCITEMPROPERTIES 只含裸指针（无 Drop）。
            unsafe { std::ptr::write(blocks.add(i), block) };
        }
        // SAFETY: out 指针非空（上面校验）。
        unsafe { *ppitemproperties = blocks };
        Ok(())
    }

    /// `Browse`：DA 3.0 一次性浏览（元素名 / item id / 子节点标志 / 属性 / 续点）。
    ///
    /// - `szItemID` 空 = 根；hierarchical 下按 `.` 分段定位。
    /// - `dwBrowseFilter`：ALL / BRANCHES / ITEMS；`szElementNameFilter` 为名称子串过滤；
    ///   `szVendorFilter` 无对应语义（本 server 无 vendor 专有元素），忽略。
    /// - 续点无状态：返回 `"<item_id>\u{1f}<offset>"`，client 回传即可继续。
    /// - `bReturnAllProperties` / `dwPropertyCount > 0` 决定是否附带属性块；
    ///   `bReturnPropertyValues` 决定是否带值。
    #[allow(clippy::too_many_arguments)] // COM vtable 签名固定
    #[allow(clippy::too_many_lines)] // 一次性 marshalling：解析续点 → 分页 → 属性 → out 参数
    fn Browse(
        &self,
        szitemid: &PCWSTR,
        pszcontinuationpoint: *mut PWSTR,
        dwmaxelementsreturned: u32,
        dwbrowsefilter: tagOPCBROWSEFILTER,
        szelementnamefilter: &PCWSTR,
        _szvendorfilter: &PCWSTR,
        breturnallproperties: BOOL,
        breturnpropertyvalues: BOOL,
        dwpropertycount: u32,
        pdwpropertyids: *const u32,
        pbmoreelements: *mut BOOL,
        pdwcount: *mut u32,
        ppbrowseelements: *mut *mut tagOPCBROWSEELEMENT,
    ) -> Result<()> {
        // 错误路径防御：out 一律先置 null（Delphi 客户端忽略 HRESULT 读 out → AV）。
        // 注意 pszcontinuationpoint 是 in/out：失败时不能动它（保留 client 传入的续点串），
        // 只在成功路径末尾替换；其余 out 逐个判空后写 null。
        if !pbmoreelements.is_null() {
            unsafe { *pbmoreelements = BOOL::from(false) };
        }
        if !pdwcount.is_null() {
            unsafe { *pdwcount = 0 };
        }
        if !ppbrowseelements.is_null() {
            unsafe { *ppbrowseelements = core::ptr::null_mut() };
        }
        if pszcontinuationpoint.is_null()
            || pbmoreelements.is_null()
            || pdwcount.is_null()
            || ppbrowseelements.is_null()
            || (dwpropertycount > 0 && pdwpropertyids.is_null())
        {
            return Err(E_POINTER.into());
        }
        let item_id = pwstr_to_string(PWSTR(szitemid.as_ptr().cast_mut()));
        // SAFETY: pszcontinuationpoint 非空（上面校验）。
        let cp_in = unsafe { *pszcontinuationpoint };
        // 解析续点：**先校验、后释放**——非法续点直接拒绝，不动续点槽也不释放原串
        //（若先 free 再报错，out 槽会残留悬垂指针，client 重试/释放即 double free）。
        // 旧续点只在成功路径末尾释放（所有权在 server）。
        let start = if cp_in.is_null() {
            0
        } else {
            let cp = pwstr_to_string(cp_in);
            match crate::objects::browse_da3::parse_continuation(&cp) {
                Some((id, offset)) if id == item_id => offset,
                _ => return Err(Error::from(OPC_E_INVALIDCONTINUATIONPOINT)),
            }
        };
        let name_filter = pcwstr_to_string(*szelementnamefilter);
        let elements = crate::objects::browse_da3::browse_elements(
            &*self.data_source,
            &item_id,
            dwbrowsefilter.0,
            &name_filter,
        );
        let total = elements.len();
        let limit = if dwmaxelementsreturned == 0 {
            usize::MAX
        } else {
            dwmaxelementsreturned as usize
        };
        let start = start.min(total);
        let end = start.saturating_add(limit).min(total);
        let more = end < total;
        // 属性 id 列表（空 = 全部内置属性，仅在 bReturnAllProperties 时使用）。
        // SAFETY: pdwpropertyids 含 dwpropertycount 项（上面校验）。
        let prop_ids: Vec<u32> = (0..dwpropertycount as usize)
            .map(|i| unsafe { *pdwpropertyids.add(i) })
            .collect();
        let want_all = breturnallproperties.as_bool();
        let with_values = breturnpropertyvalues.as_bool();
        let page = &elements[start..end];
        let n = page.len();
        // 续点串在分配元素数组之前准备：分配失败直接 OOM（避免 bMoreElements=TRUE 却无续点）。
        let cp_out = if more {
            let encoded = crate::objects::browse_da3::encode_continuation(&item_id, end);
            let p = alloc_wide_str(&encoded);
            if p.is_null() {
                return Err(Error::from(E_OUTOFMEMORY));
            }
            p
        } else {
            PWSTR::null()
        };
        let arr = if n == 0 {
            core::ptr::null_mut()
        } else {
            let Some(bytes) = size_of::<tagOPCBROWSEELEMENT>().checked_mul(n) else {
                // SAFETY: cp_out 由本函数上一段分配（可能为 null，CoTaskMemFree 容忍）。
                unsafe { CoTaskMemFree(Some(cp_out.0.cast())) };
                return Err(Error::from(E_OUTOFMEMORY));
            };
            // SAFETY: CoTaskMemAlloc elements[n]。
            let p = unsafe { CoTaskMemAlloc(bytes) }.cast::<tagOPCBROWSEELEMENT>();
            if p.is_null() {
                // SAFETY: 同上，释放已分配的续点串。
                unsafe { CoTaskMemFree(Some(cp_out.0.cast())) };
                return Err(E_OUTOFMEMORY.into());
            }
            p
        };
        for (i, e) in page.iter().enumerate() {
            let name = alloc_wide_str(&e.name);
            let id = alloc_wide_str(&e.item_id);
            if name.is_null() || id.is_null() {
                // 回滚：本轮串 + 之前元素（含属性块）+ 数组。
                // SAFETY: i 个元素已完整写入；数组由本函数分配。
                unsafe {
                    if !cp_out.is_null() {
                        CoTaskMemFree(Some(cp_out.0.cast()));
                    }
                    if !name.is_null() {
                        CoTaskMemFree(Some(name.0.cast()));
                    }
                    if !id.is_null() {
                        CoTaskMemFree(Some(id.0.cast()));
                    }
                    for k in 0..i {
                        let prev = &*arr.add(k);
                        CoTaskMemFree(Some(prev.szName.0.cast()));
                        CoTaskMemFree(Some(prev.szItemID.0.cast()));
                        free_property_block(&prev.ItemProperties);
                    }
                    CoTaskMemFree(Some(arr.cast()));
                }
                return Err(E_OUTOFMEMORY.into());
            }
            let props = if want_all || !prop_ids.is_empty() {
                let ids: &[u32] = if want_all { &[] } else { &prop_ids };
                alloc_property_block(&*self.data_source, &e.item_id, ids, with_values)
            } else {
                tagOPCITEMPROPERTIES::default()
            };
            if props.hrErrorID == E_OUTOFMEMORY {
                // SAFETY: 同上回滚路径（name/id 已分配，需一并释放）。
                unsafe {
                    if !cp_out.is_null() {
                        CoTaskMemFree(Some(cp_out.0.cast()));
                    }
                    CoTaskMemFree(Some(name.0.cast()));
                    CoTaskMemFree(Some(id.0.cast()));
                    for k in 0..i {
                        let prev = &*arr.add(k);
                        CoTaskMemFree(Some(prev.szName.0.cast()));
                        CoTaskMemFree(Some(prev.szItemID.0.cast()));
                        free_property_block(&prev.ItemProperties);
                    }
                    CoTaskMemFree(Some(arr.cast()));
                }
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: arr 含 n 个未初始化槽；i < n。tagOPCBROWSEELEMENT 含裸指针（无 Drop）。
            unsafe {
                std::ptr::write(
                    arr.add(i),
                    tagOPCBROWSEELEMENT {
                        szName: name,
                        szItemID: id,
                        dwFlagValue: if e.is_branch {
                            OPC_BROWSE_HASCHILDREN
                        } else {
                            0
                        },
                        dwReserved: 0,
                        ItemProperties: props,
                    },
                );
            }
        }
        // 成功路径：释放旧续点（server 拥有其生命周期）并写出新值。
        // SAFETY: 4 个 out 指针非空（上面校验）；cp_in 若非 null 由本 server 先前分配。
        unsafe {
            if !cp_in.is_null() {
                CoTaskMemFree(Some(cp_in.0.cast()));
            }
            *pszcontinuationpoint = cp_out;
            *pbmoreelements = BOOL::from(more);
            *pdwcount = u32::try_from(n).unwrap_or(u32::MAX);
            *ppbrowseelements = arr;
        }
        tracing::debug!(
            method = "Browse",
            item_id = %item_id,
            total,
            returned = n,
            more
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::ServerObj;
    use crate::data_source::GeneratedDataSource;
    use crate::objects::opc_error::{
        OPC_E_BADRIGHTS, OPC_E_INVALID_PID, OPC_E_INVALIDCONTINUATIONPOINT, OPC_E_UNKNOWNITEMID,
    };
    use crate::objects::pwstr_to_string;
    use opc_da_client::bindings::comn::IOPCCommon;
    use opc_da_client::bindings::da::{
        IEnumOPCItemAttributes, IOPCBrowseServerAddressSpace, IOPCDataCallback, IOPCItemIO,
        IOPCItemMgt, IOPCItemProperties, IOPCServer, IOPCServerPublicGroups, OPC_BRANCH,
        OPC_BROWSE_DOWN, OPC_BROWSE_TO, OPC_BROWSE_UP, OPC_FLAT, OPC_LEAF, OPC_NS_FLAT,
        OPC_NS_HIERARCHIAL, tagOPCBROWSEDIRECTION, tagOPCBROWSEELEMENT, tagOPCBROWSETYPE,
        tagOPCITEMPROPERTIES, tagOPCITEMRESULT, tagOPCITEMVQT,
    };
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, FILETIME, S_OK};
    use windows::Win32::System::Com::{
        CoTaskMemFree, IConnectionPoint, IConnectionPointContainer, IEnumString,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{BOOL, HRESULT, IUnknown, Interface, PCWSTR, PWSTR};

    /// 验证 4 接口 `#[implement]` 共存——QI 到 client connect 强制 cast 的 4 接口 +
    /// `IUnknown` 都成功。
    #[test]
    fn multi_interface_qi_succeeds() {
        let obj: IUnknown = ServerObj::new().into();
        assert!(obj.cast::<IOPCServer>().is_ok(), "QI IOPCServer 失败");
        assert!(obj.cast::<IOPCCommon>().is_ok(), "QI IOPCCommon 失败");
        assert!(
            obj.cast::<IConnectionPointContainer>().is_ok(),
            "QI IConnectionPointContainer 失败"
        );
        assert!(
            obj.cast::<IOPCItemProperties>().is_ok(),
            "QI IOPCItemProperties 失败"
        );
        assert!(
            obj.cast::<IOPCBrowseServerAddressSpace>().is_ok(),
            "QI IOPCBrowseServerAddressSpace 失败"
        );
        assert!(obj.cast::<IUnknown>().is_ok(), "QI IUnknown 失败");
    }

    /// `IOPCBrowseServerAddressSpace::QueryOrganization` 返回 OPC_NS_FLAT（SimDataSource flat）。
    #[test]
    fn browse_query_organization_returns_flat() {
        let server: IUnknown = ServerObj::new().into();
        let browse: IOPCBrowseServerAddressSpace = server
            .cast::<IOPCBrowseServerAddressSpace>()
            .expect("QI IOPCBrowseServerAddressSpace");
        // SAFETY: browse 同进程 implement 对象；QueryOrganization 返回 namespace 类型。
        let org = unsafe { browse.QueryOrganization() }.expect("QueryOrganization");
        assert_eq!(org, OPC_NS_FLAT, "SimDataSource flat 命名空间");
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 构造 GeneratedDataSource(2,2,3)=12 leaf 的 Server，QI 到 browse 接口。
    fn hier_browse() -> IOPCBrowseServerAddressSpace {
        let obj: IUnknown =
            ServerObj::with_data_source(Arc::new(GeneratedDataSource::new(2, 2, 3))).into();
        obj.cast::<IOPCBrowseServerAddressSpace>()
            .expect("QI browse")
    }

    /// `ChangeBrowsePosition(dir, s)`（封装 unsafe + wide 转换）。
    fn change_pos(b: &IOPCBrowseServerAddressSpace, dir: tagOPCBROWSEDIRECTION, s: &str) {
        // SAFETY: b 同进程 implement；ChangeBrowsePosition 改 browse_pos 栈。
        unsafe {
            b.ChangeBrowsePosition(dir, PCWSTR(wide(s).as_ptr()))
                .expect("ChangeBrowsePosition");
        }
    }

    /// `BrowseOPCItemIDs(browse_type)` → 收集全部枚举串（Next 到空）。
    fn collect_browse(
        b: &IOPCBrowseServerAddressSpace,
        browse_type: tagOPCBROWSETYPE,
    ) -> Vec<String> {
        // SAFETY: b 同进程 implement；BrowseOPCItemIDs 返 IEnumString，Next 取串（CoTaskMemFree 每个）。
        unsafe {
            let en = b
                .BrowseOPCItemIDs(browse_type, PCWSTR::null(), 0, 0)
                .expect("BrowseOPCItemIDs");
            let mut out = Vec::new();
            loop {
                let mut buf = [PWSTR::null(); 16];
                let mut fetched = 0u32;
                let hr = en.Next(&mut buf, Some(&raw mut fetched));
                if !hr.is_ok() || fetched == 0 {
                    break;
                }
                for p in buf.iter().take(fetched as usize) {
                    out.push(pwstr_to_string(*p));
                    CoTaskMemFree(Some(p.as_ptr() as *const _));
                }
            }
            out
        }
    }

    /// GeneratedDataSource(2,2,3)=12 leaf → QueryOrganization=OPC_NS_HIERARCHIAL。
    #[test]
    fn browse_hierarchical_query_organization() {
        let b = hier_browse();
        // SAFETY: b 同进程 implement；QueryOrganization 返 namespace 类型。
        let org = unsafe { b.QueryOrganization() }.expect("QueryOrganization");
        assert_eq!(org, OPC_NS_HIERARCHIAL, "GeneratedDataSource hierarchical");
    }

    /// root BrowseOPCItemIDs(BRANCH) → [plant0, plant1]（相对分支名）。
    #[test]
    fn browse_hierarchical_branch_at_root() {
        let b = hier_browse();
        let branches = collect_browse(&b, OPC_BRANCH);
        assert_eq!(branches, vec!["plant0".to_string(), "plant1".to_string()]);
    }

    /// 根节点 `BRANCH` + 标准客户端通配符 `*` → 全部分支（回归：曾被当子串返回 0）。
    #[test]
    fn browse_hierarchical_branch_wildcard_star() {
        let b = hier_browse();
        let crit = wide("*");
        // SAFETY: b 同进程 implement；crit 为有效宽串；返回枚举器由本测试释放。
        unsafe {
            let en = b
                .BrowseOPCItemIDs(OPC_BRANCH, PCWSTR(crit.as_ptr()), 0, 0)
                .expect("BrowseOPCItemIDs *");
            let mut out = Vec::new();
            loop {
                let mut buf = [PWSTR::null(); 16];
                let mut fetched = 0u32;
                let hr = en.Next(&mut buf, Some(&raw mut fetched));
                if !hr.is_ok() || fetched == 0 {
                    break;
                }
                for p in buf.iter().take(fetched as usize) {
                    out.push(pwstr_to_string(*p));
                    CoTaskMemFree(Some(p.as_ptr() as *const _));
                }
            }
            assert_eq!(out, vec!["plant0".to_string(), "plant1".to_string()]);
        }
    }

    /// DOWN plant0 → BRANCH=[line0,line1]；再 DOWN line0 → LEAF=[sensor0,sensor1,sensor2]（相对名）。
    #[test]
    fn browse_hierarchical_down_then_leaf() {
        let b = hier_browse();
        change_pos(&b, OPC_BROWSE_DOWN, "plant0");
        let lines = collect_browse(&b, OPC_BRANCH);
        assert_eq!(lines, vec!["line0".to_string(), "line1".to_string()]);
        change_pos(&b, OPC_BROWSE_DOWN, "line0");
        let sensors = collect_browse(&b, OPC_LEAF);
        assert_eq!(
            sensors,
            vec![
                "sensor0".to_string(),
                "sensor1".to_string(),
                "sensor2".to_string(),
            ]
        );
    }

    /// DOWN plant0 DOWN line0 → UP → 回 plant0 → BRANCH=[line0,line1]。
    #[test]
    fn browse_hierarchical_up() {
        let b = hier_browse();
        change_pos(&b, OPC_BROWSE_DOWN, "plant0");
        change_pos(&b, OPC_BROWSE_DOWN, "line0");
        change_pos(&b, OPC_BROWSE_UP, "");
        let lines = collect_browse(&b, OPC_BRANCH);
        assert_eq!(lines, vec!["line0".to_string(), "line1".to_string()]);
    }

    /// DOWN plant0 DOWN line0 → TO "" → 回 root → BRANCH=[plant0,plant1]。
    #[test]
    fn browse_hierarchical_to_root() {
        let b = hier_browse();
        change_pos(&b, OPC_BROWSE_DOWN, "plant0");
        change_pos(&b, OPC_BROWSE_DOWN, "line0");
        change_pos(&b, OPC_BROWSE_TO, "");
        let branches = collect_browse(&b, OPC_BRANCH);
        assert_eq!(branches, vec!["plant0".to_string(), "plant1".to_string()]);
    }

    /// DOWN plant0 DOWN line0 → GetItemID("sensor0") → "plant0.line0.sensor0"（相对名拼 full path）。
    #[test]
    fn browse_hierarchical_getitemid_resolves_full_path() {
        let b = hier_browse();
        change_pos(&b, OPC_BROWSE_DOWN, "plant0");
        change_pos(&b, OPC_BROWSE_DOWN, "line0");
        // SAFETY: b 同进程；GetItemID 返 CoTaskMemAlloc wide（pwstr_to_string 解析后 CoTaskMemFree）。
        let pwstr = unsafe { b.GetItemID(PCWSTR(wide("sensor0").as_ptr())) }.expect("GetItemID");
        assert_eq!(pwstr_to_string(pwstr), "plant0.line0.sensor0");
        unsafe { CoTaskMemFree(Some(pwstr.as_ptr() as *const _)) };
    }

    /// BrowseOPCItemIDs(FLAT) → 全部 12 leaf full id（跨分支，client 直接当 item id）。
    #[test]
    fn browse_hierarchical_flat_returns_all_full_ids() {
        let b = hier_browse();
        let all = collect_browse(&b, OPC_FLAT);
        assert_eq!(all.len(), 12, "2*2*3 = 12 leaf");
        assert!(
            all.iter()
                .all(|id| id.starts_with("plant") && id.matches('.').count() == 2),
            "每个 full id 应为 plant{{p}}.line{{l}}.sensor{{s}} 三段: {all:?}"
        );
        assert!(all.contains(&"plant0.line0.sensor0".to_string()));
        assert!(all.contains(&"plant1.line1.sensor2".to_string()));
    }

    /// flat 回归：SimDataSource → QueryOrganization=OPC_NS_FLAT，root LEAF=4 full id，BRANCH 空。
    #[test]
    fn browse_flat_sim_namespace_unchanged() {
        let server: IUnknown = ServerObj::new().into();
        let b: IOPCBrowseServerAddressSpace = server
            .cast::<IOPCBrowseServerAddressSpace>()
            .expect("QI browse");
        // SAFETY: b 同进程；QueryOrganization 返 namespace 类型。
        let org = unsafe { b.QueryOrganization() }.expect("QueryOrganization");
        assert_eq!(org, OPC_NS_FLAT, "SimDataSource flat");
        let leaves = collect_browse(&b, OPC_LEAF);
        assert_eq!(leaves.len(), 4, "4 内置 tag");
        assert!(leaves.contains(&"Random.Int4".to_string()));
        assert!(leaves.contains(&"Bucket Brigade.Int4".to_string()));
        assert!(collect_browse(&b, OPC_BRANCH).is_empty(), "flat 无 branch");
    }

    /// `IOPCItemProperties::QueryAvailableProperties`：已知 item 返回 5 property
    ///（DATATYPE/VALUE/QUALITY/ACCESS_RIGHTS/TIMESTAMP）。
    #[test]
    fn item_properties_query_returns_5_for_known_item() {
        let server: IOPCItemProperties = ServerObj::new().into();
        let id = wide("Random.Int4");
        let mut count = 0u32;
        let mut ids: *mut u32 = core::ptr::null_mut();
        let mut descs: *mut PWSTR = core::ptr::null_mut();
        let mut vts: *mut u16 = core::ptr::null_mut();
        // SAFETY: server 同进程 implement 对象；id 为 0 结尾 UTF-16。
        unsafe {
            server
                .QueryAvailableProperties(
                    PCWSTR(id.as_ptr()),
                    &raw mut count,
                    &raw mut ids,
                    &raw mut descs,
                    &raw mut vts,
                )
                .expect("QueryAvailableProperties");
        }
        assert_eq!(
            count, 5,
            "Random.Int4 应有 5 property（DATATYPE/VALUE/QUALITY/ACCESS_RIGHTS/TIMESTAMP）"
        );
        // 释放 descs（每个 wide）+ 3 个数组（CoTaskMemFree）。
        // SAFETY: count=5；descs 含 5 个 CoTaskMemAlloc 的 PWSTR。
        unsafe {
            for i in 0..count as usize {
                CoTaskMemFree(Some(descs.add(i).read().as_ptr() as *const _));
            }
            CoTaskMemFree(Some(ids.cast()));
            CoTaskMemFree(Some(descs.cast()));
            CoTaskMemFree(Some(vts.cast()));
        }
    }

    /// 0-item / 未知 item 错误路径必须把 out 指针置 null。
    ///
    /// 回归：Delphi 客户端（Prosys）发 0-item 属性请求做握手/清理，忽略 HRESULT 直接读
    /// out；旧实现返 E_POINTER 却不写 out → 客户端读未初始化栈指针 → access violation
    ///（"Read of address xxx"）。用非零哨兵初始化 out，调用后断言被置 null。
    #[test]
    fn item_properties_error_paths_null_out_pointers() {
        let server: IOPCItemProperties = ServerObj::new().into();
        let id = wide("Random.Int4");
        let unknown = wide("no.such.item");
        // 哨兵：非 0 的悬垂指针（仅检查是否被置 null，绝不解引用）。
        fn dangling<T>() -> *mut T {
            core::ptr::NonNull::<T>::dangling().as_ptr()
        }

        // QueryAvailableProperties：未知 item。
        unsafe {
            let mut count = 0u32;
            let mut ids = dangling::<u32>();
            let mut descs = dangling::<PWSTR>();
            let mut vts = dangling::<u16>();
            let hr = server.QueryAvailableProperties(
                PCWSTR(unknown.as_ptr()),
                &raw mut count,
                &raw mut ids,
                &raw mut descs,
                &raw mut vts,
            );
            assert!(hr.is_err(), "未知 item 应失败");
            assert!(
                ids.is_null(),
                "QueryAvailableProperties 未知 item 应置 null ids"
            );
            assert!(descs.is_null(), "应置 null descs");
            assert!(vts.is_null(), "应置 null vts");
        }

        // GetItemProperties：dwcount==0。
        unsafe {
            let mut values = dangling::<VARIANT>();
            let mut errors = dangling::<HRESULT>();
            let hr = server.GetItemProperties(
                PCWSTR(id.as_ptr()),
                0,
                core::ptr::null(),
                &raw mut values,
                &raw mut errors,
            );
            assert!(hr.is_err(), "0-item 应失败");
            assert!(
                values.is_null(),
                "GetItemProperties 0-item 应置 null values"
            );
            assert!(errors.is_null(), "应置 null errors");
        }

        // GetItemProperties：未知 item。
        unsafe {
            let pids = [1u32];
            let mut values = dangling::<VARIANT>();
            let mut errors = dangling::<HRESULT>();
            let hr = server.GetItemProperties(
                PCWSTR(unknown.as_ptr()),
                1,
                pids.as_ptr(),
                &raw mut values,
                &raw mut errors,
            );
            assert!(hr.is_err(), "未知 item 应失败");
            assert!(
                values.is_null(),
                "GetItemProperties 未知 item 应置 null values"
            );
            assert!(errors.is_null(), "应置 null errors");
        }

        // LookupItemIDs：dwcount==0。
        unsafe {
            let mut ids = dangling::<PWSTR>();
            let mut errors = dangling::<HRESULT>();
            let hr = server.LookupItemIDs(
                PCWSTR(id.as_ptr()),
                0,
                core::ptr::null(),
                &raw mut ids,
                &raw mut errors,
            );
            assert!(hr.is_err(), "0-item 应失败");
            assert!(ids.is_null(), "LookupItemIDs 0-item 应置 null ids");
            assert!(errors.is_null(), "应置 null errors");
        }

        // LookupItemIDs：未知 item。
        unsafe {
            let pids = [1u32];
            let mut ids = dangling::<PWSTR>();
            let mut errors = dangling::<HRESULT>();
            let hr = server.LookupItemIDs(
                PCWSTR(unknown.as_ptr()),
                1,
                pids.as_ptr(),
                &raw mut ids,
                &raw mut errors,
            );
            assert!(hr.is_err(), "未知 item 应失败");
            assert!(ids.is_null(), "LookupItemIDs 未知 item 应置 null ids");
            assert!(errors.is_null(), "应置 null errors");
        }
    }

    /// `IOPCCommon::GetErrorString`：HRESULT → 可读描述串。
    #[test]
    fn common_get_error_string_returns_description() {
        let server: IOPCCommon = ServerObj::new().into();
        // SAFETY: server 同进程；GetErrorString 返回 CoTaskMemAlloc wide（pwstr_to_string 解析）。
        let s_ok = unsafe { server.GetErrorString(S_OK) }.expect("GetErrorString S_OK");
        assert_eq!(pwstr_to_string(s_ok), "Success");
        let s_notimpl =
            unsafe { server.GetErrorString(E_NOTIMPL) }.expect("GetErrorString E_NOTIMPL");
        assert_eq!(pwstr_to_string(s_notimpl), "Not implemented");
    }

    /// AddGroup/RemoveGroup/GetStatus 联动：add 后 group_count 增，remove 后减。
    #[test]
    fn add_remove_group_updates_count() {
        let server: IOPCServer = ServerObj::new().into();
        // GetStatus 初始 group_count = 0。
        // SAFETY: GetStatus 返回 CoTaskMem 结构，调用方释放。
        let status_ptr = unsafe { server.GetStatus().expect("GetStatus") };
        unsafe {
            assert_eq!((*status_ptr).dwGroupCount, 0);
            windows::Win32::System::Com::CoTaskMemFree(Some(status_ptr.cast()));
        }
        // AddGroup → group_count = 1。
        // SAFETY: AddGroup 同进程 vtable 调用；riid=IOPCItemMgt::IID；out 指针有效。
        let mut hserver = 0u32;
        let mut revised = 0u32;
        let mut group: Option<IUnknown> = None;
        unsafe {
            server
                .AddGroup(
                    PCWSTR::null(),
                    true,
                    500,
                    0,
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                    &raw mut hserver,
                    &raw mut revised,
                    &<opc_da_client::bindings::da::IOPCItemMgt as Interface>::IID,
                    &raw mut group,
                )
                .expect("AddGroup");
        }
        assert_ne!(hserver, 0, "hServer 非 0");
        assert_eq!(revised, 500, "revised = requested");
        assert!(group.is_some(), "ppunk 非 None");
        let status_ptr = unsafe { server.GetStatus().expect("GetStatus 2") };
        unsafe {
            assert_eq!((*status_ptr).dwGroupCount, 1, "add 后 group_count=1");
            windows::Win32::System::Com::CoTaskMemFree(Some(status_ptr.cast()));
        }
        // RemoveGroup → group_count = 0。
        unsafe { server.RemoveGroup(hserver, false).expect("RemoveGroup") };
        let status_ptr = unsafe { server.GetStatus().expect("GetStatus 3") };
        unsafe {
            assert_eq!((*status_ptr).dwGroupCount, 0, "remove 后 group_count=0");
            windows::Win32::System::Com::CoTaskMemFree(Some(status_ptr.cast()));
        }
    }

    /// 关停通知：已 `Advise` 了 `IOPCShutdown` 的 client 必须收到 `ShutdownRequest`。
    ///
    /// 覆盖进程关停路径（`notify_all_shutdown` → GIT 取 proxy → `ShutdownRequest`）。
    #[test]
    fn notify_shutdown_reaches_advised_sink() {
        use super::notify_all_shutdown;
        use opc_da_client::bindings::comn::{IOPCShutdown, IOPCShutdown_Impl};
        use std::sync::Mutex;
        use std::sync::mpsc;
        use windows::Win32::System::Com::CoIncrementMTAUsage;
        use windows::core::implement;

        /// 记录收到的关停原因（`ShutdownRequest` 的 `szReason`）。
        #[implement(IOPCShutdown)]
        struct MockShutdownSink {
            tx: Mutex<Option<mpsc::Sender<String>>>,
        }

        impl IOPCShutdown_Impl for MockShutdownSink_Impl {
            fn ShutdownRequest(&self, szreason: &PCWSTR) -> windows::core::Result<()> {
                let reason = unsafe { szreason.to_string() }.unwrap_or_default();
                if let Ok(guard) = self.tx.lock()
                    && let Some(tx) = guard.as_ref()
                {
                    let _ = tx.send(reason);
                }
                Ok(())
            }
        }

        // SAFETY: CoIncrementMTAUsage 幂等；Advise 经 GIT 注册 sink 需要线程在 MTA。
        unsafe { CoIncrementMTAUsage() }.expect("CoIncrementMTAUsage");
        let container: IConnectionPointContainer = ServerObj::new().into();
        // SAFETY: container 是有效 COM 对象；IID/out 参数有效。
        let cp = unsafe { container.FindConnectionPoint(&IOPCShutdown::IID) }
            .expect("FindConnectionPoint");

        let (tx, rx) = mpsc::channel();
        let sink: IOPCShutdown = MockShutdownSink {
            tx: Mutex::new(Some(tx)),
        }
        .into();
        let sink_unknown: IUnknown = sink.cast().expect("cast IUnknown");
        // SAFETY: cp/sink_unknown 为有效 COM 接口；cookie 由 Advise 返回。
        let cookie = unsafe { cp.Advise(&sink_unknown) }.expect("Advise");

        notify_all_shutdown("test shutdown");
        let reason = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("sink 应在 5s 内收到 ShutdownRequest");
        assert_eq!(reason, "test shutdown", "原因串应透传");

        // SAFETY: cookie 来自上面的 Advise。
        unsafe { cp.Unadvise(cookie) }.expect("Unadvise");
    }

    // ── GetGroupByName / CreateGroupEnumerator / AddGroup 周期修订 ───────────

    /// 把 `IEnumString` 全部取完（每个串 CoTaskMemFree）。
    fn collect_enum(iter: &IEnumString) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let mut buf = [PWSTR::null(); 16];
            let mut fetched = 0u32;
            // SAFETY: iter 同进程；Next 写入 buf（容量 16），取到的串由调用方释放。
            let hr = unsafe { iter.Next(&mut buf, Some(&raw mut fetched)) };
            if hr.is_err() || fetched == 0 {
                break;
            }
            for slot in buf.iter().take(fetched as usize) {
                out.push(pwstr_to_string(*slot));
                // SAFETY: slot 由 Next 分配（CoTaskMemAlloc），所有权归调用方。
                unsafe { CoTaskMemFree(Some(slot.0.cast())) };
            }
        }
        out
    }

    /// `AddGroup` 一个 group，返回 `(h_server, revised_rate, IUnknown)`（测试辅助）。
    fn add_group_named(server: &IOPCServer, name: &str, rate: u32) -> (u32, u32, IUnknown) {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hserver = 0u32;
        let mut revised = 0u32;
        let mut group: Option<IUnknown> = None;
        // SAFETY: server 同进程；out 指针有效；riid=IOPCItemMgt。
        unsafe {
            server
                .AddGroup(
                    PCWSTR(wide.as_ptr()),
                    true,
                    rate,
                    0,
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                    &raw mut hserver,
                    &raw mut revised,
                    &<IOPCItemMgt as Interface>::IID,
                    &raw mut group,
                )
                .expect("AddGroup");
        }
        (hserver, revised, group.expect("ppunk"))
    }

    /// `GetGroupByName` 取回同名 group；未知名字返回 `E_INVALIDARG`。
    #[test]
    fn get_group_by_name_returns_group() {
        use windows::Win32::Foundation::E_INVALIDARG;
        let server: IOPCServer = ServerObj::new().into();
        let (_h, _revised, _group) = add_group_named(&server, "grp-a", 500);

        let wide: Vec<u16> = "grp-a\0".encode_utf16().collect();
        // SAFETY: server 同进程；riid=IOPCItemMgt。
        let found = unsafe {
            server.GetGroupByName(PCWSTR(wide.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect("GetGroupByName 已知名字");
        assert!(found.cast::<IOPCItemMgt>().is_ok(), "取回的 group 应可 QI");

        let missing: Vec<u16> = "nope\0".encode_utf16().collect();
        // SAFETY: 同上（未知名字）。
        let err = unsafe {
            server.GetGroupByName(PCWSTR(missing.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect_err("未知名字应失败");
        assert_eq!(err.code(), E_INVALIDARG, "未知名字应 E_INVALIDARG");
    }

    /// `CreateGroupEnumerator(OPC_ENUM_PRIVATE, IID_IEnumString)` 枚举 group 名；
    /// 不支持的 riid 返回 `E_NOINTERFACE`。
    #[test]
    fn create_group_enumerator_lists_names() {
        use opc_da_client::bindings::da::OPC_ENUM_PRIVATE;
        use windows::Win32::Foundation::E_NOINTERFACE;
        let server: IOPCServer = ServerObj::new().into();
        add_group_named(&server, "alpha", 500);
        add_group_named(&server, "beta", 500);

        let iid = IEnumString::IID;
        // SAFETY: server 同进程；iid 有效。
        let unk = unsafe { server.CreateGroupEnumerator(OPC_ENUM_PRIVATE, &raw const iid) }
            .expect("CreateGroupEnumerator");
        let iter: IEnumString = unk.cast().expect("QI IEnumString");
        let mut names = collect_enum(&iter);
        names.sort();
        assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);

        // 不支持的 riid → E_NOINTERFACE。
        let bad = IUnknown::IID;
        // SAFETY: 同上。
        let err = unsafe { server.CreateGroupEnumerator(OPC_ENUM_PRIVATE, &raw const bad) }
            .expect_err("不支持的 riid 应失败");
        assert_eq!(err.code(), E_NOINTERFACE);
    }

    /// `AddGroup` 对低于服务端下限的周期做修订（1ms → 100ms），`GetState` 回读修订值。
    #[test]
    fn add_group_revises_too_small_update_rate() {
        use opc_da_client::bindings::da::IOPCGroupStateMgt;
        let server: IOPCServer = ServerObj::new().into();
        let (_h, revised, group) = add_group_named(&server, "fast", 1);
        assert_eq!(revised, 100, "1ms 请求应被修订为 100ms");

        let gs: IOPCGroupStateMgt = group.cast().expect("QI IOPCGroupStateMgt");
        let mut rate = 0u32;
        let mut active = BOOL::default();
        let mut name = PWSTR::null();
        let mut time_bias = 0i32;
        let mut deadband = 0.0f32;
        let mut lcid = 0u32;
        let mut h_client = 0u32;
        let mut h_server = 0u32;
        // SAFETY: gs 同进程；8 个 out 指针有效。
        unsafe {
            gs.GetState(
                &raw mut rate,
                &raw mut active,
                &raw mut name,
                &raw mut time_bias,
                &raw mut deadband,
                &raw mut lcid,
                &raw mut h_client,
                &raw mut h_server,
            )
            .expect("GetState");
            assert_eq!(rate, 100, "GetState 应回读修订后的周期");
            CoTaskMemFree(Some(name.0.cast()));
        }
    }

    /// `AddGroup` 的 group 级 deadband：有限值钳到 [0,100]，NaN 返回 E_INVALIDARG 且不建组。
    #[test]
    fn add_group_clamps_deadband_and_rejects_nan() {
        use opc_da_client::bindings::da::IOPCGroupStateMgt;
        let server: IOPCServer = ServerObj::new().into();
        let name = wide("db-grp");
        let mut h = 0u32;
        let mut revised = 0u32;
        let mut group: Option<IUnknown> = None;
        let high = 150.0f32;
        // SAFETY: server 同进程；name/high/out 指针有效；riid=IOPCItemMgt。
        unsafe {
            server
                .AddGroup(
                    PCWSTR(name.as_ptr()),
                    true,
                    500,
                    0,
                    core::ptr::null(),
                    &raw const high,
                    0,
                    &raw mut h,
                    &raw mut revised,
                    &<IOPCItemMgt as Interface>::IID,
                    &raw mut group,
                )
                .expect("AddGroup high deadband");
        }
        let gs: IOPCGroupStateMgt = group.expect("ppunk").cast().expect("QI IOPCGroupStateMgt");
        let mut rate = 0u32;
        let mut active = BOOL::default();
        let mut gname = PWSTR::null();
        let mut tb = 0i32;
        let mut pd = 0.0f32;
        let mut lc = 0u32;
        let mut hc = 0u32;
        let mut hs = 0u32;
        // SAFETY: gs 同进程；8 个 out 指针有效。
        unsafe {
            gs.GetState(
                &raw mut rate,
                &raw mut active,
                &raw mut gname,
                &raw mut tb,
                &raw mut pd,
                &raw mut lc,
                &raw mut hc,
                &raw mut hs,
            )
            .expect("GetState");
            assert!((pd - 100.0).abs() < f32::EPSILON, "150% 应钳到 100%");
            CoTaskMemFree(Some(gname.0.cast()));
        }

        // NaN deadband：整调用失败，不创建新 group。
        let nan = f32::NAN;
        let mut h2 = 0u32;
        let mut revised2 = 0u32;
        let mut group2: Option<IUnknown> = None;
        // SAFETY: 同上。
        let err = unsafe {
            server.AddGroup(
                PCWSTR(name.as_ptr()),
                true,
                500,
                0,
                core::ptr::null(),
                &raw const nan,
                0,
                &raw mut h2,
                &raw mut revised2,
                &<IOPCItemMgt as Interface>::IID,
                &raw mut group2,
            )
        }
        .expect_err("NaN deadband 应 E_INVALIDARG");
        assert_eq!(err.code(), E_INVALIDARG);
        let status_ptr = unsafe { server.GetStatus() }.expect("GetStatus");
        // SAFETY: GetStatus 返回有效结构；vendor 串由本调用分配。
        unsafe {
            assert_eq!((*status_ptr).dwGroupCount, 1, "NaN AddGroup 不应留下 group");
            CoTaskMemFree(Some((*status_ptr).szVendorInfo.0.cast()));
            CoTaskMemFree(Some(status_ptr.cast()));
        }
    }

    /// `RemoveGroup(bForce=FALSE)` 在 group 仍有 item 时返回 OPC_S_INUSE 且不删除；
    /// `bForce=TRUE` 才真正删除。
    #[test]
    fn remove_group_respects_bforce() {
        use opc_da_client::bindings::da::tagOPCITEMDEF;
        use windows::Win32::Foundation::E_INVALIDARG;
        let server: IOPCServer = ServerObj::new().into();
        let (h, _rate, group) = add_group_named(&server, "force-grp", 500);
        let im: IOPCItemMgt = group.cast().expect("QI IOPCItemMgt");
        let item = wide("Random.Int4");
        let def = tagOPCITEMDEF {
            szAccessPath: PWSTR::null(),
            szItemID: PWSTR(item.as_ptr().cast_mut()),
            bActive: BOOL::from(true),
            hClient: 1,
            dwBlobSize: 0,
            pBlob: core::ptr::null_mut(),
            vtRequestedDataType: 0,
            wReserved: 0,
        };
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: server/group 同进程；def/out 指针有效。
        unsafe {
            im.AddItems(1, &raw const def, &raw mut results, &raw mut errs)
                .expect("AddItems");
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }

        // bForce=false：S_INUSE 是成功码（安全包装表现为 Ok），但 group 应保留。
        // SAFETY: server 同进程；参数为标量。
        unsafe { server.RemoveGroup(h, false) }.expect("S_INUSE 不该是失败");
        let name = wide("force-grp");
        // SAFETY: server 同进程；riid=IOPCItemMgt。
        unsafe {
            server
                .GetGroupByName(PCWSTR(name.as_ptr()), &<IOPCItemMgt as Interface>::IID)
                .expect("bForce=false 不应删除 group");
        }

        // bForce=true：真正删除。
        unsafe { server.RemoveGroup(h, true) }.expect("RemoveGroup force");
        let err = unsafe {
            server.GetGroupByName(PCWSTR(name.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect_err("force 后 group 应已删除");
        assert_eq!(err.code(), E_INVALIDARG);
    }

    /// group 的 `IConnectionPoint` 可反向查回 container（两阶段构造 attach 验证）。
    #[test]
    fn group_connection_point_returns_container() {
        let server: IOPCServer = ServerObj::new().into();
        let (_h, _rate, group) = add_group_named(&server, "cp-grp", 500);
        let container: IConnectionPointContainer = group.cast().expect("QI container");
        // SAFETY: container 同进程；IID/out 有效。
        let cp = unsafe { container.FindConnectionPoint(&IOPCDataCallback::IID) }
            .expect("FindConnectionPoint(IOPCDataCallback)");
        // SAFETY: cp 同进程；GetConnectionPointContainer 升级弱引用。
        let back =
            unsafe { cp.GetConnectionPointContainer() }.expect("GetConnectionPointContainer");
        assert_eq!(
            Interface::as_raw(&back),
            Interface::as_raw(&container),
            "group data cp 应回指 group 的 container"
        );
    }

    // ── browse 过滤 / IOPCItemIO / IOPCCommon locale ────────────────────────

    /// `BrowseOPCItemIDs` 的 datatype 过滤：只返回该 canonical 类型的叶子。
    #[test]
    fn browse_datatype_filter_returns_matching_leaves() {
        use windows::Win32::System::Variant::VT_R8;
        let b: IOPCBrowseServerAddressSpace = ServerObj::new().into();
        // SAFETY: b 同进程；PCWSTR::null() 合法（无过滤）。
        let all =
            unsafe { b.BrowseOPCItemIDs(OPC_LEAF, PCWSTR::null(), 0, 0) }.expect("browse all");
        let all = collect_enum(&all);
        assert_eq!(all.len(), 4, "SimDataSource 4 个 leaf");
        // SAFETY: 同上；按 VT_R8 过滤。
        let r8 =
            unsafe { b.BrowseOPCItemIDs(OPC_LEAF, PCWSTR::null(), VT_R8.0, 0) }.expect("browse r8");
        let r8 = collect_enum(&r8);
        assert_eq!(r8.len(), 2, "仅 Random.Real8 / Square Waves.Real8");
        assert!(
            r8.iter().all(|s| s.contains("Real8")),
            "过滤结果应全是 Real8: {r8:?}"
        );
    }

    /// `BrowseOPCItemIDs` 的 szFilterCriteria（子串、忽略大小写）过滤。
    #[test]
    fn browse_name_criteria_filter() {
        let b: IOPCBrowseServerAddressSpace = ServerObj::new().into();
        let crit: Vec<u16> = "random\0".encode_utf16().collect();
        // SAFETY: b 同进程；crit 为有效宽串。
        let filtered = unsafe { b.BrowseOPCItemIDs(OPC_LEAF, PCWSTR(crit.as_ptr()), 0, 0) }
            .expect("browse criteria");
        let filtered = collect_enum(&filtered);
        assert_eq!(filtered.len(), 2, "criteria=random 应只匹配 2 个");
        assert!(
            filtered.iter().all(|s| s.to_lowercase().contains("random")),
            "结果应匹配 criteria: {filtered:?}"
        );
    }

    /// `BrowseOPCItemIDs` 的 szFilterCriteria 通配符：`*` / `?`，忽略大小写。
    ///
    /// 标准 OPC 客户端（如 Prosys）在根节点传 `*`；旧实现按子串匹配，返回 0 个 item。
    #[test]
    fn browse_name_criteria_wildcard_filter() {
        let b: IOPCBrowseServerAddressSpace = ServerObj::new().into();
        let all: Vec<u16> = "*\0".encode_utf16().collect();
        // SAFETY: b 同进程；all 为有效宽串。
        let filtered =
            unsafe { b.BrowseOPCItemIDs(OPC_LEAF, PCWSTR(all.as_ptr()), 0, 0) }.expect("browse *");
        assert_eq!(
            collect_enum(&filtered).len(),
            4,
            "criteria=* 应匹配全部 leaf"
        );

        let random: Vec<u16> = "random.*\0".encode_utf16().collect();
        // SAFETY: 同上；random 为有效宽串。
        let filtered = unsafe { b.BrowseOPCItemIDs(OPC_LEAF, PCWSTR(random.as_ptr()), 0, 0) }
            .expect("browse random.*");
        let filtered = collect_enum(&filtered);
        assert_eq!(filtered.len(), 2, "criteria=random.* 应匹配 2 个");
        assert!(
            filtered
                .iter()
                .all(|s| s.to_lowercase().starts_with("random.")),
            "结果应匹配 criteria: {filtered:?}"
        );

        let one_char: Vec<u16> = "?andom.int?\0".encode_utf16().collect();
        // SAFETY: 同上；one_char 为有效宽串。
        let filtered = unsafe { b.BrowseOPCItemIDs(OPC_LEAF, PCWSTR(one_char.as_ptr()), 0, 0) }
            .expect("browse ?andom.int?");
        assert_eq!(
            collect_enum(&filtered).len(),
            1,
            "criteria=?andom.int? 应匹配 1 个"
        );
    }

    /// `IOPCItemIO::WriteVQT` + `Read`：不建 group 直接读写。
    #[test]
    fn item_io_reads_and_writes_without_group() {
        use crate::data_source::variant_i4;
        let io: IOPCItemIO = ServerObj::new().into();
        let item: Vec<u16> = "Bucket Brigade.Int4\0".encode_utf16().collect();
        let ids = [PCWSTR(item.as_ptr())];
        let vqt = [tagOPCITEMVQT {
            vDataValue: variant_i4(77),
            bQualitySpecified: BOOL::from(false),
            wQuality: 0,
            wReserved: 0,
            bTimeStampSpecified: BOOL::from(false),
            dwReserved: 0,
            ftTimeStamp: FILETIME::default(),
        }];
        let mut werrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: io 同进程；ids/vqt/out 指针有效。
        unsafe {
            io.WriteVQT(1, ids.as_ptr(), vqt.as_ptr(), &raw mut werrs)
                .expect("ItemIO::WriteVQT");
            assert_eq!(*werrs, S_OK, "直接写应成功");
            CoTaskMemFree(Some(werrs.cast()));
        }
        let mut values: *mut VARIANT = core::ptr::null_mut();
        let mut qualities: *mut u16 = core::ptr::null_mut();
        let mut timestamps: *mut FILETIME = core::ptr::null_mut();
        let mut rerrs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: 同上；out 数组由 Read 分配。
        unsafe {
            io.Read(
                1,
                ids.as_ptr(),
                core::ptr::null(),
                &raw mut values,
                &raw mut qualities,
                &raw mut timestamps,
                &raw mut rerrs,
            )
            .expect("ItemIO::Read");
            assert_eq!(*rerrs, S_OK);
            assert_eq!(*qualities, crate::data_source::OPC_QUALITY_GOOD);
            let v = &*values;
            assert_eq!(
                (*v.Anonymous.Anonymous).Anonymous.lVal,
                77,
                "直接读应回读写入值"
            );
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(qualities.cast()));
            CoTaskMemFree(Some(timestamps.cast()));
            CoTaskMemFree(Some(rerrs.cast()));
        }
    }

    /// `IOPCItemIO::WriteVQT` 错误码：只读 item → BADRIGHTS；未知 item → UNKNOWNITEMID。
    #[test]
    fn item_io_write_vqt_maps_opc_error_codes() {
        use crate::data_source::variant_i4;
        let io: IOPCItemIO = ServerObj::new().into();
        let ro: Vec<u16> = "Random.Int4\0".encode_utf16().collect();
        let unknown: Vec<u16> = "No.Such.Tag\0".encode_utf16().collect();
        let ids = [PCWSTR(ro.as_ptr()), PCWSTR(unknown.as_ptr())];
        let make_vqt = || tagOPCITEMVQT {
            vDataValue: variant_i4(1),
            bQualitySpecified: BOOL::from(false),
            wQuality: 0,
            wReserved: 0,
            bTimeStampSpecified: BOOL::from(false),
            dwReserved: 0,
            ftTimeStamp: FILETIME::default(),
        };
        let vqt = [make_vqt(), make_vqt()];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: io 同进程；ids/vqt/out 指针有效。
        unsafe {
            io.WriteVQT(2, ids.as_ptr(), vqt.as_ptr(), &raw mut errs)
                .expect("ItemIO::WriteVQT");
            assert_eq!(*errs, OPC_E_BADRIGHTS, "只读 item 应 BADRIGHTS");
            assert_eq!(
                *errs.add(1),
                OPC_E_UNKNOWNITEMID,
                "未知 item 应 UNKNOWNITEMID"
            );
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// `IOPCCommon` 的 locale 往返 + 可用 locale 列表。
    #[test]
    fn common_locale_round_trip() {
        let c: IOPCCommon = ServerObj::new().into();
        // SAFETY: c 同进程；参数为标量/out 指针。
        unsafe {
            assert_eq!(c.GetLocaleID().expect("GetLocaleID"), 0, "默认 0");
            c.SetLocaleID(1033).expect("SetLocaleID");
            assert_eq!(c.GetLocaleID().expect("GetLocaleID"), 1033);
            let mut count = 0u32;
            let mut ptr: *mut u32 = core::ptr::null_mut();
            c.QueryAvailableLocaleIDs(&raw mut count, &raw mut ptr)
                .expect("QueryAvailableLocaleIDs");
            assert_eq!(count, 2, "支持 0（系统默认）+ 当前 1033");
            assert_eq!(*ptr, 0);
            assert_eq!(*ptr.add(1), 1033);
            CoTaskMemFree(Some(ptr.cast()));

            // 不支持的 locale → E_INVALIDARG，且已设 locale 不变。
            let err = c.SetLocaleID(1041).expect_err("不支持 locale 应失败");
            assert_eq!(err.code(), E_INVALIDARG);
            assert_eq!(c.GetLocaleID().expect("GetLocaleID"), 1033);
        }
    }

    /// `EnumConnectionPoints`：server 只暴露 1 个连接点（`IOPCShutdown`），再取为空。
    #[test]
    fn server_enum_connection_points_lists_shutdown_cp() {
        let cpc: IConnectionPointContainer = ServerObj::new().into();
        // SAFETY: cpc 同进程。
        let en = unsafe { cpc.EnumConnectionPoints() }.expect("EnumConnectionPoints");
        let mut buf: [Option<IConnectionPoint>; 4] = std::array::from_fn(|_| None);
        let mut fetched = 0u32;
        // SAFETY: en 同进程；buf 容量 4。
        let hr = unsafe { en.Next(&mut buf, &raw mut fetched) };
        assert!(hr.is_ok(), "Next 应成功");
        assert_eq!(fetched, 1, "server 只有 1 个连接点");
        assert!(buf[0].is_some(), "应返回有效连接点");
        // 已到尾：再取一次 fetched=0。
        let mut buf2: [Option<IConnectionPoint>; 4] = std::array::from_fn(|_| None);
        let mut fetched2 = 0u32;
        // SAFETY: 同上。
        let _ = unsafe { en.Next(&mut buf2, &raw mut fetched2) };
        assert_eq!(fetched2, 0, "第二次 Next 应取不到");
    }

    // ── public groups（IOPCPublicGroupStateMgt + IOPCServerPublicGroups） ──

    /// private group 不能按名字查到；`MoveToPublic` 后可见，`RemovePublicGroup` 后再次不可见。
    #[test]
    fn public_group_visibility_follows_move_and_remove() {
        use opc_da_client::bindings::da::IOPCPublicGroupStateMgt;
        use windows::Win32::Foundation::E_INVALIDARG;
        let server: IOPCServer = ServerObj::new().into();
        let (h, _rate, group) = add_group_named(&server, "pub-a", 500);
        let name = wide("pub-a");
        let spg: IOPCServerPublicGroups = server.cast().expect("QI IOPCServerPublicGroups");

        // 未 MoveToPublic：GetPublicGroupByName 应失败。
        // SAFETY: spg 同进程；name 在本测试内存活；riid=IOPCItemMgt。
        let err = unsafe { spg.GetPublicGroupByName(PCWSTR(name.as_ptr()), &IOPCItemMgt::IID) }
            .expect_err("private group 不应可按名字查到");
        assert_eq!(err.code(), E_INVALIDARG);

        // MoveToPublic：状态翻转 + 可按名字取到。
        let pgs: IOPCPublicGroupStateMgt = group.cast().expect("QI IOPCPublicGroupStateMgt");
        // SAFETY: pgs 同进程；参数为标量/out。
        unsafe {
            assert!(
                !pgs.GetState().expect("GetState").as_bool(),
                "初始应为 private"
            );
            pgs.MoveToPublic().expect("MoveToPublic");
            assert!(
                pgs.GetState().expect("GetState").as_bool(),
                "MoveToPublic 后应为 public"
            );
        }
        // SAFETY: spg 同进程；name 存活；riid=IOPCItemMgt。
        let found = unsafe { spg.GetPublicGroupByName(PCWSTR(name.as_ptr()), &IOPCItemMgt::IID) }
            .expect("public group 应可按名字查到");
        assert!(found.cast::<IOPCItemMgt>().is_ok(), "取回的接口应可 QI");

        // RemovePublicGroup：可见性结束；重复删除返回 E_INVALIDARG。
        // SAFETY: spg 同进程；参数为标量。
        unsafe { spg.RemovePublicGroup(h, false) }.expect("RemovePublicGroup");
        // SAFETY: 同上。
        let err = unsafe { spg.GetPublicGroupByName(PCWSTR(name.as_ptr()), &IOPCItemMgt::IID) }
            .expect_err("移除后不应再查到");
        assert_eq!(err.code(), E_INVALIDARG);
        // SAFETY: 同上。
        let err = unsafe { spg.RemovePublicGroup(h, false) }.expect_err("重复移除应失败");
        assert_eq!(err.code(), E_INVALIDARG);
    }

    /// public group 跨 `ServerObj` 实例可见（DCOM 每个 client 一个 ServerObj 的场景）。
    #[test]
    fn public_group_visible_across_server_instances() {
        use opc_da_client::bindings::da::IOPCPublicGroupStateMgt;
        let owner: IOPCServer = ServerObj::new().into();
        let other: IOPCServer = ServerObj::new().into();
        let (_h, _rate, group) = add_group_named(&owner, "cross-a", 500);
        let pgs: IOPCPublicGroupStateMgt = group.cast().expect("QI IOPCPublicGroupStateMgt");
        // SAFETY: pgs 同进程。
        unsafe { pgs.MoveToPublic().expect("MoveToPublic") };

        // 另一个 ServerObj 实例也能按名字取到——public 注册表是进程级的。
        let name = wide("cross-a");
        let other_pg: IOPCServerPublicGroups = other.cast().expect("QI IOPCServerPublicGroups");
        // SAFETY: other_pg 同进程；name 存活；riid=IOPCItemMgt。
        let found =
            unsafe { other_pg.GetPublicGroupByName(PCWSTR(name.as_ptr()), &IOPCItemMgt::IID) }
                .expect("跨 ServerObj 应能查到 public group");
        let im: IOPCItemMgt = found.cast().expect("QI IOPCItemMgt");
        // 取到的就是原 group：AddItems 后能读回同一 handle 集合（这里只验证 QI + 枚举器可用）。
        let iid_enum = IEnumOPCItemAttributes::IID;
        // SAFETY: im 同进程；iid_enum 有效。
        let unk = unsafe { im.CreateEnumerator(&raw const iid_enum) }.expect("CreateEnumerator");
        assert!(unk.cast::<IEnumOPCItemAttributes>().is_ok());
    }

    /// `CloneGroup` 的产物不经过 `AddGroup`，因此不能转 public（返回 `E_FAIL`）。
    #[test]
    fn clone_group_is_registered_and_can_become_public() {
        use opc_da_client::bindings::da::{IOPCGroupStateMgt, IOPCPublicGroupStateMgt};
        let server: IOPCServer = ServerObj::new().into();
        let (_h, _rate, group) = add_group_named(&server, "clone-a", 500);
        let gs: IOPCGroupStateMgt = group.cast().expect("QI IOPCGroupStateMgt");
        let clone_name = wide("clone-a-copy");
        // SAFETY: gs 同进程；clone_name 存活；riid 有效。
        let cloned = unsafe { gs.CloneGroup(PCWSTR(clone_name.as_ptr()), &IOPCGroupStateMgt::IID) }
            .expect("CloneGroup");
        let cloned_pgs: IOPCPublicGroupStateMgt =
            cloned.cast().expect("QI IOPCPublicGroupStateMgt");
        // clone 的 data cp 也应回指自身的 container（CloneGroup 路径的 attach 验证）。
        let container: IConnectionPointContainer = cloned.cast().expect("QI container");
        // SAFETY: container 同进程；IID/out 有效。
        let cp = unsafe { container.FindConnectionPoint(&IOPCDataCallback::IID) }
            .expect("FindConnectionPoint(IOPCDataCallback)");
        // SAFETY: cp 同进程；升级弱引用。
        let back =
            unsafe { cp.GetConnectionPointContainer() }.expect("GetConnectionPointContainer");
        assert_eq!(
            Interface::as_raw(&back),
            Interface::as_raw(&container),
            "clone 的 data cp 应回指 clone 的 container"
        );
        // clone 已登记到 ServerObj：可按名查找、计入 group count、可转 public。
        let found = unsafe {
            server.GetGroupByName(
                PCWSTR(clone_name.as_ptr()),
                &<IOPCItemMgt as Interface>::IID,
            )
        }
        .expect("clone 应可按名查找到");
        assert!(found.cast::<IOPCItemMgt>().is_ok());
        let status_ptr = unsafe { server.GetStatus() }.expect("GetStatus");
        // SAFETY: GetStatus 返回有效结构；vendor 串由本调用分配。
        unsafe {
            assert_eq!((*status_ptr).dwGroupCount, 2, "source + clone 两个 group");
            CoTaskMemFree(Some((*status_ptr).szVendorInfo.0.cast()));
            CoTaskMemFree(Some(status_ptr.cast()));
        }
        // SAFETY: cloned_pgs 同进程。
        unsafe { cloned_pgs.MoveToPublic() }.expect("clone 已登记，可转 public");
        // SAFETY: 同上。
        assert!(unsafe { cloned_pgs.GetState().expect("GetState") }.as_bool());
    }

    // ── IOPCBrowse（DA 3.0） ────────────────────────────────────────────────

    /// 释放一页 browse 元素（含每元素的属性块）。
    ///
    /// # Safety
    ///
    /// `elems` 必须是 `IOPCBrowse::Browse` 返回的数组，且此后未被释放。
    unsafe fn free_browse_page(elems: *mut tagOPCBROWSEELEMENT, count: u32) {
        if elems.is_null() {
            return;
        }
        // SAFETY: 调用方保证数组含 count 个完整元素。
        unsafe {
            for i in 0..count as usize {
                let e = &*elems.add(i);
                CoTaskMemFree(Some(e.szName.0.cast()));
                CoTaskMemFree(Some(e.szItemID.0.cast()));
                super::free_property_block(&e.ItemProperties);
            }
            CoTaskMemFree(Some(elems.cast()));
        }
    }

    /// `IOPCBrowse::Browse`：分页（2 + 续点 + 2）+ 属性块 + 元素名/item id + 子节点标志。
    #[test]
    fn browse_da3_pages_with_continuation_and_properties() {
        use opc_da_client::bindings::da::{IOPCBrowse, OPC_BROWSE_FILTER_ITEMS};
        let b: IOPCBrowse = ServerObj::new().into();

        // 第一页：2 个元素 + 续点 + 全部属性（带值）。
        let mut cp = PWSTR::null();
        let mut more = BOOL::default();
        let mut count = 0u32;
        let mut elems: *mut tagOPCBROWSEELEMENT = core::ptr::null_mut();
        // SAFETY: b 同进程；参数/out 指针有效。
        unsafe {
            b.Browse(
                PCWSTR::null(),
                &raw mut cp,
                2,
                OPC_BROWSE_FILTER_ITEMS,
                PCWSTR::null(),
                PCWSTR::null(),
                true,
                true,
                &[],
                &raw mut more,
                &raw mut count,
                &raw mut elems,
            )
            .expect("Browse page 1");
            assert_eq!(count, 2, "第一页 2 个元素");
            assert!(more.as_bool(), "还有剩余元素");
            assert!(!cp.is_null(), "应返回续点");
            let e0 = &*elems;
            assert!(!e0.szName.is_null() && !e0.szItemID.is_null());
            assert_eq!(e0.dwFlagValue, 0, "flat 叶子无子节点标志");
            assert_eq!(e0.ItemProperties.hrErrorID, S_OK);
            assert_eq!(e0.ItemProperties.dwNumProperties, 5, "应带 5 个属性");
            free_browse_page(elems, count);
        }

        // 第二页：回传续点，应拿到剩余 2 个且没有更多。
        let mut cp2 = cp;
        let mut more2 = BOOL::default();
        let mut count2 = 0u32;
        let mut elems2: *mut tagOPCBROWSEELEMENT = core::ptr::null_mut();
        // SAFETY: 同上；cp2 是上一页返回的续点（server 拥有，本调用内释放）。
        unsafe {
            b.Browse(
                PCWSTR::null(),
                &raw mut cp2,
                2,
                OPC_BROWSE_FILTER_ITEMS,
                PCWSTR::null(),
                PCWSTR::null(),
                false,
                false,
                &[],
                &raw mut more2,
                &raw mut count2,
                &raw mut elems2,
            )
            .expect("Browse page 2");
            assert_eq!(count2, 2, "第二页 2 个元素");
            assert!(!more2.as_bool(), "已无剩余元素");
            assert!(cp2.is_null(), "无更多元素时不返回续点");
            assert_eq!(
                (*elems2).ItemProperties.dwNumProperties,
                0,
                "未请求属性时不应附带属性块"
            );
            free_browse_page(elems2, count2);
        }
    }

    /// `IOPCBrowse::GetProperties`：批量属性；未知 item 的 `hrErrorID` 为 `OPC_E_UNKNOWNITEMID`。
    #[test]
    fn browse_da3_get_properties_batch() {
        use opc_da_client::bindings::da::IOPCBrowse;
        let b: IOPCBrowse = ServerObj::new().into();
        let known = wide("Random.Int4");
        let unknown = wide("No.Such.Tag");
        let ids = [PCWSTR(known.as_ptr()), PCWSTR(unknown.as_ptr())];
        let mut blocks: *mut tagOPCITEMPROPERTIES = core::ptr::null_mut();
        // SAFETY: b 同进程；ids/out 指针有效。
        unsafe {
            b.GetProperties(2, ids.as_ptr(), true, &[], &raw mut blocks)
                .expect("GetProperties");
            let k = &*blocks;
            assert_eq!(k.hrErrorID, S_OK);
            assert_eq!(k.dwNumProperties, 5, "已知 item 5 个属性");
            let u = &*blocks.add(1);
            assert_eq!(
                u.hrErrorID, OPC_E_UNKNOWNITEMID,
                "未知 item 应报 UNKNOWNITEMID"
            );
            assert_eq!(u.dwNumProperties, 0);
            super::free_property_block(k);
            CoTaskMemFree(Some(blocks.cast()));
        }
    }

    /// A1：`SetName` 后按新名查找成功、旧名失败；枚举器返回实时名字。
    #[test]
    fn rename_group_updates_name_lookup() {
        use opc_da_client::bindings::da::{IOPCGroupStateMgt, OPC_ENUM_PRIVATE};
        let server: IOPCServer = ServerObj::new().into();
        let (_h, _rate, group) = add_group_named(&server, "old-name", 500);
        let gs: IOPCGroupStateMgt = group.cast().expect("QI IOPCGroupStateMgt");
        let new_name = wide("new-name");
        // SAFETY: gs 同进程；new_name 存活。
        unsafe { gs.SetName(PCWSTR(new_name.as_ptr())) }.expect("SetName");

        let new_w = wide("new-name");
        // SAFETY: server 同进程；riid=IOPCItemMgt。
        let found = unsafe {
            server.GetGroupByName(PCWSTR(new_w.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect("按新名应查到 group");
        assert!(found.cast::<IOPCItemMgt>().is_ok());

        let old_w = wide("old-name");
        // SAFETY: 同上。
        let err = unsafe {
            server.GetGroupByName(PCWSTR(old_w.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect_err("旧名不应再命中");
        assert_eq!(err.code(), E_INVALIDARG);

        let iid = IEnumString::IID;
        // SAFETY: server 同进程；iid 有效。
        let unk = unsafe { server.CreateGroupEnumerator(OPC_ENUM_PRIVATE, &raw const iid) }
            .expect("CreateGroupEnumerator");
        let iter: IEnumString = unk.cast().expect("QI IEnumString");
        let names = collect_enum(&iter);
        assert!(
            names.contains(&"new-name".to_string()),
            "应含新名: {names:?}"
        );
        assert!(
            !names.contains(&"old-name".to_string()),
            "不应含旧名: {names:?}"
        );
    }

    /// A1（public 分支）：public group 改名后按新名可查、旧名失效。
    #[test]
    fn rename_public_group_updates_registry() {
        use opc_da_client::bindings::da::{IOPCGroupStateMgt, IOPCPublicGroupStateMgt};
        let server: IOPCServer = ServerObj::new().into();
        let spg: IOPCServerPublicGroups = server.cast().expect("QI IOPCServerPublicGroups");
        let (_h, _rate, group) = add_group_named(&server, "pub-old", 500);
        let pgs: IOPCPublicGroupStateMgt = group.cast().expect("QI IOPCPublicGroupStateMgt");
        // SAFETY: pgs 同进程。
        unsafe { pgs.MoveToPublic() }.expect("MoveToPublic");

        let gs: IOPCGroupStateMgt = group.cast().expect("QI IOPCGroupStateMgt");
        let new_name = wide("pub-new");
        // SAFETY: gs 同进程；new_name 存活。
        unsafe { gs.SetName(PCWSTR(new_name.as_ptr())) }.expect("SetName");

        let n = wide("pub-new");
        // SAFETY: spg 同进程；riid=IOPCItemMgt。
        let found = unsafe {
            spg.GetPublicGroupByName(PCWSTR(n.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect("public 新名应可查");
        assert!(found.cast::<IOPCItemMgt>().is_ok());

        let o = wide("pub-old");
        // SAFETY: 同上。
        let err = unsafe {
            spg.GetPublicGroupByName(PCWSTR(o.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect_err("public 旧名不应再命中");
        assert_eq!(err.code(), E_INVALIDARG);
    }

    /// A4：两个 public group 重名 → 第二个 `MoveToPublic` 被拒（E_FAIL）。
    #[test]
    fn public_group_duplicate_name_rejected() {
        use opc_da_client::bindings::da::IOPCPublicGroupStateMgt;
        use windows::Win32::Foundation::E_FAIL;
        let s1: IOPCServer = ServerObj::new().into();
        let s2: IOPCServer = ServerObj::new().into();
        let (_h1, _, g1) = add_group_named(&s1, "dup-pub", 500);
        let (_h2, _, g2) = add_group_named(&s2, "dup-pub", 500);
        let p1: IOPCPublicGroupStateMgt = g1.cast().expect("QI");
        let p2: IOPCPublicGroupStateMgt = g2.cast().expect("QI");
        // SAFETY: 同进程。
        unsafe { p1.MoveToPublic() }.expect("第一个 MoveToPublic 应成功");
        let err = unsafe { p2.MoveToPublic() }.expect_err("重名的第二个应被拒");
        assert_eq!(err.code(), E_FAIL, "重名应 E_FAIL");
        // SAFETY: 同上；第二个仍是 private。
        assert!(!unsafe { p2.GetState().expect("GetState") }.as_bool());
    }

    /// A4：`RemovePublicGroup(h)` 只移除本 ServerObj 的 group（handle 跨 ServerObj 会重复）。
    #[test]
    fn remove_public_group_scoped_to_owner() {
        use opc_da_client::bindings::da::IOPCPublicGroupStateMgt;
        let sa: IOPCServer = ServerObj::new().into();
        let sb: IOPCServer = ServerObj::new().into();
        let (_ha, _, ga) = add_group_named(&sa, "iso-a", 500);
        let (hb, _, gb) = add_group_named(&sb, "iso-b", 500);
        let pa: IOPCPublicGroupStateMgt = ga.cast().expect("QI");
        let pb: IOPCPublicGroupStateMgt = gb.cast().expect("QI");
        // SAFETY: 同进程。
        unsafe {
            pa.MoveToPublic().expect("A MoveToPublic");
            pb.MoveToPublic().expect("B MoveToPublic");
        }
        let pg_a: IOPCServerPublicGroups = sa.cast().expect("QI");
        let pg_b: IOPCServerPublicGroups = sb.cast().expect("QI");

        // B 删除自己的 handle：只应移除 iso-b。
        // SAFETY: pg_b 同进程。
        unsafe { pg_b.RemovePublicGroup(hb, false) }.expect("B RemovePublicGroup");

        let nb = wide("iso-b");
        // SAFETY: 同上。
        let err = unsafe {
            pg_b.GetPublicGroupByName(PCWSTR(nb.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect_err("iso-b 已移除");
        assert_eq!(err.code(), E_INVALIDARG);

        let na = wide("iso-a");
        // SAFETY: 同上；A 的 public group 不受影响。
        let found = unsafe {
            pg_a.GetPublicGroupByName(PCWSTR(na.as_ptr()), &<IOPCItemMgt as Interface>::IID)
        }
        .expect("iso-a 应仍可查");
        assert!(found.cast::<IOPCItemMgt>().is_ok());
    }

    /// A6：`IOPCItemIO::Read` 未知 item 逐项报 `OPC_E_UNKNOWNITEMID`（不是 S_OK + BAD）。
    #[test]
    fn item_io_unknown_item_returns_unknownitemid() {
        use opc_da_client::bindings::da::IOPCItemIO;
        let io: IOPCItemIO = ServerObj::new().into();
        let known = wide("Random.Int4");
        let unknown = wide("No.Such.Tag");
        let ids = [PCWSTR(known.as_ptr()), PCWSTR(unknown.as_ptr())];
        let mut values: *mut VARIANT = core::ptr::null_mut();
        let mut qualities: *mut u16 = core::ptr::null_mut();
        let mut timestamps: *mut FILETIME = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: io 同进程；ids/out 指针有效。
        unsafe {
            io.Read(
                2,
                ids.as_ptr(),
                core::ptr::null(),
                &raw mut values,
                &raw mut qualities,
                &raw mut timestamps,
                &raw mut errs,
            )
            .expect("ItemIO::Read");
            assert_eq!(*errs, S_OK, "已知 item S_OK");
            assert_eq!(
                *errs.add(1),
                OPC_E_UNKNOWNITEMID,
                "未知 item 应 OPC_E_UNKNOWNITEMID"
            );
            assert_eq!(*qualities.add(1), crate::data_source::OPC_QUALITY_BAD);
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(qualities.cast()));
            CoTaskMemFree(Some(timestamps.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }
    }

    /// A9：`GetStatus` 报 DA 3.0 版本号，并按 group 周期/active item 估算带宽。
    #[test]
    fn get_status_reports_da3_version_and_bandwidth() {
        use opc_da_client::bindings::da::tagOPCITEMDEF;
        let server: IOPCServer = ServerObj::new().into();
        let (_h, _rate, group) = add_group_named(&server, "bw", 500);
        let im: IOPCItemMgt = group.cast().expect("QI IOPCItemMgt");
        let w1 = wide("Random.Int4");
        let w2 = wide("Random.Real8");
        let defs = [
            tagOPCITEMDEF {
                szAccessPath: PWSTR::null(),
                szItemID: PWSTR(w1.as_ptr().cast_mut()),
                bActive: BOOL::from(true),
                hClient: 1,
                dwBlobSize: 0,
                pBlob: core::ptr::null_mut(),
                vtRequestedDataType: 0,
                wReserved: 0,
            },
            tagOPCITEMDEF {
                szAccessPath: PWSTR::null(),
                szItemID: PWSTR(w2.as_ptr().cast_mut()),
                bActive: BOOL::from(true),
                hClient: 2,
                dwBlobSize: 0,
                pBlob: core::ptr::null_mut(),
                vtRequestedDataType: 0,
                wReserved: 0,
            },
        ];
        let mut results: *mut opc_da_client::bindings::da::tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: im 同进程；defs/out 指针有效。
        unsafe {
            im.AddItems(2, defs.as_ptr(), &raw mut results, &raw mut errors)
                .expect("AddItems");
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));
        }
        // SAFETY: GetStatus 返回 CoTaskMem 结构，调用方释放。
        let status = unsafe { server.GetStatus() }.expect("GetStatus");
        // SAFETY: status 有效。
        unsafe {
            assert_eq!((*status).wMajorVersion, 3, "应报 DA 3.0");
            assert_eq!((*status).wMinorVersion, 0);
            assert!((*status).dwBandWidth > 0, "带宽估算应 > 0");
            CoTaskMemFree(Some(status.cast()));
        }
    }

    /// B1：非法续点被拒绝（OPC_E_INVALIDCONTINUATIONPOINT）且 out 槽保持原指针（不提前释放 → 无悬垂）。
    #[test]
    fn browse_invalid_continuation_rejected_without_freeing() {
        use opc_da_client::bindings::da::{IOPCBrowse, OPC_BROWSE_FILTER_ITEMS};
        let b: IOPCBrowse = ServerObj::new().into();
        // 构造一个合法分配的"旧续点"串（内容非法，解析必失败）。
        let bogus = wide("not-a-continuation");
        // SAFETY: CoTaskMemAlloc 分配 bogus.len()*2 字节。
        let mem =
            unsafe { windows::Win32::System::Com::CoTaskMemAlloc(bogus.len() * 2) }.cast::<u16>();
        assert!(!mem.is_null());
        // SAFETY: mem 刚分配足够空间；拷贝宽串。
        unsafe { std::ptr::copy_nonoverlapping(bogus.as_ptr(), mem, bogus.len()) };
        let original = PWSTR(mem);
        let mut cp = original;
        let mut more = BOOL::default();
        let mut count = 0u32;
        let mut elems: *mut tagOPCBROWSEELEMENT = core::ptr::null_mut();
        // SAFETY: b 同进程；cp 指向本测试分配的内存；其余 out 指针有效。
        let err = unsafe {
            b.Browse(
                PCWSTR::null(),
                &raw mut cp,
                2,
                OPC_BROWSE_FILTER_ITEMS,
                PCWSTR::null(),
                PCWSTR::null(),
                false,
                false,
                &[],
                &raw mut more,
                &raw mut count,
                &raw mut elems,
            )
        }
        .expect_err("非法续点应被拒");
        assert_eq!(err.code(), OPC_E_INVALIDCONTINUATIONPOINT);
        // out 槽未被改写/释放：仍等于传入指针。
        assert_eq!(cp.0, original.0, "非法续点时不得改写 out 槽");
        // 测试释放一次（若 server 已提前释放，这里会 double free）。
        // SAFETY: 指针由本测试分配且未被 server 释放。
        unsafe { CoTaskMemFree(Some(cp.0.cast())) };
    }

    // ── C3 特征测试：重构前锁住 IOPCItemProperties 三方法的现状 ─────────────

    /// 测试辅助：调 `GetItemProperties` 并把结果按值拷出（深拷贝 VARIANT），释放 COM 内存。
    fn read_props(
        server: &IOPCItemProperties,
        item: &str,
        pids: &[u32],
    ) -> (Vec<VARIANT>, Vec<HRESULT>) {
        let idw = wide(item);
        let mut values: *mut VARIANT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: server 同进程；ids/out 指针有效；out 数组由 server 分配、本函数释放。
        unsafe {
            server
                .GetItemProperties(
                    PCWSTR(idw.as_ptr()),
                    u32::try_from(pids.len()).unwrap_or(u32::MAX),
                    pids.as_ptr(),
                    &raw mut values,
                    &raw mut errs,
                )
                .expect("GetItemProperties");
            let vs: Vec<VARIANT> = (0..pids.len()).map(|i| (*values.add(i)).clone()).collect();
            let es: Vec<HRESULT> = (0..pids.len()).map(|i| *errs.add(i)).collect();
            for i in 0..pids.len() {
                let _ = windows::Win32::System::Variant::VariantClear(values.add(i));
            }
            CoTaskMemFree(Some(values.cast()));
            CoTaskMemFree(Some(errs.cast()));
            (vs, es)
        }
    }

    /// QueryAvailableProperties：固定 5 条（内置 4 + timestamp）、固定顺序、固定 vt 与描述串。
    #[test]
    fn item_properties_query_available_metadata_exact() {
        use opc_da_client::bindings::da::{
            OPC_PROPERTY_ACCESS_RIGHTS, OPC_PROPERTY_DATATYPE, OPC_PROPERTY_QUALITY,
            OPC_PROPERTY_TIMESTAMP, OPC_PROPERTY_VALUE,
        };
        use windows::Win32::System::Variant::{VT_DATE, VT_I2, VT_I4};
        let server: IOPCItemProperties = ServerObj::new().into();
        let id = wide("Random.Int4"); // canonical VT_I4
        let mut count = 0u32;
        let mut ids: *mut u32 = core::ptr::null_mut();
        let mut descs: *mut PWSTR = core::ptr::null_mut();
        let mut vts: *mut u16 = core::ptr::null_mut();
        // SAFETY: server 同进程；id 为 0 结尾宽串；out 指针有效。
        unsafe {
            server
                .QueryAvailableProperties(
                    PCWSTR(id.as_ptr()),
                    &raw mut count,
                    &raw mut ids,
                    &raw mut descs,
                    &raw mut vts,
                )
                .expect("QueryAvailableProperties");
            assert_eq!(count, 5);
            let got_ids: Vec<u32> = (0..5).map(|i| *ids.add(i)).collect();
            let got_vts: Vec<u16> = (0..5).map(|i| *vts.add(i)).collect();
            let got_descs: Vec<String> = (0..5).map(|i| pwstr_to_string(*descs.add(i))).collect();
            assert_eq!(
                got_ids,
                vec![
                    OPC_PROPERTY_DATATYPE,
                    OPC_PROPERTY_VALUE,
                    OPC_PROPERTY_QUALITY,
                    OPC_PROPERTY_ACCESS_RIGHTS,
                    OPC_PROPERTY_TIMESTAMP
                ]
            );
            assert_eq!(got_vts, vec![VT_I2.0, VT_I4.0, VT_I2.0, VT_I4.0, VT_DATE.0]);
            assert_eq!(
                got_descs,
                vec![
                    "Data type",
                    "Value",
                    "Quality",
                    "Access Rights",
                    "Timestamp"
                ]
            );
            for i in 0..5 {
                CoTaskMemFree(Some((*descs.add(i)).0.cast()));
            }
            CoTaskMemFree(Some(ids.cast()));
            CoTaskMemFree(Some(descs.cast()));
            CoTaskMemFree(Some(vts.cast()));
        }
    }

    /// GetItemProperties：值与逐项错误——DATATYPE=canonical 类型码(VT_I2)、VALUE=当前值
    /// (canonical 类型)、QUALITY=Good(VT_I2)、ACCESS_RIGHTS=1(只读 Random)/3(可写 Bucket，
    /// VT_I4)、未知属性 id → VT_EMPTY + OPC_E_INVALID_PID。
    #[test]
    fn item_properties_get_values_exact() {
        use opc_da_client::bindings::da::{
            OPC_PROPERTY_ACCESS_RIGHTS, OPC_PROPERTY_DATATYPE, OPC_PROPERTY_QUALITY,
            OPC_PROPERTY_VALUE,
        };
        use windows::Win32::System::Variant::{VT_EMPTY, VT_I2, VT_I4};
        let server: IOPCItemProperties = ServerObj::new().into();
        let pids = [
            OPC_PROPERTY_DATATYPE,
            OPC_PROPERTY_VALUE,
            OPC_PROPERTY_QUALITY,
            OPC_PROPERTY_ACCESS_RIGHTS,
            9999,
        ];
        // 只读 Random.Int4（canonical VT_I4）：ACCESS_RIGHTS = 1。
        let (vs, es) = read_props(&server, "Random.Int4", &pids);
        assert_eq!(es, vec![S_OK, S_OK, S_OK, S_OK, OPC_E_INVALID_PID]);
        // SAFETY: VARIANT 联合体字段读取；各 vt 已由上面的断言确定，按对应类型读是合法的。
        unsafe {
            assert_eq!(vs[0].vt(), VT_I2);
            assert_eq!(
                (*vs[0].Anonymous.Anonymous).Anonymous.iVal,
                VT_I4.0.cast_signed(),
                "DATATYPE 值 = canonical 类型码"
            );
            assert_eq!(vs[1].vt(), VT_I4, "VALUE 值类型 = canonical");
            assert_eq!(vs[2].vt(), VT_I2);
            assert_eq!(
                (*vs[2].Anonymous.Anonymous).Anonymous.iVal,
                crate::data_source::OPC_QUALITY_GOOD.cast_signed(),
                "QUALITY = Good"
            );
            assert_eq!(vs[3].vt(), VT_I4);
            assert_eq!(
                (*vs[3].Anonymous.Anonymous).Anonymous.lVal,
                1,
                "Random.Int4 只读 → ACCESS_RIGHTS = 1"
            );
            assert_eq!(vs[4].vt(), VT_EMPTY, "未知属性 → VT_EMPTY");

            // 可写 Bucket Brigade.Int4：ACCESS_RIGHTS = 3。
            let (vs2, es2) = read_props(
                &server,
                "Bucket Brigade.Int4",
                &[OPC_PROPERTY_ACCESS_RIGHTS],
            );
            assert_eq!(es2, vec![S_OK]);
            assert_eq!((*vs2[0].Anonymous.Anonymous).Anonymous.lVal, 3, "可写 → 3");
        }
    }

    /// 未知 item → 三方法整调用 OPC_E_UNKNOWNITEMID；dwcount==0 → E_POINTER（不分配）；
    /// LookupItemIDs：VALUE/QUALITY → item id，其余 → 空串 + OPC_E_INVALID_PID。
    #[test]
    fn item_properties_errors_and_lookup_item_ids() {
        use opc_da_client::bindings::da::{
            OPC_PROPERTY_DATATYPE, OPC_PROPERTY_QUALITY, OPC_PROPERTY_VALUE,
        };
        use windows::Win32::Foundation::E_POINTER;
        let server: IOPCItemProperties = ServerObj::new().into();
        let unknown = wide("No.Such.Tag");
        let known = wide("Random.Int4");
        let pids = [
            OPC_PROPERTY_VALUE,
            OPC_PROPERTY_QUALITY,
            OPC_PROPERTY_DATATYPE,
            9999,
        ];
        let mut count = 0u32;
        let mut ids: *mut u32 = core::ptr::null_mut();
        let mut descs: *mut PWSTR = core::ptr::null_mut();
        let mut vts: *mut u16 = core::ptr::null_mut();
        let mut values: *mut VARIANT = core::ptr::null_mut();
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let mut newids: *mut PWSTR = core::ptr::null_mut();
        // SAFETY: server 同进程；out 指针有效（失败路径不写出）。
        unsafe {
            let e = server
                .QueryAvailableProperties(
                    PCWSTR(unknown.as_ptr()),
                    &raw mut count,
                    &raw mut ids,
                    &raw mut descs,
                    &raw mut vts,
                )
                .expect_err("未知 item: Query");
            assert_eq!(e.code(), OPC_E_UNKNOWNITEMID);
            let e = server
                .GetItemProperties(
                    PCWSTR(unknown.as_ptr()),
                    1,
                    pids.as_ptr(),
                    &raw mut values,
                    &raw mut errs,
                )
                .expect_err("未知 item: Get");
            assert_eq!(e.code(), OPC_E_UNKNOWNITEMID);
            let e = server
                .LookupItemIDs(
                    PCWSTR(unknown.as_ptr()),
                    1,
                    pids.as_ptr(),
                    &raw mut newids,
                    &raw mut errs,
                )
                .expect_err("未知 item: Lookup");
            assert_eq!(e.code(), OPC_E_UNKNOWNITEMID);

            // dwcount == 0 → E_POINTER（三个方法一致）。
            let e = server
                .GetItemProperties(
                    PCWSTR(known.as_ptr()),
                    0,
                    core::ptr::null(),
                    &raw mut values,
                    &raw mut errs,
                )
                .expect_err("dwcount=0: Get");
            assert_eq!(e.code(), E_POINTER);
            let e = server
                .LookupItemIDs(
                    PCWSTR(known.as_ptr()),
                    0,
                    core::ptr::null(),
                    &raw mut newids,
                    &raw mut errs,
                )
                .expect_err("dwcount=0: Lookup");
            assert_eq!(e.code(), E_POINTER);

            // LookupItemIDs 语义。
            server
                .LookupItemIDs(
                    PCWSTR(known.as_ptr()),
                    4,
                    pids.as_ptr(),
                    &raw mut newids,
                    &raw mut errs,
                )
                .expect("LookupItemIDs");
            let got: Vec<String> = (0..4).map(|i| pwstr_to_string(*newids.add(i))).collect();
            let got_errs: Vec<HRESULT> = (0..4).map(|i| *errs.add(i)).collect();
            assert_eq!(got, vec!["Random.Int4", "Random.Int4", "", ""]);
            assert_eq!(
                got_errs,
                vec![S_OK, S_OK, OPC_E_INVALID_PID, OPC_E_INVALID_PID]
            );
            for i in 0..4 {
                CoTaskMemFree(Some((*newids.add(i)).0.cast()));
            }
            CoTaskMemFree(Some(newids.cast()));
            CoTaskMemFree(Some(errs.cast()));
        }
    }
}
