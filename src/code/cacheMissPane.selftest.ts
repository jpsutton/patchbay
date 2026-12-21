/**
 * Real-DOM check (happy-dom) that the banner's "Switch model" opens the picker of its own pane.
 * Run: node --experimental-strip-types src/code/cacheMissPane.selftest.ts
 */
import { Window } from "happy-dom";
import { openModelPicker } from "./cacheMiss.ts";

const win = new Window();
// cacheMiss.ts reads these globals, as in the browser.
Object.assign(globalThis, { document: win.document, HTMLSelectElement: win.HTMLSelectElement });

function ok(cond: boolean, msg: string) {
  if (!cond) throw new Error(msg);
}

// Two panes, each with a banner button and a picker. Pane 0's footer also keeps a hidden moved copy
// ahead of the live one, as the overflow menu does.
win.document.body.innerHTML = `
  <div data-pane="0">
    <button id="b0">Switch model</button>
    <div data-footer-item="0" data-footer-moved="true"><button role="combobox" aria-label="Agent model: a" aria-expanded="false" id="hidden0"></button></div>
    <div role="dialog"><button role="combobox" aria-label="Agent model: a" aria-expanded="false" id="p0"></button></div>
  </div>
  <div data-pane="1">
    <button id="b1">Switch model</button>
    <button role="combobox" aria-label="Agent model: b" aria-expanded="false" id="p1"></button>
  </div>`;
const $ = (id: string) => win.document.getElementById(id) as unknown as HTMLButtonElement;
for (const id of ["p0", "p1", "hidden0"]) {
  const el = $(id);
  el.addEventListener("click", () => el.setAttribute("aria-expanded", "true"));
}
const expanded = (id: string) => $(id).getAttribute("aria-expanded");

ok(openModelPicker($("b1")) === "open", "pane 1 banner opens");
ok(expanded("p1") === "true" && win.document.activeElement === ($("p1") as unknown), "pane 1 picker focused and expanded");
ok(expanded("p0") === "false", "pane 0 picker untouched by pane 1's banner");

ok(openModelPicker($("b0")) === "open", "pane 0 banner opens");
ok(expanded("p0") === "true" && win.document.activeElement === ($("p0") as unknown), "pane 0 picker focused and expanded");
ok(expanded("hidden0") === "false", "hidden moved copy is skipped");

ok(openModelPicker($("b0")) === "open" && expanded("p0") === "true", "an already open picker stays open");
$("p1").setAttribute("disabled", "");
ok(openModelPicker($("b1")) === "disabled", "disabled picker is explained");

console.log("cacheMissPane selftest ok");
