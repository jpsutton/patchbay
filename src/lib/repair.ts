import type { Entry } from "./store";

/** Failures of the same error this many times, with no new work in between, and a retry will not help. */
export const REPEAT_LIMIT = 2;

/** How many times this error has come back with no agent or tool progress since the last one. */
export function repeats(entries: Entry[], i: number): number {
  const e = entries[i];
  if (e?.kind !== "error") return 0;
  let n = 1;
  for (let j = i - 1; j >= 0; j--) {
    const x = entries[j];
    // The user sending again is not progress: the same request is rebuilt from the same history.
    if (x.kind === "user") continue;
    if (x.kind === "error" && x.text === e.text) {
      n++;
      continue;
    }
    break;
  }
  return n;
}

/** Whether this error has already failed the same way and a plain retry will not help. */
export function isRepeatedError(entries: Entry[], i: number): boolean {
  return repeats(entries, i) >= REPEAT_LIMIT;
}

/**
 * The user message a repeated error at `i` should rewind to: the prompt that began the turn whose
 * results are now being rejected. Null when there is nothing before it.
 */
export function rewindTarget(entries: Entry[], i: number): number | null {
  let j = i - 1;
  // The failed prompt itself and any retries after the last real work.
  while (j >= 0 && entries[j].kind === "user") j--;
  // The entries of the turn that produced the rejected content.
  while (j >= 0 && entries[j].kind !== "user") j--;
  return j >= 0 ? j : null;
}
