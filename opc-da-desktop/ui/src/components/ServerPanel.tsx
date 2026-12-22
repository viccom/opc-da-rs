import { Card } from "./Card";
import { Icon } from "./Icon";
import { useConnectionStore } from "../stores/connection";
import { tr } from "../lib/i18n";

/** Top-left card: host/credentials, refresh, clickable server list. */
export function ServerPanel() {
    const {
        host,
        user,
        password,
        domain,
        servers,
        progId,
        connecting,
        loading,
        error,
        setHost,
        setUser,
        setPassword,
        setDomain,
        refresh,
        bind,
    } = useConnectionStore();

    return (
        <Card
            icon="server"
            title={tr("服务器", "Server")}
            bodyClassName="server-card-body"
            actions={
                <button
                    className="btn btn-ghost btn-sm"
                    onClick={() => void refresh()}
                    disabled={loading || connecting !== null}
                >
                    <Icon name={loading ? "loader" : "refresh"} size={14} spin={loading} />
                    {loading ? tr("刷新中…", "Refreshing…") : tr("刷新", "Refresh")}
                </button>
            }
        >
            <div className="server-grid">
                <div className="server-fields">
                    <div className="server-fields-list">
                        <label className="field field-row">
                            <span className="field-label">{tr("主机", "Host")}</span>
                            <input
                                className="input"
                                value={host}
                                onChange={(e) => setHost(e.target.value)}
                                placeholder="localhost"
                                disabled={loading}
                            />
                        </label>
                        <label className="field field-row">
                            <span className="field-label">{tr("域", "Domain")}</span>
                            <input
                                className="input"
                                value={domain}
                                onChange={(e) => setDomain(e.target.value)}
                                placeholder={tr("可选", "Optional")}
                                disabled={loading}
                            />
                        </label>
                        <label className="field field-row">
                            <span className="field-label">{tr("用户", "User")}</span>
                            <input
                                className="input"
                                value={user}
                                onChange={(e) => setUser(e.target.value)}
                                placeholder={tr("当前用户", "Current user")}
                                disabled={loading}
                            />
                        </label>
                        <label className="field field-row">
                            <span className="field-label">{tr("密码", "Password")}</span>
                            <input
                                className="input"
                                type="password"
                                value={password}
                                onChange={(e) => setPassword(e.target.value)}
                                placeholder={tr("当前用户", "Current user")}
                                disabled={loading}
                            />
                        </label>
                    </div>
                    {error && <div className="error-text">{error}</div>}
                </div>

                <div className="server-list">
                    {servers.length === 0 && (
                        <div className="hint-text" style={{ padding: "6px 8px" }}>
                            {loading
                                ? tr("加载中…", "Loading…")
                                : tr("（无服务器）", "(no servers)")}
                        </div>
                    )}
                    {servers.map((server) => (
                        <div
                            key={server.prog_id}
                            className={`server-row${progId === server.prog_id ? " selected" : ""}${
                                connecting !== null ? " disabled" : ""
                            }`}
                            title={server.prog_id}
                            onClick={() => {
                                if (
                                    !loading &&
                                    connecting === null &&
                                    progId !== server.prog_id
                                ) {
                                    void bind(server.prog_id);
                                }
                            }}
                        >
                            {server.prog_id}
                        </div>
                    ))}
                </div>
            </div>
        </Card>
    );
}
