/**
 * The trust card on the real store: the refused start leaves it up, and a session that starts any
 * other way (Restart, another window) takes it down.
 * Run: node src/code/trustCard.selftest.mjs
 */
import assert from "node:assert/strict";
import { createServer } from "vite";

// A focused window: the card's "needs you" notification stays quiet.
globalThis.document = { hasFocus: () => true };

const server = await createServer({ configFile: false, logLevel: "error", server: { middlewareMode: true, ws: false } });

try {
  const { useStore } = await server.ssrLoadModule("/src/lib/store.ts");
  const apply = (...events) => events.forEach((e) => useStore.getState().applyCodeEvent("s1", e));
  const card = () => useStore.getState().code.s1.trust;
  const status = (state) => ({ type: "status", state });
  const refused = () => apply(status("starting"), { type: "trustRequired", folder: "/work/app" }, status("exited"));

  refused();
  assert.equal(card(), "/work/app", "the refused start leaves the card up");
  apply(status("starting"));
  assert.equal(card(), null, "a new start takes the card down");

  for (const event of [status("ready"), { type: "sessionReady", loaded: false }]) {
    refused();
    apply(event);
    assert.equal(card(), null, `${event.type} takes the card down`);
  }
  console.log("trustCard: ok");
} finally {
  await server.close();
}
