//! `GroupObj` 的 `IConnectionPointContainer` 实现（FindConnectionPoint /
//! EnumConnectionPoints，连接点是 `IOPCDataCallback`）。

use super::{
    ConnectionPointEnum, E_NOINTERFACE, E_POINTER, Error, GUID, GroupObj_Impl, IConnectionPoint,
    IConnectionPointContainer_Impl, IEnumConnectionPoints, IOPCDataCallback, Interface, Result,
};

impl IConnectionPointContainer_Impl for GroupObj_Impl {
    /// `EnumConnectionPoints`：本 group 只有一个连接点（`IOPCDataCallback`）。
    fn EnumConnectionPoints(&self) -> Result<IEnumConnectionPoints> {
        Ok(ConnectionPointEnum::new(vec![self.data_cp.clone()]).into())
    }

    fn FindConnectionPoint(&self, riid: *const GUID) -> Result<IConnectionPoint> {
        if riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        // SAFETY: riid 非空（上面校验）；调用方提供的有效 GUID。
        let iid = unsafe { *riid };
        if iid == <IOPCDataCallback as Interface>::IID {
            // data_cp 是 IConnectionPoint 接口；clone = AddRef，返回独立指针指向同一
            // ConnectionPoint 对象，所有权交 client（client Unadvise/Release 时减 ref）。
            Ok(self.data_cp.clone())
        } else {
            Err(Error::from(E_NOINTERFACE))
        }
    }
}
