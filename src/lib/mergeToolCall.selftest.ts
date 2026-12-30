/**
 * Checks for merging tool call updates: which fields win, the terminal channel, and run times.
 * Run: node --experimental-strip-types src/lib/mergeToolCall.selftest.ts
 */
import type { AcpToolCall } from "./ipc";
import { mergeToolCall } from "./mergeToolCall.ts";

function eq(actual: unknown, expected: unknown, msg: string) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`${msg}: expected ${e}, got ${a}`);
}

/** Merges `updates` for one call, in order. */
const merged = (...updates: Record<string, unknown>[]) =>
  updates.reduce<AcpToolCall | undefined>((prev, u) => mergeToolCall(prev, { toolCallId: "t1", ...u } as AcpToolCall), undefined)!;
const timing = (t: unknown) => ({ _meta: { timing: t } });

// Fields: an update changes only what it carries.
const both = merged({ title: "Run", kind: "execute", status: "pending" }, { status: "completed", title: null });
eq([both.title, both.kind, both.status], ["Run", "execute", "completed"], "absent and null fields stay");

// The terminal channel.
const shell = merged(
  { status: "in_progress", _meta: { terminal_output_delta: { data: "a" } } },
  { _meta: { terminal_output_delta: { data: "b" } } },
  { status: "completed", _meta: { terminal_exit: { exit_code: 0 }, timing: { start_ms: 5, run_ms: 1500, wait_ms: 0 } } },
);
eq([shell.terminalOutput, shell.terminalExit], ["ab", { exitCode: 0 }], "output and exit");
eq(shell.timing, { startMs: 5, runMs: 1500, waitMs: 0 }, "the time next to the exit");

// Run times.
eq(merged(timing({ start_ms: 10, run_ms: 20, wait_ms: 30 })).timing, { startMs: 10, runMs: 20, waitMs: 30 }, "a finished call");
eq(merged(timing({ start_ms: 10, run_ms: 20 })).timing, { startMs: 10, runMs: 20, waitMs: 0 }, "no wait reported");
for (const bad of [-1, NaN, Infinity, "20", null, undefined, {}]) {
  eq(merged(timing({ start_ms: 10, run_ms: bad })).timing, undefined, `run_ms ${String(bad)}`);
  eq(merged(timing({ start_ms: bad, run_ms: 20 })).timing, undefined, `start_ms ${String(bad)}`);
}
for (const bad of [null, "x", 3, []]) eq(merged(timing(bad)).timing, undefined, `timing ${JSON.stringify(bad)}`);
const forged = merged({ status: "in_progress", timing: { startMs: "x" }, runningSince: -5 });
eq([forged.timing, forged.runningSince], [undefined, undefined], "top-level fields from an agent are not taken");

// A running call counts from when this window heard of it, not from the host's clock.
const before = Date.now();
const running = merged({ status: "pending" }, { status: "in_progress", ...timing({ start_ms: 5 }) });
if (!(running.runningSince! >= before && running.runningSince! <= Date.now())) throw new Error(`runningSince ${running.runningSince}`);
eq(running.timing, undefined, "no time yet");
eq(mergeToolCall({ ...running, runningSince: 7 }, { toolCallId: "t1", status: "in_progress", ...timing({ start_ms: 5 }) } as AcpToolCall).runningSince, 7, "said twice");
eq(merged({ status: "in_progress" }).runningSince, undefined, "an agent that sends no times");

// Moved to the background: the final update carries no time.
const moved = merged({ status: "in_progress", ...timing({ start_ms: 5 }) }, { status: "completed", _meta: { background_shell: { id: "bash_1" } } });
eq([moved.background, moved.timing], [true, undefined], "backgrounded");

console.log("mergeToolCall selftest ok");
