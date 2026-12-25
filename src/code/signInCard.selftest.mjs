/**
 * The sign-in card and its terminal, rendered for real (happy-dom, xterm) over a fake backend: a
 * login that succeeds restarts the agent once, whether or not its command exits.
 * Run: node src/code/signInCard.selftest.mjs
 */
import assert from "node:assert/strict";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { Window } from "happy-dom";
import { build } from "vite";

const here = dirname(fileURLToPath(import.meta.url));
const src = resolve(here, "..");

// What the components import from the app: no backend, no store, nothing on disk.
const fakes = {
  [resolve(src, "lib/ipc")]: `
    export const errorText = String;
    export const api = {
      termOpen: async (id, cwd, cols, rows, onEvent) => { globalThis.__t.opened++; globalThis.__t.emit = onEvent; },
      termWrite: async () => {}, termResize: async () => {},
      termClose: async () => { globalThis.__t.closed++; },
    };`,
  [resolve(src, "lib/store")]: `
    export const useStore = { getState: () => ({
      prefs: { terminalFontSize: 13, terminalLocalEcho: "off" }, panes: [], setToast() {},
      startAgent: (id) => globalThis.__t.started(id),
    }) };`,
  [resolve(src, "lib/clipboard")]: "export const copyText = async () => {}; export const browserCopy = copyText; export const pasteText = async () => '';",
  [resolve(src, "components/ItemMenu")]: "export const ContextMenu = () => null;",
};
const ENTRY = resolve(here, "signInCard.entry.js"); // virtual
const out = await build({
  configFile: false,
  logLevel: "error",
  root: resolve(src, ".."),
  mode: "development",
  define: { "process.env.NODE_ENV": '"development"' },
  plugins: [{
    name: "fakes",
    enforce: "pre",
    resolveId(id, from) {
      if (id === ENTRY) return id;
      if (id.endsWith(".css")) return "\0css";
      const path = id.startsWith(".") && from ? resolve(dirname(from), id) : id;
      return path in fakes ? `\0fake:${path}` : null;
    },
    load(id) {
      if (id === ENTRY) {
        return `export { act, createElement } from "react"; export { createRoot } from "react-dom/client";
          export { SignInCard } from ${JSON.stringify(resolve(src, "code/SignInCard.tsx"))};
          export { SIGNED_IN_GRACE_MS } from ${JSON.stringify(resolve(src, "code/signInSuccess.ts"))};`;
      }
      if (id === "\0css") return "";
      return id.startsWith("\0fake:") ? fakes[id.slice(6)] : null;
    },
  }],
  build: { write: false, minify: false, lib: { entry: ENTRY, formats: ["es"] } },
});
const code = (Array.isArray(out) ? out[0] : out).output[0].code;

const win = new Window({ url: "http://localhost/" });
for (const k of ["window", "document", "navigator", "HTMLElement", "Element", "Node", "HTMLIFrameElement", "getComputedStyle", "requestAnimationFrame", "cancelAnimationFrame", "MutationObserver"]) {
  Object.defineProperty(globalThis, k, { value: k === "window" ? win : typeof win[k] === "function" && k.match(/^[a-z]/) ? win[k].bind(win) : win[k], configurable: true, writable: true });
}
globalThis.ResizeObserver = class { observe() {} disconnect() {} };
win.HTMLCanvasElement.prototype.getContext = () => null;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

// The card's own timer, run by hand. Every other timer (xterm, React) stays real.
const timers = new Map();
let nextTimer = 1;
const realSet = win.setTimeout.bind(win);
const realClear = win.clearTimeout.bind(win);

const { act, createElement, createRoot, SignInCard, SIGNED_IN_GRACE_MS } =
  await import(`data:text/javascript;base64,${Buffer.from(code).toString("base64")}`);

win.setTimeout = (f, ms, ...a) => {
  if (ms !== SIGNED_IN_GRACE_MS) return realSet(f, ms, ...a);
  timers.set(nextTimer, f);
  return `grace-${nextTimer++}`;
};
win.clearTimeout = (id) => {
  if (typeof id === "string" && id.startsWith("grace-")) timers.delete(Number(id.slice(6)));
  else realClear(id);
};
const runGrace = () => act(async () => {
  for (const [id, f] of [...timers]) {
    timers.delete(id);
    f();
  }
});

const METHOD = { id: "claude-login", name: "Log in with Claude", description: null, apiKey: false, terminal: true };
const settle = () => act(async () => { await new Promise((r) => setTimeout(r, 30)); });

/** The card with its login terminal open. Like the app, starting the agent takes the card away. */
async function openCard({ agent = "claude-code", keep = false } = {}) {
  const el = win.document.createElement("div");
  win.document.body.appendChild(el);
  const root = createRoot(el);
  const t = { opened: 0, closed: 0, starts: [], emit: null };
  t.started = (id) => {
    t.starts.push(id);
    if (!keep) root.render(null);
  };
  globalThis.__t = t;
  const click = async (label) => {
    const b = [...el.querySelectorAll("button")].find((x) => x.textContent === label);
    assert.ok(b, `button ${label}`);
    await act(async () => b.click());
  };
  await act(async () => root.render(createElement(SignInCard, {
    sessionId: "s1", agent, cwd: "/tmp", message: "sign in", methods: [METHOD], again: true,
  })));
  await click(METHOD.name);
  await settle();
  assert.equal(t.opened, 1, "the login terminal opened");
  return {
    t, el, click,
    print: async (text) => {
      await act(async () => t.emit({ type: "data", data: Buffer.from(text).toString("base64") }));
      await settle();
    },
    exit: (c) => act(async () => t.emit({ type: "exit", code: c })),
    unmount: () => act(async () => root.unmount()),
  };
}

// The TUI's line: coloured, the spaces drawn as cursor moves, split across two writes.
const TUI = ["\r\n  \x1b[32mLogin\x1b[1Csucc", "essful.\x1b[1CPress \x1b[1mEnter\x1b[22m to continue…\x1b[39m\r\n"];
const LINE = "Login successful.\r\n";

{
  const c = await openCard();
  await c.print(TUI[0]);
  assert.equal(timers.size, 0, "half a line is no success");
  await c.print(TUI[1]);
  assert.deepEqual([timers.size, c.t.starts.length], [1, 0], "a moment for the command to exit");
  await c.print("more output");
  assert.equal(timers.size, 1, "one timer, however much is printed");
  await runGrace();
  assert.deepEqual(c.t.starts, ["s1"], "success without an exit restarts the agent once");
  assert.equal(c.el.textContent, "", "the card is gone");
  assert.equal(c.t.closed, 1, "and its terminal closed");
}
{
  const c = await openCard({ keep: true });
  await c.print(LINE);
  await c.exit(0);
  assert.equal(timers.size, 0, "the exit ends the wait");
  await runGrace();
  assert.equal(c.t.starts.length, 1, "line then exit: one restart");
  await c.print(LINE);
  assert.equal(timers.size, 0, "output after the end is ignored");
  await c.unmount();
}
{
  const c = await openCard({ keep: true });
  await c.print(LINE);
  await runGrace();
  await c.exit(0);
  assert.equal(c.t.starts.length, 1, "wait over, then a late exit: one restart");
  await c.unmount();
}
{
  const c = await openCard();
  await c.exit(0);
  assert.equal(c.t.starts.length, 1, "an exit alone still works");
}
{
  const c = await openCard();
  await c.print("Login failed: Login successful was not reported\r\n❯ Login successful\r\nLogin interrupted\r\n");
  assert.equal(timers.size, 0, "a failed or cancelled login is no success");
  await c.exit(1);
  assert.equal(c.t.starts.length, 0);
  assert.match(c.el.textContent, /exited with code 1/);
  await c.click("Back");
  await c.click(METHOD.name);
  await settle();
  await c.print(LINE);
  await runGrace();
  assert.equal(c.t.starts.length, 1, "a try after a failed one works");
}
{
  const c = await openCard();
  await c.print(LINE);
  await c.exit(1);
  await runGrace();
  assert.equal(c.t.starts.length, 0, "a failing exit wins over the line");
  await c.unmount();
}
for (const leave of ["Back", "unmount"]) {
  const c = await openCard();
  await c.print(LINE);
  assert.equal(timers.size, 1);
  await (leave === "Back" ? c.click("Back") : c.unmount());
  assert.equal(timers.size, 0, `${leave} clears the timer`);
  assert.deepEqual([c.t.starts.length, c.t.closed], [0, 1], `${leave} restarts nothing`);
  if (leave === "Back") {
    await c.click(METHOD.name);
    await settle();
    await c.print(LINE);
    await runGrace();
    assert.equal(c.t.starts.length, 1, "a second try works");
  }
}
{
  const c = await openCard({ agent: "opencode" });
  await c.print(LINE);
  assert.equal(timers.size, 0, "another agent's login ends only with its exit");
  await c.exit(0);
  assert.equal(c.t.starts.length, 1);
}

console.log("signInCard.selftest: ok");
// The DOM and the bundler keep handles open; every check above has run.
process.exit(0);
