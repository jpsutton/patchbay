/**
 * Deleting a model that Code sessions use asks for a replacement (pb-20261223-05).
 * Run: node --experimental-strip-types src/settings/deleteModel.selftest.ts
 */
import { readFileSync } from "node:fs";
import { confirmText, hasReplacement, usageText } from "./deleteModel.ts";

function assert(ok: unknown, msg: string): asserts ok {
  if (!ok) throw new Error(`deleteModel selftest failed: ${msg}`);
}

assert(usageText({ total: 1, archived: 0 }) === "1 Code session uses this model.", "one session");
assert(usageText({ total: 1, archived: 1 }) === "1 Code session uses this model (1 archived).", "one archived session");
assert(usageText({ total: 3, archived: 2 }) === "3 Code sessions use this model (2 archived).", "several sessions");
assert(confirmText({ total: 1, archived: 0 }) === "Move 1 session and delete", "singular button");
assert(confirmText({ total: 3, archived: 2 }) === "Move 3 sessions and delete", "plural button");

const providers = [{ id: "p" }];
assert(!hasReplacement("a", [{ id: "a", providerId: "p" }], providers), "the model itself is no replacement");
assert(!hasReplacement("a", [{ id: "b", providerId: "gone" }], providers), "a model the picker can't list is no replacement");
assert(hasReplacement("a", [{ id: "a", providerId: "p" }, { id: "b", providerId: "p" }], providers), "another model is one");

// The dialog itself: nothing is picked for the user, and Delete waits for a pick.
const dialog: string = readFileSync(new URL("./DeleteModelDialog.tsx", import.meta.url), "utf8");
assert(/useState<string \| null>\(null\)/.test(dialog), "the dialog must open with no replacement picked");
assert(dialog.includes("disabled={!pick || busy}"), "Delete must be off until a replacement is picked");
assert(dialog.includes("Add another model before deleting this one."), "the no-other-model text is gone");
const page: string = readFileSync(new URL("./ModelPage.tsx", import.meta.url), "utf8");
assert(/if \(u\.total > 0\) \{\s*setUsage\(u\);\s*return;/.test(page), "a model in use must open the replacement dialog");

console.log("deleteModel selftest: ok");
