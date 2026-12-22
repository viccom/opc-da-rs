//! OPC 服务层 + 订阅数据流。
//!
//! - [`OpcService`]：持有当前 host / 凭据绑定的 `OpcDaClient`（`ComConnector` 在构造时把 host 烧进去，
//!   切 host / 凭据 = 整体重建），封装列服务器 / 浏览 / 读写 / 状态查询。所有方法都是 `async`，
//!   需经 [`crate::runtime::run_opc`] 放到 tokio 上执行。
//! - [`start_subscription`] / [`start_fusion`]：在 tokio 上启动数据流，把 `TagValue` / 状态经
//!   有界 `Sender<StreamEvent>` 推给 UI；返回 [`StreamTicket`]，Drop 即停止并退订。

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use opc_da_client::{
    AuthCredentials, BrowseChildren, ComConnector, FusionEvent, FusionReader, FusionReaderOptions,
    OpcDaClient, OpcProvider, OpcResult, OpcValue, ServerDesc, ServerStatus, TagValue, WriteResult,
};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::oneshot;

use crate::groups::{GroupId, Mode};
use crate::runtime::spawn_opc;

/// 退订 / 兜底 COM 调用不可取消，给个上限避免 runner 任务永久挂住。
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// UI 事件通道容量，同时是积压内存的硬上限：满时丢弃 `Data`（不阻塞数据流）。
pub const EVENT_CHANNEL_CAPACITY: usize = 65_536;

/// 数据流计数：UI 通道满时丢弃的 `Data` 事件数（状态栏展示）。
#[derive(Debug, Default)]
pub struct StreamMetrics {
    dropped: AtomicU64,
}

impl StreamMetrics {
    /// 累计丢弃的数据事件数。
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn record_drop(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// 发送 `Data`：通道满时丢弃并计数，绝不阻塞 COM / runner；`false` 表示 UI 已关闭。
fn send_data(tx: &mpsc::Sender<StreamEvent>, metrics: &StreamMetrics, event: StreamEvent) -> bool {
    match tx.try_send(event) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            metrics.record_drop();
            true
        }
        Err(TrySendError::Closed(_)) => false,
    }
}

/// 发送控制事件（错误 / 融合状态 / 结束）：必须送达，允许等待 UI 消费。
async fn send_critical(tx: &mpsc::Sender<StreamEvent>, event: StreamEvent) -> bool {
    tx.send(event).await.is_ok()
}

/// fusion 句柄 id（`FusionReader` 没有 server cookie，这里合成一个用于展示）。
static FUSION_SEQ: AtomicU32 = AtomicU32::new(1);

/// 融合模式状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FusionStatus {
    /// 订阅建立成功，进入推送模式。
    Subscribed,
    /// 切到同步兜底，携带原因。
    Fallback(String),
}

impl FusionStatus {
    /// 显示文本。
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Subscribed => crate::i18n::tr("推送模式", "Push mode").to_string(),
            Self::Fallback(reason) => format!(
                "{}{reason}",
                crate::i18n::tr("同步兜底：", "Sync fallback: ")
            ),
        }
    }
}

/// 订阅数据流推给 UI 的事件。
#[derive(Debug)]
pub enum StreamEvent {
    /// 一条标签值。
    Data {
        /// 目标组。
        group: GroupId,
        /// 启动代数（UI 用它丢弃已停止 / 已重启的旧流事件）。
        epoch: u64,
        /// 标签值。
        value: TagValue,
    },
    /// 融合模式状态变化。
    Fusion {
        /// 目标组。
        group: GroupId,
        /// 启动代数。
        epoch: u64,
        /// 新状态。
        status: FusionStatus,
    },
    /// 订阅错误流里的一条错误（流仍在）。
    Error {
        /// 目标组。
        group: GroupId,
        /// 启动代数。
        epoch: u64,
        /// 错误文本。
        message: String,
    },
    /// 数据流结束（server 端关闭 / 回调断开）；不是用户主动停止。
    Ended {
        /// 目标组。
        group: GroupId,
        /// 启动代数。
        epoch: u64,
    },
}

impl StreamEvent {
    /// 目标组。
    #[must_use]
    pub fn group(&self) -> GroupId {
        match self {
            Self::Data { group, .. }
            | Self::Fusion { group, .. }
            | Self::Error { group, .. }
            | Self::Ended { group, .. } => *group,
        }
    }

    /// 启动代数。
    #[must_use]
    pub fn epoch(&self) -> u64 {
        match self {
            Self::Data { epoch, .. }
            | Self::Fusion { epoch, .. }
            | Self::Error { epoch, .. }
            | Self::Ended { epoch, .. } => *epoch,
        }
    }
}

/// 数据流票据：Drop 即通知后台 runner 退出（runner 负责退订 / 释放 reader）。
pub struct StreamTicket {
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for StreamTicket {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

struct ServiceInner {
    client: Arc<OpcDaClient>,
    host: String,
    creds: Option<AuthCredentials>,
}

/// 绑定到某个 host / 凭据的 OPC 服务。
pub struct OpcService {
    inner: Mutex<ServiceInner>,
}

impl OpcService {
    /// 以 `localhost` + 当前登录用户创建服务（启动 COM worker 线程）。
    ///
    /// # Errors
    /// COM worker 线程 / COM 初始化失败时返回错误。
    pub fn new() -> OpcResult<Self> {
        let client = OpcDaClient::new(ComConnector::default())?;
        Ok(Self {
            inner: Mutex::new(ServiceInner {
                client: Arc::new(client),
                host: "localhost".to_string(),
                creds: None,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ServiceInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 当前 client（供 runner 持有，host 重建后旧 Arc 仍可用到其订阅退完）。
    #[must_use]
    pub fn client(&self) -> Arc<OpcDaClient> {
        self.lock().client.clone()
    }

    /// 切换 host / 凭据：相同则 no-op 返回 `false`；否则先建新 client（失败则旧 client 原样保留），
    /// 再原子替换。旧订阅的停止由调用方（UI）在调用前完成。
    ///
    /// # Errors
    /// 新 client（COM worker）初始化失败。
    pub fn rebind(&self, host: &str, creds: Option<AuthCredentials>) -> OpcResult<bool> {
        {
            let inner = self.lock();
            let same_creds = match (&inner.creds, &creds) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.user == b.user && a.password == b.password && a.domain == b.domain
                }
                _ => false,
            };
            if inner.host == host && same_creds {
                return Ok(false);
            }
        }
        // 新 client 在锁外构建（失败时旧 client 原样保留）；COM worker 初始化是这里唯一的重活。
        let client = Arc::new(match &creds {
            Some(c) => OpcDaClient::with_credentials(host, c.clone()),
            None => OpcDaClient::new(ComConnector::new(host)),
        }?);
        let mut inner = self.lock();
        // 旧 client 在锁外释放：其 Drop 会 join COM worker（上限 5 s），不能占着锁做。
        let old = std::mem::replace(&mut inner.client, client);
        inner.creds = creds;
        inner.host = host.to_string();
        drop(inner);
        drop(old);
        tracing::info!(host, "OPC client rebound to host");
        Ok(true)
    }

    /// 原子读取 host + 凭据（避免两次加锁之间被 rebind 插队，拿到不一致组合）。
    #[must_use]
    pub fn snapshot(&self) -> (String, Option<AuthCredentials>) {
        let inner = self.lock();
        (inner.host.clone(), inner.creds.clone())
    }

    /// 枚举 `host` 上的 OPC DA server（ProgID + CLSID + 用户类型）。
    pub async fn list_servers(&self, host: &str) -> OpcResult<Vec<ServerDesc>> {
        self.client().list_servers_with_details(host).await
    }

    /// 懒浏览一层命名空间（`None` = 根）。
    pub async fn browse_children(
        &self,
        prog_id: &str,
        branch: Option<String>,
    ) -> OpcResult<BrowseChildren> {
        self.client().browse_children(prog_id, branch, 0, 0).await
    }

    /// 写单个 tag。
    pub async fn write_tag_value(
        &self,
        prog_id: &str,
        tag_id: &str,
        value: OpcValue,
    ) -> OpcResult<WriteResult> {
        self.client().write_tag_value(prog_id, tag_id, value).await
    }

    /// `IOPCServer::GetStatus`。
    pub async fn server_status(&self, prog_id: &str) -> OpcResult<ServerStatus> {
        self.client().get_server_status(prog_id).await
    }
}

/// 启动纯订阅流（`OnDataChange`）。返回 `(cookie, 票据)`。
///
/// 必须在 tokio 上执行（经 [`crate::runtime::run_opc`]）。
///
/// # Errors
/// 订阅建立失败（连接 / AddItems / Advise）。
pub async fn start_subscription(
    service: Arc<OpcService>,
    req: StreamRequest,
    tx: mpsc::Sender<StreamEvent>,
) -> OpcResult<(u32, StreamTicket)> {
    let StreamRequest {
        group,
        epoch,
        prog_id,
        tag_ids,
        rate_ms,
        metrics,
        ..
    } = req;
    let client = service.client();
    let handle = client.subscribe(&prog_id, tag_ids, rate_ms).await?;
    let cookie = handle.cookie;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let watch_tx = tx.clone();
    let watch_client = Arc::clone(&client);

    let runner = spawn_opc(async move {
        let opc_da_client::SubscriptionHandle {
            cookie,
            mut rx,
            mut errors,
            ..
        } = handle;
        let mut errors_open = true;
        // `true` = server 端关闭了流（非用户停止），需要告知 UI。
        let server_closed = loop {
            tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(value) => {
                        if !send_data(
                            &tx,
                            &metrics,
                            StreamEvent::Data { group, epoch, value },
                        ) {
                            break false;
                        }
                    },
                    None => break true,
                },
                maybe = errors.recv(), if errors_open => match maybe {
                    Some(err) => {
                        if !send_critical(
                            &tx,
                            StreamEvent::Error { group, epoch, message: err.to_string() },
                        ).await {
                            break false;
                        }
                    },
                    None => errors_open = false,
                },
                _ = &mut stop_rx => break false,
            }
        };
        // 无论何种原因退出都显式退订，立即释放 server 端 group 与回调 sink。
        let teardown = client.unsubscribe(cookie);
        if tokio::time::timeout(TEARDOWN_TIMEOUT, teardown)
            .await
            .is_err()
        {
            tracing::warn!(cookie, "unsubscribe timed out after stream end");
        }
        if server_closed {
            let _ = send_critical(&tx, StreamEvent::Ended { group, epoch }).await;
        }
    });

    // 监控 runner：任务 panic 时 UI 仍停在“接收中”，必须上报错误并补做退订。
    spawn_opc(async move {
        if let Err(e) = runner.await {
            tracing::error!(group, error = %e, "subscription runner panicked");
            let message = format!("subscription task failed: {e}");
            if send_critical(
                &watch_tx,
                StreamEvent::Error {
                    group,
                    epoch,
                    message,
                },
            )
            .await
            {
                let _ = send_critical(&watch_tx, StreamEvent::Ended { group, epoch }).await;
            }
            let teardown = watch_client.unsubscribe(cookie);
            let _ = tokio::time::timeout(TEARDOWN_TIMEOUT, teardown).await;
        }
    });

    Ok((
        cookie,
        StreamTicket {
            stop: Some(stop_tx),
        },
    ))
}

/// 启动融合流（订阅优先，不通自动同步兜底）。返回 `(fusion 句柄 id, 票据)`。
///
/// 必须在 tokio 上执行（`FusionReader::start` 内部 `tokio::spawn`）。
///
/// # Errors
/// `FusionReader` 的 COM worker 初始化失败；运行期订阅 / 读取失败经 `Fusion` 事件报告。
pub fn start_fusion(
    service: &OpcService,
    req: &StreamRequest,
    tx: mpsc::Sender<StreamEvent>,
) -> OpcResult<(u32, StreamTicket)> {
    let group = req.group;
    let epoch = req.epoch;
    let rate_ms = req.rate_ms;
    let tag_ids = req.tag_ids.clone();
    let metrics = Arc::clone(&req.metrics);
    // host 与凭据必须来自同一次持锁快照，否则两次加锁之间 rebind 会拼出不存在的组合。
    let (host, creds) = service.snapshot();
    let (reader, mut rx) = FusionReader::start(
        &host,
        creds,
        &req.prog_id,
        tag_ids,
        &FusionReaderOptions {
            update_rate: rate_ms,
            fallback_timeout: Duration::from_secs(10),
            buffer: 256,
        },
    )?;
    let id = FUSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let watch_tx = tx.clone();

    let runner = spawn_opc(async move {
        // 持有 reader：Drop 即取消其后台 task 并优雅退订（循环结束后显式 drop）。
        loop {
            tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(FusionEvent::Data(value)) => {
                        if !send_data(
                            &tx,
                            &metrics,
                            StreamEvent::Data { group, epoch, value },
                        ) {
                            break;
                        }
                    },
                    Some(FusionEvent::Subscribed) => {
                        if !send_critical(
                            &tx,
                            StreamEvent::Fusion { group, epoch, status: FusionStatus::Subscribed },
                        ).await {
                            break;
                        }
                    },
                    Some(FusionEvent::Fallback(err)) => {
                        if !send_critical(
                            &tx,
                            StreamEvent::Fusion {
                                group,
                                epoch,
                                status: FusionStatus::Fallback(err.to_string()),
                            },
                        ).await {
                            break;
                        }
                    },
                    None => break,
                },
                _ = &mut stop_rx => break,
            }
        }
        drop(reader);
        let _ = send_critical(&tx, StreamEvent::Ended { group, epoch }).await;
    });

    spawn_opc(async move {
        if let Err(e) = runner.await {
            tracing::error!(group, error = %e, "fusion runner panicked");
            let message = format!("fusion task failed: {e}");
            if send_critical(
                &watch_tx,
                StreamEvent::Error {
                    group,
                    epoch,
                    message,
                },
            )
            .await
            {
                let _ = send_critical(&watch_tx, StreamEvent::Ended { group, epoch }).await;
            }
        }
    });

    Ok((
        id,
        StreamTicket {
            stop: Some(stop_tx),
        },
    ))
}

/// 一次数据流启动请求（避免长参数列表）。
#[derive(Debug, Clone)]
pub struct StreamRequest {
    /// 目标组。
    pub group: GroupId,
    /// 启动代数。
    pub epoch: u64,
    /// 订阅模式。
    pub mode: Mode,
    /// 目标 server ProgID。
    pub prog_id: String,
    /// 要订阅的 tag。
    pub tag_ids: Vec<String>,
    /// 刷新率（毫秒）。
    pub rate_ms: u32,
    /// UI 通道丢包计数（多组共享）。
    pub metrics: Arc<StreamMetrics>,
}

/// 按模式启动数据流。
pub async fn start_stream(
    service: Arc<OpcService>,
    req: StreamRequest,
    tx: mpsc::Sender<StreamEvent>,
) -> OpcResult<(u32, StreamTicket)> {
    match req.mode {
        Mode::Subscription => start_subscription(service, req, tx).await,
        Mode::Fusion => start_fusion(&service, &req, tx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_event(group: GroupId) -> StreamEvent {
        StreamEvent::Data {
            group,
            epoch: 1,
            value: TagValue {
                tag_id: "t".to_string(),
                value: "1".to_string(),
                data_type: "Int".to_string(),
                quality: "Good".to_string(),
                timestamp: "2026/12/22 10:00:00.000".to_string(),
            },
        }
    }

    #[tokio::test]
    async fn data_events_drop_and_count_when_channel_is_full() {
        let (tx, mut rx) = mpsc::channel(1);
        let metrics = StreamMetrics::default();

        // 第一条入队；第二条通道已满 → 丢弃并计数，但不阻塞、不返回失败。
        assert!(send_data(&tx, &metrics, data_event(1)));
        assert!(send_data(&tx, &metrics, data_event(1)));
        assert_eq!(metrics.dropped(), 1);
        assert!(matches!(
            rx.try_recv(),
            Ok(StreamEvent::Data { group: 1, .. })
        ));

        // UI 关闭后返回 false，runner 应据此退出。
        drop(rx);
        assert!(!send_data(&tx, &metrics, data_event(1)));
    }
}
