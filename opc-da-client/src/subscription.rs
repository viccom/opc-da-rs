//! OPC DA subscription support.
//!
//! Provides the `IOPCDataCallback` COM sink that receives server-pushed data-change
//! notifications and forwards them as [`TagValue`]s onto a Tokio mpsc channel, bridging
//! the COM callback model into Rust async consumers.

// `#[implement]` expands generated COM glue (`_Impl`/`_Vtbl`) that trips several pedantic
// lints (raw-pointer casts, `inline(always)`, undocumented unsafe, &mut-self). They mirror the
// `#![allow]` block guarding `iterator.rs` inside `opc_da`.
#![allow(
    clippy::ref_as_ptr,
    clippy::inline_always,
    clippy::undocumented_unsafe_blocks,
    clippy::needless_pass_by_ref_mut
)]

use crate::bindings::comn::{IOPCShutdown, IOPCShutdown_Impl};
use crate::bindings::da::{IOPCDataCallback, IOPCDataCallback_Impl};
use crate::helpers::{filetime_to_string, quality_to_string, variant_to_string, variant_type_name};
use crate::provider::TagValue;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use tokio::sync::mpsc;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Variant::VARIANT;
use windows::core::PCWSTR;
use windows::core::implement;

/// COM callback sink receiving OPC DA data-change notifications.
///
/// Implements `IOPCDataCallback`. On each `OnDataChange`/`OnReadComplete`, the parallel
/// client-handle / value / quality / timestamp / error arrays are parsed into [`TagValue`]s
/// and forwarded via [`mpsc::Sender::try_send`] (non-blocking, so a slow consumer cannot
/// stall the COM worker thread). The channel is sized to the subscription's tag count
/// (min 256, max 65 536) so one full `OnDataChange` frame fits without drops.
#[allow(clippy::ref_as_ptr, clippy::inline_always)]
#[implement(IOPCDataCallback)]
pub struct DataCallbackSink {
    /// Tag IDs indexed by client handle (`hClient` assigned as the item index at `add_items`).
    pub tag_ids: Vec<String>,
    /// Channel forwarder guarded by a mutex (COM callbacks are external to the Rust borrow graph).
    pub tx: Mutex<mpsc::Sender<TagValue>>,
    /// Last callback liveness timestamp (ms since UNIX_EPOCH), stamped on every data-change.
    /// Shared with the worker's health monitor (P0-1) to detect a silently-dead callback.
    pub last_update: Arc<AtomicU64>,
}

impl IOPCDataCallback_Impl for DataCallbackSink_Impl {
    fn OnDataChange(
        &self,
        _dwtransid: u32,
        _hgroup: u32,
        _hrmasterquality: windows::core::HRESULT,
        _hrmastererror: windows::core::HRESULT,
        dwcount: u32,
        phclientitems: *const u32,
        pvvalues: *const VARIANT,
        pwqualities: *const u16,
        pfttimestamps: *const FILETIME,
        perrors: *const windows::core::HRESULT,
    ) -> windows::core::Result<()> {
        forward_data_change(
            &self.tag_ids,
            &self.tx,
            &self.last_update,
            dwcount,
            phclientitems,
            pvvalues,
            pwqualities,
            pfttimestamps,
            perrors,
        );
        Ok(())
    }

    fn OnReadComplete(
        &self,
        _dwtransid: u32,
        _hgroup: u32,
        _hrmasterquality: windows::core::HRESULT,
        _hrmastererror: windows::core::HRESULT,
        dwcount: u32,
        phclientitems: *const u32,
        pvvalues: *const VARIANT,
        pwqualities: *const u16,
        pfttimestamps: *const FILETIME,
        perrors: *const windows::core::HRESULT,
    ) -> windows::core::Result<()> {
        forward_data_change(
            &self.tag_ids,
            &self.tx,
            &self.last_update,
            dwcount,
            phclientitems,
            pvvalues,
            pwqualities,
            pfttimestamps,
            perrors,
        );
        Ok(())
    }

    fn OnWriteComplete(
        &self,
        _dwtransid: u32,
        _hgroup: u32,
        _hrmastererr: windows::core::HRESULT,
        _dwcount: u32,
        _pclienthandles: *const u32,
        _perrors: *const windows::core::HRESULT,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnCancelComplete(&self, _dwtransid: u32, _hgroup: u32) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Parse a parallel OPC DA data-change array batch into `TagValue`s and forward them.
#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
fn forward_data_change(
    tag_ids: &[String],
    tx: &Mutex<mpsc::Sender<TagValue>>,
    last_update: &AtomicU64,
    dwcount: u32,
    phclientitems: *const u32,
    pvvalues: *const VARIANT,
    pwqualities: *const u16,
    pfttimestamps: *const FILETIME,
    perrors: *const windows::core::HRESULT,
) {
    // P0-1: stamp liveness on every callback invocation (even dwcount=0 / null arrays)
    // so the worker's health monitor can detect a silently-dead callback (RPC drop).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
    last_update.store(now_ms, std::sync::atomic::Ordering::Relaxed);

    if dwcount == 0
        || phclientitems.is_null()
        || pvvalues.is_null()
        || pwqualities.is_null()
        || pfttimestamps.is_null()
        || perrors.is_null()
    {
        return;
    }
    let Ok(tx) = tx.lock().map(|guard| guard.clone()) else {
        return;
    };
    let mut dropped = 0u32;
    // Batch caches: within one OnDataChange batch, type/quality/timestamp are
    // usually identical for most items. Formatting chrono::Local per value is a
    // measurable CPU hotspot; reuse the formatted string and only clone it.
    let mut last_ts: Option<(u32, u32, String)> = None;
    let mut last_type: Option<(u16, String)> = None;
    let mut last_quality: Option<(u16, String)> = None;
    for i in 0..dwcount as usize {
        // SAFETY: OPC guarantees `dwcount` valid elements in each parallel array passed
        // to the callback; `i < dwcount`, so each `.add(i)` dereference is in bounds.
        let client_handle = unsafe { *phclientitems.add(i) } as usize;
        if !unsafe { *perrors.add(i) }.is_ok() {
            continue;
        }
        let Some(tag_id) = tag_ids.get(client_handle) else {
            continue;
        };
        let value = unsafe { &*pvvalues.add(i) };
        let quality = unsafe { *pwqualities.add(i) };
        let timestamp = unsafe { *pfttimestamps.add(i) };
        // SAFETY: `value` is a valid VARIANT element of the callback array.
        let vt = unsafe { value.Anonymous.Anonymous.vt.0 };
        let data_type = if let Some((cached_vt, text)) = &last_type
            && *cached_vt == vt
        {
            text.clone()
        } else {
            let text = variant_type_name(value);
            last_type = Some((vt, text.clone()));
            text
        };
        let quality_text = if let Some((cached_q, text)) = &last_quality
            && *cached_q == quality
        {
            text.clone()
        } else {
            let text = quality_to_string(quality);
            last_quality = Some((quality, text.clone()));
            text
        };
        let timestamp_text = if let Some((lo, hi, text)) = &last_ts
            && *lo == timestamp.dwLowDateTime
            && *hi == timestamp.dwHighDateTime
        {
            text.clone()
        } else {
            let text = filetime_to_string(timestamp);
            last_ts = Some((
                timestamp.dwLowDateTime,
                timestamp.dwHighDateTime,
                text.clone(),
            ));
            text
        };
        let tv = TagValue {
            tag_id: tag_id.clone(),
            value: variant_to_string(value),
            data_type,
            quality: quality_text,
            timestamp: timestamp_text,
        };
        // Non-blocking: a stalled consumer must not freeze the COM worker thread.
        // The lock was released above, so formatting does not block other callbacks.
        if tx.try_send(tv).is_err() {
            dropped += 1;
        }
    }
    if dropped > 0 {
        tracing::warn!(
            method = "OnDataChange",
            dropped,
            dwcount,
            "consumer channel full; dropped tag values"
        );
    }
}

/// COM callback sink receiving server shutdown requests (`IOPCShutdown`).
///
/// When the server calls `ShutdownRequest`, the reason string is forwarded to the channel
/// so the consumer can trigger reconnection logic.
#[allow(clippy::ref_as_ptr, clippy::inline_always)]
#[implement(IOPCShutdown)]
pub struct ShutdownSink {
    /// Channel forwarder for the shutdown reason string.
    pub tx: Mutex<mpsc::Sender<String>>,
}

impl IOPCShutdown_Impl for ShutdownSink_Impl {
    fn ShutdownRequest(&self, szreason: &PCWSTR) -> windows::core::Result<()> {
        // SAFETY: OPC passes a valid null-terminated wide string for the reason.
        let reason = unsafe { szreason.to_string() }.unwrap_or_default();
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.try_send(reason);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn forward_data_change_stamps_callback_liveness() {
        // P0-1 step A: every data-change callback must stamp a liveness timestamp
        // so the worker can detect a silently-dead callback (RPC drop) and rebuild it.
        let last_update = AtomicU64::new(0);
        let (tx, _rx) = mpsc::channel::<TagValue>(1);
        let tx = Mutex::new(tx);
        forward_data_change(
            &[],
            &tx,
            &last_update,
            0,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        );
        assert!(
            last_update.load(Ordering::Relaxed) > 0,
            "forward_data_change must stamp last_update on every callback (even dwcount=0)"
        );
    }
}
