/** How long tool calls ran, for their cards and the line above a group. Patchbay's own agent only. */
import type { AcpToolCall } from "../lib/ipc";
import { fmtElapsed } from "../lib/workingStatus.ts";

/** A finished run: "2.4 s", "12 s", "1m 14s"; null under a second. */
export function fmtRunMs(ms: number): string | null {
  if (ms < 1000) return null;
  // Cut, not rounded, so 9.96 s doesn't read "10.0 s".
  if (ms < 10_000) return `${(Math.floor(ms / 100) / 10).toFixed(1)} s`;
  return fmtRunning(ms);
}

/** A run still going, in whole seconds; null under a second. */
export function fmtRunning(ms: number): string | null {
  if (ms < 1000) return null;
  return ms < 60_000 ? `${Math.floor(ms / 1000)} s` : fmtElapsed(ms);
}

/**
 * Time covered by the calls' runs, counting overlaps (parallel calls, a subagent's calls inside its
 * Task) once. Null when a call has no run time: the sum would leave its share out unsaid.
 */
export function unionMs(calls: readonly AcpToolCall[]): number | null {
  const spans: [number, number][] = [];
  for (const { timing, background } of calls) {
    if (!timing || background) return null;
    spans.push([timing.startMs, timing.startMs + timing.runMs]);
  }
  spans.sort((a, b) => a[0] - b[0]);
  let total = 0;
  let end = -Infinity;
  for (const [from, to] of spans) {
    if (to <= end) continue;
    total += to - Math.max(from, end);
    end = to;
  }
  return total;
}

/** "Used 3 tools · 2.4 s · 1 failed" for two calls or more, else null. */
export function groupSummary(calls: readonly AcpToolCall[]): string | null {
  if (calls.length < 2) return null;
  const going = calls.some((tc) => !tc.background && (tc.status === "pending" || tc.status === "in_progress"));
  const failed = calls.filter((tc) => tc.status === "failed").length;
  const ms = going ? null : unionMs(calls);
  return [`${going ? "Using" : "Used"} ${calls.length} tools`, ms != null && fmtRunMs(ms), failed > 0 && `${failed} failed`]
    .filter(Boolean)
    .join(" · ");
}
