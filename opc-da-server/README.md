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
| Server object | `IOPCServer` (AddGroup / RemoveGroup / GetStatus / GetGroupByName / CreateGroupEnumerator), `IOPCCommon` (locale + client name), `IOPCServerPublicGroups` (GetPublicGroupByName / RemovePublicGroup), `IConnectionPointContainer` (IOPCShutdown), `IOPCItemProperties`, `IOPCItemIO` (DA 3.0 direct read/write), `IOPCBrowseServerAddressSpace` (flat + hierarchical, with browse filters) |
| Group object | `IOPCItemMgt` (incl. SetDatatypes / CreateEnumerator), `IOPCGroupStateMgt` (incl. CloneGroup), `IOPCPublicGroupStateMgt` (GetState / MoveToPublic), `IOPCGroupStateMgt2` (SetKeepAlive / GetKeepAlive), `IOPCSyncIO`, `IOPCSyncIO2` (ReadMaxAge / WriteVQT), `IOPCAsyncIO2` (Read / Write / Refresh2 / Cancel2 / SetEnable / GetEnable), `IOPCAsyncIO3` (ReadMaxAge / WriteVQT / RefreshMaxAge), `IOPCItemDeadbandMgt` (per-item deadband), `IOPCItemSamplingMgt` (per-item sampling rate / buffer flag), `IConnectionPointContainer` (IOPCDataCallback, incl. EnumConnectionPoints) |
| Infrastructure | `IClassFactory` (LockServer → CoAddRef/ReleaseServerProcess), `IEnumString`, `IEnumConnectionPoints`, `IEnumOPCItemAttributes`, `IConnectionPoint` |

Still `E_NOTIMPL` / not implemented as an interface: `IOPCBrowse` (DA 3.0), `IOPCAsyncIO`
(DA 1.0) / `IDataObject`, and `IClassFactory` aggregation. All sub-methods of the implemented
interfaces are done.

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
  that are not yet due for that item (0 = follow the group rate). The buffer-enable flag is
  stored and read back, but has no effect (there is no separate item buffer).
- **Browse filters**: `IOPCBrowseServerAddressSpace::BrowseOPCItemIDs` honours
  `szFilterCriteria` (case-insensitive substring), `vtDataTypeFilter` and
  `dwAccessRightsFilter`.
- **Public groups**: `MoveToPublic` marks a group public in a process-wide registry, so
  `IOPCServerPublicGroups::GetPublicGroupByName` works across `ServerObj` instances (one per
  client under DCOM). The registry is populated by the creating `ServerObj` (which owns the
  group reference) and cleared on `RemoveGroup` / `ServerObj` drop — groups created by
  `CloneGroup` are not registered, so `MoveToPublic` on them returns `E_FAIL`.
- **Shutdown**: `Ctrl+C` / `Ctrl+Break` / console close triggers
  [`shutdown::wait_for_shutdown`](../opc-da-server/src/shutdown.rs), which broadcasts
  `IOPCShutdown::ShutdownRequest` to every advised client and then revokes the class object.

## License

MIT — see workspace [`LICENSE`](../LICENSE).
