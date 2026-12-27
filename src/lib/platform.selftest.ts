import assert from "node:assert/strict";
import { isNarrowWeb } from "./platform.ts";

const win = { __PATCHBAY_WEB__: false };
let width = 499;
Object.defineProperty(globalThis, "window", { value: win });
assert.equal(isNarrowWeb(), false, "desktop can skip matchMedia");

globalThis.matchMedia = (query) => {
  assert.equal(query, "(max-width: 499px)");
  return { matches: width <= 499 } as MediaQueryList;
};
win.__PATCHBAY_WEB__ = true;
assert.equal(isNarrowWeb(), true, "499 px browser");
width = 500;
assert.equal(isNarrowWeb(), false, "500 px browser");
console.log("platform selftest ok");
