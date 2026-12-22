/**
 * App — Fluent shell aligned with the GPUI client.
 *
 * Layout: three equal-height top cards (server / connection / status), a
 * resizable group sidebar, the active group editor + filter toolbar + live
 * table, and a 28px status bar.
 */

import { useEffect, useRef, useState, type CSSProperties, type PointerEvent } from "react";
import { ServerPanel } from "./components/ServerPanel";
import { ConnectionPanel } from "./components/ConnectionPanel";
import { StatusPanel } from "./components/StatusPanel";
import { StatusBar } from "./components/StatusBar";
import { GroupSidebar } from "./components/GroupSidebar";
import { GroupEditor } from "./components/GroupEditor";
import { FilterBar } from "./components/FilterBar";
import { TagTable } from "./components/TagTable";
import { Icon } from "./components/Icon";
import { useConnectionStore } from "./stores/connection";
import { useSubscriptionStore } from "./stores/subscription";
import { getServerStatus, type ServerStatus } from "./api/tauri";
import { formatError } from "./lib/errors";
import { tr } from "./lib/i18n";

const SIDEBAR_KEY = "opc-da-desktop:sidebar-width";

function initialSidebarWidth(): number {
    try {
        const stored = Number(localStorage.getItem(SIDEBAR_KEY));
        if (Number.isFinite(stored) && stored >= 200 && stored <= 360) return stored;
    } catch {
        // ignore
    }
    return 248;
}

export default function App() {
    const progId = useConnectionStore((s) => s.progId);
    const refreshServers = useConnectionStore((s) => s.refresh);
    const hasGroups = useSubscriptionStore((s) => s.groups.size > 0);
    const activeGroupId = useSubscriptionStore((s) => s.activeGroupId);

    const [status, setStatus] = useState<ServerStatus | null>(null);
    const [statusBusy, setStatusBusy] = useState(false);
    const [statusError, setStatusError] = useState<string | null>(null);
    const [sidebarWidth, setSidebarWidth] = useState(initialSidebarWidth);
    const resizing = useRef(false);
    const bootstrapped = useRef(false);
    const statusSeq = useRef(0);

    // List servers once at startup instead of waiting for a manual Refresh.
    useEffect(() => {
        if (bootstrapped.current) return;
        bootstrapped.current = true;
        void refreshServers();
    }, [refreshServers]);

    // Status belongs to the currently bound server; drop it on switch/disconnect
    // and invalidate any in-flight status request.
    useEffect(() => {
        statusSeq.current += 1;
        setStatus(null);
        setStatusError(null);
        setStatusBusy(false);
    }, [progId]);

    useEffect(() => {
        try {
            localStorage.setItem(SIDEBAR_KEY, String(sidebarWidth));
        } catch {
            // ignore
        }
    }, [sidebarWidth]);

    const refreshStatus = async () => {
        if (!progId) return;
        const request = statusSeq.current + 1;
        statusSeq.current = request;
        const target = progId;
        setStatusBusy(true);
        setStatusError(null);
        try {
            const result = await getServerStatus();
            if (
                statusSeq.current !== request ||
                useConnectionStore.getState().progId !== target
            ) {
                return; // stale response after a server switch/disconnect
            }
            setStatus(result);
        } catch (e) {
            if (statusSeq.current !== request) return;
            setStatus(null);
            setStatusError(formatError(e));
        } finally {
            if (statusSeq.current === request) setStatusBusy(false);
        }
    };

    const startResize = (e: PointerEvent<HTMLDivElement>) => {
        e.preventDefault();
        resizing.current = true;
        const startX = e.clientX;
        const startWidth = sidebarWidth;
        const onMove = (ev: globalThis.PointerEvent) => {
            if (!resizing.current) return;
            setSidebarWidth(Math.min(360, Math.max(200, startWidth + ev.clientX - startX)));
        };
        const onUp = () => {
            resizing.current = false;
            window.removeEventListener("pointermove", onMove);
            window.removeEventListener("pointerup", onUp);
        };
        window.addEventListener("pointermove", onMove);
        window.addEventListener("pointerup", onUp);
    };

    return (
        <div className="app">
            <div className="top-cards">
                <ServerPanel />
                <ConnectionPanel
                    statusBusy={statusBusy}
                    statusError={statusError}
                    onRefreshStatus={() => void refreshStatus()}
                />
                <StatusPanel status={status} />
            </div>

            <div
                className="main"
                style={{ "--sidebar-width": `${sidebarWidth}px` } as CSSProperties}
            >
                <GroupSidebar />
                <div
                    className="resizer"
                    onPointerDown={startResize}
                    title={tr("拖动调整侧栏宽度", "Drag to resize the sidebar")}
                />
                <div className="main-content">
                    {hasGroups && activeGroupId ? (
                        <>
                            <GroupEditor />
                            <FilterBar />
                            <TagTable />
                        </>
                    ) : (
                        <div className="table-wrap">
                            <div className="empty-state">
                                <Icon name="inbox" size={36} />
                                <span>
                                    {hasGroups
                                        ? tr(
                                              "在左侧选择一个订阅组。",
                                              "Select a group in the left sidebar.",
                                          )
                                        : tr(
                                              "还没有订阅组。请在左侧新建。",
                                              "No group yet. Create one in the left sidebar.",
                                          )}
                                </span>
                            </div>
                        </div>
                    )}
                </div>
            </div>

            <StatusBar />
        </div>
    );
}
