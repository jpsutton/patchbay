/**
 * Checks for the sidebar row's status.
 * Run: node --experimental-strip-types src/lib/sessionLive.selftest.ts
 */
import { limitedLabel, liveNeedsYou, rowStatus, sameLive, type CodeLive, type RowOwn } from "./sessionLive.ts";

function assert(ok: boolean, what: string) {
  if (!ok) throw new Error(`sessionLive selftest failed: ${what}`);
}

const own = (o: Partial<RowOwn> = {}): RowOwn => ({
  status: "ready",
  busy: false,
  permissions: [],
  questions: [],
  stalled: null,
  ...o,
});
const live = (l: Partial<CodeLive> = {}): CodeLive => ({ status: "ready", busy: false, permissions: [], last: 0, ...l });

// Nothing known about the session: stopped.
let r = rowStatus(undefined, undefined);
assert(!r.running && !r.busy && !r.attention && !r.stalled, "no state, no report: stopped");

// A session nobody opened, still running in the backend mid-turn.
r = rowStatus(undefined, live({ busy: true }));
assert(r.running && r.busy, "the report shows a running, busy session");

// Stray live events leave an idle placeholder: it must not hide the report.
r = rowStatus(own({ status: "idle", busy: true }), live({ busy: false }));
assert(r.running && !r.busy, "an idle placeholder defers to the report");

// A real state wins over the report.
r = rowStatus(own({ status: "exited" }), live({ busy: true }));
assert(!r.running && !r.busy, "the window's own exited state wins");
r = rowStatus(own({ busy: true, stalled: 600 }), live({ status: "exited" }));
assert(r.running && r.busy && r.stalled, "the window's own state wins, with its stall mark");

// A session that exited in the backend is stopped, whatever its last flags.
r = rowStatus(undefined, live({ status: "exited", busy: true }));
assert(!r.running && !r.busy, "an exited report is stopped");

// Attention comes from either source.
r = rowStatus(undefined, live({ permissions: ["p1"] }));
assert(r.attention, "an open permission in the report");
r = rowStatus(undefined, live({ questions: ["q1"] }));
assert(r.attention, "an open question in the report");
r = rowStatus(own({ questions: [{}] }), undefined);
assert(r.attention, "an open question in the window's own state");

// A signed-out session stays neutral.
r = rowStatus(own({ busy: true, auth: {} }), live());
assert(!r.running && !r.busy && !r.stalled, "signed out: no light");

// The report's stall mark only counts mid-turn.
r = rowStatus(undefined, live({ stalled: true, busy: false }));
assert(!r.stalled, "a stall mark without a turn is ignored");
r = rowStatus(undefined, live({ stalled: true, busy: true }));
assert(r.stalled, "a stalled turn");

assert(liveNeedsYou(live({ permissions: ["p"] })), "needs you: permission");
assert(!liveNeedsYou(live()), "needs you: nothing open");
assert(!liveNeedsYou(undefined), "needs you: no report");

const now = new Date(2026, 5, 1, 15, 0).getTime();
const today = new Date(2026, 5, 1, 16, 40);
const tomorrow = new Date(2026, 5, 2, 16, 40);
const time = (d: Date) => d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
const day = tomorrow.toLocaleDateString(undefined, { weekday: "short" });
const week = new Date(2026, 5, 8, 16, 40);
const date = week.toLocaleDateString(undefined, { month: "short", day: "numeric" });
const limited = live({ status: "exited", limited: true, limitedUntil: today.getTime() });
for (const [limitReason, until, label, reason] of [
  [{ cause: "plan", window: "weekly", setting: 95, percent: 96 }, today, `96% · ${time(today)}`, `Stopped by your 95% plan limit setting. Weekly window resets ${time(today)}.`],
  [{ cause: "plan", window: "five-hour", setting: 95, percent: 97 }, null, "97% used", "Stopped by your 95% plan limit setting."],
  [{ cause: "plan", window: "five-hour", setting: 95, percent: 95 }, tomorrow, `95% · ${day} ${time(tomorrow)}`, `Stopped by your 95% plan limit setting. 5-hour window resets ${day} ${time(tomorrow)}.`],
  [{ cause: "provider" }, week, `At limit · ${date}, ${time(week)}`, `The provider reported a usage limit. Resets ${date}, ${time(week)}.`],
  [{ cause: "provider" }, null, "At limit", "The provider reported a usage limit."],
  [{ cause: "extraUsage" }, null, "At limit", "Stopped because the plan switched to extra usage."],
  [{ cause: "cursor" }, null, "At limit", "Stopped by your Cursor usage limit setting."],
  [undefined, today, `At limit · ${time(today)}`, `Stopped at a usage limit. Resets ${time(today)}.`],
] as const) {
  const shown = limitedLabel({ ...limited, limitedUntil: until?.getTime(), limitReason }, now);
  assert(shown?.label === label && shown.reason === reason, `limit display for ${label}`);
}
assert(limitedLabel(limited, today.getTime()) === null, "expired reset");
assert(limitedLabel({ ...limited, questions: ["q"] }, now) === null, "question takes priority");
assert(limitedLabel({ ...limited, permissions: ["p"] }, now) === null, "approval takes priority");
assert(limitedLabel(limited, now, true) === null, "window attention takes priority");
assert(limitedLabel(live(), now) === null, "older host has no limit");

// A refresh that changes only the reason, or only its numbers, still redraws the row.
const plan = { cause: "plan", window: "weekly", setting: 95, percent: 96 } as const;
const atPlan = { ...limited, limitReason: plan };
assert(sameLive(atPlan, { ...atPlan, limitReason: { ...plan }, last: 9 }), "same report apart from the time");
assert(!sameLive(atPlan, undefined), "a session not listed before");
for (const [what, limitReason] of [
  ["cause", { cause: "provider" }],
  ["none", undefined],
  ["percentage", { ...plan, percent: 97 }],
  ["setting", { ...plan, setting: 90 }],
  ["window", { ...plan, window: "five-hour" }],
] as const) {
  assert(!sameLive(atPlan, { ...atPlan, limitReason }), `a changed reason (${what}) is a change`);
}

console.log("sessionLive selftest ok");
