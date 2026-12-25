import { useCallback, useEffect, useState } from "react";
import { api, errorText, type BrowserAccessStatus } from "../lib/ipc";
import { useStore } from "../lib/store";
import { fmtAgo } from "../lib/format";
import { deviceName } from "../lib/deviceName";
import { isLoopbackUrl, pairAddress } from "../lib/pairAddress";
import { Toggle } from "../components/Toggle";
import { input } from "./ProviderPage";
import { Deferred, Row } from "./PreferencesPage";

const primary = "rounded-md bg-accent px-3 py-1.5 text-xs font-medium text-accent-fg disabled:opacity-40";
const secondary = "rounded-md border border-border px-3 py-1.5 text-xs hover:bg-panel-2 disabled:opacity-40";

function Countdown({ until }: { until: number }) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  const left = Math.max(0, Math.round((until - now) / 1000));
  return (
    <span>
      {left > 0 ? `Expires in ${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}` : "Expired"}
    </span>
  );
}

/** The browser that scanned or typed the pairing waits for a name; this is where it gets one. */
function NamePrompt({ ua, onDone }: { ua: string; onDone: (s: BrowserAccessStatus) => void }) {
  const [name, setName] = useState(deviceName(ua));
  const [error, setError] = useState<string | null>(null);
  return (
    <form
      className="flex flex-col gap-2"
      onSubmit={async (e) => {
        e.preventDefault();
        try {
          onDone(await api.browserPairFinish(name));
        } catch (err) {
          setError(errorText(err));
        }
      }}
    >
      <div className="text-sm">A browser is ready to pair. Name it:</div>
      <div className="flex gap-2">
        <input
          className={`${input} w-56`}
          value={name}
          autoFocus
          aria-label="Device name"
          onChange={(e) => setName(e.target.value)}
        />
        <button className={primary} disabled={!name.trim()}>
          Pair
        </button>
      </div>
      {error && (
        <span className="text-[12px] text-danger" role="alert">
          {error}
        </span>
      )}
    </form>
  );
}

export function BrowserAccessPage() {
  const askConfirm = useStore((s) => s.askConfirm);
  const [st, setSt] = useState<BrowserAccessStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** The address the user picked, or last paired on. Null: not chosen yet. */
  const [chosen, setChosen] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setSt(await api.browserAccessStatus());
      setError(null);
    } catch (e) {
      setError(errorText(e));
    }
  }, []);
  useEffect(() => {
    refresh();
    // The pairing countdown, a browser claiming it, and devices' last-seen all change on their own.
    const t = setInterval(refresh, 1500);
    return () => clearInterval(t);
  }, [refresh]);

  const act = async (f: () => Promise<BrowserAccessStatus>) => {
    try {
      setSt(await f());
      setError(null);
    } catch (e) {
      setError(errorText(e));
    }
  };

  if (!st) return <p className="text-xs text-muted">{error ?? "Loading…"}</p>;
  if (!st.available) {
    return (
      <p className="max-w-xl text-sm text-muted">
        Browser access is served by the desktop app itself. Here patchbayd runs this data folder, so browsers use its
        own address and token instead.
      </p>
    );
  }
  const pairing = st.pairing;
  const address = pairAddress(st.urls, chosen);

  return (
    <div className="flex max-w-xl flex-col gap-4">
      {error && (
        <p className="text-xs text-danger" role="alert">
          {error}
        </p>
      )}
      <section aria-label="Browser access">
        <Row
          label="Browser access"
          hint="Open Patchbay in a browser, such as Safari on an iPad, without installing anything. Works while this app is running."
        >
          <Toggle
            label="Browser access"
            checked={st.enabled}
            onChange={async (on) => {
              if (!on) {
                const { ok } = await askConfirm({
                  title: "Turn off Browser access?",
                  body: "Every paired browser is disconnected now. Paired devices are kept, and work again if you turn it back on.",
                  confirmLabel: "Turn off",
                  danger: true,
                });
                if (!ok) return;
              }
              act(() => api.browserAccessSet({ enabled: on }));
            }}
          />
        </Row>
        <Row
          label="Listen on"
          hint="Address and port browsers connect to. 0.0.0.0 listens on private and VPN addresses only, never a public one. To allow only your VPN, enter this computer's VPN address, such as 10.147.17.2:4420."
        >
          <Deferred
            mono
            value={st.listen}
            placeholder="0.0.0.0:4420"
            onCommit={async (v) => {
              try {
                setSt(await api.browserAccessSet({ listen: v }));
                setChosen(null);
                return null;
              } catch (e) {
                return errorText(e);
              }
            }}
          />
        </Row>
      </section>

      <p className="rounded-md border border-border bg-panel-2 px-3 py-2 text-[12px] text-muted">
        This is plain HTTP, so use it on a private network or VPN. A paired device has full control of this computer,
        the same as a window here: it can run agents and terminals as you.
      </p>

      {st.enabled && (
        <section aria-label="Reachable at">
          <div className="mb-1 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Reachable at</div>
          {st.error && (
            <p className="mb-1 text-[12px] text-danger" role="alert">
              {st.error}
            </p>
          )}
          {st.running ? (
            <ul className="font-mono text-xs">
              {st.urls.map((u) => (
                <li key={u}>{u}</li>
              ))}
            </ul>
          ) : (
            !st.error && <p className="text-xs text-muted">Starting…</p>
          )}
        </section>
      )}

      {st.enabled && st.running && (st.urls.length > 0 || pairing) && (
        <section aria-label="Pair device" className="flex flex-col gap-3">
          <div className="font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Pair a device</div>
          {!pairing && address === null && (
            <p className="text-[12px] text-danger" role="alert">
              {chosen} is not available any more. Reconnect that network or VPN, or choose another address.
            </p>
          )}
          {!pairing && (st.urls.length > 1 || address === null) && (
            <fieldset className="flex flex-col gap-1.5 text-xs">
              <legend className="mb-1.5 text-muted">
                Address for the new device, in the QR code and beside the pairing code. Every address above stays open;
                to allow only one, enter it under Listen on.
              </legend>
              {st.urls.map((u) => (
                <label key={u} className="flex items-center gap-2 py-0.5">
                  <input type="radio" name="pair-address" checked={u === address} onChange={() => setChosen(u)} />
                  <span className="font-mono">{u}</span>
                  {isLoopbackUrl(u) && <span className="text-muted">this computer only</span>}
                </label>
              ))}
            </fieldset>
          )}
          {!pairing && st.urls.every(isLoopbackUrl) && (
            <p className="text-xs text-muted">
              Only this computer can open that address. To pair another device, connect the network or VPN it uses.
            </p>
          )}
          {!pairing && (
            <div>
              <button
                className={primary}
                disabled={address === null}
                onClick={() => {
                  if (address === null) return;
                  // Kept as the choice: if it disappears, the page says so instead of moving on.
                  setChosen(address);
                  act(() => api.browserPairStart(address));
                }}
              >
                Pair device
              </button>
            </div>
          )}
          {pairing?.claimed && <NamePrompt ua={pairing.claimed.ua} onDone={setSt} />}
          {pairing && !pairing.claimed && (
            <div className="flex items-start gap-4">
              {pairing.qr && (
                <img src={pairing.qr} alt="QR code to pair a browser" className="h-44 w-44 rounded-md bg-white p-2" />
              )}
              <div className="flex flex-col gap-2 text-xs text-muted">
                <div>Scan with the device's camera, or open the address below and enter the code.</div>
                <div className="font-mono text-[22px] font-medium tracking-[0.12em] text-fg">{pairing.code}</div>
                <div className="font-mono text-fg">{pairing.address}</div>
                <Countdown until={pairing.expiresAt} />
                <div>
                  <button className={secondary} onClick={() => act(api.browserPairCancel)}>
                    Cancel
                  </button>
                </div>
              </div>
            </div>
          )}
        </section>
      )}

      <section aria-label="Paired devices">
        <div className="mb-1 font-mono text-[11px] uppercase tracking-[0.06em] text-faint">Paired devices</div>
        {st.devices.map((d) => (
          <div key={d.id} className="flex items-center gap-3 border-b border-border py-2.5 last:border-b-0">
            <div className="min-w-0 flex-1">
              <div className="truncate text-sm">{d.name}</div>
              <div className="text-[12px] text-muted">Last seen {fmtAgo(d.lastSeen)}</div>
            </div>
            <button
              className="text-xs text-muted hover:text-danger"
              onClick={async () => {
                const { ok } = await askConfirm({
                  title: `Remove ${d.name}?`,
                  body: "It is signed out now and has to pair again to get back in.",
                  confirmLabel: "Remove",
                  danger: true,
                });
                if (ok) act(() => api.browserDeviceRemove(d.id));
              }}
            >
              Remove
            </button>
          </div>
        ))}
        {st.devices.length === 0 && <p className="py-2 text-xs text-muted">No paired devices yet.</p>}
        {st.devices.length > 0 && (
          <div className="pt-3">
            <button
              className={secondary}
              onClick={async () => {
                const { ok } = await askConfirm({
                  title: "Rotate all device credentials?",
                  body: "Every paired device is signed out and has to pair again. Browser access stays on.",
                  confirmLabel: "Rotate all",
                  danger: true,
                });
                if (ok) act(api.browserRotateAll);
              }}
            >
              Rotate all
            </button>
          </div>
        )}
      </section>
    </div>
  );
}
