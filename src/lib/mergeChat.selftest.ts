/**
 * Checks for merging a saved conversation with a replay or a view of it.
 * Run: node --experimental-strip-types src/lib/mergeChat.selftest.ts
 */
import assert from "node:assert/strict";
import { mergeChat } from "./mergeChat.ts";
import type { Entry } from "./store";

const u = (text: string, promptId?: string): Entry => ({ kind: "user", text, ...(promptId ? { promptId } : {}) });
const a = (text: string): Entry => ({ kind: "agent", text });
const tool = (id: string): Entry => ({ kind: "tool", id });
const refused: Entry = { kind: "notice", noticeKind: "refusal", text: "declined" };
const chat = (entries: Entry[], earlier?: Entry[]) => ({ entries, toolCalls: {}, earlier: earlier && { entries: earlier, toolCalls: {} } });
const brief = (list: Entry[] = []) => list.map((e) => (e.kind === "tool" ? `#${e.id}` : "text" in e ? e.text : e.kind)).join("|");

let cases = 0;
/** `want`: the merged entries; `|` between them. Merging the same view again must change nothing. */
function check(name: string, saved: Entry[], shown: Entry[], want: string) {
  cases++;
  const once = mergeChat(chat(saved), chat(shown));
  assert.equal(brief(once.entries), want, name);
  assert.equal(once.earlier, null, name);
  assert.equal(brief(mergeChat(once, chat(shown)).entries), want, `${name}, again`);
}

const [q1, q2, q3] = [[u("q1"), a("a1")], [u("q2"), a("a2")], [u("q3"), a("a3")]];
check("the same", [...q1, ...q2], [...q1, ...q2], "q1|a1|q2|a2");
check("nothing saved", [], q1, "q1|a1");
check("nothing shown", q1, [], "q1|a1");
check("the replay has more", q1, [...q1, ...q2], "q1|a1|q2|a2");
check("the replay ends early", [...q1, ...q2], q1, "q1|a1|q2|a2");
check("the replay lacks the start", [...q1, ...q2], q2, "q1|a1|q2|a2");
check("the replay lacks the middle", [...q1, ...q2, ...q3], [...q1, ...q3], "q1|a1|q2|a2|q3|a3");
check("each lacks a turn", [...q1, ...q3], [...q1, ...q2, ...q3], "q1|a1|q2|a2|q3|a3");
check("nothing in common", q1, q2, "q1|a1|q2|a2");
check("a refused message", [u("blue"), refused, ...q1], q1, "blue|declined|q1|a1");
check("a refused message the replay has", [u("blue"), refused, ...q1], [u("blue"), ...q1], "blue|declined|q1|a1");
check("white space and chunks differ", [u("q1"), a("one two")], [u("q1 "), a("one"), a("\ntwo")], "q1 |one|\ntwo");
check("a last turn cut off in the saved chat", [...q1, u("q2"), a("a")], [...q1, ...q2], "q1|a1|q2|a2");
check("a turn cut off in the replay", [...q1, ...q2], [...q1, u("q2"), a("a")], "q1|a1|q2|a2");
check("a turn without its reply in the replay", [...q1, ...q2, ...q3], [...q1, u("q2"), ...q3], "q1|a1|q2|a2|q3|a3");
// The same words more than once.
check("the same turn twice, one replayed", [...q1, ...q1], q1, "q1|a1|q1|a1");
check("the same question, another answer", [u("go"), a("A"), u("go"), a("B")], [u("go"), a("B")], "go|A|go|B");
check("unlike answers are both kept", [u("go"), a("A"), ...q2], [u("go"), a("B"), ...q2], "go|A|go|B|q2|a2");
check("a refusal, then the same question answered", [u("go"), refused], [u("go"), a("B")], "go|declined|go|B");
check("a longer answer in the middle is not taken for the shorter", [u("go"), a("Done"), ...q2], [u("go"), a("Done, B"), ...q2], "go|Done|go|Done, B|q2|a2");
// Inside a turn.
check("a thought and a tool the replay lacks", [u("q"), { kind: "thought", text: "hm" }, tool("1"), a("x")], [u("q"), a("x")], "q|hm|#1|x");
check("a message the replay lacks", [u("q"), a("x"), tool("1"), a("y"), tool("2"), a("z")], [u("q"), a("x"), tool("1"), a("z")], "q|x|#1|y|#2|z");
check("calls numbered anew", [u("q"), tool("1"), a("x")], [u("q"), tool("9"), a("x")], "q|#9|x");
check("other calls without a reply", [u("q"), tool("1")], [u("q"), tool("9")], "q|#1|q|#9");
check("a view that began in the middle of a turn", [...q1, ...q2], [a("2"), ...q3], "q1|a1|q2|a2|q3|a3");
cases++;
assert.equal(brief(mergeChat(chat(q1), chat([{ kind: "info", text: "note" }])).entries), "q1|a1|note", "a new notice goes last");
// Prompt ids.
check("the same id", [u("yes", "1"), a("ok")], [u("yes", "1"), a("ok")], "yes|ok");
check("another id is another turn", [u("yes", "1"), a("ok")], [u("yes", "2"), a("ok")], "yes|ok|yes|ok");
check("a live turn is not an older one without an id", [u("yes"), a("ok")], [u("yes", "2"), a("ok")], "yes|ok|yes|ok");
check("the same id, unlike replies", [u("yes", "1"), a("A")], [u("yes", "1"), a("B")], "yes|A|B");

const old = mergeChat(chat([{ kind: "user", text: "q1", at: 5, promptId: "1", attachments: [] }, { kind: "agent", text: "a1", at: 6 }]), chat(q1));
assert.deepEqual(old.entries, [{ kind: "user", text: "q1", at: 5, promptId: "1", attachments: [], pending: undefined, waitFor: undefined }, { kind: "agent", text: "a1", at: 6 }], "times and ids stay");

// Two parts: what earlier agents said keeps its place before this agent's turns.
for (const [name, saved, shown, earlier, entries] of [
  ["a new session's turn", chat(q1), chat(q2, q1), "q1|a1", "q2|a2"],
  ["with earlier turns saved", chat(q2, q1), chat(q3, [...q1, ...q2]), "q1|a1|q2|a2", "q3|a3"],
  ["a turn another window saved", chat([...q2, ...q3], q1), chat(q2, q1), "q1|a1", "q2|a2|q3|a3"],
  ["earlier turns only in storage", chat(q2, q1), chat(q2), "q1|a1", "q2|a2"],
] as const) {
  cases++;
  const got = mergeChat(saved, shown);
  assert.deepEqual([brief(got.earlier?.entries), brief(got.entries)], [earlier, entries], name);
}

// No turn of either side is ever missing, whatever the two hold.
let seed = 7;
const rnd = (n: number): number => (seed = (seed * 48271) % 2147483647) % n;
for (let run = 0; run < 3000; run++) {
  const make = (): Entry[][] => Array.from({ length: rnd(7) }, () => [u("uv"[rnd(2)]), ...(rnd(4) ? [a(["x", "y", "xy", "yx"][rnd(4)])] : [refused])]);
  const [s, r] = [make(), make()];
  const got = brief(mergeChat(chat(s.flat()), chat(r.flat())).entries);
  const count = (text: string, part: string) => `|${text}|`.split(`|${part}`).length - 1;
  for (const part of ["u|", "v|"]) {
    // As many of each question as the saved chat had.
    assert(count(got, part) >= count(brief(s.flat()), part), `${brief(s.flat())} + ${brief(r.flat())} = ${got}`);
  }
  for (const e of [...s, ...r].flat()) if ("text" in e) assert(got.includes(e.text), `${e.text} in ${got}`);
}

// A gap too large to compare pair by pair.
const many = (n: number, tag: string) => Array.from({ length: n }, (_, i) => [u(`${tag}${i}`), a(`r${i}`)]).flat();
const big = many(6000, "q");
const t0 = performance.now();
assert.equal(mergeChat(chat([u("only saved"), refused, ...big, u("end"), refused]), chat([u("only shown"), ...big, ...q1])).entries.length, 12_007);
const ms = performance.now() - t0;
console.log(`mergeChat.selftest: ok (${cases} cases, 3000 random pairs, 12,000 entries in ${Math.round(ms)} ms)`);
