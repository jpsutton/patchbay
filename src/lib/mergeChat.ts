import type { AcpToolCall } from "./ipc";
import type { Entry } from "./store";

type Part = { entries: Entry[]; toolCalls: Record<string, AcpToolCall> };
/** A conversation: the current agent's part, and what agents before it said. */
export type Chat = Part & { earlier?: Part | null };

/** A user message and what followed it. Texts are compared without white space. */
interface Turn {
  entries: Entry[];
  early: boolean;
  readonly user: string;
  promptId?: string;
  /** The reply's texts, one by one and joined. */
  readonly says: string[];
  readonly said: string;
  tools: Set<string>;
  /** The turn ended in a refusal or an error. */
  failed: boolean;
}

const bare = (text: string) => text.replace(/\s+/g, "");
const textOf = (e?: Entry) => (e && "text" in e ? e.text : "");

/** The same words and calls, entry by entry: what most of a replay is. Quick, for long chats. */
function identical(a: Turn, b: Turn): boolean {
  return a.entries.length === b.entries.length && (!b.promptId || a.promptId === b.promptId) &&
    a.entries.some((e) => e.kind === "agent") &&
    a.entries.every((e, i) => {
      const x = b.entries[i];
      return (e.kind === "user" || e.kind === "agent" || e.kind === "thought" || e.kind === "tool") && x.kind === e.kind &&
        (e.kind === "tool" ? e.id === (x as typeof e).id : e.text === textOf(x));
    });
}
const userImage = (e: Entry) => e.kind === "image" && e.from === "user";

/** An empty turn. Its texts are worked out when first asked for, after all entries are in. */
function newTurn(early: boolean): Turn {
  const entries: Entry[] = [];
  let user: string | undefined, says: string[] | undefined, said: string | undefined;
  return {
    entries, early, tools: new Set(), failed: false,
    get user() { return (user ??= bare(textOf(entries.find((e) => e.kind === "user")))); },
    get says() { return (says ??= entries.flatMap((e) => (e.kind === "agent" ? [bare(e.text)] : []))); },
    get said() { return (said ??= this.says.join("")); },
  };
}

function turnsOf(chat: Chat): Turn[] {
  const out: Turn[] = [];
  for (const [part, early] of [[chat.earlier, true], [chat, false]] as const) {
    let turn: Turn | null = null;
    for (const e of part?.entries ?? []) {
      const begins = e.kind === "user" ? !turn?.entries.every(userImage) : userImage(e) && !turn?.entries.every((x) => x.kind === "user" || userImage(x));
      if (!turn || begins) out.push((turn = newTurn(early)));
      turn.entries.push(e);
      if (e.kind === "user") turn.promptId = e.promptId;
      else if (e.kind === "tool") turn.tools.add(e.id);
      else if (e.kind === "notice" || e.kind === "error") turn.failed = true;
    }
  }
  return out;
}

/** Every text of `some` is one of `all`, in the same order. */
function within(some: string[], all: string[]): boolean {
  let i = 0;
  for (const text of all) if (text === some[i]) i++;
  return i === some.length;
}

type Match = { weight: number; keep: "saved" | "shown" } | null;

/**
 * Whether two turns are the same one, and which of the two to build on. Null unless that is certain:
 * the same words can be said twice, and a turn wrongly taken for another is lost.
 */
function match(a: Turn, b: Turn, lastSaved: boolean, firstSaved: boolean, firstShown: boolean): Match {
  if (identical(a, b)) return { weight: 3, keep: "shown" };
  // A prompt id names one turn. A replay has none.
  if (b.promptId && a.promptId !== b.promptId) return null;
  const more = a.said !== b.said && (a.said.startsWith(b.said) || within(b.says, a.says));
  const shared = [...b.tools].some((t) => a.tools.has(t));
  if (b.promptId || (a.user === b.user && shared)) return { weight: 3, keep: more ? "saved" : "shown" };
  // Only notices: nothing to tell it by.
  const blank = (t: Turn) => !t.user && !t.said && !t.tools.size;
  if (blank(a) || blank(b)) return null;
  if (a.user !== b.user) {
    // The first turn of a view that began in the middle of it.
    if (firstShown && !b.user && b.said && a.said.endsWith(b.said)) return { weight: 2, keep: "saved" };
    if (firstSaved && !a.user && a.said && b.said.endsWith(a.said)) return { weight: 2, keep: "shown" };
    return null;
  }
  if (a.said === b.said) {
    if (a.said || (!a.tools.size && !b.tools.size)) return { weight: 3, keep: "shown" };
    if (!b.tools.size) return { weight: 2, keep: "saved" };
  } else if (more) return b.said || !b.tools.size ? { weight: 2, keep: "saved" } : null;
  // The shown turn goes on where the saved one stops: the same one only if it was the last, cut off.
  const goesOn = b.said.startsWith(a.said) || within(a.says, b.says);
  return lastSaved && goesOn && !a.tools.size && !(a.failed && !a.said) ? { weight: 2, keep: "shown" } : null;
}

/** Larger gaps than this many pairs are aligned by equal turns only. */
const MAX_PAIRS = 4_000_000;

/** Which turns are the same, in order: `[saved, shown, keep]`. */
function align(a: Turn[], b: Turn[]): [number, number, "saved" | "shown"][] {
  const at = (i: number, j: number) => match(a[i], b[j], i === a.length - 1, i === 0, j === 0);
  const head: [number, number, "saved" | "shown"][] = [];
  const tail: typeof head = [];
  let [from, endA, endB] = [0, a.length, b.length];
  // The same at both ends: most replays, and quick.
  for (; from < endA && from < endB; from++) {
    const m = at(from, from);
    if (m?.weight !== 3) break;
    head.push([from, from, m.keep]);
  }
  while (endA > from && endB > from) {
    const m = at(endA - 1, endB - 1);
    if (m?.weight !== 3) break;
    tail.push([--endA, --endB, m.keep]);
  }
  const [n, k] = [endA - from, endB - from];
  if (n * k > MAX_PAIRS) {
    const key = (t: Turn) => `${t.promptId ?? ""}\n${t.user}\n${t.said}`;
    const places = new Map<string, number[]>();
    for (let i = endA - 1; i >= from; i--) places.set(key(a[i]), [...(places.get(key(a[i])) ?? []), i]);
    for (let j = from, next = from; j < endB; j++) {
      const list = places.get(key(b[j])) ?? [];
      while (list.length && list[list.length - 1] < next) list.pop();
      const i = list.pop();
      const m = i === undefined ? null : at(i, j);
      if (m) {
        head.push([i!, j, m.keep]);
        next = i! + 1;
      }
    }
  } else if (n && k) {
    // The heaviest common subsequence.
    const best = new Int32Array((n + 1) * (k + 1));
    const cell = (i: number, j: number) => i * (k + 1) + j;
    for (let i = n - 1; i >= 0; i--) {
      for (let j = k - 1; j >= 0; j--) {
        const w = at(from + i, from + j)?.weight ?? 0;
        best[cell(i, j)] = Math.max(best[cell(i + 1, j)], best[cell(i, j + 1)], w ? w + best[cell(i + 1, j + 1)] : 0);
      }
    }
    for (let i = 0, j = 0; i < n && j < k; ) {
      const m = at(from + i, from + j);
      if (m && best[cell(i, j)] === m.weight + best[cell(i + 1, j + 1)]) head.push([from + i++, from + j++, m.keep]);
      else if (best[cell(i, j)] === best[cell(i + 1, j)]) i++;
      else j++;
    }
  }
  return [...head, ...tail.reverse()];
}

/** `shown` with what a replay leaves out: times, and a message's attachments, sender and prompt id. */
function carry(saved: Entry, shown: Entry): Entry {
  if (shown.kind === "user" && saved.kind === "user") {
    return { ...saved, pending: undefined, waitFor: undefined, ...shown, promptId: shown.promptId ?? saved.promptId };
  }
  return shown.kind === "agent" && saved.kind === "agent" ? { ...saved, ...shown } : shown;
}

/** One turn from two views of it: `keep`'s entries, with what only the other one has put in its place. */
function mergeTurn(a: Turn, b: Turn, keep: "saved" | "shown"): Entry[] {
  if (identical(a, b)) return b.entries.map((e, i) => carry(a.entries[i], e));
  const [base, other] = keep === "shown" ? [b, a] : [a, b];
  const covered = base.said.startsWith(other.said) || base.said.endsWith(other.said) || within(other.says, base.says);
  const thought = bare(base.entries.map((e) => (e.kind === "thought" ? e.text : "")).join(""));
  const sent = a.entries.find((e) => e.kind === "user");
  const extra = (e: Entry): boolean => {
    switch (e.kind) {
      case "user":
        return !base.user && !!other.user;
      case "agent":
        return !covered && !base.says.includes(bare(e.text));
      case "thought":
        return !thought.includes(bare(e.text));
      case "tool":
        // An agent may number its calls anew in a replay: with the same reply they are the same calls.
        return !base.tools.has(e.id) && !(base.tools.size && base.said && base.said === other.said);
      case "image":
        return !(userImage(e) && sent?.attachments?.length) && !base.entries.some((x) => x.kind === "image" && x.data === e.data);
      case "notice":
      case "unrecognized":
        return !base.entries.some((x) => x.kind === e.kind && x.text === e.text);
      default:
        // Patchbay's own lines and the agent's markers: a replay takes their place.
        return keep === "saved" && !base.entries.some((x) => x.kind === e.kind);
    }
  };
  const out = base.entries
    .filter((e) => !(keep === "shown" && userImage(e) && sent?.attachments?.length))
    .map((e): Entry => {
      if (keep === "saved") return e;
      if (e.kind === "user" && sent) return carry(sent, e);
      if (e.kind === "agent" && e.at == null) {
        const same = a.entries.find((x) => x.kind === "agent" && x.at != null && bare(x.text) === bare(e.text));
        if (same) return carry(same, e);
      }
      return e;
    });
  let at = 0;
  for (const e of other.entries) {
    if (extra(e)) out.splice(at++, 0, e);
    else {
      const here = out.findIndex((x, i) => i >= at && x.kind === e.kind &&
        (e.kind === "user" || (e.kind === "tool" && x.kind === "tool" ? x.id === e.id : "text" in x && "text" in e && bare(x.text).endsWith(bare(e.text)))));
      if (here >= 0) at = here + 1;
    }
  }
  return out;
}

/**
 * The saved conversation and one a window shows (from a replay, live events, or both) as one. Where
 * the two hold the same turn it comes from `shown`, unless the saved one has more of it. What only
 * one of them holds stays, in its place. Two turns that may or may not be the same are both kept.
 */
export function mergeChat(saved: Chat, shown: Chat): Chat {
  const empty = (c: Chat) => !c.entries.length && !c.earlier?.entries.length;
  if (empty(saved)) return { entries: shown.entries, toolCalls: { ...saved.toolCalls, ...shown.toolCalls }, earlier: empty(shown) ? null : shown.earlier ?? null };
  const calls = { ...saved.earlier?.toolCalls, ...saved.toolCalls, ...shown.earlier?.toolCalls, ...shown.toolCalls };
  const [a, b] = [turnsOf(saved), turnsOf(shown)];
  const parts: { entries: Entry[]; early: boolean }[] = [];
  let [i, j] = [0, 0];
  for (const [mi, mj, keep] of [...align(a, b), [a.length, b.length, null] as const]) {
    parts.push(...a.slice(i, mi), ...b.slice(j, mj));
    if (keep) parts.push({ entries: mergeTurn(a[mi], b[mj], keep), early: b[mj].early });
    [i, j] = [mi + 1, mj + 1];
  }
  const cut = parts.findLastIndex((p) => p.early) + 1;
  const part = (list: typeof parts): Part => {
    const entries = list.flatMap((p) => p.entries);
    if (!cut) return { entries, toolCalls: calls };
    return { entries, toolCalls: Object.fromEntries(entries.flatMap((e) => (e.kind === "tool" && calls[e.id] ? [[e.id, calls[e.id]]] : []))) };
  };
  return { ...part(parts.slice(cut)), earlier: cut ? part(parts.slice(0, cut)) : null };
}
