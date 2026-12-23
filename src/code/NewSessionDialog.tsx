import { useEffect, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { AGENT_LABELS, api, errorText, usesPatchbayModels, type AgentId, type DirListing, type GrokCloudStatus, type LibraryRole, type NewSessionOptions } from "../lib/ipc";
import { takeoverCandidates, takeoverLabel, effectiveAgent, effectiveModel, staleModelRef } from "../lib/roles";
import { memberName, memberOnline, remoteHost, useStore } from "../lib/store";
import { fmtAgo } from "../lib/format";
import { isDesktopApp, isWeb } from "../lib/platform";
import { ChevronLeftIcon, ChevronRightIcon, FolderPlusIcon, MonitorIcon, XIcon } from "../components/icons";
import { grokCloudTargetLabel, grokCloudWarning } from "./GrokCloudFields";
import { Dot } from "../components/Dot";
import { ModelOptions } from "../components/ModelOptions";

/** `~/…` for paths in the home folder. */
function tilde(path: string, home: string | null): string {
  if (home && (path === home || path.startsWith(home + "/"))) return "~" + path.slice(home.length);
  return path;
}

const labelCls = "px-5 pb-1.5 pt-4 font-mono text-[11px] uppercase tracking-[0.06em] text-faint";
const rowCls = "flex w-full items-center gap-2.5 px-5 py-1.5 text-left text-sm hover:bg-panel-2";

/**
 * Start a Code session: pick a computer (this one, or another in the mesh), an agent installed
 * there, the model when the agent runs on Patchbay's, and a folder there. Like the phone's New
 * session sheet, sized for a window.
 */
export function NewSessionDialog() {
  const isOpen = useStore((s) => s.newSessionOpen);
  return isOpen ? <Dialog /> : null;
}

function Dialog() {
  const setOpen = useStore((s) => s.setNewSessionOpen);
  const mesh = useStore((s) => s.mesh);
  const me = mesh?.nodeId ?? null;
  // Computers that can run a session now: this one, then the online members (phones run none).
  const others = (mesh?.member ? mesh.members : []).filter(
    (m) => m.nodeId !== me && !m.role && memberOnline(mesh, m.nodeId),
  );
  // Start where the open session is, in its folder.
  const [initial] = useState(() => {
    const st = useStore.getState();
    const cur = st.mode === "code" ? st.codeSessions.find((s) => s.id === st.activeCodeSessionId) : undefined;
    const host = cur ? remoteHost(cur, st.mesh) : null;
    return { host: host && memberOnline(st.mesh, host) ? host : null, cwd: cur?.cwd ?? null };
  });
  /** null: this computer. */
  const [host, setHost] = useState<string | null>(initial.host);
  const [opts, setOpts] = useState<NewSessionOptions | null>(null);
  const [agent, setAgent] = useState<AgentId | null>(null);
  // For agents on Patchbay's models: the default unless another is picked here.
  const models = useStore((s) => s.models);
  const [modelRef, setModelRef] = useState<string | null>(() => useStore.getState().defaultModelRef);
  /** The person changed this field here: a role's default must not override it. */
  const [agentTouched, setAgentTouched] = useState(false);
  const [modelTouched, setModelTouched] = useState(false);
  const [folder, setFolder] = useState<string | null>(null);
  const [browse, setBrowse] = useState<DirListing | null>(null);
  const cloud = agent === "grok-cloud" && !host && isDesktopApp();
  const [cloudStatus, setCloudStatus] = useState<GrokCloudStatus | null>(null);
  const [cloudError, setCloudError] = useState("");
  useEffect(() => {
    if (!cloud) return;
    let live = true;
    setCloudStatus(null);
    setCloudError("");
    api.grokCloudStatus().then(
      (status) => { if (live) setCloudStatus(status); },
      (e) => { if (live) setCloudError(errorText(e)); },
    );
    return () => { live = false; };
  }, [cloud]);
  const cloudConfig = cloudStatus?.config;
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  // Optional role: its text is sent as the new session's first message. A takeover role also names the session it replaces.
  const [roles, setRoles] = useState<LibraryRole[]>([]);
  const [roleId, setRoleId] = useState("");
  const [takesOver, setTakesOver] = useState("");
  const codeSessions = useStore((s) => s.codeSessions);
  const role = !cloud ? roles.find((r) => r.id === roleId) : undefined;
  const close = () => setOpen(false);
  useEffect(() => {
    api.listLibraryRoles().then(setRoles, () => {});
  }, []);

  useEffect(() => {
    let live = true;
    setOpts(null);
    setFolder(null);
    setBrowse(null);
    setErr(null);
    api.newSessionOptions(host).then(
      (o) => {
        if (!live) return;
        setOpts(o);
        const usable = o.agents.filter((a) => a.available && a.id !== "grok-cloud");
        setAgent(usable.some((a) => a.id === o.defaultAgent) ? o.defaultAgent : (usable[0]?.id ?? null));
        setFolder(host === initial.host && initial.cwd ? initial.cwd : (o.recent[0] ?? null));
      },
      (e) => live && setErr(errorText(e)),
    );
    return () => {
      live = false;
    };
  }, [host]);

  // A role's saved defaults prefill the form; an explicit choice made here always wins.
  useEffect(() => {
    if (!opts) return;
    const usable = opts.agents.filter((a) => a.available && a.id !== "grok-cloud");
    if (cloud) return;
    const fallback = usable.some((a) => a.id === opts.defaultAgent) ? opts.defaultAgent : (usable[0]?.id ?? null);
    setAgent(effectiveAgent(agentTouched, agent, role, usable.map((a) => a.id), fallback));
  }, [role, opts, agentTouched, agent, cloud]);
  useEffect(() => {
    setModelRef(effectiveModel(modelTouched, modelRef, role, useStore.getState().defaultModelRef));
  }, [role, modelTouched, modelRef]);

  const listDirs = async (path: string | null) => {
    try {
      setBrowse(await api.listDirs(path, host));
      setErr(null);
    } catch (e) {
      setErr(errorText(e));
    }
  };

  const pickFolder = async () => {
    // This computer's own dialog when there is one; otherwise browse in here.
    if (host || isWeb()) return listDirs(null);
    const dir = await openDialog({ directory: true, multiple: false, title: "Choose the project folder" });
    if (dir && !Array.isArray(dir)) setFolder(dir);
  };

  const pickModel = !!agent && usesPatchbayModels(agent) && models.length > 0;
  // A saved model id that no longer exists stays visible and cannot be started: never silently swap it.
  const staleModel = pickModel && staleModelRef(modelRef, models);
  const cloudReady = cloudStatus?.connected && cloudConfig?.repo.trim() && cloudConfig.startingRef.trim() &&
    cloudStatus.models.includes(cloudConfig.model) && (cloudConfig.target === "cloud" || cloudConfig.name.trim());
  const ready = !!opts && !!agent && !!folder && !busy && (!pickModel || (!!modelRef && !staleModel)) &&
    (agent !== "grok-cloud" || (cloud && !!cloudReady));
  const start = async () => {
    if (!agent || !folder || !ready) return;
    setBusy(true);
    try {
      const st = useStore.getState();
      const s = await api.createCodeSession(folder, cloud ? null : pickModel ? modelRef : st.defaultModelRef, agent, host);
      // A new session is an explicit start: opening a stopped session starts nothing (pb-20261117-08),
      // and without a running agent the composer's model and option chips stay empty until a restart.
      await api.codeStart(s.id).catch((e) => st.setToast(`The session was made but its agent did not start: ${errorText(e)}`));
      // The session exists either way; a failed first message leaves it with its role.
      if (role) {
        await api
          .applySessionRole(s.id, role.id, role.takeover && takesOver ? takesOver : null)
          .catch((e) => st.setToast(`The session was made but its role's first message was not sent: ${errorText(e)}`));
      }
      await st.refreshCodeSessions();
      st.setMode("code");
      st.selectCodeSession(s.id);
      close();
    } catch (e) {
      setErr(errorText(e));
      setBusy(false);
    }
  };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        if (browse) setBrowse(null);
        else close();
      } else if (e.key === "Enter" && !browse && !cloud && ready && !(e.target instanceof HTMLSelectElement)) {
        e.preventDefault();
        start();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  });

  const home = opts?.home ?? browse?.home ?? null;
  const agents = opts?.agents.filter((a) => a.id === "grok-cloud" ? !host && isDesktopApp() : a.available) ?? [];
  const folders = folder && opts && !opts.recent.includes(folder) ? [folder, ...opts.recent] : (opts?.recent ?? []);
  const where = host ? (mesh?.members.find((m) => m.nodeId === host)?.name ?? "that computer") : "this computer";

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-6 backdrop-blur-[2px]" onClick={close}>
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="new-session-title"
        className="flex max-h-[min(620px,88vh)] w-[min(500px,92vw)] flex-col rounded-2xl border border-border bg-raised shadow-float"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-1 px-5 pb-1 pt-4">
          {browse && (
            <button
              className="-ml-2 flex h-7 w-7 items-center justify-center rounded-lg text-muted hover:bg-panel-2 hover:text-fg disabled:opacity-40"
              aria-label="Up one folder"
              disabled={!browse.parent}
              onClick={() => browse.parent && listDirs(browse.parent)}
            >
              <ChevronLeftIcon size={16} />
            </button>
          )}
          <div id="new-session-title" className="min-w-0 flex-1 truncate text-sm font-semibold">
            {browse ? <span className="font-mono text-xs font-normal text-muted">{tilde(browse.path, home)}</span> : "New session"}
          </div>
          <button
            className="flex h-7 w-7 items-center justify-center rounded-lg text-muted hover:bg-panel-2 hover:text-fg"
            aria-label={browse ? "Back to the new session" : "Close"}
            onClick={() => (browse ? setBrowse(null) : close())}
          >
            <XIcon size={15} />
          </button>
        </div>

        {browse ? (
          <div className="min-h-[200px] flex-1 overflow-y-auto border-y border-line py-1">
            {browse.dirs.length === 0 && <div className="px-5 py-4 text-xs text-muted">No folders here.</div>}
            {browse.dirs.map((d) => (
              <button key={d} className={rowCls} onClick={() => listDirs(`${browse.path}/${d}`)}>
                <span className="min-w-0 flex-1 truncate">{d}</span>
                <ChevronRightIcon size={12} />
              </button>
            ))}
            {browse.truncated && <div className="px-5 py-2 text-xs text-faint">Only the first 500 folders are shown.</div>}
          </div>
        ) : (
          <div className="min-h-0 flex-1 overflow-y-auto pb-2">
            {others.length > 0 && (
              <>
                <div className={labelCls}>Computer</div>
                <div className="flex flex-wrap gap-1.5 px-5">
                  {[{ nodeId: null as string | null, name: "This computer" }, ...others].map((m) => (
                    <button
                      key={m.nodeId ?? ""}
                      aria-pressed={host === m.nodeId}
                      onClick={() => {
                        if (host === m.nodeId) return;
                        setAgentTouched(false);
                        setAgent(null);
                        setHost(m.nodeId);
                      }}
                      className={`flex h-8 items-center gap-1.5 rounded-lg border px-2.5 text-xs ${
                        host === m.nodeId
                          ? "border-accent/60 bg-accent/10 text-fg"
                          : "border-border text-muted hover:bg-panel-2 hover:text-fg"
                      }`}
                    >
                      <MonitorIcon size={13} />
                      {m.name}
                    </button>
                  ))}
                </div>
              </>
            )}

            {!opts && !err && <div className="px-5 pt-4 text-xs text-muted">Asking {where}…</div>}
            {opts && (
              <>
                <div className={labelCls}>Agent</div>
                <div className="px-5">
                  {agents.length === 0 ? (
                    <div className="text-xs text-muted">No coding agent is installed on {where}.</div>
                  ) : (
                    <select
                      className="h-9 w-full rounded-lg border border-border bg-panel px-2.5 text-sm text-fg outline-none focus:border-accent/60"
                      value={agent ?? ""}
                      aria-label="Coding agent"
                      onChange={(e) => {
                        setAgent(e.target.value as AgentId);
                        setAgentTouched(true);
                      }}
                    >
                      {agents.map((a) => (
                        <option key={a.id} value={a.id}>
                          {a.label}
                          {a.id === opts.defaultAgent ? " (default)" : ""}
                        </option>
                      ))}
                    </select>
                  )}
                  {role?.agent && opts && !opts.agents.some((a) => a.id === role.agent && a.available) && (
                    <p className="pt-1 text-xs text-muted">This role's agent ({AGENT_LABELS[role.agent]}) isn't installed on {where}.</p>
                  )}
                </div>

                {pickModel && (
                  <>
                    <div className={labelCls}>Model</div>
                    <div className="px-5">
                      <select
                        className="h-9 w-full rounded-lg border border-border bg-panel px-2.5 text-sm text-fg outline-none focus:border-accent/60"
                        value={modelRef ?? ""}
                        aria-label="Model"
                        onChange={(e) => {
                          setModelRef(e.target.value);
                          setModelTouched(true);
                        }}
                      >
                        {staleModel && <option value={modelRef ?? ""}>Unavailable ({modelRef})</option>}
                        <ModelOptions value={modelRef} />
                      </select>
                      {staleModel && (
                        <p className="pt-1 text-xs text-danger">This role's model is no longer available. Pick a model.</p>
                      )}
                    </div>
                  </>
                )}

                {!cloud && roles.length > 0 && (
                  <>
                    <div className={labelCls}>Role</div>
                    <div className="px-5">
                      <select
                        className="h-9 w-full rounded-lg border border-border bg-panel px-2.5 text-sm text-fg outline-none focus:border-accent/60"
                        value={roleId}
                        aria-label="Role"
                        onChange={(e) => {
                          setRoleId(e.target.value);
                          setTakesOver("");
                        }}
                      >
                        <option value="">No role</option>
                        {roles.map((r) => (
                          <option key={r.id} value={r.id}>
                            {r.name}
                          </option>
                        ))}
                      </select>
                    </div>
                  </>
                )}
                {role?.takeover && (
                  <>
                    <div className={labelCls}>Takes over from</div>
                    <div className="px-5">
                      <select
                        className="h-9 w-full rounded-lg border border-border bg-panel px-2.5 text-sm text-fg outline-none focus:border-accent/60"
                        value={takesOver}
                        aria-label="Takes over from"
                        onChange={(e) => setTakesOver(e.target.value)}
                      >
                        <option value="">Nobody</option>
                        {takeoverCandidates(codeSessions).map((c) => (
                          <option key={c.id} value={c.id}>
                            {takeoverLabel(c, fmtAgo(c.updatedAt), remoteHost(c, mesh) && memberName(mesh, remoteHost(c, mesh)))}
                          </option>
                        ))}
                      </select>
                    </div>
                  </>
                )}

                {cloud && (
                  <div className="mx-5 mt-3 flex flex-col gap-2 rounded-lg border border-border p-3 text-xs">
                    <p className="text-warn">{grokCloudWarning}</p>
                    {cloudError && <p className="text-danger" role="alert">{cloudError}</p>}
                    {!cloudError && !cloudStatus && <p role="status" className="text-muted">Checking connection…</p>}
                    {cloudReady && cloudConfig && (
                      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1">
                        <dt className="text-muted">Repository</dt><dd className="break-all">{cloudConfig.repo}</dd>
                        <dt className="text-muted">Starting ref</dt><dd className="break-all">{cloudConfig.startingRef}</dd>
                        <dt className="text-muted">Model</dt><dd className="break-all">{cloudConfig.model}</dd>
                        <dt className="text-muted">Target</dt><dd className="break-all">{grokCloudTargetLabel(cloudConfig)}</dd>
                      </dl>
                    )}
                    {cloudStatus && !cloudReady && (
                      <p className="text-muted">Connect your Grok account and save a repository, starting ref, model, and target before starting a session.</p>
                    )}
                    <button type="button" className="self-start text-accent-ink underline underline-offset-2" onClick={() => {
                      close();
                      useStore.getState().openSettingsAt("agent:grok-cloud");
                    }}>
                      Open Grok Build Cloud settings
                    </button>
                  </div>
                )}
                <div className={labelCls}>{cloud ? "Local grouping folder" : "Folder"}</div>
                {cloud && <p className="px-5 pb-1 text-xs text-muted">Grok uses the repository above as its source.</p>}
                <button className={`${rowCls} text-accent-ink`} onClick={pickFolder}>
                  <FolderPlusIcon size={14} />
                  {folders.length ? "Another folder…" : "Choose a folder…"}
                </button>
                <div role="radiogroup" aria-label="Folder">
                  {folders.map((f) => (
                    <button key={f} role="radio" aria-checked={folder === f} className={rowCls} onClick={() => setFolder(f)}>
                      {folder === f ? <Dot size={12} className="text-accent" /> : <Dot size={12} hollow={1} className="text-border" />}
                      <span className="min-w-0 flex-1 truncate font-mono text-[12.5px]">{tilde(f, home)}</span>
                    </button>
                  ))}
                </div>
              </>
            )}
          </div>
        )}

        {err && <div className="px-5 pt-2 text-xs text-danger">{err}</div>}
        <div className="flex items-center justify-end gap-2 px-5 py-3">
          {!host && !browse && !isWeb() && (
            <button
              className="mr-auto h-[34px] rounded-lg px-2 text-xs text-accent-ink hover:bg-panel-2"
              onClick={() => {
                close();
                useStore.getState().setImportClaudeOpen(true);
              }}
            >
              Import from Claude Code…
            </button>
          )}
          <button className="h-[34px] rounded-lg px-3.5 text-xs text-muted hover:bg-panel-2 hover:text-fg" onClick={close}>
            Cancel
          </button>
          {browse ? (
            <button
              className="h-[34px] max-w-[60%] truncate rounded-lg bg-accent px-3.5 text-xs font-semibold text-accent-fg"
              onClick={() => {
                setFolder(browse.path);
                setBrowse(null);
              }}
            >
              Use {tilde(browse.path, home)}
            </button>
          ) : (
            <button
              disabled={!ready}
              className="h-[34px] rounded-lg bg-accent px-3.5 text-xs font-semibold text-accent-fg disabled:opacity-50"
              onClick={start}
            >
              {busy ? "Starting…" : "Start session"}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
