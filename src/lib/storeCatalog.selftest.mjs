/**
 * `refreshCatalog` on the real store, with the backend's three answers held and released in a chosen
 * order: an older answer that lands after a newer one was applied changes nothing, and one that lands
 * first is applied.
 * Run: node src/lib/storeCatalog.selftest.mjs
 */
import assert from "node:assert/strict";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const here = dirname(fileURLToPath(import.meta.url));
const src = resolve(here, "..");

// Every answer waits in its inbox until the test releases it. A catalog read takes the first answers
// still waiting, so the reads get them in the order the reads began.
const inbox = { listProviders: [], listModels: [], getSetting: [] };
const held = (method) => () => new Promise((answer, reject) => inbox[method].push({ answer, reject }));
globalThis.__catalogTest = Object.fromEntries(Object.keys(inbox).map((m) => [m, held(m)]));

// The real store, importing the real ipc module. Only `api` is replaced: by one that answers these
// three calls from the inboxes and passes every other call on.
const FAKE = "\0catalog-test:ipc";
const ipc = JSON.stringify(resolve(src, "lib/ipc.ts"));
const server = await createServer({
  configFile: false,
  logLevel: "error",
  server: { middlewareMode: true, ws: false },
  plugins: [{
    name: "catalog-test-backend",
    enforce: "pre",
    resolveId(id, from) {
      if (from === FAKE) return null;
      const path = id.startsWith(".") && from ? resolve(dirname(from), id) : id;
      return path === resolve(src, "lib/ipc") ? FAKE : null;
    },
    load(id) {
      if (id !== FAKE) return null;
      return `import * as real from ${ipc}; export * from ${ipc};
        export const api = { ...real.api, ...globalThis.__catalogTest };`;
    },
  }],
});

try {
  const { useStore } = await server.ssrLoadModule("/src/lib/store.ts");
  const state = () => useStore.getState();
  const reads = [];
  /** Start a catalog read; returns its number, which numbers its answers in the inboxes. */
  const read = () => {
    reads.push(state().refreshCatalog());
    return reads.length - 1;
  };
  const provider = (id) => ({ id, name: id, kind: "openai_chat", baseUrl: `https://${id}/v1`, hasKey: false, authMode: "api_key" });
  const model = (id, providerId) => ({ id, modelId: id, displayName: id, providerId });
  /** A catalog with one provider and its one model, which is the default model. */
  const catalog = (id) => ({ providers: [provider(id)], models: [model(`${id}-1`, id)], def: `${id}-1` });
  /** Let read `n` land: its three answers are given together. */
  const land = async (n, { providers, models, def }) => {
    inbox.listProviders[n].answer(providers);
    inbox.listModels[n].answer(models);
    inbox.getSetting[n].answer(def);
    await reads[n];
  };
  /** The catalog as the store shows it: its providers, its models and the default model. */
  const shown = () => {
    const s = state();
    return [s.providers.map((p) => p.id).join(","), s.models.map((m) => m.id).join(","), s.defaultModelRef].join(" ");
  };
  let changes = 0;
  let restarts = 0;
  useStore.setState({ restartStaleAgents: () => restarts++ });
  useStore.subscribe(() => changes++);
  /** What a late answer could change: the catalog, the number of store updates, the agent restarts, the revision. */
  const facts = () => [shown(), changes, restarts, state().catalogRev];

  // A newer answer lands first. The older ones, landing after it, are dropped: nothing is set, no agent
  // is restarted and the revision does not move.
  const old = read();
  const middle = read();
  const latest = read();
  await land(latest, catalog("new"));
  assert.deepEqual(facts(), ["new new-1 new-1", 1, 0, 0], "the newest answer is applied");
  await land(middle, catalog("middle"));
  await land(old, catalog("old"));
  assert.deepEqual(facts(), ["new new-1 new-1", 1, 0, 0], "older answers landing late change nothing");

  // A dropped answer is not remembered as the catalog last loaded either: loading the applied catalog
  // again is still no change, and loading a dropped one is a change.
  await land(read(), catalog("new"));
  assert.deepEqual(facts(), ["new new-1 new-1", 2, 0, 0], "loading the applied catalog again moves no revision");
  await land(read(), catalog("old"));
  assert.deepEqual(facts(), ["old old-1 old-1", 4, 1, 1], "a different catalog moves the revision and restarts agents, once");

  // An older answer that lands first is applied, and then the newer one.
  const first = read();
  const second = read();
  await land(first, catalog("first"));
  assert.deepEqual([shown(), state().catalogRev], ["first first-1 first-1", 2], "an older answer is applied when it lands first");
  await land(second, catalog("second"));
  assert.deepEqual([shown(), state().catalogRev], ["second second-1 second-1", 3], "then the newer one");

  // Why an answer that lands first is kept: the newer read can fail, and its caller reads the store after it.
  const kept = read();
  const failed = read();
  await land(kept, catalog("kept"));
  const landed = [shown(), state().catalogRev];
  inbox.listProviders[failed].answer(catalog("failed").providers);
  inbox.listModels[failed].answer(catalog("failed").models);
  inbox.getSetting[failed].reject(new Error("offline"));
  await assert.rejects(reads[failed], /offline/);
  assert.deepEqual([shown(), state().catalogRev], landed, "a newer read that fails leaves the older answer's catalog");
  await land(read(), catalog("after"));
  assert.deepEqual([shown(), state().catalogRev], ["after after-1 after-1", landed[1] + 1], "the next read is applied after a failed one");

  console.log("storeCatalog selftest ok");
} finally {
  await server.close();
}
process.exit(0);
