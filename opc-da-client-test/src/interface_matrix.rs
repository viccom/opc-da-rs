//! DA 2.0/3.0 接口方法覆盖矩阵（raw COM，真实 server + client bindings）。
//!
//! 目标不是重测业务值，而是**逐一调用仓库实现的 DA 2.0/3.0 接口方法**，输出
//! `✓/✗` 矩阵；无法通过当前 client/harness 触达的方法显式列为未覆盖。
//!
//! 运行：`cargo run -p opc-da-client-test -- matrix`
//! 前置：`opc-da-server.exe` 已注册（`/RegServer`），matrix 会 spawn 一个 sim 实例。

#![allow(
    clippy::undocumented_unsafe_blocks,
    clippy::too_many_lines,
    clippy::inline_always,
    clippy::ref_as_ptr
)] // raw COM 测试矩阵：逐调用 SAFETY 注释会淹没矩阵本身

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use opc_da_client::bindings::comn::{IOPCCommon, IOPCShutdown, IOPCShutdown_Impl};
use opc_da_client::bindings::da::{
    IEnumOPCItemAttributes, IOPCAsyncIO2, IOPCAsyncIO3, IOPCBrowse, IOPCBrowseServerAddressSpace,
    IOPCDataCallback, IOPCDataCallback_Impl, IOPCGroupStateMgt, IOPCGroupStateMgt2,
    IOPCItemDeadbandMgt, IOPCItemIO, IOPCItemMgt, IOPCItemProperties, IOPCItemSamplingMgt,
    IOPCPublicGroupStateMgt, IOPCServer, IOPCServerPublicGroups, IOPCSyncIO, IOPCSyncIO2,
    OPC_DS_CACHE, OPC_DS_DEVICE, OPC_LEAF, OPC_PROPERTY_ACCESS_RIGHTS, OPC_PROPERTY_DATATYPE,
    OPC_PROPERTY_QUALITY, OPC_PROPERTY_VALUE, OPC_STATUS_RUNNING, tagOPCBROWSEDIRECTION,
    tagOPCBROWSEELEMENT, tagOPCENUMSCOPE, tagOPCITEMATTRIBUTES, tagOPCITEMDEF,
    tagOPCITEMPROPERTIES, tagOPCITEMRESULT, tagOPCITEMSTATE, tagOPCITEMVQT,
};
use windows::Win32::Foundation::{E_INVALIDARG, FILETIME, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, CLSIDFromProgID, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IConnectionPoint, IConnectionPointContainer, IEnumString,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4, VariantClear};
use windows::core::{
    BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Result as WinResult, implement,
};

use crate::report::probe;
use crate::server_proc::{ServerChild, server_exe_path};

const HOST_PROGID: &str = "opc-da-rs.Server.1";

pub async fn run_matrix() -> Result<()> {
    println!("=== DA 2.0/3.0 interface matrix（raw COM）===\n");
    let child = ServerChild::spawn(&server_exe_path(), "sim", 10, 10, 1000)?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (passed, failed) = tokio::task::spawn_blocking(run_raw_matrix).await??;
    drop(child);
    println!("\n=== matrix 汇总: {passed} passed, {failed} failed ===");
    if failed > 0 {
        anyhow::bail!("{failed} 个接口探针失败");
    }
    Ok(())
}

fn run_raw_matrix() -> Result<(u32, u32)> {
    // SAFETY: 测试线程入 MTA；与 COM 对象同线程生命周期，末尾 CoUninitialize。
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
    let result = run_inner();
    // SAFETY: 匹配 CoInitializeEx；run_inner 的 COM 接口已离开作用域。
    unsafe { CoUninitialize() };
    result
}

fn run_inner() -> Result<(u32, u32)> {
    let progid = std::env::var("OPC_DA_SERVER_PROGID").unwrap_or_else(|_| HOST_PROGID.into());
    let clsid = clsid_from_progid(&progid)?;
    // SAFETY: CLSID 来自 CLSIDFromProgID；LocalServer 已注册。
    let server: IOPCServer =
        unsafe { CoCreateInstance(&raw const clsid, None, CLSCTX_LOCAL_SERVER) }
            .with_context(|| format!("CoCreateInstance({progid})"))?;
    let (mut passed, mut failed) = (0u32, 0u32);

    // ── IOPCServer ────────────────────────────────────────────────────────
    let status_ptr = unsafe { server.GetStatus() }?;
    // SAFETY: GetStatus 返回 CoTaskMem 结构，调用方释放。
    unsafe {
        let st = &*status_ptr;
        probe(
            &mut passed,
            &mut failed,
            "IOPCServer::GetStatus",
            st.dwServerState == OPC_STATUS_RUNNING,
            &format!("state={:?} groups={}", st.dwServerState, st.dwGroupCount),
        );
        CoTaskMemFree(Some(st.szVendorInfo.0.cast()));
        CoTaskMemFree(Some(status_ptr.cast()));
    }

    let server_err = unsafe { server.GetErrorString(E_INVALIDARG, 0) };
    let server_err_ok = server_err
        .as_ref()
        .is_ok_and(|p| !p.is_null() && !pwstr_to_string(*p).is_empty());
    if let Ok(p) = server_err
        && !p.is_null()
    {
        unsafe { CoTaskMemFree(Some(p.0.cast())) };
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCServer::GetErrorString",
        server_err_ok,
        "",
    );

    let group_name = wide("matrix-group");
    let mut h_server = 0u32;
    let mut revised = 0u32;
    let mut group_unk: Option<IUnknown> = None;
    // SAFETY: server 同进程（proxy）；out 指针有效；riid=IOPCItemMgt。
    let add = unsafe {
        server.AddGroup(
            PCWSTR(group_name.as_ptr()),
            true,
            500,
            7,
            core::ptr::null(),
            core::ptr::null(),
            0,
            &raw mut h_server,
            &raw mut revised,
            &IOPCItemMgt::IID,
            &raw mut group_unk,
        )
    };
    probe(
        &mut passed,
        &mut failed,
        "IOPCServer::AddGroup",
        add.is_ok() && group_unk.is_some() && h_server != 0,
        &format!("h={h_server} revised={revised}"),
    );
    let group = group_unk.context("AddGroup 未返回 group")?;

    // SAFETY: server proxy；riid=IOPCItemMgt。
    let by_name = unsafe { server.GetGroupByName(PCWSTR(group_name.as_ptr()), &IOPCItemMgt::IID) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCServer::GetGroupByName",
        by_name.is_ok(),
        &format!("{:?}", by_name.as_ref().err().map(ToString::to_string)),
    );

    let iid_enum = IEnumString::IID;
    // SAFETY: server proxy；scope=private。
    let group_enum =
        unsafe { server.CreateGroupEnumerator(tagOPCENUMSCOPE(1), &raw const iid_enum) };
    if let Ok(unk) = group_enum {
        let en: IEnumString = unk.cast()?;
        let enum_ops = unsafe { en.Reset().is_ok() && en.Skip(0).is_ok() && en.Clone().is_ok() };
        probe(
            &mut passed,
            &mut failed,
            "IEnumString::Reset/Skip/Clone",
            enum_ops,
            "",
        );
        let n = collect_strings(&en);
        probe(
            &mut passed,
            &mut failed,
            "IOPCServer::CreateGroupEnumerator",
            !n.is_empty(),
            &format!("{} names", n.len()),
        );
    } else {
        probe(
            &mut passed,
            &mut failed,
            "IOPCServer::CreateGroupEnumerator",
            false,
            "call failed",
        );
    }

    // ── IOPCCommon ────────────────────────────────────────────────────────
    let common: IOPCCommon = server.cast()?;
    let set_loc = unsafe { common.SetLocaleID(1033) };
    let get_loc = unsafe { common.GetLocaleID() };
    probe(
        &mut passed,
        &mut failed,
        "IOPCCommon::Set/GetLocaleID",
        set_loc.is_ok() && get_loc == Ok(1033),
        &format!("{get_loc:?}"),
    );
    let mut lcount = 0u32;
    let mut lptr: *mut u32 = core::ptr::null_mut();
    let q = unsafe { common.QueryAvailableLocaleIDs(&raw mut lcount, &raw mut lptr) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCCommon::QueryAvailableLocaleIDs",
        q.is_ok() && lcount >= 1 && !lptr.is_null(),
        &format!("count={lcount}"),
    );
    if !lptr.is_null() {
        unsafe { CoTaskMemFree(Some(lptr.cast())) };
    }
    let set_name = unsafe { common.SetClientName(PCWSTR(wide("matrix-client").as_ptr())) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCCommon::SetClientName",
        set_name.is_ok(),
        "",
    );
    let err_str = unsafe { common.GetErrorString(S_OK) };
    let err_ok = err_str
        .as_ref()
        .is_ok_and(|p| !p.is_null() && pwstr_to_string(*p) == "Success");
    if let Ok(p) = err_str
        && !p.is_null()
    {
        unsafe { CoTaskMemFree(Some(p.0.cast())) };
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCCommon::GetErrorString",
        err_ok,
        "",
    );

    // ── IOPCItemProperties ────────────────────────────────────────────────
    let props: IOPCItemProperties = server.cast()?;
    let item = wide("Random.Int4");
    let mut pc = 0u32;
    let mut pids: *mut u32 = core::ptr::null_mut();
    let mut descs: *mut PWSTR = core::ptr::null_mut();
    let mut vts: *mut u16 = core::ptr::null_mut();
    // SAFETY: proxy；out 指针有效。
    let query = unsafe {
        props.QueryAvailableProperties(
            PCWSTR(item.as_ptr()),
            &raw mut pc,
            &raw mut pids,
            &raw mut descs,
            &raw mut vts,
        )
    };
    probe(
        &mut passed,
        &mut failed,
        "IOPCItemProperties::QueryAvailableProperties",
        query.is_ok() && pc >= 4,
        &format!("{pc} props"),
    );
    if !pids.is_null() {
        // SAFETY: QueryAvailableProperties 返回 pc 个 descs 槽；逐个释放。
        unsafe {
            for i in 0..pc as usize {
                if !descs.is_null() && !(*descs.add(i)).is_null() {
                    CoTaskMemFree(Some((*descs.add(i)).0.cast()));
                }
            }
        }
        unsafe {
            CoTaskMemFree(Some(pids.cast()));
            CoTaskMemFree(Some(descs.cast()));
            CoTaskMemFree(Some(vts.cast()));
        }
    }
    let ids = [
        OPC_PROPERTY_DATATYPE,
        OPC_PROPERTY_VALUE,
        OPC_PROPERTY_QUALITY,
        OPC_PROPERTY_ACCESS_RIGHTS,
    ];
    let mut vals: *mut VARIANT = core::ptr::null_mut();
    let mut perrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；ids/out 指针有效。
    let get_props = unsafe {
        props.GetItemProperties(
            PCWSTR(item.as_ptr()),
            u32::try_from(ids.len()).unwrap_or(u32::MAX),
            ids.as_ptr(),
            &raw mut vals,
            &raw mut perrs,
        )
    };
    let get_ok = get_props.is_ok() && !vals.is_null() && !perrs.is_null();
    if !vals.is_null() {
        unsafe {
            for i in 0..ids.len() {
                let _ = VariantClear(vals.add(i));
            }
            CoTaskMemFree(Some(vals.cast()));
            CoTaskMemFree(Some(perrs.cast()));
        }
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCItemProperties::GetItemProperties",
        get_ok,
        "",
    );
    let mut new_ids: *mut PWSTR = core::ptr::null_mut();
    let mut lerrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；pids/out 指针有效。
    let lookup = unsafe {
        props.LookupItemIDs(
            PCWSTR(item.as_ptr()),
            2,
            [OPC_PROPERTY_VALUE, OPC_PROPERTY_QUALITY].as_ptr(),
            &raw mut new_ids,
            &raw mut lerrs,
        )
    };
    let lookup_ok = lookup.is_ok() && !new_ids.is_null();
    if !new_ids.is_null() {
        unsafe {
            for i in 0..2 {
                CoTaskMemFree(Some((*new_ids.add(i)).0.cast()));
            }
            CoTaskMemFree(Some(new_ids.cast()));
            CoTaskMemFree(Some(lerrs.cast()));
        }
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCItemProperties::LookupItemIDs",
        lookup_ok,
        "",
    );

    // ── IOPCBrowseServerAddressSpace ──────────────────────────────────────
    let bas: IOPCBrowseServerAddressSpace = server.cast()?;
    let org = unsafe { bas.QueryOrganization() };
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowseServerAddressSpace::QueryOrganization",
        org.is_ok(),
        &format!("{org:?}"),
    );
    let empty = wide("");
    let change =
        unsafe { bas.ChangeBrowsePosition(tagOPCBROWSEDIRECTION(1), PCWSTR(empty.as_ptr())) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowseServerAddressSpace::ChangeBrowsePosition",
        change.is_ok(),
        &format!("{change:?}"),
    );
    let browse_ids = unsafe { bas.BrowseOPCItemIDs(OPC_LEAF, PCWSTR(empty.as_ptr()), 0, 0) };
    let browse_ok = browse_ids
        .as_ref()
        .is_ok_and(|en| !collect_strings(en).is_empty());
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowseServerAddressSpace::BrowseOPCItemIDs",
        browse_ok,
        &format!("{browse_ids:?}"),
    );
    let gid = unsafe { bas.GetItemID(PCWSTR(item.as_ptr())) };
    let gid_ok = gid.as_ref().is_ok_and(|p| !p.is_null());
    if let Ok(p) = gid
        && !p.is_null()
    {
        unsafe { CoTaskMemFree(Some(p.0.cast())) };
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowseServerAddressSpace::GetItemID",
        gid_ok,
        "",
    );
    let ap = unsafe { bas.BrowseAccessPaths(PCWSTR(item.as_ptr())) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowseServerAddressSpace::BrowseAccessPaths",
        ap.is_ok(),
        "",
    );

    // ── DA3 IOPCBrowse / IOPCItemIO ───────────────────────────────────────
    let browse: IOPCBrowse = server.cast()?;
    let mut cp = PWSTR::null();
    let mut more = BOOL::default();
    let mut count = 0u32;
    let mut elems: *mut tagOPCBROWSEELEMENT = core::ptr::null_mut();
    // SAFETY: proxy；参数/out 指针有效。
    let br = unsafe {
        browse.Browse(
            PCWSTR(empty.as_ptr()),
            &raw mut cp,
            0,
            opc_da_client::bindings::da::OPC_BROWSE_FILTER_ALL,
            PCWSTR(empty.as_ptr()),
            PCWSTR(empty.as_ptr()),
            false,
            false,
            &[],
            &raw mut more,
            &raw mut count,
            &raw mut elems,
        )
    };
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowse::Browse",
        br.is_ok() && count > 0,
        &format!("{br:?} count={count}"),
    );
    unsafe { free_browse(elems, count) };
    if !cp.is_null() {
        unsafe { CoTaskMemFree(Some(cp.0.cast())) };
    }
    let ids_prop = [OPC_PROPERTY_DATATYPE, OPC_PROPERTY_VALUE];
    let mut blocks: *mut tagOPCITEMPROPERTIES = core::ptr::null_mut();
    // SAFETY: proxy；ids/out 有效。
    let gp = unsafe {
        browse.GetProperties(
            1,
            [PCWSTR(item.as_ptr())].as_ptr(),
            true,
            &ids_prop,
            &raw mut blocks,
        )
    };
    let gp_ok = gp.is_ok() && !blocks.is_null();
    if !blocks.is_null() {
        unsafe { free_property_blocks(blocks, 1) };
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCBrowse::GetProperties",
        gp_ok,
        "",
    );

    let item_io: IOPCItemIO = server.cast()?;
    let mut io_vals: *mut VARIANT = core::ptr::null_mut();
    let mut io_q: *mut u16 = core::ptr::null_mut();
    let mut io_ts: *mut FILETIME = core::ptr::null_mut();
    let mut io_err: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；out 指针有效。
    let io_read = unsafe {
        item_io.Read(
            1,
            [PCWSTR(item.as_ptr())].as_ptr(),
            [500u32].as_ptr(),
            &raw mut io_vals,
            &raw mut io_q,
            &raw mut io_ts,
            &raw mut io_err,
        )
    };
    if !io_vals.is_null() {
        unsafe {
            let _ = VariantClear(io_vals);
            CoTaskMemFree(Some(io_vals.cast()));
            CoTaskMemFree(Some(io_q.cast()));
            CoTaskMemFree(Some(io_ts.cast()));
            CoTaskMemFree(Some(io_err.cast()));
        }
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCItemIO::Read",
        io_read.is_ok(),
        &format!("{io_read:?}"),
    );
    let io_value = variant_i4(5);
    let io_vqt = [tagOPCITEMVQT {
        vDataValue: io_value,
        bQualitySpecified: BOOL::from(false),
        wQuality: 0,
        wReserved: 0,
        bTimeStampSpecified: BOOL::from(false),
        dwReserved: 0,
        ftTimeStamp: FILETIME::default(),
    }];
    let mut io_w_err: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；write Bucket Brigade 可写。
    let io_write = unsafe {
        item_io.WriteVQT(
            1,
            [PCWSTR(wide("Bucket Brigade.Int4").as_ptr())].as_ptr(),
            io_vqt.as_ptr(),
            &raw mut io_w_err,
        )
    };
    if !io_w_err.is_null() {
        unsafe { CoTaskMemFree(Some(io_w_err.cast())) };
    }
    probe(
        &mut passed,
        &mut failed,
        "IOPCItemIO::WriteVQT",
        io_write.is_ok(),
        "",
    );

    // ── 后续 group/接口 ───────────────────────────────────────────────────
    run_group_matrix(&group, &mut passed, &mut failed)?;

    // IOPCShutdown connection point on the Server object (Advise/Unadvise; callback only on shutdown).
    let server_cpc: IConnectionPointContainer = server.cast()?;
    let scp = unsafe { server_cpc.FindConnectionPoint(&IOPCShutdown::IID) };
    if let Ok(scp) = scp {
        let sink: IOPCShutdown = ShutdownSink.into();
        let unk: IUnknown = sink.cast()?;
        let c = unsafe { scp.Advise(&unk) };
        let ok = c.is_ok();
        if let Ok(c) = c {
            let _ = unsafe { scp.Unadvise(c) };
        }
        probe(
            &mut passed,
            &mut failed,
            "IOPCShutdown connection point Advise/Unadvise",
            ok,
            "ShutdownRequest 需进程关停触发（未覆盖）",
        );
    } else {
        probe(
            &mut passed,
            &mut failed,
            "IOPCShutdown FindConnectionPoint",
            false,
            "",
        );
    }

    // ── IOPCServerPublicGroups / RemoveGroup ──────────────────────────────
    let spg: IOPCServerPublicGroups = server.cast()?;
    let missing = unsafe {
        spg.GetPublicGroupByName(PCWSTR(wide("no-such-public").as_ptr()), &IOPCItemMgt::IID)
    };
    probe(
        &mut passed,
        &mut failed,
        "IOPCServerPublicGroups::GetPublicGroupByName (missing)",
        missing.is_err(),
        "",
    );
    let public_found =
        unsafe { spg.GetPublicGroupByName(PCWSTR(group_name.as_ptr()), &IOPCItemMgt::IID) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCServerPublicGroups::GetPublicGroupByName (public)",
        public_found.is_ok(),
        "",
    );
    let remove_pub = unsafe { spg.RemovePublicGroup(h_server, true) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCServerPublicGroups::RemovePublicGroup",
        remove_pub.is_ok(),
        "",
    );
    let remove = unsafe { server.RemoveGroup(h_server, true) };
    probe(
        &mut passed,
        &mut failed,
        "IOPCServer::RemoveGroup",
        remove.is_ok(),
        "",
    );
    Ok((passed, failed))
}

// ── group matrix ─────────────────────────────────────────────────────────

fn run_group_matrix(group: &IUnknown, passed: &mut u32, failed: &mut u32) -> Result<()> {
    let im: IOPCItemMgt = group.cast()?;
    let item_id = wide("Random.Int4");
    let item2_id = wide("Random.Real8");
    let writable_id = wide("Bucket Brigade.Int4");
    let name_w = wide("matrix-group");

    // ValidateItems.
    let defs = [make_def(&item_id, 1, true), make_def(&writable_id, 2, true)];
    let mut vr: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut ve: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；defs/out 有效。
    let val = unsafe { im.ValidateItems(2, defs.as_ptr(), true, &raw mut vr, &raw mut ve) };
    probe(
        passed,
        failed,
        "IOPCItemMgt::ValidateItems",
        val.is_ok() && !vr.is_null(),
        "",
    );
    unsafe { free_item_results(vr, 2) };
    unsafe { CoTaskMemFree(Some(ve.cast())) };

    // AddItems (3 items).
    let defs = [
        make_def(&item_id, 100, true),
        make_def(&item2_id, 200, true),
        make_def(&writable_id, 300, true),
    ];
    let mut ar: *mut tagOPCITEMRESULT = core::ptr::null_mut();
    let mut ae: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；defs/out 有效。
    let add = unsafe { im.AddItems(3, defs.as_ptr(), &raw mut ar, &raw mut ae) };
    let add_ok = add.is_ok() && !ar.is_null() && !ae.is_null();
    let mut hs = [0u32; 3];
    if add_ok {
        // SAFETY: arrays contain 3 items.
        unsafe {
            for (i, h) in hs.iter_mut().enumerate() {
                *h = (*ar.add(i)).hServer;
            }
        }
    }
    probe(
        passed,
        failed,
        "IOPCItemMgt::AddItems",
        add_ok && hs.iter().all(|&h| h != 0),
        "",
    );
    unsafe {
        free_item_results(ar, 3);
        CoTaskMemFree(Some(ae.cast()));
    }

    // SetActiveState / SetClientHandles / SetDatatypes.
    let mut e: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；arrays/out 有效。
    let sas = unsafe { im.SetActiveState(1, [hs[0]].as_ptr(), false, &raw mut e) };
    probe(
        passed,
        failed,
        "IOPCItemMgt::SetActiveState",
        sas.is_ok() && !e.is_null(),
        "",
    );
    unsafe { CoTaskMemFree(Some(e.cast())) };
    let _sas = unsafe { im.SetActiveState(1, [hs[0]].as_ptr(), true, &raw mut e) };
    unsafe { CoTaskMemFree(Some(e.cast())) };
    let sch = unsafe { im.SetClientHandles(1, [hs[0]].as_ptr(), [101].as_ptr(), &raw mut e) };
    probe(
        passed,
        failed,
        "IOPCItemMgt::SetClientHandles",
        sch.is_ok() && !e.is_null(),
        "",
    );
    unsafe { CoTaskMemFree(Some(e.cast())) };
    let sdt = unsafe { im.SetDatatypes(1, [hs[0]].as_ptr(), [VT_I4.0].as_ptr(), &raw mut e) };
    probe(passed, failed, "IOPCItemMgt::SetDatatypes", sdt.is_ok(), "");
    unsafe { CoTaskMemFree(Some(e.cast())) };

    // CreateEnumerator + enum methods.
    let iid = IEnumOPCItemAttributes::IID;
    let enum_unk = unsafe { im.CreateEnumerator(&raw const iid) };
    if let Ok(unk) = enum_unk {
        let en: IEnumOPCItemAttributes = unk.cast()?;
        let mut attrs: *mut tagOPCITEMATTRIBUTES = core::ptr::null_mut();
        let mut fetched = 0u32;
        // SAFETY: enum proxy；celt=1/out 有效。
        let next = unsafe { en.Next(1, &raw mut attrs, &raw mut fetched) };
        probe(
            passed,
            failed,
            "IOPCItemMgt::CreateEnumerator / IEnumOPCItemAttributes::Next",
            next.is_ok() && fetched == 1 && !attrs.is_null(),
            "",
        );
        probe(
            passed,
            failed,
            "IEnumOPCItemAttributes::Reset/Skip/Clone",
            unsafe { en.Reset().is_ok() && en.Skip(0).is_ok() && en.Clone().is_ok() },
            "",
        );
        if !attrs.is_null() {
            unsafe {
                let a = &*attrs;
                CoTaskMemFree(Some(a.szItemID.0.cast()));
                CoTaskMemFree(Some(attrs.cast()));
            }
        }
    } else {
        probe(passed, failed, "IOPCItemMgt::CreateEnumerator", false, "");
    }

    // Group state.
    let gs: IOPCGroupStateMgt = group.cast()?;
    let mut rate = 0u32;
    let mut active = BOOL::default();
    let mut gname = PWSTR::null();
    let mut tb = 0i32;
    let mut pd = 0.0f32;
    let mut lc = 0u32;
    let mut hc = 0u32;
    let mut hsg = 0u32;
    // SAFETY: proxy；out 指针有效。
    let get_state = unsafe {
        gs.GetState(
            &raw mut rate,
            &raw mut active,
            &raw mut gname,
            &raw mut tb,
            &raw mut pd,
            &raw mut lc,
            &raw mut hc,
            &raw mut hsg,
        )
    };
    probe(
        passed,
        failed,
        "IOPCGroupStateMgt::GetState",
        get_state.is_ok(),
        &format!("rate={rate}"),
    );
    unsafe { CoTaskMemFree(Some(gname.0.cast())) };
    let requested = 750u32;
    let mut new_rate = 0u32;
    // SAFETY: proxy；指针有效。
    let set_state = unsafe {
        gs.SetState(
            &raw const requested,
            &raw mut new_rate,
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
            core::ptr::null(),
        )
    };
    probe(
        passed,
        failed,
        "IOPCGroupStateMgt::SetState",
        set_state.is_ok() && new_rate >= 100,
        &format!("revised={new_rate}"),
    );
    let set_name = unsafe { gs.SetName(PCWSTR(name_w.as_ptr())) };
    probe(
        passed,
        failed,
        "IOPCGroupStateMgt::SetName",
        set_name.is_ok(),
        "",
    );
    let clone_name = wide("matrix-clone");
    let clone = unsafe { gs.CloneGroup(PCWSTR(clone_name.as_ptr()), &IOPCGroupStateMgt::IID) };
    probe(
        passed,
        failed,
        "IOPCGroupStateMgt::CloneGroup",
        clone.is_ok(),
        "",
    );
    drop(clone);

    // SyncIO / SyncIO2.
    let sync: IOPCSyncIO = group.cast()?;
    let mut states: *mut tagOPCITEMSTATE = core::ptr::null_mut();
    let mut serrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；hs/out 有效。
    let read = unsafe {
        sync.Read(
            OPC_DS_DEVICE,
            1,
            [hs[0]].as_ptr(),
            &raw mut states,
            &raw mut serrs,
        )
    };
    probe(
        passed,
        failed,
        "IOPCSyncIO::Read",
        read.is_ok() && !states.is_null(),
        "",
    );
    unsafe {
        if !states.is_null() {
            let _ = VariantClear(&raw mut (*states).vDataValue);
        }
        CoTaskMemFree(Some(states.cast()));
        CoTaskMemFree(Some(serrs.cast()));
    }
    let value = variant_i4(42);
    let mut werrs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；hs/value/out 有效。
    let write = unsafe { sync.Write(1, [hs[2]].as_ptr(), &raw const value, &raw mut werrs) };
    probe(
        passed,
        failed,
        "IOPCSyncIO::Write",
        write.is_ok() && !werrs.is_null(),
        "",
    );
    unsafe { CoTaskMemFree(Some(werrs.cast())) };

    let sync2: IOPCSyncIO2 = group.cast()?;
    let mut v2: *mut VARIANT = core::ptr::null_mut();
    let mut q2: *mut u16 = core::ptr::null_mut();
    let mut t2: *mut FILETIME = core::ptr::null_mut();
    let mut e2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；hs/maxage/out 有效。
    let rm = unsafe {
        sync2.ReadMaxAge(
            1,
            [hs[0]].as_ptr(),
            [500u32].as_ptr(),
            &raw mut v2,
            &raw mut q2,
            &raw mut t2,
            &raw mut e2,
        )
    };
    probe(passed, failed, "IOPCSyncIO2::ReadMaxAge", rm.is_ok(), "");
    unsafe {
        if !v2.is_null() {
            let _ = VariantClear(v2);
        }
        CoTaskMemFree(Some(v2.cast()));
        CoTaskMemFree(Some(q2.cast()));
        CoTaskMemFree(Some(t2.cast()));
        CoTaskMemFree(Some(e2.cast()));
    }
    let wvqt = [tagOPCITEMVQT {
        vDataValue: variant_i4(43),
        bQualitySpecified: BOOL::from(false),
        wQuality: 0,
        wReserved: 0,
        bTimeStampSpecified: BOOL::from(false),
        dwReserved: 0,
        ftTimeStamp: FILETIME::default(),
    }];
    let mut we2: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；hs/vqt/out 有效。
    let wv = unsafe { sync2.WriteVQT(1, [hs[2]].as_ptr(), wvqt.as_ptr(), &raw mut we2) };
    probe(passed, failed, "IOPCSyncIO2::WriteVQT", wv.is_ok(), "");
    unsafe { CoTaskMemFree(Some(we2.cast())) };

    // Deadband / Sampling.
    let db: IOPCItemDeadbandMgt = group.cast()?;
    let pct = [12.5f32];
    let mut de: *mut HRESULT = core::ptr::null_mut();
    let sdb = unsafe { db.SetItemDeadband(1, [hs[0]].as_ptr(), pct.as_ptr(), &raw mut de) };
    probe(
        passed,
        failed,
        "IOPCItemDeadbandMgt::SetItemDeadband",
        sdb.is_ok(),
        "",
    );
    unsafe { CoTaskMemFree(Some(de.cast())) };
    let mut dout: *mut f32 = core::ptr::null_mut();
    let mut de2: *mut HRESULT = core::ptr::null_mut();
    let gdb = unsafe { db.GetItemDeadband(1, [hs[0]].as_ptr(), &raw mut dout, &raw mut de2) };
    probe(
        passed,
        failed,
        "IOPCItemDeadbandMgt::GetItemDeadband",
        gdb.is_ok() && !dout.is_null(),
        "",
    );
    unsafe {
        CoTaskMemFree(Some(dout.cast()));
        CoTaskMemFree(Some(de2.cast()));
    }
    let mut de3: *mut HRESULT = core::ptr::null_mut();
    let cdb = unsafe { db.ClearItemDeadband(1, [hs[0]].as_ptr(), &raw mut de3) };
    probe(
        passed,
        failed,
        "IOPCItemDeadbandMgt::ClearItemDeadband",
        cdb.is_ok(),
        "",
    );
    unsafe { CoTaskMemFree(Some(de3.cast())) };

    let sm: IOPCItemSamplingMgt = group.cast()?;
    let req = [250u32];
    let mut srev: *mut u32 = core::ptr::null_mut();
    let mut se: *mut HRESULT = core::ptr::null_mut();
    let ssr = unsafe {
        sm.SetItemSamplingRate(
            1,
            [hs[0]].as_ptr(),
            req.as_ptr(),
            &raw mut srev,
            &raw mut se,
        )
    };
    probe(
        passed,
        failed,
        "IOPCItemSamplingMgt::SetItemSamplingRate",
        ssr.is_ok() && !srev.is_null(),
        "",
    );
    unsafe {
        CoTaskMemFree(Some(srev.cast()));
        CoTaskMemFree(Some(se.cast()));
    }
    let mut gout: *mut u32 = core::ptr::null_mut();
    let mut se2: *mut HRESULT = core::ptr::null_mut();
    let gsr = unsafe { sm.GetItemSamplingRate(1, [hs[0]].as_ptr(), &raw mut gout, &raw mut se2) };
    probe(
        passed,
        failed,
        "IOPCItemSamplingMgt::GetItemSamplingRate",
        gsr.is_ok() && !gout.is_null(),
        "",
    );
    unsafe {
        CoTaskMemFree(Some(gout.cast()));
        CoTaskMemFree(Some(se2.cast()));
    }
    let mut se3: *mut HRESULT = core::ptr::null_mut();
    let csr = unsafe { sm.ClearItemSamplingRate(1, [hs[0]].as_ptr(), &raw mut se3) };
    probe(
        passed,
        failed,
        "IOPCItemSamplingMgt::ClearItemSamplingRate",
        csr.is_ok(),
        "",
    );
    unsafe { CoTaskMemFree(Some(se3.cast())) };
    let enable = [BOOL::from(true)];
    let mut se4: *mut HRESULT = core::ptr::null_mut();
    let sbe = unsafe { sm.SetItemBufferEnable(1, [hs[0]].as_ptr(), enable.as_ptr(), &raw mut se4) };
    probe(
        passed,
        failed,
        "IOPCItemSamplingMgt::SetItemBufferEnable",
        sbe.is_ok(),
        "",
    );
    unsafe { CoTaskMemFree(Some(se4.cast())) };
    let mut bout: *mut BOOL = core::ptr::null_mut();
    let mut se5: *mut HRESULT = core::ptr::null_mut();
    let gbe = unsafe { sm.GetItemBufferEnable(1, [hs[0]].as_ptr(), &raw mut bout, &raw mut se5) };
    probe(
        passed,
        failed,
        "IOPCItemSamplingMgt::GetItemBufferEnable",
        gbe.is_ok() && !bout.is_null(),
        "",
    );
    unsafe {
        CoTaskMemFree(Some(bout.cast()));
        CoTaskMemFree(Some(se5.cast()));
    }

    // GroupStateMgt2.
    let gs2: IOPCGroupStateMgt2 = group.cast()?;
    let ka = unsafe { gs2.SetKeepAlive(5000) };
    let kg = unsafe { gs2.GetKeepAlive() };
    probe(
        passed,
        failed,
        "IOPCGroupStateMgt2::Set/GetKeepAlive",
        ka == Ok(5000) && kg == Ok(5000),
        &format!("{kg:?}"),
    );

    // PublicGroupStateMgt / public group.
    let pgs: IOPCPublicGroupStateMgt = group.cast()?;
    let pub_state = unsafe { pgs.GetState() };
    let to_pub = unsafe { pgs.MoveToPublic() };
    probe(
        passed,
        failed,
        "IOPCPublicGroupStateMgt::GetState/MoveToPublic",
        pub_state.is_ok() && to_pub.is_ok(),
        "",
    );

    // Connection points + data callback + async IO.
    run_async_and_callbacks(group, hs, passed, failed)?;

    // RemoveItems last.
    let mut re: *mut HRESULT = core::ptr::null_mut();
    let rem = unsafe { im.RemoveItems(1, [hs[0]].as_ptr(), &raw mut re) };
    probe(passed, failed, "IOPCItemMgt::RemoveItems", rem.is_ok(), "");
    unsafe { CoTaskMemFree(Some(re.cast())) };
    Ok(())
}

// ── async / callbacks / connection points ───────────────────────────────

#[derive(Default)]
struct SinkState {
    data: u32,
    read: u32,
    write: u32,
    cancel: u32,
    last_data: Option<(u32, u32)>,
}

#[implement(IOPCDataCallback)]
struct DataSink {
    state: Arc<Mutex<SinkState>>,
}

impl IOPCDataCallback_Impl for DataSink_Impl {
    fn OnDataChange(
        &self,
        dwtransid: u32,
        _hgroup: u32,
        _hrmasterquality: HRESULT,
        _hrmastererror: HRESULT,
        dwcount: u32,
        _phclientitems: *const u32,
        _pvvalues: *const VARIANT,
        _pwqualities: *const u16,
        _pfttimestamps: *const FILETIME,
        _perrors: *const HRESULT,
    ) -> WinResult<()> {
        let mut st = self.state.lock().unwrap();
        st.data = st.data.saturating_add(1);
        st.last_data = Some((dwtransid, dwcount));
        drop(st);
        Ok(())
    }

    fn OnReadComplete(
        &self,
        _dwtransid: u32,
        _hgroup: u32,
        _hrmasterquality: HRESULT,
        _hrmastererror: HRESULT,
        _dwcount: u32,
        _phclientitems: *const u32,
        _pvvalues: *const VARIANT,
        _pwqualities: *const u16,
        _pfttimestamps: *const FILETIME,
        _perrors: *const HRESULT,
    ) -> WinResult<()> {
        self.state.lock().unwrap().read += 1;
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
    ) -> WinResult<()> {
        self.state.lock().unwrap().write += 1;
        Ok(())
    }

    fn OnCancelComplete(&self, _dwtransid: u32, _hgroup: u32) -> WinResult<()> {
        self.state.lock().unwrap().cancel += 1;
        Ok(())
    }
}

#[implement(IOPCShutdown)]
struct ShutdownSink;

impl IOPCShutdown_Impl for ShutdownSink_Impl {
    fn ShutdownRequest(&self, _szreason: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
}

fn run_async_and_callbacks(
    group: &IUnknown,
    hs: [u32; 3],
    passed: &mut u32,
    failed: &mut u32,
) -> Result<()> {
    let cpc: IConnectionPointContainer = group.cast()?;
    let cps = unsafe { cpc.EnumConnectionPoints() };
    if let Ok(en) = cps {
        let mut buf: [Option<IConnectionPoint>; 4] = std::array::from_fn(|_| None);
        let mut fetched = 0u32;
        // SAFETY: enum proxy；buf/out 有效。
        let n = unsafe { en.Next(&mut buf, &raw mut fetched) };
        probe(
            passed,
            failed,
            "IConnectionPointContainer::EnumConnectionPoints / IEnumConnectionPoints::Next",
            n.is_ok(),
            &format!("fetched={fetched}"),
        );
        probe(
            passed,
            failed,
            "IEnumConnectionPoints::Reset/Skip/Clone",
            unsafe { en.Reset().is_ok() && en.Skip(0).is_ok() && en.Clone().is_ok() },
            "",
        );
    } else {
        probe(
            passed,
            failed,
            "IConnectionPointContainer::EnumConnectionPoints",
            false,
            "",
        );
    }
    let cp = unsafe { cpc.FindConnectionPoint(&IOPCDataCallback::IID) };
    let cp = match cp {
        Ok(cp) => {
            probe(
                passed,
                failed,
                "IConnectionPointContainer::FindConnectionPoint",
                true,
                "",
            );
            cp
        }
        Err(e) => {
            probe(
                passed,
                failed,
                "IConnectionPointContainer::FindConnectionPoint",
                false,
                &e.to_string(),
            );
            return Ok(());
        }
    };
    let iid = unsafe { cp.GetConnectionInterface() };
    probe(
        passed,
        failed,
        "IConnectionPoint::GetConnectionInterface",
        iid == Ok(IOPCDataCallback::IID),
        "",
    );
    let back = unsafe { cp.GetConnectionPointContainer() };
    probe(
        passed,
        failed,
        "IConnectionPoint::GetConnectionPointContainer",
        back.is_ok(),
        "",
    );
    let state = Arc::new(Mutex::new(SinkState::default()));
    let sink: IOPCDataCallback = DataSink {
        state: Arc::clone(&state),
    }
    .into();
    let sink_unk: IUnknown = sink.cast()?;
    let cookie = unsafe { cp.Advise(&sink_unk) };
    probe(
        passed,
        failed,
        "IConnectionPoint::Advise",
        cookie.is_ok(),
        "",
    );
    let cookie = cookie?;
    let ec = unsafe { cp.EnumConnections() };
    if let Ok(en) = ec {
        let mut cd: [windows::Win32::System::Com::CONNECTDATA; 4] =
            std::array::from_fn(|_| windows::Win32::System::Com::CONNECTDATA::default());
        let mut fetched = 0u32;
        // SAFETY: enum proxy；cd/out 有效。
        let n = unsafe { en.Next(&mut cd, &raw mut fetched) };
        probe(
            passed,
            failed,
            "IConnectionPoint::EnumConnections / IEnumConnections::Next",
            n.is_ok(),
            &format!("fetched={fetched}"),
        );
        probe(
            passed,
            failed,
            "IEnumConnections::Reset/Skip/Clone",
            unsafe { en.Reset().is_ok() && en.Skip(0).is_ok() && en.Clone().is_ok() },
            "",
        );
        // Drop returned sinks from Next (CONNECTDATA.pUnk ManuallyDrop ownership).
        unsafe {
            for c in cd.iter_mut().take(fetched as usize) {
                let _ = std::mem::ManuallyDrop::take(&mut c.pUnk);
            }
        }
    } else {
        probe(
            passed,
            failed,
            "IConnectionPoint::EnumConnections",
            false,
            "",
        );
    }

    let aio2: IOPCAsyncIO2 = group.cast()?;
    let mut cid = 0u32;
    let mut errs: *mut HRESULT = core::ptr::null_mut();
    // SAFETY: proxy；hs/out 有效。
    let aread = unsafe { aio2.Read(1, [hs[0]].as_ptr(), 7001, &raw mut cid, &raw mut errs) };
    probe(
        passed,
        failed,
        "IOPCAsyncIO2::Read",
        aread.is_ok() && cid != 0,
        &format!("cancel={cid}"),
    );
    unsafe { CoTaskMemFree(Some(errs.cast())) };
    wait_for(&state, |s| s.read > 0, Duration::from_secs(2));
    probe(
        passed,
        failed,
        "IOPCDataCallback::OnReadComplete",
        state.lock().unwrap().read > 0,
        "",
    );
    let awrite = unsafe {
        let value55 = variant_i4(55);
        aio2.Write(
            1,
            [hs[2]].as_ptr(),
            &raw const value55,
            7002,
            &raw mut cid,
            &raw mut errs,
        )
    };
    probe(passed, failed, "IOPCAsyncIO2::Write", awrite.is_ok(), "");
    unsafe { CoTaskMemFree(Some(errs.cast())) };
    wait_for(&state, |s| s.write > 0, Duration::from_secs(2));
    probe(
        passed,
        failed,
        "IOPCDataCallback::OnWriteComplete",
        state.lock().unwrap().write > 0,
        "",
    );
    let refresh = unsafe { aio2.Refresh2(OPC_DS_DEVICE, 7003) };
    probe(
        passed,
        failed,
        "IOPCAsyncIO2::Refresh2",
        refresh.is_ok(),
        "",
    );
    wait_for(&state, |s| s.data > 0, Duration::from_secs(2));
    probe(
        passed,
        failed,
        "IOPCDataCallback::OnDataChange",
        state.lock().unwrap().data > 0,
        "",
    );
    let refresh_cache = unsafe { aio2.Refresh2(OPC_DS_CACHE, 7007) };
    probe(
        passed,
        failed,
        "IOPCAsyncIO2::Refresh2(OPC_DS_CACHE)",
        refresh_cache.is_ok(),
        "source 当前被忽略",
    );
    let disable = unsafe { aio2.SetEnable(false) };
    let enabled = unsafe { aio2.GetEnable() };
    let enable = unsafe { aio2.SetEnable(true) };
    probe(
        passed,
        failed,
        "IOPCAsyncIO2::SetEnable/GetEnable",
        disable.is_ok() && !enabled.as_ref().is_ok_and(|b| b.as_bool()) && enable.is_ok(),
        "",
    );
    let cancel = unsafe { aio2.Cancel2(999_999) };
    probe(
        passed,
        failed,
        "IOPCAsyncIO2::Cancel2 (unknown id)",
        cancel == Err(E_INVALIDARG.into()),
        "",
    );

    // OnCancelComplete：尽量在 worker 完成前抢到刚登记的 Read 事务（最多重试 50 次）。
    let mut cancelled = false;
    for attempt in 0..50u32 {
        let mut c = 0u32;
        let mut e: *mut HRESULT = core::ptr::null_mut();
        // SAFETY: proxy；hs/out 有效。
        if unsafe { aio2.Read(1, [hs[0]].as_ptr(), 8000 + attempt, &raw mut c, &raw mut e) }.is_ok()
        {
            unsafe { CoTaskMemFree(Some(e.cast())) };
            if unsafe { aio2.Cancel2(c) }.is_ok() {
                cancelled = true;
                break;
            }
        }
    }
    wait_for(&state, |s| s.cancel > 0, Duration::from_secs(2));
    probe(
        passed,
        failed,
        "IOPCDataCallback::OnCancelComplete",
        cancelled && state.lock().unwrap().cancel > 0,
        "",
    );

    let aio3: IOPCAsyncIO3 = group.cast()?;
    let mut c3 = 0u32;
    let mut e3: *mut HRESULT = core::ptr::null_mut();
    let r3 = unsafe {
        aio3.ReadMaxAge(
            1,
            [hs[0]].as_ptr(),
            [500u32].as_ptr(),
            7004,
            &raw mut c3,
            &raw mut e3,
        )
    };
    probe(passed, failed, "IOPCAsyncIO3::ReadMaxAge", r3.is_ok(), "");
    unsafe { CoTaskMemFree(Some(e3.cast())) };
    wait_for(&state, |s| s.read > 1, Duration::from_secs(2));
    let vqt3 = [tagOPCITEMVQT {
        vDataValue: variant_i4(66),
        bQualitySpecified: BOOL::from(false),
        wQuality: 0,
        wReserved: 0,
        bTimeStampSpecified: BOOL::from(false),
        dwReserved: 0,
        ftTimeStamp: FILETIME::default(),
    }];
    let w3 = unsafe {
        aio3.WriteVQT(
            1,
            [hs[2]].as_ptr(),
            vqt3.as_ptr(),
            7005,
            &raw mut c3,
            &raw mut e3,
        )
    };
    probe(passed, failed, "IOPCAsyncIO3::WriteVQT", w3.is_ok(), "");
    unsafe { CoTaskMemFree(Some(e3.cast())) };
    wait_for(&state, |s| s.write > 1, Duration::from_secs(2));
    let rf3 = unsafe { aio3.RefreshMaxAge(0, 7006) };
    probe(
        passed,
        failed,
        "IOPCAsyncIO3::RefreshMaxAge",
        rf3.is_ok(),
        "",
    );
    wait_for(&state, |s| s.data > 1, Duration::from_secs(2));

    let un = unsafe { cp.Unadvise(cookie) };
    probe(passed, failed, "IConnectionPoint::Unadvise", un.is_ok(), "");

    Ok(())
}

// ── helpers ─────────────────────────────────────────────────────────────

fn clsid_from_progid(progid: &str) -> Result<GUID> {
    let w = wide(progid);
    // SAFETY: w 是 0 结尾 UTF-16。
    let clsid = unsafe { CLSIDFromProgID(PCWSTR(w.as_ptr())) }
        .with_context(|| format!("CLSIDFromProgID({progid})"))?;
    Ok(clsid)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn make_def(id: &[u16], h_client: u32, active: bool) -> tagOPCITEMDEF {
    tagOPCITEMDEF {
        szAccessPath: PWSTR::null(),
        szItemID: PWSTR(id.as_ptr().cast_mut()),
        bActive: BOOL::from(active),
        hClient: h_client,
        dwBlobSize: 0,
        pBlob: core::ptr::null_mut(),
        vtRequestedDataType: 0,
        wReserved: 0,
    }
}

fn variant_i4(value: i32) -> VARIANT {
    let mut v = VARIANT::default();
    // SAFETY: 构造 VT_I4 标量 VARIANT（无堆资源）。
    unsafe {
        (*v.Anonymous.Anonymous).vt = VT_I4;
        (*v.Anonymous.Anonymous).Anonymous.lVal = value;
    }
    v
}

fn pwstr_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: 调用方保证 0 结尾宽串。
    unsafe { p.to_string() }.unwrap_or_default()
}

fn collect_strings(en: &IEnumString) -> Vec<String> {
    let mut out = Vec::new();
    loop {
        let mut buf = [PWSTR::null(); 32];
        let mut fetched = 0u32;
        // SAFETY: enum proxy；buf/out 有效。
        let hr = unsafe { en.Next(&mut buf, Some(&raw mut fetched)) };
        if fetched == 0 || hr.is_err() {
            break;
        }
        for p in buf.iter().take(fetched as usize) {
            out.push(pwstr_to_string(*p));
            unsafe { CoTaskMemFree(Some(p.0.cast())) };
        }
        if (fetched as usize) < buf.len() {
            break;
        }
    }
    out
}

fn wait_for(state: &Arc<Mutex<SinkState>>, pred: impl Fn(&SinkState) -> bool, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred(&state.lock().unwrap()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

unsafe fn free_item_results(arr: *mut tagOPCITEMRESULT, n: usize) {
    if !arr.is_null() {
        unsafe { CoTaskMemFree(Some(arr.cast())) };
    }
    let _ = n;
}

unsafe fn free_browse(elems: *mut tagOPCBROWSEELEMENT, count: u32) {
    if elems.is_null() {
        return;
    }
    unsafe {
        for i in 0..count as usize {
            let e = &*elems.add(i);
            CoTaskMemFree(Some(e.szName.0.cast()));
            CoTaskMemFree(Some(e.szItemID.0.cast()));
            let mut embedded = std::ptr::read(&raw const e.ItemProperties);
            free_property_block_contents(&mut embedded);
        }
        CoTaskMemFree(Some(elems.cast()));
    }
}

unsafe fn free_property_block_contents(b: &mut tagOPCITEMPROPERTIES) {
    if b.pItemProperties.is_null() {
        return;
    }
    unsafe {
        for k in 0..b.dwNumProperties as usize {
            let p = &mut *b.pItemProperties.add(k);
            let _ = VariantClear(&raw mut p.vValue);
            CoTaskMemFree(Some(p.szItemID.0.cast()));
            CoTaskMemFree(Some(p.szDescription.0.cast()));
        }
        CoTaskMemFree(Some(b.pItemProperties.cast()));
    }
    b.pItemProperties = core::ptr::null_mut();
    b.dwNumProperties = 0;
}

unsafe fn free_property_blocks(blocks: *mut tagOPCITEMPROPERTIES, n: usize) {
    if blocks.is_null() {
        return;
    }
    unsafe {
        for i in 0..n {
            free_property_block_contents(&mut *blocks.add(i));
        }
        CoTaskMemFree(Some(blocks.cast()));
    }
}
