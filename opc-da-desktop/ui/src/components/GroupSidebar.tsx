import { Icon } from "./Icon";
import { useSubscriptionStore } from "../stores/subscription";
import { useConnectionStore } from "../stores/connection";
import { tr } from "../lib/i18n";

/** Left rail: subscription groups with create / select / delete. */
export function GroupSidebar() {
    const connLoading = useConnectionStore((s) => s.loading);
    const groups = useSubscriptionStore((s) => s.groups);
    const activeGroupId = useSubscriptionStore((s) => s.activeGroupId);
    const addGroup = useSubscriptionStore((s) => s.addGroup);
    const removeGroup = useSubscriptionStore((s) => s.removeGroup);
    const setActive = useSubscriptionStore((s) => s.setActive);

    const list = Array.from(groups.values());

    return (
        <aside className="sidebar">
            <header className="sidebar-header">
                <Icon name="dashboard" size={16} className="muted" />
                <span className="sidebar-title">{tr("订阅组", "Groups")}</span>
                <div className="card-actions">
                    <button
                        className="btn btn-primary btn-sm"
                        onClick={() => addGroup()}
                        disabled={connLoading}
                        title={tr("新建订阅组", "New group")}
                    >
                        <Icon name="plus" size={14} />
                        {tr("新建", "New")}
                    </button>
                </div>
            </header>
            <div className="sidebar-list">
                {list.length === 0 && (
                    <div className="hint-text" style={{ padding: 8 }}>
                        {tr(
                            "还没有订阅组。点击“新建”。",
                            "No groups yet. Click New to create one.",
                        )}
                    </div>
                )}
                {list.map((g) => {
                    const streaming = g.cookie !== null;
                    const mode =
                        g.mode === "fusion" ? tr("融合", "Fusion") : tr("订阅", "Subscription");
                    return (
                        <div
                            key={g.id}
                            className={`sidebar-row${g.id === activeGroupId ? " active" : ""}`}
                            onClick={() => {
                                if (!connLoading) setActive(g.id);
                            }}
                        >
                            {streaming && (
                                <span className="sidebar-dot" title={tr("接收中", "streaming")} />
                            )}
                            <div className="sidebar-text">
                                <span className="sidebar-name" title={g.name}>
                                    {g.name}
                                </span>
                                <span className="sidebar-sub">
                                    {g.tagIds.length} tags · {mode}
                                    {streaming ? ` · ${tr("接收中", "streaming")}` : ""}
                                </span>
                            </div>
                            <button
                                className="sidebar-close"
                                title={tr("删除订阅组", "Delete group")}
                                disabled={connLoading}
                                onClick={(e) => {
                                    e.stopPropagation();
                                    void removeGroup(g.id);
                                }}
                            >
                                <Icon name="x" size={14} />
                            </button>
                        </div>
                    );
                })}
            </div>
        </aside>
    );
}
