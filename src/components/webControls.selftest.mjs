/**
 * What a browser tab gets instead of native windows and the clipboard (pb-20261212-26).
 * Run: node src/components/webControls.selftest.mjs
 */
import assert from "node:assert/strict";
import { Window } from "happy-dom";
import { createServer } from "vite";

const win = new Window({ url: "http://10.147.17.2:4420/" });
const set = (k, value) => Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
for (const k of ["document", "localStorage", "navigator", "location", "HTMLElement", "HTMLIFrameElement", "Node", "CustomEvent"]) set(k, win[k]);
set("window", win);
set("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
set("IS_REACT_ACT_ENVIRONMENT", true);
const invoked = [];
win.__TAURI_INTERNALS__ = { invoke: async (cmd) => void invoked.push(cmd), transformCallback: () => 1 };
const clipboard = (value) => Object.defineProperty(win.navigator, "clipboard", { value, configurable: true });

const server = await createServer({
  configFile: false,
  server: { middlewareMode: true },
  logLevel: "error",
  oxc: { jsx: { runtime: "automatic" } },
});
try {
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { useStore } = await server.ssrLoadModule("/src/lib/store.ts");
  const { api } = await server.ssrLoadModule("/src/lib/ipc.ts");
  const { copyText } = await server.ssrLoadModule("/src/components/CopyButton.tsx");
  const { copyText: copyTerminalText } = await server.ssrLoadModule("/src/lib/clipboard.ts");
  const { ManualCopyDialog } = await server.ssrLoadModule("/src/components/ManualCopyDialog.tsx");
  const { ShortcutsDialog } = await server.ssrLoadModule("/src/components/ShortcutsDialog.tsx");
  const host = win.document.body.appendChild(win.document.createElement("div"));
  await act(async () => createRoot(host).render([createElement(ManualCopyDialog, { key: "c" }), createElement(ShortcutsDialog, { key: "s" })]));
  const shortcuts = async () => {
    await act(async () => useStore.getState().setShortcutsOpen(true));
    const text = host.textContent;
    await act(async () => useStore.getState().setShortcutsOpen(false));
    return text;
  };

  // The desktop app: New window is there.
  await api.newWindow();
  assert.deepEqual(invoked.splice(0), ["new_window"]);
  assert.match(await shortcuts(), /New window/);

  win.__PATCHBAY_WEB__ = true;
  await api.newWindow();
  assert.deepEqual(invoked, [], "a browser never asks for a native window");
  const web = await shortcuts();
  assert.doesNotMatch(web, /New window/);
  assert.match(web, /Search everything/);

  // Plain HTTP has no clipboard at all; elsewhere the browser may refuse it. Both offer the text.
  const denied = { writeText: async () => { throw new Error("denied"); } };
  for (const [name, value] of [["absent", undefined], ["denied", denied]]) {
    clipboard(value);
    let ok;
    await act(async () => { ok = await copyText("line one\nline two"); });
    assert.equal(ok, false, name);
    const box = host.querySelector('textarea[aria-label="Text to copy"]');
    assert.equal(box?.value, "line one\nline two", `${name}: the text is offered`);
    assert.equal(win.document.activeElement, box);
    assert.deepEqual([box.selectionStart, box.selectionEnd], [0, box.value.length], `${name}: and selected`);
    await act(async () => win.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })));
    assert.equal(host.querySelector("textarea"), null, "Escape closes it");
  }

  // Without a clipboard the older copy command still works from a tap, plain HTTP included.
  const button = host.appendChild(win.document.createElement("button"));
  button.focus();
  let copied;
  win.document.execCommand = (cmd) => {
    const el = win.document.activeElement;
    copied = [cmd, el.value?.slice(el.selectionStart, el.selectionEnd)];
    return true;
  };
  for (const [name, value] of [["absent", undefined], ["denied", denied]]) {
    clipboard(value);
    copied = null;
    assert.equal(await copyText("by tap\nline two"), true, name);
    assert.deepEqual(copied, ["copy", "by tap\nline two"], name);
    assert.equal(useStore.getState().manualCopy, null, `${name}: no dialog`);
    assert.equal(win.document.querySelector("textarea"), null, `${name}: nothing left behind`);
    assert.equal(win.document.activeElement, button, `${name}: focus is back`);
  }
  copied = null;
  clipboard(undefined);
  await copyTerminalText("from the terminal");
  assert.deepEqual(copied, ["copy", "from the terminal"]);
  win.document.execCommand = () => false;
  await assert.rejects(copyTerminalText("refused"), "a refused copy is reported");

  let wrote;
  clipboard({ writeText: async (t) => { wrote = t; } });
  assert.equal(await copyText("fine"), true);
  assert.equal(wrote, "fine");
  assert.equal(useStore.getState().manualCopy, null, "no dialog when the copy worked");

  // The phone app has no dialog: it keeps saying so in a toast.
  win.__PATCHBAY_WEB__ = false;
  win.__PATCHBAY_REMOTE__ = true;
  clipboard(denied);
  await copyText("x");
  assert.equal(useStore.getState().manualCopy, null);
  assert.match(useStore.getState().toast, /Could not copy/);

  console.log("webControls selftest ok");
} finally {
  await server.close();
}
process.exit(0);
