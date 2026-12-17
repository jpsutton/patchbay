/**
 * Served-model routing text and notice entry (pb-20261217-02).
 * Run: node --experimental-strip-types src/lib/routing.selftest.ts
 */
import { servedChipTitle, servedRowText } from "./routing.ts";
import { noticeEntry } from "./refusal.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

assert(servedRowText("claude-opus-4-8").includes("selected model's prices"), "row says the cost is the selected model's");
const t = servedChipTitle("claude-opus-4-8", { trigger_category: "cyber", sticky: true });
assert(t.includes("(cyber)") && t.includes("selection is unchanged") && t.includes("keeping"), "chip title");
assert(!servedChipTitle("m").includes("keeping"), "no sticky text for a plain reroute");
const n = noticeEntry({ kind: "model_routing", text: "The provider served this reply with m instead of r." });
assert(n.kind === "notice" && n.noticeKind === "model_routing" && n.text.includes("instead of r"), "a replayed routing notice");
console.log("routing selftest ok");
