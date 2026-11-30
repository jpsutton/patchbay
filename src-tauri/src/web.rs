//! The daemon's browser UI: the same frontend as the desktop app, served over HTTP, talking to
//! `api::call` over one WebSocket per tab.
//!
//! Wire format (JSON text frames):
//! - client → server: `{"auth": token}` first, then `{"id": n, "cmd": name, "args": {...}}`;
//! - server → client: `{"ready": true, "version": v}` after auth, `{"id": n, "ok": value}`
//!   or `{"id": n, "err": message}` per command, `{"chan": n, "msg": value}` for a channel passed
//!   as an argument (`__CHANNEL__:n`), `{"chanEnd": n}` once the daemon is done with that
//!   channel, and `{"event": name, "payload": value}` for app events.
//!
//! The command loop is `ipc::server::serve_session`, shared with the desktop app's local socket.
//!
//! Anyone holding the token can run agents and terminals as this user, so the server binds to
//! loopback unless told otherwise, and every socket must present the token before anything else.
//! Even then `0.0.0.0` never reaches a public address; only a public IP named in `--listen` does
//! (`net_bind`).

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::AppState;
use crate::ipc::server::{Events, ready_frame, serve_session};
use crate::ipc::token_matches;
use crate::net_bind::{Binder, RESCAN};

pub struct Config {
    pub listen: SocketAddr,
    /// The built frontend (`dist/`).
    pub ui_dir: PathBuf,
    pub token: String,
}

#[derive(Clone)]
struct Ctx {
    state: AppState,
    events: Events,
    ui_dir: Arc<PathBuf>,
    token: Arc<str>,
    /// Sockets that have not yet presented the token; see `PRE_AUTH_SLOTS`.
    pre_auth: Arc<Semaphore>,
    auth_timeout: Duration,
}

/// WS_MAX_MESSAGE >= base64(attachments::MAX_FILE_BYTES) + JSON envelope (test `ws_limit_covers_the_attachment_cap`).
/// Largest legitimate frame: an attachment upload (`attachments::MAX_FILE_BYTES`, 20 MiB) as base64
/// in one JSON text frame is about 26.7 MiB. tungstenite checks the declared length against this
/// before buffering, so an oversize frame is refused from its header.
const WS_MAX_MESSAGE: usize = 28 * 1024 * 1024;
/// Concurrent sockets allowed to sit before auth. Worst case pre-auth buffering is
/// `PRE_AUTH_SLOTS * WS_MAX_MESSAGE`, each for at most `AUTH_TIMEOUT`.
const PRE_AUTH_SLOTS: usize = 8;
/// The first frame is `{"auth": token}`; anything bigger is not a login.
const AUTH_FRAME_MAX: usize = 4096;
const AUTH_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn serve(state: AppState, events: Events, cfg: Config) -> Result<()> {
    // The read-only session-status route (pb-20261110-04), built before the state moves into
    // the context below: the same handler the desktop app's share server serves, on the same
    // token file, so one discovery path covers a daemon-only, app-only or both-running host.
    let status =
        crate::session_status::router(state.clone(), cfg.token.clone(), crate::session_status::DAEMON);
    let ctx = Ctx { state, events, ui_dir: Arc::new(cfg.ui_dir), token: cfg.token.into(),
        pre_auth: Arc::new(Semaphore::new(PRE_AUTH_SLOTS)), auth_timeout: AUTH_TIMEOUT };
    // Share tokens are opaque capabilities; this route takes no path argument, so there is nothing
    // to traverse. It is registered before the static fallback so `/share/<token>` is never treated
    // as a UI asset. The sandbox CSP lives in `shares.rs`.
    let app = Router::new()
        .route("/ws", get(ws))
        // Phase 1: a share owned by THIS node, fetched by its bare token.
        .route("/share/{token}", get(share_file))
        // Phase 2: gateway proxy. The node id in the URL names the owner; the gateway relays
        // only the opaque token to that node over the mesh and enforces validity there.
        .route("/share/{node_id}/{token}", get(share_proxy))
        .fallback(get(static_file))
        .with_state(ctx)
        .merge(status);
    // A wildcard `--listen` binds only private, VPN and loopback addresses, never a public one
    // (`net_bind`); the interface list is re-read every `RESCAN`. A failed first bind is fatal.
    let mut binder = Binder::new(cfg.listen);
    let mut first = true;
    loop {
        let synced = binder
            .sync(|listener| {
                let app = app.clone();
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(listener, app).await {
                        tracing::warn!("web UI listener stopped: {e:#}");
                    }
                })
            })
            .await;
        match synced {
            Ok(()) => {}
            Err(e) if first => return Err(e.context(format!("listening on {}", cfg.listen))),
            Err(e) => tracing::warn!("web UI: {e:#}"),
        }
        first = false;
        tokio::time::sleep(RESCAN).await;
    }
}

async fn ws(State(ctx): State<Ctx>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin WebSocket refused").into_response();
    }
    // Taken before the upgrade so a refused peer costs no socket buffers; dropped in `conn` the
    // moment auth succeeds or fails.
    let Ok(permit) = ctx.pre_auth.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many unauthenticated sockets").into_response();
    };
    upgrade
        .max_message_size(WS_MAX_MESSAGE)
        .max_frame_size(WS_MAX_MESSAGE)
        .on_upgrade(move |socket| conn(ctx, socket, permit))
}

/// A page on another site must not drive this one through the visitor's browser. Browsers always
/// send `Origin` on WebSocket upgrades; its host must be the one the page was served from.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        // Not a browser (a script or CLI): the token still guards it.
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    origin.split_once("://").is_some_and(|(_, h)| h == host)
}

async fn conn(ctx: Ctx, socket: WebSocket, permit: OwnedSemaphorePermit) {
    let (mut sink, mut stream) = socket.split();

    // The first frame must be the token.
    let authed = match tokio::time::timeout(ctx.auth_timeout, stream.next()).await {
        // A token frame is tiny: refuse a big one unparsed (a 28 MiB JSON array would balloon on parse).
        Ok(Some(Ok(Message::Text(t)))) if t.len() <= AUTH_FRAME_MAX => serde_json::from_str::<Value>(&t)
            .ok()
            .and_then(|v| v["auth"].as_str().map(|g| token_matches(g, &ctx.token)))
            .unwrap_or(false),
        _ => false,
    };
    drop(permit);
    if !authed {
        let _ = sink.send(Message::Text(json!({ "authError": "wrong or missing token" }).to_string().into())).await;
        let _ = sink.close().await;
        return;
    }

    let events = ctx.events.subscribe();
    let (tx, mut rx) = mpsc::unbounded_channel::<Arc<str>>();
    let _ = tx.send(ready_frame(&ctx.state));
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(Message::Text(m.to_string().into())).await.is_err() {
                break;
            }
        }
    });
    let incoming = stream.take_while(|m| std::future::ready(m.is_ok())).filter_map(|m| {
        std::future::ready(match m {
            Ok(Message::Text(t)) => Some(t.as_str().to_owned()),
            _ => None,
        })
    });
    serve_session(ctx.state.clone(), events, std::pin::pin!(incoming), tx).await;
    writer.abort();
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
    let Some(path) = safe_join(&ctx.ui_dir, rel) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(body) => {
            let mut res = body.into_response();
            let h = res.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime(&path)));
            // Vite fingerprints everything under assets/; index.html must always be fresh.
            let cache = if rel.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
            h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
            h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
            res
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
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

    const TOKEN: &str = "test-token";

    /// A real listener on a free loopback port with its own scratch data dir.
    async fn start(auth_timeout: Duration) -> (SocketAddr, Arc<Semaphore>) {
        let dir = crate::test_support::short_dir("web-ws");
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh = crate::mesh::Mesh::new(db.clone(), dir.clone(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let emit: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        let state = AppState::new(db, dir, mesh, emit);
        let (events, _) = tokio::sync::broadcast::channel(16);
        let pre_auth = Arc::new(Semaphore::new(PRE_AUTH_SLOTS));
        let ctx = Ctx {
            state,
            events,
            ui_dir: Arc::new(PathBuf::new()),
            token: TOKEN.into(),
            pre_auth: pre_auth.clone(),
            auth_timeout,
        };
        let app = Router::new().route("/ws", get(ws)).with_state(ctx);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (addr, pre_auth)
    }

    /// Raw upgrade; returns the stream and the HTTP status line.
    async fn raw(addr: SocketAddr) -> (TcpStream, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        (s, head.lines().next().unwrap_or_default().to_owned())
    }

    async fn authed(addr: SocketAddr) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
        let (mut c, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
        c.send(Tm::text(json!({ "auth": TOKEN }).to_string())).await.unwrap();
        let ready = c.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(ready.contains("ready"), "{ready}");
        c
    }

    async fn reply_id(c: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>, id: u64) {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(20), c.next()).await.unwrap().unwrap().unwrap();
            if let Ok(t) = m.into_text() {
                if serde_json::from_str::<Value>(&t).is_ok_and(|v| v["id"] == id) {
                    return;
                }
            }
        }
    }

    /// A frame HEADER declaring more than the cap, with only 1 KiB of payload sent: the server
    /// must drop the socket from the header alone, not wait for (or buffer) the rest.
    #[tokio::test]
    async fn oversize_first_frame_is_refused_from_its_header() {
        let (addr, _) = start(Duration::from_secs(30)).await;
        let (mut s, status) = raw(addr).await;
        assert!(status.contains("101"), "{status}");
        let declared = 64 * 1024 * 1024u64; // over the cap, under the old 512 MiB one
        let mut f = vec![0x81, 0x80 | 127];
        f.extend_from_slice(&declared.to_be_bytes());
        f.extend_from_slice(&[1, 2, 3, 4]);
        f.extend_from_slice(&[0u8; 1024]);
        s.write_all(&f).await.unwrap();
        // Far inside the 30 s auth timeout: closed because of the header, not the clock.
        let mut sink = Vec::new();
        let r = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut sink)).await;
        assert!(r.is_ok(), "server kept waiting for the declared payload");
    }

    #[tokio::test]
    async fn pre_auth_slots_are_capped_and_free_again() {
        let (addr, _) = start(Duration::from_millis(600)).await;
        let mut a = authed(addr).await;
        let mut held = Vec::new();
        for _ in 0..PRE_AUTH_SLOTS {
            let (s, status) = raw(addr).await;
            assert!(status.contains("101"), "{status}");
            held.push(s);
        }
        let (_s, status) = raw(addr).await;
        assert!(status.contains("503"), "9th pre-auth socket must be refused: {status}");
        // An authenticated socket is unaffected while every slot is held.
        a.send(Tm::text(json!({ "id": 1, "cmd": "no_such_cmd", "args": {} }).to_string())).await.unwrap();
        reply_id(&mut a, 1).await;
        // The held sockets time out and the slots come back.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (_s, status) = raw(addr).await;
            if status.contains("101") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "slots never freed: {status}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn largest_legit_frame_still_works_after_auth() {
        let (addr, _) = start(Duration::from_secs(30)).await;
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

    /// Every tab reconnects at once after a daemon restart: 12 clients on 8 slots, each retrying
    /// on a refused upgrade as `webBackend.ts` `signIn` does, all end up authed.
    #[tokio::test]
    async fn reconnect_storm_all_end_up_authed() {
        let (addr, _) = start(Duration::from_millis(300)).await;
        let mut tasks = Vec::new();
        for _ in 0..12 {
            tasks.push(tokio::spawn(async move {
                let mut attempt = 0u32;
                loop {
                    if let Ok((mut c, _)) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await {
                        c.send(Tm::text(json!({ "auth": TOKEN }).to_string())).await.unwrap();
                        if c.next().await.unwrap().unwrap().into_text().unwrap().contains("ready") {
                            return c;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50 << attempt.min(4))).await;
                    attempt += 1;
                }
            }));
        }
        for t in tasks {
            tokio::time::timeout(Duration::from_secs(15), t).await.unwrap().unwrap();
        }
    }

    /// A big, legal-sized first frame is refused without being parsed as JSON.
    #[tokio::test]
    async fn big_first_frame_is_not_parsed_as_auth() {
        let (addr, _) = start(Duration::from_secs(30)).await;
        let (mut c, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
        let pad = "[".repeat(AUTH_FRAME_MAX);
        // Valid token, padded past the auth cap: still refused.
        c.send(Tm::text(json!({ "auth": TOKEN, "pad": pad }).to_string())).await.unwrap();
        let reply = c.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(reply.contains("authError"), "{reply}");
    }

    /// The permit is an RAII `OwnedSemaphorePermit` moved into `conn` and dropped right after the
    /// first-frame read, whatever it yields. Every way a pre-auth socket can end must give it back,
    /// or new UI logins would be refused until restart.
    #[tokio::test]
    async fn pre_auth_permits_return_after_every_failure_mode() {
        let addr_sem = start(Duration::from_millis(300)).await;
        let (addr, sem) = addr_sem;
        let url = format!("ws://{addr}/ws");
        // bad token
        let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        c.send(Tm::text(json!({ "auth": "wrong" }).to_string())).await.unwrap();
        let _ = c.next().await;
        // first frame over the auth cap
        let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        c.send(Tm::text("x".repeat(AUTH_FRAME_MAX + 1))).await.unwrap();
        let _ = c.next().await;
        // not JSON, and a binary frame
        let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        c.send(Tm::text("not json")).await.unwrap();
        let _ = c.next().await;
        let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        c.send(Tm::binary(vec![1, 2, 3])).await.unwrap();
        let _ = c.next().await;
        // silence past the auth timeout
        let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), c.next()).await.unwrap();
        // closed before auth (clean close, then an abrupt drop)
        let (mut c, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        c.close(None).await.unwrap();
        let (s, status) = raw(addr).await;
        assert!(status.contains("101"), "{status}");
        drop(s);
        // dropped mid-upgrade: the request is sent and the socket closed before the reply is read,
        // and another with half a request line (never reaches `ws`, so holds no permit)
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").await.unwrap();
        drop(s);
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        drop(s);

        // A good login still works and every permit comes back.
        let _good = authed(addr).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sem.available_permits() != PRE_AUTH_SLOTS {
            assert!(std::time::Instant::now() < deadline, "leaked permits: {} of {PRE_AUTH_SLOTS}", sem.available_permits());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
