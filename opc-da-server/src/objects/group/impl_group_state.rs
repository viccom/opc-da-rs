//! `GroupObj` 的组状态接口实现：`IOPCGroupStateMgt`（GetState / SetState / SetName /
//! CloneGroup）、`IOPCGroupStateMgt2`（SetKeepAlive / GetKeepAlive）、
//! `IOPCPublicGroupStateMgt`（GetState / MoveToPublic）。

use windows::Win32::System::Com::IConnectionPointContainer;

use super::{
    Arc, BOOL, ClonedGroupRegistration, ClonedItem, CoTaskMemAlloc, E_FAIL, E_INVALIDARG,
    E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, Error, GUID, GroupObj, GroupObj_Impl,
    IOPCGroupStateMgt_Impl, IOPCGroupStateMgt2_Impl, IOPCPublicGroupStateMgt_Impl, IUnknown,
    Interface, ItemEntry, MIN_UPDATE_RATE_MS, NEXT_CLONE_HANDLE, Ordering, PCWSTR, PWSTR, Result,
    S_OK, clamp_deadband_pct, locked, pwstr_to_string,
};

impl IOPCGroupStateMgt_Impl for GroupObj_Impl {
    fn GetState(
        &self,
        pupdaterate: *mut u32,
        pactive: *mut BOOL,
        ppname: *mut PWSTR,
        ptimebias: *mut i32,
        ppercentdeadband: *mut f32,
        plcid: *mut u32,
        phclientgroup: *mut u32,
        phservergroup: *mut u32,
    ) -> Result<()> {
        if pupdaterate.is_null()
            || pactive.is_null()
            || ppname.is_null()
            || ptimebias.is_null()
            || ppercentdeadband.is_null()
            || plcid.is_null()
            || phclientgroup.is_null()
            || phservergroup.is_null()
        {
            return Err(Error::from(E_POINTER));
        }
        // 锁内读出标量 + 构造 name wide（encode 后 Vec 独立，锁可释放）。
        let name_wide = {
            let inner = locked(&self.inner);
            // SAFETY: 8 个 out 指针非空（上面校验）；从锁内 state 读标量写入。
            unsafe {
                *pupdaterate = inner.update_rate;
                *pactive = BOOL::from(inner.active);
                *ptimebias = inner.time_bias;
                *ppercentdeadband = inner.percent_deadband;
                *plcid = inner.locale;
                *phclientgroup = inner.h_client_group;
                *phservergroup = inner.h_server_group;
            }
            inner
                .name
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        // name: CoTaskMemAlloc wide string（所有权交 client，client CoTaskMemFree）。
        // SAFETY: 分配 name_wide.len()*2 字节；失败返回 null。
        let name_ptr = unsafe { CoTaskMemAlloc(name_wide.len() * 2) }.cast::<u16>();
        if name_ptr.is_null() {
            return Err(Error::from(E_OUTOFMEMORY));
        }
        // SAFETY: name_ptr 刚分配足够空间；拷贝 name_wide（含 null 终止）。
        unsafe {
            std::ptr::copy_nonoverlapping(name_wide.as_ptr(), name_ptr, name_wide.len());
            *ppname = PWSTR(name_ptr);
        }
        Ok(())
    }

    fn SetState(
        &self,
        prequestedupdaterate: *const u32,
        previsedupdaterate: *mut u32,
        pactive: *const BOOL,
        ptimebias: *const i32,
        ppercentdeadband: *const f32,
        plcid: *const u32,
        phclientgroup: *const u32,
    ) -> Result<()> {
        // 各 in 指针 null = 不改该字段（OPC DA 语义）。as_ref() null → None。
        // 先校验 deadband（NaN 非法）再取锁/改字段：避免部分字段已更新后才报错。
        let deadband = match unsafe { ppercentdeadband.as_ref().copied() } {
            Some(pct) => Some(clamp_deadband_pct(pct).ok_or_else(|| Error::from(E_INVALIDARG))?),
            None => None,
        };
        let (revised, rate_changed) = {
            let mut inner = locked(&self.inner);
            let old_rate = inner.update_rate;
            // SAFETY: 6 个 in 指针由调用方提供（COM 契约：指向有效 T 或 null）。
            // as_ref null → None（不改字段）；非 null 读值赋字段。
            unsafe {
                if let Some(&rate) = prequestedupdaterate.as_ref() {
                    // 与 `AddGroup` 相同的下限修订（旧实现直接采纳 → 可设 1ms）。
                    inner.update_rate = rate.max(MIN_UPDATE_RATE_MS);
                }
                if let Some(&a) = pactive.as_ref() {
                    inner.active = a.as_bool();
                }
                if let Some(&tb) = ptimebias.as_ref() {
                    inner.time_bias = tb;
                }
                if let Some(pd) = deadband {
                    inner.percent_deadband = pd;
                }
                if let Some(&lc) = plcid.as_ref() {
                    inner.locale = lc;
                }
                if let Some(&hc) = phclientgroup.as_ref() {
                    inner.h_client_group = hc;
                }
                (inner.update_rate, inner.update_rate != old_rate)
            }
        };
        if rate_changed {
            // 只改字段不会移动调度桶——必须显式改注册，否则推送仍按旧周期（旧实现缺陷）。
            self.apply_update_rate(revised);
        }
        if !previsedupdaterate.is_null() {
            // SAFETY: previsedupdaterate 非空时为调用方 out 值。
            unsafe { *previsedupdaterate = revised };
        }
        Ok(())
    }

    /// `SetName`：改 group 名。
    ///
    /// 若新名字已被另一个 public group 占用 → `E_INVALIDARG`
    ///（保持 public 注册表"按名字唯一"的不变量；private group 改名也保守检查）。
    /// 改名后同步更新 public 注册表；`ServerObj` 按名字查找是实时读
    /// `GroupInner.name`，无需额外通知。
    fn SetName(&self, szname: &PCWSTR) -> Result<()> {
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        if crate::objects::public_groups::name_taken_by_other(self.sched_key, &name) {
            tracing::debug!(method = "SetName", name = %name, "public group 重名，拒绝改名");
            return Err(Error::from(E_INVALIDARG));
        }
        locked(&self.inner).name.clone_from(&name);
        crate::objects::public_groups::rename(self.sched_key, &name);
        Ok(())
    }

    /// `CloneGroup`：按本 group 的 state + items 复制出一个独立 group。
    ///
    /// 新 group 有自己的调度任务与推送 sink 表，item 的 `last_pushed` 一并复制（首次推送
    /// 行为与原 group 一致）。若本 group 由 `AddGroup` 创建（持有 server 注册回调），clone
    /// 也会登记到创建方 `ServerObj`：出现在 `GetStatus::dwGroupCount` / `GetGroupByName` /
    /// `CreateGroupEnumerator` 中，并可用 `IOPCServer::RemoveGroup` 删除。
    #[allow(clippy::too_many_lines)] // COM 生命周期：snapshot → 建 clone → attach → QI → 登记
    fn CloneGroup(&self, szname: &PCWSTR, riid: *const GUID) -> Result<IUnknown> {
        if riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        let name = pwstr_to_string(PWSTR(szname.as_ptr().cast_mut()));
        let registrar = self.clone_registrar.clone();
        // 快照源 group state + items（两次短锁，之间无外部调用）。
        let (active, rate, time_bias, deadband, locale, h_client, keep_alive, enabled) = {
            let inner = locked(&self.inner);
            (
                inner.active,
                inner.update_rate,
                inner.time_bias,
                inner.percent_deadband,
                inner.locale,
                inner.h_client_group,
                inner.keep_alive,
                inner.enabled,
            )
        };
        let items: Vec<ClonedItem> = {
            let inner = locked(&self.inner);
            inner
                .items
                .values()
                .map(|e| ClonedItem {
                    item_id: Arc::clone(&e.item_id),
                    h_client: e.h_client,
                    active: e.active,
                    data_type: e.data_type,
                    last_pushed: e.last_pushed,
                    deadband: e.deadband,
                    sampling_rate_ms: e.sampling_rate_ms,
                    last_eval: e.last_eval,
                    buffer_enabled: e.buffer_enabled,
                })
                .collect()
        };
        let h_server = NEXT_CLONE_HANDLE.fetch_add(1, Ordering::Relaxed);
        let mut cloned = GroupObj::new(
            Arc::clone(&self.data_source),
            name.clone(),
            active,
            rate,
            time_bias,
            deadband,
            locale,
            h_client,
            h_server,
        );
        if let Some(reg) = registrar.as_ref() {
            cloned.set_clone_registrar(Arc::clone(reg));
        }
        {
            let mut inner = locked(&cloned.inner);
            inner.keep_alive = keep_alive;
            inner.enabled = enabled;
            for item in items {
                let h = inner.alloc_handle();
                inner.items.insert(
                    h,
                    ItemEntry {
                        item_id: item.item_id,
                        h_client: item.h_client,
                        active: item.active,
                        data_type: item.data_type,
                        last_pushed: item.last_pushed,
                        deadband: item.deadband,
                        sampling_rate_ms: item.sampling_rate_ms,
                        last_eval: item.last_eval,
                        buffer_enabled: item.buffer_enabled,
                    },
                );
            }
        }
        tracing::debug!(
            method = "CloneGroup",
            name = %name,
            h_server_group = h_server,
            item_count = locked(&cloned.inner).items.len()
        );
        let cloned_handle = cloned.data_cp_container_handle();
        let cloned_sched_key = cloned.sched_key();
        let cloned_inner = cloned.inner_arc();
        let unknown: IUnknown = cloned.into();
        // clone 已转为 COM 对象：回填 data_cp 的 container 弱引用。
        if let Ok(container) = unknown.cast::<IConnectionPointContainer>() {
            cloned_handle.attach(&container);
        }
        let mut raw: *mut core::ffi::c_void = core::ptr::null_mut();
        // SAFETY: riid 非空（上面校验）；query 成功填 raw + AddRef。
        let hr = unsafe { unknown.query(riid, &raw mut raw) };
        if hr != S_OK || raw.is_null() {
            return Err(Error::from(E_NOINTERFACE));
        }
        // QI 成功后才登记 clone（失败则 server 不应看到半成品 group）。
        if let Some(reg) = registrar {
            reg(ClonedGroupRegistration {
                name,
                h_server_group: h_server,
                sched_key: cloned_sched_key,
                inner: cloned_inner,
                unk: unknown,
            });
        }
        // SAFETY: query 成功返回 AddRef 过的接口指针。
        Ok(unsafe { IUnknown::from_raw(raw) })
    }
}

impl IOPCGroupStateMgt2_Impl for GroupObj_Impl {
    /// 设 keep-alive 间隔（ms，0 = 禁用），返回 server 采纳值。
    ///
    /// 本 server 直接采纳请求值（不做最小值修正）。间隔生效后，若某周期内没有变化帧，
    /// 调度器会补发一次 `dwcount=0` 的 `OnDataChange`，让 client 能据此判定链路存活
    /// （见 `scheduler::push_one`）。
    fn SetKeepAlive(&self, dwkeepalivetime: u32) -> Result<u32> {
        locked(&self.inner).keep_alive = dwkeepalivetime;
        tracing::debug!(
            method = "GroupStateMgt2::SetKeepAlive",
            keep_alive_ms = dwkeepalivetime
        );
        Ok(dwkeepalivetime)
    }

    fn GetKeepAlive(&self) -> Result<u32> {
        Ok(locked(&self.inner).keep_alive_ms())
    }
}

impl IOPCPublicGroupStateMgt_Impl for GroupObj_Impl {
    /// `GetState`：本 group 是否已转为 public。
    fn GetState(&self) -> Result<BOOL> {
        Ok(BOOL::from(crate::objects::public_groups::is_public(
            self.sched_key,
        )))
    }

    /// `MoveToPublic`：把本 group 标记为 public，供其他 client 经
    /// `IOPCServerPublicGroups::GetPublicGroupByName` 按名字获取。
    ///
    /// 返回 `E_FAIL` 的情况：group 未经 `IOPCServer::AddGroup` 创建（例如
    /// `CloneGroup` 的产物——它不登记到 public 注册表）。
    fn MoveToPublic(&self) -> Result<()> {
        if crate::objects::public_groups::make_public(self.sched_key) {
            tracing::debug!(method = "MoveToPublic", sched_key = self.sched_key);
            Ok(())
        } else {
            tracing::warn!(
                method = "MoveToPublic",
                sched_key = self.sched_key,
                "group not registered (CloneGroup product?)"
            );
            Err(Error::from(E_FAIL))
        }
    }
}
