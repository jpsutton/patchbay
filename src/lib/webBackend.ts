// The browser's stand-in for Tauri's IPC when patchbayd serves the UI: `invoke` calls, channel
// messages and app events travel over one WebSocket to the daemon (src-tauri/src/web.rs). The rest
// of the UI keeps using @tauri-apps/api as in the desktop app.
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { showConnectionBanner } from "./connectionBanner";
import { createRpc } from "./rpc";

const TOKEN_KEY = "patchbay.webToken";

/** A request with no answer by then failed: on a dead VPN route it could otherwise hang for minutes. */
const ANSWER_TIMEOUT_MS = 10_000;
/** Automatic tries before the banner asks for a tap: several minutes with the waits below. */
const RETRY_LIMIT = 60;
const RETRY_FIRST_MS = 300;
const RETRY_MAX_MS = 10_000;
/** How long a claimed pairing is asked about: a little over the desktop's two minutes to name it. */
const CLAIM_WAIT_MS = 150_000;

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

function fetchSoon(url: string, init: RequestInit = {}): Promise<Response> {
  return fetch(url, { ...init, cache: "no-store", signal: AbortSignal.timeout(ANSWER_TIMEOUT_MS) });
}

/** Calls `run` when the network comes back or the page is shown again (an iPad waking up); returns the undo. */
function onWake(run: () => void): () => void {
  const shown = () => document.visibilityState === "visible" && run();
  window.addEventListener("online", run);
  document.addEventListener("visibilitychange", shown);
  return () => {
    window.removeEventListener("online", run);
    document.removeEventListener("visibilitychange", shown);
  };
}

/**
 * Paces the tries of something that failed for now, under a banner saying so: jittered waits that
 * double up to RETRY_MAX_MS, cut short on wake. After RETRY_LIMIT tries it waits for a tap or wake.
 */
function retrier(text: string, stoppedText: string) {
  let tries = 0;
  let hide: (() => void) | null = null;
  return {
    async wait(): Promise<void> {
      if (tries < RETRY_LIMIT) {
        hide ??= showConnectionBanner(text);
        const ms = Math.min(RETRY_MAX_MS, RETRY_FIRST_MS * 2 ** tries++) * (0.5 + Math.random() / 2);
        await new Promise<void>((resolve) => {
          const go = () => {
            clearTimeout(timer);
            stop();
            resolve();
          };
          const timer = setTimeout(go, ms);
          const stop = onWake(go);
        });
        return;
      }
      hide?.();
      await new Promise<void>((resolve) => {
        const go = () => {
          stop();
          resolve();
        };
        const stop = onWake(go);
        hide = showConnectionBanner(stoppedText, { label: "Try again", run: go });
      });
      hide?.();
      hide = null;
      tries = 0;
    },
    done() {
      hide?.();
      hide = null;
    },
  };
}

interface Internals {
  runCallback: (id: number, data: unknown) => void;
}

/** The token from `#token=…` (then dropped from the address bar), else the one saved earlier. */
function takeToken(): string | null {
  const m = /(?:^#|&)token=([^&]+)/.exec(location.hash);
  if (m) {
    const t = decodeURIComponent(m[1]);
    try {
      localStorage.setItem(TOKEN_KEY, t);
    } catch {
      /* storage unavailable: it lasts this page only */
    }
    history.replaceState(null, "", location.pathname + location.search);
    return t;
  }
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

function wsUrl(): string {
  return `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws`;
}

/** The daemon checks the credential in the upgrade request, so a refusal reaches a browser only as
 * a failed socket with no status. Ask the same route over plain HTTP to learn why; a same-origin fetch sends no Origin, so it names its page in X-Patchbay-Origin. */
async function refusal(token: string): Promise<Error | null> {
  try {
    const r = await fetchSoon("/ws", { headers: { Authorization: `Bearer ${token}`, "X-Patchbay-Origin": location.origin } });
    if (r.status === 401) return new AuthError("wrong or missing token, or this page is out of date");
    if (r.status === 403) return new OriginError("origin refused: open Patchbay at the address it is served from");
  } catch {
    /* unreachable: the caller's generic error stands */
  }
  return null;
}

/** Open a socket signed in through its subprotocols; resolves once the daemon says it's ready. */
export function connect(token: string): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const hex = Array.from(new TextEncoder().encode(token), (b) => b.toString(16).padStart(2, "0")).join("");
    const ws = new WebSocket(wsUrl(), ["patchbay.v1", `patchbay.auth.${hex}`]);
    let settled = false;
    const fail = (generic: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      ws.close();
      void refusal(token).then((e) => reject(e ?? new Error(generic)));
    };
    const timer = setTimeout(() => fail("patchbayd didn't answer"), ANSWER_TIMEOUT_MS);
    ws.onmessage = (e) => {
      if (settled) return;
      const m = JSON.parse(e.data as string);
      settled = true;
      clearTimeout(timer);
      if (m.ready) resolve(ws);
      else reject(new Error("sign-in refused"));
    };
    ws.onerror = () => fail("can't reach patchbayd");
    ws.onclose = () => fail("patchbayd closed the connection");
  });
}

class AuthError extends Error {}
/** A 403: retrying cannot help. */
class OriginError extends Error {}

/** A bare page asking for the token, shown before the app when there is none or it's wrong. */
function askToken(message: string): Promise<string> {
  return new Promise((resolve) => {
    const root = document.getElementById("root")!;
    root.innerHTML = `
      <form style="max-width:420px;margin:15vh auto;padding:24px;font:14px system-ui,sans-serif;display:flex;flex-direction:column;gap:12px">
        <h1 style="font-size:18px;margin:0">Patchbay</h1>
        <p style="margin:0;opacity:.75"></p>
        <input name="token" type="password" autocomplete="off" placeholder="Access token" autofocus
          style="padding:8px 10px;border:1px solid #8886;border-radius:8px;font:inherit;background:transparent;color:inherit" />
        <button style="padding:8px 10px;border-radius:8px;border:0;background:#4f7cff;color:#fff;font:inherit">Connect</button>
        <p style="margin:0;opacity:.6;font-size:12.5px">Run <code>patchbayd token</code> on the computer running Patchbay to get the address with its token.</p>
      </form>`;
    root.querySelector("p")!.textContent = message;
    root.querySelector("form")!.addEventListener("submit", (e) => {
      e.preventDefault();
      const t = (root.querySelector("input") as HTMLInputElement).value.trim();
      if (!t) return;
      try {
        localStorage.setItem(TOKEN_KEY, t);
      } catch {
        /* storage unavailable */
      }
      root.innerHTML = "";
      resolve(t);
    });
  });
}

/** Who serves this page: the desktop app (Browser access), which signs browsers in by pairing, or
 * patchbayd, which has no such route (404) and takes its token. Null when neither can be told: no
 * answer, a 503 while Browser access is off, or something else answering in between. */
async function serverKind(): Promise<"desktop" | "daemon" | null> {
  try {
    const r = await fetchSoon("/pair/info");
    if (r.status === 404) return "daemon";
    return r.ok && (await r.json()).pairing === true ? "desktop" : null;
  } catch {
    return null;
  }
}

/** The `#pair=…` secret from the QR code (then dropped from the address bar). */
function takePairSecret(): string | null {
  const m = /(?:^#|&)pair=([^&]+)/.exec(location.hash);
  if (!m) return null;
  history.replaceState(null, "", location.pathname + location.search);
  return decodeURIComponent(m[1]);
}

function storedCredential(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

async function postClaim(body: { secret?: string; code?: string }): Promise<string> {
  // Sent once: a pairing is single-use, and a claim whose answer was lost may have been taken.
  const res = await fetchSoon("/pair/claim", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  }).catch(() => {
    throw new Error("Couldn't reach the computer. Check the network or VPN, then try again.");
  });
  const m = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(m.error ?? "Pairing failed.");
  return m.claim as string;
}

/** Wait for the desktop to name this browser, then take its credential. */
async function waitForCredential(claim: string): Promise<string> {
  const until = Date.now() + CLAIM_WAIT_MS;
  while (Date.now() < until) {
    await sleep(1500);
    // Only asks, so a dropped connection or a 5xx is asked again.
    const res = await fetchSoon(`/pair/poll/${encodeURIComponent(claim)}`).catch(() => null);
    const m = await res?.json().catch(() => null);
    if (m?.status === "paired") return m.credential as string;
    if (m?.status === "gone") break;
  }
  throw new Error("Pairing timed out. On the computer, choose Pair device again.");
}

/** The page shown until this browser is paired: the QR link pairs at once, else a code is typed. */
async function pairPage(message: string, secret: string | null): Promise<string> {
  const root = document.getElementById("root")!;
  const show = (html: string, text: string) => {
    root.innerHTML = html;
    root.querySelector("p")!.textContent = text;
  };
  const head = `<h1 style="font-size:18px;margin:0">Patchbay</h1><p style="margin:0;opacity:.75"></p>`;
  const wrap = (inner: string) =>
    `<div style="max-width:420px;margin:15vh auto;padding:24px;font:14px system-ui,sans-serif;display:flex;flex-direction:column;gap:12px">${inner}</div>`;
  const finish = async (claim: string): Promise<string> => {
    show(wrap(head), "Almost there. On the computer, name this device to finish pairing…");
    const credential = await waitForCredential(claim);
    try {
      localStorage.setItem(TOKEN_KEY, credential);
    } catch {
      /* storage unavailable: it lasts this page only */
    }
    root.innerHTML = "";
    return credential;
  };
  let pending = secret;
  for (;;) {
    try {
      if (pending) {
        const s = pending;
        pending = null;
        return await finish(await postClaim({ secret: s }));
      }
    } catch (e) {
      message = e instanceof Error ? e.message : String(e);
    }
    const code = await new Promise<string>((resolve) => {
      show(
        wrap(`${head}
        <form style="display:flex;flex-direction:column;gap:12px">
          <input name="code" autocomplete="off" autocapitalize="characters" placeholder="Pairing code" autofocus
            style="padding:8px 10px;border:1px solid #8886;border-radius:8px;font:inherit;background:transparent;color:inherit" />
          <button style="padding:8px 10px;border-radius:8px;border:0;background:#4f7cff;color:#fff;font:inherit">Pair this browser</button>
        </form>
        <p style="margin:0;opacity:.6;font-size:12.5px">On the computer, open Settings → Browser access and choose Pair device.</p>`),
        message || "Enter the pairing code shown on the computer, or scan its QR code.",
      );
      root.querySelector("form")!.addEventListener("submit", (e) => {
        e.preventDefault();
        const v = (root.querySelector("input") as HTMLInputElement).value.trim();
        if (v) resolve(v);
      });
    });
    try {
      return await finish(await postClaim({ code }));
    } catch (e) {
      message = e instanceof Error ? e.message : String(e);
    }
  }
}

async function signInPaired(): Promise<WebSocket> {
  let secret = takePairSecret();
  let credential = storedCredential();
  let message = "";
  const retry = retrier(UNREACHABLE, UNREACHABLE_STOPPED);
  for (;;) {
    if (!credential) {
      credential = await pairPage(message, secret);
      secret = null;
    }
    try {
      const ws = await connect(credential);
      retry.done();
      return ws;
    } catch (e) {
      if (e instanceof OriginError) {
        retry.done();
        showConnectionBanner(e.message);
        throw e;
      }
      if (!(e instanceof AuthError)) {
        // Unreachable for now: the pairing is still good, so keep it and try again.
        await retry.wait();
        continue;
      }
      retry.done();
      try {
        localStorage.removeItem(TOKEN_KEY);
      } catch {
        /* storage unavailable */
      }
      credential = null;
      message = "This browser isn't paired, or was removed. Pair it again. If it was paired a moment ago, reload the page first: this page may be out of date.";
    }
  }
}

const UNREACHABLE = "Can't reach Patchbay on the computer. Trying again…";
const UNREACHABLE_STOPPED = "Can't reach Patchbay on the computer. Check that it is running, and your network or VPN.";

async function signIn(): Promise<WebSocket> {
  // Until the server answers, nothing is asked for: a token prompt here would be a wrong guess.
  const retry = retrier(UNREACHABLE, UNREACHABLE_STOPPED);
  let kind = await serverKind();
  while (!kind) {
    await retry.wait();
    kind = await serverKind();
  }
  retry.done();
  if (kind === "desktop") return signInPaired();
  let token = takeToken();
  let message = "Enter the access token for this Patchbay.";
  for (;;) {
    if (!token) token = await askToken(message);
    try {
      const ws = await connect(token);
      retry.done();
      return ws;
    } catch (e) {
      if (e instanceof OriginError) {
        retry.done();
        showConnectionBanner(e.message);
        throw e;
      }
      if (!(e instanceof AuthError)) {
        // A down daemon, or one that dropped the connection.
        await retry.wait();
        continue;
      }
      retry.done();
      token = null;
      message = "That token didn't work. Enter the current one. If it is right, reload the page: this page may be out of date.";
    }
  }
}

/** Whether a reload would bring the app back: the page itself is served, by Patchbay. */
async function pageIsBack(): Promise<boolean> {
  const page = await fetchSoon(location.pathname + location.search).catch(() => null);
  return !!page?.ok && (await serverKind()) !== null;
}

/** A banner while the server is unreachable; reloads once it's back, since streams didn't survive.
 * An error answer is not "back": reloading onto it would lose the page and this retry with it. */
async function onDisconnect() {
  const retry = retrier("Lost the connection to Patchbay. Reconnecting…", "Lost the connection to Patchbay. Check that the computer is running, and your network or VPN.");
  do await retry.wait();
  while (!(await pageIsBack()));
  location.reload();
}

const LOST = "lost the connection to patchbayd";

export async function install() {
  (window as { __PATCHBAY_WEB__?: boolean }).__PATCHBAY_WEB__ = true;
  mockWindows("main");
  const ws = await signIn();

  // An unanswered invoke means the socket is stalled (a phone that slept, a dead route): fail the
  // call, then treat the link as lost so the banner shows and the page reloads once it's back.
  let lost = false;
  const dropped = () => {
    if (lost) return;
    lost = true;
    // Failed, never sent again: what was in flight may have run.
    rpc.failAll(LOST);
    ws.onclose = null;
    ws.close();
    void onDisconnect();
  };
  const rpc = createRpc((f) => ws.send(f), undefined, dropped);
  // Per channel, the index of its next message: Tauri's Channel delivers in index order.
  const chanIndex = new Map<number, number>();
  const internals = () => (window as unknown as { __TAURI_INTERNALS__: Internals }).__TAURI_INTERNALS__;

  ws.onmessage = (e) => {
    const m = JSON.parse(e.data as string);
    if ("id" in m) {
      rpc.reply(m);
    } else if ("chan" in m) {
      const index = chanIndex.get(m.chan) ?? 0;
      chanIndex.set(m.chan, index + 1);
      internals().runCallback(m.chan, { index, message: m.msg });
    } else if ("chanEnd" in m) {
      // The daemon is done with this channel: no more messages will come for it.
      chanIndex.delete(m.chanEnd);
    } else if ("event" in m) {
      void emit(m.event, m.payload);
    }
  };
  ws.onclose = dropped;

  mockIPC(
    (cmd, args) => {
      // Native-only plugins (dialogs, opener, notifications, window and webview control) have
      // browser fallbacks at their call sites; answer anything left over harmlessly.
      if (cmd.startsWith("plugin:")) return null;
      // A closed socket drops what is sent without an error: fail now, not at the reply timeout.
      if (lost) throw LOST;
      // Channels serialize as `__CHANNEL__:<id>` (their toJSON), as over Tauri's IPC.
      return rpc.call(cmd, args);
    },
    { shouldMockEvents: true },
  );
}
