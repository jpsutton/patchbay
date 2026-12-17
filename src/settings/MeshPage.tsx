import { useEffect, useState } from "react";
import { api, errorText, type MeshMember } from "../lib/ipc";
import { useStore } from "../lib/store";
import { input } from "./ProviderPage";
import { Deferred, Row } from "./PreferencesPage";
import { Dot } from "../components/Dot";
import { DEFAULT_SCOPE_KIND, SCOPE_KINDS, SCOPE_LABEL, foldersTextOf, scopeArg, scopeBadge, scopeKindOf, scopeLines, type ScopeKind } from "./meshScope";

const primary = "rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-accent-fg disabled:opacity-40";
const secondary = "rounded-md border border-border px-3 py-1.5 text-xs hover:bg-panel-2 disabled:opacity-40";

function Code({ code }: { code: string }) {
  return <span className="font-mono text-[22px] font-medium tracking-[0.12em] text-fg">{code}</span>;
}

const STATE_LABEL: Record<MeshMember["state"], string> = {
  self: "This computer",
  direct: "Connected",
  relay: "Connected",
  offline: "Offline",
  removed: "Removed",
};

const STATE_DOT: Record<MeshMember["state"], string> = {
  self: "text-accent",
  direct: "text-ok",
  relay: "text-live",
  offline: "text-faint",
  removed: "text-danger",
};

/** The choice of what a phone may do, with the words that go with each choice. */
function ScopePicker({ kind, setKind, folders, setFolders, name }: { kind: ScopeKind; setKind: (k: ScopeKind) => void; folders: string; setFolders: (t: string) => void; name: string }) {
  return (
    <fieldset className="mt-2 flex flex-col gap-1.5" aria-label="Approve as">
      <legend className="mb-1 text-[12px] font-medium">Approve as</legend>
      <div className="flex flex-wrap gap-x-4 gap-y-1">
        {SCOPE_KINDS.map((k) => (
          <label key={k} className="flex items-center gap-1.5 text-xs">
            <input type="radio" name={`scope-${name}`} checked={kind === k} onChange={() => setKind(k)} />
            {SCOPE_LABEL[k]}
          </label>
        ))}
      </div>
      {kind === "folders" && (
        <textarea
          className={`${input} h-16 font-mono text-[12px]`}
          placeholder={"One absolute folder per line\n/Users/you/code/project"}
          value={folders}
          onChange={(e) => setFolders(e.target.value)}
          aria-label="Allowed folders"
        />
      )}
      <div className="flex flex-col gap-1 text-[12px] leading-5 text-muted">
        {scopeLines(kind).map((l) => (
          <p key={l}>{l}</p>
        ))}
      </div>
    </fieldset>
  );
}

/** A join request from a phone: Approve takes the chosen access. */
function PhoneApprove({ onApprove, onError, name }: { onApprove: (scope: string) => void; onError: (t: string) => void; name: string }) {
  const [kind, setKind] = useState<ScopeKind>(DEFAULT_SCOPE_KIND);
  const [folders, setFolders] = useState("");
  return (
    <>
      <ScopePicker kind={kind} setKind={setKind} folders={folders} setFolders={setFolders} name={`join-${name}`} />
      <button
        className={`${primary} mt-2 self-start`}
        onClick={() => {
          const r = scopeArg(kind, folders);
          if ("error" in r) onError(r.error);
          else onApprove(r.arg);
        }}
      >
        Approve as {SCOPE_LABEL[kind]}
      </button>
    </>
  );
}

/** Change a phone's access: saving ends its live session, and it reconnects under the new access. */
function ChangeAccess({ m, onSave, onClose, onError }: { m: MeshMember; onSave: (scope: string) => void; onClose: () => void; onError: (t: string) => void }) {
  const current = scopeKindOf(m.scope);
  const [kind, setKind] = useState<ScopeKind>(current === "unknown" ? DEFAULT_SCOPE_KIND : current);
  const [folders, setFolders] = useState(foldersTextOf(m.scope));
  return (
    <div className="mb-2 ml-6 rounded-lg border border-border p-3">
      <ScopePicker kind={kind} setKind={setKind} folders={folders} setFolders={setFolders} name={m.nodeId} />
      <div className="mt-2 flex gap-2">
        <button className={secondary} onClick={onClose}>
          Cancel
        </button>
        <button
          className={primary}
          onClick={() => {
            const r = scopeArg(kind, folders);
            if ("error" in r) onError(r.error);
            else onSave(r.arg);
          }}
        >
          Save
        </button>
      </div>
    </div>
  );
}

function MemberRow({ m, onRemove, onChangeAccess }: { m: MeshMember; onRemove?: () => void; onChangeAccess?: () => void }) {
  const phone = m.role === "remote" || m.role === "observer";
  const label = m.authFailed ? "Passphrase doesn't match" : phone && m.state === "relay" ? "Relayed" : STATE_LABEL[m.state];
  const detail =
    m.state === "relay"
      ? `through ${m.viaName || "another computer"}${m.relayRttMs != null ? ` · ${m.relayRttMs} ms` : ""}`
      : m.state === "direct" && m.rttMs != null
        ? `${m.rttMs} ms`
        : null;
  return (
    <div className="flex items-center gap-3 border-b border-border py-2.5 last:border-b-0">
      <Dot className={m.authFailed ? "text-danger" : STATE_DOT[m.state]} />
      <div className="min-w-0 flex-1">
        <div className="truncate text-sm">{m.name}</div>
        <div className="text-[12px] text-muted">
          {phone && <span className="text-faint">Phone · </span>}
          {m.role === "remote" && <span className="text-faint" title="What this phone may do">{scopeBadge(m.scope)} · </span>}
          {label}
          {detail && <span className="text-faint"> · {detail}</span>}
        </div>
      </div>
      {onChangeAccess && m.role === "remote" && m.state !== "removed" && (
        <button className="text-xs text-muted hover:text-fg" onClick={onChangeAccess}>
          Change access
        </button>
      )}
      {onRemove && m.state !== "removed" && (
        <button className="text-xs text-muted hover:text-danger" onClick={onRemove}>
          Remove
        </button>
      )}
    </div>
  );
}

function Setup() {
  const mesh = useStore((s) => s.mesh);
  const refreshMesh = useStore((s) => s.refreshMesh);
  const [name, setName] = useState(mesh?.name ?? "");
  const [pass, setPass] = useState("");
  const [pass2, setPass2] = useState("");
  const [url, setUrl] = useState("");
  const [joinPass, setJoinPass] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => setName((n) => n || mesh?.name || ""), [mesh?.name]);

  const run = async (f: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
      await refreshMesh();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex max-w-2xl flex-col gap-4 pb-4">
      <p className="text-xs leading-5 text-muted">
        Link your computers into a mesh. Chats, Code sessions, prompts, providers and MCP servers (API keys included,
        encrypted) sync between them, live. From any of them you can drive a Code session running on another, or move the session over.
        Computers connect directly over a network you already have, such as Tailscale, ZeroTier, a VPN or a Cloudflare
        Tunnel. Nothing goes through a cloud service.
      </p>
      <Row label="This computer's name" hint="How other computers in the mesh show it.">
        <input className={`${input} w-56`} value={name} onChange={(e) => setName(e.target.value)} />
      </Row>
      <div className="grid grid-cols-2 gap-3">
        <section className="flex flex-col gap-2 rounded-xl border border-border p-4" aria-label="Start a mesh">
          <div className="text-sm font-medium">Start a mesh</div>
          <p className="text-[12px] leading-5 text-muted">
            Pick a passphrase. Other computers need it to ask to join, and you approve each one here.
          </p>
          <input
            className={input}
            type="password"
            placeholder="Passphrase (8+ characters)"
            value={pass}
            onChange={(e) => setPass(e.target.value)}
          />
          <input
            className={input}
            type="password"
            placeholder="Passphrase again"
            value={pass2}
            onChange={(e) => setPass2(e.target.value)}
          />
          <button
            className={`${primary} self-start`}
            disabled={busy || pass.length < 8 || pass !== pass2}
            onClick={() => run(() => api.meshCreate(pass, name))}
          >
            Start mesh
          </button>
        </section>
        <section className="flex flex-col gap-2 rounded-xl border border-border p-4" aria-label="Join a mesh">
          <div className="text-sm font-medium">Join a mesh</div>
          <p className="text-[12px] leading-5 text-muted">
            Enter the address of a computer already in the mesh, such as <span className="font-mono">100.64.0.7</span>{" "}
            or <span className="font-mono">wss://mesh.example.com</span>.
          </p>
          <input className={input} placeholder="Address" value={url} onChange={(e) => setUrl(e.target.value)} />
          <input
            className={input}
            type="password"
            placeholder="The mesh's passphrase"
            value={joinPass}
            onChange={(e) => setJoinPass(e.target.value)}
          />
          <button
            className={`${primary} self-start`}
            disabled={busy || !url.trim() || joinPass.length < 8}
            onClick={() => run(() => api.meshJoin(url, joinPass, name))}
          >
            Ask to join
          </button>
        </section>
      </div>
      {error && (
        <div className="rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 text-xs text-danger" role="alert">
          {error}
        </div>
      )}
    </div>
  );
}

function Joining() {
  const mesh = useStore((s) => s.mesh)!;
  const j = mesh.joining!;
  const refreshMesh = useStore((s) => s.refreshMesh);
  return (
    <div className="flex max-w-xl flex-col gap-4 pb-4">
      {j.status === "waiting" && j.code ? (
        <section className="flex flex-col items-start gap-3 rounded-xl border border-accent/50 bg-accent/5 p-4">
          <div className="text-sm font-medium">Waiting for approval</div>
          <p className="text-xs leading-5 text-muted">
            On a computer already in the mesh, open Settings → Mesh and approve <b className="text-fg">{mesh.name}</b>.
            Check that it shows this code:
          </p>
          <Code code={j.code} />
          <p className="text-[12px] text-faint">If the codes differ, decline there: something is between the two computers.</p>
        </section>
      ) : j.status === "rejected" ? (
        <div className="rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 text-xs text-danger">
          The request was declined{j.error ? `: ${j.error}` : "."}
        </div>
      ) : j.status === "failed" ? (
        <div className="rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 text-xs text-danger">
          {j.error ?? "Couldn't join."}
        </div>
      ) : (
        <div className="flex items-center gap-2 text-xs text-muted">
          <Dot size={6} className="signal-pulse text-accent" />
          Connecting to <span className="font-mono">{j.url}</span>…
          {j.error && <span className="text-danger">({j.error}; retrying)</span>}
        </div>
      )}
      <button
        className={`${secondary} self-start`}
        onClick={async () => {
          await api.meshCancelJoin();
          refreshMesh();
        }}
      >
        {j.status === "failed" || j.status === "rejected" ? "Back" : "Cancel"}
      </button>
    </div>
  );
}

/** Where share links point (`shares.rs` BASE_URL_SETTING). Blank means the default. */
const BASE_URL_KEY = "artifacts.baseUrl";
const DEFAULT_BASE_URL = "http://127.0.0.1:4420";

/** Why `v` can't be a share-link base, or null if it can (blank included: the default). */
function baseUrlError(v: string): string | null {
  const t = v.trim();
  if (!t) return null;
  let u: URL;
  try {
    u = new URL(t);
  } catch {
    return "Enter a full address, like http://192.168.20.20:4420.";
  }
  if (u.protocol !== "http:" && u.protocol !== "https:") return "Use an http:// or https:// address.";
  if (u.search || u.hash) return "Leave out the ? and # parts.";
  return null;
}

/** The base address share links start with. It's read once at startup, hence the restart note. */
function ShareLinkBase() {
  const [saved, setSaved] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [status, setStatus] = useState<"idle" | "saved" | string>("idle");
  useEffect(() => {
    api
      .getSetting(BASE_URL_KEY)
      .then((v) => {
        setSaved(v?.trim() ?? "");
        setDraft(v?.trim() ?? "");
      })
      .catch((e) => setStatus(errorText(e)));
  }, []);
  const invalid = baseUrlError(draft);
  const dirty = saved !== null && draft.trim() !== saved;
  const save = async () => {
    if (invalid || !dirty) return;
    // share_url trims a trailing slash anyway; store it the way links show it.
    const v = draft.trim().replace(/\/+$/, "");
    try {
      await api.setSetting(BASE_URL_KEY, v);
      setSaved(v);
      setDraft(v);
      setStatus("saved");
    } catch (e) {
      setStatus(errorText(e));
    }
  };
  return (
    <Row
      label="Artifact links — base URL"
      hint={
        <>
          Share links start with this address. Reachable by your mesh devices, e.g. a gateway's ZeroTier address.{" "}
          <span className="text-faint">Takes effect after you restart Patchbay.</span>
        </>
      }
    >
      <div className="flex flex-col items-end gap-1">
        <div className="flex gap-2">
          <input
            className={`${input} w-56 font-mono text-xs ${invalid ? "border-danger!" : ""}`}
            value={draft}
            placeholder={DEFAULT_BASE_URL}
            disabled={saved === null}
            aria-label="Artifact links base URL"
            aria-invalid={invalid ? true : undefined}
            onChange={(e) => {
              setDraft(e.target.value);
              setStatus("idle");
            }}
            onKeyDown={(e) => e.key === "Enter" && save()}
          />
          <button className={secondary} disabled={!dirty || !!invalid} onClick={save}>
            Save
          </button>
        </div>
        {invalid ? (
          <span className="max-w-72 text-right text-[12px] text-danger" role="alert">
            {invalid}
          </span>
        ) : status === "saved" ? (
          <span className="text-[12px] text-ok">Saved. Restart Patchbay to use it.</span>
        ) : status !== "idle" ? (
          <span className="max-w-72 text-right text-[12px] text-danger" role="alert">
            {status}
          </span>
        ) : (
          saved === "" && <span className="text-[12px] text-muted">Using the default, {DEFAULT_BASE_URL}.</span>
        )}
      </div>
    </Row>
  );
}

/** What's wrong, and for a passphrase problem, a place to enter it again. */
function ProblemBox() {
  const mesh = useStore((s) => s.mesh)!;
  const refreshMesh = useStore((s) => s.refreshMesh);
  const [pass, setPass] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const p = mesh.problem;
  if (!p) return null;
  const save = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.meshSetPassphrase(pass);
      setPass("");
      await refreshMesh();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="flex flex-col gap-3 rounded-xl border border-danger/40 bg-danger/5 p-4" role="alert">
      <div>
        <div className="text-sm font-medium text-danger">{p.title}</div>
        <p className="mt-0.5 text-[12px] leading-5 text-muted">{p.message}</p>
      </div>
      {(p.kind === "auth" || p.kind === "passphrase") && (
        <div className="flex gap-2">
          <input
            className={`${input} min-w-0 flex-1`}
            type="password"
            placeholder="The mesh's passphrase"
            value={pass}
            onChange={(e) => setPass(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && pass.length >= 8 && !busy && save()}
          />
          <button className={`${primary} shrink-0 whitespace-nowrap`} disabled={busy || pass.length < 8} onClick={save}>
            Save passphrase
          </button>
        </div>
      )}
      {error && <div className="text-xs text-danger">{error}</div>}
    </section>
  );
}

function RelayPreference() {
  const mesh = useStore((s) => s.mesh)!;
  const prefs = useStore((s) => s.prefs);
  const update = useStore((s) => s.updatePrefs);
  const [error, setError] = useState<string | null>(null);
  // Phones never relay for others, so only computers are offered.
  const known = mesh.members.filter(
    (m) => m.state !== "self" && m.state !== "removed" && m.role !== "remote" && m.role !== "observer",
  );
  const name = (id: string) => known.find((m) => m.nodeId === id)?.name ?? id;
  const list = prefs.preferredRelays.filter((id) => known.some((m) => m.nodeId === id));
  const save = async (next: string[]) => setError(await update({ preferredRelays: next }));
  const move = (i: number, d: number) => {
    const next = [...list];
    const [x] = next.splice(i, 1);
    next.splice(i + d, 0, x);
    save(next);
  };
  const unused = known.filter((m) => !list.includes(m.nodeId));
  return (
    <section aria-label="Relay preference">
      <div className="mb-1 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Relay preference</div>
      <p className="pb-2 text-[12px] leading-5 text-muted">
        Optional: when this computer reaches another through a relay, prefer these computers, in order. Offline or
        unreachable ones are skipped, and the lowest-latency relay is used when none is available.
      </p>
      {list.map((id, i) => (
        <div key={id} className="flex items-center gap-2 border-b border-border py-2 last:border-b-0">
          <span className="min-w-0 flex-1 truncate text-sm">{name(id)}</span>
          <button
            className="text-xs text-muted hover:text-fg disabled:opacity-30"
            disabled={i === 0}
            onClick={() => move(i, -1)}
          >
            Up
          </button>
          <button
            className="text-xs text-muted hover:text-fg disabled:opacity-30"
            disabled={i === list.length - 1}
            onClick={() => move(i, 1)}
          >
            Down
          </button>
          <button className="text-xs text-muted hover:text-danger" onClick={() => save(list.filter((x) => x !== id))}>
            Remove
          </button>
        </div>
      ))}
      {list.length === 0 && <p className="py-2 text-xs text-muted">No preference: the lowest-latency relay is used.</p>}
      {unused.length > 0 && (
        <select
          className={`${input} mt-2 w-56`}
          value=""
          aria-label="Add a preferred relay"
          onChange={(e) => e.target.value && save([...list, e.target.value])}
        >
          <option value="">Add a computer…</option>
          {unused.map((m) => (
            <option key={m.nodeId} value={m.nodeId}>
              {m.name}
            </option>
          ))}
        </select>
      )}
      {error && (
        <div className="pt-1 text-xs text-danger" role="alert">
          {error}
        </div>
      )}
    </section>
  );
}

function Member() {
  const mesh = useStore((s) => s.mesh)!;
  const refreshMesh = useStore((s) => s.refreshMesh);
  const askConfirm = useStore((s) => s.askConfirm);
  const setToast = useStore((s) => s.setToast);
  const [seed, setSeed] = useState("");
  const [editing, setEditing] = useState<string | null>(null);
  const others = mesh.members.filter((m) => m.state !== "self" && m.state !== "removed");
  const removed = mesh.members.filter((m) => m.state === "removed");
  const me = mesh.members.find((m) => m.state === "self");

  const act = async (f: () => Promise<void>) => {
    try {
      await f();
    } catch (e) {
      setToast(errorText(e));
    }
    refreshMesh();
  };

  return (
    <div className="flex max-w-2xl flex-col gap-5 pb-4">
      <ProblemBox />
      {mesh.pending.map((p) => (
        <section
          key={p.nodeId}
          className="flex items-start gap-4 rounded-xl border border-accent/50 bg-accent/5 p-4"
          aria-label={`Join request from ${p.name}`}
        >
          <div className="min-w-0 flex-1">
            <div className="text-sm font-medium">
              {p.name} asks to join{p.role === "remote" ? " as a phone" : p.role === "observer" ? " as a read-only observer" : ""}
            </div>
            <div className="mt-0.5 text-[12px] leading-5 text-muted">
              {p.role === "observer"
                ? `Approve only if ${p.name} shows the same code. It can read the session list and statuses. It cannot send messages, run commands, start sessions or approve others, and gets no API keys.`
                : p.role === "remote"
                ? `Approve only if ${p.name} shows the same code. It gets no API keys.`
                : `Approve only if ${p.name} shows the same code. It will get all chats, sessions and API keys.`}
              {p.host && p.host !== mesh.nodeId && p.hostName && (
                <span className="text-faint"> It is connected to {p.hostName}; approving here works too.</span>
              )}
            </div>
            {p.role === "remote" && <PhoneApprove name={p.nodeId} onError={setToast} onApprove={(scope) => act(() => api.meshApprove(p.nodeId, scope))} />}
          </div>
          <Code code={p.code} />
          <div className="flex shrink-0 gap-2">
            <button className={secondary} onClick={() => act(() => api.meshReject(p.nodeId))}>
              Decline
            </button>
            {p.role !== "remote" && (
              <button className={primary} onClick={() => act(() => api.meshApprove(p.nodeId))}>
                Approve
              </button>
            )}
          </div>
        </section>
      ))}

      <section aria-label="Computers">
        <div className="mb-1 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Computers</div>
        {me && <MemberRow m={me} />}
        {others.map((m) => (
          <div key={m.nodeId}>
          <MemberRow
            m={m}
            onChangeAccess={() => setEditing(editing === m.nodeId ? null : m.nodeId)}
            onRemove={async () => {
              const { ok } = await askConfirm({
                title: `Remove ${m.name}?`,
                body:
                  m.role === "remote" || m.role === "observer"
                    ? `${m.name} is cut off from the mesh. It never held API keys or a copy of your data.`
                    : `${m.name} is cut off from the mesh and gets no further changes. What it already synced stays on it, ` +
                      "including API keys, so consider replacing those keys with your providers." +
                      // The founder is the root every other member's admission traces back to.
                      (m.approver === m.nodeId
                        ? ` ${m.name} started this mesh: once removed it can't rejoin under the same identity.`
                        : ""),
                confirmLabel: "Remove",
                danger: true,
              });
              if (ok) act(() => api.meshRemove(m.nodeId));
            }}
          />
          {editing === m.nodeId && (
            <ChangeAccess
              m={m}
              onClose={() => setEditing(null)}
              onError={setToast}
              onSave={(scope) => {
                setEditing(null);
                act(() => api.meshSetScope(m.nodeId, scope));
              }}
            />
          )}
          </div>
        ))}
        {others.length === 0 && (
          <p className="py-2 text-xs text-muted">
            No other computers yet. On another computer, open Settings → Mesh, choose Join a mesh and enter this
            computer's address{mesh.port ? ` (port ${mesh.port})` : ""}.
          </p>
        )}
        {removed.length > 0 && (
          <p className="pt-2 text-[12px] text-faint">Removed: {removed.map((m) => m.name).join(", ")}</p>
        )}
      </section>

      <RelayPreference />

      <section aria-label="This computer">
        <div className="mb-1 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">This computer</div>
        <Row label="Name">
          <Deferred
            value={mesh.name}
            onCommit={async (v) => {
              try {
                await api.meshSetConfig({ name: v });
                await refreshMesh();
                return null;
              } catch (e) {
                return errorText(e);
              }
            }}
          />
        </Row>
        <Row
          label="Listen on"
          hint={
            <span>
              {mesh.running && mesh.port ? `Listening on port ${mesh.port}. ` : "Address and port other computers connect to. "}
              0.0.0.0 listens on private and VPN addresses only, never a public one; enter a public IP in full to listen on it. Changes restart the connection.
            </span>
          }
        >
          <Deferred
            mono
            value={mesh.listen}
            placeholder="0.0.0.0:41890"
            onCommit={async (v) => {
              try {
                await api.meshSetConfig({ listen: v });
                await refreshMesh();
                return null;
              } catch (e) {
                return errorText(e);
              }
            }}
          />
        </Row>
        <Row
          label="Public addresses"
          hint="Extra addresses others can reach this computer at, one per line, such as a Cloudflare Tunnel hostname (wss://mesh.example.com). Its network address is found on its own."
        >
          <textarea
            className={`${input} h-20 w-56 resize-y font-mono text-xs`}
            defaultValue={mesh.advertise.join("\n")}
            placeholder="wss://mesh.example.com"
            onBlur={(e) =>
              act(() =>
                api.meshSetConfig({
                  advertise: e.target.value
                    .split("\n")
                    .map((x) => x.trim())
                    .filter(Boolean),
                }),
              )
            }
          />
        </Row>
        <Row label="Add an address" hint="Another computer's address, to find the mesh again if every known address changed.">
          <div className="flex gap-2">
            <input
              className={`${input} w-44 font-mono text-xs`}
              placeholder="100.64.0.7"
              value={seed}
              onChange={(e) => setSeed(e.target.value)}
            />
            <button
              className={secondary}
              disabled={!seed.trim()}
              onClick={() =>
                act(async () => {
                  await api.meshAddAddress(seed);
                  setSeed("");
                })
              }
            >
              Add
            </button>
          </div>
        </Row>
      </section>

      <section aria-label="Share links">
        <div className="mb-1 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Share links</div>
        <ShareLinkBase />
      </section>

      <button
        className="self-start text-xs text-muted hover:text-danger"
        onClick={async () => {
          const { ok } = await askConfirm({
            title: "Leave the mesh?",
            body: "This computer tells the connected members it's leaving, then stops syncing and forgets the passphrase. Its chats and sessions stay here.",
            confirmLabel: "Leave",
            danger: true,
          });
          if (ok) act(() => api.meshLeave());
        }}
      >
        Leave mesh
      </button>
    </div>
  );
}

/** Settings → Mesh: set up, join, approve and manage computers. */
export function MeshPage() {
  const mesh = useStore((s) => s.mesh);
  const refreshMesh = useStore((s) => s.refreshMesh);
  useEffect(() => {
    refreshMesh();
    // Keep connection states and latencies current while the page is open.
    const t = setInterval(refreshMesh, 3000);
    return () => clearInterval(t);
  }, [refreshMesh]);
  if (!mesh) return <p className="text-xs text-muted">Loading…</p>;
  if (mesh.member) return <Member />;
  if (mesh.joining) return <Joining />;
  return <Setup />;
}
