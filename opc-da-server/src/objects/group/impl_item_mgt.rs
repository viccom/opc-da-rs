//! `GroupObj` 的 `IOPCItemMgt` 实现（AddItems / ValidateItems / RemoveItems /
//! SetActiveState / SetClientHandles / SetDatatypes / CreateEnumerator）。

use super::{
    Arc, BOOL, E_INVALIDARG, E_NOINTERFACE, E_POINTER, Error, GUID, GroupObj_Impl, HRESULT,
    IEnumOPCItemAttributes, IOPCItemMgt_Impl, IUnknown, Interface, ItemAttributesEnum,
    ItemAttributesSnapshot, ItemEntry, OPC_READABLE, OPC_WRITEABLE, Result, S_OK, locked,
    prealloc_errors, prealloc_item_results, pwstr_to_string, require_in_ptr, tagOPCITEMDEF,
    tagOPCITEMRESULT,
};
use crate::data_source::{DataSource, ItemMeta};
use crate::objects::opc_error::{
    OPC_E_BADTYPE, OPC_E_INVALIDHANDLE, OPC_E_UNKNOWNITEMID, OPC_E_UNKNOWNPATH,
};

/// 校验一个 `OPCITEMDEF`：item 存在 + access path/blob/requested data type 受支持。
///
/// 本 server 不支持 access path、blob 与数据类型转换——分别按规范/约定返回
/// `OPC_E_UNKNOWNPATH`、`E_INVALIDARG`、`OPC_E_BADTYPE`（不再静默忽略）。
fn validate_item_def(
    data_source: &dyn DataSource,
    def: &tagOPCITEMDEF,
) -> std::result::Result<ItemMeta, HRESULT> {
    let item_id = pwstr_to_string(def.szItemID);
    let Some(meta) = data_source.item_meta(&item_id) else {
        return Err(OPC_E_UNKNOWNITEMID);
    };
    if !pwstr_to_string(def.szAccessPath).is_empty() {
        return Err(OPC_E_UNKNOWNPATH);
    }
    if def.dwBlobSize != 0 || !def.pBlob.is_null() {
        return Err(E_INVALIDARG);
    }
    if def.vtRequestedDataType != 0 && def.vtRequestedDataType != meta.data_type.0 {
        return Err(OPC_E_BADTYPE);
    }
    Ok(meta)
}

impl IOPCItemMgt_Impl for GroupObj_Impl {
    fn AddItems(
        &self,
        dwcount: u32,
        pitemarray: *const tagOPCITEMDEF,
        ppaddresults: *mut *mut tagOPCITEMRESULT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_item_results(dwcount, pitemarray, ppaddresults, pperrors)?;
        tracing::debug!(method = "AddItems", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: pitemarray 含 dwcount 个 OPCITEMDEF（调用方保证）；i < n = dwcount。
            let def = unsafe { &*pitemarray.add(i) };
            let item_id = pwstr_to_string(def.szItemID);
            match validate_item_def(&*self.data_source, def) {
                Ok(meta) => {
                    tracing::debug!(method = "AddItems", item = %item_id, result = "ok");
                    let h_server = inner.alloc_handle();
                    inner.items.insert(
                        h_server,
                        ItemEntry {
                            item_id: Arc::from(item_id),
                            h_client: def.hClient,
                            active: def.bActive.as_bool(),
                            data_type: meta.data_type,
                            last_pushed: None,
                            deadband: None,
                            sampling_rate_ms: None,
                            last_eval: None,
                            buffer_enabled: true,
                        },
                    );
                    // SAFETY: ppaddresults 由 prealloc 的 CoTaskMemAlloc 分配（未初始化裸内存）；i < n。
                    // ptr::write 不读/不 drop 旧值——对未初始化内存安全（OPCITEMRESULT 当前无 Drop，
                    // 但统一 ptr::write 防未来加字段引入 Drop 类 UB）。
                    unsafe {
                        std::ptr::write(
                            (*ppaddresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: h_server,
                                vtCanonicalDataType: meta.data_type.0,
                                wReserved: 0,
                                dwAccessRights: if meta.writable {
                                    OPC_READABLE | OPC_WRITEABLE
                                } else {
                                    OPC_READABLE
                                },
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = S_OK;
                    }
                }
                Err(hr) => {
                    tracing::debug!(
                        method = "AddItems",
                        item = %item_id,
                        result = "invalid",
                        error = ?hr
                    );
                    // SAFETY: 同上；ptr::write 写零结果到未初始化槽 + per-item 错误。
                    unsafe {
                        std::ptr::write(
                            (*ppaddresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: 0,
                                vtCanonicalDataType: 0,
                                wReserved: 0,
                                dwAccessRights: 0,
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = hr;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }

    fn ValidateItems(
        &self,
        dwcount: u32,
        pitemarray: *const tagOPCITEMDEF,
        _bblobupdate: BOOL,
        ppvalidationresults: *mut *mut tagOPCITEMRESULT,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 与 AddItems 同结构，但不注册（不分配 hServer / 不写 inner）。
        let n = prealloc_item_results(dwcount, pitemarray, ppvalidationresults, pperrors)?;
        for i in 0..n {
            // SAFETY: pitemarray 含 dwcount 个 OPCITEMDEF；i < n。
            let def = unsafe { &*pitemarray.add(i) };
            let item_id = pwstr_to_string(def.szItemID);
            match validate_item_def(&*self.data_source, def) {
                Ok(meta) => {
                    // SAFETY: ppvalidationresults 由 prealloc 的 CoTaskMemAlloc 分配（未初始化裸内存）；
                    // i < n。ptr::write 不读/不 drop 旧值——对未初始化内存安全（OPCITEMRESULT 当前无
                    // Drop，但统一 ptr::write 防未来加字段引入 Drop 类 UB）。
                    unsafe {
                        std::ptr::write(
                            (*ppvalidationresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: 0,
                                vtCanonicalDataType: meta.data_type.0,
                                wReserved: 0,
                                dwAccessRights: if meta.writable {
                                    OPC_READABLE | OPC_WRITEABLE
                                } else {
                                    OPC_READABLE
                                },
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = S_OK;
                    }
                }
                Err(hr) => {
                    tracing::debug!(
                        method = "ValidateItems",
                        item = %item_id,
                        result = "invalid",
                        error = ?hr
                    );
                    // SAFETY: 同上；ptr::write 写零结果到未初始化槽 + per-item 错误。
                    unsafe {
                        std::ptr::write(
                            (*ppvalidationresults).add(i),
                            tagOPCITEMRESULT {
                                hServer: 0,
                                vtCanonicalDataType: 0,
                                wReserved: 0,
                                dwAccessRights: 0,
                                dwBlobSize: 0,
                                pBlob: core::ptr::null_mut(),
                            },
                        );
                        *(*pperrors).add(i) = hr;
                    }
                }
            }
        }
        Ok(())
    }

    fn RemoveItems(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 个 u32；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = if inner.items.remove(&h).is_some() {
                S_OK
            } else {
                OPC_E_INVALIDHANDLE
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    fn SetActiveState(
        &self,
        dwcount: u32,
        phserver: *const u32,
        bactive: BOOL,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let active = bactive.as_bool();
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 个 u32；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.active = active;
                    S_OK
                }
                None => OPC_E_INVALIDHANDLE,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    fn SetClientHandles(
        &self,
        dwcount: u32,
        phserver: *const u32,
        phclient: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / phclient 各含 dwcount 个 u32；i < n。
            let (h, c) = unsafe { (*phserver.add(i), *phclient.add(i)) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.h_client = c;
                    S_OK
                }
                None => OPC_E_INVALIDHANDLE,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `SetDatatypes`：按 item 把请求的数据类型改为指定值。
    ///
    /// 本 server 的数据源不做类型转换（`DataSource::read` 返回 canonical 类型），因此只在
    /// 「请求 0（VT_EMPTY，保持 canonical）」或「请求与 canonical 相同」时接受；需要转换
    /// 的类型逐项返回 `OPC_E_BADTYPE`，未知 handle 返回 `OPC_E_INVALIDHANDLE`。
    fn SetDatatypes(
        &self,
        dwcount: u32,
        phserver: *const u32,
        prequesteddatatypes: *const u16,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, prequesteddatatypes, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SetDatatypes", count = n);
        let inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / prequesteddatatypes 各含 dwcount 项（n>0 时已判非 null）；i < n。
            let (h, requested) = unsafe { (*phserver.add(i), *prequesteddatatypes.add(i)) };
            let hr = match inner.items.get(&h) {
                Some(entry) if requested == 0 || requested == entry.data_type.0 => S_OK,
                // 需要转换的类型：拒绝（数据源不做强制转换）。
                Some(_) => OPC_E_BADTYPE,
                None => OPC_E_INVALIDHANDLE,
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `CreateEnumerator`：返回本 group 内 item 的属性枚举器（`IEnumOPCItemAttributes`）。
    ///
    /// 只支持 `IID_IEnumOPCItemAttributes`（规范唯一合法 riid），其他返回 `E_NOINTERFACE`。
    fn CreateEnumerator(&self, riid: *const GUID) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        // SAFETY: riid 非空（上面校验）。
        let iid = unsafe { *riid };
        if iid != IEnumOPCItemAttributes::IID {
            tracing::debug!(method = "CreateEnumerator", riid = ?iid, "unsupported riid");
            return Err(Error::from(E_NOINTERFACE));
        }
        let snapshots: Vec<ItemAttributesSnapshot> = {
            let inner = locked(&self.inner);
            inner
                .items
                .iter()
                .map(|(h, e)| {
                    let writable = self
                        .data_source
                        .item_meta(&e.item_id)
                        .is_some_and(|m| m.writable);
                    ItemAttributesSnapshot {
                        item_id: e.item_id.to_string(),
                        h_client: e.h_client,
                        h_server: *h,
                        active: e.active,
                        access_rights: if writable {
                            OPC_READABLE | OPC_WRITEABLE
                        } else {
                            OPC_READABLE
                        },
                        data_type: e.data_type.0,
                    }
                })
                .collect()
        };
        tracing::debug!(method = "CreateEnumerator", count = snapshots.len());
        let iter: IEnumOPCItemAttributes = ItemAttributesEnum::new(snapshots).into();
        iter.cast()
    }
}
