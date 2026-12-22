/** Apply the system light/dark appearance once at startup (mirrors the GPUI client). */
export function applySystemTheme(): void {
    const dark = window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? false;
    document.documentElement.dataset.theme = dark ? "dark" : "light";
}
