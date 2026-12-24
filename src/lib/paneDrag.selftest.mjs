/**
 * Dragging a session row, on a real DOM (happy-dom): a live row opens in a pane, an archived one is
 * blocked, says why, and leaves nothing behind.
 * Run: node src/lib/paneDrag.selftest.mjs
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Window } from "happy-dom";
import { createServer } from "vite";

const win = new Window();
const { document } = win;
Object.assign(globalThis, { window: win, document });

const opened = [];
globalThis.__paneDragTest = {
  panes: [],
  activeCodeSessionId: "open",
  openInSplit: (id, side) => opened.push([id, side]),
};

const server = await createServer({
  configFile: false,
  server: { middlewareMode: true },
  plugins: [{
    name: "pane-drag-test-dependencies",
    enforce: "pre",
    resolveId(id, importer) {
      if (importer?.endsWith("/paneDrag.ts") && ["./store", "./platform", "./shortcuts"].includes(id)) return `\0pane-drag-test:${id}`;
    },
    load(id) {
      if (id === "\0pane-drag-test:./store") return "export const useStore = { getState: () => globalThis.__paneDragTest }";
      if (id === "\0pane-drag-test:./platform") return "export const isRemoteApp = () => false";
      if (id === "\0pane-drag-test:./shortcuts") return "export const isMod = () => false";
    },
  }],
});

const REASON = "Archived. Click to restore and open.";
const body = document.body;
const turn = () => new Promise((r) => setTimeout(r, 5));

try {
  const { startBlockedSessionDrag, startSessionDrag, usePaneDrag } = await server.ssrLoadModule("/src/lib/paneDrag.ts");

  body.innerHTML = `<div id="row">Row <button id="pin">Pin</button></div><div data-pane-host><div data-pane="0">Transcript</div></div>`;
  const row = document.getElementById("row");
  const rect = { left: 200, right: 1400, top: 0, bottom: 800, width: 1200, height: 800 };
  for (const el of document.querySelectorAll("[data-pane-host], [data-pane]")) el.getBoundingClientRect = () => rect;
  let clicks = 0;
  row.addEventListener("click", () => clicks++);

  const press = (over = {}) => ({
    button: 0, shiftKey: false, ctrlKey: false, metaKey: false, altKey: false,
    pointerType: "mouse", pointerId: 1, clientX: 10, clientY: 10, target: row, currentTarget: row, ...over,
  });
  const fire = (type, x = 0, y = 0) => row.dispatchEvent(new win.PointerEvent(type, { bubbles: true, clientX: x, clientY: y }));
  const click = () => row.dispatchEvent(new win.MouseEvent("click", { bubbles: true, cancelable: true }));
  const selectionAllowed = () => row.dispatchEvent(new win.Event("selectstart", { bubbles: true, cancelable: true }));
  const drag = () => usePaneDrag.getState().drag;
  const assertClean = (when) => {
    assert.equal(drag(), null, `${when}: no label left`);
    assert.equal(body.classList.contains("drag-blocked"), false, `${when}: cursor restored`);
    assert.equal(body.style.cursor, "", `${when}: no cursor left`);
    assert.equal(body.style.userSelect, "", `${when}: text can be selected again`);
    assert.equal(selectionAllowed(), true, `${when}: selectstart is no longer stopped`);
  };
  const blocked = (over) => startBlockedSessionDrag(press(over), "old", REASON);

  // Below the threshold it is still a click.
  assertClean("before");
  blocked();
  fire("pointermove", 12, 11);
  assert.equal(drag(), null, "two pixels are not a drag");
  assert.equal(body.classList.contains("drag-blocked"), false, "no cursor change below the threshold");
  fire("pointerup", 12, 11);
  click();
  assert.equal(clicks, 1, "a plain click reaches the row");
  assertClean("after a click");

  // Past it: the reason, the cursor, no selection and no target over a pane that would take a live session.
  const ends = {
    release: () => fire("pointerup", 300, 300),
    pointercancel: () => fire("pointercancel"),
    Escape: () => body.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })),
  };
  for (const [name, end] of Object.entries(ends)) {
    blocked();
    fire("pointermove", 300, 300);
    assert.equal(drag().label, REASON, `${name}: says why`);
    assert.equal(drag().blocked, true);
    assert.equal(drag().target, null, `${name}: no drop target`);
    assert.equal(body.classList.contains("drag-blocked"), true, `${name}: not-allowed cursor`);
    assert.equal(body.style.userSelect, "none");
    assert.equal(selectionAllowed(), false, `${name}: selecting is stopped`);
    end();
    assertClean(name);
    // After Esc the button is still down: its release comes later.
    if (name === "Escape") fire("pointerup", 10, 10);
    if (name !== "pointercancel") click();
    assert.equal(clicks, 1, `${name}: the drag is not a click on the row`);
    await turn();
  }
  assert.deepEqual(opened, [], "a blocked drag opens nothing");
  click();
  assert.equal(clicks, 2, "the next click works");

  // Presses that are not a drag: touch (the list scrolls), other buttons, modifiers, the row's own buttons.
  for (const over of [{ pointerType: "touch" }, { button: 2 }, { shiftKey: true }, { target: document.getElementById("pin") }]) {
    blocked(over);
    fire("pointermove", 300, 300);
    assertClean(JSON.stringify(Object.keys(over)));
  }

  // The row's menu is a portal, so React sends its presses to the row too. They must not capture the pointer.
  const menu = document.createElement("div");
  body.appendChild(menu);
  let captured = 0;
  row.setPointerCapture = () => captured++;
  for (const start of [() => blocked({ target: menu }), () => startSessionDrag(press({ target: menu }), "live", "Live session")]) {
    start();
    assert.equal(captured, 0, "a press in the row's menu isn't captured");
    fire("pointermove", 300, 300);
    assertClean("press in the row's menu");
  }
  blocked();
  assert.equal(captured, 1, "a press on the row is");
  fire("pointerup", 10, 10);

  // The same gesture on a live row still finds the pane and opens there.
  startSessionDrag(press(), "live", "Live session");
  fire("pointermove", 300, 300);
  assert.equal(drag().label, "Live session");
  assert.equal(drag().target.badge, "Open in split view");
  assert.equal(body.style.cursor, "grabbing");
  assert.equal(body.classList.contains("drag-blocked"), false);
  fire("pointerup", 300, 300);
  assert.deepEqual(opened, [["live", "left"]]);
  assertClean("live drag");

  // The sidebar gives archived rows the blocked drag, and the cursor rule exists.
  const sidebar = readFileSync(new URL("../code/CodeSidebar.tsx", import.meta.url), "utf8");
  assert.match(sidebar, /s\.archivedAt == null\s*\? startSessionDrag\(e, s\.id, s\.title\)\s*: startBlockedSessionDrag\(e, s\.id, "Archived\. Click to restore and open\."\)/);
  const css = readFileSync(new URL("../index.css", import.meta.url), "utf8");
  assert.match(css, /\.drag-blocked \* \{\s*cursor: not-allowed !important;/);

  console.log("paneDrag selftest ok");
} finally {
  await server.close();
  await win.happyDOM.close();
}
