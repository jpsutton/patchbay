/**
 * Checks for the cache-miss banner's state and its "Switch model" decision.
 * Run: node --experimental-strip-types src/code/cacheMiss.selftest.ts
 * The markup is checked by src/dev/renderCheck.tsx.
 */
import { BANNER_START, SWITCH_UNAVAILABLE, bannerReducer, switchModelOutcome } from "./cacheMiss.ts";

function eq(actual: unknown, expected: unknown, msg: string) {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`${msg}: expected ${e}, got ${a}`);
}

eq(bannerReducer(BANNER_START, { type: "dismiss" }).dismissed, true, "dismiss hides the banner");
const open = bannerReducer(BANNER_START, { type: "details" });
eq(open.details, true, "details expands");
eq(bannerReducer(open, { type: "details" }).details, false, "details collapses");
const full = { dismissed: true, details: true, note: "x" };
eq(bannerReducer(full, { type: "reset" }), BANNER_START, "a cleared warning resets, so a new streak shows again");
eq(bannerReducer(BANNER_START, { type: "note", note: "n" }).note, "n", "note");

eq(switchModelOutcome({ disabled: false }), "open", "enabled picker opens");
eq(switchModelOutcome({}), "open", "a picker without a disabled flag opens");
eq(switchModelOutcome({ disabled: true }), "disabled", "disabled picker is explained");
eq(switchModelOutcome(null), "missing", "no picker is explained");
eq(SWITCH_UNAVAILABLE.disabled === SWITCH_UNAVAILABLE.missing, false, "the two reasons differ");

console.log("cacheMiss selftest ok");
