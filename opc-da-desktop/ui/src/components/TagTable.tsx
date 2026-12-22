/**
 * TagTable — live values for the active group's tag set.
 *
 * Performance model (mirrors the GPUI client):
 * - Rows come from `group.tagIds`; values are looked up from a mutable
 *   `rows` Map only for the ~25 visible virtual rows.
 * - Data flushes bump a row-version counter instead of cloning the Map or the
 *   group, so this component is the only one re-rendering at frame rate.
 * - The visible ID list (filter + sort) is memoized and does not depend on
 *   values; Value/Timestamp sorting re-orders at most every 500 ms while cell
 *   values keep updating immediately.
 */

import { useEffect, useMemo, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { useGroupRowsVersion, useSubscriptionStore } from "../stores/subscription";
import { useConnectionStore } from "../stores/connection";
import { Icon } from "./Icon";
import { WriteDialog } from "./WriteDialog";
import { tr } from "../lib/i18n";
import type { TagUpdate } from "../api/tauri";

type SortKey = "tag_id" | "data_type" | "value" | "timestamp" | "quality";
type SortDir = "asc" | "desc";

interface Column {
    key: SortKey;
    label: string;
}

const COLUMNS: Column[] = [
    { key: "tag_id", label: tr("标签 ID", "Tag ID") },
    { key: "data_type", label: tr("数据类型", "Data Type") },
    { key: "value", label: tr("值", "Value") },
    { key: "timestamp", label: tr("时间戳", "Timestamp") },
    { key: "quality", label: tr("质量", "Quality") },
];

const MUTABLE_SORT_INTERVAL_MS = 500;
const EMPTY_IDS: string[] = [];
const EMPTY_SELECTED: ReadonlySet<string> = new Set();

function compareIds(
    aId: string,
    bId: string,
    rows: Map<string, TagUpdate>,
    key: SortKey,
): number {
    if (key === "tag_id") return aId.localeCompare(bId);
    const av = rows.get(aId)?.[key] ?? "";
    const bv = rows.get(bId)?.[key] ?? "";
    let cmp: number;
    if (key === "value") {
        const an = Number(av);
        const bn = Number(bv);
        cmp =
            av.trim() !== "" && bv.trim() !== "" && Number.isFinite(an) && Number.isFinite(bn)
                ? an - bn
                : av.localeCompare(bv);
    } else if (key === "timestamp") {
        const at = Date.parse(av);
        const bt = Date.parse(bv);
        cmp = Number.isFinite(at) && Number.isFinite(bt) ? at - bt : av.localeCompare(bv);
    } else {
        cmp = av.localeCompare(bv);
    }
    return cmp !== 0 ? cmp : aId.localeCompare(bId);
}

export function TagTable() {
    const group = useSubscriptionStore((s) =>
        s.activeGroupId ? s.groups.get(s.activeGroupId) : undefined,
    );
    const filter = useSubscriptionStore((s) => s.filter);
    const progId = useConnectionStore((s) => s.progId);
    const toggleSelected = useSubscriptionStore((s) => s.toggleSelected);
    const setSelected = useSubscriptionStore((s) => s.setSelected);
    // Re-render this table (only) when row values change.
    useGroupRowsVersion();

    const [sortKey, setSortKey] = useState<SortKey | null>(null);
    const [sortDir, setSortDir] = useState<SortDir>("asc");
    const [sortTick, setSortTick] = useState(0);
    const [writeTarget, setWriteTarget] = useState<{ tagId: string; current: string } | null>(
        null,
    );

    const groupId = group?.id ?? null;
    useEffect(() => {
        setSortKey(null);
        setSortDir("asc");
        setWriteTarget(null);
    }, [groupId]);

    const mutableSort = sortKey === "value" || sortKey === "timestamp";
    useEffect(() => {
        if (!mutableSort) return;
        const timer = window.setInterval(
            () => setSortTick((tick) => tick + 1),
            MUTABLE_SORT_INTERVAL_MS,
        );
        return () => window.clearInterval(timer);
    }, [mutableSort]);

    const tagIds = group?.tagIds ?? EMPTY_IDS;
    const visible = useMemo(() => {
        if (!group || tagIds.length === 0) return EMPTY_IDS;
        const f = filter.trim().toLowerCase();
        const ids = f ? tagIds.filter((id) => id.toLowerCase().includes(f)) : tagIds;
        if (!sortKey) return ids;
        const rows = group.rows; // snapshot at (throttled) sort time
        const dir = sortDir === "asc" ? 1 : -1;
        const sorted = [...ids];
        sorted.sort((a, b) => dir * compareIds(a, b, rows, sortKey));
        return sorted;
        // `group.rows` and `group` are intentionally not dependencies: value
        // updates must not re-sort; `sortTick` re-sorts mutable columns at 500 ms.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [group?.id, tagIds, filter, sortKey, sortDir, sortTick]);

    const parentRef = useRef<HTMLDivElement>(null);
    const headerCheckboxRef = useRef<HTMLInputElement>(null);
    const virtualizer = useVirtualizer({
        count: visible.length,
        getScrollElement: () => parentRef.current,
        estimateSize: () => 28,
        overscan: 12,
    });

    // Switching groups or changing the filter should start at the top of the list.
    useEffect(() => {
        parentRef.current?.scrollTo({ top: 0 });
    }, [groupId, filter]);

    // Hooks must run before the empty-state returns below. Counted only when the
    // visible list or selection changes — not per data frame.
    const selected = group?.selected ?? EMPTY_SELECTED;
    const selectedVisibleCount = useMemo(
        () => visible.reduce((count, id) => count + (selected.has(id) ? 1 : 0), 0),
        [visible, selected],
    );
    const allSelected = visible.length > 0 && selectedVisibleCount === visible.length;
    const someSelected = selectedVisibleCount > 0 && !allSelected;

    useEffect(() => {
        if (headerCheckboxRef.current) {
            headerCheckboxRef.current.indeterminate = someSelected;
        }
    }, [someSelected]);

    if (!group) {
        return (
            <div className="table-wrap">
                <div className="empty-state">
                    <Icon name="inbox" size={36} />
                    <span>{tr("在左侧选择一个订阅组。", "Select a group in the sidebar.")}</span>
                </div>
            </div>
        );
    }

    if (group.tagIds.length === 0) {
        return (
            <div className="table-wrap">
                <div className="empty-state">
                    <Icon name="inbox" size={36} />
                    <span>
                        {tr(
                            "组内还没有标签。点击“添加标签…”添加。",
                            'No tags in this group yet. Use "Add tags…" to add some.',
                        )}
                    </span>
                </div>
            </div>
        );
    }

    const onToggleAll = () => {
        const next = new Set(selected);
        if (allSelected) {
            // Only clear the rows currently visible; selections hidden by the
            // filter stay selected (matching the checkbox's visible scope).
            for (const id of visible) next.delete(id);
        } else {
            for (const id of visible) next.add(id);
        }
        setSelected(group.id, next);
    };

    const toggleSort = (key: SortKey) => {
        if (sortKey === key) setSortDir(sortDir === "asc" ? "desc" : "asc");
        else {
            setSortKey(key);
            setSortDir("asc");
        }
    };

    const rows = group.rows;

    return (
        <div className="table-wrap">
            <div ref={parentRef} className="tag-scroll">
                <div className="tag-grid">
                    <div className="tag-row tag-header">
                        <div className="tag-cell checkbox-cell">
                            <input
                                ref={headerCheckboxRef}
                                type="checkbox"
                                checked={allSelected}
                                onChange={onToggleAll}
                                aria-label={tr("全选当前行", "Select all visible rows")}
                            />
                        </div>
                        {COLUMNS.map((col) => (
                            <div
                                key={col.key}
                                className="tag-header-cell"
                                role="button"
                                tabIndex={0}
                                onClick={() => toggleSort(col.key)}
                                onKeyDown={(e) => {
                                    if (e.key === "Enter" || e.key === " ") {
                                        e.preventDefault();
                                        toggleSort(col.key);
                                    }
                                }}
                                title={tr("点击排序", "Click to sort")}
                            >
                                {col.label}
                                {sortKey === col.key && (
                                    <Icon
                                        name={sortDir === "asc" ? "arrow-up" : "arrow-down"}
                                        size={12}
                                    />
                                )}
                            </div>
                        ))}
                    </div>

                    {visible.length === 0 && (
                        <div className="empty-state" style={{ height: 200 }}>
                            <Icon name="inbox" size={36} />
                            <span>{tr("没有匹配的标签。", "No tags match the filter.")}</span>
                        </div>
                    )}

                    <div
                        className="tag-body"
                        style={{ height: virtualizer.getTotalSize() }}
                    >
                        {virtualizer.getVirtualItems().map((vi) => {
                            const tagId = visible[vi.index];
                            const value = rows.get(tagId);
                            const isSelected = selected.has(tagId);
                            return (
                                <div
                                    key={tagId}
                                    className={`tag-row${isSelected ? " selected" : ""}`}
                                    style={{
                                        position: "absolute",
                                        top: 0,
                                        left: 0,
                                        width: "100%",
                                        height: `${vi.size}px`,
                                        transform: `translateY(${vi.start}px)`,
                                    }}
                                    onDoubleClick={() => {
                                        // Writing needs a bound server; tags stay
                                        // visible after Disconnect.
                                        if (!progId) return;
                                        setWriteTarget({
                                            tagId,
                                            current: value?.value ?? "",
                                        });
                                    }}
                                    title={
                                        progId
                                            ? tr(
                                                  "双击写入新值",
                                                  "Double-click to write a new value",
                                              )
                                            : tr("未连接，无法写入", "Not connected; cannot write")
                                    }
                                >
                                    <div className="tag-cell checkbox-cell">
                                        <input
                                            type="checkbox"
                                            checked={isSelected}
                                            onChange={() => toggleSelected(group.id, tagId)}
                                            aria-label={tagId}
                                        />
                                    </div>
                                    <div className="tag-cell cell-id" title={tagId}>
                                        {tagId}
                                    </div>
                                    <div className="tag-cell cell-muted">
                                        {value?.data_type || "—"}
                                    </div>
                                    <div className="tag-cell cell-value">
                                        {value?.value || "—"}
                                    </div>
                                    <div className="tag-cell cell-muted">
                                        {value?.timestamp || "—"}
                                    </div>
                                    <div
                                        className={`tag-cell cell-quality${
                                            value?.quality === "Good" ? " good" : ""
                                        }`}
                                    >
                                        {value?.quality || "—"}
                                    </div>
                                </div>
                            );
                        })}
                    </div>
                </div>
            </div>

            {writeTarget && (
                <WriteDialog
                    tagId={writeTarget.tagId}
                    currentValue={writeTarget.current}
                    onClose={() => setWriteTarget(null)}
                />
            )}
        </div>
    );
}
