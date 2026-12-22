/**
 * Subscription state: multiple named subscription groups.
 *
 * Each group owns its tag set, refresh rate, OPC cookie, and a
 * `Map<tag_id, TagUpdate>` rows table. Channel updates are coalesced per
 * animation frame so a 1000-tag stream does not re-render React per message.
 */

import { create } from "zustand";
import type { FusionEventDto, SubscriptionEventDto, TagUpdate } from "../api/tauri";
import {
    subscribeTags as subscribeApi,
    unsubscribeTags as unsubscribeApi,
    subscribeTagsChannel,
    subscribeFusionTags as subscribeFusionApi,
    unsubscribeFusionTags as unsubscribeFusionApi,
    subscribeFusionChannel,
} from "../api/tauri";
import { formatError } from "../lib/errors";
import { tr } from "../lib/i18n";

export type SubscriptionMode = "subscription" | "fusion";

export interface LastWrite {
    tagId: string;
    success: boolean;
    message: string;
}

export interface GroupState {
    id: string;
    name: string;
    /** Refresh rate in ms. */
    rate: number;
    /** Tag IDs chosen for this group (not yet necessarily subscribed). */
    tagIds: string[];
    /** Rows selected in the table (stable across sort/filter). */
    selected: Set<string>;
    /** 纯订阅（OnDataChange）或融合（订阅优先 + 同步兜底）。 */
    mode: SubscriptionMode;
    /** Backend cookie / fusion handle; non-null while streaming. */
    cookie: number | null;
    /** Fusion status text (push mode / sync fallback); null for plain mode. */
    fusionStatus: string | null;
    /** Live values, keyed by tag id. */
    rows: Map<string, TagUpdate>;
    busy: boolean;
    error: string | null;
}

interface SubscriptionState {
    groups: Map<string, GroupState>;
    activeGroupId: string | null;
    filter: string;
    /** Server whose tag lists the groups belong to (GPUI's tags_server). */
    tagsServer: string | null;
    /** Last write result shown in the status bar. */
    lastWrite: LastWrite | null;

    setFilter: (filter: string) => void;
    setLastWrite: (write: LastWrite | null) => void;

    addGroup: () => string;
    removeGroup: (id: string) => Promise<void>;
    setActive: (id: string) => void;
    setGroupName: (id: string, name: string) => void;
    setGroupRate: (id: string, rate: number) => void;
    setGroupMode: (id: string, mode: SubscriptionMode) => Promise<void>;

    /** Merge tags into the group; restarts the stream when it is running. */
    addTags: (id: string, tagIds: string[]) => number;
    /** Remove tags from the group; restarts the stream when it is running. */
    removeTags: (id: string, tagIds: string[]) => number;

    setSelected: (id: string, tagIds: Iterable<string>) => void;
    toggleSelected: (id: string, tagId: string) => void;
    clearSelected: (id: string) => void;

    startGroup: (id: string) => Promise<void>;
    stopGroup: (id: string) => Promise<void>;
    /** Host/credentials changed: stop streams, keep groups + tags, defer tag clear. */
    onRebinding: () => void;
    /** Connected to a server: clear tags only when it differs from tagsServer. */
    onConnected: (progId: string) => void;
    /** Backend disconnected: keep groups + tags, clear runtime state. */
    onDisconnected: () => void;
}

let groupSeq = 0;

// Tauri Channel objects must stay referenced from JS, or they are GC'd and the
// backend's channel.send goes nowhere. Kept until stop/remove.
const groupChannels = new Map<
    string,
    ReturnType<typeof subscribeTagsChannel> | ReturnType<typeof subscribeFusionChannel>
>();

/** Per-group generation counter: a stop/replace invalidates an in-flight start. */
const runSeq = new Map<string, number>();
function nextRunSeq(id: string): number {
    const next = (runSeq.get(id) ?? 0) + 1;
    runSeq.set(id, next);
    return next;
}

function sameTagIds(a: readonly string[], b: readonly string[]): boolean {
    return a.length === b.length && a.every((tag, index) => tag === b[index]);
}

async function unsubscribeByMode(mode: SubscriptionMode, cookie: number): Promise<void> {
    const unsub = mode === "fusion" ? unsubscribeFusionApi : unsubscribeApi;
    await unsub(cookie).catch(() => undefined);
}

/**
 * Row-content version, separate from the structural group state.
 *
 * Data flushes mutate each group's `rows` Map in place and bump this counter,
 * so only the active table re-renders (60 fps max); the sidebar/editor do not
 * re-render and large Maps are never cloned per frame.
 */
const useRowsVersionStore = create<{ version: number }>(() => ({ version: 0 }));

export function useGroupRowsVersion(): number {
    return useRowsVersionStore((s) => s.version);
}

export const useSubscriptionStore = create<SubscriptionState>((set, get) => {
    // Pending per-frame row updates: group -> (tag -> latest value).
    const pending = new Map<string, Map<string, TagUpdate>>();
    let rafId: number | null = null;

    const flushPending = () => {
        rafId = null;
        if (pending.size === 0) return;
        let changed = false;
        for (const [id, updates] of pending) {
            const cur = get().groups.get(id);
            if (!cur) continue;
            // Mutate the live rows Map in place: no O(n) Map copy per frame.
            for (const [tag, update] of updates) {
                cur.rows.set(tag, update);
                changed = true;
            }
        }
        pending.clear();
        if (changed) {
            useRowsVersionStore.setState((s) => ({ version: s.version + 1 }));
        }
    };

    const queueRows = (id: string, update: TagUpdate) => {
        let rows = pending.get(id);
        if (!rows) {
            rows = new Map();
            pending.set(id, rows);
        }
        rows.set(update.tag_id, update);
        if (rafId === null) {
            rafId = requestAnimationFrame(flushPending);
        }
    };

    const dropPending = (id?: string) => {
        if (id === undefined) pending.clear();
        else pending.delete(id);
        if (pending.size === 0 && rafId !== null) {
            cancelAnimationFrame(rafId);
            rafId = null;
        }
    };

    const patchGroup = (id: string, patch: Partial<GroupState>) => {
        set((state) => {
            const cur = state.groups.get(id);
            if (!cur) return {};
            const next = new Map(state.groups);
            next.set(id, { ...cur, ...patch });
            return { groups: next };
        });
    };

    const clearRuntime = (tagIdsToo: boolean) => {
        for (const id of get().groups.keys()) nextRunSeq(id);
        groupChannels.clear();
        dropPending();
        set((state) => {
            const next = new Map<string, GroupState>();
            for (const g of state.groups.values()) {
                next.set(g.id, {
                    ...g,
                    tagIds: tagIdsToo ? [] : g.tagIds,
                    selected: new Set(),
                    cookie: null,
                    rows: new Map(),
                    fusionStatus: null,
                    busy: false,
                    error: null,
                });
            }
            return {
                groups: next,
                tagsServer: tagIdsToo ? null : state.tagsServer,
                lastWrite: null,
            };
        });
    };

    return {
        groups: new Map(),
        activeGroupId: null,
        filter: "",
        tagsServer: null,
        lastWrite: null,

        setFilter: (filter) => set({ filter }),
        setLastWrite: (lastWrite) => set({ lastWrite }),

        addGroup: () => {
            groupSeq += 1;
            const id = `g${groupSeq}`;
            const group: GroupState = {
                id,
                name: `Group ${groupSeq}`,
                rate: 1000,
                tagIds: [],
                selected: new Set(),
                mode: "subscription",
                cookie: null,
                fusionStatus: null,
                rows: new Map(),
                busy: false,
                error: null,
            };
            set((state) => {
                const next = new Map(state.groups);
                next.set(id, group);
                return { groups: next, activeGroupId: id };
            });
            return id;
        },

        removeGroup: async (id) => {
            const g = get().groups.get(id);
            nextRunSeq(id);
            if (g && g.cookie !== null) {
                const unsub = g.mode === "fusion" ? unsubscribeFusionApi : unsubscribeApi;
                await unsub(g.cookie).catch(() => undefined);
            }
            groupChannels.delete(id);
            dropPending(id);
            runSeq.delete(id);
            set((state) => {
                const next = new Map(state.groups);
                next.delete(id);
                const active =
                    state.activeGroupId === id
                        ? (next.keys().next().value ?? null)
                        : state.activeGroupId;
                return { groups: next, activeGroupId: active };
            });
        },

        setActive: (id) => set({ activeGroupId: id }),

        setGroupName: (id, name) => patchGroup(id, { name }),

        setGroupRate: (id, rate) => {
            const next = Number.isFinite(rate)
                ? Math.min(60_000, Math.max(1, Math.floor(rate)))
                : 1000;
            patchGroup(id, { rate: next });
        },

        setGroupMode: async (id, mode) => {
            const g = get().groups.get(id);
            if (!g || g.mode === mode) return;
            if (g.cookie !== null) await get().stopGroup(id);
            patchGroup(id, { mode, fusionStatus: null });
        },

        addTags: (id, tagIds) => {
            const g = get().groups.get(id);
            if (!g) return 0;
            const merged = new Set(g.tagIds);
            const before = merged.size;
            for (const tag of tagIds) merged.add(tag);
            if (merged.size === before) return 0;
            patchGroup(id, { tagIds: Array.from(merged), error: null });
            if (g.cookie !== null) void get().startGroup(id);
            return merged.size - before;
        },

        removeTags: (id, tagIds) => {
            const g = get().groups.get(id);
            if (!g) return 0;
            const drop = new Set(tagIds);
            const kept = g.tagIds.filter((t) => !drop.has(t));
            if (kept.length === g.tagIds.length) return 0;
            const rows = new Map(g.rows);
            const selected = new Set(g.selected);
            for (const tag of drop) {
                rows.delete(tag);
                selected.delete(tag);
            }
            patchGroup(id, { tagIds: kept, rows, selected });
            if (g.cookie !== null) {
                // Removing the last tag must stop the stream (startGroup rejects
                // empty tag sets), otherwise the old subscription keeps pushing.
                if (kept.length === 0) void get().stopGroup(id);
                else void get().startGroup(id);
            }
            return g.tagIds.length - kept.length;
        },

        setSelected: (id, tagIds) => patchGroup(id, { selected: new Set(tagIds) }),

        toggleSelected: (id, tagId) => {
            const g = get().groups.get(id);
            if (!g) return;
            const selected = new Set(g.selected);
            if (selected.has(tagId)) selected.delete(tagId);
            else selected.add(tagId);
            patchGroup(id, { selected });
        },

        clearSelected: (id) => patchGroup(id, { selected: new Set() }),

        startGroup: async (id) => {
            const g = get().groups.get(id);
            if (!g) return;
            if (g.tagIds.length === 0) {
                // A concurrent remove may have emptied the group while a restart
                // was settling; always leave it stopped instead of stuck busy.
                if (g.cookie !== null) await get().stopGroup(id);
                else {
                    patchGroup(id, {
                        busy: false,
                        rows: new Map(),
                        fusionStatus: null,
                    });
                }
                return;
            }
            const seq = nextRunSeq(id);
            dropPending(id);
            const requested = { tags: g.tagIds.slice(), rate: g.rate, mode: g.mode };
            patchGroup(id, { busy: true, error: null, fusionStatus: null });
            try {
                if (g.cookie !== null) {
                    await unsubscribeByMode(g.mode, g.cookie);
                    if (runSeq.get(id) !== seq) return;
                    patchGroup(id, { cookie: null, rows: new Map() });
                }

                let cookie: number;
                let cleanupChannel: () => void;
                if (g.mode === "fusion") {
                    const channel = subscribeFusionChannel();
                    groupChannels.set(id, channel);
                    cleanupChannel = () => {
                        if (groupChannels.get(id) === channel) groupChannels.delete(id);
                    };
                    channel.onmessage = (ev: FusionEventDto) => {
                        if (runSeq.get(id) !== seq) return;
                        const cur = get().groups.get(id);
                        if (!cur) return;
                        if (ev.kind === "Batch") {
                            for (const update of ev.values) queueRows(id, update);
                        } else if (ev.kind === "Subscribed") {
                            patchGroup(id, {
                                fusionStatus: tr("推送模式", "Push mode"),
                            });
                        } else {
                            patchGroup(id, {
                                fusionStatus:
                                    tr("同步兜底：", "Sync fallback: ") + ev.message,
                            });
                        }
                    };
                    cookie = (await subscribeFusionApi(requested.tags, requested.rate, channel))
                        .cookie;
                } else {
                    const channel = subscribeTagsChannel();
                    groupChannels.set(id, channel);
                    cleanupChannel = () => {
                        if (groupChannels.get(id) === channel) groupChannels.delete(id);
                    };
                    channel.onmessage = (ev: SubscriptionEventDto) => {
                        // Drop late messages from a stopped/replaced channel.
                        if (runSeq.get(id) !== seq || !get().groups.has(id)) return;
                        if (ev.kind === "Batch") {
                            for (const update of ev.values) queueRows(id, update);
                        }
                    };
                    cookie = (await subscribeApi(requested.tags, requested.rate, channel)).cookie;
                }

                // The group may have been stopped/removed/replaced while subscribe
                // was in flight.
                if (runSeq.get(id) !== seq) {
                    await unsubscribeByMode(g.mode, cookie);
                    cleanupChannel();
                    return;
                }
                const cur = get().groups.get(id);
                if (!cur) {
                    await unsubscribeByMode(g.mode, cookie);
                    cleanupChannel();
                    return;
                }

                // Tag set / rate changed during the subscribe round-trip: do not
                // present a subscription that does not match the UI. Removing the
                // last tag stops; anything else re-subscribes with the new state.
                const tagsChanged = !sameTagIds(cur.tagIds, requested.tags);
                const needsRestart =
                    cur.rate !== requested.rate || cur.mode !== requested.mode || tagsChanged;
                if (cur.tagIds.length === 0 || needsRestart) {
                    await unsubscribeByMode(g.mode, cookie);
                    cleanupChannel();
                    if (runSeq.get(id) !== seq) return;
                    patchGroup(id, { cookie: null, rows: new Map() });
                    // Re-read: another edit may have landed while unsubscribing.
                    const latest = get().groups.get(id);
                    if (!latest || latest.tagIds.length === 0) {
                        patchGroup(id, {
                            busy: false,
                            fusionStatus: null,
                        });
                    } else {
                        // Keep busy=true; the fresh start owns the rest of the cycle.
                        void get().startGroup(id);
                    }
                    return;
                }

                patchGroup(id, { cookie, busy: false });
            } catch (e) {
                if (runSeq.get(id) !== seq) return;
                groupChannels.delete(id);
                patchGroup(id, { busy: false, error: formatError(e) });
            }
        },

        stopGroup: async (id) => {
            const g = get().groups.get(id);
            if (!g) return;
            nextRunSeq(id);
            dropPending(id);
            if (g.cookie === null) return;
            patchGroup(id, { busy: true });
            try {
                const unsub = g.mode === "fusion" ? unsubscribeFusionApi : unsubscribeApi;
                await unsub(g.cookie).catch(() => undefined);
                groupChannels.delete(id);
                patchGroup(id, {
                    cookie: null,
                    rows: new Map(),
                    fusionStatus: null,
                    busy: false,
                });
            } catch (e) {
                patchGroup(id, { busy: false, error: formatError(e) });
            }
        },

        onRebinding: () => {
            clearRuntime(false);
            set({ tagsServer: null });
        },

        onConnected: (progId) => {
            if (get().tagsServer === progId) return;
            clearRuntime(true);
            set({ tagsServer: progId });
        },

        onDisconnected: () => {
            clearRuntime(false);
        },
    };
});
