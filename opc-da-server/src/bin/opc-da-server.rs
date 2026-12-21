//! `opc-da-server.exe` —— OPC DA LocalServer EXE 入口。
//!
//! 命令行：
//! - `/RegServer`   写 HKCR 注册项（CLSID/ProgID/CATID/AppID），需管理员，注册后退出。
//! - `/UnregServer` 清注册项（递归删 CLSID/ProgID/AppID 子树，64+32 位视图，幂等）。
//! - 无参          启动服务循环：注册类对象 + 阻塞（被 SCM 经 `-Embedding` 拉起时）。

use std::path::Path;

use opc_da_client::bindings::da::{CATID_OPCDAServer10, CATID_OPCDAServer20, CATID_OPCDAServer30};
use opc_da_server::class_factory::{CLSID_OPC_DA_SERVER, Factory};
use opc_da_server::objects::scheduler;
use opc_da_server::registry::{ServerRegistration, register, unregister};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, CoIncrementMTAUsage, CoInitializeSecurity, CoRegisterClassObject,
    CoResumeClassObjects, CoRevokeClassObject, EOAC_NONE, IClassFactory, REGCLS_MULTIPLEUSE,
    REGCLS_SUSPENDED, RPC_C_AUTHN_LEVEL_CONNECT, RPC_C_IMP_LEVEL_IDENTIFY,
};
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
    // SAFETY: COM 注册/恢复为标准 EXE server 启动序列。
    unsafe {
        CoIncrementMTAUsage()?;
        // 启动全局推送调度器（tick + N worker 线程，均 MTA）。worker 数 = 逻辑核数。
        let workers = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        scheduler::init(workers);
        // DCOM 安全：注册类对象前调 CoInitializeSecurity（全进程一次，COM 初始化后 + 首次
        // 激活前）。CONNECT 认证级 + IDENTIFY 模拟 + EOAC_NONE——标准 OPC DA server 配置，
        // 本机/远程 client 均可连接（本机不受影响，远程 DCOM 需匹配 client 认证级）。
        // SAFETY: CoInitializeSecurity 在 CoInitialize 后 + 任何 COM 激活前调；cauthn=-1
        // 让 COM 选择认证服务。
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
        let ds = opc_da_server::data_source::data_source_from_env();
        let factory: IClassFactory = Factory::new(ds).into();
        let cookie = CoRegisterClassObject(
            &CLSID_OPC_DA_SERVER,
            &factory,
            CLSCTX_LOCAL_SERVER,
            REGCLS_MULTIPLEUSE | REGCLS_SUSPENDED,
        )?;
        CoResumeClassObjects()?;
        eprintln!("opc-da-server: serving (Ctrl+C 退出)");
        opc_da_server::shutdown::install_ctrl_handler();
        opc_da_server::shutdown::wait_for_shutdown();
        // 优雅关停：先通知 client（它们可据此重连或提示用户），再撤销类对象。
        eprintln!("opc-da-server: shutting down (notifying clients)");
        opc_da_server::objects::notify_all_shutdown("opc-da-server shutting down");
        CoRevokeClassObject(cookie)?;
    }
    Ok(())
}
