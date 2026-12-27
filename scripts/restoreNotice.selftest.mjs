/**
 * A session with old turns, whose agent starts a new session of its own and says that the saved
 * model could not be used (pb-20261226-05), keeps the old turns after the next turn is saved.
 * The start's events go through the real store in the order `acp.rs` sends them: a notice before
 * `sessionReady` is taken for a replay, and the old turns are dropped.
 * Run: node scripts/restoreNotice.selftest.mjs
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const src = resolve(root, "src");

// The order in the code that starts an agent. The Rust tests check it on a running fake agent.
const acp = readFileSync(resolve(root, "src-tauri/src/code/acp.rs"), "utf8");
const only = (text) => {
  const at = acp.indexOf(text);
  assert(at >= 0 && acp.indexOf(text, at + 1) < 0, `acp.rs has one "${text}"`);
  return at;
};
const notice = { type: "notice", message: "This session could not use the saved model gone-1. It uses composer-2.5." };
const start = [
  [only("CodeEvent::SessionReady {\n            acp_session_id: session_id.clone(),"), { type: "sessionReady", acpSessionId: "new", loaded: false }],
  [only("model_not_restored(&cfg.models"), notice],
].sort(([a], [b]) => a - b).map(([, event]) => event);

const saves = [];
globalThis.__restoreTest = {
  getCodeTranscript: async () => null,
  saveCodeTranscript: async (_id, json) => void saves.push(JSON.parse(json)),
};

// The real store. Only the two transcript calls are replaced.
const FAKE = "\0restore-test:ipc";
const ipc = JSON.stringify(resolve(src, "lib/ipc.ts"));
const server = await createServer({
  root,
  configFile: false,
  logLevel: "error",
  server: { middlewareMode: true, ws: false },
  plugins: [{
    name: "restore-test-backend",
    enforce: "pre",
    resolveId(id, from) {
      if (from === FAKE) return null;
      const path = id.startsWith(".") && from ? resolve(dirname(from), id) : id;
      return path === resolve(src, "lib/ipc") ? FAKE : null;
    },
    load(id) {
      if (id !== FAKE) return null;
      return `import * as real from ${ipc}; export * from ${ipc};
        export const api = { ...real.api, ...globalThis.__restoreTest };`;
    },
  }],
});

try {
  const { useStore, emptyCode } = await server.ssrLoadModule("/src/lib/store.ts");
  const old = [{ kind: "user", text: "old question" }, { kind: "agent", text: "old answer" }];
  useStore.setState((st) => ({ prefs: { ...st.prefs, notifications: false } }));
  useStore.setState({ code: { s: { ...emptyCode(), history: { entries: old, toolCalls: {} } } } });
  useStore.getState().applyCodeEvents("s", start);
  useStore.getState().applyCodeEvents("s", [
    { type: "update", update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "new answer" } } },
    { type: "promptDone", stopReason: "end_turn" },
  ]);
  await new Promise((done) => setTimeout(done));

  assert.equal(saves.length, 1, "the turn was saved");
  assert.deepEqual(saves[0].earlier?.entries, old, "the old turns are still in the saved conversation");
  const text = JSON.stringify(saves[0].entries);
  assert(text.includes(notice.message) && text.includes("new answer"), `and so are the notice and the new turn: ${text}`);
  console.log("restoreNotice selftest ok");
} finally {
  await server.close();
}
process.exit(0);
