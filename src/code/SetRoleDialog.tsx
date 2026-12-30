import { useEffect, useState } from "react";
import { AGENT_LABELS, api, errorText, type RoleChoice } from "../lib/ipc";
import { isRemoteApp } from "../lib/platform";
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
  const [roles, setRoles] = useState<RoleChoice[]>([]);
  const [err, setErr] = useState<string | null>(null);
  const [pick, setPick] = useState("");
  const [takesOver, setTakesOver] = useState("");
  const [busy, setBusy] = useState(false);
  const close = () => useStore.getState().setRoleSessionId(null);

  useEffect(() => {
    if (!id) return;
    let live = true;
    setTakesOver("");
    setErr(null);
    setPick(useStore.getState().codeSessions.find((x) => x.id === id)?.roleId ?? "");
    api.listRoleChoices().then(
      (r) => live && setRoles(r),
      (e) => {
        if (!live) return;
        setRoles([]);
        setErr(errorText(e));
      },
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
      st.setToast(`Could not set the role: ${errorText(e)}`);
    } finally {
      setBusy(false);
    }
  };

  // A finger needs 44 px; a mouse keeps the compact sizes.
  const touch = isRemoteApp();
  const selectCls = `w-full min-w-0 rounded-md border border-border bg-panel px-2 text-fg ${touch ? "h-11 text-[15px]" : "py-1.5 text-sm"}`;
  const buttonCls = `rounded-md ${touch ? "h-11 px-4 text-[15px]" : "px-3 py-1.5 text-sm"}`;

  return (
    <div className="fixed inset-0 z-[70] flex items-center justify-center bg-black/55 p-4 backdrop-blur-[2px]" onClick={close}>
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Set role"
        className="flex max-h-full w-full max-w-[460px] flex-col gap-3 overflow-y-auto overscroll-contain break-words rounded-2xl border border-border bg-raised p-4 shadow-float sm:p-5"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center gap-2">
          <div className="min-w-0 flex-1 truncate text-sm font-semibold">Set role: {session.title}</div>
          <button
            className={`flex ${touch ? "h-11 w-11" : "h-7 w-7"} shrink-0 items-center justify-center rounded-md text-muted hover:bg-panel-2 hover:text-fg`}
            onClick={close}
            aria-label="Close"
            title="Close"
          >
            <XIcon size={15} />
          </button>
        </div>
        <select
          className={`shrink-0 ${selectCls}`}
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
        {err && (
          <div role="alert" className="text-xs text-danger">
            {err}
          </div>
        )}
        {mode === "apply" && picked?.takeover && !unchanged && (
          <label className="flex flex-col gap-1 text-xs text-muted">
            Takes over from
            <TakeoverSelect
              className={selectCls}
              value={takesOver}
              onChange={setTakesOver}
              selfId={id}
            />
          </label>
        )}
        {mode === "label" ? (
          <div role="note" className="rounded-md border border-border bg-panel-2 p-2 text-xs text-fg">
            {LABEL_ONLY_WARNING}
            {touch && " That is offered on the computer, not on a phone."}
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
          <button className={`${buttonCls} text-muted hover:bg-panel-2 hover:text-fg`} onClick={close}>
            Cancel
          </button>
          <button
            className={`${buttonCls} bg-accent font-medium text-white disabled:opacity-50`}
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
