/**
 * Run: node --experimental-strip-types src/lib/spokenText.selftest.ts
 */
import {
  liveCursorNow,
  proseSinceLastUser,
  questionFormSpeech,
  questionSpeech,
  speechChunks,
  speechSegments,
  spokenText,
  takeLiveProse,
  takeLiveQuestions,
} from "./spokenText.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

const spoken = spokenText(
  "Hello [docs](https://example.com).\n\n```ts\nconst n = 1;\n```\n\n```\n" +
    "a\nb\nc\nd\ne\nf\ng\nh\ni\n```\n\n```mermaid\ngraph TD\nA-->B\n```\n\n| a | b |\n|---|---|\n\n**done**",
);
assert(spoken.includes("Hello docs."), `link label kept: ${spoken}`);
assert(!spoken.includes("https://"), "url dropped");
assert(spoken.includes("Code: const n = 1;"), `short fence spoken: ${spoken}`);
assert(spoken.includes("Code block."), `long fence skipped: ${spoken}`);
assert(spoken.includes("Diagram."), `mermaid skipped: ${spoken}`);
assert(!spoken.includes("|"), "table dropped");
assert(spoken.includes("done"), "emphasis stripped to the word");

const chunks = speechChunks("One. Two is longer! Three?");
assert(chunks.length === 1 && chunks[0].includes("Three?"), `short sentences stay one piece, got ${chunks.join(" | ")}`);
assert(speechChunks("One. Two.", 4)[0] === "One.", "a sentence ends a full piece");
assert(speechChunks("x".repeat(700), 320).every((c) => c.length <= 320), "long run is split");

const long = Array.from({ length: 40 }, (_, i) => `This is sentence number ${i} of a long reply.`).join(" ");
const ramp = speechChunks(long, 1500);
assert(ramp[0].length <= 160, `first piece is short, got ${ramp[0].length}`);
assert(ramp.length > 2 && ramp[1].length > ramp[0].length, "later pieces grow");
assert(ramp.every((c) => c.length <= 1500), "no piece passes max");
assert(ramp.join(" ") === long, "no words lost or reordered");
assert(speechChunks("One. Two.", 320, 4)[0] === "One.", "first piece honors its own size");

const md = "Intro paragraph.\n\n```ts\nconst a = 1;\n\nconst b = 2;\n```\n\nOutro paragraph.";
const whole = speechSegments(md, 10_000);
assert(whole.length === 1 && whole[0] === md, "short reply is one segment, unchanged");
const split = speechSegments(md, 5);
assert(split.length === 3, `a fence with a blank line stays whole, got ${split.length}`);
assert(split[1].startsWith("```ts") && split[1].endsWith("```"), "fence kept in one segment");
const para = Array.from({ length: 30 }, (_, i) => `Paragraph ${i} has a few words in it.`).join("\n\n");
const segs = speechSegments(para, 100, 800);
assert(segs[0].length <= 140 && segs.length > 2 && segs[1].length > segs[0].length, "segments grow after a short first");
assert(segs.every((x) => x.length <= 800 + 60), "no segment far past max");
assert(segs.join("\n\n") === para, "no text lost or reordered");

const prose = proseSinceLastUser([
  { kind: "user", text: "first" },
  { kind: "agent", text: "old" },
  { kind: "user", text: "second" },
  { kind: "thought", text: "hidden" },
  { kind: "agent", text: "new" },
  { kind: "tool" },
]);
assert(prose === "new", `only the latest turn's prose, got ${prose}`);

// Live reading: a message is spoken once something follows it, the last one once settled.
const turn: { kind: string; text?: string }[] = [{ kind: "user", text: "go" }];
let cur = liveCursorNow(turn);
assert(cur.next === 1, "starts after the prompt");
turn.push({ kind: "agent", text: "First note." });
let got = takeLiveProse(turn, cur, false);
assert(got.texts.length === 0, "the message still being written waits");
turn.push({ kind: "tool" }, { kind: "agent", text: "Second" });
got = takeLiveProse(turn, cur, false);
assert(got.texts.join("|") === "First note.", `first message done once a tool follows, got ${got.texts}`);
cur = got.cursor;
turn[3] = { kind: "agent", text: "Second note." };
got = takeLiveProse(turn, cur, false);
assert(got.texts.length === 0, "nothing new while the last is unsettled");
got = takeLiveProse(turn, cur, true);
assert(got.texts.join("|") === "Second note.", `settled turn speaks the last message, got ${got.texts}`);
cur = got.cursor;
turn[3] = { kind: "agent", text: "Second note. And a late tail." };
got = takeLiveProse(turn, cur, true);
assert(got.texts.join("|").trim() === "And a late tail.", `late text speaks only the new part, got ${got.texts}`);
assert(takeLiveProse(turn, got.cursor, true).texts.length === 0, "nothing read twice");
assert(takeLiveProse([{ kind: "user" }], { next: 9, spoken: 3 }, true).texts.length === 0, "a cut-back list is safe");
assert(liveCursorNow([{ kind: "user" }, { kind: "agent", text: "mid" }]).next === 1, "joining mid-message reads that message");

// Question forms: the serializer reads the prompt, every option, and the card's hints.
const q1 = {
  prompt: "**Where** should we deploy [first](https://example.com)?",
  options: [
    { label: "Staging", description: "Safer, slower" },
    { label: "Production", description: null },
  ],
  multi: true,
  freeText: true,
  skippable: true,
};
const q1text = questionSpeech(q1);
const q1spoken = spokenText(q1text);
assert(q1spoken.includes("Where should we deploy first?"), `prompt cleaned by spokenText: ${q1spoken}`);
assert(q1spoken.includes("Choose any that apply."), "multi-select hint");
assert(q1spoken.includes("Option 1: Staging. Safer, slower"), `option + description: ${q1spoken}`);
assert(q1spoken.includes("Option 2: Production"), "second option");
assert(q1spoken.includes("Something else"), "free-text hint");
assert(q1spoken.includes("You can skip this question."), "skip hint");
assert(!q1spoken.includes("https://") && !q1spoken.includes("**"), "markdown stripped");

const q2 = { prompt: "Pick one.", options: [{ label: "Yes" }, { label: "No" }] };
const q2text = questionSpeech(q2);
assert(!q2text.includes("Choose any"), "no multi hint when single-select");
assert(!q2text.includes("Something else"), "no free-text hint when absent");
const formText = questionFormSpeech({ questions: [q1, q2] });
assert(formText.startsWith(q1text) && formText.includes("Pick one."), "whole form keeps both questions in order");

// Live question reading: pending-at-join is history, a new arrival is spoken once.
type QForm = { requestId: string; form: { questions: typeof q1[] } };
const form = (requestId: string): QForm => ({ requestId, form: { questions: [q1] } });
const pending = [form("r1")];
let qc = takeLiveQuestions(pending, null, "s1", true);
assert(qc.forms.length === 0, "a question pending when the view opens is not spoken");
qc = takeLiveQuestions(pending, qc.cursor, "s1", true);
assert(qc.forms.length === 0, "no double-speak on re-render");
const arrived = [...pending, form("r2")];
qc = takeLiveQuestions(arrived, qc.cursor, "s1", true);
assert(qc.forms.length === 1 && qc.forms[0].requestId === "r2", `one new arrival is spoken once: ${JSON.stringify(qc.forms.map((f) => f.requestId))}`);
assert(qc.forms[0].text === questionFormSpeech(form("r2").form), "the arrival carries the form's speech text");
qc = takeLiveQuestions(arrived, qc.cursor, "s1", true);
assert(qc.forms.length === 0, "an arrival is never spoken twice");
// Answering / skipping removes the form; that must not trigger speech.
qc = takeLiveQuestions([], qc.cursor, "s1", true);
assert(qc.forms.length === 0, "answering/skipping a question triggers no speech");
// Not listening, a session change, and a rejoin all re-baseline to history.
assert(takeLiveQuestions(arrived, qc.cursor, "s1", false).cursor === null, "not listening clears the cursor");
const rejoined = takeLiveQuestions(arrived, qc.cursor, "s2", true);
assert(rejoined.forms.length === 0, "rejoining under a new session reads nothing from history");
const idleThenActive = takeLiveQuestions(arrived, null, "s1", true);
assert(idleThenActive.forms.length === 0, "a fresh cursor baselines everything pending");

console.log("spokenText.selftest: ok");

// Identifier shortening (see shortenIdentifiers). Default on; `identifiersInFull` restores as-written.
{
  const t = (s: string) => spokenText(s);
  // "dot" is joined with non-breaking spaces so chunking cannot cut it; compare as plain spaces.
  const eq = (got: string, want: string) => assert(got.replace(/\u00a0/g, " ") === want, `want ${JSON.stringify(want)} got ${JSON.stringify(got)}`);
  eq(t("Fixed in 3a8872a3."), "Fixed in commit ending 72a3.");
  eq(t("Fixed in `b2605f2`."), "Fixed in commit ending 05f2.");
  eq(t("sha 0123456789abcdef0123456789abcdef01234567 ok"), "sha ending 4567 ok");
  eq(t("session 72de962b-7ffb-46f4-b2d7-57404adfc02f done"), "session an ID ending fc02f".replace("fc02f", "c02f") + " done");
  eq(t("see pb-20261219-14 and pb-20261219-05"), "see item 14 and item 5");
  eq(t("PR #772 merged, also (#44)"), "pull request 772 merged, also (pull request 44)");
  eq(t("https://user:tok@github.com/x"), "github dot com");
  const t0 = Date.now();
  t("+a".repeat(50_000));
  assert(Date.now() - t0 < 2000, "no quadratic backtracking on +a+a+a");
  eq(t("edit ~/.hub/ci-vm/config.json now"), "edit file config dot json now");
  eq(t("in src-tauri/src/mesh/node.rs line"), "in file node dot rs line");
  eq(t("open https://github.com/jpsutton/patchbay/pull/772 now"), "open github dot com now");
  eq(t("http://127.0.0.1:4521/#token=abc"), "127 dot 0 dot 0 dot 1");
  // false-positive guards: words, versions, dates, short or digit-only runs, short paths, prose slashes, issue-ish small numbers
  for (const keep of [
    "deadbeef is a word", "version 1.2.3 and v0.30.1-rc.1", "on 2026-12-19", "number 12345678 here", "abc1234 no",
    "decade face", "and/or either", "src/lib here", "option #3", "src/a.ts", "a/b/c", "ISO 8601 SHA-256 ADR-037", "color #ff00cc", "1e5a-1234abcd-x",
  ]) {
    if (keep === "abc1234 no") continue; // 7 hex with digit+letter IS a hash; covered above
    eq(t(keep), keep);
  }
  // toggle
  const full = (s: string) => spokenText(s, { identifiersInFull: true });
  for (const raw of ["Fixed in 3a8872a3.", "pb-20261219-14", "#772", "/Users/x/ci-vm/config.json", "72de962b-7ffb-46f4-b2d7-57404adfc02f"]) eq(full(raw), raw);
  eq(full("see https://example.com/a/b"), "see https://example.com/a/b");
  // sentence punctuation after a URL stays; no doubled lead word before a hash
  eq(t("Open https://github.com/a/b. Then"), "Open github dot com. Then");
  eq(t("Open https://github.com/a/b, then"), "Open github dot com, then");
  eq(t("(see https://github.com/a/b) now"), "(see github dot com) now");
  eq(t("Is it https://github.com/a/b? Yes"), "Is it github dot com? Yes");
  eq(t("Visit https://github.com. Then"), "Visit github dot com. Then");
  eq(t("commit 3a8872a3f1c2d4e5"), "commit ending d4e5");
  eq(t("sha256:aabbccdd11223344"), "sha256:ending 3344");
  eq(t("fixed 3a8872a3f1c2d4e5"), "fixed commit ending d4e5");
  // linear on adversarial input
  for (const adv of ["https://" + "a.".repeat(50_000), "https://a/" + "b.".repeat(50_000), "https://a/" + ".,;".repeat(33_000), "a".repeat(100_000) + "3"]) {
    const t1 = Date.now();
    t(adv);
    assert(Date.now() - t1 < 1000, "url/hash regexes stay linear");
  }
  // chunking: a replacement is never cut, even with no sentence boundary near it
  {
    const noStop = `${"word ".repeat(60)}see https://github.com/a/b and src-tauri/src/mesh/node.rs ${"more ".repeat(60)}`;
    for (const max of [40, 53, 61, 97, 320]) {
      const cs = speechChunks(t(noStop), max);
      const joined = cs.join(" ").replace(/\u00a0/g, " ");
      assert(joined.includes("github dot com") && joined.includes("node dot rs"), "replacements survive");
      assert(cs.every((c) => !/(^|\s)(github|node)$/.test(c) && !/^(dot|com|rs)(\s|$)/.test(c)), `no cut in a replacement at ${max}`);
    }
  }
  // chunking: a replacement is never cut, even in a long reply
  const long = `${"Filler sentence here. ".repeat(30)}Merged 3a8872a3 for pb-20261219-14 in src-tauri/src/mesh/node.rs.`;
  const chunks = speechChunks(t(long), 80);
  for (const want of ["commit ending 72a3", "item 14", "file node dot rs"]) {
    assert(chunks.some((c) => c.replace(/\u00a0/g, " ").includes(want)), `chunk holds "${want}" whole: ${JSON.stringify(chunks.slice(-3))}`);
  }
}
