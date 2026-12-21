# opc-da-server

Native OPC DA **Custom Server** library for Rust — implement OPC DA servers as out-of-process (LocalServer) COM servers, the reverse of [`opc-da-client`](../opc-da-client/) (which consumes those interfaces).

> **Status**: implemented and exercised end-to-end by [`opc-da-client-test`](../opc-da-client-test/)
> (32 probes across flat / hierarchical / simulation namespaces) and by third-party clients
> (PsOPCClient, Prosys). Design: [`docs/superpowers/specs/2026-08-02-opc-da-server-design.md`](../docs/superpowers/specs/2026-08-02-opc-da-server-design.md).
>
> **Platform**: Windows only (COM/DCOM). Reuses `opc-da-client` frozen bindings / `com_utils` / `typedefs` (zero changes to client logic).

## Implemented COM interfaces

| Host | Interfaces |
| :--- | :--- |
| Server object | `IOPCServer` (AddGroup / RemoveGroup / GetStatus / GetGroupByName / CreateGroupEnumerator), `IOPCCommon` (locale + client name), `IOPCServerPublicGroups` (GetPublicGroupByName / RemovePublicGroup), `IConnectionPointContainer` (IOPCShutdown), `IOPCItemProperties`, `IOPCItemIO` (DA 3.0 direct read/write), `IOPCBrowse` (DA 3.0: paged Browse + GetProperties), `IOPCBrowseServerAddressSpace` (flat + hierarchical, with browse filters) |
| Group object | `IOPCItemMgt` (incl. SetDatatypes / CreateEnumerator), `IOPCGroupStateMgt` (incl. CloneGroup), `IOPCPublicGroupStateMgt` (GetState / MoveToPublic), `IOPCGroupStateMgt2` (SetKeepAlive / GetKeepAlive), `IOPCSyncIO`, `IOPCSyncIO2` (ReadMaxAge / WriteVQT), `IOPCAsyncIO2` (Read / Write / Refresh2 / Cancel2 / SetEnable / GetEnable), `IOPCAsyncIO3` (ReadMaxAge / WriteVQT / RefreshMaxAge), `IOPCItemDeadbandMgt` (per-item deadband), `IOPCItemSamplingMgt` (per-item sampling rate / buffer flag), `IConnectionPointContainer` (IOPCDataCallback, incl. EnumConnectionPoints) |
| Infrastructure | `IClassFactory` (LockServer → CoAddRef/ReleaseServerProcess), `IEnumString`, `IEnumConnectionPoints`, `IEnumOPCItemAttributes`, `IConnectionPoint` |

Not implemented at all: `IOPCAsyncIO` (DA 1.0) / `IDataObject`, and `IClassFactory`
aggregation. Every other DA 1.0-3.0 interface a custom server is expected to expose is
implemented, including all sub-methods.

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
  ACCESS_RIGHTS) plus `EU_TYPE` / `LOW_EU` / `HIGH_EU` when the data source declares an
  `item_range`. Other optional standard properties (EU units, description, timestamp, scan
  rate, …) are not implemented.
- **Device vs cache**: `dwSource`/`dwMaxAge` are currently ignored; reads always come from the
  live data source (there is no server-side cache). This is a read-time data-source design
  limitation, not a cache implementation.
- **Refresh2**: always completes asynchronously with `OnDataChange`; an empty group yields
  `count=0`.
- **Locale**: `IOPCCommon` accepts locale 0 (system default) and 1033 (en-US); error strings
  and property descriptions are English.
- **Browse filters**: `IOPCBrowseServerAddressSpace::BrowseOPCItemIDs` honours
  `szFilterCriteria` (case-insensitive substring), `vtDataTypeFilter` and
  `dwAccessRightsFilter`.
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
