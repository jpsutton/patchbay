import { useEffect, useState } from "react";
import { api, errorText, type GrokCloudStatus } from "../lib/ipc";
import { isDesktopApp } from "../lib/platform";
import { GrokCloudFields, grokCloudWarning, normalizeGrokCloudConfig } from "../code/GrokCloudFields";
import { input } from "./ProviderPage";

export function GrokCloudPage({ onChange }: { onChange: () => void }) {
  const desktop = isDesktopApp();
  const [status, setStatus] = useState<GrokCloudStatus | null>(null);
  const [key, setKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const load = () => run(() => api.grokCloudStatus(), "");
  useEffect(() => {
    if (desktop) void load();
  }, [desktop]);

  async function run(action: () => Promise<GrokCloudStatus>, message: string) {
    setBusy(true);
    setError("");
    setNotice("");
    try {
      setStatus(await action());
      setKey("");
      setNotice(message);
      if (message) onChange();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  }

  if (!desktop) return <p className="text-xs text-muted">Manage Grok Build Cloud in the desktop app.</p>;

  return (
    <div className="flex max-w-xl flex-col gap-3">
      <p className="text-xs text-muted">{grokCloudWarning}</p>
      {error && <p role="alert" className="text-xs text-danger">{error}</p>}
      {notice && <p role="status" className="text-xs text-ok">{notice}</p>}
      {!status ? (
        busy ? <p role="status" className="text-xs text-muted">Checking connection…</p> :
          <button className="self-start text-xs text-accent-ink underline" onClick={load}>Check connection</button>
      ) : (
        <form className="flex flex-col gap-3" onSubmit={(e) => {
          e.preventDefault();
          const replacement = key.trim();
          if (!status.connected && !replacement) return;
          // A replacement key discovers its own model list. Pick a model after connecting.
          const config = normalizeGrokCloudConfig(replacement ? { ...status.config, model: "" } : status.config);
          void run(() => api.grokCloudSave(replacement || null, config), replacement ? "Connected. Models refreshed." : "Defaults saved.");
        }}>
          <fieldset disabled={busy} className="flex min-w-0 flex-col gap-3">
            <legend className="pb-2 text-sm">{status.connected ? "Connected" : "Disconnected"}</legend>
            <label className="flex flex-col gap-1 text-xs text-muted">
              {status.connected ? "Replace API key" : "Grok Build API key"}
              <input type="password" autoComplete="off" className={`${input} w-full`} value={key} onChange={(e) => setKey(e.target.value)} />
            </label>
            <p className="text-xs text-muted">Patchbay stores your API key in your system credential vault.</p>
            <div className="border-t border-border pt-3">
              <h3 className="pb-2 text-sm">Session defaults</h3>
              <GrokCloudFields
                config={status.config}
                models={status.models}
                onChange={(config) => setStatus({ ...status, config })}
                inputClass={`${input} w-full`}
              />
            </div>
            <div className="flex flex-wrap items-center gap-3">
              <button type="submit" disabled={!status.connected && !key.trim()} className="rounded-md bg-accent px-3 py-1.5 text-xs text-accent-fg disabled:opacity-50">
                {busy ? "Working…" : status.connected ? (key.trim() ? "Replace key" : "Save defaults") : "Connect"}
              </button>
              {status.connected && (
                <button type="button" className="text-xs text-danger underline underline-offset-2" onClick={() => void run(async () => {
                  await api.grokCloudDisconnect();
                  return api.grokCloudStatus();
                }, "Disconnected.")}>Disconnect</button>
              )}
            </div>
          </fieldset>
        </form>
      )}
    </div>
  );
}
