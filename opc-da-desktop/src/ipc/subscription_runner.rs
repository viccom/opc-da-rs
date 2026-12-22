//! Subscription runner: drains `SubscriptionHandle::rx` and pushes
//! coalesced batches of [`TagUpdate`] to a Tauri `Channel<SubscriptionEventDto>`.
//!
//! Batching every ~16 ms (or 4096 items) keeps the per-message WebView2 IPC
//! overhead independent of the tag count: 10 000 tags at 1 Hz produce ~60
//! channel messages per second instead of 10 000.
//!
//! Lifecycle:
//! 1. Spawned by the `subscribe_tags` IPC command. Takes ownership of the
//!    `Arc<OpcDaClient>` (for teardown), the tag receiver, and the channel.
//! 2. Drains `rx` until the stream ends or the WebView closes the channel.
//! 3. On exit, calls `client.unsubscribe(cookie)` to release the server group.

use std::sync::Arc;
use std::time::Duration;

use tauri::ipc::Channel;

use opc_da_client::{OpcDaClient, OpcProvider, TagValue};

use crate::ipc::{SubscriptionEventDto, TagUpdate};

/// Coalesce window for tag updates.
const BATCH_INTERVAL: Duration = Duration::from_millis(16);
/// Upper bound for one IPC message (also caps latency under extreme rates).
const MAX_BATCH: usize = 4096;

fn flush(channel: &Channel<SubscriptionEventDto>, batch: &mut Vec<TagUpdate>) -> bool {
    if batch.is_empty() {
        return true;
    }
    channel
        .send(SubscriptionEventDto::Batch {
            values: std::mem::take(batch),
        })
        .is_ok()
}

/// Run one subscription. Returns when the stream ends, the channel is
/// closed, or a non-recoverable error occurs.
pub async fn run_subscription(
    client: Arc<OpcDaClient>,
    cookie: u32,
    mut rx: tauri::async_runtime::Receiver<TagValue>,
    channel: Channel<SubscriptionEventDto>,
) {
    tracing::info!(cookie, "subscription runner started");
    let mut tick = tokio::time::interval(BATCH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // consume the immediate first tick
    let mut batch: Vec<TagUpdate> = Vec::new();
    loop {
        let next = tokio::select! {
            next = rx.recv() => next,
            _ = tick.tick() => {
                if !flush(&channel, &mut batch) {
                    tracing::warn!(cookie, "channel send failed; WebView likely disconnected");
                    break;
                }
                continue;
            }
        };
        match next {
            Some(tag_value) => {
                batch.push(TagUpdate::from(tag_value));
                if batch.len() >= MAX_BATCH && !flush(&channel, &mut batch) {
                    tracing::warn!(cookie, "channel send failed; WebView likely disconnected");
                    break;
                }
            }
            None => {
                let _ = flush(&channel, &mut batch);
                tracing::info!(cookie, "subscription stream ended");
                break;
            }
        }
    }

    if let Err(e) = client.unsubscribe(cookie).await {
        tracing::warn!(cookie, error = %e, "unsubscribe failed during runner teardown");
    }
    tracing::info!(cookie, "subscription runner exited");
}
