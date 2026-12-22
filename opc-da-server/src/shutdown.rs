//! 进程生命周期：console 关停信号 / 命名停止事件 → 优雅退出。
//!
//! [`install_ctrl_handler`] 注册 console 控制处理器，handler 只置一个原子标志（handler 跑在
//! 独立 OS 线程且有 ~5s 超时，故不在其中做 COM 调用）。无控制台的 GUI / SCM 进程用命名事件
//! [`StopEvent`] + [`signal_stop`]（`/Stop` 子命令）触发同一标志。主循环用
//! [`wait_for_shutdown`] 或 [`wait_for_shutdown_with_event`] 轮询，收到请求后由调用方广播
//! `IOPCShutdown`（[`crate::objects::notify_all_shutdown`]）并撤销 class object，再正常退出进程。
//!
//! 典型用法（EXE server 模板）：
//!
//! ```no_run
//! opc_da_server::shutdown::install_ctrl_handler();
//! opc_da_server::shutdown::wait_for_shutdown();
//! opc_da_server::objects::notify_all_shutdown("server shutting down");
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Result as WinResult};

/// `ERROR_FILE_NOT_FOUND`（2）对应的 HRESULT：`OpenEventW` 找不到事件时使用。
const HRESULT_FILE_NOT_FOUND: HRESULT = HRESULT::from_win32(2);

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

/// 命名停止事件名：`Local\<app>-stop-<x86|x64>`。
///
/// 按目标位数区分：x86 与 x64 server 使用同一 ProgID、可同时运行，各自的 `/Stop`
/// 只停本位数实例。`Local\` 命名空间要求 `/Stop` 与 server 在同一登录会话。
#[must_use]
pub fn stop_event_name(app: &str) -> String {
    let bits = if cfg!(target_pointer_width = "32") {
        "x86"
    } else {
        "x64"
    };
    format!("Local\\{app}-stop-{bits}")
}

fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// server 侧命名停止事件（手动重置、初始未置位）。
///
/// 同一会话内所有同名实例共享同一个内核对象：`/Stop` 置位一次，所有实例都会从
/// [`StopEvent::wait`] 返回。Drop 关闭句柄；最后一个句柄关闭后事件对象自动销毁。
pub struct StopEvent {
    handle: HANDLE,
}

impl StopEvent {
    /// 创建（或复用已存在的）命名停止事件。
    ///
    /// # Errors
    /// 事件名非法 / 权限不足时返回 Win32 错误。
    pub fn create(name: &str) -> WinResult<Self> {
        let name = wide(name);
        // SAFETY: 名称缓冲区在调用期间有效；返回的 handle 由 Self 持有并在 Drop 关闭。
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr()))? };
        Ok(Self { handle })
    }

    /// 等待事件被 `/Stop` 置位；`timeout` 内未置位返回 `false`。
    #[must_use]
    pub fn wait(&self, timeout: Duration) -> bool {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: handle 由 Self 持有，调用期间有效。
        unsafe { WaitForSingleObject(self.handle, ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        // SAFETY: handle 只在这里关闭一次（Self 独占）。
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 等待关停：控制台信号或命名停止事件任一触发即返回，并置位全局 `shutdown_requested`。
///
/// 主循环按 100 ms 粒度轮询，`/Stop` 的响应延迟 ≤100 ms。
pub fn wait_for_shutdown_with_event(event: &StopEvent) {
    while !shutdown_requested() {
        if event.wait(Duration::from_millis(100)) {
            tracing::info!("shutdown requested via named stop event");
            request_shutdown();
            break;
        }
    }
}

/// `/Stop`：打开并置位命名事件。
///
/// 返回 `Ok(false)` 表示当前没有运行中的同名实例（事件不存在）；其他错误原样返回。
///
/// # Errors
/// 事件存在但无权限置位等 Win32 错误。
pub fn signal_stop(name: &str) -> WinResult<bool> {
    let name = wide(name);
    // SAFETY: 名称缓冲区在调用期间有效；handle 使用后立即关闭。
    match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) } {
        Ok(handle) => {
            // SAFETY: handle 来自 OpenEventW。
            let result = unsafe { SetEvent(handle) };
            unsafe {
                let _ = CloseHandle(handle);
            }
            result?;
            Ok(true)
        }
        Err(e) if e.code() == HRESULT_FILE_NOT_FOUND => Ok(false),
        Err(e) => Err(e),
    }
}

/// 等待命名事件消失（= 所有持有它的 server 进程已退出）。
///
/// 返回 `true` = 已退出；`false` = 超时仍在运行。
#[must_use]
pub fn wait_until_stopped(name: &str, timeout: Duration) -> bool {
    let name = wide(name);
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: 名称缓冲区在调用期间有效；存在性检查用的 handle 立即关闭。
        match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr())) } {
            Ok(handle) => unsafe {
                let _ = CloseHandle(handle);
            },
            Err(_) => return true,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn unique_event_name() -> String {
        format!(
            "Local\\opc-da-test-stop-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn stop_event_name_is_bitness_specific() {
        let name = stop_event_name("app");
        assert!(name.starts_with("Local\\app-stop-"));
        assert!(name.ends_with(if cfg!(target_pointer_width = "32") {
            "x86"
        } else {
            "x64"
        }));
    }

    #[test]
    fn signal_and_wait_then_detect_exit() {
        let name = unique_event_name();
        assert!(
            !signal_stop(&name).expect("signal missing event"),
            "missing event reports not running"
        );

        let event = StopEvent::create(&name).expect("create stop event");
        assert!(!event.wait(Duration::ZERO), "initially not signaled");
        assert!(signal_stop(&name).expect("signal event"));
        assert!(event.wait(Duration::from_secs(1)), "manual-reset stays set");

        // 事件仍被 server 持有 → 未退出；Drop 后内核对象销毁 → 已退出。
        assert!(!wait_until_stopped(&name, Duration::from_millis(200)));
        drop(event);
        assert!(wait_until_stopped(&name, Duration::from_secs(1)));
    }
}
