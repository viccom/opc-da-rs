import { Card } from "./Card";
import { useConnectionStore } from "../stores/connection";
import { tr } from "../lib/i18n";
import type { ServerStatus } from "../api/tauri";

interface Props {
    status: ServerStatus | null;
}

/** Top-right card: IOPCServer::GetStatus fields (or a hint). */
export function StatusPanel({ status }: Props) {
    const progId = useConnectionStore((s) => s.progId);

    return (
        <Card icon="activity" title={tr("服务器状态", "Status")}>
            {status ? (
                <div className="field-grid">
                    <Field label={tr("状态", "State")} value={status.server_state} />
                    <Field label={tr("厂商", "Vendor")} value={status.vendor_info} />
                    <Field label={tr("版本", "Version")} value={status.version} />
                    <Field label={tr("启动时间", "Start")} value={status.start_time} />
                    <Field label={tr("当前时间", "Current")} value={status.current_time} />
                    <Field
                        label={tr("最后更新", "Last update")}
                        value={status.last_update_time}
                    />
                    <Field label={tr("组数", "Groups")} value={String(status.group_count)} />
                    <Field label={tr("带宽", "Bandwidth")} value={String(status.band_width)} />
                </div>
            ) : (
                <div className="hint-text">
                    {progId
                        ? tr(
                              "点击“刷新状态”查询服务器运行信息。",
                              'Click "Refresh status" to query server runtime info.',
                          )
                        : tr(
                              "连接服务器后可查询运行状态。",
                              "Connect a server to query its runtime status.",
                          )}
                </div>
            )}
        </Card>
    );
}

function Field({ label, value }: { label: string; value: string }) {
    return (
        <div className="field">
            <span className="field-label">{label}</span>
            <span className="field-value" title={value}>
                {value || "—"}
            </span>
        </div>
    );
}
