#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `opc-da-gpui` —— 基于 [gpui-kit](https://gpui-kit.com) 的原生 OPC DA 客户端桌面程序。
//!
//! 与 `opc-da-desktop`（Tauri + React 前端 + IPC 命令层）信息架构一一对应，但整条链路都在 Rust 内：
//! GPUI 视图直接调用 `opc-da-client`，订阅数据流经 tokio 通道送到 UI（见 `opc.rs` / `runtime.rs`）。
//!
//! 功能：列服务器 / 连接 / 状态 → 多订阅组 → 树形 Add Tags → 虚拟化实时表格（过滤 / 排序 /
//! 双击写值）→ 融合模式（订阅优先 + 同步兜底）。
//!
//! Windows-only（依赖 opc-da-client 的 COM/DCOM 后端）。

#[cfg(not(windows))]
compile_error!(
    "opc-da-gpui requires Windows (OPC DA COM/DCOM). It cannot be built on non-Windows targets."
);

mod app_view;
mod connection_panel;
mod group_editor;
mod group_sidebar;
mod groups;
mod i18n;
mod opc;
mod runtime;
mod tag_browser;
mod tag_table;
mod theme;
mod write_dialog;

#[cfg(windows)]
use gpui_kit::TaskExt as _;

#[cfg(windows)]
fn main() {
    init_tracing();
    i18n::init();

    // 进程级 tokio runtime 先于任何 OPC 调用就绪（opc-da-client 的 async API 依赖它）。
    if let Err(e) = runtime::try_init() {
        tracing::error!(error = %e, "failed to build tokio runtime");
        fatal_dialog(&format!(
            "{}: {e}",
            i18n::tr("无法创建后台运行时", "Failed to create background runtime")
        ));
        std::process::exit(1);
    }

    let service = match opc::OpcService::new() {
        Ok(service) => std::sync::Arc::new(service),
        Err(e) => {
            tracing::error!(error = %e, "OPC COM worker init failed");
            fatal_dialog(&format!(
                "{}: {e}",
                i18n::tr("OPC COM 初始化失败", "OPC COM init failed")
            ));
            std::process::exit(1);
        }
    };

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            // 必须在使用任何 gpui-component 组件之前调用。
            gpui_kit::init(cx);
            // Fluent 风格亮 / 暗语义主题（按系统外观），参考同框架的 Argus。
            theme::apply(cx);

            let bounds = gpui_kit::Bounds::centered(
                None,
                gpui_kit::size(gpui_kit::px(1280.), gpui_kit::px(820.)),
                cx,
            );
            let options = gpui_kit::WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui_kit::size(gpui_kit::px(960.), gpui_kit::px(600.))),
                titlebar: Some(gpui_kit::TitlebarOptions {
                    title: Some(i18n::tr("OPC DA 客户端", "OPC DA Client").into()),
                    ..Default::default()
                }),
                app_id: Some("opc-da-gpui".into()),
                ..Default::default()
            };
            // `open_window` 会用 Root 包裹视图，对话框 / 通知等窗口级层由它承载。
            gpui_kit::open_window(options, cx, move |window, cx| {
                use gpui_kit::AppContext as _;
                cx.new(|cx| app_view::AppView::new(service.clone(), window, cx))
            })
            .detach_and_log_err(cx);
        });
}

#[cfg(not(windows))]
fn main() {}

/// release 是 GUI 子系统（无控制台），启动失败必须用原生对话框告知用户。
#[cfg(windows)]
fn fatal_dialog(message: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;

    let text = HSTRING::from(message);
    let caption = HSTRING::from(i18n::tr("OPC DA 客户端", "OPC DA Client"));
    // SAFETY: MessageBoxW only reads the NUL-terminated strings; no handles are retained.
    unsafe {
        MessageBoxW(None, &text, &caption, MB_OK | MB_ICONERROR);
    }
}

/// 日志文件 `<exe 同目录>/logs/opc-da-gpui.log.YYYY-MM-DD`（每日滚动，保留最近 7 份）。
///
/// release 构建是 GUI 子系统（无控制台），文件是唯一日志出口；debug 构建同时写 stderr。
/// 日志目录初始化失败不 panic（降级为仅 stderr），程序仍可启动。
fn init_tracing() {
    use tracing_appender_localtime::rolling::{RollingFileAppender, Rotation};
    use tracing_subscriber::filter::EnvFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,opc_da_client=info,opc_da_gpui=info"));

    let file_appender = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .and_then(|dir| {
            RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("opc-da-gpui.log")
                .max_log_files(7)
                .build(dir.join("logs"))
                .ok()
        });

    match file_appender {
        Some(appender) => {
            let _ = tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_writer(appender),
                )
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                .with(filter)
                .try_init();
        }
        None => {
            let _ = tracing_subscriber::registry()
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                .with(filter)
                .try_init();
        }
    }
}
