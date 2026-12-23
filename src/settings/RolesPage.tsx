import { useEffect, useState } from "react";
import { AGENT_LABELS, api, errorText, type AgentId, type LibraryRole } from "../lib/ipc";
import { ROLE_TEMPLATES } from "../lib/roleTemplates";
import { useStore } from "../lib/store";
import { ModelOptions } from "../components/ModelOptions";
import { input } from "./ProviderPage";

/** Session roles: named first prompts for New Session, synced across your computers. Not the Teams roles. */
export function RolesPage() {
  const setToast = useStore((s) => s.setToast);
  const askConfirm = useStore((s) => s.askConfirm);
  const [roles, setRoles] = useState<LibraryRole[]>([]);
  const [sel, setSel] = useState<string | "new" | null>(null);
  const [draft, setDraft] = useState<{ name: string; prompt: string; takeover: boolean; agent: AgentId | null; modelRef: string | null }>({
    name: "",
    prompt: "",
    takeover: false,
    agent: null,
    modelRef: null,
  });

  const reload = async (select?: string) => {
    setRoles(await api.listLibraryRoles());
    if (select) setSel(select);
  };
  useEffect(() => {
    reload().catch((e) => setToast(errorText(e)));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  useEffect(() => {
    const r = roles.find((x) => x.id === sel);
    setDraft(
      r
        ? { name: r.name, prompt: r.prompt, takeover: r.takeover, agent: r.agent, modelRef: r.modelRef }
        : { name: "", prompt: "", takeover: false, agent: null, modelRef: null },
    );
  }, [sel, roles]);

  const current = roles.find((x) => x.id === sel);
  const dirty =
    sel === "new" ||
    (current &&
      (current.name !== draft.name ||
        current.prompt !== draft.prompt ||
        current.takeover !== draft.takeover ||
        current.agent !== draft.agent ||
        current.modelRef !== draft.modelRef));
  const unused = ROLE_TEMPLATES.filter((t) => !roles.some((r) => r.name === t.name));

  return (
    <div className="flex max-w-2xl gap-4 pb-4">
      <div className="flex w-48 shrink-0 flex-col gap-0.5">
        {roles.map((r) => (
          <button
            key={r.id}
            className={`truncate rounded-md px-2 py-1.5 text-left text-xs ${sel === r.id ? "bg-panel-2" : "hover:bg-panel-2/60"}`}
            onClick={() => setSel(r.id)}
          >
            {r.name}
          </button>
        ))}
        {roles.length === 0 && <div className="px-2 py-1.5 text-xs text-muted">No roles yet</div>}
        <button
          className="mt-2 rounded-md border border-dashed border-border px-2 py-1.5 text-left text-xs text-muted hover:border-accent hover:text-fg"
          onClick={() => setSel("new")}
        >
          + New role
        </button>
        {unused.length > 0 && <div className="mt-3 px-2 text-[11px] uppercase tracking-wide text-faint">Examples</div>}
        {unused.map((t) => (
          <button
            key={t.id}
            title={t.blurb}
            className="truncate rounded-md px-2 py-1.5 text-left text-xs text-muted hover:bg-panel-2/60 hover:text-fg"
            onClick={async () => {
              try {
                const r = await api.saveLibraryRole({ name: t.name, prompt: t.prompt, takeover: t.takeover, agent: null, modelRef: null });
                await reload(r.id);
              } catch (e) {
                setToast(errorText(e));
              }
            }}
          >
            Add "{t.name}"
          </button>
        ))}
      </div>
      <div className="min-w-0 flex-1">
        {sel ? (
          <div className="flex flex-col gap-2">
            <input
              className={input}
              placeholder="Name, e.g. Reviewer"
              value={draft.name}
              onChange={(e) => setDraft({ ...draft, name: e.target.value })}
            />
            <textarea
              className={`${input} h-64 resize-y font-mono text-xs`}
              placeholder="The first message a session in this role receives"
              value={draft.prompt}
              onChange={(e) => setDraft({ ...draft, prompt: e.target.value })}
            />
            <label className="flex items-center gap-2 text-xs">
              <input
                type="checkbox"
                checked={draft.takeover}
                onChange={(e) => setDraft({ ...draft, takeover: e.target.checked })}
              />
              Takes over a running session (New Session asks which one)
            </label>
            <label className="flex items-center gap-2 text-xs">
              <span className="w-28 shrink-0 text-muted">Agent default</span>
              <select
                className={`${input} h-8 flex-1 text-xs`}
                value={draft.agent ?? ""}
                onChange={(e) => setDraft({ ...draft, agent: (e.target.value || null) as AgentId | null })}
              >
                <option value="">No default</option>
                {(Object.keys(AGENT_LABELS) as AgentId[]).filter((id) => id !== "grok-cloud").map((id) => (
                  <option key={id} value={id}>
                    {AGENT_LABELS[id]}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex items-center gap-2 text-xs">
              <span className="w-28 shrink-0 text-muted">Model default</span>
              <select
                className={`${input} h-8 flex-1 text-xs`}
                value={draft.modelRef ?? ""}
                onChange={(e) => setDraft({ ...draft, modelRef: e.target.value || null })}
              >
                <option value="">No default</option>
                <ModelOptions value={draft.modelRef ?? ""} />
              </select>
            </label>
            <div className="flex items-center gap-2">
              <button
                className="rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-accent-fg disabled:opacity-40"
                disabled={!dirty || !draft.name.trim() || !draft.prompt.trim()}
                onClick={async () => {
                  try {
                    const r = await api.saveLibraryRole({ id: sel === "new" ? undefined : sel, ...draft });
                    await reload(r.id);
                  } catch (e) {
                    setToast(errorText(e));
                  }
                }}
              >
                Save
              </button>
              {current && (
                <button
                  className="text-xs text-muted hover:text-danger"
                  onClick={async () => {
                    const { ok } = await askConfirm({
                      title: "Delete role?",
                      body: `"${current.name}" will be removed. Sessions started from it keep running, but "Restart with fresh context" is no longer available for them.`,
                      confirmLabel: "Delete",
                      danger: true,
                    });
                    if (!ok) return;
                    await api.deleteLibraryRole(current.id);
                    setSel(null);
                    reload();
                  }}
                >
                  Delete
                </button>
              )}
            </div>
          </div>
        ) : (
          <p className="text-xs text-muted">
            A role is a prompt that a new session receives as its first message. Pick one in New Session. Roles follow
            you across your computers. Team roles are separate; they are edited under Teams.
          </p>
        )}
      </div>
    </div>
  );
}
