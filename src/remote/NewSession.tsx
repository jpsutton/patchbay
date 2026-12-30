import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { api, errorText, usesPatchbayModels, type AgentId, type AgentInfo, type CodeSession, type MeshMember, type RoleChoice } from "../lib/ipc";
import { effectiveAgent, effectiveModel, phoneHasFullAccess, staleModelRef, takeoverArg } from "../lib/roles";
import { useStore } from "../lib/store";
import { ChevronLeftIcon, ChevronRightIcon, MonitorIcon, XIcon } from "../components/icons";
import { Dot } from "../components/Dot";
import { ModelOptions } from "../components/ModelOptions";
import { TakeoverSelect } from "../components/TakeoverSelect";

/** What a computer offers for a new session (gateway.rs, `new_session_options_local`). */
interface Options {
  agents: AgentInfo[];
  defaultAgent: AgentId;
  home: string | null;
  recent: string[];
}

/** One folder listing on a computer (gateway.rs, `list_dirs_local`). */
interface Listing {
  path: string;
  parent: string | null;
  home: string;
  dirs: string[];
  truncated: boolean;
}

const call = {
  options: (host: string) => invoke<Options>("remote_new_session_options", { host }),
  dirs: (host: string, path: string | null) => invoke<Listing>("remote_list_dirs", { host, path }),
  create: (host: string, cwd: string, modelRef: string | null, agent: AgentId) =>
    invoke<CodeSession>("remote_create_code_session", { host, cwd, modelRef, agent }),
};

/** `~/…` for paths in the home folder. */
function tilde(path: string, home: string | null): string {
  if (home && (path === home || path.startsWith(home + "/"))) return "~" + path.slice(home.length);
  return path;
}

/** Case-insensitive substring match on a folder name or path. */
function matchesFolder(query: string, name: string): boolean {
  const q = query.trim().toLowerCase();
  return !q || name.toLowerCase().includes(q);
}

const rowCls = "flex w-full items-center gap-3 px-4 py-3 text-left text-[15px] active:bg-panel-2";
const labelCls = "px-4 pb-1.5 pt-5 font-mono text-[11px] uppercase tracking-[0.06em] text-faint";
const selectCls = "h-11 w-full min-w-0 rounded-[10px] border border-border bg-raised px-3 text-[15px] text-fg outline-none";
const searchCls =
  "h-10 w-full rounded-[10px] border border-border bg-raised px-3 text-[15px] text-fg outline-none placeholder:text-faint";

/**
 * Start a Code session from the phone: pick a computer, an agent, the model when the agent runs
 * on Patchbay's, and a folder on that computer. The session runs there, like one started at its
 * own screen.
 */
export function NewSessionSheet({
  members,
  gateway,
  initial,
  onClose,
  onCreated,
}: {
  members: MeshMember[];
  gateway: string | null;
  /** Open already pointed at this computer and folder. */
  initial?: { host: string; cwd: string } | null;
  onClose: () => void;
  onCreated: (id: string) => void;
}) {
  // Online computers, as the settings list shows them: the gateway, and members reachable directly or through it.
  const computers = members.filter(
    (m) => !m.role && (m.nodeId === gateway || m.state === "direct" || m.state === "relay"),
  );
  const initialHost = initial?.host ?? null;
  const initialCwd = initial?.cwd ?? null;
  const [host, setHost] = useState<string | null>(initialHost ?? gateway ?? computers[0]?.nodeId ?? null);
  const [opts, setOpts] = useState<Options | null>(null);
  const [agent, setAgent] = useState<AgentId | null>(null);
  // For agents on Patchbay's models: the default unless another is picked here.
  const models = useStore((s) => s.models);
  const [modelRef, setModelRef] = useState<string | null>(() => useStore.getState().defaultModelRef);
  const [folder, setFolder] = useState<string | null>(null);
  const [browse, setBrowse] = useState<Listing | null>(null);
  const [browseFilter, setBrowseFilter] = useState("");
  const [recentFilter, setRecentFilter] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  /** The person changed this field here: a role's default must not override it. */
  const [agentTouched, setAgentTouched] = useState(false);
  const [modelTouched, setModelTouched] = useState(false);
  // Optional role, as in the desktop's dialog: its text is sent as the first message. Full access only (the host checks).
  const mayPickRole = useStore((s) => phoneHasFullAccess(s.mesh));
  const [roles, setRoles] = useState<RoleChoice[]>([]);
  const [rolesErr, setRolesErr] = useState<string | null>(null);
  const [roleId, setRoleId] = useState("");
  const [takesOver, setTakesOver] = useState("");
  const role = mayPickRole ? roles.find((r) => r.id === roleId) : undefined;
  useEffect(() => {
    if (!mayPickRole) return;
    api.listRoleChoices().then(
      (r) => {
        setRoles(r);
        setRolesErr(null);
      },
      (e) => setRolesErr(errorText(e)),
    );
  }, [mayPickRole]);

  // A role's saved defaults prefill the form; an explicit choice made here always wins.
  useEffect(() => {
    if (!opts) return;
    const usable = opts.agents.filter((a) => a.available).map((a) => a.id);
    const fallback = usable.includes(opts.defaultAgent) ? opts.defaultAgent : (usable[0] ?? null);
    setAgent((cur) => effectiveAgent(agentTouched, cur, role, usable, fallback));
  }, [role, opts, agentTouched]);
  useEffect(() => {
    setModelRef((cur) => effectiveModel(modelTouched, cur, role, useStore.getState().defaultModelRef));
  }, [role, modelTouched]);

  useEffect(() => {
    if (!host) return;
    let live = true;
    setOpts(null);
    setFolder(null);
    setBrowse(null);
    setBrowseFilter("");
    setRecentFilter("");
    setErr(null);
    setAgentTouched(false);
    call.options(host).then(
      (o) => {
        if (!live) return;
        setOpts(o);
        const usable = o.agents.filter((a) => a.available);
        setAgent(usable.some((a) => a.id === o.defaultAgent) ? o.defaultAgent : (usable[0]?.id ?? null));
        setFolder(initialCwd && host === initialHost ? initialCwd : (o.recent[0] ?? null));
      },
      (e) => live && setErr(errorText(e)),
    );
    return () => {
      live = false;
    };
  }, [host, initialHost, initialCwd]);

  const open = async (path: string | null) => {
    if (!host) return;
    try {
      setBrowse(await call.dirs(host, path));
      setBrowseFilter("");
      setErr(null);
    } catch (e) {
      setErr(errorText(e));
    }
  };

  const pickModel = !!agent && usesPatchbayModels(agent) && models.length > 0;
  // A role's saved model that no longer exists stays visible and cannot be started: never silently swap it.
  const staleModel = pickModel && staleModelRef(modelRef, models);
  const ready = !!host && !!agent && !!folder && !busy && (!pickModel || (!!modelRef && !staleModel));
  const start = async () => {
    if (!host || !agent || !folder) return;
    setBusy(true);
    try {
      const st = useStore.getState();
      const s = await call.create(host, folder, pickModel ? modelRef : st.defaultModelRef, agent);
      // A new session is an explicit start: opening a stopped session starts nothing (pb-20261117-08),
      // and without a running agent the composer's model and option chips stay empty until a restart.
      await api.codeStart(s.id).catch((e) => st.setToast(`The session was made but its agent did not start: ${errorText(e)}`));
      // The session exists either way; a failed first message leaves it without its role.
      if (role) {
        await api
          .applySessionRole(s.id, role.id, takeoverArg(role, takesOver))
          .catch((e) => st.setToast(`The session was made but its role's first message was not sent: ${errorText(e)}`));
      }
      await st.refreshCodeSessions();
      // The gateway's list can lag the host that made it: show the new session either way.
      if (!useStore.getState().codeSessions.some((x) => x.id === s.id)) {
        useStore.setState((cur) => ({ codeSessions: [s, ...cur.codeSessions] }));
      }
      onCreated(s.id);
    } catch (e) {
      setErr(errorText(e));
      setBusy(false);
    }
  };

  const home = opts?.home ?? browse?.home ?? null;
  const filteredBrowseDirs = useMemo(() => {
    if (!browse) return [];
    return browse.dirs.filter((d) => matchesFolder(browseFilter, d));
  }, [browse, browseFilter]);

  if (browse) {
    return (
      <div className="fixed inset-0 z-40 flex flex-col bg-bg pt-[env(safe-area-inset-top)]">
        <header className="flex h-14 shrink-0 items-center gap-1 px-2">
          <button
            className="flex h-10 w-10 items-center justify-center rounded-lg text-muted active:bg-panel-2 disabled:opacity-40"
            aria-label="Up one folder"
            disabled={!browse.parent}
            onClick={() => open(browse.parent)}
          >
            <ChevronLeftIcon size={20} />
          </button>
          <div className="min-w-0 flex-1 truncate font-mono text-[13px]">{tilde(browse.path, home)}</div>
          <button className="flex h-10 w-10 items-center justify-center rounded-lg text-muted active:bg-panel-2" aria-label="Close" onClick={() => setBrowse(null)}>
            <XIcon size={18} />
          </button>
        </header>
        <div className="shrink-0 px-4 pb-2">
          <input
            type="search"
            enterKeyHint="search"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
            className={searchCls}
            placeholder="Filter folders"
            value={browseFilter}
            aria-label="Filter folders"
            onChange={(e) => setBrowseFilter(e.target.value)}
          />
        </div>
        {err && <div className="px-4 pb-2 text-[13px] text-danger">{err}</div>}
        <div className="min-h-0 flex-1 overflow-y-auto">
          {browse.dirs.length === 0 && <div className="px-4 py-6 text-[14px] text-muted">No folders here.</div>}
          {browse.dirs.length > 0 && filteredBrowseDirs.length === 0 && (
            <div className="px-4 py-6 text-[14px] text-muted">No folders match.</div>
          )}
          {filteredBrowseDirs.map((d) => (
            <button key={d} className={rowCls} onClick={() => open(`${browse.path}/${d}`)}>
              <span className="min-w-0 flex-1 truncate">{d}</span>
              <ChevronRightIcon size={14} />
            </button>
          ))}
          {browse.truncated && !browseFilter.trim() && (
            <div className="px-4 py-3 text-[12.5px] text-faint">Only the first 500 folders are shown.</div>
          )}
        </div>
        <div className="border-t border-line px-4 pb-[calc(env(safe-area-inset-bottom)+12px)] pt-3">
          <button
            className="flex h-11 w-full items-center justify-center rounded-[10px] bg-accent px-4 text-[15px] font-semibold text-accent-fg active:brightness-95"
            onClick={() => {
              setFolder(browse.path);
              setBrowse(null);
            }}
          >
            Use {tilde(browse.path, home)}
          </button>
        </div>
      </div>
    );
  }

  const agents = opts?.agents.filter((a) => a.available) ?? [];
  const folders = folder && opts && !opts.recent.includes(folder) ? [folder, ...opts.recent] : (opts?.recent ?? []);
  const filteredFolders = folders.filter((f) => matchesFolder(recentFilter, tilde(f, home)) || matchesFolder(recentFilter, f));

  return (
    <div className="fixed inset-0 z-40 flex flex-col bg-bg pt-[env(safe-area-inset-top)]">
      <header className="flex h-14 shrink-0 items-center gap-2 px-4">
        <div className="flex-1 text-[18px] font-semibold">New session</div>
        <button className="flex h-10 w-10 items-center justify-center rounded-lg text-muted active:bg-panel-2" aria-label="Close" onClick={onClose}>
          <XIcon size={18} />
        </button>
      </header>
      <div className="min-h-0 flex-1 overflow-y-auto pb-4">
        <div className={labelCls}>Computer</div>
        {computers.length === 0 && <div className="px-4 py-2 text-[14px] text-muted">No computer is online.</div>}
        {computers.map((m) => (
          <button key={m.nodeId} className={rowCls} aria-pressed={host === m.nodeId} onClick={() => setHost(m.nodeId)}>
            <span className="shrink-0 text-faint">
              <MonitorIcon size={15} />
            </span>
            <span className="min-w-0 flex-1 truncate">{m.name}</span>
            {host === m.nodeId && <Dot className="text-accent" role="img" aria-label="Selected" />}
          </button>
        ))}

        {host && !opts && !err && <div className="px-4 pt-5 text-[14px] text-muted">Asking the computer…</div>}
        {opts && (
          <>
            <div className={labelCls}>Agent</div>
            <div className="px-4">
              {agents.length === 0 ? (
                <div className="text-[14px] text-muted">No coding agent is installed on this computer.</div>
              ) : (
                <select
                  className="h-11 w-full rounded-[10px] border border-border bg-raised px-3 text-[15px] text-fg outline-none"
                  value={agent ?? ""}
                  aria-label="Coding agent"
                  onChange={(e) => {
                    setAgentTouched(true);
                    setAgent(e.target.value as AgentId);
                  }}
                >
                  {agents.map((a) => (
                    <option key={a.id} value={a.id}>
                      {a.label}
                    </option>
                  ))}
                </select>
              )}
            </div>

            {pickModel && (
              <>
                <div className={labelCls}>Model</div>
                <div className="px-4">
                  <select
                    className="h-11 w-full rounded-[10px] border border-border bg-raised px-3 text-[15px] text-fg outline-none"
                    value={modelRef ?? ""}
                    aria-label="Model"
                    onChange={(e) => {
                      setModelTouched(true);
                      setModelRef(e.target.value);
                    }}
                  >
                    {staleModel && <option value={modelRef ?? ""}>Unavailable ({modelRef})</option>}
                    <ModelOptions value={modelRef} />
                  </select>
                  {staleModel && <p className="pt-1 text-[13px] text-danger">This role's model is no longer available. Pick a model.</p>}
                </div>
              </>
            )}

            {mayPickRole && (roles.length > 0 || rolesErr) && (
              <>
                <div className={labelCls}>Role</div>
                <div className="flex flex-col gap-2 px-4">
                  {rolesErr ? (
                    <div className="text-[13px] text-muted">{rolesErr}</div>
                  ) : (
                    <select
                      className={selectCls}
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
                  )}
                  {role?.takeover && (
                    <label className="flex flex-col gap-1 text-[13px] text-muted">
                      Takes over from
                      <TakeoverSelect className={selectCls} value={takesOver} onChange={setTakesOver} />
                    </label>
                  )}
                </div>
              </>
            )}

            <div className={labelCls}>Folder</div>
            {folders.length > 5 && (
              <div className="px-4 pb-1">
                <input
                  type="search"
                  enterKeyHint="search"
                  autoCapitalize="off"
                  autoCorrect="off"
                  spellCheck={false}
                  className={searchCls}
                  placeholder="Filter recent folders"
                  value={recentFilter}
                  aria-label="Filter recent folders"
                  onChange={(e) => setRecentFilter(e.target.value)}
                />
              </div>
            )}
            {folders.length > 0 && filteredFolders.length === 0 && (
              <div className="px-4 py-3 text-[14px] text-muted">No folders match.</div>
            )}
            {filteredFolders.map((f) => (
              <button key={f} className={rowCls} aria-pressed={folder === f} onClick={() => setFolder(f)}>
                <span className="min-w-0 flex-1 truncate font-mono text-[13.5px]">{tilde(f, home)}</span>
                {folder === f && <Dot className="text-accent" role="img" aria-label="Selected" />}
              </button>
            ))}
            <button className={`${rowCls} text-accent-ink`} onClick={() => open(null)}>
              Browse folders…
            </button>
          </>
        )}
        {err && <div className="px-4 pt-4 text-[13px] text-danger">{err}</div>}
      </div>
      <div className="border-t border-line px-4 pb-[calc(env(safe-area-inset-bottom)+12px)] pt-3">
        <button
          className="flex h-11 w-full items-center justify-center rounded-[10px] bg-accent px-4 text-[15px] font-semibold text-accent-fg active:brightness-95 disabled:opacity-50"
          disabled={!ready}
          onClick={start}
        >
          {busy ? "Starting…" : "Start session"}
        </button>
      </div>
    </div>
  );
}
