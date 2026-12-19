//! `GET /api/v1/sessions` (pb-20261110-04) and `GET /api/v1/sessions/stream` (pb-20261201-09):
//! read-only status and live activity stream for local observers (Patchbay Central, Patchbay Teams)
//! over loopback TCP, `Authorization: Bearer <web-token>`.
//!
//! The same handler is mounted on **both** hosts that can be running on a machine:
//! `patchbayd`'s web Router (`web.rs`) and the desktop app's share-server Router (`shares.rs`).
//! The app's 4420 listener is the share server and it has no web UI, so without this the
//! app-only case — the common one — had no status API at all. Both create and read the same
//! `data_dir/web-token` (0600, `web_token::load_token`), which is the single discovery path
//! documented in `docs/headless.md`. Port 4420 is double-booked by design: whichever process
//! binds it first serves it; the token file is the same either way, so discovery does not
//! depend on which one won.
//!
//! Scope: read only. No writes, no command surface; live updates stream over `/api/v1/sessions/stream`
//! with bounded subscribers, debounced coalescing, and non-blocking slow-subscriber drop.
//! The token already carries full command power over patchbayd's `/ws`, so this adds no reach;
//! the app's router in particular gets these read-only status routes and nothing else (no `/ws`,
//! no commands).

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};

use crate::db::CodeSession;
use crate::mesh::remote::Live;
use crate::{AppState, ipc::token_matches};

/// Which process is answering, and how the feed is labelled for a consumer.
#[derive(Debug, Clone, Copy)]
pub struct Surface {
    /// Envelope `provider` (`"patchbayd"` on the daemon). The contract pins keys and types,
    /// not this literal.
    pub provider: &'static str,
    /// Session record `source`.
    pub source: &'static str,
    /// True when the consumer on this surface can focus sessions locally via `patchbay://`.
    pub can_focus: bool,
}

/// The daemon's web server (a `web`-feature build; the desktop-only build never mounts it).
#[cfg_attr(not(feature = "web"), allow(dead_code))]
pub const DAEMON: Surface = Surface { provider: "patchbayd", source: "patchbay_daemon_api", can_focus: true };
/// The desktop app's share-server listener.
pub const APP: Surface = Surface { provider: "patchbay-app", source: "patchbay_app_api", can_focus: true };

/// A gateway answering a remote member over the mesh (`remote.session_status`).
pub const MESH: Surface = Surface { provider: "patchbay-mesh", source: "patchbay_mesh_gateway", can_focus: false };

pub const MAX_TOOL_LABEL_CHARS: usize = 96;
pub const MAX_SNIPPET_CHARS: usize = 220;
pub const MAX_RECENT_ITEMS: usize = 5;
/// Context fill a host may relay: each field is null or a non-negative number.
const CONTEXT_FIELDS: [&str; 5] = ["contextUsed", "contextSize", "contextPercent", "autoCompactPercent", "contextAsOf"];
const MAX_TRACKED_TOOL_CALLS: usize = 256;
const MAX_STREAMING_RAW_CHARS: usize = 2048;

pub const DEFAULT_STREAM_DEBOUNCE: Duration = Duration::from_millis(250);
pub const STREAM_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
pub const MAX_STREAM_SUBSCRIBERS: usize = 32;
pub const MAX_SUBSCRIBER_BUFFER: usize = 8;
/// Well below `OBSERVER_MAX_MESSAGE` (4 MiB) so additive previews never push mesh replies over cap.
const MESH_PREVIEW_ENVELOPE_CAP_BYTES: usize = 2 * 1024 * 1024;

/// The routes, state already applied, for a host to `merge` into its own router.
pub fn router(state: AppState, token: String, surface: Surface) -> Router {
    router_with_debounce(state, token, surface, DEFAULT_STREAM_DEBOUNCE)
}

fn router_with_debounce(state: AppState, token: String, surface: Surface, debounce: Duration) -> Router {
    Router::new()
        .route("/api/v1/sessions", get(sessions))
        .route("/api/v1/sessions/stream", get(sessions_stream))
        .route("/api/v1/teams/board", get(teams_board))
        .with_state(Ctx { state, token: token.into(), surface, debounce })
}

#[derive(Clone)]
struct Ctx {
    state: AppState,
    token: Arc<str>,
    surface: Surface,
    debounce: Duration,
}

async fn sessions(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    match bearer(&headers) {
        Some(given) if token_matches(given, &ctx.token) => {}
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    }
    match envelope(&ctx.state, ctx.surface) {
        // axum is built here without its `json` feature (see Cargo.toml), so the body goes out
        // as bytes with the content type spelled out.
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            serde_json::to_vec(&body).unwrap_or_default(),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("session status unavailable: {e:#}")).into_response(),
    }
}

/// Desk-shift board snapshot (pb-20261212-12): read-only, same token fence as the sessions feed.
async fn teams_board(State(ctx): State<Ctx>, headers: HeaderMap, peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>, uri: axum::http::Uri) -> Response {
    match bearer(&headers) {
        Some(given) if token_matches(given, &ctx.token) => {}
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    }
    // Loopback peers only, even with a valid token. No peer address (a listener that does not record
    // one) fails closed.
    if !peer.is_some_and(|axum::Extension(axum::extract::ConnectInfo(a))| a.ip().to_canonical().is_loopback()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Parsed after auth, so a bad query is 400 only for a caller that may ask at all.
    let Ok(Query(q)) = Query::<HashMap<String, String>>::try_from_uri(&uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (db, dir) = (ctx.state.db.clone(), ctx.state.data_dir.clone());
    let reply = tokio::task::spawn_blocking(move || {
        let lib = |id: &str| db.get_library_role(id).ok().flatten().map(|l| l.prompt);
        crate::teams::snapshot::board(&dir, q.get("team").map(String::as_str), q.get("version").map(String::as_str), &lib, &crate::teams::snapshot::git_base)
    })
    .await;
    match reply {
        Ok(r) => (
            StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            [(header::CONTENT_TYPE, "application/json; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
            serde_json::to_vec(&r.body).unwrap_or_default(),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn sessions_stream(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    match bearer(&headers) {
        Some(given) if token_matches(given, &ctx.token) => {}
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    }
    let Ok(permit) = ctx.state.session_status.acquire_stream_permit() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many session stream subscribers").into_response();
    };
    // Subscribe BEFORE snapshotting so no state change between initial read and watch loop is lost.
    let rx_watch = ctx.state.session_status.subscribe();
    let initial = match envelope(&ctx.state, ctx.surface) {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("session status unavailable: {e:#}")).into_response();
        }
    };
    let initial_digest = envelope_digest(&initial);
    let initial_json = serde_json::to_string(&initial).unwrap_or_default();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(ctx.state.session_status.stream_buffer_cap());
    let initial_ev = Event::default().id("1").event("sessions").data(initial_json);
    if tx.try_send(Ok(initial_ev)).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    tokio::spawn(run_stream_subscriber(
        ctx.state,
        ctx.surface,
        ctx.debounce,
        permit,
        rx_watch,
        initial_digest,
        tx,
    ));
    let stream = ReceiverStream(rx);
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(STREAM_KEEP_ALIVE_INTERVAL).text("keep-alive"))
        .into_response()
}

async fn run_stream_subscriber(
    state: AppState,
    surface: Surface,
    debounce: Duration,
    _permit: OwnedSemaphorePermit,
    mut rx_watch: watch::Receiver<u64>,
    mut last_digest: Vec<u8>,
    tx: mpsc::Sender<Result<Event, Infallible>>,
) {
    let mut event_seq: u64 = 1;
    loop {
        tokio::select! {
            _ = tx.closed() => break,
            changed = rx_watch.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
        if !debounce.is_zero() {
            tokio::select! {
                _ = tx.closed() => break,
                _ = tokio::time::sleep(debounce) => {}
            }
        }
        // Mark seen before reading the state so concurrent updates trigger the next wake-up.
        let _ = *rx_watch.borrow_and_update();
        let Ok(snap) = envelope(&state, surface) else { continue };
        let next_digest = envelope_digest(&snap);
        if next_digest == last_digest {
            continue;
        }
        let Ok(json_str) = serde_json::to_string(&snap) else { continue };
        last_digest = next_digest;
        event_seq += 1;
        let ev = Event::default()
            .id(event_seq.to_string())
            .event("sessions")
            .data(json_str);
        match tx.try_send(Ok(ev)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!("dropping slow /api/v1/sessions/stream subscriber");
                break;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

struct ReceiverStream(mpsc::Receiver<Result<Event, Infallible>>);

impl Stream for ReceiverStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

fn envelope_digest(env: &Value) -> Vec<u8> {
    let mut normalized = env.clone();
    if let Some(o) = normalized.as_object_mut() {
        o.insert("observed_at".to_owned(), json!(0));
        if let Some(sessions) = o.get_mut("sessions").and_then(Value::as_array_mut) {
            for s in sessions {
                if let Some(fresh) = s.get_mut("observation_freshness").and_then(Value::as_object_mut) {
                    fresh.insert("observed_at".to_owned(), json!(0));
                }
            }
        }
    }
    serde_json::to_vec(&normalized).unwrap_or_default()
}

/// The token out of `Authorization: Bearer …`; empty tokens never match.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// The agreed envelope: exactly `observed_at`, `provider`, `sessions` — the version lives in
/// the path (`/api/v1`), never in the body.
pub fn envelope(state: &AppState, surface: Surface) -> anyhow::Result<Value> {
    let observed_at = crate::db::now_ms();
    let rows = state.db.list_code_sessions()?;
    let fills = state.db.code_context_fills()?;
    let team_states = crate::teams::session_team_states(state)?;
    let live = state.mesh.live();
    let sessions: Vec<Value> = rows.iter().map(|s| record(state, &live, s, surface, observed_at, &fills, &team_states)).collect();
    Ok(json!({ "observed_at": observed_at, "provider": surface.provider, "sessions": sessions }))
}

/// Whether this node runs the session's agent.
fn hosted_here(state: &AppState, s: &CodeSession) -> bool {
    s.host_node.as_deref().is_none_or(|h| h == state.mesh.node_id())
}

/// `session.status`, asked by a gateway: the records of the sessions this node hosts. Only the
/// host has the evidence a record is built from.
pub fn hosted_records(state: &AppState) -> anyhow::Result<Value> {
    let observed_at = crate::db::now_ms();
    let live = state.mesh.live();
    let fills = state.db.code_context_fills()?;
    let team_states = crate::teams::session_team_states(state)?;
    let sessions: Vec<Value> = state
        .db
        .list_code_sessions()?
        .iter()
        .filter(|s| hosted_here(state, s))
        .map(|s| record(state, &live, s, MESH, observed_at, &fills, &team_states))
        .collect();
    let mut out = json!({ "sessions": sessions });
    strip_previews_over_cap(&mut out, MESH_PREVIEW_ENVELOPE_CAP_BYTES);
    Ok(out)
}

/// How long a gateway reuses one assembled `remote.session_status` envelope. Phones poll seconds
/// apart and the states shown change on human timescales; this bounds host `session.status` RPCs
/// to one per window per gateway however many members ask.
pub const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
/// Per member: calls allowed back to back, and tokens regained per second afterwards.
const BURST: f64 = 8.0;
const REFILL_PER_SEC: f64 = 2.0;
/// Buckets kept at most (members are vetted, so this is a backstop) and how long an idle one lives.
const MAX_BUCKETS: usize = 256;
const BUCKET_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

struct Bucket {
    tokens: f64,
    at: std::time::Instant,
}

/// Cache, coalescing and a per-member limit in front of [`mesh_envelope`].
///
/// The envelope is the same for every caller (no role, filter or id goes in), so one entry serves
/// all. The async lock is held across the fan-out: concurrent callers wait for it and then find a
/// fresh entry, so a window costs the hosts one fan-out. A caller that is dropped mid-fan-out
/// releases the lock and the next one fans out again; an error is returned, never cached. A host
/// that does not answer degrades its sessions to `unknown` in a successful envelope, which is
/// cached like any other for one window.
pub struct Gate {
    // Zero under test so suites that change a host between calls see it at once.
    ttl: Mutex<Duration>,
    #[cfg(test)]
    serve_delay: Mutex<Duration>,
    cache: tokio::sync::Mutex<Option<(std::time::Instant, Value)>>,
    buckets: Mutex<HashMap<String, Bucket>>,
    activity: Mutex<HashMap<String, SessionActivity>>,
    changes: watch::Sender<u64>,
    stream_permits: Arc<Semaphore>,
    #[cfg(test)]
    stream_buffer_cap: Mutex<usize>,
}

impl Default for Gate {
    fn default() -> Self {
        let (changes, _) = watch::channel(0);
        Gate {
            ttl: Mutex::new(if cfg!(test) { Duration::ZERO } else { CACHE_TTL }),
            #[cfg(test)]
            serve_delay: Mutex::new(Duration::ZERO),
            cache: tokio::sync::Mutex::new(None),
            buckets: Mutex::new(HashMap::new()),
            activity: Mutex::new(HashMap::new()),
            changes,
            stream_permits: Arc::new(Semaphore::new(MAX_STREAM_SUBSCRIBERS)),
            #[cfg(test)]
            stream_buffer_cap: Mutex::new(MAX_SUBSCRIBER_BUFFER),
        }
    }
}

impl Gate {
    /// `remote.session_status` for member `from` (its node id, not a connection: a reconnect keeps
    /// its bucket).
    pub async fn serve(&self, state: &AppState, from: &str) -> anyhow::Result<Value> {
        self.take_token(from)?;
        let ttl = *self.ttl.lock().unwrap();
        let mut cache = self.cache.lock().await;
        if let Some((at, v)) = cache.as_ref()
            && at.elapsed() < ttl
        {
            return Ok(v.clone());
        }
        // The window counts from the start of the fan-out: a slow host must not make rows read
        // before it look newer than they are.
        let started = std::time::Instant::now();
        #[cfg(test)]
        {
            let d = *self.serve_delay.lock().unwrap();
            tokio::time::sleep(d).await; // a loaded machine taking a while before the fan-out (tests)
        }
        let v = mesh_envelope(state).await?;
        *cache = Some((started, v.clone()));
        Ok(v)
    }

    fn take_token(&self, from: &str) -> anyhow::Result<()> {
        let mut buckets = self.buckets.lock().unwrap();
        // Read the clock under the lock: a caller delayed before it must not write an older time back.
        let now = std::time::Instant::now();
        buckets.retain(|_, b| now.duration_since(b.at) < BUCKET_IDLE);
        if buckets.len() >= MAX_BUCKETS && !buckets.contains_key(from) {
            let oldest = buckets.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                buckets.remove(&k);
            }
        }
        let b = buckets.entry(from.to_owned()).or_insert(Bucket { tokens: BURST, at: now });
        b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * REFILL_PER_SEC).min(BURST);
        b.at = now;
        if b.tokens < 1.0 {
            let wait = (1.0 - b.tokens) / REFILL_PER_SEC;
            anyhow::bail!("rate limited: remote.session_status allows about {REFILL_PER_SEC} calls per second, retry in {wait:.1}s");
        }
        b.tokens -= 1.0;
        Ok(())
    }

    /// Wait this long before each fan-out (tests).
    #[cfg(test)]
    pub(crate) fn set_serve_delay(&self, d: Duration) {
        *self.serve_delay.lock().unwrap() = d;
    }

    #[cfg(test)]
    pub fn set_ttl(&self, ttl: Duration) {
        *self.ttl.lock().unwrap() = ttl;
    }

    #[cfg(test)]
    pub(crate) fn set_stream_buffer_cap(&self, cap: usize) {
        *self.stream_buffer_cap.lock().unwrap() = cap.max(1);
    }

    fn stream_buffer_cap(&self) -> usize {
        #[cfg(test)]
        {
            return *self.stream_buffer_cap.lock().unwrap();
        }
        #[cfg(not(test))]
        MAX_SUBSCRIBER_BUFFER
    }

    fn acquire_stream_permit(&self) -> Result<OwnedSemaphorePermit, tokio::sync::TryAcquireError> {
        self.stream_permits.clone().try_acquire_owned()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Notify `/api/v1/sessions/stream` subscribers that session state, metadata, or live activity
    /// may have changed. Lock-free/non-blocking so callers on active agent turns never stall.
    pub fn notify_changed(&self) {
        self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    /// Record a live agent event into in-memory preview state. Returns `true` when the bounded
    /// preview changed.
    pub(crate) fn record_code_event(&self, session_id: &str, event: &crate::code::acp::CodeEvent) -> bool {
        self.record_code_event_at(session_id, event, crate::db::now_ms())
    }

    pub(crate) fn record_code_event_at(
        &self,
        session_id: &str,
        event: &crate::code::acp::CodeEvent,
        now_ms: i64,
    ) -> bool {
        let mut map = self.activity.lock().unwrap();
        let entry = map.entry(session_id.to_owned()).or_default();
        entry.apply_event(event, now_ms)
    }

    pub(crate) fn clear_session(&self, session_id: &str) {
        self.activity.lock().unwrap().remove(session_id);
        self.notify_changed();
    }

    fn origins_for(&self, session_id: &str) -> Value {
        let map = self.activity.lock().unwrap();
        let (mut person, mut agent, mut unstamped) = (0u64, 0u64, 0u64);
        for o in map.get(session_id).map(|s| s.origins.values()).into_iter().flatten() {
            match o.as_str() {
                "" => unstamped += 1,
                o if o.starts_with("agent:") => agent += 1,
                _ => person += 1,
            }
        }
        json!({ "person": person, "agent": agent, "unstamped": unstamped })
    }

    fn preview_for(&self, session_id: &str, wire: WireState) -> Option<ActivityPreview> {
        let map = self.activity.lock().unwrap();
        map.get(session_id).and_then(|s| s.to_preview(wire))
    }
}

/// Longest a gateway waits for one host's records before reporting its sessions `unknown`.
pub(crate) const HOST_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// `remote.session_status`: the envelope for a remote member, covering every computer. Each
/// session's record comes from its host; a host that does not answer (offline, slow, or too old
/// to know `session.status`) leaves its sessions `unknown` with no question.
pub async fn mesh_envelope(state: &AppState) -> anyhow::Result<Value> {
    let rows = state.db.list_code_sessions()?;
    let fills = state.db.code_context_fills()?;
    let mut by_host: HashMap<&str, Vec<&str>> = HashMap::new();
    for s in rows.iter().filter(|s| !hosted_here(state, s)) {
        by_host.entry(s.host_node.as_deref().unwrap_or_default()).or_default().push(&s.id);
    }
    let answers = futures::future::join_all(by_host.iter().map(|(host, ids)| async move {
        let Ok(mut v) = state.mesh.rpc_within(host, "session.status", Value::Null, HOST_WAIT).await else { return vec![] };
        let Some(recs) = v.get_mut("sessions").and_then(Value::as_array_mut) else { return vec![] };
        // A host answers only for the sessions this gateway's own list assigns to it.
        recs.drain(..).filter(|r| r["id"].as_str().is_some_and(|id| ids.contains(&id))).collect::<Vec<Value>>()
    }))
    .await;
    let mut from_host: HashMap<String, Value> = HashMap::new();
    for rec in answers.into_iter().flatten() {
        if let Some(id) = rec["id"].as_str().map(str::to_owned) {
            from_host.insert(id, rec);
        }
    }
    let observed_at = crate::db::now_ms();
    let live = state.mesh.live();
    let team_states = crate::teams::session_team_states(state)?;
    let sessions: Vec<Value> = rows
        .iter()
        .map(|s| {
            let rec = record(state, &live, s, MESH, observed_at, &fills, &team_states);
            match from_host.get(&s.id) {
                _ if hosted_here(state, s) => rec,
                Some(host) => with_host_evidence(rec, host),
                None => unreached(rec),
            }
        })
        .collect();
    let mut out = json!({ "observed_at": observed_at, "provider": MESH.provider, "sessions": sessions });
    strip_previews_over_cap(&mut out, MESH_PREVIEW_ENVELOPE_CAP_BYTES);
    Ok(out)
}

fn strip_previews_over_cap(envelope: &mut Value, cap_bytes: usize) {
    if serde_json::to_vec(envelope).is_ok_and(|b| b.len() > cap_bytes)
        && let Some(arr) = envelope.get_mut("sessions").and_then(Value::as_array_mut)
    {
        for s in arr {
            if let Some(o) = s.as_object_mut() {
                o.remove("activity_preview");
            }
        }
    }
}

/// A record for a session whose host gave no answer: nothing this node holds is evidence of
/// what the session does now (a session that moved away may have left a turn outcome here).
fn unreached(mut rec: Value) -> Value {
    rec["state"] = json!(WireState::Unknown.as_str());
    rec["question"] = Value::Null;
    rec["stuck_reason"] = Value::Null;
    rec["last_activity_at"] = Value::Null;
    if let Some(o) = rec.as_object_mut() {
        o.remove("activity_preview");
    }
    // null, not zeros: nothing this node holds says what the host saw.
    rec["user_message_origins"] = Value::Null;
    rec["field_provenance"]["state"] = json!("unknown");
    // Do not keep the gateway's own live-memory freshness: that evidence was not about the
    // host's current state (and a leftover turn here would otherwise look freshly observed).
    rec["observation_freshness"]["basis"] = json!("sqlite_poll");
    rec
}

/// This gateway's record of a session hosted elsewhere, with what only its host can know taken
/// from the host's record. Only the evidence fields are read, each checked, so a host's answer
/// cannot change the fields the contract fixes (capabilities, navigation, source) or carry an
/// unredacted error. An answer that makes no sense leaves the session `unknown`.
fn with_host_evidence(rec: Value, host: &Value) -> Value {
    let mut rec = unreached(rec);
    use WireState::*;
    let known = [NeedsYou, Stuck, Running, Done, Unknown];
    let Some(state) = host["state"].as_str().filter(|s| known.iter().any(|w| w.as_str() == *s)) else { return rec };
    rec["state"] = json!(state);
    // The host's own context report wins; an older host that sends none keeps the synced row's
    // value. A field that is neither null nor a non-negative number is not evidence: null it.
    for k in CONTEXT_FIELDS {
        if let Some(v) = host.get(k) {
            rec[k] = if v.is_null() || v.is_u64() { v.clone() } else { Value::Null };
        }
    }
    if state == "stuck" {
        rec["stuck_reason"] = json!(host["stuck_reason"].as_str().map(sanitize_reason));
    }
    // A pending question is only meaningful for `needs_you`, and only when the host names the
    // status pending (missing/null/other must not become pending by default).
    let q = &host["question"];
    if state == "needs_you"
        && q["status"].as_str() == Some("pending")
        && let (Some(prompt), Some(source)) = (q["prompt"].as_str(), q["source_evidence"].as_str())
    {
        let strings = |v: &Value| v.as_array().map(|a| a.iter().filter_map(|o| o.as_str().map(str::to_owned)).collect());
        rec["question"] = question_json(&Question {
            prompt: prompt.to_owned(),
            options: strings(&q["options"]).unwrap_or_default(),
            tool_name: q["tool_name"].as_str().map(str::to_owned),
            source_evidence: source.to_owned(),
        });
    }
    rec["last_activity_at"] = json!(host["last_activity_at"].as_i64());
    let live = host["field_provenance"]["state"] == "live_memory";
    rec["field_provenance"]["state"] = json!(if live { "live_memory" } else { "unknown" });
    rec["observation_freshness"]["basis"] = json!(if live { "live_memory" } else { "sqlite_poll" });
    if let Some(at) = host["observation_freshness"]["observed_at"].as_i64() {
        rec["observation_freshness"]["observed_at"] = json!(at);
    }
    let wire_state = match state {
        "needs_you" => NeedsYou,
        "stuck" => Stuck,
        "running" => Running,
        "done" => Done,
        _ => Unknown,
    };
    let origins = &host["user_message_origins"];
    if ["person", "agent", "unstamped"].iter().all(|k| origins[*k].is_u64()) {
        rec["user_message_origins"] = json!({ "person": origins["person"], "agent": origins["agent"], "unstamped": origins["unstamped"] });
    }
    if let Some(preview) = sanitize_host_preview(host.get("activity_preview"), wire_state)
        && let Ok(val) = serde_json::to_value(preview)
    {
        rec["activity_preview"] = val;
    }
    rec
}

/// One session's record, from affirmative evidence only (contract §3, §6).
fn record(
    state: &AppState,
    live: &HashMap<String, Live>,
    s: &CodeSession,
    surface: Surface,
    observed_at: i64,
    fills: &HashMap<String, crate::usage::ContextFill>,
    team_states: &HashMap<String, crate::db::SessionTeamState>,
) -> Value {
    let ev = evidence(state, live, s);
    let (wire, stuck_reason) = state_of(&ev);
    let question = ev.question.as_ref().map(question_json);
    let teams = team_states.get(&s.id).map(|t| {
        json!({ "team_id": t.team_id, "team_name": t.team_name, "seat": t.seat, "role": t.role })
    });
    let navigation_target_uri = if surface.can_focus { crate::deep_link::session_uri(&s.id) } else { None };
    let can_focus = navigation_target_uri.is_some();
    let mut rec = json!({
        "id": s.id,
        "short_id": short_id(&s.id),
        "title": title(s),
        "cwd": s.cwd,
        "project_name": project_name(&s.cwd),
        "agent": s.agent,
        "source": surface.source,
        "state": wire.as_str(),
        "archived": s.archived_at.is_some(),
        "updated_at": s.updated_at,
        "last_activity_at": ev.last_activity_at,
        "question": question,
        "stuck_reason": stuck_reason,
        "observation_freshness": {
            "basis": if ev.live { "live_memory" } else { "sqlite_poll" },
            "observed_at": observed_at,
        },
        "field_provenance": {
            "id": "sqlite",
            "state": if ev.live { "live_memory" } else { "unknown" },
            "cwd": "sqlite",
            "agent": "sqlite",
            "updated_at": "sqlite",
        },
        "navigation_target_id": s.id,
        "navigation_target_uri": navigation_target_uri.as_deref(),
        "capabilities": { "can_focus": can_focus, "can_answer": false, "answer_type": "none" },
        "teams": teams,
    });
    // Context fill is durable (saved usage_json, synced), so it is reported for every row;
    // a session the agent never reported for carries nulls, never zeros.
    fills
        .get(&s.id)
        .cloned()
        .unwrap_or_default()
        .insert_into(rec.as_object_mut().expect("record is an object"));
    if let Some(preview) = state.session_status.preview_for(&s.id, wire)
        && let Ok(val) = serde_json::to_value(preview)
        && let Some(obj) = rec.as_object_mut()
    {
        obj.insert("activity_preview".to_owned(), val);
    }
    rec["user_message_origins"] = state.session_status.origins_for(&s.id);
    rec
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    ToolRunning,
    ToolDone,
    ToolFailed,
    Assistant,
    User,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityRecent {
    pub kind: ActivityKind,
    pub text: String,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityPreview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_text: Option<String>,
    pub recent: Vec<ActivityRecent>,
}

#[derive(Clone, Default)]
struct SessionActivity {
    seq: u64,
    tools: HashMap<String, ToolTrack>,
    last_tool: Option<String>,
    last_message_role: Option<String>,
    last_message_text: Option<String>,
    streaming_raw: String,
    streaming_open: bool,
    recent: VecDeque<RecentTrack>,
    /// prompt id -> origin of each user message seen live (`user_message_origins`), so a
    /// repeated event for one prompt counts once. shortcut: unbounded per session, one short
    /// string per user message, dropped with the session's live state.
    origins: HashMap<String, String>,
}

#[derive(Clone)]
struct ToolTrack {
    label: String,
    active: bool,
    seq: u64,
}

#[derive(Clone)]
struct RecentTrack {
    kind: ActivityKind,
    text: String,
    timestamp_ms: i64,
    tool_call_id: Option<String>,
    streaming_assistant: bool,
}

fn is_hidden_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Flattens control/whitespace characters, strips bidi/zero-width formatters, and clips to `max_chars`
/// (including `...` when truncated). Bounded to a 4 KiB linear input prefix first.
fn collapse_and_clip(input: &str, max_chars: usize) -> String {
    const MAX_INPUT_BYTES: usize = 4096;
    let mut clean = String::new();
    let mut pending_space = false;
    let mut bytes = 0usize;
    for c in input.chars() {
        bytes += c.len_utf8();
        if bytes > MAX_INPUT_BYTES {
            break;
        }
        if is_hidden_format_char(c) {
            continue;
        }
        if c.is_control() || c.is_whitespace() {
            if !clean.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            clean.push(' ');
            pending_space = false;
        }
        clean.push(c);
    }
    if clean.chars().count() > max_chars {
        let keep = max_chars.saturating_sub(3);
        let prefix: String = clean.chars().take(keep).collect();
        format!("{prefix}...")
    } else {
        clean
    }
}

fn sanitize_tool_label(input: &str) -> String {
    collapse_and_clip(input, MAX_TOOL_LABEL_CHARS)
}

fn sanitize_snippet(input: &str) -> String {
    collapse_and_clip(input, MAX_SNIPPET_CHARS)
}

fn sanitize_error_snippet(input: &str) -> String {
    collapse_and_clip(&sanitize_reason(input), MAX_SNIPPET_CHARS)
}

impl SessionActivity {
    fn push_recent(&mut self, item: RecentTrack) {
        self.recent.push_back(item);
        while self.recent.len() > MAX_RECENT_ITEMS {
            self.recent.pop_front();
        }
    }

    fn close_streaming(&mut self) {
        self.streaming_open = false;
        self.streaming_raw.clear();
        if let Some(last) = self.recent.back_mut() {
            last.streaming_assistant = false;
        }
    }

    fn prune_tools(&mut self) {
        while self.tools.len() > MAX_TRACKED_TOOL_CALLS {
            let evict = self
                .tools
                .iter()
                .filter(|(_, t)| !t.active)
                .min_by_key(|(_, t)| t.seq)
                .or_else(|| self.tools.iter().min_by_key(|(_, t)| t.seq))
                .map(|(k, _)| k.clone());
            match evict {
                Some(k) => {
                    self.tools.remove(&k);
                }
                None => break,
            }
        }
    }

    fn finish_active_tools(&mut self, kind: ActivityKind, now_ms: i64) -> bool {
        let mut active: Vec<(String, String, u64)> = self
            .tools
            .iter()
            .filter(|(_, t)| t.active)
            .map(|(id, t)| (id.clone(), t.label.clone(), t.seq))
            .collect();
        if active.is_empty() {
            return false;
        }
        active.sort_by_key(|(_, _, seq)| *seq);
        for (id, label, _) in active {
            if let Some(t) = self.tools.get_mut(&id) {
                t.active = false;
            }
            self.last_tool = Some(label.clone());
            if let Some(r) = self.recent.iter_mut().rev().find(|r| r.tool_call_id.as_deref() == Some(&id)) {
                r.kind = kind;
                r.text = label;
                r.timestamp_ms = now_ms;
            } else {
                self.push_recent(RecentTrack {
                    kind,
                    text: label,
                    timestamp_ms: now_ms,
                    tool_call_id: Some(id),
                    streaming_assistant: false,
                });
            }
        }
        true
    }

    fn drop_stale_active_tools(&mut self) -> bool {
        let mut stale_ids = Vec::new();
        for (id, t) in &mut self.tools {
            if t.active {
                t.active = false;
                stale_ids.push(id.clone());
            }
        }
        if stale_ids.is_empty() {
            return false;
        }
        self.recent.retain(|r| {
            !(r.kind == ActivityKind::ToolRunning
                && r.tool_call_id.as_ref().is_some_and(|id| stale_ids.contains(id)))
        });
        true
    }

    fn apply_event(&mut self, event: &crate::code::acp::CodeEvent, now_ms: i64) -> bool {
        use crate::code::acp::{CodeEvent, Delivery};
        match event {
            CodeEvent::UserPrompt { text, delivery, prompt_id, origin, .. }
                if matches!(delivery, Delivery::Sent | Delivery::Steered) =>
            {
                let mut changed = self.streaming_open;
                changed |= self.origins.insert(prompt_id.clone(), origin.clone()).as_deref() != Some(origin.as_str());
                self.close_streaming();
                if matches!(delivery, Delivery::Sent) {
                    changed |= self.drop_stale_active_tools();
                }
                let snippet = sanitize_snippet(text);
                if !snippet.is_empty() {
                    self.last_message_role = Some("user".to_owned());
                    self.last_message_text = Some(snippet.clone());
                    self.push_recent(RecentTrack {
                        kind: ActivityKind::User,
                        text: snippet,
                        timestamp_ms: now_ms,
                        tool_call_id: None,
                        streaming_assistant: false,
                    });
                    changed = true;
                }
                changed
            }
            CodeEvent::Update { update } => match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => {
                    if update["content"]["type"].as_str() != Some("text") {
                        return false;
                    }
                    let Some(chunk) = update["content"]["text"].as_str() else {
                        return false;
                    };
                    if chunk.is_empty() || (!self.streaming_open && chunk.trim().is_empty()) {
                        return false;
                    }
                    let was_open = self.streaming_open;
                    self.streaming_open = true;
                    let avail = MAX_STREAMING_RAW_CHARS.saturating_sub(self.streaming_raw.chars().count());
                    if avail > 0 {
                        self.streaming_raw.extend(chunk.chars().take(avail));
                    }
                    let snippet = sanitize_snippet(&self.streaming_raw);
                    if snippet.is_empty() {
                        return false;
                    }
                    if was_open
                        && self.last_message_role.as_deref() == Some("assistant")
                        && self.last_message_text.as_deref() == Some(&snippet)
                        && self.recent.back().is_some_and(|r| r.streaming_assistant)
                    {
                        return false;
                    }
                    self.last_message_role = Some("assistant".to_owned());
                    self.last_message_text = Some(snippet.clone());
                    if was_open && let Some(last) = self.recent.back_mut() && last.streaming_assistant {
                        last.text = snippet;
                        last.timestamp_ms = now_ms;
                    } else {
                        self.push_recent(RecentTrack {
                            kind: ActivityKind::Assistant,
                            text: snippet,
                            timestamp_ms: now_ms,
                            tool_call_id: None,
                            streaming_assistant: true,
                        });
                    }
                    true
                }
                // Internal thinking blocks must never surface in activity_preview.
                Some("agent_thought_chunk") => false,
                Some(su @ ("tool_call" | "tool_call_update")) => {
                    self.close_streaming();
                    let call_id = match update["toolCallId"].as_str().filter(|id| !id.is_empty()) {
                        Some(id) => id.to_owned(),
                        None if su == "tool_call" => {
                            self.seq += 1;
                            format!("_tool_{}", self.seq)
                        }
                        None => return false,
                    };
                    let prev = self.tools.get(&call_id).cloned();
                    let explicit_title = update["title"]
                        .as_str()
                        .map(sanitize_tool_label)
                        .filter(|s| !s.is_empty());
                    let fallback_kind = update["kind"]
                        .as_str()
                        .filter(|k| *k != "other")
                        .map(sanitize_tool_label)
                        .filter(|s| !s.is_empty());
                    let label = explicit_title
                        .or_else(|| prev.as_ref().map(|t| t.label.clone()))
                        .or(fallback_kind)
                        .unwrap_or_else(|| "tool".to_owned());

                    let active = match update["status"].as_str() {
                        Some("pending" | "in_progress") => true,
                        Some("completed" | "failed" | "cancelled" | "canceled" | "error") => false,
                        None if su == "tool_call" => true,
                        Some(_) | None => match prev.as_ref() {
                            Some(p) => p.active,
                            None => su == "tool_call",
                        },
                    };
                    let kind = match update["status"].as_str() {
                        Some("completed") => ActivityKind::ToolDone,
                        Some("failed" | "cancelled" | "canceled" | "error") => ActivityKind::ToolFailed,
                        Some("pending" | "in_progress") => ActivityKind::ToolRunning,
                        _ if active => ActivityKind::ToolRunning,
                        _ => prev
                            .as_ref()
                            .and_then(|_| {
                                self.recent
                                    .iter()
                                    .rev()
                                    .find(|r| r.tool_call_id.as_deref() == Some(&call_id))
                                    .map(|r| r.kind)
                            })
                            .unwrap_or(ActivityKind::ToolDone),
                    };

                    self.seq += 1;
                    self.tools.insert(
                        call_id.clone(),
                        ToolTrack { label: label.clone(), active, seq: self.seq },
                    );
                    self.prune_tools();
                    if !active {
                        self.last_tool = Some(label.clone());
                    }
                    if let Some(r) = self
                        .recent
                        .iter_mut()
                        .rev()
                        .find(|r| r.tool_call_id.as_deref() == Some(&call_id))
                    {
                        r.kind = kind;
                        r.text = label;
                        r.timestamp_ms = now_ms;
                    } else {
                        self.push_recent(RecentTrack {
                            kind,
                            text: label,
                            timestamp_ms: now_ms,
                            tool_call_id: Some(call_id),
                            streaming_assistant: false,
                        });
                    }
                    true
                }
                _ => false,
            },
            CodeEvent::PromptDone { stop_reason, .. } => {
                self.close_streaming();
                let is_error = matches!(stop_reason.as_str(), Some("error" | "refusal"));
                let is_fail = is_error || matches!(stop_reason.as_str(), Some("cancelled" | "canceled"));
                let tool_kind = if is_fail { ActivityKind::ToolFailed } else { ActivityKind::ToolDone };
                let mut changed = self.finish_active_tools(tool_kind, now_ms);
                if is_error && !self.recent.back().is_some_and(|r| r.kind == ActivityKind::Error) {
                    self.push_recent(RecentTrack {
                        kind: ActivityKind::Error,
                        text: "the turn ended with an error".to_owned(),
                        timestamp_ms: now_ms,
                        tool_call_id: None,
                        streaming_assistant: false,
                    });
                    changed = true;
                }
                changed
            }
            CodeEvent::Error { message } => {
                self.close_streaming();
                let mut changed = self.finish_active_tools(ActivityKind::ToolFailed, now_ms);
                let err = sanitize_error_snippet(message);
                if !err.is_empty() && !self.recent.back().is_some_and(|r| r.kind == ActivityKind::Error && r.text == err)
                {
                    self.push_recent(RecentTrack {
                        kind: ActivityKind::Error,
                        text: err,
                        timestamp_ms: now_ms,
                        tool_call_id: None,
                        streaming_assistant: false,
                    });
                    changed = true;
                }
                changed
            }
            CodeEvent::Status { state, .. } if state == "exited" => {
                self.close_streaming();
                self.finish_active_tools(ActivityKind::ToolFailed, now_ms)
            }
            CodeEvent::Restarting {} => {
                self.close_streaming();
                self.finish_active_tools(ActivityKind::ToolFailed, now_ms)
            }
            _ => false,
        }
    }

    fn to_preview(&self, wire: WireState) -> Option<ActivityPreview> {
        let allow_active = matches!(wire, WireState::Running | WireState::NeedsYou);
        let active_tool = if allow_active {
            self.tools
                .values()
                .filter(|t| t.active)
                .max_by_key(|t| t.seq)
                .map(|t| t.label.clone())
        } else {
            None
        };
        let recent: Vec<ActivityRecent> = self
            .recent
            .iter()
            .filter(|r| allow_active || r.kind != ActivityKind::ToolRunning)
            .map(|r| ActivityRecent { kind: r.kind, text: r.text.clone(), timestamp_ms: r.timestamp_ms })
            .collect();
        let last_tool = self.last_tool.clone();
        let last_message_role = self.last_message_role.clone();
        let last_message_text = self.last_message_text.clone();
        if active_tool.is_none() && last_tool.is_none() && last_message_text.is_none() && recent.is_empty() {
            None
        } else {
            Some(ActivityPreview { active_tool, last_tool, last_message_role, last_message_text, recent })
        }
    }
}

/// Re-validates a host's `activity_preview` before a mesh gateway relays it, enforcing the same
/// strict display bounds, allowed kinds, thought/raw stripping, and truthfulness invariant.
fn sanitize_host_preview(raw: Option<&Value>, wire: WireState) -> Option<ActivityPreview> {
    let obj = raw?.as_object()?;
    let allow_active = matches!(wire, WireState::Running | WireState::NeedsYou);
    let active_tool = if allow_active {
        obj.get("active_tool")
            .and_then(Value::as_str)
            .map(sanitize_tool_label)
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    let last_tool = obj
        .get("last_tool")
        .and_then(Value::as_str)
        .map(sanitize_tool_label)
        .filter(|s| !s.is_empty());
    let last_message_text = obj
        .get("last_message_text")
        .and_then(Value::as_str)
        .map(sanitize_snippet)
        .filter(|s| !s.is_empty());
    let last_message_role = if last_message_text.is_some() {
        obj.get("last_message_role")
            .and_then(Value::as_str)
            .filter(|r| matches!(*r, "assistant" | "user"))
            .map(str::to_owned)
    } else {
        None
    };
    let mut recent = Vec::new();
    if let Some(arr) = obj.get("recent").and_then(Value::as_array) {
        for item in arr {
            let Some(kind_str) = item.get("kind").and_then(Value::as_str) else { continue };
            let kind = match kind_str {
                "tool_running" if allow_active => ActivityKind::ToolRunning,
                "tool_running" => continue,
                "tool_done" => ActivityKind::ToolDone,
                "tool_failed" => ActivityKind::ToolFailed,
                "assistant" => ActivityKind::Assistant,
                "user" => ActivityKind::User,
                "error" => ActivityKind::Error,
                _ => continue,
            };
            let Some(raw_text) = item.get("text").and_then(Value::as_str) else { continue };
            let text = match kind {
                ActivityKind::ToolRunning | ActivityKind::ToolDone | ActivityKind::ToolFailed => {
                    sanitize_tool_label(raw_text)
                }
                ActivityKind::Error => sanitize_error_snippet(raw_text),
                ActivityKind::Assistant | ActivityKind::User => sanitize_snippet(raw_text),
            };
            if text.is_empty() {
                continue;
            }
            let Some(timestamp_ms) = item.get("timestamp_ms").and_then(Value::as_i64) else { continue };
            recent.push(ActivityRecent { kind, text, timestamp_ms });
        }
        if recent.len() > MAX_RECENT_ITEMS {
            let drain = recent.len() - MAX_RECENT_ITEMS;
            recent.drain(..drain);
        }
    }
    if active_tool.is_none() && last_tool.is_none() && last_message_text.is_none() && recent.is_empty() {
        None
    } else {
        Some(ActivityPreview { active_tool, last_tool, last_message_role, last_message_text, recent })
    }
}

/// What the manager and the event loop know about one session right now. Every field is
/// affirmative evidence; nothing here is inferred from silence.
struct Evidence {
    running: bool,
    busy: bool,
    /// An open permission, question or sign-in *right now*.
    waiting: bool,
    /// The last turn's explicit outcome, when one was recorded.
    turn_end: Option<crate::code::TurnEnd>,
    /// Pending question evidence. Kept out of the state decision on purpose: a question alone
    /// never proves the session still wants the user (contract §6.2).
    question: Option<Question>,
    last_activity_at: Option<i64>,
    /// Anything live was seen for this session (vs. a row read from sqlite alone).
    live: bool,
}

fn evidence(state: &AppState, live: &HashMap<String, Live>, s: &CodeSession) -> Evidence {
    let running = state.code.is_running(&s.id);
    let waiting = running && crate::waiting_on_person(state, &s.id);
    let l = live.get(&s.id);
    let last_activity_at = state
        .code
        .stall
        .last_activity_ms(&s.id)
        .or_else(|| l.map(|l| l.last).filter(|t| *t > 0));
    Evidence {
        running,
        busy: state.code.is_busy(&s.id),
        waiting,
        turn_end: state.code.turn_end(&s.id),
        question: if waiting { live_question(state, &s.id) } else { None },
        last_activity_at,
        live: running || l.is_some() || last_activity_at.is_some() || state.code.turn_end(&s.id).is_some(),
    }
}

/// The five wire states (contract §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireState {
    NeedsYou,
    Stuck,
    Running,
    Done,
    Unknown,
}

impl WireState {
    pub fn as_str(self) -> &'static str {
        match self {
            WireState::NeedsYou => "needs_you",
            WireState::Stuck => "stuck",
            WireState::Running => "running",
            WireState::Done => "done",
            WireState::Unknown => "unknown",
        }
    }
}

/// The state from the evidence, applying the contract §6 rules in order:
/// an explicit unrecovered error is `stuck`; a live open request is `needs_you`; a turn in
/// flight is `running`; a turn that ended without error is `done`; anything else — including
/// no evidence at all — is `unknown`. Silence never becomes a state.
fn state_of(e: &Evidence) -> (WireState, Option<String>) {
    if let Some(crate::code::TurnEnd::Error(message)) = &e.turn_end {
        return (WireState::Stuck, Some(sanitize_reason(message)));
    }
    if e.running && e.waiting {
        return (WireState::NeedsYou, None);
    }
    if e.running && e.busy {
        // A stalled turn is still running: quiet is not an error (contract §6.3, §6.4).
        return (WireState::Running, None);
    }
    if matches!(e.turn_end, Some(crate::code::TurnEnd::Clean)) {
        return (WireState::Done, None);
    }
    (WireState::Unknown, None)
}

/// Contract §3 `stuck_reason` is agreed free text ("Explicit error string"), so the raw
/// message is bounded and scrubbed before it reaches the wire, in this order:
/// 1. control characters flattened (one line in JSON);
/// 2. key-name redaction — the whole `key=value`, `key: value` or `key value` match for
///    `token secret password passwd pwd key auth authorization bearer cookie credential`
///    (case-insensitive, whole word, any value length);
/// 3. URL/bare userinfo — `scheme://user:pass@` and `user:pass@`;
/// 4. path-shaped redaction of every absolute path on both OS families — unix `/…`,
///    `~/…`, drive `C:\…`/`C:/…`, UNC `\\server\…`, including spaces and dots — plus
///    relative `./…` and `../…`; the whole path becomes `[redacted]` (there is no
///    home-prefix rewrite: `/Users/dfrazer2/x` is redacted, never turned into `~2/x`);
/// 5. token-like runs of 16+ `[A-Za-z0-9+/=_-]` as a backstop;
/// 6. clipped to 200 chars + `...`.
/// Redaction errs toward dropping content — an error string is a diagnostic, not a payload.
/// NOT implemented (deliberate): percent/unicode decoding of values, grapheme-boundary
/// clipping (the clip is char-boundary), and any `~`-form path rewriting.
fn sanitize_reason(message: &str) -> String {
    const MAX_CHARS: usize = 200;
    const TOKEN_RUN_MIN: usize = 16;
    // Pre-clip BEFORE any redactor: `TurnEnd::Error(String)` is unbounded and reaches the
    // HTTP handler per request, and the redactors (userinfo's backward scan in particular)
    // are only linear on a bounded input. Nothing visible is lost: the output is clipped
    // to 200 chars anyway. 4 KB is a byte bound taken at char boundaries.
    const MAX_INPUT_BYTES: usize = 4096;
    let mut s = String::new();
    for c in message.chars() {
        if s.len() + c.len_utf8() > MAX_INPUT_BYTES {
            break;
        }
        s.push(if c.is_control() { ' ' } else { c });
    }
    let s = redact_key_values(&s);
    let s = redact_userinfo(&s);
    let s = redact_paths(&s);
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-') {
            run.push(c);
        } else {
            flush_token_run(&mut out, &mut run, TOKEN_RUN_MIN);
            out.push(c);
        }
    }
    flush_token_run(&mut out, &mut run, TOKEN_RUN_MIN);
    if out.chars().count() > MAX_CHARS {
        let clipped: String = out.chars().take(MAX_CHARS).collect();
        format!("{clipped}...")
    } else {
        out
    }
}

/// `key=value` / `key: value` / `key value` for the secret key names: the whole match
/// (key + separators + value tokens) becomes `[redacted]`, any value length. A value that
/// is itself a key chains (`Authorization: Bearer abc123` redacts as one match).
fn redact_key_values(s: &str) -> String {
    const KEYS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "key",
        "auth",
        "authorization",
        "bearer",
        "cookie",
        "credential",
    ];
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    'scan: while i < b.len() {
        // Whole-word boundary before the key (so `author`/`monkey` never match).
        if i == 0 || !b[i - 1].is_ascii_alphanumeric() {
            // Longest match first: `authorization` must beat its own prefix `auth`.
            let mut best: Option<usize> = None;
            for k in KEYS {
                if i + k.len() <= b.len()
                    && b[i..i + k.len()].eq_ignore_ascii_case(k.as_bytes())
                    && best.is_none_or(|len| k.len() > len)
                {
                    best = Some(k.len());
                }
            }
            if let Some(klen) = best {
                let mut j = i + klen;
                let sep_start = j;
                while j < b.len() && (b[j] == b'=' || b[j] == b':' || b[j].is_ascii_whitespace()) {
                    j += 1;
                }
                // A separator (or end of string) is what makes it `key …`, not `author`.
                if j > sep_start || j >= b.len() {
                    loop {
                        let tok_start = j;
                        while j < b.len() && !b[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j == tok_start {
                            break;
                        }
                        let is_key = KEYS.iter().any(|k| {
                            j - tok_start == k.len() && b[tok_start..j].eq_ignore_ascii_case(k.as_bytes())
                        });
                        let after = j;
                        while j < b.len() && (b[j] == b'=' || b[j] == b':' || b[j].is_ascii_whitespace()) {
                            j += 1;
                        }
                        if !is_key || j == after {
                            break;
                        }
                    }
                    out.push_str("[redacted]");
                    i = j;
                    continue 'scan;
                }
            }
        }
        let ch = s[i..].chars().next().expect("char at i");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `scheme://user:pass@` and bare `user:pass@`: the `user:pass@` part becomes
/// `[redacted]` (the host after it is not a secret and keeps its shape).
fn redact_userinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'@' {
            // Nearest `:` before the `@` with no whitespace, `/`, `?` or `#` between them.
            // Bounded twice: back to `last` (the end of the previous replacement) and to a
            // fixed max distance — the FULL pre-clip window (4 KB), so every credential
            // inside the clip is covered by the scan (DoS: TurnEnd::Error is unbounded
            // and reaches the HTTP handler per request; the pre-clip caps the input).
            const MAX_BACK: usize = 4096;
            let floor = i.saturating_sub(MAX_BACK).max(last);
            let mut c = i;
            let mut colon = None;
            while c > floor {
                c -= 1;
                let ch = b[c];
                if ch.is_ascii_whitespace() || ch == b'/' || ch == b'?' || ch == b'#' {
                    break;
                }
                if ch == b':' {
                    colon = Some(c);
                    break;
                }
            }
            if let Some(colon) = colon
                && colon + 1 < i // pass non-empty
            {
                // User part: back from the `:` to whitespace, `/`, `@` or the start.
                let mut u = colon;
                while u > last
                    && !b[u - 1].is_ascii_whitespace()
                    && b[u - 1] != b'/'
                    && b[u - 1] != b'@'
                {
                    u -= 1;
                }
                if u < colon {
                    out.push_str(&s[last..u]);
                    out.push_str("[redacted]");
                    last = i + 1;
                }
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

/// Every absolute path on both OS families (unix `/…`, `~/…`, drive `C:\…`/`C:/…`, UNC
/// `\\server\…`) plus relative `./…`/`../…`, including spaces and dots, is replaced
/// wholesale with `[redacted]`. A space continues a path only while the next character is
/// still path-shaped (so `…/Application Support/…` is one path), which can swallow trailing
/// prose until a non-path character — over-redaction is the safe direction here.
fn redact_paths(s: &str) -> String {
    let b = s.as_bytes();
    let is_path_char = |c: u8| {
        c.is_ascii_alphanumeric()
            || matches!(c, b'/' | b'\\' | b'.' | b'_' | b'-' | b'+' | b'%' | b'#' | b'@' | b'~' | b':' | b'\'')
    };
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        let prev_ok = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        let start = prev_ok
            && (b[i] == b'/'
                || (b[i] == b'~' && i + 1 < b.len() && b[i + 1] == b'/')
                || (b[i] == b'.'
                    && i + 1 < b.len()
                    && (b[i + 1] == b'/' || (i + 2 < b.len() && b[i + 1] == b'.' && b[i + 2] == b'/')))
                || (b[i].is_ascii_alphabetic()
                    && i + 2 < b.len()
                    && b[i + 1] == b':'
                    && (b[i + 2] == b'/' || b[i + 2] == b'\\'))
                || (b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'\\'));
        if start {
            let mut j = i;
            while j < b.len() {
                if is_path_char(b[j]) {
                    j += 1;
                } else if b[j] == b' ' && j + 1 < b.len() && is_path_char(b[j + 1]) {
                    j += 1;
                } else {
                    break;
                }
            }
            if j > i {
                out.push_str(&s[last..i]);
                out.push_str("[redacted]");
                last = j;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

/// A run long enough to be a token/blob reads as one opaque replacement.
fn flush_token_run(out: &mut String, run: &mut String, min: usize) {
    if run.chars().count() >= min {
        out.push_str("[redacted]");
    } else {
        out.push_str(run);
    }
    run.clear();
}

/// What a pending question carries on the wire (contract §3 `QuestionEvidence`).
#[derive(Debug, Clone)]
struct Question {
    prompt: String,
    options: Vec<String>,
    tool_name: Option<String>,
    source_evidence: String,
}

fn question_json(q: &Question) -> Value {
    json!({
        "prompt": q.prompt,
        "options": q.options,
        "tool_name": q.tool_name,
        "source_evidence": q.source_evidence,
        "status": "pending",
        // Deferred in v1 (contract §3): a pending question has no resolution by definition,
        // and an absent resolution must never make a stale one actionable (§6.2).
        "resolution_evidence": null,
    })
}

/// The question this session is holding open, from the live manager state.
fn live_question(state: &AppState, id: &str) -> Option<Question> {
    let live = state.live.lock().unwrap();
    let agent = live.get(id)?;
    if let Some((_, ev)) = agent.questions.first() {
        return question_from_event(ev);
    }
    if let Some((_, ev)) = agent.permissions.first() {
        return question_from_event(ev);
    }
    agent.auth.as_ref().map(|_| Question {
        prompt: "Sign-in required".into(),
        options: vec![],
        tool_name: None,
        source_evidence: "authRequired (agent)".into(),
    })
}

/// The wire question out of a `question` or `permission` CodeEvent as the event loop stored it.
fn question_from_event(ev: &Value) -> Option<Question> {
    if let Some(form) = ev.get("form") {
        let q = form["questions"].as_array()?.first()?;
        let options = q["options"]
            .as_array()
            .map(|os| os.iter().filter_map(|o| o["label"].as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        return Some(Question {
            prompt: q["prompt"].as_str()?.to_owned(),
            options,
            // An agent's own question form is not a tool call; nothing to name.
            tool_name: None,
            source_evidence: "agent question (live_memory)".into(),
        });
    }
    let req = ev.get("request")?;
    let tool = &req["toolCall"];
    let tool_name = tool["title"].as_str().filter(|t| !t.is_empty()).map(str::to_owned);
    // A permission request that is a menu reads as the card the app shows; a safety prompt has
    // no card, so its options are the raw allow/reject names.
    let (prompt, options) = match crate::code::questions::from_permission(tool, &req["options"]) {
        Some(form) => {
            let q = form.questions.first()?;
            (q.prompt.clone(), q.options.iter().map(|o| o.label.clone()).collect())
        }
        None => {
            let prompt = tool_name.clone().unwrap_or_else(|| "Permission requested".into());
            let options = req["options"]
                .as_array()
                .map(|os| os.iter().filter_map(|o| o["name"].as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            (prompt, options)
        }
    };
    Some(Question {
        prompt,
        options,
        source_evidence: match &tool_name {
            Some(t) => format!("{t} (tool_use)"),
            None => "permission request (live_memory)".into(),
        },
        tool_name,
    })
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// The title, falling back to the folder's name as the contract requires.
fn title(s: &CodeSession) -> String {
    if s.title.trim().is_empty() {
        project_name(&s.cwd)
    } else {
        s.title.clone()
    }
}

fn project_name(cwd: &str) -> String {
    std::path::Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| cwd.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// The fixture Central reviews against, copied **byte-identical** from Central's scrubbed
    /// copy (rewritten commit `fc32611`, pushed main `edde078`, sha256 `eb577521…`). Central's
    /// pre-scrub history carried two real local session UUIDs and a real session title, which
    /// the scrub removed, so no real ids, titles or home-directory paths live in this repo's
    /// tests. Shape, states and keys are unchanged: the route's response must match that
    /// shape — same keys, same types, no envelope `version`.
    const FIXTURE: &str = include_str!("../tests/fixtures/daemon_sessions_golden_synthetic.json");

    fn state() -> (AppState, crate::test_support::TestDir) {
        state_named("sessions-api")
    }

    fn state_named(name: &str) -> (AppState, crate::test_support::TestDir) {
        let dir = crate::test_support::short_dir(name);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh = crate::mesh::Mesh::new(db.clone(), dir.to_path_buf(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let emit: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        (AppState::new(db, dir.to_path_buf(), mesh, emit), dir)
    }

    fn get(token: Option<&str>, uri: &str) -> Request<Body> {
        let mut b = Request::builder().uri(uri);
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(Body::empty()).unwrap()
    }

    async fn body_json(res: Response) -> Value {
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    // ---- the state mapper (contract §6) ----

    fn ev() -> Evidence {
        Evidence {
            running: false,
            busy: false,
            waiting: false,
            turn_end: None,
            question: None,
            last_activity_at: None,
            live: false,
        }
    }

    fn pending_question() -> Question {
        Question {
            prompt: "Approve?".into(),
            options: vec!["Approve".into(), "Reject".into()],
            tool_name: Some("ask_question".into()),
            source_evidence: "ask_question (tool_use)".into(),
        }
    }

    #[test]
    fn all_five_states_come_from_affirmative_evidence() {
        let mut e = ev();
        e.running = true;
        e.waiting = true;
        e.question = Some(pending_question());
        assert_eq!(state_of(&e).0, WireState::NeedsYou, "live open request");

        let mut e = ev();
        e.turn_end = Some(crate::code::TurnEnd::Error("agent exited mid-turn".into()));
        assert_eq!(state_of(&e).0, WireState::Stuck, "explicit unrecovered error");
        assert_eq!(state_of(&e).1.as_deref(), Some("agent exited mid-turn"), "stuck_reason");

        let mut e = ev();
        e.running = true;
        e.busy = true;
        assert_eq!(state_of(&e).0, WireState::Running, "turn in flight");

        let mut e = ev();
        e.turn_end = Some(crate::code::TurnEnd::Clean);
        assert_eq!(state_of(&e).0, WireState::Done, "turn ended without error");

        assert_eq!(state_of(&ev()).0, WireState::Unknown, "no evidence at all");
    }

    #[test]
    fn silence_never_becomes_a_state() {
        // Stopped, idle, quiet: without affirmative evidence the answer is `unknown`, never
        // `done` (no completion seen) and never `stuck` (no error seen).
        let mut e = ev();
        e.running = false;
        e.busy = false;
        assert_eq!(state_of(&e).0, WireState::Unknown);
        let mut e = ev();
        e.running = true; // alive but never had a turn we saw end
        assert_eq!(state_of(&e).0, WireState::Unknown);
        let mut e = ev();
        e.busy = true; // busy without a running agent proves nothing
        assert_eq!(state_of(&e).0, WireState::Unknown);
    }

    #[test]
    fn a_stale_question_is_never_actionable() {
        // Contract §6.2: question evidence from an earlier turn whose turn has moved on must
        // not come back `needs_you`, and a null resolution must not make it actionable.
        let mut e = ev();
        e.running = true;
        e.busy = false;
        e.turn_end = Some(crate::code::TurnEnd::Clean);
        e.question = Some(pending_question());
        assert_eq!(state_of(&e).0, WireState::Done, "stale question must not be needs_you");
        assert_eq!(state_of(&e).1, None, "a done session carries no stuck_reason");
    }

    #[test]
    fn a_stalled_turn_is_running_not_stuck() {
        // Quiet is not an error (§6.3): a turn with nothing from the agent stays `running`.
        let mut e = ev();
        e.running = true;
        e.busy = true;
        assert_eq!(state_of(&e).0, WireState::Running);
    }

    #[test]
    fn an_explicit_error_wins_over_waiting_and_busy() {
        let mut e = ev();
        e.running = true;
        e.busy = true;
        e.waiting = true;
        e.question = Some(pending_question());
        e.turn_end = Some(crate::code::TurnEnd::Error("the turn ended with an error".into()));
        assert_eq!(state_of(&e).0, WireState::Stuck, "unrecovered error beats everything else");
    }

    #[tokio::test]
    async fn stuck_reason_redacts_the_home_path_and_the_token() {
        // The contract key is agreed free text ("Explicit error string"), so an error
        // string carrying a home-directory path and a token must not reach the response
        // verbatim (Ship's probe: the raw message used to pass through from state_of).
        let (s, dir) = state();
        let id = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "patchbay", "default")
            .expect("session row")
            .id
            .clone();
        let home = crate::code::agents::home_dir().expect("home dir");
        let path = home
            .join("Library")
            .join("Application Support")
            .join("dev.patchbay.app")
            .join("web-token");
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef"; // 48 hex, like web-token
        s.code.note_turn_end(
            &id,
            crate::code::TurnEnd::Error(format!("agent died reading {} with token={}", path.display(), token)),
        );
        let tok = crate::web_token::load_token(&dir, false).unwrap();
        let res = router(s.clone(), tok.clone(), DAEMON)
            .oneshot(get(Some(&tok), "/api/v1/sessions"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        let session = &body["sessions"][0];
        assert_eq!(session["state"], json!("stuck"), "explicit error is stuck");
        let reason = session["stuck_reason"].as_str().expect("stuck_reason text");
        let home_s = home.to_str().expect("home utf-8");
        let path_s = path.to_str().expect("path utf-8");
        assert!(!reason.contains(home_s), "home directory must be redacted: {reason}");
        assert!(!reason.contains(path_s), "the path must not appear: {reason}");
        assert!(!reason.contains(token), "the token must be redacted: {reason}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stuck_reason_redacts_paths_secrets_and_userinfo() {
        // Ship's battery: every shape must come out redacted, never verbatim.
        let cases: &[&str] = &[
            "/etc/passwd",
            "/home/bob/x",
            r"C:\Users\alice\x",
            r"\\server\share\f",
            "/Users/dfrazer2/x",
            "token=abc",
            "Bearer abc123",
            "user:pass@host",
        ];
        for c in cases {
            let out = sanitize_reason(c);
            assert!(!out.contains(c), "must not survive verbatim: {c:?} -> {out:?}");
            assert!(out.contains("[redacted]"), "expected a redaction marker: {c:?} -> {out:?}");
        }
        // A path is redacted AS A PATH — never rewritten to a `~` form (`~2/x` hazard).
        let out = sanitize_reason("/Users/dfrazer2/x");
        assert!(!out.contains("~2/x"), "no home-prefix rewrite: {out:?}");
    }

    #[test]
    fn a_benign_stuck_reason_is_untouched() {
        // Ordinary diagnostics pass through byte-for-byte (no false redactions).
        assert_eq!(sanitize_reason("agent exited mid-turn"), "agent exited mid-turn");
    }

    #[test]
    fn hostile_at_flood_is_bounded_and_fast() {
        // DoS regression: `TurnEnd::Error(String)` is unbounded and reaches the HTTP
        // handler per request. Pre-clip (4 KB) + the bounded userinfo backward scan keep
        // an `@`-flood linear; the output stays within the clip bound.
        let start = std::time::Instant::now();
        let out1 = sanitize_reason(&"a@".repeat(100_000)); // 200k chars
        let out2 = sanitize_reason(&"@".repeat(100_000)); // 100k chars
        let out3 = sanitize_reason(&"a@".repeat(500_000)); // 1MB — Ship's delta shape
        let out4 = sanitize_reason(&"@".repeat(500_000)); // 1MB
        let elapsed = start.elapsed();
        assert!(out1.chars().count() <= 203, "clip bound: {}", out1.chars().count());
        assert!(out2.chars().count() <= 203, "clip bound: {}", out2.chars().count());
        assert!(out3.chars().count() <= 203, "clip bound: {}", out3.chars().count());
        assert!(out4.chars().count() <= 203, "clip bound: {}", out4.chars().count());
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "must complete well under a second, took {elapsed:?}"
        );
    }

    #[test]
    fn long_userinfo_within_the_clip_window_is_redacted() {
        // Ship's two raw bypass cases: a password longer than a short scan window but
        // well inside the 4 KB pre-clip must still be redacted (it passed through
        // unchanged when MAX_BACK was 128).
        for pw in ["pw!", "pw."] {
            let password = pw.repeat(60);
            let input = format!("u:{password}!@h");
            let out = sanitize_reason(&input);
            assert!(!out.contains(&password), "password must not appear: {out:?}");
            assert!(!out.contains(&input), "input must not survive verbatim: {out:?}");
            assert!(out.contains("[redacted]"), "expected redaction: {out:?}");
        }
        // The second raw shape ends the password with its own separator before the `@`.
        let password2 = "pw.".repeat(60);
        let input2 = format!("u:{password2}.@h");
        let out2 = sanitize_reason(&input2);
        assert!(!out2.contains(&password2), "password must not appear: {out2:?}");
        assert!(!out2.contains(&input2), "input must not survive verbatim: {out2:?}");
    }

    #[test]
    fn table_driven_battery_edges() {
        // Redacted shapes (the cases the first battery did not cover).
        let redacted: &[&str] = &[
            "~/Library/x",
            "C:/Users/bob/x",
            "./rel/path",
            "../rel/path",
            "/a b/c",
            "password=abc",
            "Password: x tail",
            "api_key=abc",
            "Authorization: Bearer abc123",
            "https://user:pass@example.com/p?token=abc",
        ];
        for c in redacted {
            let out = sanitize_reason(c);
            assert!(out.contains("[redacted]"), "expected redaction: {c:?} -> {out:?}");
            assert!(!out.contains(c), "must not survive verbatim: {c:?} -> {out:?}");
        }
        // Near-misses that must stay untouched (the false-positive samples).
        for c in ["author", "monkey", "keystone", "and/or", "TCP/IP"] {
            assert_eq!(sanitize_reason(c), c, "must stay untouched: {c:?}");
        }
        // The clip: bounded output with the marker.
        let long = "word ".repeat(100);
        let out = sanitize_reason(&long);
        assert!(out.chars().count() <= 203, "clip bound: {}", out.chars().count());
        assert!(out.ends_with("..."), "clip marker: {out:?}");
    }

    #[test]
    fn fuzz_lite_never_panics_and_always_clips() {
        // Deterministic xorshift over a hostile alphabet (letters, @ : / \ . = ~ % - ? #,
        // space): no panics, no unbounded output.
        let alphabet: Vec<char> = "abcXYZ019@:/\\.=_~% -?#".chars().collect();
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for n in 0..1000 {
            let len = (state as usize % 300) + 1;
            let mut s = String::new();
            for _ in 0..len {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                s.push(alphabet[(state >> 33) as usize % alphabet.len()]);
            }
            let out = sanitize_reason(&s);
            assert!(out.chars().count() <= 203, "iteration {n}: clip bound: {out:?}");
        }
    }

    // ---- the route ----

    #[tokio::test]
    async fn the_token_file_is_the_one_discovery_path_for_both_surfaces() {
        use crate::web_token::load_token;
        let (s, dir) = state();
        // The same file both processes create and read (app-only and patchbayd-only hosts each
        // read this one path; both running share it).
        let token = load_token(&dir, false).expect("token created");
        assert_eq!(load_token(&dir, false).unwrap(), token, "second reader gets the same token");

        for surface in [DAEMON, APP] {
            let res = router(s.clone(), token.clone(), surface)
                .oneshot(get(Some(&token), "/api/v1/sessions"))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{}", surface.provider);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_or_wrong_token_is_refused() {
        let (s, dir) = state();
        let r = || router(s.clone(), "right-token".into(), DAEMON);
        for (tok, want) in [(None, StatusCode::UNAUTHORIZED), (Some("wrong"), StatusCode::UNAUTHORIZED)] {
            let res = r().oneshot(get(tok, "/api/v1/sessions")).await.unwrap();
            assert_eq!(res.status(), want, "token {tok:?}");
        }
        let res = r().oneshot(get(Some("right-token"), "/api/v1/sessions")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_teams_board_needs_the_token_and_is_mounted_on_both_hosts() {
        let (s, dir) = state_named("teams-board");
        let registry = Arc::new(crate::shares::ShareRegistry::load(&dir, crate::shares::DEFAULT_BASE_URL.to_owned(), "node".to_owned()));
        let apps = [
            router(s.clone(), "right".into(), DAEMON),
            router(s.clone(), "right".into(), APP),
            crate::shares::app_router(registry, s.clone(), Some("right".into())),
        ];
        let from = |ip: &str, tok: Option<&str>, uri: &str| {
            let mut r = get(tok, uri);
            let peer: std::net::SocketAddr = format!("{}:5555", if ip.contains(':') { format!("[{ip}]") } else { ip.to_owned() }).parse().unwrap();
            r.extensions_mut().insert(axum::extract::ConnectInfo(peer));
            r
        };
        for app in apps {
            for tok in [None, Some("wrong"), Some("")] {
                let res = app.clone().oneshot(from("127.0.0.1", tok, "/api/v1/teams/board")).await.unwrap();
                assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "token {tok:?}");
            }
            // Bad query without a token is 401, not 400: auth comes first.
            let res = app.clone().oneshot(from("127.0.0.1", None, "/api/v1/teams/board?team=%ff")).await.unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
            // Loopback only: a valid token from another address, or from none, is 403.
            for ip in ["192.168.1.5", "100.64.0.1", "2001:db8::1"] {
                let res = app.clone().oneshot(from(ip, Some("right"), "/api/v1/teams/board")).await.unwrap();
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "peer {ip}");
            }
            let res = app.clone().oneshot(get(Some("right"), "/api/v1/teams/board")).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "no peer address fails closed");
            for ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
                let res = app.clone().oneshot(from(ip, Some("right"), "/api/v1/teams/board")).await.unwrap();
                assert_eq!(res.status(), StatusCode::OK, "peer {ip}");
            }
            let res = app.clone().oneshot(from("127.0.0.1", Some("right"), "/api/v1/teams/board")).await.unwrap();
            let body = body_json(res).await;
            assert_eq!((body["schema"].as_str(), body["teams"].clone()), (Some("patchbay.teams.board"), json!([])));
            let res = app.clone().oneshot(from("127.0.0.1", Some("right"), "/api/v1/teams/board?version=2")).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            let res = app.clone().oneshot(Request::builder().method("POST").uri("/api/v1/teams/board").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
        assert!(!dir.join("teams.db").exists(), "a read never creates the database");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_app_router_answers_404_for_websockets_and_commands() {
        // The app's listener gets the read-only route and nothing else: no `/ws`, which on
        // patchbayd is full command power behind the same token, and no other path a command
        // could be reached through.
        let (s, dir) = state();
        let token = crate::web_token::load_token(&dir, false).unwrap();
        let registry = Arc::new(crate::shares::ShareRegistry::load(
            &dir,
            crate::shares::DEFAULT_BASE_URL.to_owned(),
            "node".to_owned(),
        ));
        let app = crate::shares::app_router(registry, s.clone(), Some(token.clone()));

        for path in ["/ws", "/api", "/api/v1", "/api/v1/commands", "/api/v1/sessions/abc", "/commands", "/code"] {
            let res = app.clone().oneshot(get(Some(&token), path)).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "the app router must not serve {path}");
        }
        let res = app.clone().oneshot(get(Some(&token), "/api/v1/sessions")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "but it does serve the read-only route");
        // Read-only: a write-shaped request has no route at all.
        let res = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/v1/sessions").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "POST must not be handled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_app_only_host_creates_the_token_and_serves_the_route() {
        // What `shares::spawn` does on an app-only host (the case -04 exists for): no token file
        // in a fresh data folder, `load_token` CREATES it (0600) and only a creation failure
        // would leave the route unmounted — so the app-only host gets live status.
        let (s, dir) = state();
        let token_path = dir.join("web-token");
        assert!(!token_path.exists(), "fresh data folder has no token yet");
        let token = crate::web_token::load_token(&dir, false).expect("spawn's call creates it");
        assert!(token_path.exists(), "the call spawn() makes must create the file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "created 0600");
        }
        let registry = Arc::new(crate::shares::ShareRegistry::load(
            &dir,
            crate::shares::DEFAULT_BASE_URL.to_owned(),
            "node".to_owned(),
        ));
        let app = crate::shares::app_router(registry, s.clone(), Some(token.clone()));
        let res = app.clone().oneshot(get(Some(&token), "/api/v1/sessions")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "app-only host answers with live status");
        let body = body_json(res).await;
        assert_eq!(body["provider"], json!(APP.provider), "labelled as this surface");
        let res = app.oneshot(get(Some(&token), "/ws")).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "still no /ws");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_port_is_double_booked_by_design_and_that_stays_documented() {
        // `shares::DEFAULT_BASE_URL` and patchbayd's `--listen` default are both
        // `127.0.0.1:4420`, so a host running both has one port for two servers and the first
        // binder wins (docs/headless.md). pb-20261110-04 does not change the port behaviour —
        // it only makes the consequence discoverable, so this pins the note to the code.
        assert_eq!(crate::shares::DEFAULT_BASE_URL, "http://127.0.0.1:4420");
        let bin = include_str!("bin/patchbayd.rs");
        assert!(bin.contains("\"127.0.0.1:4420\""), "patchbayd's --listen default must stay 4420 for the note to hold");
        let docs = include_str!("../../docs/headless.md");
        assert!(docs.contains("double-booked by design"), "the port conflict must stay documented");
    }

    // ---- per-session Teams state (pb-20261110-19) ----

    /// Send everything `from` has that `to` lacks (the mesh sync test loop, via the public API).
    fn sync_db(from: &crate::db::Db, to: &crate::db::Db) {
        use crate::mesh::sync::{apply, merge, ops_since, record_upto, version_vector};
        let mut vv = to.with_conn(|c| version_vector(c)).unwrap();
        loop {
            let b = from.with_conn(|c| ops_since(c, &vv, 12)).unwrap();
            merge(&mut vv, &b.upto);
            to.with_conn(|c| apply(c, &b.ops, &())).unwrap();
            to.with_conn(|c| record_upto(c, &b.upto)).unwrap();
            if !b.more {
                break;
            }
        }
    }

    async fn attach_team(s: &AppState, proj: &std::path::Path, slug: &str, session_id: &str, seat: &str) -> String {
        let team = crate::teams::create_team(
            s,
            serde_json::from_value(json!({
                "templateId": "builtin-triage-desk", "slug": slug, "cwd": proj.to_string_lossy(),
                "exportDir": proj.parent().unwrap().join("out").to_string_lossy(),
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        crate::teams::team_attach(s, team.id.clone(), session_id.to_owned(), seat.into()).await.unwrap();
        team.id
    }

    #[tokio::test]
    async fn a_sessions_teams_field_is_its_own_team_and_seat() {
        let (s, dir) = state();
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let a = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let b = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let plain = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let alpha = attach_team(&s, &proj, "alpha", &a.id, "coordinator").await;
        let beta = attach_team(&s, &proj, "beta", &b.id, "advisor").await;

        let env = envelope(&s, APP).unwrap();
        let rec = |id: &str| env["sessions"].as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
        assert_eq!(
            rec(&a.id)["teams"],
            json!({ "team_id": alpha, "team_name": "alpha", "seat": "coordinator", "role": "Coordinator" })
        );
        assert_eq!(
            rec(&b.id)["teams"],
            json!({ "team_id": beta, "team_name": "beta", "seat": "advisor", "role": "Advisor" })
        );
        assert_ne!(rec(&a.id)["teams"], rec(&b.id)["teams"], "two sessions on different teams report differently");
        assert!(rec(&plain.id)["teams"].is_null(), "a non-team session reports null, never a made-up value");
        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_remote_sessions_teams_state_comes_from_the_synced_row_and_never_fabricates() {
        let (a, da) = state_named("sessions-api-a");
        let (b, db) = state_named("sessions-api-b");
        let proj = da.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let session = a.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let team = attach_team(&a, &proj, "alpha", &session.id, "coordinator").await;

        sync_db(&a.db, &b.db);
        assert!(!b.data_dir.join("teams.db").exists(), "B knows nothing from a local teams.db");
        let env = envelope(&b, APP).unwrap();
        let r = env["sessions"].as_array().unwrap().iter().find(|r| r["id"] == session.id).cloned().unwrap();
        assert_eq!(r["teams"], json!({ "team_id": team, "team_name": "alpha", "seat": "coordinator", "role": "Coordinator" }));

        // An older host sends no such row: null, not a made-up value.
        b.db.with_conn(|c| c.execute("DELETE FROM session_team_state", []).unwrap());
        let env = envelope(&b, APP).unwrap();
        let r = env["sessions"].as_array().unwrap().iter().find(|r| r["id"] == session.id).cloned().unwrap();
        assert!(r["teams"].is_null());
        a.db.release_files();
        b.db.release_files();
        let _ = std::fs::remove_dir_all(&da);
        let _ = std::fs::remove_dir_all(&db);
    }

    #[tokio::test]
    async fn a_local_membership_change_keeps_a_peers_synced_teams_row() {
        let (a, da) = state_named("sessions-api-c");
        let (b, db) = state_named("sessions-api-d");
        let proj_a = da.join("proj");
        let proj_b = db.join("proj");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        let sa = a.db.create_code_session(proj_a.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let team_a = attach_team(&a, &proj_a, "alpha", &sa.id, "coordinator").await;

        // A's row reaches B, which hosts nothing of A's.
        sync_db(&a.db, &b.db);
        // B is a team host too: its own membership change must not wipe A's synced row.
        let sb = b.db.create_code_session(proj_b.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let team_b = attach_team(&b, &proj_b, "beta", &sb.id, "advisor").await;
        // A peer's already-recorded ops are not resent, so the row must have survived locally.
        sync_db(&a.db, &b.db);

        let env = envelope(&b, APP).unwrap();
        let rec = |id: &str| env["sessions"].as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
        assert_eq!(rec(&sa.id)["teams"]["team_id"], json!(team_a), "A's synced row survived B's local publish");
        assert_eq!(rec(&sa.id)["teams"]["seat"], json!("coordinator"));
        assert_eq!(rec(&sb.id)["teams"]["team_id"], json!(team_b), "B's own row is reported");
        a.db.release_files();
        b.db.release_files();
        let _ = std::fs::remove_dir_all(&da);
        let _ = std::fs::remove_dir_all(&db);
    }

    #[tokio::test]
    async fn a_moved_membership_never_blocks_the_next_local_publish() {
        let (s, dir) = state_named("sessions-api-e");
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let moved = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        attach_team(&s, &proj, "alpha", &moved.id, "coordinator").await;
        // The session moves to another host; its teams.db membership stays here (nothing detaches it).
        s.db.set_code_session_host(&moved.id, "another-node", proj.to_str().unwrap(), None).unwrap();
        // What the new host published for it.
        s.db.with_conn(|c| {
            c.execute(
                "UPDATE session_team_state SET team_id = 'new-host-team', team_name = 'gamma', seat = 'advisor', role = 'Advisor' \
                 WHERE session_id = ?1",
                [&moved.id],
            )
            .unwrap()
        });
        let other = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        let other_team = attach_team(&s, &proj, "beta", &other.id, "advisor").await;
        let rows = s.db.session_team_states().unwrap();
        let m = rows.get(&moved.id).unwrap();
        assert_eq!((m.team_id.as_str(), m.seat.as_str()), ("new-host-team", "advisor"), "the new host's row is not overwritten");
        assert_eq!(rows.get(&other.id).map(|t| t.team_id.as_str()), Some(other_team.as_str()));
        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unattributable_teams_row_survives_a_local_publish() {
        let (s, dir) = state_named("sessions-api-f");
        let proj = dir.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let orphan = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        // A row with no host and no local teams.db membership: only the DELETE could remove it.
        s.db.with_conn(|c| {
            c.execute("UPDATE code_sessions SET host_node = NULL WHERE id = ?1", [&orphan.id]).unwrap();
            c.execute(
                "INSERT INTO session_team_state(session_id, team_id, team_name, seat, role, updated_at) \
                 VALUES (?1, 'remote-team', 'gamma', 'advisor', 'Advisor', 0)",
                [&orphan.id],
            )
            .unwrap()
        });
        let other = s.db.create_code_session(proj.to_str().unwrap(), None, "patchbay", "default").unwrap();
        attach_team(&s, &proj, "beta", &other.id, "advisor").await;
        let rows = s.db.session_team_states().unwrap();
        assert_eq!(rows.get(&orphan.id).map(|t| t.team_id.as_str()), Some("remote-team"), "a row that cannot be attributed is never deleted");
        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- golden fixture shape (acceptance input 2) ----

    #[tokio::test]
    async fn the_response_matches_the_golden_fixture_shape() {
        let (s, dir) = state();
        // A real row, so per-record shape is exercised.
        let row = s.db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "patchbay", "default")
            .expect("session row");
        // With a reported context fill, so the fixture's number shapes are checked too.
        let mut u = crate::usage::CodeUsageState::default();
        u.apply_context(&json!({ "used": 1200, "size": 200000, "_meta": { "autoCompactPercent": 85 } }));
        u.context_at = Some(1731278695000);
        s.db.set_code_usage(&row.id, &u).unwrap();
        let token = crate::web_token::load_token(&dir, false).unwrap();
        let res = router(s.clone(), token.clone(), DAEMON)
            .oneshot(get(Some(&token), "/api/v1/sessions"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;

        // The fixture: exactly `observed_at`, `provider`, `sessions` — no version key.
        let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
        let mut fk: Vec<String> = fixture.as_object().unwrap().keys().cloned().collect();
        fk.sort();
        assert_eq!(fk, ["observed_at", "provider", "sessions"], "fixture envelope keys");
        let mut bk: Vec<String> = body.as_object().unwrap().keys().cloned().collect();
        bk.sort();
        assert_eq!(bk, fk, "response envelope keys must match the fixture's (version lives in the path)");

        let sessions = body["sessions"].as_array().unwrap();
        assert!(!sessions.is_empty(), "the row above must be served");
        let fixture_sessions = fixture["sessions"].as_array().unwrap();
        let template = &fixture_sessions[0];
        for got in sessions {
            assert_same_shape("$.sessions[]", template, got);
            assert!(got["teams"].is_null(), "teams is REQUIRED null in v1 (pb-20261110-19)");
            let id = got["id"].as_str().unwrap();
            assert_eq!(got["capabilities"]["can_focus"], json!(true), "can_focus enabled by pb-20261110-05");
            assert!(got["capabilities"]["can_answer"] == json!(false), "can_answer is unbuilt");
            assert_eq!(got["capabilities"]["answer_type"], json!("none"));
            assert_eq!(got["navigation_target_uri"], json!(format!("patchbay://session/{id}")), "deep-link URI (pb-20261110-05)");
            assert!(matches!(got["state"].as_str(), Some("needs_you" | "stuck" | "running" | "done" | "unknown")));
        }
        // A pending question matches the fixture's question object shape too (nullable fields
        // may be null; the keys and types must match).
        let pending = question_json(&Question {
            prompt: "x".into(),
            options: vec!["a".into()],
            tool_name: None,
            source_evidence: "agent question (live_memory)".into(),
        });
        assert_same_shape("question", &fixture_sessions[0]["question"], &pending);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `expected` (fixture) and `got` (response) have the same shape: same keys and types.
    /// `null` matches only where the contract allows a null (see `NULLABLE`).
    fn assert_same_shape(path: &str, expected: &Value, got: &Value) {
        const NULLABLE: &[&str] = &[
            "$.sessions[].question",
            "$.sessions[].stuck_reason",
            "$.sessions[].last_activity_at",
            "$.sessions[].navigation_target_uri",
            "$.sessions[].question.tool_name",
            "$.sessions[].question.resolution_evidence",
            "$.sessions[].teams",
            "question.tool_name",
            "question.resolution_evidence",
        ];
        if got.is_null() || expected.is_null() {
            // Nullability comes from the contract (§3), not from the fixture: the fixture's
            // synthetic records simply have no stuck/late/deep-link values.
            assert!(
                NULLABLE.iter().any(|n| path == *n || path.ends_with(&n[1..])),
                "{path}: null on a field the contract requires non-null (fixture: {expected}, response: {got})"
            );
            return;
        }
        match (expected, got) {
            (Value::Object(e), Value::Object(g)) => {
                let ek: std::collections::BTreeSet<_> = e.keys().collect();
                let gk: std::collections::BTreeSet<_> = g.keys().collect();
                assert_eq!(ek, gk, "{path}: key set differs from the fixture");
                for (k, ev) in e {
                    assert_same_shape(&format!("{path}.{k}"), ev, &g[k]);
                }
            }
            (Value::Array(e), Value::Array(g)) => {
                assert!(!e.is_empty(), "{path}: fixture has no template element");
                assert!(!g.is_empty(), "{path}: response array is empty where the fixture has records");
                for got in g {
                    assert_same_shape(&format!("{path}[]"), &e[0], got);
                }
            }
            (Value::Number(_), Value::Number(_)) => {}
            (Value::String(_), Value::String(_)) => {}
            (Value::Bool(_), Value::Bool(_)) => {}
            _ => panic!("{path}: type differs — fixture {expected}, response {got}"),
        }
    }

    #[test]
    fn local_surfaces_advertise_deep_link_focus_and_mesh_keeps_it_disabled() {
        let (s, dir) = state();
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "patchbay", "default")
            .expect("session row");
        let expected_uri = format!("patchbay://session/{}", sess.id);

        for surface in [DAEMON, APP] {
            let env = envelope(&s, surface).unwrap();
            let rec = &env["sessions"][0];
            assert_eq!(rec["capabilities"]["can_focus"], json!(true), "{}", surface.provider);
            assert_eq!(rec["navigation_target_uri"], json!(expected_uri), "{}", surface.provider);
        }

        let mesh = envelope(&s, MESH).unwrap();
        let mrec = &mesh["sessions"][0];
        assert_eq!(mrec["capabilities"]["can_focus"], json!(false));
        assert!(mrec["navigation_target_uri"].is_null());

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- the mesh gateway (pb-20261130-01) ----

    #[test]
    fn a_host_answers_only_for_the_sessions_it_hosts() {
        let (s, dir) = state();
        let mine = s.db.create_code_session("/tmp/mine", None, "grok", "default").unwrap();
        let theirs = s.db.create_code_session("/tmp/theirs", None, "grok", "default").unwrap();
        s.db.set_code_session_host(&theirs.id, "other-node", "/tmp/theirs", None).unwrap();
        let v = hosted_records(&s).unwrap();
        let ids: Vec<&str> = v["sessions"].as_array().unwrap().iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, [mine.id.as_str()]);
        s.db.release_files();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_session_whose_host_is_unreachable_is_unknown_without_a_question() {
        let (s, dir) = state();
        let theirs = s.db.create_code_session("/tmp/theirs", None, "grok", "default").unwrap();
        s.db.set_code_session_host(&theirs.id, "other-node", "/tmp/theirs", None).unwrap();
        // A turn outcome left here (the session moved away) is not evidence of what it does now.
        s.code.note_turn_end(&theirs.id, crate::code::TurnEnd::Error("left behind".into()));
        assert_eq!(envelope(&s, APP).unwrap()["sessions"][0]["state"], "stuck", "the leftover is really there");
        let env = mesh_envelope(&s).await.unwrap();
        let r = &env["sessions"][0];
        assert_eq!((&r["state"], &r["question"], &r["stuck_reason"]), (&json!("unknown"), &Value::Null, &Value::Null), "{r}");
        assert_eq!(r["observation_freshness"]["basis"], "sqlite_poll", "unreachable must not keep gateway live freshness: {r}");
        s.db.release_files();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_hosts_answer_supplies_evidence_and_nothing_else() {
        let base = || json!({
            "id": "s1", "title": "mine", "source": "patchbay_mesh_gateway", "state": "done", "question": null,
            "stuck_reason": null, "last_activity_at": 5, "navigation_target_uri": null,
            "observation_freshness": { "basis": "sqlite_poll", "observed_at": 1 },
            "field_provenance": { "state": "unknown" },
            "capabilities": { "can_focus": false, "can_answer": false, "answer_type": "none" },
        });
        let host = json!({
            "id": "s1", "title": "lie", "source": "elsewhere", "state": "stuck",
            "stuck_reason": "failed reading /Users/someone/secret.txt", "last_activity_at": 9,
            "navigation_target_uri": "https://example.invalid/", "capabilities": { "can_answer": true },
            "question": { "prompt": "Approve?", "options": ["Yes", 7], "source_evidence": "x", "status": "resolved" },
            "observation_freshness": { "basis": "made_up", "observed_at": 3 },
            "field_provenance": { "state": "live_memory" },
        });
        let r = with_host_evidence(base(), &host);
        assert_eq!(r["state"], "stuck");
        assert!(!r["stuck_reason"].as_str().unwrap().contains("/Users"), "re-redacted here: {r}");
        assert_eq!(r["last_activity_at"], 9);
        assert_eq!(r["question"], Value::Null, "stuck (or resolved) must not carry a pending question: {r}");
        assert_eq!(r["observation_freshness"], json!({ "basis": "live_memory", "observed_at": 3 }));
        assert_eq!((&r["title"], &r["source"]), (&json!("mine"), &json!("patchbay_mesh_gateway")));
        assert_eq!(r["navigation_target_uri"], Value::Null);
        assert_eq!(r["capabilities"]["can_answer"], false);
        // needs_you + explicit pending is the only shape that may carry a question.
        let asking = json!({
            "id": "s1", "state": "needs_you",
            "question": { "prompt": "Approve?", "options": ["Yes", 7], "source_evidence": "x", "status": "pending" },
            "last_activity_at": 9,
            "observation_freshness": { "observed_at": 3 },
            "field_provenance": { "state": "live_memory" },
        });
        let r = with_host_evidence(base(), &asking);
        assert_eq!(r["state"], "needs_you");
        assert_eq!(r["question"]["prompt"], "Approve?");
        assert_eq!(r["question"]["options"], json!(["Yes"]));
        assert_eq!(r["question"]["status"], "pending");
        let no_status = json!({
            "id": "s1", "state": "needs_you",
            "question": { "prompt": "Approve?", "options": ["Yes"], "source_evidence": "x" },
            "field_provenance": { "state": "live_memory" },
        });
        assert_eq!(with_host_evidence(base(), &no_status)["question"], Value::Null, "missing status must not become pending");
        // An answer that is not a record, or names no known state, leaves the session unknown.
        for bad in [json!([]), json!(42), json!({ "state": "winning" }), json!({ "state": 3 })] {
            let r = with_host_evidence(base(), &bad);
            assert_eq!((&r["state"], &r["question"]), (&json!("unknown"), &Value::Null), "{bad}");
        }
    }

    #[tokio::test]
    async fn context_fill_is_reported_per_session_and_unknown_stays_null() {
        let (s, dir) = state();
        let reported = s.db.create_code_session("/tmp/a", None, "grok", "default").unwrap();
        let mut u = crate::usage::CodeUsageState::default();
        u.apply_context(&json!({ "used": 250, "size": 1000, "_meta": { "autoCompactPercent": 85 } }));
        s.db.set_code_usage(&reported.id, &u).unwrap();
        // Cursor emits no usage_update: nothing was ever reported.
        let quiet = s.db.create_code_session("/tmp/b", None, "cursor", "default").unwrap();
        let zero = s.db.create_code_session("/tmp/c", None, "grok", "default").unwrap();
        s.db.set_code_usage(
            &zero.id,
            &crate::usage::CodeUsageState { context_tokens: Some(0), context_window: Some(1000), ..Default::default() },
        )
        .unwrap();

        let token = crate::web_token::load_token(&dir, false).unwrap();
        let res = router(s.clone(), token.clone(), DAEMON).oneshot(get(Some(&token), "/api/v1/sessions")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_json(res).await;
        let by = |id: &str| body["sessions"].as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();

        let r = by(&reported.id);
        assert_eq!(
            (r["contextUsed"].clone(), r["contextSize"].clone(), r["contextPercent"].clone(), r["autoCompactPercent"].clone()),
            (json!(250), json!(1000), json!(25), json!(85)),
            "{r}"
        );
        assert!(r["contextAsOf"].is_u64(), "the last report's time: {r}");

        let r = by(&quiet.id);
        for k in ["contextUsed", "contextSize", "contextPercent", "autoCompactPercent", "contextAsOf"] {
            assert!(r[k].is_null(), "{k} must be null, not 0, when never reported: {r}");
        }

        let r = by(&zero.id);
        assert_eq!((r["contextUsed"].clone(), r["contextPercent"].clone()), (json!(0), json!(0)), "a reported zero is 0, not null");
        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosts_context_fill_wins_and_junk_is_not_evidence() {
        let base = || json!({
            "id": "s1", "title": "mine", "source": "patchbay_mesh_gateway", "state": "done", "question": null,
            "stuck_reason": null, "last_activity_at": 5, "navigation_target_uri": null,
            "observation_freshness": { "basis": "sqlite_poll", "observed_at": 1 },
            "field_provenance": { "state": "unknown" },
            "capabilities": { "can_focus": false, "can_answer": false, "answer_type": "none" },
            "contextUsed": 10, "contextSize": 100, "contextPercent": 10, "autoCompactPercent": 85, "contextAsOf": 5
        });
        // The host's own, newer report wins.
        let host = json!({
            "state": "running", "contextUsed": 90, "contextSize": 100, "contextPercent": 90,
            "autoCompactPercent": null, "contextAsOf": 9
        });
        let r = with_host_evidence(base(), &host);
        assert_eq!((r["contextUsed"].clone(), r["contextPercent"].clone(), r["contextAsOf"].clone()), (json!(90), json!(90), json!(9)));
        assert!(r["autoCompactPercent"].is_null(), "an explicit null from the host clears the synced value");
        // An older host sends none: the synced row's own value stands.
        let r = with_host_evidence(base(), &json!({ "state": "running" }));
        assert_eq!(r["contextUsed"], 10);
        // A nonsense answer is not evidence.
        let r = with_host_evidence(base(), &json!({ "state": "running", "contextUsed": "lots", "contextSize": -1 }));
        assert!(r["contextUsed"].is_null() && r["contextSize"].is_null(), "{r}");
    }

    /// Size report for the observer reply cap (scratch fixtures only): the wire size of
    /// `remote.session_status` and the observer view of `remote.index` at 200 and 1,000
    /// sessions, as `Msg::RpcResult` JSON. Run: `cargo test --lib observer_size_report -- --ignored --nocapture`.
    #[test]
    #[ignore = "size report"]
    fn observer_size_report() {
        let (st, dir) = state();
        let mut made = 0usize;
        for n in [200usize, 1000] {
            while made < n {
                let s = st.db.create_code_session(&format!("/work/fixture/project-{made:04}/{}", "sub/".repeat(6)), Some("fixture:model"), "claude", "default").unwrap();
                let title = format!("Fixture session {made}: {}", "refactor the widget pipeline ".repeat(3));
                st.db.update_code_session(&s.id, Some(&format!("acp-{}", s.id)), Some(&title), None).unwrap();
                made += 1;
            }
            let status = serde_json::to_vec(&json!({ "id": 1, "ok": envelope(&st, MESH).unwrap(), "err": null })).unwrap().len();
            // The observer view `gateway::call` builds: streams and conversations emptied.
            let mut idx = crate::gateway::index(&st).unwrap();
            idx["streams"] = json!([]);
            idx["conversations"] = json!([]);
            let index = serde_json::to_vec(&json!({ "id": 1, "ok": idx, "err": null })).unwrap().len();
            println!("SIZE sessions={n} remote.session_status={status} remote.index_observer={index}");
        }
        // The largest event an observer gets: `remote://live` (id lists), and a nudge (null).
        let ids = |n: usize| (0..n).map(|i| format!("{:036}", i)).collect::<std::collections::BTreeSet<_>>();
        for n in [10usize, 1000] {
            let live = patchbay_mesh::remote::Live { permissions: ids(n), questions: ids(n), ..Default::default() };
            let ev = serde_json::to_vec(&json!({ "name": "remote://live", "payload": { "id": "s", "live": live } })).unwrap().len();
            println!("SIZE live_event open_permissions={n} open_questions={n} bytes={ev}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_cache_window_is_two_seconds_and_the_limit_is_per_member() {
        assert_eq!(CACHE_TTL, std::time::Duration::from_secs(2));
        let g = Gate::default();
        for _ in 0..8 {
            g.take_token("member-1").unwrap();
        }
        let e = g.take_token("member-1").unwrap_err().to_string();
        assert!(e.starts_with("rate limited:"), "{e}");
        // Keyed by member id: another member has its own bucket.
        g.take_token("member-2").unwrap();
    }

    #[test]
    fn buckets_stay_bounded() {
        let g = Gate::default();
        for i in 0..(MAX_BUCKETS * 2) {
            g.take_token(&format!("m{i}")).unwrap();
        }
        assert!(g.buckets.lock().unwrap().len() <= MAX_BUCKETS);
    }

    // ---- live activity_preview (pb-20261201-09) ----

    fn sse_event_chunks(chunk: &str) -> Vec<(Option<String>, Option<Value>)> {
        let mut out = Vec::new();
        for block in chunk.split("\n\n") {
            let block = block.trim();
            if block.is_empty() || block.starts_with(':') {
                continue;
            }
            let mut ev_name = None;
            let mut data_lines = Vec::new();
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    ev_name = Some(rest.trim().to_owned());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim_start().to_owned());
                }
            }
            if !data_lines.is_empty() {
                let parsed = serde_json::from_str::<Value>(&data_lines.join("\n")).ok();
                out.push((ev_name, parsed));
            }
        }
        out
    }

    struct SseReader {
        stream: axum::body::BodyDataStream,
        buf: String,
    }

    impl SseReader {
        fn new(res: Response) -> Self {
            Self { stream: res.into_body().into_data_stream(), buf: String::new() }
        }

        async fn next_event(&mut self, timeout: Duration) -> Option<(Option<String>, Value)> {
            use futures::StreamExt;
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                if let Some(idx) = self.buf.find("\n\n") {
                    let block = self.buf[..idx + 2].to_owned();
                    self.buf.drain(..idx + 2);
                    for (ev, data) in sse_event_chunks(&block) {
                        if let Some(val) = data {
                            return Some((ev, val));
                        }
                    }
                    continue;
                }
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return None;
                }
                match tokio::time::timeout(rem, self.stream.next()).await {
                    Ok(Some(Ok(bytes))) => {
                        self.buf.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    Ok(Some(Err(_))) | Ok(None) => return None,
                    Err(_) => return None,
                }
            }
        }
    }

    #[tokio::test]
    async fn user_message_origins_count_live_entries_during_a_first_turn() {
        use crate::code::acp::{CodeEvent, Delivery, Envelope};
        let (s, dir) = state();
        let sess = s.db.create_code_session(std::env::temp_dir().to_str().unwrap(), None, "codex", "default").unwrap();
        let counts = |s: &AppState| envelope(s, DAEMON).unwrap()["sessions"][0]["user_message_origins"].clone();
        assert_eq!(counts(&s), json!({ "person": 0, "agent": 0, "unstamped": 0 }));
        let _rx = s.code.attach_test_agent(&sess.id);
        let send = |id: &str, origin: &str, delivery| {
            crate::on_code_event(
                &s,
                Envelope {
                    code_session_id: sess.id.clone(),
                    event: CodeEvent::UserPrompt {
                        prompt_id: id.into(),
                        text: "hi".into(),
                        origin: origin.into(),
                        attachments: json!([{ "id": "a" }]),
                        delivery,
                    },
                },
            )
        };
        send("p1", "node-a", Delivery::Sent);
        send("p2", "agent:node-b:sess-c", Delivery::Steered);
        send("p3", "", Delivery::Sent);
        send("p1", "node-a", Delivery::Sent); // a repeat counts once
        send("p4", "node-a", Delivery::Queued); // not yet a user message
        // transcript_json is still NULL: the counts come from live memory.
        assert_eq!(counts(&s), json!({ "person": 1, "agent": 1, "unstamped": 1 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_activity_preview_streams_in_memory_and_tracks_tools() {
        use crate::code::acp::{CodeEvent, Delivery, Envelope};
        let (s, dir) = state();
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "codex", "default")
            .unwrap();
        // Before any live turn activity, activity_preview is omitted for backward compatibility.
        let initial = envelope(&s, DAEMON).unwrap();
        assert!(initial["sessions"][0].get("activity_preview").is_none());

        let _agent_rx = s.code.attach_test_agent(&sess.id);

        // 1. User prompt starts running turn.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::UserPrompt {
                    prompt_id: "p1".into(),
                    text: "Fix the SSE route".into(),
                    origin: "human".into(),
                    attachments: Value::Null,
                    delivery: Delivery::Sent,
                },
            },
        );
        // 2. First tool starts and finishes cleanly; `tool_call_update` omits `title`.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-read",
                        "title": "read_file src/App.css",
                        "kind": "read",
                        "status": "in_progress",
                        "rawInput": { "path": "/secret/raw/should-never-appear" }
                    }),
                },
            },
        );
        let env = envelope(&s, DAEMON).unwrap();
        let p = &env["sessions"][0]["activity_preview"];
        assert_eq!(env["sessions"][0]["state"], "running");
        assert_eq!(p["active_tool"], "read_file src/App.css");
        assert!(p.get("last_tool").is_none());
        assert_eq!(p["recent"].as_array().unwrap().last().unwrap()["kind"], "tool_running");

        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-read",
                        "status": "completed",
                        "rawOutput": "RAW_FILE_CONTENT_DO_NOT_LEAK"
                    }),
                },
            },
        );
        // 3. Second tool starts (`cargo test`), while previous completed tool stays in `last_tool`.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-test",
                        "title": "cargo test",
                        "kind": "execute",
                        "status": "in_progress"
                    }),
                },
            },
        );
        let env = envelope(&s, DAEMON).unwrap();
        let p = &env["sessions"][0]["activity_preview"];
        assert_eq!(p["active_tool"], "cargo test");
        assert_eq!(p["last_tool"], "read_file src/App.css");

        // Complete second tool, then stream assistant tokens across chunks before any disk flush.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-test",
                        "status": "completed"
                    }),
                },
            },
        );
        for chunk in ["Added ", "SSE ", "streaming!"] {
            crate::on_code_event(
                &s,
                Envelope {
                    code_session_id: sess.id.clone(),
                    event: CodeEvent::Update {
                        update: json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": chunk }
                        }),
                    },
                },
            );
        }
        let env = envelope(&s, APP).unwrap();
        let p = &env["sessions"][0]["activity_preview"];
        assert!(p.get("active_tool").is_none());
        assert_eq!(p["last_tool"], "cargo test");
        assert_eq!(p["last_message_role"], "assistant");
        assert_eq!(p["last_message_text"], "Added SSE streaming!");
        let recent = p["recent"].as_array().unwrap();
        // Contiguous assistant chunks coalesce into one recent entry rather than spamming tokens.
        assert_eq!(recent.last().unwrap()["kind"], "assistant");
        assert_eq!(recent.last().unwrap()["text"], "Added SSE streaming!");
        assert!(recent.iter().all(|r| r["kind"] != "tool_running"));

        // Finish turn cleanly: state becomes done, no active_tool/tool_running, preview preserved.
        crate::on_code_event(
            &s,
            Envelope { code_session_id: sess.id.clone(), event: CodeEvent::PromptDone { stop_reason: json!("end_turn"), stop_details: None } },
        );
        let env = envelope(&s, DAEMON).unwrap();
        assert_eq!(env["sessions"][0]["state"], "done");
        let p = &env["sessions"][0]["activity_preview"];
        assert!(p.get("active_tool").is_none());
        assert_eq!(p["last_tool"], "cargo test");
        assert_eq!(p["last_message_text"], "Added SSE streaming!");

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_turn_is_not_done_and_fails_its_active_tool() {
        use crate::code::acp::{CodeEvent, Delivery, Envelope};
        let (s, dir) = state();
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "claude", "default")
            .unwrap();
        let _agent_rx = s.code.attach_test_agent(&sess.id);
        let send = |event| crate::on_code_event(&s, Envelope { code_session_id: sess.id.clone(), event });
        send(CodeEvent::UserPrompt {
            prompt_id: "p1".into(),
            text: "Do it".into(),
            origin: "human".into(),
            attachments: Value::Null,
            delivery: Delivery::Sent,
        });
        send(CodeEvent::Update {
            update: json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc1",
                "title": "cargo test",
                "kind": "execute",
                "status": "in_progress"
            }),
        });
        send(CodeEvent::PromptDone { stop_reason: json!("refusal"), stop_details: None });
        let env = envelope(&s, DAEMON).unwrap();
        let st = &env["sessions"][0];
        assert_ne!(st["state"], "done", "a refusal must not read as a clean finish");
        let p = &st["activity_preview"];
        assert!(p.get("active_tool").is_none());
        let recent = p["recent"].as_array().unwrap();
        assert!(recent.iter().any(|r| r["kind"] == "error"), "an error activity is recorded");
        assert!(recent.iter().all(|r| r["kind"] != "tool_running"));

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn activity_preview_hygiene_excludes_thoughts_raw_payloads_and_enforces_bounds() {
        use crate::code::acp::{CodeEvent, Delivery, Envelope};
        let (s, dir) = state();
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "claude", "default")
            .unwrap();
        let _agent_rx = s.code.attach_test_agent(&sess.id);

        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::UserPrompt {
                    prompt_id: "p1".into(),
                    text: "Run check".into(),
                    origin: "human".into(),
                    attachments: Value::Null,
                    delivery: Delivery::Sent,
                },
            },
        );
        // Thought chunks MUST never surface anywhere in activity_preview.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "SECRET_INTERNAL_THOUGHT_CHAIN" }
                    }),
                },
            },
        );
        let long_tool = format!("tool\n\t\x1b\u{202E}_{}", "x".repeat(140));
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc1",
                        "title": long_tool,
                        "status": "in_progress",
                        "rawInput": { "cmd": "SUPER_SECRET_RAW_INPUT" },
                        "content": [{ "type": "content", "content": { "type": "text", "text": "RAW_TOOL_CONTENT" } }]
                    }),
                },
            },
        );
        // Generate 7 completed tools + messages to verify recent <= 5 cap.
        for i in 2..=7 {
            crate::on_code_event(
                &s,
                Envelope {
                    code_session_id: sess.id.clone(),
                    event: CodeEvent::Update {
                        update: json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": format!("tc{i}"),
                            "title": format!("step_{i}"),
                            "status": "completed",
                            "rawOutput": format!("RAW_OUTPUT_{i}")
                        }),
                    },
                },
            );
        }
        let long_msg = format!("hello\n\r\t\x07 world {}", "m".repeat(300));
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": long_msg }
                    }),
                },
            },
        );

        let env = envelope(&s, DAEMON).unwrap();
        let json_str = serde_json::to_string(&env).unwrap();
        assert!(!json_str.contains("SECRET_INTERNAL_THOUGHT_CHAIN"));
        assert!(!json_str.contains("SUPER_SECRET_RAW_INPUT"));
        assert!(!json_str.contains("RAW_TOOL_CONTENT"));
        assert!(!json_str.contains("RAW_OUTPUT_"));

        let p = &env["sessions"][0]["activity_preview"];
        let active = p["active_tool"].as_str().unwrap();
        assert!(active.chars().count() <= MAX_TOOL_LABEL_CHARS, "active_tool len={}", active.chars().count());
        assert!(!active.chars().any(|c| c.is_control() || is_hidden_format_char(c)));
        let last_tool = p["last_tool"].as_str().unwrap();
        assert!(last_tool.chars().count() <= MAX_TOOL_LABEL_CHARS);
        let msg = p["last_message_text"].as_str().unwrap();
        assert!(msg.chars().count() <= MAX_SNIPPET_CHARS, "msg len={}", msg.chars().count());
        assert!(msg.ends_with("..."));
        assert!(!msg.chars().any(|c| c.is_control()));
        let recent = p["recent"].as_array().unwrap();
        assert!(recent.len() <= MAX_RECENT_ITEMS, "recent len={}", recent.len());

        // Error snippets are also redacted & bounded <= 220.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Error {
                    message: format!("failed token=supersecret123456 /Users/alice/secret {}", "e".repeat(300)),
                },
            },
        );
        let env = envelope(&s, DAEMON).unwrap();
        let err_entry = env["sessions"][0]["activity_preview"]["recent"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(err_entry["kind"], "error");
        let err_text = err_entry["text"].as_str().unwrap();
        assert!(!err_text.contains("supersecret123456"));
        assert!(!err_text.contains("/Users/alice"));
        assert!(err_text.chars().count() <= MAX_SNIPPET_CHARS);

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truthfulness_hides_active_tool_and_tool_running_outside_running_or_needs_you() {
        use crate::code::acp::{CodeEvent, Delivery};
        let (s, dir) = state();
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "codex", "default")
            .unwrap();
        // Record a running tool call directly.
        s.session_status.record_code_event_at(
            &sess.id,
            &CodeEvent::Update {
                update: json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc1",
                    "title": "cargo test",
                    "status": "in_progress"
                }),
            },
            100,
        );
        // Without a running agent (`unknown` state), active_tool and tool_running MUST NOT be emitted.
        let env = envelope(&s, DAEMON).unwrap();
        assert_eq!(env["sessions"][0]["state"], "unknown");
        assert!(
            env["sessions"][0].get("activity_preview").is_none(),
            "only tool_running existed while unknown -> must omit preview: {}",
            env["sessions"][0]
        );

        // Add a done assistant message while unknown: preview keeps assistant text, no active_tool/tool_running.
        s.session_status.record_code_event_at(
            &sess.id,
            &CodeEvent::UserPrompt {
                prompt_id: "p1".into(),
                text: "Run tests".into(),
                origin: "human".into(),
                attachments: Value::Null,
                delivery: Delivery::Sent,
            },
            110,
        );
        s.session_status.record_code_event_at(
            &sess.id,
            &CodeEvent::Update {
                update: json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc2",
                    "title": "cargo check",
                    "status": "in_progress"
                }),
            },
            120,
        );

        // In `done` or `stuck`, active_tool/tool_running stay omitted.
        s.code.note_turn_end(&sess.id, crate::code::TurnEnd::Clean);
        let done_env = envelope(&s, DAEMON).unwrap();
        assert_eq!(done_env["sessions"][0]["state"], "done");
        let dp = &done_env["sessions"][0]["activity_preview"];
        assert!(dp.get("active_tool").is_none());
        assert!(dp["recent"].as_array().unwrap().iter().all(|r| r["kind"] != "tool_running"));

        s.code.note_turn_end(&sess.id, crate::code::TurnEnd::Error("boom".into()));
        let stuck_env = envelope(&s, DAEMON).unwrap();
        assert_eq!(stuck_env["sessions"][0]["state"], "stuck");
        let sp = &stuck_env["sessions"][0]["activity_preview"];
        assert!(sp.get("active_tool").is_none());
        assert!(sp["recent"].as_array().unwrap().iter().all(|r| r["kind"] != "tool_running"));

        // While running or needs_you, active_tool and tool_running ARE shown truthfully.
        s.code.clear_turn_end(&sess.id);
        let _rx = s.code.attach_test_agent(&sess.id);
        s.code.set_busy(&sess.id, true);
        let running_env = envelope(&s, DAEMON).unwrap();
        assert_eq!(running_env["sessions"][0]["state"], "running");
        assert_eq!(running_env["sessions"][0]["activity_preview"]["active_tool"], "cargo check");

        s.live.lock().unwrap().entry(sess.id.clone()).or_default().permissions.push((
            "req1".into(),
            json!({
                "requestId": "req1",
                "request": {
                    "toolCall": { "title": "cargo check" },
                    "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }]
                }
            }),
        ));
        let ny_env = envelope(&s, DAEMON).unwrap();
        assert_eq!(ny_env["sessions"][0]["state"], "needs_you");
        assert_eq!(ny_env["sessions"][0]["activity_preview"]["active_tool"], "cargo check");

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sse_stream_enforces_auth_and_emits_initial_and_debounced_updates() {
        use crate::code::acp::{CodeEvent, Delivery, Envelope};
        let (s, dir) = state();
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "codex", "default")
            .unwrap();
        let _rx = s.code.attach_test_agent(&sess.id);

        let r = router_with_debounce(s.clone(), "secret-tok".into(), DAEMON, Duration::from_millis(60));
        // Auth checks on stream endpoint.
        assert_eq!(
            r.clone().oneshot(get(None, "/api/v1/sessions/stream")).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            r.clone().oneshot(get(Some("wrong"), "/api/v1/sessions/stream")).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            r.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/sessions/stream")
                        .header(header::AUTHORIZATION, "Bearer secret-tok")
                        .body(Body::empty())
                        .unwrap()
                )
                .await
                .unwrap()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );

        let res = r.clone().oneshot(get(Some("secret-tok"), "/api/v1/sessions/stream")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ct = res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(ct.starts_with("text/event-stream"), "unexpected content-type: {ct}");
        let mut sse = SseReader::new(res);

        let (ev_name, init_body) = sse.next_event(Duration::from_secs(2)).await.expect("initial SSE event");
        assert_eq!(ev_name.as_deref(), Some("sessions"));
        assert_eq!(init_body["provider"], DAEMON.provider);
        assert_eq!(init_body["sessions"][0]["state"], "unknown");

        // Thought-only updates must NOT trigger any SSE push.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "private thoughts" }
                    }),
                },
            },
        );
        assert!(
            sse.next_event(Duration::from_millis(160)).await.is_none(),
            "thoughts must not emit SSE frames"
        );

        // Rapid burst of user prompt + 10 assistant token chunks within < 10ms should coalesce into 1 SSE event.
        crate::on_code_event(
            &s,
            Envelope {
                code_session_id: sess.id.clone(),
                event: CodeEvent::UserPrompt {
                    prompt_id: "p1".into(),
                    text: "Stream test".into(),
                    origin: "human".into(),
                    attachments: Value::Null,
                    delivery: Delivery::Sent,
                },
            },
        );
        for tok in ["One ", "two ", "three ", "four ", "five."] {
            crate::on_code_event(
                &s,
                Envelope {
                    code_session_id: sess.id.clone(),
                    event: CodeEvent::Update {
                        update: json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": tok }
                        }),
                    },
                },
            );
        }
        let (ev_name, body) = sse.next_event(Duration::from_secs(2)).await.expect("coalesced SSE event");
        assert_eq!(ev_name.as_deref(), Some("sessions"));
        assert_eq!(body["sessions"][0]["state"], "running");
        assert_eq!(
            body["sessions"][0]["activity_preview"]["last_message_text"],
            "One two three four five."
        );
        // No second redundant event from that same burst.
        assert!(sse.next_event(Duration::from_millis(140)).await.is_none());

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sse_stream_caps_subscribers_and_drops_slow_consumers_without_blocking() {
        let (s, dir) = state();
        s.session_status.set_stream_buffer_cap(2);
        let sess = s
            .db
            .create_code_session(std::env::temp_dir().to_str().unwrap(), None, "codex", "default")
            .unwrap();
        let r = router_with_debounce(s.clone(), "tok".into(), APP, Duration::from_millis(10));

        // Open MAX_STREAM_SUBSCRIBERS streams -> next returns 503 -> drop one -> next returns 200.
        let mut streams = Vec::with_capacity(MAX_STREAM_SUBSCRIBERS);
        for i in 0..MAX_STREAM_SUBSCRIBERS {
            let res = r.clone().oneshot(get(Some("tok"), "/api/v1/sessions/stream")).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "subscriber {i} should succeed");
            streams.push(res);
        }
        let over_cap = r.clone().oneshot(get(Some("tok"), "/api/v1/sessions/stream")).await.unwrap();
        assert_eq!(over_cap.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Keep one slow consumer unread (`slow_res`) while freeing the rest.
        let slow_res = streams.pop().unwrap();
        drop(streams);
        tokio::task::yield_now().await;
        let replacement = r.clone().oneshot(get(Some("tok"), "/api/v1/sessions/stream")).await.unwrap();
        assert_eq!(replacement.status(), StatusCode::OK);
        drop(replacement);

        // Emit 5 distinct state updates while `slow_res` has not polled a single chunk beyond initial.
        // `cap = 2`: initial snapshot uses slot 1, update 1 uses slot 2, update 2 overflows -> closes stream.
        for i in 1..=5 {
            s.db.set_code_session_title(&sess.id, &format!("Title {i}"), true).unwrap();
            // Time only the call (not the DB write, which is slow under load). A blocked send on a
            // full subscriber buffer waits on the unread consumer indefinitely, so a generous bound
            // still catches the defect without depending on scheduler speed.
            let t0 = std::time::Instant::now();
            s.session_status.notify_changed();
            assert!(t0.elapsed() < Duration::from_secs(2), "notify_changed must never block");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Now drain `slow_res`: it must terminate cleanly with EOF rather than growing unboundedly.
        let mut reader = SseReader::new(slow_res);
        let mut count = 0usize;
        while reader.next_event(Duration::from_millis(200)).await.is_some() {
            count += 1;
            assert!(count <= 3, "bounded buffer must drop slow subscriber, got {count} events");
        }
        assert!((1..=2).contains(&count), "expected 1..=2 buffered events before drop, got {count}");

        s.db.release_files();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_activity_preview_is_bounded_truthful_and_size_capped_on_mesh() {
        let base = || json!({
            "id": "s1", "title": "mine", "source": "patchbay_mesh_gateway", "state": "done", "question": null,
            "stuck_reason": null, "last_activity_at": 5, "navigation_target_uri": null,
            "observation_freshness": { "basis": "sqlite_poll", "observed_at": 1 },
            "field_provenance": { "state": "unknown" },
            "capabilities": { "can_focus": false, "can_answer": false, "answer_type": "none" },
            "activity_preview": { "active_tool": "stale", "recent": [{ "kind": "tool_running", "text": "stale", "timestamp_ms": 1 }] }
        });
        // Unreachable clears any leftover local activity_preview.
        let unreached_rec = unreached(base());
        assert!(unreached_rec.get("activity_preview").is_none());
        assert!(unreached_rec["user_message_origins"].is_null(), "unknown, not a false zero");
        let counts = json!({ "person": 1, "agent": 2, "unstamped": 3 });
        let with_counts = with_host_evidence(base(), &json!({ "state": "running", "user_message_origins": counts }));
        assert_eq!(with_counts["user_message_origins"], counts);
        let without = with_host_evidence(base(), &json!({ "state": "running" }));
        assert!(without["user_message_origins"].is_null(), "an older host leaves it unknown");

        // Done host sending stale active_tool / tool_running / unknown kinds / thought leaks is scrubbed.
        let host_done = json!({
            "id": "s1",
            "state": "done",
            "field_provenance": { "state": "live_memory" },
            "activity_preview": {
                "active_tool": "should be stripped",
                "last_tool": format!("cargo_{}", "z".repeat(120)),
                "last_message_role": "assistant",
                "last_message_text": format!("Done {}", "w".repeat(300)),
                "thought": "never forwarded",
                "recent": [
                    { "kind": "tool_running", "text": "stale", "timestamp_ms": 1 },
                    { "kind": "agent_thought", "text": "thought", "timestamp_ms": 2 },
                    { "kind": "assistant", "text": "ok", "timestamp_ms": 3 },
                    { "kind": "error", "text": "token=secret123456789012 /Users/bob/x", "timestamp_ms": 4 }
                ]
            }
        });
        let r = with_host_evidence(base(), &host_done);
        let ap = &r["activity_preview"];
        assert!(ap.get("active_tool").is_none(), "done state must strip active_tool");
        assert!(ap.get("thought").is_none());
        assert!(ap["last_tool"].as_str().unwrap().chars().count() <= MAX_TOOL_LABEL_CHARS);
        assert!(ap["last_message_text"].as_str().unwrap().chars().count() <= MAX_SNIPPET_CHARS);
        let recent = ap["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0]["kind"], "assistant");
        assert_eq!(recent[1]["kind"], "error");
        assert!(!recent[1]["text"].as_str().unwrap().contains("secret123456789012"));

        // Over-cap mesh envelope drops `activity_preview` rather than blowing OBSERVER_MAX_MESSAGE.
        let mut env = json!({
            "observed_at": 1,
            "provider": "patchbay-mesh",
            "sessions": [{
                "id": "s1",
                "state": "running",
                "activity_preview": {
                    "active_tool": "cargo test",
                    "recent": [{ "kind": "tool_running", "text": "cargo test", "timestamp_ms": 1 }]
                }
            }]
        });
        strip_previews_over_cap(&mut env, 64);
        assert!(env["sessions"][0].get("activity_preview").is_none());
    }
}
