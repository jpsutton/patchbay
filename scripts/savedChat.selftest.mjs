// Exercise the real store with a made-up transcript and an in-process IPC stub.
import assert from "node:assert/strict";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const src = resolve(root, "src");
const old = [{ kind: "user", text: "old question" }, { kind: "agent", text: "old answer" }];
let stored, attachAnswer, saves, readTranscript;
globalThis.__savedChatTestApi = {
  getCodeTranscript: async () => readTranscript(),
  saveCodeTranscript: async (_id, json) => { stored = json; saves++; },
  codeAttach: async () => attachAnswer,
  codeStart: async () => {},
  codeUsage: async () => null,
};
const FAKE = "\0saved-chat:ipc";
const ipc = JSON.stringify(resolve(src, "lib/ipc.ts"));
const server = await createServer({
  root, configFile: false, logLevel: "error",
  optimizeDeps: { noDiscovery: true, include: [] },
  server: { middlewareMode: true, ws: false },
  plugins: [{
    name: "saved-chat-backend", enforce: "pre",
    resolveId(id, from) {
      if (from === FAKE) return null;
      const path = id.startsWith(".") && from ? resolve(dirname(from), id) : id;
      return path === resolve(src, "lib/ipc") ? FAKE : null;
    },
    load(id) {
      if (id !== FAKE) return null;
      return `import * as real from ${ipc}; export * from ${ipc}; export const api = { ...real.api, ...globalThis.__savedChatTestApi };`;
    },
  }],
});
const settle = () => new Promise((resolve) => setImmediate(resolve));
const restarting = { type: "restarting" };
const notice = { type: "notice", message: "Couldn't resume the agent's previous session." };
const mcpNotice = { type: "notice", message: "Skipped an MCP server." };
const ready = (loaded) => ({ type: "sessionReady", acpSessionId: "agent-session", loaded });
const user = (text) => ({ type: "userPrompt", promptId: "prompt-" + text, origin: "test", text });
const update = (sessionUpdate, text) => ({ type: "update", update: { sessionUpdate, content: { type: "text", text } } });
const chunk = (text) => update("agent_message_chunk", text);
const replay = [update("user_message_chunk", old[0].text), chunk(old[1].text)];
const done = { type: "promptDone", stopReason: "end_turn" };
const turn = [user("new question"), chunk("new answer"), done];
const secondTurn = [user("second question"), chunk("second answer"), done];
const texts = (entries) => entries.filter(({ kind }) => kind === "user" || kind === "agent").map(({ text }) => text);
const oldTexts = texts(old);
const newTexts = ["new question", "new answer"];
const secondTexts = ["second question", "second answer"];
const finishPoint = { s: "test-stream", n: 10 };

let reset, view, live;
const failed = [];
let cases = 0;
async function run(name, steps, options = {}) {
  cases++;
  stored = options.empty ? null : JSON.stringify({ entries: old, toolCalls: {} });
  const initial = stored;
  readTranscript = () => stored;
  saves = 0;
  reset();
  attachAnswer = { running: false, busy: false, events: [] };
  try {
    await steps();
    await settle();
    const parts = view();
    const saved = stored ? JSON.parse(stored) : {};
    const expected = options.empty ? [] : oldTexts;
    assert.deepEqual(texts([...(parts.earlier?.entries ?? []), ...(parts.history?.entries ?? []), ...parts.entries]),
      [...(options.emptyView ? [] : expected), ...(options.view ?? newTexts)], "turns in the view");
    assert.deepEqual(texts([...(saved.earlier?.entries ?? []), ...(saved.entries ?? [])]),
      [...expected, ...(options.saved ?? newTexts)], "turns in storage");
    if (options.unchanged) {
      assert.equal(stored, initial);
      assert.equal(saves, 0);
    }
    console.log(`PASS ${name}`);
  } catch (error) {
    failed.push(name);
    console.error(`FAIL ${name}: ${error.message}`);
  }
}

function assertPlacement(loaded, note) {
  const { earlier, history, entries } = view();
  assert.equal(history, null);
  assert.deepEqual(texts(earlier?.entries ?? []), loaded ? [] : oldTexts);
  assert.deepEqual(entries.slice(0, loaded ? 3 : 1).map(({ text }) => text),
    [...(loaded ? oldTexts : []), note.message]);
}

try {
  const { useStore } = await server.ssrLoadModule("/src/lib/store.ts");
  useStore.setState((st) => ({ prefs: { ...st.prefs, notifications: false } }));
  const st = () => useStore.getState();
  reset = () => useStore.setState({ code: {} });
  view = () => st().code.s;
  live = (...events) => st().applyCodeEvents("s", events);
  const open = () => st().attachAgent("s");
  const start = () => st().startAgent("s");

  for (const [name, opened, button, loaded, note] of [
    ["1 open, failed resume with notice", true, false, false, notice],
    ["2 Start/Restart, failed resume with notice", true, true, false, notice],
    ["3 unopened, failed resume with notice", false, false, false, notice],
    ["4 open, resumed with MCP notice and no replay", true, false, true, mcpNotice],
    ["5 unopened, resumed without replay", false, false, true],
    ["6 unopened, fresh session without notice", false, false, false],
  ]) {
    await run(name, async () => {
      if (opened) await open();
      if (button) await start();
      live(restarting, ...(note ? [note] : []), ready(loaded), ...turn);
      await settle();
      if (note) assertPlacement(loaded, note);
    });
  }

  for (const opened of [true, false]) {
    for (const twice of [false, true]) {
      await run(`replay, ${opened ? "open" : "unopened"}, ${twice ? "two turns" : "one turn"}`, async () => {
        if (opened) await open();
        live(restarting, ...replay, ready(true), ...turn);
        if (twice) live(...secondTurn);
      }, twice ? { view: [...newTexts, ...secondTexts], saved: [...newTexts, ...secondTexts] } : {});
    }
  }
  for (const loaded of [true, false]) {
    await run(`open idle without notice, loaded=${loaded}`, async () => {
      await open();
      live(restarting, ready(loaded), ...turn);
    });
  }
  for (const busy of [true, false]) {
    await run(`opened ${busy ? "during" : "after"} the turn`, async () => {
      attachAnswer = {
        running: true, busy,
        events: [ready(false), restarting, notice, { ...turn[0], replay: true }, ...(busy ? [] : turn.slice(1))],
      };
      await open();
      if (busy) live(...turn.slice(1));
    });
  }
  await run("turn still running", async () => {
    await open();
    live(restarting, notice, ready(false), ...turn.slice(0, -1));
  }, { saved: [], unchanged: true });
  await run("window reloaded before the next prompt", async () => {
    await open();
    await start();
    live(restarting, notice, ready(false));
    await settle();
    reset();
    attachAnswer = { running: true, busy: false, events: [ready(false), restarting, notice] };
    await open();
    live(...turn);
  });

  await run("load pending at promptDone", async () => {
    const load = Promise.withResolvers();
    const original = stored;
    readTranscript = () => load.promise;
    live(restarting, ready(true), ...turn.slice(0, -1));
    st().applyCodeEvents("s", [done], [finishPoint]);
    assert.equal(stored, original, "save must wait for the load");
    assert.equal(saves, 0);
    load.resolve(original);
    await settle();
    assert.equal(saves, 1);
    assert.deepEqual(JSON.parse(stored).through, finishPoint);
  });
  for (const unreadable of [false, true]) {
    await run(unreadable ? "unreadable transcript" : "transcript load rejected", async () => {
      readTranscript = () => unreadable ? "{" : Promise.reject(new Error("read failed"));
      live(restarting, ready(false), ...turn);
      await settle();
      assert.equal(view().placeholder, true);
    }, { saved: [], unchanged: true, emptyView: true });
  }
  await run("opened while fallback load is pending", async () => {
    const load = Promise.withResolvers();
    readTranscript = () => load.promise;
    live(restarting, ready(true));
    const opening = Promise.withResolvers();
    readTranscript = () => opening.promise;
    const opened = open();
    // The stale read settles before the attach has received its own transcript.
    load.resolve(JSON.stringify({ entries: [{ kind: "user", text: "stale read" }] }));
    await settle();
    assert.deepEqual(view().entries, []);
    assert.equal(saves, 0);
    opening.resolve(stored);
    await opened;
    live(restarting, ready(true), ...turn);
  });
  await run("restarted again while fallback load is pending", async () => {
    const load = Promise.withResolvers();
    readTranscript = () => load.promise;
    live(restarting, ready(true));
    live(restarting);
    load.resolve(JSON.stringify({ entries: [{ kind: "user", text: "stale read" }] }));
    await settle();
    assert.equal(view().placeholder, true);
    assert.deepEqual(texts(view().entries), []);
    readTranscript = () => stored;
    live(ready(true), ...turn);
  });
  await run("Start/Restart before the window has opened the session", async () => {
    await start();
    live(restarting, notice, ready(false), ...turn);
    await settle();
    assertPlacement(false, notice);
  });
  const exited = { type: "status", state: "exited", message: null };
  const failedStart = [notice, { type: "error", message: "The agent did not start." }, exited];
  // As the composer does it: the sending window shows the message before the agent starts.
  const type = () => st().pushCodeEntry("s", { kind: "user", text: "new question", attachments: [], promptId: turn[0].promptId });
  for (const [name, first] of [
    ["failed start", failedStart],
    ["agent that ended partway through its replay", [replay[0], exited]],
  ]) {
    for (const typed of [false, true]) {
      await run(`${name}, then ${typed ? "a message" : "Restart"}`, async () => {
        await open();
        await start();
        live(restarting, ...first);
        if (typed) type();
        else await start();
        live(restarting, notice, ready(false), ...turn);
      });
    }
  }
  for (const loaded of [true, false]) {
    for (const note of [[notice], []]) {
      await run(`message to a stopped session, loaded=${loaded}, ${note.length ? "with" : "without"} a notice`, async () => {
        await open();
        type();
        live(restarting, ...note, ready(loaded), ...turn);
      });
    }
  }
  await run("message to a stopped session that replays", async () => {
    await open();
    type();
    live(restarting, ...replay, ready(true), ...turn);
  });
  await run("no stored transcript", async () => {
    live(restarting, ready(false), ...turn);
    await settle();
    assert.equal(view().placeholder, false);
    assert.equal(saves, 1);
  }, { empty: true });
} finally {
  await server.close();
}
console.log(`savedChat.selftest: ${failed.length ? "FAIL " + failed.join("; ") : `ok (${cases} cases)`}`);
process.exitCode = failed.length ? 1 : 0;
