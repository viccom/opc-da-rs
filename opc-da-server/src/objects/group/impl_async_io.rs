//! `GroupObj` 的异步 I/O 接口实现：`IOPCAsyncIO2`（Read / Write / Refresh2 / Cancel2 /
//! SetEnable / GetEnable）、`IOPCAsyncIO3`（ReadMaxAge / WriteVQT / RefreshMaxAge）。

use super::{
    Arc, BOOL, CoTaskMemAlloc, E_FAIL, E_INVALIDARG, E_OUTOFMEMORY, E_PENDING, E_POINTER, Error,
    GroupObj_Impl, HRESULT, IOPCAsyncIO2_Impl, IOPCAsyncIO3_Impl, OPC_DS_DEVICE, Ordering, Result,
    VARIANT, async_read_worker, async_refresh_worker, locked, prealloc_errors, require_in_ptr,
    size_of, tagOPCDATASOURCE, tagOPCITEMVQT,
};
use crate::objects::opc_error::{OPC_E_INVALIDHANDLE, map_write_error};

impl IOPCAsyncIO2_Impl for GroupObj_Impl {
    /// `AsyncIO2::Read`：异步读（后台线程读全部 → GIT 取 sink → `OnReadComplete` 回调）。
    ///
    /// `dwTransactionID` 由 client 提供（回调透传）；`pdwCancelID` 返回本 server 分配的事务
    /// 取消号；`ppErrors` 填 `E_PENDING`（异步进行中）。事务存 [`GroupObj::txns`]，worker
    /// 完成时清理（幂等——`Cancel2` 先删则 worker 不再回调）。
    fn Read(
        &self,
        dwcount: u32,
        phserver: *const u32,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 入参校验在分配 pperrors 前——prealloc 后再失败会泄漏已分配数组（client 拿到失败
        // HRESULT 不读 out、不释放）。0-item 写 null out（client 握手探测）。
        if dwcount == 0 {
            if !pperrors.is_null() {
                // SAFETY: 调用方 out 指针；写 null（空操作）。
                unsafe { *pperrors = core::ptr::null_mut() };
            }
            return Ok(());
        }
        if phserver.is_null() || pperrors.is_null() || pdwcancelid.is_null() {
            if !pperrors.is_null() {
                // SAFETY: 调用方 out 指针（非 null）；失败路径置 null，防 client 读未初始化 out。
                unsafe { *pperrors = core::ptr::null_mut() };
            }
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // checked_mul 防 32 位 wrapping 溢出（client 可控 dwcount）。
        let errors_ptr = unsafe {
            CoTaskMemAlloc(
                size_of::<HRESULT>()
                    .checked_mul(n)
                    .ok_or_else(|| Error::from(E_OUTOFMEMORY))?,
            )
        }
        .cast::<HRESULT>();
        if errors_ptr.is_null() {
            return Err(Error::from(E_OUTOFMEMORY));
        }
        // SAFETY: pperrors 非空（上面校验）；写分配的数组基址（所有权交 client）。
        unsafe { *pperrors = errors_ptr };
        // 快照已知 handle 的 frames + 填 per-item pperrors：已知 handle = E_PENDING（异步进行
        // 中），未知 = OPC_E_INVALIDHANDLE（OPC DA v2 §4.13：server 不为该项发起读取）。frames 只含
        // 已知（OnReadComplete 回调只含已知项）。
        let mut frames: Vec<(u32, Arc<str>)> = Vec::with_capacity(n);
        {
            let inner = locked(&self.inner);
            for i in 0..n {
                // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                let h = unsafe { *phserver.add(i) };
                // SAFETY: errors_ptr 含 n 槽（上面分配）；i < n。
                match inner.items.get(&h) {
                    Some(e) => {
                        unsafe { *errors_ptr.add(i) = E_PENDING };
                        frames.push((e.h_client, Arc::clone(&e.item_id)));
                    }
                    None => {
                        unsafe { *errors_ptr.add(i) = OPC_E_INVALIDHANDLE };
                    }
                }
            }
        }
        if frames.is_empty() {
            // 全未知 handle：per-item OPC_E_INVALIDHANDLE 已填，返回 S_OK（per-item 错误告知 client，
            // client 不等回调）。pdwcancelid=0（无有效事务）。pperrors 已交 client，不泄漏。
            // SAFETY: pdwcancelid 非空（上面校验）。
            unsafe { *pdwcancelid = 0 };
            tracing::debug!(method = "AsyncIO2::Read", count = 0usize, "全未知 handle");
            return Ok(());
        }
        let cancel_id = self.next_cancel_id.fetch_add(1, Ordering::Relaxed);
        let valid_count = frames.len();
        // frames move 进 txn 表（worker 经 remove 取 owned，不再需要 clone/传参）。
        locked(&self.txns).insert(dwtransactionid, (cancel_id, frames));
        // SAFETY: pdwcancelid 非空（上面校验）。
        unsafe { *pdwcancelid = cancel_id };
        let h_group = locked(&self.inner).h_client_group;
        tracing::debug!(
            method = "AsyncIO2::Read",
            count = n,
            valid = valid_count,
            trans_id = dwtransactionid,
            cancel_id
        );
        async_read_worker(
            Arc::clone(&self.data_source),
            Arc::clone(&self.data_sinks),
            Arc::clone(&self.txns),
            Arc::clone(&self.inner),
            h_group,
            dwtransactionid,
            cancel_id,
        );
        Ok(())
    }

    /// `AsyncIO2::Write`：异步写。值在调用内同步写入数据源（内存实现，写很快），随后由
    /// 独立线程投递 `OnWriteComplete`；`ppErrors` 各项先回 `E_PENDING`，完成结果走回调。
    ///
    /// `Cancel2` 可抢走待回调事务从而抑制 `OnWriteComplete`（数据已写入，不回滚——与
    /// 规范一致：取消只影响通知，不撤销已提交的写）。
    fn Write(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvalues: *const VARIANT,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pitemvalues, pperrors)?;
        require_in_ptr(dwcount, pdwcancelid, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(
            method = "AsyncIO2::Write",
            count = n,
            trans_id = dwtransactionid
        );
        if n == 0 {
            if !pdwcancelid.is_null() {
                // SAFETY: 调用方 out 指针（已判非 null）。
                unsafe { *pdwcancelid = 0 };
            }
            return Ok(());
        }
        // 锁内查表（同 SyncIO::Write），写在锁外。
        let lookups: Vec<(u32, Option<Arc<str>>)> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                    let h = unsafe { *phserver.add(i) };
                    let entry = inner.items.get(&h);
                    (
                        entry.map_or(0, |e| e.h_client),
                        entry.map(|e| Arc::clone(&e.item_id)),
                    )
                })
                .collect()
        };
        let mut hclients = Vec::with_capacity(n);
        let mut errors = Vec::with_capacity(n);
        for (i, (h_client, maybe_id)) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvalues 含 dwcount 个 VARIANT（上面已判非 null）；i < n。
                    let v = unsafe { &*pitemvalues.add(i) };
                    map_write_error(self.data_source.write(&item_id, v))
                }
                None => OPC_E_INVALIDHANDLE,
            };
            hclients.push(h_client);
            errors.push(hr);
        }
        self.finish_async_write(hclients, errors, dwtransactionid, pdwcancelid, pperrors);
        Ok(())
    }

    /// `Refresh2`：异步全量刷新（绕过 deadband）。
    ///
    /// 登记事务（`txns`，与 `Read` 共用表，key 是 client 的 `dwTransactionID`）后由后台
    /// worker 读全部 active item 并投递 `OnDataChange(trans_id, ...)`（无 active item 时也投递
    /// `count=0`）；返回的 cancel id 可被 `Cancel2` 取消。
    ///
    /// `dwSource`（CACHE/DEVICE）忽略：数据源无缓存之分。
    fn Refresh2(&self, _dwsource: tagOPCDATASOURCE, dwtransactionid: u32) -> Result<u32> {
        // 全推（绕过 deadband）：snapshot active → 交给 worker 读 + push。client 主动刷新要当前全量。
        let (h_group, frames) = {
            let inner = locked(&self.inner);
            // OPC DA 规范：非活动组 / 回调被 SetEnable(FALSE) 关闭时 Refresh2 返回 E_FAIL。
            if !inner.is_active() || !inner.is_enabled() {
                return Err(Error::from(E_FAIL));
            }
            inner.snapshot_active_for_publish()
        };
        let cancel_id = self.next_cancel_id.fetch_add(1, Ordering::Relaxed);
        // 即使没有 active item 也登记事务并起 worker：Refresh2 契约要求最终回调
        // OnDataChange（count=0），client 据此判定刷新完成；Cancel2 仍可抢占。
        locked(&self.txns).insert(dwtransactionid, (cancel_id, frames));
        async_refresh_worker(
            Arc::clone(&self.data_source),
            Arc::clone(&self.data_sinks),
            Arc::clone(&self.txns),
            Arc::clone(&self.inner),
            h_group,
            dwtransactionid,
            cancel_id,
        );
        Ok(cancel_id)
    }

    /// `Cancel2`：取消未完成 async 事务（`dwcancelid` 为 `Read`/`Refresh2` 返回的 CancelID）。
    ///
    /// 删除事务（worker 完成时不再回调）+ 调 `OnCancelComplete(dwcancelid, hGroup)`。
    /// 无匹配事务返 `E_INVALIDARG`（规范：未知 cancel id）。
    fn Cancel2(&self, dwcancelid: u32) -> Result<()> {
        // 单次锁内按 cancel_id 找并 remove（抢所有权）。remove 成功 = 抢到此事务（worker 不再
        // 回调 OnReadComplete，由我回调 OnCancelComplete）；未找到 = 已完成/不存在 → E_INVALIDARG。
        // 与 async_read_worker 的 remove 互斥（HashMap::remove 同 key 一个 Some），消除双重通知。
        let cancelled_tid: Option<u32> = {
            let mut t = locked(&self.txns);
            let tid_opt = t
                .iter()
                .find(|(_, (cid, _))| *cid == dwcancelid)
                .map(|(tid, _)| *tid);
            if let Some(tid) = tid_opt {
                t.remove(&tid);
            }
            tid_opt
        };
        // 写事务（数据已写、只待回调）同样按 cancel_id 抢所有权：抢到则不发 OnWriteComplete。
        let cancelled_write: Option<u32> = {
            let mut w = locked(&self.pending_writes);
            let tid_opt = w
                .iter()
                .find(|(_, p)| p.cancel_id == dwcancelid)
                .map(|(tid, _)| *tid);
            if let Some(tid) = tid_opt {
                w.remove(&tid);
            }
            tid_opt
        };
        let Some(tid) = cancelled_tid.or(cancelled_write) else {
            return Err(Error::from(E_INVALIDARG));
        };
        // 调 OnCancelComplete（GIT 取 sink；本线程可调）。
        let sinks = crate::objects::publisher::typed_sinks(&self.data_sinks);
        let h_group = locked(&self.inner).h_client_group;
        for sink in &sinks {
            // SAFETY: sink 是 GIT 取的 proxy（当前线程可调）；参数为标量。
            let _ = unsafe { sink.OnCancelComplete(dwcancelid, h_group) };
        }
        tracing::debug!(method = "Cancel2", cancel_id = dwcancelid, trans_id = tid);
        Ok(())
    }

    /// `SetEnable`：回调总开关。`FALSE` 期间暂停周期推送、异步读写回调；`Refresh2` 失败。
    fn SetEnable(&self, benable: BOOL) -> Result<()> {
        locked(&self.inner).enabled = benable.as_bool();
        tracing::debug!(method = "AsyncIO2::SetEnable", enable = benable.as_bool());
        Ok(())
    }

    fn GetEnable(&self) -> Result<BOOL> {
        Ok(BOOL::from(locked(&self.inner).is_enabled()))
    }
}

impl IOPCAsyncIO3_Impl for GroupObj_Impl {
    /// `ReadMaxAge`（DA 3.0）：异步读 + 每项最大年龄。
    ///
    /// 数据源无缓存（读取即生成当前值，age≈0 ≤ 任意 maxAge），语义与 `AsyncIO2::Read`
    /// 完全一致，故直接复用。
    fn ReadMaxAge(
        &self,
        dwcount: u32,
        phserver: *const u32,
        _pdwmaxage: *const u32,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        IOPCAsyncIO2_Impl::Read(
            self,
            dwcount,
            phserver,
            dwtransactionid,
            pdwcancelid,
            pperrors,
        )
    }

    /// `WriteVQT`（DA 3.0）：异步写 + 每项 quality/timestamp。
    ///
    /// 写同步完成后走与 `AsyncIO2::Write` 相同的回调投递路径（`finish_async_write`）。
    fn WriteVQT(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvqt: *const tagOPCITEMVQT,
        dwtransactionid: u32,
        pdwcancelid: *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pitemvqt, pperrors)?;
        require_in_ptr(dwcount, pdwcancelid, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(
            method = "AsyncIO3::WriteVQT",
            count = n,
            trans_id = dwtransactionid
        );
        if n == 0 {
            if !pdwcancelid.is_null() {
                // SAFETY: 调用方 out 指针（已判非 null）。
                unsafe { *pdwcancelid = 0 };
            }
            return Ok(());
        }
        let lookups: Vec<(u32, Option<Arc<str>>)> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 项；i < n。
                    let h = unsafe { *phserver.add(i) };
                    let entry = inner.items.get(&h);
                    (
                        entry.map_or(0, |e| e.h_client),
                        entry.map(|e| Arc::clone(&e.item_id)),
                    )
                })
                .collect()
        };
        let mut hclients = Vec::with_capacity(n);
        let mut errors = Vec::with_capacity(n);
        for (i, (h_client, maybe_id)) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvqt 含 dwcount 项（上面已判非 null）；i < n。
                    let vqt = unsafe { &*pitemvqt.add(i) };
                    let quality = vqt.bQualitySpecified.as_bool().then_some(vqt.wQuality);
                    let timestamp = vqt.bTimeStampSpecified.as_bool().then_some(vqt.ftTimeStamp);
                    self.data_source
                        .write_vqt(&item_id, &vqt.vDataValue, quality, timestamp)
                }
                None => OPC_E_INVALIDHANDLE,
            };
            hclients.push(h_client);
            errors.push(map_write_error(hr));
        }
        self.finish_async_write(hclients, errors, dwtransactionid, pdwcancelid, pperrors);
        Ok(())
    }

    /// `RefreshMaxAge`（DA 3.0）：带最大年龄的全量刷新；无缓存的数据源下等价 `Refresh2`。
    fn RefreshMaxAge(&self, _dwmaxage: u32, dwtransactionid: u32) -> Result<u32> {
        IOPCAsyncIO2_Impl::Refresh2(self, OPC_DS_DEVICE, dwtransactionid)
    }
}
