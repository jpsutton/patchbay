/**
 * Run: node --experimental-strip-types src/lib/scheduled.selftest.ts
 *
 * Proves the notification filter (only a run that newly ended blocked/failed/timed out), the
 * silent first load, and the small label helpers.
 */
import { cadenceLabel, endedRunsForNotice, isOpenRun, notifiesOnEnd, seedRunStates, runStateLabel, scheduledAvailable, taskName } from "./scheduled.ts";
import type { ScheduledRun } from "./ipc.ts";

function assert(cond: boolean, what: string) {
  if (!cond) throw new Error(`scheduled selftest failed: ${what}`);
}

const run = (id: string, state: string): ScheduledRun => ({
  id,
  taskId: "t1",
  scheduledFor: 0,
  startedAt: 0,
  endedAt: 1,
  state,
  reason: null,
  sessionId: `s-${id}`,
  tool: null,
  argsJson: null,
  missedLast: null,
  missedCount: null,
});

// Open vs ended.
assert(isOpenRun(run("a", "starting")) && isOpenRun(run("a", "running")), "starting and running are open");
for (const s of ["done", "failed", "blocked", "timed_out", "skipped", "interrupted", "missed"]) {
  assert(!isOpenRun(run("a", s)), `${s} is not open`);
}

// Only these endings notify.
assert(notifiesOnEnd("blocked") && notifiesOnEnd("failed") && notifiesOnEnd("timed_out"), "needs a person or broke");
for (const s of ["done", "skipped", "missed", "interrupted", "starting", "running"]) {
  assert(!notifiesOnEnd(s), `${s} does not notify`);
}

// The first load seeds silently.
const first = [run("1", "blocked"), run("2", "running")];
assert(endedRunsForNotice(null, first).length === 0, "first load notifies nothing");
const seeded = seedRunStates(first);
assert(seeded["1"] === "blocked" && seeded["2"] === "running", "states seeded");

// A run seen open and now ended blocked notifies; one already ended does not notify again.
const next = [run("1", "blocked"), run("2", "blocked"), run("3", "done")];
const notices = endedRunsForNotice(seeded, next).map((r) => r.id);
assert(notices.length === 1 && notices[0] === "2", `only the newly blocked run notifies, got ${notices}`);

// Never for done/skipped/missed/interrupted.
const quiet = [run("4", "done"), run("5", "skipped"), run("6", "missed"), run("7", "interrupted")];
const prevQuiet = Object.fromEntries(quiet.map((r) => [r.id, "running"]));
assert(endedRunsForNotice(prevQuiet, quiet).length === 0, "quiet endings never notify");

// A run that ended between refreshes (never seen open) does not notify.
assert(endedRunsForNotice({}, [run("8", "failed")]).length === 0, "unseen run does not notify");

// Task name lookup with a fallback.
const tasks = [{ id: "t1", draft: { name: "Nightly check" } }, { id: "t2", draft: { name: "Other" } }] as never;
assert(taskName(tasks, "t1") === "Nightly check", "name found");
assert(taskName(tasks, "gone") === "Scheduled task", "fallback name");

// Labels.
assert(runStateLabel("timed_out") === "timed out", "state label");
assert(cadenceLabel({ kind: "daily", hour: 9, minute: 5 }) === "every day at 09:05", "cadence label");
assert(cadenceLabel({ kind: "every_minutes", minutes: 15 }) === "every 15 minutes", "interval label");
assert(cadenceLabel({ kind: "weekly", weekday: 0, hour: 8, minute: 0 }) === "every Monday at 08:00", "weekly label");

// Availability comes from the backend field, not from a refusal.
assert(scheduledAvailable("app", false, false), "the desktop app on its own backend");
assert(!scheduledAvailable("daemon", false, false), "attached to patchbayd");
assert(!scheduledAvailable("app", true, false) && !scheduledAvailable("app", false, true), "web and phone hide it");

console.log("scheduled selftest ok");
