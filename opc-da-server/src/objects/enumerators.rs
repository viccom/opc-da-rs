//! 轻量 COM 枚举器：`IEnumConnectionPoints` + `IEnumOPCItemAttributes`。
//!
//! 两者都采用「先快照、再按下标游标返回」的模式：构造时把内容拷进 `Vec`，`Next` 时按
//! `Mutex<usize>` 游标取，`Reset` 归零，`Clone` 复制游标位置（COM 枚举器契约）。
//!
//! 内存所有权：`Next` 返回的数组与其中的宽串都由 `CoTaskMemAlloc` 分配，所有权交 client
//! （client 负责 `CoTaskMemFree`）。每次 `Next` 重新分配字符串，不在多次调用间复用。

use std::mem::size_of;
use std::ptr::copy_nonoverlapping;
use std::sync::Mutex;

use windows::Win32::Foundation::{E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, IConnectionPoint, IEnumConnectionPoints, IEnumConnectionPoints_Impl,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BOOL, HRESULT, PWSTR, Result, implement};

use opc_da_client::bindings::da::{
    IEnumOPCItemAttributes, IEnumOPCItemAttributes_Impl, OPC_NOENUM, tagOPCITEMATTRIBUTES,
};

fn locked<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ── IEnumConnectionPoints ───────────────────────────────────────────────────

/// `IEnumConnectionPoints` 实现（本 server 每个对象最多 1 个连接点，但按通用枚举器写）。
#[implement(IEnumConnectionPoints)]
pub struct ConnectionPointEnum {
    points: Vec<IConnectionPoint>,
    index: Mutex<usize>,
}

impl ConnectionPointEnum {
    /// 用连接点快照构造枚举器（`IConnectionPoint` clone = AddRef）。
    pub fn new(points: Vec<IConnectionPoint>) -> Self {
        Self {
            points,
            index: Mutex::new(0),
        }
    }
}

impl IEnumConnectionPoints_Impl for ConnectionPointEnum_Impl {
    fn Next(
        &self,
        cconnections: u32,
        ppcp: *mut Option<IConnectionPoint>,
        pcfetched: *mut u32,
    ) -> HRESULT {
        if ppcp.is_null() {
            if !pcfetched.is_null() {
                // SAFETY: 调用方 out 指针（非 null）。
                unsafe { *pcfetched = 0 };
            }
            return E_POINTER;
        }
        let mut cursor = locked(&self.index);
        let start = *cursor;
        let remaining = self.points.len().saturating_sub(start);
        let n = (cconnections as usize).min(remaining);
        // SAFETY: ppcp 指向 cconnections 个 Option<IConnectionPoint> 槽（调用方按 COM 契约保证）；
        // 只写前 n 个（n <= cconnections）。ptr::write 不读旧值。
        unsafe {
            for i in 0..n {
                std::ptr::write(ppcp.add(i), Some(self.points[start + i].clone()));
            }
            if !pcfetched.is_null() {
                *pcfetched = u32::try_from(n).unwrap_or(u32::MAX);
            }
        }
        *cursor = start + n;
        let pulled_all = n == cconnections as usize;
        drop(cursor);
        if pulled_all { S_OK } else { S_FALSE }
    }

    fn Skip(&self, cconnections: u32) -> Result<()> {
        let mut cursor = locked(&self.index);
        let remaining = self.points.len().saturating_sub(*cursor);
        let n = (cconnections as usize).min(remaining);
        *cursor += n;
        let skipped_all = n == cconnections as usize;
        drop(cursor);
        if skipped_all {
            Ok(())
        } else {
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> Result<()> {
        *locked(&self.index) = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumConnectionPoints> {
        let position = *locked(&self.index);
        Ok(ConnectionPointEnum {
            points: self.points.clone(),
            index: Mutex::new(position),
        }
        .into())
    }
}

// ── IEnumOPCItemAttributes ──────────────────────────────────────────────────

/// 一条 item 属性快照（字符串在外层 `Vec` 里，`Next` 时再分配宽串）。
#[derive(Clone)]
pub struct ItemAttributesSnapshot {
    /// item 全路径 id。
    pub item_id: String,
    /// client 句柄（`AddItems` 时传入）。
    pub h_client: u32,
    /// server 句柄。
    pub h_server: u32,
    /// item 是否 active。
    pub active: bool,
    /// 访问权限位（`OPC_READABLE` / `OPC_WRITEABLE`）。
    pub access_rights: u32,
    /// canonical 数据类型（`VT_*`）。
    pub data_type: u16,
}

/// `IEnumOPCItemAttributes` 实现（`IOPCItemMgt::CreateEnumerator` 返回）。
#[implement(IEnumOPCItemAttributes)]
pub struct ItemAttributesEnum {
    items: Vec<ItemAttributesSnapshot>,
    index: Mutex<usize>,
}

impl ItemAttributesEnum {
    /// 用 item 属性快照构造枚举器。
    pub fn new(items: Vec<ItemAttributesSnapshot>) -> Self {
        Self {
            items,
            index: Mutex::new(0),
        }
    }
}

/// 分配一个 0 结尾宽串（`CoTaskMemAlloc`，所有权交 client）；失败返回 null。
fn alloc_wide(s: &str) -> PWSTR {
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: CoTaskMemAlloc wide.len()*2 字节；失败返回 null。
    let ptr = unsafe { CoTaskMemAlloc(wide.len() * 2) }.cast::<u16>();
    if ptr.is_null() {
        return PWSTR::null();
    }
    // SAFETY: ptr 刚分配足够空间；拷贝含 null 终止符的宽串。
    unsafe { copy_nonoverlapping(wide.as_ptr(), ptr, wide.len()) };
    PWSTR(ptr)
}

impl IEnumOPCItemAttributes_Impl for ItemAttributesEnum_Impl {
    // 游标 guard 的作用域已经是「取 start/n + 推进游标」——clippy 仍建议显式 drop，
    // 但那样反而需要额外一次锁；此处保持最小作用域并 allow。
    #[allow(clippy::significant_drop_tightening)]
    fn Next(
        &self,
        celt: u32,
        ppitemarray: *mut *mut tagOPCITEMATTRIBUTES,
        pceltfetched: *mut u32,
    ) -> Result<()> {
        if !ppitemarray.is_null() {
            // SAFETY: 调用方 out 指针。
            unsafe { *ppitemarray = std::ptr::null_mut() };
        }
        if !pceltfetched.is_null() {
            // SAFETY: 同上。
            unsafe { *pceltfetched = 0 };
        }
        if ppitemarray.is_null() || pceltfetched.is_null() {
            return Err(E_POINTER.into());
        }
        // 先推进游标再释放锁（分配/拷贝期间不持锁）。
        let (start, n) = {
            let mut cursor = locked(&self.index);
            let start = *cursor;
            let remaining = self.items.len().saturating_sub(start);
            let n = (celt as usize).min(remaining);
            *cursor = start + n;
            (start, n)
        };
        if n == 0 {
            // 未取到任何元素：celt==0 视为成功，否则按枚举器约定返回 S_FALSE。
            return if celt == 0 {
                Ok(())
            } else {
                Err(S_FALSE.into())
            };
        }
        // SAFETY: CoTaskMemAlloc size_of*n，所有权交 client。
        let arr = unsafe {
            CoTaskMemAlloc(
                size_of::<tagOPCITEMATTRIBUTES>()
                    .checked_mul(n)
                    .ok_or(E_OUTOFMEMORY)?,
            )
        }
        .cast::<tagOPCITEMATTRIBUTES>();
        if arr.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        for i in 0..n {
            let snap = &self.items[start + i];
            let item_id = alloc_wide(&snap.item_id);
            if item_id.is_null() {
                // 宽串分配失败：回滚已写入元素（释放其 szItemID）与数组。
                // SAFETY: 前 i 个元素已完整写入；数组由本函数分配。
                unsafe {
                    for k in 0..i {
                        let prev = &*arr.add(k);
                        windows::Win32::System::Com::CoTaskMemFree(Some(prev.szItemID.0.cast()));
                    }
                    windows::Win32::System::Com::CoTaskMemFree(Some(arr.cast()));
                }
                return Err(E_OUTOFMEMORY.into());
            }
            // SAFETY: arr 含 n 个未初始化槽（未初始化裸内存）；i < n。
            // tagOPCITEMATTRIBUTES 含 VARIANT（Drop）→ 必须 ptr::write（`*p = v` 会 drop 未初始化旧值）。
            unsafe {
                std::ptr::write(
                    arr.add(i),
                    tagOPCITEMATTRIBUTES {
                        szAccessPath: PWSTR::null(),
                        szItemID: item_id,
                        bActive: BOOL::from(snap.active),
                        hClient: snap.h_client,
                        hServer: snap.h_server,
                        dwAccessRights: snap.access_rights,
                        dwBlobSize: 0,
                        pBlob: std::ptr::null_mut(),
                        // 本 server 不做类型转换：requested == canonical。
                        vtRequestedDataType: snap.data_type,
                        vtCanonicalDataType: snap.data_type,
                        // EU 信息未建模（EU 通过 IOPCItemProperties 暴露）。
                        dwEUType: OPC_NOENUM,
                        vEUInfo: VARIANT::default(),
                    },
                );
            }
        }
        // SAFETY: ppitemarray / pceltfetched 非空（上面校验）；数组所有权交 client。
        unsafe {
            *ppitemarray = arr;
            *pceltfetched = u32::try_from(n).unwrap_or(u32::MAX);
        }
        // 取满 celt → S_OK；不足（到尾）→ S_FALSE（COM 枚举器约定）。
        if n == celt as usize {
            Ok(())
        } else {
            Err(S_FALSE.into())
        }
    }

    fn Skip(&self, celt: u32) -> Result<()> {
        let mut cursor = locked(&self.index);
        let remaining = self.items.len().saturating_sub(*cursor);
        let n = (celt as usize).min(remaining);
        *cursor += n;
        let skipped_all = n == celt as usize;
        drop(cursor);
        if skipped_all {
            Ok(())
        } else {
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> Result<()> {
        *locked(&self.index) = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumOPCItemAttributes> {
        let position = *locked(&self.index);
        Ok(ItemAttributesEnum {
            items: self.items.clone(),
            index: Mutex::new(position),
        }
        .into())
    }
}
