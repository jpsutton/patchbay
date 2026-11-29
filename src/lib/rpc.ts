// Request/reply bookkeeping for webBackend's WebSocket: every call is answered, fails, or times out.
// Kept free of browser/Tauri imports so `node --test src/lib/rpc.test.ts` can run it.

/** Longest an invoke may wait for its reply before the UI is told the daemon isn't answering. */
export const INVOKE_TIMEOUT_MS = 30_000;

interface Pending {
  resolve: (v: unknown) => void;
  reject: (e: unknown) => void;
  timer: ReturnType<typeof setTimeout>;
}

export function createRpc(send: (frame: string) => void, timeoutMs = INVOKE_TIMEOUT_MS, onTimeout?: () => void) {
  let nextId = 1;
  const pending = new Map<number, Pending>();
  return {
    call(cmd: string, args: unknown): Promise<unknown> {
      return new Promise((resolve, reject) => {
        const id = nextId++;
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(`patchbayd didn't answer "${cmd}" within ${timeoutMs / 1000}s`);
          onTimeout?.();
        }, timeoutMs);
        pending.set(id, { resolve, reject, timer });
        try {
          send(JSON.stringify({ id, cmd, args: args ?? {} }));
        } catch (e) {
          // A socket that isn't open throws; fail now instead of waiting out the timeout.
          clearTimeout(timer);
          pending.delete(id);
          reject(`lost the connection to patchbayd (${e instanceof Error ? e.message : String(e)})`);
        }
      });
    },
    /** A reply frame `{id, ok}` / `{id, err}`. */
    reply(m: { id: number; ok?: unknown; err?: unknown }) {
      const p = pending.get(m.id);
      if (!p) return;
      pending.delete(m.id);
      clearTimeout(p.timer);
      if ("err" in m) p.reject(m.err);
      else p.resolve(m.ok);
    },
    failAll(reason: unknown) {
      for (const p of pending.values()) {
        clearTimeout(p.timer);
        p.reject(reason);
      }
      pending.clear();
    },
    get size() {
      return pending.size;
    },
  };
}
