/**
 * Run: node --experimental-strip-types src/lib/sessionLinks.selftest.ts
 */
import { remarkSessionLinks, resolveSessionRef, sessionLabel, sessionOfHref, splitSessionRefs } from "./sessionLinks.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`sessionLinks selftest failed: ${msg}`);
}

const A = "8f9e9e1a-e25f-41f2-976b-119a136d74bd";
const B = "8f9e9e1b-0000-4000-8000-000000000001"; // shares 7 characters with A
const C = "c0ffee12-1111-4222-8333-444444444444";
const ids = [A, B, C];
const refs = (t: string) => splitSessionRefs(t, ids).flatMap((p) => (typeof p === "string" ? [] : [p.id]));

// Full id: known links, unknown does not.
assert(resolveSessionRef(A, ids) === A, "known full id");
assert(resolveSessionRef(A.toUpperCase(), ids) === A, "full id in capitals");
assert(resolveSessionRef("11111111-2222-4333-8444-555555555555", ids) === null, "unknown full id stays text");
// Prefix: unique links, ambiguous does not.
assert(resolveSessionRef("c0ffee12", ids) === C, "unique 8-char prefix");
assert(resolveSessionRef("8f9e9e1a", ids) === A, "prefix that differs from a neighbour in the last char");
assert(resolveSessionRef("8f9e9e1", ids) === null, "under 8 characters");
assert(resolveSessionRef("8f9e9e1a-e25f", ids) === A, "a dashed prefix");
const twin = [A, A.slice(0, 9) + "ffff" + A.slice(13)];
assert(resolveSessionRef("8f9e9e1a", twin) === null, "ambiguous prefix stays text");
assert(resolveSessionRef("deadbeef", ids) === null, "hex that is no session's prefix");
// In running text.
assert(refs(`see ${A} and ${"c0ffee12"}.`).join() === [A, C].join(), "ids in a sentence, with trailing punctuation");
assert(refs(`(${A})`).length === 1, "in parentheses");
assert(refs("xc0ffee12") .length === 0, "hex inside a word");
assert(refs("c0ffee12x").length === 0, "hex followed by a word character");
assert(refs("c0ffee12_tail").length === 0, "hex with an underscore");
assert(refs("a-c0ffee12").length === 0, "hex after a dash");
assert(refs("/tmp/c0ffee12").length === 0, "a path segment is not a session");
assert(refs("commit c0ffee1234567890abcdef1234567890abcdef12").length === 0, "a 40-char commit sha");
assert(refs("commit deadbeef").length === 0, "a short sha that is no session");
assert(splitSessionRefs("none here", ids).join() === "none here", "no ref keeps the text whole");
// Hrefs.
assert(sessionOfHref(`patchbay://session/${A}`, ids) === A, "deep link, full id");
assert(sessionOfHref("patchbay://session/c0ffee12", ids) === C, "deep link, short id");
assert(sessionOfHref("patchbay://session/zzzzzzzz", ids) === null, "deep link with junk");
assert(sessionOfHref("https://example.com/c0ffee12", ids) === null, "another scheme");
// The remark step: prose and inline code link, fenced code and existing links do not.
const tree = {
  type: "root",
  children: [
    { type: "paragraph", children: [{ type: "text", value: `go to ${A} now` }, { type: "inlineCode", value: "c0ffee12" }] },
    { type: "code", value: A },
    { type: "paragraph", children: [{ type: "link", url: "https://x", children: [{ type: "text", value: A }] }] },
    { type: "paragraph", children: [{ type: "inlineCode", value: "deadbeef" }] },
  ],
};
remarkSessionLinks(ids)()(tree);
const [p1, fence, linked, unknown] = tree.children as any[];
assert(p1.children.map((c: any) => c.type).join() === "text,link,text,link", "text split around a link, inline code linked");
assert(p1.children[1].url === `patchbay://session/${A}` && p1.children[3].url === `patchbay://session/${C}`, "link targets");
assert(p1.children[3].children[0].type === "inlineCode", "an inline-code link keeps the code inside");
assert(fence.type === "code" && fence.value === A, "a code block is untouched");
assert(linked.children[0].children[0].type === "text", "no link inside a link");
assert(unknown.children[0].type === "inlineCode", "unknown inline code is untouched");
// What "Copy title and id" copies is the tooltip's first line: the title, or "Session" when there is none, then the full id.
assert(sessionLabel("Fix the build", A) === `Fix the build (${A})`, "title and full id");
assert(sessionLabel(undefined, A) === `Session (${A})`, "no title");
assert(sessionLabel("", A) === `Session (${A})`, "an empty title");
assert(!sessionLabel("x", A).includes("\n"), "one line, so the tooltip's hint line is not copied");

console.log("sessionLinks selftest ok");
