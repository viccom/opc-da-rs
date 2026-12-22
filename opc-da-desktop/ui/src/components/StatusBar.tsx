import { useConnectionStore } from "../stores/connection";
import { useSubscriptionStore } from "../stores/subscription";
import { tr } from "../lib/i18n";

/** 28px bottom bar: connection, active-group error, last write result. */
export function StatusBar() {
    const progId = useConnectionStore((s) => s.progId);
    const groupError = useSubscriptionStore((s) =>
        s.activeGroupId ? (s.groups.get(s.activeGroupId)?.error ?? null) : null,
    );
    const lastWrite = useSubscriptionStore((s) => s.lastWrite);

    return (
        <footer className="status-bar">
            <div className="status-connection">
                <span className={`status-dot${progId ? " online" : ""}`} />
                <span className="status-text" title={progId ?? undefined}>
                    {progId ?? tr("未连接", "not connected")}
                </span>
            </div>
            <span className="status-spacer" />
            {groupError && (
                <span className="status-error" title={groupError}>
                    {groupError}
                </span>
            )}
            {lastWrite && (
                <span
                    className={`status-write${lastWrite.success ? "" : " status-error"}`}
                    title={lastWrite.message}
                >
                    {lastWrite.message}
                </span>
            )}
        </footer>
    );
}
