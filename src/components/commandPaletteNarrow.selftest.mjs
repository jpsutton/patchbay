/**
 * In a browser window under 500 px wide the sidebar covers what it opens, so it hides once something is
 * opened. The command palette does that too for whatever it opens (pb-20261225-60), while "Filter the
 * sidebar" and "Show or hide the sidebar" can still show it, and in a wide window nothing changes.
 * The real palette and store, rendered on a real DOM (happy-dom), in a browser window as wide as the
 * test says.
 * Run: node src/components/commandPaletteNarrow.selftest.mjs
 */
import assert from "node:assert/strict";
import { Window } from "happy-dom";
import { createServer } from "vite";

const win = new Window({ url: "http://localhost/" });
const set = (k, value) => Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
for (const k of ["document", "localStorage", "navigator", "location", "HTMLElement", "Node", "CustomEvent"]) set(k, win[k]);
set("window", win);
set("requestAnimationFrame", win.requestAnimationFrame.bind(win));
set("IS_REACT_ACT_ENVIRONMENT", true);
// A browser tab, with a backend that answers nothing.
win.__PATCHBAY_WEB__ = true;
win.__TAURI_INTERNALS__ = { invoke: async () => {}, transformCallback: () => 1 };

const server = await createServer({
  configFile: false,
  server: { middlewareMode: true },
  logLevel: "error",
  oxc: { jsx: { runtime: "automatic" } },
});
try {
  const { act, createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { NARROW_WEB } = await server.ssrLoadModule("/src/lib/platform.ts");
  // How wide the browser window is. Only the narrow-window query is ever answered "yes".
  let narrow = true;
  set("matchMedia", (query) => ({ matches: narrow && query === NARROW_WEB, addEventListener() {}, removeEventListener() {} }));
  const { useStore } = await server.ssrLoadModule("/src/lib/store.ts");
  const { api } = await server.ssrLoadModule("/src/lib/ipc.ts");
  const { CommandPalette } = await server.ssrLoadModule("/src/components/CommandPalette.tsx");

  const NOW = Date.now();
  const SESSION = "00000000-0000-4000-8000-000000000001";
  // What a search for "needle" finds: a message in the open chat, and the open Code session's transcript.
  api.searchMessages = async (q) =>
    q === "needle" ? [{ conversationId: "c1", conversationTitle: "Alpha chat", messageId: "m1", role: "user", snippet: "a \u0001needle\u0002 here", createdAt: NOW }] : [];
  api.searchCodeSessions = async (q) => ({
    hits: q === "needle" ? [{ sessionId: SESSION, title: "Gamma session", cwd: "/work/gamma", snippet: "a \u0001needle\u0002 here", updatedAt: NOW }] : [],
    pending: 0,
  });

  /** The sidebar shown, over the chat `chat` (null: a new chat) and the Code session `SESSION`. */
  const shown = (chat = "c1") =>
    act(async () =>
      useStore.setState({
        conversations: [{ id: "c1", title: "Alpha chat", updatedAt: NOW }],
        codeSessions: [{ id: SESSION, title: "Gamma session", cwd: "/work/gamma", updatedAt: NOW }],
        activeConversationId: chat,
        activeCodeSessionId: SESSION,
        panes: [],
        sidebarCollapsed: false,
      }),
    );
  const collapsed = () => useStore.getState().sidebarCollapsed;
  const hide = () => act(async () => useStore.setState({ sidebarCollapsed: true }));
  const host = win.document.body.appendChild(win.document.createElement("div"));
  await act(async () => createRoot(host).render(createElement(CommandPalette)));
  const open = () => act(async () => useStore.setState({ paletteOpen: true }));
  const search = () => host.querySelector('input[aria-label="Search"]');
  /** Every option with its label. */
  const listed = () => [...host.querySelectorAll('[role="option"]')].map((b) => [b.firstElementChild.firstElementChild.textContent, b]);
  const choose = async (label) => {
    const hit = listed().find(([text]) => text === label)?.[1];
    assert.ok(hit, `the palette lists "${label}"`);
    await act(async () => hit.click());
  };
  const enter = () =>
    act(async () => search().dispatchEvent(new win.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true })));
  /** Type a search, and wait until the palette lists `label` from what the backend answered. */
  const lookFor = async (value, label) => {
    await act(async () => {
      Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value").set.call(search(), value);
      search().dispatchEvent(new win.Event("input", { bubbles: true }));
    });
    for (let i = 0; i < 500 && !listed().some(([text]) => text === label); i++) {
      await act(async () => { await new Promise((r) => setTimeout(r, 10)); });
    }
    assert.ok(listed().some(([text]) => text === label), `searching "${value}" lists "${label}"`);
  };

  // A narrow window: whatever the palette opens hides the sidebar, although it is all open already.
  await shown(null);
  await open();
  await choose("New chat");
  assert.equal(collapsed(), true, "narrow: \"New chat\" hides the sidebar while a new chat is already showing");

  await shown();
  await open();
  await lookFor("Alpha", "Alpha chat");
  await enter();
  assert.equal(collapsed(), true, "narrow: the open chat, taken with Enter, hides the sidebar");

  await shown();
  await open();
  await choose("Gamma session");
  assert.equal(collapsed(), true, "narrow: the open Code session hides the sidebar");

  await shown();
  await open();
  await lookFor("needle", "Alpha chat");
  await choose("Alpha chat");
  assert.deepEqual(
    [useStore.getState().pendingJump, collapsed()],
    [{ conversationId: "c1", messageId: "m1" }, true],
    "narrow: a message hides the sidebar",
  );

  await shown();
  await open();
  await lookFor("needle", "Gamma session");
  await choose("Gamma session");
  assert.deepEqual(
    [useStore.getState().pendingFind?.sessionId, collapsed()],
    [SESSION, true],
    "narrow: a hit in a Code transcript hides the sidebar",
  );

  // The two that show the sidebar still can, and the toggle still hides.
  await hide();
  await open();
  await choose("Filter the sidebar");
  assert.equal(collapsed(), false, "narrow: \"Filter the sidebar\" shows the sidebar");

  await hide();
  await open();
  await choose("Show or hide the sidebar");
  assert.equal(collapsed(), false, "narrow: \"Show or hide the sidebar\" shows a hidden sidebar");

  await open();
  await choose("Show or hide the sidebar");
  assert.equal(collapsed(), true, "narrow: \"Show or hide the sidebar\" hides a shown sidebar");

  // A wide window: the sidebar stays where the user put it.
  narrow = false;
  await shown();
  await open();
  await choose("Alpha chat");
  assert.equal(collapsed(), false, "wide: choosing the open chat leaves the sidebar shown");

  await shown(null);
  await open();
  await choose("New chat");
  assert.equal(collapsed(), false, "wide: \"New chat\" leaves the sidebar shown");

  await hide();
  await open();
  await choose("Filter the sidebar");
  assert.equal(collapsed(), false, "wide: \"Filter the sidebar\" shows the sidebar");

  console.log("commandPaletteNarrow selftest ok");
} finally {
  await server.close();
}
process.exit(0);
