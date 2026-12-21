//! `group` 模块的单元测试（原 `group.rs` 内 `mod tests`，原样搬出）。

use super::*;
use crate::data_source::{OPC_QUALITY_GOOD, SimDataSource};
use crate::objects::opc_error::{
    OPC_E_BADRIGHTS, OPC_E_BADTYPE, OPC_E_INVALIDHANDLE, OPC_E_UNKNOWNITEMID, OPC_E_UNKNOWNPATH,
};
use opc_da_client::bindings::comn::IOPCShutdown;
use opc_da_client::bindings::da::{
    IOPCAsyncIO2, IOPCDataCallback, IOPCDataCallback_Impl, IOPCItemMgt, IOPCSyncIO, OPC_DS_DEVICE,
};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};

/// 测试线程入 MTA（`Advise` 经 GIT 注册 sink 需 COM 初始化；幂等）。
fn init_mta() {
    // SAFETY: CoIncrementMTAUsage 幂等（多次调用累加计数，无害）。
    unsafe { CoIncrementMTAUsage() }.expect("CoIncrementMTAUsage");
}
use windows::Win32::System::Variant::{VARIANT, VT_I4, VT_R8};
use windows::core::{IUnknown, Interface};

/// 构造测试用 `OPCITEMDEF`（`szItemID` 借用 `wide` 的内存，`wide` 须在 AddItems 期间存活）。
fn make_def(wide: &[u16], h_client: u32, active: bool) -> tagOPCITEMDEF {
    tagOPCITEMDEF {
        szAccessPath: PWSTR(core::ptr::null_mut()),
        szItemID: PWSTR(wide.as_ptr().cast_mut()),
        bActive: BOOL::from(active),
        hClient: h_client,
        dwBlobSize: 0,
        pBlob: core::ptr::null_mut(),
        vtRequestedDataType: 0, // 0 = 让 server 决定 canonical 类型
        wReserved: 0,
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn new_group() -> IOPCItemMgt {
    let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
    GroupObj::new(ds, String::new(), true, 1000, 0, 0.0, 0, 0, 0).into()
}

/// AddItems 核心：有效 item 注册成功，返回非 0 hServer + canonical 类型 + S_OK。
#[test]
fn add_items_valid_returns_handle() {
    let g = new_group();
    let id = wide("Random.Int4");
    let defs = [make_def(&id, 100, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 是同进程 implement 对象；defs/results/errors 指针有效。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems");
    }
    // SAFETY: AddItems 成功写入 results[0] / errors[0]。
    unsafe {
        let r = &*results;
        assert_ne!(r.hServer, 0, "有效 item 应得非 0 hServer");
        assert_eq!(
            r.vtCanonicalDataType, VT_I4.0,
            "Random.Int4 canonical=VT_I4"
        );
        assert_eq!(*errors, S_OK);
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));
    }
}

/// AddItems/ValidateItems：requested data type 需转换、access path、blob 均显式拒绝。
#[test]
fn add_items_rejects_unsupported_def_fields() {
    let g = new_group();
    let id = wide("Random.Int4");
    let path = wide("some.path");
    let mut bad_type = make_def(&id, 1, true);
    bad_type.vtRequestedDataType = VT_R8.0;
    let mut bad_path = make_def(&id, 2, true);
    bad_path.szAccessPath = PWSTR(path.as_ptr().cast_mut());
    let mut bad_blob = make_def(&id, 3, true);
    bad_blob.dwBlobSize = 1;
    let defs = [bad_type, bad_path, bad_blob];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；defs/out 指针有效（path 在调用期间存活）。
    unsafe {
        g.AddItems(3, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems");
        assert_eq!(*errors, OPC_E_BADTYPE);
        assert_eq!(*errors.add(1), OPC_E_UNKNOWNPATH);
        assert_eq!(*errors.add(2), E_INVALIDARG);
        for i in 0..3 {
            assert_eq!((*results.add(i)).hServer, 0, "拒绝项不应分配 handle");
        }
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));

        let mut vresults: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut verrors: *mut HRESULT = core::ptr::null_mut();
        g.ValidateItems(3, defs.as_ptr(), true, &raw mut vresults, &raw mut verrors)
            .expect("ValidateItems");
        assert_eq!(*verrors, OPC_E_BADTYPE);
        assert_eq!(*verrors.add(1), OPC_E_UNKNOWNPATH);
        assert_eq!(*verrors.add(2), E_INVALIDARG);
        CoTaskMemFree(Some(vresults.cast()));
        CoTaskMemFree(Some(verrors.cast()));
    }
}

/// AddItems 核心：未知 item 拒收（OPC_E_UNKNOWNITEMID）。
#[test]
fn add_items_unknown_rejected() {
    let g = new_group();
    let id = wide("nope.nope");
    let defs = [make_def(&id, 1, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems 调用本身成功");
    }
    // SAFETY: AddItems 写入 errors[0]（即使 item 无效）。
    unsafe {
        assert_eq!(*errors, OPC_E_UNKNOWNITEMID, "未知 item 应 UNKNOWNITEMID");
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));
    }
}

/// 0-item 请求（client 握手/测试常见）：必须返回 Ok 且 out=null——绝不能留垃圾指针让
/// client 读（Prosys 实测：0-item Read 若返回 E_POINTER 且不写 out，client 读未初始化
/// out → 进程内 access violation）。Read / AddItems / RemoveItems 三路径全覆盖。
#[test]
fn zero_count_requests_succeed_with_null_out() {
    let g = new_group();

    // Read(0) → S_OK + ppitemvalues=null + pperrors=null。
    // 先把 out 预置为垃圾指针（模拟 client 未初始化栈变量），验证 server 一定覆盖为 null。
    // SAFETY: 同进程 implement 对象同 CLSID 内 QI 必然成功；cast 失败 expect 不 panic（测试）。
    let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
    let mut values: *mut tagOPCITEMSTATE = 0x1000usize as *mut tagOPCITEMSTATE;
    let mut errors: *mut HRESULT = 0x1000usize as *mut HRESULT;
    // SAFETY: sync 是同进程 implement 对象；out 指针有效。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            0,
            core::ptr::null_mut(),
            &raw mut values,
            &raw mut errors,
        )
        .expect("0-item Read 应成功");
    }
    assert!(values.is_null(), "0-item Read ppitemvalues 必须 null");
    assert!(errors.is_null(), "0-item Read pperrors 必须 null");

    // AddItems(0) → S_OK + out null。
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        g.AddItems(0, core::ptr::null_mut(), &raw mut results, &raw mut errors2)
            .expect("0-item AddItems 应成功");
    }
    assert!(results.is_null(), "0-item AddItems 结果必须 null");
    assert!(errors2.is_null(), "0-item AddItems errors 必须 null");

    // RemoveItems(0) → S_OK + out null。
    let mut errors3: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        g.RemoveItems(0, core::ptr::null_mut(), &raw mut errors3)
            .expect("0-item RemoveItems 应成功");
    }
    assert!(errors3.is_null(), "0-item RemoveItems errors 必须 null");
}

/// 5 接口 QI 共存仍成立（重构后不破坏）。
#[test]
fn multi_interface_qi_succeeds() {
    let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
    let obj: IUnknown = GroupObj::new(ds, String::new(), true, 1000, 0, 0.0, 0, 0, 0).into();
    use opc_da_client::bindings::da::IOPCGroupStateMgt;
    use windows::Win32::System::Com::IConnectionPointContainer;
    assert!(obj.cast::<IOPCItemMgt>().is_ok());
    assert!(obj.cast::<IOPCGroupStateMgt>().is_ok());
    assert!(obj.cast::<IOPCSyncIO>().is_ok());
    assert!(obj.cast::<IOPCAsyncIO2>().is_ok());
    assert!(obj.cast::<IConnectionPointContainer>().is_ok());
}

/// RemoveItems 核心：已注册 item 可移除（S_OK），再移除同 handle 失败（OPC_E_INVALIDHANDLE）。
#[test]
fn remove_items_after_add() {
    let g = new_group();
    let id = wide("Bucket Brigade.Int4");
    let defs = [make_def(&id, 1, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同 add 测试。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems");
        let h_server = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));

        // 第一次移除：S_OK。
        let handles = [h_server];
        let mut errs1: *mut HRESULT = core::ptr::null_mut();
        g.RemoveItems(1, handles.as_ptr(), &raw mut errs1)
            .expect("RemoveItems");
        assert_eq!(*errs1, S_OK, "已注册 item 移除应 S_OK");
        CoTaskMemFree(Some(errs1.cast()));

        // 再移除同 handle：OPC_E_INVALIDHANDLE（已不存在）。
        let mut errs2: *mut HRESULT = core::ptr::null_mut();
        g.RemoveItems(1, handles.as_ptr(), &raw mut errs2)
            .expect("RemoveItems 2");
        assert_eq!(
            *errs2, OPC_E_INVALIDHANDLE,
            "已移除 item 再移除应 INVALIDHANDLE"
        );
        CoTaskMemFree(Some(errs2.cast()));
    }
}

/// SetActiveState 核心：改 active 状态（S_OK）；未知 handle 拒绝。
#[test]
fn set_active_state_toggles() {
    let g = new_group();
    let id = wide("Random.Real8");
    let defs = [make_def(&id, 5, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems");
        let h = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));

        let handles = [h];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        g.SetActiveState(1, handles.as_ptr(), false, &raw mut errs)
            .expect("SetActiveState");
        assert_eq!(*errs, S_OK, "已知 handle 改 active 应 S_OK");
        CoTaskMemFree(Some(errs.cast()));

        let mut errs_bad: *mut HRESULT = core::ptr::null_mut();
        g.SetActiveState(1, [9999u32].as_ptr(), true, &raw mut errs_bad)
            .expect("SetActiveState bad");
        assert_eq!(
            *errs_bad, OPC_E_INVALIDHANDLE,
            "未知 handle 应 INVALIDHANDLE"
        );
        CoTaskMemFree(Some(errs_bad.cast()));
    }
}

/// SetClientHandles 核心：改 hClient（S_OK）。
#[test]
fn set_client_handles_updates() {
    let g = new_group();
    let id = wide("Square Waves.Real8");
    let defs = [make_def(&id, 1, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems");
        let h = (*results).hServer;
        assert_eq!((*results).vtCanonicalDataType, VT_R8.0);
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));

        let handles = [h];
        let clients = [777u32];
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        g.SetClientHandles(1, handles.as_ptr(), clients.as_ptr(), &raw mut errs)
            .expect("SetClientHandles");
        assert_eq!(*errs, S_OK);
        CoTaskMemFree(Some(errs.cast()));
    }
}

/// 构造 `VT_I4` VARIANT（测试用，集中 unsafe；镜像 `data_source::variant_i4`）。
fn variant_i4(value: i32) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: 设 vt 判别 + lVal 字段；var 按值返回，无并发/别名。
    unsafe {
        (*var.Anonymous.Anonymous).vt = VT_I4;
        (*var.Anonymous.Anonymous).Anonymous.lVal = value;
    }
    var
}

/// `IOPCSyncIO::Read` 核心：已注册 item 读出正确类型 + GOOD quality + hClient 回传。
#[test]
fn sync_read_returns_value_quality_and_client_handle() {
    let g = new_group();
    let id = wide("Random.Int4");
    let defs = [make_def(&id, 100, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut add_errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程 implement；指针有效。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut add_errs)
            .expect("AddItems");
    }
    let h_server;
    // SAFETY: AddItems 成功写入 results[0]。
    unsafe {
        h_server = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(add_errs.cast()));
    }
    // 同一对象 QI 到 IOPCSyncIO（多接口 implement）。
    let sync: IOPCSyncIO = g.cast::<IOPCSyncIO>().expect("QI IOPCSyncIO");
    let handles = [h_server];
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；handles/states/errs 指针有效。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            handles.as_ptr(),
            &raw mut states,
            &raw mut errs,
        )
        .expect("Read");
    }
    // SAFETY: Read 成功写入 states[0]/errs[0]；vDataValue 是 VT_I4 纯标量，按位读安全。
    unsafe {
        let s = &*states;
        assert_eq!(*errs, S_OK, "Read 已注册 item 应 S_OK");
        assert_eq!(s.hClient, 100, "hClient 回传 AddItems 时的值");
        assert_eq!(s.wQuality, OPC_QUALITY_GOOD, "quality GOOD");
        assert_eq!(
            (*s.vDataValue.Anonymous.Anonymous).vt,
            VT_I4,
            "vDataValue 应 VT_I4"
        );
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(errs.cast()));
    }
}

/// `IOPCSyncIO::Read` 核心：未知 handle 返回 OPC_E_INVALIDHANDLE（不 panic）。
#[test]
fn sync_read_unknown_handle_is_invalid_arg() {
    let g = new_group();
    let sync: IOPCSyncIO = g.cast::<IOPCSyncIO>().expect("QI IOPCSyncIO");
    let handles = [9999u32];
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；指针有效。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            handles.as_ptr(),
            &raw mut states,
            &raw mut errs,
        )
        .expect("Read 调用本身成功");
    }
    // SAFETY: Read 写入 errs[0]（即使 handle 无效）。
    unsafe {
        assert_eq!(*errs, OPC_E_INVALIDHANDLE, "未知 handle 应 INVALIDHANDLE");
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(errs.cast()));
    }
}

/// `IOPCSyncIO::Write` 错误码映射：只读 item → OPC_E_BADRIGHTS；类型不符 → OPC_E_BADTYPE。
#[test]
fn sync_write_maps_opc_error_codes() {
    let g = new_group();
    let read_only = wide("Random.Int4");
    let writable = wide("Bucket Brigade.Int4");
    let defs = [make_def(&read_only, 1, true), make_def(&writable, 2, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut add_errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；defs/out 指针有效。
    unsafe {
        g.AddItems(2, defs.as_ptr(), &raw mut results, &raw mut add_errs)
            .expect("AddItems");
    }
    let handles;
    // SAFETY: AddItems 成功，results 含 2 项。
    unsafe {
        handles = [(*results).hServer, (*results.add(1)).hServer];
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(add_errs.cast()));
    }
    let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
    // 只读 item 写入 VT_I4 → BADRIGHTS。
    let val = variant_i4(1);
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；数组有效。
    unsafe {
        sync.Write(1, handles.as_ptr(), &raw const val, &raw mut errs)
            .expect("Write read-only");
        assert_eq!(*errs, OPC_E_BADRIGHTS);
        CoTaskMemFree(Some(errs.cast()));

        // 可写 item 写 VT_EMPTY（类型不符）→ BADTYPE。
        let bad = VARIANT::default();
        sync.Write(1, handles[1..].as_ptr(), &raw const bad, &raw mut errs)
            .expect("Write bad type");
        assert_eq!(*errs, OPC_E_BADTYPE);
        CoTaskMemFree(Some(errs.cast()));
    }
}

/// `IOPCSyncIO::Write` + `Read` round-trip 核心：写可写 tag 后读反映写入值。
#[test]
fn sync_write_then_read_round_trip() {
    let g = new_group();
    let id = wide("Bucket Brigade.Int4");
    let defs = [make_def(&id, 1, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut add_errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut add_errs)
            .expect("AddItems");
    }
    let h_server;
    // SAFETY: AddItems 成功。
    unsafe {
        h_server = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(add_errs.cast()));
    }
    let sync: IOPCSyncIO = g.cast::<IOPCSyncIO>().expect("QI IOPCSyncIO");
    let handles = [h_server];

    // Write 42。
    let write_val = variant_i4(42);
    let mut werrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；write_val/handles/werrs 有效。
    unsafe {
        sync.Write(1, handles.as_ptr(), &raw const write_val, &raw mut werrs)
            .expect("Write");
    }
    // SAFETY: Write 写入 werrs[0]。
    unsafe {
        assert_eq!(*werrs, S_OK, "写 Bucket Brigade 应 S_OK");
        CoTaskMemFree(Some(werrs.cast()));
    }

    // Read 回 → 应为 42（round trip）。
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut rerrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；指针有效。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            handles.as_ptr(),
            &raw mut states,
            &raw mut rerrs,
        )
        .expect("Read");
    }
    // SAFETY: Read 写入 states[0]/rerrs[0]；vDataValue VT_I4 标量，按位读安全。
    unsafe {
        let s = &*states;
        assert_eq!(*rerrs, S_OK);
        assert_eq!(
            (*s.vDataValue.Anonymous.Anonymous).vt,
            VT_I4,
            "read 回应 VT_I4"
        );
        assert_eq!(
            (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
            42,
            "read 应反映写入的 42（round trip）"
        );
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(rerrs.cast()));
    }
}

/// `IOPCGroupStateMgt::SetState` + `GetState` round-trip 核心：SetState 改 update_rate/
/// active 后，GetState 反映新值（其余 in 指针 null = 不改）。
/// `SetState`：group 级 deadband 钳到 [0,100]；NaN 拒绝且不部分更新其他字段。
#[test]
fn set_state_clamps_deadband_and_rejects_nan() {
    let g = new_group();
    let mgt: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
    let high = 150.0f32;
    // SAFETY: mgt 同进程；high 指针有效；其余 in 指针 null=不改。
    unsafe {
        mgt.SetState(
            core::ptr::null(),
            core::ptr::null_mut(),
            core::ptr::null(),
            core::ptr::null(),
            &raw const high,
            core::ptr::null(),
            core::ptr::null(),
        )
        .expect("SetState high deadband");
    }
    let nan = f32::NAN;
    // SAFETY: 同上。
    let err = unsafe {
        mgt.SetState(
            core::ptr::null(),
            core::ptr::null_mut(),
            core::ptr::null(),
            core::ptr::null(),
            &raw const nan,
            core::ptr::null(),
            core::ptr::null(),
        )
    }
    .expect_err("NaN deadband 应被拒");
    assert_eq!(err.code(), E_INVALIDARG);

    let mut rate = 0u32;
    let mut active = BOOL::default();
    let mut name = PWSTR::null();
    let mut tb = 0i32;
    let mut pd = 0.0f32;
    let mut lc = 0u32;
    let mut hc = 0u32;
    let mut hs = 0u32;
    // SAFETY: mgt 同进程；8 个 out 指针有效。
    unsafe {
        mgt.GetState(
            &raw mut rate,
            &raw mut active,
            &raw mut name,
            &raw mut tb,
            &raw mut pd,
            &raw mut lc,
            &raw mut hc,
            &raw mut hs,
        )
        .expect("GetState");
        assert!((pd - 100.0).abs() < f32::EPSILON, "150% 应钳到 100%");
        CoTaskMemFree(Some(name.0.cast()));
    }
}

#[test]
fn set_state_then_get_state_reflects() {
    let g = new_group(); // 初值 update_rate=1000, active=true
    let mgt: IOPCGroupStateMgt = g.cast::<IOPCGroupStateMgt>().expect("QI IOPCGroupStateMgt");
    let requested_rate = 250u32;
    let active_false = BOOL::from(false);
    let mut revised = 0u32;
    // SAFETY: mgt 同进程；requested_rate/active_false/out 指针有效；其余 in 指针 null=不改。
    unsafe {
        mgt.SetState(
            &raw const requested_rate,
            &raw mut revised,
            &raw const active_false,
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
        )
        .expect("SetState");
    }
    assert_eq!(revised, 250, "revised = requested（250 ≥ 最小周期 100）");

    // GetState 验证 update_rate/active 已改。
    let mut rate = 0u32;
    let mut active = BOOL::default();
    let mut name = PWSTR::null();
    let mut tb = 0i32;
    let mut pd = 0.0f32;
    let mut lcid = 0u32;
    let mut hc = 0u32;
    let mut hs = 0u32;
    // SAFETY: mgt 同进程；8 个 out 指针有效。
    unsafe {
        mgt.GetState(
            &raw mut rate,
            &raw mut active,
            &raw mut name,
            &raw mut tb,
            &raw mut pd,
            &raw mut lcid,
            &raw mut hc,
            &raw mut hs,
        )
        .expect("GetState");
    }
    assert_eq!(rate, 250, "GetState update_rate 反映 SetState");
    assert!(!active.as_bool(), "GetState active=false 反映 SetState");
    // SAFETY: name 由 GetState CoTaskMemAlloc 分配，调用方释放。
    unsafe {
        CoTaskMemFree(Some(name.as_ptr() as *const _));
    }
}

/// `IOPCGroupStateMgt::SetName` + `GetState` 核心：SetName 后 GetState 的 name 反映。
#[test]
fn set_name_then_get_state_reflects() {
    let g = new_group(); // 初值 name=""
    let mgt: IOPCGroupStateMgt = g.cast::<IOPCGroupStateMgt>().expect("QI IOPCGroupStateMgt");
    let name_wide = wide("my-group");
    // SAFETY: mgt 同进程；PCWSTR 借用 name_wide（0 结尾 UTF-16）。
    unsafe {
        mgt.SetName(PCWSTR(name_wide.as_ptr())).expect("SetName");
    }
    let mut rate = 0u32;
    let mut active = BOOL::default();
    let mut name = PWSTR::null();
    let mut tb = 0i32;
    let mut pd = 0.0f32;
    let mut lcid = 0u32;
    let mut hc = 0u32;
    let mut hs = 0u32;
    // SAFETY: 同上。
    unsafe {
        mgt.GetState(
            &raw mut rate,
            &raw mut active,
            &raw mut name,
            &raw mut tb,
            &raw mut pd,
            &raw mut lcid,
            &raw mut hc,
            &raw mut hs,
        )
        .expect("GetState");
    }
    assert_eq!(
        pwstr_to_string(name),
        "my-group",
        "SetName 后 GetState name 反映"
    );
    // SAFETY: name CoTaskMemAlloc 分配。
    unsafe {
        CoTaskMemFree(Some(name.as_ptr() as *const _));
    }
}

/// `IConnectionPointContainer::FindConnectionPoint(IOPCDataCallback::IID)` 返回 data_cp
/// 的 IConnectionPoint，其 `GetConnectionInterface` == IOPCDataCallback::IID。
#[test]
fn find_connection_point_returns_data_cp_for_datacallback() {
    let g = new_group();
    let cpc: IConnectionPointContainer = g
        .cast::<IConnectionPointContainer>()
        .expect("QI IConnectionPointContainer");
    // SAFETY: cpc 同进程 implement 对象；iid_dc 有效 GUID。
    let iid_dc = IOPCDataCallback::IID;
    let cp = unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }
        .expect("FindConnectionPoint IOPCDataCallback");
    // SAFETY: cp 同进程；GetConnectionInterface 返回 cp 注册的 sink IID。
    let iid = unsafe { cp.GetConnectionInterface() }.expect("GetConnectionInterface");
    assert_eq!(
        iid,
        IOPCDataCallback::IID,
        "data_cp 的连接接口应是 IOPCDataCallback"
    );
}

/// `FindConnectionPoint` 不支持的 sink IID（IOPCShutdown）返回 E_NOINTERFACE。
#[test]
fn find_connection_point_unsupported_iid_returns_nointerface() {
    let g = new_group();
    let cpc: IConnectionPointContainer = g
        .cast::<IConnectionPointContainer>()
        .expect("QI IConnectionPointContainer");
    // SAFETY: cpc 同进程。
    let iid_shutdown = IOPCShutdown::IID;
    let err = unsafe { cpc.FindConnectionPoint(&raw const iid_shutdown) }.unwrap_err();
    assert_eq!(
        err.code(),
        E_NOINTERFACE,
        "Group 不支持 IOPCShutdown（那是 Server 的 cp），应 E_NOINTERFACE"
    );
}

/// 测试用 `IOPCDataCallback` sink：捕获 `OnDataChange` / `OnReadComplete` 的
/// `(trans_id, h_group, count)`，经共享 `Arc<Mutex>` 让测试同步读取（同进程 COM 调用
/// 直接进回调；AsyncIO2 worker 跨线程写，测试轮询读取）。
#[implement(IOPCDataCallback)]
struct CapturingSink {
    last: Arc<Mutex<Option<(u32, u32, u32)>>>,
    last_read: Arc<Mutex<Option<(u32, u32, u32)>>>,
}

// IOPCDataCallback 4 方法：OnDataChange/OnReadComplete 记录；其余 no-op。
#[allow(clippy::too_many_arguments)] // COM vtable 签名固定（bindings 生成）
impl IOPCDataCallback_Impl for CapturingSink_Impl {
    fn OnDataChange(
        &self,
        dwtransid: u32,
        hgroup: u32,
        _hrmasterquality: HRESULT,
        _hrmastererror: HRESULT,
        dwcount: u32,
        _phclientitems: *const u32,
        _pvvalues: *const VARIANT,
        _pwqualities: *const u16,
        _pfttimestamps: *const FILETIME,
        _perrors: *const HRESULT,
    ) -> Result<()> {
        *locked(&self.last) = Some((dwtransid, hgroup, dwcount));
        Ok(())
    }

    fn OnReadComplete(
        &self,
        dwtransid: u32,
        hgroup: u32,
        _hrmasterquality: HRESULT,
        _hrmastererror: HRESULT,
        dwcount: u32,
        _phclientitems: *const u32,
        _pvvalues: *const VARIANT,
        _pwqualities: *const u16,
        _pfttimestamps: *const FILETIME,
        _perrors: *const HRESULT,
    ) -> Result<()> {
        *locked(&self.last_read) = Some((dwtransid, hgroup, dwcount));
        Ok(())
    }

    fn OnWriteComplete(
        &self,
        _dwtransid: u32,
        _hgroup: u32,
        _hrmastererr: HRESULT,
        _dwcount: u32,
        _pclienthandles: *const u32,
        _perrors: *const HRESULT,
    ) -> Result<()> {
        Ok(())
    }

    fn OnCancelComplete(&self, _dwtransid: u32, _hgroup: u32) -> Result<()> {
        Ok(())
    }
}

/// `GroupInner::snapshot_active_for_publish`：只含 active items（inactive 过滤）。
#[test]
fn snapshot_active_for_publish_filters_inactive() {
    let mut inner = GroupInner {
        items: HashMap::new(),
        next_handle: 1,
        update_rate: 500,
        active: true,
        name: "test".into(),
        time_bias: 0,
        percent_deadband: 0.0,
        locale: 0,
        h_client_group: 42,
        h_server_group: 7,
        keep_alive: 0,
        enabled: true,
    };
    inner.items.insert(
        1,
        ItemEntry {
            item_id: Arc::from("Random.Int4"),
            h_client: 100,
            active: true,
            data_type: VT_I4,
            last_pushed: None,
            deadband: None,
            sampling_rate_ms: None,
            last_eval: None,
            buffer_enabled: true,
        },
    );
    inner.items.insert(
        2,
        ItemEntry {
            item_id: Arc::from("Random.Real8"),
            h_client: 200,
            active: false,
            data_type: VT_R8,
            last_pushed: None,
            deadband: None,
            sampling_rate_ms: None,
            last_eval: None,
            buffer_enabled: true,
        },
    );
    let (h_group, frames) = inner.snapshot_active_for_publish();
    assert_eq!(h_group, 42, "h_client_group 回传");
    assert_eq!(frames.len(), 1, "只 1 个 active item（inactive 过滤）");
    assert_eq!(
        frames[0],
        (100, Arc::from("Random.Int4")),
        "active item 的 h_client + item_id"
    );
}

/// `IOPCAsyncIO2::Refresh2` 核心：触发一次 `OnDataChange`，带 client 的 dwTransactionID，
/// 且只推 active items。验证 Refresh2 意图——client 主动刷新拿当前全量快照。
#[test]
fn refresh2_pushes_ondatachange_with_transaction_id() {
    use windows::Win32::System::Com::{IConnectionPoint, IConnectionPointContainer};

    let g = new_group();
    // AddItems：1 active + 1 inactive（验证 Refresh 只推 active）。
    let id_active = wide("Random.Int4");
    let id_inactive = wide("Random.Real8");
    let defs = [
        make_def(&id_active, 100, true),
        make_def(&id_inactive, 200, false),
    ];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程 implement；defs/results/errs 指针有效。
    unsafe {
        g.AddItems(2, defs.as_ptr(), &raw mut results, &raw mut errs)
            .expect("AddItems");
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errs.cast()));
    }

    // Advise 捕获 sink（共享 Arc 让测试读 OnDataChange 记录）。
    let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let sink: IOPCDataCallback = CapturingSink {
        last: Arc::clone(&last),
        last_read: Arc::clone(&last_read),
    }
    .into();
    let cpc: IConnectionPointContainer = g.cast::<IConnectionPointContainer>().expect("QI CPC");
    let iid_dc = IOPCDataCallback::IID;
    // SAFETY: cpc 同进程；iid_dc 有效 GUID。
    let cp: IConnectionPoint =
        unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
    let sink_unk: IUnknown = sink.cast::<IUnknown>().expect("cast IUnknown");
    // SAFETY: cp 同进程；sink_unk 有效 IUnknown。返回 cookie（测试不验证，仅确认 Advise 成功）。
    let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

    // Refresh2(dwTransactionID=12345)——异步：worker 线程投递 OnDataChange（轮询 ≤2s）。
    let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
    // SAFETY: async2 同进程；参数为标量。
    let cancel_id = unsafe { async2.Refresh2(OPC_DS_DEVICE, 12345) }.expect("Refresh2");
    assert!(cancel_id >= 1, "cancel id 应非 0（从 1 起）");

    // 验证 sink 收到 OnDataChange(12345, count=1 active only)。
    let mut captured = None;
    for _ in 0..100 {
        let c = *locked(&last);
        if c.is_some() {
            captured = c;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (tid, _hgroup, count) = captured.expect("Refresh2 应触发 OnDataChange");
    assert_eq!(tid, 12345, "dwTransactionID 应透传到 OnDataChange");
    assert_eq!(count, 1, "只推 1 个 active item（inactive 过滤）");
}

/// `Refresh2` 在 group 无 active item 时也必须回调 `OnDataChange(count=0)`。
#[test]
fn refresh2_empty_group_still_calls_ondatachange() {
    use windows::Win32::System::Com::IConnectionPointContainer;

    let g = new_group(); // 无 item
    let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let sink: IOPCDataCallback = CapturingSink {
        last: Arc::clone(&last),
        last_read: Arc::clone(&last_read),
    }
    .into();
    let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
    // SAFETY: cpc 同进程；IID/out 有效。
    let cp =
        unsafe { cpc.FindConnectionPoint(&IOPCDataCallback::IID) }.expect("FindConnectionPoint");
    let sink_unk: IUnknown = sink.cast().expect("cast IUnknown");
    // SAFETY: cp 同进程；sink 有效。
    let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

    let async2: IOPCAsyncIO2 = g.cast().expect("QI AsyncIO2");
    // SAFETY: async2 同进程；参数为标量。
    let _cancel = unsafe { async2.Refresh2(OPC_DS_DEVICE, 777) }.expect("Refresh2");
    let mut captured = None;
    for _ in 0..100 {
        let c = *locked(&last);
        if c.is_some() {
            captured = c;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (tid, _hgroup, count) = captured.expect("空 group Refresh2 也应回调");
    assert_eq!(tid, 777);
    assert_eq!(count, 0, "无 active item 时 count=0");
}

/// `AsyncIO2::Read`：异步读——返回 cancelID + errors=E_PENDING，后台线程读完后
/// `OnReadComplete(trans_id, h_group, count)` 回调（轮询等待 ≤2s）。
#[test]
fn async_read_completes_with_callback() {
    init_mta();
    let g = new_group();
    // AddItems 1 个 active item。
    let id = wide("Random.Int4");
    let defs = [make_def(&id, 7, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；指针有效。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errs)
            .expect("AddItems");
        let h_server = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errs.cast()));

        // Advise 捕获 sink。
        let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
        let sink: IOPCDataCallback = CapturingSink {
            last: Arc::clone(&last),
            last_read: Arc::clone(&last_read),
        }
        .into();
        let cpc: IConnectionPointContainer = g.cast::<IConnectionPointContainer>().expect("QI CPC");
        let iid_dc = IOPCDataCallback::IID;
        let cp: IConnectionPoint = cpc
            .FindConnectionPoint(&raw const iid_dc)
            .expect("FindConnectionPoint");
        let sink_unk: IUnknown = sink.cast::<IUnknown>().expect("cast");
        let _cookie = cp.Advise(&sink_unk).expect("Advise");

        // AsyncIO2::Read(dwTransactionID=8888)。
        let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
        let handles = [h_server];
        let mut cancel_id = 0u32;
        let mut perrors: *mut HRESULT = core::ptr::null_mut();
        async2
            .Read(
                1,
                handles.as_ptr(),
                8888,
                &raw mut cancel_id,
                &raw mut perrors,
            )
            .expect("AsyncIO2::Read 应成功");
        assert!(cancel_id >= 1, "cancel id 应非 0");
        assert_eq!(*perrors, E_PENDING, "ppErrors 应填 E_PENDING（异步进行中）");
        CoTaskMemFree(Some(perrors.cast()));

        // 轮询等待 OnReadComplete（worker 线程异步回调，≤2s）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut captured: Option<(u32, u32, u32)> = None;
        while captured.is_none() {
            // 先取出（guard 在此语句末释放）。
            let cur = *locked(&last_read);
            if cur.is_some() {
                captured = cur;
                break;
            }
            assert!(
                std::time::Instant::now() <= deadline,
                "2s 内未收到 OnReadComplete——异步回调断"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let captured = captured.expect("OnReadComplete");
        assert_eq!(captured.0, 8888, "dwTransactionID 应透传到 OnReadComplete");
        assert_eq!(captured.2, 1, "回调 count=1（1 个 item）");
    }
}

/// `AsyncIO2::Read` per-item 错误契约（回归）：已知 handle → `E_PENDING`（异步进行中），
/// 未知 handle → `E_INVALIDARG`（OPC DA v2 §4.13：server 不为该项发起读取）。修复前未知
/// handle 也填 `E_PENDING`（client 误以为该项会被读、空等 `OnReadComplete`）。
#[test]
fn async_read_per_item_errors_pending_and_invalidarg() {
    init_mta();
    let g = new_group();
    let id = wide("Random.Int4");
    let defs = [make_def(&id, 7, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；指针有效。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errs)
            .expect("AddItems");
        let h_valid = (*results).hServer;
        assert_ne!(h_valid, 0, "valid item 应得非 0 handle");
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errs.cast()));

        let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
        // [valid, 0xDEAD（未知 handle）]。
        let handles = [h_valid, 0xDEAD_u32];
        let mut cancel_id = 0u32;
        let mut perrors: *mut HRESULT = core::ptr::null_mut();
        async2
            .Read(
                2,
                handles.as_ptr(),
                42,
                &raw mut cancel_id,
                &raw mut perrors,
            )
            .expect("Read 应 S_OK");
        assert!(cancel_id >= 1, "有有效 item → cancel_id 非 0（分配事务）");
        // SAFETY: perrors 含 2 槽（Read 分配）。
        assert_eq!(*perrors, E_PENDING, "ppErrors[0]（valid）应 E_PENDING");
        assert_eq!(
            *perrors.add(1),
            OPC_E_INVALIDHANDLE,
            "ppErrors[1]（未知 handle）应 INVALIDHANDLE"
        );
        CoTaskMemFree(Some(perrors.cast()));
    }
}

/// `AsyncIO2::Read` 全未知 handle → `S_OK` + per-item `E_INVALIDARG` + `cancel_id=0`（无有效
/// 事务，不 spawn worker）。修复前返 `E_INVALIDARG` 整体失败且泄漏已分配 `pperrors`。
#[test]
fn async_read_all_unknown_handles_returns_s_ok() {
    init_mta();
    let g = new_group();
    let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
    let handles = [0xDEAD_u32, 0xBEEF_u32];
    let mut cancel_id = 999u32; // 预置非 0，验证被置 0
    let mut perrors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；handles/out 指针有效。
    unsafe {
        async2
            .Read(
                2,
                handles.as_ptr(),
                99,
                &raw mut cancel_id,
                &raw mut perrors,
            )
            .expect("全未知应 S_OK（per-item E_INVALIDARG，非整体失败）");
        assert_eq!(
            cancel_id, 0,
            "全未知 → cancel_id=0（无事务，不 spawn worker）"
        );
        assert_eq!(
            *perrors, OPC_E_INVALIDHANDLE,
            "ppErrors[0]（未知）应 INVALIDHANDLE"
        );
        assert_eq!(
            *perrors.add(1),
            OPC_E_INVALIDHANDLE,
            "ppErrors[1]（未知）应 INVALIDHANDLE"
        );
        CoTaskMemFree(Some(perrors.cast()));
    }
}

/// `Cancel2`：取消未完成事务——删事务 + `OnCancelComplete`；未知 cancel id 返 E_INVALIDARG。
#[test]
fn cancel2_removes_txn_and_callbacks() {
    let g = new_group();
    // AddItems 1 个。
    let id = wide("Random.Int4");
    let defs = [make_def(&id, 7, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；指针有效。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errs)
            .expect("AddItems");
        let h_server = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errs.cast()));

        let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
        let handles = [h_server];
        let mut cancel_id = 0u32;
        let mut perrors: *mut HRESULT = core::ptr::null_mut();
        async2
            .Read(
                1,
                handles.as_ptr(),
                999,
                &raw mut cancel_id,
                &raw mut perrors,
            )
            .expect("AsyncIO2::Read");
        CoTaskMemFree(Some(perrors.cast()));

        // Cancel2 成功（txn 存在）。
        async2.Cancel2(cancel_id).expect("Cancel2 应成功");
        // 未知 cancel id → E_INVALIDARG。
        let err = async2.Cancel2(u32::MAX).expect_err("未知 cancel id 应失败");
        assert_eq!(err.code(), E_INVALIDARG, "未知 cancel id 应 E_INVALIDARG");
    }
}

/// GroupKey 分配器：连续分配从 1 起、不重复（回归：曾用 `h_server_group` 作 key，跨
/// ServerObj 重复 → 多 client 时 unregister 误删他人 job，周期推送停但手动刷新正常）。
#[test]
fn sched_key_allocator_is_unique() {
    let a = NEXT_SCHED_KEY.fetch_add(1, Ordering::Relaxed);
    let b = NEXT_SCHED_KEY.fetch_add(1, Ordering::Relaxed);
    assert_ne!(a, 0, "key 从 1 起（0 无效）");
    assert_ne!(b, 0, "key 从 1 起（0 无效）");
    assert_ne!(a, b, "连续分配必须唯一");
}

/// 订阅组二次 AddItems（回归：Prosys 实测"第一次加点 OK，向已订阅组加点必崩"——
/// server 无 AddItems 日志 = 请求未达 server，client 进程内崩；本测试验证 server 端
/// 对"组非空 + 有 sink"的二次 AddItems 完全正确：两批都 S_OK、hServer 唯一、
/// 订阅仍可推全部 item）。
#[test]
fn add_items_second_batch_on_subscribed_group() {
    init_mta();
    let g = new_group();
    // 先订阅（Advise sink）——复现"订阅组"状态。
    let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let sink: IOPCDataCallback = CapturingSink {
        last: Arc::clone(&last),
        last_read: Arc::clone(&last_read),
    }
    .into();
    let cpc: IConnectionPointContainer = g.cast::<IConnectionPointContainer>().expect("QI CPC");
    let iid_dc = IOPCDataCallback::IID;
    // SAFETY: cpc 同进程；iid_dc 有效 GUID。
    let cp: IConnectionPoint =
        unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
    let sink_unk: IUnknown = sink.cast::<IUnknown>().expect("cast IUnknown");
    // SAFETY: cp 同进程；sink_unk 有效 IUnknown。
    let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

    // 两批 AddItems（第一批 1 个 = "第一次加点"；第二批 2 个 = "新增点到订阅组"）。
    // 注：new_group 用库的 flat SimDataSource（id 无 .N 后缀）。
    let mut hs = Vec::new();
    for batch in [
        &["Random.Int4"][..],
        &["Random.Real8", "Square Waves.Real8"][..],
    ] {
        // 先建宽串并保证其在 AddItems 期间存活——`szItemID` 借用其内存，不能对
        // `wide(id)` 的临时量取址（临时量在该语句末 drop → szItemID 悬垂）。
        let wides: Vec<Vec<u16>> = batch.iter().map(|id| wide(id)).collect();
        let defs: Vec<tagOPCITEMDEF> = wides
            .iter()
            .enumerate()
            .map(|(i, w)| make_def(w, 100 + u32::try_from(i).unwrap_or(u32::MAX), true))
            .collect();
        let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
        let mut errors: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: g 同进程；defs/results/errors 指针有效。
        unsafe {
            g.AddItems(
                u32::try_from(defs.len()).unwrap_or(u32::MAX),
                defs.as_ptr(),
                &raw mut results,
                &raw mut errors,
            )
            .expect("AddItems 调用本身成功");
            for i in 0..defs.len() {
                assert_eq!(*errors.add(i), S_OK, "批次 item {i} 应 S_OK");
                let h = (*results.add(i)).hServer;
                assert_ne!(h, 0, "批次 item {i} hServer 非 0");
                assert!(!hs.contains(&h), "hServer 不得重复");
                hs.push(h);
            }
            CoTaskMemFree(Some(results.cast()));
            CoTaskMemFree(Some(errors.cast()));
        }
    }
    assert_eq!(hs.len(), 3, "两批共 3 个 item 全部注册");

    // 订阅仍有效：Refresh2 应推全部 3 个 active item（新点也进推送集合）。
    let async2: IOPCAsyncIO2 = g.cast::<IOPCAsyncIO2>().expect("QI AsyncIO2");
    // SAFETY: async2 同进程；参数为标量。
    let _ = unsafe { async2.Refresh2(OPC_DS_DEVICE, 999) }.expect("Refresh2");
    // 异步投递：轮询等待（≤2s）。
    let mut captured = None;
    for _ in 0..100 {
        let c = *locked(&last);
        if c.is_some() {
            captured = c;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (tid, _hgroup, count) = captured.expect("Refresh2 应触发 OnDataChange");
    assert_eq!(tid, 999, "dwTransactionID 透传");
    assert_eq!(count, 3, "两批 item 都应被推送");
}

/// `Scheduler` register/unregister 计数（P0）：注册增、注销减、跨 rate 桶、幂等。
#[test]
fn scheduler_register_unregister_updates_count() {
    use crate::objects::scheduler::Scheduler;
    let s = Scheduler::new();
    assert_eq!(s.registered_count(), 0, "初始 0");
    let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
    let inner = Arc::new(Mutex::new(GroupInner {
        items: HashMap::new(),
        next_handle: 1,
        update_rate: 100,
        active: true,
        name: "t".into(),
        time_bias: 0,
        percent_deadband: 0.0,
        locale: 0,
        h_client_group: 0,
        h_server_group: 1,
        keep_alive: 0,
        enabled: true,
    }));
    let cp = ConnectionPoint::<IOPCDataCallback>::new();
    let data_sinks = cp.sinks_arc();
    s.register(
        1,
        Arc::clone(&inner),
        Arc::clone(&ds),
        data_sinks.clone(),
        100,
    );
    assert_eq!(s.registered_count(), 1, "注册 1 个后 1");
    // 不同 rate → 进不同桶（验证多桶注册/注销）。ds/data_sinks 最后一次用，move 避免 redundant clone。
    s.register(2, Arc::clone(&inner), ds, data_sinks, 250);
    assert_eq!(s.registered_count(), 2, "注册第 2 个（不同 rate）后 2");
    s.unregister(1);
    assert_eq!(s.registered_count(), 1, "注销 1 后 1");
    s.unregister(2);
    assert_eq!(s.registered_count(), 0, "全注销后 0");
    s.unregister(999); // 幂等：不存在的 key no-op。
    assert_eq!(s.registered_count(), 0, "注销不存在 key 幂等");
}

// ── IOPCSyncIO2 / IOPCGroupStateMgt2 / 组 active ─────────────────────────

/// AddItems 一个 item 并返回 hServer，顺手释放两个 out 数组（测试辅助）。
fn add_item_raw(g: &IOPCItemMgt, item: &str, h_client: u32) -> u32 {
    let id = wide(item);
    let defs = [make_def(&id, h_client, true)];
    let mut results: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut errors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程 implement；defs/results/errors 指针有效。
    unsafe {
        g.AddItems(1, defs.as_ptr(), &raw mut results, &raw mut errors)
            .expect("AddItems");
        let h = (*results).hServer;
        CoTaskMemFree(Some(results.cast()));
        CoTaskMemFree(Some(errors.cast()));
        h
    }
}

/// `IOPCSyncIO2::ReadMaxAge`：3 个并行数组全部写入，已知 handle 为 S_OK。
#[test]
fn read_max_age_returns_value_quality_and_timestamp() {
    let g = new_group();
    let h = add_item_raw(&g, "Random.Int4", 3);
    let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
    let handles = [h];
    let ages = [0u32];
    let mut values: *mut VARIANT = core::ptr::null_mut();
    let mut qualities: *mut u16 = core::ptr::null_mut();
    let mut timestamps: *mut FILETIME = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync2 同进程；全部 out 指针有效。
    unsafe {
        sync2
            .ReadMaxAge(
                1,
                handles.as_ptr(),
                ages.as_ptr(),
                &raw mut values,
                &raw mut qualities,
                &raw mut timestamps,
                &raw mut errs,
            )
            .expect("ReadMaxAge");
        assert_eq!(*errs, S_OK, "已知 handle 应 S_OK");
        assert_eq!(*qualities, OPC_QUALITY_GOOD, "quality 应 GOOD");
        let v = &*values;
        assert_eq!((*v.Anonymous.Anonymous).vt, VT_I4, "Random.Int4 应 VT_I4");
        CoTaskMemFree(Some(values.cast()));
        CoTaskMemFree(Some(qualities.cast()));
        CoTaskMemFree(Some(timestamps.cast()));
        CoTaskMemFree(Some(errs.cast()));
    }
}

/// `ReadMaxAge` 未知 handle：OPC_E_INVALIDHANDLE + BAD 质量（不 panic、不返回垃圾）。
#[test]
fn read_max_age_unknown_handle_is_invalid_arg() {
    let g = new_group();
    let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
    let handles = [9999u32];
    let ages = [0u32];
    let mut values: *mut VARIANT = core::ptr::null_mut();
    let mut qualities: *mut u16 = core::ptr::null_mut();
    let mut timestamps: *mut FILETIME = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        sync2
            .ReadMaxAge(
                1,
                handles.as_ptr(),
                ages.as_ptr(),
                &raw mut values,
                &raw mut qualities,
                &raw mut timestamps,
                &raw mut errs,
            )
            .expect("ReadMaxAge");
        assert_eq!(*errs, OPC_E_INVALIDHANDLE, "未知 handle 应 INVALIDHANDLE");
        assert_eq!(*qualities, OPC_QUALITY_BAD, "未知 handle 质量应 BAD");
        CoTaskMemFree(Some(values.cast()));
        CoTaskMemFree(Some(qualities.cast()));
        CoTaskMemFree(Some(timestamps.cast()));
        CoTaskMemFree(Some(errs.cast()));
    }
}

/// `WriteVQT` → 同步回读：值生效（sim 用默认 `write_vqt`，不保留 QVT）。
#[test]
fn write_vqt_then_read_round_trip() {
    let g = new_group();
    let h = add_item_raw(&g, "Bucket Brigade.Int4", 1);
    let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
    let mut value = VARIANT::default();
    // SAFETY: 构造 VT_I4 标量 VARIANT（无堆资源，无需 VariantClear）。
    unsafe {
        (*value.Anonymous.Anonymous).vt = VT_I4;
        (*value.Anonymous.Anonymous).Anonymous.lVal = 77;
    }
    let vqt = [tagOPCITEMVQT {
        vDataValue: value,
        bQualitySpecified: BOOL::from(false),
        wQuality: 0,
        wReserved: 0,
        bTimeStampSpecified: BOOL::from(false),
        dwReserved: 0,
        ftTimeStamp: FILETIME::default(),
    }];
    let handles = [h];
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync2 同进程；vqt/handles/errs 指针有效。
    unsafe {
        sync2
            .WriteVQT(1, handles.as_ptr(), vqt.as_ptr(), &raw mut errs)
            .expect("WriteVQT");
        assert_eq!(*errs, S_OK, "WriteVQT 已注册 item 应 S_OK");
        CoTaskMemFree(Some(errs.cast()));
    }
    // 回读校验值已写入。
    let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut rerrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上；states[0] 由 Read 写入。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            handles.as_ptr(),
            &raw mut states,
            &raw mut rerrs,
        )
        .expect("Read");
        let s = &*states;
        assert_eq!((*s.vDataValue.Anonymous.Anonymous).vt, VT_I4);
        assert_eq!(
            (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
            77,
            "WriteVQT 写入的值应可回读"
        );
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(rerrs.cast()));
    }
}

/// `SetKeepAlive` / `GetKeepAlive` 往返（server 采纳请求值）。
#[test]
fn keep_alive_set_then_get() {
    let g = new_group();
    let gs2: IOPCGroupStateMgt2 = g.cast().expect("QI IOPCGroupStateMgt2");
    // SAFETY: gs2 是同进程 implement 对象，指向存活的 GroupObj。
    unsafe {
        assert_eq!(gs2.GetKeepAlive().expect("GetKeepAlive"), 0, "默认禁用");
        assert_eq!(
            gs2.SetKeepAlive(5000).expect("SetKeepAlive"),
            5000,
            "server 采纳请求值"
        );
        assert_eq!(gs2.GetKeepAlive().expect("GetKeepAlive"), 5000);
    }
}

/// 非活动组 `Refresh2` 返回 E_FAIL（OPC DA 规范：非活动组不产生回调）。
#[test]
fn refresh2_on_inactive_group_fails() {
    let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
    let obj = GroupObj::new(ds, String::new(), false, 1000, 0, 0.0, 0, 0, 0);
    let aio2: IOPCAsyncIO2 = obj.into();
    // SAFETY: aio2 是同进程 implement 对象，指向存活的 GroupObj。
    let result = unsafe { aio2.Refresh2(OPC_DS_DEVICE, 1) };
    assert!(result.is_err(), "非活动组 Refresh2 应失败");
}

/// `SetState` 改 update_rate 必须移动调度桶（旧实现只改字段 → 运行期改周期无效）。
#[test]
fn update_rate_change_moves_scheduler_bucket() {
    crate::objects::scheduler::init(1);
    let ds: Arc<dyn DataSource> = Arc::new(SimDataSource::new());
    let obj = GroupObj::new(ds, String::new(), true, 1000, 0, 0.0, 0, 0, 0);
    let sched = crate::objects::scheduler::global().expect("scheduler inited");
    assert_eq!(
        sched.registered_rate(obj.sched_key),
        Some(std::time::Duration::from_secs(1)),
        "初始注册周期应为 1000ms"
    );
    obj.apply_update_rate(250);
    assert_eq!(
        sched.registered_rate(obj.sched_key),
        Some(std::time::Duration::from_millis(250)),
        "改周期后应移到 250ms 桶"
    );
}

// ── IOPCAsyncIO2::Write / SetEnable / IOPCItemMgt::SetDatatypes ───────────

/// `IOPCAsyncIO2::Write`：值同步落库、`ppErrors` 回 `E_PENDING`，随后 sink 收到
/// `OnWriteComplete`（逐项 `S_OK`）。
#[test]
#[allow(clippy::too_many_lines)] // 端到端脚本式测试：Advise → Write → 等回调 → 回读
fn async_write_completes_with_callback() {
    use windows::Win32::System::Com::CoIncrementMTAUsage;
    use windows::core::implement;

    /// 捕获到的 `OnWriteComplete`：`(trans_id, h_group, 逐项 HRESULT)`。
    type WriteCapture = Arc<Mutex<Option<(u32, u32, Vec<i32>)>>>;

    /// 只关心 `OnWriteComplete` 的 sink。
    #[implement(IOPCDataCallback)]
    struct WriteSink {
        got: WriteCapture,
    }

    #[allow(clippy::too_many_arguments)] // COM vtable 签名固定
    impl IOPCDataCallback_Impl for WriteSink_Impl {
        fn OnDataChange(
            &self,
            _: u32,
            _: u32,
            _: HRESULT,
            _: HRESULT,
            _: u32,
            _: *const u32,
            _: *const VARIANT,
            _: *const u16,
            _: *const FILETIME,
            _: *const HRESULT,
        ) -> Result<()> {
            Ok(())
        }

        fn OnReadComplete(
            &self,
            _: u32,
            _: u32,
            _: HRESULT,
            _: HRESULT,
            _: u32,
            _: *const u32,
            _: *const VARIANT,
            _: *const u16,
            _: *const FILETIME,
            _: *const HRESULT,
        ) -> Result<()> {
            Ok(())
        }

        fn OnWriteComplete(
            &self,
            dwtransid: u32,
            hgroup: u32,
            _hrmastererr: HRESULT,
            dwcount: u32,
            _pclienthandles: *const u32,
            perrors: *const HRESULT,
        ) -> Result<()> {
            // SAFETY: perrors 含 dwcount 个 HRESULT（COM 回调契约）。
            let errs: Vec<i32> = (0..dwcount as usize)
                .map(|i| unsafe { (*perrors.add(i)).0 })
                .collect();
            *locked(&self.got) = Some((dwtransid, hgroup, errs));
            Ok(())
        }

        fn OnCancelComplete(&self, _: u32, _: u32) -> Result<()> {
            Ok(())
        }
    }

    // SAFETY: CoIncrementMTAUsage 幂等；Advise 经 GIT 注册 sink 需 MTA。
    unsafe { CoIncrementMTAUsage() }.expect("CoIncrementMTAUsage");
    let g = new_group();
    let h = add_item_raw(&g, "Bucket Brigade.Int4", 9);
    let got: WriteCapture = Arc::new(Mutex::new(None));
    let sink: IOPCDataCallback = WriteSink {
        got: Arc::clone(&got),
    }
    .into();
    let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
    let iid_dc = IOPCDataCallback::IID;
    // SAFETY: cpc 同进程；iid_dc 有效 GUID。
    let cp = unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
    let sink_unk: IUnknown = sink.cast().expect("cast IUnknown");
    // SAFETY: cp/sink_unk 均为有效 COM 接口。
    let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

    let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
    let values = [crate::data_source::variant_i4(55)];
    let handles = [h];
    let mut cancel_id = 0u32;
    let mut perrors: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: async2 同进程；数组/out 指针有效。
    unsafe {
        async2
            .Write(
                1,
                handles.as_ptr(),
                values.as_ptr(),
                4242,
                &raw mut cancel_id,
                &raw mut perrors,
            )
            .expect("Write");
        assert_ne!(cancel_id, 0, "cancel id 应非 0");
        assert_eq!(*perrors, E_PENDING, "异步写 ppErrors 应为 E_PENDING");
        CoTaskMemFree(Some(perrors.cast()));
    }
    // 等 worker 投递回调（跨线程，最多 2s）。
    let mut received = None;
    for _ in 0..100 {
        // 先取（锁在本语句末释放），再判断——避免 if let 把 guard 延长到整个分支。
        let captured = locked(&got).take();
        if let Some(v) = captured {
            received = Some(v);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (trans, group_h, errs) = received.expect("应收到 OnWriteComplete");
    assert_eq!(trans, 4242, "事务 id 透传");
    assert_eq!(group_h, 0, "hClientGroup 透传");
    assert_eq!(errs, vec![S_OK.0], "逐项 S_OK");

    // 值已落库：同步回读 55。
    let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut rerrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；states/rerrs 由 Read 写入。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            handles.as_ptr(),
            &raw mut states,
            &raw mut rerrs,
        )
        .expect("Read");
        let s = &*states;
        assert_eq!(
            (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
            55,
            "异步写的值应已落库"
        );
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(rerrs.cast()));
    }
}

/// `SetEnable(FALSE)`：GetEnable 回读 false、`Refresh2` 失败；恢复后正常。
#[test]
fn set_enable_gates_callbacks() {
    let g = new_group();
    let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
    // SAFETY: async2 同进程；参数为标量。
    unsafe {
        assert!(
            async2.GetEnable().expect("GetEnable").as_bool(),
            "默认应启用回调"
        );
        async2.SetEnable(false).expect("SetEnable(false)");
        assert!(
            !async2.GetEnable().expect("GetEnable").as_bool(),
            "关闭后 GetEnable 应为 false"
        );
        assert!(
            async2.Refresh2(OPC_DS_DEVICE, 1).is_err(),
            "回调关闭时 Refresh2 应失败"
        );
        async2.SetEnable(true).expect("SetEnable(true)");
        assert!(async2.GetEnable().expect("GetEnable").as_bool());
    }
}

/// `SetDatatypes`：请求 0 或 canonical 类型接受，需要转换的类型/未知 handle 拒绝。
#[test]
fn set_datatypes_accepts_canonical_rejects_conversion() {
    let g = new_group();
    let h = add_item_raw(&g, "Random.Int4", 1);
    let handles = [h, h, h, 9999u32];
    // 0(VT_EMPTY) → 保持 canonical；VT_I4 → 相同；VT_R8 → 需转换；未知 handle → 拒绝。
    let requested = [0u16, VT_I4.0, VT_R8.0, 0u16];
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；数组/out 指针有效。
    unsafe {
        g.SetDatatypes(4, handles.as_ptr(), requested.as_ptr(), &raw mut errs)
            .expect("SetDatatypes");
        assert_eq!(*errs.add(0), S_OK, "VT_EMPTY 保持 canonical");
        assert_eq!(*errs.add(1), S_OK, "与 canonical 相同");
        assert_eq!(*errs.add(2), OPC_E_BADTYPE, "需转换的类型拒绝");
        assert_eq!(*errs.add(3), OPC_E_INVALIDHANDLE, "未知 handle 拒绝");
        CoTaskMemFree(Some(errs.cast()));
    }
}

// ── CreateEnumerator / CloneGroup / EnumConnectionPoints ───────────────

/// `IOPCItemMgt::CreateEnumerator`：枚举 group 内 item 的 id / 句柄 / canonical 类型。
#[test]
fn create_enumerator_returns_item_attributes() {
    use opc_da_client::bindings::da::tagOPCITEMATTRIBUTES;
    let g = new_group();
    let h1 = add_item_raw(&g, "Random.Int4", 11);
    let h2 = add_item_raw(&g, "Random.Real8", 22);
    let iid = IEnumOPCItemAttributes::IID;
    // SAFETY: g 同进程；iid 有效。
    let unk = unsafe { g.CreateEnumerator(&raw const iid) }.expect("CreateEnumerator");
    let iter: IEnumOPCItemAttributes = unk.cast().expect("QI IEnumOPCItemAttributes");

    let mut arr: *mut tagOPCITEMATTRIBUTES = core::ptr::null_mut();
    let mut fetched = 0u32;
    // SAFETY: Next 返回 CoTaskMemAlloc 数组（本测试负责逐项释放）。
    unsafe {
        iter.Next(10, &raw mut arr, &raw mut fetched).expect("Next");
        assert_eq!(fetched, 2, "应枚举到 2 个 item");
        let mut got: Vec<(u32, String, u16)> = Vec::new();
        for i in 0..fetched as usize {
            let a = &*arr.add(i);
            got.push((
                a.hServer,
                pwstr_to_string(a.szItemID),
                a.vtCanonicalDataType,
            ));
            CoTaskMemFree(Some(a.szItemID.0.cast()));
        }
        CoTaskMemFree(Some(arr.cast()));
        assert!(
            got.iter()
                .any(|(h, id, vt)| *h == h1 && id == "Random.Int4" && *vt == VT_I4.0),
            "应含 Random.Int4（VT_I4）: {got:?}"
        );
        assert!(
            got.iter()
                .any(|(h, id, vt)| *h == h2 && id == "Random.Real8" && *vt == VT_R8.0),
            "应含 Random.Real8（VT_R8）: {got:?}"
        );

        // Reset 后重新枚举应仍得到 2 个。
        iter.Reset().expect("Reset");
        iter.Next(10, &raw mut arr, &raw mut fetched)
            .expect("Next after Reset");
        assert_eq!(fetched, 2, "Reset 后应从头枚举");
        for i in 0..fetched as usize {
            CoTaskMemFree(Some((*arr.add(i)).szItemID.0.cast()));
        }
        CoTaskMemFree(Some(arr.cast()));
    }
}

/// `CloneGroup`：复制 group state（周期）与 items 到独立新 group。
#[test]
fn clone_group_copies_state_and_items() {
    use opc_da_client::bindings::da::tagOPCITEMATTRIBUTES;
    let g = new_group();
    let _h = add_item_raw(&g, "Bucket Brigade.Int4", 5);
    let name: Vec<u16> = "copy\0".encode_utf16().collect();
    let gs: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
    let iid = IOPCGroupStateMgt::IID;
    // SAFETY: gs 同进程；name/iid 有效。
    let cloned_unk =
        unsafe { gs.CloneGroup(PCWSTR(name.as_ptr()), &raw const iid) }.expect("CloneGroup");
    let cloned_gs: IOPCGroupStateMgt = cloned_unk.cast().expect("QI IOPCGroupStateMgt");
    let mut rate = 0u32;
    let mut active = BOOL::default();
    let mut nm = PWSTR::null();
    let mut tb = 0i32;
    let mut db = 0.0f32;
    let mut lc = 0u32;
    let mut hc = 0u32;
    let mut hs = 0u32;
    // SAFETY: cloned_gs 同进程；8 个 out 指针有效。
    unsafe {
        cloned_gs
            .GetState(
                &raw mut rate,
                &raw mut active,
                &raw mut nm,
                &raw mut tb,
                &raw mut db,
                &raw mut lc,
                &raw mut hc,
                &raw mut hs,
            )
            .expect("GetState");
        assert_eq!(rate, 1000, "周期应被复制");
        assert_eq!(pwstr_to_string(nm), "copy", "name 用 CloneGroup 的参数");
        CoTaskMemFree(Some(nm.0.cast()));
    }

    // items 也复制：克隆 group 的枚举器看到同一个 item。
    let im: IOPCItemMgt = cloned_unk.cast().expect("QI IOPCItemMgt");
    let iid_enum = IEnumOPCItemAttributes::IID;
    // SAFETY: im 同进程；iid_enum 有效。
    let unk =
        unsafe { im.CreateEnumerator(&raw const iid_enum) }.expect("CreateEnumerator on clone");
    let iter: IEnumOPCItemAttributes = unk.cast().expect("QI IEnumOPCItemAttributes");
    let mut arr: *mut tagOPCITEMATTRIBUTES = core::ptr::null_mut();
    let mut fetched = 0u32;
    // SAFETY: Next 分配数组，本测试释放。
    unsafe {
        iter.Next(10, &raw mut arr, &raw mut fetched).expect("Next");
        assert_eq!(fetched, 1, "克隆 group 应含 1 个 item");
        assert_eq!(
            pwstr_to_string((*arr).szItemID),
            "Bucket Brigade.Int4",
            "item id 应被复制"
        );
        CoTaskMemFree(Some((*arr).szItemID.0.cast()));
        CoTaskMemFree(Some(arr.cast()));
    }
}

/// `EnumConnectionPoints`：group 只暴露 1 个连接点（`IOPCDataCallback`）。
#[test]
fn group_enum_connection_points_lists_data_cp() {
    let g = new_group();
    let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
    // SAFETY: cpc 同进程。
    let en = unsafe { cpc.EnumConnectionPoints() }.expect("EnumConnectionPoints");
    let mut buf: [Option<IConnectionPoint>; 4] = std::array::from_fn(|_| None);
    let mut fetched = 0u32;
    // SAFETY: en 同进程；buf 容量 4。
    let hr = unsafe { en.Next(&mut buf, &raw mut fetched) };
    assert!(hr.is_ok(), "Next 应成功");
    assert_eq!(fetched, 1, "group 只有 1 个连接点");
    assert!(buf[0].is_some(), "应返回有效连接点");
}

// ── IOPCItemDeadbandMgt / IOPCAsyncIO3 ────────────────────────────────

/// `IOPCItemDeadbandMgt`：设置 / 读取 / 清除 per-item deadband；未设置时回退 group 值。
#[test]
fn item_deadband_set_get_clear() {
    let g = new_group();
    let h1 = add_item_raw(&g, "Random.Int4", 1);
    let h2 = add_item_raw(&g, "Random.Real8", 2);
    let db: IOPCItemDeadbandMgt = g.cast().expect("QI IOPCItemDeadbandMgt");

    // 设 h1 = 12.5%。
    let pcts = [12.5f32];
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: db 同进程；数组/out 指针有效。
    unsafe {
        db.SetItemDeadband(1, [h1].as_ptr(), pcts.as_ptr(), &raw mut errs)
            .expect("SetItemDeadband");
        assert_eq!(*errs, S_OK);
        CoTaskMemFree(Some(errs.cast()));
    }

    // 读 [h1, h2]：h1=12.5，h2 回退 group 值（new_group 的 percent_deadband = 0.0）。
    let handles = [h1, h2];
    let mut got: *mut f32 = core::ptr::null_mut();
    let mut errs2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上；out 数组由 GetItemDeadband 分配。
    unsafe {
        db.GetItemDeadband(2, handles.as_ptr(), &raw mut got, &raw mut errs2)
            .expect("GetItemDeadband");
        assert_eq!(*errs2.add(0), S_OK);
        assert_eq!(*errs2.add(1), S_OK);
        assert!((*got.add(0) - 12.5).abs() < f32::EPSILON, "h1 应为 12.5%");
        assert!((*got.add(1) - 0.0).abs() < f32::EPSILON, "h2 回退 group 值");
        CoTaskMemFree(Some(got.cast()));
        CoTaskMemFree(Some(errs2.cast()));
    }

    // 未知 handle → OPC_E_INVALIDHANDLE。
    let mut errs3: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        db.SetItemDeadband(1, [9999u32].as_ptr(), pcts.as_ptr(), &raw mut errs3)
            .expect("SetItemDeadband unknown");
        assert_eq!(*errs3, OPC_E_INVALIDHANDLE);
        CoTaskMemFree(Some(errs3.cast()));
    }

    // 清除后再读：回退 group 值。
    let mut errs4: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        db.ClearItemDeadband(1, [h1].as_ptr(), &raw mut errs4)
            .expect("ClearItemDeadband");
        assert_eq!(*errs4, S_OK);
        CoTaskMemFree(Some(errs4.cast()));
    }
    let mut got2: *mut f32 = core::ptr::null_mut();
    let mut errs5: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        db.GetItemDeadband(1, [h1].as_ptr(), &raw mut got2, &raw mut errs5)
            .expect("GetItemDeadband after clear");
        assert!((*got2 - 0.0).abs() < f32::EPSILON, "清除后应回退 group 值");
        CoTaskMemFree(Some(got2.cast()));
        CoTaskMemFree(Some(errs5.cast()));
    }
}

/// `IOPCAsyncIO3::WriteVQT`：写同步完成、`ppErrors` 全 `E_PENDING`、值已落库。
#[test]
fn async_io3_write_vqt_writes_value() {
    let g = new_group();
    let h = add_item_raw(&g, "Bucket Brigade.Int4", 3);
    let aio3: IOPCAsyncIO3 = g.cast().expect("QI IOPCAsyncIO3");
    let mut value = VARIANT::default();
    // SAFETY: 构造 VT_I4 标量 VARIANT（无堆资源）。
    unsafe {
        (*value.Anonymous.Anonymous).vt = VT_I4;
        (*value.Anonymous.Anonymous).Anonymous.lVal = 88;
    }
    let vqt = [tagOPCITEMVQT {
        vDataValue: value,
        bQualitySpecified: BOOL::from(false),
        wQuality: 0,
        wReserved: 0,
        bTimeStampSpecified: BOOL::from(false),
        dwReserved: 0,
        ftTimeStamp: FILETIME::default(),
    }];
    let handles = [h];
    let mut cancel_id = 0u32;
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: aio3 同进程；数组/out 指针有效。
    unsafe {
        aio3.WriteVQT(
            1,
            handles.as_ptr(),
            vqt.as_ptr(),
            555,
            &raw mut cancel_id,
            &raw mut errs,
        )
        .expect("AsyncIO3::WriteVQT");
        assert_ne!(cancel_id, 0, "cancel id 应非 0");
        assert_eq!(*errs, E_PENDING, "异步写 ppErrors 应为 E_PENDING");
        CoTaskMemFree(Some(errs.cast()));
    }
    // 值已写入：同步回读 88。
    let sync: IOPCSyncIO = g.cast().expect("QI IOPCSyncIO");
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut rerrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sync 同进程；states/rerrs 由 Read 写入。
    unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            handles.as_ptr(),
            &raw mut states,
            &raw mut rerrs,
        )
        .expect("Read");
        let s = &*states;
        assert_eq!(
            (*s.vDataValue.Anonymous.Anonymous).Anonymous.lVal,
            88,
            "WriteVQT 的值应已落库"
        );
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(rerrs.cast()));
    }
}

/// `IOPCAsyncIO3::RefreshMaxAge`：等价 `Refresh2`，返回非 0 cancel id。
#[test]
fn async_io3_refresh_max_age_returns_cancel_id() {
    let g = new_group();
    let _h = add_item_raw(&g, "Random.Int4", 1);
    let aio3: IOPCAsyncIO3 = g.cast().expect("QI IOPCAsyncIO3");
    // SAFETY: aio3 同进程；参数为标量。
    let cancel_id = unsafe { aio3.RefreshMaxAge(500, 777) }.expect("RefreshMaxAge");
    assert_ne!(cancel_id, 0, "应返回非 0 cancel id");
}

/// `IOPCItemSamplingMgt`：采样率设置/读取/清除、缓冲开关往返、未知 handle 拒绝。
#[test]
fn item_sampling_rate_and_buffer_enable() {
    let g = new_group();
    let h1 = add_item_raw(&g, "Random.Int4", 1);
    let sm: IOPCItemSamplingMgt = g.cast().expect("QI IOPCItemSamplingMgt");

    // 设置 250ms：快于 group 周期（1000ms）→ revised 钳到 1000ms。
    let requested = [250u32];
    let mut revised: *mut u32 = core::ptr::null_mut();
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: sm 同进程；数组/out 指针有效。
    unsafe {
        sm.SetItemSamplingRate(
            1,
            [h1].as_ptr(),
            requested.as_ptr(),
            &raw mut revised,
            &raw mut errs,
        )
        .expect("SetItemSamplingRate");
        assert_eq!(*errs, S_OK);
        assert_eq!(*revised, 1000, "低于 group 周期的请求应修订为 1000ms");
        CoTaskMemFree(Some(revised.cast()));
        CoTaskMemFree(Some(errs.cast()));
    }

    // 读取：1000ms（server 采纳值）。
    let mut got: *mut u32 = core::ptr::null_mut();
    let mut errs2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上；out 数组由 GetItemSamplingRate 分配。
    unsafe {
        sm.GetItemSamplingRate(1, [h1].as_ptr(), &raw mut got, &raw mut errs2)
            .expect("GetItemSamplingRate");
        assert_eq!(*errs2, S_OK);
        assert_eq!(*got, 1000, "应回读采纳值 1000ms");
        CoTaskMemFree(Some(got.cast()));
        CoTaskMemFree(Some(errs2.cast()));
    }

    // 未知 handle → OPC_E_INVALIDHANDLE。
    let mut revised_bad: *mut u32 = core::ptr::null_mut();
    let mut errs3: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        sm.SetItemSamplingRate(
            1,
            [9999u32].as_ptr(),
            requested.as_ptr(),
            &raw mut revised_bad,
            &raw mut errs3,
        )
        .expect("SetItemSamplingRate unknown");
        assert_eq!(*errs3, OPC_E_INVALIDHANDLE);
        CoTaskMemFree(Some(revised_bad.cast()));
        CoTaskMemFree(Some(errs3.cast()));
    }

    // 清除 → 读回 0（= 沿用 group 周期）。
    let mut errs4: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        sm.ClearItemSamplingRate(1, [h1].as_ptr(), &raw mut errs4)
            .expect("ClearItemSamplingRate");
        assert_eq!(*errs4, S_OK);
        CoTaskMemFree(Some(errs4.cast()));
    }
    let mut got2: *mut u32 = core::ptr::null_mut();
    let mut errs5: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        sm.GetItemSamplingRate(1, [h1].as_ptr(), &raw mut got2, &raw mut errs5)
            .expect("GetItemSamplingRate after clear");
        assert_eq!(*got2, 0, "清除后应为 0");
        CoTaskMemFree(Some(got2.cast()));
        CoTaskMemFree(Some(errs5.cast()));
    }

    // 缓冲开关往返：默认 true → 关 → 读 false。
    let mut berrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        sm.SetItemBufferEnable(
            1,
            [h1].as_ptr(),
            [BOOL::from(false)].as_ptr(),
            &raw mut berrs,
        )
        .expect("SetItemBufferEnable");
        assert_eq!(*berrs, S_OK);
        CoTaskMemFree(Some(berrs.cast()));
    }
    let mut flags: *mut BOOL = core::ptr::null_mut();
    let mut berrs2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        sm.GetItemBufferEnable(1, [h1].as_ptr(), &raw mut flags, &raw mut berrs2)
            .expect("GetItemBufferEnable");
        assert_eq!(*berrs2, S_OK);
        assert!(!(*flags).as_bool(), "关闭后应回读 false");
        CoTaskMemFree(Some(flags.cast()));
        CoTaskMemFree(Some(berrs2.cast()));
    }
}

// ── A 类修复回归 ──────────────────────────────────────────────────────

/// A3：`SetState` 请求低于服务端下限的周期 → 按 `MIN_UPDATE_RATE_MS` 修订并回读。
#[test]
fn set_state_clamps_update_rate_to_minimum() {
    let g = new_group();
    let mgt: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
    let requested = 1u32;
    let mut revised = 0u32;
    // SAFETY: mgt 同进程；指针有效；其余 in 指针 null=不改。
    unsafe {
        mgt.SetState(
            &raw const requested,
            &raw mut revised,
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
        )
        .expect("SetState");
    }
    assert_eq!(revised, MIN_UPDATE_RATE_MS, "1ms 请求应被修订为最小周期");
    let mut rate = 0u32;
    let mut active = BOOL::default();
    let mut name = PWSTR::null();
    let mut tb = 0i32;
    let mut pd = 0.0f32;
    let mut lc = 0u32;
    let mut hc = 0u32;
    let mut hs = 0u32;
    // SAFETY: mgt 同进程；8 个 out 指针有效。
    unsafe {
        mgt.GetState(
            &raw mut rate,
            &raw mut active,
            &raw mut name,
            &raw mut tb,
            &raw mut pd,
            &raw mut lc,
            &raw mut hc,
            &raw mut hs,
        )
        .expect("GetState");
        assert_eq!(rate, MIN_UPDATE_RATE_MS, "GetState 应回读修订后的周期");
        CoTaskMemFree(Some(name.0.cast()));
    }
}

/// A5：`CloneGroup` 复制 `keep_alive` 与 `enabled`。
#[test]
fn clone_group_copies_keep_alive_and_enabled() {
    let g = new_group();
    let _h = add_item_raw(&g, "Random.Int4", 1);
    let gs2: IOPCGroupStateMgt2 = g.cast().expect("QI IOPCGroupStateMgt2");
    let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
    // SAFETY: 同进程；标量参数。
    unsafe {
        gs2.SetKeepAlive(5000).expect("SetKeepAlive");
        async2.SetEnable(false).expect("SetEnable(false)");
    }
    let gs: IOPCGroupStateMgt = g.cast().expect("QI IOPCGroupStateMgt");
    let name: Vec<u16> = "copy-ka\0".encode_utf16().collect();
    // SAFETY: gs 同进程；name/riid 有效。
    let cloned = unsafe { gs.CloneGroup(PCWSTR(name.as_ptr()), &IOPCGroupStateMgt::IID) }
        .expect("CloneGroup");
    let c_gs2: IOPCGroupStateMgt2 = cloned.cast().expect("QI cloned IOPCGroupStateMgt2");
    let c_async2: IOPCAsyncIO2 = cloned.cast().expect("QI cloned IOPCAsyncIO2");
    // SAFETY: 同上。
    unsafe {
        assert_eq!(
            c_gs2.GetKeepAlive().expect("GetKeepAlive"),
            5000,
            "keep_alive 应被复制"
        );
        assert!(
            !c_async2.GetEnable().expect("GetEnable").as_bool(),
            "enabled 应被复制"
        );
    }
}

/// A2：`Refresh2` 返回的 cancel id 可被 `Cancel2` 取消（取消成功则不再投递回调）。
#[test]
fn cancel2_cancels_refresh2() {
    use windows::Win32::System::Com::IConnectionPointContainer;
    let g = new_group();
    let _h = add_item_raw(&g, "Random.Int4", 1);
    let last: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let last_read: Arc<Mutex<Option<(u32, u32, u32)>>> = Arc::new(Mutex::new(None));
    let sink: IOPCDataCallback = CapturingSink {
        last: Arc::clone(&last),
        last_read: Arc::clone(&last_read),
    }
    .into();
    let cpc: IConnectionPointContainer = g.cast().expect("QI CPC");
    let iid_dc = IOPCDataCallback::IID;
    // SAFETY: cpc 同进程；iid_dc 有效 GUID。
    let cp = unsafe { cpc.FindConnectionPoint(&raw const iid_dc) }.expect("FindConnectionPoint");
    let sink_unk: IUnknown = sink.cast().expect("cast IUnknown");
    // SAFETY: cp/sink_unk 有效。
    let _cookie = unsafe { cp.Advise(&sink_unk) }.expect("Advise");

    let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
    // SAFETY: async2 同进程；标量参数。
    let cancel_id = unsafe { async2.Refresh2(OPC_DS_DEVICE, 4242) }.expect("Refresh2");
    let cancelled = unsafe { async2.Cancel2(cancel_id) };
    if cancelled.is_ok() {
        // 取消成功：确认没有迟到回调。
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            locked(&last).is_none(),
            "已取消的 Refresh2 不应再投递 OnDataChange"
        );
    } else {
        // worker 先完成（极端竞态）：应能等到回调。
        let mut got = false;
        for _ in 0..100 {
            if locked(&last).is_some() {
                got = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(got, "未取消成功的 Refresh2 应投递 OnDataChange");
    }
}

// ── B 类修复回归 ──────────────────────────────────────────────────────

/// B2/B3：额外 in 指针缺失时返回 E_POINTER，且不写出（泄漏）任何 out 数组。
#[test]
fn missing_required_in_pointers_leave_out_null() {
    let g = new_group();
    let h = add_item_raw(&g, "Random.Int4", 1);
    let handles = [h];
    // SAFETY: 下面各调用均传 null 的必需 in 指针（应被拒）；out 指针有效。
    unsafe {
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let r = g.SetDatatypes(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
        assert!(r.is_err());
        assert!(errs.is_null(), "SetDatatypes: 失败时 pperrors 应置 null");

        let sync2: IOPCSyncIO2 = g.cast().expect("QI IOPCSyncIO2");
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let r = sync2.WriteVQT(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
        assert!(r.is_err());
        assert!(errs.is_null(), "WriteVQT: 失败时 pperrors 应置 null");

        let async2: IOPCAsyncIO2 = g.cast().expect("QI IOPCAsyncIO2");
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let mut cancel = 0u32;
        let r = async2.Write(
            1,
            handles.as_ptr(),
            core::ptr::null(),
            7,
            &raw mut cancel,
            &raw mut errs,
        );
        assert!(r.is_err());
        assert!(errs.is_null(), "AsyncIO2::Write: 失败时 pperrors 应置 null");

        let aio3: IOPCAsyncIO3 = g.cast().expect("QI IOPCAsyncIO3");
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let mut cancel = 0u32;
        let r = aio3.WriteVQT(
            1,
            handles.as_ptr(),
            core::ptr::null(),
            8,
            &raw mut cancel,
            &raw mut errs,
        );
        assert!(r.is_err());
        assert!(
            errs.is_null(),
            "AsyncIO3::WriteVQT: 失败时 pperrors 应置 null"
        );

        let db: IOPCItemDeadbandMgt = g.cast().expect("QI IOPCItemDeadbandMgt");
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let r = db.SetItemDeadband(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
        assert!(r.is_err());
        assert!(errs.is_null(), "SetItemDeadband: 失败时 pperrors 应置 null");

        let sm: IOPCItemSamplingMgt = g.cast().expect("QI IOPCItemSamplingMgt");
        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let mut revised: *mut u32 = core::ptr::null_mut();
        let r = sm.SetItemSamplingRate(
            1,
            handles.as_ptr(),
            core::ptr::null(),
            &raw mut revised,
            &raw mut errs,
        );
        assert!(r.is_err());
        assert!(errs.is_null() && revised.is_null());

        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let r = sm.GetItemSamplingRate(1, handles.as_ptr(), core::ptr::null_mut(), &raw mut errs);
        assert!(r.is_err());
        assert!(errs.is_null());

        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let r = sm.SetItemBufferEnable(1, handles.as_ptr(), core::ptr::null(), &raw mut errs);
        assert!(r.is_err());
        assert!(errs.is_null());

        let mut errs: *mut HRESULT = core::ptr::null_mut();
        let r = sm.GetItemBufferEnable(1, handles.as_ptr(), core::ptr::null_mut(), &raw mut errs);
        assert!(r.is_err());
        assert!(errs.is_null());
    }
}

/// B6：NaN deadband 被逐项拒绝（E_INVALIDARG），不写入。
#[test]
fn item_deadband_rejects_nan() {
    let g = new_group();
    let h = add_item_raw(&g, "Random.Int4", 1);
    let db: IOPCItemDeadbandMgt = g.cast().expect("QI IOPCItemDeadbandMgt");
    let pcts = [f32::NAN];
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: g 同进程；数组/out 指针有效。
    unsafe {
        db.SetItemDeadband(1, [h].as_ptr(), pcts.as_ptr(), &raw mut errs)
            .expect("SetItemDeadband");
        assert_eq!(*errs, E_INVALIDARG, "NaN 应被拒");
        CoTaskMemFree(Some(errs.cast()));
    }
    let mut got: *mut f32 = core::ptr::null_mut();
    let mut errs2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: 同上。
    unsafe {
        db.GetItemDeadband(1, [h].as_ptr(), &raw mut got, &raw mut errs2)
            .expect("GetItemDeadband");
        assert!(
            (*got - 0.0).abs() < f32::EPSILON,
            "NaN 不应写入（仍为 group 值）"
        );
        CoTaskMemFree(Some(got.cast()));
        CoTaskMemFree(Some(errs2.cast()));
    }
}
