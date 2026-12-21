//! `GroupObj` 的同步 I/O 接口实现：`IOPCSyncIO`（Read / Write）、`IOPCSyncIO2`
//! （ReadMaxAge / WriteVQT）。

use super::{
    Arc, FILETIME, GroupObj_Impl, HRESULT, IOPCSyncIO_Impl, IOPCSyncIO2_Impl, OPC_QUALITY_BAD,
    Result, S_OK, VARIANT, locked, prealloc_errors, prealloc_item_states, prealloc_read_max_age,
    require_in_ptr, tagOPCDATASOURCE, tagOPCITEMSTATE, tagOPCITEMVQT,
};
use crate::objects::opc_error::{OPC_E_INVALIDHANDLE, map_write_error};

impl IOPCSyncIO_Impl for GroupObj_Impl {
    fn Read(
        &self,
        dwsource: tagOPCDATASOURCE,
        dwcount: u32,
        phserver: *const u32,
        ppitemvalues: *mut *mut tagOPCITEMSTATE,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // dwsource 忽略：SimDataSource 无 cache/device 之分，统一 read-time 现算
        //（等价 device 读）。真 cache 语义待 publisher 引擎（§10）维护缓存后区分。
        let n = prealloc_item_states(dwcount, phserver, ppitemvalues, pperrors)?;
        tracing::debug!(method = "SyncIO::Read", source = dwsource.0, count = n);
        // 锁内取每个 handle 对应的 (hClient, item_id)；未知 handle 记 None。
        // 短持锁：仅查表 clone，DataSource::read 在锁外执行（避免长持锁期间做 IO）。
        let lookups: Vec<(u32, Option<Arc<str>>)> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                    let h = unsafe { *phserver.add(i) };
                    let entry = inner.items.get(&h);
                    (
                        entry.map_or(0, |e| e.h_client),
                        entry.map(|e| e.item_id.clone()),
                    )
                })
                .collect()
        };
        for (i, (h_client, maybe_id)) in lookups.into_iter().enumerate() {
            // SAFETY: ppitemvalues / pperrors 各含 n 个槽（prealloc 的 CoTaskMemAlloc 分配，未初始化
            // 裸内存）；i < n。ptr::write 不读/不 drop 旧值——对未初始化内存安全。
            // tagOPCITEMSTATE 含 VARIANT（有 Drop）：`*ptr=val` 会先隐式 drop 旧值（垃圾）→
            // VariantClear 读垃圾 vt → 间歇 SEH access violation → COM 报 0x80010105。
            unsafe {
                match maybe_id {
                    Some(item_id) => {
                        let (v, q, ts) = self.data_source.read(&item_id);
                        std::ptr::write(
                            (*ppitemvalues).add(i),
                            tagOPCITEMSTATE {
                                hClient: h_client,
                                ftTimeStamp: ts,
                                wQuality: q,
                                wReserved: 0,
                                vDataValue: v,
                            },
                        );
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        // 未知 handle：空 ITEMSTATE（vDataValue=VT_EMPTY）+ OPC_E_INVALIDHANDLE。
                        std::ptr::write((*ppitemvalues).add(i), tagOPCITEMSTATE::default());
                        *(*pperrors).add(i) = OPC_E_INVALIDHANDLE;
                    }
                }
            }
        }
        Ok(())
    }

    fn Write(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvalues: *const VARIANT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SyncIO::Write", count = n);
        let lookups: Vec<Option<Arc<str>>> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32；i < n。
                    let h = unsafe { *phserver.add(i) };
                    inner.items.get(&h).map(|e| e.item_id.clone())
                })
                .collect()
        };
        for (i, maybe_id) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvalues 含 dwcount 个 VARIANT（调用方保证）；i < n。
                    let v = unsafe { &*pitemvalues.add(i) };
                    map_write_error(self.data_source.write(&item_id, v))
                }
                None => OPC_E_INVALIDHANDLE,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        Ok(())
    }
}

impl IOPCSyncIO2_Impl for GroupObj_Impl {
    /// 带最大年龄约束的同步读：返回 3 个并行数组（值 / 质量 / 时间戳）+ 逐项 `HRESULT`。
    ///
    /// `pdwMaxAge` 的语义是"缓存值超过该年龄才回设备读"。本 server 的数据源无缓存
    /// （每次 `read` 都是即时生成，age≈0 ≤ 任意 maxAge），故总是返回新读值——满足
    /// "返回值不旧于 maxAge" 的契约。
    fn ReadMaxAge(
        &self,
        dwcount: u32,
        phserver: *const u32,
        _pdwmaxage: *const u32,
        ppvvalues: *mut *mut VARIANT,
        ppwqualities: *mut *mut u16,
        ppfttimestamps: *mut *mut FILETIME,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_read_max_age(
            dwcount,
            phserver,
            ppvvalues,
            ppwqualities,
            ppfttimestamps,
            pperrors,
        )?;
        tracing::debug!(method = "SyncIO2::ReadMaxAge", count = n);
        // 锁内查表（短持锁），DataSource::read 在锁外（同 SyncIO::Read）。
        let lookups: Vec<Option<Arc<str>>> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32（调用方保证）；i < n。
                    let h = unsafe { *phserver.add(i) };
                    inner.items.get(&h).map(|e| Arc::clone(&e.item_id))
                })
                .collect()
        };
        for (i, maybe_id) in lookups.into_iter().enumerate() {
            // SAFETY: 4 个 out 数组各含 n 个槽（prealloc 分配的未初始化裸内存）；i < n。
            // VARIANT 含 Drop——必须 ptr::write，`*p = v` 会先 drop 未初始化旧值（VariantClear
            // 读垃圾 vt → 间歇 SEH，同 SyncIO::Read 的既有修复）。
            unsafe {
                match maybe_id {
                    Some(item_id) => {
                        let (v, q, ts) = self.data_source.read(&item_id);
                        std::ptr::write((*ppvvalues).add(i), v);
                        *(*ppwqualities).add(i) = q;
                        *(*ppfttimestamps).add(i) = ts;
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        // 未知 handle：空值 + BAD 质量 + 零时间戳 + OPC_E_INVALIDHANDLE。
                        std::ptr::write((*ppvvalues).add(i), VARIANT::default());
                        *(*ppwqualities).add(i) = OPC_QUALITY_BAD;
                        *(*ppfttimestamps).add(i) = FILETIME::default();
                        *(*pperrors).add(i) = OPC_E_INVALIDHANDLE;
                    }
                }
            }
        }
        Ok(())
    }

    /// 写值 + 可选 quality/timestamp（转发给 [`DataSource::write_vqt`]，默认退化为 `write`）。
    fn WriteVQT(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pitemvqt: *const tagOPCITEMVQT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pitemvqt, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SyncIO2::WriteVQT", count = n);
        let lookups: Vec<Option<Arc<str>>> = {
            let inner = locked(&self.inner);
            (0..n)
                .map(|i| {
                    // SAFETY: phserver 含 dwcount 个 u32；i < n。
                    let h = unsafe { *phserver.add(i) };
                    inner.items.get(&h).map(|e| Arc::clone(&e.item_id))
                })
                .collect()
        };
        for (i, maybe_id) in lookups.into_iter().enumerate() {
            let hr = match maybe_id {
                Some(item_id) => {
                    // SAFETY: pitemvqt 含 dwcount 个 tagOPCITEMVQT（上一段已判非 null）；i < n。
                    let vqt = unsafe { &*pitemvqt.add(i) };
                    let quality = vqt.bQualitySpecified.as_bool().then_some(vqt.wQuality);
                    let timestamp = vqt.bTimeStampSpecified.as_bool().then_some(vqt.ftTimeStamp);
                    self.data_source
                        .write_vqt(&item_id, &vqt.vDataValue, quality, timestamp)
                }
                None => OPC_E_INVALIDHANDLE,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = map_write_error(hr);
            }
        }
        Ok(())
    }
}
