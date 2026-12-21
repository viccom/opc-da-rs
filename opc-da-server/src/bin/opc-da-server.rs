//! `opc-da-server.exe` —— OPC DA LocalServer EXE 入口。
//!
//! 命令行：
//! - `/RegServer`   写 HKCR 注册项（CLSID/ProgID/CATID/AppID），需管理员，注册后退出。
//! - `/UnregServer` 清注册项（递归删 CLSID/ProgID/AppID 子树，64+32 位视图，幂等）。
//! - 无参          启动服务循环：注册类对象 + 阻塞（被 SCM 经 `-Embedding` 拉起时）。

use std::path::Path;

use opc_da_client::bindings::da::{CATID_OPCDAServer10, CATID_OPCDAServer20, CATID_OPCDAServer30};
use opc_da_server::class_factory::{CLSID_OPC_DA_SERVER, Factory};
use opc_da_server::registry::{ServerRegistration, register, unregister};
use windows::Win32::System::Com::IClassFactory;
use windows::core::{GUID, Interface, Result};

/// server 实现的 OPC DA 规范版本 CATID（注册 Implemented Categories 用）。
const CATIDS: [GUID; 3] = [
    CATID_OPCDAServer10::IID,
    CATID_OPCDAServer20::IID,
    CATID_OPCDAServer30::IID,
];

/// 构造 server 注册参数（`/RegServer` 与 `/UnregServer` 共用）。
fn build_registration(exe_path: &Path) -> ServerRegistration<'_> {
    ServerRegistration {
        clsid: CLSID_OPC_DA_SERVER,
        prog_id: "opc-da-rs.Server.1",
        version_independent_prog_id: "opc-da-rs.Server",
        exe_path,
        catids: &CATIDS,
        // AppID 复用 CLSID（DCOM 远程激活所需；独立 AppID 待 DCOM 多实例部署再分）。
        app_id: CLSID_OPC_DA_SERVER,
        description: "opc-da-rs OPC DA Server",
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a.eq_ignore_ascii_case("/RegServer")) {
        return run_register();
    }
    if args.iter().any(|a| a.eq_ignore_ascii_case("/UnregServer")) {
        return run_unregister();
    }
    run_server()
}

/// /RegServer：写注册表后退出。
fn run_register() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let reg = build_registration(&exe_path);
    register(&reg)?;
    eprintln!(
        "opc-da-server: registered (ProgID={}, CLSID={{...}})",
        reg.prog_id
    );
    Ok(())
}

/// /UnregServer：递归清 HKCR 注册项（64+32 位视图，幂等）。
fn run_unregister() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    let reg = build_registration(&exe_path);
    unregister(&reg)?;
    eprintln!(
        "opc-da-server: unregistered (ProgID={}, CLSID={{...}})",
        reg.prog_id
    );
    Ok(())
}

/// 服务循环：注册类对象 + 阻塞到关停请求。
///
/// 主循环阻塞保持进程存活（让 worker 线程服务 `CoCreateInstance` 激活）。除 Ctrl+C 外，
/// Ctrl+Break / 关控制台 / 注销同样触发优雅退出：先向所有 `Advise` 了 `IOPCShutdown` 的
/// client 广播关停原因，再撤销 class object 后退出。
fn run_server() -> Result<()> {
    let ds = opc_da_server::data_source::data_source_from_env();
    let factory: IClassFactory = Factory::new(ds).into();
    opc_da_server::runtime::serve(
        CLSID_OPC_DA_SERVER,
        &factory,
        "opc-da-server shutting down",
        || eprintln!("opc-da-server: serving (Ctrl+C 退出)"),
        || eprintln!("opc-da-server: shutting down (notifying clients)"),
    )?;
    Ok(())
}
