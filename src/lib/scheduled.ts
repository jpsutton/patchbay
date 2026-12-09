/**
 * Scheduled tasks: pure helpers for the page and the notification filter. The backend
 * (src-tauri/src/scheduler.rs) owns every rule; nothing here decides what may run.
 */
import type { Cadence, ScheduledRun, ScheduledTask } from "./ipc";

const OPEN = new Set(["starting", "running"]);

export function isOpenRun(run: { state: string }): boolean {
  return OPEN.has(run.state);
}

/** Run endings that raise an OS notification: a run that needs a person or broke. */
const NOTICE = new Set(["blocked", "failed", "timed_out"]);

export function notifiesOnEnd(state: string): boolean {
  return NOTICE.has(state);
}

export function runStateLabel(state: string): string {
  switch (state) {
    case "starting":
      return "starting";
    case "running":
      return "running";
    case "done":
      return "done";
    case "failed":
      return "failed";
    case "blocked":
      return "blocked";
    case "timed_out":
      return "timed out";
    case "skipped":
      return "skipped";
    case "interrupted":
      return "interrupted";
    case "missed":
      return "missed";
    default:
      return state;
  }
}

export function taskName(tasks: Pick<ScheduledTask, "id" | "draft">[], id: string): string {
  return tasks.find((t) => t.id === id)?.draft.name ?? "Scheduled task";
}

/** Last seen state per run id; the baseline the next refresh compares against. */
export function seedRunStates(runs: ScheduledRun[]): Record<string, string> {
  const out: Record<string, string> = {};
  for (const r of runs) out[r.id] = r.state;
  return out;
}

/**
 * Runs that newly ended in a notifying state since `prev`. `null` is the first load: nothing
 * notifies. A run that was never seen open does not notify either (it ended between refreshes,
 * or before the page existed), and a state already seen does not notify twice.
 */
export function endedRunsForNotice(prev: Record<string, string> | null, runs: ScheduledRun[]): ScheduledRun[] {
  if (prev === null) return [];
  return runs.filter((r) => !isOpenRun(r) && notifiesOnEnd(r.state) && OPEN.has(prev[r.id] ?? ""));
}

export function cadenceLabel(c: Cadence): string {
  const two = (n: number) => String(n).padStart(2, "0");
  switch (c.kind) {
    case "every_minutes":
      return `every ${c.minutes} minutes`;
    case "hourly":
      return `every hour at :${two(c.minute)}`;
    case "daily":
      return `every day at ${two(c.hour)}:${two(c.minute)}`;
    case "weekdays":
      return `Monday to Friday at ${two(c.hour)}:${two(c.minute)}`;
    case "weekly":
      return `every ${["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"][c.weekday % 7]} at ${two(c.hour)}:${two(c.minute)}`;
  }
}

/** A run's time, short: the day it was due, and the clock time. */
export function fmtRunTime(ms: number): string {
  return new Date(ms).toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}

/** The Scheduled page is for the desktop app on its own backend, not web, phone or an attached daemon. */
export function scheduledAvailable(backend: "app" | "daemon" | undefined, web: boolean, phone: boolean): boolean {
  return !web && !phone && backend !== "daemon";
}

export const SCHEDULED_UNAVAILABLE =
  "Scheduled tasks aren't available while this window is connected to the Patchbay background service. They run only in the Patchbay app on this computer.";
