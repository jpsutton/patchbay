/**
 * The browser client's sign-in and recovery (pb-20261212-24): `install()` as shipped, against a
 * scripted server, with waits shortened. Run: node src/lib/webBackend.selftest.mjs
 */
import assert from "node:assert/strict";
import { Window } from "happy-dom";
import { createServer } from "vite";

const realTimeout = globalThis.setTimeout;
const until = async (what, cond) => {
  for (let i = 0; i < 2000; i++) {
    if (cond()) return;
    await new Promise((r) => realTimeout(r, 2));
  }
  throw new Error(`never happened: ${what}`);
};
const settle = () => new Promise((r) => realTimeout(r, 60));

/** What the server does now. "down" = no answer, a number = that status, "ok" = it works. */
let srv;
let sockets;
let store;
let reloads;
const KEY = "patchbay.webToken";

class FakeSocket {
  constructor(url, protocols) {
    this.sent = [];
    sockets.push(this);
    this.hex = protocols[1].slice("patchbay.auth.".length);
    if (srv.ws === "silent") return;
    realTimeout(() => {
      if (srv.ws === "ok") this.onmessage?.({ data: '{"ready":true}' });
      else {
        this.onerror?.({});
        this.onclose?.({});
      }
    }, 1);
  }
  send(frame) {
    this.sent.push(JSON.parse(frame));
  }
  close() { this.closed = true; }
}

const answer = (v, body) => {
  if (v === "down") throw new TypeError("Load failed");
  return new Response(typeof body === "string" ? body : JSON.stringify(body), { status: v === "ok" ? 200 : v });
};
async function fakeFetch(url, init = {}) {
  const path = new URL(url, "http://10.147.17.2:4420").pathname;
  srv.log.push(`${init.method ?? "GET"} ${path}`);
  if (path === "/pair/info") return answer(srv.info, srv.info === "ok" ? { pairing: true } : "");
  if (path === "/ws") return answer(srv.ws === "ok" || srv.ws === "silent" ? 426 : srv.ws, "");
  if (path === "/pair/claim") return answer(srv.claim, { claim: "c1", error: "no" });
  if (path.startsWith("/pair/poll/")) {
    const next = srv.polls.shift();
    return answer(next.status, next.body ?? "");
  }
  return answer(srv.page, "<html>");
}

function scene({ credential = null, hash = "", ...rest } = {}) {
  const win = new Window({ url: "http://10.147.17.2:4420/" });
  win.document.body.innerHTML = '<div id="root"></div>';
  srv = { info: "ok", ws: "ok", page: "ok", claim: "ok", polls: [], log: [], ...rest };
  sockets = [];
  reloads = 0;
  store = new Map(credential ? [[KEY, credential]] : []);
  const location = { protocol: "http:", host: "10.147.17.2:4420", origin: "http://10.147.17.2:4420", pathname: "/", search: "", hash, href: "http://10.147.17.2:4420/", reload: () => reloads++ };
  const set = (k, value) => Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
  set("window", win);
  set("document", win.document);
  set("location", location);
  set("history", { replaceState() {} });
  set("localStorage", { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, v), removeItem: (k) => store.delete(k) });
  set("WebSocket", FakeSocket);
  set("fetch", fakeFetch);
  return win;
}
const field = (name) => document.querySelector(`input[name=${name}]`);
const banner = () => document.querySelector('[role="status"]')?.textContent ?? "";
const count = (line) => srv.log.filter((l) => l === line).length;
const submit = (name, value) => {
  field(name).value = value;
  document.querySelector("form").dispatchEvent(new window.Event("submit", { cancelable: true }));
};

const server = await createServer({ configFile: false, server: { middlewareMode: true, ws: false }, logLevel: "error" });
try {
  const { connect, install } = await server.ssrLoadModule("/src/lib/webBackend.ts");
  globalThis.setTimeout = (f, ms = 0, ...a) => realTimeout(f, ms / 500, ...a);

  scene({ ws: "silent" });
  {
    const shortenedTimeout = globalThis.setTimeout;
    let fire;
    globalThis.setTimeout = (fn, ms) => {
      assert.equal(ms, 10_000);
      fire = fn;
    };
    try {
      const done = connect("cred");
      assert.equal(typeof fire, "function", "connect schedules a timeout for a silent socket");
      assert.ok(!sockets[0].closed, "the socket stays open until the timeout");
      fire();
      assert.ok(sockets[0].closed, "the timeout closes the silent socket");
      await assert.rejects(done, { message: "patchbayd didn't answer" });
    } finally {
      globalThis.setTimeout = shortenedTimeout;
    }
  }

  for (const outage of ["down", 503, 502, 403]) {
    scene({ credential: "cred", info: outage });
    const done = install();
    await until("a banner", () => /Can't reach Patchbay/.test(banner()));
    await settle();
    assert.ok(!field("token") && !field("code"), `${outage}: nothing is asked for during an outage`);
    srv.info = "ok";
    await done;
    assert.equal(store.get(KEY), "cred", `${outage}: the pairing is kept`);
    assert.equal(banner(), "", `${outage}: the banner goes`);
  }

  // A socket that fails while the pairing service answers: retried with the same credential.
  for (const outage of ["down", 503]) {
    scene({ credential: "cred", ws: outage });
    const done = install();
    await until("several tries", () => sockets.length >= 3);
    assert.ok(!field("code") && store.get(KEY) === "cred", `${outage}: still paired`);
    assert.match(banner(), /Can't reach Patchbay/);
    srv.ws = "ok";
    await done;
    assert.equal(banner(), "");
  }

  // 404 means patchbayd: its token sign-in still works.
  scene({ info: 404 });
  {
    const done = install();
    await until("the token form", () => field("token"));
    submit("token", "daemon-token");
    await done;
    assert.equal(store.get(KEY), "daemon-token");
    assert.equal(Buffer.from(sockets[0].hex, "hex").toString(), "daemon-token");
  }

  // 401: removed on the desktop. Only this forgets the credential and asks to pair again.
  scene({ credential: "old", ws: 401 });
  void install();
  await until("the pairing form", () => field("code"));
  assert.equal(store.has(KEY), false);
  assert.match(document.querySelector("p").textContent, /isn't paired, or was removed/);

  // 403: the wrong address. Final, and the pairing is kept.
  scene({ credential: "cred", ws: 403 });
  await assert.rejects(install(), /origin refused/);
  await settle();
  assert.equal(sockets.length, 1, "a 403 is not retried");
  assert.match(banner(), /origin refused/);
  assert.equal(store.get(KEY), "cred");

  // A lost connection: no reload onto an error, no command sent twice.
  scene({ credential: "cred" });
  await install();
  {
    const invoke = window.__TAURI_INTERNALS__.invoke;
    const running = invoke("code_prompt", { text: "go" });
    running.catch(() => {});
    await until("the command is sent", () => sockets[0].sent.length === 1);
    Object.assign(srv, { info: "down", page: "down" });
    sockets[0].onclose({});
    await assert.rejects(running, (e) => /lost the connection/.test(e));
    await assert.rejects(invoke("code_prompt", { text: "again" }), (e) => /lost the connection/.test(e));
    assert.match(banner(), /Lost the connection to Patchbay/);
    for (const [page, info] of [["down", "down"], [503, 503], [404, 404], [401, "ok"], ["ok", 503], ["ok", "down"]]) {
      const before = srv.log.length;
      Object.assign(srv, { page, info });
      await until("another look", () => srv.log.length > before + 3);
      assert.equal(reloads, 0, `page ${page}, pairing ${info}: no reload`);
    }
    Object.assign(srv, { page: "ok", info: "ok" });
    await until("the reload", () => reloads > 0);
    await settle();
    assert.equal(reloads, 1);
    assert.equal(sockets.length, 1);
    assert.deepEqual(sockets[0].sent.map((m) => m.args.text), ["go"], "the command went out once");
    assert.equal(store.get(KEY), "cred");
  }

  // Bounded: it stops by itself, says so, and goes on at a tap or when the iPad wakes.
  for (const resume of ["tap", "online", "visibilitychange"]) {
    scene({ credential: "cred", info: "down" });
    const done = install();
    await until("the button", () => document.querySelector('[role="status"] button'));
    const tries = srv.log.length;
    assert.ok(tries > 10 && tries < 100, `${tries} tries`);
    await settle();
    assert.equal(srv.log.length, tries, "no more requests until asked");
    assert.equal(document.querySelectorAll('[role="status"]').length, 1);
    srv.info = "ok";
    if (resume === "tap") document.querySelector('[role="status"] button').click();
    else (resume === "online" ? window : document).dispatchEvent(new window.Event(resume));
    await done;
    assert.equal(banner(), "", resume);
  }

  // Pairing through a blip: the claim is sent once, the question about it is asked again.
  scene({
    hash: "#pair=s3cret",
    polls: [{ status: "down" }, { status: 503 }, { status: "ok", body: { status: "waiting" } }, { status: "ok", body: { status: "paired", credential: "new" } }],
  });
  await install();
  assert.equal(count("POST /pair/claim"), 1);
  assert.equal(store.get(KEY), "new");

  scene({ hash: "#pair=s3cret", claim: "down" });
  void install();
  await until("the form", () => field("code"));
  await settle();
  assert.equal(count("POST /pair/claim"), 1, "a claim that may have arrived is not sent again");
  assert.match(document.querySelector("p").textContent, /Couldn't reach the computer/);

  console.log("webBackend selftest ok");
} finally {
  globalThis.setTimeout = realTimeout;
  await server.close();
}
process.exit(0);
