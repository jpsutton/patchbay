import { useEffect, useMemo, useState } from "react";
import {
  AGENT_LABELS,
  api,
  errorText,
  type AgentId,
  type Cadence,
  type ScheduledPreview,
  type ScheduledTask,
  type ScheduledTaskDraft,
} from "../lib/ipc";
import { useStore } from "../lib/store";
import { cadenceLabel } from "../lib/scheduled";

const PRESETS: { id: string; label: string; cadence: (base: Cadence) => Cadence }[] = [
  { id: "every_minutes", label: "Every N minutes", cadence: () => ({ kind: "every_minutes", minutes: 60 }) },
  { id: "hourly", label: "Hourly", cadence: () => ({ kind: "hourly", minute: 0 }) },
  { id: "daily", label: "Daily", cadence: () => ({ kind: "daily", hour: 9, minute: 0 }) },
  { id: "weekdays", label: "Weekdays", cadence: () => ({ kind: "weekdays", hour: 9, minute: 0 }) },
  { id: "weekly", label: "Weekly", cadence: () => ({ kind: "weekly", weekday: 0, hour: 9, minute: 0 }) },
];

function cadenceFields(c: Cadence): { id: string; label: string }[] {
  switch (c.kind) {
    case "every_minutes":
      return [{ id: "minutes", label: "Minutes (15 or more)" }];
    case "hourly":
      return [{ id: "minute", label: "Minute" }];
    case "daily":
    case "weekdays":
      return [
        { id: "hour", label: "Hour" },
        { id: "minute", label: "Minute" },
      ];
    case "weekly":
      return [
        { id: "weekday", label: "Day (0 = Monday)" },
        { id: "hour", label: "Hour" },
        { id: "minute", label: "Minute" },
      ];
  }
}

const input = "w-full rounded-md border border-border bg-panel px-2.5 py-1.5 text-sm text-fg outline-none focus:border-accent";
const label = "mb-1 block font-mono text-[11px] uppercase tracking-[0.06em] text-faint";

/** Draft a task, show the exact confirm card, then save what that card described. */
export function ScheduledTaskEditor({
  task,
  onDone,
  onCancel,
}: {
  task: ScheduledTask | null;
  onDone: () => void;
  onCancel: () => void;
}) {
  const models = useStore((s) => s.models);
  const defaultModelRef = useStore((s) => s.defaultModelRef);
  const sessions = useStore((s) => s.codeSessions);
  const prefs = useStore((s) => s.prefs);
  const setToast = useStore((s) => s.setToast);
  const [agents, setAgents] = useState<string[]>([]);
  const [draft, setDraft] = useState<ScheduledTaskDraft>(
    () =>
      task?.draft ?? {
        name: "",
        prompt: "",
        agent: prefs.defaultAgent ?? "patchbay",
        modelRef: defaultModelRef,
        cwd: sessions[0]?.cwd ?? "",
        cadence: { kind: "daily", hour: 9, minute: 0 },
      },
  );
  const [preview, setPreview] = useState<ScheduledPreview | null>(null);
  const [busy, setBusy] = useState(false);
  // Any edit invalidates the card the digest came from.
  const change = (patch: Partial<ScheduledTaskDraft>) => {
    setDraft((d) => ({ ...d, ...patch }));
    setPreview(null);
  };

  useEffect(() => {
    api.listAgents().then(
      (list) => setAgents(list.filter((a) => a.available && a.id !== "grok-cloud").map((a) => a.id)),
      () => setAgents([]),
    );
  }, []);

  const folders = useMemo(() => [...new Set(sessions.map((s) => s.cwd))].slice(0, 30), [sessions]);

  const doPreview = async () => {
    setBusy(true);
    try {
      setPreview(await api.scheduledTaskPreview(draft));
    } catch (e) {
      setToast(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const save = async () => {
    if (!preview) return;
    setBusy(true);
    try {
      await api.scheduledTaskSave(task?.id ?? null, draft, preview.digest);
      onDone();
    } catch (e) {
      setToast(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="border-b border-border px-5 py-3 text-sm font-semibold">{task ? "Edit scheduled task" : "New scheduled task"}</div>
      <div className="min-h-0 flex-1 space-y-3 overflow-y-auto p-5">
        <div>
          <label className={label} htmlFor="sched-name">Name</label>
          <input id="sched-name" className={input} value={draft.name} maxLength={80} onChange={(e) => change({ name: e.target.value })} />
        </div>
        <div>
          <label className={label} htmlFor="sched-prompt">Prompt</label>
          <textarea id="sched-prompt" className={`${input} min-h-28 font-mono text-xs`} value={draft.prompt} onChange={(e) => change({ prompt: e.target.value })} />
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <div>
            <label className={label} htmlFor="sched-agent">Agent</label>
            <select id="sched-agent" className={input} value={draft.agent} onChange={(e) => change({ agent: e.target.value })}>
              {(agents.length ? agents : (Object.keys(AGENT_LABELS) as AgentId[])).filter((id) => id !== "grok-cloud").map((a) => (
                <option key={a} value={a}>{AGENT_LABELS[a as AgentId] ?? a}</option>
              ))}
            </select>
          </div>
          <div>
            <label className={label} htmlFor="sched-model">Model</label>
            <select id="sched-model" className={input} value={draft.modelRef ?? ""} onChange={(e) => change({ modelRef: e.target.value || null })}>
              <option value="">Agent default</option>
              {models.map((m) => (
                <option key={m.id} value={m.id}>{m.displayName}</option>
              ))}
            </select>
          </div>
          <div className="sm:col-span-2">
            <label className={label} htmlFor="sched-folder">Folder</label>
            <input id="sched-folder" list="sched-folders" className={input} value={draft.cwd} onChange={(e) => change({ cwd: e.target.value })} />
            <datalist id="sched-folders">
              {folders.map((f) => <option key={f} value={f} />)}
            </datalist>
          </div>
        </div>
        <div>
          <span className={label}>Runs</span>
          <div className="flex flex-wrap items-center gap-2">
            <select
              className={`${input} w-auto`}
              aria-label="Cadence"
              value={draft.cadence.kind}
              onChange={(e) => {
                const cadence = PRESETS.find((p) => p.id === e.target.value)!.cadence(draft.cadence);
                change({ cadence });
              }}
            >
              {PRESETS.map((p) => <option key={p.id} value={p.id}>{p.label}</option>)}
            </select>
            {cadenceFields(draft.cadence).map((f) => {
              const c = draft.cadence as unknown as Record<string, number>;
              return (
                <label key={f.id} className="flex items-center gap-1 text-xs text-muted">
                  {f.label}
                  <input
                    className={`${input} w-20`}
                    type="number"
                    min={0}
                    value={c[f.id]}
                    onChange={(e) => change({ cadence: { ...draft.cadence, [f.id]: Number(e.target.value) } as Cadence })}
                  />
                </label>
              );
            })}
            <span className="text-xs text-muted">{cadenceLabel(draft.cadence)}</span>
          </div>
        </div>

        {preview && (
          <div>
            <div className={label}>What you are confirming</div>
            <pre className="max-h-72 overflow-auto whitespace-pre-wrap rounded-md border border-border bg-panel-2 p-3 text-xs leading-5">{preview.card}</pre>
          </div>
        )}
      </div>
      <div className="flex items-center justify-end gap-2 border-t border-border px-5 py-3">
        <button className="rounded-md px-3 py-1.5 text-xs text-muted hover:text-fg" onClick={onCancel}>Cancel</button>
        <button className="rounded-md border border-border px-3 py-1.5 text-xs hover:border-accent disabled:opacity-40" disabled={busy} onClick={doPreview}>
          Review
        </button>
        <button className="rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-accent-fg disabled:opacity-40" disabled={busy || !preview} onClick={save}>
          Save
        </button>
      </div>
    </div>
  );
}
