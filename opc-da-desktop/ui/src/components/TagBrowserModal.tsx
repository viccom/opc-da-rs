/**
 * Add Tags dialog: lazy branch tree (left) + virtualized leaf list (right).
 *
 * - Clicking a branch row selects it and loads its leaves.
 * - Chevron toggles subtree expansion; double-clicking a row also toggles.
 * - Add keeps the dialog open and clears the current selection so tags from
 *   several nodes can be added in one session (GPUI behaviour).
 */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { browseChildren, type BranchNode, type LeafNode } from "../api/tauri";
import { useConnectionStore } from "../stores/connection";
import { formatError } from "../lib/errors";
import { tr } from "../lib/i18n";
import { Icon } from "./Icon";

const ROOT_KEY = "__root__";
const branchKey = (id: string | null) => (id === null ? ROOT_KEY : id);

interface Props {
    onAdd: (tagIds: string[]) => void;
    onClose: () => void;
}

export function TagBrowserModal({ onAdd, onClose }: Props) {
    const progId = useConnectionStore((s) => s.progId);

    const [roots, setRoots] = useState<BranchNode[]>([]);
    const [childBranches, setChildBranches] = useState<Map<string, BranchNode[]>>(new Map());
    const [leavesByBranch, setLeavesByBranch] = useState<Map<string, LeafNode[]>>(new Map());
    const [expanded, setExpanded] = useState<Set<string>>(new Set());
    const [selectedBranch, setSelectedBranch] = useState<string | null>(null);
    const [selectedLeaves, setSelectedLeaves] = useState<Set<string>>(new Set());
    const [leafFilter, setLeafFilter] = useState("");
    const [error, setError] = useState<string | null>(null);
    const [loadingKeys, setLoadingKeys] = useState<Set<string>>(new Set());

    const inFlight = useRef<Set<string>>(new Set());
    const filterRef = useRef<HTMLInputElement>(null);
    const leafScrollRef = useRef<HTMLDivElement>(null);
    const onCloseRef = useRef(onClose);

    useEffect(() => {
        onCloseRef.current = onClose;
    }, [onClose]);

    // Focus the filter once; Escape always calls the latest close handler.
    useEffect(() => {
        filterRef.current?.focus();
        const onKey = (e: KeyboardEvent) => {
            if (e.key === "Escape") onCloseRef.current();
        };
        window.addEventListener("keydown", onKey);
        return () => window.removeEventListener("keydown", onKey);
    }, []);

    // Load root children once per connection.
    useEffect(() => {
        setError(null);
        setLoadingKeys((s) => new Set(s).add(ROOT_KEY));
        browseChildren(null)
            .then((children) => {
                setRoots(children.branches);
                setLeavesByBranch((m) => new Map(m).set(ROOT_KEY, children.leaves));
            })
            .catch((e) => setError(formatError(e)))
            .finally(() =>
                setLoadingKeys((s) => {
                    const next = new Set(s);
                    next.delete(ROOT_KEY);
                    return next;
                }),
            );
    }, [progId]);

    const ensureLoaded = useCallback(
        async (branchId: string) => {
            if (leavesByBranch.has(branchId) || inFlight.current.has(branchId)) return;
            inFlight.current.add(branchId);
            setLoadingKeys((s) => new Set(s).add(branchId));
            try {
                const children = await browseChildren(branchId);
                setChildBranches((m) => new Map(m).set(branchId, children.branches));
                setLeavesByBranch((m) => new Map(m).set(branchId, children.leaves));
            } catch (e) {
                setError(formatError(e));
            } finally {
                inFlight.current.delete(branchId);
                setLoadingKeys((s) => {
                    const next = new Set(s);
                    next.delete(branchId);
                    return next;
                });
            }
        },
        [leavesByBranch],
    );

    const pickBranch = (id: string | null) => {
        setSelectedBranch(id);
        setError(null);
        if (id !== null) void ensureLoaded(id);
    };

    const toggleExpand = (branch: BranchNode) => {
        void ensureLoaded(branch.id);
        setExpanded((s) => {
            const next = new Set(s);
            if (next.has(branch.id)) next.delete(branch.id);
            else next.add(branch.id);
            return next;
        });
    };

    const currentKey = branchKey(selectedBranch);
    const currentLeaves = leavesByBranch.get(currentKey) ?? [];
    const loadingCurrent = loadingKeys.has(currentKey);

    const visibleLeaves = useMemo(() => {
        const f = leafFilter.trim().toLowerCase();
        if (!f) return currentLeaves;
        return currentLeaves.filter(
            (leaf) =>
                leaf.name.toLowerCase().includes(f) ||
                leaf.item_id.toLowerCase().includes(f),
        );
    }, [currentLeaves, leafFilter]);

    const leafVirtualizer = useVirtualizer({
        count: visibleLeaves.length,
        getScrollElement: () => leafScrollRef.current,
        estimateSize: () => 28,
        overscan: 12,
    });

    // Reset the leaf list to the top when switching nodes or filtering.
    useEffect(() => {
        if (visibleLeaves.length > 0) leafVirtualizer.scrollToIndex(0);
        // scrollToIndex is stable; only node/filter changes should reset scroll.
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [currentKey, leafFilter]);

    const toggleLeaf = (itemId: string) => {
        setSelectedLeaves((s) => {
            const next = new Set(s);
            if (next.has(itemId)) next.delete(itemId);
            else next.add(itemId);
            return next;
        });
    };

    const addSelected = () => {
        if (selectedLeaves.size === 0) return;
        onAdd(Array.from(selectedLeaves));
        setSelectedLeaves(new Set());
    };

    const renderBranch = (branch: BranchNode, depth: number) => {
        const isExpanded = expanded.has(branch.id);
        const isSelected = selectedBranch === branch.id;
        const kids = childBranches.get(branch.id) ?? [];
        const loading = loadingKeys.has(branch.id);
        return (
            <div key={branch.id}>
                <div
                    className={`tree-row${isSelected ? " selected" : ""}`}
                    style={{ paddingLeft: 4 + depth * 16 }}
                    onClick={() => pickBranch(branch.id)}
                    onDoubleClick={() => toggleExpand(branch)}
                >
                    <button
                        type="button"
                        className="tree-twist"
                        onClick={(e) => {
                            e.stopPropagation();
                            toggleExpand(branch);
                        }}
                        aria-label={
                            isExpanded ? tr("折叠分支", "Collapse branch") : tr("展开分支", "Expand branch")
                        }
                    >
                        <Icon name={isExpanded ? "chevron-down" : "chevron-right"} size={14} />
                    </button>
                    <Icon
                        name={isExpanded ? "folder-open" : "folder"}
                        size={15}
                        className="tree-icon"
                    />
                    <span className="tree-name" title={branch.id}>
                        {branch.name}
                    </span>
                    {loading && <Icon name="loader" size={14} spin className="muted" />}
                </div>
                {isExpanded && kids.map((child) => renderBranch(child, depth + 1))}
            </div>
        );
    };

    return (
        <div className="modal-backdrop" onClick={onClose}>
            <div
                className="modal"
                role="dialog"
                aria-modal="true"
                onClick={(e) => e.stopPropagation()}
            >
                <header className="modal-header">
                    {tr("添加标签 —", "Add Tags from")} {progId ?? tr("（根）", "(root)")}
                </header>
                {error && <div className="modal-error error-text">{error}</div>}
                <div className="modal-body">
                    <div className="browser-tree">
                        <div
                            className={`tree-row${selectedBranch === null ? " selected" : ""}`}
                            onClick={() => pickBranch(null)}
                        >
                            <span className="tree-twist" />
                            <Icon name="globe" size={15} className="tree-icon" />
                            <span className="tree-name">{progId ?? tr("（根）", "(root)")}</span>
                        </div>
                        <div className="tree-scroll">
                            {loadingKeys.has(ROOT_KEY) && roots.length === 0 ? (
                                <div className="hint-text" style={{ padding: 8 }}>
                                    {tr("加载中…", "Loading…")}
                                </div>
                            ) : roots.length === 0 ? (
                                <div className="hint-text" style={{ padding: 8 }}>
                                    {tr("此节点下没有分支。", "No branches under this node.")}
                                </div>
                            ) : (
                                roots.map((branch) => renderBranch(branch, 0))
                            )}
                        </div>
                    </div>

                    <div className="leaf-pane">
                        <div className="leaf-toolbar">
                            <div className="search-box">
                                <Icon name="search" size={14} />
                                <input
                                    ref={filterRef}
                                    className="input"
                                    value={leafFilter}
                                    onChange={(e) => setLeafFilter(e.target.value)}
                                    placeholder={tr("过滤标签…", "Filter leaves…")}
                                />
                            </div>
                            <button
                                className="btn btn-outline btn-sm"
                                disabled={visibleLeaves.length === 0}
                                onClick={() =>
                                    setSelectedLeaves((s) => {
                                        const next = new Set(s);
                                        for (const leaf of visibleLeaves) next.add(leaf.item_id);
                                        return next;
                                    })
                                }
                            >
                                {tr("全选", "All")}
                            </button>
                            <button
                                className="btn btn-outline btn-sm"
                                disabled={selectedLeaves.size === 0}
                                onClick={() => setSelectedLeaves(new Set())}
                            >
                                {tr("清空", "None")}
                            </button>
                            <span className="leaf-count">
                                {visibleLeaves.length} {tr("tags", "tags")}
                            </span>
                        </div>

                        <div ref={leafScrollRef} className="leaf-scroll">
                            {loadingCurrent ? (
                                <div className="hint-text" style={{ padding: 10 }}>
                                    {tr("加载中…", "Loading…")}
                                </div>
                            ) : visibleLeaves.length === 0 ? (
                                <div className="hint-text" style={{ padding: 10 }}>
                                    {tr("此节点下没有标签。", "No tags under this node.")}
                                </div>
                            ) : (
                                <div
                                    style={{
                                        height: leafVirtualizer.getTotalSize(),
                                        position: "relative",
                                    }}
                                >
                                    {leafVirtualizer.getVirtualItems().map((vi) => {
                                        const leaf = visibleLeaves[vi.index];
                                        return (
                                            <div
                                                key={leaf.item_id}
                                                className="leaf-row"
                                                style={{
                                                    position: "absolute",
                                                    top: 0,
                                                    left: 0,
                                                    width: "100%",
                                                    height: `${vi.size}px`,
                                                    transform: `translateY(${vi.start}px)`,
                                                }}
                                                onClick={() => toggleLeaf(leaf.item_id)}
                                                title={leaf.item_id}
                                            >
                                                <input
                                                    type="checkbox"
                                                    checked={selectedLeaves.has(leaf.item_id)}
                                                    onChange={() => toggleLeaf(leaf.item_id)}
                                                    onClick={(e) => e.stopPropagation()}
                                                    aria-label={leaf.item_id}
                                                />
                                                <span className="leaf-name">{leaf.name}</span>
                                            </div>
                                        );
                                    })}
                                </div>
                            )}
                        </div>
                    </div>
                </div>

                <footer className="modal-footer">
                    <span className="count">
                        {selectedLeaves.size} {tr("已选", "selected")}
                    </span>
                    <span className="spacer" />
                    <button
                        className="btn btn-outline"
                        disabled={selectedLeaves.size === 0}
                        onClick={() => setSelectedLeaves(new Set())}
                    >
                        {tr("取消选择", "Cancel selection")}
                    </button>
                    <button
                        className="btn btn-primary"
                        disabled={selectedLeaves.size === 0}
                        onClick={addSelected}
                    >
                        {tr("添加", "Add")}
                        {selectedLeaves.size > 0 ? ` (${selectedLeaves.size})` : ""}
                    </button>
                    <button className="btn btn-outline" onClick={onClose}>
                        {tr("关闭", "Close")}
                    </button>
                </footer>
            </div>
        </div>
    );
}
