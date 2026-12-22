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
/// 等价于 [`serve_with_stop_event`] 但不创建命名停止事件（仅 Ctrl+C / 关控制台可停）。
/// 无控制台的 release / SCM 进程应使用 [`serve_with_stop_event`]。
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
    serve_impl(clsid, factory, shutdown_reason, None, on_ready, on_shutdown)
}

/// 注册类对象并阻塞服务，直到控制台信号或命名停止事件（`/Stop`）任一触发。
///
/// - 命名事件在注册类对象**之前**创建，因此启动期间执行 `/Stop` 也不会漏掉；
/// - 事件为手动重置，同会话内所有同名实例共享，一次 `/Stop` 停止全部实例；
/// - 收到信号后与 Ctrl+C 路径一致：`on_shutdown` → 广播 `IOPCShutdown` → 撤销类对象。
///
/// `stop_event` 建议由 [`crate::shutdown::stop_event_name`] 生成（按位数区分实例）。
///
/// # Errors
///
/// COM 初始化 / 安全设置 / 类对象注册 / 撤销失败时返回原始 COM 错误。事件创建失败只告警，
/// 退化为仅控制台信号。
pub fn serve_with_stop_event<F, S>(
    clsid: GUID,
    factory: &IClassFactory,
    shutdown_reason: &str,
    stop_event: &str,
    on_ready: F,
    on_shutdown: S,
) -> Result<()>
where
    F: FnOnce(),
    S: FnOnce(),
{
    serve_impl(
        clsid,
        factory,
        shutdown_reason,
        Some(stop_event),
        on_ready,
        on_shutdown,
    )
}

fn serve_impl<F, S>(
    clsid: GUID,
    factory: &IClassFactory,
    shutdown_reason: &str,
    stop_event: Option<&str>,
    on_ready: F,
    on_shutdown: S,
) -> Result<()>
where
    F: FnOnce(),
    S: FnOnce(),
{
    // 先于类对象注册创建事件：启动窗口期内的 `/Stop` 也会被保留（手动重置，不会丢）。
    let stop_event = stop_event.and_then(|name| match crate::shutdown::StopEvent::create(name) {
        Ok(event) => {
            tracing::info!(event = name, "named stop event ready");
            Some(event)
        }
        Err(e) => {
            tracing::warn!(event = name, error = %e, "failed to create named stop event");
            None
        }
    });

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
    match &stop_event {
        Some(event) => crate::shutdown::wait_for_shutdown_with_event(event),
        None => crate::shutdown::wait_for_shutdown(),
    }
    on_shutdown();
    crate::objects::notify_all_shutdown(shutdown_reason);
    // SAFETY: cookie 来自上面的 CoRegisterClassObject，且类对象此刻仍有效。
    unsafe { CoRevokeClassObject(cookie)? };
    Ok(())
}
