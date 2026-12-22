/** Tauri commands serialize errors as `{ kind, message }`; String(e) would print
 *  "[object Object]" and hide the useful text. Normalize every catch through this. */
export function formatError(error: unknown): string {
    if (typeof error === "string") return error;
    if (error && typeof error === "object") {
        const message = (error as { message?: unknown }).message;
        if (typeof message === "string" && message.trim()) return message;
        const kind = (error as { kind?: unknown }).kind;
        if (typeof kind === "string" && kind.trim()) return kind;
    }
    try {
        return JSON.stringify(error) ?? String(error);
    } catch {
        return String(error);
    }
}
