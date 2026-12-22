//! COM 编排：CLSID/ProgID 常量 + build_registration + 配置解析 + run_server。

use std::path::Path;
use std::time::Duration;

use opc_da_server::class_factory::Factory;
use opc_da_server::data_source::DataSource;
use opc_da_server::registry::{OPC_DA_CATIDS, ServerRegistration, register, unregister};
use windows::Win32::System::Com::IClassFactory;
use windows::core::{GUID, Result};

use crate::data_source::SimDataSource;
use crate::tags::total_tags;

/// sim 的独立 CLSID（与库 CLSID_OPC_DA_SERVER 0x9a7b_3c2d_... 不同）。
pub const CLSID_OPC_DA_SIM: GUID = GUID::from_u128(0xb1c2_d3e4_f5a6_0718_293a_4b5c_5d6e_7f80);
const PROG_ID: &str = "opc-da-rs.Sim.1";
const VIPROG_ID: &str = "opc-da-rs.Sim";
const DESCRIPTION: &str = "opc-da-rs OPC DA Simulation Server";

/// 命名停止事件的应用名（库会补 `Local\<app>-stop-<x86|x64>`）。
const STOP_EVENT_APP: &str = "opc-da-server-sim";

/// tag count 默认值 / 合法范围。
const DEFAULT_COUNT: usize = 100;
const MIN_COUNT: usize = 1;
const MAX_COUNT: usize = 100_000;

fn build_registration(exe_path: &Path) -> ServerRegistration<'_> {
    ServerRegistration {
        clsid: CLSID_OPC_DA_SIM,
        prog_id: PROG_ID,
        version_independent_prog_id: VIPROG_ID,
        exe_path,
        catids: &OPC_DA_CATIDS,
        app_id: CLSID_OPC_DA_SIM,
        description: DESCRIPTION,
    }
}

/// 解析 ini 文本中首条 `count = <N>` 行。
///
/// - key 大小写不敏感（`Count = 42` 可）；忽略 `#` / `;` 起首的注释行与行内注释；
/// - `Ok(Some(n))` = 找到可解析值；`Ok(None)` = 无 count 行；`Err(raw)` = 有 count 但值非法。
fn parse_ini_count(content: &str) -> std::result::Result<Option<usize>, String> {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("count") {
            continue;
        }
        let raw = value.split(['#', ';']).next().unwrap_or("").trim();
        return raw.parse::<usize>().map(Some).map_err(|_| raw.to_string());
    }
    Ok(None)
}

fn read_count() -> usize {
    let parsed = read_count_from_config().or_else(read_count_from_env);
    resolve_count(parsed)
}

/// 把解析结果收敛到 `[MIN_COUNT, MAX_COUNT]`；无值或越界回落默认并告警。
fn resolve_count(parsed: Option<usize>) -> usize {
    match parsed {
        Some(n) if (MIN_COUNT..=MAX_COUNT).contains(&n) => n,
        Some(n) => {
            tracing::warn!(
                count = n,
                min = MIN_COUNT,
                max = MAX_COUNT,
                default = DEFAULT_COUNT,
                "tag count 超出范围，使用默认值"
            );
            DEFAULT_COUNT
        }
        None => DEFAULT_COUNT,
    }
}

/// exe 同目录 `opc-da-server-sim.ini`：首条 `count = <N>` 行。
/// SCM 启动 exe 时不继承 shell env，env `OPC_DA_SIM_COUNT` 失效；exe 读自己的配置文件不受影响。
fn read_count_from_config() -> Option<usize> {
    let path = match std::env::current_exe() {
        Ok(exe) => exe.with_file_name("opc-da-server-sim.ini"),
        Err(e) => {
            tracing::warn!(error = %e, "无法定位 exe 路径，跳过 ini 配置");
            return None;
        }
    };
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "读取 ini 失败，忽略");
            return None;
        }
    };
    match parse_ini_count(&content) {
        Ok(found) => found,
        Err(raw) => {
            tracing::warn!(
                path = %path.display(),
                value = %raw,
                "ini 中 count 值非法，忽略文件"
            );
            None
        }
    }
}

fn read_count_from_env() -> Option<usize> {
    let raw = std::env::var("OPC_DA_SIM_COUNT").ok()?;
    match raw.trim().parse::<usize>() {
        Ok(n) => Some(n),
        Err(_) => {
            tracing::warn!(value = %raw, "OPC_DA_SIM_COUNT 非法，忽略");
            None
        }
    }
}

pub fn run_register() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let reg = build_registration(&exe_path);
    register(&reg)?;
    crate::stderr_line(format_args!(
        "opc-da-server-sim: registered (ProgID={})",
        reg.prog_id
    ));
    Ok(())
}

pub fn run_unregister() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let reg = build_registration(&exe_path);
    unregister(&reg)?;
    crate::stderr_line(format_args!(
        "opc-da-server-sim: unregistered (ProgID={})",
        reg.prog_id
    ));
    Ok(())
}

/// exe 所在目录（SCM 启动时 cwd 不可靠——system32；配置 ini / 日志目录均以 exe 相对）。
// 模块 `runtime` 在 main.rs 中私有声明 → `pub` 仅 crate 内可见（clippy redundant_pub_crate）。
pub fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
}

pub fn run_server() -> Result<()> {
    let count = read_count();
    let ds: std::sync::Arc<dyn DataSource> = std::sync::Arc::new(SimDataSource::new(count));
    let factory: IClassFactory = Factory::new(ds).into();
    // 区分 SCM 启动（-Embedding，client 连接触发）vs 手动启动（终端跑）。多实例诊断用。
    let launched_by_scm = std::env::args()
        .any(|a| a.eq_ignore_ascii_case("-Embedding") || a.eq_ignore_ascii_case("/Embedding"));
    let stop_event = opc_da_server::shutdown::stop_event_name(STOP_EVENT_APP);
    opc_da_server::runtime::serve_with_stop_event(
        CLSID_OPC_DA_SIM,
        &factory,
        "opc-da-server-sim shutting down",
        &stop_event,
        || {
            tracing::info!(
                "opc-da-server-sim: serving (ProgID={}, {} tags, count={}, pid={}, launched_by={}, Ctrl+C 或 /Stop 退出)",
                PROG_ID,
                total_tags(count),
                count,
                std::process::id(),
                if launched_by_scm { "SCM" } else { "manual" }
            );
            let log_hint = exe_dir().map_or_else(
                || "<exe 目录不可用>".to_string(),
                |dir| format!("{}\\logs\\opc-da-server-sim.log", dir.display()),
            );
            tracing::info!("详细日志: {log_hint}（debug 级，每日滚动，最多保留 7 份）");
            tracing::info!(event = %stop_event, "优雅停止: opc-da-server-sim.exe /Stop");
        },
        || tracing::info!("opc-da-server-sim: shutting down (notifying clients)"),
    )?;
    Ok(())
}

/// `/Stop`：置位命名事件并等待本位数所有模拟器实例退出（最多 10 s）。
pub fn run_stop() -> Result<()> {
    let name = opc_da_server::shutdown::stop_event_name(STOP_EVENT_APP);
    if !opc_da_server::shutdown::signal_stop(&name)? {
        crate::stderr_line(format_args!(
            "opc-da-server-sim: not running (no stop event {name})"
        ));
        return Ok(());
    }
    crate::stderr_line(format_args!(
        "opc-da-server-sim: stop requested (event {name}), waiting up to 10 s..."
    ));
    if opc_da_server::shutdown::wait_until_stopped(&name, Duration::from_secs(10)) {
        crate::stderr_line(format_args!("opc-da-server-sim: stopped"));
        Ok(())
    } else {
        Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            format!("stop timed out after 10 s (event {name} still present)"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_fields() {
        let reg = build_registration(Path::new("C:\\test.exe"));
        assert_eq!(reg.prog_id, "opc-da-rs.Sim.1");
        assert_eq!(reg.version_independent_prog_id, "opc-da-rs.Sim");
        assert_eq!(reg.clsid, CLSID_OPC_DA_SIM);
        assert_ne!(
            reg.clsid,
            opc_da_server::class_factory::CLSID_OPC_DA_SERVER,
            "必须与库 CLSID 不同"
        );
        assert_eq!(reg.description, DESCRIPTION);
        assert_eq!(reg.catids.len(), 3);
    }

    #[test]
    fn parse_ini_count_handles_comments_case_and_invalid_values() {
        assert_eq!(parse_ini_count("count = 10000\n"), Ok(Some(10_000)));
        assert_eq!(
            parse_ini_count("# comment\nCount = 42 # inline\n"),
            Ok(Some(42))
        );
        assert_eq!(parse_ini_count("count = 7 ; semicolon\n"), Ok(Some(7)));
        assert_eq!(parse_ini_count("foo = 1\ncount\n"), Ok(None));
        assert_eq!(parse_ini_count(""), Ok(None));
        assert_eq!(parse_ini_count("count = abc\n"), Err("abc".to_string()));
    }

    #[test]
    fn resolve_count_enforces_bounds() {
        assert_eq!(resolve_count(Some(1)), 1);
        assert_eq!(resolve_count(Some(100)), 100);
        assert_eq!(resolve_count(Some(100_000)), 100_000);
        assert_eq!(resolve_count(Some(0)), DEFAULT_COUNT);
        assert_eq!(resolve_count(Some(100_001)), DEFAULT_COUNT);
        assert_eq!(resolve_count(None), DEFAULT_COUNT);
    }
}
