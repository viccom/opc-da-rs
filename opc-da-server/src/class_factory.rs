//! `IClassFactory` —— COM 类工厂，让 SCM / `CoCreateInstance` 能实例化 Server 对象。

use std::sync::Arc;

use windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
use windows::Win32::System::Com::{
    CoAddRefServerProcess, CoReleaseServerProcess, IClassFactory, IClassFactory_Impl,
    IConnectionPointContainer,
};
use windows::core::{BOOL, Error, GUID, IUnknown, Interface, Ref, Result, implement};

use crate::data_source::DataSource;
use crate::objects::ServerObj;

/// COM 类工厂——为 `CoCreateInstance` 提供 `ServerObj` 实例。
///
/// 持 `data_source`（bin 启动时注入；`CreateInstance` 用它构造每个 `ServerObj`）。
/// 默认 `SimDataSource`；env `OPC_DA_DATASOURCE=generated` 时为 `GeneratedDataSource`。
#[implement(IClassFactory)]
pub struct Factory {
    data_source: Arc<dyn DataSource>,
}

impl Factory {
    /// 新建 Factory（注入数据源）。bin `run_server` 调。
    pub fn new(data_source: Arc<dyn DataSource>) -> Self {
        Self { data_source }
    }

    /// 默认 Factory（SimDataSource）。单元测试用。
    #[cfg(test)]
    pub(crate) fn default_sim() -> Self {
        Self {
            data_source: Arc::new(crate::data_source::SimDataSource::new()),
        }
    }
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        riid: *const GUID,
        object: *mut *mut core::ffi::c_void,
    ) -> Result<()> {
        // 不支持 aggregation——规范返回 CLASS_E_NOAGGREGATION（COM 约定，不 panic）。
        // COM 规范：CreateInstance 任何失败须把 *ppvObject 置 NULL（防调用者读到陈旧 out 指针
        // 后 Release 野指针崩溃）。query 路径 windows-rs 失败时已置空，此处聚合路径补齐。
        if !outer.is_null() {
            if !object.is_null() {
                // SAFETY: object 非空（上面校验）；调用方提供的 out 指针。
                unsafe { *object = core::ptr::null_mut() };
            }
            return Err(Error::from(CLASS_E_NOAGGREGATION));
        }
        let server = ServerObj::with_data_source(self.data_source.clone());
        let cp_handle = server.shutdown_cp_container_handle();
        let unknown: IUnknown = server.into();
        // 两阶段构造：ServerObj 已转为 COM 对象，回填 shutdown cp 的 container 弱引用。
        if let Ok(container) = unknown.cast::<IConnectionPointContainer>() {
            cp_handle.attach(&container);
        }
        // SAFETY: `riid`（COM 运行时提供）为有效 GUID；`object` 为调用方提供的 out 指针。
        // query 成功则写入请求接口指针，失败则不改 `*object`（COM QueryInterface 语义）。
        unsafe { unknown.query(riid, object).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        // COM 进程级引用计数：LockServer(TRUE) 增、FALSE 减。client 持有 server 对象期间
        // 借此让 DCOM 知道"有人在用"（SCM 也据此判断能否回收进程）。
        //
        // 本 server 的退出仍由 console 关停信号驱动（`shutdown::wait_for_shutdown`），
        // 不在计数归零时自动退出：OPC client 普遍长期持有连接，归零退出会在 client 两次
        // 操作之间误杀进程。
        //
        // SAFETY: 两个 API 均为进程级原子计数，无指针参数，可从任意线程调用。
        unsafe {
            if lock.as_bool() {
                CoAddRefServerProcess();
            } else {
                CoReleaseServerProcess();
            }
        }
        Ok(())
    }
}

/// server COM CLSID（`/RegServer` 写 HKCR 用；e2e/压测经此 CLSID 的 ProgID 连接）。
#[allow(dead_code)] // 生产路径经 bin（不同 crate）按 ProgID 连接；本 crate 内仅测试直接用。
pub const CLSID_OPC_DA_SERVER: GUID = GUID::from_u128(0x9a7b_3c2d_4e5f_6789_abcd_ef01_2345_6789);

#[cfg(test)]
mod tests {
    use super::*;
    use opc_da_client::bindings::comn::{IOPCCommon, IOPCShutdown};
    use opc_da_client::bindings::da::{IOPCServer, OPC_STATUS_RUNNING};
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, CoCreateInstance, CoGetPSClsid, CoIncrementMTAUsage,
        CoRegisterClassObject, CoResumeClassObjects, CoRevokeClassObject, CoTaskMemFree,
        IConnectionPointContainer, REGCLS_MULTIPLEUSE, REGCLS_SUSPENDED,
    };

    /// 自激活测试：同进程 `CoRegisterClassObject` + `CoCreateInstance` 命中，
    /// 验证 IClassFactory + ServerObj + COM 激活整条链。QI 到 IOPCServer / IOPCCommon。
    #[test]
    fn self_activate_via_coregister() {
        unsafe {
            CoIncrementMTAUsage().expect("CoIncrementMTAUsage");

            // CI runners do not install OPC Core Components, so the OPC custom-interface
            // proxy/stub is absent. `CoCreateInstance` then fails with
            // "Failed to find proxy registration for IID ..." (0x80004002), which is an
            // environment limitation rather than a server bug. Skip only that case.
            if CoGetPSClsid(&<IOPCServer as windows::core::Interface>::IID).is_err() {
                eprintln!(
                    "skipping self_activate_via_coregister: OPC proxy/stub not registered \
                     (install OPC Core Components to run this test)"
                );
                return;
            }

            let factory: IClassFactory = Factory::default_sim().into();
            let cookie = CoRegisterClassObject(
                &CLSID_OPC_DA_SERVER,
                &factory,
                CLSCTX_LOCAL_SERVER,
                REGCLS_MULTIPLEUSE | REGCLS_SUSPENDED,
            )
            .expect("CoRegisterClassObject");
            CoResumeClassObjects().expect("CoResumeClassObjects");

            // 同进程 CoCreateInstance 应命中上面注册的工厂。
            let server: IOPCServer =
                CoCreateInstance(&CLSID_OPC_DA_SERVER, None, CLSCTX_LOCAL_SERVER)
                    .expect("CoCreateInstance");
            assert!(server.cast::<IOPCCommon>().is_ok(), "QI IOPCCommon 失败");

            // 两阶段构造验证：Factory 回填 shutdown cp 的 container，cp 可反向查回。
            let container: IConnectionPointContainer =
                server.cast().expect("QI IConnectionPointContainer");
            let cp = container
                .FindConnectionPoint(&IOPCShutdown::IID)
                .expect("FindConnectionPoint(IOPCShutdown)");
            let back: IConnectionPointContainer = cp
                .GetConnectionPointContainer()
                .expect("GetConnectionPointContainer");
            assert_eq!(
                Interface::as_raw(&back),
                Interface::as_raw(&container),
                "shutdown cp 应回指 ServerObj 的 container"
            );

            // 退出验证：GetStatus 返回有效结构（state / group_count / vendor）。
            // SAFETY: GetStatus（unsafe）+ 解引用返回结构 + CoTaskMemFree 均在 self_activate
            // 外层 unsafe 内。返回的 CoTaskMem 结构由调用方（client）释放。
            let status_ptr = server.GetStatus().expect("GetStatus");
            let status = &*status_ptr;
            assert_eq!(status.dwServerState, OPC_STATUS_RUNNING, "server state");
            assert_eq!(status.dwGroupCount, 0, "group count");
            assert!(!status.szVendorInfo.is_null(), "vendor 非空");
            CoTaskMemFree(Some(status_ptr as *const _));

            CoRevokeClassObject(cookie).expect("CoRevokeClassObject");
        }
    }

    /// aggregation 请求（outer 非 null）返回 CLASS_E_NOAGGREGATION（不 panic）。
    #[test]
    fn create_instance_rejects_aggregation() {
        unsafe {
            CoIncrementMTAUsage().expect("CoIncrementMTAUsage");
            let factory: IClassFactory = Factory::default_sim().into();
            // 任意 COM 对象作 outer（聚合控制 unknown）；outer 非 null 即拒。
            let outer: IUnknown = Factory::default_sim().into();
            // SAFETY: factory 同进程 implement；outer 有效。windows-rs 的 CreateInstance 是泛型
            // 便利封装（内部 CreateInstance(outer, &T::IID, out)），outer 非 null 时返
            // CLASS_E_NOAGGREGATION（不 panic、不写出指针）。
            let err: windows::core::Result<IUnknown> = factory.CreateInstance(&outer);
            assert_eq!(
                err.expect_err("aggregation 应返错误").code(),
                CLASS_E_NOAGGREGATION
            );
        }
    }
}
