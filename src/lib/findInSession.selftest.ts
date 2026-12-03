/**
 * Checks for find-in-session: the matcher and next/previous.
 * Run: node --experimental-strip-types src/lib/findInSession.selftest.ts
 */
import { findHits, fold, stepHit } from "./findInSession.ts";

function assert(ok: boolean, what: string) {
  if (!ok) throw new Error(`findInSession selftest failed: ${what}`);
}
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

// Case-insensitive by default.
assert(same(findHits(["Hello hello HELLO"], "hello"), [{ row: 0, ord: 0 }, { row: 0, ord: 1 }, { row: 0, ord: 2 }]), "case and several hits in one row");
// Rows in order; off-screen rows are plain data, so they are found like any other.
const rows = Array.from({ length: 500 }, (_, i) => (i === 3 || i === 480 ? `needle ${i}` : `row ${i}`));
assert(same(findHits(rows, "NEEDLE"), [{ row: 3, ord: 0 }, { row: 480, ord: 0 }]), "hits in far rows");
// No overlap: "aa" in "aaaa" is two hits.
assert(findHits(["aaaa"], "aa").length === 2, "non-overlapping");
// Empty and blank queries find nothing; so does a miss.
assert(findHits(["abc"], "").length === 0 && findHits(["abc"], "  ").length === 0, "empty query");
assert(findHits(["abc"], "zzz").length === 0 && findHits([], "a").length === 0, "no match, no rows");
// A multi-word query, spaces kept.
assert(same(findHits(["a b c", "ab"], "a b"), [{ row: 0, ord: 0 }]), "spaces count");

// Accents do not matter, as in the search index: "cafe" finds "Café", offsets stay those of the text.
assert(same(findHits(["un Café noir"], "cafe"), [{ row: 0, ord: 0 }]) && same(findHits(["cafe"], "CAFÉ"), [{ row: 0, ord: 0 }]), "accent-insensitive");
assert(fold("Café") === "cafe" && fold("Café").length === "Café".length, "folding keeps the length");
assert(fold("Cafe\u0301").length === "Cafe\u0301".length, "text already split into base + mark keeps its accents, so offsets hold");

// Wraparound, both ways; nothing to step to.
assert(stepHit(0, 3, 1) === 1 && stepHit(2, 3, 1) === 0, "next wraps");
assert(stepHit(0, 3, -1) === 2 && stepHit(2, 3, -1) === 1, "previous wraps");
assert(stepHit(-1, 3, 1) === 0 && stepHit(-1, 3, -1) === 2, "from nothing selected");
assert(stepHit(0, 1, 1) === 0 && stepHit(0, 1, -1) === 0, "a single hit stays");
assert(stepHit(0, 0, 1) === -1, "no hits");
console.log("findInSession selftest ok");
