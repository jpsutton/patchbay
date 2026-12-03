/**
 * Checks for the dictation run log: only numbers and the outcome word get in, never text.
 * Run: node --experimental-strip-types src/lib/dictationLog.selftest.ts
 */
import { appendTranscript, formatRuns, loadRuns, MAX_RUNS, parseRun, pushRun } from "./dictationLog.ts";

function assert(ok: boolean, what: string) {
  if (!ok) throw new Error(`dictationLog selftest failed: ${what}`);
}

const good = {
  startToReadyMs: 210, readyToBeginMs: 400, beginToEndMs: 1500, endToFinalMs: 90,
  partialCount: 4, finalLength: 17, errors: [[11, 40]], retries: 1, reArms: 0,
  earlyCutoff: true, lastPartialToEndMs: 300, heldMs: 3000, outcome: "final",
};
const run = parseRun(JSON.stringify(good), "2026-12-03T10:00:00Z");
assert(run !== null && run.retries === 1 && run.errors[0][0] === 11 && run.earlyCutoff, "a real run parses");

// A run that carries extra text fields is cleaned: only the whitelist survives.
const dirty = parseRun(JSON.stringify({ ...good, text: "my secret words", transcript: "more", note: "x" }), "t");
assert(dirty !== null, "extra fields do not fail the parse");
assert(!JSON.stringify(dirty).includes("secret") && !JSON.stringify(dirty).includes("more"), "spoken text is dropped");
assert(Object.keys(dirty!).sort().join() === Object.keys(run!).sort().join(), "same keys as a clean run");

// Wrong shapes are refused.
assert(parseRun("not json", "t") === null, "garbage");
assert(parseRun(JSON.stringify({ ...good, outcome: "my secret words" }), "t") === null, "an outcome that is not a fixed word");
assert(parseRun(JSON.stringify({ ...good, heldMs: "3000" }), "t") === null, "a string where a number belongs");
assert(parseRun(JSON.stringify({ ...good, errors: [["a", "b"]] }), "t") === null, "text in errors");

// The ring keeps the newest MAX_RUNS.
let list = [] as NonNullable<typeof run>[];
for (let i = 0; i < MAX_RUNS + 10; i++) list = pushRun(list, { ...run!, heldMs: i });
assert(list.length === MAX_RUNS && list[0].heldMs === 10 && list[MAX_RUNS - 1].heldMs === MAX_RUNS + 9, "ring of the last 50");

// Round trip through storage; junk in storage is dropped.
assert(loadRuns(JSON.stringify(list)).length === MAX_RUNS, "stored list reloads");
assert(loadRuns(JSON.stringify([{ at: "t", text: "hi" }, 5, null])).length === 0, "junk dropped");
assert(loadRuns("{{") .length === 0 && loadRuns(null).length === 0, "bad storage");
assert(formatRuns(list.slice(0, 2)).split("\n").length === 2, "one line per run");

// Transcript joins.
assert(appendTranscript("", " hello ") === "hello", "into an empty box");
assert(appendTranscript("fix this", "and that") === "fix this and that", "after text");
assert(appendTranscript("fix this\n", "and that") === "fix this\nand that", "after a newline");
assert(appendTranscript("keep", "  ") === "keep", "blank adds nothing");

console.log("dictationLog selftest ok");
