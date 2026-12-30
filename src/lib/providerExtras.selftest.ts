/**
 * Checks for the provider extras editor rules.
 * Run: node --experimental-strip-types src/lib/providerExtras.selftest.ts
 */
import { canSaveExtras, extraEntries, extrasDirty, type ExtraRow } from "./providerExtras.ts";

function assert(ok: boolean, what: string) {
  if (!ok) throw new Error(`providerExtras selftest failed: ${what}`);
}

assert(!canSaveExtras("loading", false), "no save while the stored names are loading");
assert(!canSaveExtras("failed", false), "no save after a failed load: it would wipe the stored values");
assert(canSaveExtras("loaded", false), "save once loaded");
assert(!canSaveExtras("loaded", true), "no second save while one is running");

const rows: ExtraRow[] = [
  { name: "api-key", value: "", stored: true },
  { name: "  ", value: "orphan", stored: false },
  { name: "", value: "", stored: false },
  { name: " x-team ", value: "t", stored: false },
];
const out = extraEntries(rows);
assert(out.length === 2, "blank-name rows are skipped, none sent as name ''");
assert(out[0].name === "api-key" && out[0].value === undefined, "a blank value keeps the stored one");
assert(out[1].name === "x-team" && out[1].value === "t", "names are trimmed, a typed value is sent");
assert(extraEntries([]).length === 0, "an empty list stays empty (clears on purpose)");

// The rows as a load shows them: one stored row per name, each with a blank value that keeps the stored one.
const loaded = ["api-key", "x-team"];
const asLoaded: ExtraRow[] = loaded.map((name) => ({ name, value: "", stored: true }));
const blank: ExtraRow = { name: "", value: "", stored: false };
assert(!extrasDirty("loaded", loaded, asLoaded), "rows as loaded are clean");
assert(!extrasDirty("loaded", loaded, [...asLoaded, blank]), "a row added and left blank is clean");
assert(!extrasDirty("loaded", loaded, [...asLoaded, { ...blank, name: "   " }]), "a blank name with only spaces is blank");
assert(!extrasDirty("loaded", [], []), "nothing stored and nothing typed is clean");
assert(extrasDirty("loaded", loaded, [asLoaded[0], { ...asLoaded[1], value: "t" }]), "a typed value is dirty");
assert(extrasDirty("loaded", loaded, [...asLoaded, { ...blank, name: "trace" }]), "an added row with a name is dirty");
assert(extrasDirty("loaded", loaded, [...asLoaded, { ...blank, value: "1" }]), "an added row with a value is dirty");
assert(extrasDirty("loaded", loaded, [asLoaded[1]]), "a removed stored row is dirty");
assert(extrasDirty("loaded", loaded, []), "removing every stored row is dirty");
assert(extrasDirty("loaded", loaded, [asLoaded[0], { ...asLoaded[1], name: "y-team" }]), "a renamed row is dirty");
assert(extrasDirty("loaded", ["x-team"], [{ ...blank, name: "x-team" }]), "a loaded name typed into a new row does not stand in for the stored row");
assert(!extrasDirty("loading", loaded, [...asLoaded, { ...blank, name: "trace" }]), "nothing is dirty while the names load");
assert(!extrasDirty("failed", loaded, [{ ...blank, name: "trace" }]), "nothing is dirty after a failed load");
console.log("providerExtras selftest ok");
