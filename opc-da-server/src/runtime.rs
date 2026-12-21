//! 标准 out-of-process COM server 启动编排（`opc-da-server` bin 与下游 server 共用）。
//!
//! 把 EXE server 的固定启动序列收在一处，避免每个 server 复制约 50 行：
//! `CoIncrementMTAUsage → scheduler::init → CoInitializeSecurity → CoRegisterClassObject
//!  → CoResumeClassObjects → 就绪回调 → 等待控制台关停 → 广播 IOPCShutdown → 撤销类对象`。
//!
//! 调用方只负责：构造 `IClassFactory`（绑定自己的 `DataSource` 与 CLSID）与就绪回调
//!（打印 "serving" 等提示）。

use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, CoIncrementMTAUsage, CoInitializeSecurity, CoRegisterClassObject,
    CoResumeClassObjects, CoRevokeClassObject, EOAC_NONE, IClassFactory, REGCLS_MULTIPLEUSE,
    REGCLS_SUSPENDED, RPC_C_AUTHN_LEVEL_CONNECT, RPC_C_IMP_LEVEL_IDENTIFY,
};
use windows::core::{GUID, Result};

/// 注册类对象并阻塞服务，直到收到控制台关停请求。
///
/// - 启动全局推送调度器（tick + N=逻辑核数 worker，均 MTA）；
/// - `CoInitializeSecurity` 用标准 OPC DA server 配置：`CONNECT` 认证级 + `IDENTIFY` 模拟 +
///   `EOAC_NONE`（本机/远程 client 均可连接；远程 DCOM 需匹配 client 认证级）；
/// - `on_ready` 在类对象已恢复（可被激活）后调用，用于打印 "serving" 之类就绪信息；
/// - 关停时先调用 `on_shutdown`（调用方打印自己的关停提示），再向所有 `Advise` 了
///   `IOPCShutdown` 的 client 广播 `shutdown_reason`，最后撤销类对象后返回（`main` 随即退出进程）。
///
/// # Errors
///
/// COM 初始化 / 安全设置 / 类对象注册 / 撤销失败时返回原始 COM 错误。
pub fn serve<F, S>(
    clsid: GUID,
    factory: &IClassFactory,
    shutdown_reason: &str,
    on_ready: F,
    on_shutdown: S,
) -> Result<()>
where
    F: FnOnce(),
    S: FnOnce(),
{
    // SAFETY: 标准 EXE server 启动序列（见模块文档）：
    // - `CoIncrementMTAUsage` 让本线程/进程加入 MTA（幂等）；
    // - `CoInitializeSecurity` 在 COM 初始化后、任何 COM 激活前只调用一次（cauthn=-1 让
    //   COM 选认证服务）；
    // - `CoRegisterClassObject` 以 `REGCLS_MULTIPLEUSE | REGCLS_SUSPENDED` 注册，
    //   `CoResumeClassObjects` 恢复后才可被激活；cookie 由本函数保管并在末尾撤销。
    let cookie = unsafe {
        CoIncrementMTAUsage()?;
        let workers = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        crate::objects::scheduler::init(workers);
        CoInitializeSecurity(
            None,
            -1,
            None,
            None,
            RPC_C_AUTHN_LEVEL_CONNECT,
            RPC_C_IMP_LEVEL_IDENTIFY,
            None,
            EOAC_NONE,
            None,
        )?;
        let cookie = CoRegisterClassObject(
            &raw const clsid,
            factory,
            CLSCTX_LOCAL_SERVER,
            REGCLS_MULTIPLEUSE | REGCLS_SUSPENDED,
        )?;
        CoResumeClassObjects()?;
        cookie
    };
    on_ready();
    crate::shutdown::install_ctrl_handler();
    crate::shutdown::wait_for_shutdown();
    on_shutdown();
    crate::objects::notify_all_shutdown(shutdown_reason);
    // SAFETY: cookie 来自上面的 CoRegisterClassObject，且类对象此刻仍有效。
    unsafe { CoRevokeClassObject(cookie)? };
    Ok(())
}
