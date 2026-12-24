/**
 * Pure-function checks for tool run times: the group's interval union, its summary and the labels.
 * Run: node --experimental-strip-types src/code/toolTiming.selftest.ts
 */
import type { AcpToolCall } from "../lib/ipc";
import { fmtRunMs, fmtRunning, groupSummary, unionMs } from "./toolTiming.ts";

function eq(actual: unknown, expected: unknown, msg: string) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`${msg}: expected ${e}, got ${a}`);
}

let n = 0;
const ran = (startMs: number, runMs: number, over: Partial<AcpToolCall> = {}): AcpToolCall => ({
  toolCallId: `t${n++}`,
  status: "completed",
  timing: { startMs, runMs, waitMs: 0 },
  ...over,
});

// unionMs
eq(unionMs([ran(1000, 500), ran(3000, 700)]), 1200, "separate runs add up");
eq(unionMs([ran(1000, 2000), ran(1500, 2000), ran(2000, 400)]), 2500, "overlapping runs count once");
eq(unionMs([ran(1500, 2000), ran(1000, 2000)]), 2500, "in any order");
eq(unionMs([ran(1000, 9000), ran(2000, 1000), ran(5000, 1000)]), 9000, "calls inside a subagent's call add nothing");
eq(unionMs([ran(1000, 500), ran(1500, 500)]), 1000, "back to back");
eq(unionMs([ran(1000, 500), ran(1000, 0)]), 500, "a run of no length");
eq(unionMs([ran(1000, 500), ran(2000, 0, { timing: undefined })]), null, "a call without a time");
eq(unionMs([ran(1000, 500), ran(2000, 100, { background: true })]), null, "a call that runs on in the background");

// groupSummary
eq(groupSummary([ran(0, 5000)]), null, "one call has no summary");
eq(groupSummary([ran(0, 2000), ran(400, 2000), ran(900, 100)]), "Used 3 tools · 2.4 s", "parallel calls");
eq(groupSummary([ran(0, 2000), ran(2000, 3000, { status: "failed" })]), "Used 2 tools · 5.0 s · 1 failed", "a failed call");
eq(groupSummary([ran(0, 20), ran(30, 20)]), "Used 2 tools", "under a second in all");
eq(
  groupSummary([ran(0, 2000), ran(0, 0, { status: "failed", timing: undefined })]),
  "Used 2 tools · 1 failed",
  "a call that never ran takes the time away",
);
eq(groupSummary([ran(0, 2000), ran(0, 0, { status: "in_progress", timing: undefined })]), "Using 2 tools", "one still running");

// labels
eq([0, 999, 1000, 2449, 9999, 10_000, 59_999, 74_000].map(fmtRunMs), [null, null, "1.0 s", "2.4 s", "9.9 s", "10 s", "59 s", "1m 14s"], "finished");
eq([999, 1000, 4900, 61_000].map(fmtRunning), [null, "1 s", "4 s", "1m 01s"], "running");

console.log("toolTiming selftest ok");
