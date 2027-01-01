//! Patchbay Remote, the phone app. Its backend answers the commands the desktop app's backend
//! does, by asking the gateway it is connected to (see `patchbay_mesh::client`), so the desktop's
//! chat and Code views run here unchanged. Design: docs/design/mobile.md.

mod keystore;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use patchbay_mesh::client::{self, RemoteClient};
use patchbay_mesh::remote as rmt;
use patchbay_mesh::wire::{EV_JOIN_REQUEST, EV_JOIN_RESOLVED};
use serde::Serialize;
use serde_json::{Value, json};
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::{Action, ActionPerformed, ActionType, NotificationExt};
use tauri_plugin_remote_platform::PlatformExt;

/// Chat topics followed at once; the oldest is dropped beyond this.
const MAX_CHAT_TOPICS: usize = 12;
/// Raw bytes per attachment upload chunk.
const UPLOAD_CHUNK: usize = 3 * 1024 * 1024;
/// How long the lists stay fresh without a change notice from the gateway.
const INDEX_TTL: Duration = Duration::from_secs(20);
const CATALOG_TTL: Duration = Duration::from_secs(120);
/// The notification action set of a join request: Decline only; a phone can't approve.
const JOIN_ACTIONS: &str = "join-request";

#[derive(Debug)]
pub struct CmdError(String);

impl Serialize for CmdError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<E: Into<anyhow::Error>> From<E> for CmdError {
    fn from(e: E) -> Self {
        CmdError(format!("{:#}", e.into()))
    }
}

type CmdResult<T> = Result<T, CmdError>;
type Shared<'a> = State<'a, Arc<Remote>>;

struct Remote {
    client: RemoteClient,
    app: AppHandle,
    dir: PathBuf,
    /// Chat replies started here: conversation -> the asking window's channel.
    channels: Mutex<HashMap<String, Channel<Value>>>,
    /// Chat topics followed, oldest first.
    chats: Mutex<VecDeque<String>>,
    index: Mutex<Option<(Instant, Value)>>,
    /// Bumped whenever the index goes stale, so a load already in flight doesn't cache it.
    index_gen: AtomicU64,
    catalog: Mutex<Option<(Instant, Value)>>,
    /// This phone's own settings and preferences.
    local: Mutex<serde_json::Map<String, Value>>,
    foreground: AtomicBool,
    /// Join requests (by node id) already announced with a notification.
    join_notified: Mutex<HashSet<String>>,
    /// Open agent questions (`session\0request`) already announced with a notification.
    question_notified: Mutex<HashSet<String>>,
    /// What the user chose on a join request's notification, until the window picks it up:
    /// `{ action: "open" | "approve" | "reject", nodeId }`.
    join_action: Mutex<Option<Value>>,
}

/// A notification id for a join request, so a repeat replaces it instead of stacking.
fn join_notification_id(node: &str) -> i32 {
    (node.bytes().fold(17u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) & 0x7fff_ffff) as i32
}

impl Remote {
    fn emit(&self, name: &str, payload: Value) {
        let _ = self.app.emit(name, payload);
    }

    fn save_local(&self) {
        let s = serde_json::to_string_pretty(&*self.local.lock().unwrap()).unwrap_or_default();
        let _ = std::fs::write(self.dir.join("local.json"), s);
    }

    /// The computer picked to run a chat's turns (`key`: its id, or "new" before it exists).
    /// `None`: the gateway runs them.
    fn chat_node(&self, key: &str) -> Option<String> {
        self.local.lock().unwrap().get("chatNodes")?.get(key)?.as_str().map(str::to_owned)
    }

    fn set_chat_node(&self, key: &str, node: Option<String>) {
        {
            let mut local = self.local.lock().unwrap();
            let nodes = local.entry("chatNodes").or_insert_with(|| json!({}));
            match node {
                Some(n) => nodes[key] = json!(n),
                None => {
                    if let Some(m) = nodes.as_object_mut() {
                        m.remove(key);
                    }
                }
            }
        }
        self.save_local();
    }

    /// Notify only while the app is out of sight; on screen, the views show it.
    fn notify(&self, title: &str, body: &str) {
        if self.foreground.load(Ordering::Relaxed) {
            return;
        }
        if let Err(e) = self.app.notification().builder().title(title).body(body).show() {
            tracing::debug!("notification: {e}");
        }
    }

    /// Announce an agent's question, once however many events or index refreshes repeat it.
    fn notify_question(&self, session: &str, request: &str) {
        if !self.question_notified.lock().unwrap().insert(format!("{session}\0{request}")) {
            return;
        }
        self.notify("Agent has a question for you", &self.title_of("codeSessions", session));
    }

    /// Forget announced questions of `session` that are no longer open, so the set stays small.
    fn retain_questions(&self, session: &str, open: &[&str]) {
        let prefix = format!("{session}\0");
        self.question_notified
            .lock()
            .unwrap()
            .retain(|k| k.strip_prefix(&prefix).is_none_or(|r| open.contains(&r)));
    }

    /// Tell the user a node waits to join, with Approve and Decline in the notification shade and
    /// the code to compare in its text. Tapping it opens the membership screen. Only while the
    /// app is out of sight (on screen, the home view shows the request), and once per request.
    fn notify_join(&self, req: &Value) {
        if self.foreground.load(Ordering::Relaxed) {
            return;
        }
        let Some(id) = req["nodeId"].as_str() else { return };
        if !self.join_notified.lock().unwrap().insert(id.to_owned()) {
            return;
        }
        let name = req["name"].as_str().unwrap_or("A device");
        let phone = if req["role"] == "remote" { " as a phone" } else { "" };
        let mut body = format!("Approve on a computer, only if it shows the code {}.", req["code"].as_str().unwrap_or_default());
        if let Some(host) = req["hostName"].as_str() {
            body.push_str(&format!(" Waiting on {host}."));
        }
        let shown = self
            .app
            .notification()
            .builder()
            .id(join_notification_id(id))
            .title(format!("{name} wants to join your mesh{phone}"))
            .body(body)
            .action_type_id(JOIN_ACTIONS)
            .extra("nodeId", id)
            .auto_cancel()
            .show();
        if let Err(e) = shown {
            tracing::debug!("notification: {e}");
        }
    }

    /// Notify what is already waiting, as the app leaves the screen.
    fn notify_pending_joins(&self) {
        let pending = self.client.status()["pending"].as_array().cloned().unwrap_or_default();
        for req in &pending {
            self.notify_join(req);
        }
    }

    /// The user tapped a join request's notification or one of its buttons. The window decides
    /// what to do (after the lock screen, if one is on), so keep it until it asks.
    fn on_notification_action(&self, performed: &ActionPerformed) {
        let Some(node) = performed.notification().and_then(|n| n.extra().get("nodeId")).and_then(Value::as_str) else {
            return;
        };
        let action = match performed.action_id() {
            "approve" => "approve",
            "reject" => "reject",
            _ => "open",
        };
        let v = json!({ "action": action, "nodeId": node });
        *self.join_action.lock().unwrap() = Some(v.clone());
        self.emit("remote://join-action", v);
    }

    fn title_of(&self, list: &str, id: &str) -> String {
        self.index
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|(_, v)| v[list].as_array()?.iter().find(|x| x["id"] == id).map(|x| x["title"].as_str().unwrap_or("").to_owned()))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| if list == "codeSessions" { "Code session".into() } else { "Chat".into() })
    }

    fn on_event(&self, name: &str, payload: Value) {
        match name {
            rmt::EV_CHAT => {
                let conv = payload["conversationId"].as_str().unwrap_or_default().to_owned();
                let ev = payload["event"].clone();
                let kind = ev["type"].as_str().unwrap_or_default().to_owned();
                if kind == "done" {
                    self.notify("Reply ready", &self.title_of("conversations", &conv));
                }
                let ch = self.channels.lock().unwrap().get(&conv).cloned();
                if let Some(ch) = ch {
                    let _ = ch.send(ev);
                    if kind == "done" || kind == "error" {
                        self.channels.lock().unwrap().remove(&conv);
                    }
                    return;
                }
                self.emit("mesh://chat", payload);
            }
            rmt::EV_CODE => {
                let id = payload["codeSessionId"].as_str().unwrap_or_default();
                match payload["event"]["type"].as_str() {
                    Some("permission") => self.notify("Agent needs your approval", &self.title_of("codeSessions", id)),
                    Some("question") => {
                        if let Some(rid) = payload["event"]["requestId"].as_str() {
                            self.notify_question(id, rid);
                        }
                    }
                    Some("promptDone") if payload["event"]["stopReason"] != "cancelled" => {
                        self.notify("Agent finished", &self.title_of("codeSessions", id))
                    }
                    _ => {}
                }
                self.emit("code://event", payload);
            }
            rmt::EV_LIVE => {
                // Sessions not open here still need you when their agent asks.
                let id = payload["id"].as_str().unwrap_or_default();
                let followed = self.client.topics().contains(&rmt::session_topic(id));
                if !followed && payload["live"]["permissions"].as_array().is_some_and(|p| !p.is_empty()) {
                    self.notify("Agent needs your approval", &self.title_of("codeSessions", id));
                }
                let open: Vec<&str> = payload["live"]["questions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                self.retain_questions(id, &open);
                if !followed {
                    for rid in &open {
                        self.notify_question(id, rid);
                    }
                }
                self.emit("remote://live", payload);
            }
            rmt::EV_INDEX => {
                self.forget_index();
                self.emit("mesh://changed", json!({ "tables": ["conversations", "messages", "code_sessions", "sidebar_layout"] }));
            }
            EV_JOIN_REQUEST => self.notify_join(&payload),
            EV_JOIN_RESOLVED => {
                if let Some(id) = payload["nodeId"].as_str() {
                    self.join_notified.lock().unwrap().remove(id);
                    // Decided somewhere else: take the buttons out of the shade.
                    let _ = self.app.notification().remove_active(vec![join_notification_id(id)]);
                }
            }
            client::EV_STATUS | client::EV_MEMBERS => {
                self.emit("remote://status", self.client.status());
            }
            client::EV_RESYNC => self.emit("remote://resync", payload),
            _ => {}
        }
    }

    async fn index(&self) -> CmdResult<Value> {
        if let Some((t, v)) = self.index.lock().unwrap().as_ref()
            && t.elapsed() < INDEX_TTL
        {
            return Ok(v.clone());
        }
        let generation = self.index_gen.load(Ordering::SeqCst);
        let v = self.client.rpc("remote.index", Value::Null).await?;
        let mut cache = self.index.lock().unwrap();
        if self.index_gen.load(Ordering::SeqCst) == generation {
            *cache = Some((Instant::now(), v.clone()));
        }
        Ok(v)
    }

    /// Drop the cached index: the next load asks the gateway again.
    fn forget_index(&self) {
        let mut cache = self.index.lock().unwrap();
        self.index_gen.fetch_add(1, Ordering::SeqCst);
        *cache = None;
    }

    async fn catalog(&self) -> CmdResult<Value> {
        if let Some((t, v)) = self.catalog.lock().unwrap().as_ref()
            && t.elapsed() < CATALOG_TTL
        {
            return Ok(v.clone());
        }
        let v = self.client.rpc("remote.catalog", Value::Null).await?;
        *self.catalog.lock().unwrap() = Some((Instant::now(), v.clone()));
        Ok(v)
    }

    /// Follow a conversation's live stream, keeping only the most recent few.
    async fn follow_chat(&self, conv: &str) {
        let topic = rmt::chat_topic(conv);
        let dropped = {
            let mut q = self.chats.lock().unwrap();
            q.retain(|t| t != &topic);
            q.push_back(topic.clone());
            if q.len() > MAX_CHAT_TOPICS { q.pop_front() } else { None }
        };
        if let Some(old) = dropped {
            self.client.unsubscribe(&old);
        }
        if !self.client.topics().contains(&topic)
            && let Err(e) = self.client.subscribe(&topic, false).await
        {
            tracing::debug!("following {conv}: {e:#}");
        }
    }

    /// A reply this phone follows may have lost events (numbers skipped, or the connection to the
    /// gateway dropped and came back with a snapshot). The gateway's record of the reply so far
    /// replaces what the view has. A reply the gateway no longer has ended while the phone was
    /// not listening, and a reply that came from another computer is then marked done.
    async fn resync_chat(&self, conv: &str) {
        let all = match self.client.rpc("remote.streams", Value::Null).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("resyncing {conv}: {e:#}");
                return;
            }
        };
        let stream = all.as_array().into_iter().flatten().find(|s| s["conversationId"] == conv);
        let channel = self.channels.lock().unwrap().get(conv).cloned();
        match (stream, channel) {
            (Some(s), Some(ch)) => {
                let _ = ch.send(json!({
                    "type": "snapshot",
                    "userMessageId": s["userMessageId"],
                    "assistantMessageId": s["assistantMessageId"],
                    "text": s["text"],
                    "reasoning": s["reasoning"],
                }));
            }
            // A reply this phone started and the gateway doesn't track: nothing to compare with.
            (None, Some(_)) => {}
            (stream, None) => {
                let event = match stream {
                    Some(s) => json!({
                        "type": "snapshot",
                        "userMessageId": s["userMessageId"],
                        "assistantMessageId": s["assistantMessageId"],
                        "text": s["text"],
                        "reasoning": s["reasoning"],
                    }),
                    None => json!({ "type": "done", "stopReason": "resynced", "usage": null }),
                };
                let who = |k: &str| stream.map(|s| s[k].clone()).unwrap_or(Value::Null);
                self.emit(
                    "mesh://chat",
                    json!({ "conversationId": conv, "streamer": who("streamer"), "streamerName": who("streamerName"), "event": event }),
                );
            }
        }
    }

    async fn code(&self, method: &str, params: Value) -> CmdResult<Value> {
        Ok(self.client.rpc("remote.code", json!({ "method": method, "params": params })).await?)
    }

    /// A role request. A computer from before phones could set roles does not know it: say that plainly.
    async fn roles(&self, method: &str, params: Value) -> CmdResult<Value> {
        self.client.rpc(method, params).await.map_err(|e| {
            let text = format!("{e:#}");
            CmdError(if text.contains(&format!("unknown request {method}")) {
                "Update Patchbay on the computer this phone is connected to. Its version can't set roles from a phone.".into()
            } else {
                text
            })
        })
    }

    async fn upload(&self, name: &str, bytes: &[u8]) -> CmdResult<Value> {
        let id = hex::encode(rand::random::<[u8; 16]>());
        let b64 = base64::engine::general_purpose::STANDARD;
        let chunks: Vec<&[u8]> = if bytes.is_empty() { vec![&[][..]] } else { bytes.chunks(UPLOAD_CHUNK).collect() };
        let mut offset = 0usize;
        let mut last = Value::Null;
        for (i, c) in chunks.iter().enumerate() {
            let done = i + 1 == chunks.len();
            let p = json!({ "uploadId": id, "name": name, "offset": offset, "data": b64.encode(c), "done": done });
            last = self.client.rpc("remote.attach_put", p).await?;
            offset += c.len();
        }
        Ok(last)
    }
}

// ---------------- the phone's own commands ----------------

#[tauri::command]
fn remote_status(r: Shared<'_>) -> Value {
    r.client.status()
}

#[tauri::command]
fn remote_join(r: Shared<'_>, url: String, passphrase: String, name: String) -> CmdResult<()> {
    Ok(r.client.join(&url, &passphrase, &name)?)
}

#[tauri::command]
fn remote_cancel_join(r: Shared<'_>) {
    r.client.cancel_join();
}

#[tauri::command]
fn remote_leave(r: Shared<'_>) {
    r.client.leave();
    r.forget_index();
    *r.catalog.lock().unwrap() = None;
}

/// The network may have changed (the app came back, or the user asked to retry).
#[tauri::command]
fn remote_kick(r: Shared<'_>) {
    r.client.kick();
}

#[tauri::command]
fn remote_set_foreground(r: Shared<'_>, foreground: bool) {
    r.foreground.store(foreground, Ordering::Relaxed);
    r.client.set_foreground(foreground);
    if !foreground {
        r.notify_pending_joins();
    }
}

/// Admit a node waiting to join, with this phone's signature.
#[tauri::command]
async fn mesh_approve(r: Shared<'_>, node_id: String) -> CmdResult<()> {
    Ok(r.client.approve(&node_id).await?)
}

/// Turn a node waiting to join away.
#[tauri::command]
async fn mesh_reject(r: Shared<'_>, node_id: String) -> CmdResult<()> {
    Ok(r.client.reject(&node_id).await?)
}

/// What the user chose on a join request's notification while the window wasn't looking.
#[tauri::command]
fn remote_take_join_action(r: Shared<'_>) -> Option<Value> {
    r.join_action.lock().unwrap().take()
}

/// Stop following a session or conversation the window no longer shows.
#[tauri::command]
async fn remote_unwatch(r: Shared<'_>, topic: String) -> CmdResult<()> {
    if topic != rmt::TOPIC_INDEX {
        r.client.unsubscribe(&topic);
    }
    Ok(())
}

/// Keep the connection open in the background (Android's foreground service). Async, so it runs
/// off the main thread, which the plugin call waits on.
#[tauri::command]
async fn remote_keep_alive(r: Shared<'_>, on: bool) -> CmdResult<()> {
    let st = r.client.status();
    let text = match st["gatewayName"].as_str() {
        Some(g) => format!("Connected through {g}"),
        None => "Reconnecting to your mesh".into(),
    };
    r.app.platform().keep_alive(on, &text).map_err(CmdError)
}

/// Ask for local network access (Android 17), so a computer's LAN address can be reached. True
/// when granted or not needed.
#[tauri::command]
async fn remote_local_network(app: AppHandle) -> CmdResult<bool> {
    app.platform().local_network().await.map_err(CmdError)
}

// Speech runs on this phone, never through the mesh gateway.
#[tauri::command]
async fn list_native_voices(app: AppHandle) -> CmdResult<Vec<tauri_plugin_remote_platform::NativeVoice>> {
    app.platform().speech_voices().await.map_err(CmdError)
}

#[tauri::command]
async fn speak_native(app: AppHandle, text: String, voice: String, rate: String) -> CmdResult<()> {
    app.platform().speak(&text, &voice, &rate).await.map_err(CmdError)
}

#[tauri::command]
async fn stop_native(app: AppHandle) -> CmdResult<()> {
    app.platform().stop_speech().await.map_err(CmdError)
}

// Dictation runs on this phone's own recognizer; the transcript goes through the normal send path.
/// `{ granted, available }`: asks for the microphone when it can be asked.
#[tauri::command]
async fn dictation_permission(app: AppHandle) -> CmdResult<Value> {
    let (granted, available) = app.platform().dictation_permission().await.map_err(CmdError)?;
    Ok(serde_json::json!({ "granted": granted, "available": available }))
}

#[tauri::command]
async fn dictation_start(app: AppHandle, on_event: Channel<Value>) -> CmdResult<()> {
    app.platform().start_dictation(on_event).await.map_err(CmdError)
}

#[tauri::command]
async fn dictation_stop(app: AppHandle, cancel: bool) -> CmdResult<()> {
    app.platform().stop_dictation(cancel).await.map_err(CmdError)
}

/// Ask for the phone's fingerprint, face or screen lock. True when it passed (or none exists).
#[tauri::command]
async fn remote_unlock(app: AppHandle, reason: String) -> CmdResult<bool> {
    #[cfg(mobile)]
    {
        use tauri_plugin_biometric::{AuthOptions, BiometricExt};
        if app.biometric().status().map(|s| !s.is_available).unwrap_or(true) {
            return Ok(true);
        }
        let opts = AuthOptions { allow_device_credential: true, ..Default::default() };
        return Ok(app.biometric().authenticate(reason, opts).is_ok());
    }
    #[cfg(not(mobile))]
    {
        let _ = (app, reason);
        Ok(true)
    }
}

// ---------------- the desktop's commands, answered through the gateway ----------------

#[tauri::command]
async fn mesh_status(r: Shared<'_>) -> CmdResult<Value> {
    let mut st = r.client.status();
    st["listen"] = json!("");
    st["port"] = Value::Null;
    st["advertise"] = json!([]);
    Ok(st)
}

#[tauri::command]
async fn list_providers(r: Shared<'_>) -> CmdResult<Value> {
    Ok(r.catalog().await?["providers"].clone())
}

#[tauri::command]
async fn list_models(r: Shared<'_>) -> CmdResult<Value> {
    Ok(r.catalog().await?["models"].clone())
}

#[tauri::command]
async fn get_setting(r: Shared<'_>, key: String) -> CmdResult<Option<String>> {
    if let Some(v) = r.local.lock().unwrap().get(&format!("setting:{key}")).and_then(Value::as_str) {
        return Ok(Some(v.to_owned()));
    }
    if key == "default_model" {
        return Ok(r.catalog().await?["defaultModel"].as_str().map(str::to_owned));
    }
    Ok(None)
}

#[tauri::command]
fn set_setting(r: Shared<'_>, key: String, value: String) {
    r.local.lock().unwrap().insert(format!("setting:{key}"), Value::String(value));
    r.save_local();
}

#[tauri::command]
async fn get_preferences(r: Shared<'_>) -> CmdResult<Value> {
    let mut p = r.local.lock().unwrap().get("prefs").cloned().unwrap_or_else(|| json!({}));
    if p.get("defaultSystemPrompt").is_none()
        && let Ok(c) = r.catalog().await
    {
        p["defaultSystemPrompt"] = c["defaultSystemPrompt"].clone();
    }
    Ok(p)
}

#[tauri::command]
fn set_preferences(r: Shared<'_>, prefs: Value) {
    r.local.lock().unwrap().insert("prefs".into(), prefs);
    r.save_local();
}

#[tauri::command]
async fn list_conversations(r: Shared<'_>) -> CmdResult<Value> {
    Ok(r.index().await?["conversations"].clone())
}

#[tauri::command]
async fn create_conversation(r: Shared<'_>, model_ref: Option<String>) -> CmdResult<Value> {
    r.forget_index();
    let conv = r.client.rpc("remote.create_conversation", json!({ "modelRef": model_ref })).await?;
    // The computer picked for the new chat runs this one.
    if let (Some(id), Some(node)) = (conv["id"].as_str(), r.chat_node("new")) {
        r.set_chat_node(id, Some(node));
        r.set_chat_node("new", None);
    }
    Ok(conv)
}

/// The computer picked to run a chat (`key`: its id, or "new"); `None` = the gateway.
#[tauri::command]
fn remote_chat_node(r: Shared<'_>, key: String) -> Option<String> {
    r.chat_node(&key)
}

#[tauri::command]
fn remote_set_chat_node(r: Shared<'_>, key: String, node: Option<String>) {
    r.set_chat_node(&key, node);
}

/// Starting a Code session on a chosen computer: its agents, default agent and recent folders.
#[tauri::command]
async fn remote_new_session_options(r: Shared<'_>, host: String) -> CmdResult<Value> {
    Ok(r.client.rpc("remote.new_session_options", json!({ "host": host })).await?)
}

/// The folders in `path` on `host` (its home folder when `path` is missing).
#[tauri::command]
async fn remote_list_dirs(r: Shared<'_>, host: String, path: Option<String>) -> CmdResult<Value> {
    Ok(r.client.rpc("remote.list_dirs", json!({ "host": host, "path": path })).await?)
}

#[tauri::command]
async fn remote_create_code_session(
    r: Shared<'_>,
    host: String,
    cwd: String,
    model_ref: Option<String>,
    agent: Option<String>,
) -> CmdResult<Value> {
    r.forget_index();
    let p = json!({ "host": host, "cwd": cwd, "modelRef": model_ref, "agent": agent });
    Ok(r.client.rpc("remote.create_code_session", p).await?)
}

/// The role library, without the role texts.
#[tauri::command]
async fn list_library_roles(r: Shared<'_>) -> CmdResult<Value> {
    r.roles("remote.list_library_roles", Value::Null).await
}

#[tauri::command]
async fn set_session_role(r: Shared<'_>, id: String, role_id: Option<String>) -> CmdResult<()> {
    r.forget_index();
    r.roles("remote.set_session_role", json!({ "id": id, "roleId": role_id })).await?;
    Ok(())
}

#[tauri::command]
async fn apply_session_role(r: Shared<'_>, id: String, role_id: String, takes_over: Option<String>) -> CmdResult<()> {
    r.forget_index();
    r.roles("remote.apply_session_role", json!({ "id": id, "roleId": role_id, "takesOver": takes_over })).await?;
    Ok(())
}

#[tauri::command]
async fn update_conversation(
    r: Shared<'_>,
    id: String,
    title: Option<String>,
    model_ref: Option<String>,
    system_prompt: Option<String>,
    pinned: Option<bool>,
    archived: Option<bool>,
) -> CmdResult<()> {
    r.forget_index();
    let p = json!({
        "id": id, "title": title, "modelRef": model_ref, "systemPrompt": system_prompt, "pinned": pinned, "archived": archived,
    });
    r.client.rpc("remote.update_conversation", p).await?;
    Ok(())
}

#[tauri::command]
fn delete_conversation() -> CmdResult<()> {
    Err(CmdError("delete conversations on a computer".into()))
}

#[tauri::command]
async fn list_messages(r: Shared<'_>, conversation_id: String) -> CmdResult<Value> {
    let msgs = r.client.rpc("remote.messages", json!({ "conversationId": conversation_id })).await?;
    let r2 = r.inner().clone();
    tokio::spawn(async move { r2.follow_chat(&conversation_id).await });
    Ok(msgs)
}

#[tauri::command]
async fn switch_branch(r: Shared<'_>, conversation_id: String, message_id: String) -> CmdResult<()> {
    r.client.rpc("remote.switch_branch", json!({ "conversationId": conversation_id, "messageId": message_id })).await?;
    Ok(())
}

#[tauri::command]
fn search_messages() -> Vec<Value> {
    Vec::new()
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn send_chat_message(
    r: Shared<'_>,
    conversation_id: String,
    model_ref: String,
    text: String,
    attachment_ids: Vec<String>,
    parent_id: Option<String>,
    reasoning_effort: Option<String>,
    on_event: Channel<Value>,
) -> CmdResult<()> {
    r.follow_chat(&conversation_id).await;
    r.channels.lock().unwrap().insert(conversation_id.clone(), on_event);
    let mut p = json!({
        "conversationId": conversation_id,
        "modelRef": model_ref,
        "text": text,
        "attachmentIds": attachment_ids,
        "reasoningEffort": reasoning_effort,
        "node": r.chat_node(&conversation_id),
    });
    // Absent = after the visible branch; "" = a new first message; an id = under that one.
    if let Some(parent) = parent_id {
        p["parentId"] = json!(parent);
    }
    if let Err(e) = r.client.rpc("remote.chat_send", p).await {
        r.channels.lock().unwrap().remove(&conversation_id);
        return Err(e.into());
    }
    Ok(())
}

#[tauri::command]
async fn regenerate_reply(
    r: Shared<'_>,
    conversation_id: String,
    model_ref: String,
    user_message_id: String,
    reasoning_effort: Option<String>,
    on_event: Channel<Value>,
) -> CmdResult<()> {
    r.follow_chat(&conversation_id).await;
    r.channels.lock().unwrap().insert(conversation_id.clone(), on_event);
    let p = json!({
        "conversationId": conversation_id,
        "modelRef": model_ref,
        "userMessageId": user_message_id,
        "reasoningEffort": reasoning_effort,
        "node": r.chat_node(&conversation_id),
    });
    if let Err(e) = r.client.rpc("remote.chat_regenerate", p).await {
        r.channels.lock().unwrap().remove(&conversation_id);
        return Err(e.into());
    }
    Ok(())
}

#[tauri::command]
async fn cancel_chat(r: Shared<'_>, conversation_id: String) -> CmdResult<()> {
    r.client.rpc("remote.chat_cancel", json!({ "conversationId": conversation_id })).await?;
    Ok(())
}

#[tauri::command]
async fn mesh_chat_streams(r: Shared<'_>) -> CmdResult<Value> {
    let me = r.client.node_id();
    let all = r.client.rpc("remote.streams", Value::Null).await?;
    // Replies the gateway runs for this phone come back through their channel instead.
    let mine: BTreeSet<String> = r.channels.lock().unwrap().keys().cloned().collect();
    let list: Vec<Value> = all
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s["streamer"] != me.as_str() && !s["conversationId"].as_str().is_some_and(|c| mine.contains(c)))
        .collect();
    Ok(json!(list))
}

#[tauri::command]
async fn add_attachment_bytes(r: Shared<'_>, name: String, data_base64: String) -> CmdResult<Value> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(data_base64)?;
    r.upload(&name, &bytes).await
}

#[tauri::command]
async fn add_attachment_path(r: Shared<'_>, path: String) -> CmdResult<Value> {
    let p = PathBuf::from(&path);
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "attachment".into());
    let bytes = std::fs::read(&p)?;
    r.upload(&name, &bytes).await
}

#[tauri::command]
async fn attachment_thumbnail(r: Shared<'_>, id: String) -> CmdResult<Value> {
    Ok(r.client.rpc("remote.thumbnail", json!({ "id": id })).await?)
}

#[tauri::command]
async fn list_code_sessions(r: Shared<'_>) -> CmdResult<Value> {
    Ok(r.index().await?["codeSessions"].clone())
}

/// The Code sidebar's groups and folders, as set on the computers. A gateway from before
/// groups sends none: that reads as no layout.
#[tauri::command]
async fn list_sidebar_layout(r: Shared<'_>) -> CmdResult<Value> {
    let layout = r.index().await?["sidebarLayout"].clone();
    Ok(if layout.is_null() { json!([]) } else { layout })
}

/// Live state of every Code session (status, mid-turn, open permission requests).
#[tauri::command]
async fn remote_live(r: Shared<'_>) -> CmdResult<Value> {
    Ok(r.index().await?["live"].clone())
}

#[tauri::command]
async fn update_code_session(
    r: Shared<'_>,
    id: String,
    title: Option<String>,
    pinned: Option<bool>,
    archived: Option<bool>,
) -> CmdResult<()> {
    if title.is_some() || pinned.is_some() || archived.is_some() {
        r.forget_index();
        let p = json!({ "id": id, "title": title, "pinned": pinned, "archived": archived });
        r.client.rpc("remote.update_code_session", p).await?;
    }
    Ok(())
}

#[tauri::command]
async fn code_auto_title(r: Shared<'_>, id: String) -> CmdResult<Value> {
    r.forget_index();
    r.code("code.auto_title", json!({ "id": id })).await
}

/// The agents installed on `host`, the computer running a session; a phone runs none itself.
#[tauri::command]
async fn list_agents(r: Shared<'_>, host: Option<String>) -> CmdResult<Value> {
    let Some(host) = host else { return Ok(json!([])) };
    let options = r.client.rpc("remote.new_session_options", json!({ "host": host })).await?;
    Ok(options["agents"].clone())
}

/// The Patchbay version and OS of `host`, the computer running a session. An older host doesn't
/// answer, and the caller leaves the row out.
#[tauri::command]
async fn host_info(r: Shared<'_>, host: Option<String>) -> CmdResult<Value> {
    let Some(host) = host else { return Ok(Value::Null) };
    Ok(r.client.rpc("remote.host_info", json!({ "host": host })).await?)
}

#[tauri::command]
async fn get_code_transcript(r: Shared<'_>, id: String) -> CmdResult<Value> {
    Ok(r.client.rpc("remote.transcript", json!({ "id": id })).await?)
}

/// The transcript cache belongs to the computers; a phone's view doesn't overwrite it.
#[tauri::command]
fn save_code_transcript() {}

/// Follow the session and catch up: the host's replay plus what happened since its last turn.
/// The phone asks for the host's own record (`history`): a Patchbay-agent session's newest turns
/// come from its session file on the host, which holds every turn, so the view never rests on a
/// transcript cache a window may have left out of date.
#[tauri::command]
async fn code_attach(r: Shared<'_>, id: String) -> CmdResult<Value> {
    let res = r.client.subscribe_with(&rmt::session_topic(&id), true, true).await?;
    let attach = &res["snapshot"]["attach"];
    let mut events: Vec<Value> = attach["events"].as_array().cloned().unwrap_or_default();
    let tail = res["tail"].as_array().cloned().unwrap_or_default();
    if res["covered"] == false && !tail.is_empty() {
        events.push(json!({ "type": "notice", "message": "Earlier output from this turn isn't available here" }));
    }
    // The host's snapshot already lists each open question. The turn's tail carries that same
    // event, and applying both showed two cards.
    let open_questions: HashSet<String> = events
        .iter()
        .filter(|e| e["type"] == "question")
        .filter_map(|e| e["requestId"].as_str().map(str::to_owned))
        .collect();
    events.extend(tail.iter().filter_map(|e| {
        let ev = &e[1]["event"];
        if ev["type"] == "question" && ev["requestId"].as_str().is_some_and(|id| open_questions.contains(id)) {
            return None;
        }
        Some(ev.clone())
    }));
    Ok(json!({
        "running": attach["running"].as_bool().unwrap_or(false),
        "busy": attach["busy"].as_bool().unwrap_or(false),
        "offline": attach["offline"].as_bool().unwrap_or(false),
        "events": events,
        "point": res["point"],
        // The reach of the saved transcript these events continue from, to compare with the one loaded.
        "through": res["through"],
        // The newest page of the session file, when the host read one: it replaces the saved transcript.
        "history": attach["history"],
    }))
}

/// An older page of a Patchbay-agent session's history, read from its session file on the host.
#[tauri::command]
async fn code_history(r: Shared<'_>, id: String, before: Option<u64>, prompts: Option<u64>) -> CmdResult<Value> {
    r.code("code.history", json!({ "id": id, "before": before, "prompts": prompts })).await
}

#[tauri::command]
async fn code_start(r: Shared<'_>, id: String) -> CmdResult<()> {
    r.code("code.start", json!({ "id": id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_is_running(r: Shared<'_>, id: String) -> CmdResult<bool> {
    Ok(r.code("code.is_running", json!({ "id": id })).await?.as_bool().unwrap_or(false))
}

#[tauri::command]
async fn code_set_agent(r: Shared<'_>, id: String, agent: String, model_ref: Option<String>) -> CmdResult<()> {
    r.forget_index();
    r.code("code.set_agent", json!({ "id": id, "agent": agent, "modelRef": model_ref })).await?;
    Ok(())
}

#[tauri::command]
async fn code_stop(r: Shared<'_>, id: String) -> CmdResult<()> {
    r.code("code.stop", json!({ "id": id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_prompt(
    r: Shared<'_>,
    id: String,
    text: String,
    attachment_ids: Vec<String>,
    mentions: Option<Vec<String>>,
    prompt_id: Option<String>,
) -> CmdResult<()> {
    // The host echoes the prompt back under this id; the view already shows it under the same one.
    let p = json!({
        "id": id, "text": text, "attachmentIds": attachment_ids, "mentions": mentions.unwrap_or_default(),
        "promptId": prompt_id,
    });
    r.code("code.prompt", p).await?;
    Ok(())
}

#[tauri::command]
async fn code_unqueue(r: Shared<'_>, id: String, prompt_id: String) -> CmdResult<()> {
    r.code("code.unqueue", json!({ "id": id, "promptId": prompt_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_cancel(r: Shared<'_>, id: String) -> CmdResult<()> {
    r.code("code.cancel", json!({ "id": id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_cancel_tool(r: Shared<'_>, id: String, tool_call_id: String) -> CmdResult<()> {
    r.code("code.cancel_tool", json!({ "id": id, "toolCallId": tool_call_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_kill_shell(r: Shared<'_>, id: String, shell_id: String) -> CmdResult<()> {
    r.code("code.kill_shell", json!({ "id": id, "shellId": shell_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_send_now(r: Shared<'_>, id: String, prompt_id: String) -> CmdResult<()> {
    r.code("code.send_now", json!({ "id": id, "promptId": prompt_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_set_model(r: Shared<'_>, id: String, model_id: String) -> CmdResult<()> {
    r.code("code.set_model", json!({ "id": id, "modelId": model_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_set_mode(r: Shared<'_>, id: String, mode_id: String) -> CmdResult<()> {
    r.code("code.set_mode", json!({ "id": id, "modeId": mode_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_set_permission_mode(r: Shared<'_>, id: String, mode: String) -> CmdResult<()> {
    r.code("code.set_permission_mode", json!({ "id": id, "mode": mode })).await?;
    Ok(())
}

#[tauri::command]
async fn code_set_config_option(r: Shared<'_>, id: String, config_id: String, value: String) -> CmdResult<()> {
    r.code("code.set_config_option", json!({ "id": id, "configId": config_id, "value": value })).await?;
    Ok(())
}

#[tauri::command]
async fn code_rewind(r: Shared<'_>, id: String, ordinal: u64, preview: String, revert_files: bool) -> CmdResult<()> {
    let p = json!({ "id": id, "ordinal": ordinal, "preview": preview, "revertFiles": revert_files });
    r.code("code.rewind", p).await?;
    Ok(())
}

/// Fork a session into a new one on its host; returns the new session's row, which the gateway's
/// list may not have yet.
#[tauri::command]
async fn code_fork(r: Shared<'_>, id: String, ordinal: Option<u64>, preview: String) -> CmdResult<Value> {
    r.forget_index();
    r.code("code.fork", json!({ "id": id, "ordinal": ordinal, "preview": preview })).await
}

#[tauri::command]
async fn code_trust_folder(r: Shared<'_>, id: String, folder: String) -> CmdResult<()> {
    r.code("code.trust_folder", json!({ "id": id, "folder": folder })).await?;
    Ok(())
}

#[tauri::command]
async fn code_permission_respond(
    r: Shared<'_>,
    request_id: String,
    option_id: Option<String>,
    id: Option<String>,
) -> CmdResult<()> {
    let id = id.ok_or_else(|| CmdError("which session?".into()))?;
    r.code("code.permission", json!({ "id": id, "requestId": request_id, "optionId": option_id })).await?;
    Ok(())
}

#[tauri::command]
async fn code_question_respond(
    r: Shared<'_>,
    request_id: String,
    answers: Value,
    id: Option<String>,
) -> CmdResult<()> {
    let id = id.ok_or_else(|| CmdError("which session?".into()))?;
    r.code("code.question", json!({ "id": id, "requestId": request_id, "answers": answers })).await?;
    Ok(())
}

#[tauri::command]
async fn code_usage(r: Shared<'_>, id: String) -> CmdResult<Value> {
    Ok(r.client.rpc("remote.usage", json!({ "id": id })).await?)
}

#[tauri::command]
async fn session_plan_usage(r: Shared<'_>, id: String) -> CmdResult<Value> {
    Ok(r.client.rpc("remote.session_plan_usage", json!({ "id": id })).await?)
}

#[tauri::command]
async fn code_session_image(r: Shared<'_>, id: String, path: String) -> CmdResult<Value> {
    r.code("code.image", json!({ "id": id, "path": path })).await
}

#[tauri::command]
async fn list_project_files(r: Shared<'_>, session_id: Option<String>) -> CmdResult<Value> {
    match session_id {
        Some(id) => r.code("code.files", json!({ "id": id })).await,
        None => Ok(json!([])),
    }
}

/// The slash commands the session's agent advertises, for the composer's `/` menu. Like the file
/// list, the host answers (names, descriptions, hints only); empty before the agent has any.
#[tauri::command]
async fn list_session_commands(r: Shared<'_>, session_id: Option<String>) -> CmdResult<Value> {
    match session_id {
        Some(id) => r.code("code.commands", json!({ "id": id })).await,
        None => Ok(json!([])),
    }
}

/// Fetch one artifact share for the in-app viewer (Phase 2). The phone has no HTTP route to the
/// gateway, so this goes over the mesh connection it already holds: `remote.share_get` asks the
/// gateway, which relays ONLY the opaque token to the owning node (where expiry/revocation are
/// enforced). The result is normalized to camelCase for the frontend. An RPC failure (host offline)
/// rejects, and the viewer shows an error state with an "open in browser" fallback.
#[tauri::command]
async fn remote_share_fetch(r: Shared<'_>, node_id: String, token: String) -> CmdResult<Value> {
    let v = r.client.rpc("remote.share_get", json!({ "nodeId": node_id, "token": token })).await?;
    Ok(json!({
        "status": v["status"].as_u64().unwrap_or(404),
        "headers": v["headers"].clone(),
        "bodyB64": v["body_b64"].as_str().unwrap_or(""),
    }))
}

/// Tell the client when any network interface's address changes (Wi-Fi to cellular, a VPN
/// coming up), so it checks its connection at once instead of waiting for pings to fail.
fn watch_network(client: RemoteClient) {
    let addrs = || -> BTreeSet<String> {
        if_addrs::get_if_addrs()
            .map(|v| v.into_iter().filter(|i| !i.is_loopback()).map(|i| format!("{}/{}", i.name, i.ip())).collect())
            .unwrap_or_default()
    };
    tauri::async_runtime::spawn(async move {
        let mut last = addrs();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let now = addrs();
            if now != last {
                tracing::info!("network changed");
                last = now;
                client.kick();
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("PATCHBAY_LOG").unwrap_or_else(|_| "info".into()))
        .try_init();

    #[cfg_attr(not(mobile), allow(unused_mut))]
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_remote_platform::init());
    #[cfg(mobile)]
    {
        builder = builder.plugin(tauri_plugin_biometric::init());
    }
    builder
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let (h1, h2) = (app.handle().clone(), app.handle().clone());
            let keys = Arc::new(keystore::SealedKeyStore::new(
                dir.join("keys.json"),
                Box::new(move |v| h1.platform().seal(v)),
                Box::new(move |v| h2.platform().open(v)),
            ));
            let handle = app.handle().clone();
            let sink: client::Sink = Arc::new(move |name: &str, payload: Value| {
                if let Some(r) = handle.try_state::<Arc<Remote>>() {
                    // A chat reply that may have lost events: fetch the gateway's record of it.
                    if name == client::EV_RESYNC
                        && let Some(conv) = payload["topic"].as_str().and_then(|t| t.strip_prefix("chat:"))
                    {
                        let (r, conv) = (r.inner().clone(), conv.to_owned());
                        tauri::async_runtime::spawn(async move { r.resync_chat(&conv).await });
                    }
                    r.on_event(name, payload);
                }
            });
            let client = RemoteClient::new(dir.join("mesh"), keys, sink)?;
            let local = std::fs::read_to_string(dir.join("local.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            app.manage(Arc::new(Remote {
                client: client.clone(),
                app: app.handle().clone(),
                dir,
                channels: Mutex::default(),
                chats: Mutex::default(),
                index: Mutex::default(),
                index_gen: AtomicU64::new(0),
                catalog: Mutex::default(),
                local: Mutex::new(local),
                foreground: AtomicBool::new(true),
                join_notified: Mutex::default(),
                question_notified: Mutex::default(),
                join_action: Mutex::default(),
            }));
            // Join requests come with a Decline button; tapping it reports back.
            let notifications = app.notification();
            let buttons = ActionType::builder(JOIN_ACTIONS)
                .actions(vec![Action::builder("reject", "Decline").build()])
                .build();
            if let Err(e) = notifications.register_action_types(vec![buttons]) {
                tracing::debug!("notification actions: {e}");
            }
            let h = app.handle().clone();
            if let Err(e) = notifications.on_action(move |performed| {
                if let Some(r) = h.try_state::<Arc<Remote>>() {
                    r.on_notification_action(performed);
                }
            }) {
                tracing::debug!("notification actions: {e}");
            }
            tauri::async_runtime::spawn(async move { client.start() });
            watch_network(app.state::<Arc<Remote>>().client.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            remote_status,
            remote_join,
            remote_cancel_join,
            remote_local_network,
            list_native_voices,
            speak_native,
            stop_native,
            dictation_permission,
            dictation_start,
            dictation_stop,
            remote_leave,
            remote_kick,
            remote_set_foreground,
            mesh_approve,
            mesh_reject,
            remote_take_join_action,
            remote_unwatch,
            remote_keep_alive,
            remote_unlock,
            remote_live,
            mesh_status,
            list_providers,
            list_models,
            get_setting,
            set_setting,
            get_preferences,
            set_preferences,
            list_conversations,
            create_conversation,
            remote_chat_node,
            remote_set_chat_node,
            remote_new_session_options,
            remote_list_dirs,
            remote_create_code_session,
            list_library_roles,
            set_session_role,
            apply_session_role,
            update_conversation,
            delete_conversation,
            list_messages,
            switch_branch,
            search_messages,
            send_chat_message,
            regenerate_reply,
            cancel_chat,
            mesh_chat_streams,
            add_attachment_bytes,
            add_attachment_path,
            attachment_thumbnail,
            list_code_sessions,
            list_sidebar_layout,
            update_code_session,
            code_auto_title,
            list_agents,
            host_info,
            get_code_transcript,
            save_code_transcript,
            code_history,
            code_attach,
            code_start,
            code_is_running,
            code_stop,
            code_set_agent,
            code_prompt,
            code_unqueue,
            code_cancel,
            code_cancel_tool,
            code_kill_shell,
            code_send_now,
            code_set_model,
            code_set_mode,
            code_set_permission_mode,
            code_set_config_option,
            code_rewind,
            code_fork,
            code_trust_folder,
            code_permission_respond,
            code_question_respond,
            code_usage,
            session_plan_usage,
            list_project_files,
            list_session_commands,
            code_session_image,
            remote_share_fetch,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Patchbay Remote");
}
