import { Card } from "./Card";
import { Icon } from "./Icon";
import { useConnectionStore } from "../stores/connection";
import { tr } from "../lib/i18n";

interface Props {
    statusBusy: boolean;
    statusError: string | null;
    onRefreshStatus: () => void;
}

/** Top-middle card: bound server identity + status refresh / disconnect. */
export function ConnectionPanel({ statusBusy, statusError, onRefreshStatus }: Props) {
    const progId = useConnectionStore((s) => s.progId);
    const servers = useConnectionStore((s) => s.servers);
    const connecting = useConnectionStore((s) => s.connecting);
    const loading = useConnectionStore((s) => s.loading);
    const unbind = useConnectionStore((s) => s.unbind);
    const server = progId ? servers.find((s) => s.prog_id === progId) : undefined;

    return (
        <Card icon="info" title={tr("连接", "Connection")}>
            <div className="field">
                <span className="field-label">{tr("服务器", "Server")}</span>
                <span
                    className={`field-value${progId ? " success" : ""}`}
                    title={progId ?? undefined}
                >
                    {progId ?? tr("（未连接）", "(not connected)")}
                </span>
            </div>
            {server && (
                <>
                    <div className="field">
                        <span className="field-label">CLSID</span>
                        <span className="field-value mono" title={server.clsid}>
                            {server.clsid}
                        </span>
                    </div>
                    <div className="field">
                        <span className="field-label">{tr("类型", "Type")}</span>
                        <span className="field-value">
                            {server.user_type ?? "—"}
                        </span>
                    </div>
                </>
            )}
            {statusError && <div className="error-text">{statusError}</div>}
            <div className="editor-actions">
                <button
                    className="btn btn-outline btn-sm"
                    onClick={onRefreshStatus}
                    disabled={!progId || statusBusy || loading || connecting !== null}
                >
                    <Icon
                        name={statusBusy ? "loader" : "refresh"}
                        size={14}
                        spin={statusBusy}
                    />
                    {statusBusy ? "…" : tr("刷新状态", "Refresh status")}
                </button>
                {progId && (
                    <button
                        className="btn btn-danger btn-sm"
                        onClick={() => void unbind()}
                        disabled={loading || connecting !== null}
                    >
                        {tr("断开", "Disconnect")}
                    </button>
                )}
            </div>
            {!progId && (
                <div className="hint-text">
                    {tr(
                        "在左侧选择一个服务器并点击连接。",
                        "Pick a server on the left to connect.",
                    )}
                </div>
            )}
        </Card>
    );
}
