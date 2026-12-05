/**
 * pb-20261205-16: the app reveals a path in the file manager only through the Rust command that scans
 * the folder first (`reveal_local_path`). Neither TS call site may use the opener plugin, only
 * `external.ts` (web links) may import it, and no capability may grant the opener more than opening
 * http(s)/mailto/tel links, so a future TS call cannot bring the bypass back.
 *
 * Run: node --experimental-strip-types src/lib/revealPaths.selftest.ts
 */
// @ts-expect-error node:fs is not part of the app tsconfig (types: [vite/client])
import { readFileSync, readdirSync } from "node:fs";
// @ts-expect-error node:path is not part of the app tsconfig
import { join, relative, sep } from "node:path";
// @ts-expect-error node:url is not part of the app tsconfig
import { fileURLToPath } from "node:url";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(msg);
}

const root = fileURLToPath(new URL("../../", import.meta.url));
const read = (rel: string): string => readFileSync(join(root, rel), "utf8");

/** Every file under `dir` (relative to the repo root) that `keep` accepts, depth first. */
function walk(dir: string, keep: (rel: string) => boolean): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(join(root, dir), { withFileTypes: true })) {
    // Forward slashes whatever the platform, so the names compared below are the same everywhere.
    const rel = relative(root, join(root, dir, entry.name)).split(sep).join("/");
    if (entry.isDirectory()) out.push(...walk(rel, keep));
    else if (keep(rel)) out.push(rel);
  }
  return out;
}

/** The opener permissions a capability file grants (a string, or an object with an identifier). */
export function openerGrants(capability: string): string[] {
  const json = JSON.parse(capability) as { permissions?: Array<string | { identifier?: string }> };
  return (json.permissions ?? [])
    .map((p) => (typeof p === "string" ? p : (p.identifier ?? "")))
    .filter((p) => p.startsWith("opener:"));
}

const ALLOWED = ["opener:allow-default-urls", "opener:allow-open-url"];
/** The grants that are not in the allowed pair. */
export function excessGrants(capability: string): string[] {
  return openerGrants(capability).filter((g) => !ALLOWED.includes(g));
}

// 1. Neither call site reveals through the plugin; both go through the guarded command.
for (const file of ["src/lib/itemActions.ts", "src/settings/DiagnosticsPage.tsx"]) {
  const text = read(file);
  assert(!text.includes("plugin-opener"), `${file} imports the opener plugin`);
  assert(!text.includes("revealItemInDir"), `${file} calls revealItemInDir`);
  assert(text.includes("revealLocalPath"), `${file} does not reveal through api.revealLocalPath`);
}

// 2. Only external.ts imports the plugin, and nothing calls its path functions.
const sources = walk("src", (f) => /\.(ts|tsx)$/.test(f) && !/\.selftest\.ts$/.test(f));
assert(sources.length > 50, "found the sources");
for (const file of sources) {
  const text = read(file);
  if (text.includes("@tauri-apps/plugin-opener")) {
    assert(file === "src/lib/external.ts", `${file} imports the opener plugin: only external.ts may`);
  }
  assert(!/\b(revealItemInDir|openPath)\s*\(/.test(text), `${file} calls an opener path function`);
}

// 3. No capability grants the opener more than opening links (opener:default re-added would fail).
const capabilities = walk("src-tauri/capabilities", (f) => f.endsWith(".json"));
assert(capabilities.length >= 1, "found the capability files");
for (const file of capabilities) {
  const excess = excessGrants(read(file));
  assert(excess.length === 0, `${file} grants the opener ${excess.join(", ")}`);
}
assert(
  capabilities.some((f) => openerGrants(read(f)).includes("opener:allow-open-url")),
  "the app still may open links",
);

// The checks can fail: a capability that re-adds the default set, or an object grant, is caught.
assert(excessGrants('{"permissions":["core:default","opener:default"]}').includes("opener:default"), "control: opener:default");
assert(
  excessGrants('{"permissions":[{"identifier":"opener:allow-open-path","allow":[{"path":"**"}]}]}').length === 1,
  "control: an object grant",
);
assert(excessGrants('{"permissions":["opener:allow-open-url","opener:allow-default-urls"]}').length === 0, "control: the allowed pair");

console.log("revealPaths selftest: ok");
