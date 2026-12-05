/**
 * The extra request body editor warns that it syncs and must not hold keys (pb-20261205-13).
 * Run: node --experimental-strip-types src/settings/extraBodyWarning.selftest.ts
 *
 * The backend refuses credential-like key names on save (`ModelParams::validate`); this pins the warning the
 * user reads before typing, so a rewrite of the editor can't drop it unnoticed.
 */
// @ts-expect-error node:fs is not part of the app tsconfig
import { readFileSync } from "node:fs";

function assert(ok: unknown, msg: string): asserts ok {
  if (!ok) throw new Error(`extraBodyWarning selftest failed: ${msg}`);
}

const page: string = readFileSync(new URL("./ModelPage.tsx", import.meta.url), "utf8");
const start = page.indexOf("Extra request body (JSON)");
assert(start >= 0, "the extra request body editor is gone from ModelPage.tsx");
const end = page.indexOf("</label>", start);
assert(end > start, "the editor's label does not close");
const editor = page.slice(start, end).replace(/\s+/g, " ");

assert(/synced to your other computers/.test(editor), "the editor no longer says the body syncs to other computers");
assert(/don't put API keys or tokens here/.test(editor), "the editor no longer says not to put keys in it");
assert(/kept in the keychain/.test(editor), "the editor no longer points at the keychain-backed key and header fields");
assert(/<code>api_key<\/code>/.test(editor) && /<code>authorization<\/code>/.test(editor), "the editor no longer names the refused key names");

console.log("extraBodyWarning selftest: ok");
