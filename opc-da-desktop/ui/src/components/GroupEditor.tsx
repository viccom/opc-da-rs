import { useState } from "react";
import { useShallow } from "zustand/react/shallow";
import { Icon } from "./Icon";
import { TagBrowserModal } from "./TagBrowserModal";
import { useSubscriptionStore } from "../stores/subscription";
import { useConnectionStore } from "../stores/connection";
import { tr } from "../lib/i18n";

/** Active group: name / rate / mode / add tags / start / stop. */
export function GroupEditor() {
    const connLoading = useConnectionStore((s) => s.loading);
    const progId = useConnectionStore((s) => s.progId);
    // Only re-render when the editor's fields change — not on every row update.
    const group = useSubscriptionStore(
        useShallow((s) => {
            const g = s.activeGroupId ? s.groups.get(s.activeGroupId) : undefined;
            if (!g) return undefined;
            return {
                id: g.id,
                name: g.name,
                rate: g.rate,
                tagCount: g.tagIds.length,
                mode: g.mode,
                cookie: g.cookie,
                busy: g.busy,
                error: g.error,
                fusionStatus: g.fusionStatus,
            };
        }),
    );
    const setGroupName = useSubscriptionStore((s) => s.setGroupName);
    const setGroupRate = useSubscriptionStore((s) => s.setGroupRate);
    const setGroupMode = useSubscriptionStore((s) => s.setGroupMode);
    const addTags = useSubscriptionStore((s) => s.addTags);
    const startGroup = useSubscriptionStore((s) => s.startGroup);
    const stopGroup = useSubscriptionStore((s) => s.stopGroup);

    const [showBrowser, setShowBrowser] = useState(false);

    if (!group) return null;

    const running = group.cookie !== null;
    const canStart = !connLoading && !group.busy && !running && group.tagCount > 0;
    const streamingText = running
        ? `${tr("接收中", "Streaming")} · ${group.tagCount} ${tr("tags", "tags")}`
        : `${group.tagCount} ${tr("tags", "tags")}`;

    return (
        <section className="editor-card">
            <header className="editor-header">
                <Icon name="activity" size={16} className="muted" />
                <span className="editor-title">{tr("订阅组", "Subscription group")}</span>
                <span className={`editor-state${running ? " streaming" : ""}`}>
                    {running && <span className="sidebar-dot" />}
                    {streamingText}
                </span>
            </header>

            <div className="editor-grid">
                <label className="field editor-name">
                    <span className="field-label">{tr("名称", "Name")}</span>
                    <input
                        className="input"
                        value={group.name}
                        onChange={(e) => setGroupName(group.id, e.target.value)}
                        disabled={connLoading}
                    />
                </label>
                <label className="field editor-rate">
                    <span className="field-label">{tr("刷新率 (ms)", "Rate (ms)")}</span>
                    <input
                        className="input input-number"
                        type="number"
                        min={1}
                        value={group.rate}
                        onChange={(e) => setGroupRate(group.id, Number(e.target.value))}
                        disabled={connLoading || group.busy}
                    />
                </label>
                <div className="field">
                    <span className="field-label">{tr("模式", "Mode")}</span>
                    <div className="segmented">
                        <button
                            type="button"
                            className={group.mode === "subscription" ? "active" : ""}
                            disabled={connLoading || group.busy}
                            onClick={() => void setGroupMode(group.id, "subscription")}
                        >
                            {tr("订阅（OnDataChange）", "Subscription (OnDataChange)")}
                        </button>
                        <button
                            type="button"
                            className={group.mode === "fusion" ? "active" : ""}
                            disabled={connLoading || group.busy}
                            onClick={() => void setGroupMode(group.id, "fusion")}
                        >
                            {tr("融合（订阅+同步兜底）", "Fusion (sub + polling)")}
                        </button>
                    </div>
                </div>
            </div>

            <div className="editor-actions">
                <button
                    className="btn btn-outline btn-sm"
                    onClick={() => setShowBrowser(true)}
                    disabled={connLoading || !progId || group.busy}
                    title={
                        progId
                            ? tr("从服务器浏览标签", "Browse tags from the server")
                            : tr("未连接", "not connected")
                    }
                >
                    <Icon name="plus" size={14} />
                    {tr("添加标签…", "Add tags…")}
                </button>
                <button
                    className="btn btn-primary btn-sm"
                    onClick={() => void startGroup(group.id)}
                    disabled={!canStart}
                >
                    <Icon name="play" size={14} />
                    {group.busy ? "…" : tr("开始", "Start")}
                </button>
                {running && (
                    <button
                        className="btn btn-danger btn-sm"
                        onClick={() => void stopGroup(group.id)}
                        disabled={connLoading || group.busy}
                    >
                        <Icon name="square" size={14} />
                        {tr("停止", "Stop")}
                    </button>
                )}
            </div>

            {group.fusionStatus && (
                <div className="hint-text" style={{ color: "var(--accent)" }}>
                    {group.fusionStatus}
                </div>
            )}
            {group.error && (
                <div className="error-text field-inline">
                    <Icon name="alert" size={14} />
                    {group.error}
                </div>
            )}

            {showBrowser && (
                <TagBrowserModal
                    onAdd={(ids) => {
                        // Add keeps the dialog open; a running group restarts in the store.
                        addTags(group.id, ids);
                    }}
                    onClose={() => setShowBrowser(false)}
                />
            )}
        </section>
    );
}
