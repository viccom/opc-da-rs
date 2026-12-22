#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `opc-da-server-sim` —— 基于 opc-da-server 库的示例 OPC DA Simulation Server。
//!
//! 命令行：
//! - `/RegServer`   写 HKCR 注册项（需管理员），注册后退出。
//! - `/UnregServer` 清注册项（幂等）。
//! - `/Stop`        通过命名事件优雅停止本位数（x86 / x64）所有模拟器实例，最多等 10 s。
//! - 无参          启动服务循环。tag 数量优先读 exe 同目录 `opc-da-server-sim.ini`
//!   的 `count = <N>` 行；文件缺失/非法时 fallback env `OPC_DA_SIM_COUNT`；再 fallback 默认 100。
//!
//! Windows-only（依赖 opc-da-server 的 COM 实现）。

#[cfg(not(windows))]
compile_error!(
    "opc-da-server-sim requires Windows (OPC DA COM/DCOM). It cannot be built on non-Windows targets."
);

#[cfg(windows)]
mod data_source;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
mod tags;
#[cfg(windows)]
mod waveform;

/// 日志文件保留份数（每日一份，最多保留最近 N 天）。
const MAX_LOG_FILES: usize = 7;

/// Write to stderr without panicking when the process has no console (SCM launch
/// or GUI subsystem). `eprintln!` panics on a failed write, which would abort a
/// windowless server while initialising logging.
#[cfg(windows)]
pub(crate) fn stderr_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "{args}");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    // 注册/注销/停止不初始化日志（不需要日志、也不应在 exe 目录侧写 logs/）。
    let result = if args.iter().any(|a| a.eq_ignore_ascii_case("/RegServer")) {
        runtime::run_register()
    } else if args.iter().any(|a| a.eq_ignore_ascii_case("/UnregServer")) {
        runtime::run_unregister()
    } else if args.iter().any(|a| a.eq_ignore_ascii_case("/Stop")) {
        runtime::run_stop()
    } else {
        init_tracing();
        runtime::run_server()
    };
    if let Err(e) = result {
        stderr_line(format_args!("opc-da-server-sim: {e}"));
        std::process::exit(1);
    }
}

/// 初始化 tracing：文件 +（调试构建）stderr（默认 `DEBUG`，`RUST_LOG` 可覆盖）。
///
/// - **文件**：`<exe 同目录>/logs/opc-da-server-sim.log.YYYY-MM-DD`（每日滚动，保留最近
///   [`MAX_LOG_FILES`] 份）。SCM 按 `LocalServer32` 拉起 server 时 cwd 是 system32（不可写），
///   日志必须用 `current_exe()` 相对路径（与 ini 配置文件同策略）；release 构建是 GUI 子系统，
///   无控制台，文件是唯一日志出口。
/// - **stderr**：调试构建（console 子系统）手动启动时可见，也是 e2e 就绪检测的通道；release
///   构建无控制台且写 stderr 失败不会 panic（见 [`stderr_line`]）。
/// - **级别**：默认 `DEBUG`（诊断 client 互操作问题；库 opc-da-server 的 COM 方法日志同级别
///   输出）；手动启动时可用 `RUST_LOG` 覆盖（SCM 不继承 shell env，故 SCM 下恒为默认）。
/// - **不 panic**：文件 appender 用 `builder().build()` 可失败构造；失败（exe 目录只读、磁盘满、
///   权限不足等）时调试构建打印告警，release 静默降级，server 仍启动。
fn init_tracing() {
    use tracing_appender_localtime::rolling::{RollingFileAppender, Rotation};
    use tracing_subscriber::filter::EnvFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("debug"));

    let file_appender = match crate::runtime::exe_dir() {
        Some(dir) => {
            let log_dir = dir.join("logs");
            match RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("opc-da-server-sim.log")
                .max_log_files(MAX_LOG_FILES)
                .build(&log_dir)
            {
                Ok(appender) => Some(appender),
                Err(e) => {
                    stderr_line(format_args!(
                        "opc-da-server-sim: 日志文件初始化失败（{}: {e}），降级为仅 stderr",
                        log_dir.display()
                    ));
                    None
                }
            }
        }
        None => {
            stderr_line(format_args!(
                "opc-da-server-sim: 无法定位 exe 目录，日志降级为仅 stderr"
            ));
            None
        }
    };

    if let Some(appender) = file_appender {
        let _ = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(appender),
            )
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .with(filter)
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .with(filter)
            .try_init();
    }
}

#[cfg(not(windows))]
fn main() {}
