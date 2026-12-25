/**
 * Mod+Shift+N opens a new window only in the desktop app: a browser tab and the phone app keep the key.
 * The app's own key listener (src/App.tsx), mounted for real on a real DOM (happy-dom), in each kind of
 * app. Run: node src/appShortcuts.selftest.mjs
 */
import assert from "node:assert/strict";
import { Window } from "happy-dom";
import { createServer } from "vite";

const win = new Window({ url: "http://localhost/" });
const set = (k, value) => Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
for (const k of ["document", "localStorage", "navigator", "location", "HTMLElement", "Node"]) set(k, win[k]);
set("window", win);
set("requestAnimationFrame", win.requestAnimationFrame.bind(win));
set("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
set("IS_REACT_ACT_ENVIRONMENT", true);
// What the app asks its backend for.
const invoked = [];
win.__TAURI_INTERNALS__ = { invoke: async (cmd) => void invoked.push(cmd), transformCallback: () => 1 };

const server = await createServer({
  configFile: false,
  server: { middlewareMode: true },
  logLevel: "error",
  oxc: { jsx: { runtime: "automatic" } },
  plugins: [{
    name: "app-shortcuts-test",
    enforce: "pre",
    // The terminal is a CommonJS package, which this loader can't import by name; no terminal is shown here.
    resolveId(id) {
      if (/(^|\/)terminal\/TerminalPane$/.test(id)) return "\0app-shortcuts-test:TerminalPane";
    },
    load(id) {
      if (id === "\0app-shortcuts-test:TerminalPane") return "export const TerminalPane = () => null;";
    },
    // The key listener's hook is for App alone; this is its one other caller.
    transform(code, id) {
      if (id.endsWith("/src/App.tsx")) return { code: `${code}\nexport { useGlobalShortcuts };\n`, map: null };
    },
  }],
});
try {
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { useGlobalShortcuts } = await server.ssrLoadModule("/src/App.tsx");
  const { useStore } = await server.ssrLoadModule("/src/lib/store.ts");
  const { api } = await server.ssrLoadModule("/src/lib/ipc.ts");
  const { isMac } = await server.ssrLoadModule("/src/lib/shortcuts.ts");
  function Shortcuts() {
    useGlobalShortcuts();
    return null;
  }
  await act(async () => createRoot(win.document.body.appendChild(win.document.createElement("div"))).render(createElement(Shortcuts)));

  // How many times the app asked for a new window, through `api.newWindow` as App calls it.
  let asked = 0;
  const newWindow = api.newWindow;
  api.newWindow = (...args) => {
    asked++;
    return newWindow(...args);
  };
  /** Press Mod+N (with Shift unless told otherwise). Returns whether the app took the key. */
  const press = (shift = true) => {
    const event = new win.KeyboardEvent("keydown", {
      key: shift ? "N" : "n",
      code: "KeyN",
      shiftKey: shift,
      [isMac ? "metaKey" : "ctrlKey"]: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => win.dispatchEvent(event));
    return event.defaultPrevented;
  };
  /** `taken`, and what the app asked for since the last look. */
  const outcome = (shift) => {
    asked = 0;
    invoked.length = 0;
    return [press(shift), asked, [...invoked]];
  };

  // The desktop app opens a window.
  assert.deepEqual(outcome(true), [true, 1, ["new_window"]], "desktop: Mod+Shift+N opens a new window");

  // A browser keeps the key for itself.
  win.__PATCHBAY_WEB__ = true;
  assert.deepEqual(outcome(true), [false, 0, []], "browser: Mod+Shift+N opens no window and is left to the browser");
  // It is the same listener hearing the browser's keys: without Shift it still starts a new chat.
  act(() => useStore.setState({ activeConversationId: "c1" }));
  assert.deepEqual([outcome(false), useStore.getState().activeConversationId], [[true, 0, []], null], "browser: Mod+N is still a new chat");

  // So does the phone app.
  win.__PATCHBAY_WEB__ = false;
  win.__PATCHBAY_REMOTE__ = true;
  assert.deepEqual(outcome(true), [false, 0, []], "phone app: Mod+Shift+N opens no window");

  // Back as the desktop app, it opens one again.
  win.__PATCHBAY_REMOTE__ = false;
  assert.deepEqual(outcome(true), [true, 1, ["new_window"]], "desktop again: Mod+Shift+N opens a new window");

  console.log("appShortcuts selftest ok");
} finally {
  await server.close();
}
process.exit(0);
