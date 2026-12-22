//! OPC 服务层 + 订阅数据流。
//!
//! - [`OpcService`]：持有当前 host / 凭据绑定的 `OpcDaClient`（`ComConnector` 在构造时把 host 烧进去，
//!   切 host / 凭据 = 整体重建），封装列服务器 / 浏览 / 读写 / 状态查询。所有方法都是 `async`，
//!   需经 [`crate::runtime::run_opc`] 放到 tokio 上执行。
//! - [`start_subscription`] / [`start_fusion`]：在 tokio 上启动数据流，把 `TagValue` / 状态经
//!   `UnboundedSender<StreamEvent>` 推给 UI；返回 [`StreamTicket`]，Drop 即停止并退订。

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use opc_da_client::{
    AuthCredentials, BrowseChildren, ComConnector, FusionEvent, FusionReader, FusionReaderOptions,
    OpcDaClient, OpcProvider, OpcResult, OpcValue, ServerDesc, ServerStatus, TagValue, WriteResult,
};
use tokio::sync::{mpsc, oneshot};

use crate::groups::{GroupId, Mode};
use crate::runtime::spawn_opc;

/// 退订 / 兜底 COM 调用不可取消，给个上限避免 runner 任务永久挂住。
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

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

    /// 当前绑定的 host。
    #[must_use]
    pub fn host(&self) -> String {
        self.lock().host.clone()
    }

    /// 当前绑定的凭据快照（`None` = 当前登录用户）。
    #[must_use]
    pub fn credentials(&self) -> Option<AuthCredentials> {
        self.lock().creds.clone()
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
        inner.client = client;
        inner.creds = creds;
        inner.host = host.to_string();
        drop(inner);
        tracing::info!(host, "OPC client rebound to host");
        Ok(true)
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
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> OpcResult<(u32, StreamTicket)> {
    let StreamRequest {
        group,
        epoch,
        prog_id,
        tag_ids,
        rate_ms,
        ..
    } = req;
    let client = service.client();
    let handle = client.subscribe(&prog_id, tag_ids, rate_ms).await?;
    let cookie = handle.cookie;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    spawn_opc(async move {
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
                        let _ = tx.send(StreamEvent::Data { group, epoch, value });
                    },
                    None => break true,
                },
                maybe = errors.recv(), if errors_open => match maybe {
                    Some(err) => {
                        let _ = tx.send(StreamEvent::Error { group, epoch, message: err.to_string() });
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
            let _ = tx.send(StreamEvent::Ended { group, epoch });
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
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> OpcResult<(u32, StreamTicket)> {
    let group = req.group;
    let epoch = req.epoch;
    let rate_ms = req.rate_ms;
    let tag_ids = req.tag_ids.clone();
    let host = service.host();
    let creds = service.credentials();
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

    spawn_opc(async move {
        // 持有 reader：Drop 即取消其后台 task 并优雅退订（循环结束后显式 drop）。
        loop {
            tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(FusionEvent::Data(value)) => {
                        let _ = tx.send(StreamEvent::Data { group, epoch, value });
                    },
                    Some(FusionEvent::Subscribed) => {
                        let _ = tx.send(StreamEvent::Fusion { group, epoch, status: FusionStatus::Subscribed });
                    },
                    Some(FusionEvent::Fallback(err)) => {
                        let _ = tx.send(StreamEvent::Fusion {
                            group,
                            epoch,
                            status: FusionStatus::Fallback(err.to_string()),
                        });
                    },
                    None => break,
                },
                _ = &mut stop_rx => break,
            }
        }
        drop(reader);
        let _ = tx.send(StreamEvent::Ended { group, epoch });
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
}

/// 按模式启动数据流。
pub async fn start_stream(
    service: Arc<OpcService>,
    req: StreamRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> OpcResult<(u32, StreamTicket)> {
    match req.mode {
        Mode::Subscription => start_subscription(service, req, tx).await,
        Mode::Fusion => start_fusion(&service, &req, tx),
    }
}
