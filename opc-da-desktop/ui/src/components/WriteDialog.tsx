import { useEffect, useRef, useState } from "react";
import { writeTagValue } from "../api/tauri";
import { formatError } from "../lib/errors";
import { tr } from "../lib/i18n";
import { useSubscriptionStore } from "../stores/subscription";

interface Props {
    tagId: string;
    currentValue: string;
    onClose: () => void;
}

/** Parse the input into a JSON scalar: bool / integer / float / string. */
function parseValue(text: string): unknown {
    const t = text.trim();
    if (t.toLowerCase() === "true") return true;
    if (t.toLowerCase() === "false") return false;
    if (/^-?\d+$/.test(t)) {
        const n = Number.parseInt(t, 10);
        return Number.isSafeInteger(n) ? n : Number(t);
    }
    if (/^-?\d*\.\d+$/.test(t)) return Number.parseFloat(t);
    return t;
}

/** Modal write dialog (double-click a table row). */
export function WriteDialog({ tagId, currentValue, onClose }: Props) {
    const [value, setValue] = useState(currentValue);
    const setLastWrite = useSubscriptionStore((s) => s.setLastWrite);
    const inputRef = useRef<HTMLInputElement>(null);
    const onCloseRef = useRef(onClose);

    useEffect(() => {
        onCloseRef.current = onClose;
    }, [onClose]);

    useEffect(() => {
        inputRef.current?.focus();
        inputRef.current?.select();
    }, []);

    useEffect(() => {
        const onKey = (e: KeyboardEvent) => {
            if (e.key === "Escape") onCloseRef.current();
        };
        window.addEventListener("keydown", onKey);
        return () => window.removeEventListener("keydown", onKey);
    }, []);

    const canWrite = value.trim().length > 0;

    const submit = () => {
        if (!canWrite) return;
        const parsed = parseValue(value);
        onClose();
        void writeTagValue(tagId, parsed)
            .then((result) => {
                setLastWrite({
                    tagId,
                    success: result.success,
                    message: result.success
                        ? `${tr("写入", "write")} ${tagId} = OK`
                        : `${tr("写入", "write")} ${tagId} FAILED: ${result.error ?? ""}`,
                });
            })
            .catch((e) => {
                setLastWrite({
                    tagId,
                    success: false,
                    message: `${tr("写入", "write")} ${tagId} FAILED: ${formatError(e)}`,
                });
            });
    };

    return (
        <div className="modal-backdrop" onClick={onClose}>
            <div
                className="modal small"
                role="dialog"
                aria-modal="true"
                aria-label={tr("写入", "Write to") + " " + tagId}
                onClick={(e) => e.stopPropagation()}
            >
                <header className="modal-header">
                    {tr("写入", "Write to")} <span className="mono">{tagId}</span>
                </header>
                <div className="write-body">
                    <span className="write-hint">
                        {tr("当前值：", "Current value: ")}
                        <span className="mono">{currentValue || "—"}</span>
                        <br />
                        {tr(
                            "新值：true / false、整数、浮点或文本。",
                            "New value: true / false, integer, float or text.",
                        )}
                    </span>
                    <input
                        ref={inputRef}
                        className="input"
                        value={value}
                        onChange={(e) => setValue(e.target.value)}
                        onKeyDown={(e) => {
                            if (e.key === "Enter") submit();
                        }}
                    />
                    <div className="modal-footer" style={{ padding: "4px 0 0", borderTop: "none" }}>
                        <span className="spacer" />
                        <button className="btn btn-outline" onClick={onClose}>
                            {tr("取消", "Cancel")}
                        </button>
                        <button
                            className="btn btn-primary"
                            onClick={submit}
                            disabled={!canWrite}
                        >
                            {tr("写入", "Write")}
                        </button>
                    </div>
                </div>
            </div>
        </div>
    );
}
