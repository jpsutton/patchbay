//! Local IPC with the process that owns a data folder: patchbayd, or the desktop app.
//!
//! Only one process may own a data folder (`instance.lock`, see `open_state`). The owner serves a
//! socket in the folder (a named pipe on Windows) with the same commands, channels and app events
//! the browser UI gets over its WebSocket (see web.rs). When patchbayd owns it, a desktop app
//! started afterwards attaches here and uses the daemon as its backend; local command-line tools
//! (`patchbayd mesh ...`) use it whichever of the two owns the folder. A second desktop app on a
//! folder the app already owns is refused (`AttachError::AppOwned`).
//!
//! A socket the desktop app owns accepts only `server::APP_SOCKET_COMMANDS` (what those command-line
//! tools send) and sends no app events; patchbayd's serves every command.
//!
//! Wire format: one JSON object per line. The handshake comes first:
//! 1. client: `{"hello": nonce_c}`
//! 2. server: `{"nonce": nonce_s, "proof": proof(token, "server", nonce_c)}`
//! 3. client, after checking the proof: `{"auth": proof(token, "client", nonce_s)}`
//! 4. server: `{"ready": true, "version": v, "owner": "daemon" | "app"}`, or `{"authError": message}`
//!    and it hangs up.
//!
//! `token` is the `ipc-token` file in the data folder: new on every daemon start and readable by
//! this user only. Both sides prove they know it without sending it, so a process that takes the
//! socket's name first (possible with named pipes) learns nothing and can't pose as the daemon.
//!
//! Then the frames of web.rs: `{"id", "cmd", "args"}` from the client, and `{"id", "ok"}`,
//! `{"id", "err"}`, `{"chan", "msg"}`, `{"chanEnd"}` and `{"event", "payload"}` from the server.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The token file in the data folder.
const TOKEN_FILE: &str = "ipc-token";
/// Longest handshake line either side accepts.
const HANDSHAKE_MAX: u64 = 4096;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// This build's version. The app attaches only to a daemon of the same version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The daemon's socket in `data_dir`.
#[cfg(unix)]
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join("patchbayd.sock")
}

/// The daemon's named pipe for `data_dir`. Pipe names are global, so the name comes from the
/// folder's path, canonical so that the app and the daemon agree however each one spells it.
#[cfg(windows)]
pub fn pipe_name(data_dir: &Path) -> String {
    let dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let key = dir.to_string_lossy().to_lowercase();
    format!(r"\\.\pipe\patchbay-{}", hex::encode(&Sha256::digest(key.as_bytes())[..12]))
}

/// What one side sends to show it knows `token`, for the other side's `nonce`.
fn proof(token: &str, role: &str, nonce: &str) -> String {
    let mut h = Sha256::new();
    for part in ["patchbay-ipc", role, token, nonce] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

fn nonce() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// Compare secrets in constant time.
pub(crate) fn token_matches(given: &str, want: &str) -> bool {
    given.len() == want.len() && given.bytes().zip(want.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Read one handshake line, refusing anything longer than `HANDSHAKE_MAX`.
async fn read_frame<R: AsyncBufRead + Unpin>(r: &mut R) -> Result<Value> {
    let mut line = String::new();
    if (&mut *r).take(HANDSHAKE_MAX).read_line(&mut line).await? == 0 {
        bail!("the connection closed");
    }
    if !line.ends_with('\n') {
        bail!("handshake line too long");
    }
    Ok(serde_json::from_str(line.trim_end())?)
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> Result<()> {
    w.write_all(format!("{v}\n").as_bytes()).await?;
    Ok(())
}

#[cfg(any(feature = "desktop", feature = "daemon", test))]
fn read_token(data_dir: &Path) -> Result<String> {
    let t = std::fs::read_to_string(data_dir.join(TOKEN_FILE))?;
    let t = t.trim();
    if t.is_empty() {
        bail!("{TOKEN_FILE} is empty");
    }
    Ok(t.to_owned())
}

/// The owner's side (patchbayd or the desktop app): the socket server and the command loop it
/// shares with web.rs (the desktop app's Browser access runs that loop too).
#[cfg(any(feature = "daemon", feature = "desktop"))]
pub mod server {
    use std::path::Path;
    use std::sync::Arc;

    use anyhow::{Context, Result};
    use futures::{Stream, StreamExt};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
    use tokio::sync::{broadcast, mpsc};

    use super::*;
    use crate::AppState;
    use crate::api::{self, ChanFactory, ChanSend};

    /// App events for every attached client, already serialized.
    pub type Events = broadcast::Sender<Arc<str>>;

    /// A `UiSink` that hands events to the attached clients.
    pub fn ui_sink(events: Events) -> crate::mesh::node::UiSink {
        Arc::new(move |name: &str, payload: Value| {
            // Scheduled tasks are local to the window that runs them: their events never go to
            // another client (a browser under Browser access, the phone, or a CLI on the socket).
            if name.starts_with("scheduled://") {
                return;
            }
            // No receivers just means no client is attached.
            let _ = events.send(json!({ "event": name, "payload": payload }).to_string().into());
        })
    }

    /// The frame a client gets once it is signed in. `owner` says which kind of process serves
    /// it: only the desktop app sets `DesktopHooks`.
    pub fn ready_frame(state: &AppState) -> Arc<str> {
        let owner = if state.desktop.get().is_some() { "app" } else { "daemon" };
        json!({ "ready": true, "version": VERSION, "owner": owner }).to_string().into()
    }

    /// The commands a desktop-owned socket accepts: what `patchbayd mesh` and `patchbay-sessions`
    /// send, and nothing else. Adding one is a reviewed change (a test pins the list). The
    /// daemon-owned socket serves every command.
    pub const APP_SOCKET_COMMANDS: &[&str] = &[
        "code_live",
        "list_code_sessions",
        "mesh_create",
        "mesh_join",
        "mesh_leave",
        "mesh_reject",
        "mesh_status",
        "update_code_session",
    ];

    /// The only fields `update_code_session` may carry over the app's socket.
    const UPDATE_FIELDS: &[&str] = &["id", "title", "pinned", "activity", "archived"];

    /// Why a frame is refused for `caller`, or `None` to run it (`api::call` adds its own refusals). The limits below are the desktop
    /// app's local socket's: the owner is decided from `state`, never from anything the client
    /// says (only the desktop sets `DesktopHooks`), and the caller kind from the transport.
    pub fn socket_refusal(state: &AppState, caller: api::Caller, cmd: &str, args: &Value) -> Option<String> {
        if caller != api::Caller::Socket || state.desktop.get().is_none() {
            return None;
        }
        if cmd == "mesh_approve" {
            return Some("Approve this device in the Patchbay app".to_owned());
        }
        if !APP_SOCKET_COMMANDS.contains(&cmd) {
            return Some(format!(
                "the Patchbay app's local socket accepts only: {}",
                APP_SOCKET_COMMANDS.join(", ")
            ));
        }
        // A session is renamed, pinned, tagged or archived from here; its model, permission mode,
        // agent and folder are changed in the app. Any other field is refused, not dropped.
        if cmd == "update_code_session"
            && let Some(extra) = args.as_object().and_then(|o| o.iter().find(|(k, _)| !UPDATE_FIELDS.contains(&k.as_str())))
        {
            return Some(format!("change {} in the app", extra.0));
        }
        None
    }

    /// The only commands aborted when a revoked browser's session ends: reads, which leave
    /// nothing half done. Every other command runs to completion, as it always has: stopping one
    /// halfway can leave state that lies (a half-made session move, a saved permission mode its
    /// sandbox never got). A command missing from this list just finishes. Nothing here may
    /// refresh an OAuth login (a single-use refresh token spent and its successor never saved).
    /// Adding a command is a reviewed change (a test pins the list).
    pub(crate) const CANCELLABLE: &[&str] = &[
        "code_history",
        "code_is_running",
        "get_code_transcript",
        "get_preferences",
        "get_setting",
        "list_code_sessions",
        "list_conversations",
        "list_mcp_servers",
        "list_messages",
        "list_models",
        "list_permission_rules",
        "list_project_files",
        "list_providers",
        "mesh_status",
        "search_messages",
    ];

    /// What a browser started that outlives its command (a queued agent turn, a spawned chat
    /// stream), so revoking the browser can stop it.
    #[derive(Clone, PartialEq)]
    enum Turn {
        /// One prompt on a code session.
        Code { session: String, prompt: String },
        /// `chan` is its event channel, which ends with the stream.
        Chat { conversation: String, chan: u64 },
        /// A terminal (a live shell); `chan` is its output channel, which ends when the shell does.
        Term { id: String, chan: u64 },
    }

    /// The (session, prompt id) of every code turn, and the id of every terminal, any browser
    /// connection of this process has logged and not yet seen end: such an id is one turn's,
    /// whichever connection sent it, else one connection's turn ending (or terminal replacing
    /// another) would drop another's from its log.
    static CLAIMED: std::sync::Mutex<std::collections::BTreeSet<(String, String)>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

    /// What `CLAIMED` holds for a turn: a code turn's (session, prompt id), or a terminal's id
    /// (no session id is empty, so the two cannot meet).
    fn claim_key(t: &Turn) -> Option<(String, String)> {
        match t {
            Turn::Code { session, prompt } => Some((session.clone(), prompt.clone())),
            Turn::Term { id, .. } => Some((String::new(), id.clone())),
            Turn::Chat { .. } => None,
        }
    }

    /// False when another log already holds this turn's prompt or terminal id.
    fn claim(t: &Turn) -> bool {
        claim_key(t).is_none_or(|k| CLAIMED.lock().unwrap().insert(k))
    }

    fn release(t: &Turn) {
        if let Some(k) = claim_key(t) {
            CLAIMED.lock().unwrap().remove(&k);
        }
    }

    #[derive(Default)]
    struct Log {
        revoked: bool,
        /// Turn commands still running: their turn is not in `turns` yet.
        inflight: usize,
        turns: Vec<Turn>,
        /// Per code session, the prompts in the turn now running (its `Sent` prompt and those
        /// steered into it): its `promptDone` ends exactly these.
        running: std::collections::HashMap<String, Vec<String>>,
    }

    /// The turns one browser session started and that are still going. Revoking it stops them,
    /// and any whose command lands after the revoke.
    impl Log {
        /// `Vec::retain` on the turns, releasing the code turns it drops.
        fn retain(&mut self, keep: impl Fn(&Turn) -> bool) {
            self.turns.retain(|t| keep(t) || { release(t); false });
        }
    }

    impl Drop for Log {
        fn drop(&mut self) {
            self.turns.iter().for_each(release);
        }
    }

    #[derive(Clone, Default)]
    pub struct TurnLog(Arc<Shared>);

    #[derive(Default)]
    struct Shared {
        log: std::sync::Mutex<Log>,
        /// Signalled whenever the log changes.
        changed: tokio::sync::Notify,
        /// The app events the browser is sent: the turns' ends are read from them, in order with
        /// `begin`, which first applies every event already queued.
        events: tokio::sync::Mutex<Option<broadcast::Receiver<Arc<str>>>>,
        wake: tokio::sync::Notify,
    }

    impl TurnLog {
        fn of(cmd: &str, args: &Value) -> Option<Turn> {
            let chan = |a: &Value| a["onEvent"].as_str()?.strip_prefix("__CHANNEL__:")?.parse().ok();
            let s = |k: &str| args[k].as_str().map(str::to_owned);
            match cmd {
                "code_prompt" | "code_send_now" => Some(Turn::Code { session: s("id")?, prompt: s("promptId").filter(|p| !p.is_empty())? }),
                "send_chat_message" | "regenerate_reply" => Some(Turn::Chat {
                    conversation: s("conversationId")?,
                    chan: chan(args)?,
                }),
                "send_gbot_message" => Some(Turn::Chat {
                    conversation: s("conversationId")?,
                    chan: chan(args)?,
                }),
                "term_open" => Some(Turn::Term { id: s("id")?, chan: chan(args)? }),
                _ => None,
            }
        }

        fn log(&self) -> std::sync::MutexGuard<'_, Log> {
            self.0.log.lock().unwrap()
        }

        /// Reads the app events from `rx`; `pump` must run for them to be applied while idle.
        pub fn attach(&self, rx: broadcast::Receiver<Arc<str>>) {
            *self.0.events.try_lock().expect("attached before use") = Some(rx);
        }

        /// Applies app events as they come, until the events end.
        pub async fn pump(&self) {
            loop {
                let mut g = self.0.events.lock().await;
                let Some(rx) = g.as_mut() else { return };
                tokio::select! {
                    _ = self.0.wake.notified() => {}
                    r = rx.recv() => match r {
                        Ok(e) => self.apply(&e),
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        }

        async fn drain(&self) {
            self.0.wake.notify_one();
            if let Some(rx) = self.0.events.lock().await.as_mut() {
                loop {
                    match rx.try_recv() {
                        Ok(e) => self.apply(&e),
                        Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
            }
        }

        /// A turn command is about to run. Its turn is logged now: it can be over before the
        /// command returns, and its ending removes it. Events that came before it are applied
        /// first, so an earlier turn's end never removes this one. True when this logged it; an
        /// error when another connection holds the turn's prompt id (checked and claimed in one
        /// step, so two connections cannot both pass), and the command must not run.
        async fn begin(&self, turn: &Turn) -> Result<bool, &'static str> {
            self.drain().await;
            let mut g = self.log();
            let add = !g.revoked && !g.turns.contains(turn);
            if add && !claim(turn) {
                return Err("that prompt or terminal id is already in use");
            }
            g.inflight += 1;
            if add {
                g.turns.push(turn.clone());
            }
            Ok(add)
        }

        /// The command returned: `ok` says it started its turn.
        async fn finish(&self, state: &AppState, turn: Turn, ok: bool, added: bool) {
            let revoked = {
                let mut g = self.log();
                g.inflight -= 1;
                if !ok && added {
                    g.retain(|t| *t != turn);
                }
                g.revoked
            };
            self.0.changed.notify_one();
            if revoked && ok {
                stop(state, turn).await;
            }
        }

        /// Why a browser's command must be refused: it reuses a channel a tracked stream or
        /// terminal still owns (the new channel's end would drop that one from the log), or a
        /// prompt id of a prompt still tracked (the first's end would drop both).
        fn refusal(&self, cmd: &str, args: &Value) -> Option<&'static str> {
            let g = self.log();
            let chan = args["onEvent"].as_str().and_then(|c| c.strip_prefix("__CHANNEL__:")?.parse::<u64>().ok());
            if chan.is_some_and(|n| g.turns.iter().any(|t| matches!(t, Turn::Chat { chan, .. } | Turn::Term { chan, .. } if *chan == n))) {
                return Some("that channel is already in use");
            }
            let t = Self::of(cmd, args).filter(|_| cmd == "code_prompt")?;
            let Turn::Code { session, prompt } = t else { return None };
            CLAIMED.lock().unwrap().contains(&(session, prompt)).then_some("that prompt id is already in use")
        }

        fn chat_ended(&self, n: u64) {
            self.log().retain(|t| !matches!(t, Turn::Chat { chan, .. } | Turn::Term { chan, .. } if *chan == n));
            self.0.changed.notify_one();
        }

        /// An app event frame: a session's turn over ends the prompts that were in it.
        fn apply(&self, frame: &str) {
            if !["promptDone", "userPrompt", "unqueued"].iter().any(|k| frame.contains(k)) {
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(frame) else { return };
            let (p, e) = (&v["payload"], &v["payload"]["event"]);
            let Some(session) = p["codeSessionId"].as_str() else { return };
            let mut g = self.log();
            match e["type"].as_str() {
                Some("userPrompt") => {
                    let Some(id) = e["promptId"].as_str() else { return };
                    match e["delivery"].as_str() {
                        Some("sent") => drop(g.running.insert(session.to_owned(), vec![id.to_owned()])),
                        Some("steered") => g.running.entry(session.to_owned()).or_default().push(id.to_owned()),
                        // Pulled back out of the running turn, to run in a later one.
                        Some("queued") => g.running.entry(session.to_owned()).or_default().retain(|r| r != id),
                        _ => {}
                    }
                    return;
                }
                Some("promptDone") => {
                    let done = g.running.remove(session).unwrap_or_default();
                    g.retain(|t| !matches!(t, Turn::Code { session: s, prompt } if s == session && done.contains(prompt)));
                }
                // Prompts that will never run (removed, or dropped when the turn stopped).
                Some("unqueued") => {
                    let ids: Vec<&str> = e["promptIds"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    g.retain(|t| !matches!(t, Turn::Code { session: s, prompt } if s == session && ids.contains(&prompt.as_str())));
                }
                _ => return,
            }
            drop(g);
            self.0.changed.notify_one();
        }

        /// Nothing the browser started is still going.
        pub async fn idle(&self) {
            loop {
                let n = self.0.changed.notified();
                tokio::pin!(n);
                n.as_mut().enable();
                {
                    let g = self.log();
                    if g.inflight == 0 && g.turns.is_empty() {
                        return;
                    }
                }
                n.await;
            }
        }

        pub fn is_idle(&self) -> bool {
            let g = self.log();
            g.inflight == 0 && g.turns.is_empty()
        }

        /// The browser is revoked: stop everything it started.
        pub async fn revoke(&self, state: &AppState) {
            let turns = {
                let mut g = self.log();
                g.revoked = true;
                std::mem::take(&mut g.turns)
            };
            // Their ids stay claimed until each is stopped, so no other connection can open
            // one under an id whose stale `term_close` would then close the new owner's.
            for t in turns {
                stop(state, t.clone()).await;
                release(&t);
            }
        }
    }

    async fn stop(state: &AppState, t: Turn) {
        match t {
            Turn::Code { session, .. } => {
                let none: ChanFactory = Arc::new(|_| None);
                let _ = api::call(state, api::Caller::Web, "code_cancel", json!({ "id": session }), &none).await;
            }
            Turn::Term { id, .. } => {
                let none: ChanFactory = Arc::new(|_| None);
                let _ = api::call(state, api::Caller::Web, "term_close", json!({ "id": id }), &none).await;
            }
            Turn::Chat { conversation, .. } => state.chat.cancel_or_defer(&conversation),
        }
    }

    #[cfg(all(test, unix))]
    mod turn_log_tests {
        use super::*;
        use crate::code::acp::AgentCmd;

        /// Revoking stops the turns a browser queued, and one whose command finishes after the
        /// revoke is stopped as it lands (pb-20261202-22). Turns it did not start are left alone.
        #[tokio::test]
        async fn revoking_stops_the_turns_the_browser_started() {
            let dir = crate::test_support::short_dir("ipc-turnlog");
            let state = crate::open_state(dir.to_path_buf(), ui_sink(tokio::sync::broadcast::channel(4).0)).unwrap();
            let new = |_: &str| state.db.create_code_session(&dir.to_string_lossy(), None, "patchbay", "default").unwrap().id;
            let (mine_id, other_id, late_id) = (new("mine"), new("other"), new("late"));
            let mut mine = state.code.attach_test_agent(&mine_id);
            let mut other = state.code.attach_test_agent(&other_id);
            let mut late = state.code.attach_test_agent(&late_id);
            let chat = Turn::Chat { conversation: "c".into(), chan: 7 };
            let code = |session: &str, prompt: &str| Turn::Code { session: session.into(), prompt: prompt.into() };
            assert!(TurnLog::of("code_prompt", &json!({ "id": "x", "promptId": "p" })) == Some(code("x", "p")));
            assert!(TurnLog::of("code_prompt", &json!({ "id": "x" })).is_none(), "a prompt without an id is not tracked");
            assert!(TurnLog::of("term_open", &json!({ "id": "t", "onEvent": "__CHANNEL__:9" })) == Some(Turn::Term { id: "t".into(), chan: 9 }));
            assert!(TurnLog::of("send_chat_message", &json!({ "conversationId": "c", "onEvent": "__CHANNEL__:7" })) == Some(chat.clone()));
            assert!(TurnLog::of("list_models", &json!({})).is_none());

            let done = |id: &str| json!({ "event": "code://event", "payload": { "codeSessionId": id, "event": { "type": "promptDone" } } }).to_string();
            let prompt = |id: &str, p: &str, delivery: &str| json!({ "event": "code://event", "payload": { "codeSessionId": id, "event": { "type": "userPrompt", "promptId": p, "delivery": delivery } } }).to_string();
            let (events, rx) = broadcast::channel::<Arc<str>>(16);
            let log = TurnLog::default();
            log.attach(rx);
            let (mine_t, late_t) = (code(&mine_id, "p1"), code(&late_id, "p1"));
            let mine_added = log.begin(&mine_t).await.unwrap();
            let late_added = log.begin(&late_t).await.unwrap();
            assert!(!log.is_idle(), "a running turn command keeps the log busy");
            log.finish(&state, mine_t.clone(), true, mine_added).await;
            assert!(mine.try_recv().is_err(), "a live browser's turn runs");
            // A failed command leaves a turn another command logged alone.
            let dup_added = log.begin(&mine_t).await.unwrap();
            assert!(!dup_added);
            log.finish(&state, mine_t.clone(), false, dup_added).await;
            // The session's turn ending drops it from the log: it is no one's to stop any more.
            events.send(prompt(&mine_id, "p1", "sent").into()).unwrap();
            events.send(done(&mine_id).into()).unwrap();
            log.drain().await;
            log.revoke(&state).await;
            assert!(mine.try_recv().is_err(), "a finished turn is left alone");
            assert!(other.try_recv().is_err());
            log.finish(&state, late_t, true, late_added).await;
            assert!(matches!(late.try_recv(), Ok(AgentCmd::Cancel)), "a turn that lands after the revoke is stopped");
            assert!(log.is_idle());

            // An earlier turn's end, still unread when the next prompt starts, does not remove it
            // (pb-20261202-26): the end is read as the turn it follows, not the newer prompt.
            let log = TurnLog::default();
            let (events, rx) = broadcast::channel::<Arc<str>>(16);
            log.attach(rx);
            let (first, second, third) = (code(&mine_id, "p1"), code(&mine_id, "p2"), code(&mine_id, "p3"));
            let added = log.begin(&first).await.unwrap();
            log.finish(&state, first.clone(), true, added).await;
            events.send(prompt(&mine_id, "p1", "sent").into()).unwrap();
            // p2 is queued behind p1 and p3 steered into it, then p1 ends.
            let added = log.begin(&second).await.unwrap();
            log.finish(&state, second.clone(), true, added).await;
            let added = log.begin(&third).await.unwrap();
            log.finish(&state, third, true, added).await;
            events.send(prompt(&mine_id, "p3", "steered").into()).unwrap();
            events.send(done(&mine_id).into()).unwrap();
            log.drain().await;
            assert!(!log.is_idle(), "the queued prompt outlives the turn that ended");
            log.revoke(&state).await;
            assert!(matches!(mine.try_recv(), Ok(AgentCmd::Cancel)), "the queued prompt is still stopped");
            // A prompt that is unqueued will never run, so it is no one's to stop.
            let log = TurnLog::default();
            let (events, rx) = broadcast::channel::<Arc<str>>(16);
            log.attach(rx);
            let added = log.begin(&second).await.unwrap();
            log.finish(&state, second.clone(), true, added).await;
            events.send(json!({ "payload": { "codeSessionId": mine_id, "event": { "type": "unqueued", "promptIds": ["p2"], "restore": false } } }).to_string().into()).unwrap();
            log.drain().await;
            assert!(log.is_idle());

            // Reusing a tracked channel or prompt id is refused, not allowed to unseat the first.
            let log = TurnLog::default();
            let added = log.begin(&chat).await.unwrap();
            log.finish(&state, chat.clone(), true, added).await;
            let reuse = json!({ "conversationId": "d", "onEvent": "__CHANNEL__:7" });
            assert!(log.refusal("send_chat_message", &reuse).is_some() && log.refusal("term_open", &reuse).is_some());
            assert!(log.refusal("send_chat_message", &json!({ "onEvent": "__CHANNEL__:8" })).is_none());
            let added = log.begin(&second).await.unwrap();
            log.finish(&state, second, true, added).await;
            let again = json!({ "id": mine_id, "promptId": "p2" });
            assert!(log.refusal("code_prompt", &again).is_some());
            assert!(log.refusal("code_send_now", &again).is_none(), "forcing a tracked prompt is not a new prompt");

            // Another connection cannot reuse a prompt id a connection still has in flight.
            let (a, b) = (TurnLog::default(), TurnLog::default());
            let theirs = code("other-session", "shared-id");
            let added = a.begin(&theirs).await.unwrap();
            a.finish(&state, theirs, true, added).await;
            let reuse = json!({ "id": "other-session", "promptId": "shared-id" });
            assert!(b.refusal("code_prompt", &reuse).is_some());
            assert!(b.begin(&code("other-session", "shared-id")).await.is_err(), "admission claims atomically");
            let term = Turn::Term { id: "shared-term".into(), chan: 3 };
            assert!(a.begin(&term).await.unwrap());
            assert!(b.begin(&Turn::Term { id: "shared-term".into(), chan: 4 }).await.is_err(), "a terminal id is one terminal's");
            drop(a);
            assert!(b.refusal("code_prompt", &reuse).is_none(), "the claim ends with its connection");

            // A terminal is logged as it opens, closed on revoke, and leaves the log with its channel.
            let term = Turn::Term { id: "t1".into(), chan: 9 };
            let log = TurnLog::default();
            let added = log.begin(&term).await.unwrap();
            log.finish(&state, term.clone(), true, added).await;
            assert!(!log.is_idle());
            log.chat_ended(9);
            assert!(log.is_idle());
            let opened = |id: &str| state.terminals.open(id, &dir.to_string_lossy(), None, 80, 24, Arc::new(|_| true)).unwrap();
            opened("t1");
            let added = log.begin(&term).await.unwrap();
            log.finish(&state, term, true, added).await;
            log.revoke(&state).await;
            assert!(state.terminals.write("t1", "x").is_err(), "revoking closes the browser's terminal");

            // A chat stream is logged as it starts and leaves the log with its channel.
            let log = TurnLog::default();
            let added = log.begin(&chat).await.unwrap();
            log.finish(&state, chat, true, added).await;
            assert!(!log.is_idle());
            log.chat_ended(7);
            assert!(log.is_idle());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn cancellable(cmd: &str) -> bool {
        // shortcut: no listed read can be made to hang in a test, so tests also treat
        // discover_models (a fetch they can stall) as one; production never aborts it.
        CANCELLABLE.contains(&cmd) || (cfg!(test) && cmd == "discover_models")
    }

    /// Sends `{"chanEnd": n}` when the last handle to channel `n` drops, after its last message,
    /// so the client can forget the channel.
    struct ChanEnd {
        n: u64,
        out: mpsc::UnboundedSender<Arc<str>>,
        turns: TurnLog,
    }

    impl Drop for ChanEnd {
        fn drop(&mut self) {
            self.turns.chat_ended(self.n);
            let _ = self.out.send(json!({ "chanEnd": self.n }).to_string().into());
        }
    }

    /// Serve one signed-in client until `incoming` ends: run each `{"id", "cmd", "args"}` frame
    /// through `api::call`, and queue the replies, channel messages and app events on `out`.
    /// `events` should be subscribed before the client is told it is ready, so it misses nothing.
    /// Returns the commands still running when `incoming` ended; dropping them (or this future,
    /// for a revoked browser) cancels them.
    pub async fn serve_session<S>(
        state: AppState,
        caller: api::Caller,
        mut events: broadcast::Receiver<Arc<str>>,
        mut incoming: S,
        out: mpsc::UnboundedSender<Arc<str>>,
        turns: TurnLog,
    ) -> tokio::task::JoinSet<()>
    where
        S: Stream<Item = String> + Unpin,
    {
        // The desktop's socket carries commands only: live agent output, tool output and permission
        // requests are the app's own, so its socket clients are sent no app events. A browser
        // paired under Browser access is the full UI and gets them.
        let app_owned = caller == api::Caller::Socket && state.desktop.get().is_some();
        let ev_out = out.clone();
        // A JoinSet so it is aborted when this future is dropped (a revoked browser), not only on return.
        let mut forward = tokio::task::JoinSet::new();
        if !app_owned {
            forward.spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(e) => {
                            if ev_out.send(e).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("a client fell behind; dropped {n} events");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        let chans: ChanFactory = {
            let (out, turns) = (out.clone(), turns.clone());
            Arc::new(move |id: &str| {
                let n: u64 = id.strip_prefix("__CHANNEL__:")?.parse().ok()?;
                let end = ChanEnd { n, out: out.clone(), turns: turns.clone() };
                Some(Arc::new(move |msg: Value| {
                    end.out.send(json!({ "chan": end.n, "msg": msg }).to_string().into()).is_ok()
                }) as ChanSend)
            })
        };

        // Owns the running commands: dropping it aborts them (web.rs does, when a device is removed
        // or Browser access is switched off, so a revoked caller's work stops).
        let mut running = tokio::task::JoinSet::new();
        while let Some(text) = incoming.next().await {
            while running.try_join_next().is_some() {}
            let Ok(mut req) = serde_json::from_str::<Value>(&text) else { continue };
            let id = req["id"].clone();
            let cmd = req["cmd"].as_str().unwrap_or_default().to_owned();
            let mut args = req["args"].take();
            if let Some(why) = socket_refusal(&state, caller, &cmd, &args) {
                let _ = out.send(json!({ "id": id, "err": why }).to_string().into());
                continue;
            }
            let detach = !cancellable(&cmd);
            let (state, chans, out, turns) = (state.clone(), chans.clone(), out.clone(), turns.clone());
            // The turn log names a prompt by its id: give one to a browser prompt that has none.
            if caller == api::Caller::Web && cmd == "code_prompt" && args["promptId"].as_str().is_none_or(str::is_empty) {
                args["promptId"] = crate::db::new_id().into();
            }
            if caller == api::Caller::Web && let Some(why) = turns.refusal(&cmd, &args) {
                let _ = out.send(json!({ "id": id, "err": why }).to_string().into());
                continue;
            }
            let started = (caller == api::Caller::Web).then(|| TurnLog::of(&cmd, &args)).flatten();
            let started = match started {
                Some(t) => {
                    match turns.begin(&t).await {
                        Ok(added) => Some((t, added)),
                        Err(why) => {
                            let _ = out.send(json!({ "id": id, "err": why }).to_string().into());
                            continue;
                        }
                    }
                }
                None => None,
            };
            let work = async move {
                let reply = match api::call(&state, caller, &cmd, args, &chans).await {
                    Ok(v) => {
                        if let Some((t, added)) = started {
                            turns.finish(&state, t, true, added).await;
                        }
                        json!({ "id": id, "ok": v })
                    }
                    Err(e) => {
                        if let Some((t, added)) = started {
                            turns.finish(&state, t, false, added).await;
                        }
                        json!({ "id": id, "err": e.0 })
                    }
                };
                let _ = out.send(reply.to_string().into());
            };
            if detach {
                tokio::spawn(work);
            } else {
                running.spawn(work);
            }
        }
        drop(forward);
        running
    }

    /// The security descriptor the Windows pipe is created with: the user running this process and
    /// SYSTEM, full control, and no one else (no Everyone, no Anonymous, no other users, and not
    /// "whoever owns the object": an elevated process's default owner is the Administrators group).
    #[cfg(windows)]
    pub(crate) mod owner_only {
        use std::ffi::c_void;
        use std::io;

        use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::{GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        /// This process's user as an SID string (`S-1-5-21-...`).
        pub fn current_user_sid() -> io::Result<String> {
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: `token` is a valid out-pointer; the handle is closed below.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let sid = (|| {
                let mut needed = 0u32;
                // SAFETY: a size query (null buffer, zero length); `needed` is a valid out-pointer.
                unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
                if needed == 0 {
                    return Err(io::Error::last_os_error());
                }
                // 8-byte aligned, as TOKEN_USER needs.
                let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
                // SAFETY: `buf` holds `needed` bytes; `token` is open.
                if unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), needed, &mut needed) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the buffer now holds a TOKEN_USER whose SID points into the same buffer.
                let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
                let mut text: *mut u16 = std::ptr::null_mut();
                // SAFETY: the SID is valid for the call; `text` receives a LocalAlloc'd NUL-terminated string.
                if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `text` is NUL-terminated, read to the NUL, freed once.
                Ok(unsafe {
                    let mut n = 0;
                    while *text.add(n) != 0 {
                        n += 1;
                    }
                    let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
                    LocalFree(text.cast());
                    s
                })
            })();
            // SAFETY: `token` was opened above and is closed once.
            unsafe { CloseHandle(token) };
            sid
        }

        /// The descriptor, kept alive for as long as pipe instances are made from it.
        pub struct Descriptor {
            attrs: SECURITY_ATTRIBUTES,
        }

        // The descriptor is never changed after `new`, and the OS only reads it during a create call.
        unsafe impl Send for Descriptor {}
        unsafe impl Sync for Descriptor {}

        impl Descriptor {
            pub fn new() -> io::Result<Self> {
                // The user owns the pipe (an elevated process would otherwise own it as the Administrators
                // group, and an owner can always rewrite the DACL); `D:P` a protected DACL (nothing
                // inherited) with full control for the user and for SYSTEM.
                let me = current_user_sid()?;
                let sddl: Vec<u16> = format!("O:{me}D:P(A;;GA;;;{me})(A;;GA;;;SY)").encode_utf16().chain(Some(0)).collect();
                let mut sd: *mut c_void = std::ptr::null_mut();
                // SAFETY: `sddl` is NUL-terminated and outlives the call; `sd` receives a LocalAlloc'd
                // descriptor that `Drop` frees.
                let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) };
                if ok == 0 || sd.is_null() {
                    let err = if ok == 0 { io::Error::last_os_error() } else { io::Error::other("empty security descriptor") };
                    if !sd.is_null() {
                        // SAFETY: allocated by the call above, not stored anywhere.
                        unsafe { LocalFree(sd) };
                    }
                    return Err(err);
                }
                let attrs = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd,
                    bInheritHandle: 0,
                };
                Ok(Descriptor { attrs })
            }

            /// Create one pipe instance with this descriptor.
            pub fn create(&self, options: &ServerOptions, name: &str) -> io::Result<NamedPipeServer> {
                // SAFETY: `attrs` points at a valid SECURITY_ATTRIBUTES whose descriptor lives as long
                // as `self`; the call copies what it needs and keeps no pointer.
                unsafe { options.create_with_security_attributes_raw(name, &self.attrs as *const SECURITY_ATTRIBUTES as *mut c_void) }
            }
        }

        impl Drop for Descriptor {
            fn drop(&mut self) {
                // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW (LocalAlloc), freed once.
                unsafe { LocalFree(self.attrs.lpSecurityDescriptor) };
            }
        }
    }

    /// Write a new token and start serving the socket for `data_dir`. Call it with the folder's
    /// lock held (after `open_state`): the lock makes any socket already there a stale one.
    /// On failure no token is left in the folder, a stale one included.
    pub fn start(state: AppState, events: Events, data_dir: &Path) -> Result<()> {
        // A stale token goes first: a client that connects before the new one is written finds
        // none (and retries) rather than an old one.
        match std::fs::remove_file(data_dir.join(TOKEN_FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("removing the previous IPC token");
            }
            _ => {}
        }
        let r = listen(state, events, data_dir);
        if r.is_err() {
            let _ = std::fs::remove_file(data_dir.join(TOKEN_FILE));
        }
        r
    }

    // The socket or pipe is made before the token is written: if the name is taken (on Windows,
    // another local user can create the pipe first), there is no fresh token for its holder to use.
    fn listen(state: AppState, events: Events, data_dir: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = socket_path(data_dir);
            let _ = std::fs::remove_file(&path);
            let listener =
                tokio::net::UnixListener::bind(&path).with_context(|| format!("listening on {}", path.display()))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            let token: Arc<str> = write_token(data_dir)?.into();
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            tokio::spawn(handle(state.clone(), events.clone(), token.clone(), stream));
                        }
                        Err(e) => {
                            tracing::warn!("local socket: {e}");
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                    }
                }
            });
        }

        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let name = pipe_name(data_dir);
            // Every instance carries the owner-only descriptor, not Windows' default DACL (which lets
            // Everyone and Anonymous read the pipe); if it can't be built there is no pipe.
            let sd = owner_only::Descriptor::new().context("building the pipe's security descriptor")?;
            // `first_pipe_instance` fails if another process already holds the name.
            let first = sd
                .create(ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true), &name)
                .with_context(|| format!("creating pipe {name}"))?;
            let token: Arc<str> = write_token(data_dir)?.into();
            tokio::spawn(async move {
                let mut server = first;
                loop {
                    let connected = server.connect().await;
                    // A new instance before handing this one over, so the next client finds one.
                    let next = loop {
                        match sd.create(ServerOptions::new().reject_remote_clients(true), &name) {
                            Ok(n) => break n,
                            Err(e) => {
                                tracing::warn!("pipe {name}: {e}; trying again");
                                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            }
                        }
                    };
                    let this = std::mem::replace(&mut server, next);
                    match connected {
                        Ok(()) => {
                            tokio::spawn(handle(state.clone(), events.clone(), token.clone(), this));
                        }
                        Err(e) => tracing::warn!("pipe {name}: {e}"),
                    }
                }
            });
        }

        Ok(())
    }

    /// Remove the socket and token at shutdown.
    pub fn cleanup(data_dir: &Path) {
        #[cfg(unix)]
        let _ = std::fs::remove_file(socket_path(data_dir));
        let _ = std::fs::remove_file(data_dir.join(TOKEN_FILE));
    }

    fn write_token(data_dir: &Path) -> Result<String> {
        let token = hex::encode(rand::random::<[u8; 32]>());
        let path = data_dir.join(TOKEN_FILE);
        // A new file (so 0600 applies, not a leftover's mode) renamed into place: a client never
        // reads a partial token. `create_new` is `O_EXCL`, which never opens a symlink, and the
        // rename replaces one at `path` instead of writing through it (pb-20261201-04 F2).
        let tmp = data_dir.join(format!("{TOKEN_FILE}.tmp"));
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let written = opts
            .open(&tmp)
            .and_then(|mut f| std::io::Write::write_all(&mut f, token.as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        Ok(token)
    }

    async fn handshake<R, W>(r: &mut R, w: &mut W, token: &str) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let m = read_frame(r).await?;
        let theirs = m["hello"].as_str().filter(|n| n.len() <= 128).context("expected hello")?.to_owned();
        let mine = nonce();
        write_frame(w, &json!({ "nonce": mine, "proof": proof(token, "server", &theirs) })).await?;
        let m = read_frame(r).await?;
        if !m["auth"].as_str().is_some_and(|a| token_matches(a, &proof(token, "client", &mine))) {
            anyhow::bail!("wrong token");
        }
        Ok(())
    }

    async fn handle<T>(state: AppState, events: Events, token: Arc<str>, io: T)
    where
        T: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (r, mut w) = tokio::io::split(io);
        let mut r = BufReader::new(r);
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(&mut r, &mut w, &token)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = write_frame(&mut w, &json!({ "authError": e.to_string() })).await;
                return;
            }
            Err(_) => return,
        }

        let rx_events = events.subscribe();
        let (tx, mut rx) = mpsc::unbounded_channel::<Arc<str>>();
        let _ = tx.send(ready_frame(&state));
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if w.write_all(format!("{m}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let lines = futures::stream::unfold(r.lines(), |mut l| async move {
            l.next_line().await.ok().flatten().map(|s| (s, l))
        });
        // A local tool that hangs up leaves its commands to finish.
        serve_session(state, api::Caller::Socket, rx_events, std::pin::pin!(lines), tx, TurnLog::default()).await.detach_all();
        writer.abort();
    }
}

/// The desktop app's side: a connection to the daemon that runs commands on it. `patchbayd`
/// itself uses it for its command line (`patchbayd mesh ...`).
#[cfg(any(feature = "desktop", feature = "daemon", test))]
pub mod client {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::api::{ChanFactory, ChanSend};

    /// What `Conn::call` answers once the connection is gone.
    pub const LOST: &str = "lost the connection to patchbayd";

    /// Command arguments that are frontend channels (`api::Chan`).
    const CHANNEL_ARGS: &[&str] = &["onEvent"];

    /// Receives the daemon's app events: name and payload.
    pub type EventSink = Arc<dyn Fn(&str, Value) + Send + Sync>;

    #[derive(Debug, thiserror::Error)]
    pub enum AttachError {
        /// No daemon listens on the folder (or none yet).
        #[error("no patchbayd answers on this data folder: {0}")]
        Unreachable(std::io::Error),
        #[error(
            "patchbayd {daemon} is running on this data folder, and this app is {app}. Install the same \
             version of both, or stop patchbayd to use the app on its own."
        )]
        Version { daemon: String, app: String },
        /// Another desktop app owns the folder. Only `patchbayd` may be attached to by an app. A
        /// client-side guard against opening two windows' worth of state, not an access control: the
        /// server never refuses an app, and a client that holds the token needs nothing more from it.
        #[error("Patchbay is already open on this data folder. Use that window (it may be in the tray or menu bar), or quit it first.")]
        AppOwned,
        #[error("{0:#}")]
        Other(anyhow::Error),
    }

    type Reply = Result<Value, String>;

    /// One signed-in connection to the daemon.
    pub struct Conn {
        out: mpsc::UnboundedSender<String>,
        pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
        /// Channels passed to the daemon, by the number it knows them by.
        chans: Mutex<HashMap<u64, ChanSend>>,
        next: AtomicU64,
        closed: AtomicBool,
    }

    impl Conn {
        /// Connect to the owner of `data_dir` and sign in. `on_event` gets its app events, and
        /// `on_close` runs once when the connection ends. Must run inside the async runtime.
        /// Without `accept_app`, a folder owned by the desktop app (not patchbayd) is refused.
        pub async fn open(
            data_dir: &Path,
            accept_app: bool,
            on_event: EventSink,
            on_close: impl FnOnce() + Send + 'static,
        ) -> Result<Arc<Conn>, AttachError> {
            #[cfg(unix)]
            let io = tokio::net::UnixStream::connect(socket_path(data_dir)).await.map_err(AttachError::Unreachable)?;
            #[cfg(windows)]
            // Identification only: whoever holds the pipe can learn who connected, never act as them.
            // Also tokio's default (named_pipe.rs `ClientOptions::new`, tokio 1.52), pinned here so a
            // dependency change can't widen it.
            let io = tokio::net::windows::named_pipe::ClientOptions::new()
                .security_qos_flags(windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION)
                .open(pipe_name(data_dir))
                .map_err(AttachError::Unreachable)?;

            // The server makes its socket before its token: none yet means not ready, like no socket.
            let token = read_token(data_dir).map_err(|e| match e.downcast::<std::io::Error>() {
                Ok(e) if e.kind() == std::io::ErrorKind::NotFound => AttachError::Unreachable(e),
                Ok(e) => AttachError::Other(e.into()),
                Err(e) => AttachError::Other(e),
            })?;
            let (r, mut w) = tokio::io::split(io);
            let mut r = BufReader::new(r);
            let (version, owner) = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(&mut r, &mut w, &token))
                .await
                .map_err(|_| AttachError::Other(anyhow::anyhow!("patchbayd didn't answer")))?
                .map_err(AttachError::Other)?;
            // Before the version: a second app is refused as such, whatever version the first runs.
            // A courtesy to the user, not a security boundary: the server answers any client that proves the
            // token, and the refusal is this client's own check of what the server says it is (pb-20261201-04 F4).
            if owner == "app" && !accept_app {
                return Err(AttachError::AppOwned);
            }
            if version != VERSION {
                return Err(AttachError::Version { daemon: version, app: VERSION.to_owned() });
            }

            let (out, mut rx) = mpsc::unbounded_channel::<String>();
            tokio::spawn(async move {
                while let Some(m) = rx.recv().await {
                    if w.write_all(format!("{m}\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
            });

            let conn = Arc::new(Conn {
                out,
                pending: Mutex::default(),
                chans: Mutex::default(),
                next: AtomicU64::new(1),
                closed: AtomicBool::new(false),
            });
            let reader = conn.clone();
            tokio::spawn(async move {
                let mut lines = r.lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(m) = serde_json::from_str::<Value>(&line) {
                        reader.receive(m, &on_event);
                    }
                }
                reader.closed.store(true, Ordering::SeqCst);
                for (_, tx) in reader.pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
                    let _ = tx.send(Err(LOST.to_owned()));
                }
                reader.chans.lock().unwrap_or_else(|e| e.into_inner()).clear();
                on_close();
            });
            Ok(conn)
        }

        fn receive(&self, mut m: Value, on_event: &EventSink) {
            if let Some(id) = m.get("id").and_then(Value::as_u64) {
                let tx = self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                if let Some(tx) = tx {
                    let reply = match m.get_mut("err").map(Value::take) {
                        Some(Value::String(e)) => Err(e),
                        Some(e) => Err(e.to_string()),
                        None => Ok(m.get_mut("ok").map(Value::take).unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(reply);
                }
            } else if let Some(n) = m.get("chan").and_then(Value::as_u64) {
                let send = self.chans.lock().unwrap_or_else(|e| e.into_inner()).get(&n).cloned();
                if let Some(send) = send
                    && !send(m.get_mut("msg").map(Value::take).unwrap_or(Value::Null))
                {
                    self.chans.lock().unwrap_or_else(|e| e.into_inner()).remove(&n);
                }
            } else if let Some(n) = m.get("chanEnd").and_then(Value::as_u64) {
                // The daemon dropped the channel: no more messages will come for it.
                self.chans.lock().unwrap_or_else(|e| e.into_inner()).remove(&n);
            } else if let Some(name) = m.get("event").and_then(Value::as_str).map(str::to_owned) {
                on_event(&name, m.get_mut("payload").map(Value::take).unwrap_or(Value::Null));
            }
        }

        /// Channels the daemon may still send on.
        #[cfg(test)]
        pub(super) fn open_channels(&self) -> usize {
            self.chans.lock().unwrap().len()
        }

        /// Run `cmd` on the daemon. Channel arguments are opened through `chans`, as `api::call`
        /// would, and the daemon's messages for them are passed on.
        pub async fn call(&self, cmd: &str, mut args: Value, chans: &ChanFactory) -> Result<Value, String> {
            // pb-20261111-22(b): an attached window never reads or clears the daemon's turn
            // flags — the resume picker belongs to whoever owns the AppState (the daemon
            // itself, or a standalone app after the daemon is gone). Answer "nothing to
            // offer" without asking: an attached relaunch shows no picker and changes no flag.
            if matches!(cmd, "resume_candidates" | "resume_apply") {
                return Ok(Value::Array(Vec::new()));
            }
            for key in CHANNEL_ARGS {
                let Some(id) = args.get(*key).and_then(Value::as_str).map(str::to_owned) else { continue };
                let send = chans(&id).ok_or_else(|| format!("invalid argument {key}: invalid channel"))?;
                let n = self.next.fetch_add(1, Ordering::Relaxed);
                self.chans.lock().unwrap_or_else(|e| e.into_inner()).insert(n, send);
                args[*key] = Value::String(format!("__CHANNEL__:{n}"));
            }
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
            // The reader drains `pending` after setting `closed`: a call that lands after that
            // must not wait for a reply that never comes.
            if self.closed.load(Ordering::SeqCst)
                || self.out.send(json!({ "id": id, "cmd": cmd, "args": args }).to_string()).is_err()
            {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                return Err(LOST.to_owned());
            }
            rx.await.unwrap_or_else(|_| Err(LOST.to_owned()))
        }
    }

    /// Sign in; returns the owner's version and kind (`daemon` when it doesn't say).
    async fn handshake<R, W>(r: &mut R, w: &mut W, token: &str) -> anyhow::Result<(String, String)>
    where
        R: tokio::io::AsyncBufRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mine = nonce();
        write_frame(w, &json!({ "hello": mine })).await?;
        let m = read_frame(r).await?;
        let (Some(theirs), Some(p)) = (m["nonce"].as_str(), m["proof"].as_str()) else {
            anyhow::bail!("patchbayd sent no proof");
        };
        if theirs.len() > 128 || !token_matches(p, &proof(token, "server", &mine)) {
            anyhow::bail!("the process on the socket isn't this data folder's patchbayd");
        }
        write_frame(w, &json!({ "auth": proof(token, "client", theirs) })).await?;
        let m = read_frame(r).await?;
        if m["ready"] != true {
            anyhow::bail!("patchbayd refused the app: {}", m["authError"].as_str().unwrap_or("no reason given"));
        }
        Ok((
            m["version"].as_str().unwrap_or_default().to_owned(),
            m["owner"].as_str().unwrap_or("daemon").to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn token_comparison() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abd", "abc"));
        assert!(!token_matches("ab", "abc"));
    }

    #[test]
    fn proofs_differ_by_role_token_and_nonce() {
        let p = proof("t", "server", "n");
        assert_eq!(p, proof("t", "server", "n"));
        assert_ne!(p, proof("t", "client", "n"));
        assert_ne!(p, proof("u", "server", "n"));
        assert_ne!(p, proof("t", "server", "m"));
    }

    /// Shared setup for the attached-window tests: a daemon-owned state on a temp folder with
    /// its socket server up, and the app's client attached to it — the same split
    /// `start_backend` makes (lock -> standalone AppState, else DaemonLink::attach).
    #[cfg(feature = "daemon")]
    async fn attached_setup(tag: &str) -> (crate::test_support::TestDir, crate::AppState, server::Events, std::sync::Arc<client::Conn>) {
        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir(tag);
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        server::start(state.clone(), events.clone(), &dir).unwrap();
        let on_event: client::EventSink = std::sync::Arc::new(|_, _| {});
        // As DaemonLink opens it: a daemon owner is accepted without `accept_app`.
        let conn = client::Conn::open(&dir, false, on_event, || {}).await.unwrap();
        (dir, state, events, conn)
    }

    /// pb-20261111-22(a): an attached window's quit leaves the daemon's turns running —
    /// dropping the client (all an attached quit is) changes nothing on the daemon side.
    #[cfg(feature = "daemon")]
    #[tokio::test]
    async fn attached_quit_leaves_the_daemons_turns_running() {
        let (_dir, state, _events, conn) = attached_setup("attach-quit").await;
        let id = state
            .db
            .create_code_session("/w/quit", None, "patchbay", "default")
            .unwrap()
            .id;
        // A real running turn: the agent must launch (provider + model first, as ever).
        let prov = crate::db::Provider {
            id: "mock".into(),
            name: "Mock LLM".into(),
            kind: crate::db::ProviderKind::OpenaiChat,
            base_url: "http://127.0.0.1:8765/v1".into(),
            has_key: true,
            auth_mode: Default::default(),
            claude_config_dir: None,
            grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        state.db.upsert_provider(&prov, Some("mock-key")).unwrap();
        state
            .db
            .upsert_model(&crate::db::Model {
                params_error: None,
                id: "test-model".into(),
                provider_id: "mock".into(),
                model_id: "test-model".into(),
                display_name: "Test Model".into(),
                vision: false,
                context_window: None,
                params: crate::db::ModelParams::default(),
            })
            .unwrap();
        crate::code_start_local(&state, id.clone()).await.unwrap();
        state.code.set_busy(&id, true);
        state.db.set_code_session_active_turn(&id, Some(1)).unwrap();
        drop(conn); // the attached app quits: no shutdown runs over here
        assert!(state.code.is_busy(&id), "the daemon's turn is still running after the app quit");
        assert_eq!(
            state.db.code_session_active_turn(&id).unwrap(),
            Some(1),
            "the daemon's flags are untouched by an attached quit"
        );
    }

    /// pb-20261111-22(b): the attached window never reads or clears the daemon's flags — an
    /// attached relaunch is offered nothing and applies nothing (no picker misfire).
    #[cfg(feature = "daemon")]
    #[tokio::test]
    async fn attached_window_never_reads_or_clears_the_daemons_flags() {
        let (_dir, state, _events, conn) = attached_setup("attach-picker").await;
        let id = state
            .db
            .create_code_session("/w/pick", None, "grok", "default")
            .unwrap()
            .id;
        state.db.set_code_session_active_turn(&id, Some(2)).unwrap();
        let no_chans: crate::api::ChanFactory = std::sync::Arc::new(|_| None);
        let candidates = conn.call("resume_candidates", json!({}), &no_chans).await.unwrap();
        assert_eq!(candidates, json!([]), "the attached window is offered nothing");
        let applied = conn
            .call("resume_apply", json!({ "checked": [id.clone()] }), &no_chans)
            .await
            .unwrap();
        assert_eq!(applied, json!([]), "the attached window applies nothing");
        assert_eq!(
            state.db.code_session_active_turn(&id).unwrap(),
            Some(2),
            "the flag is unchanged"
        );
    }

    /// What the pipe's access list says, read back from a connected client's handle as SDDL.
    #[cfg(all(windows, feature = "daemon"))]
    fn pipe_dacl(client: &tokio::net::windows::named_pipe::NamedPipeClient) -> String {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
        };
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};

        let mut sd = std::ptr::null_mut();
        // SAFETY: the handle is the client's own, open for the call; the out-pointers are valid, and
        // `sd` (LocalAlloc'd) is freed below.
        let err = unsafe {
            GetSecurityInfo(
                client.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(err, 0, "GetSecurityInfo failed: {err}");
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sd` came from GetSecurityInfo; `text` receives a LocalAlloc'd, NUL-terminated string.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION, &mut text, std::ptr::null_mut())
        };
        assert_ne!(ok, 0, "SDDL conversion failed");
        // SAFETY: `text` is NUL-terminated (checked by walking to the NUL) and freed once.
        let sddl = unsafe {
            let mut n = 0;
            while *text.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            LocalFree(sd);
            s
        };
        sddl
    }

    /// The pipe grants the user running it and SYSTEM, and no one else, on the instance a first
    /// client gets and on the next one made behind it.
    #[cfg(all(windows, feature = "daemon"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_pipe_grants_only_its_user_and_system() {
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;
        let dir = crate::test_support::short_dir("ipc-pipe-acl");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        server::start(state.clone(), events.clone(), &dir).unwrap();
        let name = pipe_name(&dir);
        // A client opens whichever instance is free; the server makes the next one behind it, so a
        // second open succeeds once that one exists (busy until then).
        let open = || async {
            for _ in 0..100 {
                match ClientOptions::new().open(&name) {
                    Ok(c) => return c,
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                    Err(e) => panic!("opening the pipe: {e}"),
                }
            }
            panic!("no free pipe instance");
        };
        let first = open().await;
        let second = open().await;

        // The user's SID as SDDL prints it (SYSTEM and the built-in Administrator, RID 500, have abbreviations).
        let me = server::owner_only::current_user_sid().unwrap();
        let me = if me == "S-1-5-18" {
            "SY".to_owned()
        } else if me.starts_with("S-1-5-21-") && me.ends_with("-500") {
            "LA".to_owned()
        } else {
            me
        };
        let mut want = vec![me.clone(), "SY".to_owned()];
        want.sort();
        for (which, client) in [("first", &first), ("second", &second)] {
            let sddl = pipe_dacl(client);
            // The user owns the pipe, and its DACL is protected (nothing inherited) with two plain allow
            // entries of full-control rights (the kernel may print GA as FA), for exactly the user and
            // SYSTEM in either order.
            let rest = sddl.strip_prefix(format!("O:{me}D:P(").as_str()).unwrap_or_else(|| panic!("{which}: not owned by the user with a protected DACL: {sddl}"));
            let mut trustees = Vec::new();
            for ace in rest.trim_end_matches(')').split(")(") {
                let f: Vec<&str> = ace.split(';').collect();
                assert_eq!(f.len(), 6, "{which}: {sddl}");
                assert_eq!((f[0], f[1], f[3], f[4]), ("A", "", "", ""), "{which}: plain allow entries: {sddl}");
                assert!(matches!(f[2], "GA" | "FA"), "{which}: full control only: {sddl}");
                trustees.push(f[5].to_owned());
            }
            trustees.sort();
            assert_eq!(trustees, want, "{which} instance: {sddl}");
        }
        drop((first, second));
        server::cleanup(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The owner-only descriptor does not stop the normal client: it signs in and runs a command.
    #[cfg(all(windows, feature = "daemon"))]
    #[tokio::test]
    async fn the_client_still_signs_in_over_the_owner_only_pipe() {
        use std::sync::Arc;

        let dir = crate::test_support::short_dir("ipc-pipe-ok");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        server::start(state.clone(), events.clone(), &dir).unwrap();
        let conn = client::Conn::open(&dir, true, Arc::new(|_, _| {}), || {}).await.unwrap();
        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        let list = conn.call("list_prompts", json!({}), &no_chans).await.unwrap();
        assert!(list.as_array().unwrap().is_empty());
        drop(conn);
        server::cleanup(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Another process already holds the pipe name: start fails and leaves no token in the folder,
    /// neither a fresh one nor the stale one from an earlier run.
    #[cfg(all(windows, any(feature = "daemon", feature = "desktop")))]
    #[tokio::test]
    async fn a_squatted_pipe_gets_no_token() {
        use tokio::net::windows::named_pipe::ServerOptions;

        let dir = crate::test_support::short_dir("ipc-pipe-squat");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        let squatter = ServerOptions::new().first_pipe_instance(true).create(pipe_name(&dir)).unwrap();
        std::fs::write(dir.join(TOKEN_FILE), "stale").unwrap();
        assert!(server::start(state.clone(), events.clone(), &dir).is_err());
        assert!(!dir.join(TOKEN_FILE).exists(), "a token was left for the pipe's holder");
        // Order, not just cleanup: with the token's write blocked as well, the failure is the pipe,
        // so no token write was attempted before the pipe was ours.
        std::fs::create_dir_all(dir.join(format!("{TOKEN_FILE}.tmp")).join("x")).unwrap();
        let e = format!("{:#}", server::start(state, events, &dir).unwrap_err());
        assert!(e.contains("creating pipe") && !e.contains("writing"), "{e}");
        drop(squatter);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The socket can't be bound: start fails and leaves no token in the folder, neither a fresh
    /// one nor the stale one from an earlier run.
    #[cfg(all(unix, any(feature = "daemon", feature = "desktop")))]
    #[tokio::test]
    async fn a_socket_that_cant_bind_gets_no_token() {
        let dir = crate::test_support::short_dir("ipc-bind-fail");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        // A non-empty directory where the socket goes: start can't remove it, so bind fails.
        std::fs::create_dir_all(socket_path(&dir).join("x")).unwrap();
        std::fs::write(dir.join(TOKEN_FILE), "stale").unwrap();
        assert!(server::start(state.clone(), events.clone(), &dir).is_err());
        assert!(!dir.join(TOKEN_FILE).exists(), "a token was left with no socket to use it");
        // Order, not just cleanup: with the token's write blocked as well, the failure is the bind,
        // so no token write was attempted before the socket existed.
        std::fs::create_dir_all(dir.join(format!("{TOKEN_FILE}.tmp")).join("x")).unwrap();
        let e = format!("{:#}", server::start(state, events, &dir).unwrap_err());
        assert!(e.contains("listening on") && !e.contains("writing"), "{e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261201-04 F2: a symlink planted where the token goes is replaced, not written through, and
    /// the token that results is 0600 whatever a leftover file's mode was.
    #[cfg(all(unix, any(feature = "daemon", feature = "desktop")))]
    #[tokio::test]
    async fn the_token_is_not_written_through_a_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = crate::test_support::short_dir("ipc-token-symlink");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&victim, dir.join(TOKEN_FILE)).unwrap();
        symlink(&victim, dir.join(format!("{TOKEN_FILE}.tmp"))).unwrap();
        server::start(state, events, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me", "the target is untouched");
        assert_eq!(std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777, 0o644, "and so is its mode");
        let token = dir.join(TOKEN_FILE);
        assert!(!std::fs::symlink_metadata(&token).unwrap().file_type().is_symlink(), "the symlink is replaced");
        assert_eq!(std::fs::metadata(&token).unwrap().permissions().mode() & 0o777, 0o600);
        server::cleanup(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A socket with no token yet (the server is between the two) reads as not ready, which the
    /// app's startup retries, rather than as a hard error.
    #[cfg(all(unix, any(feature = "daemon", feature = "desktop")))]
    #[tokio::test]
    async fn a_socket_without_its_token_is_not_ready_yet() {
        let dir = crate::test_support::short_dir("ipc-no-token");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        server::start(state, events, &dir).unwrap();
        std::fs::remove_file(dir.join(TOKEN_FILE)).unwrap();
        let r = client::Conn::open(&dir, true, std::sync::Arc::new(|_, _| {}), || {}).await;
        assert!(matches!(r, Err(client::AttachError::Unreachable(_))), "{:?}", r.err());
        server::cleanup(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Only reads are aborted with a revoked browser's session (pb-20261202-09); everything else
    /// finishes. Nothing that can stop halfway or refresh a login may be listed.
    #[cfg(any(feature = "daemon", feature = "desktop"))]
    #[test]
    fn only_reads_are_cancelled_with_a_revoked_session() {
        let reviewed = [
            "code_history", "code_is_running", "get_code_transcript", "get_preferences", "get_setting", "list_code_sessions",
            "list_conversations", "list_mcp_servers", "list_messages", "list_models", "list_permission_rules",
            "list_project_files", "list_providers", "mesh_status", "search_messages",
        ];
        assert_eq!(server::CANCELLABLE, reviewed);
        for c in server::CANCELLABLE {
            assert!(crate::api::COMMANDS.contains(c), "{c}");
        }
        for unsafe_to_stop in ["code_move", "code_set_permission_mode", "mesh_leave", "team_restart_member", "discover_models",
            "plan_accounts", "cursor_plan_limits", "antigravity_plan_limits", "session_plan_usage", "code_stop", "code_prompt",
            "list_shares", "list_roles", "list_teams"]
        {
            assert!(!server::CANCELLABLE.contains(&unsafe_to_stop), "{unsafe_to_stop}");
        }
    }

    /// The daemon's socket is unchanged: `mesh_approve` and the rest still reach their commands.
    #[cfg(all(unix, feature = "daemon"))]
    #[tokio::test]
    async fn the_daemon_socket_still_serves_mesh_approve() {
        use std::sync::Arc;

        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir("ipc-daemon-all");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        server::start(state.clone(), events.clone(), &dir).unwrap();
        let conn = client::Conn::open(&dir, true, Arc::new(|_, _| {}), || {}).await.unwrap();
        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        let e = conn.call("mesh_approve", json!({ "nodeId": "nobody" }), &no_chans).await.unwrap_err();
        assert!(!e.contains("Approve this device"), "the daemon refused mesh_approve: {e}");
        assert!(!e.contains("accepts only"), "{e}");
        // Browser access is the desktop window's alone, not a socket client's.
        let e = conn.call("browser_access_status", json!({}), &no_chans).await.unwrap_err();
        assert!(e.contains("only in the Patchbay app"), "{e}");
        conn.call("set_setting", json!({ "key": "k", "value": "v" }), &no_chans).await.unwrap();
        assert_eq!(state.db.get_setting("k").unwrap().as_deref(), Some("v"));
        drop(conn);
        server::cleanup(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The daemon's socket with the app's client on it: sign-in, commands, errors and events.
    #[cfg(all(unix, feature = "daemon"))]
    #[tokio::test]
    async fn app_runs_commands_on_the_daemon() {
        use std::sync::{Arc, Mutex};

        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir("ipc");
        let events: server::Events = tokio::sync::broadcast::channel(64).0;
        let state = crate::open_state(dir.to_path_buf(), server::ui_sink(events.clone())).unwrap();
        server::start(state.clone(), events.clone(), &dir).unwrap();

        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let on_event: client::EventSink = Arc::new(move |name, payload| g.lock().unwrap().push((name.to_owned(), payload)));
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let conn = client::Conn::open(&dir, true, on_event, move || {
            let _ = closed_tx.send(());
        })
        .await
        .unwrap();

        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        let saved = conn.call("save_prompt", json!({ "name": "Greet", "content": "Say hi" }), &no_chans).await.unwrap();
        assert_eq!(saved["name"], "Greet");
        let list = conn.call("list_prompts", json!({}), &no_chans).await.unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        let err = conn.call("list_messages", json!({}), &no_chans).await.unwrap_err();
        assert!(err.contains("conversationId"), "{err}");

        // A chat turn on a missing conversation fails at once: its error arrives on the channel,
        // then the daemon drops the channel and the client forgets it.
        let chat = Arc::new(Mutex::new(Vec::new()));
        let c = chat.clone();
        let chat_chans: crate::api::ChanFactory = Arc::new(move |_| {
            let c = c.clone();
            Some(Arc::new(move |v: Value| {
                c.lock().unwrap().push(v);
                true
            }) as crate::api::ChanSend)
        });
        let args = json!({
            "conversationId": "missing",
            "modelRef": "none",
            "text": "hi",
            "attachmentIds": [],
            "onEvent": "__CHANNEL__:1",
        });
        conn.call("send_chat_message", args, &chat_chans).await.unwrap();
        for _ in 0..200 {
            if conn.open_channels() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(conn.open_channels(), 0);
        assert!(chat.lock().unwrap().iter().any(|e| e["type"] == "error"), "{:?}", chat.lock().unwrap());

        (server::ui_sink(events.clone()))("test://ping", json!(7));
        for _ in 0..100 {
            if !got.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(got.lock().unwrap().first(), Some(&("test://ping".to_owned(), json!(7))));

        // A client without the token gets nothing.
        let wrong = dir.join("wrong");
        std::fs::create_dir_all(&wrong).unwrap();
        std::fs::write(wrong.join(TOKEN_FILE), "nope").unwrap();
        std::os::unix::fs::symlink(socket_path(&dir), socket_path(&wrong)).unwrap();
        let refused = client::Conn::open(&wrong, true, Arc::new(|_, _| {}), || {}).await;
        assert!(matches!(refused, Err(client::AttachError::Other(_))), "{:?}", refused.err());

        drop(conn);
        drop(closed_rx);
        state.shutdown();
        server::cleanup(&dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Scheduled-task events are for the local window only: the socket (and so a browser under
    /// Browser access or the phone, which ride it) never sees them.
    #[test]
    fn scheduled_events_never_reach_the_socket() {
        let (events, mut rx) = tokio::sync::broadcast::channel(4);
        let sink = server::ui_sink(events);
        sink("scheduled://changed", json!({ "runIds": [] }));
        sink("code://event", json!(1));
        let got = rx.try_recv().expect("the ordinary event is sent");
        assert!(got.contains("code://event"), "{got}");
        assert!(rx.try_recv().is_err(), "the scheduled event was sent");
    }

    /// Channel messages reach the channel passed as an argument, under the client's own number.
    #[cfg(unix)]
    #[tokio::test]
    async fn channel_messages_reach_the_callers_channel() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, BufReader};

        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir("chan");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(TOKEN_FILE), "secret").unwrap();
        let listener = tokio::net::UnixListener::bind(socket_path(&dir)).unwrap();

        // A stand-in daemon: sign the client in, then answer one command with a channel message.
        let fake = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(s);
            let mut r = BufReader::new(r);
            let hello = read_frame(&mut r).await.unwrap();
            let mine = nonce();
            let p = proof("secret", "server", hello["hello"].as_str().unwrap());
            write_frame(&mut w, &json!({ "nonce": mine, "proof": p })).await.unwrap();
            let auth = read_frame(&mut r).await.unwrap();
            assert_eq!(auth["auth"].as_str().unwrap(), proof("secret", "client", &mine));
            write_frame(&mut w, &json!({ "ready": true, "version": VERSION })).await.unwrap();
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let chan: u64 = req["args"]["onEvent"].as_str().unwrap().strip_prefix("__CHANNEL__:").unwrap().parse().unwrap();
            write_frame(&mut w, &json!({ "chan": chan, "msg": "hi" })).await.unwrap();
            write_frame(&mut w, &json!({ "id": req["id"], "ok": null })).await.unwrap();
            write_frame(&mut w, &json!({ "chanEnd": chan })).await.unwrap();
            // Held open until the client has read everything.
            let mut rest = String::new();
            let _ = r.read_line(&mut rest).await;
        });

        // As DaemonLink opens it: the stand-in's ready frame has no `owner`, as an older
        // patchbayd's doesn't, and the app must still attach.
        let conn = client::Conn::open(&dir, false, Arc::new(|_, _| {}), || {}).await.unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let chans: crate::api::ChanFactory = Arc::new(move |id| {
            assert_eq!(id, "__CHANNEL__:42");
            let g = g.clone();
            Some(Arc::new(move |v: Value| {
                g.lock().unwrap().push(v);
                true
            }) as crate::api::ChanSend)
        });
        conn.call("send_chat_message", json!({ "onEvent": "__CHANNEL__:42" }), &chans).await.unwrap();
        assert_eq!(*got.lock().unwrap(), vec![json!("hi")]);
        // The stand-in keeps the socket open, so only `chanEnd` can clear the channel.
        for _ in 0..200 {
            if conn.open_channels() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(conn.open_channels(), 0);
        drop(conn);
        fake.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
