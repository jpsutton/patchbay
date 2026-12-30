import type { AcpToolCall } from "./ipc";
import type { Entry } from "./store";

type Calls = Record<string, AcpToolCall>;
type Part = { entries: Entry[]; toolCalls: Calls };
/** A conversation: the current agent's part, and what agents before it said. */
export type Chat = Part & { earlier?: Part | null };

/** A user message and what followed it. Texts are compared without white space. */
interface Turn {
  entries: Entry[];
  early: boolean;
  /** Where it begins among its part's entries. */
  from: number;
  /** It begins with a message or a command, which may have no text. */
  asked: boolean;
  readonly user: string;
  promptId?: string;
  /** The reply's texts, one by one and joined. */
  readonly says: string[];
  readonly said: string;
  tools: Set<string>;
  /** The titles of its calls; empty when one has none. */
  readonly calls: string;
  /** The turn ended in a refusal or an error. */
  failed: boolean;
}

const bare = (text: string) => text.replace(/\s+/g, "");
const textOf = (e?: Entry) => (e && "text" in e ? e.text : "");
const userImage = (e: Entry) => e.kind === "image" && e.from === "user";

// How a replay shows what was typed. Patchbay's own agent puts mentions and attached files before the
// text (`blocks_to_parts` in its turn.rs), leaves out pictures, and adds a compaction's summary to the
// reply before it (`entry_updates` in session.rs). Claude Code wraps a slash command (see harness.ts).
/** Nothing but mentions and files, without white space. */
const FILES = /^(\[Attachedfile:|<filename=")[\s\S]*(\]|<\/file>)$/;
const FILES_FIRST = /^(\[Attachedfile:[^\]]*\]|<filename="[\s\S]*?<\/file>)+/;
const SUMMARY = "— Earlier conversation summarized —";
/** The slash command in a harness entry, as it was typed. */
function command(e?: Entry): string | undefined {
  if (e?.kind !== "harness") return undefined;
  const name = /<command-name>\s*\/?([^<]+)<\/command-name>/.exec(e.text)?.[1];
  return name && `/${name} ${/<command-args>([\s\S]*?)<\/command-args>/.exec(e.text)?.[1] ?? ""}`;
}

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

/** An empty turn. Its texts are worked out when first asked for, after all entries are in. */
function newTurn(early: boolean, from: number, toolCalls: Calls): Turn {
  const entries: Entry[] = [];
  let user: string | undefined, says: string[] | undefined, said: string | undefined;
  return {
    entries, early, from, asked: false, tools: new Set(), failed: false,
    get user() { return (user ??= bare(textOf(entries.find((e) => e.kind === "user")) || command(entries.find(command)) || "")); },
    get says() { return (says ??= entries.flatMap((e) => (e.kind === "agent" ? [bare(e.text)] : []))); },
    get said() { return (said ??= this.says.join("")); },
    get calls() {
      const titles = [...this.tools].map((id) => toolCalls[id]?.title);
      return titles.every(Boolean) ? titles.join("\n") : "";
    },
  };
}

function put(turn: Turn, e: Entry) {
  turn.entries.push(e);
  if (e.kind === "user" || userImage(e) || command(e)) turn.asked = true;
  if (e.kind === "user") turn.promptId ??= e.promptId;
  else if (e.kind === "tool") turn.tools.add(e.id);
  else if (e.kind === "notice" || e.kind === "error") turn.failed = true;
}

function turnsOf(chat: Chat): Turn[] {
  const out: Turn[] = [];
  for (const [part, early] of [[chat.earlier, true], [chat, false]] as const) {
    if (!part) continue;
    let turn: Turn | null = null;
    for (const [from, entry] of part.entries.entries()) {
      let e = entry;
      const summary = e.kind === "agent" ? e.text.indexOf(SUMMARY) : -1;
      if (summary > 0 && turn && e.kind === "agent") {
        put(turn, { ...e, text: e.text.slice(0, summary) });
        e = { ...e, text: e.text.slice(summary) };
      }
      const begins = summary >= 0 || !!command(e) || (e.kind === "user" ? !turn?.entries.every(userImage)
        : userImage(e) && !turn?.entries.every((x) => x.kind === "user" || userImage(x)));
      if (!turn || begins) out.push((turn = newTurn(early, from, part.toolCalls)));
      put(turn, e);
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

/** `span`: how many saved turns it is, one after the other. */
type Match = { weight: number; keep: "saved" | "shown"; span?: number } | null;

/** The message of `b` is `a`'s message, or what a replay makes of it. */
const sameUser = (a: Turn, b: Turn) => a.asked === b.asked &&
  (a.user === b.user || (a.asked && b.user.endsWith(a.user) && FILES.test(b.user.slice(0, b.user.length - a.user.length))));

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
  const same = sameUser(a, b);
  if (b.promptId || (same && shared)) return { weight: 3, keep: more ? "saved" : "shown" };
  // Only notices: nothing to tell it by.
  const blank = (t: Turn) => !t.asked && !t.said && !t.tools.size;
  if (blank(a) || blank(b)) return null;
  if (!same) {
    // The first turn of a view that began in the middle of it.
    if (firstShown && !b.asked && b.said && a.said.endsWith(b.said)) return { weight: 2, keep: "saved" };
    if (firstSaved && !a.asked && a.said && b.said.endsWith(a.said)) return { weight: 2, keep: "shown" };
    return null;
  }
  if (a.said === b.said) {
    // Calls alone, numbered anew in a replay, are told by their titles.
    if (a.said || (!a.tools.size && !b.tools.size) || (a.calls && a.calls === b.calls)) return { weight: 3, keep: "shown" };
    if (!b.tools.size) return { weight: 2, keep: "saved" };
  } else if (more) return b.said || !b.tools.size ? { weight: 2, keep: "saved" } : null;
  // The shown turn goes on where the saved one stops: the same one only if it was the last, cut off.
  const goesOn = b.said.startsWith(a.said) || within(a.says, b.says);
  return lastSaved && goesOn && !a.tools.size && !(a.failed && !a.said) ? { weight: 2, keep: "shown" } : null;
}

/**
 * A message without a text (a picture) is missing from a replay, which has the reply to it at the end of
 * the one before; messages sent together are one there. Then `b` is saved turn `i` and some after it.
 */
function span(a: Turn[], i: number, b: Turn): Match {
  if (b.promptId || !b.said || !(a[i].said ? sameUser(a[i], b) : a[i].asked && b.user.startsWith(a[i].user))) return null;
  let { user, said } = a[i];
  for (let n = i + 1; n < a.length && said.length < b.said.length && b.said.startsWith(said); n++) {
    if (!said) user += a[n].user;
    else if (a[n].user || !a[n].asked) return null;
    said += a[n].said;
    if (a[n].said && said === b.said && (a[i].said || user === b.user)) return { weight: 3, keep: "saved", span: n - i + 1 };
  }
  return null;
}

/** Larger gaps than this many pairs are aligned by equal turns only. */
const MAX_PAIRS = 4_000_000;

/** `[saved, shown, keep, how many saved ones]` */
type Pair = [number, number, "saved" | "shown", number];

/** Which turns are the same, in order. */
function align(a: Turn[], b: Turn[]): Pair[] {
  const at = (i: number, j: number) => match(a[i], b[j], i === a.length - 1, i === 0, j === 0) ?? span(a, i, b[j]);
  const head: Pair[] = [];
  const tail: Pair[] = [];
  let [fromA, fromB, endA, endB] = [0, 0, a.length, b.length];
  // The same at both ends: most replays, and quick.
  while (fromA < endA && fromB < endB) {
    const m = at(fromA, fromB);
    if (m?.weight !== 3) break;
    head.push([fromA, fromB++, m.keep, m.span ?? 1]);
    fromA += m.span ?? 1;
  }
  while (endA > fromA && endB > fromB) {
    const m = at(endA - 1, endB - 1);
    if (m?.weight !== 3) break;
    tail.push([--endA, --endB, m.keep, 1]);
  }
  const [n, k] = [endA - fromA, endB - fromB];
  if (n * k > MAX_PAIRS) {
    const key = (t: Turn) => `${t.promptId ?? ""}\n${t.user}\n${t.said}`;
    const places = new Map<string, number[]>();
    for (let i = endA - 1; i >= fromA; i--) places.set(key(a[i]), [...(places.get(key(a[i])) ?? []), i]);
    for (let j = fromB, next = fromA; j < endB; j++) {
      const list = places.get(key(b[j])) ?? [];
      while (list.length && list[list.length - 1] < next) list.pop();
      const i = list.pop();
      const m = i === undefined ? null : at(i, j);
      if (m) {
        head.push([i!, j, m.keep, 1]);
        next = i! + 1;
      }
    }
  } else if (n && k) {
    // The heaviest common subsequence.
    const best = new Int32Array((n + 1) * (k + 1));
    const cell = (i: number, j: number) => i * (k + 1) + j;
    const take = (i: number, j: number) => {
      const m = at(fromA + i, fromB + j);
      const next = i + (m?.span ?? 1);
      return m && next <= n ? { ...m, next, total: m.weight + best[cell(next, j + 1)] } : null;
    };
    for (let i = n - 1; i >= 0; i--) {
      for (let j = k - 1; j >= 0; j--) {
        best[cell(i, j)] = Math.max(best[cell(i + 1, j)], best[cell(i, j + 1)], take(i, j)?.total ?? 0);
      }
    }
    for (let i = 0, j = 0; i < n && j < k; ) {
      const t = take(i, j);
      if (t && best[cell(i, j)] === t.total) {
        head.push([fromA + i, fromB + j++, t.keep, t.next - i]);
        i = t.next;
      } else if (best[cell(i, j)] === best[cell(i + 1, j)]) i++;
      else j++;
    }
  }
  return [...head, ...tail.reverse()];
}

/** `shown` with what a replay leaves out: times, and a message as typed, its attachments, sender and prompt id. */
function carry(saved: Entry, shown: Entry): Entry {
  if (shown.kind === "user" && saved.kind === "user") {
    const text = bare(saved.text) === bare(shown.text) ? shown.text : saved.text;
    return { ...saved, pending: undefined, waitFor: undefined, ...shown, text, promptId: shown.promptId ?? saved.promptId };
  }
  return shown.kind === "agent" && saved.kind === "agent" ? { ...saved, ...shown } : shown;
}

/** One turn from two views of it: `keep`'s entries, with what only the other one has put in its place. */
function mergeTurn(a: Turn, b: Turn, keep: "saved" | "shown"): Entry[] {
  if (identical(a, b)) return b.entries.map((e, i) => carry(a.entries[i], e));
  const [base, other] = keep === "shown" ? [b, a] : [a, b];
  const covered = base.said.startsWith(other.said) || base.said.endsWith(other.said) || within(other.says, base.says);
  // An agent may number its calls anew in a replay: with the same reply, or titles, they are the same calls.
  const renumbered = base.tools.size && base.said === other.said && (base.said || (base.calls && base.calls === other.calls));
  const thought = bare(base.entries.map((e) => (e.kind === "thought" ? e.text : "")).join(""));
  const sent = a.entries.find((e) => e.kind === "user");
  const extra = (e: Entry): boolean => {
    switch (e.kind) {
      case "user":
        return !base.entries.some((x) => x.kind === "user");
      case "agent":
        return !covered && !base.says.includes(bare(e.text));
      case "thought":
        return !thought.includes(bare(e.text));
      case "tool":
        return !base.tools.has(e.id) && !renumbered;
      case "image":
        return !(userImage(e) && sent?.attachments?.length) && !base.entries.some((x) => x.kind === "image" && x.data === e.data);
      case "notice":
      case "unrecognized":
        return !base.entries.some((x) => x.kind === e.kind && x.text === e.text);
      default:
        // Patchbay's own lines and the agent's markers: a replay takes their place.
        return keep === "saved" && !(sent && command(e)) && !base.entries.some((x) => x.kind === e.kind);
    }
  };
  const out = base.entries
    .filter((e) => !(keep === "shown" && sent && ((userImage(e) && sent.attachments?.length) || command(e))))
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

/** Turns in order as one chat: up to the last early one they are what earlier agents said. */
function compose(turns: Pick<Turn, "entries" | "early">[], calls: Calls): Part & { earlier: Part | null } {
  const cut = turns.findLastIndex((t) => t.early) + 1;
  const part = (list: typeof turns): Part => {
    const entries = list.flatMap((t) => t.entries);
    if (!cut) return { entries, toolCalls: calls };
    return { entries, toolCalls: Object.fromEntries(entries.flatMap((e) => (e.kind === "tool" && calls[e.id] ? [[e.id, calls[e.id]]] : []))) };
  };
  return { ...part(turns.slice(cut)), earlier: cut ? part(turns.slice(0, cut)) : null };
}

/**
 * The saved conversation and one a window shows (from a replay, live events, or both) as one. Where
 * the two hold the same turn it comes from `shown`, unless the saved one has more of it. What only
 * one of them holds stays, in its place. Two turns that may or may not be the same are both kept.
 * `cut`: where among the merged entries the turn of `shown.entries[upTo]` begins.
 */
export function mergeChat(saved: Chat, shown: Chat, upTo = shown.entries.length): ReturnType<typeof compose> & { cut: number } {
  const empty = (c: Chat) => !c.entries.length && !c.earlier?.entries.length;
  if (empty(saved)) {
    return { entries: shown.entries, toolCalls: { ...saved.toolCalls, ...shown.toolCalls }, earlier: empty(shown) ? null : shown.earlier ?? null, cut: upTo };
  }
  const calls = { ...saved.earlier?.toolCalls, ...saved.toolCalls, ...shown.earlier?.toolCalls, ...shown.toolCalls };
  const [a, b] = [turnsOf(saved), turnsOf(shown)];
  const first = upTo < shown.entries.length ? b.findLastIndex((t) => !t.early && t.from <= upTo) : -1;
  const turns: Pick<Turn, "entries" | "early">[] = [];
  let [i, j, end] = [0, 0, -1];
  const addShown = (to: number) => {
    for (; j < to; j++) {
      if (j === first) end = turns.length;
      turns.push(b[j]);
    }
  };
  for (const [mi, mj, keep, n] of align(a, b)) {
    turns.push(...a.slice(i, mi));
    addShown(mj);
    if (mj === first) end = turns.length;
    let turn = a[mi];
    if (n > 1) {
      turn = newTurn(turn.early, turn.from, calls);
      for (const e of a.slice(mi, mi + n).flatMap((t) => t.entries)) put(turn, e);
    }
    turns.push({ entries: mergeTurn(turn, b[mj], keep), early: b[mj].early });
    [i, j] = [mi + n, mj + 1];
  }
  turns.push(...a.slice(i));
  addShown(b.length);
  const early = turns.findLastIndex((t) => t.early) + 1;
  const chat = compose(turns, calls);
  return { ...chat, cut: end < 0 ? chat.entries.length : turns.slice(early, Math.max(early, end)).reduce((sum, t) => sum + t.entries.length, 0) };
}

/** What a rewind removed, for other windows that still show it: a stamp, and each turn without its words. */
export interface Rewind {
  at: number;
  /** `key`: a hash of the turn's texts; `nth`: how many turns before it have the same. */
  turns: { id?: string; key: string; nth: number }[];
}

function keyed(chat: Chat) {
  const seen = new Map<string, number>();
  return turnsOf(chat).map((turn) => {
    const text = `${turn.user.replace(FILES_FIRST, "")}\n${turn.said}`;
    const key = `${[...text].reduce((hash, c) => (hash * 33) ^ c.codePointAt(0)!, 5381) >>> 0}.${text.length}`;
    seen.set(key, (seen.get(key) ?? -1) + 1);
    return { turn, id: turn.promptId, key, nth: seen.get(key)! };
  });
}

/** The turns of `chat` from entry `cut` on. */
export const removedTurns = (chat: Chat, cut: number): Rewind["turns"] =>
  keyed(chat).filter(({ turn }) => !turn.early && turn.from >= cut).map(({ id, key, nth }) => ({ id, key, nth }));

/** `chat` without the turns a rewind removed. One with a prompt id is told by that alone. */
export function dropRewound(chat: Chat, rewinds: Rewind[]): Chat {
  const gone = rewinds.flatMap((r) => r.turns);
  if (!gone.length) return chat;
  const kept = keyed(chat).filter((t) => !gone.some((g) => (t.id ? g.id === t.id : g.key === t.key && t.nth >= g.nth)));
  return compose(kept.map((t) => t.turn), { ...chat.earlier?.toolCalls, ...chat.toolCalls });
}
