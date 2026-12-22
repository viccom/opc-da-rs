//! tokio 运行时桥接。
//!
//! `opc-da-client` 的 async API 依赖 tokio（`tokio::time` 退避、`oneshot` 回包、内部 `tokio::spawn`），
//! `FusionReader::start` 更是明确要求在 tokio runtime 内调用；而 GPUI 用自己的 executor 驱动前台任务。
//! 这里托管一个进程级 tokio runtime：所有 OPC 调用都放到它上面执行，GPUI 侧只 `.await` 返回的
//! `JoinHandle`（它是普通 Future，可在任意 executor 上轮询）。

use std::future::Future;
use std::sync::OnceLock;

use opc_da_client::{OpcError, OpcResult};

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// 创建进程级 tokio runtime。启动阶段显式调用，失败由 `main` 报错退出（不 panic）。
///
/// # Errors
/// 线程 / IO 资源不足导致 runtime 构建失败。
pub fn try_init() -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("opc-tokio")
        .build()?;
    let _ = RUNTIME.set(runtime);
    Ok(())
}

/// 进程级 tokio runtime（必须在 [`try_init`] 之后使用）。
fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME
        .get()
        .expect("runtime::try_init() must be called before any OPC call")
}

/// 在 tokio 上执行一个 future，返回可在 GPUI 前台任务里 `.await` 的 `JoinHandle`。
pub fn spawn_opc<T, F>(task: F) -> tokio::task::JoinHandle<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    runtime().spawn(task)
}

/// 在 tokio 上执行一个 OPC 调用，并把任务 join 失败（panic / 取消）映射为 [`OpcError::Internal`]，
/// 供 GPUI 前台任务直接 `.await`。
pub async fn run_opc<T, F>(task: F) -> OpcResult<T>
where
    F: Future<Output = OpcResult<T>> + Send + 'static,
    T: Send + 'static,
{
    spawn_opc(task).await.unwrap_or_else(|e| {
        Err(OpcError::Internal(format!(
            "OPC background task failed to complete: {e}"
        )))
    })
}
