import { useEffect, useState } from "react";
import { AGENT_LABELS, api, type LibraryRole } from "../lib/ipc";
import { useStore } from "../lib/store";
import { LABEL_ONLY_WARNING, roleChangeMode, takeoverArg } from "../lib/roles";
import { XIcon } from "../components/icons";
import { TakeoverSelect } from "../components/TakeoverSelect";

/**
 * "Set role…" from a session's menu (pb-20261216-18). A session with no messages gets the role's
 * text as its first prompt; one with messages only gets the label, and the dialog says so.
 */
export function SetRoleDialog() {
  const id = useStore((s) => s.roleSessionId);
  const session = useStore((s) => s.codeSessions.find((x) => x.id === s.roleSessionId) ?? null);
  const state = useStore((s) => (s.roleSessionId ? s.code[s.roleSessionId] : undefined));
  const [roles, setRoles] = useState<LibraryRole[]>([]);
  const [pick, setPick] = useState("");
  const [takesOver, setTakesOver] = useState("");
  const [busy, setBusy] = useState(false);
  const close = () => useStore.getState().setRoleSessionId(null);

  useEffect(() => {
    if (!id) return;
    let live = true;
    setTakesOver("");
    setPick(useStore.getState().codeSessions.find((x) => x.id === id)?.roleId ?? "");
    api.listLibraryRoles().then(
      (r) => live && setRoles(r),
      () => live && setRoles([]),
    );
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") useStore.getState().setRoleSessionId(null);
    };
    window.addEventListener("keydown", onKey);
    return () => {
      live = false;
      window.removeEventListener("keydown", onKey);
    };
  }, [id]);

  if (!id || !session) return null;
  const mode = roleChangeMode(state);
  const clearing = pick === "";
  const unchanged = pick === (session.roleId ?? "");
  const picked = roles.find((r) => r.id === pick);
  const otherAgent = mode === "apply" && picked?.agent && picked.agent !== session.agent ? picked.agent : null;

  const save = async () => {
    const st = useStore.getState();
    // Decided now, not at render: a turn may have started since the dialog opened.
    const now = roleChangeMode(st.code[id]);
    const role = roles.find((r) => r.id === pick);
    setBusy(true);
    try {
      if (clearing || now === "label") await api.setSessionRole(id, clearing ? null : pick);
      else await api.applySessionRole(id, pick, takeoverArg(role, takesOver));
      await st.refreshCodeSessions();
      st.setToast(clearing ? "Role cleared" : now === "label" ? "Role label changed. Nothing was sent." : "Role applied");
      close();
    } catch (e) {
      st.setToast(`Could not set the role: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-[70] flex items-center justify-center bg-black/55 p-4 backdrop-blur-[2px]" onClick={close}>
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Set role"
        className="flex w-[min(460px,94vw)] flex-col gap-3 rounded-2xl border border-border bg-raised p-4 shadow-float sm:p-5"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-2">
          <div className="min-w-0 flex-1 truncate text-sm font-semibold">Set role: {session.title}</div>
          <button
            className="flex h-7 w-7 items-center justify-center rounded-md text-muted hover:bg-panel-2 hover:text-fg"
            onClick={close}
            aria-label="Close"
            title="Close"
          >
            <XIcon size={15} />
          </button>
        </div>
        <select
          className="rounded-md border border-border bg-panel px-2 py-1.5 text-sm"
          value={pick}
          onChange={(e) => {
            setPick(e.target.value);
            setTakesOver("");
          }}
          aria-label="Role"
        >
          <option value="">No role</option>
          {roles.map((r) => (
            <option key={r.id} value={r.id}>
              {r.name}
            </option>
          ))}
        </select>
        {mode === "apply" && picked?.takeover && !unchanged && (
          <label className="flex flex-col gap-1 text-xs text-muted">
            Takes over from
            <TakeoverSelect
              className="w-full min-w-0 rounded-md border border-border bg-panel px-2 py-1.5 text-sm text-fg"
              value={takesOver}
              onChange={setTakesOver}
              selfId={id}
            />
          </label>
        )}
        {mode === "label" ? (
          <div role="note" className="rounded-md border border-border bg-panel-2 p-2 text-xs text-fg">
            {LABEL_ONLY_WARNING}
          </div>
        ) : (
          <div className="text-xs text-muted">This session has no messages yet. The role's text is sent as its first message.</div>
        )}
        {otherAgent && (
          <div role="note" className="text-xs text-muted">
            This role prefers {AGENT_LABELS[otherAgent] ?? otherAgent}, but this session runs on {AGENT_LABELS[session.agent] ?? session.agent}. It stays on its own agent.
          </div>
        )}
        <div className="flex justify-end gap-2">
          <button className="rounded-md px-3 py-1.5 text-sm text-muted hover:bg-panel-2 hover:text-fg" onClick={close}>
            Cancel
          </button>
          <button
            className="rounded-md bg-accent px-3 py-1.5 text-sm font-medium text-white disabled:opacity-50"
            disabled={busy || unchanged}
            onClick={save}
          >
            {mode === "label" || clearing ? "Change label" : "Apply role"}
          </button>
        </div>
      </div>
    </div>
  );
}
