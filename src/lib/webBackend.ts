// The browser's stand-in for Tauri's IPC when patchbayd serves the UI: `invoke` calls, channel
// messages and app events travel over one WebSocket to the daemon (src-tauri/src/web.rs). The rest
// of the UI keeps using @tauri-apps/api as in the desktop app.
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { showConnectionBanner } from "./connectionBanner";
import { createRpc } from "./rpc";

const TOKEN_KEY = "patchbay.webToken";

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
    const r = await fetch("/ws", { headers: { Authorization: `Bearer ${token}`, "X-Patchbay-Origin": location.origin }, cache: "no-store" });
    if (r.status === 401) return new AuthError("wrong or missing token, or this page is out of date");
    if (r.status === 403) return new OriginError("origin refused: open Patchbay at the address it is served from");
  } catch {
    /* unreachable: the caller's generic error stands */
  }
  return null;
}

/** Open a socket signed in through its subprotocols; resolves once the daemon says it's ready. */
function connect(token: string): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const hex = Array.from(new TextEncoder().encode(token), (b) => b.toString(16).padStart(2, "0")).join("");
    const ws = new WebSocket(wsUrl(), ["patchbay.v1", `patchbay.auth.${hex}`]);
    let settled = false;
    const fail = (generic: string) => {
      if (settled) return;
      settled = true;
      void refusal(token).then((e) => reject(e ?? new Error(generic)));
    };
    ws.onmessage = (e) => {
      if (settled) return;
      const m = JSON.parse(e.data as string);
      settled = true;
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

/** True when the desktop app serves this page (Browser access): it signs browsers in by pairing. */
async function pairingAvailable(): Promise<boolean> {
  try {
    return (await fetch("/pair/info", { cache: "no-store" })).ok;
  } catch {
    return false;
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
  const res = await fetch("/pair/claim", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const m = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(m.error ?? "Pairing failed.");
  return m.claim as string;
}

/** Wait for the desktop to name this browser, then take its credential. */
async function waitForCredential(claim: string): Promise<string> {
  for (;;) {
    await new Promise((r) => setTimeout(r, 1500));
    const res = await fetch(`/pair/poll/${encodeURIComponent(claim)}`, { cache: "no-store" });
    const m = await res.json().catch(() => ({}));
    if (m.status === "paired") return m.credential as string;
    if (m.status !== "waiting") throw new Error("Pairing timed out. On the computer, choose Pair device again.");
  }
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
  for (;;) {
    if (!credential) {
      credential = await pairPage(message, secret);
      secret = null;
    }
    try {
      return await connect(credential);
    } catch (e) {
      if (e instanceof OriginError) showConnectionBanner(e.message);
      if (!(e instanceof AuthError)) throw e;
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

async function signIn(): Promise<WebSocket> {
  if (await pairingAvailable()) return signInPaired();
  let token = takeToken();
  let message = "Enter the access token for this Patchbay.";
  let attempt = 0;
  let hideBanner: (() => void) | null = null;
  for (;;) {
    if (!token) token = await askToken(message);
    try {
      const ws = await connect(token);
      hideBanner?.();
      return ws;
    } catch (e) {
      if (e instanceof OriginError) {
        showConnectionBanner(e.message);
        throw e;
      }
      if (!(e instanceof AuthError)) {
        // A down daemon, or one that dropped the connection. Retry with jittered backoff instead of
        // leaving the page dead.
        hideBanner ??= showConnectionBanner("Waiting for patchbayd…");
        await new Promise((r) => setTimeout(r, Math.min(5000, 300 * 2 ** attempt++) * (0.5 + Math.random())));
        continue;
      }
      token = null;
      message = "That token didn't work. Enter the current one. If it is right, reload the page: this page may be out of date.";
    }
  }
}

/** A banner while the daemon is unreachable; reloads once it's back, since streams didn't survive. */
function onDisconnect() {
  showConnectionBanner("Lost the connection to patchbayd. Reconnecting…");
  // The socket needs a credential now, so probe the page itself: any answer means the daemon is back.
  const retry = () => {
    fetch(location.href, { cache: "no-store" }).then(() => location.reload(), () => setTimeout(retry, 2000));
  };
  setTimeout(retry, 1000);
}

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
    rpc.failAll("lost the connection to patchbayd");
    ws.onclose = null;
    ws.close();
    onDisconnect();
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
      // Channels serialize as `__CHANNEL__:<id>` (their toJSON), as over Tauri's IPC.
      return rpc.call(cmd, args);
    },
    { shouldMockEvents: true },
  );
}
