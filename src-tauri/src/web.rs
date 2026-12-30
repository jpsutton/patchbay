//! The daemon's browser UI: the same frontend as the desktop app, served over HTTP, talking to
//! `api::call` over one WebSocket per tab.
//!
//! Wire format (JSON text frames):
//! - sign-in happens in the upgrade request, before any frame: the credential is offered as the
//!   subprotocol `patchbay.auth.<hex of the utf-8 credential>` next to `patchbay.v1` (browsers cannot
//!   set headers on a WebSocket), or as `Authorization: Bearer` (scripts, `fetch` probes);
//! - client → server: `{"id": n, "cmd": name, "args": {...}}`;
//! - server → client: `{"ready": true, "version": v}` after the upgrade, `{"id": n, "ok": value}`
//!   or `{"id": n, "err": message}` per command, `{"chan": n, "msg": value}` for a channel passed
//!   as an argument (`__CHANNEL__:n`), `{"chanEnd": n}` once the daemon is done with that
//!   channel, and `{"event": name, "payload": value}` for app events.
//!
//! The command loop is `ipc::server::serve_session`, shared with the desktop app's local socket.
//!
//! Anyone holding the token can run agents and terminals as this user, so the server binds to
//! loopback unless told otherwise, and every WebSocket must present the token in its upgrade request.
//! Even then `0.0.0.0` never reaches a public address; only a public IP named in `--listen` does
//! (`net_bind`).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection};
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::AppState;
use crate::browser_access::{ClaimError, Devices, Poll};
use crate::ipc::server::{Events, TurnLog, ready_frame, serve_session};
use crate::ipc::token_matches;
use crate::net_bind::{BindRetry, Binder};

/// Where the built frontend comes from.
pub enum Ui {
    /// `dist/` on disk (patchbayd).
    Dir(PathBuf),
    /// Embedded in the desktop app.
    Assets(crate::browser_access::Assets),
}

pub struct Config {
    pub listen: SocketAddr,
    pub ui: Ui,
    /// The shared token: shares and the read-only sessions API always, and the full UI too
    /// unless `devices` is set.
    pub token: String,
    /// Desktop Browser access: the full UI takes a paired device's credential instead of
    /// `token`, and the pairing routes are served.
    pub devices: Option<Arc<Devices>>,
}

#[derive(Clone)]
struct Ctx {
    state: AppState,
    events: Events,
    ui: Arc<Ui>,
    token: Arc<str>,
    devices: Option<Arc<Devices>>,
    /// The Browser access listener this router serves (`Devices::live`); 0 for patchbayd.
    epoch: u64,
}

/// WS_MAX_MESSAGE >= base64(attachments::MAX_FILE_BYTES) + JSON envelope (test `ws_limit_covers_the_attachment_cap`).
/// Largest legitimate frame: an attachment upload (`attachments::MAX_FILE_BYTES`, 20 MiB) as base64
/// in one JSON text frame is about 26.7 MiB. tungstenite checks the declared length against this
/// before buffering, so an oversize frame is refused from its header.
const WS_MAX_MESSAGE: usize = 28 * 1024 * 1024;
/// Connections one non-loopback IP may hold open (they are unauthenticated until a WebSocket
/// upgrade, which ends the HTTP connection). Loopback is exempt.
const PRE_AUTH_SLOTS: usize = 8;
/// All non-loopback sources together; the per-source cap alone lets many sources fill the process.
/// shortcut: many distinct LAN hosts or /64s can still fill this (LAN/VPN only), raise or shed by age if it bites.
const PRE_AUTH_TOTAL: usize = 256;
/// A peer gets this long, in total, to send each request head; trickling bytes does not extend it.
/// Covers the upgrade request too, so nothing waits unauthenticated for longer.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A request must produce its response within this; a body that never arrives is cut here.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Once a response has started, an HTTP connection (not a WebSocket) is cut when no byte of it has
/// been written for this long, so a peer that stops reading cannot hold a slot, while a long
/// download on a slow link that keeps moving is never cut. Before the first byte the header and
/// request timeouts above apply.
const WRITE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Subprotocol the server selects; the credential rides in a second one (`AUTH_PROTOCOL_PREFIX`).
const WS_PROTOCOL: &str = "patchbay.v1";
const AUTH_PROTOCOL_PREFIX: &str = "patchbay.auth.";
/// A `/pair/claim` body is `{"secret": ...}` or `{"code": ...}`.
const PAIR_BODY_MAX: usize = 4096;

pub async fn serve(state: AppState, events: Events, cfg: Config) -> Result<()> {
    let listen = cfg.listen;
    let app = router(state, events, cfg);
    // A wildcard `--listen` binds only private, VPN and loopback addresses, never a public one
    // (`net_bind`); the interface list is re-read every `RESCAN`. A failed first bind is fatal.
    let mut binder = Binder::new(listen);
    let slots = Slots::default();
    let mut first = true;
    let mut retry = BindRetry::new();
    let mut warned: Option<String> = None;
    loop {
        let synced = binder
            .sync(|listener| {
                let app = app.clone();
                let slots = slots.clone();
                tokio::spawn(async move {
                    serve_listener(listener, app, slots.clone()).await;
                })
            })
            .await;
        let missed = binder.missed(&synced);
        match synced {
            Ok(()) => warned = None,
            Err(e) if first => return Err(e.context(format!("listening on {listen}"))),
            Err(e) => {
                // Once per change, not at every (now quicker) retry.
                let msg = format!("{e:#}");
                if warned.as_ref() != Some(&msg) {
                    tracing::warn!("web UI: {msg}");
                    warned = Some(msg);
                }
            }
        }
        first = false;
        tokio::time::sleep(retry.wait(missed)).await;
    }
}

/// Per-source count of open pre-upgrade connections (`PRE_AUTH_SLOTS`; a source is an IPv4
/// address or an IPv6 /64) plus a ceiling over all non-loopback sources (`PRE_AUTH_TOTAL`).
#[derive(Clone)]
pub(crate) struct Slots(Arc<Mutex<HashMap<IpAddr, usize>>>, bool);

struct Slot(Slots, IpAddr);

impl Default for Slots {
    fn default() -> Self {
        Slots(Default::default(), true)
    }
}

impl Slots {
    /// Tests count loopback too, so the cap can be driven end to end from 127.0.0.1.
    #[cfg(test)]
    fn counting_loopback() -> Self {
        Slots(Default::default(), false)
    }
    /// None when the source already holds `PRE_AUTH_SLOTS` or the ceiling is reached; loopback
    /// always gets a free pass.
    fn take(&self, ip: IpAddr) -> Option<Option<Slot>> {
        let ip = ip.to_canonical();
        if self.1 && ip.is_loopback() {
            return Some(None);
        }
        let ip = match ip {
            // One host can rotate through its whole /64 (privacy addresses): count the prefix.
            IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !(u64::MAX as u128)).into()),
            v4 => v4,
        };
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if m.values().sum::<usize>() >= PRE_AUTH_TOTAL || m.get(&ip).is_some_and(|n| *n >= PRE_AUTH_SLOTS) {
            return None;
        }
        *m.entry(ip).or_default() += 1;
        Some(Some(Slot(self.clone(), ip)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut m = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

/// `axum::serve` with what it lacks: a header-read timeout (slowloris), a deadline on each request
/// until its response starts (a stalled body), and a per-IP cap on connections. A connection holds
/// its slot until it ends or upgrades; an upgrade only succeeds after the token check, so the slot
/// is a pre-auth slot. Every response but a 101 says `Connection: close`, so a finished request
/// does not park an unauthenticated connection; browsers just open a new one per request.
pub(crate) async fn serve_listener(listener: tokio::net::TcpListener, app: Router, slots: Slots) {
    serve_listener_for(listener, app, slots, WRITE_IDLE_TIMEOUT, REQUEST_TIMEOUT).await
}

/// `serve_listener` with the write-idle and request timeouts as parameters (a test shortens them).
async fn serve_listener_for(listener: tokio::net::TcpListener, app: Router, slots: Slots, idle: Duration, request: Duration) {
    use hyper_util::rt::{TokioIo, TokioTimer};
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                // EMFILE and friends: back off instead of spinning.
                tracing::warn!("web UI accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        // Over the cap: drop the socket before reading a byte.
        let Some(slot) = slots.take(peer.ip()) else { continue };
        let app = app
            .clone()
            .layer(axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| async move {
                let mut res = tokio::time::timeout(request, next.run(req))
                    .await
                    .unwrap_or_else(|_| (StatusCode::REQUEST_TIMEOUT, "request timed out").into_response());
                // `keep_alive(false)` would also strip a 101's `Connection: Upgrade`, so close per response.
                if res.status() != StatusCode::SWITCHING_PROTOCOLS {
                    res.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
                }
                res
            }))
            .layer(axum::Extension(axum::extract::ConnectInfo(peer)));
        tokio::spawn(async move {
            // A peer that stops reading a response is cut once nothing has been written for `idle`.
            // The connection future ends at an upgrade, so a WebSocket lives on.
            let progress = Arc::new(WriteProgress::default());
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(TokioIo::new(WriteWatch { inner: stream, progress: progress.clone() }), hyper_util::service::TowerToHyperService::new(app))
                .with_upgrades();
            tokio::select! {
                _ = conn => {}
                _ = progress.idle_for(idle) => {}
            }
            drop(slot);
        });
    }
}

/// When the last byte of a response was written, as milliseconds since the first one (0 = none yet).
#[derive(Default)]
struct WriteProgress {
    started: std::sync::OnceLock<std::time::Instant>,
    last_ms: std::sync::atomic::AtomicU64,
}

impl WriteProgress {
    fn wrote(&self) {
        let start = *self.started.get_or_init(std::time::Instant::now);
        let ms = (start.elapsed().as_millis() as u64).max(1);
        self.last_ms.store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// Resolves once a response has started and then `idle` passes without a write. Pending while no
    /// byte has been written: that phase is bounded by the header and request timeouts.
    async fn idle_for(&self, idle: Duration) {
        loop {
            let wait = match self.started.get() {
                None => idle,
                Some(start) => {
                    let last = Duration::from_millis(self.last_ms.load(std::sync::atomic::Ordering::Relaxed));
                    let quiet = start.elapsed().saturating_sub(last);
                    if quiet >= idle {
                        return;
                    }
                    idle - quiet
                }
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// The socket, noting every write that moved bytes.
struct WriteWatch {
    inner: tokio::net::TcpStream,
    progress: Arc<WriteProgress>,
}

impl tokio::io::AsyncRead for WriteWatch {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for WriteWatch {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        let r = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if matches!(r, std::task::Poll::Ready(Ok(n)) if n > 0) {
            self.progress.wrote();
        }
        r
    }

    fn poll_write_vectored(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, bufs: &[std::io::IoSlice<'_>]) -> std::task::Poll<std::io::Result<usize>> {
        let r = std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if matches!(r, std::task::Poll::Ready(Ok(n)) if n > 0) {
            self.progress.wrote();
        }
        r
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The web UI's routes: the socket, shares, the sessions API and the frontend.
pub fn router(state: AppState, events: Events, cfg: Config) -> Router {
    // The read-only session-status route (pb-20261110-04), built before the state moves into
    // the context below: the same handler the desktop app's share server serves, on the same
    // token file, so one discovery path covers a daemon-only, app-only or both-running host.
    let surface = if cfg.devices.is_some() { crate::session_status::APP } else { crate::session_status::DAEMON };
    let status = crate::session_status::router(state.clone(), cfg.token.clone(), surface);
    let epoch = cfg.devices.as_ref().map_or(0, |d| d.epoch());
    let ctx = Ctx { state, events, ui: Arc::new(cfg.ui), token: cfg.token.into(), devices: cfg.devices, epoch };
    // Share tokens are opaque capabilities; this route takes no path argument, so there is nothing
    // to traverse. It is registered before the static fallback so `/share/<token>` is never treated
    // as a UI asset. The sandbox CSP lives in `shares.rs`.
    let mut app = Router::new()
        .route("/ws", get(ws))
        // Phase 1: a share owned by THIS node, fetched by its bare token.
        .route("/share/{token}", get(share_file))
        // Phase 2: gateway proxy. The node id in the URL names the owner; the gateway relays
        // only the opaque token to that node over the mesh and enforces validity there.
        .route("/share/{node_id}/{token}", get(share_proxy));
    if ctx.devices.is_some() {
        app = app
            .route("/pair/info", get(|| async { r#"{"pairing":true}"# }))
            // Unauthenticated: a claim is a few bytes, so a bigger body is refused before it is read.
            .route("/pair/claim", post(pair_claim).layer(axum::extract::DefaultBodyLimit::max(PAIR_BODY_MAX)))
            .route("/pair/poll/{claim}", get(pair_poll));
    }
    let gate = ctx.devices.clone();
    let app = app.fallback(get(static_file)).with_state(ctx).merge(status);
    match gate {
        // Switching Browser access off or restarting it cuts this listener's kept-alive
        // connections: their next request, of any route, is refused and the connection closed.
        Some(devices) => app.layer(axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| {
            let live = devices.live(epoch);
            async move {
                if live {
                    next.run(req).await
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, [(header::CONNECTION, "close")], "Browser access is off").into_response()
                }
            }
        })),
        None => app,
    }
}

/// The credential of an upgrade request: `Authorization: Bearer`, else the `patchbay.auth.<hex>`
/// subprotocol (the only place a browser can put one).
fn credential(headers: &HeaderMap) -> Option<String> {
    if let Some(t) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) {
        return Some(t.to_owned());
    }
    let offered = headers.get(header::SEC_WEBSOCKET_PROTOCOL)?.to_str().ok()?;
    let hex = offered.split(',').map(str::trim).find_map(|p| p.strip_prefix(AUTH_PROTOCOL_PREFIX))?;
    if hex.len() % 2 != 0 || hex.len() > 1024 {
        return None;
    }
    let bytes = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect::<Option<Vec<_>>>()?;
    String::from_utf8(bytes).ok()
}

/// Origin, then the token, then the upgrade: an unauthenticated peer never gets a socket, so no
/// frame of theirs is ever buffered. The 403 and 401 are final; `webBackend.ts` stops retrying on them.
async fn ws(State(ctx): State<Ctx>, headers: HeaderMap, upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>) -> Response {
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin WebSocket refused").into_response();
    }
    let Some(device_id) = credential(&headers).and_then(|c| sign_in(&ctx, &c)) else {
        return (StatusCode::UNAUTHORIZED, "wrong or missing token (reload the page if it is right)").into_response();
    };
    match upgrade {
        Ok(u) => upgrade_signed_in(ctx, u, device_id),
        Err(r) => r.into_response(),
    }
}

/// The upgrade of a socket whose credential was already accepted. Selects only `WS_PROTOCOL`, so
/// the credential-bearing subprotocol is never echoed back.
fn upgrade_signed_in(ctx: Ctx, upgrade: WebSocketUpgrade, device_id: String) -> Response {
    upgrade
        .protocols([WS_PROTOCOL])
        .max_message_size(WS_MAX_MESSAGE)
        .max_frame_size(WS_MAX_MESSAGE)
        .on_upgrade(move |socket| conn(ctx, socket, device_id))
}

/// The id of the device that `given` signs in (empty for the shared token on a daemon). With
/// Browser access the shared token opens nothing here: only a paired device's credential does.
fn sign_in(ctx: &Ctx, given: &str) -> Option<String> {
    match &ctx.devices {
        Some(d) => d.authenticate(given).filter(|_| d.live(ctx.epoch)),
        None => token_matches(given, &ctx.token).then(String::new),
    }
}

/// A page on another site must not drive this one through the visitor's browser. Browsers always
/// send `Origin` on WebSocket upgrades; its host must be the one the page was served from.
fn same_origin(headers: &HeaderMap) -> bool {
    // NEVER add `x-patchbay-origin` to any Access-Control-Allow-Headers: it must stay something only
    // same-origin scripts (which cannot be tricked into it cross-site) can send.
    // `x-patchbay-origin` is the client's own probe (webBackend.ts `refusal`): a same-origin fetch
    // sends no Origin, so it names its page origin here. A socket upgrade cannot carry it.
    let origin = headers.get(header::ORIGIN).or_else(|| headers.get("x-patchbay-origin"));
    let Some(origin) = origin.and_then(|v| v.to_str().ok()) else {
        // Not a browser (a script or CLI): the token still guards it.
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    origin.split_once("://").is_some_and(|(_, h)| h == host)
}

async fn conn(ctx: Ctx, socket: WebSocket, device_id: String) {
    let (mut sink, stream) = socket.split();
    // Subscribed first, then re-checked: a remove or switch-off racing the upgrade cannot slip between.
    let mut kicked = ctx.devices.as_ref().map(|d| d.subscribe_kick());
    // A revoke between `ws` signing this device in and the subscription above was not heard: look again.
    if ctx.devices.as_ref().is_some_and(|d| !d.authorized(&device_id, ctx.epoch)) {
        let _ = sink.close().await;
        return;
    }

    // Removing a device, rotating all, or switching Browser access off cuts live sockets too.
    let events = ctx.events.subscribe();
    // Sees its turns end, also after the browser hangs up.
    let turns = TurnLog::default();
    turns.attach(ctx.events.subscribe());
    let observer = { let turns = turns.clone(); tokio::spawn(async move { turns.pump().await }) };
    let (tx, mut rx) = mpsc::unbounded_channel::<Arc<str>>();
    let _ = tx.send(ready_frame(&ctx.state));
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(Message::Text(m.to_string().into())).await.is_err() {
                break;
            }
        }
    });
    // Each command is admitted only while its device is still paired and Browser access still on.
    let admitted = |ctx: &Ctx| ctx.devices.as_ref().is_none_or(|d| d.authorized(&device_id, ctx.epoch));
    let incoming = stream
        .take_while(|m| std::future::ready(m.is_ok()))
        .take_while(|_| std::future::ready(admitted(&ctx)))
        .filter_map(|m| {
            std::future::ready(match m {
                Ok(Message::Text(t)) => Some(t.as_str().to_owned()),
                _ => None,
            })
        });
    let incoming = std::pin::pin!(incoming);
    let session = serve_session(ctx.state.clone(), crate::api::Caller::Web, events, incoming, tx, turns.clone());
    // Biased: a revoke that is ready wins over a command frame that is ready.
    let running = tokio::select! {
        biased;
        _ = wait_kick(&mut kicked, &device_id) => None,
        r = session => Some(r),
    };
    writer.abort();
    // A browser that hung up keeps its running commands and turns only until it is revoked.
    let mut kick_seen = running.is_none();
    if let Some(mut running) = running {
        tokio::select! {
            biased;
            _ = wait_kick(&mut kicked, &device_id) => kick_seen = true,
            _ = async { while running.join_next().await.is_some() {} } => {}
        }
    }
    // Turns outlive the commands that started them: watch them until they end or it is revoked.
    loop {
        // A kick that is only a lag does not name this device: it stays authorized, so its turns go on.
        if std::mem::take(&mut kick_seen) && !admitted(&ctx) {
            turns.revoke(&ctx.state).await;
            break;
        }
        if turns.is_idle() {
            break;
        }
        tokio::select! {
            biased;
            _ = wait_kick(&mut kicked, &device_id) => kick_seen = true,
            _ = turns.idle() => break,
        }
    }
    observer.abort();
}

/// Resolves when this device is removed, Browser access is switched off, or kicks may have been missed.
async fn wait_kick(kicked: &mut Option<broadcast::Receiver<Option<String>>>, device_id: &str) {
    let Some(rx) = kicked.as_mut() else { return std::future::pending().await };
    loop {
        match rx.recv().await {
            Ok(None) => return,
            Ok(Some(id)) if id == device_id => return,
            // Missed kicks may have named this device: close; the browser signs in again.
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Ok(Some(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return std::future::pending().await,
        }
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], body.to_string())
        .into_response()
}

/// A browser presents the QR secret or the short code. Possession of the desktop's Settings
/// screen is the approval, so a good secret is accepted at once; the desktop then names the device.
async fn pair_claim(State(ctx): State<Ctx>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let Some(devices) = ctx.devices.as_ref().filter(|_| same_origin(&headers)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let v: Value = serde_json::from_slice(&body).unwrap_or_default();
    let given = v["secret"].as_str().or(v["code"].as_str()).unwrap_or_default();
    let ua = headers.get(header::USER_AGENT).and_then(|h| h.to_str().ok()).unwrap_or_default();
    match devices.claim(given, ua) {
        Ok(claim) => json_response(StatusCode::OK, json!({ "claim": claim })),
        Err(ClaimError::Wrong) => json_response(StatusCode::FORBIDDEN, json!({ "error": "That code isn't right." })),
        Err(ClaimError::Closed) => json_response(
            StatusCode::GONE,
            json!({ "error": "Pairing isn't open. On the computer, choose Pair device again." }),
        ),
    }
}

async fn pair_poll(State(ctx): State<Ctx>, AxumPath(claim): AxumPath<String>) -> Response {
    let Some(devices) = &ctx.devices else { return StatusCode::NOT_FOUND.into_response() };
    match devices.poll(&claim) {
        Poll::Waiting => json_response(StatusCode::OK, json!({ "status": "waiting" })),
        Poll::Paired(credential) => json_response(StatusCode::OK, json!({ "status": "paired", "credential": credential })),
        Poll::Gone => json_response(StatusCode::GONE, json!({ "status": "gone" })),
    }
}

/// GET one explicitly-shared artifact. The high-entropy token is the only authentication; a
/// wrong, expired or revoked token yields 404 with no bytes. All the security-sensitive logic
/// (canonicalization, expiry, sandboxed headers, streaming) is in `shares::handle`, shared with
/// the standalone desktop server so both surfaces behave identically — including the `Accept`
/// negotiation that serves a small HTML error page to browsers instead of an empty body.
async fn share_file(State(ctx): State<Ctx>, AxumPath(token): AxumPath<String>, headers: HeaderMap) -> Response {
    crate::shares::handle(&ctx.state.shares, &token, &headers).await
}

/// Gateway proxy for a share owned by another node (or this one). `GET /share/{node_id}/{token}`
/// forwards ONLY the token to the owning node over the existing mesh connection; that node enforces
/// expiry/revocation and returns the bytes plus the sandboxed/nosniff headers, relayed verbatim.
/// A wrong/expired/revoked token, an offline owner, or an RPC failure is a 404 with no bytes.
async fn share_proxy(
    State(ctx): State<Ctx>,
    AxumPath((node_id, token)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let fetch = crate::shares::gateway_fetch(&ctx.state, &node_id, &token).await;
    crate::shares::into_response(fetch, &headers)
}

async fn static_file(State(ctx): State<Ctx>, req: Request) -> Response {
    let rel = req.uri().path().trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let Some(path) = safe_join(Path::new(""), rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let found = match &*ctx.ui {
        Ui::Dir(dir) => tokio::fs::read(dir.join(&path)).await.ok().map(|b| (b, mime(&path).to_owned())),
        Ui::Assets(get) => get(rel),
    };
    let Some((body, content_type)) = found else { return StatusCode::NOT_FOUND.into_response() };
    let mut res = body.into_response();
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    // Vite fingerprints everything under assets/; index.html must always be fresh.
    let cache = if rel.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    res
}

/// `root/rel`, refusing anything that could step outside `root`.
fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(root.join(rel))
}

fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    fn state(tag: &str) -> (AppState, crate::test_support::TestDir) {
        let dir = crate::test_support::short_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh =
            crate::mesh::Mesh::new(db.clone(), dir.to_path_buf(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let emit: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        (AppState::new(db, dir.to_path_buf(), mesh, emit), dir)
    }

    fn app(tag: &str, with_devices: bool) -> (Router, Option<Arc<Devices>>, crate::test_support::TestDir) {
        let (st, dir) = state(tag);
        let devices = with_devices.then(|| {
            let d = Devices::load(&dir);
            d.open();
            Arc::new(d)
        });
        let ui: crate::browser_access::Assets = Arc::new(|p| (p == "index.html").then(|| (b"<html>".to_vec(), "text/html".into())));
        let cfg = Config { listen: "127.0.0.1:0".parse().unwrap(), ui: Ui::Assets(ui), token: "sharedtoken".into(), devices: devices.clone() };
        (router(st, tokio::sync::broadcast::channel(4).0, cfg), devices, dir)
    }

    async fn send(app: &Router, method: &str, uri: &str, body: &str, bearer: Option<&str>) -> (StatusCode, Value) {
        let mut b = axum::http::Request::builder().method(method).uri(uri);
        if let Some(t) = bearer {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let res = app.clone().oneshot(b.body(Body::from(body.to_owned())).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn pairing_over_http_and_the_shared_token_stays_out_of_the_ui() {
        let (app, devices, _dir) = app("browser-pair", true);
        let devices = devices.unwrap();
        assert_eq!(send(&app, "GET", "/pair/info", "", None).await.1["pairing"], true);
        // Nothing is open yet, and a wrong guess is refused.
        assert_eq!(send(&app, "POST", "/pair/claim", r#"{"code":"AAAAAAAA"}"#, None).await.0, StatusCode::GONE);
        let p = devices.start_pairing();
        assert_eq!(send(&app, "POST", "/pair/claim", r#"{"code":"AAAAAAAA"}"#, None).await.0, StatusCode::FORBIDDEN);
        let (status, claimed) = send(&app, "POST", "/pair/claim", &format!(r#"{{"secret":"{}"}}"#, p.secret), None).await;
        assert_eq!(status, StatusCode::OK);
        let uri = format!("/pair/poll/{}", claimed["claim"].as_str().unwrap());
        assert_eq!(send(&app, "GET", &uri, "", None).await.1["status"], "waiting");
        devices.finish("Safari on iPad").unwrap();
        let (_, paired) = send(&app, "GET", &uri, "", None).await;
        let credential = paired["credential"].as_str().unwrap().to_owned();
        assert_eq!(send(&app, "GET", &uri, "", None).await.0, StatusCode::GONE, "handed over once");

        let (ctx_state, _ctx_dir) = state("browser-ctx");
        let ctx = Ctx {
            state: ctx_state,
            events: tokio::sync::broadcast::channel(4).0,
            ui: Arc::new(Ui::Dir(PathBuf::new())),
            token: "sharedtoken".into(),
            devices: Some(devices.clone()),
            epoch: devices.epoch(),
        };
        assert!(sign_in(&ctx, &credential).is_some(), "a paired device signs in");
        assert!(sign_in(&ctx, "sharedtoken").is_none(), "the shared token does not open the full UI");
        devices.rotate_all().unwrap();
        assert!(sign_in(&ctx, &credential).is_none(), "rotate signs it out");
        let daemon = Ctx { devices: None, ..ctx };
        assert!(sign_in(&daemon, "sharedtoken").is_some(), "patchbayd keeps its shared token");
    }

    /// A cancellable command (`ipc::server::CANCELLABLE`) still running when its device is removed,
    /// or Browser access is switched off, is cancelled: no reply comes, also when the browser hung
    /// up first. Tests count `discover_models` as cancellable because it can be stalled: a provider
    /// that accepts and never answers shows the request being dropped.
    #[tokio::test]
    async fn revoking_a_device_cancels_its_running_commands() {
        use futures::{SinkExt, StreamExt};
        use tokio::io::AsyncReadExt;
        use tokio_tungstenite::tungstenite::Message as Ws;
        for (disable, hang_up_first) in [(false, false), (true, false), (false, true)] {
            let (st, dir) = state(&format!("browser-inflight-{disable}-{hang_up_first}"));
            let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider: crate::db::Provider = serde_json::from_value(json!({
                "id": "hang", "name": "hang", "kind": "openai_chat",
                "baseUrl": format!("http://{}/v1", hang.local_addr().unwrap()),
            }))
            .unwrap();
            st.db.upsert_provider(&provider, Some("k")).unwrap();
            let devices = Arc::new(Devices::load(&dir));
            devices.open();
            let p = devices.start_pairing();
            let claim = devices.claim(&p.secret, "ua").unwrap();
            devices.finish("iPad").unwrap();
            let Poll::Paired(credential) = devices.poll(&claim) else { panic!("not paired") };
            let ui: crate::browser_access::Assets = Arc::new(|_| None);
            let cfg = Config { listen: "127.0.0.1:0".parse().unwrap(), ui: Ui::Assets(ui), token: "t".into(), devices: Some(devices.clone()) };
            let app = router(st, tokio::sync::broadcast::channel(4).0, cfg);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/ws", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let mut ws = dial(&url, &credential).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().to_text().unwrap().contains("\"ready\""));
            ws.send(Ws::text(json!({ "id": 1, "cmd": "discover_models", "args": { "providerId": "hang" } }).to_string()))
                .await
                .unwrap();
            let (mut held, _) = tokio::time::timeout(Duration::from_secs(5), hang.accept()).await.unwrap().unwrap();
            if hang_up_first {
                ws.close(None).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            if disable {
                devices.close();
            } else {
                devices.remove(&devices.list()[0]["id"].as_str().unwrap().to_owned()).unwrap();
            }
            let mut buf = [0u8; 4096];
            let dropped = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match held.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
            .await;
            assert!(dropped.is_ok(), "the revoked device's request is still running (disable={disable}, hung up={hang_up_first})");
            while !hang_up_first && let Ok(Some(Ok(m))) = tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
                assert!(!m.to_text().unwrap_or_default().contains("\"id\":1"), "a revoked device got a reply: {m}");
            }
        }
    }

    /// A chat stream a browser started (send_chat_message returns at once) is stopped when its
    /// device is removed or Browser access is switched off, also when the browser hung up first.
    /// The provider accepts and never answers, so the request being dropped shows the stop.
    #[tokio::test]
    async fn revoking_a_device_stops_its_chat_streams() {
        use futures::SinkExt;
        use tokio::io::AsyncReadExt;
        use tokio_tungstenite::tungstenite::Message as Ws;
        for (disable, hang_up_first) in [(false, false), (true, false), (false, true)] {
            let (st, dir) = state(&format!("browser-chat-{disable}-{hang_up_first}"));
            let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider: crate::db::Provider = serde_json::from_value(json!({
                "id": "hang", "name": "hang", "kind": "openai_chat",
                "baseUrl": format!("http://{}/v1", hang.local_addr().unwrap()),
            }))
            .unwrap();
            st.db.upsert_provider(&provider, Some("k")).unwrap();
            st.db
                .upsert_model(&crate::db::Model {
                    params_error: None,
                    id: "m".into(),
                    provider_id: "hang".into(),
                    model_id: "x".into(),
                    display_name: "x".into(),
                    vision: false,
                    context_window: None,
                    params: Default::default(),
                })
                .unwrap();
            let conv = st.db.create_conversation(Some("m")).unwrap();
            let devices = Arc::new(Devices::load(&dir));
            devices.open();
            let p = devices.start_pairing();
            let claim = devices.claim(&p.secret, "ua").unwrap();
            devices.finish("iPad").unwrap();
            let Poll::Paired(credential) = devices.poll(&claim) else { panic!("not paired") };
            let ui: crate::browser_access::Assets = Arc::new(|_| None);
            let cfg = Config { listen: "127.0.0.1:0".parse().unwrap(), ui: Ui::Assets(ui), token: "t".into(), devices: Some(devices.clone()) };
            let app = router(st, tokio::sync::broadcast::channel(4).0, cfg);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/ws", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let mut ws = dial(&url, &credential).await.unwrap();
            assert!(futures::StreamExt::next(&mut ws).await.unwrap().unwrap().to_text().unwrap().contains("\"ready\""));
            let args = json!({ "conversationId": conv.id, "modelRef": "m", "text": "hi", "attachmentIds": [], "onEvent": "__CHANNEL__:1" });
            ws.send(Ws::text(json!({ "id": 1, "cmd": "send_chat_message", "args": args }).to_string())).await.unwrap();
            let (mut held, _) = tokio::time::timeout(Duration::from_secs(5), hang.accept()).await.unwrap().unwrap();
            if hang_up_first {
                ws.close(None).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if disable {
                devices.close();
            } else {
                devices.remove(&devices.list()[0]["id"].as_str().unwrap().to_owned()).unwrap();
            }
            let mut buf = [0u8; 4096];
            let dropped = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match held.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
            .await;
            assert!(dropped.is_ok(), "the revoked device's chat stream is still running (disable={disable}, hung up={hang_up_first})");
        }
    }

    /// A turn a browser queued with `code_prompt` (the command returns once it is queued) is
    /// cancelled when the device is removed or Browser access is switched off, also after the
    /// browser hung up; a live browser's turn is not touched.
    #[tokio::test]
    async fn revoking_a_device_cancels_its_agent_turns() {
        use crate::code::acp::{AgentCmd, Delivery};
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as Ws;
        for (disable, hang_up_first) in [(false, false), (true, false), (false, true)] {
            let (st, dir) = state(&format!("browser-turn-{disable}-{hang_up_first}"));
            let session = st.db.create_code_session(&dir.to_string_lossy(), None, "patchbay", "default").unwrap().id;
            let mut agent = st.code.attach_test_agent(&session);
            let (cancelled, mut cancels) = tokio::sync::mpsc::unbounded_channel::<()>();
            tokio::spawn(async move {
                while let Some(cmd) = agent.recv().await {
                    match cmd {
                        AgentCmd::Prompt { reply: Some(r), .. } => {
                            let _ = r.send(Ok(Delivery::Sent));
                        }
                        AgentCmd::Cancel => {
                            let _ = cancelled.send(());
                        }
                        _ => {}
                    }
                }
            });
            let devices = Arc::new(Devices::load(&dir));
            devices.open();
            let p = devices.start_pairing();
            let claim = devices.claim(&p.secret, "ua").unwrap();
            devices.finish("iPad").unwrap();
            let Poll::Paired(credential) = devices.poll(&claim) else { panic!("not paired") };
            let ui: crate::browser_access::Assets = Arc::new(|_| None);
            let cfg = Config { listen: "127.0.0.1:0".parse().unwrap(), ui: Ui::Assets(ui), token: "t".into(), devices: Some(devices.clone()) };
            let app = router(st, tokio::sync::broadcast::channel(4).0, cfg);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/ws", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let mut ws = dial(&url, &credential).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().to_text().unwrap().contains("\"ready\""));
            let args = json!({ "id": session, "text": "go", "attachmentIds": [] });
            ws.send(Ws::text(json!({ "id": 1, "cmd": "code_prompt", "args": args }).to_string())).await.unwrap();
            loop {
                let m = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
                if m.to_text().unwrap_or_default().contains("\"id\":1") {
                    assert!(m.to_text().unwrap().contains("\"ok\""), "{m}");
                    break;
                }
            }
            assert!(cancels.try_recv().is_err(), "a live browser's turn is not cancelled");
            if hang_up_first {
                ws.close(None).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if disable {
                devices.close();
            } else {
                devices.remove(&devices.list()[0]["id"].as_str().unwrap().to_owned()).unwrap();
            }
            let stopped = tokio::time::timeout(Duration::from_secs(5), cancels.recv()).await;
            assert!(stopped.is_ok(), "the revoked device's agent turn was not cancelled (disable={disable}, hung up={hang_up_first})");
        }
    }

    #[tokio::test]
    async fn a_live_socket_needs_a_device_and_is_cut_when_it_is_removed() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as Ws;
        let (app, devices, _dir) = app("browser-ws", true);
        let devices = devices.unwrap();
        let p = devices.start_pairing();
        let claim = devices.claim(&p.secret, "ua").unwrap();
        devices.finish("iPad").unwrap();
        let Poll::Paired(credential) = devices.poll(&claim) else { panic!("not paired") };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        async fn first<S: futures::Stream<Item = Result<Ws, tokio_tungstenite::tungstenite::Error>> + Unpin>(
            ws: &mut S,
        ) -> String {
            ws.next().await.unwrap().unwrap().into_text().unwrap().to_string()
        }
        assert!(dial(&url, "sharedtoken").await.is_err(), "the shared token does not open the UI");

        let mut ws = dial(&url, &credential).await.unwrap();
        assert!(first(&mut ws).await.contains("\"ready\""));
        devices.remove(&devices.list()[0]["id"].as_str().unwrap().to_owned()).unwrap();
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(m)) = ws.next().await {
                if m.is_close() {
                    break;
                }
            }
        })
        .await;
        assert!(end.is_ok(), "removing a device closes its live socket");
    }

    /// Switching Browser access off is a kill switch: the live socket closes, a kept-alive HTTP
    /// connection is refused on its next request, and the credential no longer signs in.
    #[tokio::test]
    async fn switching_browser_access_off_cuts_live_connections_and_refuses_sign_in() {
        use futures::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message as Ws;
        let (app, devices, _dir) = app("browser-off", true);
        let devices = devices.unwrap();
        let p = devices.start_pairing();
        let claim = devices.claim(&p.secret, "ua").unwrap();
        devices.finish("iPad").unwrap();
        let Poll::Paired(credential) = devices.poll(&claim) else { panic!("not paired") };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("ws://{addr}/ws");

        let mut ws = dial(&url, &credential).await.unwrap();
        assert!(ws.next().await.unwrap().unwrap().to_text().unwrap().contains("\"ready\""));
        async fn get(c: &mut tokio::net::TcpStream) -> String {
            c.write_all(b"GET /pair/info HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
            let mut buf = [0u8; 1024];
            let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf)).await.unwrap().unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }
        let mut kept = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert!(get(&mut kept).await.starts_with("HTTP/1.1 200"), "the kept-alive connection works while on");

        devices.close();
        let end = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(m)) = ws.next().await {
                if m.is_close() {
                    break;
                }
            }
        })
        .await;
        assert!(end.is_ok(), "switching off closes the live socket");
        let refused = get(&mut kept).await;
        assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
        assert!(refused.to_ascii_lowercase().contains("connection: close"), "{refused}");
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(5), kept.read(&mut buf)).await.unwrap().unwrap_or(0);
        assert_eq!(n, 0, "and the connection is closed");

        // Switched on again under a new listener, this one's connections stay refused.
        devices.open();
        let refused = tokio::net::TcpStream::connect(addr).await;
        if let Ok(mut c) = refused {
            assert!(get(&mut c).await.starts_with("HTTP/1.1 503"));
        }
    }

    struct NoHooks;
    impl crate::DesktopHooks for NoHooks {
        fn validate_shortcut(&self, _: &str) -> std::result::Result<(), String> {
            Ok(())
        }
        fn set_quick_shortcut(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn apply_title_bar(&self, _: &str) {}
    }

    /// On the desktop (`DesktopHooks` set) a paired browser is the full UI: commands off the app
    /// socket's list run and app events arrive. Browser access itself stays the desktop window's,
    /// on the desktop's web socket and on patchbayd's alike.
    #[tokio::test]
    async fn a_web_socket_runs_the_ui_but_never_manages_browser_access() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as Ws;
        async fn next<S: futures::Stream<Item = Result<Ws, tokio_tungstenite::tungstenite::Error>> + Unpin>(ws: &mut S) -> Value {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
            serde_json::from_str(m.to_text().unwrap()).unwrap()
        }
        for with_devices in [true, false] {
            let (st, dir) = state(if with_devices { "browser-caller-1" } else { "browser-caller-2" });
            if with_devices {
                let _ = st.desktop.set(Arc::new(NoHooks));
            }
            let devices = with_devices.then(|| {
            let d = Devices::load(&dir);
            d.open();
            Arc::new(d)
        });
            let auth = match &devices {
                Some(d) => {
                    let p = d.start_pairing();
                    let claim = d.claim(&p.secret, "ua").unwrap();
                    d.finish("iPad").unwrap();
                    let Poll::Paired(c) = d.poll(&claim) else { panic!("not paired") };
                    c
                }
                None => "sharedtoken".to_owned(),
            };
            let events: Events = tokio::sync::broadcast::channel(16).0;
            let ui: crate::browser_access::Assets = Arc::new(|_| None);
            let cfg = Config { listen: "127.0.0.1:0".parse().unwrap(), ui: Ui::Assets(ui), token: "sharedtoken".into(), devices };
            let flagged = st.db.create_code_session(&dir.to_string_lossy(), None, "patchbay", "default").unwrap().id;
            st.db.set_code_session_active_turn(&flagged, Some(crate::db::now_ms())).unwrap();
            let app = router(st.clone(), events.clone(), cfg);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/ws", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let mut ws = dial(&url, &auth).await.unwrap();
            assert_eq!(next(&mut ws).await["ready"], true);
            for (id, cmd) in [(1, "browser_access_status"), (2, "browser_pair_start"), (3, "browser_access_set"), (4, "browser_rotate_all")] {
                ws.send(Ws::text(json!({ "id": id, "cmd": cmd, "args": {} }).to_string())).await.unwrap();
                let r = next(&mut ws).await;
                assert_eq!(r["id"], id);
                assert!(r["err"].as_str().unwrap_or_default().contains("only in the Patchbay app"), "{cmd} ran over the web: {r}");
            }
            // Nor through the generic setting commands: a listen address saved here would bind at the next start.
            let set = json!({ "key": crate::browser_access::LISTEN_KEY, "value": "203.0.113.7:4420" });
            ws.send(Ws::text(json!({ "id": 5, "cmd": "set_setting", "args": set }).to_string())).await.unwrap();
            let r = next(&mut ws).await;
            assert!(r["err"].as_str().unwrap_or_default().contains("only in the Patchbay app"), "{r}");
            ws.send(Ws::text(json!({ "id": 9, "cmd": "list_prompts", "args": {} }).to_string())).await.unwrap();
            let r = next(&mut ws).await;
            assert!(r["ok"].is_array(), "an off-socket-list command runs for a browser: {r}");
            let _ = events.send(r#"{"event":"test://ping","payload":1}"#.into());
            assert_eq!(next(&mut ws).await["event"], "test://ping", "a browser gets app events");

            // Interrupted sessions: the desktop app's window offers them; patchbayd's browser does.
            ws.send(Ws::text(json!({ "id": 10, "cmd": "resume_candidates", "args": {} }).to_string())).await.unwrap();
            let offered = next(&mut ws).await;
            ws.send(Ws::text(json!({ "id": 11, "cmd": "resume_apply", "args": { "checked": [] } }).to_string())).await.unwrap();
            let applied = next(&mut ws).await;
            let flag_kept = st.db.code_session_active_turn(&flagged).unwrap().is_some();
            if st.desktop.get().is_some() {
                assert_eq!(offered["ok"], json!([]), "{offered}");
                assert!(applied["err"].as_str().unwrap_or_default().contains("in the Patchbay app"), "{applied}");
                assert!(flag_kept, "a browser must not clear the window's flag");
                let chans: crate::api::ChanFactory = Arc::new(|_| None);
                let own = crate::api::call(&st, crate::api::Caller::Desktop, "resume_candidates", json!({}), &chans).await.unwrap();
                assert_eq!(own[0]["id"], json!(flagged), "the window is still offered it: {own}");
            } else {
                assert_eq!(offered["ok"][0]["id"], json!(flagged), "{offered}");
                assert_eq!(applied["ok"][0]["action"], json!("skipped"), "{applied}");
                assert!(!flag_kept);
            }
        }
    }

    #[tokio::test]
    async fn a_big_pairing_claim_is_refused_unread() {
        let (app, devices, _dir) = app("browser-claim-size", true);
        devices.unwrap().start_pairing();
        let big = format!(r#"{{"code":"{}"}}"#, "A".repeat(PAIR_BODY_MAX));
        assert_eq!(send(&app, "POST", "/pair/claim", &big, None).await.0, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(send(&app, "POST", "/pair/claim", r#"{"code":"WRONG123"}"#, None).await.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_shared_token_still_serves_the_sessions_api_and_a_daemon_has_no_pair_routes() {
        for with_devices in [true, false] {
            let (app, _, _dir) = app(if with_devices { "browser-api-1" } else { "browser-api-2" }, with_devices);
            assert_eq!(send(&app, "GET", "/api/v1/sessions", "", None).await.0, StatusCode::UNAUTHORIZED);
            assert_eq!(send(&app, "GET", "/api/v1/sessions", "", Some("sharedtoken")).await.0, StatusCode::OK);
            assert_eq!(send(&app, "GET", "/api/v1/teams/board", "", None).await.0, StatusCode::UNAUTHORIZED);
            // The test router records no peer address: the loopback rule fails closed. The live accept
            // loop adds it (`ConnectInfo`), shown here with a loopback and a LAN peer.
            assert_eq!(send(&app, "GET", "/api/v1/teams/board", "", Some("sharedtoken")).await.0, StatusCode::FORBIDDEN);
            for (peer, want) in [("127.0.0.1:9", StatusCode::OK), ("192.168.1.9:9", StatusCode::FORBIDDEN)] {
                let mut r = axum::http::Request::builder().uri("/api/v1/teams/board").header(header::AUTHORIZATION, "Bearer sharedtoken").body(Body::empty()).unwrap();
                r.extensions_mut().insert(axum::extract::ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
                assert_eq!(app.clone().oneshot(r).await.unwrap().status(), want, "{peer}");
            }
            let pair = send(&app, "POST", "/pair/claim", "{}", None).await.0;
            assert_eq!(pair != StatusCode::NOT_FOUND && pair != StatusCode::METHOD_NOT_ALLOWED, with_devices);
        }
    }

    #[test]
    fn paths_stay_inside_the_ui_dir() {
        let root = Path::new("/srv/ui");
        assert_eq!(safe_join(root, "assets/a.js"), Some(PathBuf::from("/srv/ui/assets/a.js")));
        assert_eq!(safe_join(root, "../etc/passwd"), None);
        assert_eq!(safe_join(root, "assets/../../x"), None);
        assert_eq!(safe_join(root, "/etc/passwd"), None);
    }

    #[test]
    fn origin_must_match_host() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:4420"));
        assert!(same_origin(&h));
        h.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:4420"));
        assert!(same_origin(&h));
        h.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(!same_origin(&h));
    }

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::Message as Tm;

    type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

    /// A browser-style sign-in: the credential in the upgrade request's subprotocols.
    async fn dial(url: &str, credential: &str) -> Result<Client, tokio_tungstenite::tungstenite::Error> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let hex: String = credential.bytes().map(|b| format!("{b:02x}")).collect();
        let mut req = url.into_client_request().unwrap();
        req.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&format!("{WS_PROTOCOL}, {AUTH_PROTOCOL_PREFIX}{hex}")).unwrap(),
        );
        Ok(tokio_tungstenite::connect_async(req).await?.0)
    }

    const TOKEN: &str = "test-token";

    /// A real listener on a free loopback port with its own scratch data dir.
    async fn start() -> SocketAddr {
        start_with(WRITE_IDLE_TIMEOUT).await
    }

    async fn start_with(idle: Duration) -> SocketAddr {
        let dir = crate::test_support::short_dir("web-ws");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh = crate::mesh::Mesh::new(db.clone(), dir.to_path_buf(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let emit: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        let state = AppState::new(db, dir.to_path_buf(), mesh, emit);
        let (events, _) = tokio::sync::broadcast::channel(16);
        let ctx = Ctx { state, events, ui: Arc::new(Ui::Dir(PathBuf::new())), token: TOKEN.into(), devices: None, epoch: 0 };
        let app = Router::new().route("/ws", get(ws)).with_state(ctx);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let _dir = dir; // the data folder lives as long as the server
            serve_listener_for(l, app, Slots::counting_loopback(), idle, REQUEST_TIMEOUT).await
        });
        addr
    }

    /// Raw GET /ws with extra header lines; returns the stream and the status line.
    async fn raw(addr: SocketAddr, extra: &str) -> (TcpStream, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        (s, head.lines().next().unwrap_or_default().to_owned())
    }

    fn auth_header() -> String {
        format!("Authorization: Bearer {TOKEN}\r\n")
    }

    async fn authed(addr: SocketAddr) -> Client {
        let mut c = dial(&format!("ws://{addr}/ws"), TOKEN).await.unwrap();
        let ready = c.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(ready.contains("ready"), "{ready}");
        c
    }

    async fn reply_id(c: &mut Client, id: u64) {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(20), c.next()).await.unwrap().unwrap().unwrap();
            if let Ok(t) = m.into_text() {
                if serde_json::from_str::<Value>(&t).is_ok_and(|v| v["id"] == id) {
                    return;
                }
            }
        }
    }

    /// #535's frame cap still applies after the upgrade; the pre-auth constants are this PR's.
    #[test]
    fn the_pre_auth_limits_are_pinned() {
        assert_eq!(WS_MAX_MESSAGE, 28 * 1024 * 1024);
        assert_eq!(PRE_AUTH_SLOTS, 8);
        assert_eq!(HEADER_READ_TIMEOUT, Duration::from_secs(10));
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(30));
        assert_eq!(WRITE_IDLE_TIMEOUT, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn the_token_is_checked_before_the_upgrade() {
        let addr = start().await;
        let (_s, status) = raw(addr, "").await;
        assert!(status.contains("401"), "no token: {status}");
        let (_s, status) = raw(addr, "Authorization: Bearer wrong\r\n").await;
        assert!(status.contains("401"), "wrong token: {status}");
        // A wrong credential in the subprotocol is refused the same way, and no socket exists.
        assert!(matches!(
            dial(&format!("ws://{addr}/ws"), "wrong").await,
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status() == 401
        ));
        let (_s, status) = raw(addr, &auth_header()).await;
        assert!(status.contains("101"), "{status}");
        authed(addr).await;
    }

    /// 403 is final: the browser client reads it and stops retrying.
    #[tokio::test]
    async fn a_cross_origin_upgrade_is_a_403_even_with_the_token() {
        let addr = start().await;
        let (_s, status) = raw(addr, &format!("Origin: https://evil.example\r\n{}", auth_header())).await;
        assert!(status.contains("403"), "{status}");
    }

    #[tokio::test]
    async fn largest_legit_frame_still_works_after_auth() {
        let addr = start().await;
        let mut c = authed(addr).await;
        // 20 MiB attachment as base64 in one frame (~26.7 MiB), the biggest the UI sends.
        let b64 = "A".repeat(20 * 1024 * 1024 / 3 * 4);
        let frame = json!({ "id": 2, "cmd": "no_such_cmd", "args": { "data": b64 } }).to_string();
        assert!(frame.len() < WS_MAX_MESSAGE);
        c.send(Tm::text(frame)).await.unwrap();
        reply_id(&mut c, 2).await;
    }

    #[test]
    fn ws_limit_covers_the_attachment_cap() {
        let b64 = crate::attachments::MAX_FILE_BYTES.div_ceil(3) * 4;
        const ENVELOPE: usize = 64 * 1024; // id, cmd, name and the rest of one command frame
        assert!(WS_MAX_MESSAGE >= b64 + ENVELOPE, "raise WS_MAX_MESSAGE with attachments::MAX_FILE_BYTES");
    }

    #[test]
    fn credential_parses_both_forms_and_rejects_junk() {
        let mut h = HeaderMap::new();
        h.insert(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("patchbay.v1, patchbay.auth.616263"));
        assert_eq!(credential(&h).as_deref(), Some("abc"));
        h.insert(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("patchbay.auth.6"));
        assert_eq!(credential(&h), None);
        h.insert(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("patchbay.auth.zz"));
        assert_eq!(credential(&h), None);
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        assert_eq!(credential(&h).as_deref(), Some("tok"));
    }

    /// Slowloris: a head that never finishes is cut at the deadline, and dribbling bytes does not
    /// move the deadline. Real time (hyper's timer is tokio's, but the socket I/O is real).
    #[tokio::test]
    async fn a_trickled_request_head_is_cut_at_the_deadline() {
        let addr = start().await;
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        let t0 = std::time::Instant::now();
        let mut closed = false;
        while t0.elapsed() < HEADER_READ_TIMEOUT + Duration::from_secs(4) {
            if s.write_all(b"X-a: ").await.is_err() {
                closed = true;
                break;
            }
            let mut b = [0u8; 64];
            if let Ok(Ok(0) | Err(_)) = tokio::time::timeout(Duration::from_millis(500), s.read(&mut b)).await {
                closed = true;
                break;
            }
        }
        assert!(closed, "server held a trickling peer past the deadline");
        assert!(t0.elapsed() >= HEADER_READ_TIMEOUT - Duration::from_secs(1), "cut early: {:?}", t0.elapsed());
    }

    #[test]
    fn ipv6_slots_are_keyed_by_the_64_and_the_total_is_capped() {
        let slots = Slots::default();
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same64: IpAddr = "2001:db8:1:2:aaaa:bbbb:cccc:dddd".parse().unwrap();
        let other64: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        let mut held = Vec::new();
        for i in 0..PRE_AUTH_SLOTS {
            held.push(slots.take(if i % 2 == 0 { a } else { same64 }).unwrap());
        }
        assert!(slots.take(same64).is_none(), "two addresses of one /64 share the 8 slots");
        assert!(slots.take(other64).is_some(), "another /64 is unaffected");
        drop(held);
        // The total: 256 distinct IPv4 sources hold one each; the 257th is refused, loopback is not.
        let held: Vec<_> = (0..PRE_AUTH_TOTAL)
            .map(|i| slots.take(IpAddr::from([10, 1, (i / 250) as u8, (i % 250) as u8 + 1])).unwrap())
            .collect();
        assert!(slots.take("10.9.9.9".parse().unwrap()).is_none(), "connection 257 is refused");
        assert!(slots.take("::1".parse().unwrap()).is_some_and(|s| s.is_none()), "loopback still connects");
        drop(held);
        assert!(slots.take("10.9.9.9".parse().unwrap()).is_some());
    }

    #[test]
    fn slots_are_per_ip_loopback_exempt_and_freed_on_drop() {
        let slots = Slots::default();
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let b: IpAddr = "10.0.0.2".parse().unwrap();
        let held: Vec<_> = (0..PRE_AUTH_SLOTS).map(|_| slots.take(a).unwrap()).collect();
        assert!(slots.take(a).is_none(), "an IP past its cap is refused");
        assert!(slots.take(b).is_some(), "another IP is unaffected");
        assert!(slots.take("::ffff:10.0.0.1".parse().unwrap()).is_none(), "a v4-mapped v6 address is the same IP");
        for _ in 0..100 {
            assert!(slots.take("127.0.0.1".parse().unwrap()).is_some_and(|s| s.is_none()), "loopback is exempt");
        }
        drop(held);
        assert!(slots.take(a).is_some(), "slots come back");
        assert!(slots.0.lock().unwrap().is_empty(), "no leaked entries");
    }

    #[tokio::test]
    async fn the_origin_probe_header_gets_a_403() {
        let addr = start().await;
        let (_s, status) = raw(addr, &format!("x-patchbay-origin: https://evil.example\r\n{}", auth_header())).await;
        assert!(status.contains("403"), "{status}");
        let (_s, status) = raw(addr, &format!("x-patchbay-origin: http://{addr}\r\n{}", auth_header())).await;
        assert!(status.contains("101"), "{status}");
    }

    /// End to end through `serve_listener`: the 9th connection from one IP is dropped unread, also
    /// when the eight are stalled request bodies; a slot frees when its connection ends; and the
    /// server closes after each response, so a finished request does not park a connection.
    #[tokio::test]
    async fn the_connection_cap_holds_for_stalled_bodies_and_frees_on_close() {
        let dir = crate::test_support::short_dir("web-slots");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh = crate::mesh::Mesh::new(db.clone(), dir.to_path_buf(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let emit: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        let ctx = Ctx {
            state: AppState::new(db, dir.to_path_buf(), mesh, emit),
            events: tokio::sync::broadcast::channel(16).0,
            ui: Arc::new(Ui::Dir(PathBuf::new())),
            token: TOKEN.into(),
            devices: None,
            epoch: 0,
        };
        let app = Router::new().route("/ws", get(ws)).route("/claim", post(|_: axum::body::Bytes| async { "ok" })).with_state(ctx);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let slots = Slots::counting_loopback();
        tokio::spawn(serve_listener(l, app, slots.clone()));
        let mut held = Vec::new();
        for _ in 0..PRE_AUTH_SLOTS {
            let mut s = TcpStream::connect(addr).await.unwrap();
            // A full head promising a body that never comes.
            s.write_all(format!("POST /claim HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 10\r\n\r\n").as_bytes()).await.unwrap();
            held.push(s);
        }
        while slots.0.lock().unwrap().values().sum::<usize>() < PRE_AUTH_SLOTS {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut ninth = TcpStream::connect(addr).await.unwrap();
        let mut b = [0u8; 8];
        assert!(matches!(tokio::time::timeout(Duration::from_secs(3), ninth.read(&mut b)).await, Ok(Ok(0) | Err(_))), "ninth was held");
        // Finishing one stalled body ends its request and its connection; the slot comes back.
        let mut first = held.remove(0);
        first.write_all(&[b'x'; 10]).await.unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), first.read_to_end(&mut out)).await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 200"), "server must answer then close");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut again = TcpStream::connect(addr).await.unwrap();
            again.write_all(format!("GET /nope HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).await.unwrap();
            let mut buf = [0u8; 16];
            if matches!(again.read(&mut buf).await, Ok(n) if n > 0) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "slot did not free");
        }
    }

    /// A peer that requests a response and never reads it loses its connection once nothing has been written for the idle timeout.
    /// The body never ends: a finite one (it was 64 MiB) fits the socket buffers of some systems
    /// (Windows loopback), the response then completes and closes the connection on its own.
    #[tokio::test]
    async fn a_stalled_reader_is_cut_and_its_slot_freed() {
        let big = || async {
            let chunk = axum::body::Bytes::from(vec![b'a'; 64 * 1024]);
            axum::body::Body::from_stream(futures::stream::repeat_with(move || Ok::<_, std::convert::Infallible>(chunk.clone())))
        };
        let app = Router::new().route("/big", get(big));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let slots = Slots::counting_loopback();
        tokio::spawn(serve_listener_for(l, app, slots.clone(), Duration::from_secs(1), REQUEST_TIMEOUT));
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET /big HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).await.unwrap();
        // Never read. The slot is held until the idle timeout, then freed.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(slots.0.lock().unwrap().values().sum::<usize>(), 1, "held while the response is stuck");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !slots.0.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "slot not freed after the write-idle timeout");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A download that keeps moving is not cut at the idle timeout, however long it runs: the old
    /// absolute connection deadline cut a slow but live transfer.
    #[tokio::test]
    async fn a_slow_but_progressing_response_is_not_cut() {
        let slow = || async {
            let s = futures::stream::unfold(0u8, |i| async move {
                if i == 8 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
                Some((Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![b'x'; 1024])), i + 1))
            });
            axum::body::Body::from_stream(s)
        };
        let app = Router::new().route("/slow", get(slow));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        // 8 chunks 400 ms apart: 3.2 s in all, with the idle timeout at 1 s.
        tokio::spawn(serve_listener_for(l, app, Slots::counting_loopback(), Duration::from_secs(1), REQUEST_TIMEOUT));
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET /slow HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut out)).await.unwrap().unwrap();
        let body = out.windows(4).position(|w| w == b"\r\n\r\n").map_or(&[][..], |i| &out[i + 4..]);
        assert_eq!(body.iter().filter(|b| **b == b'x').count(), 8 * 1024, "cut short: {} bytes", out.len());
    }

    /// The idle timeout is for HTTP responses: an upgraded WebSocket sits silent far longer than it.
    #[tokio::test]
    async fn a_silent_web_socket_outlives_the_http_idle_timeout() {
        let addr = start_with(Duration::from_secs(1)).await;
        let mut c = authed(addr).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        c.send(Tm::Ping(vec![7].into())).await.unwrap();
        let m = tokio::time::timeout(Duration::from_secs(5), c.next()).await.expect("no reply: cut").unwrap().unwrap();
        assert!(matches!(m, Tm::Pong(_)), "{m:?}");
    }

    /// Before any byte of a response is written the write-idle timer is not running; the request
    /// timeout bounds that phase, so a request whose body never arrives cannot hold a slot (the
    /// 300 s connection deadline used to be the only bound on it).
    #[tokio::test]
    async fn a_request_whose_body_never_arrives_is_cut_by_the_request_timeout() {
        let app = Router::new().route("/claim", post(|_: axum::body::Bytes| async { "ok" }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let slots = Slots::counting_loopback();
        // Idle timeout far longer than the test: only the request timeout can free the slot.
        tokio::spawn(serve_listener_for(l, app, slots.clone(), Duration::from_secs(600), Duration::from_secs(1)));
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("POST /claim HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 100\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(8), s.read_to_end(&mut out)).await.expect("held open").ok();
        assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 408"), "{}", String::from_utf8_lossy(&out));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !slots.0.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "slot not freed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A response that goes quiet part way is cut after the idle timeout, not held open.
    #[tokio::test]
    async fn a_response_that_stalls_part_way_is_cut() {
        let stall = || async {
            let s = futures::stream::once(async { Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(b"first")) }).chain(futures::stream::pending());
            axum::body::Body::from_stream(s)
        };
        let app = Router::new().route("/stall", get(stall));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let slots = Slots::counting_loopback();
        tokio::spawn(serve_listener_for(l, app, slots.clone(), Duration::from_secs(1), REQUEST_TIMEOUT));
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET /stall HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = Vec::new();
        // The server closes it: read_to_end returns instead of waiting for a body that never ends.
        tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await.expect("held open").ok();
        assert!(String::from_utf8_lossy(&out).contains("first"));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !slots.0.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "slot not freed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// An upgraded socket no longer holds a pre-auth slot: more than the cap can be signed in at once.
    #[tokio::test]
    async fn signed_in_sockets_do_not_count_against_the_cap() {
        let addr = start().await;
        let mut socks = Vec::new();
        for _ in 0..PRE_AUTH_SLOTS + 4 {
            socks.push(authed(addr).await);
        }
        let (_s, status) = raw(addr, &auth_header()).await;
        assert!(status.contains("101"), "{status}");
    }

    /// The 101 selects only `patchbay.v1`; the credential-bearing subprotocol is never echoed.
    #[tokio::test]
    async fn the_credential_subprotocol_is_not_echoed() {
        let addr = start().await;
        let hex: String = TOKEN.bytes().map(|b| format!("{b:02x}")).collect();
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: {WS_PROTOCOL}, {AUTH_PROTOCOL_PREFIX}{hex}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 1024];
        let n = s.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]).to_lowercase();
        assert!(head.starts_with("http/1.1 101"), "{head}");
        let protos: Vec<_> = head.lines().filter(|l| l.starts_with("sec-websocket-protocol:")).collect();
        assert_eq!(protos, ["sec-websocket-protocol: patchbay.v1"], "{head}");
        assert!(!head.contains(&hex), "credential echoed");
    }

    /// A device removed after its credential was accepted but before the upgrade completes gets a
    /// socket that closes without ever saying `ready` (the recheck in `conn`).
    #[tokio::test]
    async fn a_revoke_between_sign_in_and_upgrade_closes_without_ready() {
        let (st, dir) = state("web-revoke-race");
        let devices = Arc::new(Devices::load(&dir));
        devices.open();
        let p = devices.start_pairing();
        let claim = devices.claim(&p.secret, "ua").unwrap();
        devices.finish("iPad").unwrap();
        let Poll::Paired(cred) = devices.poll(&claim) else { panic!("not paired") };
        let ctx = Ctx {
            state: st,
            events: tokio::sync::broadcast::channel(4).0,
            ui: Arc::new(Ui::Dir(PathBuf::new())),
            token: "t".into(),
            devices: Some(devices.clone()),
            epoch: devices.epoch(),
        };
        async fn racing(State(ctx): State<Ctx>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
            let id = credential(&headers).and_then(|c| sign_in(&ctx, &c)).unwrap();
            // The revoke lands after sign-in, before the upgrade completes.
            ctx.devices.as_ref().unwrap().remove(&id).unwrap();
            upgrade_signed_in(ctx, upgrade, id)
        }
        let app = Router::new().route("/ws", get(racing)).with_state(ctx);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(serve_listener(l, app, Slots::default()));
        let mut ws = dial(&format!("ws://{addr}/ws"), &cred).await.unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("socket stayed open") {
                None | Some(Err(_)) => break,
                Some(Ok(m)) if m.is_close() => break,
                Some(Ok(m)) => assert!(!m.to_text().unwrap_or_default().contains("ready"), "revoked device got ready"),
            }
        }
    }

    /// Both listeners must go through `serve_listener`; a bare `axum::serve` loses the timeout and cap.
    #[test]
    fn both_listeners_use_the_protected_serve() {
        let bare = ["axum::", "serve("].concat();
        let web = include_str!("web.rs");
        assert!(!web[..web.find("#[cfg(test)]").unwrap()].contains(&bare));
        assert!(!include_str!("browser_access.rs").contains(&bare));
        assert!(include_str!("browser_access.rs").contains("serve_listener"));
    }

    /// Once signed in, pings are answered and commands still run.
    #[tokio::test]
    async fn an_authed_socket_survives_pings() {
        let addr = start().await;
        let mut c = authed(addr).await;
        c.send(Tm::Ping(vec![1].into())).await.unwrap();
        c.send(Tm::text(json!({ "id": 7, "cmd": "no_such_cmd", "args": {} }).to_string())).await.unwrap();
        reply_id(&mut c, 7).await;
    }
}
