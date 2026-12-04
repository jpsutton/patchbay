/**
 * The dictation run log: one line of numbers per push-to-talk press, kept on this phone so a person
 * can tell how the recognizer behaved (pb-20261106-08). Never the spoken text: a run is parsed through
 * a whitelist of numeric fields and one fixed outcome word, so nothing else can get in.
 */

export interface DictationRunLog {
  /** When the press ended, ISO 8601. */
  at: string;
  startToReadyMs: number;
  readyToBeginMs: number;
  beginToEndMs: number;
  endToFinalMs: number;
  partialCount: number;
  finalLength: number;
  /** `[code, msSincePress]` for each recognizer error. */
  errors: [number, number][];
  retries: number;
  reArms: number;
  earlyCutoff: boolean;
  lastPartialToEndMs: number;
  heldMs: number;
  outcome: "final" | "empty" | "failed" | "cancelled";
}

export const MAX_RUNS = 50;
const OUTCOMES = ["final", "empty", "failed", "cancelled"] as const;
const NUMBERS = [
  "startToReadyMs",
  "readyToBeginMs",
  "beginToEndMs",
  "endToFinalMs",
  "partialCount",
  "finalLength",
  "retries",
  "reArms",
  "lastPartialToEndMs",
  "heldMs",
] as const;

/** The phone's telemetry line as a run, or null when it is not one. Copies only the known numeric fields. */
export function parseRun(json: string, at: string): DictationRunLog | null {
  let o: unknown;
  try {
    o = JSON.parse(json);
  } catch {
    return null;
  }
  if (!o || typeof o !== "object") return null;
  const r = o as Record<string, unknown>;
  const run: Record<string, unknown> = { at };
  for (const k of NUMBERS) {
    if (typeof r[k] !== "number" || !Number.isFinite(r[k])) return null;
    run[k] = r[k];
  }
  if (typeof r.earlyCutoff !== "boolean") return null;
  run.earlyCutoff = r.earlyCutoff;
  if (!OUTCOMES.includes(r.outcome as (typeof OUTCOMES)[number])) return null;
  run.outcome = r.outcome;
  if (!Array.isArray(r.errors)) return null;
  const errors: [number, number][] = [];
  for (const e of r.errors) {
    if (!Array.isArray(e) || typeof e[0] !== "number" || typeof e[1] !== "number") return null;
    errors.push([e[0], e[1]]);
  }
  run.errors = errors;
  return run as unknown as DictationRunLog;
}

/** Newest last, at most MAX_RUNS. */
export function pushRun(list: DictationRunLog[], run: DictationRunLog): DictationRunLog[] {
  return [...list, run].slice(-MAX_RUNS);
}

/** Read a stored list back, dropping anything that is not a valid run. */
export function loadRuns(raw: string | null): DictationRunLog[] {
  if (!raw) return [];
  try {
    const a = JSON.parse(raw);
    if (!Array.isArray(a)) return [];
    const out: DictationRunLog[] = [];
    for (const e of a) {
      if (e && typeof e === "object" && typeof (e as { at?: unknown }).at === "string") {
        const r = parseRun(JSON.stringify(e), (e as { at: string }).at);
        if (r) out.push(r);
      }
    }
    return out.slice(-MAX_RUNS);
  } catch {
    return [];
  }
}

/** One JSON line per run, for "Copy dictation log". */
export function formatRuns(list: DictationRunLog[]): string {
  return list.map((r) => JSON.stringify(r)).join("\n");
}

/** Add a transcript to what is already in the box, on its own space or line. */
export function appendTranscript(draft: string, text: string): string {
  const t = text.trim();
  if (!t) return draft;
  if (!draft.trim()) return t;
  return /\s$/.test(draft) ? draft + t : `${draft} ${t}`;
}
