import type { AcpToolCall } from "./ipc";
import type { Entry } from "./store";

/** One match: the `row` it is in, and which occurrence in that row's text it is (`ord`, from 0). */
export interface Hit {
  row: number;
  ord: number;
}

/**
 * `s` lowercased with accents dropped ("Café" -> "cafe"), the way the search index reads text, so a
 * session that search finds for `cafe` has a match for find to land on. Offsets into the result are
 * offsets into `s`: when folding would change the length (text already split into base + mark), the
 * accents are kept.
 */
export function fold(s: string): string {
  const f = s.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();
  return f.length === s.length ? f : s.toLowerCase();
}

/**
 * Every case- and accent-insensitive, non-overlapping match of `query` in `rows`, in reading order. This runs on
 * the transcript's data, not the page, so rows the virtualizer has not mounted are found too.
 * An empty (or blank) query finds nothing.
 */
export function findHits(rows: readonly string[], query: string): Hit[] {
  const q = fold(query);
  if (!q.trim()) return [];
  const hits: Hit[] = [];
  rows.forEach((text, row) => {
    const hay = fold(text);
    let ord = 0;
    for (let at = hay.indexOf(q); at >= 0; at = hay.indexOf(q, at + q.length)) hits.push({ row, ord: ord++ });
  });
  return hits;
}

/** The hit after (`dir` 1) or before (`dir` -1) `i`, wrapping at the ends; -1 when there are none. */
export function stepHit(i: number, count: number, dir: 1 | -1): number {
  if (count <= 0) return -1;
  if (i < 0) return dir === 1 ? 0 : count - 1;
  return (i + dir + count) % count;
}

/** Text of a tool call as the card shows it: title, command, output. */
export function toolText(tc: AcpToolCall | undefined): string {
  if (!tc) return "";
  const parts: string[] = [];
  if (tc.title) parts.push(tc.title);
  for (const c of tc.content ?? []) {
    if (c.type === "content" && c.content.type === "text") parts.push(c.content.text);
    else if (c.type === "diff") parts.push(c.path, c.newText);
  }
  if (tc.terminalOutput) parts.push(tc.terminalOutput);
  return parts.join("\n");
}

/** Text of one transcript entry for find: messages, thoughts, notices, tool titles and output. Images and raw payloads are not searched. */
export function entryText(e: Entry, tc?: AcpToolCall): string {
  switch (e.kind) {
    case "user":
    case "agent":
    case "thought":
    case "error":
    case "info":
    case "harness":
    case "unrecognized":
      return e.text;
    case "tool":
      return toolText(tc);
    default:
      return "";
  }
}
