/**
 * Run: node --experimental-strip-types src/lib/transcriptThrough.selftest.ts
 *
 * pb-20261109-02: a saved transcript says how far it goes (`through`), so the host can send a
 * window the turns after it. The store must stamp the point of the event being applied, and must
 * not save a view that has a gap in it. The store needs the app to run, so this reads its
 * source, as attachStoppedSession.selftest.ts does.
 */
import { readFileSync } from "node:fs";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`transcriptThrough.selftest: ${msg}`);
}

const src = readFileSync(new URL("./store.ts", import.meta.url), "utf8");
const between = (from: string, to: string) => {
  const a = src.indexOf(from);
  assert(a >= 0, `store.ts has ${from}`);
  const b = src.indexOf(to, a);
  assert(b > a, `store.ts has ${to} after ${from}`);
  return src.slice(a, b);
};

// The saved view reaches the point of the event the reducer is applying, unless it has a gap.
const save = between("function saveTranscript(", "/** The saved transcript:");
assert(/gapped\.has\(id\)\) return;/.test(save), `saveTranscript does not save a view with a gap: ${save}`);
assert(/slimTranscript\([^)]*, stepPoint\)/.test(save), `saveTranscript stamps the point of the event being applied: ${save}`);

assert(save.includes("writeTranscript(id, json)"), "saves go through the per-session queue");
const queue = between("function enqueueSave(", "/** Write it,");
assert(/while \([^)]*\(\)[^{]*\{[\s\S]*await within\(readTranscript\(id\)[\s\S]*await writeTranscript\(id, json\)[\s\S]*queue\.shift\(\)/.test(queue), `a save's read and write end before the next one begins: ${queue}`);

// Each event is applied with its own point.
const apply = between("applyCodeEvents: (id, events, points) =>", "One store update for the whole batch");
assert(apply.includes("stepPoint = points?.[i];"), "applyCodeEvents sets stepPoint per event");
assert(apply.includes("stepPoint = undefined;"), "and clears it after the batch");
const flush = between("export function flushCodeEvents", "function notifyCode");
assert(flush.includes("applyCodeEvents(sid, events, points)"), "queued events carry their points");

// A gap marks the view; a catch-up (attach or resync) clears the mark.
const arrived = between("export function codeEventArrived", "export function flushCodeEvents");
assert(/if \(missed\) \{\s*gapped\.add\(id\);/.test(arrived), "a missed event marks the view as gapped");
const attach = between("attachAgent: async (id) =>", "const attached = api.codeAttach(");
assert(attach.includes("gapped.delete(id);"), "an attach clears the mark");
const resync = between("export async function resyncCode", "export function resyncRemoteCode");
assert(/mode === "delta"\) \{[^}]*gapped\.delete\(id\);[^}]*applyCodeEvents/.test(resync), "a delta clears the mark before its events are applied");
assert(!/mode === "snapshot"\) \{[^}]*gapped\.delete/.test(resync), "a snapshot does not: it brings no missed turns");
const attachRun = between("attachAgent: async (id) =>", "loadOlderHistory:");
assert(/info\.through[\s\S]*through\.s === info\.through\.s[\s\S]*through\.n === info\.through\.n/.test(attachRun), "a view whose host events continue from another reach than the loaded transcript's is partial");
const replay = between("// The host marks each replayed event with its point", "// A replayed");
assert(replay.includes("_pt"), "a replay is applied with the points the host marked its events with");

// pb-20261225-68: with the session file's page on screen, the agent's replay of that file is
// skipped before the reducer sees it, and only what the agent marked as a replay.
assert(/_meta\?\.sessionLoadReplay === true/.test(between("function isLoadReplay(", "function stepCodeEvent(")), "a replay is told by the agent's mark");
assert(between("function stepCodeEvent(", "switch (e.type)").includes("if (s.fileHistory && isLoadReplay(e)) return s;"), "a marked replay is skipped over a file page");
assert(attachRun.includes("fileHistory: true,"), "an attach with a file page says so");

console.log("transcriptThrough selftest ok");
