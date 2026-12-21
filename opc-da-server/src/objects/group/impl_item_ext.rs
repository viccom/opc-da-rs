//! `GroupObj` 的 per-item 扩展接口实现：`IOPCItemDeadbandMgt`（per-item deadband）、
//! `IOPCItemSamplingMgt`（per-item 采样率 + 缓冲开关）。

use super::{
    BOOL, CoTaskMemAlloc, CoTaskMemFree, E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, Error,
    GroupObj_Impl, HRESULT, IOPCItemDeadbandMgt_Impl, IOPCItemSamplingMgt_Impl, Result, S_OK,
    locked, prealloc_errors, require_in_ptr, size_of,
};
use crate::objects::opc_error::OPC_E_INVALIDHANDLE;

impl IOPCItemDeadbandMgt_Impl for GroupObj_Impl {
    /// `SetItemDeadband`：设置 per-item deadband 百分比（覆盖 group 级 `percent_deadband`）。
    ///
    /// 百分比钳到 `[0, 100]`（规范外的值按端点处理）；NaN 返回 `E_INVALIDARG`；未知
    /// handle 返回 `OPC_E_INVALIDHANDLE`。生效点是调度器的推送过滤（见 `scheduler::push_one`）。
    fn SetItemDeadband(
        &self,
        dwcount: u32,
        phserver: *const u32,
        ppercentdeadband: *const f32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, ppercentdeadband, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SetItemDeadband", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / ppercentdeadband 各含 dwcount 项（n>0 时已判非 null）；i < n。
            let (h, pct) = unsafe { (*phserver.add(i), *ppercentdeadband.add(i)) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    // NaN 不是合法百分比（clamp 对 NaN 仍返回 NaN）→ 逐项拒绝。
                    if pct.is_nan() {
                        E_INVALIDARG
                    } else {
                        entry.deadband = Some(pct.clamp(0.0, 100.0));
                        S_OK
                    }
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

    /// `GetItemDeadband`：读 per-item deadband；未单独设置时返回 group 级百分比。
    fn GetItemDeadband(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pppercentdeadband: *mut *mut f32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        // 失败/空操作路径也写 null out，防 client 读未初始化指针。
        if dwcount == 0 {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !pppercentdeadband.is_null() {
                    *pppercentdeadband = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
            return Ok(());
        }
        if phserver.is_null() || pppercentdeadband.is_null() || pperrors.is_null() {
            // SAFETY: 同上（仅写非 null 的那些）。
            unsafe {
                if !pppercentdeadband.is_null() {
                    *pppercentdeadband = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分（CoTaskMemFree 容忍 null）。
        unsafe {
            let pct_ptr =
                CoTaskMemAlloc(size_of::<f32>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<f32>();
            let err_ptr = CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                .cast::<HRESULT>();
            if pct_ptr.is_null() || err_ptr.is_null() {
                CoTaskMemFree(Some(pct_ptr.cast()));
                CoTaskMemFree(Some(err_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *pppercentdeadband = pct_ptr;
            *pperrors = err_ptr;
        }
        let inner = locked(&self.inner);
        let group_pct = inner.percent_deadband;
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；out 数组各 n 个槽；i < n。
            let h = unsafe { *phserver.add(i) };
            // SAFETY: 同上。
            unsafe {
                match inner.items.get(&h) {
                    Some(entry) => {
                        *(*pppercentdeadband).add(i) = entry.deadband.unwrap_or(group_pct);
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        *(*pppercentdeadband).add(i) = group_pct;
                        *(*pperrors).add(i) = OPC_E_INVALIDHANDLE;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }

    /// `ClearItemDeadband`：撤销 per-item deadband，回落 group 级百分比。
    fn ClearItemDeadband(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "ClearItemDeadband", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.deadband = None;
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
}

impl IOPCItemSamplingMgt_Impl for GroupObj_Impl {
    /// `SetItemSamplingRate`：设置 per-item 采样率（ms），返回 server 采纳值（逐项数组）。
    ///
    /// `0` 表示"沿用 group 的 update_rate"（存为 `None`）。非 0 请求会钳到不低于 group
    /// update_rate（调度器最快只能按 group tick 评估）；未知 handle 返回 `OPC_E_INVALIDHANDLE`。
    fn SetItemSamplingRate(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pdwrequestedsamplingrate: *const u32,
        ppdwrevisedsamplingrate: *mut *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let null_out = || {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !ppdwrevisedsamplingrate.is_null() {
                    *ppdwrevisedsamplingrate = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
        };
        if dwcount == 0 {
            null_out();
            return Ok(());
        }
        if phserver.is_null()
            || pdwrequestedsamplingrate.is_null()
            || ppdwrevisedsamplingrate.is_null()
            || pperrors.is_null()
        {
            null_out();
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分。
        unsafe {
            let revised_ptr =
                CoTaskMemAlloc(size_of::<u32>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<u32>();
            let errors_ptr =
                CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                    .cast::<HRESULT>();
            if revised_ptr.is_null() || errors_ptr.is_null() {
                CoTaskMemFree(Some(revised_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *ppdwrevisedsamplingrate = revised_ptr;
            *pperrors = errors_ptr;
        }
        tracing::debug!(method = "SetItemSamplingRate", count = n);
        let mut inner = locked(&self.inner);
        let group_rate = inner.update_rate_ms().max(1);
        for i in 0..n {
            // SAFETY: phserver / pdwrequestedsamplingrate 各含 dwcount 项；out 数组各 n 槽；i < n。
            let (h, requested) = unsafe { (*phserver.add(i), *pdwrequestedsamplingrate.add(i)) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    // 服务器实际能力受 group tick 约束：请求快于 group 周期时修订为 group 周期。
                    let revised = if requested == 0 {
                        0
                    } else {
                        requested.max(group_rate)
                    };
                    entry.sampling_rate_ms = (revised != 0).then_some(revised);
                    // SAFETY: out 数组含 n 槽；i < n。
                    unsafe {
                        *(*ppdwrevisedsamplingrate).add(i) = revised;
                    }
                    S_OK
                }
                None => {
                    // SAFETY: 同上。
                    unsafe {
                        *(*ppdwrevisedsamplingrate).add(i) = 0;
                    }
                    OPC_E_INVALIDHANDLE
                }
            };
            // SAFETY: pperrors 含 n 个槽；i < n。
            unsafe {
                *(*pperrors).add(i) = hr;
            }
        }
        drop(inner);
        Ok(())
    }

    /// `GetItemSamplingRate`：读 per-item 采样率；未单独设置时返回 0（= 沿用 group 周期）。
    fn GetItemSamplingRate(
        &self,
        dwcount: u32,
        phserver: *const u32,
        ppdwsamplingrate: *mut *mut u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let null_out = || {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !ppdwsamplingrate.is_null() {
                    *ppdwsamplingrate = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
        };
        if dwcount == 0 {
            null_out();
            return Ok(());
        }
        if phserver.is_null() || ppdwsamplingrate.is_null() || pperrors.is_null() {
            null_out();
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分。
        unsafe {
            let rates_ptr =
                CoTaskMemAlloc(size_of::<u32>().checked_mul(n).ok_or(E_OUTOFMEMORY)?).cast::<u32>();
            let errors_ptr =
                CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                    .cast::<HRESULT>();
            if rates_ptr.is_null() || errors_ptr.is_null() {
                CoTaskMemFree(Some(rates_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *ppdwsamplingrate = rates_ptr;
            *pperrors = errors_ptr;
        }
        let inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；out 数组各 n 槽；i < n。
            let h = unsafe { *phserver.add(i) };
            // SAFETY: 同上。
            unsafe {
                match inner.items.get(&h) {
                    Some(entry) => {
                        *(*ppdwsamplingrate).add(i) = entry.sampling_rate_ms.unwrap_or(0);
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        *(*ppdwsamplingrate).add(i) = 0;
                        *(*pperrors).add(i) = OPC_E_INVALIDHANDLE;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }

    /// `ClearItemSamplingRate`：撤销 per-item 采样率，回落到 group 周期。
    fn ClearItemSamplingRate(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "ClearItemSamplingRate", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；i < n。
            let h = unsafe { *phserver.add(i) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.sampling_rate_ms = None;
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

    /// `SetItemBufferEnable`：保存 per-item 缓冲开关。
    ///
    /// 本 server 没有独立的 item 缓冲（每次读取即取当前值），该开关只做如实保存/回读，
    /// 不影响推送行为。
    fn SetItemBufferEnable(
        &self,
        dwcount: u32,
        phserver: *const u32,
        pbenable: *const BOOL,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        require_in_ptr(dwcount, pbenable, pperrors)?;
        let n = prealloc_errors(dwcount, phserver, pperrors)?;
        tracing::debug!(method = "SetItemBufferEnable", count = n);
        let mut inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver / pbenable 各含 dwcount 项；i < n。
            let (h, enable) = unsafe { (*phserver.add(i), (*pbenable.add(i)).as_bool()) };
            let hr = match inner.items.get_mut(&h) {
                Some(entry) => {
                    entry.buffer_enabled = enable;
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

    /// `GetItemBufferEnable`：回读 per-item 缓冲开关。
    fn GetItemBufferEnable(
        &self,
        dwcount: u32,
        phserver: *const u32,
        ppbenable: *mut *mut BOOL,
        pperrors: *mut *mut HRESULT,
    ) -> Result<()> {
        let null_out = || {
            // SAFETY: 调用方 out 指针（可能 null）。
            unsafe {
                if !ppbenable.is_null() {
                    *ppbenable = core::ptr::null_mut();
                }
                if !pperrors.is_null() {
                    *pperrors = core::ptr::null_mut();
                }
            }
        };
        if dwcount == 0 {
            null_out();
            return Ok(());
        }
        if phserver.is_null() || ppbenable.is_null() || pperrors.is_null() {
            null_out();
            return Err(Error::from(E_POINTER));
        }
        let n = dwcount as usize;
        // SAFETY: 两段 checked_mul 分配；任一失败释放已分配部分。
        unsafe {
            let flags_ptr = CoTaskMemAlloc(size_of::<BOOL>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                .cast::<BOOL>();
            let errors_ptr =
                CoTaskMemAlloc(size_of::<HRESULT>().checked_mul(n).ok_or(E_OUTOFMEMORY)?)
                    .cast::<HRESULT>();
            if flags_ptr.is_null() || errors_ptr.is_null() {
                CoTaskMemFree(Some(flags_ptr.cast()));
                CoTaskMemFree(Some(errors_ptr.cast()));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            *ppbenable = flags_ptr;
            *pperrors = errors_ptr;
        }
        let inner = locked(&self.inner);
        for i in 0..n {
            // SAFETY: phserver 含 dwcount 项；out 数组各 n 槽；i < n。
            let h = unsafe { *phserver.add(i) };
            // SAFETY: 同上。
            unsafe {
                match inner.items.get(&h) {
                    Some(entry) => {
                        *(*ppbenable).add(i) = BOOL::from(entry.buffer_enabled);
                        *(*pperrors).add(i) = S_OK;
                    }
                    None => {
                        *(*ppbenable).add(i) = BOOL::from(false);
                        *(*pperrors).add(i) = OPC_E_INVALIDHANDLE;
                    }
                }
            }
        }
        drop(inner);
        Ok(())
    }
}
