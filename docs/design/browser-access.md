# Browser access (desktop): design

Let a tablet or other browser (e.g. iPad Safari) manage the Patchbay sessions on a computer **without installing an app and without running `patchbayd` CLI flags**. The desktop app exposes and configures this itself.

Ledger: `pb-20261129-03`. Builds on the existing web UI served by [`patchbayd`](../headless.md) and the share listener on `:4420`; it does **not** replace [Patchbay Remote](mobile.md) (thin mesh phones).

## Goals

1. **No CLI for the common case.** Turn on browser access in the desktop app, pair a device, open Safari.
2. **Device-shaped trust.** Named, revocable browser devices — not one shared URL-token as full UI login.
3. **Same power as a local window** on that host for v1 (chats, Code, permissions, Settings the web UI already supports).
4. **Reuse `:4420`.** One listener for shares and the full UI when enabled.

## Non-goals (v1)

- Browser as a thin mesh remote (phone protocol in Safari).
- Per-device capability tiers.
- Mandatory HTTPS or managed certificates.
- mDNS / local discovery beyond the pair URL.
- Pairing parity on `patchbayd` (headless keeps today’s shared `web-token`).
- A background helper if the desktop app has fully quit.
- Push notifications on iPad Safari.

## 1. Product shape

The browser is a **host client** of the machine running the desktop app: it talks HTTP(S)/WebSocket to that host’s UI, not to the mesh as a `role: "remote"` peer.

Phones stay under **Settings → Mesh**. Paired browsers live under **Settings → Browser access**.

A later door remains open: thin-remote browsers that join the mesh like phones. That is a separate design.

## 2. Where it runs

- The **desktop process** serves the full web UI when Browser access is enabled (same data folder, no separate daemon required).
- Access lasts only while that process is running (window or tray). Quitting the app drops browsers.
- If `patchbayd` already owns the data folder / `:4420`, the desktop attaches as today; do not run two full UI listeners on one folder. Enabling Browser access on a desktop that is the sole owner binds `:4420` itself.

## 3. Network

- **Listen on** mirrors Mesh policy: default private + VPN addresses; wildcards such as `0.0.0.0` never bind a public IP. Unlike Mesh, a public IP is refused even when typed in full.
- Default port **4420** (shared with today’s share server). Clear error if the port is taken.
- **VPN only** (for example an iPad on ZeroTier): enter this computer's VPN address and port under **Listen on**, such as `10.147.17.2:4420`, before turning Browser access on. The full UI is then served on that address only. If the VPN is already down at start, Browser access in Settings reports that it couldn't listen on the address and keeps retrying. If the VPN drops after startup, Settings reports that the address is missing, and browsers can connect again once the VPN returns.
- **Plain HTTP** allowed on private/VPN in v1, with an in-UI warning that a device credential is full control of that host. Reverse-proxy HTTPS remains docs/advanced.

## 4. Pairing and devices

1. User enables Browser access and opens **Pair device**.
2. Desktop shows a **QR code** (primary) and a **short code** (fallback), backed by a **short-lived, single-use** pairing secret. Expiry is visible (countdown).
   With several bound addresses (LAN, VPN), the user first picks the one the device can reach; the QR and the typed address are always that one. The choice only names an address that is already bound, it binds nothing and does not narrow the listener. If the address disappears before the pairing is claimed, the pairing ends and the page asks for another.
3. iPad scans or opens the URL and enters the code. **Possession of the desktop Settings screen is the approval** — no second pending-approve step in v1.
4. Desktop prompts for a **device name** (prefilled from user-agent, e.g. “Safari on iPad”).
5. Success issues a **long-lived per-device credential**. The browser stores it and bookmarks `http://<host>:4420/` — no `#token=` in the URL after pair.

### Device list actions

- **Remove** one device (its credential stops working; others unchanged).
- **Rotate all** device credentials (access stays on; every device must re-pair).
- **Disable browser access** — global kill; UI no longer accepts device credentials (listener may revert to share-only behavior).

### Auth split vs `web-token`

| Surface | Auth |
| --- | --- |
| Full web UI (commands, agents, terminal) | Paired device credential only |
| `/share/…` and read-only sessions API | Existing shared `web-token` (unchanged) |

The shared token must **not** remain a full-UI backdoor once Browser access is the desktop login path.

## 5. Settings → Browser access (v1 surface)

- Enable toggle  
- Listen on (address / port)  
- Plain-HTTP + full-control warning  
- Pair device (QR + code + expiry)  
- Reachable-at status  
- Device table: name, last seen, Remove  
- Rotate all  

Not in v1: tray/quick-entry pairing shortcut; per-device IP/UA detail drawer.

## 6. Follow-ups (ordered when we pick them up)

1. `patchbayd` pairing parity (same device model on headless).  
2. mDNS / stable name if VPN IPs churn.  
3. Optional HTTPS helper.  
4. Per-device capability tiers.  
5. Thin-remote browser (mesh `role: "remote"` over a browser transport).  
6. Pending-approve pairing if codes are ever sent off-machine.

## Decisions

Confirmed 2026-11-29 (design grill): host client first; desktop serves UI; hybrid pairing → named devices; private/VPN bind; QR+code; full window power + kill switch; Settings → Browser access; plain HTTP with warning; reuse `:4420`; desktop-process lifetime only; remove + rotate all + disable; `patchbayd` unchanged in v1; bookmark return path; QR is approval; name on desktop; minimal settings surface; shared token not full-UI auth.
