import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { lang, tr } from "./lib/i18n";
import { applySystemTheme } from "./lib/theme";
import "./styles.css";

applySystemTheme();

const title = tr("OPC DA 客户端", "OPC DA Client");
document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
document.title = title;
void (async () => {
    try {
        const { getCurrentWindow } = await import("@tauri-apps/api/window");
        await getCurrentWindow().setTitle(title);
    } catch {
        // Plain browser (vite dev/preview) has no Tauri window; document.title is enough.
    }
})();

ReactDOM.createRoot(document.getElementById("root")!).render(
    <React.StrictMode>
        <App />
    </React.StrictMode>,
);
