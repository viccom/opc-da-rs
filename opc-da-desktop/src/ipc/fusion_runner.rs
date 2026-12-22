//! Fusion 订阅 runner：drain `FusionReader` 的 `rx`（`FusionEvent`）并推给
//! Tauri `Channel<FusionEventDto>`。
//!
//! `Data` 事件按 ~16 ms（或 4096 项）合并为 `FusionEventDto::Batch`，控制事件
//! （`Subscribed` / `Fallback`）先 flush 已积累的数据再单独发送，保持顺序。
//!
//! 与 [`crate::ipc::subscription_runner`] 不同：本 runner **不调 `unsubscribe`**——
//! `FusionReader` 的 `Drop` 自带优雅退订（shutdown 信号 → 显式 unsubscribe，见库
//! `fusion_reader.rs`）。前端 `unsubscribe_fusion_tags` 直接 drop reader 即可。

use std::time::Duration;

use tauri::ipc::Channel;

use opc_da_client::FusionEvent;

use crate::ipc::{FusionEventDto, TagUpdate};

/// Coalesce window for fusion data events.
const BATCH_INTERVAL: Duration = Duration::from_millis(16);
/// Upper bound for one IPC message.
const MAX_BATCH: usize = 4096;

fn flush(channel: &Channel<FusionEventDto>, batch: &mut Vec<TagUpdate>) -> bool {
    if batch.is_empty() {
        return true;
    }
    channel
        .send(FusionEventDto::Batch {
            values: std::mem::take(batch),
        })
        .is_ok()
}

/// 推送一个 fusion 订阅的事件流。`rx` 结束（reader drop）或 channel 关闭时返回。
pub async fn run_fusion_subscription(
    mut rx: tauri::async_runtime::Receiver<FusionEvent>,
    channel: Channel<FusionEventDto>,
) {
    tracing::info!("fusion subscription runner started");
    let mut tick = tokio::time::interval(BATCH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // consume the immediate first tick
    let mut batch: Vec<TagUpdate> = Vec::new();
    loop {
        let next = tokio::select! {
            next = rx.recv() => next,
            _ = tick.tick() => {
                if !flush(&channel, &mut batch) {
                    tracing::warn!("fusion channel send failed; WebView likely disconnected");
                    break;
                }
                continue;
            }
        };
        match next {
            Some(FusionEvent::Data(tv)) => {
                batch.push(TagUpdate::from(tv));
                if batch.len() >= MAX_BATCH && !flush(&channel, &mut batch) {
                    tracing::warn!("fusion channel send failed; WebView likely disconnected");
                    break;
                }
            }
            Some(FusionEvent::Subscribed) => {
                if !flush(&channel, &mut batch) || channel.send(FusionEventDto::Subscribed).is_err()
                {
                    tracing::warn!("fusion channel send failed; WebView likely disconnected");
                    break;
                }
            }
            Some(FusionEvent::Fallback(e)) => {
                if !flush(&channel, &mut batch)
                    || channel
                        .send(FusionEventDto::Fallback {
                            message: e.to_string(),
                        })
                        .is_err()
                {
                    tracing::warn!("fusion channel send failed; WebView likely disconnected");
                    break;
                }
            }
            None => {
                let _ = flush(&channel, &mut batch);
                tracing::info!("fusion stream ended");
                break;
            }
        }
    }
    tracing::info!("fusion subscription runner exited");
}
