//! Requests from phones (remote members) that use this node as their gateway: the lists they
//! show, chats run here (or on the computer the phone picked) on their behalf, and Code commands
//! passed to each session's host. See
//! docs/design/mobile.md, section 2.

use std::io::Write;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use serde_json::{Value, json};

use crate::chat::{self, ChatEvent};
use crate::mesh::members;
use crate::mesh::remote::{EV_CHAT, Live};
use patchbay_mesh::scope::{Need, Principal, Scope, class_of_call, lexically_under};
use crate::{AppState, MeshRpc, attachments, code_attach_local, prefs, providers, remote_host, spawn_chat};

/// Code commands a phone may send, each naming its session in `id`.
const CODE_METHODS: &[&str] = &[
    "code.start",
    "code.is_running",
    "code.attach",
    "code.history",
    "code.stop",
    "code.prompt",
    "code.cancel",
    "code.cancel_tool",
    "code.kill_shell",
    "code.unqueue",
    "code.send_now",
    "code.set_model",
    "code.set_config_option",
    "code.authenticate",
    "code.set_mode",
    "code.set_permission_mode",
    "code.set_agent",
    "code.rewind",
    "code.fork",
    "code.permission",
    "code.question",
    "code.files",
    "code.commands",
    "code.image",
    "code.auto_title",
];
/// Commands no phone may send, whatever its access: the role library is edited, and a session restarted
/// from its role, on a computer.
const COMPUTER_ONLY: &[&str] = &["save_library_role", "delete_library_role", "restart_session_with_role"];

/// Whether a call names one of [`COMPUTER_ONLY`], directly, with a prefix, or inside `remote.code`.
fn is_computer_only(method: &str, params: &Value) -> bool {
    let m = if method == "remote.code" { params["method"].as_str().unwrap_or_default() } else { method };
    COMPUTER_ONLY.contains(&m.rsplit('.').next().unwrap_or(m))
}

/// Everything an observer (read-only phone) may call: what Central v1 needs. Any other method,
/// including one added later, is refused until it is listed here. `remote.subscribe` is further
/// limited to the index topic (see [`observer_allows`]).
pub(crate) const OBSERVER_METHODS: &[&str] = &[
    "remote.index",
    "remote.session_status",
    "remote.subscribe",
    "remote.unsubscribe",
    "remote.members",
    "remote.leave",
];

/// Whether `from` is limited to [`OBSERVER_METHODS`]. Fails closed: only a phone whose signed
/// record verifies as `remote` gets the full set, so a missing or unverifiable record, or a
/// database error, restricts.
pub(crate) fn is_restricted(db: &crate::db::Db, from: &str) -> bool {
    use crate::mesh::members;
    // The role is re-verified against its signature: a synced row can't raise it by editing.
    !matches!(members::get(db, from), Ok(Some(m))
        if m.is_remote() && !m.is_removed() && matches!(members::verify_record(db, &m), Ok(true)))
}

/// The scope phone `from` acts under, read from the ONE trusted source (`members::trusted_get`: a
/// record that verifies in chain order from this node's own root). A phone whose record is not there
/// (never verified, not synced yet, removed) is refused rather than guessed at; so is a scope this
/// build can't read.
pub(crate) fn scope_of(db: &crate::db::Db, from: &str) -> Result<Scope> {
    let me = db.node_id();
    let rec = members::trusted_get(db, from, &me)?.ok_or_else(|| anyhow!("this device's record isn't verified here yet"))?;
    Scope::from_record(rec.scope.as_deref()).map_err(|e| anyhow!("this device has a limit this Patchbay can't read ({e})"))
}

/// Refuse unless `from` is a phone with full access now: not an observer, and no limit on its record.
pub(crate) fn require_full_access(db: &crate::db::Db, from: &str) -> Result<()> {
    if is_restricted(db, from) || scope_of(db, from)? != Scope::All {
        bail!("this needs a phone with full access");
    }
    Ok(())
}

/// The owner key a phone's creations carry (`phone:<node_id>`): see [`Principal::owner_key`].
pub(crate) fn owner_key(phone: &str) -> String {
    Principal::Phone { node_id: phone.to_owned() }.owner_key()
}

/// The session a call names: `id`, or for `remote.code` the inner `params.id`.
fn session_target<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    if method == "remote.code" { params["params"]["id"].as_str() } else { params["id"].as_str() }
}

/// The conversation a call acts on: exactly the field its handler reads (`update_conversation` takes
/// `id`; the rest `conversationId`), so a call naming two cannot be judged on one and run on the other.
fn conversation_target<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    if method == "remote.update_conversation" { params["id"].as_str() } else { params["conversationId"].as_str() }
}

/// Refuse a call `scope` does not allow. Default deny: a method with no class is refused to every
/// scope but `all`. Ownership reads the `owner_member` the creator stored; a row that is missing
/// (not synced here yet) or has no owner is refused.
pub(crate) fn scope_allows(db: &crate::db::Db, from: &str, scope: &Scope, method: &str, params: &Value) -> Result<()> {
    if is_computer_only(method, params) {
        bail!("roles are edited on a computer, not from a phone");
    }
    if *scope == Scope::All {
        return Ok(());
    }
    let deny = || anyhow!("{method} isn't available with this device's access");
    let class = class_of_call(method, params).ok_or_else(deny)?;
    let mine = owner_key(from);
    // Class Drive and Chat for `own` need the named row to be this phone's.
    let owned_session = |id: Option<&str>| -> Result<()> {
        let id = id.ok_or_else(deny)?;
        (db.code_session_owner(id)?.as_deref() == Some(mine.as_str())).then_some(()).ok_or_else(|| anyhow!("that session isn't yours to change"))
    };
    let owned_chat = |id: Option<&str>| -> Result<()> {
        let id = id.ok_or_else(deny)?;
        (db.conversation_owner(id)?.as_deref() == Some(mine.as_str())).then_some(()).ok_or_else(|| anyhow!("that conversation isn't yours"))
    };
    match scope.need(class) {
        Need::Deny => return Err(deny()),
        Need::Allow => {}
        Need::Owned => match class {
            patchbay_mesh::scope::Class::DriveSession => owned_session(session_target(method, params))?,
            // The list of streams has no one conversation to name: the handler filters it.
            patchbay_mesh::scope::Class::Chat if method == "remote.streams" => {}
            _ => owned_chat(conversation_target(method, params))?,
        },
        // `folders`: the session, or the folder a new one is made in, has to be inside the roots. The
        // gateway can only compare text, so this is the early turn-away; the host canonicalizes.
        Need::InRoots => match class {
            patchbay_mesh::scope::Class::Create => {
                let cwd = params["cwd"].as_str().ok_or_else(deny)?;
                if !lexically_under(scope.roots(), cwd) {
                    bail!("that folder is outside this device's folders");
                }
            }
            // An attachment is judged by who uploaded it, below; a share has no session to judge.
            patchbay_mesh::scope::Class::ReadSession if matches!(method, "remote.thumbnail" | "mesh.file") => {}
            patchbay_mesh::scope::Class::ReadSession if method == "remote.share_get" => return Err(deny()),
            _ => session_in_roots(db, scope, session_target(method, params).ok_or_else(deny)?)?,
        },
    }
    // v1: a `folders` device acts on this computer only (the one it is connected to), so the computer a
    // call names must be this one; a session or folder on another computer is not judged by text here.
    if matches!(scope, Scope::Folders(_)) {
        if let Some(host) = params["host"].as_str().filter(|h| *h != db.node_id()) {
            let _ = host;
            bail!("a limited device can use only the computer it is connected to");
        }
    }
    // v1: a `folders` device is not shown the status of every session, only those its index lists.
    // Nor the chat catalog (providers, models, the default system prompt): it is about chats, which it has none of.
    if matches!(scope, Scope::Folders(_)) && matches!(method, "remote.session_status" | "remote.catalog") {
        return Err(deny());
    }
    // A folder it asks to look into is turned away early when its text is outside the roots.
    if matches!(scope, Scope::Folders(_)) && matches!(method, "remote.list_dirs" | "fs.dirs") {
        if let Some(path) = params["path"].as_str().filter(|p| !p.is_empty()) {
            if !lexically_under(scope.roots(), path) {
                bail!("that folder is outside this device's folders");
            }
        }
    }
    // A limited device never chooses an approval mode: a new session takes the host's preference.
    if method == "remote.create_code_session" || method == "code.create" {
        if !params["permissionMode"].is_null() {
            bail!("a limited device can't choose a session's approval mode");
        }
        // An agent a limited phone may not start is turned away here when it is named; the host decides the rest
        // (an omitted agent means the host's own default, which only the host knows).
        if let Some(id) = params["agent"].as_str() {
            limited_agent_allowed(db, Some(id))?;
        }
    }
    // An existing session on an agent a limited phone may not use is view-only (stop and cancel stay open).
    let code_method = if method == "remote.code" { params["method"].as_str() } else { Some(method) };
    if code_method.is_some_and(|m| view_only_applies(method, m, params)) {
        limited_may_steer(db, session_target(method, params).ok_or_else(deny)?)?;
    }
    // A message it names (a parent to branch from, one to regenerate) must be in the conversation it
    // owns: the history is built by following parents, which would otherwise reach another chat.
    if class == patchbay_mesh::scope::Class::Chat && method != "remote.streams" {
        if let Some(conv) = conversation_target(method, params) {
            for key in ["parentId", "userMessageId", "messageId"] {
                if let Some(msg) = params[key].as_str().filter(|m| !m.is_empty()) {
                    if db.message_conversation(msg)?.as_deref() != Some(conv) {
                        bail!("that message isn't in this conversation");
                    }
                }
            }
        }
    }
    // An attachment is visible to a scoped phone only if it uploaded it, or it is part of a chat the
    // phone can see. One that is neither (a file from a chat it cannot see, one whose link or owner has
    // not synced here yet, a desktop's Code attachment) is refused: absence of a link proves nothing.
    if method == "remote.thumbnail" || method == "mesh.file" {
        let ids = if method == "remote.thumbnail" {
            params["id"].as_str().map(|i| vec![i.to_owned()]).unwrap_or_default()
        } else {
            params["sha"].as_str().map(|h| db.attachment_ids_by_sha(h)).transpose()?.unwrap_or_default()
        };
        // An id or hash that names no attachment here is refused rather than guessed at.
        if ids.is_empty() {
            return Err(deny());
        }
        if !ids.iter().any(|id| attachment_visible(db, from, scope, id).unwrap_or(false)) {
            return Err(anyhow!("that attachment isn't one you can see"));
        }
    }
    // The same rule applies to the files a message or a Code prompt it sends would carry: reusing
    // another chat's attachment would otherwise launder it into a conversation the phone can see.
    let att_ids = match method {
        "remote.chat_send" | "remote.chat_regenerate" | "code.prompt" => &params["attachmentIds"],
        "remote.code" if params["method"] == "code.prompt" => &params["params"]["attachmentIds"],
        _ => &Value::Null,
    };
    for id in att_ids.as_array().map(Vec::as_slice).unwrap_or_default() {
        let id = id.as_str().ok_or_else(deny)?;
        if !attachment_visible(db, from, scope, id)? {
            bail!("that attachment isn't yours to send");
        }
    }
    if method == "remote.subscribe" {
        let topics = params["topics"].as_array().map(Vec::as_slice).unwrap_or_default();
        for t in topics {
            let topic = t["topic"].as_str().ok_or_else(deny)?;
            if topic == crate::mesh::remote::TOPIC_INDEX {
                continue;
            }
            if let Some(session) = topic.strip_prefix("session:") {
                // Reads of a session: allowed exactly when ReadSession is, for `folders` inside its roots.
                match scope.need(patchbay_mesh::scope::Class::ReadSession) {
                    Need::Allow => {}
                    Need::InRoots => session_in_roots(db, scope, session)?,
                    Need::Deny | Need::Owned => return Err(deny()),
                }
            } else if let Some(conv) = topic.strip_prefix("chat:") {
                match scope.need(patchbay_mesh::scope::Class::Chat) {
                    Need::Allow => {}
                    Need::Owned => owned_chat(Some(conv))?,
                    Need::Deny | Need::InRoots => return Err(deny()),
                }
            } else {
                return Err(deny());
            }
        }
    }
    Ok(())
}

/// Whether a `folders` device may reach `session` through this node: the session is hosted HERE and
/// its folder, resolved here, is inside the roots. v1: a session hosted on another computer is not
/// reachable (this node holds only a cached copy of it and cannot resolve its folder; the device
/// can connect to that computer instead), so nothing it is shown rests on text alone.
fn folders_reach(db: &crate::db::Db, roots: &[String], s: &crate::db::CodeSession) -> bool {
    s.host_node.as_deref().is_none_or(|h| h == db.node_id())
        && lexically_under(roots, &s.cwd)
        && crate::confine::confine_to_roots(roots, std::path::Path::new(&s.cwd)).is_ok()
}

/// [`folders_reach`] for a session by id; a session not synced here is not reachable.
pub(crate) fn session_reachable_by_folders(db: &crate::db::Db, roots: &[String], id: &str) -> bool {
    db.get_code_session(id).ok().flatten().is_some_and(|s| folders_reach(db, roots, &s))
}

fn session_in_roots(db: &crate::db::Db, scope: &Scope, id: &str) -> Result<()> {
    let s = db.get_code_session(id)?.ok_or_else(|| anyhow!("that session isn't one this device can reach"))?;
    if folders_reach(db, scope.roots(), &s) {
        Ok(())
    } else {
        bail!("that session isn't in this device's folders, or isn't on this computer")
    }
}

/// Both gateway choke points run this in front of the observer check: unrestricted phones get
/// their scope from the trusted record and are held to it.
pub(crate) fn scope_gate(db: &crate::db::Db, from: &str, method: &str, params: &Value) -> Result<()> {
    let scope = scope_of(db, from)?;
    scope_allows(db, from, &scope, method, params)
}

/// The scopes a host holds a forwarded call to: the phone's own trusted record AND the scope the
/// gateway attested; the more restrictive wins, so each must permit the call (for `folders`, a path
/// has to be under the roots of both). No verified record here (not synced yet, removed, never
/// verified) is an error, attested or not: a gateway's word that the phone has full access is not
/// enough. A call with no phone origin is not a phone's, and has none.
fn host_scopes(db: &crate::db::Db, params: &Value) -> Result<Vec<Scope>> {
    let Some(origin) = params["origin"].as_str() else { return Ok(Vec::new()) };
    let me = db.node_id();
    let record = members::trusted_get(db, origin, &me)?
        .ok_or_else(|| anyhow!("this device's record hasn't synced to this computer yet"))?;
    let own = Scope::from_record(record.scope.as_deref()).map_err(|e| anyhow!("unreadable scope on record ({e})"))?;
    let mut scopes = vec![own];
    if let Some(t) = params["scope"].as_str() {
        scopes.push(Scope::parse(t).map_err(|e| anyhow!("unreadable scope attested ({e})"))?);
    }
    Ok(scopes)
}

/// The root sets a `folders` device is held to on this host for this call (one per scope that is
/// `folders`); empty when nothing confines it to folders.
pub(crate) fn host_root_sets(db: &crate::db::Db, params: &Value) -> Result<Vec<Vec<String>>> {
    Ok(host_scopes(db, params)?.into_iter().filter(|s| matches!(s, Scope::Folders(_))).map(|s| s.roots().to_vec()).collect())
}

/// What a host re-checks for a forwarded call that names a phone in `origin` (see [`host_scopes`]):
/// the class rules of each scope, and for `folders` the real folders: a session's recorded folder, or
/// the folder a new session is made in or a listing looks into, resolved on this computer and found
/// inside the roots (`confine_to_roots`), which catches `..` and links the gateway's text check cannot.
pub(crate) fn host_gate(db: &crate::db::Db, method: &str, params: &Value) -> Result<()> {
    host_gate_canonical(db, method, &mut params.clone())
}

/// [`host_gate`] for a call that goes on to USE the folder it named: the folder in `params` is replaced by
/// the real one `confine_to_roots` resolved, so what is created is what was checked (a link swapped in
/// between the check and the create cannot move it). Only the folder-making calls carry one.
pub(crate) fn host_gate_canonical(db: &crate::db::Db, method: &str, params: &mut Value) -> Result<()> {
    // Every scope judges the folder as it was named; only then is it replaced (a second scope's text check
    // would otherwise be run against the real path, which spells the roots differently).
    let mut real = None;
    for scope in host_scopes(db, params)? {
        let origin = params["origin"].as_str().unwrap_or_default();
        scope_allows(db, origin, &scope, method, params)?;
        if let Scope::Folders(roots) = &scope {
            if let Some(path) = confine_on_host(db, roots, method, params)? {
                real = Some(path);
            }
        }
    }
    if let Some(path) = real.filter(|_| matches!(method, "code.create" | "remote.create_code_session")) {
        params["cwd"] = json!(path);
    }
    Ok(())
}

/// The real folder a folder-naming call resolved to, when it names one.
fn confine_on_host(db: &crate::db::Db, roots: &[String], method: &str, params: &Value) -> Result<Option<String>> {
    use crate::confine::confine_to_roots;
    use patchbay_mesh::scope::Class;
    let outside = |e: anyhow::Error| anyhow!("outside this device's folders: {e:#}");
    match method {
        "code.create" | "remote.create_code_session" => {
            let cwd = params["cwd"].as_str().ok_or_else(|| anyhow!("missing cwd"))?;
            let real = confine_to_roots(roots, std::path::Path::new(crate::gateway::folder_key(cwd))).map_err(outside)?;
            // Windows resolves to `\\?\C:\..`, which git and the agents do not take: the plain form of the same folder.
            let plain = crate::win_path::plain_folder(real).ok_or_else(|| anyhow!("outside this device's folders: that folder has no plain path"))?;
            Ok(Some(plain.to_string_lossy().into_owned()))
        }
        "fs.dirs" | "remote.list_dirs" => match params["path"].as_str().filter(|p| !p.is_empty()) {
            Some(path) => confine_to_roots(roots, std::path::Path::new(path)).map(|_| None).map_err(outside),
            None => Ok(None),
        },
        m => {
            // A call on one session: where the session is, here, not what the gateway's copy says.
            if matches!(class_of_call(m, params), Some(Class::ReadSession | Class::DriveSession))
                && !matches!(m, "remote.thumbnail" | "mesh.file")
            {
                let id = session_target(m, params).ok_or_else(|| anyhow!("missing id"))?;
                let s = db.get_code_session(id)?.ok_or_else(|| anyhow!("that session isn't one this device can reach"))?;
                confine_to_roots(roots, std::path::Path::new(&s.cwd)).map(drop).map_err(outside)?;
            }
            Ok(None)
        }
    }
}

/// Whether the call names a phone that is limited: its trusted record carries a scope, or the
/// gateway attested one. (A call with no phone origin is not.)
pub(crate) fn origin_is_limited(db: &crate::db::Db, params: &Value) -> Result<bool> {
    if params["scope"].is_string() {
        return Ok(true);
    }
    let Some(origin) = params["origin"].as_str() else { return Ok(false) };
    Ok(members::trusted_get(db, origin, &db.node_id())?.is_some_and(|m| m.is_scoped()))
}

/// Put `origin` and the attested `scope` on `params` for a call passed to a host. Whatever the
/// phone sent under those names is discarded first: a phone never supplies either. `all` is
/// attested by no field at all. A host that has not reported scope support is not sent a scoped call.
pub(crate) fn stamp(state: &AppState, from: &str, host: &str, params: &mut Value) -> Result<()> {
    let scope = scope_of(&state.db, from)?;
    if !params.is_object() {
        *params = json!({});
    }
    let obj = params.as_object_mut().expect("object");
    obj.remove("scope");
    obj.insert("origin".into(), json!(from));
    if let Some(t) = scope.to_record() {
        if host != state.mesh.node_id() && !state.mesh.scopes_supported(host) {
            bail!("{} must be updated before a limited phone can do this", state.mesh.member_name(host));
        }
        obj.insert("scope".into(), json!(t));
    }
    Ok(())
}

/// Allow `method` for an observer, or say why not.
pub(crate) fn observer_allows(method: &str, params: &Value) -> Result<()> {
    if !OBSERVER_METHODS.contains(&method) {
        bail!("{method} isn't available to an observer");
    }
    // Session topics stream transcripts and tool output; an observer gets the index only.
    if method == "remote.subscribe" {
        let topics = params["topics"].as_array().map(Vec::as_slice).unwrap_or_default();
        if topics.iter().any(|t| t["topic"].as_str() != Some(crate::mesh::remote::TOPIC_INDEX)) {
            bail!("an observer can only subscribe to the index");
        }
    }
    Ok(())
}

/// Largest attachment a phone may upload.
const MAX_UPLOAD: u64 = 200 * 1024 * 1024;

pub(crate) async fn call(state: &AppState, from: &str, method: &str, p: &Value) -> Result<Value> {
    let s = |k: &str| p[k].as_str().map(str::to_owned).ok_or_else(|| anyhow!("missing {k}"));
    let db = &state.db;
    let restricted = is_restricted(db, from);
    // An observer is held to its allowlist; every other phone to the scope of its trusted record.
    let scope = if restricted {
        observer_allows(method, p)?;
        None
    } else {
        let sc = scope_of(db, from)?;
        scope_allows(db, from, &sc, method, p)?;
        Some(sc)
    };
    let limited = scope.as_ref().filter(|s| **s != Scope::All);
    Ok(match method {
        "remote.index" => {
            let mut v = index(state)?;
            // Replies in progress carry their text and reasoning, and conversations their system
            // prompts; an observer gets the Code session list only.
            if restricted {
                v["streams"] = json!([]);
                v["conversations"] = json!([]);
            } else if let Some(sc) = limited {
                // A scoped phone sees only the conversations it may (`own`: the ones it created).
                let keep = |id: &str| visible_conversation(db, from, sc, id);
                let convs: Vec<Value> = v["conversations"].as_array().cloned().unwrap_or_default();
                v["conversations"] = json!(convs.into_iter().filter(|c| c["id"].as_str().is_some_and(&keep)).collect::<Vec<_>>());
                let streams: Vec<Value> = v["streams"].as_array().cloned().unwrap_or_default();
                v["streams"] = json!(streams.into_iter().filter(|c| c["conversationId"].as_str().is_some_and(&keep)).collect::<Vec<_>>());
                // A `folders` device sees only the sessions in its folders (and what runs in them), and
                // none of the sidebar's groups, whose names say what else exists.
                if let Scope::Folders(roots) = sc {
                    let sessions: Vec<Value> = v["codeSessions"].as_array().cloned().unwrap_or_default();
                    let sessions: Vec<Value> =
                        sessions.into_iter().filter(|s| s["id"].as_str().is_some_and(|id| session_reachable_by_folders(db, roots, id))).collect();
                    if let Some(live) = v["live"].as_object_mut() {
                        let kept: std::collections::HashSet<&str> = sessions.iter().filter_map(|s| s["id"].as_str()).collect();
                        live.retain(|id, _| kept.contains(id.as_str()));
                    }
                    v["codeSessions"] = json!(sessions);
                    v["sidebarLayout"] = json!([]);
                }
            }
            v
        }
        "remote.catalog" => json!({
            "providers": providers::list_with_key_flag(db)?,
            "models": db.list_models()?,
            "defaultModel": db.get_setting("default_model")?,
            "defaultSystemPrompt": prefs::load(db).default_system_prompt,
        }),
        "remote.messages" => json!(db.list_messages(&s("conversationId")?)?),
        "remote.switch_branch" => {
            let leaf = db.latest_leaf(&s("messageId")?)?;
            db.set_active_leaf(&s("conversationId")?, &leaf)?;
            Value::Null
        }
        "remote.create_conversation" => {
            let c = db.create_conversation(p["modelRef"].as_str())?;
            db.set_conversation_owner(&c.id, &owner_key(from))?;
            json!(c)
        }
        "remote.update_conversation" => {
            let id = s("id")?;
            if let Some(pinned) = p["pinned"].as_bool() {
                db.set_conversation_pinned(&id, pinned)?;
            }
            if let Some(archived) = p["archived"].as_bool() {
                db.set_conversation_archived(&id, archived)?;
            }
            db.update_conversation(&id, p["title"].as_str(), p["modelRef"].as_str(), p["systemPrompt"].as_str())?;
            Value::Null
        }
        "remote.chat_send" | "remote.chat_regenerate" => {
            // The phone may pick the computer that makes the call; by default it's this one.
            match p["node"].as_str().filter(|n| !n.is_empty() && *n != state.mesh.node_id()) {
                Some(node) => {
                    if !state.mesh.connected(node) {
                        bail!("{} is offline", state.mesh.member_name(node));
                    }
                    let mut params = p.clone();
                    params["kind"] = json!(method.trim_start_matches("remote.chat_"));
                    params["phone"] = json!(from);
                    // The host re-checks the phone's scope and ownership before it runs the turn (R1).
                    stamp(state, from, node, &mut params)?;
                    params["method"] = json!(method);
                    state.mesh.rpc(node, "chat.run", params).await?;
                }
                None => run_chat_local(state, from, method == "remote.chat_send", p).await?,
            }
            Value::Null
        }
        "remote.chat_cancel" => {
            let conv = s("conversationId")?;
            match state.mesh.streamer_of(&conv).filter(|n| n != state.mesh.node_id()) {
                Some(node) => {
                    let mut params = json!({ "conversationId": conv });
                    stamp(state, from, &node, &mut params)?;
                    state.mesh.rpc(&node, "chat.cancel", params).await?;
                }
                None => state.chat.cancel(&conv),
            }
            Value::Null
        }
        // What every Code session is doing, in the `/api/v1/sessions` envelope (read-only). No
        // parameters: the reply is the same for every caller, so it is cached once; `from` keys the
        // per-member limit.
        "remote.session_status" => state.session_status.serve(state, from).await?,
        "remote.streams" => {
            let all = state.mesh.all_streams();
            json!(match limited {
                Some(sc) => all.into_iter().filter(|s| visible_conversation(db, from, sc, &s.conversation_id)).collect(),
                None => all,
            })
        }
        "remote.transcript" => json!(db.code_transcript(&s("id")?)?),
        "remote.snapshot" => {
            let id = s("id")?;
            let has = db.code_transcript(&id)?.is_some_and(|t| !t.is_empty());
            // `catchUp`: this gateway's own record of the turn has holes, so the session's host
            // adds what happened since its last finished turn (`caughtUp` when it did).
            // `history`: the phone wants a Patchbay-agent session's newest turns from its session file.
            let (attach, caught_up) = attach_any(state, from, &id, p["catchUp"] == true, p["history"] == true).await?;
            json!({ "attach": attach, "hasTranscript": has, "caughtUp": caught_up })
        }
        "remote.code" => forward_code(state, from, p, None).await?,
        "remote.usage" => json!(db.code_usage(&s("id")?)?.view()),
        "remote.session_plan_usage" => json!(crate::session_plan_usage_local(state, &s("id")?)),
        "remote.update_code_session" => {
            let id = s("id")?;
            if let Some(t) = p["title"].as_str() {
                db.set_code_session_title(&id, t, true)?;
            }
            if let Some(pinned) = p["pinned"].as_bool() {
                db.set_code_session_pinned(&id, pinned)?;
            }
            if let Some(archived) = p["archived"].as_bool() {
                crate::archive_code_session_for(state, &id, archived, Some(from)).await?;
            }
            state.session_status.notify_changed();
            Value::Null
        }
        // The role library, for a phone with full access only (class `Privileged`). Without the role texts:
        // the phone picks by name, and this computer sends the text.
        "remote.list_library_roles" => {
            let roles = db.list_library_roles()?;
            json!(roles
                .iter()
                .map(|r| json!({ "id": r.id, "name": r.name, "takeover": r.takeover, "agent": r.agent, "modelRef": r.model_ref }))
                .collect::<Vec<_>>())
        }
        "remote.set_session_role" => {
            let role_id = match &p["roleId"] {
                Value::Null => None,
                Value::String(r) => Some(r.clone()),
                _ => bail!("roleId must be text"),
            };
            crate::roles::set_session_role_for_phone(state, s("id")?, role_id).await?;
            Value::Null
        }
        "remote.apply_session_role" => {
            let takes_over = match &p["takesOver"] {
                Value::Null => None,
                Value::String(t) => Some(t.clone()),
                _ => bail!("takesOver must be text"),
            };
            crate::roles::apply_session_role_for_phone(state, from, s("id")?, s("roleId")?, takes_over).await?;
            Value::Null
        }
        // Starting a Code session on a chosen computer.
        "remote.new_session_options" => on_host_for(state, from, p, "code.new_options").await?,
        "remote.host_info" => on_host_for(state, from, p, "host.info").await?,
        "remote.list_dirs" => on_host_for(state, from, p, "fs.dirs").await?,
        "remote.create_code_session" => on_host_for(state, from, p, "code.create").await?,
        "remote.attach_put" => upload(state, from, p).await?,
        "remote.thumbnail" => {
            let att = db.get_attachment(&s("id")?)?.ok_or_else(|| anyhow!("attachment not found"))?;
            if !std::path::Path::new(&att.path).exists() {
                let scope = scope_of(db, from)?.to_record();
                state.mesh.ensure_file_for(&att.sha256, &att.name, (from, scope.as_deref())).await?;
            }
            json!(tokio::task::spawn_blocking(move || attachments::thumbnail(&att)).await??)
        }
        // Phase 2: an artifact share the phone wants to view. `nodeId` comes from the URL; only
        // the opaque token is forwarded to the owning node, which decides validity. The phone
        // renders the returned bytes in its embedded viewer (or falls back to the system browser).
        "remote.share_get" => {
            let node = s("nodeId")?;
            let token = s("token")?;
            json!(crate::shares::gateway_fetch_for(state, &node, &token, Some(from)).await)
        }
        other => bail!("unknown request {other}"),
    })
}

/// Whether a scoped phone may see conversation `id`: `own` the ones it created, others none.
fn visible_conversation(db: &crate::db::Db, from: &str, scope: &Scope, id: &str) -> bool {
    match scope {
        Scope::All => true,
        Scope::Own => db.conversation_owner(id).ok().flatten().as_deref() == Some(owner_key(from).as_str()),
        _ => false,
    }
}

/// Whether a scoped phone may use attachment `id`: it uploaded it, or a chat it can see carries it.
fn attachment_visible(db: &crate::db::Db, from: &str, scope: &Scope, id: &str) -> Result<bool> {
    if db.attachment_owner(id)?.as_deref() == Some(owner_key(from).as_str()) {
        return Ok(true);
    }
    Ok(db.attachment_conversations(id)?.iter().any(|c| visible_conversation(db, from, scope, c)))
}

/// [`on_host`] for a phone's request: stamped with its `origin` and attested scope, so the host can
/// re-check it (R1).
async fn on_host_for(state: &AppState, from: &str, p: &Value, method: &str) -> Result<Value> {
    let host = p["host"].as_str().ok_or_else(|| anyhow!("missing host"))?.to_owned();
    let mut p = p.clone();
    stamp(state, from, &host, &mut p)?;
    on_host(state, &p, method).await
}

/// Answer a request about the computer named in `host`: here, or passed to it.
pub(crate) async fn on_host(state: &AppState, p: &Value, method: &str) -> Result<Value> {
    let host = p["host"].as_str().ok_or_else(|| anyhow!("missing host"))?;
    if host == state.mesh.node_id() {
        // This node is the host: the same re-check a remote host runs (a no-op without a phone origin).
        let mut p = p.clone();
        host_gate_canonical(&state.db, method, &mut p)?;
        let (p, roots) = (&p, host_root_sets(&state.db, &p)?);
        return match method {
            "code.new_options" => new_session_options_local(state, &roots).await,
            "host.info" => Ok(host_info_local()),
            "code.create" => create_local(state, p).map(|s| json!(s)),
            "fs.dirs" => list_dirs_local(p["path"].as_str(), &roots),
            other => bail!("unknown request {other}"),
        };
    }
    if !state.mesh.connected(host) {
        bail!("{} is offline", state.mesh.member_name(host));
    }
    state.mesh.rpc(host, method, p.clone()).await
}

/// Most recent folders offered when starting a session.
const RECENT_FOLDERS: usize = 12;
/// Most folders one listing returns.
const MAX_DIRS: usize = 500;

/// A folder path without trailing slashes, so `/a/b` and `/a/b/` compare equal. The root stays `/`.
pub(crate) fn folder_key(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    if t.is_empty() && !path.is_empty() { "/" } else { t }
}

/// Whether `list` already holds `path`, ignoring trailing slashes.
fn has_folder(list: &[String], path: &str) -> bool {
    list.iter().any(|f| folder_key(f) == folder_key(path))
}

/// What a phone needs to start a Code session on this computer: the agents installed here,
/// the default one, the home folder to browse from, and folders recent sessions here used.
pub(crate) async fn new_session_options_local(state: &AppState, roots: &[Vec<String>]) -> Result<Value> {
    let prefs = prefs::load(&state.db);
    let paths = prefs.agent_paths.clone();
    let agents = tokio::task::spawn_blocking(move || crate::code::agents::detect_all(&paths)).await?;
    let me = state.mesh.node_id();
    let mut recent: Vec<String> = Vec::new();
    for s in state.db.list_code_sessions()? {
        let here = s.host_node.as_deref().is_none_or(|h| h == me);
        if here && !has_folder(&recent, &s.cwd) && std::path::Path::new(&s.cwd).is_dir() {
            recent.push(s.cwd);
        }
        if recent.len() == RECENT_FOLDERS {
            break;
        }
    }
    // A `folders` device is offered only folders inside its roots, and starts from the first one.
    let mut home = crate::code::agents::home_dir().map(|h| h.to_string_lossy().into_owned());
    if !roots.is_empty() {
        let within = |p: &std::path::Path| roots.iter().all(|set| crate::confine::confine_to_roots(set, p).is_ok());
        recent.retain(|f| within(std::path::Path::new(f)));
        home = roots.iter().flatten().find(|r| within(std::path::Path::new(r))).cloned();
    }
    // Which agents a limited phone may pick (the phone's picker shows only those; the host decides at create).
    let mut agents = serde_json::to_value(agents)?;
    for a in agents.as_array_mut().into_iter().flatten() {
        let ok = a["id"].as_str().and_then(crate::code::agents::AgentKind::parse).is_some_and(crate::code::agents::AgentKind::allowed_for_limited);
        a["allowedForLimited"] = json!(ok);
    }
    Ok(json!({
        "agents": agents,
        "defaultAgent": prefs.default_agent,
        "home": home,
        "recent": recent,
    }))
}

/// Which build runs on this computer, for a session's info dialog: the Patchbay version, the
/// operating system (`std::env::consts::OS`: "macos", "linux", "windows") and the CPU architecture.
pub(crate) fn host_info_local() -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    })
}

/// The folders in `path` (default: home), for picking where a session runs. Only folders, only
/// inside the home folder, and no hidden ones: a phone gets no more of the disk than it needs.
///
/// A `folders` device (`roots`: one set per scope that limits it) lists only inside its roots: with no
/// path it starts at the first root, it cannot step above a root, and `home` names that root.
pub(crate) fn list_dirs_local(path: Option<&str>, roots: &[Vec<String>]) -> Result<Value> {
    use crate::confine::confine_to_roots;
    let real_home = crate::code::agents::home_dir()
        .ok_or_else(|| anyhow!("no home folder"))?
        .canonicalize()?;
    let within = |p: &std::path::Path| roots.iter().all(|set| confine_to_roots(set, p).is_ok());
    // What the listing treats as the top: the home folder, or for a `folders` device its first root
    // that every scope accepts.
    let usable: Vec<std::path::PathBuf> = roots
        .iter()
        .flatten()
        .filter_map(|r| std::path::Path::new(r).canonicalize().ok())
        .filter(|r| r.is_dir() && within(r))
        .fold(Vec::new(), |mut v, r| {
            if !v.contains(&r) {
                v.push(r);
            }
            v
        });
    let home = if roots.is_empty() {
        real_home.clone()
    } else {
        usable.first().cloned().ok_or_else(|| anyhow!("this device has no folder it can list here"))?
    };
    let dir = match path.filter(|p| !p.is_empty()) {
        Some(p) => {
            // Named by a phone or a mesh peer: judged before the canonicalize that would touch it.
            crate::refuse_foreign_path(&home, std::path::Path::new(p), "that folder", &patchbay_agent::OsLinks)?;
            std::path::Path::new(p).canonicalize()?
        }
        None => home.clone(),
    };
    // A `folders` device browses inside its roots instead of the home folder (a root need not be in it).
    if roots.is_empty() && !dir.starts_with(&real_home) {
        bail!("only folders inside your home folder can be listed");
    }
    for set in roots {
        confine_to_roots(set, &dir)?;
    }
    let mut dirs: Vec<String> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.metadata().is_ok_and(|m| m.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    dirs.sort_by_key(|n| n.to_lowercase());
    let truncated = dirs.len() > MAX_DIRS;
    dirs.truncate(MAX_DIRS);
    // On Windows `canonicalize` spells these verbatim (`\\?\C:\Users\x`). The picker appends `/name`
    // to open a subfolder, and a verbatim path takes no `/` ("syntax is incorrect", os error 123); the
    // folder it hands back as a session's cwd would be verbatim too. Show the plain form of the same
    // folder; keep the verbatim one only when no plain path names it.
    let shown = |p: &std::path::Path| {
        crate::win_path::plain_folder(p.to_path_buf()).unwrap_or_else(|| p.to_path_buf()).to_string_lossy().into_owned()
    };
    // Above a root there is nothing to show a `folders` device: it stops at its roots.
    let parent = (dir != home)
        .then(|| dir.parent().filter(|p| roots.is_empty() || within(p)).map(shown))
        .flatten();
    let mut out = json!({
        "path": shown(&dir),
        "parent": parent,
        "home": shown(&home),
        "dirs": dirs,
        "truncated": truncated,
    });
    // The folders it may use: those of its first set that every set accepts, never one only the host's
    // record (or only the gateway's attestation) allows.
    if !roots.is_empty() {
        out["roots"] = json!(usable.iter().map(|r| shown(r)).collect::<Vec<_>>());
    }
    Ok(out)
}

/// A new Code session hosted on this computer, for a phone.
pub(crate) fn create_local(state: &AppState, p: &Value) -> Result<crate::db::CodeSession> {
    let cwd = p["cwd"].as_str().ok_or_else(|| anyhow!("missing cwd"))?;
    let limited = origin_is_limited(&state.db, p)?;
    if !p["permissionMode"].is_null() && limited {
        bail!("a limited device can't choose a session's approval mode");
    }
    // Resolve the agent once and hand that exact value to session creation, so a default changed in
    // between can't swap in a disallowed one.
    let agent = if limited {
        Some(effective_limited_agent(&state.db, p["agent"].as_str())?)
    } else {
        p["agent"].as_str().map(str::to_owned)
    };
    let s = crate::create_code_session_local(state, cwd, p["modelRef"].as_str(), agent, p["permissionMode"].as_str())?;
    // A phone that asked owns the session (`own` may drive only what it created).
    if let Some(origin) = p["origin"].as_str() {
        state.db.set_code_session_owner(&s.id, &owner_key(origin))?;
    }
    Ok(s)
}

/// Whether a phone limited to a scope may start a session with `agent` (`None`: this computer's default agent).
/// David's decision (row pb-20261202-16, 2026-12-04): see [`crate::code::agents::AgentKind::allowed_for_limited`].
/// The host is where this is decided; the gateway only turns an explicit choice away early.
pub(crate) fn limited_agent_allowed(db: &crate::db::Db, agent: Option<&str>) -> Result<()> {
    effective_limited_agent(db, agent).map(|_| ())
}

/// What a limited phone was refused for an agent it may not use: one error type for creating, forking and driving.
#[derive(Debug)]
pub(crate) struct LimitedAgentRefused(String);

impl std::fmt::Display for LimitedAgentRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LimitedAgentRefused {}

impl LimitedAgentRefused {
    fn start(kind: crate::code::agents::AgentKind) -> anyhow::Error {
        let list = crate::code::agents::AgentKind::allowed_for_limited_list();
        anyhow::Error::new(Self(format!("{} can't be used from a limited phone; choose {list}", kind.label())))
    }

    fn default_agent() -> anyhow::Error {
        let list = crate::code::agents::AgentKind::allowed_for_limited_list();
        anyhow::Error::new(Self(format!("this computer's default agent can't be used from a limited phone; choose {list}")))
    }

    fn view_only(kind: crate::code::agents::AgentKind) -> anyhow::Error {
        anyhow::Error::new(Self(format!(
            "this session runs {}, which can't be used from a limited phone: you can view it, stop it or cancel its work, nothing else",
            kind.label()
        )))
    }
}

/// The agent id a limited phone's session will use (the named one, else this computer's default), or
/// the refusal. Callers create the session with the returned id, not a second read of the default.
pub(crate) fn effective_limited_agent(db: &crate::db::Db, agent: Option<&str>) -> Result<String> {
    use crate::code::agents::AgentKind;
    match agent {
        Some(id) => {
            let kind = AgentKind::parse(id).ok_or_else(|| anyhow!("unknown coding agent {id}"))?;
            if !kind.allowed_for_limited() {
                return Err(LimitedAgentRefused::start(kind));
            }
            Ok(id.to_owned())
        }
        None => {
            let default = prefs::load(db).default_agent;
            if !AgentKind::parse(&default).is_some_and(AgentKind::allowed_for_limited) {
                return Err(LimitedAgentRefused::default_agent());
            }
            Ok(default)
        }
    }
}

/// What a limited phone may still do in an EXISTING session whose stored agent is not on the allowed list (David, row
/// pb-20261202-16, 'DAVID DECIDED 2026-12-05 view only'): view it, stop it, cancel its work. An ALLOW list on purpose:
/// every other Code command (a future one included) is refused for such a session until someone lists it here. `code.fork`
/// is not here and not refused here either: the host's `code.fork` judges it on the row it forks from.
pub(crate) const VIEW_ONLY_CODE_METHODS: &[&str] = &[
    "code.is_running",
    "code.attach",
    "code.history",
    "code.stop",
    "code.cancel",
    "code.cancel_tool",
    "code.kill_shell",
    "code.files",
    "code.commands",
];

/// Whether `code_method` (a session command) is judged by the view-only rule here.
fn view_only_applies(method: &str, code_method: &str, params: &Value) -> bool {
    use patchbay_mesh::scope::Class;
    code_method.starts_with("code.")
        && code_method != "code.fork"
        && !VIEW_ONLY_CODE_METHODS.contains(&code_method)
        && matches!(class_of_call(method, params), Some(Class::ReadSession | Class::DriveSession | Class::Privileged))
}

/// A limited phone may steer session `id` only if its STORED agent kind is on the allowed list. Judged on the row of the
/// computer running the check (the host's own, for a call a gateway passed on). A session this computer has no row for
/// is refused: nothing says which agent it runs.
pub(crate) fn limited_may_steer(db: &crate::db::Db, id: &str) -> Result<()> {
    let s = db.get_code_session(id)?.ok_or_else(|| anyhow!("that session isn't one this device can reach"))?;
    limited_may_steer_row(&s)
}

/// [`limited_may_steer`] on a row already loaded: what a start judges, on the row it launches from.
pub(crate) fn limited_may_steer_row(s: &crate::db::CodeSession) -> Result<()> {
    use crate::code::agents::AgentKind;
    let kind = AgentKind::parse(&s.agent).ok_or_else(|| anyhow!("unknown coding agent {}", s.agent))?;
    if kind.allowed_for_limited() { Ok(()) } else { Err(LimitedAgentRefused::view_only(kind)) }
}

/// Conversations, Code sessions with what each is doing now, the Code sidebar's layout of groups
/// and folders, and the replies streaming.
pub(crate) fn index(state: &AppState) -> Result<Value> {
    let sessions = state.db.list_code_sessions()?;
    let live = live_map(state, &sessions);
    Ok(json!({
        "conversations": state.db.list_conversations()?,
        "codeSessions": sessions,
        "sidebarLayout": state.db.list_sidebar_layout()?,
        "live": live,
        "streams": state.mesh.all_streams(),
    }))
}

/// What the session list shows for each Code session: the events this node has seen, corrected for
/// the sessions hosted here by the agent manager, which knows better. A phone gets it with the
/// index; a desktop window gets it from `code_live` so a session it has not opened yet still shows
/// whether its agent runs and is mid-turn.
pub(crate) fn live_map(
    state: &AppState,
    sessions: &[crate::db::CodeSession],
) -> std::collections::HashMap<String, Live> {
    let mut live = state.mesh.live();
    // Sessions hosted here: the agent manager knows better than the events seen so far.
    let me = state.mesh.node_id().to_owned();
    let prefs = crate::prefs::load(&state.db);
    let now = crate::code::plan_limits::now();
    for s in sessions.iter().filter(|s| s.host_node.as_deref().is_none_or(|h| h == me)) {
        let limit = crate::session_limit(state, &prefs, s, now);
        let running = state.code.is_running(&s.id);
        let l = live.entry(s.id.clone()).or_insert_with(Live::default);
        if !running {
            *l = Live { status: "exited".into(), last: l.last, ..Live::default() };
        }
        l.limited = limit.is_some();
        l.limited_until = limit.and_then(crate::code::session_limit::SessionLimit::until_ms);
        l.limit_reason = limit.map(|l| l.reason);
        if !running {
            continue;
        }
        let agents = state.live.lock().unwrap();
        if l.status.is_empty() || l.status == "exited" {
            l.status = "ready".into();
        }
        l.busy = state.code.is_busy(&s.id);
        l.permissions = agents.get(&s.id).map(|a| a.permissions.iter().map(|(r, _)| r.clone()).collect()).unwrap_or_default();
        l.questions = agents.get(&s.id).map(|a| a.questions.iter().map(|(r, _)| r.clone()).collect()).unwrap_or_default();
    }
    live
}

/// What the session list shows for the sessions this node hosts. A gateway that lost its link to
/// this node asks for it when the link returns: the events it missed may have changed any of it
/// (a permission request opened or answered, a turn ended).
pub(crate) fn live_hosted_here(state: &AppState) -> Result<Value> {
    let me = state.mesh.node_id().to_owned();
    let sessions: Vec<_> =
        state.db.list_code_sessions()?.into_iter().filter(|s| s.host_node.as_deref().is_none_or(|h| h == me)).collect();
    let mut live = live_map(state, &sessions);
    let hosted: std::collections::HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    live.retain(|id, _| hosted.contains(id.as_str()));
    Ok(json!(live))
}

/// Longest a chat turn passed from a gateway waits for what it needs to sync here.
const SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run a phone's chat turn here (`send`: a new message, else a regenerate). A turn passed from
/// its gateway may arrive before the new conversation or attachments do, so it waits for them.
pub(crate) async fn run_chat_local(state: &AppState, phone: &str, send: bool, p: &Value) -> Result<()> {
    let s = |k: &str| p[k].as_str().map(str::to_owned).ok_or_else(|| anyhow!("missing {k}"));
    let conv = s("conversationId")?;
    let attachment_ids: Vec<String> = serde_json::from_value(p["attachmentIds"].clone()).unwrap_or_default();
    let user_message = if send { None } else { Some(s("userMessageId")?) };
    let db = &state.db;
    // A scoped phone's turn is judged by who owns the conversation, which arrives with the row.
    let limited = p["scope"].is_string();
    let ready = || -> Result<bool> {
        Ok(db.get_conversation(&conv)?.is_some()
            && (!limited || db.conversation_owner(&conv)?.is_some())
            && attachment_ids.iter().all(|a| db.get_attachment(a).ok().flatten().is_some())
            && (!limited
                || attachment_ids.iter().all(|a| {
                    db.attachment_owner(a).ok().flatten().is_some() || db.attachment_conversations(a).is_ok_and(|c| !c.is_empty())
                }))
            && user_message.as_ref().is_none_or(|m| db.path_to(&conv, m).is_ok_and(|path| !path.is_empty())))
    };
    let deadline = std::time::Instant::now() + SYNC_WAIT;
    while !ready()? && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // Forwarded from a gateway: re-check against the phone's own trusted record and the scope the
    // gateway attested (a no-op for a turn run on the gateway itself, which `gateway::call` judged).
    if let Some(m) = p["method"].as_str().filter(|_| p["origin"].is_string()) {
        host_gate(&state.db, m, p)?;
    }
    let turn = match user_message {
        None => {
            let parent = p.get("parentId").filter(|v| !v.is_null()).map(|v| v.as_str().filter(|x| !x.is_empty()).map(str::to_owned));
            chat::Turn::Message { text: s("text")?, attachment_ids, parent }
        }
        Some(user_message_id) => chat::Turn::Regenerate { user_message_id },
    };
    let effort = p["reasoningEffort"].as_str().map(str::to_owned);
    spawn_chat(state, conv.clone(), s("modelRef")?, turn, effort, show_here(state, phone, &conv));
    Ok(())
}

/// A reply run here for a phone also shows in this node's own window, credited to the phone.
fn show_here(state: &AppState, phone: &str, conv: &str) -> chat::ChatSink {
    let (emit, phone, conv) = (state.emit.clone(), phone.to_owned(), conv.to_owned());
    let label = format!("this computer, for {}", state.mesh.member_name(&phone));
    Arc::new(move |ev: ChatEvent| {
        let payload = json!({ "conversationId": conv, "streamer": phone, "streamerName": label, "event": ev });
        emit(EV_CHAT, payload);
    })
}

/// What a window opening the session needs, from wherever it runs. `history`: with `catch_up`, a
/// Patchbay-agent session's newest turns come from its session file, read where the session runs.
async fn attach_any(state: &AppState, from: &str, id: &str, catch_up: bool, history: bool) -> Result<(Value, bool)> {
    let offline = json!({ "running": false, "busy": false, "events": [], "offline": true });
    Ok(match remote_host(state, id) {
        // Hosted here: the same catch-up the host gives a gateway, so a phone gets the session file's
        // turns whichever computer it goes through.
        Ok(None) if catch_up => {
            let (st, id) = (state.clone(), id.to_owned());
            (tokio::task::spawn_blocking(move || crate::code_attach_catch_up(&st, &id, history)).await?, true)
        }
        Ok(None) => (code_attach_local(state, id), false),
        Ok(Some(host)) if state.mesh.connected(&host) => {
            // The host's own event ring holds its turn whole, which this gateway's may not (its
            // link to the host dropped, or it started after the turn did). The answer then
            // carries the events since the last finished turn, and the host's point to continue from.
            let mut p = json!({ "id": id, "catchUp": catch_up, "history": catch_up && history });
            // On the phone's behalf: the host judges it like a direct `remote.code` attach (R1).
            stamp(state, from, &host, &mut p)?;
            match state.mesh.rpc(&host, "code.attach", p).await {
                // An older host ignores the request and answers without a point.
                Ok(v) => {
                    let caught = catch_up && v.get("point").is_some();
                    (v, caught)
                }
                Err(_) => (offline, false),
            }
        }
        _ => (offline, false),
    })
}

/// Why a phone may not send Code `method`, or `None`. The allowlist is the one place a phone's
/// reach into Code is decided.
fn phone_code_method(method: &str) -> Option<String> {
    (!CODE_METHODS.contains(&method)).then(|| format!("{method} isn't available to a phone"))
}

/// Run a Code command here when this node hosts the session, else pass it to the host.
pub(crate) async fn forward_code(
    state: &AppState,
    from: &str,
    p: &Value,
    role_title: Option<&str>,
) -> Result<Value> {
    let method = p["method"].as_str().ok_or_else(|| anyhow!("missing method"))?;
    if let Some(why) = phone_code_method(method) {
        bail!("{why}");
    }
    let mut params = p["params"].clone();
    let id = params["id"].as_str().ok_or_else(|| anyhow!("missing id"))?.to_owned();
    let host = remote_host(state, &id).map_err(|e| anyhow!(e.0))?;
    // The phone shows its own prompts; every other window shows them as the phone's. The scope is
    // the gateway's reading of the phone's record, never what the phone sent (R1).
    stamp(state, from, host.as_deref().unwrap_or(state.mesh.node_id()), &mut params)?;
    // Only apply_session_role can add this metadata to a phone's prompt.
    let fields = params.as_object_mut().expect("stamped params");
    fields.remove("roleTitle");
    if let Some(title) = role_title {
        fields.insert("roleTitle".into(), json!(title));
    }
    match host {
        Some(host) => {
            if method == "code.attach" && !state.mesh.connected(&host) {
                return Ok(json!({ "running": false, "busy": false, "events": [], "offline": true }));
            }
            // A browser sign-in waits for the user.
            if method == "code.authenticate" {
                return state.mesh.rpc_long(&host, method, params).await;
            }
            state.mesh.rpc(&host, method, params).await
        }
        None => {
            use crate::mesh::RpcHandler;
            MeshRpc { state: state.clone() }.call(from.to_owned(), method.to_owned(), params).await
        }
    }
}

/// One chunk of an attachment from a phone; the last one stores it like a picked file.
async fn upload(state: &AppState, from: &str, p: &Value) -> Result<Value> {
    let id = p["uploadId"].as_str().unwrap_or_default();
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("bad upload id");
    }
    let name = p["name"].as_str().unwrap_or("attachment").to_owned();
    let offset = p["offset"].as_u64().unwrap_or(0);
    let data = base64::engine::general_purpose::STANDARD.decode(p["data"].as_str().unwrap_or_default())?;
    let dir = state.data_dir.join("uploads");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(id);
    let have = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if have != offset {
        bail!("upload chunk out of order (have {have} bytes, chunk starts at {offset})");
    }
    if offset + data.len() as u64 > MAX_UPLOAD {
        let _ = std::fs::remove_file(&path);
        bail!("attachment too large");
    }
    std::fs::OpenOptions::new().create(true).append(true).open(&path)?.write_all(&data)?;
    if !p["done"].as_bool().unwrap_or(false) {
        return Ok(Value::Null);
    }
    let bytes = std::fs::read(&path)?;
    let _ = std::fs::remove_file(&path);
    let (db, data_dir) = (state.db.clone(), state.data_dir.clone());
    let att = tokio::task::spawn_blocking(move || attachments::ingest(&db, &data_dir, &name, &bytes)).await??;
    // The uploader is who may use it before a message carries it.
    state.db.set_attachment_owner(&att.id, &owner_key(from))?;
    Ok(json!(att))
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_phone_method_reaches_scheduled_tasks() {
        assert!(super::CODE_METHODS.iter().all(|m| !m.contains("schedul")));
        assert_eq!(
            super::phone_code_method("scheduled_take_over").as_deref(),
            Some("scheduled_take_over isn't available to a phone")
        );
    }

    use super::*;

    #[test]
    fn recent_folders_ignore_trailing_slash() {
        let list = vec!["/home/me/inkstash/".to_owned()];
        assert!(has_folder(&list, "/home/me/inkstash"));
        assert!(has_folder(&list, "/home/me/inkstash//"));
        assert!(!has_folder(&list, "/home/me/ink"));
        assert!(has_folder(&["/".to_owned()], "/"));
    }
}

#[cfg(test)]
mod observer_tests {
    use super::*;

    /// Every `"remote.x"` / `"mesh.x"` method name the phone-facing code mentions.
    fn methods_in(src: &str) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        for part in src.split('"').skip(1).step_by(2) {
            let ok = |c: char| c.is_ascii_lowercase() || c == '_' || c == '.';
            if (part.starts_with("remote.") || part.starts_with("mesh.")) && part.chars().all(ok) && !part.ends_with('.') {
                out.insert(part.to_owned());
            }
        }
        out
    }

    /// The whole method table: the gateway's `call`, the phone transport's `remote_rpc`, and the
    /// Code commands. An observer gets exactly `OBSERVER_METHODS`; a method added to either
    /// table later is refused until someone lists it, because the policy is an allowlist.
    #[test]
    fn an_observer_is_refused_every_method_but_its_allowlist() {
        let mut table = methods_in(include_str!("gateway.rs").split("#[cfg(test)]").next().unwrap());
        let node = include_str!("mesh/node.rs");
        let rpc = node.split("fn remote_rpc").nth(1).unwrap().split("fn plan_subscribe").next().unwrap();
        table.extend(methods_in(rpc));
        table.insert("mesh.file".into());
        table.extend(CODE_METHODS.iter().map(|m| format!("remote.code:{m}")));
        assert!(table.len() > 30, "scan found too little of the table: {table:?}");
        let params = json!({ "topics": [{ "topic": "index" }] });
        for m in &table {
            let allowed = OBSERVER_METHODS.contains(&m.as_str());
            assert_eq!(observer_allows(m, &params).is_ok(), allowed, "{m}");
        }
        // Every allowlisted name is a real method, not a typo that is silently never reachable.
        for m in OBSERVER_METHODS {
            assert!(table.contains(*m), "{m} is allowlisted but not in the method table");
        }
        assert!(observer_allows("remote.code", &Value::Null).is_err());
        assert!(observer_allows("remote.future_method", &Value::Null).is_err());
        assert!(observer_allows("remote.subscribe", &json!({ "topics": [{ "topic": "session:1" }] })).is_err());
        assert!(observer_allows("remote.subscribe", &json!({ "topics": [{ "topic": "index" }, { "topic": "chat:1" }] })).is_err());
    }

    /// Default deny for scoped phones: every method the phone-facing code answers has a class, so a
    /// method added later cannot reach a scoped phone before someone decides what it is. (An
    /// unclassed method is refused to every scope but `all`.)
    #[test]
    fn every_phone_method_has_a_class() {
        use patchbay_mesh::scope::{class_of_call, code_class};
        let mut table = methods_in(include_str!("gateway.rs").split("#[cfg(test)]").next().unwrap());
        let node = include_str!("mesh/node.rs");
        let rpc = node.split("fn remote_rpc").nth(1).unwrap().split("fn plan_subscribe").next().unwrap();
        table.extend(methods_in(rpc));
        table.insert("mesh.file".into());
        table.remove("remote.code"); // classed by its inner command, below
        table.remove("remote.chat_"); // a prefix the code trims, not a method
        assert!(table.len() > 25, "scan found too little of the table: {table:?}");
        for m in &table {
            assert!(class_of_call(m, &Value::Null).is_some(), "{m} has no class");
        }
        for m in CODE_METHODS {
            assert!(code_class(m).is_some(), "{m} has no class");
            let call = json!({ "method": m });
            assert!(class_of_call("remote.code", &call).is_some(), "remote.code:{m}");
        }
        // The table names no Code command a phone cannot send.
        for m in ["code.import", "code.take_over", "code.move", "remote.future_method", "code.future"] {
            assert!(class_of_call(m, &Value::Null).is_none(), "{m} must stay unclassed");
        }
        // A scoped phone is refused an unclassed method, and `all` is not.
        let dir = crate::test_support::TestDir::new("pb", "gw");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        assert!(scope_allows(&db, "p", &Scope::Own, "remote.future_method", &Value::Null).is_err());
        assert!(scope_allows(&db, "p", &Scope::Read, "remote.code", &json!({ "method": "code.future" })).is_err());
        assert!(scope_allows(&db, "p", &Scope::All, "remote.future_method", &Value::Null).is_ok());
    }

    /// David, row pb-20261202-16, 'DAVID DECIDED 2026-12-05 view only': EVERY Code command a phone can send is classified for
    /// an existing session on a disallowed agent: viewing, stopping and cancelling are open, the fork is judged by the
    /// host's `code.fork`, everything else is refused. A new command fails here until someone decides (the same shape as
    /// `OBSERVER_METHODS`).
    #[test]
    fn every_code_command_is_classified_for_a_view_only_session() {
        #[derive(PartialEq, Debug)]
        enum Is {
            View,
            Fork,
            Refused,
        }
        use Is::*;
        let table = [
            ("code.start", Refused),
            ("code.is_running", View),
            ("code.attach", View),
            ("code.history", View),
            ("code.stop", View),
            ("code.prompt", Refused),
            ("code.cancel", View),
            ("code.cancel_tool", View),
            ("code.kill_shell", View),
            ("code.unqueue", Refused),
            ("code.send_now", Refused),
            ("code.set_model", Refused),
            ("code.set_config_option", Refused),
            ("code.authenticate", Refused),
            ("code.set_mode", Refused),
            ("code.set_permission_mode", Refused),
            ("code.set_agent", Refused),
            ("code.rewind", Refused),
            ("code.fork", Fork),
            ("code.permission", Refused),
            ("code.question", Refused),
            ("code.files", View),
            ("code.commands", View),
            ("code.image", Refused),
            ("code.auto_title", Refused),
        ];
        // The table names exactly the commands a phone may send, and exactly the allow list as View.
        let mut named: Vec<&str> = table.iter().map(|(m, _)| *m).collect();
        let mut sent: Vec<&str> = CODE_METHODS.to_vec();
        named.sort_unstable();
        sent.sort_unstable();
        assert_eq!(named, sent, "a Code command was added or removed: classify it for a view-only session");
        let mut view: Vec<&str> = table.iter().filter(|(_, c)| *c == View).map(|(m, _)| *m).collect();
        let mut allow: Vec<&str> = VIEW_ONLY_CODE_METHODS.to_vec();
        view.sort_unstable();
        allow.sort_unstable();
        assert_eq!(view, allow);

        let dir = crate::test_support::TestDir::new("pb", "gw-view");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let sid = db.create_code_session("/tmp", None, "claude-code", "default").unwrap().id;
        db.set_code_session_owner(&sid, &owner_key("p")).unwrap();
        for (m, class) in &table {
            for (method, params) in [
                ("remote.code", json!({ "method": m, "params": { "id": sid } })),
                (*m, json!({ "id": sid, "origin": "p" })),
            ] {
                let got = scope_allows(&db, "p", &Scope::Own, method, &params);
                match class {
                    View | Fork => assert!(got.is_ok(), "{m} via {method}: {got:?}"),
                    Refused => assert!(got.is_err(), "{m} via {method} is open on a view-only session"),
                }
            }
        }
        // The same commands on a session whose agent is allowed are not refused for their agent.
        let ok = db.create_code_session("/tmp", None, "grok", "default").unwrap().id;
        db.set_code_session_owner(&ok, &owner_key("p")).unwrap();
        for (m, class) in &table {
            if *class == Refused && matches!(class_of_call(m, &Value::Null), Some(patchbay_mesh::scope::Class::DriveSession)) {
                scope_allows(&db, "p", &Scope::Own, "remote.code", &json!({ "method": m, "params": { "id": ok } }))
                    .unwrap_or_else(|e| panic!("{m} on an allowed agent: {e:#}"));
            }
        }
    }

    /// The gateway's own early check, by text alone (the host's canonical check is separate): a folder
    /// outside the roots, or reached through `..`, is turned away before anything is forwarded.
    #[test]
    fn the_gateway_turns_a_folder_outside_the_roots_away_by_its_text() {
        let dir = crate::test_support::TestDir::new("pb", "gw");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let scope = Scope::Folders(vec!["/srv/proj".into()]);
        let me = db.node_id();
        let call = |m: &str, k: &str, v: &str| scope_allows(&db, "p", &scope, m, &json!({ k: v, "host": me }));
        for (m, k) in [("remote.create_code_session", "cwd"), ("remote.list_dirs", "path")] {
            assert!(call(m, k, "/srv/proj/sub").is_ok(), "{m} inside");
            for outside in ["/srv", "/srv/proj2", "/srv/proj/../other", "/srv/proj/./x", "relative"] {
                assert!(call(m, k, outside).is_err(), "{m} {outside:?}");
            }
        }
        assert!(scope_allows(&db, "p", &scope, "remote.create_code_session", &json!({ "host": me })).is_err(), "no folder named");
        assert!(scope_allows(&db, "p", &scope, "remote.create_code_session", &json!({ "host": "elsewhere", "cwd": "/srv/proj/x" })).is_err(), "another computer");
    }
    /// The standalone-role commands: a limited phone and an observer are refused every one of them, by name and
    /// through the Code wrapper. A phone with full access may list the roles, set one and apply one; it may not
    /// save, delete or restart, under any spelling, and none of the six passes as a Code command.
    #[test]
    fn the_session_role_commands_are_refused_to_limited_phones_and_observers() {
        let names = [
            "list_library_roles",
            "save_library_role",
            "delete_library_role",
            "set_session_role",
            "apply_session_role",
            "restart_session_with_role",
        ];
        let dir = crate::test_support::TestDir::new("pb", "gw-roles");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        for n in ["list_library_roles", "set_session_role", "apply_session_role"] {
            assert_eq!(class_of_call(&format!("remote.{n}"), &Value::Null), Some(patchbay_mesh::scope::Class::Privileged), "{n}");
        }
        for n in names {
            for m in [n.to_owned(), format!("remote.{n}"), format!("code.{n}")] {
                assert!(!OBSERVER_METHODS.contains(&m.as_str()) && !VIEW_ONLY_CODE_METHODS.contains(&m.as_str()), "{m} was allow-listed");
                assert!(observer_allows(&m, &Value::Null).is_err(), "{m} reaches an observer");
                for scope in [Scope::Own, Scope::Read, Scope::Folders(vec!["/".into()])] {
                    assert!(scope_allows(&db, "p", &scope, &m, &json!({ "id": "x", "sessionId": "x" })).is_err(), "{m} reaches a scoped phone");
                    let wrapped = json!({ "method": m, "params": { "id": "x" } });
                    assert!(scope_allows(&db, "p", &scope, "remote.code", &wrapped).is_err(), "{m} via remote.code reaches a scoped phone");
                }
                assert!(phone_code_method(&m).is_some(), "{m} is a Code command a phone may send");
                let editing = matches!(n, "save_library_role" | "delete_library_role" | "restart_session_with_role");
                assert_eq!(scope_allows(&db, "p", &Scope::All, &m, &json!({ "id": "x" })).is_err(), editing, "{m} with full access");
                if editing {
                    let wrapped = json!({ "method": m, "params": { "id": "x" } });
                    assert!(scope_allows(&db, "p", &Scope::All, "remote.code", &wrapped).is_err(), "{m} via remote.code with full access");
                }
            }
        }
    }
}
