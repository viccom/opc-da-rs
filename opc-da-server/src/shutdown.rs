//! 进程生命周期：console 关停信号 → 优雅退出。
//!
//! [`install_ctrl_handler`] 注册 console 控制处理器，handler 只置一个原子标志（handler 跑在
//! 独立 OS 线程且有 ~5s 超时，故不在其中做 COM 调用）；主循环用 [`wait_for_shutdown`] 轮询，
//! 收到请求后由调用方广播 `IOPCShutdown`（[`crate::objects::notify_all_shutdown`]）并撤销
//! class object，再正常退出进程。
//!
//! 典型用法（EXE server 模板）：
//!
//! ```no_run
//! opc_da_server::shutdown::install_ctrl_handler();
//! opc_da_server::shutdown::wait_for_shutdown();
//! opc_da_server::objects::notify_all_shutdown("server shutting down");
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows::core::BOOL;

/// 已收到关停请求。`Relaxed` 足够：只有一个写者（handler）与一个读者（主循环）。
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// 是否已收到关停请求。
#[must_use]
pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

/// 主动请求关停（程序化关停 / 测试用）。
pub fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// 注册 console 控制处理器（Ctrl+C / Ctrl+Break / 关控制台 / 系统关机 / 注销）。
///
/// 返回是否注册成功（无控制台的服务进程注册会失败——此时仍可用 [`request_shutdown`]）。
pub fn install_ctrl_handler() -> bool {
    // SAFETY: handler 是 extern "system" 函数，只做原子写；SetConsoleCtrlHandler 接受
    // `Option<PHANDLER_ROUTINE>` + BOOL(Add)。
    unsafe { SetConsoleCtrlHandler(Some(ctrl_handler), true) }.is_ok()
}

/// console 控制处理器：只置标志并声明已处理（阻止默认的立即终止），实际清理留给主循环。
unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> BOOL {
    if ctrl_type == CTRL_C_EVENT
        || ctrl_type == CTRL_BREAK_EVENT
        || ctrl_type == CTRL_CLOSE_EVENT
        || ctrl_type == CTRL_SHUTDOWN_EVENT
    {
        SHUTDOWN.store(true, Ordering::Relaxed);
        tracing::info!(ctrl_type, "shutdown requested via console control event");
        BOOL::from(true)
    } else {
        BOOL::from(false)
    }
}

/// 阻塞直到收到关停请求（100 ms 轮询，兼顾响应速度与空转成本）。
pub fn wait_for_shutdown() {
    while !shutdown_requested() {
        std::thread::sleep(Duration::from_millis(100));
    }
}
