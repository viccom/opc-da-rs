//! OPC DA 标准错误码（`opcerror.h`）与 server 侧映射。
//!
//! 汇总 server 各接口会返回的 OPC 专用 HRESULT，避免各模块自行硬编码/写错值；
//! 数值与 OPC Foundation `opcerror.h` 一致。

use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG};
use windows::core::HRESULT;

/// OPC DA 错误码统一构造（0xC004xxxx 失败码按负 i32 表示）。
#[allow(clippy::cast_possible_wrap)] // HRESULT 失败码按 COM 约定用负 i32
const fn opc_hr(code: u32) -> HRESULT {
    HRESULT(code as i32)
}

/// 句柄无效（`IOPCItemMgt` 等以 `hServer` 定位 item/group）。
pub const OPC_E_INVALIDHANDLE: HRESULT = opc_hr(0xC004_0001);
/// 请求的数据类型不受支持/无法转换。
pub const OPC_E_BADTYPE: HRESULT = opc_hr(0xC004_0004);
/// 访问权限不足（如写只读 item）。
pub const OPC_E_BADRIGHTS: HRESULT = opc_hr(0xC004_0006);
/// item id 语法合法但不在地址空间。
pub const OPC_E_UNKNOWNITEMID: HRESULT = opc_hr(0xC004_0007);
/// access path 不受支持/不存在。
pub const OPC_E_UNKNOWNPATH: HRESULT = opc_hr(0xC004_000A);
/// property id 非法/未知。
pub const OPC_E_INVALID_PID: HRESULT = opc_hr(0xC004_0203);
/// `IOPCBrowse` continuation point 非法/已失效。
pub const OPC_E_INVALIDCONTINUATIONPOINT: HRESULT = opc_hr(0xC004_0403);
/// 成功但对象仍在使用（`RemoveGroup` bForce=FALSE 且 group 仍有 item）。
pub const OPC_S_INUSE: HRESULT = HRESULT(0x0004_000F);

/// 把 `DataSource::write*` 的通用 COM 错误映射为 OPC 写错误码。
///
/// - `E_ACCESSDENIED`（只读/权限不足）→ [`OPC_E_BADRIGHTS`]；
/// - `E_INVALIDARG`（类型不符/值非法）→ [`OPC_E_BADTYPE`]；
/// - 其它错误原样透传（含 DataSource 直接返回的 OPC 专用错误）。
pub fn map_write_error(hr: HRESULT) -> HRESULT {
    if hr == E_ACCESSDENIED {
        OPC_E_BADRIGHTS
    } else if hr == E_INVALIDARG {
        OPC_E_BADTYPE
    } else {
        hr
    }
}
