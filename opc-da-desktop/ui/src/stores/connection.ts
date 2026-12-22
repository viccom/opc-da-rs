/**
 * Connection state: host, server list, currently bound ProgID.
 */

import { create } from "zustand";
import type { ServerInfo } from "../api/tauri";
import {
    listServers as listServersApi,
    connect as connectApi,
    disconnect as disconnectApi,
    setHost as setHostApi,
} from "../api/tauri";
import { formatError } from "../lib/errors";
import { useSubscriptionStore } from "./subscription";

interface ConnectionState {
    host: string;
    /** DCOM credentials (empty user = current logged-in user). */
    user: string;
    password: string;
    domain: string;
    /** Signature of host+creds the backend client is bound to (rebuild dedup). */
    connectedSig: string;
    servers: ServerInfo[];
    progId: string | null;
    /** ProgID currently being connected (serializes server clicks). */
    connecting: string | null;
    loading: boolean;
    error: string | null;

    setHost: (host: string) => void;
    setUser: (user: string) => void;
    setPassword: (password: string) => void;
    setDomain: (domain: string) => void;
    refresh: () => Promise<void>;
    bind: (progId: string) => Promise<void>;
    unbind: () => Promise<void>;
}

export const useConnectionStore = create<ConnectionState>((set, get) => ({
    host: "localhost",
    user: "",
    password: "",
    domain: "",
    connectedSig: "localhost\0\0\0",
    servers: [],
    progId: null,
    connecting: null,
    loading: false,
    error: null,

    setHost: (host) => set({ host }),
    setUser: (user) => set({ user }),
    setPassword: (password) => set({ password }),
    setDomain: (domain) => set({ domain }),

    refresh: async () => {
        if (get().loading || get().connecting !== null) return;
        set({ loading: true, error: null });
        try {
            const { host: rawHost, user: rawUser, password, domain: rawDomain } = get();
            const host = rawHost.trim() || "localhost";
            const user = rawUser.trim();
            const domain = rawDomain.trim();
            const sig = `${host}\0${user}\0${password}\0${domain}`;
            // Host OR credentials changed: rebuild the backend client (which tears
            // down its subscriptions). Groups and their tag lists are kept, matching
            // the GPUI client; the next connect to a different server clears tags.
            if (sig !== get().connectedSig) {
                await setHostApi(host, user, password, domain);
                useSubscriptionStore.getState().onRebinding();
                set({
                    connectedSig: sig,
                    progId: null,
                    servers: [],
                    error: null,
                });
            }
            const servers = await listServersApi(host);
            set({ servers, loading: false });
        } catch (e) {
            set({ error: formatError(e), loading: false });
        }
    },

    bind: async (progId) => {
        if (get().connecting !== null || get().progId === progId) return;
        set({ connecting: progId, error: null });
        try {
            await connectApi(progId);
            useSubscriptionStore.getState().onConnected(progId);
            set({ progId, connecting: null, error: null });
        } catch (e) {
            set({ connecting: null, error: formatError(e) });
        }
    },

    unbind: async () => {
        if (get().connecting !== null) return;
        try {
            await disconnectApi();
            // Backend disconnect stops every subscription; keep group config so a
            // reconnect to the same server reuses the tag lists.
            useSubscriptionStore.getState().onDisconnected();
            set({ progId: null, error: null });
        } catch (e) {
            set({ error: formatError(e) });
        }
    },
}));
