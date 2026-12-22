import { Icon } from "./Icon";
import { useSubscriptionStore } from "../stores/subscription";
import { tr } from "../lib/i18n";

/** Filter + tag count + remove-selected toolbar above the live table. */
export function FilterBar() {
    const filter = useSubscriptionStore((s) => s.filter);
    const setFilter = useSubscriptionStore((s) => s.setFilter);
    const group = useSubscriptionStore((s) =>
        s.activeGroupId ? s.groups.get(s.activeGroupId) : undefined,
    );
    const removeTags = useSubscriptionStore((s) => s.removeTags);

    const selected = group?.selected.size ?? 0;

    return (
        <div className="toolbar">
            <div className="search-box">
                <Icon name="search" size={14} />
                <input
                    className="input"
                    type="text"
                    placeholder={tr("过滤标签…", "Filter tags…")}
                    value={filter}
                    onChange={(e) => setFilter(e.target.value)}
                />
            </div>
            <span className="toolbar-count">
                {group?.tagIds.length ?? 0} {tr("tags", "tags")}
            </span>
            <span className="toolbar-spacer" />
            <button
                className="btn btn-outline btn-sm"
                disabled={!group || selected === 0}
                onClick={() => {
                    if (group && selected > 0) {
                        removeTags(group.id, Array.from(group.selected));
                    }
                }}
            >
                {tr("删除选中", "Remove selected")}
                {selected > 0 ? ` (${selected})` : ""}
            </button>
        </div>
    );
}
