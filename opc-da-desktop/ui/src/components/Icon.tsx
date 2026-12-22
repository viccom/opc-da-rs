import type { ReactNode } from "react";

export type IconName =
    | "network"
    | "server"
    | "dashboard"
    | "plus"
    | "play"
    | "square"
    | "search"
    | "chevron-right"
    | "chevron-down"
    | "folder"
    | "folder-open"
    | "globe"
    | "x"
    | "loader"
    | "inbox"
    | "info"
    | "refresh"
    | "activity"
    | "alert"
    | "arrow-up"
    | "arrow-down";

/** Minimal inline Lucide-style icon set (24×24 stroke paths, MIT). */
const PATHS: Record<IconName, ReactNode> = {
    network: (
        <>
            <rect x="16" y="16" width="6" height="6" rx="1" />
            <rect x="2" y="16" width="6" height="6" rx="1" />
            <rect x="9" y="2" width="6" height="6" rx="1" />
            <path d="M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3" />
            <path d="M12 12V8" />
        </>
    ),
    server: (
        <>
            <rect width="20" height="8" x="2" y="2" rx="2" />
            <rect width="20" height="8" x="2" y="14" rx="2" />
            <path d="M6 6h.01M6 18h.01" />
        </>
    ),
    dashboard: (
        <>
            <rect width="7" height="9" x="3" y="3" rx="1" />
            <rect width="7" height="5" x="14" y="3" rx="1" />
            <rect width="7" height="9" x="14" y="12" rx="1" />
            <rect width="7" height="5" x="3" y="16" rx="1" />
        </>
    ),
    plus: <path d="M5 12h14M12 5v14" />,
    play: <polygon points="6 3 20 12 6 21 6 3" />,
    square: <rect width="18" height="18" x="3" y="3" rx="2" />,
    search: (
        <>
            <circle cx="11" cy="11" r="8" />
            <path d="m21 21-4.3-4.3" />
        </>
    ),
    "chevron-right": <path d="m9 18 6-6-6-6" />,
    "chevron-down": <path d="m6 9 6 6 6-6" />,
    folder: (
        <path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z" />
    ),
    "folder-open": (
        <path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2" />
    ),
    globe: (
        <>
            <circle cx="12" cy="12" r="10" />
            <path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20" />
            <path d="M2 12h20" />
        </>
    ),
    x: <path d="M18 6 6 18M6 6l12 12" />,
    loader: <path d="M21 12a9 9 0 1 1-6.219-8.56" />,
    inbox: (
        <>
            <polyline points="22 12 16 12 14 15 10 15 8 12 2 12" />
            <path d="M5.45 5.11 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z" />
        </>
    ),
    info: (
        <>
            <circle cx="12" cy="12" r="10" />
            <path d="M12 16v-4M12 8h.01" />
        </>
    ),
    refresh: (
        <>
            <path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8" />
            <path d="M21 3v5h-5" />
            <path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16" />
            <path d="M8 16H3v5" />
        </>
    ),
    activity: <path d="M22 12h-4l-3 9L9 3l-3 9H2" />,
    alert: (
        <>
            <circle cx="12" cy="12" r="10" />
            <path d="M12 8v4M12 16h.01" />
        </>
    ),
    "arrow-up": <path d="m5 12 7-7 7 7M12 19V5" />,
    "arrow-down": <path d="M12 5v14m7-7-7 7-7-7" />,
};

interface IconProps {
    name: IconName;
    size?: number;
    className?: string;
    /** CSS animation for the loader icon. */
    spin?: boolean;
}

export function Icon({ name, size = 16, className, spin }: IconProps) {
    return (
        <svg
            className={`icon${spin ? " icon-spin" : ""}${className ? ` ${className}` : ""}`}
            width={size}
            height={size}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth={2}
            strokeLinecap="round"
            strokeLinejoin="round"
            aria-hidden="true"
        >
            {PATHS[name]}
        </svg>
    );
}
