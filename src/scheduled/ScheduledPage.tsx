import { useEffect, useMemo, useState } from "react";
import { api, errorText, type ScheduledRun, type ScheduledTask } from "../lib/ipc";
import { useStore } from "../lib/store";
import { openNotified } from "../lib/notify";
import { fmtRunTime, isOpenRun, runStateLabel, SCHEDULED_UNAVAILABLE, taskName } from "../lib/scheduled";
import { ScheduledTaskEditor } from "./ScheduledTaskEditor";

const TAKE_OVER_CONFIRM =
  "The run ends and the session becomes yours. Its current step is stopped first; the agent stays open for your next message.";

function StateChip({ state }: { state: string }) {
  const tone = isOpenRun({ state })
    ? "border-accent/40 text-accent-ink"
    : state === "blocked" || state === "failed" || state === "timed_out"
      ? "border-danger/40 text-danger"
      : "border-border text-muted";
  return <span className={`shrink-0 rounded-full border px-2 py-0.5 text-[10px] uppercase tracking-[0.06em] ${tone}`}>{runStateLabel(state)}</span>;
}

/** One run: what happened, the tool it stopped on, its session, and Take over while it is open. */
function RunRow({ run, tasks, onChanged }: { run: ScheduledRun; tasks: ScheduledTask[]; onChanged: () => void }) {
  const sessions = useStore((s) => s.codeSessions);
  const setScheduledOpen = useStore((s) => s.setScheduledOpen);
  const askConfirm = useStore((s) => s.askConfirm);
  const setToast = useStore((s) => s.setToast);
  const [busy, setBusy] = useState(false);
  const open = isOpenRun(run);
  const sessionExists = run.sessionId != null && sessions.some((s) => s.id === run.sessionId);

  const takeOver = async () => {
    const { ok } = await askConfirm({ title: "Take over this run?", body: TAKE_OVER_CONFIRM, confirmLabel: "Take over" });
    if (!ok) return;
    setBusy(true);
    try {
      await api.scheduledTakeOver(run.id);
      onChanged();
      setToast("The run is yours now.");
    } catch (e) {
      setToast(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="rounded-lg border border-border bg-panel px-3 py-2 text-xs" data-run={run.id}>
      <div className="flex flex-wrap items-center gap-2">
        <StateChip state={run.state} />
        <span className="font-medium text-fg">{taskName(tasks, run.taskId)}</span>
        <span className="text-muted">{fmtRunTime(run.scheduledFor)}</span>
        {run.missedCount != null && run.missedCount > 1 && <span className="text-muted">{run.missedCount} missed runs</span>}
        <span className="flex-1" />
        {sessionExists && (
          <button
            className="rounded-md px-2 py-0.5 text-accent-ink hover:bg-panel-2"
            onClick={() => {
              setScheduledOpen(false);
              openNotified({ kind: "code", id: run.sessionId! });
            }}
          >
            Open session
          </button>
        )}
        {open && (
          <button className="rounded-md border border-accent/50 px-2 py-0.5 font-medium text-accent-ink hover:bg-accent/10 disabled:opacity-40" disabled={busy} onClick={takeOver}>
            Take over this run
          </button>
        )}
      </div>
      {run.reason && <div className="mt-1 whitespace-pre-wrap break-words text-muted">{run.reason.length > 600 ? `${run.reason.slice(0, 600)}…` : run.reason}</div>}
      {run.state === "blocked" && (run.tool || run.argsJson) && (
        <div className="mt-1 min-w-0">
          <span className="font-mono text-[10px] uppercase tracking-[0.06em] text-faint">{run.tool ?? "tool"}</span>
          {run.argsJson && <pre className="mt-0.5 max-h-24 overflow-auto whitespace-pre-wrap rounded bg-panel-2 p-2 text-[11px] text-fg/80">{run.argsJson}</pre>}
        </div>
      )}
    </div>
  );
}

export function ScheduledPage() {
  const setScheduledOpen = useStore((s) => s.setScheduledOpen);
  const tasks = useStore((s) => s.scheduledTasks);
  const runs = useStore((s) => s.scheduledRuns);
  const refresh = useStore((s) => s.refreshScheduled);
  const prefs = useStore((s) => s.prefs);
  const setToast = useStore((s) => s.setToast);
  const askConfirm = useStore((s) => s.askConfirm);
  const [editing, setEditing] = useState<{ task: ScheduledTask | null } | null>(null);
  const [only, setOnly] = useState<string | null>(null);
  const unavailable = prefs.backend === "daemon";

  const reload = () => refresh().catch((e) => setToast(errorText(e)));

  useEffect(() => {
    if (!unavailable) reload();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [unavailable]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || useStore.getState().confirm) return;
      if (editing) setEditing(null);
      else setScheduledOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [editing, setScheduledOpen]);

  const shownRuns = useMemo(() => (only ? runs.filter((r) => r.taskId === only) : runs), [runs, only]);

  const toggle = async (t: ScheduledTask) => {
    try {
      await api.scheduledTaskSetEnabled(t.id, !t.enabled);
      reload();
    } catch (e) {
      setToast(errorText(e));
    }
  };

  const remove = async (t: ScheduledTask) => {
    const { ok } = await askConfirm({ title: "Delete scheduled task?", body: `"${t.draft.name}" and its run history will be removed.`, confirmLabel: "Delete", danger: true });
    if (!ok) return;
    try {
      await api.scheduledTaskDelete(t.id);
      reload();
    } catch (e) {
      setToast(errorText(e));
    }
  };

  const runNow = async (t: ScheduledTask) => {
    try {
      await api.scheduledRunNow(t.id, t.confirmedDigest);
      reload();
      setToast("Started a run.");
    } catch (e) {
      setToast(errorText(e));
    }
  };

  return (
    <div className="fixed inset-0 z-40 flex items-center justify-center bg-black/55 p-2 backdrop-blur-[2px] sm:p-6" onClick={() => setScheduledOpen(false)}>
      <div
        className="flex h-[min(760px,96vh)] w-[min(1040px,98vw)] flex-col overflow-hidden rounded-2xl border border-border bg-bg shadow-float"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between border-b border-border px-5 py-3">
          <div className="text-sm font-semibold">Scheduled tasks</div>
          <div className="flex items-center gap-2">
            {!unavailable && !editing && (
              <button className="rounded-md border border-dashed border-border px-3 py-1 text-xs text-muted hover:border-accent hover:text-fg" onClick={() => setEditing({ task: null })}>
                + New task
              </button>
            )}
            <button className="rounded-md px-2 py-1 text-xs text-muted hover:text-fg" onClick={() => setScheduledOpen(false)} aria-label="Close">
              Close
            </button>
          </div>
        </div>

        {unavailable ? (
          <div className="p-6 text-sm text-muted">{SCHEDULED_UNAVAILABLE}</div>
        ) : editing ? (
          <ScheduledTaskEditor task={editing.task} onDone={() => { setEditing(null); reload(); }} onCancel={() => setEditing(null)} />
        ) : (
          <div className="grid min-h-0 flex-1 grid-rows-[minmax(0,1fr)_minmax(0,1.2fr)] md:grid-cols-[320px_minmax(0,1fr)] md:grid-rows-1">
            <aside className="flex min-h-0 flex-col overflow-y-auto border-b border-border md:border-b-0 md:border-r">
              <div className="px-4 pb-1 pt-3 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Tasks</div>
              {tasks.length === 0 && <div className="px-4 py-2 text-xs text-muted">No scheduled tasks yet.</div>}
              {tasks.map((t) => (
                <div key={t.id} className={`mx-2 mb-1 rounded-md px-2 py-1.5 ${only === t.id ? "bg-panel-2" : "hover:bg-panel-2/60"}`}>
                  <div className="flex items-center gap-2">
                    <input type="checkbox" checked={t.enabled} onChange={() => toggle(t)} aria-label={t.enabled ? `Turn off ${t.draft.name}` : `Turn on ${t.draft.name}`} />
                    <button className="min-w-0 flex-1 text-left" onClick={() => setOnly(only === t.id ? null : t.id)}>
                      <div className="truncate text-xs font-medium text-fg">{t.draft.name}</div>
                      <div className="truncate text-[11px] text-muted">{t.enabled ? `next ${fmtRunTime(t.nextRunAt)}` : "off"}</div>
                    </button>
                  </div>
                  <div className="mt-1 flex items-center gap-2 pl-6 text-[11px]">
                    <button className="text-muted hover:text-fg" onClick={() => runNow(t)}>Run now</button>
                    <button className="text-muted hover:text-fg" onClick={() => setEditing({ task: t })}>Edit</button>
                    <button className="text-muted hover:text-danger" onClick={() => remove(t)}>Delete</button>
                  </div>
                </div>
              ))}
            </aside>
            <main className="min-h-0 overflow-y-auto p-3">
              <div className="flex items-center justify-between px-1 pb-2">
                <span className="font-mono text-[11px] uppercase tracking-[0.06em] text-faint">
                  History{only ? ` · ${taskName(tasks, only)}` : ""}
                </span>
                {only && <button className="text-[11px] text-muted hover:text-fg" onClick={() => setOnly(null)}>Show all</button>}
              </div>
              {shownRuns.length === 0 && <div className="px-1 py-2 text-xs text-muted">No runs yet.</div>}
              <div className="space-y-2">
                {shownRuns.map((r) => (
                  <RunRow key={r.id} run={r} tasks={tasks} onChanged={reload} />
                ))}
              </div>
            </main>
          </div>
        )}
      </div>
    </div>
  );
}
