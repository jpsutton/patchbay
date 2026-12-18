/**
 * Provider refusal entries (pb-20261217-01).
 * Run: node --experimental-strip-types src/lib/refusal.selftest.ts
 */
import { noticeEntry, refusalEntry, refusalText } from "./refusal.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

assert(refusalText() === "The model declined this request.", "fallback copy with no details");
assert(refusalText({ category: "cyber" }) === "The model declined this request (cyber).", "category only");
assert(refusalText({ category: "cyber", explanation: "No." }).endsWith(" No."), "explanation appended");
const e = refusalEntry({ recommended_model: "claude-sonnet-4-5" });
assert(e.kind === "notice" && e.noticeKind === "refusal" && e.recommendedModel === "claude-sonnet-4-5", "live entry");
// A replayed notice update becomes the same entry kind, so a reload shows what the live turn showed.
const r = noticeEntry({ kind: "refusal", content: { text: "The model declined this request." } });
assert(r.kind === "notice" && r.noticeKind === "refusal" && r.text === "The model declined this request.", "replayed entry");
console.log("refusal selftest ok");
