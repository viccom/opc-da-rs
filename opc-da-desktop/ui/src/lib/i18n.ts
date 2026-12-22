/** UI language: Windows/WebView UI language, with a localStorage override for testing. */

export type Lang = "zh" | "en";

const LANG_KEY = "opc-da-desktop:lang";

function detectLang(): Lang {
    try {
        const override = localStorage.getItem(LANG_KEY)?.trim().toLowerCase();
        if (override?.startsWith("zh")) return "zh";
        if (override?.startsWith("en")) return "en";
    } catch {
        // localStorage may be unavailable (privacy mode); fall through.
    }
    const nav = typeof navigator === "undefined" ? "en" : navigator.language;
    return nav.toLowerCase().startsWith("zh") ? "zh" : "en";
}

export const lang: Lang = detectLang();

/** Pick the current language's string. All UI text goes through this. */
export function tr(zh: string, en: string): string {
    return lang === "zh" ? zh : en;
}
