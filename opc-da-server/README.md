# opc-da-server

Native OPC DA **Custom Server** library for Rust — implement OPC DA servers as out-of-process (LocalServer) COM servers, the reverse of [`opc-da-client`](../opc-da-client/) (which consumes those interfaces).

> **Status**: implemented and exercised end-to-end by [`opc-da-client-test`](../opc-da-client-test/)
> (32 probes across flat / hierarchical / simulation namespaces) and by third-party clients
> (PsOPCClient, Prosys). Design: [`docs/superpowers/specs/2026-08-02-opc-da-server-design.md`](../docs/superpowers/specs/2026-08-02-opc-da-server-design.md).
>
> **Platform**: Windows only (COM/DCOM). Reuses `opc-da-client` frozen bindings / `com_utils` / `typedefs` (zero changes to client logic).

## Protocol coverage

This library implements **OPC DA Custom Interfaces (Data Access)**, versions **2.0 and 3.0**.
It is not an OPC DA 1.0-complete server and does not claim OPC Foundation
certification; coverage below is interface/method level plus the tested semantics in this
repository.

| OPC DA spec | Status |
| :--- | :--- |
| **1.0 Custom Interfaces** | **Not supported.** `IOPCAsyncIO` and `IDataObject` are not implemented, so DA 1.0-only clients cannot connect. The current CATID list still includes `CATID_OPCDAServer10` for enumeration compatibility — this is a **known registration inconsistency**, not a DA 1.0 compliance claim; removing that CATID is the intended follow-up if DA 1.0 is out of scope. |
| **2.0 Custom Interfaces** | **Implemented**: `IOPCServer`, `IOPCItemMgt`, `IOPCSyncIO`, `IOPCGroupStateMgt`, `IOPCAsyncIO2`, `IOPCServerPublicGroups`, `IOPCPublicGroupStateMgt`, `IOPCBrowseServerAddressSpace`, `IOPCItemProperties`, `IOPCCommon`, `IOPCShutdown`, `IOPCDataCallback` / connection points. See limitations below. |
| **3.0 Custom Interfaces** | **Implemented**: `IOPCSyncIO2`, `IOPCAsyncIO3`, `IOPCGroupStateMgt2`, `IOPCItemDeadbandMgt`, `IOPCItemSamplingMgt`, `IOPCBrowse`, `IOPCItemIO`. See limitations below. |
| **OPC DA Automation / XML DA / A&E** | **Out of scope** (not implemented). |

All methods of the DA 2.0/3.0 **server-side** custom interfaces listed below are implemented;
there are no intentional `E_NOTIMPL` paths in them. Callback interfaces (`IOPCDataCallback`,
`IOPCShutdown`) are invoked by the server through connection points. Remaining differences are
semantic/compatibility limitations, not missing methods:

- `OPC_DS_CACHE` / `OPC_DS_DEVICE` and `dwMaxAge` are ignored; reads are always live
  (read-time data source, no server-side cache).
- Requested data-type conversion, access paths and blobs are rejected per item.
- Locale support is limited to 0 (system default) and 1033 (en-US); strings are English.
- `CreateGroupEnumerator` supports only `IID_IEnumString`; `IID_IEnumUnknown` returns
  `E_NOINTERFACE`.
- `IOPCBrowse` ignores `szVendorFilter` (no vendor-specific namespace); invalid
  filter/direction values may be treated permissively.
- Optional item properties are limited to `TIMESTAMP`, `SCAN_RATE`, `DESCRIPTION`,
  `EU_UNITS`, `EU_TYPE`, `LOW_EU`, `HIGH_EU`; other standard optional properties are not
  exposed.
- `GetStatus::dwBandWidth` is an estimate derived from group rates/active item counts, not a
  measured value.

These limits are also summarized under *Behaviour notes* below.

## Implemented COM interfaces

| Host | Interfaces |
| :--- | :--- |
| Server object | `IOPCServer` (AddGroup / RemoveGroup / GetStatus / GetGroupByName / CreateGroupEnumerator), `IOPCCommon` (locale + client name), `IOPCServerPublicGroups` (GetPublicGroupByName / RemovePublicGroup), `IConnectionPointContainer` (IOPCShutdown), `IOPCItemProperties`, `IOPCItemIO` (DA 3.0 direct read/write), `IOPCBrowse` (DA 3.0: paged Browse + GetProperties), `IOPCBrowseServerAddressSpace` (flat + hierarchical, with browse filters) |
| Group object | `IOPCItemMgt` (incl. SetDatatypes / CreateEnumerator), `IOPCGroupStateMgt` (incl. CloneGroup), `IOPCPublicGroupStateMgt` (GetState / MoveToPublic), `IOPCGroupStateMgt2` (SetKeepAlive / GetKeepAlive), `IOPCSyncIO`, `IOPCSyncIO2` (ReadMaxAge / WriteVQT), `IOPCAsyncIO2` (Read / Write / Refresh2 / Cancel2 / SetEnable / GetEnable), `IOPCAsyncIO3` (ReadMaxAge / WriteVQT / RefreshMaxAge), `IOPCItemDeadbandMgt` (per-item deadband), `IOPCItemSamplingMgt` (per-item sampling rate / buffer flag), `IConnectionPointContainer` (IOPCDataCallback, incl. EnumConnectionPoints) |
| Infrastructure | `IClassFactory` (LockServer → CoAddRef/ReleaseServerProcess), `IEnumString`, `IEnumConnectionPoints`, `IEnumOPCItemAttributes`, `IConnectionPoint` |

`IClassFactory` aggregation is not supported (returns `CLASS_E_NOAGGREGATION`). The only
missing OPC DA custom interfaces are `IOPCAsyncIO` / `IDataObject` (the DA 1.0 pair described
in *Protocol coverage*); every method of the DA 2.0/3.0 interfaces above is implemented.

## Behaviour notes

- **Group activity**: an inactive group (`AddGroup(bActive=false)` / `SetState(active=false)`)
  produces no callbacks; `Refresh2` returns `E_FAIL`.
- **Keep-alive**: `SetKeepAlive(ms)` makes the scheduler emit a `dwcount=0` `OnDataChange`
  whenever no changed frames were produced within the interval (clients use it as a liveness
  signal; `opc-da-client`'s health monitor stamps it).
- **Update rate**: `SetState` re-registers the group with the scheduler, so the new rate takes
  effect immediately. `AddGroup` revises requests below 100 ms up to the server minimum.
- **Enable switch**: `IOPCAsyncIO2::SetEnable(FALSE)` pauses periodic pushes and async
  read/write callbacks; `Refresh2` returns `E_FAIL` while disabled.
- **Per-item deadband**: `IOPCItemDeadbandMgt` overrides the group percentage for individual
  items; the scheduler applies it when deciding whether to push.
- **Per-item sampling**: `IOPCItemSamplingMgt` sampling rates make the scheduler skip ticks
  that are not yet due for that item (0 = follow the group rate). Requests faster than the
  group update rate are revised up to the group rate (returned in `pdwRevisedSamplingRate`).
  The buffer-enable flag is stored and read back, but has no effect (there is no separate item
  buffer).
- **Item definitions**: `AddItems` / `ValidateItems` accept only the canonical data type (or 0)
  — requested type conversion, access paths and blobs are not supported and are rejected
  per-item with `OPC_E_BADTYPE` / `OPC_E_UNKNOWNPATH` / `E_INVALIDARG` instead of being
  silently ignored.
- **RemoveGroup**: `bForce=FALSE` leaves a non-empty group in place and returns the successful
  informational code `OPC_S_INUSE`; `bForce=TRUE` removes it. `RemovePublicGroup` follows the
  same in-use check.
- **Item properties**: the four required properties (DATATYPE / VALUE / QUALITY /
  ACCESS_RIGHTS) plus `TIMESTAMP` for every item; `SCAN_RATE` / `DESCRIPTION` / `EU_UNITS`
  when the data source supplies them, and `EU_TYPE` / `LOW_EU` / `HIGH_EU` when it declares an
  `item_range`.
- **Device vs cache**: `dwSource`/`dwMaxAge` are currently ignored; reads always come from the
  live data source (there is no server-side cache). This is a read-time data-source design
  limitation, not a cache implementation.
- **Refresh2**: always completes asynchronously with `OnDataChange`; an empty group yields
  `count=0`.
- **Locale**: `IOPCCommon` accepts locale 0 (system default) and 1033 (en-US); error strings
  and property descriptions are English.
- **Browse filters**: `IOPCBrowseServerAddressSpace::BrowseOPCItemIDs` honours
  `szFilterCriteria` (OPC `*` / `?` wildcards, case-insensitive; a filter without wildcards
  keeps case-insensitive substring semantics), `vtDataTypeFilter` and `dwAccessRightsFilter`.
- **DA 3.0 browse**: `IOPCBrowse::Browse` pages through elements with a *stateless*
  continuation point (the item id and next offset joined by U+001F), honours the browse filter
  and the element-name filter, and attaches property blocks when `bReturnAllProperties` or an
  explicit property-id list is given (values optional). `GetProperties` returns property blocks
  for a batch of item ids.
- **Public groups**: `MoveToPublic` marks a group public in a process-wide registry, so
  `IOPCServerPublicGroups::GetPublicGroupByName` works across `ServerObj` instances (one per
  client under DCOM). The registry is populated by the creating `ServerObj` (which owns the
  group reference) and cleared on `RemoveGroup` / `ServerObj` drop. `CloneGroup` products are
  registered back to the creating `ServerObj` as well (visible in `GetGroupByName` /
  `CreateGroupEnumerator` / `GetStatus`, removable via `RemoveGroup`, and can become public).
- **Shutdown**: `Ctrl+C` / `Ctrl+Break` / console close triggers
  [`shutdown::wait_for_shutdown`](../opc-da-server/src/shutdown.rs), which broadcasts
  `IOPCShutdown::ShutdownRequest` to every advised client and then revokes the class object.

## License

MIT — see workspace [`LICENSE`](../LICENSE).
