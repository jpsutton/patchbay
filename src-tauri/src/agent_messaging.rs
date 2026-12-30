//! Patchbay-owned MCP tool and its authenticated, local bridge into the running app.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use patchbay_agent::{McpChildEvent, McpChildInfo, McpObserver, RETRY_AFTER_META};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
#[cfg(unix)]
use tokio::signal::unix::{signal as unix_signal, SignalKind};
use std::time::Duration;

use crate::code::acp::{CodeEvent, Delivery, is_agent_message_origin};
use crate::{AppState, api};

/// Legacy fixed name (pre-nonce). Kept for log filters / older child reports only.
const SERVER_NAME: &str = "patchbay-agent-messaging";
/// Prefix for per-session MCP names Patchbay injects via ACP `mcpServers`.
/// codex-acp (2.2.2 and 2.12.1) drops ACP servers that collide with project/user `config.toml` names, so a
/// fixed name cannot win precedence — each session gets `patchbay_team_<32 hex>`.
const SERVER_NAME_PREFIX: &str = "patchbay_team_";
const TOOL_SEND: &str = "send_agent_message";
const TOOL_LIST_SESSIONS: &str = "list_agent_sessions";
const TOOL_LIST_MODELS: &str = "list_agent_models";
const TOOL_LIST_QUEUED: &str = "list_queued_agent_messages";
const TOOL_ACCEPT_QUEUED: &str = "accept_queued_agent_message";
const TOOL_CANCEL_HELD: &str = "cancel_held_agent_message";
const TOOL_CREATE: &str = "create_agent_session";
const TOOL_RENAME: &str = "rename_agent_session";
const TOOL_ARCHIVE: &str = "archive_agent_session";
const TOOL_UNARCHIVE: &str = "unarchive_agent_session";
/// Share an artifact the agent generated inside its session folder (pb-20261105-18).
const TOOL_SHARE: &str = "share_artifact";
/// Send a file to another session over the mesh; Patchbay moves it in the background.
const TOOL_SEND_FILE: &str = "send_file";
const MAX_LINE: usize = 64 * 1024;
/// Under the client's own 300 s limit, so the caller hears what happened from us.
const CALL_LIMIT: Duration = Duration::from_secs(240);
const LIST_LIMIT: Duration = Duration::from_secs(10);

/// Env var carrying the child-side lifecycle log path (pb-20261109-03). Optional:
/// when absent the child behaves exactly as before and writes no log.
const ENV_LOG_PATH: &str = "PATCHBAY_MCP_LOG_PATH";
/// Host agent kind/name (e.g. opencode, claude) for diagnostics. Non-secret.
const ENV_HOST_AGENT: &str = "PATCHBAY_MCP_HOST_AGENT";
/// Max log file size before rotate-to-.1 (best-effort cap). ~512 KiB.
/// Lifecycle lines are ~100 bytes, so the cap should rarely fire in normal use.
const MCP_LOG_MAX_BYTES: u64 = 512 * 1024;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn mcp_log_path_from_env() -> Option<PathBuf> {
    let v = std::env::var_os(ENV_LOG_PATH)?;
    if v.is_empty() {
        return None;
    }
    Some(PathBuf::from(v))
}

fn mcp_log_path_is_safe_regular(path: &Path) -> bool {
    // Skip non-regular log paths (e.g. FIFO) via metadata before opening; prevents FIFO open
    // blocking/hangs. Best-effort (race possible); does not open the path.
    match fs::symlink_metadata(path) {
        Ok(m) => m.file_type().is_file(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn o_nonblock_flag() -> i32 { 0x0004 }
#[cfg(all(unix, not(target_os = "macos")))]
// Hand-coded: libc is dev-dep only in this tree; O_NONBLOCK is 0o4000 on Linux.
fn o_nonblock_flag() -> i32 { 0o4000 }
#[cfg(not(unix))]
fn o_nonblock_flag() -> i32 { 0 }

fn mcp_log_open_append(path: &Path) -> std::io::Result<fs::File> {
    if !mcp_log_path_is_safe_regular(path) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "log path is not a regular file"));
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(o_nonblock_flag()); // defense in depth vs odd file types
    }
    let f = opts.open(path)?;
    if let Ok(m) = f.metadata() {
        if !m.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "log path is not a regular file"));
        }
    }
    Ok(f)
}

fn mcp_log_rotate_if_needed(path: &Path) -> std::io::Result<()> {
    if !mcp_log_path_is_safe_regular(path) {
        return Ok(());
    }
    match fs::metadata(path) {
        Ok(m) if m.len() >= MCP_LOG_MAX_BYTES => {}
        _ => return Ok(()),
    };
    // Re-stat immediately before rename (narrows double-rotation race). Best-effort:
    // concurrent rotation can rarely drop .1.
    let meta2 = fs::metadata(path)?;
    if meta2.len() < MCP_LOG_MAX_BYTES {
        return Ok(());
    }
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    fs::rename(path, PathBuf::from(rotated))?;
    Ok(())
}

/// Single `write_all` of `line + "\n"` (c): deterministic invariant for (e) — a two-write
/// mutant is caught by `mcp_log_write_line_single_write_all` regardless of scheduling.
fn mcp_log_write_line<W: std::io::Write>(w: &mut W, line: &str) -> std::io::Result<()> {
    let mut payload = line.as_bytes().to_vec();
    payload.push(b'\n');
    w.write_all(&payload)
}

/// Best-effort, size-capped append with rotate-to-.1. Never fails the caller; never logs secrets.
/// `line` must already be safe (no token, no message bodies, no stderr content beyond error kind).
/// Issues one `write_all` for the full line+newline (small O_APPEND writes reduce interleaving risk).
/// Skips non-regular log paths (e.g. FIFO) to avoid open blocking; never hangs/kills the child.
fn mcp_log_append(path: &Path, line: &str) {
    let _ = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !mcp_log_path_is_safe_regular(path) {
            return Ok(());
        }
        let _ = mcp_log_rotate_if_needed(path);
        let mut f = mcp_log_open_append(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        mcp_log_write_line(&mut f, line)?;
        Ok(())
    })();
}

/// Why a notice to a sender was refused, as a fixed word for the log. Matches on the refusal's
/// leading text only, so no title, id or account detail reaches the log. `plan_limit` is the
/// recipient's usage-limit stop (`Not sent. ...`), which a notice can hit like any prompt.
pub(crate) fn notice_failure_kind(e: &anyhow::Error) -> &'static str {
    let t = e.to_string();
    if t.starts_with("Not sent.") {
        "plan_limit"
    } else if t.starts_with(crate::NOTICE_LATE) {
        "timeout"
    } else if t.contains("agent stopped") {
        "agent_stopped"
    } else if t.contains("is closing") {
        "closing"
    } else if t.contains("not found") {
        "not_found"
    } else if t.contains("archived") {
        "archived"
    } else if t.contains("not hosted") || t.contains("no longer hosted") || t.contains("being moved") {
        "not_hosted"
    } else {
        "other"
    }
}

/// This computer took long over what a mesh peer sent (`Inner::warn_slow`): numbers and fixed words only. In this
/// log because the app's other output goes to a terminal, which an app started from the desktop has not.
pub(crate) fn log_mesh_slow(data_dir: &Path, what: &'static str, kind: &'static str, ms: u128, queued: usize, left_out: u32) {
    let fields = [
        ("src", "mesh".to_owned()),
        ("what", what.to_owned()),
        ("type", kind.to_owned()),
        ("ms", ms.to_string()),
        ("queued", queued.to_string()),
        ("left_out", left_out.to_string()),
    ];
    mcp_log_event(Some(&data_dir.join("logs").join("agent-messaging-mcp.log")), "mesh_slow", &fields);
}

fn mcp_log_event(path: Option<&Path>, event: &str, fields: &[(&str, String)]) {
    let Some(path) = path else { return };
    let mut line = format!("ts={} event={event}", now_ms());
    for (k, v) in fields {
        // Values are caller-controlled diagnostics; never include secrets/bodies.
        // Sanitize newlines to keep one event per line.
        let v = v.replace(['\n', '\r'], " ");
        line.push(' ');
        line.push_str(k);
        line.push('=');
        line.push_str(&v);
    }
    mcp_log_append(path, &line);
}

/// The sending session of an `agent:<node>:<session>` origin.
fn origin_source(origin: &str) -> String {
    origin.splitn(3, ':').nth(2).unwrap_or("unknown").to_owned()
}

/// A log field value that is an id or a structured code: letters, digits, `_`, `-`, `.` and `:`
/// only, at most 64 characters, anything else collapses to `invalid`. A line can therefore never
/// carry free text, whatever a caller passes.
fn safe_field(v: &str) -> String {
    let ok = !v.is_empty()
        && v.len() <= 64
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'));
    if ok { v.to_owned() } else { "invalid".to_owned() }
}

fn mcp_host_agent_from_env() -> String {
    std::env::var(ENV_HOST_AGENT).unwrap_or_else(|_| "unknown".to_owned())
}

fn mcp_session_from_env() -> String {
    std::env::var("PATCHBAY_MESSAGE_SESSION").unwrap_or_else(|_| "unknown".to_owned())
}

fn mcp_process_fields() -> Vec<(&'static str, String)> {
    let ppid = parent_pid();
    vec![
        ("pid", std::process::id().to_string()),
        ("ppid", ppid),
        ("session", mcp_session_from_env()),
        ("host_agent", mcp_host_agent_from_env()),
    ]
}

#[cfg(unix)]
fn parent_pid() -> String {
    std::os::unix::process::parent_id().to_string()
}

#[cfg(not(unix))]
fn parent_pid() -> String {
    "unknown".to_owned()
}

/// Maps an error to a safe, named cause (no message body, no stderr content, no secrets).
/// Only allows known diagnostic kinds / env-var names; collapses anything else.
fn safe_error_cause(err: &anyhow::Error) -> String {
    let msg = format!("{err:#}");
    for known in [
        "stdin_eof",
        "stdin_read_error",
        "stdout_write_error",
        "stdout_flush_error",
        "setup_env_missing:PATCHBAY_MESSAGE_ADDR",
        "setup_env_missing:PATCHBAY_MESSAGE_TOKEN",
        "setup_env_missing:PATCHBAY_MESSAGE_SESSION",
        "mcp child panic",
    ] {
        if msg == known || msg.contains(known) {
            if known == "mcp child panic" {
                return "panic".to_owned();
            }
            return known.to_owned();
        }
    }
    if msg.contains("runtime init") || msg.contains("Tokio runtime") {
        return "runtime_init_error".to_owned();
    }
    "error".to_owned()
}

/// Per-session MCP server name Patchbay injected for that ACP connection (nonce).
fn session_mcp_names() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// The MCP server name Patchbay registered for `session` via ACP `mcpServers`, if any.
pub fn injected_mcp_server_name(session: &str) -> Option<String> {
    session_mcp_names().lock().ok()?.get(session).cloned()
}

#[cfg(test)]
pub fn set_injected_mcp_server_name_for_test(session: &str, name: &str) {
    session_mcp_names()
        .lock()
        .unwrap()
        .insert(session.to_owned(), name.to_owned());
}

/// Forgets the name stored for one session. Only that session: the map is process-wide and tests
/// run in parallel, so emptying all of it would pull the nonce out from under another test.
#[cfg(test)]
pub fn clear_injected_mcp_server_name_for_test(session: &str) {
    if let Ok(mut g) = session_mcp_names().lock() {
        g.remove(session);
    }
}

/// Whether `name` is a Patchbay-owned team/messaging MCP server name (nonce or legacy).
pub fn is_patchbay_injected_mcp_name(name: &str) -> bool {
    name.starts_with(SERVER_NAME_PREFIX) || name == SERVER_NAME
}

/// Whether `name` is a team-seat nonce (`patchbay_team_` + 32 lowercase hex). The fixed
/// [`SERVER_NAME`] never qualifies — floor exemption matches only a stored nonce, byte-equal.
pub fn is_team_seat_nonce(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(SERVER_NAME_PREFIX) else {
        return false;
    };
    rest.len() == 32 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone)]
pub struct AgentMessagingBridge {
    addr: SocketAddr,
    tokens: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Optional child lifecycle log path passed to spawned MCP children (pb-20261109-03).
    mcp_log_path: Option<PathBuf>,
    /// Set when the app begins to quit: lines logged after it carry `phase=shutdown`, so a child
    /// that dies because the app is going down is not mistaken for a mid-session death.
    shutting_down: Arc<AtomicBool>,
    /// pb-20261111-28: the turn-lifecycle detector, fed every code event of every session.
    turns: Arc<crate::turn_failure::TurnTracker>,
}

impl AgentMessagingBridge {
    /// Returns the std listener: converting to tokio needs a running runtime, which `serve` has.
    /// `mcp_log_path`: when set, passed to each MCP child via `PATCHBAY_MCP_LOG_PATH` so the
    /// child can record start/exit evidence. Pass `None` to preserve legacy behavior.
    pub fn bind(mcp_log_path: Option<PathBuf>) -> Result<(Self, StdTcpListener)> {
        let listener = StdTcpListener::bind(("127.0.0.1", 0))
            .context("binding local agent-messaging bridge")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        Ok((
            Self {
                addr,
                tokens: Arc::default(),
                mcp_log_path,
                shutting_down: Arc::default(),
                turns: Arc::default(),
            },
            listener,
        ))
    }

    /// `can_steer`: this session's agent takes mid-turn prompts (ACP steering or Grok interject).
    /// Non-steering agents get tools to list and accept queued peer messages mid-turn.
    /// `team_seat`: when true (active team membership at spawn), inject a per-session nonce name
    /// so codex-acp (2.2.2 and 2.12.1) cannot drop Patchbay's server behind a colliding project/user config.toml
    /// entry. Non-team sessions keep the fixed [`SERVER_NAME`] byte-for-byte.
    ///
    /// Every process spawn (fresh, resume, SIGKILL relaunch) calls this again: a team seat always
    /// mints a **new** nonce and replaces any previously stored name for `session_id`.
    pub fn server_definition(
        &self,
        session_id: &str,
        host_agent: &str,
        can_steer: bool,
        team_seat: bool,
    ) -> Result<Value> {
        let command = std::env::current_exe()?.to_string_lossy().into_owned();
        let token = hex::encode(rand::random::<[u8; 32]>());
        self.tokens
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), token.clone());
        let mut env = vec![
            json!({ "name": "PATCHBAY_MESSAGE_ADDR", "value": self.addr.to_string() }),
            json!({ "name": "PATCHBAY_MESSAGE_TOKEN", "value": token }),
            json!({ "name": "PATCHBAY_MESSAGE_SESSION", "value": session_id }),
            json!({ "name": "PATCHBAY_MESSAGE_STEERING", "value": if can_steer { "1" } else { "0" } }),
            json!({ "name": ENV_HOST_AGENT, "value": host_agent }),
        ];
        if let Some(path) = &self.mcp_log_path {
            env.push(json!({ "name": ENV_LOG_PATH, "value": path.to_string_lossy().into_owned() }));
        }
        let name = if team_seat {
            format!("{SERVER_NAME_PREFIX}{}", hex::encode(rand::random::<[u8; 16]>()))
        } else {
            SERVER_NAME.to_owned()
        };
        session_mcp_names()
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), name.clone());
        // Stage 6d (B): a new nonce clears any `/mcp` exemption revocation for this seat.
        if team_seat {
            crate::teams::allow::clear_team_tool_exemption_revocation(session_id);
        }
        Ok(json!({
            "name": name,
            "command": command,
            "args": ["--agent-messaging-mcp"],
            "env": env
        }))
    }

    /// Delivery lifecycle lines for peer agent messages (pb-20261111-46): `msg_sent`, `msg_queued`,
    /// `msg_turn_started`, `msg_turn_failed`, in the same log as the process lifecycle lines. Ids and
    /// structured codes only, never a message body, a title or an error's text, so a stalled
    /// delivery can be read in one grep (`message_id=`): sent or queued, then started or failed.
    fn log_delivery_line(&self, event: &str, fields: &[(&str, String)]) {
        let mut all = vec![("src", "delivery".to_owned())];
        all.extend(fields.iter().map(|(k, v)| (*k, safe_field(v))));
        mcp_log_event(self.mcp_log_path.as_deref(), event, &all);
    }

    /// A usage guard cancelled `session`'s turn (pb-20261121-01). `account` is hashed here so the
    /// log never holds a login's name or id; `card_open` says whether an approval card was answered
    /// "cancelled" by it.
    pub(crate) fn log_guard_stop(&self, plan: &str, account: &str, percent: Option<u32>, session: &str, card_open: bool) {
        use sha2::{Digest, Sha256};
        let hash: String = Sha256::digest(account.as_bytes()).iter().take(6).map(|b| format!("{b:02x}")).collect();
        let mut fields = vec![
            ("plan", plan.to_owned()),
            ("account", hash),
            ("session", session.to_owned()),
            ("card_open", card_open.to_string()),
        ];
        if let Some(p) = percent {
            fields.push(("percent", p.to_string()));
        }
        self.log_delivery_line("usage_guard_stop", &fields);
    }

    /// A notice to a sender (a dropped queue, a failed turn) that could not be handed over: the
    /// sender and target sessions and a structured `kind` (see [`notice_failure_kind`]), never the
    /// error's text, a title or a message body.
    pub(crate) fn log_notice_failed(&self, sender: &str, target: &str, kind: &str) {
        self.log_delivery_line(
            "msg_notice_failed",
            &[("sender", sender.to_owned()), ("target", target.to_owned()), ("kind", kind.to_owned())],
        );
    }

    /// A turn of `session` ended in an error, whoever sent the prompt: what can be known about it without
    /// a word of its text, which can hold an account, a path or a message. `model` is the id of one of
    /// Patchbay's own models: the caller leaves any other name out.
    pub(crate) fn log_turn_failed(&self, session: &str, agent: &str, model: Option<&str>, kind: &str, facts: &crate::code::acp::FailureFacts) {
        let agent = crate::code::agents::AgentKind::parse(agent).map_or("unknown", |a| a.id());
        let mut fields = vec![
            ("session", session.to_owned()),
            ("agent", agent.to_owned()),
            ("model", model.unwrap_or("none").to_owned()),
            ("kind", crate::turn_failure::logged_kind(kind).to_owned()),
            ("cause", if facts.cause.is_empty() { "none" } else { facts.cause }.to_owned()),
            ("text_len", facts.text_len.to_string()),
        ];
        let numbers = [
            ("code", facts.code.map(|n| n.to_string())),
            ("http_status", facts.http_status.map(|n| n.to_string())),
            ("open_calls", facts.open_calls.map(|n| n.to_string())),
        ];
        fields.extend(numbers.into_iter().filter_map(|(k, v)| Some((k, v?))));
        self.log_delivery_line("turn_failed", &fields);
    }

    /// The message was handed to the target: `delivery` is `sent` (a new turn) or `steered` (into
    /// the running turn), or `queued` (behind the running turn). Or it waits for the target's usage limit
    /// to reset (`held`), and left that wait without being delivered (`cancelled`, `dropped`).
    pub(crate) fn log_message_delivery(&self, message_id: &str, source: &str, target: &str, delivery: &str) {
        let event = match delivery {
            "queued" => "msg_queued",
            "held" => "msg_held",
            "cancelled" => "msg_cancelled",
            "dropped" => "msg_dropped",
            _ => "msg_sent",
        };
        self.log_delivery_line(
            event,
            &[
                ("message_id", message_id.to_owned()),
                ("source", source.to_owned()),
                ("target", target.to_owned()),
                ("delivery", delivery.to_owned()),
            ],
        );
    }

    /// Log the delivery-relevant code events of session `session`: a peer message's turn starting,
    /// joined by a steered message, and ending (`msg_turn_ended`, whatever the outcome), and a peer
    /// message's turn ending in an error. Returns the turn that ended, for the router.
    pub(crate) fn log_code_event(&self, session: &str, event: &CodeEvent) -> Option<crate::turn_failure::TurnEnded> {
        let observed = self.turns.observe(session, event);
        match event {
            CodeEvent::UserPrompt { prompt_id, origin, delivery: Delivery::Sent, .. }
                if is_agent_message_origin(origin) =>
            {
                self.log_delivery_line(
                    "msg_turn_started",
                    &[
                        ("message_id", prompt_id.clone()),
                        ("source", origin_source(origin)),
                        ("target", session.to_owned()),
                    ],
                );
            }
            CodeEvent::TurnFailed { prompt_id, origin, kind, resets_at, .. } if is_agent_message_origin(origin) => {
                let mut fields = vec![
                    ("message_id", prompt_id.clone()),
                    ("source", origin_source(origin)),
                    ("target", session.to_owned()),
                    ("error_kind", crate::turn_failure::logged_kind(kind).to_owned()),
                ];
                if let Some(at) = resets_at {
                    fields.push(("resets_at", at.to_string()));
                }
                self.log_delivery_line("msg_turn_failed", &fields);
            }
            _ => {}
        }
        if let Some(s) = &observed.steered {
            self.log_delivery_line(
                "msg_steered",
                &[
                    ("message_id", s.message_id.clone()),
                    ("source", origin_source(&s.origin)),
                    ("target", session.to_owned()),
                    ("turn_id", s.turn_id.clone()),
                ],
            );
        }
        let ended = observed.ended?;
        for m in &ended.messages {
            let mut fields = vec![
                ("message_id", m.id.clone()),
                ("source", origin_source(&m.origin)),
                ("target", session.to_owned()),
                ("turn_id", ended.turn_id.clone()),
                ("outcome", ended.outcome.to_owned()),
            ];
            if let Some(f) = &ended.failure {
                fields.push(("error_kind", crate::turn_failure::logged_kind(&f.kind).to_owned()));
            }
            self.log_delivery_line("msg_turn_ended", &fields);
        }
        Some(ended)
    }

    /// Drop a session's token: its MCP server can't call the bridge again until the agent restarts.
    pub fn revoke(&self, session_id: &str) {
        self.tokens.lock().unwrap().remove(session_id);
        session_mcp_names().lock().unwrap().remove(session_id);
    }

    pub fn serve(&self, listener: StdTcpListener, state: AppState) {
        let tokens = self.tokens.clone();
        api::spawn(async move {
            let listener = match TcpListener::from_std(listener) {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!("agent-messaging bridge cannot listen: {e}");
                    return;
                }
            };
            let limit = Arc::new(Semaphore::new(16));
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::warn!("agent-messaging bridge accept failed: {e}");
                        continue;
                    }
                };
                let Ok(permit) = limit.clone().acquire_owned().await else {
                    break;
                };
                let state = state.clone();
                let tokens = tokens.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_bridge(stream, &tokens, state).await {
                        tracing::debug!("agent-messaging bridge request failed: {e:#}");
                    }
                });
            }
        });
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeRequest {
    token: String,
    source_session_id: String,
    action: String,
    #[serde(default)]
    target_session_id: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    /// The tool's arguments, for actions that take more than the fields above (`create`).
    #[serde(default)]
    arguments: Option<Value>,
}

/// The bridge actions an unattended scheduled run may use: they reach no other session and grant nothing. It is
/// an ALLOW list: every other action (send, send_file, share, queued messages, every team tool, create, and
/// anything added later) is refused while a run is open, until someone classifies it here on purpose.
pub(crate) const UNATTENDED_ACTIONS: &[&str] = &["list", "list_models"];

/// What a refused action is called on the run.
fn unattended_what(action: &str) -> &'static str {
    match action {
        "create" => "creating a session",
        "rename" => "renaming the session",
        "archive" | "unarchive" => "archiving sessions",
        "share" => "sharing files",
        "send" | "send_file" | "cancel_held" => "messaging",
        _ => "that action",
    }
}

fn unattended_refusal(db: &crate::db::Db, action: &str, source_session_id: &str) -> Option<String> {
    if UNATTENDED_ACTIONS.contains(&action) {
        return None;
    }
    crate::scheduler::refuse_unattended(db, source_session_id, unattended_what(action))
}

async fn handle_bridge(
    stream: TcpStream,
    tokens: &std::sync::Mutex<std::collections::HashMap<String, String>>,
    state: AppState,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read)
        .take(MAX_LINE as u64)
        .read_line(&mut line)
        .await?;
    let result: Result<Value> = async {
        let request: BridgeRequest = serde_json::from_str(&line)?;
        let expected = tokens
            .lock()
            .unwrap()
            .get(&request.source_session_id)
            .cloned();
        if !expected
            .as_deref()
            .is_some_and(|expected| constant_time_eq(request.token.as_bytes(), expected.as_bytes()))
        {
            anyhow::bail!("unauthorized");
        }
        let source = state
            .db
            .get_code_session(&request.source_session_id)?
            .ok_or_else(|| anyhow!("source Code session was not found"))?;
        if source.host_node.as_deref() != Some(state.mesh.node_id())
            || !state.code.is_running(&request.source_session_id)
        {
            anyhow::bail!("the sending agent session is no longer running here");
        }
        // An unattended scheduled run may not reach other sessions (it goes on; the refusal is noted on it).
        if let Some(why) = unattended_refusal(&state.db, &request.action, &request.source_session_id) {
            anyhow::bail!(why);
        }
        match request.action.as_str() {
            "list" => crate::list_agent_sessions(&state, &request.source_session_id),
            "list_models" => crate::list_agent_models(&state),
            "send" => {
                let target = request
                    .target_session_id
                    .as_deref()
                    .ok_or_else(|| anyhow!("targetSessionId is required"))?;
                let message = request
                    .message
                    .as_deref()
                    .ok_or_else(|| anyhow!("message is required"))?;
                check_send_limits(&request.source_session_id, target)?;
                crate::send_agent_message(
                    &state,
                    &state.mesh.node_id().to_owned(),
                    &request.source_session_id,
                    target,
                    message,
                )
                .await
            }
            "create" => {
                let args = request.arguments.as_ref().ok_or_else(|| anyhow!("arguments are required"))?;
                let text = |k: &str| args[k].as_str();
                // A purpose that is not a string is refused, not read as "none": that would be an ordinary child.
                let purpose = match args.get("purpose") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_str().ok_or_else(|| anyhow!("purpose must be a string"))?),
                };
                crate::create_agent_session_for(
                    &state,
                    &request.source_session_id,
                    text("cwd").ok_or_else(|| anyhow!("cwd is required"))?,
                    text("prompt").ok_or_else(|| anyhow!("prompt is required"))?,
                    text("title"),
                    text("agent"),
                    text("model"),
                    purpose,
                )
                .await
            }
            // Always the caller: the arguments carry a title and no id.
            "rename" => {
                let args = request.arguments.as_ref().ok_or_else(|| anyhow!("arguments are required"))?;
                let title = args["title"].as_str().ok_or_else(|| anyhow!("title is required"))?;
                crate::rename_agent_session(&state, &request.source_session_id, title)
            }
            "archive" => {
                let args = request.arguments.as_ref().ok_or_else(|| anyhow!("arguments are required"))?;
                crate::archive_agent_sessions(&state, &request.source_session_id, args, true).await
            }
            "unarchive" => {
                let args = request.arguments.as_ref().ok_or_else(|| anyhow!("arguments are required"))?;
                crate::archive_agent_sessions(&state, &request.source_session_id, args, false).await
            }
            // Agent share tool (pb-20261105-18): confine to the source session's cwd, then reuse
            // the ordinary share registry (token/expiry/revoke) unchanged. `source` was already
            // loaded above; its `cwd` is the folder this agent runs in.
            "share" => {
                let args = request.arguments.as_ref().ok_or_else(|| anyhow!("arguments are required"))?;
                let path = args["path"].as_str().ok_or_else(|| anyhow!("path is required"))?;
                let canonical = confined_share_path(Path::new(&source.cwd), path)?;
                let info = state.shares.create(&canonical.to_string_lossy(), None, None)?;
                Ok(serde_json::to_value(info)?)
            }
            // File transfer to another session, possibly on another node (file_transfer.rs). The
            // file is confined to the sender's folder like a share; Patchbay then moves it.
            "send_file" => {
                let args = request.arguments.as_ref().ok_or_else(|| anyhow!("arguments are required"))?;
                let path = args["path"].as_str().ok_or_else(|| anyhow!("path is required"))?;
                let target = args["targetSessionId"].as_str().ok_or_else(|| anyhow!("targetSessionId is required"))?;
                let canonical = confined_share_path(Path::new(&source.cwd), path)?;
                check_send_limits(&request.source_session_id, target)?;
                crate::file_transfer::send_file(&state, &request.source_session_id, target, canonical, args["note"].as_str()).await
            }
            // Team tools (teams.rs): every call is checked against the caller's role there.
            "team_member" => Ok(json!(crate::teams::is_member(&state, &request.source_session_id))),
            name if crate::teams::is_tool(name) => {
                crate::teams::call_tool(&state, &request.source_session_id, name, request.arguments.as_ref().unwrap_or(&Value::Null)).await
            }
            "cancel_held" => {
                let target = request.target_session_id.as_deref().ok_or_else(|| anyhow!("targetSessionId is required"))?;
                let id = request.message_id.as_deref().ok_or_else(|| anyhow!("messageId is required"))?;
                crate::usage_reset::cancel_held_message(&state, &request.source_session_id, target, id).await
            }
            "list_queued" => crate::list_queued_agent_messages(&state, &request.source_session_id).await,
            "accept_queued" => {
                crate::accept_queued_agent_message(
                    &state,
                    &request.source_session_id,
                    request
                        .message_id
                        .as_deref()
                        .ok_or_else(|| anyhow!("messageId is required"))?,
                )
                .await
            }
            other => Err(anyhow!("unknown bridge action {other}")),
        }
    }
    .await;
    let response = match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => {
            let mut response = json!({ "error": format!("{error:#}") });
            if let Some(limited) = error.downcast_ref::<RateLimited>() {
                response["retryAfterSecs"] = json!(limited.retry_after_secs);
            }
            response
        }
    };
    write.write_all(response.to_string().as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.shutdown().await?;
    Ok(())
}

const RATE_MAX: usize = 20;
const RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
/// Caps a single conversation pair so overnight ping-pong cannot burn thousands of turns.
const PAIR_MAX: usize = 25;
const PAIR_WINDOW: std::time::Duration = std::time::Duration::from_secs(3600);
/// Identical body from the same source to the same target within this window is not re-prompted.
const DEDUP_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

const SEND_NEXT: &str = "sending another message";

/// Per-session and per-pair send budgets before the bridge calls into the mesh.
pub(crate) fn check_send_limits(source_session_id: &str, target_session_id: &str) -> Result<()> {
    check_rate(source_session_id)?;
    check_pair_rate(source_session_id, target_session_id)?;
    Ok(())
}

/// A call refused by a budget (a message send, a team dispatch). It says how long until a slot
/// frees, so the caller waits that long instead of guessing. The bridge passes the wait on as
/// `retryAfterSecs`, and the MCP server turns that into the `_meta` key the harness reads. The
/// refusal always comes before the call has any effect, so calling again after the wait is safe.
#[derive(Debug)]
pub(crate) struct RateLimited {
    what: String,
    /// What the caller may do after the wait: `sending another message`.
    next: &'static str,
    pub(crate) retry_after_secs: u64,
}

impl RateLimited {
    pub(crate) fn new(what: String, next: &'static str, retry_after_secs: u64) -> Self {
        RateLimited { what, next, retry_after_secs }
    }
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limit: {}. Wait {} seconds before {}.", self.what, self.retry_after_secs, self.next)
    }
}

impl std::error::Error for RateLimited {}

/// Whole seconds until the budget has a free slot. `recent` holds the sends inside `window`, oldest
/// first, and is full (`max` or more). The send that frees a slot is the one `max` back from the
/// newest. Rounded up, so a caller that waits this long is never refused again for the same send.
fn wait_secs(recent: &[std::time::Instant], max: usize, window: std::time::Duration, now: std::time::Instant) -> u64 {
    let frees = recent[recent.len() - max];
    let left = window.saturating_sub(now.duration_since(frees));
    (left.as_secs_f64().ceil() as u64).max(1)
}

/// At most `RATE_MAX` sends per session per 10 minutes.
pub(crate) fn check_rate(session_id: &str) -> Result<()> {
    static SENDS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Vec<std::time::Instant>>>,
    > = std::sync::LazyLock::new(Default::default);
    let now = std::time::Instant::now();
    let mut sends = SENDS.lock().unwrap();
    let recent = sends.entry(session_id.to_owned()).or_default();
    recent.retain(|t| now.duration_since(*t) < RATE_WINDOW);
    if recent.len() >= RATE_MAX {
        return Err(RateLimited::new(
            format!("at most {RATE_MAX} agent messages per 10 minutes per session"),
            SEND_NEXT,
            wait_secs(recent, RATE_MAX, RATE_WINDOW, now),
        )
        .into());
    }
    recent.push(now);
    Ok(())
}

/// At most `PAIR_MAX` sends from one session to another per hour (each direction counted alone).
fn check_pair_rate(source_session_id: &str, target_session_id: &str) -> Result<()> {
    static PAIRS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), Vec<std::time::Instant>>>,
    > = std::sync::LazyLock::new(Default::default);
    let now = std::time::Instant::now();
    let key = (source_session_id.to_owned(), target_session_id.to_owned());
    let mut pairs = PAIRS.lock().unwrap();
    let recent = pairs.entry(key).or_default();
    recent.retain(|t| now.duration_since(*t) < PAIR_WINDOW);
    if recent.len() >= PAIR_MAX {
        return Err(RateLimited::new(
            format!("at most {PAIR_MAX} agent messages per hour to the same session"),
            SEND_NEXT,
            wait_secs(recent, PAIR_MAX, PAIR_WINDOW, now),
        )
        .into());
    }
    recent.push(now);
    Ok(())
}

#[derive(Clone)]
struct RecentDelivery {
    at: std::time::Instant,
    message_id: String,
}

fn recent_deliveries() -> &'static std::sync::Mutex<std::collections::HashMap<String, RecentDelivery>> {
    static RECENT: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, RecentDelivery>>,
    > = std::sync::LazyLock::new(Default::default);
    &RECENT
}

fn delivery_key(source_session_id: &str, target_session_id: &str, message: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source_session_id.hash(&mut hasher);
    target_session_id.hash(&mut hasher);
    message.trim().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// If this exact body was already delivered from `source` to `target` within `DEDUP_WINDOW`,
/// return the prior `messageId` so the host can skip re-prompting.
pub(crate) fn take_duplicate(
    source_session_id: &str,
    target_session_id: &str,
    message: &str,
) -> Option<String> {
    let now = std::time::Instant::now();
    let key = delivery_key(source_session_id, target_session_id, message);
    let mut recent = recent_deliveries().lock().unwrap();
    recent.retain(|_, d| now.duration_since(d.at) < DEDUP_WINDOW);
    recent.get(&key).map(|d| d.message_id.clone())
}

/// Remember a successful delivery so an identical retry can be collapsed.
pub(crate) fn remember_delivery(
    source_session_id: &str,
    target_session_id: &str,
    message: &str,
    message_id: &str,
) {
    let now = std::time::Instant::now();
    let key = delivery_key(source_session_id, target_session_id, message);
    let mut recent = recent_deliveries().lock().unwrap();
    recent.retain(|_, d| now.duration_since(d.at) < DEDUP_WINDOW);
    recent.insert(
        key,
        RecentDelivery {
            at: now,
            message_id: message_id.to_owned(),
        },
    );
}

/// The message with this id will not arrive after all: the same text sent again is not a retry of it.
pub(crate) fn forget_delivery(message_id: &str) {
    recent_deliveries().lock().unwrap().retain(|_, d| d.message_id != message_id);
}

/// Short note for the MCP tool result so agents do not treat queued/steered as failure.
pub(crate) fn delivery_note(delivery: &str) -> &'static str {
    match delivery {
        "sent" => "accepted: delivered as a new turn",
        "steered" => "accepted: joined the running turn — do not resend",
        "queued" => "accepted: queued for the agent's next turn — do not resend",
        "held" => "accepted: the session is at its usage limit, so Patchbay holds the message and delivers it after the reset (heldUntil) — do not resend; to give the work to another session instead, first cancel it with cancel_held_agent_message",
        "duplicate" => "accepted earlier: identical message already delivered or waiting — do not resend",
        _ => "accepted",
    }
}

/// The prompt text a peer message is delivered as: the sender's header line, the body, and the
/// reply footer. THE one builder — `send_agent_message` and the loop-guard tests in
/// `turn_failure.rs` both use it, so the guard cannot drift from the shape it has to recognise.
///
/// Every header field is one line: the receiver finds the body at the first blank line, so a
/// control character in a session title or a computer name would shift it — and would let a
/// title forge the header or the reply footer framing. The message body keeps its newlines.
pub(crate) fn peer_prompt_text(
    source_title: &str,
    source_session_id: &str,
    source_node: &str,
    from_node: &str,
    message: &str,
) -> String {
    let one_line = |s: &str| -> String { s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect() };
    format!(
        "Patchbay agent message from Code session '{}' ({}) on {} ({}):\n\n{}\n\nTo reply, use the Patchbay send_agent_message tool and target session {}. Do not resend just because a prior delivery was queued or steered — that means it was accepted. Only message them when you have new information.",
        one_line(source_title),
        one_line(source_session_id),
        one_line(source_node),
        one_line(from_node),
        message,
        one_line(source_session_id)
    )
}

/// Escape a filename for use as a markdown link label.
fn markdown_label(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '\\' | '[' | ']' => {
                out.push('\\');
                out.push(c);
            }
            '\r' | '\n' => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

/// The share tool's result. An MCP tool result is only seen by the model (and, as plain text, in
/// the tool-call card), so it must hand the agent a ready-made markdown link and explicitly tell it
/// to put that link in its visible reply — otherwise the share would be silent (pb-20261105-18).
fn share_tool_result(ok: &Value) -> String {
    let label = markdown_label(ok["name"].as_str().unwrap_or("artifact"));
    let url = ok["url"].as_str().unwrap_or_default();
    format!(
        "Shared \"{label}\" as a read-only, time-limited link (revocable from the Share control).\n\
         A tool result is not shown in the chat. You MUST include this markdown link verbatim in your \
         visible reply to the user so the share is never silent:\n\
         [{label}]({url})\n\
         Do not report the share without the link."
    )
}

/// Resolve an agent-named file to a canonical absolute path INSIDE the session's cwd. Agent
/// shares are deliberately narrower than user shares (`create_share` accepts any explicit path):
/// `..` escapes, absolute paths outside the folder, directories, missing files and symlinks that
/// resolve outside the folder are all refused. The registry then reuses the normal token/expiry/
/// revoke semantics untouched.
pub(crate) fn confined_share_path(cwd: &Path, input: &str) -> Result<PathBuf> {
    // The agent names the file: another machine's share, a device path or a link to one is refused
    // from the text BEFORE either canonicalize (an absolute path is used as written, so it would be
    // connected to). The walk covers the session folder's own components as well, so a session folder
    // that is a link to one is refused too.
    let named = if Path::new(input).is_absolute() { PathBuf::from(input) } else { cwd.join(input) };
    crate::refuse_foreign_path(cwd, &named, "the file", &patchbay_agent::OsLinks)?;
    let root = cwd.canonicalize().context("session folder does not exist")?;
    if !root.is_dir() {
        bail!("session folder is not a directory");
    }
    let p = Path::new(input);
    let joined = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
    let canonical = joined.canonicalize().with_context(|| format!("cannot resolve {input}"))?;
    if !canonical.starts_with(&root) {
        bail!("only files inside the session folder can be shared");
    }
    if !canonical.is_file() {
        bail!("only a regular file inside the session folder can be shared");
    }
    Ok(canonical)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolReply {
    content: Vec<Value>,
    is_error: bool,
}

fn steering_enabled() -> bool {
    matches!(
        std::env::var("PATCHBAY_MESSAGE_STEERING").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

fn tools_list() -> Value {
    tools_list_for(steering_enabled())
}

/// The tool list, plus the team tools when the host says this session is on a live team.
async fn tools_list_with_team(addr: &str, token: &str, source_session_id: &str, limit: Duration) -> Result<Value> {
    let mut list = tools_list();
    let member = bridge_call(addr, json!({ "token": token, "sourceSessionId": source_session_id, "action": "team_member" }));
    if tokio::time::timeout(limit, member).await.is_ok_and(|r| r.is_ok_and(|r| r["ok"] == true)) {
        list["tools"].as_array_mut().expect("tools array").extend(crate::teams::tool_defs());
    }
    Ok(list)
}

/// One request to the host's bridge, and its JSON reply.
async fn bridge_call(addr: &str, request: Value) -> Result<Value> {
    let stream = TcpStream::connect(addr).await.context("Patchbay is no longer available")?;
    let (read, mut write) = stream.into_split();
    write.write_all(request.to_string().as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.shutdown().await?;
    let mut line = String::new();
    BufReader::new(read).take(MAX_LINE as u64).read_line(&mut line).await?;
    Ok(serde_json::from_str(&line)?)
}

fn tools_list_for(can_steer: bool) -> Value {
    let send_description = if can_steer {
        "Send a message to another Patchbay Code session in this mesh. When that session is mid-turn and can take mid-turn messages, it receives yours in the running turn; otherwise the message waits for its next turn. The recipient can reply by sending a message to your session. A result of sent, steered, queued, held, or duplicate all mean the message was accepted — do not resend because delivery was queued or held. held means that session is at its usage limit: Patchbay delivers your message after the reset (`heldUntil`), so wait, or cancel it with cancel_held_agent_message before giving the work to another session. If a rate limit refuses the send, the error says how many seconds to wait: wait that long, then send again. Only send when you have new information."
    } else {
        "Send a message to another Patchbay Code session in this mesh. When that session is mid-turn and cannot take mid-turn messages, the message queues until its turn ends or it calls accept_queued_agent_message. This session also queues peer messages mid-turn: use list_queued_agent_messages and accept_queued_agent_message to read them as a tool step without ending your turn. A result of sent, steered, queued, held, or duplicate all mean the message was accepted — do not resend because delivery was queued or held. held means that session is at its usage limit: Patchbay delivers your message after the reset (`heldUntil`), so wait, or cancel it with cancel_held_agent_message before giving the work to another session. If a rate limit refuses the send, the error says how many seconds to wait: wait that long, then send again. Only send when you have new information."
    };
    let mut tools = vec![
        json!({
            "name": TOOL_LIST_SESSIONS,
            "description": "List unarchived Patchbay Code sessions in this mesh so you can find a recipient by title and node. For sessions on the same computer as you, `activity` says what each is doing (running, waiting on a person, stalled = mid-turn with nothing from its agent for a while, idle, or stopped) and `lastActivityAt` when its agent last sent anything (Unix ms); both are null for sessions on other computers. On any host, `usageLimit` is null when no current limit is known, or has `until` (Unix ms) and `untilLocal` (local ISO time with UTC offset). Both times are null when the reset is unknown.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": TOOL_LIST_MODELS,
            "description": "List the models Patchbay knows, so you can pick a valid `model` for create_agent_session. Each has `key` (pb-<id>, pass this), `id`, `provider` and `providerKind`, `modelId`, `displayName`, `contextWindow`, and `acceptedByAgents` (only those agents take a model argument). Read-only; no URLs or credentials are returned.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }),
        json!({
            "name": TOOL_SEND,
            "description": send_description,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targetSessionId": { "type": "string", "description": "The Patchbay Code session ID from list_agent_sessions." },
                    "message": { "type": "string", "description": "The message to deliver." }
                },
                "required": ["targetSessionId", "message"],
                "additionalProperties": false
            }
        }),
    ];
    tools.push(json!({
        "name": TOOL_CANCEL_HELD,
        "description": "Withdraw a message you sent that is still held until the target session's usage limit resets (send_agent_message answered `held`). Only the session that sent it can. Fails when the message was already delivered, or is being delivered now.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "targetSessionId": { "type": "string", "description": "The session you sent the message to." },
                "messageId": { "type": "string", "description": "The messageId send_agent_message returned." }
            },
            "required": ["targetSessionId", "messageId"],
            "additionalProperties": false
        }
    }));
    tools.push(json!({
        "name": TOOL_CREATE,
        "description": "Start a new Patchbay Code session on this computer, in an existing folder, and send it a first prompt (a brief). It appears in Patchbay like any session and has your agent, model and approval mode unless you pass agent or model (find valid models with list_agent_models); it never gets looser approvals than yours. It returns its sessionId: use send_agent_message to follow up, and it can message you back. Limits: at most 5 of the sessions you created may be running at once (archive or stop one to free a slot), and a session created this way can create only one level deeper. Pass purpose \"successor\" to create your own replacement: it does not count toward the 5, but a desk and its successors may have at most 2 unarchived at once (a person archives the earlier desk first), and only a session a person started may name one. Create a session only when the user asked for one or the work clearly needs a separate session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "cwd": { "type": "string", "description": "Absolute path of an existing folder for the new session." },
                "prompt": { "type": "string", "description": "The first message: a self-contained brief, as the new session sees nothing of this conversation." },
                "title": { "type": "string", "description": "Optional session title; defaults to one taken from the prompt." },
                "agent": { "type": "string", "description": "Optional coding agent id; defaults to your agent." },
                "model": { "type": "string", "description": "Optional model key or id (pb-<id> or bare), as listed by list_agent_models; defaults to your model. Only applies to the patchbay and grok agents and is refused for any other. The agent defaults to yours, so a session on another agent that passes model must also pass agent." },
                "purpose": { "type": "string", "enum": ["successor"], "description": "Optional. Omit for an ordinary session. \"successor\" makes your own replacement: it is outside the limit of 5 running sessions; a desk and its successors may have at most 2 unarchived at once." }
            },
            "required": ["cwd", "prompt"],
            "additionalProperties": false
        }
    }));
    tools.push(json!({
        "name": TOOL_RENAME,
        "description": "Give your own Patchbay Code session a new title. Use it when the user asks, or when the title no longer describes the work; not after every turn. Refused when the title was set by a person or by whatever started the session (a role, a schedule, another agent). Patchbay may still replace your title with a later automatic one.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "The new title: a few words that say what is being worked on. Cut after 80 characters." }
            },
            "required": ["title"],
            "additionalProperties": false
        }
    }));
    tools.push(json!({
        "name": TOOL_ARCHIVE,
        "description": "Archive Patchbay Code sessions to clear them off the list. Dry run by default: pass dry_run=false to act. Each id gets its own result: archived, would_archive, or skipped with a reason. Skipped: unknown ids, yourself, pinned sessions, sessions mid-turn or waiting on an answer, sessions on another computer, and ones already archived. Archiving stops the session's agent. Undo with unarchive_agent_session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "ids": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 50, "description": "Session IDs from list_agent_sessions." },
                "dry_run": { "type": "boolean", "description": "Default true: only report what would happen. Pass false to act." }
            },
            "required": ["ids"],
            "additionalProperties": false
        }
    }));
    tools.push(json!({
        "name": TOOL_UNARCHIVE,
        "description": "Restore archived Patchbay Code sessions. Dry run by default: pass dry_run=false to act. Each id gets its own result: unarchived, would_unarchive, or skipped with a reason (unknown, yourself, not archived, or a successor lineage that already has its maximum of unarchived desks).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "ids": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 50, "description": "Session IDs from list_agent_sessions." },
                "dry_run": { "type": "boolean", "description": "Default true: only report what would happen. Pass false to act." }
            },
            "required": ["ids"],
            "additionalProperties": false
        }
    }));
    tools.push(json!({
        "name": TOOL_SHARE,
        "description": "Share a file you generated INSIDE this session's folder so the user can open it as a read-only artifact. The path must resolve to a regular file inside the session's cwd; paths outside it, directories and symlinks that escape it are refused. The link is time-limited and revocable. A tool result is NOT shown in the chat: you MUST include the returned markdown link verbatim in your visible reply to the user, so a share you do not mention is never silent. Never share a file the user did not ask about.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path of the file to share, absolute or relative to this session's folder." }
            },
            "required": ["path"],
            "additionalProperties": false
        }
    }));
    tools.push(json!({
        "name": TOOL_SEND_FILE,
        "description": "Send a file to another Patchbay Code session in this mesh, including one on another computer that has no direct network route to this one. Use it instead of scp, magic-wormhole or other tools: nothing needs to be installed. Call it ONCE per file. Patchbay moves the file in the background, in chunks, and checks its SHA-256; do not poll or repeat the call. The target agent is messaged when the file has arrived and names the path it was saved at (the target session's folder, under .patchbay/inbox/); an existing file there is never overwritten. If the transfer fails you receive a message from the target session. The file must be a regular file inside this session's folder, at most 1 GiB. Find targetSessionId with list_agent_sessions. Send only files the user asked for or the work needs.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "targetSessionId": { "type": "string", "description": "The Patchbay Code session ID from list_agent_sessions." },
                "path": { "type": "string", "description": "Path of the file to send, absolute or relative to this session's folder." },
                "note": { "type": "string", "description": "Optional short note delivered to the target agent with the file (at most 2 KiB), for example what the file is for." }
            },
            "required": ["targetSessionId", "path"],
            "additionalProperties": false
        }
    }));
    if !can_steer {
        tools.push(json!({
            "name": TOOL_LIST_QUEUED,
            "description": "List peer agent messages waiting for this session while you are mid-turn. This agent cannot take mid-turn prompts automatically; call accept_queued_agent_message to read one as a tool result in the current turn (that does not end your turn).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }));
        tools.push(json!({
            "name": TOOL_ACCEPT_QUEUED,
            "description": "Take one queued peer agent message into this turn as the tool result. Removes it from the queue so it will not start a new turn when you finish. Pass messageId from list_queued_agent_messages.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "messageId": { "type": "string", "description": "The messageId from list_queued_agent_messages." }
                },
                "required": ["messageId"],
                "additionalProperties": false
            }
        }));
    }
    json!({ "tools": tools })
}

pub fn run_stdio() -> Result<()> {
    let log_path = mcp_log_path_from_env();
    // START line before doing work: pid/ppid/session/host_agent/timestamp. No secrets.
    mcp_log_event(log_path.as_deref(), "start", &mcp_process_fields());

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(rt) => {
                let ended = rt.block_on(run_stdio_async(log_path.clone()));
                // A read of stdin can still be blocked (a write failed): do not wait for it.
                rt.shutdown_background();
                ended
            }
            Err(e) => Err(anyhow::Error::new(e).context("tokio runtime init")),
        }
    }));

    match result {
        Ok(Ok(cause)) => {
            // cause is a named normal-exit reason (e.g. stdin_eof). No error payload.
            // Signal exits (unix) log and re-raise inside run_stdio_async, so they don't return here.
            let mut fields = mcp_process_fields();
            fields.push(("cause", cause));
            mcp_log_event(log_path.as_deref(), "exit", &fields);
            Ok(())
        }
        Ok(Err(e)) => {
            let mut fields = mcp_process_fields();
            // `e` carries our safe named cause via its display chain; extract kind only.
            fields.push(("cause", safe_error_cause(&e)));
            mcp_log_event(log_path.as_deref(), "exit", &fields);
            Err(e)
        }
        Err(_panic) => {
            let mut fields = mcp_process_fields();
            fields.push(("cause", "panic".to_owned()));
            mcp_log_event(log_path.as_deref(), "exit", &fields);
            // Preserve process behavior as much as possible; main.rs will see Err-like path
            // only if we return Err. A panic should still be visible, but we already logged.
            // Re-panic would prevent main's stderr+exit(1) formatting; return an error instead
            // so the existing failure path applies, without leaking panic payload.
            Err(anyhow!("mcp child panic"))
        }
    }
}

#[cfg(unix)]
const SIG_DFL: usize = 0;
#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "signal"]
    fn sys_signal(sig: i32, handler: usize) -> usize;
    #[link_name = "raise"]
    fn sys_raise(sig: i32) -> i32;
}
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGHUP: i32 = 1;

#[cfg(unix)]
async fn log_signal_exit_and_reraise(log_path: Option<PathBuf>, cause: &'static str, sig: i32) {
    // Write-then-re-raise with a short bound. Failure to write must NEVER block exit.
    let path = log_path.clone();
    let fields = mcp_process_fields();
    let write = tokio::task::spawn_blocking(move || {
        let mut f = fields;
        f.push(("cause", cause.to_owned()));
        mcp_log_event(path.as_deref(), "exit", &f);
    });
    let _ = tokio::time::timeout(Duration::from_millis(200), write).await;
    unsafe {
        sys_signal(sig, SIG_DFL);
        sys_raise(sig);
    }
    // Safety net if raise returns (should not for TERM/INT/HUP with DFL).
    std::process::abort();
}

#[cfg(unix)]
async fn await_unix_signal(
    sigterm: &mut Option<tokio::signal::unix::Signal>,
    sigint: &mut Option<tokio::signal::unix::Signal>,
    sighup: &mut Option<tokio::signal::unix::Signal>,
) -> (&'static str, i32) {
    let recv_term = async { match sigterm.as_mut() { Some(s) => s.recv().await, None => std::future::pending::<Option<()>>().await } };
    let recv_int = async { match sigint.as_mut() { Some(s) => s.recv().await, None => std::future::pending::<Option<()>>().await } };
    let recv_hup = async { match sighup.as_mut() { Some(s) => s.recv().await, None => std::future::pending::<Option<()>>().await } };
    tokio::select! {
        biased;
        _ = recv_term => ("signal_term", SIGTERM),
        _ = recv_int => ("signal_int", SIGINT),
        _ = recv_hup => ("signal_hup", SIGHUP),
    }
}

/// Returns Ok(named_cause) on normal end (stdin EOF), Err on failures.
/// Error messages are mapped to safe kinds by callers; this keeps causes explicit.
/// On unix, SIGTERM/SIGINT/SIGHUP are logged as signal_* then re-raised (host sees signal termination),
/// including while a tools/call is in flight (raced against line processing).
async fn run_stdio_async(log_path: Option<PathBuf>) -> Result<String> {
    let addr = std::env::var("PATCHBAY_MESSAGE_ADDR")
        .map_err(|_| anyhow!("setup_env_missing:PATCHBAY_MESSAGE_ADDR"))?;
    let token = std::env::var("PATCHBAY_MESSAGE_TOKEN")
        .map_err(|_| anyhow!("setup_env_missing:PATCHBAY_MESSAGE_TOKEN"))?;
    let source_session_id = std::env::var("PATCHBAY_MESSAGE_SESSION")
        .map_err(|_| anyhow!("setup_env_missing:PATCHBAY_MESSAGE_SESSION"))?;

    let helper = Helper { addr, token, session: source_session_id, limit: CALL_LIMIT, list_limit: LIST_LIMIT };
    let calls = serve_calls(Arc::new(helper), tokio::io::stdin(), tokio::io::stdout());

    #[cfg(unix)]
    {
        let mut sigterm = unix_signal(SignalKind::terminate()).ok();
        let mut sigint = unix_signal(SignalKind::interrupt()).ok();
        let mut sighup = unix_signal(SignalKind::hangup()).ok();
        tokio::select! {
            biased;
            (cause, sig) = await_unix_signal(&mut sigterm, &mut sigint, &mut sighup) => {
                log_signal_exit_and_reraise(log_path, cause, sig).await;
                unreachable!();
            }
            res = calls => res,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = log_path;
        calls.await
    }
}

struct Helper {
    addr: String,
    token: String,
    session: String,
    /// The longest a tool call, and the team check behind `tools/list`, wait for the app.
    limit: Duration,
    list_limit: Duration,
}

/// The request loop. Calls run side by side; this loop alone writes, so every answer goes out whole.
async fn serve_calls<R, W>(helper: Arc<Helper>, input: R, mut output: W) -> Result<String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut input = BufReader::new(input).lines();
    let mut calls = JoinSet::new();
    let mut lanes: HashMap<String, Arc<tokio::sync::Mutex<()>>> = HashMap::new();
    let mut open = true;
    while open || !calls.is_empty() {
        tokio::select! {
            line = input.next_line(), if open => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => {
                        open = false;
                        continue;
                    }
                    Err(_) => return Err(anyhow!("stdin_read_error")),
                };
                let Ok(request) = serde_json::from_str::<Value>(&line) else { continue };
                if request["method"].as_str().is_some_and(|m| m.starts_with("notifications/")) {
                    continue;
                }
                let deadline = Instant::now() + helper.limit;
                // The place in the lane is taken here, in the order the calls were read.
                let turn = match lane(&request) {
                    Some(key) => {
                        let mut turn: Turn = Box::pin(tokio::task::unconstrained(lanes.entry(key).or_default().clone().lock_owned()));
                        Some(match futures::poll!(&mut turn) {
                            std::task::Poll::Ready(guard) => Box::pin(std::future::ready(guard)),
                            std::task::Poll::Pending => turn,
                        })
                    }
                    None => None,
                };
                calls.spawn(answer_request(helper.clone(), request, turn, deadline));
            }
            Some(done) = calls.join_next() => {
                let response = done.map_err(|_| anyhow!("mcp child panic"))?;
                if output.write_all(format!("{response}\n").as_bytes()).await.is_err() {
                    return Err(anyhow!("stdout_write_error"));
                }
                if output.flush().await.is_err() {
                    return Err(anyhow!("stdout_flush_error"));
                }
            }
        }
    }
    Ok("stdin_eof".to_owned())
}

/// A place in a lane; the next call in it starts when the guard is dropped.
type Turn = std::pin::Pin<Box<dyn Future<Output = tokio::sync::OwnedMutexGuard<()>> + Send>>;

const READ_ONLY_TOOLS: &[&str] = &[TOOL_LIST_SESSIONS, TOOL_LIST_MODELS, TOOL_LIST_QUEUED, "team_roster", "item_list", "item_get"];

/// Which calls wait for each other: messages to one target keep their order, and everything else that
/// changes state goes one at a time. Reads wait for nothing.
fn lane(request: &Value) -> Option<String> {
    if request["method"] != "tools/call" {
        return None;
    }
    let params = &request["params"];
    let name = params["name"].as_str()?;
    let target = match name {
        TOOL_SEND | TOOL_SEND_FILE => params["arguments"]["targetSessionId"].as_str(),
        "team_send" => params["arguments"]["to"].as_str(),
        _ if READ_ONLY_TOOLS.contains(&name) => return None,
        _ => None,
    };
    Some(target.map_or_else(|| "state".to_owned(), |t| format!("to:{t}")))
}

/// What the caller is told when the app has not answered a call that did reach it.
fn no_answer(name: &str) -> String {
    let what = match name {
        TOOL_SEND | "team_send" => "The message may have been delivered: do not send it again before you have checked for a reply.",
        TOOL_SEND_FILE => "The transfer may have started: do not send the file again before you have checked for a reply.",
        TOOL_CREATE => "The session may have been created: check list_agent_sessions first.",
        _ if READ_ONLY_TOOLS.contains(&name) => return "Patchbay did not answer in time.".to_owned(),
        _ => "It may have taken effect: check before you call it again.",
    };
    format!("Patchbay did not answer in time. {what}")
}

fn tool_error(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

async fn answer_request(helper: Arc<Helper>, request: Value, turn: Option<Turn>, deadline: Instant) -> Value {
    let (addr, token, session) = (&helper.addr, &helper.token, &helper.session);
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request["method"].as_str().unwrap_or_default();
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or("2025-03-26"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "patchbay-agent-messaging", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => tools_list_with_team(addr, token, session, helper.list_limit).await,
        "tools/call" => {
            // A call that gets its turn too late to be answered is not started at all.
            let latest_start = deadline - helper.limit / 8;
            let guard = match turn {
                Some(turn) => tokio::time::timeout_at(latest_start, turn).await.map(Some),
                None => Ok(None),
            };
            match guard {
                Ok(_guard) if Instant::now() < latest_start => {
                    let call = call_tool(addr, token, session, &request["params"]);
                    tokio::time::timeout_at(deadline, call)
                        .await
                        .unwrap_or_else(|_| Ok(tool_error(no_answer(request["params"]["name"].as_str().unwrap_or_default()))))
                }
                _ => Ok(tool_error(
                    "Not sent: an earlier call from this session was still waiting for Patchbay, so this one never reached it. Nothing was done; try again.".to_owned(),
                )),
            }
        }
        _ => Err(anyhow!("unknown MCP method {method}")),
    };
    match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
        Err(error) => json!({
            "jsonrpc": "2.0", "id": id,
            "result": ToolReply { content: vec![json!({ "type": "text", "text": format!("{error:#}") })], is_error: true }
        }),
    }
}

pub(crate) async fn call_tool(
    addr: &str,
    token: &str,
    source_session_id: &str,
    params: &Value,
) -> Result<Value> {
    let name = params["name"]
        .as_str()
        .ok_or_else(|| anyhow!("tool name is required"))?;
    let can_steer = steering_enabled();
    if can_steer && matches!(name, TOOL_LIST_QUEUED | TOOL_ACCEPT_QUEUED) {
        anyhow::bail!("this agent takes mid-turn messages automatically; queued-message tools are not available");
    }
    let (action, target_session_id, message, message_id) = match name {
        TOOL_SEND => (
            "send",
            Some(
                params["arguments"]["targetSessionId"]
                    .as_str()
                    .ok_or_else(|| anyhow!("targetSessionId is required"))?,
            ),
            Some(
                params["arguments"]["message"]
                    .as_str()
                    .ok_or_else(|| anyhow!("message is required"))?,
            ),
            None,
        ),
        TOOL_CANCEL_HELD => {
            let text = |k: &str| params["arguments"][k].as_str().ok_or_else(|| anyhow!("{k} is required"));
            ("cancel_held", Some(text("targetSessionId")?), None, Some(text("messageId")?))
        }
        t if crate::teams::is_tool(t) => (t, None, None, None),
        TOOL_CREATE => ("create", None, None, None),
        TOOL_RENAME => ("rename", None, None, None),
        TOOL_ARCHIVE => ("archive", None, None, None),
        TOOL_UNARCHIVE => ("unarchive", None, None, None),
        TOOL_SHARE => ("share", None, None, None),
        TOOL_SEND_FILE => ("send_file", None, None, None),
        TOOL_LIST_SESSIONS => ("list", None, None, None),
        TOOL_LIST_MODELS => ("list_models", None, None, None),
        TOOL_LIST_QUEUED => ("list_queued", None, None, None),
        TOOL_ACCEPT_QUEUED => (
            "accept_queued",
            None,
            None,
            Some(
                params["arguments"]["messageId"]
                    .as_str()
                    .ok_or_else(|| anyhow!("messageId is required"))?,
            ),
        ),
        _ => anyhow::bail!("unknown tool"),
    };
    let stream = TcpStream::connect(addr)
        .await
        .context("Patchbay is no longer available")?;
    let (read, mut write) = stream.into_split();
    let request = json!({
        "token": token,
        "sourceSessionId": source_session_id,
        "action": action,
        "targetSessionId": target_session_id,
        "message": message,
        "messageId": message_id,
        "arguments": (matches!(name, TOOL_CREATE | TOOL_RENAME | TOOL_ARCHIVE | TOOL_UNARCHIVE | TOOL_SHARE | TOOL_SEND_FILE) || crate::teams::is_tool(name)).then(|| params["arguments"].clone()),
    });
    write.write_all(request.to_string().as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.shutdown().await?;
    let mut line = String::new();
    BufReader::new(read)
        .take(MAX_LINE as u64)
        .read_line(&mut line)
        .await?;
    let response: Value = serde_json::from_str(&line)?;
    if let Some(error) = response["error"].as_str() {
        let mut result = json!({ "content": [{ "type": "text", "text": error }], "isError": true });
        if let Some(secs) = response["retryAfterSecs"].as_u64() {
            result["_meta"] = json!({ (RETRY_AFTER_META): secs });
        }
        return Ok(result);
    }
    let text = match name {
        TOOL_ACCEPT_QUEUED => response["ok"]["text"].as_str().unwrap_or_default().to_owned(),
        TOOL_SHARE => share_tool_result(&response["ok"]),
        _ => {
            let ok = &response["ok"];
            let delivery = ok["delivery"].as_str().unwrap_or("");
            if delivery.is_empty() {
                ok.to_string()
            } else {
                format!("{ok}\n{}", delivery_note(delivery))
            }
        }
    };
    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": false }))
}

/// This app process, for the log: `<pid>.<start ms>`. A log reader tells one app run from the next
/// by it (the pid alone is reused), and a run with no `app_shutdown` line ended without one.
pub(crate) fn app_instance() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| format!("{}.{}", std::process::id(), now_ms()))
}

/// One value for a log line: no whitespace (it separates fields), bounded.
fn tidy(v: &str) -> String {
    v.chars().map(|c| if c.is_whitespace() || c.is_control() { '_' } else { c }).take(64).collect()
}

/// The log event name and fields for something that happened to an agent-messaging MCP child that
/// THIS app started, or `None` for any other server (user-configured servers are not logged).
/// Fields are pid, session and host agent: never env, argv, tokens or message bodies.
fn supervisor_fields(event: &McpChildEvent, phase: &'static str) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    let (info, name, extra): (&McpChildInfo, &'static str, Vec<(&'static str, String)>) = match event {
        McpChildEvent::Exited { info, uptime_ms, code, signal, by_supervisor } => {
            let mut extra = vec![("uptime_ms", uptime_ms.to_string())];
            if let Some(s) = signal {
                extra.push(("signal", s.to_string()));
            }
            if let Some(c) = code {
                extra.push(("exit_code", c.to_string()));
            }
            extra.push(("by", if *by_supervisor { "supervisor" } else { "other" }.to_owned()));
            (info, "child_exit", extra)
        }
        McpChildEvent::TransportClosed { info, reason } => (info, "transport_closed", vec![("reason", (*reason).to_owned())]),
    };
    if !is_patchbay_injected_mcp_name(&info.server) {
        return None;
    }
    let mut fields = vec![
        ("src", "supervisor".to_owned()),
        ("host_agent", tidy(info.host_agent.as_deref().unwrap_or("unknown"))),
        ("session", tidy(info.session.as_deref().unwrap_or("unknown"))),
        ("pid", info.pid.to_string()),
        ("ppid", std::process::id().to_string()),
        ("app", app_instance().to_owned()),
        ("phase", phase.to_owned()),
    ];
    fields.extend(extra);
    Some((name, fields))
}

impl AgentMessagingBridge {
    /// Logs what happens to the MCP children this app hosts itself (Patchbay's own agent): the wait
    /// status, uptime and, when the connection closes, a `transport_closed` line. CLI hosts start
    /// their own child and it logs its own start and exit. Same file, size cap and 0600 mode as the
    /// child's lines (`mcp_log_event`).
    pub fn supervisor_observer(&self) -> McpObserver {
        let path = self.mcp_log_path.clone();
        let shutting_down = self.shutting_down.clone();
        Arc::new(move |event| {
            let phase = if shutting_down.load(Ordering::Relaxed) { "shutdown" } else { "running" };
            if let Some((name, fields)) = supervisor_fields(&event, phase) {
                mcp_log_event(path.as_deref(), name, &fields);
            }
        })
    }

    /// `app_start`: written once when the app opens its data folder.
    pub fn log_app_start(&self) {
        mcp_log_event(
            self.mcp_log_path.as_deref(),
            "app_start",
            &[
                ("src", "supervisor".to_owned()),
                ("app", app_instance().to_owned()),
                ("pid", std::process::id().to_string()),
                ("ppid", parent_pid()),
                ("version", env!("CARGO_PKG_VERSION").to_owned()),
            ],
        );
    }

    /// `app_shutdown`: written once when the app begins to quit, before it tears its agents down.
    /// Everything logged after it is `phase=shutdown`.
    pub fn begin_shutdown(&self) {
        if !self.shutting_down.swap(true, Ordering::Relaxed) {
            mcp_log_event(
                self.mcp_log_path.as_deref(),
                "app_shutdown",
                &[("src", "supervisor".to_owned()), ("app", app_instance().to_owned()), ("pid", std::process::id().to_string())],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    /// pb-20261117-22: the recipient's usage-limit stop reads as its own kind in the delivery log,
    /// apart from a vanished sender or a stopped agent.
    #[test]
    fn a_notice_refusal_is_told_apart_by_its_kind() {
        let kind = |m: &str| notice_failure_kind(&anyhow::anyhow!("{m}"));
        assert_eq!(kind("Not sent. Alice's plan is at 99%"), "plan_limit");
        assert_eq!(kind("agent stopped"), "agent_stopped");
        assert_eq!(kind("the target session is closing; send again after Patchbay reopens it"), "closing");
        assert_eq!(kind("source Code session was not found"), "not_found");
        assert_eq!(kind("target Code session is archived"), "archived");
        assert_eq!(kind("target session is no longer hosted here"), "not_hosted");
        assert_eq!(kind("something new"), "other");
    }

    use super::*;

    // ---- supervisor-side log of the MCP children Patchbay hosts itself (pb-20261110-12) ----
    // Everything below runs on a throwaway node in a temp dir with a stub MCP server: never a real app.

    #[cfg(unix)]
    const STUB_MCP: &str = r#"
import json, os, sys
open(os.environ["STUB_PID_FILE"], "w").write(str(os.getpid()))
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if "id" in m and "method" in m:
        result = {}
        if m["method"] == "initialize":
            result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "stub", "version": "0"}}
        elif m["method"] == "tools/list":
            result = {"tools": []}
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": result}), flush=True)
# stdin closed: keep running, so only a kill (not the closed pipe) can end this process
import time
time.sleep(3600)
"#;

    fn temp(tag: &str) -> crate::test_support::TestDir {
        let d = crate::test_support::TestDir::new("pb", &format!("supervisor-{tag}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A stub stdio MCP server hosted the way Patchbay hosts its own: through `McpSet`, observed by
    /// the bridge. The env carries a token so the tests can prove it never reaches the log.
    #[cfg(unix)]
    async fn host_stub(dir: &Path, bridge: &AgentMessagingBridge, session: &str) -> (patchbay_agent::McpSet, i32) {
        let python = String::from_utf8(std::process::Command::new("python3").args(["-c", "import sys;print(sys.executable)"]).output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned();
        let script = dir.join("stub_mcp.py");
        fs::write(&script, STUB_MCP).unwrap();
        let pid_file = dir.join("stub.pid");
        let cfg = json!([{
            "name": SERVER_NAME,
            "command": python,
            "args": [script.to_string_lossy()],
            "env": [
                { "name": "STUB_PID_FILE", "value": pid_file.to_string_lossy() },
                { "name": "PATCHBAY_MESSAGE_SESSION", "value": session },
                { "name": ENV_HOST_AGENT, "value": "patchbay" },
                { "name": "PATCHBAY_MESSAGE_TOKEN", "value": "SECRET-TOKEN-0123456789" },
            ],
        }]);
        let set = patchbay_agent::McpSet::connect_observed(&cfg, Some(bridge.supervisor_observer())).await;
        assert!(set.problems.is_empty(), "{:?}", set.problems);
        let pid: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        (set, pid)
    }

    #[cfg(unix)]
    async fn wait_log(path: &Path, want: &[&str]) -> String {
        for _ in 0..200 {
            let text = fs::read_to_string(path).unwrap_or_default();
            if want.iter().all(|w| text.contains(w)) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("log never held {want:?}:\n{}", fs::read_to_string(path).unwrap_or_default());
    }

    /// (a) A planted SIGKILL of a hosted child gives an exit line with signal 9 AND the
    /// transport-closed line, keyed by host agent and session, while the app keeps running.
    /// (c) Neither line carries the token or the env. (d) The file is 0600.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_killed_hosted_child_is_logged_with_its_signal_and_the_transport_close() {
        let dir = temp("kill");
        let log = dir.join("logs").join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        let (set, pid) = host_stub(&dir, &bridge, "sess-kill").await;
        let _guard = StubGuard(pid);
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let text = wait_log(&log, &["event=child_exit", "event=transport_closed"]).await;
        eprintln!("{text}");
        let exit = text.lines().find(|l| l.contains("event=child_exit")).unwrap();
        for want in ["src=supervisor", "host_agent=patchbay", "session=sess-kill", "signal=9", "by=other", "phase=running", "uptime_ms="] {
            assert!(exit.contains(want), "{want} missing from {exit}");
        }
        assert!(exit.contains(&format!("pid={pid} ")), "{exit}");
        assert!(exit.contains(&format!("app={}", app_instance())), "{exit}");
        assert!(!exit.contains("exit_code="), "a signal death has no exit code: {exit}");
        let closed = text.lines().find(|l| l.contains("event=transport_closed")).unwrap();
        for want in ["src=supervisor", "host_agent=patchbay", "session=sess-kill", "reason=stdout_eof", "phase=running"] {
            assert!(closed.contains(want), "{want} missing from {closed}");
        }
        assert!(closed.contains(&format!("pid={pid} ")), "{closed}");
        // (c) no secrets, no env, no argv
        for secret in ["SECRET-TOKEN", "STUB_PID_FILE", "PATCHBAY_MESSAGE_TOKEN", "stub_mcp.py", "python"] {
            assert!(!text.contains(secret), "{secret} leaked into the log:\n{text}");
        }
        // (d) same mode as the child's own lines
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
        drop(set);
        let _ = fs::remove_dir_all(&dir);
    }

    /// (b) An app quit (`AppState::shutdown`, what the window's exit and the daemon's signal run)
    /// writes the shutdown marker first, and every supervisor line after it says `phase=shutdown`:
    /// no line reads as a mid-session death.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_app_quit_marks_shutdown_and_logs_no_mid_session_death() {
        let dir = temp("quit");
        let log = dir.join("logs").join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh = crate::mesh::Mesh::new(db.clone(), dir.to_path_buf(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let state = AppState::new(db, dir.to_path_buf(), mesh, Arc::new(|_: &str, _: Value| {}));
        let _ = state.agent_message_bridge.set(bridge.clone());
        bridge.log_app_start();
        let (set, pid) = host_stub(&dir, &bridge, "sess-quit").await;
        let _guard = StubGuard(pid);
        state.shutdown();
        drop(set); // the app tearing its agent (and so its MCP connection) down
        let text = wait_log(&log, &["event=app_shutdown", "event=child_exit", "event=transport_closed"]).await;
        eprintln!("{text}");
        let lines: Vec<&str> = text.lines().collect();
        let marker = lines.iter().position(|l| l.contains("event=app_shutdown")).unwrap();
        assert!(lines[0].contains("event=app_start") && lines[0].contains(&format!("app={}", app_instance())), "{}", lines[0]);
        let after: Vec<&&str> = lines[marker + 1..].iter().filter(|l| l.contains("src=supervisor")).collect();
        assert!(after.len() >= 2, "{text}");
        for l in &after {
            assert!(l.contains("phase=shutdown"), "a line after the shutdown marker is not marked: {l}");
        }
        assert!(!text.contains("phase=running"), "a line reads as a mid-session death:\n{text}");
        let exit = lines.iter().find(|l| l.contains("event=child_exit")).unwrap();
        assert!(exit.contains("by=supervisor"), "{exit}");
        assert_eq!(lines.iter().filter(|l| l.contains("event=app_shutdown")).count(), 1);
        state.shutdown(); // a second quit signal writes no second marker
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fs::read_to_string(&log).unwrap().matches("event=app_shutdown").count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// True once the process is gone for good: `kill(pid, 0)` still succeeds on a zombie, so this also
    /// proves the child was reaped, not merely dead.
    #[cfg(unix)]
    fn process_gone(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
    }

    /// One `ps -o pid,stat,ppid` observation of `pid`, and whether it shows the process dead: absent
    /// (gone), or state `Z` with our own pid as parent (killed, not yet reaped by us). After a RUNTIME is
    /// dropped nothing polls tokio's orphan reaper, so a child killed by `kill_on_drop` can stay a
    /// zombie until another child exits; only while the runtime is alive does its reaper task reap it.
    /// A SINGLE snapshot: `kill(pid, 0)` then `ps` was two observations, and a zombie reaped between
    /// them read as "still running". Anything else (R, S, D, a foreign parent, `ps` failing) is not dead.
    #[cfg(unix)]
    fn dead_state(pid: i32) -> (bool, String) {
        let out = std::process::Command::new("ps").args(["-o", "pid=,stat=,ppid=", "-p", &pid.to_string()]).output();
        let line = match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_owned(),
            Err(e) => return (false, format!("(ps failed to run: {e})")),
        };
        if line.is_empty() {
            return (true, "(ps lists no such process)".to_owned());
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        let zombie_of_ours = f.get(1).is_some_and(|s| s.starts_with('Z')) && f.get(2).and_then(|p| p.parse::<u32>().ok()) == Some(std::process::id());
        (zombie_of_ours, line)
    }

    #[cfg(unix)]
    fn process_not_running(pid: i32) -> bool {
        dead_state(pid).0
    }

    /// Kills a stub that is still running when a test ends (e.g. a failed assertion), so a regression
    /// cannot leave a process that sleeps for an hour. Checks the command line first: never signals a
    /// pid that has since been reused by something else.
    #[cfg(unix)]
    struct StubGuard(i32);

    #[cfg(unix)]
    impl Drop for StubGuard {
        fn drop(&mut self) {
            let cmd = std::process::Command::new("ps").args(["-o", "command=", "-p", &self.0.to_string()]).output();
            if cmd.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("stub_mcp.py")) {
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
    }

    #[cfg(unix)]
    async fn wait_gone(pid: i32) -> bool {
        for _ in 0..100 {
            if process_gone(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// (e) Making the child observable does not change its lifecycle: dropping the connection still
    /// terminates it (and reaps it), exactly as when the `Child` was held by the connection itself.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_hosted_connection_still_kills_and_reaps_the_child() {
        let dir = temp("drop");
        let log = dir.join("logs").join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        let (set, pid) = host_stub(&dir, &bridge, "sess-drop").await;
        let _guard = StubGuard(pid);
        assert!(!process_gone(pid), "the stub should be running");
        drop(set);
        assert!(wait_gone(pid).await, "pid {pid} outlived its dropped connection");
        let text = wait_log(&log, &["event=child_exit"]).await;
        assert!(text.contains("by=supervisor"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// (e) And when the runtime that hosts the connection goes away (the session's agent thread ends)
    /// the child is killed with it, as `kill_on_drop` killed it before. Asserts "not running", not
    /// "reaped": with the runtime gone nothing reaps it, exactly as before this change.
    #[cfg(unix)]
    #[test]
    fn shutting_down_the_runtime_still_kills_the_child() {
        let dir = temp("rt");
        let log = dir.join("logs").join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log)).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let (set, pid) = rt.block_on(host_stub(&dir, &bridge, "sess-rt"));
        let _guard = StubGuard(pid);
        assert!(!process_not_running(pid), "the stub should be running");
        drop(rt);
        // Not running: killed by `kill_on_drop`. It may stay a zombie (see `process_not_running`), so
        // this does NOT claim it was reaped; the drop-connection test above proves reaping.
        // 5s: the kill is synchronous in `drop(rt)`, so a healthy run is dead on the first look; the
        // deadline only absorbs scheduling delay, and the state check below decides, not the clock.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut last = dead_state(pid);
        while !last.0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            last = dead_state(pid);
        }
        assert!(
            last.0,
            "pid {pid} is still running after the runtime that hosted it was dropped; test process pid {}; ps -o pid,stat,ppid: {}",
            std::process::id(),
            last.1
        );
        drop(set);
        let _ = fs::remove_dir_all(&dir);
    }

    fn sample_exit(server: &str) -> McpChildEvent {
        McpChildEvent::Exited {
            info: McpChildInfo { server: server.to_owned(), pid: 7, session: Some("s".to_owned()), host_agent: Some("patchbay".to_owned()) },
            uptime_ms: 1,
            code: Some(0),
            signal: None,
            by_supervisor: false,
        }
    }

    // ---- the helper's call loop against a fake app (pb-20261225-67) ----

    type AppCalls = tokio::sync::mpsc::UnboundedReceiver<(Value, tokio::sync::oneshot::Sender<Value>)>;

    /// Accepts like the app and hands every request to the test, which answers it, or never does.
    async fn fake_app() -> (String, AppCalls) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut line = String::new();
                    BufReader::new(read).read_line(&mut line).await.unwrap();
                    let (answer, answered) = tokio::sync::oneshot::channel::<Value>();
                    tx.send((serde_json::from_str(&line).unwrap(), answer)).unwrap();
                    if let Ok(v) = answered.await {
                        let _ = write.write_all(format!("{v}\n").as_bytes()).await;
                    }
                });
            }
        });
        (addr, rx)
    }

    struct Client {
        input: tokio::io::DuplexStream,
        output: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        ended: tokio::task::JoinHandle<Result<String>>,
    }

    fn helper_client(addr: &str) -> Client {
        helper_client_with_limit(addr, Duration::from_secs(2))
    }

    fn helper_client_with_limit(addr: &str, limit: Duration) -> Client {
        let helper = Helper {
            addr: addr.to_owned(),
            token: "t".into(),
            session: "me".into(),
            limit,
            list_limit: Duration::from_millis(300),
        };
        let (input, helper_in) = tokio::io::duplex(1 << 16);
        let (helper_out, output) = tokio::io::duplex(1 << 16);
        let ended = tokio::spawn(serve_calls(Arc::new(helper), helper_in, helper_out));
        Client { input, output: BufReader::new(output).lines(), ended }
    }

    impl Client {
        async fn call(&mut self, id: u64, tool: &str, arguments: Value) {
            let v = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool, "arguments": arguments } });
            self.input.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        }

        async fn send(&mut self, id: u64, target: &str) {
            self.call(id, TOOL_SEND, json!({ "targetSessionId": target, "message": format!("m{id}") })).await;
        }

        /// The next answer: its id, its text and whether it is an error.
        async fn answer(&mut self) -> (u64, String, bool) {
            let line = tokio::time::timeout(Duration::from_secs(10), self.output.next_line()).await.expect("an answer").unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            let text = v["result"]["content"][0]["text"].as_str().unwrap_or_default().to_owned();
            (v["id"].as_u64().unwrap(), text, v["result"]["isError"] == true)
        }
    }

    async fn reaches(app: &mut AppCalls) -> (Value, tokio::sync::oneshot::Sender<Value>) {
        tokio::time::timeout(Duration::from_secs(10), app.recv()).await.expect("a request reaches the app").unwrap()
    }

    async fn nothing_reaches(app: &mut AppCalls) {
        assert!(tokio::time::timeout(Duration::from_millis(300), app.recv()).await.is_err(), "a request reached the app");
    }

    #[tokio::test]
    async fn an_unanswered_call_does_not_block_the_next_one() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        c.send(1, "a").await;
        let _held = reaches(&mut app).await;
        c.send(2, "b").await;
        let (req, answer) = reaches(&mut app).await;
        assert_eq!(req["targetSessionId"], "b");
        answer.send(json!({ "ok": { "delivery": "sent" } })).unwrap();
        let (id, _, error) = c.answer().await;
        assert_eq!((id, error), (2, false), "B is answered while A is open");
        let (id, text, error) = c.answer().await;
        assert_eq!((id, error), (1, true));
        assert_eq!(text, "Patchbay did not answer in time. The message may have been delivered: do not send it again before you have checked for a reply.");
        c.send(3, "a").await;
        reaches(&mut app).await.1.send(json!({ "ok": {} })).unwrap();
        assert_eq!(c.answer().await.0, 3);
    }

    #[tokio::test]
    async fn parallel_calls_are_each_answered_under_their_own_id() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        for id in 1..=8 {
            c.send(id, &format!("t{id}")).await;
        }
        let mut open = Vec::new();
        for _ in 1..=8 {
            open.push(reaches(&mut app).await);
        }
        for (req, answer) in open.into_iter().rev() {
            answer.send(json!({ "ok": { "echo": req["message"] } })).unwrap();
        }
        let mut ids = Vec::new();
        for _ in 1..=8 {
            let (id, text, _) = c.answer().await;
            assert!(text.contains(&format!("\"m{id}\"")), "{id}: {text}");
            ids.push(id);
        }
        ids.sort_unstable();
        assert_eq!(ids, (1..=8).collect::<Vec<_>>());
        nothing_reaches(&mut app).await; // each call goes to the app once, so is counted once
    }

    #[tokio::test]
    async fn stdin_eof_still_answers_the_call_in_flight() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        c.send(1, "a").await;
        let (_, answer) = reaches(&mut app).await;
        c.input.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!c.ended.is_finished(), "the helper ended with a call in flight");
        answer.send(json!({ "ok": {} })).unwrap();
        assert_eq!(c.answer().await.0, 1);
        assert_eq!(c.ended.await.unwrap().unwrap(), "stdin_eof");
    }

    #[tokio::test]
    async fn sends_to_one_target_keep_their_order_and_other_calls_do_not_wait() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        c.send(1, "a").await;
        c.call(2, TOOL_SEND_FILE, json!({ "targetSessionId": "a", "path": "f" })).await;
        c.send(3, "a").await;
        c.send(4, "b").await;
        let mut first = Vec::new();
        for _ in 0..2 {
            first.push(reaches(&mut app).await);
        }
        first.sort_by_key(|(r, _)| r["targetSessionId"].as_str().map(str::to_owned));
        assert_eq!((&first[0].0["message"], &first[1].0["message"]), (&json!("m1"), &json!("m4")));
        nothing_reaches(&mut app).await;
        c.call(5, TOOL_LIST_SESSIONS, json!({})).await;
        let (req, answer) = reaches(&mut app).await;
        assert_eq!(req["action"], "list");
        answer.send(json!({ "ok": [] })).unwrap();
        assert_eq!(c.answer().await.0, 5);
        first.remove(0).1.send(json!({ "ok": {} })).unwrap();
        let (req, answer) = reaches(&mut app).await;
        assert_eq!(req["action"], "send_file");
        answer.send(json!({ "ok": {} })).unwrap();
        assert_eq!(reaches(&mut app).await.0["message"], "m3");
    }

    #[tokio::test]
    async fn a_send_still_waiting_for_its_turn_at_the_limit_is_never_sent() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        c.send(1, "a").await;
        c.send(2, "a").await;
        let _held = reaches(&mut app).await;
        let mut answers = [c.answer().await, c.answer().await];
        answers.sort_by_key(|a| a.0);
        assert!(answers[0].1.contains("may have been delivered"), "{}", answers[0].1);
        assert!(answers[1].2 && answers[1].1.starts_with("Not sent"), "{}", answers[1].1);
        nothing_reaches(&mut app).await;
    }

    #[tokio::test]
    async fn calls_that_change_state_go_one_at_a_time() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client_with_limit(&addr, Duration::from_secs(10));
        for id in 1..=4 {
            c.call(id, TOOL_CREATE, json!({ "cwd": "/x", "prompt": "p" })).await;
        }
        c.call(5, TOOL_ARCHIVE, json!({ "ids": ["z"] })).await;
        for want in ["create", "create", "create", "create", "archive"] {
            let (req, answer) = reaches(&mut app).await;
            assert_eq!(req["action"], want);
            nothing_reaches(&mut app).await;
            answer.send(json!({ "ok": {} })).unwrap();
            c.answer().await;
        }
    }

    #[tokio::test]
    async fn the_timeout_says_what_may_have_happened() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        c.call(1, TOOL_CREATE, json!({ "cwd": "/x", "prompt": "p" })).await;
        c.call(2, TOOL_SEND_FILE, json!({ "targetSessionId": "a", "path": "f" })).await;
        c.call(3, TOOL_LIST_MODELS, json!({})).await;
        c.call(4, "item_note", json!({ "itemId": "i", "text": "t" })).await;
        let _held = [reaches(&mut app).await, reaches(&mut app).await, reaches(&mut app).await];
        let mut answers = Vec::new();
        // The fourth waits behind the create, so it never leaves the helper.
        for _ in 0..4 {
            answers.push(c.answer().await);
        }
        answers.sort_by_key(|a| a.0);
        assert!(answers[0].1.contains("list_agent_sessions"), "{}", answers[0].1);
        assert!(answers[1].1.contains("transfer may have started"), "{}", answers[1].1);
        assert_eq!(answers[2].1, "Patchbay did not answer in time.");
        assert!(answers[3].1.starts_with("Not sent"), "{}", answers[3].1);
        c.call(5, "item_note", json!({ "itemId": "i", "text": "t" })).await;
        let _held = reaches(&mut app).await;
        assert!(c.answer().await.1.contains("may have taken effect"));
    }

    #[tokio::test]
    async fn tools_list_does_not_wait_for_a_silent_app() {
        let (addr, mut app) = fake_app().await;
        let mut c = helper_client(&addr);
        c.input.write_all(b"not json\n{\"method\":\"notifications/x\"}\n{\"id\":1,\"method\":\"tools/list\"}\n").await.unwrap();
        let _held = reaches(&mut app).await;
        let line = tokio::time::timeout(Duration::from_secs(5), c.output.next_line()).await.expect("an answer").unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((&v["id"], v["result"]["tools"].as_array().map(Vec::len)), (&json!(1), tools_list()["tools"].as_array().map(Vec::len)));
    }

    #[test]
    fn parallel_sends_are_each_counted_once() {
        let source = format!("rate-{}", crate::db::new_id());
        let passed = std::thread::scope(|s| {
            let calls: Vec<_> = (0..RATE_MAX * 2).map(|i| s.spawn({
                let source = &source;
                move || check_send_limits(source, &format!("t{i}")).is_ok()
            })).collect();
            calls.into_iter().map(|c| c.join().unwrap()).filter(|ok| *ok).count()
        });
        assert_eq!(passed, RATE_MAX);
    }

    /// (d) The supervisor lines go through the same capped, rotating, 0600 writer as the child's.
    #[test]
    fn supervisor_lines_share_the_size_cap_and_mode() {
        let dir = temp("cap");
        let log = dir.join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        fs::write(&log, vec![b'x'; MCP_LOG_MAX_BYTES as usize]).unwrap();
        (bridge.supervisor_observer())(sample_exit(SERVER_NAME));
        let mut rotated = log.as_os_str().to_owned();
        rotated.push(".1");
        assert!(PathBuf::from(&rotated).exists(), "the full file was not rotated");
        let fresh = fs::read_to_string(&log).unwrap();
        assert!(fresh.contains("event=child_exit") && fresh.len() < 1024, "{fresh}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Only the agent-messaging server is logged; values are one token each.
    #[test]
    fn supervisor_lines_cover_only_our_server_and_stay_one_token_per_field() {
        assert!(supervisor_fields(&sample_exit("a-user-configured-server"), "running").is_none());
        let event = McpChildEvent::TransportClosed {
            info: McpChildInfo { server: SERVER_NAME.to_owned(), pid: 9, session: Some("a b\nc".to_owned()), host_agent: Some("x".repeat(200)) },
            reason: "stdout_eof",
        };
        let (name, fields) = supervisor_fields(&event, "running").unwrap();
        assert_eq!(name, "transport_closed");
        let get = |k: &str| fields.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("session"), "a_b_c");
        assert_eq!(get("host_agent").len(), 64);
        assert!(fields.iter().all(|(_, v)| !v.contains(char::is_whitespace)));
    }

    #[test]
    fn server_definition_name_matches_acp_pattern() {
        let sid = format!("nonce-pat-{}", crate::db::new_id());
        let (bridge, listener) = AgentMessagingBridge::bind(None).unwrap();
        let def = bridge.server_definition(&sid, "opencode", false, true).unwrap();
        drop(listener);
        let name = def["name"].as_str().unwrap();
        assert!(
            name.starts_with(SERVER_NAME_PREFIX) && name.len() == SERVER_NAME_PREFIX.len() + 32,
            "team-seat nonce name, got {name}"
        );
        assert!(is_team_seat_nonce(name), "minted name must be a team-seat nonce");
        assert!(!is_team_seat_nonce(SERVER_NAME), "fixed name is never a nonce");
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        assert_eq!(injected_mcp_server_name(&sid).as_deref(), Some(name));
        // Non-team keeps the fixed name.
        let sid2 = format!("nonce-fixed-{}", crate::db::new_id());
        let def2 = bridge.server_definition(&sid2, "opencode", false, false).unwrap();
        assert_eq!(def2["name"].as_str().unwrap(), SERVER_NAME);
        assert_eq!(injected_mcp_server_name(&sid2).as_deref(), Some(SERVER_NAME));
        bridge.revoke(&sid2);
        let env = def["env"].as_array().unwrap();
        let steering = env
            .iter()
            .find(|e| e["name"] == "PATCHBAY_MESSAGE_STEERING")
            .unwrap();
        assert_eq!(steering["value"], "0");
        let host = env.iter().find(|e| e["name"] == ENV_HOST_AGENT).unwrap();
        assert_eq!(host["value"], "opencode");
        assert!(env.iter().all(|e| e["name"] != ENV_LOG_PATH));
        bridge.revoke(&sid);
        assert!(injected_mcp_server_name(&sid).is_none());
    }

    /// Advisor (e): every spawn mints a new nonce and replaces the stored name for the same seat.
    #[test]
    fn server_definition_rotates_nonce_on_every_team_seat_spawn() {
        let sid = format!("nonce-rotate-{}", crate::db::new_id());
        let (bridge, listener) = AgentMessagingBridge::bind(None).unwrap();
        drop(listener);
        let first = bridge.server_definition(&sid, "codex", true, true).unwrap();
        let n1 = first["name"].as_str().unwrap().to_owned();
        assert!(is_team_seat_nonce(&n1));
        assert_eq!(injected_mcp_server_name(&sid).as_deref(), Some(n1.as_str()));
        let second = bridge.server_definition(&sid, "codex", true, true).unwrap();
        let n2 = second["name"].as_str().unwrap().to_owned();
        assert!(is_team_seat_nonce(&n2));
        assert_ne!(n1, n2, "second spawn must mint a different nonce");
        assert_eq!(
            injected_mcp_server_name(&sid).as_deref(),
            Some(n2.as_str()),
            "stored nonce must be replaced"
        );
        bridge.revoke(&sid);
    }

    #[test]
    fn tools_list_adds_queue_tools_when_not_steering() {
        let names = |can_steer| {
            tools_list_for(can_steer)["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        };
        assert!(names(false).iter().any(|n| n == TOOL_LIST_QUEUED));
        assert!(names(false).iter().any(|n| n == TOOL_ACCEPT_QUEUED));
        assert!(!names(true).iter().any(|n| n == TOOL_LIST_QUEUED));
        assert!(!names(true).iter().any(|n| n == TOOL_ACCEPT_QUEUED));
    }

    #[tokio::test]
    async fn team_tools_are_listed_only_for_team_members() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let bridge = tokio::spawn(async move {
            for (source_session_id, member) in [("outside", false), ("inside", true)] {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                BufReader::new(read).read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["action"], "team_member");
                assert_eq!(request["sourceSessionId"], source_session_id);
                write.write_all(json!({ "ok": member }).to_string().as_bytes()).await.unwrap();
                write.write_all(b"\n").await.unwrap();
            }
        });

        let nonmember = tools_list_with_team(&addr, "test-token", "outside", LIST_LIMIT).await.unwrap();
        let is_team_tool = |tool: &Value| {
            tool["name"].as_str().is_some_and(crate::teams::is_tool)
        };
        assert!(nonmember["tools"].as_array().unwrap().iter().all(|tool| !is_team_tool(tool)));

        let member = tools_list_with_team(&addr, "test-token", "inside", LIST_LIMIT).await.unwrap();
        let listed = member["tools"].as_array().unwrap().iter().filter(|tool| is_team_tool(tool)).count();
        assert_eq!(listed, crate::teams::tool_defs().len());
        bridge.await.unwrap();
    }

    #[test]
    fn an_unattended_run_cannot_message_but_goes_on() {
        let dir = crate::test_support::TestDir::new("pb", "am-run");
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let s = db.create_code_session("/tmp", None, "claude", "default").unwrap();
        let other = db.create_code_session("/tmp", None, "claude", "default").unwrap();
        crate::scheduler::test_open_run(&db, &s.id);
        for action in ["send", "send_file"] {
            let why = unattended_refusal(&db, action, &s.id).unwrap_or_else(|| panic!("{action} was allowed"));
            assert!(why.contains("unattended scheduled run"), "{why}");
        }
        for action in UNATTENDED_ACTIONS {
            assert!(unattended_refusal(&db, action, &s.id).is_none(), "{action}");
        }
        assert!(unattended_refusal(&db, "send", &other.id).is_none(), "an ordinary session is not affected");
        assert_eq!(crate::scheduler::test_run_reason(&db, &s.id).as_deref(), Some("blocked: messaging from an unattended run"));
        assert_eq!(crate::scheduler::test_run_state(&db, &s.id), "running");
    }

    /// Every action the bridge knows, and whether an unattended scheduled run may use it. A new action must be added
    /// here on purpose: until it is, this test fails, and at run time it is refused (the list is an allow list).
    const BRIDGE_ACTIONS: &[(&str, bool)] = &[
        ("list", true),
        ("list_models", true),
        ("send", false),
        ("create", false),
        ("rename", false),
        ("archive", false),
        ("unarchive", false),
        ("share", false),
        ("send_file", false),
        ("team_member", false),
        ("cancel_held", false),
        ("list_queued", false),
        ("accept_queued", false),
    ];

    #[test]
    fn every_bridge_action_is_classified_and_only_the_harmless_ones_reach_an_unattended_run() {
        // The actions handle_bridge matches, read from its source: a new arm fails here until it is classified.
        let src = include_str!("agent_messaging.rs");
        let start = src.find("match request.action.as_str() {").expect("the bridge match");
        let end = start + src[start..].find("other => Err(anyhow!(\"unknown bridge action").expect("the bridge match's last arm");
        let arms: Vec<&str> = src[start..end]
            .lines()
            .filter_map(|l| l.strip_prefix("            \""))
            .filter_map(|l| l.split('"').next())
            .collect();
        assert!(arms.len() >= BRIDGE_ACTIONS.len(), "{arms:?}");
        for arm in &arms {
            assert!(BRIDGE_ACTIONS.iter().any(|(a, _)| a == arm), "bridge action {arm:?} is not classified for unattended runs");
        }
        for (action, _) in BRIDGE_ACTIONS {
            assert!(arms.contains(action), "{action:?} is classified but the bridge no longer has it");
        }
        let allowed: Vec<&str> = BRIDGE_ACTIONS.iter().filter(|(_, ok)| *ok).map(|(a, _)| *a).collect();
        assert_eq!(allowed, UNATTENDED_ACTIONS, "the allow list and its classification must agree");

        let dir = crate::test_support::TestDir::new("pb", "am-allow");
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let run = db.create_code_session("/tmp", None, "claude", "default").unwrap();
        crate::scheduler::test_open_run(&db, &run.id);
        let ordinary = db.create_code_session("/tmp", None, "claude", "default").unwrap();
        // Every classified action, every team tool, and an action nobody has heard of.
        let mut every: Vec<&str> = BRIDGE_ACTIONS.iter().map(|(a, _)| *a).collect();
        every.extend(crate::teams::TOOLS_FOR_TESTS.iter().copied());
        every.push("an_action_added_later");
        for action in every {
            let allowed = UNATTENDED_ACTIONS.contains(&action);
            assert_eq!(unattended_refusal(&db, action, &run.id).is_none(), allowed, "{action} from a run");
            assert!(unattended_refusal(&db, action, &ordinary.id).is_none(), "{action} from an ordinary session");
        }
    }

    #[test]
    fn no_tool_reaches_scheduled_tasks() {
        for can_steer in [true, false] {
            let list = tools_list_for(can_steer);
            let names: Vec<_> = list["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect();
            assert!(names.iter().all(|n| !n.contains("schedul")), "{names:?}");
        }
    }

    #[test]
    fn tools_list_offers_create_agent_session_in_both_modes() {
        for can_steer in [true, false] {
            let list = tools_list_for(can_steer);
            let tool = list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == TOOL_CREATE)
                .expect("create tool listed");
            assert_eq!(tool["inputSchema"]["required"], json!(["cwd", "prompt"]));
            assert!(tool["description"].as_str().unwrap().contains("list_agent_models"));
            assert!(list["tools"].as_array().unwrap().iter().any(|t| t["name"] == TOOL_LIST_MODELS), "list_agent_models listed");
            for k in ["cwd", "prompt", "title", "agent", "model", "purpose"] {
                assert!(tool["inputSchema"]["properties"][k].is_object(), "{k}");
            }
        }
    }

    /// The tool names no session: it can only ever be the caller's own.
    #[test]
    fn tools_list_offers_rename_agent_session_with_a_title_only() {
        for can_steer in [true, false] {
            let list = tools_list_for(can_steer);
            let tool = list["tools"].as_array().unwrap().iter().find(|t| t["name"] == TOOL_RENAME).expect("rename tool listed");
            let schema = &tool["inputSchema"];
            assert_eq!(schema["required"], json!(["title"]));
            assert_eq!(schema["properties"].as_object().unwrap().keys().collect::<Vec<_>>(), ["title"]);
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    #[test]
    fn tools_list_offers_send_file_in_both_modes() {
        for can_steer in [true, false] {
            let list = tools_list_for(can_steer);
            let tool = list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == TOOL_SEND_FILE)
                .expect("send_file listed");
            assert_eq!(tool["inputSchema"]["required"], json!(["targetSessionId", "path"]));
            for k in ["targetSessionId", "path", "note"] {
                assert!(tool["inputSchema"]["properties"][k].is_object(), "{k}");
            }
        }
    }

    #[test]
    fn rate_limit_trips_after_max_sends() {
        for _ in 0..RATE_MAX {
            check_rate("rate-test-session").unwrap();
        }
        assert!(check_rate("rate-test-session").is_err());
        assert!(check_rate("other-session").is_ok());
    }

    #[test]
    fn rate_limit_error_says_how_long_to_wait() {
        for _ in 0..RATE_MAX {
            check_rate("rate-wait-session").unwrap();
        }
        let err = check_rate("rate-wait-session").unwrap_err();
        let limited = err.downcast_ref::<RateLimited>().expect("a RateLimited error");
        assert!((1..=RATE_WINDOW.as_secs()).contains(&limited.retry_after_secs), "{}", limited.retry_after_secs);
        let text = format!("{err:#}");
        assert!(text.starts_with("rate limit:"), "{text}");
        assert!(text.contains(&format!("Wait {} seconds", limited.retry_after_secs)), "{text}");

        for _ in 0..PAIR_MAX {
            check_pair_rate("wait-src", "wait-dst").unwrap();
        }
        let err = check_pair_rate("wait-src", "wait-dst").unwrap_err();
        let limited = err.downcast_ref::<RateLimited>().expect("a RateLimited error");
        assert!(limited.retry_after_secs > RATE_WINDOW.as_secs() && limited.retry_after_secs <= PAIR_WINDOW.as_secs());
    }

    #[test]
    fn wait_is_until_the_slot_that_frees_first_and_rounds_up() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let window = Duration::from_secs(600);
        // Sends 500s, 300s and 100s ago, budget of 2: the 300s-old one frees the slot (300s left).
        let at = |ago: u64| now - Duration::from_secs(ago);
        let recent = [at(500), at(300), at(100)];
        assert_eq!(wait_secs(&recent, 2, window, now), 300);
        // Budget of 3 and exactly full: the oldest frees it.
        assert_eq!(wait_secs(&recent, 3, window, now), 100);
        // A fraction of a second left rounds up to a whole second.
        let almost = [now - Duration::from_millis(599_500)];
        assert_eq!(wait_secs(&almost, 1, window, now), 1);
    }

    #[test]
    fn pair_rate_trips_after_max_to_same_target() {
        let src = "pair-src";
        let dst = "pair-dst";
        for _ in 0..PAIR_MAX {
            check_pair_rate(src, dst).unwrap();
        }
        assert!(check_pair_rate(src, dst).is_err());
        assert!(check_pair_rate(src, "other-dst").is_ok(), "other target still allowed");
        assert!(check_pair_rate(dst, src).is_ok(), "reply direction is a separate pair");
    }

    #[test]
    fn identical_deliveries_dedup_within_window() {
        let src = "dedup-src";
        let dst = "dedup-dst";
        assert!(take_duplicate(src, dst, "same body").is_none());
        remember_delivery(src, dst, "same body", "msg-1");
        assert_eq!(take_duplicate(src, dst, "same body").as_deref(), Some("msg-1"));
        assert_eq!(take_duplicate(src, dst, " same body ").as_deref(), Some("msg-1"));
        assert!(take_duplicate(src, dst, "different").is_none());
        assert!(take_duplicate(src, "other", "same body").is_none());
    }

    #[test]
    fn delivery_notes_discourage_resend_on_queued() {
        assert!(delivery_note("queued").contains("do not resend"));
        assert!(delivery_note("duplicate").contains("do not resend"));
        assert!(delivery_note("held").contains("do not resend") && delivery_note("held").contains(TOOL_CANCEL_HELD));
        assert!(delivery_note("sent").contains("accepted"));
    }

    #[test]
    fn tools_list_offers_share_artifact_in_both_modes() {
        for can_steer in [true, false] {
            let list = tools_list_for(can_steer);
            let tool = list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == TOOL_SHARE)
                .expect("share tool listed");
            assert_eq!(tool["inputSchema"]["required"], json!(["path"]));
            assert!(tool["inputSchema"]["properties"]["path"].is_object());
        }
    }

    #[test]
    fn share_result_carries_link_and_visibility_instruction() {
        let ok = json!({ "name": "report.html", "url": "http://host/share/node/token" });
        let text = share_tool_result(&ok);
        assert!(text.contains("[report.html](http://host/share/node/token)"), "{text}");
        assert!(text.contains("visible reply"), "{text}");
        assert!(text.contains("never silent"), "{text}");
        // The label is escaped so a filename with markdown punctuation can't break the link.
        let tricky = json!({ "name": "a[b].html", "url": "http://host/x" });
        assert!(share_tool_result(&tricky).contains("[a\\[b\\].html](http://host/x)"));
    }

    #[test]
    fn markdown_label_escapes_punctuation() {
        assert_eq!(markdown_label("a[b]c"), "a\\[b\\]c");
        assert_eq!(markdown_label("a\\b"), "a\\\\b");
        assert_eq!(markdown_label("a\nb"), "a b");
    }

    #[test]
    fn confined_share_path_stays_inside_cwd() {
        let dir = crate::test_support::short_dir("share-mcp");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        let file = dir.join("nested/report.html");
        std::fs::write(&file, b"hi").unwrap();
        let canonical = std::fs::canonicalize(&file).unwrap();

        // A relative path and an absolute path inside cwd both work.
        assert_eq!(confined_share_path(&dir, "nested/report.html").unwrap(), canonical);
        assert_eq!(confined_share_path(&dir, file.to_str().unwrap()).unwrap(), canonical);
        // `..` escape, an absolute path outside, a directory, a missing file, and cwd itself fail.
        assert!(confined_share_path(&dir, "../outside.html").is_err());
        assert!(confined_share_path(&dir, "/etc/hosts").is_err());
        assert!(confined_share_path(&dir, "nested").is_err());
        assert!(confined_share_path(&dir, "missing.html").is_err());
        assert!(confined_share_path(&dir, ".").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn confined_share_path_rejects_symlink_escape() {
        let dir = crate::test_support::short_dir("share-mcp-sym");
        let outside = crate::test_support::short_dir("share-mcp-outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.html");
        std::fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, dir.join("link.html")).unwrap();
        assert!(confined_share_path(&dir, "link.html").is_err(), "symlink escape refused");
        // A symlink pointing to a file INSIDE cwd is fine (canonical target is inside root).
        let inner = dir.join("inner.html");
        std::fs::write(&inner, b"ok").unwrap();
        std::os::unix::fs::symlink(&inner, dir.join("inner-link.html")).unwrap();
        assert_eq!(
            confined_share_path(&dir, "inner-link.html").unwrap(),
            std::fs::canonicalize(&inner).unwrap()
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn server_definition_includes_log_path_when_configured() {
        let dir = crate::test_support::TestDir::new("pb", "mcp-log");
        let log = dir.join("server.log");
        let (bridge, listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        let sid = format!("nonce-log-{}", crate::db::new_id());
        let def = bridge.server_definition(&sid, "claude", true, false).unwrap();
        drop(listener);
        let env = def["env"].as_array().unwrap();
        let lp = env.iter().find(|e| e["name"] == ENV_LOG_PATH).unwrap();
        assert_eq!(lp["value"].as_str().unwrap(), log.to_string_lossy().as_ref());
        // Token is required for auth - present but must never appear in child lifecycle log content.
        assert!(env.iter().any(|e| e["name"] == "PATCHBAY_MESSAGE_TOKEN"));
        bridge.revoke(&sid);
    }

    #[test]
    fn mcp_log_failure_does_not_panic_and_writes_no_secrets() {
        // (i) Open/write failure path must not panic/kill: point log path directly at a
        // read-only FILE or DIR so open/write is reached (not create_dir_all on parent).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let rodir = crate::test_support::TestDir::new("pb", "mcp-rof");
            let _ = std::fs::remove_dir_all(&rodir);
            std::fs::create_dir_all(&rodir).unwrap();
            let ro_file = rodir.join("readonly.log");
            std::fs::write(&ro_file, b"seed\n").unwrap();
            std::fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o400)).unwrap();
            mcp_log_event(Some(&ro_file), "start", &[("pid", "1".into())]); // open append fails: must not panic
            let _ = std::fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o600));
            let as_dir = rodir.join("logdir");
            std::fs::create_dir_all(&as_dir).unwrap();
            mcp_log_append(&as_dir, "ts=1 event=start"); // dir path: must not panic
            let _ = std::fs::remove_dir_all(&rodir);
        }

        // A path whose parent cannot be created as a normal file write target: best-effort.
        let dir = crate::test_support::TestDir::new("pb", "mcp-logdir");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("blocked"));
        let _ = std::fs::write(dir.join("blocked").join("log.txt"), b"x");
        let impossible = dir.join("blocked").join("log.txt").join("nope.log");
        mcp_log_event(Some(&impossible), "start", &[("pid", "1".into())]);
        mcp_log_event(None, "start", &[("pid", "1".into())]); // absent path: no-op

        // Successful write: verify content has diagnostics and no secrets. (h/h2) mode 0600 on unix.
        let ok_dir = crate::test_support::TestDir::new("pb", "mcp-log-ok");
        let ok_path = ok_dir.join("ok.log");
        let token = "SUPER_SECRET_TOKEN_VALUE";
        let body = "private message body";
        let fields = vec![
            ("pid", "123".to_owned()),
            ("ppid", "45".to_owned()),
            ("session", "sess-1".to_owned()),
            ("host_agent", "opencode".to_owned()),
            ("cause", "stdin_eof".to_owned()),
        ];
        mcp_log_event(Some(&ok_path), "exit", &fields);
        let content = std::fs::read_to_string(&ok_path).unwrap();
        assert!(content.contains("event=exit"), "{content}");
        assert!(content.contains("cause=stdin_eof"), "{content}");
        assert!(content.contains("pid=123"), "{content}");
        assert!(content.contains("ppid=45"), "{content}");
        assert!(content.contains("session=sess-1"), "{content}");
        assert!(content.contains("host_agent=opencode"), "{content}");
        assert!(!content.contains(token), "token leaked: {content}");
        assert!(!content.contains(body), "body leaked: {content}");
        assert!(!content.contains("PATCHBAY_MESSAGE_TOKEN"), "token env name value context must not imply secret: {content}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&ok_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "log file mode must be 0600, got {mode:o}");
        }
        let _ = std::fs::remove_file(&ok_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_log_is_size_capped() {
        let cap_dir = crate::test_support::TestDir::new("pb", "mcp-log-cap");
        let path = cap_dir.join("cap.log");
        let rotated = PathBuf::from(format!("{}.1", path.display()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&rotated);
        // Pre-fill beyond cap with identifiable old content.
        let old_marker = "OLD_START_LINE_SHOULD_ROTATE";
        let mut big = vec![b'x'; (MCP_LOG_MAX_BYTES as usize) + 64];
        // Embed marker near start.
        let m = old_marker.as_bytes();
        big[..m.len()].copy_from_slice(m);
        std::fs::write(&path, &big).unwrap();
        // Trigger append: should rotate-to-.1 then write the new line fresh.
        mcp_log_event(Some(&path), "start", &[("pid", "1".into()), ("cause", "new".into())]);
        let meta = std::fs::metadata(&path).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        // AND (not OR): active file is bounded AND old content is gone from active file.
        assert!(meta.len() <= MCP_LOG_MAX_BYTES, "log not capped (active too large): {}", meta.len());
        assert!(!content.contains(old_marker), "old content still in active file: {content}");
        assert!(content.contains("event=start"), "new line missing from active file: {content}");
        // .1 holds the old lines.
        let r1 = std::fs::read_to_string(&rotated).unwrap_or_default();
        assert!(r1.contains(old_marker), "rotated .1 missing old content: {r1}");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&rotated);
    }

    #[test]
    fn safe_cause_never_echoes_arbitrary_content() {
        let e = anyhow!("stdout_write_error");
        assert_eq!(safe_error_cause(&e), "stdout_write_error");
        let e = anyhow!("setup_env_missing:PATCHBAY_MESSAGE_ADDR");
        assert_eq!(safe_error_cause(&e), "setup_env_missing:PATCHBAY_MESSAGE_ADDR");
        // Unknown/internal errors collapse to a kind, not full payload.
        let e = anyhow!("weird {} {}", "SECRET=abc", "body=hello");
        let c = safe_error_cause(&e);
        assert!(!c.contains("SECRET"), "{c}");
        assert!(!c.contains("body=hello"), "{c}");
    }

    #[test]
    fn mcp_log_rotation_failure_does_not_panic_and_does_not_kill() {
        // Rotation/append failure is best-effort and must never kill the caller.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = crate::test_support::TestDir::new("pb", "mcp-ro");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("log.txt");
            std::fs::write(&path, vec![b'x'; (MCP_LOG_MAX_BYTES as usize) + 64]).unwrap();
            // Read-only directory: rename/create may fail. Must not panic.
            std::fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
            mcp_log_event(Some(&path), "start", &[("pid", "1".into())]);
            mcp_log_append(&path, "ts=1 event=exit cause=stdin_eof");
            // Restore for cleanup.
            let _ = std::fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&dir);
        }
        // Non-unix: best-effort no-panic path.
        #[cfg(not(unix))]
        {
            let impossible = std::path::Path::new("/\0/impossible-mcp-log");
            mcp_log_event(Some(impossible), "start", &[("pid", "1".into())]);
        }
    }

    #[test]
    fn mcp_process_fields_real_function_never_includes_token_env() {
        // Real mcp_process_fields() (not planted fields) must not surface token secrets.
        let token_val = "PLANTED_TOKEN_MUST_NOT_APPEAR_9f2a";
        // SAFETY: test-local env mutation; value checked immediately.
        unsafe { std::env::set_var("PATCHBAY_MESSAGE_TOKEN", token_val); }
        let fields = mcp_process_fields();
        let rendered = fields
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        unsafe { std::env::remove_var("PATCHBAY_MESSAGE_TOKEN"); }
        assert!(!rendered.contains(token_val), "token leaked from real mcp_process_fields: {rendered}");
        assert!(rendered.contains("pid="), "{rendered}");
        assert!(rendered.contains("ppid="), "{rendered}");
        assert!(fields.iter().any(|(k, _)| *k == "session"), "{rendered}");
        assert!(fields.iter().any(|(k, _)| *k == "host_agent"), "{rendered}");
    }

    #[test]
    fn mcp_log_atomic_append_no_interleaving() {
        // (e, a+b) N-writer stress with Barrier: each append must be one logical record.
        // (a) exact full-pattern match + multiset equality of all (t,i) in {0..T}x{0..I}
        // catches drops/dupes/merges/partial records. (b) Barrier for tighter contention.
        // White-box deterministic proof is `mcp_log_write_line_single_write_all` (c).
        use std::sync::{Arc, Barrier};
        let atomic_dir = crate::test_support::TestDir::new("pb", "mcp-atomic");
        let path = atomic_dir.join("atomic.log");
        let _ = std::fs::remove_file(&path);
        let n_threads = 20usize;
        let n_each = 25usize;
        let barrier = Arc::new(Barrier::new(n_threads));
        let mut handles = Vec::new();
        for t in 0..n_threads {
            let p = path.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..n_each {
                    mcp_log_append(&p, &format!("ts=1 event=test t={t} i={i}"));
                }
            }));
        }
        for h in handles { h.join().unwrap(); }
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), n_threads * n_each, "expected {} lines, got {} (interleaving/corruption?):\n{}", n_threads*n_each, lines.len(), content);
        let mut seen = std::collections::BTreeSet::new();
        for (idx, line) in lines.iter().enumerate() {
            let mut parts = line.split_whitespace();
            assert_eq!(parts.next(), Some("ts=1"), "malformed line {idx}: {line:?}");
            assert_eq!(parts.next(), Some("event=test"), "malformed line {idx}: {line:?}");
            let tpart = parts.next().unwrap_or("");
            let ipart = parts.next().unwrap_or("");
            assert_eq!(parts.next(), None, "extra content (partial/merged) line {idx}: {line:?}");
            let tval: usize = tpart.strip_prefix("t=").unwrap_or_else(|| panic!("bad t in line {idx}: {line:?}")).parse().unwrap();
            let ival: usize = ipart.strip_prefix("i=").unwrap_or_else(|| panic!("bad i in line {idx}: {line:?}")).parse().unwrap();
            assert!(tval < n_threads && ival < n_each, "out of range line {idx}: {line:?}");
            assert!(seen.insert((tval, ival)), "duplicate (t,i) line {idx}: {line:?}");
        }
        assert_eq!(seen.len(), n_threads * n_each, "missing (t,i) pairs: got {}", seen.len());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mcp_log_write_line_single_write_all() {
        // (e, c) Deterministic white-box: fixed path issues exactly one write_all of text+"\n".
        // A two-write mutant (text, then "\n") fails regardless of scheduling.
        struct CountWrites(Vec<u8>, usize);
        impl std::io::Write for CountWrites {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.1 += 1;
                self.0.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
                self.1 += 1;
                self.0.extend_from_slice(buf);
                Ok(())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut w = CountWrites(Vec::new(), 0);
        mcp_log_write_line(&mut w, "ts=1 event=test k=v").unwrap();
        assert_eq!(w.1, 1, "must issue exactly one write_all (two-write mutant would call twice)");
        assert_eq!(w.0, b"ts=1 event=test k=v\n", "payload must be line + newline");
    }

    #[test]
    fn mcp_log_write_failure_does_not_panic() {
        // (i, item 1) open-success / write-failure path: logging failure never kills the child.
        // Uses testable mcp_log_write_line(&mut impl Write) with a failing writer (cross-platform).
        // A write_all().unwrap() mutant panics (red, proven); correct path returns Err, no panic.
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::Other, "injected write failure"))
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut w = FailingWriter;
        let r = mcp_log_write_line(&mut w, "ts=1 event=exit cause=stdin_eof");
        assert!(r.is_err(), "write failure must surface as Err, not panic");
        // mcp_log_append swallows errors (best-effort) — must not panic.
        let bad = crate::test_support::TestDir::new("pb", "mcp-not-a-parent-file");
        let _ = std::fs::write(&bad, b"x");
        let impossible = bad.join("child").join("log.txt");
        mcp_log_append(&impossible, "ts=1 event=start"); // must not panic
        let _ = std::fs::remove_file(&bad);
    }

    /// A delivery line can never carry free text, whatever a caller passes: a value that is not an
    /// id collapses to `invalid` (and cannot start a second line).
    #[test]
    fn delivery_lines_carry_ids_never_free_text() {
        let dir = temp("delivery-text");
        let log = dir.join("logs").join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        bridge.log_message_delivery("m-1", "sess-src", "Quarterly plan\nevent=forged", "queued");
        let text = fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("event=msg_queued ") && text.contains("target=invalid"), "{text}");
        assert!(!text.contains("Quarterly") && !text.contains("forged"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// pb-20261121-01: a usage guard's stop is one line per cancelled session in the delivery log,
    /// with the account as a short hash (never the name or id) and the percent.
    #[test]
    fn a_guard_stop_is_logged_with_a_hashed_account() {
        let dir = temp("guard-stop");
        let log = dir.join("logs").join("agent-messaging-mcp.log");
        let (bridge, _listener) = AgentMessagingBridge::bind(Some(log.clone())).unwrap();
        bridge.log_guard_stop("claude", "someone@example.test:org-1", Some(99), "sess-1", true);
        bridge.log_guard_stop("cursor", "cursor", None, "sess-2", false);
        let text = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| l.contains("event=usage_guard_stop")).collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].contains("plan=claude") && lines[0].contains("percent=99") && lines[0].contains("session=sess-1") && lines[0].contains("card_open=true"), "{}", lines[0]);
        assert!(lines[1].contains("plan=cursor") && !lines[1].contains("percent=") && lines[1].contains("card_open=false"), "{}", lines[1]);
        assert!(!text.contains("someone") && !text.contains("example.test"), "the account name must not reach the log: {text}");
        let account = lines[0].split(' ').find_map(|f| f.strip_prefix("account=")).unwrap();
        assert_eq!(account.len(), 12, "a short hash: {account}");
        let _ = fs::remove_dir_all(&dir);
    }

}
