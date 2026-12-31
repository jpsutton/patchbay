pub mod api;
mod attachments;
mod chat;
mod claude_auth;
mod confine;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use claude_auth::run_keychain_worker;
mod chatgpt_auth;
mod chatgpt_fence;
mod grok_auth;
mod grok_bot;
mod antigravity_auth;
mod anthropic_profile;
mod code;
mod db;
mod deep_link;
#[cfg(feature = "desktop")]
mod daemon_link;
#[cfg(feature = "desktop")]
mod desktop;
#[cfg(feature = "desktop")]
mod folder_scan;
pub mod fd_limit;
mod file_transfer;
mod files;
mod gateway;
mod handoff;
mod held;
pub mod ipc;
pub mod owner_file;
mod mesh;
pub mod net_bind;
pub mod panic_log;
#[cfg(all(feature = "desktop", target_os = "linux"))]
mod portal_shortcuts;
mod pipes;
mod prefs;
mod providers;
mod scheduler;
mod secret_vault;
pub mod shares;
mod session_status;
mod speech;
mod roles;
mod teams;
mod transcript_search;
mod terminal;
mod usage;
mod win_path;
pub mod web_token;
pub mod windows_service;
pub mod browser_access;
pub mod agent_messaging;
mod turn_failure;
mod usage_reset;
pub mod web;
#[cfg(test)]
mod agent_live_tests;
#[cfg(test)]
mod smoke_tests;
#[cfg(test)]
mod mesh_app_tests;
#[cfg(test)]
mod test_support;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use crate::api::Chan;

use crate::chat::{ChatEvent, ChatManager};
use crate::code::CodeManager;
use crate::code::acp::AgentCmd;
use crate::db::{
    Attachment, ChatUsageRow, CodeSession, CodeUsageRow, Conversation, Db, McpServer, Message, Model,
    PermissionRule, Prompt, Provider, SearchHit, SidebarEntry, new_id,
};
use crate::mesh::Mesh;
use crate::roles::{apply_session_role, delete_library_role, list_library_roles, restart_session_with_role, save_library_role, set_session_role};
use crate::teams::{team_board, team_decision_answer, team_item_brief_set, team_restart_member, delete_role, delete_template, save_role, save_template, team_session_roles, create_team, list_roles, list_team_templates, list_teams, team_archive, team_attach, team_detach, team_detail};
use crate::terminal::{TermEvent, TerminalManager};

/// Everything commands share. Cheap to clone (all handles), so the mesh's request handler and
/// background tasks hold their own copy.
#[derive(Clone)]
pub struct AppState {
    db: Arc<Db>,
    data_dir: PathBuf,
    chat: Arc<ChatManager>,
    code: Arc<CodeManager>,
    terminals: Arc<TerminalManager>,
    mesh: Mesh,
    /// Local authenticated bridge used by the Patchbay-owned agent messaging MCP server.
    agent_message_bridge: Arc<std::sync::OnceLock<agent_messaging::AgentMessagingBridge>>,
    /// pb-20261111-28: which peer messages already got a turn-failure notice or a re-wake.
    turn_notices: Arc<turn_failure::NoticeBook>,
    /// Sends an event to this node's window.
    emit: mesh::node::UiSink,
    /// Per running session: the events a newly attached viewer needs to catch up.
    live: Arc<std::sync::Mutex<std::collections::HashMap<String, LiveAgent>>>,
    /// Terminals of sessions on other nodes, shown here: terminal id -> output channel and
    /// an ordered queue of input for the host.
    remote_terms: Arc<std::sync::Mutex<std::collections::HashMap<String, RemoteTerm>>>,
    /// The native window's extras (quick-entry shortcut, title bar); `None` in the daemon.
    desktop: Arc<std::sync::OnceLock<Arc<dyn DesktopHooks>>>,
    /// Explicit, revocable, expiring HTTP shares of files on this host (see `shares.rs`).
    shares: Arc<shares::ShareRegistry>,
    /// Desktop Browser access: paired browsers and the listener that serves them.
    browser: Arc<browser_access::Hub>,
    /// True from the first line of `shutdown()` on: the app is quitting, so the active-turn
    /// flag must NOT be cleared by the death throes of `stop_all` (pb-20261111-22: Quit now
    /// leaves flags set so the relaunch offers those sessions; only a real turn end clears).
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
    /// Cache, coalescing and per-member limit for `remote.session_status` (pb-20261130-05).
    session_status: Arc<session_status::Gate>,
    /// Provider failures kept on the session host for display.
    provider_limits: Arc<code::session_limit::Reports>,
    /// Last limit sent for each hosted session.
    announced_limits: Arc<std::sync::Mutex<std::collections::BTreeMap<String, code::session_limit::SessionLimit>>>,
    /// When the sessions waiting for a usage limit's reset may start (`usage_reset.rs`).
    held: Arc<held::Slots>,
}

/// What only the desktop app can do. Preferences for these save everywhere, but apply only
/// where a native window runs.
pub trait DesktopHooks: Send + Sync {
    fn validate_shortcut(&self, accel: &str) -> Result<(), String>;
    fn set_quick_shortcut(&self, accel: &str) -> anyhow::Result<()>;
    fn apply_title_bar(&self, title_bar: &str);
}

impl AppState {
    fn new(
        db: Arc<Db>,
        data_dir: PathBuf,
        mesh: Mesh,
        emit: mesh::node::UiSink,
    ) -> Self {
        claude_auth::warn_unmodelled_env();
        #[cfg(test)]
        test_support::isolate_agent_world();
        // The public base URL for share links is a per-node setting (default loopback). Phase 2
        // can point it at the gateway proxy without changing the share mechanism.
        let base_url = db
            .get_setting(shares::BASE_URL_SETTING)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| shares::default_base_url(&data_dir));
        let shares = Arc::new(shares::ShareRegistry::load(&data_dir, base_url, mesh.node_id().to_owned()));
        let data_dir_for_browser = data_dir.clone();
        let state = AppState {
            provider_limits: Arc::new(code::session_limit::Reports::load(&db)),
            announced_limits: Arc::default(),
            held: Arc::default(),
            db,
            data_dir,
            chat: Arc::default(),
            code: Arc::default(),
            terminals: Arc::default(),
            mesh: mesh.clone(),
            agent_message_bridge: Arc::default(),
            turn_notices: Arc::default(),
            emit: emit.clone(),
            live: Arc::default(),
            remote_terms: Arc::default(),
            desktop: Arc::default(),
            shares,
            browser: Arc::new(browser_access::Hub::new(&data_dir_for_browser)),
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_status: Arc::default(),
        };
        // Nothing is in flight yet, so whatever a crashed or failed transfer left in the inbox is garbage.
        let _ = std::fs::remove_dir_all(handoff::inbox(&state.data_dir));
        if let Err(e) = held::recover(&state.db) {
            tracing::error!("held messages could not be recovered: {e:#}");
        }
        state.code.plan.set_accounts(load_plan_accounts(&state.db));
        if let Some(r) = state.db.get_setting(PLAN_RESUME_KEY).ok().flatten().and_then(|j| serde_json::from_str(&j).ok()) {
            state.code.plan.sessions.set_resumes(r);
        }
        if let Some(l) = state
            .db
            .get_setting(CURSOR_PLAN_KEY)
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str::<code::cursor_plan::CursorPlanLimits>(&j).ok())
        {
            if is_old_token_account_id(&l.account_id) {
                let _ = state.db.set_setting(CURSOR_PLAN_KEY, "");
            } else {
                state.code.cursor_plan.record(l);
            }
        }
        if let Some(r) = state
            .db
            .get_setting(CURSOR_PLAN_RESUME_KEY)
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok())
        {
            state.code.cursor_plan.sessions.set_resumes(r);
        }
        if let Some(l) = state
            .db
            .get_setting(ANTIGRAVITY_PLAN_KEY)
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str::<code::antigravity_plan::AntigravityPlanLimits>(&j).ok())
        {
            if is_old_token_account_id(&l.account_id) {
                let _ = state.db.set_setting(ANTIGRAVITY_PLAN_KEY, "");
            } else {
                state.code.antigravity_plan.record(l);
            }
        }
        mesh.set_ui(emit);
        mesh.set_handler(Arc::new(MeshRpc { state: state.clone() }));
        state
    }
}

struct RemoteTerm {
    channel: Chan<TermEvent>,
    input: tokio::sync::mpsc::UnboundedSender<(String, serde_json::Value)>,
}

/// What a window opening an already-running session (here or on another node) must replay.
#[derive(Default)]
struct LiveAgent {
    ready: Option<serde_json::Value>,
    permissions: Vec<(String, serde_json::Value)>,
    questions: Vec<(String, serde_json::Value)>,
    usage: Option<serde_json::Value>,
    /// The agent's `authRequired` event while it waits for a sign-in.
    auth: Option<serde_json::Value>,
    /// The agent's latest `plan` update (its to-do list). A window that attaches after the plan
    /// was written has no other way to get it: the saved transcript doesn't hold it, and the
    /// event ring only reaches back to the last finished turn.
    plan: Option<serde_json::Value>,
    /// The slash commands the agent last advertised (`available_commands_update`). A phone has no
    /// event history to learn them from, so it asks for them (`code.commands`).
    commands: Option<serde_json::Value>,
    /// Each tool call's latest status in this run of the agent. A window that missed events
    /// (see `code_resume`) learns from it which of the calls it still shows running have ended.
    tools: std::collections::HashMap<String, String>,
    /// The `stalled` event while the turn stays quiet, so a window opening it then sees why.
    stalled: Option<serde_json::Value>,
}

/// Errors cross the IPC boundary as plain strings.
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

pub type CmdResult<T> = Result<T, CmdError>;

// ---------------- providers & models ----------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderInput {
    id: Option<String>,
    name: String,
    kind: db::ProviderKind,
    base_url: String,
    /// `None` keeps the stored key; `Some("")` clears it.
    api_key: Option<String>,
    #[serde(default)]
    auth_mode: db::AuthMode,
    /// For Claude login: another Claude Code config directory (`CLAUDE_CONFIG_DIR`) to sign in with.
    #[serde(default)]
    claude_config_dir: Option<String>,
    /// For Grok login: another Grok home directory (`GROK_HOME`) to sign in with.
    #[serde(default)]
    grok_home: Option<String>,
    /// For Antigravity login: another Gemini home (`GEMINI_HOME`) to sign in with.
    #[serde(default)]
    gemini_home: Option<String>,
    /// For an Anthropic profile: its config directory (`ANTHROPIC_CONFIG_DIR`) and profile name.
    #[serde(default)]
    anthropic_config_dir: Option<String>,
    #[serde(default)]
    anthropic_profile: Option<String>,
}

async fn list_providers(state: &AppState) -> CmdResult<Vec<Provider>> {
    Ok(providers::list_with_key_flag(&state.db)?)
}

async fn save_provider(state: &AppState, input: ProviderInput) -> CmdResult<Provider> {
    let auth_mode = match (&input.kind, input.auth_mode) {
        (db::ProviderKind::Anthropic, db::AuthMode::ClaudeLogin) => db::AuthMode::ClaudeLogin,
        // Grok's proxy speaks the Responses API.
        (db::ProviderKind::OpenaiResponses, db::AuthMode::GrokLogin) => db::AuthMode::GrokLogin,
        (db::ProviderKind::Gemini, db::AuthMode::AntigravityLogin) => db::AuthMode::AntigravityLogin,
        (db::ProviderKind::Anthropic, db::AuthMode::AnthropicProfile) => db::AuthMode::AnthropicProfile,
        // Kept on an edit so a ChatGPT sign-in provider never silently becomes an API-key one. Saving it binds no
        // registration: that is the sign-in's job (a later PR), so until then it is "not signed in here".
        (db::ProviderKind::OpenaiResponses, db::AuthMode::ChatgptLogin) => db::AuthMode::ChatgptLogin,
        _ => db::AuthMode::ApiKey,
    };
    let p = Provider {
        id: input.id.unwrap_or_else(new_id),
        name: input.name.trim().to_owned(),
        kind: input.kind,
        base_url: providers::normalize_base_url(&input.base_url),
        has_key: false,
        claude_config_dir: input
            .claude_config_dir
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty() && auth_mode == db::AuthMode::ClaudeLogin),
        grok_home: input
            .grok_home
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty() && auth_mode == db::AuthMode::GrokLogin),
        gemini_home: input
            .gemini_home
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty() && auth_mode == db::AuthMode::AntigravityLogin),
        anthropic_config_dir: input
            .anthropic_config_dir
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty() && auth_mode == db::AuthMode::AnthropicProfile),
        anthropic_profile: input
            .anthropic_profile
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty() && auth_mode == db::AuthMode::AnthropicProfile),
        auth_mode,
    };
    if p.name.is_empty() || p.base_url.is_empty() {
        return Err(CmdError("name and base URL are required".into()));
    }
    // Said at once here; the check that counts is the one at every use.
    providers::check_sign_in_host(providers::Auth::of(&p.auth_mode), &p.base_url)?;
    if let Some(d) = &p.claude_config_dir {
        if !claude_auth::resolve_dir(Some(d))?.is_dir() {
            return Err(CmdError(format!("Claude config directory {d} does not exist")));
        }
    }
    if p.auth_mode == db::AuthMode::GrokLogin {
        // The error says where it looked and to run `grok login`.
        grok_auth::check(p.grok_home.as_deref())?;
    }
    if p.auth_mode == db::AuthMode::AntigravityLogin {
        antigravity_auth::check(p.gemini_home.as_deref()).await?;
    }
    if p.auth_mode == db::AuthMode::AnthropicProfile {
        // Only the names are checked (again at every use): the provider may be saved before its first
        // sign-in. An unset profile is refused: it would follow `ant profile activate`.
        anthropic_profile::profile_name(p.anthropic_profile.as_deref())?;
        anthropic_profile::config_dir(p.anthropic_config_dir.as_deref())?;
    }
    let drop_key = matches!(
        p.auth_mode,
        db::AuthMode::ClaudeLogin
            | db::AuthMode::GrokLogin
            | db::AuthMode::AntigravityLogin
            | db::AuthMode::AnthropicProfile
            | db::AuthMode::ChatgptLogin
    )
        || input.api_key.as_deref() == Some("");
    // Before the row is saved: a keychain that will not let go fails the save with the old settings intact.
    if drop_key {
        // Before the keychain is touched: with an older computer in the mesh the removal cannot propagate.
        state.mesh.check_secret_removal(&p.id)?;
    }
    let old_key = if drop_key { providers::keyring_get(&p.id) } else { None };
    if drop_key {
        providers::delete_key(&p.id).into_result()?;
    }
    if let Err(e) = state.db.upsert_provider(&p, None) {
        // The row did not change, so the key it had must not be lost either.
        if let Some(k) = old_key {
            let _ = providers::keyring_set(&p.id, &k);
        }
        return Err(e.into());
    }
    if drop_key {
        // Not swallowed: the key is gone here, so a failed marker would let the next install bring it back
        // from the stale row. Removing it again retries (the gate passes, the delete finds nothing).
        state.mesh.secret_removed(&p.id).map_err(|e| {
            anyhow::anyhow!("The key was removed here, but the other computers could not be told ({e:#}). Remove it again to retry.")
        })?;
        state.db.clear_inline_key(&p.id)?;
    } else if let Some(k) = input.api_key.as_deref() {
        providers::store_key(&state.db, &p, k.trim())?;
    }
    state.mesh.secrets_changed();
    let saved = providers::list_with_key_flag(&state.db)?
        .into_iter()
        .find(|x| x.id == p.id)
        .unwrap_or(p);
    Ok(saved)
}

/// The names of a provider's extra headers and query parameters; the values never leave Rust.
async fn provider_extras(state: &AppState, id: String) -> CmdResult<db::ExtraNames> {
    Ok(state.db.provider_extra_names(&id)?)
}

/// Save a provider's extra headers and query parameters (values to the keyring only).
async fn set_provider_extras(
    state: &AppState,
    id: String,
    headers: Vec<providers::ExtraEntry>,
    query: Vec<providers::ExtraEntry>,
) -> CmdResult<db::ExtraNames> {
    if state.db.get_provider(&id)?.is_none() {
        return Err(CmdError("provider not found".into()));
    }
    providers::set_extras(&state.db, &providers::Keyring, &id, &headers, &query)?;
    Ok(state.db.provider_extra_names(&id)?)
}

/// End a ChatGPT sign-in before its provider row is deleted (A4). The row goes even when the revoke was not
/// confirmed; the returned text is `SignOut::message` for the user.
async fn chatgpt_before_provider_delete(state: &AppState, id: &str) -> CmdResult<Option<String>> {
    let registry = chatgpt_fence::registry(&state.data_dir);
    Ok(chatgpt_fence::sign_out_provider(&registry, &state.db, &state.data_dir, id).await.map_err(CmdError)?.map(|o| o.message()))
}

async fn delete_provider(state: &AppState, id: String) -> CmdResult<Option<String>> {
    // Refused before anything is changed, so a sign-out never runs for a provider that stays.
    providers::check_no_sessions(&state.db, &id)?;
    // A ChatGPT sign-in ends on this computer first (marker, revoke, local delete); the row goes after.
    let sign_out = chatgpt_before_provider_delete(state, &id).await?;
    // A key that could not be removed keeps its provider, so the user can try again; and a provider kept
    // because its extras would not go gets its key back, so it still works.
    let key = providers::keyring_try_get(&id)
        .map_err(|e| anyhow::anyhow!("could not remove from the keychain: could not read it first: {e}"))?;
    providers::delete_key(&id).into_result()?;
    if let Err(e) = providers::delete_provider_with(&state.db, &providers::Keyring, &id) {
        if let Some(k) = key {
            let _ = providers::keyring_set(&id, &k);
        }
        return Err(e.into());
    }
    state.mesh.secrets_changed();
    Ok(sign_out)
}

async fn discover_models(
    state: &AppState,
    provider_id: String,
) -> CmdResult<Vec<providers::DiscoveredModel>> {
    let (p, inline) = state
        .db
        .get_provider(&provider_id)?
        .ok_or_else(|| CmdError("provider not found".into()))?;
    let auth = match p.auth_mode {
        db::AuthMode::ClaudeLogin => providers::Auth::ClaudeLogin,
        db::AuthMode::GrokLogin => providers::Auth::GrokLogin,
        db::AuthMode::AntigravityLogin => providers::Auth::AntigravityLogin,
        db::AuthMode::AnthropicProfile => providers::Auth::AnthropicProfile,
        // Listing a ChatGPT plan's models is not bound to a session; it arrives with sign-in (a later PR).
        db::AuthMode::ChatgptLogin => return Err(CmdError(chatgpt_fence::BACKGROUND.into())),
        db::AuthMode::ApiKey => providers::Auth::Key,
    };
    // Before any token is read or refreshed.
    providers::check_sign_in_host(auth, &p.base_url)?;
    let mut grok_user = None;
    let key = match auth {
        providers::Auth::ClaudeLogin => Some(claude_auth::access_token(p.claude_config_dir.as_deref()).await?),
        providers::Auth::GrokLogin => {
            let c = grok_auth::credentials(p.grok_home.as_deref()).await?;
            grok_user = Some(c.user_id);
            Some(c.token)
        }
        providers::Auth::AnthropicProfile => {
            Some(anthropic_profile::access_token(&p.base_url, p.anthropic_config_dir.as_deref(), p.anthropic_profile.as_deref()).await?)
        }
        providers::Auth::AntigravityLogin | providers::Auth::ChatgptLogin => None,
        providers::Auth::Key => providers::load_key(&p.id, inline.as_deref()),
    };
    let extras = providers::required_extras(&state.db, &providers::Keyring, &p.id)?;
    if auth == providers::Auth::AntigravityLogin {
        return Ok(providers::discover_antigravity_models(&p.base_url, p.gemini_home.as_deref(), &extras).await?);
    }
    Ok(providers::discover_models_for(&p.kind, &p.base_url, key.as_deref(), auth, grok_user.as_deref(), &extras).await?)
}

async fn list_models(state: &AppState) -> CmdResult<Vec<Model>> {
    Ok(state.db.list_models()?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelInput {
    id: Option<String>,
    provider_id: String,
    model_id: String,
    display_name: Option<String>,
    vision: Option<bool>,
    context_window: Option<i64>,
    /// `None` keeps the stored params.
    params: Option<db::ModelParams>,
}

async fn save_model(state: &AppState, input: ModelInput) -> CmdResult<Model> {
    let model_id = input.model_id.trim().to_owned();
    if model_id.is_empty() {
        return Err(CmdError("model id is required".into()));
    }
    let models = state.db.list_models()?;
    let existing = input
        .id
        .as_deref()
        .and_then(|id| models.iter().find(|m| m.id == id))
        .or_else(|| {
            models
                .iter()
                .find(|m| m.provider_id == input.provider_id && m.model_id == model_id)
        })
        .cloned();
    let (provider, _) = state.db.get_provider(&input.provider_id)?.ok_or_else(|| CmdError("unknown provider".into()))?;
    let format = providers::wire_format(&provider.kind);
    let params = match input.params {
        Some(p) => p,
        None => {
            // Omitting params must not silently replace a malformed stored row with defaults.
            if let Some(model) = &existing {
                model.validate_params(format).map_err(CmdError::from)?;
            }
            existing.as_ref().map(|e| e.params.clone()).unwrap_or_default()
        }
    };
    params.validate(format).map_err(CmdError)?;
    let m = Model {
        params_error: None,
        params,
        id: input
            .id
            .or_else(|| existing.map(|e| e.id))
            .unwrap_or_else(new_id),
        provider_id: input.provider_id,
        display_name: input
            .display_name
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| model_id.clone()),
        model_id,
        vision: input.vision.unwrap_or(true),
        context_window: input.context_window,
    };
    state.db.upsert_model(&m)?;
    Ok(m)
}

/// How many Code sessions run on a model, for the delete dialog.
#[derive(serde::Serialize)]
struct ModelSessionUsage {
    total: usize,
    archived: usize,
}

async fn model_session_usage(state: &AppState, id: String) -> CmdResult<ModelSessionUsage> {
    let on = state.db.sessions_on_model(&id)?;
    Ok(ModelSessionUsage { total: on.len(), archived: on.iter().filter(|s| s.archived).count() })
}

/// Delete a model. The Code sessions that run on it move to `replacement_id` first; if one can't, the model stays
/// and the ones already moved go back.
async fn delete_model(state: &AppState, id: String, replacement_id: Option<String>) -> CmdResult<()> {
    let count = state.db.sessions_on_model(&id)?.len();
    if count == 0 {
        return Ok(state.db.delete_model(&id)?);
    }
    if state.db.get_model(&id)?.is_none() {
        return Err(CmdError("This model is already deleted.".into()));
    }
    let Some(new) = replacement_id.filter(|r| *r != id) else {
        let use_it = if count == 1 { "1 Code session uses".to_owned() } else { format!("{count} Code sessions use") };
        return Err(CmdError(format!("{use_it} this model. Pick another model to move to first.")));
    };
    if state.db.get_model(&new)?.is_none() {
        return Err(CmdError("The replacement model was not found. Pick another one.".into()));
    }
    let to_chatgpt = chatgpt_fence::model_is_chatgpt(&state.db, &new);
    let mut moved = Vec::new();
    if let Err(e) = move_model_sessions(state, &id, &new, to_chatgpt, &mut moved).await {
        let stuck = switch_back(state, &moved, &id, &new).await;
        let stuck = if stuck.is_empty() { String::new() } else { format!(" Now on the new model: {}.", name_sessions(&stuck)) };
        return Err(CmdError(format!("The model was not deleted. {e:#}{stuck}")));
    }
    // No await since the last look at the sessions.
    let Err(e) = state.db.repoint_and_delete_model(&id, &new, to_chatgpt) else { return Ok(()) };
    // The replacement itself went away meanwhile: nothing may stay on it.
    if matches!(state.db.get_model(&new), Ok(None)) {
        let stuck = switch_back(state, &moved, &id, &new).await;
        let stuck = if stuck.is_empty() { String::new() } else { format!(" Still on the removed replacement: {}.", name_sessions(&stuck)) };
        return Err(CmdError(format!("The model was not deleted: {e:#}. Pick another one.{stuck}")));
    }
    // Otherwise they stay on the replacement; trying again is safe.
    Err(CmdError(format!("The model was not deleted, but its sessions were moved: {e:#}")))
}

/// Put sessions that were (or may have been) moved from `old` to `new` back on `old`. Returns the ones that could not be.
async fn switch_back<'a>(state: &AppState, sessions: &'a [db::ModelSession], old: &str, new: &str) -> Vec<&'a db::ModelSession> {
    let mut stuck = Vec::new();
    for s in sessions {
        // `old` too: a switch that got no answer, or one on another computer, may not show in the row yet.
        if switch_model_session(state, s, &[new, old], old).await.is_err() {
            // Not the error: it can hold an agent's or another computer's own text.
            tracing::warn!("model delete: session {} did not switch back", s.id);
            stuck.push(s);
        }
    }
    stuck
}

/// Switch every session on `id` that needs its host to do it: all the ones here (stopped and archived too, for the
/// ChatGPT fence) and the unarchived ones elsewhere. `moved` gets each one as it is switched.
async fn move_model_sessions(state: &AppState, id: &str, new: &str, to_chatgpt: bool, moved: &mut Vec<db::ModelSession>) -> anyhow::Result<()> {
    let mut passes = 0;
    // Again after each pass, for sessions started meanwhile.
    loop {
        let (away, here): (Vec<_>, Vec<_>) = state.db.sessions_on_model(id)?.into_iter().partition(|s| model_session_host(state, s).is_some());
        if to_chatgpt && !away.is_empty() {
            anyhow::bail!(
                "Sessions on another computer can't be moved to a ChatGPT plan model from here. Pick a different model, or switch them on that computer. {}",
                name_by_host(state, &away)
            );
        }
        // A row from another computer keeps the old model until its host's change syncs back.
        let away: Vec<_> = away.into_iter().filter(|s| !s.archived && !moved.iter().any(|m| m.id == s.id)).collect();
        let offline: Vec<_> = away.iter().filter(|s| model_session_host(state, s).is_some_and(|h| !state.mesh.connected(h))).cloned().collect();
        if !offline.is_empty() {
            anyhow::bail!(
                "Some sessions are on a computer that is offline. Connect it, or archive those sessions, then try again. {}",
                name_by_host(state, &offline)
            );
        }
        if here.is_empty() && away.is_empty() {
            return Ok(());
        }
        if passes == 3 {
            anyhow::bail!("New sessions keep starting on this model. Try again.");
        }
        passes += 1;
        for s in here.into_iter().chain(away) {
            let switched = match switch_model_session(state, &s, &[id], new).await {
                Ok(switched) => switched,
                Err(e) => {
                    let host = model_session_host(state, &s).map(|h| format!(" on {}", state.mesh.member_name(h))).unwrap_or_default();
                    // No answer: it may have switched all the same.
                    let unsure = !host.is_empty() || e.is::<tokio::time::error::Elapsed>();
                    let stuck = unsure && !switch_back(state, std::slice::from_ref(&s), id, new).await.is_empty();
                    let stuck = if stuck { ". It may now be on the new model" } else { "" };
                    anyhow::bail!("{}{host} could not switch: {e:#}{stuck}", name_sessions(&[&s]));
                }
            };
            if switched {
                moved.push(s);
            }
        }
    }
}

/// Switch one session to `model` on the computer that hosts it. `false`: left alone, as it is on none of the models in
/// `from` any more (someone picked another one). For another computer's session that is what has synced here so far.
async fn switch_model_session(state: &AppState, s: &db::ModelSession, from: &[&str], model: &str) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    let key = code::grok_config::model_key(model);
    if let Some(host) = model_session_host(state, s) {
        if !runs_on_one_of(state.db.get_code_session(&s.id)?.as_ref(), from) {
            return Ok(false);
        }
        state.mesh.rpc(host, "code.set_model", serde_json::json!({ "id": s.id, "modelId": key })).await?;
        return Ok(true);
    }
    // Bounded: an agent that never answers must not hold the delete open.
    tokio::time::timeout(std::time::Duration::from_secs(30), switch_model_local(state, &s.id, key, Some(from)))
        .await
        .context("its agent did not answer")?
}

/// Whether the session's agent runs on one of `models`.
fn runs_on_one_of(session: Option<&CodeSession>, models: &[&str]) -> bool {
    session.is_some_and(|s| {
        code::agents::AgentKind::parse(&s.agent).is_some_and(|k| k.uses_patchbay_models())
            && s.model_ref.as_deref().is_some_and(|m| models.contains(&m))
    })
}

/// The other computer that hosts `s`, if one does.
fn model_session_host<'a>(state: &AppState, s: &'a db::ModelSession) -> Option<&'a str> {
    s.host_node.as_deref().filter(|h| *h != state.mesh.node_id())
}

fn name_sessions(sessions: &[&db::ModelSession]) -> String {
    sessions.iter().map(|s| format!("\"{}\" ({})", s.title, s.id)).collect::<Vec<_>>().join(", ")
}

/// `Studio: "Fix the build" (id), "Docs" (id). Laptop: ...`
fn name_by_host(state: &AppState, sessions: &[db::ModelSession]) -> String {
    let mut hosts = std::collections::BTreeMap::<&str, Vec<&db::ModelSession>>::new();
    for s in sessions {
        hosts.entry(model_session_host(state, s).unwrap_or_default()).or_default().push(s);
    }
    hosts.iter().map(|(h, s)| format!("{}: {}.", state.mesh.member_name(h), name_sessions(s))).collect::<Vec<_>>().join(" ")
}

async fn get_preferences(state: &AppState) -> CmdResult<serde_json::Value> {
    let mut v = serde_json::to_value(prefs::load(&state.db))?;
    // Which backend this caller talks to: the app's own, or a patchbayd the window attached to
    // (browsers and the phone reach the daemon too). The Scheduled page is available only on the
    // app's own backend, and learns that from this field rather than from a refusal.
    let backend = if api::caller() == Some(api::Caller::Desktop) { "app" } else { "daemon" };
    v["backend"] = backend.into();
    Ok(v)
}

/// Speech from a speech server, streamed to the screen that asked as the server makes it (see
/// `speech::SpeechEvent`). The screen plays it; this process holds the key. Returns when the
/// audio has all been sent or `cancel_speech(stream_id)` ended it.
#[allow(clippy::too_many_arguments)]
async fn synthesize_speech(
    state: &AppState,
    provider_id: String,
    base_url: String,
    model: String,
    voice: String,
    text: String,
    stream_id: String,
    on_audio: Chan<speech::SpeechEvent>,
) -> CmdResult<()> {
    Ok(speech::synthesize_stream(&state.db, &provider_id, &base_url, &model, &voice, &text, &stream_id, |ev| {
        on_audio.send(ev)
    })
    .await?)
}

/// Stop a `synthesize_speech` request: its connection to the speech server is dropped.
async fn cancel_speech(_state: &AppState, stream_id: String) -> CmdResult<()> {
    speech::cancel_stream(&stream_id);
    Ok(())
}

/// Part of a reply, rewritten by the user's chosen model so it reads well aloud.
async fn rewrite_for_speech(state: &AppState, model_ref: String, text: String) -> CmdResult<String> {
    Ok(speech::rewrite_for_speech(&state.db, &model_ref, &text).await?)
}

async fn set_preferences(state: &AppState, prefs: prefs::Preferences) -> CmdResult<()> {
    prefs.validate().map_err(CmdError)?;
    let desktop = state.desktop.get().map(|d| &**d);
    if let Some(d) = desktop {
        d.validate_shortcut(&prefs.quick_entry_shortcut).map_err(CmdError)?;
    }
    let old = prefs::load(&state.db);
    if let Some(d) = desktop
        && old.quick_entry_shortcut.trim() != prefs.quick_entry_shortcut.trim()
        && let Err(e) = d.set_quick_shortcut(&prefs.quick_entry_shortcut)
    {
        // Put the previous one back so the saved setting matches what is registered.
        let _ = d.set_quick_shortcut(&old.quick_entry_shortcut);
        return Err(e.into());
    }
    prefs::save(&state.db, &prefs)?;
    if let Some(d) = desktop
        && old.title_bar != prefs.title_bar
    {
        d.apply_title_bar(&prefs.title_bar);
    }
    // A lower limit applies to turns already running.
    if old.usage_limit != prefs.usage_limit {
        enforce_plan_limit(state);
    }
    if old.cursor_usage_limit != prefs.cursor_usage_limit {
        enforce_cursor_plan_limit(state);
    }
    if old.usage_limit != prefs.usage_limit || old.cursor_usage_limit != prefs.cursor_usage_limit {
        announce_limits(state);
    }
    // Other windows on this backend (browser tabs, a desktop app attached to patchbayd) show them.
    (state.emit)(PREFS_CHANGED_EVENT, serde_json::to_value(&prefs).unwrap_or_default());
    Ok(())
}

/// App event with the preferences just saved.
pub const PREFS_CHANGED_EVENT: &str = "prefs://changed";

/// Whether web search has a Brave API key, and where it comes from (`env`, `keychain`, `database`).
async fn web_search_status(state: &AppState) -> CmdResult<serde_json::Value> {
    let found = providers::web_search_key(&state.db);
    Ok(serde_json::json!({ "configured": found.is_some(), "source": found.map(|(_, s)| s) }))
}

/// What Patchbay's agent finds in the user's Claude Code setup (and `cwd`'s project), for Settings.
async fn claude_overview(state: &AppState, cwd: Option<String>) -> CmdResult<serde_json::Value> {
    let prefs = prefs::load(&state.db);
    let cwd = cwd.map(std::path::PathBuf::from);
    let data_dir = state.data_dir.clone();
    Ok(tokio::task::spawn_blocking(move || code::native::claude_overview(&prefs, &data_dir, cwd.as_deref())).await.map_err(anyhow::Error::from)?)
}

/// What goes into Patchbay's agent prompt for `model_ref` in `cwd`'s project, for Settings.
async fn agent_prompt_preview(
    state: &AppState,
    cwd: Option<String>,
    model_ref: Option<String>,
    minify: Option<bool>,
) -> CmdResult<serde_json::Value> {
    let prefs = prefs::load(&state.db);
    let (model_name, prefix) = match model_ref.as_deref().filter(|r| !r.is_empty()).map(|r| providers::resolve(&state.db, r)) {
        Some(Ok(r)) => (r.model.display_name.clone(), providers::system_prefix(&r).into_iter().map(|b| b.text).collect()),
        _ => ("the selected model".to_owned(), Vec::new()),
    };
    let cwd = cwd.map(std::path::PathBuf::from);
    let data_dir = state.data_dir.clone();
    Ok(tokio::task::spawn_blocking(move || code::native::agent_prompt_preview(&prefs, &data_dir, cwd.as_deref(), &model_name, prefix, minify))
        .await
        .map_err(anyhow::Error::from)?)
}

async fn set_web_search_key(state: &AppState, key: String) -> CmdResult<()> {
    Ok(providers::set_web_search_key(&state.db, &key)?)
}

async fn clear_web_search_key(state: &AppState) -> CmdResult<()> {
    Ok(providers::clear_web_search_key(&state.db)?)
}

/// Browser access settings change only through its own commands (`api::refusal` keeps those
/// to the desktop window), never through the generic setting commands a browser can call.
fn browser_access_key(key: &str) -> CmdResult<()> {
    if key.starts_with("browserAccess.") {
        return Err(CmdError("Browser access is managed only in the Patchbay app".into()));
    }
    Ok(())
}

async fn get_setting(state: &AppState, key: String) -> CmdResult<Option<String>> {
    browser_access_key(&key)?;
    Ok(state.db.get_setting(&key)?)
}

async fn set_setting(state: &AppState, key: String, value: String) -> CmdResult<()> {
    browser_access_key(&key)?;
    Ok(state.db.set_setting(&key, &value)?)
}

// ---------------- chat ----------------

async fn list_conversations(state: &AppState) -> CmdResult<Vec<Conversation>> {
    Ok(state.db.list_conversations()?)
}

async fn create_conversation(
    state: &AppState,
    model_ref: Option<String>,
) -> CmdResult<Conversation> {
    Ok(state.db.create_conversation(model_ref.as_deref())?)
}

async fn update_conversation(
    state: &AppState,
    id: String,
    title: Option<String>,
    model_ref: Option<String>,
    system_prompt: Option<String>,
    pinned: Option<bool>,
    archived: Option<bool>,
) -> CmdResult<()> {
    if let Some(p) = pinned {
        state.db.set_conversation_pinned(&id, p)?;
    }
    if let Some(a) = archived {
        state.db.set_conversation_archived(&id, a)?;
    }
    Ok(state.db.update_conversation(
        &id,
        title.as_deref(),
        model_ref.as_deref(),
        system_prompt.as_deref(),
    )?)
}

async fn delete_conversation(state: &AppState, id: String) -> CmdResult<()> {
    state.chat.cancel(&id);
    Ok(state.db.delete_conversation(&id)?)
}

async fn list_messages(state: &AppState, conversation_id: String) -> CmdResult<Vec<Message>> {
    Ok(state.db.list_messages(&conversation_id)?)
}

/// Make the newest branch through `message_id` the visible one.
async fn switch_branch(state: &AppState, conversation_id: String, message_id: String) -> CmdResult<()> {
    let leaf = state.db.latest_leaf(&message_id)?;
    Ok(state.db.set_active_leaf(&conversation_id, &leaf)?)
}

async fn search_messages(state: &AppState, query: String, limit: Option<usize>) -> CmdResult<Vec<SearchHit>> {
    Ok(state.db.search_messages(&query, limit.unwrap_or(30).min(200))?)
}

/// Search every Code session's saved transcript (the local database, which holds the sessions
/// other computers sync here too). Reads the index; a search never scans a transcript.
async fn search_code_sessions(state: &AppState, query: String, limit: Option<usize>) -> CmdResult<db::CodeSearch> {
    let db = state.db.clone();
    let limit = limit.unwrap_or(30).min(100);
    Ok(tokio::task::spawn_blocking(move || db.search_code_sessions(&query, limit)).await??)
}

/// Run one chat turn; `local` gets its progress (the asking window, or this window on a phone's
/// behalf), and every other node gets it live through the mesh.
fn spawn_chat(
    state: &AppState,
    conversation_id: String,
    model_ref: String,
    turn: chat::Turn,
    reasoning_effort: Option<String>,
    local: chat::ChatSink,
) {
    let db = state.db.clone();
    let data_dir = state.data_dir.clone();
    let chat = state.chat.clone();
    let mesh = state.mesh.clone();
    let sink: chat::ChatSink = {
        let mesh = mesh.clone();
        let conv = conversation_id.clone();
        Arc::new(move |ev: ChatEvent| {
            mesh.chat_event(&conv, serde_json::to_value(&ev).unwrap_or_default());
            local(ev);
        })
    };
    let emit = chat::Emit(sink);
    let err_emit = emit.clone();
    // Run detached so the invoke resolves immediately; progress flows over the channel.
    chat.begin(&conversation_id);
    api::spawn(async move {
        let (manager, conv) = (chat.clone(), conversation_id.clone());
        if let Err(e) =
            chat::send(db, data_dir, chat, conversation_id, model_ref, turn, reasoning_effort, emit, mesh).await
        {
            let _ = err_emit.send(ChatEvent::Error {
                message: format!("{e:#}"),
            });
        }
        manager.end(&conv);
    });
}

/// `parent_id`: omitted = continue the visible branch; `""` = new first message; an id = branch
/// off under that message (used when editing).
#[allow(clippy::too_many_arguments)]
async fn send_chat_message(
    state: &AppState,
    conversation_id: String,
    model_ref: String,
    text: String,
    attachment_ids: Vec<String>,
    parent_id: Option<String>,
    reasoning_effort: Option<String>,
    on_event: Chan<ChatEvent>,
) -> CmdResult<()> {
    let parent = parent_id.map(|p| Some(p).filter(|p| !p.is_empty()));
    let turn = chat::Turn::Message { text, attachment_ids, parent };
    spawn_chat(state, conversation_id, model_ref, turn, reasoning_effort, channel_sink(on_event));
    Ok(())
}

fn channel_sink(ch: Chan<ChatEvent>) -> chat::ChatSink {
    Arc::new(move |ev| {
        let _ = ch.send(ev);
    })
}

async fn regenerate_reply(
    state: &AppState,
    conversation_id: String,
    model_ref: String,
    user_message_id: String,
    reasoning_effort: Option<String>,
    on_event: Chan<ChatEvent>,
) -> CmdResult<()> {
    let turn = chat::Turn::Regenerate { user_message_id };
    spawn_chat(state, conversation_id, model_ref, turn, reasoning_effort, channel_sink(on_event));
    Ok(())
}

/// Stop a reply, wherever in the mesh it is streaming.
async fn cancel_chat(state: &AppState, conversation_id: String) -> CmdResult<()> {
    match state.mesh.streamer_of(&conversation_id).filter(|n| n != state.mesh.node_id()) {
        Some(node) => {
            state.mesh.rpc(&node, "chat.cancel", serde_json::json!({ "conversationId": conversation_id })).await?;
        }
        None => state.chat.cancel(&conversation_id),
    }
    Ok(())
}

// ---------------- grok bot (docs/design/grok-bot.md) ----------------

/// Whether this command may run `gbot` through npx, which downloads the package on first use: only
/// for the desktop window. Any other caller sees an installed `gbot` or none.
fn gbot_npx() -> bool {
    api::caller() == Some(api::Caller::Desktop)
}

/// The bot and group roster behind the target picker.
async fn gbot_roster(state: &AppState) -> CmdResult<Vec<grok_bot::Target>> {
    let paths = prefs::load(&state.db).agent_paths;
    Ok(grok_bot::roster(&paths, gbot_npx()).await?)
}

/// A conversation whose messages come from a Grok Bot thread instead of a provider.
async fn create_gbot_conversation(
    state: &AppState,
    target: String,
    title: Option<String>,
) -> CmdResult<Conversation> {
    let target = target.trim();
    if target.is_empty() {
        return Err(CmdError("a Grok Bot target is required".into()));
    }
    Ok(state.db.create_gbot_conversation(target, title.as_deref())?)
}

/// Run one Grok Bot turn; `local` gets its progress (the asking window), and every other node
/// gets it live through the mesh — the shape of `spawn_chat`.
fn spawn_gbot_turn(
    state: &AppState,
    conversation_id: String,
    target: String,
    text: String,
    parent_id: Option<String>,
    local: chat::ChatSink,
) {
    let db = state.db.clone();
    let chat = state.chat.clone();
    let mesh = state.mesh.clone();
    let paths = prefs::load(&state.db).agent_paths;
    let sink: chat::ChatSink = {
        let mesh = mesh.clone();
        let conv = conversation_id.clone();
        Arc::new(move |ev: ChatEvent| {
            mesh.chat_event(&conv, serde_json::to_value(&ev).unwrap_or_default());
            local(ev);
        })
    };
    let emit = chat::Emit(sink);
    let err_emit = emit.clone();
    chat.begin(&conversation_id);
    api::spawn(async move {
        let cancel = chat.register(&conversation_id);
        let turn = grok_bot::turn(
            &db,
            &paths,
            &conversation_id,
            &target,
            &text,
            parent_id.as_deref(),
            &emit,
            cancel,
        )
        .await;
        if let Err(e) = turn {
            let _ = err_emit.send(ChatEvent::Error { message: format!("{e:#}") });
        }
        chat.finished(&conversation_id);
        chat.end(&conversation_id);
    });
}

/// Send into a Grok Bot conversation and stream what comes back, like `send_chat_message`.
/// `parent_id`: omitted = continue the visible branch; `""` = new first message.
async fn send_gbot_message(
    state: &AppState,
    conversation_id: String,
    text: String,
    parent_id: Option<String>,
    on_event: Chan<ChatEvent>,
) -> CmdResult<()> {
    let conv = state
        .db
        .get_conversation(&conversation_id)?
        .ok_or_else(|| CmdError("no such conversation".into()))?;
    if conv.kind != "gbot" {
        return Err(CmdError("not a Grok Bot conversation".into()));
    }
    let target = conv.gbot_target.ok_or_else(|| CmdError("conversation has no Grok Bot target".into()))?;
    if text.trim().is_empty() {
        return Err(CmdError("the message is empty".into()));
    }
    if state.chat.is_running(&conversation_id) {
        return Err(CmdError("a reply is already coming in".into()));
    }
    let parent = match parent_id.map(|p| Some(p).filter(|p| !p.is_empty())).flatten() {
        None => state.db.active_leaf(&conversation_id)?,
        Some(p) => Some(p),
    };
    spawn_gbot_turn(
        state,
        conversation_id,
        target,
        text,
        parent,
        channel_sink(on_event),
    );
    Ok(())
}

/// Read whatever the Grok Bot thread has gained since this node last looked (opening a
/// conversation). Returns how many messages were persisted; a turn already streaming skips.
async fn gbot_refresh(state: &AppState, conversation_id: String) -> CmdResult<usize> {
    if state.chat.is_running(&conversation_id) {
        return Ok(0);
    }
    let paths = prefs::load(&state.db).agent_paths;
    Ok(grok_bot::refresh(&state.db, &paths, &conversation_id).await?)
}

// ---------------- attachments ----------------

async fn add_attachment_path(state: &AppState, path: String) -> CmdResult<Attachment> {
    let db = state.db.clone();
    let dir = state.data_dir.clone();
    Ok(tokio::task::spawn_blocking(move || {
        attachments::ingest_path(&db, &dir, std::path::Path::new(&path))
    })
    .await??)
}

async fn add_attachment_bytes(
    state: &AppState,
    name: String,
    data_base64: String,
) -> CmdResult<Attachment> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data_base64)?;
    let db = state.db.clone();
    let dir = state.data_dir.clone();
    Ok(
        tokio::task::spawn_blocking(move || attachments::ingest(&db, &dir, &name, &bytes))
            .await??,
    )
}

async fn attachment_thumbnail(state: &AppState, id: String) -> CmdResult<String> {
    let att = state
        .db
        .get_attachment(&id)?
        .ok_or_else(|| CmdError("attachment not found".into()))?;
    Ok(tokio::task::spawn_blocking(move || attachments::thumbnail(&att)).await??)
}

/// An image attachment as a data URL, at the size the agent was sent.
async fn attachment_image(state: &AppState, id: String) -> CmdResult<String> {
    let att = state
        .db
        .get_attachment(&id)?
        .ok_or_else(|| CmdError("attachment not found".into()))?;
    let dir = state.data_dir.clone();
    Ok(tokio::task::spawn_blocking(move || attachments::image_data_url(&dir, &att)).await??)
}

// ---------------- artifact shares ----------------
//
// An explicit share of one file on this host. `create_share` canonicalizes the path and returns a
// URL rooted at the per-node `artifacts.baseUrl` setting; the same `AppState.shares` registry is
// read by the HTTP route (`web.rs` / the standalone loopback server) to serve the bytes. Read-only,
// time-limited, revocable: see `shares.rs` for the security model.

async fn create_share(
    state: &AppState,
    path: String,
    cwd: Option<String>,
    ttl_secs: Option<i64>,
) -> CmdResult<shares::ShareInfo> {
    Ok(state.shares.create(&path, cwd.as_deref(), ttl_secs)?)
}

async fn list_shares(state: &AppState) -> CmdResult<Vec<shares::ShareInfo>> {
    Ok(state.shares.list())
}

async fn revoke_share(state: &AppState, token: String) -> CmdResult<()> {
    state.shares.revoke(&token);
    Ok(())
}

// ---------------- code ----------------
//
// A Code session runs on one node, its host. Commands for a session hosted elsewhere in the mesh
// go to that node as RPCs (`MeshRpc` serves them there); agent events come back as mesh events.

async fn list_code_sessions(state: &AppState) -> CmdResult<Vec<CodeSession>> {
    Ok(state.db.list_code_sessions()?)
}

/// A new Code session in `cwd`, here or, with `host`, on that computer.
async fn create_code_session(
    state: &AppState,
    cwd: String,
    model_ref: Option<String>,
    agent: Option<String>,
    host: Option<String>,
    permission_mode: Option<String>,
) -> CmdResult<CodeSession> {
    let Some(host) = host.filter(|h| h != state.mesh.node_id()) else {
        // The ChatGPT fence's marker: only this computer's user at the Patchbay window (pb-20261121-04).
        let local_user = api::caller() == Some(api::Caller::Desktop);
        return Ok(create_code_session_inner(state, &cwd, model_ref.as_deref(), agent, permission_mode.as_deref(), None, local_user)?);
    };
    let p = serde_json::json!({
        "host": host, "cwd": cwd, "modelRef": model_ref, "agent": agent, "permissionMode": permission_mode
    });
    let created = gateway::on_host(state, &p, "code.create").await?;
    let id = created["id"].as_str().ok_or_else(|| CmdError("the host returned no session".into()))?;
    wait_for_session_row(state, id, &host).await
}

/// A session row another computer just made, once mesh sync has brought it here, so the caller
/// can open the session from its list.
async fn wait_for_session_row(state: &AppState, id: &str, host: &str) -> CmdResult<CodeSession> {
    for _ in 0..100 {
        if let Some(s) = state.db.get_code_session(id)? {
            return Ok(s);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(CmdError(format!("the session started on {}, but hasn't reached this computer yet", state.mesh.member_name(host))))
}

/// Claude Code's sessions on this computer, from every account it is signed in with (the default
/// config directory and the ones the providers name), marking those already imported.
async fn list_claude_sessions(state: &AppState) -> CmdResult<Vec<code::import_claude::ClaudeSessionInfo>> {
    let mut found = tokio::task::spawn_blocking(claude_sessions_on_disk(state)?).await?;
    for f in &mut found {
        f.imported = state
            .db
            .get_setting(&format!("import.claude.{}", f.id))?
            .filter(|id| state.db.get_code_session(id).ok().flatten().is_some());
    }
    Ok(found)
}

/// A job that lists every Claude Code session on disk, with Claude Desktop's titles.
fn claude_sessions_on_disk(state: &AppState) -> CmdResult<impl FnOnce() -> Vec<code::import_claude::ClaudeSessionInfo> + use<>> {
    let own: Vec<_> = state
        .db
        .list_providers()?
        .into_iter()
        .filter(|(p, _)| p.claude_config_dir.is_some())
        .filter_map(|(p, _)| claude_auth::resolve_dir(p.claude_config_dir.as_deref()).ok())
        .collect();
    Ok(move || {
        let desktop = code::import_claude::desktop_dir().map(|d| code::import_claude::desktop_meta(&d)).unwrap_or_default();
        code::import_claude::list_all(&code::import_claude::config_dirs(own), &desktop)
    })
}

/// Make a Code session from each of Claude Code's sessions `ids`, with `agent` (default: the
/// preferred one) to continue them. Claude Code continues the real session; any other agent gets a
/// copy of the conversation. A session imported before opens again instead.
async fn import_claude_sessions(state: &AppState, ids: Vec<String>, agent: Option<String>) -> CmdResult<Vec<CodeSession>> {
    // One import at a time, so two for the same session can't both find it not imported yet.
    static IMPORTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = IMPORTING.lock().await;
    let found = tokio::task::spawn_blocking(claude_sessions_on_disk(state)?).await?;
    let mut made = Vec::new();
    for id in ids {
        let key = format!("import.claude.{id}");
        if let Some(existing) = state.db.get_setting(&key)?.and_then(|sid| state.db.get_code_session(&sid).ok().flatten()) {
            made.push(existing);
            continue;
        }
        let info = found.iter().find(|f| f.id == id).ok_or_else(|| CmdError(format!("Claude Code session {id} not found")))?;
        let path = info.path.clone();
        let conv = tokio::task::spawn_blocking(move || code::import_claude::convert(&path)).await??;
        let original = std::path::PathBuf::from(&conv.cwd);
        // The original folder may be gone (a deleted worktree): use the nearest one that exists.
        let mut cwd = original.clone();
        while !cwd.is_dir() && cwd.pop() {}
        let cwd = if cwd.as_os_str().is_empty() || !cwd.is_dir() {
            code::agents::home_dir().ok_or_else(|| CmdError("no folder to open the session in".into()))?
        } else {
            cwd
        };
        let s = create_code_session_local(state, &cwd.to_string_lossy(), None, agent.clone(), None)?;
        state.db.set_code_session_title(&s.id, &chat::clip(&conv.title, 80), true)?;
        state.db.set_code_session_times(&s.id, conv.created_ms.max(1), conv.updated_ms.max(conv.created_ms).max(1))?;
        code::import_claude::attach(&state.db, &s, info, &conv, original.is_dir())?;
        state.db.set_setting(&key, &s.id)?;
        made.push(state.db.get_code_session(&s.id)?.unwrap_or(s));
    }
    Ok(made)
}

/// Standing seat start from the Teams page passes the seat's `permission_mode` here so prefs
/// don't silently win; workers still get their mode from `dispatch` (`stricter`, no always-approve).
#[cfg(test)]
#[test]
fn create_code_session_local_applies_explicit_permission_mode() {
    let dir = crate::test_support::TestDir::new("pb", "seat-mode");
    std::fs::create_dir_all(&dir).unwrap();
    let state = open_state(dir.to_path_buf(), std::sync::Arc::new(|_: &str, _: serde_json::Value| {})).unwrap();
    let cwd = dir.to_string_lossy();
    let auto = create_code_session_local(&state, &cwd, None, Some("opencode".into()), Some("auto")).unwrap();
    assert_eq!(auto.permission_mode, "auto");
    let seeded = create_code_session_local(&state, &cwd, None, Some("opencode".into()), None).unwrap();
    assert_eq!(seeded.permission_mode, "default");
    assert!(create_code_session_local(&state, &cwd, None, Some("opencode".into()), Some("yolo")).is_err());
}

/// A new Code session hosted here, in `cwd` on this computer.
/// `permission_mode` overrides the prefs default when set (e.g. a Teams standing seat's mode).
pub(crate) fn create_code_session_local(
    state: &AppState,
    cwd: &str,
    model_ref: Option<&str>,
    agent: Option<String>,
    permission_mode: Option<&str>,
) -> anyhow::Result<CodeSession> {
    create_code_session_inner(state, cwd, model_ref, agent, permission_mode, None, false)
}

/// With `run_id`, the session is the scheduled run's from its first moment: the row and its place on the run
/// are written in one transaction, before anything is announced.
pub(crate) fn create_code_session_inner(
    state: &AppState,
    cwd: &str,
    model_ref: Option<&str>,
    agent: Option<String>,
    permission_mode: Option<&str>,
    run_id: Option<&str>,
    local_user: bool,
) -> anyhow::Result<CodeSession> {
    // Native folder pickers can return a trailing slash (the KDE portal does); `/a/b` and `/a/b/`
    // are one folder, and the same permission rules and recent-folder entry must serve both.
    let cwd = gateway::folder_key(cwd);
    // Named by a phone or a mesh peer: judged before `is_dir` touches it.
    refuse_foreign_path(&peer_path_base(), std::path::Path::new(cwd), "the folder", &patchbay_agent::OsLinks)?;
    if !std::path::Path::new(cwd).is_dir() {
        anyhow::bail!("{cwd} is not a directory");
    }
    let prefs = prefs::load(&state.db);
    let agent = agent.unwrap_or_else(|| prefs.default_agent.clone());
    if code::agents::AgentKind::parse(&agent).is_none() {
        anyhow::bail!("unknown coding agent {agent}");
    }
    let mode = match permission_mode {
        Some(m) if db::PERMISSION_MODES.contains(&m) => m,
        Some(m) => anyhow::bail!("unknown permission mode {m:?}"),
        None => prefs.permission_mode.as_str(),
    };
    // Point (a) at creation: only a window-started session may begin on a ChatGPT sign-in model.
    if !local_user && model_ref.is_some_and(|r| chatgpt_fence::model_is_chatgpt(&state.db, r)) {
        anyhow::bail!(chatgpt_fence::FENCED);
    }
    let s = match run_id {
        Some(run) => state.db.create_code_session_for_run(run, cwd, model_ref, &agent, mode)?,
        None => {
            let chatgpt = model_ref.filter(|r| local_user && chatgpt_fence::model_is_chatgpt(&state.db, r));
            state.db.create_code_session_marked(cwd, model_ref, &agent, mode, local_user, chatgpt)?
        }
    };
    state.session_status.notify_changed();
    Ok(s)
}

/// The coding agents Patchbay can drive, and whether each is installed here or, with `host`, on
/// that computer.
async fn list_agents(state: &AppState, host: Option<String>) -> CmdResult<serde_json::Value> {
    if let Some(h) = host.filter(|h| h != state.mesh.node_id()) {
        let options = state.mesh.rpc(&h, "code.new_options", serde_json::json!({})).await?;
        return Ok(options["agents"].clone());
    }
    let paths = prefs::load(&state.db).agent_paths;
    let agents = tokio::task::spawn_blocking(move || code::agents::detect_all(&paths)).await?;
    Ok(serde_json::to_value(agents)?)
}

async fn install_antigravity_agent(state: &AppState) -> CmdResult<String> {
    let prog = code::agents::install_antigravity(&state.data_dir).await?;
    let path = prog.to_string_lossy().into_owned();
    let mut prefs = prefs::load(&state.db);
    prefs.agent_paths.insert("antigravity".to_owned(), path.clone());
    prefs::save(&state.db, &prefs)?;
    Ok(path)
}

async fn clear_antigravity_auth(_state: &AppState) -> CmdResult<()> {
    tokio::task::spawn_blocking(code::agents::clear_antigravity_auth).await??;
    Ok(())
}

async fn update_code_session(
    state: &AppState,
    id: String,
    title: Option<String>,
    model_ref: Option<String>,
    pinned: Option<bool>,
    activity: Option<String>,
    archived: Option<bool>,
) -> CmdResult<()> {
    if let Some(p) = pinned {
        state.db.set_code_session_pinned(&id, p)?;
    }
    if let Some(a) = archived {
        archive_code_session(state, &id, a).await?;
    }
    if let Some(a) = activity {
        state.db.set_code_session_activity(&id, &a)?;
    }
    if let Some(t) = &title {
        state.db.set_code_session_title(&id, t, true)?;
    }
    // A running agent's switch to a ChatGPT sign-in goes through the agent's own loop, which refuses it while anything
    // is queued (a peer message kept after a stopped turn) or steered, not only while a turn runs.
    if let Some(m) = model_ref.as_ref().filter(|m| chatgpt_fence::model_is_chatgpt(&state.db, m) && state.code.is_running(&id)) {
        code_set_model_local(state, &id, code::grok_config::model_key(m)).await?;
    } else if let Some(m) = &model_ref {
        let _admitted = if chatgpt_fence::model_is_chatgpt(&state.db, m) {
            Some(chatgpt_fence::try_admission(&id).map_err(|e| CmdError(e.into()))?)
        } else {
            None
        };
        if let Some(why) = chatgpt_fence::refuse_switch(&state.db, &state.data_dir, &id, m, state.code.is_busy(&id)) {
            return Err(CmdError(why.into()));
        }
        state.db.update_code_session(&id, None, None, Some(m))?;
        chatgpt_fence::record_switch(&state.db, &id, m)?;
    }
    if model_ref.is_some() || archived.is_some() {
        announce_limits(state);
    }
    state.session_status.notify_changed();
    Ok(())
}

async fn delete_code_session(state: &AppState, id: String) -> CmdResult<()> {
    delete_code_session_as(state, id, false).await
}

/// [`delete_code_session`]; with `keep_archived` an archived session stays, even one archived while its agent is
/// being stopped here.
async fn delete_code_session_as(state: &AppState, id: String, keep_archived: bool) -> CmdResult<()> {
    if keep_archived && state.db.get_code_session(&id)?.is_some_and(|s| s.archived_at.is_some()) {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + NOTICE_BUDGET;
    stop_with_notices(state, &id, "the session was deleted", Some(deadline)).await;
    usage_reset::drop_waiting(state, &id, "the session was deleted", deadline).await;
    if keep_archived {
        #[cfg(test)]
        hold_point(state, "discard").await;
        // Before the cleanup below, which an archived session must not get.
        if !state.db.delete_unarchived_code_session(&id)? {
            return Ok(());
        }
    }
    state.code.titles.forget(&id);
    state.code.clear_turn_end(&id);
    // Must match the id `TerminalPane` opens with.
    state.terminals.close(&format!("term-{id}"));
    for key in [code::import_claude::config_dir_key(&id), code::import_claude::fallback_key(&id)] {
        state.db.with_conn(|c| c.execute("DELETE FROM settings WHERE key = ?1", [&key]))?;
    }
    state.db.delete_code_session(&id)?;
    state.session_status.clear_session(&id);
    Ok(())
}

/// Archive or restore a Code session. Archiving ends its agent first, wherever it runs; a host
/// that's offline has nothing reachable to stop, and the archive still syncs to it.
pub(crate) async fn archive_code_session(state: &AppState, id: &str, archived: bool) -> anyhow::Result<()> {
    archive_code_session_for(state, id, archived, None).await
}

/// [`archive_code_session`] for a phone (`caller`): the stop passed on to the session's host names the
/// phone and the scope the gateway attested, so the host re-checks it like any other forwarded call (R1).
pub(crate) async fn archive_code_session_for(state: &AppState, id: &str, archived: bool, caller: Option<&str>) -> anyhow::Result<()> {
    archive_code_session_guarded(state, id, archived, caller, None, NOTICE_BUDGET).await
}

/// [`archive_code_session_for`]; with `agent_caller` (the `archive_agent_session` tool) the archive refusal is checked
/// again after the queued-message notices, the last await before the stop, so a turn that began meanwhile is not stopped
/// and a refused archive keeps the held messages. `notice_budget`: how long all the notices together may take.
async fn archive_code_session_guarded(
    state: &AppState,
    id: &str,
    archived: bool,
    caller: Option<&str>,
    agent_caller: Option<&str>,
    notice_budget: std::time::Duration,
) -> anyhow::Result<()> {
    let mut stopped_here = false;
    if archived {
        match remote_host(state, id).map_err(|e| anyhow::anyhow!(e.0))? {
            Some(host) if state.mesh.connected(&host) => {
                // `archiving`: the host also tells the senders of the messages it holds for the session.
                let mut params = serde_json::json!({ "id": id, "archiving": true });
                if let Some(from) = caller {
                    gateway::stamp(state, from, &host, &mut params)?;
                }
                state.mesh.rpc(&host, "code.stop", params).await?;
            }
            Some(_) => {}
            None => {
                let deadline = std::time::Instant::now() + notice_budget;
                notice_dropped_queued(state, id, "the session was archived", Some(deadline)).await;
                if let Some(c) = agent_caller
                    && let Some(why) = archive_refusal(state, c, id, true)?
                {
                    anyhow::bail!("not archived: {why}");
                }
                let waiting = usage_reset::take_waiting(state, id);
                stop_now(state, id);
                stopped_here = true;
                // Before the session is marked: another computer refuses a notice from an archived one.
                usage_reset::drop_claimed(state, waiting, "the session was archived", Some(deadline)).await;
            }
        }
    }
    // Restoring a member of a successor lineage must not leave it with three unarchived desks (checked
    // under the lineage's lock, as a create is). A session that never was in one has no others.
    let mut _slot = None;
    if !archived {
        let root = state.db.lineage_of(id)?.unwrap_or_else(|| id.to_owned());
        _slot = Some(creator_slot_lock(&root).await?);
        let others: Vec<String> = state.db.unarchived_in_lineage(&root)?.into_iter().filter(|s| s != id).collect();
        if others.len() >= MAX_DESKS_PER_LINEAGE as usize {
            return Err(lineage_full(state, &others[0]));
        }
    }
    state.db.set_code_session_archived(id, archived)?;
    if stopped_here {
        // A message that came during the notices may have started the agent again.
        stop_now(state, id);
    }
    state.session_status.notify_changed();
    Ok(())
}

/// How often the age limit for Code sessions (`Preferences::auto_archive_days`) is applied.
const AUTO_ARCHIVE_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Archive the Code sessions this node hosts that nobody prompted for `auto_archive_days` days,
/// except pinned ones and ones mid-turn. Returns how many it archived.
async fn auto_archive_sweep(state: &AppState) -> anyhow::Result<usize> {
    let Some(days) = prefs::load(&state.db).auto_archive_days else {
        return Ok(0);
    };
    let cutoff = db::now_ms() - i64::from(days) * 24 * 60 * 60 * 1000;
    let mut archived = 0;
    for id in state.db.stale_code_session_ids(cutoff)? {
        if state.code.is_busy(&id) || state.code.is_moving(&id) {
            continue;
        }
        match archive_code_session(state, &id, true).await {
            Ok(()) => archived += 1,
            Err(e) => tracing::warn!("auto-archive of session {id}: {e:#}"),
        }
    }
    if archived > 0 {
        (state.emit)("mesh://changed", serde_json::json!({ "tables": ["code_sessions"] }));
    }
    Ok(archived)
}

/// The node hosting session `id`, when that isn't this one.
fn remote_host(state: &AppState, id: &str) -> CmdResult<Option<String>> {
    let s = state
        .db
        .get_code_session(id)?
        .ok_or_else(|| CmdError("code session not found".into()))?;
    Ok(s.host_node.filter(|h| h != state.mesh.node_id()))
}

/// Refuse to act on a session another node now hosts (a fencing check for remote commands).
fn ensure_local_host(state: &AppState, id: &str) -> anyhow::Result<()> {
    if let Some(h) = remote_host(state, id).map_err(|e| anyhow::anyhow!(e.0))? {
        anyhow::bail!("this session now runs on {}", state.mesh.member_name(&h));
    }
    Ok(())
}

/// Agent events go to this window and, live, to every other node.
fn code_sink(state: &AppState) -> code::acp::Sink {
    let state = state.clone();
    Arc::new(move |env| on_code_event(&state, env))
}

/// The agent lost the session (a live agent answering "Session not found"): restart it, which
/// reloads the session from the agent's own store, and send the refused prompt again. Once per
/// prompt, so an agent that keeps losing it ends with an error instead of a loop.
fn on_session_lost(state: &AppState, id: String, message: code::acp::UserMessage, error: String) {
    static RESENT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    let sink = code_sink(state);
    let say = {
        let id = id.clone();
        move |event| sink(code::acp::Envelope { code_session_id: id.clone(), event })
    };
    // A session made for a scheduled run is never restarted on its own: the run ends failed, and a restart that
    // came after it was closed would be an ordinary session sending the run's prompt.
    if scheduler::is_run_session(&state.db, &id) {
        let _ = scheduler::on_session_lost(&state.db, &scheduler::AppRunner(state.clone()), &id, db::now_ms());
        say(code::acp::CodeEvent::Notice { message: "The agent lost this session. A scheduled run is not restarted.".into() });
        return;
    }
    if !RESENT.lock().unwrap().insert(message.id.clone()) {
        say(code::acp::CodeEvent::Error {
            message: format!("The agent lost this session again. Press Restart to start it over.\n{error}"),
        });
        return;
    }
    // The notice first, so it's set aside with the transcript: an entry after the reset would make
    // the window drop the set-aside copy when the reload ends.
    say(code::acp::CodeEvent::Notice {
        message: "The agent lost this session. Restarting it and sending your message again…".into(),
    });
    say(code::acp::CodeEvent::Restarting {});
    let state = state.clone();
    // A thread of its own: this runs on the agent's thread, which the restart stops.
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return say(code::acp::CodeEvent::Error { message: e.to_string() }),
        };
        let resent = rt.block_on(async {
            code_start_local(&state, id.clone()).await?;
            state.code.prompt(&id, message, false).await
        });
        if let Err(e) = resent {
            say(code::acp::CodeEvent::Error { message: format!("Couldn't restart the agent: {e:#}") });
        }
    });
}

/// True when `key` has the shape of a portable plan-account id, the only keys that may leave this
/// machine: Claude Code's `<accountUuid>:<organizationUuid>` or Grok's `grok:<team id or
/// "personal">:<user id>`. An ALLOWLIST on purpose: empty or blank keys, home paths (`/x`, `~/x`,
/// `C:\x`, UNC `\\host\share`, `~\x`) and any shape nobody has thought of fail it, where a list of
/// bad shapes keeps missing one (and a UNC path would leak a host name). Segments are ASCII
/// letters, digits and `. _ - @ + = |`; a lone letter before the colon is a Windows drive. The
/// charset is wide because Grok's ids are opaque strings from its `auth.json`.
fn is_portable_plan_account(key: &str) -> bool {
    let seg = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@+=|".contains(&b));
    match key.split(':').collect::<Vec<_>>().as_slice() {
        [user, org] => *user != "grok" && seg(user) && seg(org) && user.len() > 1,
        ["grok", team, user] => seg(team) && seg(user),
        _ => false,
    }
}

/// The mesh payload for a plan report, or `None` when the account is not a portable id (see
/// [`is_portable_plan_account`]). The one gate every outbound plan-usage path goes through (the
/// live report, a Grok seat's report and `greeting()`). Residual, by design: with HOME
/// unresolvable a local session can still resolve to the empty account and be gated under it
/// (`default_plan_account` falls back to `("", None)`; `Hit::message` handles an empty name).
fn shareable_plan_report<L: serde::Serialize>(account: &str, name: &Option<String>, limits: &L) -> Option<serde_json::Value> {
    is_portable_plan_account(account).then(|| serde_json::json!({ "account": account, "name": name, "limits": limits }))
}

/// True when `id` may leave this machine as a Cursor / Antigravity account id: what those producers
/// emit is Cursor's `userId` (a number or string), a JWT `sub`, an email address, or the last-resort
/// `token:<fingerprint>` (`antigravity_auth::token_id`), which must be the hash form; older forms are
/// not shared. Same allowlist charset as [`is_portable_plan_account`]; no path separators, `~`, spaces or
/// empty/dots-only ids.
fn is_portable_provider_account_id(id: &str) -> bool {
    if let Some(hash) = id.strip_prefix("token:") {
        return hash.len() == antigravity_auth::TOKEN_ID_HEX && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    }
    !id.is_empty()
        && id.len() <= 512
        && !id.bytes().all(|b| b == b'.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@+=|".contains(&b))
}

/// True for a `token:` account id that is not the hash form: only a version before the hash made those. A Cursor or
/// Antigravity report under one is dropped, so its usage is unknown until the next poll.
fn is_old_token_account_id(id: &str) -> bool {
    id.starts_with("token:") && !is_portable_provider_account_id(id)
}

/// The mesh payload for a Cursor / Antigravity report, or `None` when its account id is not
/// portable. `limits` also carries the account id (and a display email, which is not a key).
fn shareable_provider_report<L: serde::Serialize>(account_id: &str, limits: &L) -> Option<serde_json::Value> {
    is_portable_provider_account_id(account_id).then(|| serde_json::json!({ "accountId": account_id, "limits": limits }))
}

#[cfg(test)]
pub(crate) static WITHHELD_PLAN_LOGS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Log a withheld key once (its length only, never the key, which may be a path) so a legitimate
/// account that fails an allowlist is not a silent stop.
fn note_withheld_account(account: &str) {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    if SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(account.to_owned()) {
        tracing::info!("plan usage for an account key of {} characters is not shared: not a portable account id", account.len());
        #[cfg(test)]
        WITHHELD_PLAN_LOGS.lock().unwrap_or_else(|e| e.into_inner()).push(account.len());
    }
}

/// [`shareable_plan_report`] for a real send, logging what it withholds.
fn outbound_plan_report<L: serde::Serialize>(account: &str, name: &Option<String>, limits: &L) -> Option<serde_json::Value> {
    let report = shareable_plan_report(account, name, limits);
    if report.is_none() {
        note_withheld_account(account);
    }
    report
}

/// [`shareable_provider_report`] for a real send, logging what it withholds.
fn outbound_provider_report<L: serde::Serialize>(account_id: &str, limits: &L) -> Option<serde_json::Value> {
    let report = shareable_provider_report(account_id, limits);
    if report.is_none() {
        note_withheld_account(account_id);
    }
    report
}

fn on_code_event(state: &AppState, env: code::acp::Envelope) {
    use code::acp::CodeEvent;
    // Limit announcements use the live feed without touching activity or the transcript state.
    if matches!(env.event, CodeEvent::Limited { .. }) {
        let v = state.mesh.broadcast_event(code::acp::EVENT, serde_json::to_value(&env).unwrap_or_default());
        (state.emit)(code::acp::EVENT, v);
        return;
    }
    // A held message became this prompt. Before anything else: the agent loop emits the event before it
    // sends the prompt, so a crash from here on can't deliver the message a second time.
    if let CodeEvent::UserPrompt { prompt_id, origin, delivery: code::acp::Delivery::Sent | code::acp::Delivery::Steered, .. } = &env.event
        && code::acp::is_agent_message_origin(origin)
        && let Err(e) = held::delivered(&state.db, prompt_id, &env.code_session_id, origin)
    {
        tracing::error!("held message {prompt_id} was delivered but not marked: {e:#}");
    }
    // An open scheduled run: a request for a person stops it, a finished turn ends it.
    scheduler::on_event(state, &env.code_session_id, &env.event);
    // A queue that died with its loop (pb-20261111-74): tell every peer sender its message
    // was dropped, never delivered — here, where the mesh lives. Not a window event (the
    // window hears `Unqueued` from the loop), so it never reaches the delivery log either.
    // A thread of its own: this runs on the agent's thread, whose runtime the ending loop
    // is about to drop (`api::spawn` would land there and die with it).
    if let CodeEvent::QueueDropped { entries, reason } = &env.event {
        let (state, id, entries, reason) =
            (state.clone(), env.code_session_id.clone(), entries.clone(), reason.clone());
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!("no runtime to tell senders of a dropped queue: {e}");
                    return;
                }
            };
            rt.block_on(tell_senders_of_dropped(&state, &id, entries, &reason));
        });
        return;
    }
    // The delivery log (pb-20261111-46): a peer message's turn starting or failing.
    // The same hook says how the turn ended; a failed one tells its origin senders (pb-20261111-28).
    // A thread of its own, like the dropped-queue notice above: the agent's runtime can end with it.
    if let Some(bridge) = state.agent_message_bridge.get()
        && let Some(mut ended) = bridge.log_code_event(&env.code_session_id, &env.event)
        && cancel_reason_as_failure(state, &mut ended)
    {
        let state = state.clone();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!("no runtime to tell senders of a failed turn: {e}");
                    return;
                }
            };
            rt.block_on(notify_turn_failure(&state, ended));
        });
    }
    let id = &env.code_session_id;
    let changed_limit = match &env.event {
        CodeEvent::TurnFailed { kind, resets_at, reset_from_clock, facts, .. } => {
            let session = state.db.get_code_session(id).ok().flatten();
            if let Some(bridge) = state.agent_message_bridge.get() {
                let (agent, model) = session.as_ref().map_or(("", None), |s| (s.agent.as_str(), s.model_ref.as_deref()));
                let model = model.filter(|m| state.db.get_model(m).is_ok_and(|m| m.is_some()));
                bridge.log_turn_failed(id, agent, model, kind, facts);
            }
            if turn_failure::is_limit_kind(kind)
                && let Some(session) = session
                && hosted_here(state, &session)
            {
                let now = code::plan_limits::now();
                let until = resets_at.and_then(|t| i64::try_from(turn_failure::reset_seconds(t)).ok())
                    .or_else(|| {
                        let (account, _) = plan_account_for(state, &prefs::load(&state.db), &session)?;
                        state.code.plan.account(&account).latest?.hit(95, now).map(|hit| hit.resets_at)
                    });
                if let Some(limit) = code::session_limit::provider_limit(until, *reset_from_clock, now)
                    && state.provider_limits.record(&state.db, &session, limit)
                {
                    announce_limits(state);
                }
            }
            return; // internal evidence, not a transcript event
        }
        CodeEvent::UserPrompt { delivery: code::acp::Delivery::Sent, .. } =>
            state.provider_limits.clear(&state.db, id, true),
        CodeEvent::PromptDone { stop_reason, .. }
            if stop_reason.as_str().is_some_and(|reason| !matches!(reason, "error" | "refusal" | "cancelled")) =>
            state.provider_limits.clear(&state.db, id, false),
        _ => false,
    };
    if changed_limit {
        announce_limits(state);
    }
    // A session on a Grok login has no response headers to read its usage from: ask the billing
    // endpoint after each model call and each finished turn (at most once per gap per login).
    if matches!(env.event, CodeEvent::ContextUsage { .. } | CodeEvent::SessionStatus { .. } | CodeEvent::PromptDone { .. })
        && let Some((home, base_url)) = grok_login_of_session(state, &env.code_session_id)
    {
        let s = state.clone();
        api::spawn(async move { poll_grok_plan(&s, home, base_url, false).await });
    }
    if let CodeEvent::PlanLimits { limits } = env.event {
        // Only sessions on a Claude plan report limits; one that can't be placed counts as the default login's.
        let (account, name) = plan_account(state, &prefs::load(&state.db), &env.code_session_id).unwrap_or_else(default_plan_account);
        // Upgrade a local path fallback to the portable account id when `.claude.json` has it.
        let (account, name) = resolve_plan_account(&state.db, &account, name);
        if let Some(tagged) = outbound_plan_report(&account, &name, &limits) {
            if account == default_plan_account().0 {
                note_default_plan_portable(state.mesh.node_id(), true);
            }
            state.mesh.broadcast_event(MESH_PLAN_LIMITS_EVENT, tagged);
        } else if account == default_plan_account().0 || is_default_claude_dir_path(&account) {
            note_default_plan_portable(state.mesh.node_id(), false);
        }
        adopt_plan_limits(state, &account, name, limits, true);
        return;
    }
    if let CodeEvent::SessionLost { message, error } = env.event {
        on_session_lost(state, env.code_session_id, message, error);
        return;
    }
    track_titles(state, &env);
    {
        let mesh = &state.mesh;
        let turn_over = match &env.event {
            CodeEvent::PromptDone { .. } => true,
            CodeEvent::Status { state, .. } => state == "exited",
            _ => false,
        };
        if turn_over {
            state.code.set_busy(&env.code_session_id, false);
            // pb-20261111-22: the turn ended (done, error, or user Stop) — clear the active flag;
            // only a death MID-turn leaves it set for the relaunch picker. During a quit the
            // death throes of stop_all are not a turn end: flags stay set (Quit now -> relaunch).
            if !state.shutting_down.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = state.db.set_code_session_active_turn(&env.code_session_id, None);
            }
            state.code.plan.sessions.turn_ended(&env.code_session_id);
            state.code.cursor_plan.sessions.turn_ended(&env.code_session_id);
        }
        // Any delivery (sent, steered, queued) is a user message the session now has: "Set role..." reads this.
        if matches!(env.event, CodeEvent::UserPrompt { .. }) {
            let _ = state.db.mark_code_session_prompted(&env.code_session_id);
        }
        if matches!(env.event, CodeEvent::UserPrompt { delivery: code::acp::Delivery::Sent, .. }) {
            state.code.set_busy(&env.code_session_id, true);
            // pb-20261111-22: a turn is in flight — mark the continuous active set.
            let _ = state.db.set_code_session_active_turn(&env.code_session_id, Some(crate::db::now_ms()));
            // A new turn is in flight: the last turn's outcome no longer says anything about
            // this session, and a fixed error must stop reading as `stuck` (pb-20261110-04).
            state.code.clear_turn_end(&env.code_session_id);
            if state.code.cursor_plan.sessions.cancel_resume(&env.code_session_id) {
                save_cursor_resumes(state);
            }
            if state.code.plan.sessions.cancel_resume(&env.code_session_id) {
                save_resumes(state);
            }
        }
        {
            let mut live = state.live.lock().unwrap();
            let id = env.code_session_id.clone();
            let ev = serde_json::to_value(&env.event).unwrap_or_default();
            // Anything but our own stall report is a sign of life (`code::stall`).
            if !matches!(env.event, CodeEvent::Stalled { .. })
                && state.code.stall.touch(&id)
                && let Some(l) = live.get_mut(&id)
            {
                l.stalled = None;
            }
            match &env.event {
                // The run before is over: until this one is ready it only loads what the file has.
                CodeEvent::Status { state: s, .. } if s == "starting" => {
                    if let Some(l) = live.get_mut(&id) {
                        l.ready = None;
                    }
                }
                CodeEvent::Stalled { .. } => live.entry(id).or_default().stalled = Some(ev),
                CodeEvent::SessionReady { .. } => {
                    // R2-1: record ACP initialize agentInfo.version for this launch (cleared at
                    // spawn). Adapter self-report — drift guard, not binary authentication.
                    if let Some(ver) = ev["agentInfo"]["version"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if let Ok(tdb) = teams::TeamsDb::open(&state.data_dir) {
                            let _ = tdb.mark_acp_runtime_version(&id, ver);
                        }
                    }
                    let l = live.entry(id).or_default();
                    l.ready = Some(ev);
                    l.auth = None;
                }
                CodeEvent::Config { .. } => {
                    // A window attaching later replays `ready`, so it has to carry the model, modes
                    // and options as they are now, not as the agent started. Same merge as the
                    // front end's `config` event: models and modes stay when absent.
                    if let Some(r) = live.get_mut(&id).and_then(|l| l.ready.as_mut()) {
                        for key in ["models", "modes"] {
                            if !ev[key].is_null() {
                                r[key] = ev[key].clone();
                            }
                        }
                        r["configOptions"] = ev["configOptions"].clone();
                    }
                }
                CodeEvent::ApprovalGaps { .. } => {
                    // The same text for a window attaching later, which replays `ready`.
                    if let Some(r) = live.get_mut(&id).and_then(|l| l.ready.as_mut()) {
                        r["approvalGaps"] = ev["gaps"].clone();
                    }
                }
                CodeEvent::AuthRequired { .. } => live.entry(id).or_default().auth = Some(ev),
                CodeEvent::AuthResolved => {
                    if let Some(l) = live.get_mut(&id) {
                        l.auth = None;
                    }
                }
                CodeEvent::Usage { .. } => live.entry(id).or_default().usage = Some(ev),
                CodeEvent::Update { update } if update["sessionUpdate"] == "plan" => {
                    live.entry(id).or_default().plan = Some(ev)
                }
                CodeEvent::Update { update } if update["sessionUpdate"] == "available_commands_update" => {
                    if update["availableCommands"].is_array() {
                        live.entry(id).or_default().commands = Some(update["availableCommands"].clone());
                    }
                }
                CodeEvent::Update { update }
                    if matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update")) =>
                {
                    if let Some(call) = update["toolCallId"].as_str() {
                        let tools = &mut live.entry(id).or_default().tools;
                        match update["status"].as_str() {
                            Some(status) => {
                                tools.insert(call.to_owned(), status.to_owned());
                            }
                            // A new call without a status is pending (ACP's default); a known one
                            // left it out because it didn't change.
                            None if update["sessionUpdate"] == "tool_call" => {
                                tools.entry(call.to_owned()).or_insert_with(|| "pending".to_owned());
                            }
                            None => {}
                        }
                    }
                }
                CodeEvent::Permission { request_id, .. } => {
                    live.entry(id).or_default().permissions.push((request_id.clone(), ev))
                }
                CodeEvent::PermissionResolved { request_id } => {
                    if let Some(l) = live.get_mut(&id) {
                        l.permissions.retain(|(r, _)| r != request_id);
                    }
                }
                CodeEvent::Question { request_id, .. } => {
                    live.entry(id).or_default().questions.push((request_id.clone(), ev))
                }
                CodeEvent::QuestionResolved { request_id } => {
                    if let Some(l) = live.get_mut(&id) {
                        l.questions.retain(|(r, _)| r != request_id);
                    }
                }
                CodeEvent::Status { state: s, .. } if s == "exited" => {
                    live.remove(&id);
                    state.code.stall.forget(&id);
                }
                // How the turn ended is the evidence `session_status` serves `done` and
                // `stuck` from: affirmative, never inferred from the agent going quiet.
                CodeEvent::PromptDone { stop_reason, .. } => {
                    let end = match stop_reason.as_str() {
                        Some("error") => code::TurnEnd::Error("the turn ended with an error".into()),
                        Some("refusal") => code::TurnEnd::Error("the model declined the request".into()),
                        _ => code::TurnEnd::Clean,
                    };
                    state.code.note_turn_end(&id, end);
                }
                CodeEvent::Error { message } => state.code.note_turn_end(&id, code::TurnEnd::Error(message.clone())),
                _ => {}
            }
        }
        let preview_updated = state.session_status.record_code_event(&env.code_session_id, &env.event);
        if preview_updated || status_relevant_event(&env.event) {
            state.session_status.notify_changed();
        }
        // Stamped with its point, so phones and windows can resume from it.
        let v = mesh.broadcast_event(code::acp::EVENT, serde_json::to_value(&env).unwrap_or_default());
        (state.emit)(code::acp::EVENT, v);
    }
}

fn status_relevant_event(ev: &code::acp::CodeEvent) -> bool {
    use code::acp::CodeEvent;
    matches!(
        ev,
        CodeEvent::UserPrompt { .. }
            | CodeEvent::Permission { .. }
            | CodeEvent::PermissionResolved { .. }
            | CodeEvent::Question { .. }
            | CodeEvent::QuestionResolved { .. }
            | CodeEvent::AuthRequired { .. }
            | CodeEvent::AuthResolved
            | CodeEvent::PromptDone { .. }
            | CodeEvent::Error { .. }
            | CodeEvent::Status { .. }
            | CodeEvent::SessionReady { .. }
            | CodeEvent::Restarting {}
            | CodeEvent::Title { .. }
            | CodeEvent::Stalled { .. }
    )
}

/// Each Claude account's last reported plan usage and its distinct reports of the last eight
/// days, saved so the panel and the guard have them after a restart; reset times say when they go stale.
const PLAN_ACCOUNTS_KEY: &str = "claude.planByAccount";
/// Before accounts were told apart: the one account's limits and history, read once to migrate.
const PLAN_LIMITS_KEY: &str = "claude.planLimits";
const PLAN_HISTORY_KEY: &str = "claude.planHistory";
const PLAN_LIMITS_EVENT: &str = "code://plan-limits";
/// A report one member saw, shared with the others, tagged with its account (`claude_auth::account`).
const MESH_PLAN_LIMITS_EVENT: &str = "mesh://plan-limits";
pub(crate) const UNIDENTIFIED_DEFAULT_PLAN_LOG: &str =
    "plan usage not shared: default account has no portable identity";

#[cfg(test)]
pub(crate) static UNIDENTIFIED_DEFAULT_PLAN_LOGS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) const UNTAGGED_PLAN_LOG: &str =
    "ignoring untagged plan usage (older Patchbay; upgrade to share usage)";

#[cfg(test)]
pub(crate) static UNTAGGED_PLAN_LOGS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// Log once per member per state change when a peer sends plan usage with no account tag, and
/// forget it once the member sends a tagged report (so a downgrade or upgrade logs again).
fn note_untagged_plan_member(member: &str, untagged: bool) {
    static UNTAGGED: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut set = UNTAGGED.lock().unwrap();
    if !untagged {
        set.remove(member);
    } else if set.insert(member.to_owned()) {
        let line = format!("{UNTAGGED_PLAN_LOG} from {member}");
        tracing::info!("{line}");
        #[cfg(test)]
        UNTAGGED_PLAN_LOGS.lock().unwrap().push((member.to_owned(), line));
    }
}

/// Log once per state transition per node when the sender's default Claude account lacks a
/// portable identity, and clear that state once a portable default identity is observed.
fn note_default_plan_portable(node_id: &str, portable: bool) {
    static UNIDENTIFIED: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut set = UNIDENTIFIED.lock().unwrap();
    if portable {
        set.remove(node_id);
    } else if set.insert(node_id.to_owned()) {
        tracing::info!("{UNIDENTIFIED_DEFAULT_PLAN_LOG}");
        #[cfg(test)]
        UNIDENTIFIED_DEFAULT_PLAN_LOGS
            .lock()
            .unwrap()
            .push((node_id.to_owned(), UNIDENTIFIED_DEFAULT_PLAN_LOG.to_owned()));
    }
}

/// Take a plan report seen here, or one from another member that is newer than ours for its account.
fn adopt_plan_limits(state: &AppState, account: &str, name: Option<String>, limits: code::plan_limits::PlanLimits, seen_here: bool) {
    let (account, name) = resolve_plan_account(&state.db, account, name);
    let _ = fold_live_plan_accounts(state);
    if !seen_here && state.code.plan.account(&account).latest.is_some_and(|old| old.observed_at >= limits.observed_at) {
        return;
    }
    state.code.plan.record(&account, name, limits);
    let accounts = state.code.plan.accounts();
    let _ = state.db.set_setting(PLAN_ACCOUNTS_KEY, &serde_json::to_string(&accounts).unwrap_or_default());
    (state.emit)(PLAN_LIMITS_EVENT, serde_json::to_value(plan_views_from(state, accounts)).unwrap_or_default());
    enforce_plan_limit(state);
    announce_limits(state);
}

fn fold_live_plan_accounts(state: &AppState) -> std::collections::BTreeMap<String, code::plan_limits::Account> {
    let raw = state.code.plan.accounts();
    if !raw.keys().any(|k| claude_auth::is_path_account_key(k)) {
        return raw;
    }
    let folded = fold_plan_accounts(&state.db, raw.clone());
    if folded != raw {
        state.code.plan.set_accounts(folded.clone());
        let _ = state.db.set_setting(PLAN_ACCOUNTS_KEY, &serde_json::to_string(&folded).unwrap_or_default());
    }
    folded
}

/// Sessions the usage guard stopped that get prompted again when the limit lifts
/// (`UsageLimit::auto_resume`), kept across restarts.
const PLAN_RESUME_KEY: &str = "claude.planResume";

fn save_resumes(state: &AppState) {
    let _ = state.db.set_setting(PLAN_RESUME_KEY, &serde_json::to_string(&state.code.plan.sessions.resumes()).unwrap_or_default());
}

fn load_plan_accounts(db: &Db) -> std::collections::BTreeMap<String, code::plan_limits::Account> {
    let get = |k| db.get_setting(k).ok().flatten();
    let raw = if let Some(m) = get(PLAN_ACCOUNTS_KEY)
        .and_then(|j| serde_json::from_str::<std::collections::BTreeMap<String, code::plan_limits::Account>>(&j).ok())
    {
        m
    } else {
        let old = code::plan_limits::Account {
            latest: get(PLAN_LIMITS_KEY).and_then(|j| serde_json::from_str(&j).ok()),
            history: get(PLAN_HISTORY_KEY).and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default(),
            name: None,
        };
        if old == Default::default() {
            return Default::default();
        }
        let (account, name) = default_plan_account();
        [(account, code::plan_limits::Account { name, ..old })].into()
    };
    let folded = fold_plan_accounts(db, raw.clone());
    // Persist the fold so a foreign path key (e.g. another member's `~/.claude`) doesn't return.
    if folded != raw {
        let _ = db.set_setting(PLAN_ACCOUNTS_KEY, &serde_json::to_string(&folded).unwrap_or_default());
    }
    folded
}

/// Config-directory paths this computer uses for a Claude login (default + providers + sessions).
fn local_claude_dir_paths(db: &Db) -> std::collections::HashSet<PathBuf> {
    let mut dirs = std::collections::HashSet::new();
    if let Ok(d) = claude_auth::resolve_dir(None) {
        dirs.insert(claude_auth::canonical_dir(&d));
    }
    if let Ok(h) = claude_auth::home() {
        dirs.insert(claude_auth::canonical_dir(&h.join(".claude")));
    }
    for (p, _) in db.list_providers().unwrap_or_default() {
        if p.auth_mode == db::AuthMode::ClaudeLogin
            && let Ok(d) = claude_auth::resolve_dir(p.claude_config_dir.as_deref())
        {
            dirs.insert(claude_auth::canonical_dir(&d));
        }
    }
    for s in db.list_code_sessions().unwrap_or_default() {
        if let Some(dir) = db.get_setting(&code::import_claude::config_dir_key(&s.id)).ok().flatten()
            && let Ok(d) = claude_auth::resolve_dir(Some(&dir))
        {
            dirs.insert(claude_auth::canonical_dir(&d));
        }
    }
    dirs
}

/// True when `account` resolves to this machine's default Claude config directory (after
/// resolving symlinks, trailing slashes, and `$CLAUDE_CONFIG_DIR`).
pub(crate) fn is_default_claude_dir_path(account: &str) -> bool {
    let Ok(dir) = claude_auth::resolve_dir(Some(account)) else {
        return false;
    };
    if let Ok(def) = claude_auth::resolve_dir(None)
        && claude_auth::same_dir(&dir, &def)
    {
        return true;
    }
    if let Ok(h) = claude_auth::home()
        && claude_auth::same_dir(&dir, &h.join(".claude"))
    {
        return true;
    }
    false
}

/// Map a reported account key onto the id this computer should store it under.
///
/// Path fallbacks are only meaningful on the machine that owns that directory. A path from
/// another member (or an old local path once Claude Code has recorded the real account id)
/// collapses onto that login's portable id, or onto this computer's default login.
fn resolve_plan_account(db: &Db, account: &str, name: Option<String>) -> (String, Option<String>) {
    if !claude_auth::is_path_account_key(account) {
        return (account.to_owned(), name);
    }
    // Path → portable id when this directory's `.claude.json` now has oauthAccount.
    let resolved = claude_auth::resolve_dir(Some(account)).ok();
    if let Some(ref dir) = resolved {
        let (key, n) = claude_auth::account(dir);
        if !claude_auth::is_path_account_key(&key) {
            return (key, name.or(n));
        }
    }
    let local = local_claude_dir_paths(db);
    if resolved
        .as_ref()
        .is_some_and(|d| local.contains(&claude_auth::canonical_dir(d)))
    {
        // Default dir (including via symlink or trailing slash): normalize onto the default key.
        if is_default_claude_dir_path(account) {
            let (d, n) = default_plan_account();
            return (d, name.or(n));
        }
        return (
            resolved
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_else(|| account.to_owned()),
            name,
        );
    }
    // Foreign path (another member's config dir): same as an untagged report.
    let (d, n) = default_plan_account();
    (d, name.or(n))
}

fn fold_plan_accounts(
    db: &Db,
    raw: std::collections::BTreeMap<String, code::plan_limits::Account>,
) -> std::collections::BTreeMap<String, code::plan_limits::Account> {
    let mut out: std::collections::BTreeMap<String, code::plan_limits::Account> = std::collections::BTreeMap::new();
    for (account, usage) in raw {
        let (key, name) = resolve_plan_account(db, &account, usage.name.clone());
        let mut usage = usage;
        if name.is_some() {
            usage.name = name;
        }
        out.entry(key).or_default().absorb(usage);
    }
    out
}

/// The account Claude Code itself signs in with, and its organization's name.
fn default_plan_account() -> (String, Option<String>) {
    // The setting IS known here (none: the ambient one), so the tier is read from the item
    // `access_token` reads, not from a guess about a resolved path.
    claude_auth::account_for(None).unwrap_or_default()
}

/// One Claude account's usage, named for the panel.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanView {
    account: String,
    /// "Claude Code login" for the default account, else the Claude login providers that use it,
    /// else its organization's name.
    label: String,
    #[serde(flatten)]
    usage: code::plan_limits::Account,
}

fn plan_views(state: &AppState) -> Vec<PlanView> {
    plan_views_from(state, fold_live_plan_accounts(state))
}

fn plan_views_from(
    state: &AppState,
    accounts: std::collections::BTreeMap<String, code::plan_limits::Account>,
) -> Vec<PlanView> {
    let (default, _) = default_plan_account();
    let providers = state.db.list_providers().unwrap_or_default();
    accounts
        .into_iter()
        .map(|(account, usage)| {
            let names: Vec<_> = providers
                .iter()
                .filter(|(p, _)| is_login_provider(p) && provider_plan_account(p).as_deref() == Some(account.as_str()))
                .map(|(p, _)| p.name.as_str())
                .collect();
            let label = if account == default {
                "Claude Code login".to_owned()
            } else if names.is_empty() {
                usage.name.clone().unwrap_or_else(|| account.clone())
            } else {
                names.join(", ")
            };
            PlanView { account, label, usage }
        })
        .collect()
}

async fn plan_accounts(state: &AppState) -> CmdResult<Vec<PlanView>> {
    Ok(plan_views(state))
}

/// Last Cursor plan report saved for the panel and the guard; reset times say when it goes stale.
const CURSOR_PLAN_KEY: &str = "cursor.planLimits";
const CURSOR_PLAN_EVENT: &str = "code://cursor-plan-limits";
/// A report one member fetched, shared with the others, tagged with its Cursor account id.
const MESH_CURSOR_PLAN_EVENT: &str = "mesh://cursor-plan-limits";
const CURSOR_PLAN_RESUME_KEY: &str = "cursor.planResume";

/// Last Antigravity plan report saved for the sidebar gauge.
const ANTIGRAVITY_PLAN_KEY: &str = "antigravity.planLimits";
const ANTIGRAVITY_PLAN_EVENT: &str = "code://antigravity-plan-limits";
/// A report one member fetched, shared with the others, tagged with its Google account id.
const MESH_ANTIGRAVITY_PLAN_EVENT: &str = "mesh://antigravity-plan-limits";

fn save_cursor_plan(state: &AppState) {
    if let Some(l) = state.code.cursor_plan.latest() {
        let _ = state.db.set_setting(CURSOR_PLAN_KEY, &serde_json::to_string(&l).unwrap_or_default());
    }
}

fn save_antigravity_plan(state: &AppState) {
    if let Some(l) = state.code.antigravity_plan.latest() {
        let _ = state
            .db
            .set_setting(ANTIGRAVITY_PLAN_KEY, &serde_json::to_string(&l).unwrap_or_default());
    }
}

fn save_cursor_resumes(state: &AppState) {
    let _ = state
        .db
        .set_setting(CURSOR_PLAN_RESUME_KEY, &serde_json::to_string(&state.code.cursor_plan.sessions.resumes()).unwrap_or_default());
}

/// Take a Cursor plan report seen here, or a newer one from another member for the same account.
fn adopt_cursor_plan(state: &AppState, mut limits: code::cursor_plan::CursorPlanLimits, seen_here: bool) {
    if is_old_token_account_id(&limits.account_id) {
        return;
    }
    if seen_here {
        state.code.cursor_plan.record(limits.clone());
    } else {
        limits.observed_at = limits.observed_at.min(code::cursor_plan::now());
        let local = state.code.cursor_plan.latest().map(|l| l.account_id);
        // Peers with no local Cursor login still show a report; those with a different account only keep it.
        if !state.code.cursor_plan.adopt_mesh(limits.clone(), local.as_deref()) {
            return;
        }
    }
    save_cursor_plan(state);
    (state.emit)(CURSOR_PLAN_EVENT, serde_json::to_value(&limits).unwrap_or_default());
    if seen_here && let Some(tagged) = outbound_provider_report(&limits.account_id, &limits) {
        state.mesh.broadcast_event(MESH_CURSOR_PLAN_EVENT, tagged);
    }
    enforce_cursor_plan_limit(state);
    announce_limits(state);
}

async fn cursor_plan_limits(state: &AppState) -> CmdResult<Option<code::cursor_plan::CursorPlanLimits>> {
    Ok(state.code.cursor_plan.latest())
}

/// Claude, Cursor, or Antigravity plan usage for one Code session, or null when the session does
/// not consume any of those plans.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum SessionPlanUsageView {
    Claude {
        label: String,
        account: String,
        latest: Option<code::plan_limits::PlanLimits>,
    },
    Cursor {
        limits: Option<code::cursor_plan::CursorPlanLimits>,
    },
    Antigravity {
        limits: Option<code::antigravity_plan::AntigravityPlanLimits>,
    },
}

async fn session_plan_usage(state: &AppState, id: String) -> CmdResult<Option<SessionPlanUsageView>> {
    Ok(session_plan_usage_local(state, &id))
}

pub(crate) fn session_plan_usage_local(state: &AppState, id: &str) -> Option<SessionPlanUsageView> {
    if on_cursor_session(state, id) {
        return Some(SessionPlanUsageView::Cursor { limits: state.code.cursor_plan.latest() });
    }
    if on_antigravity_session(state, id) || antigravity_provider_for_session(state, id).is_some() {
        return Some(SessionPlanUsageView::Antigravity {
            limits: state.code.antigravity_plan.latest(),
        });
    }
    let prefs = prefs::load(&state.db);
    let (account, name) = plan_account(state, &prefs, id)?;
    let (account, _) = resolve_plan_account(&state.db, &account, name);
    let view = plan_views(state).into_iter().find(|v| v.account == account);
    let (label, latest) = match view {
        Some(v) => (v.label, v.usage.latest),
        None => {
            let (default, _) = default_plan_account();
            let label = if account == default {
                "Claude Code login".to_owned()
            } else {
                account.clone()
            };
            (label, None)
        }
    };
    Some(SessionPlanUsageView::Claude { label, account, latest })
}

/// The Cursor plan blade is open: poll while it is, even with no running Cursor session.
async fn cursor_plan_watching(state: &AppState, open: bool) -> CmdResult<()> {
    state.code.cursor_plan.set_blade_open(open);
    if open {
        poll_cursor_plan(state).await;
    }
    Ok(())
}

async fn antigravity_plan_limits(
    state: &AppState,
) -> CmdResult<Option<code::antigravity_plan::AntigravityPlanLimits>> {
    Ok(state.code.antigravity_plan.latest())
}

/// The Antigravity plan blade is open: poll while it is, even with no running Antigravity session.
async fn antigravity_plan_watching(state: &AppState, open: bool) -> CmdResult<()> {
    state.code.antigravity_plan.set_blade_open(open);
    if open {
        poll_antigravity_plan(state).await;
    }
    Ok(())
}

fn on_cursor_session(state: &AppState, id: &str) -> bool {
    state
        .db
        .get_code_session(id)
        .ok()
        .flatten()
        .is_some_and(|s| code::agents::AgentKind::parse(&s.agent) == Some(code::agents::AgentKind::Cursor))
}

fn on_antigravity_session(state: &AppState, id: &str) -> bool {
    state
        .db
        .get_code_session(id)
        .ok()
        .flatten()
        .is_some_and(|s| code::agents::AgentKind::parse(&s.agent) == Some(code::agents::AgentKind::Antigravity))
}

fn antigravity_provider_for_session(state: &AppState, id: &str) -> Option<Provider> {
    let session = state.db.get_code_session(id).ok().flatten()?;
    if !matches!(session.agent.as_str(), "patchbay" | "grok") { return None; }
    let model_ref = session.model_ref?;
    let model = state.db.get_model(&model_ref).ok().flatten()?;
    let (provider, _) = state.db.get_provider(&model.provider_id).ok().flatten()?;
    (provider.kind == db::ProviderKind::Gemini && provider.auth_mode == db::AuthMode::AntigravityLogin).then_some(provider)
}

fn any_running_cursor(state: &AppState) -> bool {
    state
        .db
        .list_code_sessions()
        .ok()
        .into_iter()
        .flatten()
        .any(|s| s.agent == code::agents::AgentKind::Cursor.id() && state.code.is_running(&s.id))
}

fn any_running_antigravity(state: &AppState) -> bool {
    state
        .db
        .list_code_sessions()
        .ok()
        .into_iter()
        .flatten()
        .any(|s| state.code.is_running(&s.id) && (s.agent == code::agents::AgentKind::Antigravity.id() || antigravity_provider_for_session(state, &s.id).is_some()))
}

fn running_antigravity_home(state: &AppState) -> Option<String> {
    state.db.list_code_sessions().ok()?.into_iter()
        .filter(|s| state.code.is_running(&s.id))
        .find_map(|s| antigravity_provider_for_session(state, &s.id))
        .and_then(|p| p.gemini_home)
}

/// Take an Antigravity plan report seen here, or a newer one from another member for the same account.
fn adopt_antigravity_plan(
    state: &AppState,
    mut limits: code::antigravity_plan::AntigravityPlanLimits,
    seen_here: bool,
) {
    if is_old_token_account_id(&limits.account_id) {
        return;
    }
    if seen_here {
        state.code.antigravity_plan.record(limits.clone());
    } else {
        limits.observed_at = limits.observed_at.min(code::antigravity_plan::now());
        let local = state.code.antigravity_plan.latest().map(|l| l.account_id);
        if !state.code.antigravity_plan.adopt_mesh(limits.clone(), local.as_deref()) {
            return;
        }
    }
    save_antigravity_plan(state);
    (state.emit)(ANTIGRAVITY_PLAN_EVENT, serde_json::to_value(&limits).unwrap_or_default());
    if seen_here && let Some(tagged) = outbound_provider_report(&limits.account_id, &limits) {
        state.mesh.broadcast_event(MESH_ANTIGRAVITY_PLAN_EVENT, tagged);
    }
}

/// Poll Antigravity quota when a session is running here or the blade is open, unless a fresh
/// report (local or mesh) for this account already covers the window.
async fn poll_antigravity_plan(state: &AppState) {
    if !state.code.antigravity_plan.blade_open() && !any_running_antigravity(state) {
        return;
    }
    let now = code::antigravity_plan::now();
    if state.code.antigravity_plan.latest().is_some_and(|l| l.is_fresh(now)) {
        return;
    }
    let gemini_home = running_antigravity_home(state);
    if gemini_home.is_none() { match code::antigravity_plan::auth_kind().await {
        code::antigravity_plan::AntigravityAuthKind::ApiKey => {
            let email = None;
            let limits = code::antigravity_plan::AntigravityPlanLimits::unavailable(
                "api-key".into(),
                email,
                "Gemini API key auth has no Google plan quota. Sign in with a Google account in Antigravity to see plan usage.".into(),
                now,
            );
            adopt_antigravity_plan(state, limits, true);
            return;
        }
        code::antigravity_plan::AntigravityAuthKind::Missing => {
            tracing::debug!("antigravity plan: no Antigravity auth configured");
            return;
        }
        code::antigravity_plan::AntigravityAuthKind::Oauth => {}
    }}
    let Some(auth) = code::antigravity_plan::load_auth_for(gemini_home.as_deref()).await else {
        tracing::debug!("antigravity plan: no readable local Google OAuth login");
        // No usable login (disk sources missing/invalid and the keychain fallback denied or
        // deferred): record the `unavailable` report instead of retrying — and therefore
        // re-prompting — every TICK. Fresh for FRESH_SECS, so the loop itself backs off too.
        let limits = code::antigravity_plan::AntigravityPlanLimits::unavailable(
            "unreadable".into(),
            None,
            "Could not read or refresh the Antigravity Google login from disk or the keychain. Sign in again in Antigravity to see plan usage.".into(),
            now,
        );
        adopt_antigravity_plan(state, limits, true);
        return;
    };
    if state
        .code
        .antigravity_plan
        .latest()
        .is_some_and(|l| l.account_id == auth.account_id && l.is_fresh(now))
    {
        return;
    }
    match code::antigravity_plan::fetch(&auth).await {
        Ok(limits) => adopt_antigravity_plan(state, limits, true),
        Err(e) => {
            tracing::debug!("antigravity plan: {e:#}");
            state.code.usage_failures.note(code::usage_reading::Reader::Antigravity, &e, code::plan_limits::now());
        }
    }
}

fn enforce_cursor_plan_limit(state: &AppState) {
    let prefs = prefs::load(&state.db);
    let now = code::cursor_plan::now();
    let Some(hit) = state.code.cursor_plan.hit(&prefs.cursor_usage_limit, now) else {
        return;
    };
    for id in state.code.busy_sessions() {
        if !on_cursor_session(state, &id) || !state.code.cursor_plan.sessions.start_stopping(&id) {
            continue;
        }
        tracing::info!("cursor usage limit: stopping {id}");
        // Only a reset Cursor reported: `hit` puts a week when there is none, and nothing may wait for that.
        let resets_at = state.code.cursor_plan.latest().and_then(|l| l.resets_at).and_then(|t| u64::try_from(t).ok());
        log_guard_stop(state, "cursor", "cursor", None, &id);
        // Scheduled before the cancel: the turn's end decides by it whether to hold its messages again.
        let resume = prefs.cursor_usage_limit.auto_resume;
        if resume {
            state.code.cursor_plan.sessions.schedule_resume(&id, hit.resets_at);
        }
        if state.code.cancel_for_limit(&id, &hit.reason(now), resets_at).is_err() {
            state.code.cursor_plan.sessions.turn_ended(&id);
            state.code.cursor_plan.sessions.cancel_resume(&id);
            continue;
        }
        let mut message = format!("Stopped. {}", hit.message(now));
        if resume {
            save_cursor_resumes(state);
            message.push_str(" Patchbay will tell the agent to continue once the cycle resets.");
        }
        on_code_event(
            state,
            code::acp::Envelope { code_session_id: id, event: code::acp::CodeEvent::Notice { message } },
        );
    }
}

/// Poll Cursor's dashboard when a Cursor session is running here or the blade is open, unless a
/// fresh report (local or mesh) for this account already covers the window.
async fn poll_cursor_plan(state: &AppState) {
    if !state.code.cursor_plan.blade_open() && !any_running_cursor(state) {
        return;
    }
    let now = code::cursor_plan::now();
    if state.code.cursor_plan.latest().is_some_and(|l| l.is_fresh(now)) {
        return;
    }
    let prefs = prefs::load(&state.db);
    let bin = code::cursor_plan::cursor_agent_bin(&prefs.agent_paths);
    let Some(auth) = code::cursor_plan::load_auth(bin.as_deref()) else {
        tracing::debug!("cursor plan: no local Cursor login");
        return;
    };
    // A mesh peer may have filled in the same account while we resolved auth.
    if state
        .code
        .cursor_plan
        .latest()
        .is_some_and(|l| l.account_id == auth.account_id && l.is_fresh(now))
    {
        return;
    }
    match code::cursor_plan::fetch(&auth).await {
        Ok(limits) => adopt_cursor_plan(state, limits, true),
        Err(e) => {
            tracing::debug!("cursor plan: {e:#}");
            state.code.usage_failures.note(code::usage_reading::Reader::Cursor, &e, code::plan_limits::now());
        }
    }
}

/// The Grok login a session's model runs on, as (Grok home, provider base URL): Patchbay's agent
/// on a model whose provider uses a Grok login.
fn grok_login_of_session(state: &AppState, id: &str) -> Option<(Option<String>, String)> {
    let session = state.db.get_code_session(id).ok().flatten()?;
    // Patchbay's agent and Grok Build both run on Patchbay's models, so both can be on a Grok seat.
    if !matches!(
        code::agents::AgentKind::parse(&session.agent),
        Some(code::agents::AgentKind::Patchbay | code::agents::AgentKind::Grok)
    ) {
        return None;
    }
    let model = state.db.get_model(&session.model_ref?).ok().flatten()?;
    let (p, _) = state.db.get_provider(&model.provider_id).ok().flatten()?;
    may_use_grok_login(&p).then_some((p.grok_home, p.base_url))
}

/// A Grok login provider whose base URL may receive the login's token. Others are skipped, so their usage stays
/// unknown and they never stand in for a good provider on the same login.
fn may_use_grok_login(p: &Provider) -> bool {
    p.auth_mode == db::AuthMode::GrokLogin && providers::check_sign_in_host(providers::Auth::GrokLogin, &p.base_url).is_ok()
}

/// Every Grok login a provider here uses, once each: (Grok home, provider base URL).
fn grok_logins(db: &Db) -> Vec<(Option<String>, String)> {
    let mut seen = std::collections::HashSet::new();
    db.list_providers()
        .unwrap_or_default()
        .into_iter()
        .filter(|(p, _)| may_use_grok_login(p))
        .filter(|(p, _)| seen.insert(grok_auth::resolve_dir(p.grok_home.as_deref()).map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()))
        .map(|(p, _)| (p.grok_home, p.base_url))
        .collect()
}

/// A Grok seat's usage, seen here: tell the mesh, then count it like any plan report.
fn report_grok_plan(state: &AppState, plan: code::grok_plan::GrokPlan) {
    if let Some(tagged) = outbound_plan_report(&plan.account, &plan.name, &plan.limits) {
        state.mesh.broadcast_event(MESH_PLAN_LIMITS_EVENT, tagged);
    }
    adopt_plan_limits(state, &plan.account, plan.name, plan.limits, true);
}

/// Ask Grok's billing endpoint for one login's usage, unless that login was asked a moment ago
/// (`force` ignores that).
async fn poll_grok_plan(state: &AppState, home: Option<String>, base_url: String, force: bool) {
    let key = grok_auth::resolve_dir(home.as_deref()).map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    if !force && !code::grok_plan::may_poll(&key, code::plan_limits::now()) {
        return;
    }
    match code::grok_plan::fetch(home.as_deref(), &base_url).await {
        Ok(plan) => report_grok_plan(state, plan),
        Err(e) => {
            tracing::debug!("grok plan: {e:#}");
            state.code.usage_failures.note(code::usage_reading::Reader::Grok, &e, code::plan_limits::now());
        }
    }
}

/// The plan account a subscription-login provider runs on: a Claude or a Grok seat.
fn provider_plan_account(p: &Provider) -> Option<String> {
    match p.auth_mode {
        db::AuthMode::ClaudeLogin => claude_auth::account_for(p.claude_config_dir.as_deref()).ok().map(|a| a.0),
        db::AuthMode::GrokLogin => grok_auth::resolve_dir(p.grok_home.as_deref()).ok().map(|d| grok_auth::account(&d).0),
        db::AuthMode::ApiKey | db::AuthMode::AntigravityLogin | db::AuthMode::AnthropicProfile | db::AuthMode::ChatgptLogin => None,
    }
}

/// Providers whose usage counts against a subscription plan (Claude or Grok login).
fn is_login_provider(p: &Provider) -> bool {
    matches!(p.auth_mode, db::AuthMode::ClaudeLogin | db::AuthMode::GrokLogin)
}

async fn pipe_pressure(_state: &AppState) -> CmdResult<pipes::PipePressure> {
    Ok(pipes::check())
}

// The ACP wire log (Settings > Diagnostics): this computer's agents only, kept in memory.

async fn wire_log_status(_state: &AppState) -> CmdResult<code::wire::Status> {
    Ok(code::wire::status())
}

async fn wire_log_set(_state: &AppState, on: bool) -> CmdResult<code::wire::Status> {
    Ok(code::wire::set(on))
}

/// The recorded frames, oldest first; with `last`, only the newest that many.
async fn wire_log_frames(
    _state: &AppState,
    session: Option<String>,
    last: Option<usize>,
) -> CmdResult<Vec<std::sync::Arc<code::wire::Frame>>> {
    Ok(code::wire::frames(session.as_deref(), last))
}

async fn wire_log_clear(_state: &AppState) -> CmdResult<code::wire::Status> {
    code::wire::clear();
    Ok(code::wire::status())
}

/// Write the log to a file under the data folder; returns its path.
async fn wire_log_save(state: &AppState) -> CmdResult<String> {
    let path = code::wire::save(&state.data_dir.join("diagnostics"))?;
    Ok(path.to_string_lossy().into_owned())
}

/// The plan account the session runs on, if it runs on one with usage limits: Claude Code on its
/// own sign-in (not on a Patchbay provider, which bills by the token), or Patchbay's agent or Grok
/// Build on a model whose provider uses a Claude or a Grok login. Accounts are `claude_auth::account`s or
/// `grok_auth::account`s.
fn plan_account(state: &AppState, prefs: &prefs::Preferences, id: &str) -> Option<(String, Option<String>)> {
    let session = state.db.get_code_session(id).ok().flatten()?;
    plan_account_for(state, prefs, &session)
}

fn plan_account_for(state: &AppState, prefs: &prefs::Preferences, session: &CodeSession) -> Option<(String, Option<String>)> {
    use code::agents::AgentKind;
    match AgentKind::parse(&session.agent) {
        Some(AgentKind::ClaudeCode) if !prefs.agent_providers.contains_key(AgentKind::ClaudeCode.id()) => {
            if let Some(dir) = state.db.get_setting(&code::import_claude::config_dir_key(&session.id)).ok().flatten()
                && let Ok(a) = claude_auth::account_for(Some(&dir))
            {
                return Some(a);
            }
            Some(default_plan_account())
        }
        Some(AgentKind::Patchbay | AgentKind::Grok) => session
            .model_ref.as_deref()
            .and_then(|r| state.db.get_model(r).ok().flatten())
            .and_then(|m| state.db.get_provider(&m.provider_id).ok().flatten())
            .and_then(|(p, _)| match p.auth_mode {
                db::AuthMode::ClaudeLogin => claude_auth::account_for(p.claude_config_dir.as_deref()).ok(),
                db::AuthMode::GrokLogin => grok_auth::resolve_dir(p.grok_home.as_deref()).ok().map(|d| grok_auth::account(&d)),
                db::AuthMode::ApiKey | db::AuthMode::AntigravityLogin | db::AuthMode::AnthropicProfile | db::AuthMode::ChatgptLogin => None,
            }),
        _ => None,
    }
}

fn hosted_here(state: &AppState, session: &CodeSession) -> bool {
    session.host_node.as_deref().is_none_or(|h| h == state.mesh.node_id())
}

fn session_limit(
    state: &AppState,
    prefs: &prefs::Preferences,
    session: &CodeSession,
    now: i64,
) -> Option<code::session_limit::SessionLimit> {
    use code::session_limit::{SessionLimit, cursor_limit};
    if session.archived_at.is_some() || !hosted_here(state, session) {
        return None;
    }
    let plan = if state.code.plan.any_hit(&prefs.usage_limit, now) {
        plan_account_for(state, prefs, session)
            .and_then(|(account, _)| state.code.plan.hit(&account, &prefs.usage_limit, now))
            .map(|hit| SessionLimit::plan(hit, prefs.usage_limit.percent))
    } else {
        None
    };
    let cursor = if prefs.cursor_usage_limit.enabled
        && code::agents::AgentKind::parse(&session.agent) == Some(code::agents::AgentKind::Cursor)
    {
        state.code.cursor_plan.latest().and_then(|p| cursor_limit(&p, now))
    } else {
        None
    };
    [plan, cursor, state.provider_limits.get(session, now)]
        .into_iter().flatten().reduce(SessionLimit::merge)
}

fn announce_limits(state: &AppState) {
    // Serialize comparing and publishing so simultaneous reports cannot emit stale deltas.
    let mut announced = state.announced_limits.lock().unwrap();
    let prefs = prefs::load(&state.db);
    let now = code::plan_limits::now();
    if announced.is_empty() && state.provider_limits.is_empty()
        && state.code.cursor_plan.hit(&prefs.cursor_usage_limit, now).is_none()
        && !state.code.plan.any_hit(&prefs.usage_limit, now)
    {
        return;
    }
    let Ok(sessions) = state.db.list_code_sessions() else { return };
    let hosted: std::collections::BTreeMap<_, _> = sessions.iter()
        .filter(|s| hosted_here(state, s))
        .map(|s| (s.id.as_str(), s)).collect();
    state.provider_limits.prune(&state.db, &hosted, now);
    announced.retain(|id, _| hosted.contains_key(id.as_str()));
    for (id, session) in hosted {
        let limit = session_limit(state, &prefs, session, now);
        if announced.get(id).copied() == limit {
            continue;
        }
        publish_limit(state, &mut announced, id, limit);
    }
}

/// Announce a session this computer just took over, even when it has no limit: the other computers
/// still show what its old host said last.
fn announce_limit_after_takeover(state: &AppState, id: &str) {
    let mut announced = state.announced_limits.lock().unwrap();
    let Ok(Some(session)) = state.db.get_code_session(id) else { return };
    let limit = session_limit(state, &prefs::load(&state.db), &session, code::plan_limits::now());
    publish_limit(state, &mut announced, id, limit);
}

fn publish_limit(
    state: &AppState,
    announced: &mut std::collections::BTreeMap<String, code::session_limit::SessionLimit>,
    id: &str,
    limit: Option<code::session_limit::SessionLimit>,
) {
    if let Some(limit) = limit {
        announced.insert(id.to_owned(), limit);
    } else {
        announced.remove(id);
    }
    on_code_event(state, code::acp::Envelope {
        code_session_id: id.to_owned(),
        event: code::acp::CodeEvent::Limited {
            limited: limit.is_some(),
            until: limit.and_then(code::session_limit::SessionLimit::until_ms),
            reason: limit.map(|l| l.reason),
        },
    });
}

/// What a usage-limit message calls an account: the Claude login providers that run on it,
/// else the account's own name (an organization), else this computer's default sign-in,
/// else the key itself. The panel's labels can differ (it leads with "Claude Code login" for
/// the default); a stop message has to say which login ran out, so the provider comes first.
fn plan_account_label(state: &AppState, account: &str) -> String {
    let providers = state.db.list_providers().unwrap_or_default();
    let names: Vec<&str> = providers
        .iter()
        .filter(|(p, _)| is_login_provider(p) && provider_plan_account(p).as_deref() == Some(account))
        .map(|(p, _)| p.name.as_str())
        .collect();
    if !names.is_empty() {
        return names.join(", ");
    }
    if let Some(name) = state.code.plan.account(account).name {
        return name;
    }
    if account == default_plan_account().0 {
        return "Claude Code login".to_owned();
    }
    account.to_owned()
}

/// One line in the delivery log (`agent-messaging-mcp.log`) for each session a usage guard cancels,
/// so a halted seat can be traced to the stop (pb-20261121-01). The account is a short hash, never
/// the login's name or id.
fn log_guard_stop(state: &AppState, plan: &str, account: &str, percent: Option<u32>, session: &str) {
    if let Some(bridge) = state.agent_message_bridge.get() {
        let card_open = state.code.has_open_card(session);
        bridge.log_guard_stop(plan, account, percent, session, card_open);
    }
}

/// Cancel every running turn on a Claude plan account past its usage limit. The agent stops
/// cleanly, its session stays resumable, and queued prompts go back to their composers.
fn enforce_plan_limit(state: &AppState) {
    let prefs = prefs::load(&state.db);
    let now = code::plan_limits::now();
    for id in state.code.busy_sessions() {
        let Some((account, _)) = plan_account(state, &prefs, &id) else {
            continue;
        };
        let Some(hit) = state.code.plan.hit(&account, &prefs.usage_limit, now) else {
            continue;
        };
        if !state.code.plan.sessions.start_stopping(&id) {
            continue;
        }
        tracing::info!("usage limit: stopping {id} ({} at {}%)", hit.what, hit.percent);
        log_guard_stop(state, "claude", &account, Some(hit.percent), &id);
        // Scheduled before the cancel, as in `enforce_cursor_plan_limit`. Not for a scheduled run: the
        // cancel ends it, and can clear the marker read here.
        let resume = prefs.usage_limit.auto_resume && !scheduler::is_unattended(&state.db, &id);
        if resume {
            state.code.plan.sessions.schedule_resume(&id, hit.resets_at);
        }
        if state.code.cancel_for_limit(&id, &hit.reason(now), u64::try_from(hit.resets_at).ok()).is_err() {
            state.code.plan.sessions.turn_ended(&id);
            state.code.plan.sessions.cancel_resume(&id);
            continue;
        }
        let label = plan_account_label(state, &account);
        let mut message = format!("Stopped. {}", hit.message(prefs.usage_limit.percent, now, &label));
        if resume {
            save_resumes(state);
            message.push_str(" Patchbay will tell the agent to continue once the limit resets.");
        }
        on_code_event(
            state,
            code::acp::Envelope { code_session_id: id, event: code::acp::CodeEvent::Notice { message } },
        );
    }
}

/// Whether the session's turn is held up by a person: an open permission request or question,
/// or a sign-in.
fn waiting_on_person(state: &AppState, id: &str) -> bool {
    state.live.lock().unwrap().get(id).is_some_and(|l| !l.permissions.is_empty() || !l.questions.is_empty() || l.auth.is_some())
}

/// What a session hosted here is doing, for `list_agent_sessions`.
fn session_activity(state: &AppState, id: &str) -> code::stall::Activity {
    code::stall::activity(
        state.code.is_running(id),
        state.code.is_busy(id),
        waiting_on_person(state, id),
        state.code.stall.is_stalled(id),
    )
}

/// Report turns that have gone quiet past `stall_notice_minutes` (0 = off), once each, in their
/// transcript. Nothing is cancelled (`code::stall`).
fn check_stalls(state: &AppState) {
    let minutes = prefs::load(&state.db).stall_notice_minutes;
    if minutes == 0 {
        return;
    }
    let busy: Vec<(String, bool)> = state
        .code
        .busy_sessions()
        .into_iter()
        .filter(|id| state.code.is_running(id))
        .map(|id| {
            let waiting = waiting_on_person(state, &id)
                || state.code.pending.lock().unwrap().values().any(|p| p.session_id == id);
            (id, waiting)
        })
        .collect();
    let limit = std::time::Duration::from_secs(u64::from(minutes) * 60);
    for (id, quiet) in state.code.stall.due(&busy, std::time::Instant::now(), limit) {
        tracing::info!("stalled turn: {id} quiet for {}s", quiet.as_secs());
        let mut message = code::stall::notice(quiet);
        if let Some(why) = stall_cause(state, &id) {
            message = format!("{message}\n\n{why}");
        }
        on_code_event(
            state,
            code::acp::Envelope {
                code_session_id: id,
                event: code::acp::CodeEvent::Stalled { message, quiet_secs: quiet.as_secs() },
            },
        );
    }
}

/// What the agent's own records say about a stalled turn, for agents that keep them where
/// Patchbay can read them: opencode (pb-20261107-18, pb-20261107-25). `None` for other agents.
/// For opencode it always says something: when its state can't be read, that is said too, so a
/// failed read never passes for "nothing found".
fn stall_cause(state: &AppState, id: &str) -> Option<String> {
    use code::opencode_state::{Readout, db_path, describe, read};
    let session = state.db.get_code_session(id).ok()??;
    if session.agent != code::agents::AgentKind::Opencode.id() {
        return None;
    }
    let readout = match (session.acp_session_id, db_path()) {
        (Some(acp), Some(path)) => read(&path, &acp),
        (None, _) => Readout::Unreadable("Patchbay has no opencode session id for it".into()),
        (_, None) => Readout::Unreadable("there is no home directory to find opencode's database in".into()),
    };
    Some(describe(&readout))
}

/// How often sessions waiting on the usage limit are checked for resuming.
const RESUME_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// Waits this long past a window's reset before prompting, so the plan has really lifted.
const RESUME_GRACE_SECS: i64 = 60;

/// Feeds a session's automatic title from its agent's events (see `code::titles`).
fn track_titles(state: &AppState, env: &code::acp::Envelope) {
    use code::acp::CodeEvent;
    let id = &env.code_session_id;
    match &env.event {
        CodeEvent::Update { update } => match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                if let Some(t) = update["content"]["text"].as_str() {
                    state.code.titles.on_chunk(id, t);
                }
            }
            // Agents that name their sessions (Grok Build does) send it as session info.
            Some("session_info_update") => {
                if let Some(t) = update["title"].as_str().map(str::trim).filter(|t| !t.is_empty())
                    && state.code.titles.on_agent_title(id)
                {
                    set_auto_title(state, id, t);
                }
            }
            _ => {}
        },
        CodeEvent::PromptDone { stop_reason, .. } => {
            let completed = !matches!(stop_reason.as_str(), Some("cancelled" | "error" | "refusal"));
            if let Some(convo) = state.code.titles.on_turn_end(id, completed)
                && prefs::load(&state.db).generate_titles
            {
                let (state, id) = (state.clone(), id.clone());
                api::spawn(async move {
                    // An agent that names sessions itself often does it just after the turn.
                    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                    if state.code.titles.agent_titled(&id) {
                        return;
                    }
                    let Ok(Some(session)) = state.db.get_code_session(&id) else { return };
                    if session.title_manual {
                        return;
                    }
                    match code::titles::generate(&state.db, &session, convo).await {
                        Ok(t) => set_generated_title(&state, &id, &t),
                        Err(e) => tracing::warn!("session title: {e:#}"),
                    }
                });
            }
        }
        _ => {}
    }
}

/// Name a session automatically, unless someone named it, and show the name everywhere.
fn set_auto_title(state: &AppState, id: &str, title: &str) {
    let title = chat::clip(title, 80);
    let saved = state.db.set_code_session_title(id, &title, false);
    show_auto_title(state, id, title, saved);
}

/// The same for the title from Patchbay's own call after a turn, unless the agent named the session while the model
/// was thinking.
fn set_generated_title(state: &AppState, id: &str, title: &str) {
    let title = chat::clip(title, 80);
    let saved = state.code.titles.unless_agent_titled(id, || state.db.set_code_session_title(id, &title, false));
    show_auto_title(state, id, title, saved);
}

fn show_auto_title(state: &AppState, id: &str, title: String, saved: anyhow::Result<bool>) {
    match saved {
        Ok(true) => on_code_event(
            state,
            code::acp::Envelope { code_session_id: id.to_owned(), event: code::acp::CodeEvent::Title { title } },
        ),
        Ok(false) => {}
        Err(e) => tracing::warn!("session title: {e:#}"),
    }
}

/// Name a session from its whole conversation, unpinning a title someone typed.
async fn code_auto_title_local(state: &AppState, id: &str) -> anyhow::Result<String> {
    let session = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("code session not found"))?;
    let convo = code::titles::transcript_context(state.db.code_transcript(id)?.as_deref())
        .ok_or_else(|| anyhow::anyhow!("nothing to name it from yet: send it a message first"))?;
    let title = code::titles::generate(&state.db, &session, convo).await?;
    state.db.unpin_code_session_title(id)?;
    set_auto_title(state, id, &title);
    Ok(chat::clip(&title, 80))
}

async fn code_auto_title(state: &AppState, id: String) -> CmdResult<String> {
    // The host names it, so the new title reaches viewers in the session's own event stream.
    if let Some(host) = remote_host(state, &id)? {
        let t = state.mesh.rpc(&host, "code.auto_title", serde_json::json!({ "id": id })).await?;
        return Ok(t.as_str().unwrap_or_default().to_owned());
    }
    Ok(code_auto_title_local(state, &id).await?)
}

async fn code_start_local(state: &AppState, id: String) -> anyhow::Result<()> {
    code_start_as(state, id, false, None).await
}

async fn code_start_for_run(state: &AppState, id: String, run_id: &str) -> anyhow::Result<()> {
    code_start_as(state, id, false, Some(run_id.to_owned())).await
}

/// `limited`: a limited phone's start; the agent is re-judged on the row the session is launched from.
async fn code_start_as(
    state: &AppState,
    id: String,
    limited: bool,
    scheduled_run: Option<String>,
) -> anyhow::Result<()> {
    #[cfg(test)]
    hold_point(state, "start").await;
    ensure_local_host(state, &id)?;
    if state.db.get_code_session(&id)?.is_some_and(|s| s.archived_at.is_some()) {
        anyhow::bail!("this session is archived; restore it first");
    }
    if state.code.is_moving(&id) {
        anyhow::bail!("this session is being moved to another computer");
    }
    let sink = code_sink(state);
    let (code, db, dir) = (state.code.clone(), state.db.clone(), state.data_dir.clone());
    let message_bridge = state.agent_message_bridge.get().cloned();
    // Grok Build gets a Grok login's token in its environment at launch, and the launch can't
    // wait on a refresh: do it here, so the token it reads is fresh.
    if state.db.get_code_session(&id)?.is_some_and(|s| s.agent == "grok") {
        for (home, _) in grok_logins(&state.db) {
            if let Err(e) = grok_auth::credentials(home.as_deref()).await {
                tracing::debug!("grok login: {e:#}");
            }
        }
    }
    // Every start reloads the session, and the agent replays its conversation. Windows already
    // showing that conversation (a stopped session opened read-only, a phone or another computer
    // watching) set it aside first, as the Restart button does, so the replay replaces it instead
    // of adding a second copy below it.
    if scheduled_run.is_none() {
        sink(code::acp::Envelope {
            code_session_id: id.clone(),
            event: code::acp::CodeEvent::Restarting {},
        });
    }
    #[cfg(test)]
    if scheduled_run.is_some() {
        hold_point(state, "scheduled preflight").await;
    }
    // `start` may block briefly while a previous agent for this session shuts down.
    tokio::task::spawn_blocking(move || {
        code.start_as(
            sink,
            db,
            &dir,
            &id,
            message_bridge,
            limited,
            scheduled_run.as_deref(),
        )
    })
    .await??;
    Ok(())
}

/// Start (or restart) the agent for a code session. Output arrives as `code://event`.
async fn code_start(state: &AppState, id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.start", serde_json::json!({ "id": id })).await?;
        return Ok(());
    }
    Ok(code_start_local(state, id).await?)
}

/// The slash commands a running session's agent advertises, cut down to what a menu shows (name,
/// description, input hint) so a phone learns nothing else about the session. Empty while the agent
/// hasn't advertised any yet, or isn't running.
fn session_commands(state: &AppState, id: &str) -> serde_json::Value {
    let live = state.live.lock().unwrap();
    let commands = if state.code.is_running(id) { live.get(id).and_then(|l| l.commands.as_ref()) } else { None };
    menu_commands(commands)
}

fn menu_commands(commands: Option<&serde_json::Value>) -> serde_json::Value {
    let list = commands.and_then(|c| c.as_array()).into_iter().flatten().filter_map(|c| {
        let name = c["name"].as_str().filter(|n| !n.is_empty())?;
        let mut out = serde_json::json!({ "name": name, "description": c["description"].as_str().unwrap_or_default() });
        if let Some(hint) = c["input"]["hint"].as_str() {
            out["input"] = serde_json::json!({ "hint": hint });
        }
        Some(out)
    });
    serde_json::Value::Array(list.collect())
}

/// Catch-up for a window opening a running session: whether it runs and is mid-turn, plus the
/// events that set up its controls (session ready, open permission requests, usage) and the
/// agent's plan.
fn code_attach_local(state: &AppState, id: &str) -> serde_json::Value {
    let running = state.code.is_running(id);
    let live = state.live.lock().unwrap();
    let mut events = Vec::new();
    if running && let Some(l) = live.get(id) {
        events.extend(l.ready.clone());
        events.extend(l.auth.clone());
        events.extend(l.permissions.iter().map(|(_, e)| e.clone()));
        events.extend(l.questions.iter().map(|(_, e)| e.clone()));
        events.extend(l.usage.clone());
        events.extend(l.plan.clone());
        if state.code.is_busy(id) {
            events.extend(l.stalled.clone());
        }
    }
    serde_json::json!({ "running": running, "busy": state.code.is_busy(id), "events": events })
}

/// `catch_up`: also bring what happened since the session's last finished turn. A window opening
/// a session whose agent kept running without it (the app was closed, or reloaded, while patchbayd
/// went on) needs that, as a window on another computer always gets it. `history`: the window
/// reads a Patchbay-agent session's older turns from its session file (see `code_history`), so
/// the answer carries the newest page instead of leaving that to the window's saved transcript.
async fn code_attach(
    state: &AppState,
    id: String,
    catch_up: Option<bool>,
    history: Option<bool>,
) -> CmdResult<serde_json::Value> {
    if let Some(host) = remote_host(state, &id)? {
        if !state.mesh.connected(&host) {
            return Ok(serde_json::json!({ "running": false, "busy": false, "events": [], "offline": true }));
        }
        let p = serde_json::json!({ "id": id, "catchUp": true, "history": history == Some(true) });
        return Ok(state.mesh.rpc(&host, "code.attach", p).await?);
    }
    if catch_up == Some(true) {
        let st = state.clone();
        let with_history = history == Some(true);
        return Ok(tokio::task::spawn_blocking(move || code_attach_catch_up(&st, &id, with_history)).await?);
    }
    Ok(code_attach_local(state, &id))
}

/// How many of a Patchbay-agent session's newest prompts one page of its history holds.
const HISTORY_PROMPTS: usize = 30;

/// The agent session id of a session run by Patchbay's own agent, which keeps the whole
/// conversation on disk (`agent/sessions/<id>.jsonl`), written as it goes with or without a window.
fn native_session(state: &AppState, id: &str) -> Option<String> {
    let s = state.db.get_code_session(id).ok().flatten()?;
    (s.agent == "patchbay").then_some(s.acp_session_id).flatten()
}

/// One page of that file (`patchbay_agent::history_window`), as JSON; None when the session isn't
/// the native agent's or has no file.
fn native_history(state: &AppState, id: &str, before: Option<usize>, prompts: usize, in_flight: bool) -> Option<serde_json::Value> {
    let sid = native_session(state, id)?;
    let page = patchbay_agent::history_window(&state.data_dir, &sid, before, prompts, in_flight)?;
    serde_json::to_value(page).ok()
}

/// A page of a Patchbay-agent session's stored history, for a window that read the newest turns
/// when it attached (`history` in `code_attach`'s answer) and the user scrolled back. `before` is
/// the `start` of the page it holds. Null when the session has nothing to read: the window keeps
/// what it has.
async fn code_history(
    state: &AppState,
    id: String,
    before: Option<usize>,
    prompts: Option<usize>,
) -> CmdResult<Option<serde_json::Value>> {
    if let Some(host) = remote_host(state, &id)? {
        if !state.mesh.connected(&host) {
            return Ok(None);
        }
        let p = serde_json::json!({ "id": id, "before": before, "prompts": prompts });
        let v = state.mesh.rpc(&host, "code.history", p).await?;
        return Ok(if v.is_null() { None } else { Some(v) });
    }
    let st = state.clone();
    let prompts = prompts.unwrap_or(HISTORY_PROMPTS);
    Ok(tokio::task::spawn_blocking(move || native_history(&st, &id, before, prompts, false)).await?)
}

pub(crate) fn has_transcript(state: &AppState, id: &str) -> bool {
    state.db.code_transcript(id).ok().flatten().is_some_and(|t| !t.is_empty())
}

/// `code_attach` for a window on another computer: the attach answer plus what happened since
/// the session's last finished turn, which its saved transcript doesn't hold yet (all of the
/// agent's run when there is no saved transcript and the event ring holds it whole), as a
/// phone's subscribe gets it. Without this, such a window showed only what arrived after it
/// opened, and its view was too partial to save.
///
/// `partial`: part of the turn is gone from the ring, so the window must not save its view over
/// the saved transcript. With no saved transcript there is nothing to lose, and it may.
fn code_attach_catch_up(state: &AppState, id: &str, with_history: bool) -> serde_json::Value {
    use serde_json::{Value, json};
    let mut answer = code_attach_local(state, id);
    // A Patchbay-agent session keeps the whole conversation in its session file, so for the
    // window that reads it (`with_history`) the saved transcript does not matter: the file gives
    // the newest turns, and the ring only has to give the turn still running.
    let native = with_history && native_session(state, id).is_some();
    let has = has_transcript(state, id);
    let (mut tail, mut covered, mut point, mut through) = state.mesh.code_catch_up(id, native || has, !native);
    let mut history = None;
    if native {
        // The turn still running begins at a prompt this run of the agent took. A prompt from before
        // a restart is in the file, which the agent replays while it loads.
        let begins = tail.iter().rev().map(|env| &env["event"]).find(|e| {
            (e["type"] == "userPrompt" && e["delivery"] == "sent") || (e["type"] == "status" && e["state"] == "starting")
        });
        let in_flight = state.code.is_busy(id) && covered && begins.is_some_and(|e| e["type"] == "userPrompt");
        history = native_history(state, id, None, HISTORY_PROMPTS, in_flight);
        if history.is_some() && !in_flight {
            // Nothing the file lacks: whatever the ring holds is in the page already.
            tail.clear();
        } else if history.is_none() {
            (tail, covered, point, through) = state.mesh.code_catch_up(id, has, true);
        }
    }
    // The attach events already bring the ready state, usage and open requests.
    let open: std::collections::HashSet<String> = answer["events"]
        .as_array()
        .map(|a| a.iter().filter_map(|e| e["requestId"].as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let mut events: Vec<Value> = answer["events"].as_array().cloned().unwrap_or_default();
    if !covered && !tail.is_empty() && history.is_none() {
        events.push(json!({ "type": "notice", "message": "Earlier output from this turn isn't available here" }));
    }
    for env in tail {
        let mut ev = env["event"].clone();
        // Where the event sits in the session's stream: a window that saves its view while replaying
        // says how far that view goes (`through`).
        if let Some(pt) = env.get(mesh::remote::POINT_KEY) {
            ev[mesh::remote::POINT_KEY] = pt.clone();
        }
        let kind = ev["type"].as_str().unwrap_or_default();
        if matches!(kind, "sessionReady" | "usage")
            || (kind == "permission" && ev["requestId"].as_str().is_some_and(|r| open.contains(r)))
        {
            continue;
        }
        if kind == "userPrompt" {
            ev["replay"] = Value::Bool(true);
        }
        events.push(ev);
    }
    answer["events"] = Value::Array(events);
    answer["point"] = json!(point);
    // The saved transcript's reach these events continue from: the window compares it with the one it loaded.
    answer["through"] = json!(through);
    answer["partial"] = json!(!covered && has && history.is_none());
    if let Some(h) = history {
        answer["history"] = h;
    }
    answer
}

/// Catch-up for a window that missed events of a session it shows: a gap in the events' points,
/// or the connection to the host dropped meanwhile (events sent then are gone for good). With
/// the window's last point still in this node's event ring, the events after it (`delta`).
/// Otherwise a `snapshot`: the attach answer, plus the current status of the tool calls in
/// `running`, the ones the window still shows running.
fn code_resume_local(state: &AppState, id: &str, point: Option<mesh::remote::Point>, running: &[String]) -> serde_json::Value {
    use serde_json::json;
    if let Some(p) = &point
        && let Some((events, last)) = state.mesh.code_events_since(id, p)
    {
        return json!({ "mode": "delta", "events": events, "point": last.or_else(|| point.clone()) });
    }
    let tools: serde_json::Map<String, serde_json::Value> = {
        let live = state.live.lock().unwrap();
        let known = live.get(id).map(|l| &l.tools);
        running
            .iter()
            .filter_map(|call| Some((call.clone(), json!(known?.get(call)?))))
            .collect()
    };
    json!({
        "mode": "snapshot",
        "attach": code_attach_local(state, id),
        "tools": tools,
        "point": state.mesh.code_point(id),
        // Events were lost: the window's view must not replace a saved transcript.
        "partial": has_transcript(state, id),
    })
}

async fn code_resume(
    state: &AppState,
    id: String,
    point: Option<serde_json::Value>,
    running: Option<Vec<String>>,
) -> CmdResult<serde_json::Value> {
    let running = running.unwrap_or_default();
    if let Some(host) = remote_host(state, &id)? {
        if !state.mesh.connected(&host) {
            return Ok(serde_json::json!({ "mode": "offline" }));
        }
        let p = serde_json::json!({ "id": id, "point": point, "running": running });
        return Ok(state.mesh.rpc(&host, "code.resume", p).await?);
    }
    let point = point.and_then(|p| serde_json::from_value(p).ok());
    Ok(code_resume_local(state, &id, point, &running))
}

/// What the session list shows for each Code session: whether its agent runs, is mid-turn or waits
/// on the user. A window that has not opened a session cannot know this from its own events, and a
/// window opened while patchbayd kept agents running has seen none of theirs.
async fn code_live(state: &AppState) -> CmdResult<std::collections::HashMap<String, mesh::remote::Live>> {
    let sessions = state.db.list_code_sessions()?;
    Ok(gateway::live_map(state, &sessions))
}

async fn code_is_running(state: &AppState, id: String) -> CmdResult<bool> {
    if let Some(host) = remote_host(state, &id)? {
        if !state.mesh.connected(&host) {
            return Ok(false);
        }
        let v = state.mesh.rpc(&host, "code.is_running", serde_json::json!({ "id": id })).await?;
        return Ok(v.as_bool().unwrap_or(false));
    }
    Ok(state.code.is_running(&id))
}

async fn code_stop(state: &AppState, id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.stop", serde_json::json!({ "id": id })).await?;
        return Ok(());
    }
    stop_with_notices(state, &id, "the session was stopped", None).await;
    Ok(())
}

/// How a refusal to an agent's message names the session that would have run it.
fn recipient_name(state: &AppState, id: &str) -> String {
    let title = state.db.get_code_session(id).ok().flatten().map(|s| s.title).unwrap_or_default();
    format!("'{title}' ({id})")
}

/// Why a usage guard refuses a prompt from `origin` to the session now, if one does.
fn limit_refusal(state: &AppState, prefs: &prefs::Preferences, id: &str, origin: &str) -> Option<String> {
    // Another agent's message wakes THIS session: say the limit is the recipient's.
    let from_agent = origin.starts_with("agent:");
    // The session's own account, and no other: a report recorded under a different account's
    // key can never stop this prompt (PlanGuard::hit answers only for the key asked for).
    if let Some((account, _)) = plan_account(state, prefs, id)
        && let Some(hit) = state.code.plan.hit(&account, &prefs.usage_limit, code::plan_limits::now())
    {
        let (limit, now) = (prefs.usage_limit.percent, code::plan_limits::now());
        let why = if from_agent {
            hit.recipient_message(limit, now, &recipient_name(state, id))
        } else {
            hit.message(limit, now, &plan_account_label(state, &account))
        };
        return Some(format!("Not sent. {why}"));
    }
    if on_cursor_session(state, id)
        && let Some(hit) = state.code.cursor_plan.hit(&prefs.cursor_usage_limit, code::cursor_plan::now())
    {
        let now = code::cursor_plan::now();
        let why = if from_agent { hit.recipient_message(now, &recipient_name(state, id)) } else { hit.message(now) };
        return Some(format!("Not sent. {why}"));
    }
    None
}

async fn code_prompt_local(
    state: &AppState,
    id: String,
    text: String,
    attachment_ids: Vec<String>,
    mentions: Vec<String>,
    origin: String,
    prompt_id: Option<String>,
    force: bool,
) -> anyhow::Result<code::acp::Delivery> {
    code_prompt_as(state, id, text, attachment_ids, mentions, origin, prompt_id, force, false, None).await
}

const AGENT_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 5 } else { 60 });
const STILL_TAKING: &str = "Not sent: that session is still taking an earlier message. Nothing was delivered; try again in a few minutes.";

/// `limited`: a limited phone's prompt; a start it causes re-judges the agent on the row it launches from.
#[allow(clippy::too_many_arguments)]
async fn code_prompt_as(
    state: &AppState,
    id: String,
    text: String,
    attachment_ids: Vec<String>,
    mentions: Vec<String>,
    origin: String,
    prompt_id: Option<String>,
    force: bool,
    limited: bool,
    role_title: Option<&str>,
) -> anyhow::Result<code::acp::Delivery> {
    ensure_local_host(state, &id)?;
    // Held until the agent has taken this prompt: a switch to a ChatGPT sign-in waits for it (chatgpt_fence::admission).
    let admission = chatgpt_fence::admission(&id);
    // Another agent's message gives up: a session that never takes an earlier one must not hang its sender.
    let _admitted = if origin.starts_with("agent:") {
        tokio::time::timeout(AGENT_ADMISSION_WAIT, admission).await.map_err(|_| anyhow::anyhow!(STILL_TAKING))?
    } else {
        admission.await
    };
    // The one check every prompt passes, whoever sends it and however it would be delivered (new turn, steered,
    // queued): while a scheduled run is open only the scheduler's own prompt for it gets in.
    if let Some(why) = scheduler::refuse_prompt(&state.db, &id, &origin) {
        anyhow::bail!(why);
    }
    // Point (a) of the ChatGPT fence: new, steered, queued and resumed prompts alike (pb-20261121-04).
    if let Some(why) = chatgpt_fence::refuse_prompt(&state.db, &state.data_dir, &id, &origin, state.mesh.node_id()) {
        anyhow::bail!(why);
    }
    if let Some(why) = limit_refusal(state, &prefs::load(&state.db), &id, &origin) {
        anyhow::bail!(why);
    }
    // An idle session may have no live agent process; start it so the message can run.
    if !state.code.is_running(&id) {
        code_start_as(state, id.clone(), limited, None).await?;
    }
    // Stage 6d: one prompt boundary for team seats (dispatch brief, team_send → send_agent_message,
    // create brief, seat swap handoff, mesh agent message, human prompts). Agent-origin text is
    // neutralized so ACP `parseCommand` cannot see a leading `/`; any `/mcp` that still reaches
    // the seat (including human-typed) revokes the team-tool exemption until the next spawn.
    let is_team_seat = teams::is_active_team_member(&state.data_dir, &id);
    let is_agent_origin = origin.starts_with("agent:");
    let text = if is_team_seat && is_agent_origin {
        teams::allow::neutralize_agent_origin_for_team_seat(text)
    } else {
        text
    };
    let mut blocks = Vec::new();
    // @-mentioned project files go as standard ACP resource links; the agent reads them itself.
    for path in mentions {
        let p = std::path::Path::new(&path);
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.clone());
        blocks.push(serde_json::json!({ "type": "resource_link", "name": name, "uri": attachments::file_uri(p) }));
    }
    let mut atts = Vec::new();
    for aid in &attachment_ids {
        let att = state
            .db
            .get_attachment(aid)?
            .ok_or_else(|| anyhow::anyhow!("attachment not found"))?;
        if !std::path::Path::new(&att.path).exists() {
            state.mesh.ensure_file(&att.sha256, &att.name).await?;
        }
        let dir = state.data_dir.clone();
        let a = att.clone();
        blocks.extend(tokio::task::spawn_blocking(move || attachments::to_acp_blocks(&dir, &a)).await??);
        atts.push(att);
    }
    // An agent without a prompt hook gets its team role on every prompt (teams.rs).
    if let Some(preamble) = teams::preamble_for(&state.data_dir, &state.db, &id) {
        blocks.push(serde_json::json!({ "type": "text", "text": preamble }));
    }
    if !text.is_empty() {
        blocks.push(serde_json::json!({ "type": "text", "text": text }));
    }
    // A session that moved without its agent state gets the earlier conversation once.
    let note_key = format!("mesh.handoff.{id}");
    let note = state.db.get_setting(&note_key)?;
    if let Some(note) = &note {
        blocks.insert(0, serde_json::json!({ "type": "text", "text": note }));
    }
    if is_team_seat && teams::allow::acp_slash_is_mcp(&blocks) {
        teams::allow::revoke_team_tool_exemption(&id);
    }
    // Bumps updated_at so the session sorts to the top of the sidebar.
    state.db.update_code_session(&id, None, None, None)?;
    if let Some(title) = role_title {
        // A failed send leaves the pinned title without a role label.
        roles::pin_phone_role_title(state, &id, title)?;
    } else if let Some(s) = state.db.get_code_session(&id)?
        && let Some(t) = code::titles::first_line_title(&s, if text.trim().is_empty() { atts.first().map_or("", |a| a.name.as_str()) } else { &text })
    {
        set_auto_title(state, &id, &t);
    }
    state.code.titles.on_prompt(&id, &text, || state.db.code_transcript(&id).ok().flatten());
    if note.is_some() {
        state.code.titles.on_handoff(&id);
    }
    // The agent thread tells every viewer about the prompt, and whether it went out now, mid-turn
    // or after the running turn.
    let msg = code::acp::UserMessage {
        id: prompt_id.filter(|p| !p.is_empty()).unwrap_or_else(db::new_id),
        blocks,
        text,
        origin,
        attachments: serde_json::to_value(&atts)?,
    };
    // The agent may have been switched since the host's check (a prompt prepared over several awaits): a limited phone's
    // prompt is judged once more on the stored agent right before delivery, with no await between this and the send.
    #[cfg(test)]
    hold_point(state, "prompt").await;
    if limited {
        gateway::limited_may_steer(&state.db, &id)?;
    }
    let delivery = state.code.prompt(&id, msg, force).await?;
    if note.is_some() {
        state.db.with_conn(|c| c.execute("DELETE FROM settings WHERE key = ?1", [&note_key]))?;
    }
    Ok(delivery)
}

/// Send an agent-originated message to the named Code session, routing to its host over the mesh.
pub(crate) fn list_agent_sessions(state: &AppState, source_session_id: &str) -> anyhow::Result<serde_json::Value> {
    let source = state
        .db
        .get_code_session(source_session_id)?
        .ok_or_else(|| anyhow::anyhow!("source Code session was not found"))?;
    if source.host_node.as_deref() != Some(state.mesh.node_id()) || !state.code.is_running(source_session_id) {
        anyhow::bail!("the sending agent session is no longer running on this mesh member");
    }
    let fills = state.db.code_context_fills()?;
    let live = state.mesh.live();
    let prefs = prefs::load(&state.db);
    let now = crate::db::now_ms();
    let sessions: Vec<serde_json::Value> = state
        .db
        .list_code_sessions()?
        .into_iter()
        .filter(|session| session.archived_at.is_none())
        .map(|session| {
            let limit = if hosted_here(state, &session) {
                session_limit(state, &prefs, &session, now / 1000)
                    .map(code::session_limit::SessionLimit::until_ms)
            } else {
                live.get(&session.id).filter(|l| l.limited).map(|l| l.limited_until)
            };
            let usage_limit = limit.filter(|until| until.is_none_or(|t| t > now)).map(|until| {
                let local = until.and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|t| t.with_timezone(&chrono::Local).to_rfc3339());
                serde_json::json!({ "until": until, "untilLocal": local })
            });
            let host = session.host_node.unwrap_or_default();
            // Only this node knows what its own agents are doing; another host's are unknown (null).
            let here = host == state.mesh.node_id();
            let (activity, last_activity_at) = if here {
                (serde_json::json!(session_activity(state, &session.id).as_str()), serde_json::json!(state.code.stall.last_activity_ms(&session.id)))
            } else {
                (serde_json::Value::Null, serde_json::Value::Null)
            };
            // Context fill comes from the session's own saved usage_json (synced), so it is
            // reported for remote sessions too; never reported stays null, never 0.
            let fill = fills.get(&session.id).cloned().unwrap_or_default();
            let mut row = serde_json::json!({
                "sessionId": session.id,
                "title": session.title,
                "agent": session.agent,
                "hostNode": host,
                "hostName": state.mesh.member_name(&host),
                "online": here || state.mesh.connected(&host),
                "activity": activity,
                "lastActivityAt": last_activity_at,
                "usageLimit": usage_limit,
            });
            fill.insert_into(row.as_object_mut().expect("row is an object"));
            row
        })
        .collect();
    Ok(serde_json::json!(sessions))
}

/// Most sessions one archive/unarchive call may name.
const MAX_ARCHIVE_IDS: usize = 50;

/// Why an agent (`caller`) may not archive or unarchive `id`, `None` when it may. Fails closed: only sessions
/// on this node (any session, as `patchbay-sessions.sh` reaches), never itself, never a pinned or mid-turn one.
fn archive_refusal(state: &AppState, caller: &str, id: &str, archive: bool) -> anyhow::Result<Option<&'static str>> {
    let Some(s) = state.db.get_code_session(id)? else { return Ok(Some("unknown session")) };
    if id == caller {
        return Ok(Some("a session cannot archive itself"));
    }
    if s.archived_at.is_some() == archive {
        return Ok(Some(if archive { "already archived" } else { "not archived" }));
    }
    if archive {
        // The team fence: a seat belongs to its team's lead, and a dispatched worker to its dispatcher.
        // A database error is an error (the id is reported skipped), so it fails closed. The reason is generic
        // so a caller cannot probe team structure.
        if teams::is_team_session(state, id)? {
            return Ok(Some("not available to archive"));
        }
        if s.host_node.as_deref() != Some(state.mesh.node_id()) {
            return Ok(Some("runs on another computer: its turn state is unknown"));
        }
        if s.pinned {
            return Ok(Some("pinned"));
        }
        if state.code.is_busy(id)
            || state.code.is_moving(id)
            || waiting_on_person(state, id)
            || state.db.code_session_active_turn(id)?.is_some()
        {
            return Ok(Some("mid-turn, waiting on an answer, or being moved"));
        }
        if scheduler::is_unattended(&state.db, id) {
            return Ok(Some("an unattended scheduled run is open on it"));
        }
    }
    Ok(None)
}

/// The agent tools `archive_agent_session` / `unarchive_agent_session`. A dry run (the default) only reports;
/// each id gets its own result, and the real change is the one the UI and the auto-archive sweep use.
pub(crate) async fn archive_agent_sessions(state: &AppState, caller: &str, args: &serde_json::Value, archive: bool) -> anyhow::Result<serde_json::Value> {
    // Defense in depth, like create: the bridge allow list already refuses a scheduled run; a team worker has no
    // business closing sessions (its lead manages the team's lifecycle).
    if let Some(why) = scheduler::refuse_unattended(&state.db, caller, "archiving sessions") {
        anyhow::bail!(why);
    }
    if teams::is_member(state, caller) {
        anyhow::bail!("active team members cannot archive or unarchive sessions");
    }
    let ids: Vec<&str> = args["ids"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("ids is required (an array of session ids)"))?
        .iter()
        .map(|v| v.as_str().ok_or_else(|| anyhow::anyhow!("every id must be a string")))
        .collect::<anyhow::Result<_>>()?;
    if ids.is_empty() || ids.len() > MAX_ARCHIVE_IDS {
        anyhow::bail!("ids must hold 1 to {MAX_ARCHIVE_IDS} session ids");
    }
    // Only an explicit `false` acts; anything else (absent, null, a string) stays a dry run.
    let dry_run = args.get("dry_run") != Some(&serde_json::Value::Bool(false));
    let (done, would) = if archive { ("archived", "would_archive") } else { ("unarchived", "would_unarchive") };
    let mut results = Vec::new();
    let mut changed = false;
    for id in ids {
        let row = match archive_refusal(state, caller, id, archive) {
            Err(e) => serde_json::json!({ "id": id, "status": "skipped", "reason": format!("{e:#}") }),
            Ok(Some(why)) => serde_json::json!({ "id": id, "status": "skipped", "reason": why }),
            Ok(None) if dry_run => serde_json::json!({ "id": id, "status": would }),
            // The refusal is checked again just before the stop (archive_code_session_guarded), so only a turn that
            // starts between that check and the synchronous stop is stopped.
            Ok(None) => {
                // One token per real archive, from the same per-session budget as agent messages. Once
                // limited, the later ids stay unarchived.
                if archive && let Err(e) = agent_messaging::check_rate(caller) {
                    if changed {
                        (state.emit)("mesh://changed", serde_json::json!({ "tables": ["code_sessions"] }));
                    }
                    return Err(e);
                }
                match archive_code_session_guarded(state, id, archive, None, archive.then_some(caller), NOTICE_BUDGET).await {
                    Ok(()) => {
                        tracing::info!("agent session {caller} {done} session {id}");
                        changed = true;
                        serde_json::json!({ "id": id, "status": done })
                    }
                    Err(e) => serde_json::json!({ "id": id, "status": "skipped", "reason": format!("{e:#}") }),
                }
            }
        };
        results.push(row);
    }
    if changed {
        (state.emit)("mesh://changed", serde_json::json!({ "tables": ["code_sessions"] }));
    }
    Ok(serde_json::json!({ "dryRun": dry_run, "results": results }))
}

/// Character limit before the ellipsis for agent-supplied and forwarded role titles.
const CODE_TITLE_CAP: usize = 80;

fn clean_code_title(title: &str) -> String {
    chat::clip(flat_code_title(title).trim(), CODE_TITLE_CAP)
}

/// [`clean_code_title`] before it trims and cuts.
fn flat_code_title(title: &str) -> String {
    // Invisible characters go first, so none can hide a forged tag from the check after it.
    let flat: String = title.chars().map(|c| if roles::blank_in_title(c) { ' ' } else { c }).collect();
    teams::strip_forged_tags(&flat)
}

/// The agent tool `rename_agent_session`: the calling session's own title, stored as automatic. A typed title stays:
/// the database refuses it in the same statement as the write, so a person's rename at that moment wins.
pub(crate) fn rename_agent_session(state: &AppState, caller: &str, title: &str) -> anyhow::Result<serde_json::Value> {
    // Like create and archive: a team's lead names its workers.
    if teams::is_member(state, caller) {
        anyhow::bail!("active team members cannot rename their session");
    }
    let title = clean_code_title(title);
    if title.is_empty() {
        anyhow::bail!("title cannot be empty");
    }
    agent_messaging::check_rate(caller)?;
    // As for an agent that names its session itself: once saved, Patchbay's own title call leaves it alone.
    if !state.code.titles.agent_rename(caller, || state.db.set_code_session_title(caller, &title, false))? {
        anyhow::bail!("this session's title was set by a person or by whatever started the session, so it stays; the user can rename it or choose an automatic title");
    }
    on_code_event(
        state,
        code::acp::Envelope { code_session_id: caller.to_owned(), event: code::acp::CodeEvent::Title { title: title.clone() } },
    );
    Ok(serde_json::json!({ "title": title }))
}

/// Agents that start on the session's model; the others take theirs from Settings.
const MODEL_ARG_AGENTS: [&str; 2] = ["patchbay", "grok"];

/// Models whose key, id, model id or name resembles `query`, closest first, at most `limit`.
/// Compared ignoring case and punctuation, so `claude-sonnet-5-5` finds "Claude Sonnet 5.5".
fn closest_models<'a>(models: &'a [Model], query: &str, limit: usize) -> Vec<&'a Model> {
    let norm = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let q = norm(query);
    if q.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u8, &Model)> = models
        .iter()
        .filter_map(|m| {
            let key = code::grok_config::model_key(&m.id);
            let fields = [norm(&m.model_id), norm(&m.display_name), norm(&key), norm(&m.id)];
            let rank = if fields.iter().any(|f| *f == q) {
                0
            } else if fields.iter().any(|f| f.contains(&q)) {
                1
            } else if fields.iter().any(|f| !f.is_empty() && q.contains(f.as_str())) {
                2
            } else {
                return None;
            };
            Some((rank, m))
        })
        .collect();
    scored.sort_by_key(|(r, _)| *r);
    scored.into_iter().take(limit).map(|(_, m)| m).collect()
}

/// Models a caller may pass to `create_agent_session`. Never includes provider URLs, keys, auth or headers.
pub(crate) fn list_agent_models(state: &AppState) -> anyhow::Result<serde_json::Value> {
    let providers = state.db.list_providers()?;
    let models: Vec<serde_json::Value> = state
        .db
        .list_models()?
        .into_iter()
        .map(|m| {
            let provider = providers.iter().find(|(p, _)| p.id == m.provider_id).map(|(p, _)| p);
            serde_json::json!({
                "key": code::grok_config::model_key(&m.id),
                "id": m.id,
                "provider": provider.map(|p| p.name.as_str()),
                "providerKind": provider.map(|p| p.kind.as_str()),
                "modelId": m.model_id,
                "displayName": m.display_name,
                "contextWindow": m.context_window,
                "acceptedByAgents": MODEL_ARG_AGENTS,
            })
        })
        .collect();
    Ok(serde_json::json!({ "models": models }))
}

pub(crate) async fn list_queued_agent_messages(
    state: &AppState,
    session_id: &str,
) -> anyhow::Result<serde_json::Value> {
    let listed = state.code.list_queued_agent_messages(session_id).await?;
    Ok(serde_json::to_value(listed)?)
}

pub(crate) async fn accept_queued_agent_message(
    state: &AppState,
    session_id: &str,
    message_id: &str,
) -> anyhow::Result<serde_json::Value> {
    let text = state
        .code
        .accept_queued_agent_message(session_id, message_id)
        .await?;
    // Read as a tool step, it never becomes a prompt: a held message that queued has arrived all the same.
    if let Err(e) = held::accepted(&state.db, message_id, session_id) {
        tracing::error!("held message {message_id} was accepted but not marked: {e:#}");
    }
    Ok(serde_json::json!({ "messageId": message_id, "text": text }))
}

pub(crate) async fn send_agent_message(
    state: &AppState,
    from_node: &str,
    source_session_id: &str,
    target_session_id: &str,
    message: &str,
) -> anyhow::Result<serde_json::Value> {
    send_agent_message_as(state, from_node, source_session_id, target_session_id, message, None).await
}

/// The title of the session a message comes from, once it may send one. `own`: the title of a session of
/// this computer whose dropped queue Patchbay itself reports, even when it is archived, deleted or moved.
fn source_title(state: &AppState, from_node: &str, id: &str, own: Option<&str>) -> anyhow::Result<String> {
    if let Some(title) = own {
        return Ok(title.to_owned());
    }
    let source = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("source Code session was not found"))?;
    if source.host_node.as_deref() != Some(from_node) || source.archived_at.is_some() {
        anyhow::bail!("source session is not hosted by the sending mesh member");
    }
    Ok(source.title)
}

/// `send_agent_message`; `own`: see `source_title`.
async fn send_agent_message_as(
    state: &AppState,
    from_node: &str,
    source_session_id: &str,
    target_session_id: &str,
    message: &str,
    own: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let message = message.trim();
    if message.is_empty() {
        anyhow::bail!("message cannot be empty");
    }
    if message.len() > 16 * 1024 {
        anyhow::bail!("message is longer than 16 KiB");
    }
    if source_session_id == target_session_id {
        anyhow::bail!("a session cannot message itself");
    }
    source_title(state, from_node, source_session_id, own)?;
    // Whoever sends it, the text can't pose as Patchbay's own tags (teams/dispatch.rs).
    let message = &teams::strip_forged_tags(message);
    let target = state
        .db
        .get_code_session(target_session_id)?
        .ok_or_else(|| anyhow::anyhow!("target Code session was not found"))?;
    if target.archived_at.is_some() {
        anyhow::bail!("target Code session is archived");
    }
    let host = target
        .host_node
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("target session has no host"))?;
    if host != state.mesh.node_id() {
        return Ok(state
            .mesh
            .rpc(
                host,
                "code.agent_message",
                serde_json::json!({
                    "sourceSessionId": source_session_id,
                    "targetSessionId": target_session_id,
                    "message": message,
                }),
            )
            .await
            .map_err(explain_late_message)?);
    }
    deliver_agent_message_as(state, from_node, source_session_id, target_session_id, message, own).await
}

/// A message that got no answer (too late, or the link ended) may still be delivered: say so, or the sender
/// sends it twice.
fn explain_late_message(e: anyhow::Error) -> anyhow::Error {
    if e.is::<mesh::node::NoAnswer>() {
        return anyhow::anyhow!("{e}. The message may still arrive: check for a reply before sending it again");
    }
    e
}

async fn deliver_agent_message_local(
    state: &AppState,
    from_node: &str,
    source_session_id: &str,
    target_session_id: &str,
    message: &str,
) -> anyhow::Result<serde_json::Value> {
    deliver_agent_message_as(state, from_node, source_session_id, target_session_id, message, None).await
}

/// `deliver_agent_message_local`; `own`: see `source_title`.
async fn deliver_agent_message_as(
    state: &AppState,
    from_node: &str,
    source_session_id: &str,
    target_session_id: &str,
    message: &str,
    own: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let (title, target) = check_delivery(state, from_node, source_session_id, target_session_id, own).map_err(Undeliverable::into_error)?;
    // Identical retries from overnight ping-pong: accept without waking the agent again.
    let prior = agent_messaging::take_duplicate(source_session_id, target_session_id, message);
    let prior = match prior {
        None => held::duplicate(&state.db, from_node, source_session_id, target_session_id, message)?,
        some => some,
    };
    if let Some(prior_id) = prior {
        return Ok(duplicate_answer(&target, &prior_id));
    }
    // A session at its usage limit gets the message after the reset; its agent is not started for it now.
    if let Some(answer) = usage_reset::hold_if_limited(state, from_node, source_session_id, &target, message, own)? {
        return Ok(answer);
    }
    let prompt_id = new_id();
    let delivery = start_and_prompt(state, &title, from_node, source_session_id, &target, message, &prompt_id).await?;
    agent_messaging::remember_delivery(source_session_id, target_session_id, message, &prompt_id);
    let delivery_str = match delivery {
        code::acp::Delivery::Sent => "sent",
        code::acp::Delivery::Steered => "steered",
        code::acp::Delivery::Queued => "queued",
    };
    if let Some(bridge) = state.agent_message_bridge.get() {
        bridge.log_message_delivery(&prompt_id, source_session_id, target_session_id, delivery_str);
    }
    Ok(serde_json::json!({
        "targetSessionId": target_session_id,
        "targetTitle": target.title,
        "delivery": delivery,
        "messageId": prompt_id,
        "accepted": true,
        "note": agent_messaging::delivery_note(delivery_str),
    }))
}

/// The answer to a message that was accepted before, under `prior_id`.
fn duplicate_answer(target: &CodeSession, prior_id: &str) -> serde_json::Value {
    serde_json::json!({
        "targetSessionId": target.id,
        "targetTitle": target.title,
        "delivery": "duplicate",
        "messageId": prior_id,
        "accepted": true,
        "note": agent_messaging::delivery_note("duplicate"),
    })
}

/// Why a peer message may not go to a session now. A held message is judged by it again at its release,
/// which has to tell "not yet" from "never".
enum Undeliverable {
    Closing,
    /// The sender may not send (any more).
    Source(anyhow::Error),
    Missing,
    Archived,
    Elsewhere,
    Moving,
    Unattended(String),
    Fenced(&'static str),
    Db(anyhow::Error),
}

impl Undeliverable {
    fn into_error(self) -> anyhow::Error {
        anyhow::anyhow!(match self {
            Self::Closing => "the target session is closing; send again after Patchbay reopens it".to_owned(),
            Self::Missing => "target Code session was not found".to_owned(),
            Self::Archived => "target Code session is archived".to_owned(),
            Self::Elsewhere => "target session is no longer hosted here".to_owned(),
            Self::Moving => "target session is being moved to another computer".to_owned(),
            Self::Unattended(why) => why,
            Self::Fenced(why) => why.to_owned(),
            Self::Source(e) | Self::Db(e) => return e,
        })
    }
}

/// Every check a peer message passes on the target's host, when it arrives and, if it was held, again
/// when it is released. Returns the sender's title and the target as they are now. `own`: see `source_title`.
fn check_delivery(
    state: &AppState,
    from_node: &str,
    source_session_id: &str,
    target_session_id: &str,
    own: Option<&str>,
) -> Result<(String, CodeSession), Undeliverable> {
    // pb-20261107-30 (advisor condition 2): once the quit guard is set, deliveries TO a
    // session being stopped are REFUSED and the sender is told so — a woken sender replying
    // into the shutdown must not start work that extends it.
    if state.shutting_down.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(Undeliverable::Closing);
    }
    state.db.get_code_session(source_session_id).map_err(Undeliverable::Db)?;
    let title = source_title(state, from_node, source_session_id, own).map_err(Undeliverable::Source)?;
    let target = state.db.get_code_session(target_session_id).map_err(Undeliverable::Db)?.ok_or(Undeliverable::Missing)?;
    if target.archived_at.is_some() {
        return Err(Undeliverable::Archived);
    }
    if target.host_node.as_deref() != Some(state.mesh.node_id()) {
        return Err(Undeliverable::Elsewhere);
    }
    if state.code.is_moving(target_session_id) {
        return Err(Undeliverable::Moving);
    }
    // An unattended scheduled run takes no inbound message, whoever sends it and however it would be delivered
    // (new turn, steered, queued): it would be a prompt nobody confirmed. Before the duplicate check, so a
    // repeat is refused too.
    if let Some(why) = scheduler::refuse_inbound(&state.db, target_session_id, "an inbound message") {
        return Err(Undeliverable::Unattended(why));
    }
    // Judged here too, not only at the prompt: a message this session will never take must not be held.
    let origin = format!("agent:{from_node}:{source_session_id}");
    if let Some(why) = chatgpt_fence::refuse_prompt(&state.db, &state.data_dir, target_session_id, &origin, state.mesh.node_id()) {
        return Err(Undeliverable::Fenced(why));
    }
    Ok((title, target))
}

/// Hand a message that passed [`check_delivery`] to its session as prompt `prompt_id`, starting the agent
/// if it is stopped: the one path for a message sent now and for a held one.
async fn start_and_prompt(
    state: &AppState,
    title: &str,
    from_node: &str,
    source_session_id: &str,
    target: &CodeSession,
    message: &str,
    prompt_id: &str,
) -> anyhow::Result<code::acp::Delivery> {
    let target_session_id = target.id.as_str();
    // An idle session may have no live agent process; start it so the message can run.
    if !state.code.is_running(target_session_id) {
        // Waking a stopped child is a start like creating one: without this check a creator could make
        // five new children and message its old ones back to life, past the cap. Refused (the sender
        // is told), not queued: a queued message would start the agent at the next launch just the
        // same. A user restarting the session is not this path. A team-dispatched worker is that
        // team's pool, which the cap does not count. A count that fails refuses too.
        // The creator's lock is held from the check to the running agent, as a create holds it, so two
        // wakes (or a wake and a create) cannot both pass at four.
        let mut _slot = None;
        // A successor is outside the cap (it never counted toward it), so waking it is no sixth child.
        if let Some(creator) = target.created_by.as_deref()
            && teams::dispatched_among(state, creator, &[target_session_id.to_owned()]) == 0
            && !state.db.is_successor(target_session_id)?
        {
            _slot = Some(creator_slot_lock(creator).await?);
            ensure_creator_slot(state, creator).map_err(|e| anyhow::anyhow!("not delivered, the target session is stopped and cannot be started: {e}"))?;
        }
        code_start_local(state, target_session_id.to_owned()).await?;
    }
    let source_node = state.mesh.member_name(from_node);
    let text = agent_messaging::peer_prompt_text(
        &teams::strip_forged_tags(title),
        source_session_id,
        &source_node,
        from_node,
        message,
    );
    code_prompt_local(
        state,
        target_session_id.to_owned(),
        text,
        Vec::new(),
        Vec::new(),
        format!("agent:{from_node}:{source_session_id}"),
        Some(prompt_id.to_owned()),
        false,
    )
    .await
}

/// Created sessions one agent session may have running at once (see `live_created_count`: archived and
/// stopped ones don't count, pb-20261107-12).
pub(crate) const MAX_CREATED_SESSIONS: i64 = 5;

/// Unarchived desks one successor lineage may have at once (a desk and the successor running alongside it).
const MAX_DESKS_PER_LINEAGE: i64 = 2;

/// The refusal for a lineage that is full, naming the desk to archive.
fn lineage_full(state: &AppState, other: &str) -> anyhow::Error {
    let title = state.db.get_code_session(other).ok().flatten().map(|s| s.title).unwrap_or_else(|| other.to_owned());
    anyhow::anyhow!("Archive '{title}' first: a desk can have only one successor running alongside it.")
}

const CREATOR_SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 20 } else { 60 });
const STILL_STARTING: &str = "Not done: another session from the same creator is still starting. Nothing was created, restored or delivered; try again in a few minutes.";

/// The lock every start that counts toward `creator`'s cap holds from its cap check until the agent is
/// running (a create, or a message waking a stopped child), so two of them cannot both pass at one short.
/// The wait has a limit: a start that hangs keeps the lock, and callers must not pile up behind it.
async fn creator_slot_lock(creator: &str) -> anyhow::Result<tokio::sync::OwnedMutexGuard<()>> {
    static LOCKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::LazyLock::new(Default::default);
    let lock = LOCKS.lock().unwrap().entry(creator.to_owned()).or_default().clone();
    tokio::time::timeout(CREATOR_SLOT_WAIT, lock.lock_owned()).await.map_err(|_| anyhow::anyhow!(STILL_STARTING))
}

/// Refuses when `creator` already has [`MAX_CREATED_SESSIONS`] live created sessions: the one check both
/// a new session and the restart of a stopped one (a message to it) go through. An error counting is
/// an error here, so the caller does not go on (fail closed).
fn ensure_creator_slot(state: &AppState, creator: &str) -> anyhow::Result<()> {
    let live = live_created_count(state, creator)?;
    if live >= MAX_CREATED_SESSIONS {
        anyhow::bail!(
            "a session may have at most {MAX_CREATED_SESSIONS} running sessions it created ({live} are running now); archive or stop one of them to free a slot"
        );
    }
    Ok(())
}

/// How many of `creator`'s created sessions count toward the cap: those that are LIVE, meaning not
/// archived (a deleted one has no row) and with their agent running now. A stopped child frees its
/// slot, and counts again once restarted, so the cap still bounds concurrent fan-out. Workers a team
/// dispatched are that team's pool and never count here, and neither does the creator's successor.
fn live_created_count(state: &AppState, creator: &str) -> anyhow::Result<i64> {
    let successors = state.db.unarchived_successors_created_by(creator)?;
    let live: Vec<String> = state
        .db
        .unarchived_created_by(creator)?
        .into_iter()
        .filter(|id| !successors.contains(id) && state.code.is_running(id))
        .collect();
    Ok(live.len() as i64 - teams::dispatched_among(state, creator, &live))
}
/// A person's session is depth 0; a session it creates is 1, and one that creates is 2. Nothing
/// at depth 2 may create.
const MAX_CREATE_DEPTH: usize = 2;

/// The two folders [`create_agent_session`] canonicalizes, judged BEFORE any canonicalize: the folder the
/// agent asks for and the one stored for its creator. Either one written as another machine's share (or
/// a device path), or reaching one through a link in the folder, would make Windows connect to the share
/// the moment it is canonicalized and offer the user's credentials: a prompt-injected agent can name one
/// in a tool call, and a seat in Approve-all mode is not asked. The lexical check inside
/// `foreign_target_with` answers first and asks the reader (the filesystem) nothing for a path written
/// as a share. A creator whose own folder is on a share keeps working (the share is its own, as in
/// `inside`); one that is a link to another share is refused.
/// A path that a mesh peer, a phone or an agent named, judged BEFORE anything is canonicalized, statted,
/// listed or opened: another machine's share or a device path, or a link in a folder that points at one,
/// is refused (Windows would connect to the share and offer the user's credentials). The lexical check
/// inside `foreign_target_with` answers first and asks the filesystem nothing for a path written as a
/// share. `base` only decides which share counts as the path's own (a base on a share keeps working).
pub(crate) fn refuse_foreign_path(base: &std::path::Path, path: &std::path::Path, what: &str, links: &dyn patchbay_agent::LinkReader) -> anyhow::Result<()> {
    if patchbay_agent::foreign_target_with(base, path, links) {
        anyhow::bail!("{what} is on another machine's share or a device path, or behind a link to one");
    }
    Ok(())
}

/// The base for [`refuse_foreign_path`] when a peer names a folder and there is no session folder yet.
fn peer_path_base() -> std::path::PathBuf {
    code::agents::home_dir().unwrap_or_default()
}

/// A folder named for this computer must be a full path in its own form: the move dialog fills in
/// the old host's folder, and `C:\…` on macOS or `/Users/…` on Windows would be taken as relative.
fn refuse_relative_folder(cwd: &str) -> anyhow::Result<()> {
    if !std::path::Path::new(cwd).is_absolute() {
        let example = if cfg!(windows) { r"C:\Users\…" } else if cfg!(target_os = "macos") { "/Users/…" } else { "/home/…" };
        anyhow::bail!("{cwd} isn't a full path on this computer; use one like {example}");
    }
    Ok(())
}

fn created_session_cwd(creator_cwd: &str, cwd: &str) -> anyhow::Result<String> {
    // Auto mode trusts edits inside a session's own folder, so a child may not reach beyond its creator's.
    let root = std::fs::canonicalize(creator_cwd)
        .map_err(|e| anyhow::anyhow!("the creating session's folder {creator_cwd} is not usable: {e}"))?;
    let folder = std::fs::canonicalize(cwd).map_err(|e| anyhow::anyhow!("{cwd} is not a usable folder: {e}"))?;
    if !folder.starts_with(&root) {
        anyhow::bail!("cwd must be {creator_cwd} or a folder inside it");
    }
    // The creator's own folder keeps its stored spelling, so permission rules keyed by it still apply.
    if folder == root {
        return Ok(creator_cwd.to_owned());
    }
    let plain = crate::win_path::plain_folder(folder)
        .ok_or_else(|| anyhow::anyhow!("{cwd} has no plain path"))?;
    Ok(plain.to_string_lossy().into_owned())
}

#[test]
fn created_session_cwd_preserves_creator_spelling_and_stores_plain_subfolder() {
    let base = crate::test_support::TestDir::new("pb-app", "created-session-cwd");
    let child = base.join("child");
    std::fs::create_dir(&child).unwrap();
    let creator = format!("{}/.", base.display());
    assert_eq!(created_session_cwd(&creator, &base.to_string_lossy()).unwrap(), creator);
    let canonical = child.canonicalize().unwrap();
    let expected = crate::win_path::strip_windows_verbatim(canonical).unwrap();
    assert_eq!(created_session_cwd(&creator, &child.to_string_lossy()).unwrap(), expected.to_string_lossy());
}

fn refuse_foreign_folder(creator_cwd: &str, cwd: &str, links: &dyn patchbay_agent::LinkReader) -> anyhow::Result<()> {
    let base = std::path::Path::new(creator_cwd);
    if patchbay_agent::foreign_target_with(base, base, links) {
        anyhow::bail!("the creating session's folder {creator_cwd} is on another machine's share or a device path, or behind a link to one");
    }
    if patchbay_agent::foreign_target_with(base, std::path::Path::new(cwd), links) {
        anyhow::bail!("{cwd} is on another machine's share or a device path, or behind a link to one");
    }
    Ok(())
}

/// A Code session made by another session's agent: in `cwd` on this computer, with the creator's
/// agent, model and permission mode unless `agent` or `model` say otherwise, then started and
/// given `prompt` as its first message. Never more permissive than the creator.
pub(crate) async fn create_agent_session(
    state: &AppState,
    creator_id: &str,
    cwd: &str,
    prompt: &str,
    title: Option<&str>,
    agent: Option<&str>,
    model: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    create_agent_session_for(state, creator_id, cwd, prompt, title, agent, model, None).await
}

/// [`create_agent_session`] with a `purpose`: `None` is an ordinary child; `"successor"` is a desk's
/// replacement for itself. A successor does not count toward the creator's cap of
/// [`MAX_CREATED_SESSIONS`] live children, but a creator may have only ONE unarchived successor
/// (archiving it frees the limit, whether or not it is running). Everything else is the same: its
/// `created_by` is the creator, so it sits at depth 1 like any child and the depth rule is unchanged.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_agent_session_for(
    state: &AppState,
    creator_id: &str,
    cwd: &str,
    prompt: &str,
    title: Option<&str>,
    agent: Option<&str>,
    model: Option<&str>,
    purpose: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let successor = match purpose {
        None => false,
        Some(db::PURPOSE_SUCCESSOR) => true,
        Some(other) => anyhow::bail!(
            "unknown purpose {:?}; the only value is \"{}\" (omit purpose for an ordinary session)",
            other.chars().take(40).collect::<String>(),
            db::PURPOSE_SUCCESSOR
        ),
    };
    // A scheduled run has no one watching; a child it made would wait for a person at its first prompt.
    // Defense in depth: the bridge's allow list already refuses `create` from a run before it gets here.
    if let Some(why) = scheduler::refuse_unattended(&state.db, creator_id, "creating a session") {
        anyhow::bail!(why);
    }
    let prompt = prompt.trim();
    if prompt.is_empty() {
        anyhow::bail!("prompt cannot be empty");
    }
    if prompt.len() > 16 * 1024 {
        anyhow::bail!("prompt is longer than 16 KiB");
    }
    // One create at a time per creator, so parallel tool calls can't all pass the cap check. A successor is
    // also checked against its lineage, so that count and the write sit under ONE lock keyed by the lineage
    // root (a lineage's desks create from different creators). The root never changes, so it is read first;
    // the creator's own lock is taken before it (the creator may be the root: then it is one lock).
    let lineage_root = if successor { Some(state.db.lineage_of(creator_id)?.unwrap_or_else(|| creator_id.to_owned())) } else { None };
    let _one_at_a_time = creator_slot_lock(creator_id).await?;
    let _lineage = match &lineage_root {
        Some(r) if r != creator_id => Some(creator_slot_lock(r).await?),
        _ => None,
    };
    let creator = state
        .db
        .get_code_session(creator_id)?
        .ok_or_else(|| anyhow::anyhow!("source Code session was not found"))?;
    if creator.host_node.as_deref() != Some(state.mesh.node_id()) || creator.archived_at.is_some() {
        anyhow::bail!("only a session running on this computer can create sessions");
    }
    refuse_foreign_folder(&creator.cwd, cwd, &patchbay_agent::OsLinks)?;
    // Active team members must provision workers through dispatch_item, not ad-hoc creates.
    teams::refuse_create_if_team_member(&state.data_dir, creator_id)?;
    let cwd = created_session_cwd(&creator.cwd, cwd)?;
    // An agent that acts without asking would run outside the approval mode the child inherits.
    let agent_fits = |a: &str, mode: &str| -> anyhow::Result<()> {
        if a == creator.agent || mode == "always-approve" {
            return Ok(());
        }
        let kind = code::agents::AgentKind::parse(a).ok_or_else(|| anyhow::anyhow!("unknown coding agent {a}"))?;
        if !code::agents::ApprovalSetup::for_agent(kind).gaps.is_empty() {
            anyhow::bail!(
                "{a} can act without asking whatever the approval mode, so it can't be chosen from a session that isn't in always-approve mode; use your own agent ({}) or omit agent",
                creator.agent
            );
        }
        Ok(())
    };
    agent_fits(agent.unwrap_or(&creator.agent), &creator.permission_mode)?;
    // Effective depth: the non-successor hops up the `created_by` chain (a successor adds none, so a desk
    // and its successors all stay at 0).
    let mut depth = 0;
    let mut cur = creator.clone();
    while let Some(parent) = cur.created_by.clone() {
        let successor_link = state.db.is_successor(&cur.id)?;
        if !successor_link {
            depth += 1;
            if depth >= MAX_CREATE_DEPTH {
                anyhow::bail!("sessions created by agents can't create sessions beyond depth {MAX_CREATE_DEPTH}");
            }
        }
        let Some(next) = state.db.get_code_session(&parent)? else {
            // A deleted creator leaves its children's `created_by` dangling. A successor's predecessor was at
            // depth 0 (only depth 0 may name one), so the walk ends there with nothing to add. Any other
            // session's creator could have been at depth 1 or 2: unknown, so fail closed (never read as the root).
            if !successor_link {
                anyhow::bail!("this session's creator no longer exists, so its depth can't be checked; it can't create sessions");
            }
            break;
        };
        cur = next;
    }
    // Workers a team dispatched are that team's pool, counted there (teams/dispatch.rs). A successor is
    // outside the cap but limited by its lineage (checked under the lineage lock, held to the end); only
    // a desk a person started (effective depth 0) may name one.
    if let Some(root) = &lineage_root {
        if depth > 0 {
            anyhow::bail!("only a desk started by a person can name a successor");
        }
        let others: Vec<String> = state.db.unarchived_in_lineage(root)?.into_iter().filter(|s| s != creator_id).collect();
        if !others.is_empty() {
            return Err(lineage_full(state, &others[0]));
        }
    } else {
        ensure_creator_slot(state, creator_id)?;
    }
    let agent = agent.map(str::to_owned).unwrap_or_else(|| creator.agent.clone());
    // Callers see models as picker keys (`pb-<id>`); the session stores the bare id. An id the
    // models table doesn't know would be dropped at launch and the agent's default used, so refuse it.
    let requested = match model {
        Some(m) => {
            // Only these agents start on the session's model_ref; the others take theirs from Settings.
            if !MODEL_ARG_AGENTS.contains(&agent.as_str()) {
                anyhow::bail!("the model argument only applies to the patchbay and grok agents, not {agent}; omit model");
            }
            let mut hits = Vec::new();
            for id in [m, code::grok_config::model_ref_from_key(m).unwrap_or(m)] {
                if !hits.contains(&id) && state.db.get_model(id)?.is_some() {
                    hits.push(id);
                }
            }
            // A bare id that is itself `pb-<other id>` could mean two models; never guess.
            match hits.as_slice() {
                [id] => Some((*id).to_owned()),
                [] => {
                    // Names come from providers: drop control chars and cap length so they can't pose as error prose.
                    let clip = |s: &str| s.chars().filter(|c| !c.is_control()).take(80).collect::<String>();
                    let near = closest_models(&state.db.list_models()?, m, 5)
                        .iter()
                        .map(|c| format!("{} ({})", clip(&code::grok_config::model_key(&c.id)), clip(&c.display_name)))
                        .collect::<Vec<_>>();
                    let hint = if near.is_empty() { String::new() } else { format!(" Closest: {}.", near.join(", ")) };
                    anyhow::bail!("unknown model {:?}; call list_agent_models for valid keys.{hint}", m.chars().take(80).collect::<String>())
                }
                _ => anyhow::bail!("model {:?} is ambiguous: it is a model id and also the picker key of another model; rename one of them", m.chars().take(80).collect::<String>()),
            }
        }
        None => None,
    };
    let model = requested.as_deref().or(creator.model_ref.as_deref());
    let session = create_code_session_local(state, &cwd, model, Some(agent), None)?;
    // A failure past this point would leave an empty session that still counts toward the cap.
    let started: anyhow::Result<()> = async {
        // Only a newly created child can claim its first start with unavailable team history.
        state.db.record_pending_first_launch(&session.id)?;
        // Inherit rather than seed from prefs: a restricted creator can't spawn a looser session.
        state.db.set_code_session_permission_mode(&session.id, &creator.permission_mode)?;
        #[cfg(test)]
        if let Some(hook) = state.code.before_created_by.lock().unwrap().take() { hook(); }
        state.db.set_code_session_created_by(&session.id, creator_id)?;
        // The creator may have been lowered since it was read; from here on a lowering reaches this row.
        let mode = state.db.cap_code_session_mode_to_creator(&session.id)?;
        agent_fits(&session.agent, &mode)?;
        if successor {
            state.db.set_code_session_successor(&session.id, lineage_root.as_deref().unwrap_or(creator_id))?;
        }
        if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
            let t = teams::strip_forged_tags(t);
            state.db.set_code_session_title(&session.id, &t, true)?;
        }
        code_start_local(state, session.id.clone()).await?;
        // After the brief so the first line still titles the session.
        let prompt_clean = teams::strip_forged_tags(prompt);
        let text = format!(
            "{prompt_clean}\n\n---\nPatchbay session '{}' ({creator_id}) created this session and sent you this brief. To reply, use the Patchbay send_agent_message tool and target session {creator_id}.",
            creator.title
        );
        code_prompt_local(
            state,
            session.id.clone(),
            text,
            Vec::new(),
            Vec::new(),
            format!("agent:{}:{creator_id}", state.mesh.node_id()),
            None,
            false,
        )
        .await?;
        Ok(())
    }
    .await;
    if let Err(e) = started {
        if let Err(del) = delete_code_session(state, session.id.clone()).await {
            // Don't let the leftover row use up the creator's cap.
            tracing::warn!("couldn't remove session {} after a failed create: {}", session.id, del.0);
            let _ = state.db.clear_code_session_created_by(&session.id);
        }
        return Err(e);
    }
    let created = state.db.get_code_session(&session.id)?.unwrap_or(session);
    (state.emit)("mesh://changed", serde_json::json!({ "tables": ["code_sessions"] }));
    let mut out = serde_json::json!({
        "sessionId": created.id,
        "title": created.title,
        "agent": created.agent,
        "permissionMode": created.permission_mode,
        "note": "Created and started; the brief was sent. Use send_agent_message with this sessionId to follow up.",
    });
    if successor {
        out["purpose"] = serde_json::json!(db::PURPOSE_SUCCESSOR);
    }
    Ok(out)
}

/// The fixed continue prompt the relaunch picker sends for a checked session (pb-20261111-22):
/// visible verbatim in that session's transcript, always these exact words.
const RESUME_CONTINUE_TEXT: &str = "Continue from where you stopped (Patchbay was closed mid-turn).";

/// What the relaunch picker offers: sessions whose active-turn flag is still set — the app died
/// mid-turn (or was quit with Quit now), so this launch can offer to continue each one.
async fn resume_candidates(state: &AppState) -> CmdResult<Vec<serde_json::Value>> {
    let mut out = Vec::new();
    for id in state.db.code_sessions_with_active_turn()? {
        // A session already running or busy is mid-turn RIGHT NOW (a reload or a second
        // window re-asking): never offer it — offering it again would double-prompt.
        if state.code.is_running(&id) || state.code.is_busy(&id) {
            continue;
        }
        if let Some(s) = state.db.get_code_session(&id)? {
            out.push(serde_json::json!({ "id": s.id, "title": s.title, "agent": s.agent, "cwd": s.cwd }));
        }
    }
    Ok(out)
}

/// Apply the relaunch picker's choices. Each CHECKED session is re-attached exactly the way
/// opening it does today, then sent exactly ONE user-attributed continue prompt (fixed text,
/// through the normal send path); each UNCHECKED session only clears its flag — no reminder
/// next launch. A resume or send failure returns that session's error with its flag still set
/// (next launch offers it again): never silent, never lost.
async fn resume_apply(state: &AppState, checked: Vec<String>) -> CmdResult<Vec<serde_json::Value>> {
    let mut out = Vec::new();
    for id in state.db.code_sessions_with_active_turn()? {
        // Live-turn guard, checked first: never prompt it again and never clear a live
        // turn's flag (a racing second apply, or an unchecked click on a working session).
        if state.code.is_running(&id) || state.code.is_busy(&id) {
            out.push(serde_json::json!({ "id": id, "action": "running" }));
            continue;
        }
        if !checked.contains(&id) {
            let _ = state.db.set_code_session_active_turn(&id, None);
            out.push(serde_json::json!({ "id": id, "action": "skipped" }));
            continue;
        }
        // Re-attach/resume BEFORE sending, the same way opening the session does today:
        // catch-up attach, then start the agent if it is not running (opening does both).
        if let Err(e) = code_attach(&state, id.clone(), Some(true), Some(true)).await {
            out.push(serde_json::json!({ "id": id, "action": "error", "error": e.0 }));
            continue;
        }
        if !state.code.is_running(&id)
            && let Err(e) = code_start_local(&state, id.clone()).await
        {
            out.push(serde_json::json!({ "id": id, "action": "error", "error": format!("{e:#}") }));
            continue;
        }
        match code_prompt(
            &state,
            id.clone(),
            RESUME_CONTINUE_TEXT.to_owned(),
            Vec::new(),
            None,
            None,
            None,
        )
        .await
        {
            Ok(()) => out.push(serde_json::json!({ "id": id, "action": "sent" })),
            Err(e) => out.push(serde_json::json!({ "id": id, "action": "error", "error": e.0 })),
        }
    }
    Ok(out)
}

/// How long a quit may spend telling senders before it proceeds regardless (advisor
/// condition 3: Quit now stays immediate apart from the notice sends, WITH a timeout).
const QUIT_NOTICE_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// How long an archive, a delete or a move may spend telling senders. Well under the minute another
/// computer waits for an answer (`mesh::node::RPC_TIMEOUT`).
const NOTICE_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// Opens the error of a notice that was given up at its deadline.
pub(crate) const NOTICE_LATE: &str = "no time left to tell the sender";

/// Send a notice, but not past `deadline`.
async fn send_by(
    deadline: Option<std::time::Instant>,
    send: impl std::future::Future<Output = anyhow::Result<serde_json::Value>>,
) -> anyhow::Result<serde_json::Value> {
    let Some(deadline) = deadline else { return send.await };
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    // Not even begun without time: `timeout` polls once, which could start an agent.
    if left.is_zero() {
        anyhow::bail!(NOTICE_LATE);
    }
    tokio::time::timeout(left, send).await.unwrap_or_else(|_| Err(anyhow::anyhow!(NOTICE_LATE)))
}

/// The bounded tell-then-finish order (advisor conditions 1+3): every sender of `drained`
/// is told — a hang is cut at `deadline` — and ONLY THEN does `finish` run. Production's
/// finish exits the app, whose Exit handler runs stop_all, whose snapshot therefore
/// includes any sender a notice woke (no orphan agents); the tests finish with shutdown
/// itself. The order is the invariant: swapping it is the planted red.
pub(crate) async fn tell_drained_then<F: FnOnce()>(
    state: &AppState,
    drained: Vec<(String, Vec<code::acp::QueuedAgentMessage>)>,
    deadline: std::time::Instant,
    finish: F,
) {
    let tell = async {
        for (id, entries) in drained {
            tell_senders_of_dropped(state, &id, entries, "Patchbay quit before it could be sent").await;
        }
    };
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let _ = tokio::time::timeout(left, tell).await;
    finish();
}

/// Gather every running loop's queued peers (their drain replies are FIFO ahead of the
/// later stop) within the quit budget, then run the bounded tell-then-finish sequence.
pub(crate) async fn tell_queued_senders_then<F: FnOnce()>(state: &AppState, finish: F) {
    let mut pending = Vec::new();
    for id in state.code.running_sessions() {
        if let Some(rx) = state.code.begin_drain_queued_agent(&id) {
            pending.push((id, rx));
        }
    }
    let deadline = std::time::Instant::now() + QUIT_NOTICE_BUDGET;
    let mut drained = Vec::new();
    for (id, rx) in pending {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, rx).await {
            Ok(Ok(entries)) => drained.push((id, entries)),
            _ => break, // budget spent, or the loop is already gone: stop gathering
        }
    }
    tell_drained_then(state, drained, deadline, finish).await;
}

/// Tell every sender whose peer message left a queue without being delivered — never silence
/// (pb-20261107-30). Best-effort: a sender that is gone, or a send that fails, is simply
/// skipped; the notice carries the messageId and the reason so the sender can correlate.
/// Runs on the host that owns the queue (the loop only exists there).
async fn notice_dropped_queued(state: &AppState, target_id: &str, reason: &str, deadline: Option<std::time::Instant>) {
    let dropped = take_queued(state, target_id, reason).await;
    tell_senders_of_dropped_by(state, target_id, dropped, reason, deadline).await;
}

/// Take the peer messages out of a session's queue, for `tell_senders_of_dropped`. An agent loop that
/// doesn't answer within a second holds nobody up: the senders are told when it does.
async fn take_queued(state: &AppState, target_id: &str, reason: &str) -> Vec<code::acp::QueuedAgentMessage> {
    let Some(mut rx) = state.code.begin_drain_queued_agent(target_id) else {
        return Vec::new(); // no running loop: no queue, nothing to tell
    };
    if let Ok(dropped) = tokio::time::timeout(std::time::Duration::from_secs(1), &mut rx).await {
        return dropped.unwrap_or_default();
    }
    let (state, id, reason) = (state.clone(), target_id.to_owned(), reason.to_owned());
    tokio::spawn(async move {
        if let Ok(dropped) = rx.await {
            tell_senders_of_dropped(&state, &id, dropped, &reason).await;
        }
    });
    Vec::new()
}

/// The send half of a drop notice: one correlated message per sender, best-effort.
async fn tell_senders_of_dropped(state: &AppState, target_id: &str, dropped: Vec<code::acp::QueuedAgentMessage>, reason: &str) {
    tell_senders_of_dropped_by(state, target_id, dropped, reason, None).await;
}

/// `tell_senders_of_dropped`; past the `deadline` nobody more is told, and held messages still end.
async fn tell_senders_of_dropped_by(
    state: &AppState,
    target_id: &str,
    dropped: Vec<code::acp::QueuedAgentMessage>,
    reason: &str,
    deadline: Option<std::time::Instant>,
) {
    let target_title = state
        .db
        .get_code_session(target_id)
        .ok()
        .flatten()
        .map(|c| c.title)
        .unwrap_or_else(|| target_id.to_owned());
    for m in dropped {
        // Before the sender hears of it, and also when it is told nothing: it may send the text again at once.
        agent_messaging::forget_delivery(&m.message_id);
        // A held message that queued behind a turn is dropped with the queue, not held again.
        if let Err(e) = held::dropped(&state.db, &m.message_id, reason, db::now_ms()) {
            tracing::error!("held message {} could not be ended: {e:#}", m.message_id);
        }
        let Some(sender) = m.origin.strip_prefix("agent:") else { continue };
        let Some((_, session)) = sender.split_once(':') else { continue };
        // A dropped message that was itself a notice is not answered with another: by the id it was
        // sent under, and by its text for one whose id this node never saw (the preview is the
        // start of the wrapped prompt).
        if session.is_empty()
            || session == target_id
            || state.turn_notices.was_notice(&m.message_id)
            || turn_failure::is_notice_text(&m.preview)
        {
            continue;
        }
        // The same budget per (session, sender) pair as the turn-failure notices.
        match state.turn_notices.admit_notice(target_id, session, now_secs()) {
            turn_failure::Admit::Send => {}
            turn_failure::Admit::Silent => continue,
            turn_failure::Admit::Suppress { remaining_secs } => {
                send_suppression_line(state, target_id, &target_title, session, remaining_secs, deadline).await;
                continue;
            }
        }
        let text = format!(
            "Patchbay dropped your queued message {} to session '{}' ({}): {}. It was never delivered.",
            m.message_id, target_title, target_id, reason
        );
        // from_node is THIS node (the queue's host runs the notice); the target may be remote.
        // By now the session may be archived, deleted or moved: its senders are told all the same.
        let sent = send_by(deadline, send_agent_message_as(state, state.mesh.node_id(), target_id, session, &text, Some(&target_title))).await;
        mark_notice_sent(&state.turn_notices, &sent);
        note_notice_failure(state, session, target_id, sent);
    }
}

/// A notice to a sender that could not be delivered leaves a trace (pb-20261117-22): a warning and a
/// `msg_notice_failed` line in the delivery log, with the two session ids and a fixed `kind`
/// (`plan_limit` is the recipient's usage-limit stop). Never the error's text or a message body.
fn note_notice_failure(state: &AppState, sender_session: &str, target_id: &str, sent: anyhow::Result<serde_json::Value>) {
    let Err(e) = sent else { return };
    let kind = agent_messaging::notice_failure_kind(&e);
    tracing::warn!(sender = sender_session, target = target_id, kind, "a notice to a sender was not delivered");
    if let Some(bridge) = state.agent_message_bridge.get() {
        bridge.log_notice_failed(sender_session, target_id, kind);
    }
}

/// A turn cancelled with a card open ends with no failure, so its senders would hear nothing: give
/// it the reason the cancel left (`usage_limit_stop`, `send_now`; a user Stop and a shutdown leave
/// none for senders) as the failure kind, and the one notice goes out on the existing channel
/// (pb-20261121-01). A turn that ended any other way drops a note left for it, except that a quit
/// (`aborted`) keeps the note for the restarted agent's first prompt. Returns whether the turn now
/// has a failure to tell.
fn cancel_reason_as_failure(state: &AppState, ended: &mut turn_failure::TurnEnded) -> bool {
    if ended.outcome == "aborted" {
        // The agent is gone (a stop or quit; not a failure, so nobody is told), but the note for the
        // restarted agent's first prompt must outlive its exit.
        state.code.cancel_notes.clear_senders(&ended.session_id);
    } else if ended.outcome != "cancelled" {
        state.code.cancel_notes.clear(&ended.session_id);
    } else if ended.failure.is_none()
        && let Some(note) = state.code.cancel_notes.take_for_senders(&ended.session_id)
    {
        ended.failure = Some(turn_failure::Failure { kind: note.kind.to_owned(), resets_at: note.resets_at });
    }
    ended.failure.is_some()
}

/// One more notice kind on the same channel as the drop notice (pb-20261107-30): the recipient's
/// turn ended in a failure (a quota, a login, a crash) without an answer, so every origin sender of
/// a message in that turn is told once, in one notice for all of its own (`NoticeGroups`), with
/// structured fields and no error text. The detector is
/// the turn lifecycle (`turn_failure`); this only maps the turn to its senders. A notice never
/// bounces another (loop guard), and a message whose turn ended on a limit without a tool call is held
/// until the reset (`usage_reset::hold_again`).
async fn notify_turn_failure(state: &AppState, ended: turn_failure::TurnEnded) {
    let Some(failure) = ended.failure.clone() else { return };
    let target_id = ended.session_id.as_str();
    let title = state.db.get_code_session(target_id).ok().flatten().map(|c| c.title).unwrap_or_else(|| target_id.to_owned());
    let mut senders: Vec<(String, turn_failure::NoticeGroups)> = Vec::new();
    for m in ended.messages {
        let Some(sender) = m.origin.strip_prefix("agent:") else { continue };
        let Some((_, sender_session)) = sender.split_once(':') else { continue };
        // First, whatever is said about it below: a notice is held again too, and so is a message whose
        // sender has had enough notices.
        let held_until = usage_reset::hold_again(state, target_id, &m, &failure, ended.tool_calls);
        // Patchbay won't deliver it again, so the sender may: before it hears of it, and also when it is told nothing.
        if held_until.is_none() {
            agent_messaging::forget_delivery(&m.id);
        }
        // A notice that lands in a turn that then fails bounces nothing back: recognised by the
        // id it was sent under (its text reaches the agent wrapped, so the text alone can miss
        // it) and by its text for one that arrived unwrapped.
        if sender_session.is_empty()
            || sender_session == target_id
            || state.turn_notices.was_notice(&m.id)
            || turn_failure::is_notice_text(&m.text)
        {
            continue;
        }
        // Once that it waits for a reset, however often it is held again, and once that it doesn't.
        let first = if held_until.is_some() { state.turn_notices.first_notice(&format!("{}:held", m.id)) } else { state.turn_notices.first_notice(&m.id) };
        if !first {
            continue;
        }
        let at = senders.iter().position(|(s, _)| s == sender_session).unwrap_or_else(|| {
            senders.push((sender_session.to_owned(), Default::default()));
            senders.len() - 1
        });
        let groups = &mut senders[at].1;
        if held_until.is_some() {
            groups.held.push(m.id);
            groups.rewake_at = groups.rewake_at.max(held_until);
        } else if m.acted {
            groups.read.push(m.id);
        } else {
            groups.not_started.push(m.id);
        }
    }
    for (sender_session, groups) in &senders {
        // The backstop that needs neither the text nor the id: a few notices per pair per window.
        match state.turn_notices.admit_notice(target_id, sender_session, now_secs()) {
            turn_failure::Admit::Send => {}
            turn_failure::Admit::Silent => continue,
            turn_failure::Admit::Suppress { remaining_secs } => {
                send_suppression_line(state, target_id, &title, sender_session, remaining_secs, None).await;
                continue;
            }
        }
        let reset = failure.resets_at.map(turn_failure::reset_seconds).or(groups.rewake_at);
        let reset = reset.and_then(|at| turn_failure::reset_text(at, now_secs()));
        let notice = turn_failure::notice_json(groups, target_id, &title, &failure, reset.as_deref());
        let text = format!("{} {notice}", turn_failure::NOTICE_TAG);
        let sent = send_agent_message(state, state.mesh.node_id(), target_id, sender_session, &text).await;
        // Marked only once send returns: a local turn that fails before then has no id to guard
        // on, and the text guard is what covers that window.
        mark_notice_sent(&state.turn_notices, &sent);
        note_notice_failure(state, sender_session, target_id, sent);
    }
}

/// The one line a sender gets when notices from `target_id` to it pass the cap (turn-failure and
/// drop notices share one budget per pair).
async fn send_suppression_line(
    state: &AppState,
    target_id: &str,
    title: &str,
    sender_session: &str,
    remaining_secs: u64,
    deadline: Option<std::time::Instant>,
) {
    let notice = turn_failure::suppressed_json(target_id, title, remaining_secs);
    let text = format!("{} {notice}", turn_failure::NOTICE_TAG);
    let sent = send_by(deadline, send_agent_message(state, state.mesh.node_id(), target_id, sender_session, &text)).await;
    mark_notice_sent(&state.turn_notices, &sent);
    note_notice_failure(state, sender_session, target_id, sent);
}

/// Remember the prompt id a notice went out under, so the loop guard recognises the message it
/// later starts. A duplicate collapsed onto an earlier delivery reports THAT id, which is not a
/// notice of ours and must stay bouncable.
fn mark_notice_sent(book: &turn_failure::NoticeBook, sent: &anyhow::Result<serde_json::Value>) {
    if let Ok(v) = sent
        && v["delivery"] != "duplicate"
        && let Some(id) = v["messageId"].as_str()
    {
        book.mark_notice(id);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Stop a locally-hosted session's agent and tell the senders of its queued peer messages
/// (pb-20261107-30): taken out first, told after, so a slow sender can't hold up the stop. For a
/// session hosted elsewhere the queue lives there: its own stop path (`code.stop`) notices instead.
async fn stop_with_notices(state: &AppState, id: &str, reason: &str, deadline: Option<std::time::Instant>) {
    let dropped = take_queued(state, id, reason).await;
    stop_now(state, id);
    tell_senders_of_dropped_by(state, id, dropped, reason, deadline).await;
}

fn stop_now(state: &AppState, id: &str) {
    state.code.stop(id);
    state.session_status.notify_changed();
    // U1: do NOT clear persisted launched_as_worker here — stop only queues Shutdown; a request
    // from the still-alive worker must stay under the floor. Cleared at the next spawn only.
}

async fn code_unqueue(state: &AppState, id: String, prompt_id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.unqueue", serde_json::json!({ "id": id, "promptId": prompt_id })).await?;
        return Ok(());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.code.send(&id, AgentCmd::Unqueue { prompt_id: prompt_id.clone(), reply: Some(tx) })?;
    let removed_peer = rx.await.unwrap_or(false);
    if removed_peer {
        // A user removal counts as a drop: the sender gets "removed by the user", never silence.
        removed_by_user(state, &id, &prompt_id).await;
    }
    Ok(())
}

/// After the user took peer message `prompt_id` out of the queue. If it was a held one, its row ends here:
/// it is no longer in the queue that is drained next, and a row left on its way is delivered after a restart.
async fn removed_by_user(state: &AppState, id: &str, prompt_id: &str) {
    const REASON: &str = "removed by the user";
    match held::on_its_way(&state.db, prompt_id, id) {
        Ok(Some(m)) => {
            let origin = format!("agent:{}:{}", m.source_node, m.source);
            let removed = code::acp::QueuedAgentMessage { message_id: m.id, preview: m.body, origin };
            tell_senders_of_dropped(state, id, vec![removed], REASON).await;
        }
        Ok(None) => {}
        Err(e) => tracing::error!("held message {prompt_id} could not be read: {e:#}"),
    }
    notice_dropped_queued(state, id, REASON, None).await;
}

/// Whether a `code.attach` answer shows a running agent on a host that can cancel a turn to send
/// a prompt next. Hosts from before force send leave `extensions.forceSend` out.
fn attach_has_force_send(attach: &serde_json::Value) -> bool {
    attach["running"] == true
        && attach["events"].as_array().is_some_and(|evs| {
            evs.iter().any(|e| e["type"] == "sessionReady" && e["extensions"]["forceSend"] == true)
        })
}

/// Refuse a forced send to a remote host that would queue it instead (`code.prompt`) or not know
/// the method (`code.send_now`).
async fn ensure_remote_force_send(state: &AppState, host: &str, id: &str) -> anyhow::Result<()> {
    let attach = state.mesh.rpc(host, "code.attach", serde_json::json!({ "id": id })).await?;
    if attach["running"] != true {
        anyhow::bail!("the agent isn't running on {}", state.mesh.member_name(host));
    }
    if !attach_has_force_send(&attach) {
        anyhow::bail!(
            "{} runs an older Patchbay that can't stop the turn to send this now. Update it, or send the message normally to queue it.",
            state.mesh.member_name(host)
        );
    }
    Ok(())
}

/// Send a queued prompt now: the running turn is cancelled and the prompt goes next. A message
/// steered into the running turn comes out of it; one that is not waiting any more is an error
/// the UI shows, so the button never does nothing.
async fn code_send_now(state: &AppState, id: String, prompt_id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        ensure_remote_force_send(state, &host, &id).await?;
        state.mesh.rpc(&host, "code.send_now", serde_json::json!({ "id": id, "promptId": prompt_id })).await?;
        return Ok(());
    }
    state.code.send_now(&id, &prompt_id).await?;
    Ok(())
}

async fn code_prompt(
    state: &AppState,
    id: String,
    text: String,
    attachment_ids: Vec<String>,
    mentions: Option<Vec<String>>,
    prompt_id: Option<String>,
    force: Option<bool>,
) -> CmdResult<()> {
    let mentions = mentions.unwrap_or_default();
    // Cancels the running turn and sends this next (Ctrl+Enter mid-turn).
    let force = force.unwrap_or(false);
    if let Some(host) = remote_host(state, &id)? {
        if force {
            ensure_remote_force_send(state, &host, &id).await?;
        }
        let params = serde_json::json!({
            "id": id, "text": text, "attachmentIds": attachment_ids, "mentions": mentions, "promptId": prompt_id,
            "force": force,
        });
        state.mesh.rpc(&host, "code.prompt", params).await?;
        return Ok(());
    }
    let me = state.mesh.node_id().to_owned();
    code_prompt_local(state, id, text, attachment_ids, mentions, me, prompt_id, force).await?;
    Ok(())
}

async fn code_cancel(state: &AppState, id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.cancel", serde_json::json!({ "id": id })).await?;
        return Ok(());
    }
    Ok(state.code.send(&id, AgentCmd::Cancel)?)
}

/// Stop one running tool call; the turn goes on.
async fn code_cancel_tool(state: &AppState, id: String, tool_call_id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.cancel_tool", serde_json::json!({ "id": id, "toolCallId": tool_call_id })).await?;
        return Ok(());
    }
    Ok(state.code.send(&id, AgentCmd::CancelTool { tool_call_id })?)
}

/// Stop one background shell.
async fn code_kill_shell(state: &AppState, id: String, shell_id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.kill_shell", serde_json::json!({ "id": id, "shellId": shell_id })).await?;
        return Ok(());
    }
    Ok(state.code.send(&id, AgentCmd::KillShell { shell_id })?)
}

async fn code_set_model_local(state: &AppState, id: &str, model_id: String) -> anyhow::Result<()> {
    switch_model_local(state, id, model_id, None).await.map(|_| ())
}

/// `from`: switch only a session that is still on one of these models, else leave it alone and answer `false`.
async fn switch_model_local(state: &AppState, id: &str, model_id: String, from: Option<&[&str]>) -> anyhow::Result<bool> {
    // One switch at a time: a switch the agent has not answered yet is not in the row.
    let _switching = state.code.switch_lock(id).await;
    let session = state.db.get_code_session(id)?;
    if from.is_some_and(|from| !runs_on_one_of(session.as_ref(), from)) {
        return Ok(false);
    }
    ensure_local_host(state, id)?;
    let to_chatgpt = code::grok_config::model_ref_from_key(&model_id).is_some_and(|r| chatgpt_fence::model_is_chatgpt(&state.db, r));
    // Under the prompt admission lock: no prompt is half-admitted while the busy check and the switch run.
    let _admitted = if to_chatgpt { Some(chatgpt_fence::try_admission(id).map_err(|e| anyhow::anyhow!(e))?) } else { None };
    if let Some(why) = code::grok_config::model_ref_from_key(&model_id)
        .and_then(|r| chatgpt_fence::refuse_switch(&state.db, &state.data_dir, id, r, state.code.is_busy(id)))
    {
        anyhow::bail!(why);
    }
    let patchbay_models = session
        .as_ref()
        .and_then(|s| code::agents::AgentKind::parse(&s.agent))
        .is_some_and(|k| k.uses_patchbay_models());
    // A session whose model is gone (its provider was removed) never launches, so there is no agent to ask:
    // the catalog model is saved and the next launch uses it.
    if patchbay_models {
        let saved = state.code.while_stopped(id, || {
            let r = code::grok_config::model_ref_from_key(&model_id).filter(|r| state.db.get_model(r).ok().flatten().is_some());
            let r = r.ok_or_else(|| anyhow::anyhow!("unknown model {model_id}"))?;
            state.db.update_code_session(id, None, None, Some(r))?;
            chatgpt_fence::record_switch(&state.db, id, r)
        });
        if let Some(saved) = saved {
            if saved.is_ok() {
                announce_limits(state);
            }
            return saved.map(|()| true);
        }
    }
    // `exclusive`: the agent's own loop refuses it while a turn runs or anything is queued or steered.
    state.code.set_model(id, model_id.clone(), to_chatgpt).await?;
    if patchbay_models {
        if let Some(r) = code::grok_config::model_ref_from_key(&model_id) {
            state.db.update_code_session(id, None, None, Some(r))?;
            chatgpt_fence::record_switch(&state.db, id, r)?;
        }
    } else {
        // Remembered so the next agent process for this session reselects it.
        state.db.set_code_session_agent_model(id, &model_id)?;
    }
    announce_limits(state);
    Ok(true)
}

async fn code_set_model(state: &AppState, id: String, model_id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.set_model", serde_json::json!({ "id": id, "modelId": model_id })).await?;
        return Ok(());
    }
    Ok(code_set_model_local(state, &id, model_id).await?)
}

async fn code_set_config_option(
    state: &AppState,
    id: String,
    config_id: String,
    value: String,
) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        let params = serde_json::json!({ "id": id, "configId": config_id, "value": value });
        state.mesh.rpc(&host, "code.set_config_option", params).await?;
        return Ok(());
    }
    Ok(state.code.set_config_option(&id, config_id, value).await?)
}

/// Sign the session's agent in with a method from its `authRequired` event. A browser sign-in
/// opens on the computer that runs the agent.
async fn code_authenticate(
    state: &AppState,
    id: String,
    method_id: String,
    api_key: Option<String>,
) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        let params = serde_json::json!({ "id": id, "methodId": method_id, "apiKey": api_key });
        state.mesh.rpc_long(&host, "code.authenticate", params).await?;
        return Ok(());
    }
    Ok(state.code.authenticate(&id, method_id, api_key).await?)
}

/// Switch a session that hasn't started yet to another agent. The agent here stops; whoever asked
/// starts the new one, as when opening the session.
async fn code_set_agent_local(state: &AppState, id: &str, agent: &str, model_ref: Option<&str>) -> anyhow::Result<()> {
    ensure_local_host(state, id)?;
    let kind = code::agents::AgentKind::parse(agent).ok_or_else(|| anyhow::anyhow!("unknown coding agent {agent}"))?;
    let session = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("code session not found"))?;
    teams::validate_worker_agent_change(&state.data_dir, id, agent, model_ref)?;
    let _admitted = if model_ref.is_some_and(|r| chatgpt_fence::model_is_chatgpt(&state.db, r)) {
        Some(chatgpt_fence::try_admission(id).map_err(|e| anyhow::anyhow!(e))?)
    } else {
        None
    };
    if let Some(why) = model_ref.and_then(|r| chatgpt_fence::refuse_switch(&state.db, &state.data_dir, id, r, state.code.is_busy(id))) {
        anyhow::bail!(why);
    }
    if session.agent == agent {
        return Ok(());
    }
    if state.code.is_busy(id) {
        anyhow::bail!("the agent is working; wait for it to finish, or stop it, before switching agents");
    }
    // The transcript is the UI's (JSON entries); any user turn means the old agent has the history.
    let transcript = state.db.code_transcript(id)?;
    if transcript.as_deref().is_some_and(|t| t.contains(r#""kind":"user""#)) {
        // The new agent can't load the old one's session. Its first prompt carries the
        // conversation so far, and the transcript keeps the old turns as earlier history.
        let from = code::agents::AgentKind::parse(&session.agent).map_or(session.agent.as_str(), |k| k.label());
        let divider = format!("Switched from {from} to {}. It got the conversation so far as context.", kind.label());
        let folded = handoff::fold_for_switch(transcript.as_deref(), &divider);
        state.db.set_setting(&format!("mesh.handoff.{id}"), &handoff::switch_prompt(Some(&folded), from))?;
        state.db.set_code_transcript(id, &folded)?;
    }
    stop_with_notices(state, id, "the session switched coding agent", None).await;
    state.db.set_code_session_agent(id, agent)?;
    // Grok runs on Patchbay's models: a session made for another agent may have none yet.
    if session.model_ref.is_none()
        && let Some(m) = model_ref
    {
        state.db.update_code_session(id, None, None, Some(m))?;
        chatgpt_fence::record_switch(&state.db, id, m)?;
    }
    announce_limits(state);
    Ok(())
}

async fn code_set_agent(state: &AppState, id: String, agent: String, model_ref: Option<String>) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        let p = serde_json::json!({ "id": id, "agent": agent, "modelRef": model_ref });
        state.mesh.rpc(&host, "code.set_agent", p).await?;
        return Ok(());
    }
    Ok(code_set_agent_local(state, &id, &agent, model_ref.as_deref()).await?)
}

async fn code_set_mode(state: &AppState, id: String, mode_id: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state.mesh.rpc(&host, "code.set_mode", serde_json::json!({ "id": id, "modeId": mode_id })).await?;
        return Ok(());
    }
    check_mode_request(state, &id, &mode_id)?;
    state.code.set_mode(&id, mode_id).await?;
    Ok(())
}

/// Refuse, loudly, a request to set an agent mode that a caller may not pick: one of the agent's
/// own approval modes (they replace Patchbay's approval control and nothing would put them back),
/// or for Codex any mode but the one the session's approval mode implies. Patchbay's own code
/// moves the mode through `CodeManager::set_mode`, which this does not guard. The two callers of
/// this are the local command and the mesh `code.set_mode` (which phones reach through the
/// gateway); `code.set_config_option` is checked in the agent's command loop, where the mode
/// option's id is known.
fn check_mode_request(state: &AppState, id: &str, mode_id: &str) -> anyhow::Result<()> {
    let Some(session) = state.db.get_code_session(id)? else { return Ok(()) };
    let Some(kind) = code::agents::AgentKind::parse(&session.agent) else { return Ok(()) };
    let setup = code::agents::ApprovalSetup::for_session(
        kind,
        &session.permission_mode,
        crate::teams::is_active_dispatched_worker(state, id),
        Some(std::path::Path::new(&session.cwd)),
    );
    if let Some(why) = setup.refuse_mode(mode_id, setup.select_mode.as_deref().unwrap_or_default()) {
        tracing::warn!("refused setting {mode_id} on session {id} ({}): {why}", kind.id());
        anyhow::bail!("{why}");
    }
    Ok(())
}

/// Patchbay's Ask / Auto / Always-approve policy for this session's ACP permission prompts.
async fn code_set_permission_mode(state: &AppState, id: String, mode: String) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        state
            .mesh
            .rpc(&host, "code.set_permission_mode", serde_json::json!({ "id": id, "mode": mode }))
            .await?;
        return Ok(());
    }
    Ok(set_permission_mode_local(state, &id, &mode).await?)
}

/// Save a session's approval mode and bring what runs in line with it: the session's own agent
/// (`follow_own_mode`) and the sessions it created (`restrain_created`).
///
/// The new mode is saved FIRST, and only then are agents looked for and told. Whatever reads the
/// saved mode meanwhile (`keep_mode`, an agent that starts) sees the target, and an agent that
/// started too early to see it is in the map by the time it is looked for (`CodeManager::register`).
/// Every save, a restore included, is followed by a command that applies the mode saved when it is
/// carried out, so overlapping changes end with the last one saved, applied; an agent that refuses
/// that, or doesn't answer, is stopped.
async fn set_permission_mode_local(state: &AppState, id: &str, mode: &str) -> anyhow::Result<()> {
    if scheduler::is_unattended(&state.db, id) {
        anyhow::bail!("this session is running a scheduled task; change its mode after the run ends");
    }
    // G1: always-approve is refused for every worker-seat member (running or not). A session
    // that is already always-approve when it would become a worker is refused at attach/dispatch
    // (membership refused — not downgraded).
    // U1: refuse Always for a running worker-launched process even if teams.db is gone, and for
    // DB/daemon-memory worker membership (attach without relaunch).
    if mode == "always-approve" && worker_process_or_seat(state, id) {
        anyhow::bail!(
            "workers can't use always-approve; set the seat or the session to default or auto"
        );
    }
    // A task of its own: a caller that goes away must not leave the change half done.
    let (state, id, mode) = (state.clone(), id.to_owned(), mode.to_owned());
    tokio::spawn(async move {
        let mut change = state.db.set_code_session_permission_mode(&id, &mode)?;
        let created = std::mem::take(&mut change.check);
        // Side by side: this session's own agent, slow or refusing, holds none of the others up.
        let (own, created) = tokio::join!(follow_own_mode(&state, &id, &change), restrain_created(&state, &id, created, CREATED_MODE_BOUND));
        both(own, created)
    })
    .await?
}

/// Whether always-approve is refused for the session (see `set_permission_mode_local`).
fn worker_process_or_seat(state: &AppState, id: &str) -> bool {
    state.code.process_launched_as_worker(id) || crate::teams::is_worker_seat_member(&state.data_dir, id)
}

/// Both outcomes: one error must not hide the other.
fn both(a: anyhow::Result<()>, b: anyhow::Result<()>) -> anyhow::Result<()> {
    match (a, b) {
        (Err(a), Err(b)) => Err(anyhow::anyhow!("{a:#}; {b:#}")),
        (a, b) => a.and(b),
    }
}

/// How long a running session has to take the mode its creator was lowered to.
const CREATED_MODE_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

/// The same for the session whose mode was changed: longer, since it may still be starting.
const OWN_MODE_BOUND: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 3 } else { 30 });

/// Bring the session's own agent in line with the mode `change` saved. A Codex that refuses keeps
/// running in the mode it had, which is put back unless something else wrote the mode meanwhile. Only
/// the agent's own refusal does that (`ChangeError::Refused`): after any other error the saved mode
/// stands. One that doesn't answer is stopped. Any other agent is treated as a created session's is.
async fn follow_own_mode(state: &AppState, id: &str, change: &db::ModeChange) -> anyhow::Result<()> {
    let settle = |ids: Vec<String>| restrain_created(state, id, ids, CREATED_MODE_BOUND);
    let codex = state.db.get_code_session(id)?.is_some_and(|s| s.agent == code::agents::AgentKind::Codex.id());
    if !codex || !state.code.is_running(id) {
        return settle(vec![id.to_owned()]).await;
    }
    let refused = match tokio::time::timeout(OWN_MODE_BOUND, move_codex_mode(state, id)).await {
        Ok(Ok(loose_turn)) => {
            if loose_turn {
                notice_running_turn(state, id, id);
            }
            return Ok(());
        }
        Ok(Err(e)) if state.code.is_running(id) && matches!(e.downcast_ref(), Some(code::acp::ChangeError::Refused(_))) => e,
        // It ended, and its next start reads the saved mode; or it is asked once more, else stopped.
        Ok(Err(_)) => return settle(vec![id.to_owned()]).await,
        // Whether it took the mode can't be known, so neither mode can be claimed for it.
        Err(_) => {
            let why = format!("the agent did not answer within {} s", OWN_MODE_BOUND.as_secs());
            if !stop_unrestrained(state, id, &why).await {
                anyhow::bail!("the mode was saved, but {why} and could not be stopped; restart Patchbay to end it");
            }
            anyhow::bail!("the mode was saved, but {why}, so Patchbay stopped it; send a message to start it again in the new mode");
        }
    };
    let restored = if change.previous == "always-approve" && worker_process_or_seat(state, id) {
        Ok(None)
    } else {
        state.db.restore_code_session_permission_mode(id, change)
    };
    let mut check = vec![id.to_owned()];
    match restored {
        Ok(restored) => check.extend(restored.into_iter().flat_map(|r| r.check)),
        Err(e) => tracing::warn!("could not put the approval mode of {id} back to {}: {e:#}", change.previous),
    }
    // Normally the mode it is in already; not when another change overlapped or the restore was capped.
    both(Err(refused), settle(check).await)
}

/// Bring the agents of `ids` that run, or aren't known to have ended, in line with their saved
/// modes after `root`'s was changed: all at once, each within `bound`, and stop one that can't be.
/// Tasks of their own, so one session never holds up another.
async fn restrain_created(state: &AppState, root: &str, ids: Vec<String>, bound: std::time::Duration) -> anyhow::Result<()> {
    let tasks: Vec<_> = ids
        .into_iter()
        .filter(|id| state.code.may_be_running(id))
        .map(|id| {
            let (state, root) = (state.clone(), root.to_owned());
            (id.clone(), tokio::spawn(async move { restrain_one(&state, &root, &id, bound).await }))
        })
        .collect();
    let mut alive = Vec::new();
    for (id, task) in tasks {
        if !task.await.unwrap_or(false) {
            alive.push(id);
        }
    }
    if !alive.is_empty() {
        anyhow::bail!("the mode was saved, but these sessions could not be moved to it or stopped: {}; restart Patchbay to end them", alive.join(", "));
    }
    Ok(())
}

const STOP_BOUND: std::time::Duration = std::time::Duration::from_millis(code::acp::AGENT_MANAGER_STOP_MS);

/// One session of `restrain_created`. `false`: it neither took the mode nor is known to have stopped.
async fn restrain_one(state: &AppState, root: &str, id: &str, bound: std::time::Duration) -> bool {
    let moved = async {
        if !state.code.is_running(id) {
            return Ok(());
        }
        let s = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
        if s.agent == code::agents::AgentKind::Codex.id() {
            let loose_turn = tokio::time::timeout(bound, move_codex_mode(state, id))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within {} s", bound.as_secs())))?;
            if loose_turn {
                notice_running_turn(state, root, id);
            }
        } else if state.code.launched_with_allows(id) && s.permission_mode != "always-approve" {
            anyhow::bail!("this agent takes its approval mode only when it starts");
        }
        // Every other agent asks, and each request is judged by the saved mode at that moment.
        Ok(())
    };
    let moved: anyhow::Result<()> = moved.await;
    if !state.code.is_running(id) {
        // Ending already: only make sure that it does.
        let (code, sid) = (state.code.clone(), id.to_owned());
        return tokio::task::spawn_blocking(move || code.wait_ended(&sid, STOP_BOUND)).await.unwrap_or(false);
    }
    match moved {
        Ok(()) => true,
        Err(e) => stop_unrestrained(state, id, &format!("{e:#}")).await,
    }
}

/// Stop a session whose agent didn't follow its approval mode, and say so in it. `false`: it could
/// not be confirmed stopped.
async fn stop_unrestrained(state: &AppState, id: &str, why: &str) -> bool {
    tracing::warn!("stopping session {id}, which did not take its approval mode: {why}");
    // Senders of messages it holds are told, if its loop still answers.
    let held = tokio::time::timeout(std::time::Duration::from_secs(1), state.code.drain_queued_agent_messages(id)).await;
    stop_now(state, id);
    let undelivered = if let Ok(Ok(held)) = held {
        let (state, id) = (state.clone(), id.to_owned());
        tokio::spawn(async move { tell_senders_of_dropped(&state, &id, held, "the session was stopped").await });
        ""
    } else {
        " Any messages waiting in it were not delivered."
    };
    let (code, sid) = (state.code.clone(), id.to_owned());
    let stopped = tokio::task::spawn_blocking(move || code.stop_and_wait(&sid, STOP_BOUND)).await.unwrap_or(false);
    if !stopped {
        tracing::error!("session {id} could not be confirmed stopped");
        return false;
    }
    // A stopped agent's own events are dropped, so the windows hear it from here.
    emit_notice(state, id, format!("Patchbay stopped this session: its approval mode was changed and the agent did not take the change ({why}).{undelivered} Send a message to start it again in its current mode."));
    let event = code::acp::CodeEvent::Status { state: "exited".into(), message: None };
    on_code_event(state, code::acp::Envelope { code_session_id: id.to_owned(), event });
    true
}

fn emit_notice(state: &AppState, id: &str, message: String) {
    on_code_event(state, code::acp::Envelope { code_session_id: id.to_owned(), event: code::acp::CodeEvent::Notice { message } });
}

/// Say, in the session and in the one whose mode was changed, that a turn still runs in the mode it
/// began with. It is not cancelled: that is the user's to decide.
fn notice_running_turn(state: &AppState, root: &str, id: &str) {
    emit_notice(state, id, "The approval mode is stricter now, but the running turn finishes under the previous one. Stop ends it now.".into());
    if root != id {
        let title = state.db.get_code_session(id).ok().flatten().map(|s| s.title).unwrap_or_default();
        emit_notice(state, root, format!("A session this one created (\"{title}\") follows the stricter approval mode from its next turn; its running turn finishes under the previous one. Stop in that session ends it now."));
    }
}

/// Have a running Codex session take the sandbox its saved mode implies, then refresh its header
/// text. `true`: a running turn keeps the looser one it began with.
async fn move_codex_mode(state: &AppState, id: &str) -> anyhow::Result<bool> {
    let now = || -> anyhow::Result<_> {
        let s = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
        Ok((s.permission_mode, s.cwd, crate::teams::is_active_dispatched_worker(state, id)))
    };
    let (mode, cwd, worker) = now()?;
    let mode_id = code::agents::codex_mode_for(Some(&mode), worker, Some(std::path::Path::new(&cwd)));
    let loose_turn = state.code.set_mode(id, mode_id.to_owned()).await?;
    let (mode, cwd, worker) = now()?;
    let gaps = code::agents::codex_gaps_for(Some(&mode), worker, Some(std::path::Path::new(&cwd)));
    on_code_event(state, code::acp::Envelope { code_session_id: id.to_owned(), event: code::acp::CodeEvent::ApprovalGaps { gaps } });
    Ok(loose_turn)
}

async fn code_rewind(
    state: &AppState,
    id: String,
    ordinal: usize,
    preview: String,
    revert_files: bool,
) -> CmdResult<()> {
    if let Some(host) = remote_host(state, &id)? {
        let params = serde_json::json!({ "id": id, "ordinal": ordinal, "preview": preview, "revertFiles": revert_files });
        state.mesh.rpc(&host, "code.rewind", params).await?;
        return Ok(());
    }
    Ok(state.code.rewind(&id, ordinal, preview, revert_files).await?)
}

/// Fork a Code session into a new one on the same computer, agent, model and folder: the
/// conversation up to (not including) the user prompt at transcript position `ordinal`, or all of
/// it. The new session loads the copy when it starts. See docs/design/session-fork.md.
async fn code_fork(state: &AppState, id: String, ordinal: Option<usize>, preview: String) -> CmdResult<CodeSession> {
    if let Some(host) = remote_host(state, &id)? {
        let params = serde_json::json!({ "id": id, "ordinal": ordinal, "preview": preview });
        let made = state.mesh.rpc(&host, "code.fork", params).await?;
        let new_id = made["id"].as_str().ok_or_else(|| CmdError("the host returned no session".into()))?;
        return wait_for_session_row(state, new_id, &host).await;
    }
    Ok(code_fork_local(state, &id, ordinal, preview, false).await?)
}

/// Data dirs whose forks a test answers itself (no agent runs in tests to copy a conversation). Keyed by the state's
/// own data dir, never process-wide: tests run in parallel threads in one process.
#[cfg(test)]
static FAKE_FORK_DIRS: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// While held, a fork in the state whose data dir is `data_dir` succeeds with a stand-in agent session id.
#[cfg(test)]
#[must_use = "the stand-in ends when this is dropped"]
pub(crate) struct FakeFork(std::path::PathBuf);

#[cfg(test)]
pub(crate) fn fake_fork_in(data_dir: &std::path::Path) -> FakeFork {
    FAKE_FORK_DIRS.lock().unwrap_or_else(|e| e.into_inner()).push(data_dir.to_path_buf());
    FakeFork(data_dir.to_path_buf())
}

#[cfg(test)]
impl Drop for FakeFork {
    fn drop(&mut self) {
        let mut dirs = FAKE_FORK_DIRS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = dirs.iter().position(|d| *d == self.0) {
            dirs.remove(i);
        }
    }
}

/// Data dirs whose next `code.start` (or prompt delivery) waits for a test between the host's check and the act (tests):
/// `(point, data dir, reached, release)`.
#[cfg(test)]
type Hold = (&'static str, std::path::PathBuf, std::sync::Arc<tokio::sync::Notify>, std::sync::Arc<tokio::sync::Notify>);
#[cfg(test)]
static HOLDS: std::sync::Mutex<Vec<Hold>> = std::sync::Mutex::new(Vec::new());

/// Hold the next start (`"start"`) or prompt delivery (`"prompt"`) in `data_dir`'s state; returns `(reached, release)`.
#[cfg(test)]
pub(crate) fn hold_next_in(point: &'static str, data_dir: &std::path::Path) -> (std::sync::Arc<tokio::sync::Notify>, std::sync::Arc<tokio::sync::Notify>) {
    let pair = (std::sync::Arc::new(tokio::sync::Notify::new()), std::sync::Arc::new(tokio::sync::Notify::new()));
    HOLDS.lock().unwrap_or_else(|e| e.into_inner()).push((point, data_dir.to_path_buf(), pair.0.clone(), pair.1.clone()));
    pair
}

#[cfg(test)]
async fn hold_point(state: &AppState, point: &'static str) {
    let hold = {
        let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        holds.iter().position(|h| h.0 == point && h.1 == state.data_dir).map(|i| holds.remove(i))
    };
    if let Some((_, _, reached, release)) = hold {
        reached.notify_one();
        release.notified().await;
    }
}

async fn fork_agent_session(state: &AppState, id: &str, ordinal: Option<usize>, preview: String) -> anyhow::Result<String> {
    #[cfg(test)]
    if FAKE_FORK_DIRS.lock().unwrap_or_else(|e| e.into_inner()).contains(&state.data_dir) {
        return Ok("fake-forked-agent-session".to_owned());
    }
    state.code.fork(id, ordinal, preview).await
}

/// `limited`: the fork is for a phone limited to a scope. The agent it may fork is judged on the very row the new
/// session is created from (one snapshot), so an agent switched meanwhile can't be forked into.
async fn code_fork_local(state: &AppState, id: &str, ordinal: Option<usize>, preview: String, limited: bool) -> anyhow::Result<CodeSession> {
    ensure_local_host(state, id)?;
    let src = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("no session {id}"))?;
    if limited {
        gateway::limited_agent_allowed(&state.db, Some(&src.agent))?;
    }
    let agent_session = fork_agent_session(state, id, ordinal, preview).await?;
    let s = state.db.create_code_session(&src.cwd, src.model_ref.as_deref(), &src.agent, &src.permission_mode)?;
    state.db.update_code_session(&s.id, Some(&agent_session), None, None)?;
    if let Some(m) = &src.agent_model {
        state.db.set_code_session_agent_model(&s.id, m)?;
    }
    state.db.set_code_session_title(&s.id, &format!("{} (fork)", src.title), true)?;
    // The role is a label (roles.rs): the copied conversation already holds its text, so the fork keeps the label too.
    if let Some(role_id) = src.role_id.as_deref() {
        state.db.set_code_session_role(&s.id, Some(role_id))?;
    }
    state.session_status.notify_changed();
    Ok(state.db.get_code_session(&s.id)?.unwrap_or(s))
}

async fn code_usage(state: &AppState, id: String) -> CmdResult<usage::UsageView> {
    Ok(state.db.code_usage(&id)?.view())
}

/// Answer a permission request; `id` (the session) routes it to the node running the agent and must
/// own the request. It is required: leaving it out would skip the binding the mesh answer has
/// (pb-20261202-19), so the window and a browser both name their session.
async fn code_permission_respond(
    state: &AppState,
    request_id: String,
    option_id: Option<String>,
    id: Option<String>,
) -> CmdResult<()> {
    let id = id.ok_or_else(|| CmdError("an answer must name its session".into()))?;
    let sid = id.as_str();
    if state.code.is_local_human_confirmation(&request_id) && remote_host(state, sid)?.is_some() {
        return Err(CmdError(
            "this confirmation must be answered on its local host".into(),
        ));
    }
    if let Some(host) = remote_host(state, sid)? {
        // The host checks the session owns the request.
        let params = serde_json::json!({ "id": sid, "requestId": request_id, "optionId": option_id });
        state.mesh.rpc(&host, "code.permission", params).await?;
        return Ok(());
    }
    state.code.respond_permission(&request_id, option_id, sid, code::Answerer::Local)?;
    Ok(())
}

/// Answer a question card. The card stays up until this arrives. `id` (the session) is required and
/// must own the card, as for `code_permission_respond`.
async fn code_question_respond(
    state: &AppState,
    request_id: String,
    answers: serde_json::Value,
    id: Option<String>,
) -> CmdResult<()> {
    let id = id.ok_or_else(|| CmdError("an answer must name its session".into()))?;
    if let Some(host) = remote_host(state, &id)? {
        // The host checks the session owns the card.
        let params = serde_json::json!({ "id": id, "requestId": request_id, "answers": answers });
        state.mesh.rpc(&host, "code.question", params).await?;
        return Ok(());
    }
    state.code.respond_question(&request_id, answers, &id)?;
    Ok(())
}


// ---------------- moving sessions between nodes ----------------

/// Where agents keep session state Patchbay can move between computers (see `agent_state`).
fn agent_home(state: &AppState) -> PathBuf {
    state.data_dir.clone()
}

/// Commits the target already has at `cwd`, so the bundle can leave them out.
fn local_commits(cwd: &str) -> Vec<String> {
    use patchbay_agent::proc::NoWindow;
    let out = patchbay_agent::proc::git_command()
        .args(["-C", cwd, "for-each-ref", "--count=100", "--format=%(objectname)", "refs/heads", "refs/remotes"])
        .no_window()
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).lines().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

/// Host side: package a session for another node (`kind` = handoff).
async fn package_local(state: &AppState, id: &str, kind: &str, have: Vec<String>) -> anyhow::Result<serde_json::Value> {
    ensure_local_host(state, id)?;
    // The host is the only computer that knows about the run (scheduled runs are never synced), so a peer's
    // move of an open run is refused here, before anything is stopped or copied.
    if scheduler::is_unattended(&state.db, id) {
        anyhow::bail!("this session is running a scheduled task; move it after the run ends");
    }
    teams::refuse_worker_handoff(state, id)?;
    // Older computers asked for `checkpoint` packages after every turn; the workspace is only copied on a move.
    if kind != "handoff" {
        anyhow::bail!("only a move copies the working folder");
    }
    if state.code.is_busy(id) {
        anyhow::bail!("the agent is in the middle of a turn; move the session once it finishes");
    }
    let packaging = state.code.begin_packaging(id)
        .ok_or_else(|| anyhow::anyhow!("this session is being moved to another computer"))?;
    // Tell the senders of queued peer messages, then let the agent flush its session files
    // before they're copied (pb-20261107-30).
    let deadline = std::time::Instant::now() + NOTICE_BUDGET;
    notice_dropped_queued(state, id, "the session was moved to another computer", Some(deadline)).await;
    let code = state.code.clone();
    let sid = id.to_owned();
    tokio::task::spawn_blocking(move || {
        code.stop_and_wait(&sid, std::time::Duration::from_millis(code::acp::AGENT_MANAGER_STOP_MS))
    }).await?;
    let s = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
    let (dir, home, kind2) = (state.data_dir.clone(), agent_home(state), kind.to_owned());
    let (out, meta) = tokio::task::spawn_blocking(move || handoff::package(&dir, &home, &s, &kind2, &have)).await??;
    // Packed, so it goes; the senders are told while the session is still this computer's. A deadline
    // of its own: packing may have taken longer than the first one.
    let deadline = std::time::Instant::now() + NOTICE_BUDGET;
    usage_reset::drop_waiting(state, id, "the session was moved to another computer", deadline).await;
    let token = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    packaging.succeeded(token.clone());
    Ok(serde_json::json!({ "token": token, "meta": meta }))
}

/// A name a mesh peer chose for a package folder or a file in it, as an ALLOW-LIST of the shape: 1 to 200
/// characters of `A-Z a-z 0-9 . - _`, starting with a letter or a digit (so never `.`, `..` or a hidden
/// name), not ending in `.`, and not a Windows device name (`CON`, `NUL`, `COM1`, `LPT1`, with or without an
/// extension). That is one plain component and nothing else: no separator of either kind, no drive letter or
/// stream (`:`), no absolute, UNC, verbatim (`\\?\`), device or NT (`\??\`) form, no empty name, no NUL, no space.
/// A real host only sends `<kind>-<uuid>-<uuid>`, `workspace.bundle`, `workspace.tar` and `agent.tar`.
fn plain_package_name(x: &str) -> bool {
    let stem = x.split('.').next().unwrap_or("").to_ascii_lowercase();
    let numbered = |p: &str| stem.len() == 4 && stem.starts_with(p) && stem.as_bytes()[3].is_ascii_digit();
    let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") || numbered("com") || numbered("lpt");
    (1..=200).contains(&x.len())
        && x.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && x.as_bytes()[0].is_ascii_alphanumeric()
        && !x.ends_with('.')
        && !device
}

/// Copy a package's files from `host` into a local inbox directory. A failed copy leaves nothing behind.
async fn fetch_package(state: &AppState, host: &str, token: &str, meta: &handoff::Meta) -> anyhow::Result<PathBuf> {
    // The token and the file names are the hosting peer's words: joined as written, an absolute path or
    // another machine's share would replace the inbox, and `create_dir_all` / `File::create` would
    // connect to it. Only a plain single name is accepted (the host side already insists on the same).
    if !plain_package_name(token) || meta.files.iter().any(|n| !plain_package_name(n)) {
        anyhow::bail!("the package from {host} has a bad name");
    }
    let dir = handoff::inbox(&state.data_dir).join(token);
    let res = fetch_package_files(state, host, token, meta, &dir).await;
    if res.is_err() {
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    res.map(|_| dir)
}

async fn fetch_package_files(state: &AppState, host: &str, token: &str, meta: &handoff::Meta, dir: &std::path::Path) -> anyhow::Result<()> {
    use base64::Engine;
    tokio::fs::create_dir_all(dir).await?;
    for name in &meta.files {
        let mut f = tokio::fs::File::create(dir.join(name)).await?;
        let mut offset = 0u64;
        loop {
            let r = state
                .mesh
                .rpc(host, "code.fetch", serde_json::json!({ "token": token, "name": name, "offset": offset }))
                .await?;
            let chunk = base64::engine::general_purpose::STANDARD.decode(r["data"].as_str().unwrap_or_default())?;
            tokio::io::AsyncWriteExt::write_all(&mut f, &chunk).await?;
            offset += chunk.len() as u64;
            if r["eof"].as_bool().unwrap_or(true) || chunk.is_empty() {
                break;
            }
        }
    }
    Ok(())
}

/// Target side: pull session `id` from its host into `cwd` here and take over the lease.
async fn import_local(state: &AppState, id: &str, cwd: &str) -> anyhow::Result<Option<String>> {
    // Before anything else: a wrong-form folder must fail before the host stops its agent.
    refuse_relative_folder(cwd)?;
    // The folder a mesh peer asked this computer to import into: judged before `local_commits`, the
    // existence checks and the unpack touch it.
    refuse_foreign_path(&peer_path_base(), std::path::Path::new(cwd), "the folder", &patchbay_agent::OsLinks)?;
    let s = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
    let me = state.mesh.node_id().to_owned();
    let host = s.host_node.clone().filter(|h| h != &me).ok_or_else(|| anyhow::anyhow!("this session already runs here"))?;
    let host_name = state.mesh.member_name(&host);
    if !state.mesh.connected(&host) {
        anyhow::bail!("{host_name} is offline; use Take over to continue the conversation here");
    }
    let r = state
        .mesh
        .rpc_long(&host, "code.package", serde_json::json!({ "id": id, "kind": "handoff", "have": local_commits(cwd) }))
        .await?;
    let token = r["token"].as_str().unwrap_or_default().to_owned();
    let meta: handoff::Meta = serde_json::from_value(r["meta"].clone())?;
    let result: anyhow::Result<Option<String>> = async {
        let dir = fetch_package(state, &host, &token, &meta).await?;
        let (home, target, from) = (agent_home(state), PathBuf::from(cwd), host_name.clone());
        let m = meta.clone();
        let d = dir.clone();
        let unpacked = tokio::task::spawn_blocking(move || handoff::unpack(&d, &m, &home, &target, &from)).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let (restored, note) = unpacked??;
        finish_takeover(state, &s, cwd, restored, &host_name)?;
        Ok(note)
    }
    .await;
    let moved = result.is_ok();
    let _ = state.mesh.rpc(&host, "code.package_done", serde_json::json!({ "id": id, "token": token, "moved": moved })).await;
    result
}

/// Record that this node now hosts the session; without agent state, queue the hand-off note.
fn finish_takeover(state: &AppState, s: &CodeSession, cwd: &str, agent_restored: bool, from_name: &str) -> anyhow::Result<()> {
    if !agent_restored {
        let transcript = state.db.code_transcript(&s.id)?;
        state.db.set_setting(&format!("mesh.handoff.{}", s.id), &handoff::handoff_prompt(transcript.as_deref(), from_name))?;
    }
    let acp = if agent_restored { s.acp_session_id.as_deref() } else { None };
    state.db.set_code_session_host(&s.id, state.mesh.node_id(), cwd, acp)?;
    announce_limit_after_takeover(state, &s.id);
    Ok(())
}

/// Move a session to `target` (any node, this one included), into folder `cwd` there.
async fn code_move(state: &AppState, id: String, target: String, cwd: String) -> CmdResult<Option<String>> {
    if scheduler::is_unattended(&state.db, &id) {
        return Err(CmdError("this session is running a scheduled task; move it after the run ends".into()));
    }
    let cwd = cwd.trim().to_owned();
    if cwd.is_empty() {
        return Err(CmdError("choose a folder on the target computer".into()));
    }
    if target == state.mesh.node_id() {
        return Ok(import_local(state, &id, &cwd).await?);
    }
    let r = state.mesh.rpc_long(&target, "code.import", serde_json::json!({ "id": id, "cwd": cwd })).await?;
    Ok(r.as_str().map(str::to_owned))
}

/// Continue a session here when its host is gone. Only the conversation (already synced here)
/// comes along: the host's working folder can't be copied while it is offline, so the session
/// carries on in a folder that already exists on this computer.
async fn take_over_local(state: &AppState, id: &str, cwd: &str) -> anyhow::Result<Option<String>> {
    refuse_relative_folder(cwd)?;
    // The folder a mesh peer asked this computer to continue the session in: judged before `is_dir`.
    refuse_foreign_path(&peer_path_base(), std::path::Path::new(cwd), "the folder", &patchbay_agent::OsLinks)?;
    let s = state.db.get_code_session(id)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
    let me = state.mesh.node_id().to_owned();
    let host = s.host_node.clone().filter(|h| h != &me).ok_or_else(|| anyhow::anyhow!("this session already runs here"))?;
    let host_name = state.mesh.member_name(&host);
    if state.mesh.connected(&host) {
        anyhow::bail!("{host_name} is online; move the session instead");
    }
    let target = std::path::Path::new(cwd);
    if !target.is_dir() {
        anyhow::bail!("{} doesn't exist; choose a folder that already exists on this computer", target.display());
    }
    finish_takeover(state, &s, cwd, false, &host_name)?;
    Ok(Some(format!(
        "{host_name} is offline, so only the conversation came along. The files in {cwd} are whatever is on this computer."
    )))
}

async fn code_take_over(state: &AppState, id: String, cwd: String) -> CmdResult<Option<String>> {
    Ok(take_over_local(state, &id, cwd.trim()).await?)
}

// ---------------- mesh ----------------

/// Serves other nodes' requests: remote control of sessions hosted here.
struct MeshRpc {
    state: AppState,
}

fn param<'a>(p: &'a serde_json::Value, k: &str) -> anyhow::Result<&'a str> {
    p[k].as_str().ok_or_else(|| anyhow::anyhow!("missing {k}"))
}

#[async_trait::async_trait]
impl mesh::RpcHandler for MeshRpc {
    async fn call(&self, from: String, method: String, mut p: serde_json::Value) -> anyhow::Result<serde_json::Value> {
        use serde_json::{Value, json};
        let state = &self.state;
        // The scheduler's origin (`scheduled:<task>:<run>`) is its own and exists only inside this process. A call from
        // another computer that carries it, in `origin` or as its own name, is refused here, before anything reads that
        // origin (the prompt arm would pass it on as the sender's, and a prompt under it with a run's real ids would
        // pass for the scheduler's while that run is open). Noted on the session's open run.
        if p["origin"].as_str().is_some_and(|o| o.starts_with("scheduled:")) || from.starts_with("scheduled:") {
            if let Some(id) = p["id"].as_str() {
                scheduler::note_forged_origin(&state.db, id);
            }
            anyhow::bail!("a scheduled run's origin cannot come from another computer");
        }
        // A call a gateway passed on for a scoped phone is re-checked here, against both the scope the
        // gateway attested and the phone's own trusted record (R1). Calls with no phone origin pass. A
        // folder-making call goes on with the real folder the check resolved, not the text it named.
        if method.starts_with("code.") || matches!(method.as_str(), "host.info" | "fs.dirs") {
            gateway::host_gate_canonical(&state.db, &method, &mut p)?;
        }
        let id = || param(&p, "id").map(str::to_owned);
        match method.as_str() {
            "code.start" => {
                let limited = gateway::origin_is_limited(&state.db, &p)?;
                code_start_as(state, id()?, limited, None)
                    .await
                    .map(|_| Value::Null)
            }
            "code.is_running" => Ok(json!(state.code.is_running(&id()?))),
            "code.attach" if p["catchUp"] == true => Ok(code_attach_catch_up(state, &id()?, p["history"] == true)),
            "code.history" => {
                let id = id()?;
                ensure_local_host(state, &id)?;
                let before = p["before"].as_u64().map(|n| n as usize);
                let prompts = p["prompts"].as_u64().map_or(HISTORY_PROMPTS, |n| n as usize);
                Ok(native_history(state, &id, before, prompts, false).unwrap_or(Value::Null))
            }
            "code.attach" => Ok(code_attach_local(state, &id()?)),
            "code.save_transcript" => {
                let id = id()?;
                ensure_local_host(state, &id)?;
                let json = param(&p, "json")?;
                if json.len() > TRANSCRIPT_MAX {
                    anyhow::bail!("transcript too large to cache");
                }
                state.db.set_code_transcript(&id, json)?;
                Ok(Value::Null)
            }
            "code.resume" => {
                let point = serde_json::from_value(p["point"].clone()).ok();
                let running: Vec<String> = serde_json::from_value(p["running"].clone()).unwrap_or_default();
                Ok(code_resume_local(state, &id()?, point, &running))
            }
            "code.stop" => {
                let id = id()?;
                // The stop before an archive also ends the messages held for the session. A phone that may stop
                // it may archive it too (`gateway::scope_allows`), so the flag gives it nothing.
                let archiving = p["archiving"] == true;
                let deadline = std::time::Instant::now() + NOTICE_BUDGET;
                if archiving {
                    stop_with_notices(state, &id, "the session was archived", Some(deadline)).await;
                    usage_reset::drop_waiting(state, &id, "the session was archived", deadline).await;
                } else {
                    stop_with_notices(state, &id, "the session was stopped", None).await;
                }
                Ok(Value::Null)
            }
            "code.prompt" => {
                let id = id()?;
                let atts: Vec<String> = serde_json::from_value(p["attachmentIds"].clone()).unwrap_or_default();
                let mentions: Vec<String> = serde_json::from_value(p["mentions"].clone()).unwrap_or_default();
                let text = p["text"].as_str().unwrap_or_default().to_owned();
                // A gateway passing on a phone's prompt names the phone.
                let origin = p["origin"].as_str().map(str::to_owned).unwrap_or(from);
                let prompt_id = p["promptId"].as_str().map(str::to_owned);
                let force = p["force"].as_bool().unwrap_or(false);
                let limited = gateway::origin_is_limited(&state.db, &p)?;
                let role_title = p["roleTitle"]
                    .as_str()
                    .filter(|_| !limited && p["origin"].is_string())
                    .map(clean_code_title)
                    .filter(|title| !title.is_empty());
                code_prompt_as(
                    state,
                    id,
                    text,
                    atts,
                    mentions,
                    origin,
                    prompt_id,
                    force,
                    limited,
                    role_title.as_deref(),
                )
                .await?;
                if role_title.is_some() {
                    return Ok(json!({ "roleTitleHandled": true }));
                }
                Ok(Value::Null)
            }
            "code.agent_message" => {
                send_agent_message(
                    state,
                    &from,
                    param(&p, "sourceSessionId")?,
                    param(&p, "targetSessionId")?,
                    param(&p, "message")?,
                )
                .await
            }
            // `from` is the computer the mesh authenticated, and the row must name it: a request can't speak
            // for a sender on another one.
            "code.held_cancel" => usage_reset::cancel_here(
                state,
                &from,
                param(&p, "sourceSessionId")?,
                param(&p, "targetSessionId")?,
                param(&p, "messageId")?,
            ),
            // Agent file transfer (file_transfer.rs): the target host pulls an offered file.
            "code.file_offer" => file_transfer::accept_offer(state, &from, &p).await,
            "code.file_chunk" => file_transfer::serve_chunk(&state.data_dir, &from, &p).await,
            "code.file_done" => {
                file_transfer::drop_offer(&from, param(&p, "token")?);
                Ok(Value::Null)
            }
            "code.cancel" => {
                ensure_local_host(state, &id()?)?;
                state.code.send(&id()?, AgentCmd::Cancel).map(|_| Value::Null)
            }
            "code.cancel_tool" => {
                ensure_local_host(state, &id()?)?;
                let tool_call_id = param(&p, "toolCallId")?.to_owned();
                state.code.send(&id()?, AgentCmd::CancelTool { tool_call_id }).map(|_| Value::Null)
            }
            "code.kill_shell" => {
                ensure_local_host(state, &id()?)?;
                let shell_id = param(&p, "shellId")?.to_owned();
                state.code.send(&id()?, AgentCmd::KillShell { shell_id }).map(|_| Value::Null)
            }
            "code.unqueue" => {
                ensure_local_host(state, &id()?)?;
                let prompt_id = param(&p, "promptId")?.to_owned();
                {
                    let id = id()?;
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    state.code.send(&id, AgentCmd::Unqueue { prompt_id: prompt_id.clone(), reply: Some(tx) })?;
                    if rx.await.unwrap_or(false) {
                        removed_by_user(state, &id, &prompt_id).await;
                    }
                    Ok(Value::Null)
                }
            }
            "code.send_now" => {
                ensure_local_host(state, &id()?)?;
                let prompt_id = param(&p, "promptId")?.to_owned();
                state.code.send_now(&id()?, &prompt_id).await.map(|_| Value::Null)
            }
            "code.set_model" => code_set_model_local(state, &id()?, param(&p, "modelId")?.to_owned()).await.map(|_| Value::Null),
            "code.set_config_option" => {
                ensure_local_host(state, &id()?)?;
                let (cid, value) = (param(&p, "configId")?.to_owned(), param(&p, "value")?.to_owned());
                state.code.set_config_option(&id()?, cid, value).await.map(|_| Value::Null)
            }
            "code.authenticate" => {
                ensure_local_host(state, &id()?)?;
                let method = param(&p, "methodId")?.to_owned();
                let key = p["apiKey"].as_str().map(str::to_owned);
                state.code.authenticate(&id()?, method, key).await.map(|_| Value::Null)
            }
            "code.set_agent" => {
                code_set_agent_local(state, &id()?, param(&p, "agent")?, p["modelRef"].as_str()).await.map(|_| Value::Null)
            }
            "code.set_mode" => {
                ensure_local_host(state, &id()?)?;
                check_mode_request(state, &id()?, param(&p, "modeId")?)?;
                state.code.set_mode(&id()?, param(&p, "modeId")?.to_owned()).await.map(|_| Value::Null)
            }
            "code.set_permission_mode" => {
                ensure_local_host(state, &id()?)?;
                set_permission_mode_local(state, &id()?, param(&p, "mode")?).await.map(|_| Value::Null)
            }
            "code.rewind" => {
                ensure_local_host(state, &id()?)?;
                let ordinal = p["ordinal"].as_u64().unwrap_or(0) as usize;
                let preview = p["preview"].as_str().unwrap_or_default().to_owned();
                let revert = p["revertFiles"].as_bool().unwrap_or(false);
                state.code.rewind(&id()?, ordinal, preview, revert).await.map(|_| Value::Null)
            }
            "code.fork" => {
                let ordinal = p["ordinal"].as_u64().map(|o| o as usize);
                let preview = p["preview"].as_str().unwrap_or_default().to_owned();
                // A fork keeps the source's agent, so a limited phone may fork only what it could start.
                let limited = gateway::origin_is_limited(&state.db, &p)?;
                let forked = code_fork_local(state, &id()?, ordinal, preview, limited).await?;
                // A fork a phone asked for is the phone's (`own` drives only what it owns).
                if let Some(origin) = p["origin"].as_str() {
                    state.db.set_code_session_owner(&forked.id, &gateway::owner_key(origin))?;
                }
                Ok(json!(forked))
            }
            "code.permission" => {
                // The answer names its session and must match the request's (mismatch or no id:
                // error, the request stays pending). A session id is no proof of being the local
                // human, so `respond_permission` refuses those confirmations for a mesh answer, under
                // its own lock.
                let opt = p["optionId"].as_str().map(str::to_owned);
                state.code.respond_permission(param(&p, "requestId")?, opt, &id()?, code::Answerer::Mesh)?;
                Ok(Value::Null)
            }
            "code.question" => {
                // The answer names its session and must match the card's (mismatch or no id:
                // error, the card stays).
                state.code.respond_question(param(&p, "requestId")?, p["answers"].clone(), &id()?)?;
                Ok(Value::Null)
            }
            "code.auto_title" => Ok(json!(code_auto_title_local(state, &id()?).await?)),
            // Another computer applies a role to a session here: its title, ahead of the role's first prompt.
            "code.role_title" => {
                let id = id()?;
                ensure_local_host(state, &id)?;
                roles::set_role_title(state, &id, param(&p, "title")?).await?;
                Ok(Value::Null)
            }
            "code.files" => {
                let s = state.db.get_code_session(&id()?)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
                let data_dir = state.data_dir.clone();
                let files = tokio::task::spawn_blocking(move || files::list(&data_dir, std::path::Path::new(&s.cwd))).await??;
                Ok(json!(files))
            }
            "code.commands" => Ok(session_commands(state, &id()?)),
            "code.image" => {
                let id = id()?;
                ensure_local_host(state, &id)?;
                let path = param(&p, "path")?.to_owned();
                let s = state.db.get_code_session(&id)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
                let data_dir = state.data_dir.clone();
                let url = tokio::task::spawn_blocking(move || files::session_image_confined(&data_dir, std::path::Path::new(&s.cwd), &path)).await??;
                Ok(json!(url))
            }
            "chat.cancel" => {
                // Passed on for a phone: the host re-checks it like the turn it cancels.
                if p["origin"].is_string() {
                    gateway::host_gate(&state.db, "remote.chat_cancel", &p)?;
                }
                state.chat.cancel(param(&p, "conversationId")?);
                Ok(Value::Null)
            }
            // A phone's chat turn, passed on by its gateway because the phone picked this computer.
            "chat.run" => {
                let phone = param(&p, "phone")?;
                gateway::run_chat_local(state, phone, param(&p, "kind")? == "send", &p).await?;
                Ok(Value::Null)
            }
            "code.package" => {
                let have: Vec<String> = serde_json::from_value(p["have"].clone()).unwrap_or_default();
                package_local(state, &id()?, param(&p, "kind")?, have).await
            }
            "code.fetch" => {
                let (token, name) = (param(&p, "token")?, param(&p, "name")?);
                if [token, name].iter().any(|x| !plain_package_name(x)) {
                    anyhow::bail!("bad name");
                }
                state.code.package_activity(token, true);
                let path = handoff::outbox(&state.data_dir).join(token).join(name);
                mesh::node::read_chunk(&state.data_dir, path, p["offset"].as_u64().unwrap_or(0)).await
            }
            "code.package_done" => {
                let token = param(&p, "token")?;
                if plain_package_name(token) {
                    let _ = tokio::fs::remove_dir_all(handoff::outbox(&state.data_dir).join(token)).await;
                    if let Some(moved) = p["moved"].as_bool() {
                        state.code.package_activity(token, moved);
                    }
                }
                Ok(Value::Null)
            }
            "term.open" => {
                let sid = param(&p, "sessionId")?;
                ensure_local_host(state, sid)?;
                let s = state.db.get_code_session(sid)?.ok_or_else(|| anyhow::anyhow!("no such session"))?;
                // Keyed by requester too, so it never collides with this node's own terminal.
                let key = format!("{}@{from}", param(&p, "termId")?);
                let (mesh, to, term_id) = (state.mesh.clone(), from.clone(), param(&p, "termId")?.to_owned());
                let sink: terminal::TermSink = Arc::new(move |ev| {
                    let payload = json!({ "termId": term_id, "event": ev });
                    mesh.send_event(&to, "mesh://term", payload)
                });
                let (cols, rows) = (p["cols"].as_u64().unwrap_or(80) as u16, p["rows"].as_u64().unwrap_or(24) as u16);
                match p["authMethod"].as_str() {
                    Some(method) => {
                        let program = state.code.terminal_auth(sid, method.to_owned()).await?;
                        state.terminals.open_program(&key, &s.cwd, &program, cols, rows, sink)?;
                    }
                    None => {
                        let shell = prefs::load(&state.db).terminal_shell;
                        state.terminals.open(&key, &s.cwd, Some(&shell), cols, rows, sink)?;
                    }
                }
                Ok(Value::Null)
            }
            "term.write" => {
                let key = format!("{}@{from}", param(&p, "termId")?);
                state.terminals.write(&key, param(&p, "data")?).map(|_| Value::Null)
            }
            "term.resize" => {
                let key = format!("{}@{from}", param(&p, "termId")?);
                let (cols, rows) = (p["cols"].as_u64().unwrap_or(80) as u16, p["rows"].as_u64().unwrap_or(24) as u16);
                state.terminals.resize(&key, cols, rows).map(|_| Value::Null)
            }
            "term.close" => {
                state.terminals.close(&format!("{}@{from}", param(&p, "termId")?));
                Ok(Value::Null)
            }
            "code.import" => {
                let note = import_local(state, &id()?, param(&p, "cwd")?).await?;
                Ok(json!(note))
            }
            // Starting a session here for a phone, through its gateway.
            "code.new_options" => {
                let roots = gateway::host_root_sets(&state.db, &p)?;
                gateway::new_session_options_local(state, &roots).await
            }
            "host.info" => Ok(gateway::host_info_local()),
            // A gateway whose link to this node was down: what the list shows for our sessions.
            "code.live" => gateway::live_hosted_here(state),
            // A gateway building `remote.session_status`: the status records of our sessions.
            "session.status" => session_status::hosted_records(state),
            "code.create" => gateway::create_local(state, &p).map(|s| json!(s)),
            "fs.dirs" => gateway::list_dirs_local(p["path"].as_str(), &gateway::host_root_sets(&state.db, &p)?),
            // Phase 2: a gateway relays a share fetch HERE (the owning node). Only the opaque
            // token is accepted; expiry/revocation are enforced on this node, never the gateway.
            "share.get" => {
                // Relayed for a phone: this computer judges whether that phone may be given a share (the gateway named it).
                gateway::host_gate(&state.db, "remote.share_get", &p)?;
                Ok(json!(shares::fetch_local(&state.shares, param(&p, "token")?).await))
            }
            m if m.starts_with("remote.") => gateway::call(state, &from, m, &p).await,
            other => anyhow::bail!("unknown request {other}"),
        }
    }

    fn event(&self, from: &str, name: &str, payload: &serde_json::Value) {
        if name == "mesh://term" {
            let terms = self.state.remote_terms.lock().unwrap();
            if let Some(t) = payload["termId"].as_str().and_then(|id| terms.get(id))
                && let Ok(ev) = serde_json::from_value::<TermEvent>(payload["event"].clone())
            {
                let _ = t.channel.send(ev);
            }
            return;
        }
        if name == MESH_PLAN_LIMITS_EVENT {
            use code::plan_limits::PlanLimits;
            // An absent, null, empty or blank `account` is untagged: one branch, so the forms cannot
            // drift. Untagged, from a member before accounts were told apart: which account it
            // describes is unknown, so it is filed under none (a missing report never gates, so
            // nothing is blocked). Only a payload with no usable tag blames the sender's age: a
            // tagged one whose limits don't parse comes from a newer peer and is dropped silently.
            let account = payload["account"].as_str().map(str::trim).filter(|a| !a.is_empty());
            note_untagged_plan_member(from, account.is_none());
            let Some(account) = account else { return };
            let Ok(l) = serde_json::from_value::<PlanLimits>(payload["limits"].clone()) else { return };
            let (account, name, mut l) = (account.to_owned(), payload["name"].as_str().map(str::to_owned), l);
            // Their clock may run ahead of ours; a later report seen here must still win.
            l.observed_at = l.observed_at.min(code::plan_limits::now());
            adopt_plan_limits(&self.state, &account, name, l, false);
            return;
        }
        if name == MESH_CURSOR_PLAN_EVENT {
            use code::cursor_plan::CursorPlanLimits;
            let Ok(mut l) = serde_json::from_value::<CursorPlanLimits>(
                payload.get("limits").cloned().unwrap_or_else(|| payload.clone()),
            ) else {
                return;
            };
            if let Some(id) = payload["accountId"].as_str() {
                l.account_id = id.to_owned();
            }
            adopt_cursor_plan(&self.state, l, false);
            return;
        }
        if name == MESH_ANTIGRAVITY_PLAN_EVENT {
            use code::antigravity_plan::AntigravityPlanLimits;
            let Ok(mut l) = serde_json::from_value::<AntigravityPlanLimits>(
                payload.get("limits").cloned().unwrap_or_else(|| payload.clone()),
            ) else {
                return;
            };
            if let Some(id) = payload["accountId"].as_str() {
                l.account_id = id.to_owned();
            }
            adopt_antigravity_plan(&self.state, l, false);
        }
    }

    fn greeting(&self) -> Vec<(String, serde_json::Value)> {
        let mut out: Vec<(String, serde_json::Value)> = self
            .state
            .code
            .plan
            .accounts()
            .into_iter()
            .filter_map(|(account, a)| {
                let limits = a.latest?;
                let Some(payload) = outbound_plan_report(&account, &a.name, &limits) else {
                    if account == default_plan_account().0 || is_default_claude_dir_path(&account) {
                        note_default_plan_portable(self.state.mesh.node_id(), false);
                    }
                    return None;
                };
                if account == default_plan_account().0 {
                    note_default_plan_portable(self.state.mesh.node_id(), true);
                }
                Some((MESH_PLAN_LIMITS_EVENT.to_owned(), payload))
            })
            .collect();
        if let Some(l) = self.state.code.cursor_plan.latest()
            && let Some(payload) = outbound_provider_report(&l.account_id, &l)
        {
            out.push((MESH_CURSOR_PLAN_EVENT.to_owned(), payload));
        }
        if let Some(l) = self.state.code.antigravity_plan.latest()
            && let Some(payload) = outbound_provider_report(&l.account_id, &l)
        {
            out.push((MESH_ANTIGRAVITY_PLAN_EVENT.to_owned(), payload));
        }
        out
    }

    fn synced(&self, applied: &mesh::sync::Applied) {
        if !applied.tables.contains("code_sessions") {
            return;
        }
        let state = &self.state;
        let me = state.mesh.node_id().to_owned();
        for (id, prev, prev_cwd) in &applied.host_changes {
            if prev.as_deref() != Some(me.as_str()) {
                continue;
            }
            if state.code.clear_move(id) {
                // We handed it over ourselves.
                continue;
            }
            // Taken over elsewhere while we were away: keep whatever we did since, in the
            // folder the session had here (the synced row now names the new host's folder).
            let Some(cwd) = prev_cwd.clone() else { continue };
            let (emit, id) = (state.emit.clone(), id.clone());
            tokio::spawn(async move {
                let sid = id.clone();
                let cwd = PathBuf::from(cwd);
                let kept = tokio::task::spawn_blocking(move || handoff::keep_orphaned_work(&cwd, &sid)).await;
                if let Ok(Ok(Some(r))) = kept {
                    let msg = format!("This session continued on another computer. Work done here since is saved as git ref {r}.");
                    let env = code::acp::Envelope { code_session_id: id, event: code::acp::CodeEvent::Notice { message: msg } };
                    emit(code::acp::EVENT, serde_json::to_value(env).unwrap_or_default());
                }
            });
        }
        // A session that moved away or was deleted elsewhere stops running here.
        for (t, pk) in &applied.rows {
            if t != "code_sessions" || !state.code.is_running(pk) {
                continue;
            }
            let here = state
                .db
                .get_code_session(pk)
                .ok()
                .flatten()
                .is_some_and(|s| s.host_node.as_deref().is_none_or(|h| h == state.mesh.node_id()));
            if !here {
                // Queue the drain ahead of Shutdown (FIFO) so the senders hear why before
                // the loop dies; the tell runs from the spawned task (pb-20261107-30).
                if let Some(rx) = state.code.begin_drain_queued_agent(pk) {
                    let state = state.clone();
                    let id = pk.clone();
                    tokio::spawn(async move {
                        if let Ok(dropped) = rx.await {
                            tell_senders_of_dropped(
                                &state,
                                &id,
                                dropped,
                                "the session is no longer on this computer",
                            )
                            .await;
                        }
                    });
                }
                state.code.stop(pk);
            }
        }
    }
}

async fn mesh_status(state: &AppState) -> CmdResult<serde_json::Value> {
    Ok(state.mesh.status())
}

async fn mesh_create(state: &AppState, passphrase: String, name: String) -> CmdResult<()> {
    Ok(state.mesh.create(&passphrase, &name)?)
}

async fn mesh_join(state: &AppState, url: String, passphrase: String, name: String) -> CmdResult<()> {
    Ok(state.mesh.join(&url, &passphrase, &name)?)
}

async fn mesh_cancel_join(state: &AppState) -> CmdResult<()> {
    state.mesh.cancel_join();
    Ok(())
}

async fn mesh_approve(state: &AppState, node_id: String) -> CmdResult<()> {
    Ok(state.mesh.approve(&node_id).await?)
}

async fn mesh_reject(state: &AppState, node_id: String) -> CmdResult<()> {
    state.mesh.reject(&node_id).await?;
    Ok(())
}

async fn mesh_remove(state: &AppState, node_id: String) -> CmdResult<()> {
    Ok(state.mesh.remove(&node_id)?)
}

async fn mesh_leave(state: &AppState) -> CmdResult<()> {
    Ok(state.mesh.leave().await?)
}

async fn mesh_set_config(
    state: &AppState,
    name: Option<String>,
    listen: Option<String>,
    advertise: Option<Vec<String>>,
) -> CmdResult<()> {
    Ok(state.mesh.set_config(name.as_deref(), listen.as_deref(), advertise)?)
}

async fn mesh_set_passphrase(state: &AppState, passphrase: String) -> CmdResult<()> {
    Ok(state.mesh.set_passphrase(&passphrase)?)
}

async fn mesh_add_address(state: &AppState, url: String) -> CmdResult<()> {
    Ok(state.mesh.add_address(&url)?)
}

async fn mesh_chat_streams(state: &AppState) -> CmdResult<Vec<mesh::node::Stream>> {
    Ok(state.mesh.remote_streams())
}

// ---------------- provider sign-in ----------------
//
// A provider that signs in through another tool's login (Claude Code's, or the ant CLI's Anthropic profile) can
// run that tool's sign-in in a terminal from Settings, then read back what it wrote.

/// The sign-in terminal and its status are for this computer's user at the Patchbay window: not for Browser access,
/// the phone, the CLI socket or the mesh (the terminal streams the authorize link and the code prompt).
fn desktop_only() -> CmdResult<()> {
    if api::caller() == Some(api::Caller::Desktop) {
        Ok(())
    } else {
        Err(CmdError("Provider sign-in runs only in the Patchbay desktop window.".into()))
    }
}

/// Sign-in terminals are named `login-<provider id>` (TerminalPane). A terminal is addressed by id alone, so the id
/// is guarded as well: a browser must not type into, resize, close or replace the desktop's sign-in.
const LOGIN_TERM_PREFIX: &str = "login-";

fn guard_login_term(id: &str) -> CmdResult<()> {
    if id.starts_with(LOGIN_TERM_PREFIX) { desktop_only() } else { Ok(()) }
}

/// The command that signs a provider on this computer in: the fixed login of its auth mode, built here from the
/// stored provider (the window names only the provider), with the provider's own directory.
fn provider_login_program(
    state: &AppState,
    provider_id: &str,
) -> anyhow::Result<(terminal::Program, Option<anthropic_profile::LoginLease>)> {
    let (p, _) = state.db.get_provider(provider_id)?.ok_or_else(|| anyhow::anyhow!("provider not found"))?;
    match p.auth_mode {
        db::AuthMode::AnthropicProfile => {
            let (dir, profile) = (p.anthropic_config_dir.as_deref(), p.anthropic_profile.as_deref());
            // The profile is ours until the terminal ends: no renewal runs meanwhile (and none runs now).
            let lease = anthropic_profile::begin_login(dir, profile)?;
            Ok((anthropic_profile::login_program(dir, profile)?, Some(lease)))
        }
        db::AuthMode::ClaudeLogin => {
            let claude = code::agents::which("claude")
                .ok_or_else(|| anyhow::anyhow!("Claude Code (`claude`) is not installed on this computer"))?;
            let mut env = Vec::new();
            if p.claude_config_dir.is_some() {
                let dir = claude_auth::resolve_dir(p.claude_config_dir.as_deref())?;
                env.push(("CLAUDE_CONFIG_DIR".to_owned(), dir.to_string_lossy().into_owned()));
            }
            Ok((terminal::Program {
                program: claude.to_string_lossy().into_owned(),
                args: vec!["auth".into(), "login".into(), "--claudeai".into()],
                env,
                // Any of these would sign Claude Code in instead of the login this makes.
                env_remove: vec![
                    "ANTHROPIC_API_KEY".into(),
                    "ANTHROPIC_AUTH_TOKEN".into(),
                    "CLAUDE_CODE_OAUTH_TOKEN".into(),
                    "ANTHROPIC_PROFILE".into(),
                ],
            }, None))
        }
        _ => anyhow::bail!("{} has no sign-in to run", p.name),
    }
}

/// What a sign-in provider's login looks like now (read after its sign-in terminal ends, and when Settings opens).
/// Never a token. Any token cached for the provider is dropped first, so a new sign-in is used at once.
async fn provider_sign_in_status(state: &AppState, id: String) -> CmdResult<serde_json::Value> {
    desktop_only()?;
    let (p, _) = state.db.get_provider(&id)?.ok_or_else(|| CmdError("provider not found".into()))?;
    Ok(match p.auth_mode {
        db::AuthMode::AnthropicProfile => {
            let (dir, profile) = (p.anthropic_config_dir.as_deref(), p.anthropic_profile.as_deref());
            serde_json::to_value(anthropic_profile::status(&p.base_url, dir, profile).await)?
        }
        db::AuthMode::ClaudeLogin => {
            let dir = p.claude_config_dir.as_deref();
            claude_auth::forget(dir);
            match claude_auth::access_token(dir).await {
                Ok(_) => {
                    let account = claude_auth::account_for(dir).ok().and_then(|a| a.1);
                    serde_json::json!({ "signedIn": true, "accountEmail": account })
                }
                Err(e) => serde_json::json!({ "signedIn": false, "error": format!("{e:#}") }),
            }
        }
        _ => return Err(CmdError(format!("{} has no sign-in", p.name))),
    })
}

// ---------------- terminal ----------------
//
// With `session_id`, the terminal runs on the node hosting that session: output arrives as
// `mesh://term` events, and input goes there in order through a per-terminal queue. With
// `auth_method` too, it runs that session's agent's terminal sign-in command, which the agent
// thread builds from what the agent advertised, instead of the user's shell. With `login_provider`
// (and no session), it runs the sign-in command of a provider on this computer (`provider_login_program`).

#[allow(clippy::too_many_arguments)]
async fn term_open(
    state: &AppState,
    id: String,
    cwd: String,
    cols: u16,
    rows: u16,
    on_event: Chan<TermEvent>,
    session_id: Option<String>,
    auth_method: Option<String>,
    login_provider: Option<String>,
) -> CmdResult<()> {
    guard_login_term(&id)?;
    if let Some(provider_id) = login_provider {
        desktop_only()?;
        if !id.starts_with(LOGIN_TERM_PREFIX) {
            return Err(CmdError("a provider sign-in terminal is named login-<provider>".into()));
        }
        if session_id.is_some() || auth_method.is_some() {
            return Err(CmdError("a provider sign-in terminal takes no session".into()));
        }
        let (program, lease) = provider_login_program(state, &provider_id)?;
        // Not tied to a project: it runs in the home folder, whatever the window sent.
        let cwd = code::agents::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or(cwd);
        // The profile stays claimed until the sign-in process exits (its Exit event), not only until the tab closes.
        let hold = anthropic_profile::LoginHold::new(lease);
        let sink: terminal::TermSink = Arc::new(move |ev| {
            if matches!(ev, terminal::TermEvent::Exit { .. }) {
                hold.release();
            }
            on_event.send(ev)
        });
        return Ok(state.terminals.open_program(&id, &cwd, &program, cols, rows, sink)?);
    }
    if let Some(sid) = &session_id
        && let Some(host) = remote_host(state, sid)?
    {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, serde_json::Value)>();
        let mesh = state.mesh.clone();
        let h = host.clone();
        api::spawn(async move {
            let mut held = None;
            loop {
                let first = match held.take() {
                    Some(m) => m,
                    None => match rx.recv().await {
                        Some(m) => m,
                        None => break,
                    },
                };
                // Keys typed while the last write was in flight go out as one write, so input
                // lags by one round trip at most instead of one per key.
                let (method, params) = coalesce_term_input(first, &mut rx, &mut held);
                if let Err(e) = mesh.rpc(&h, &method, params).await {
                    tracing::debug!("remote terminal: {e:#}");
                }
            }
        });
        state.remote_terms.lock().unwrap().insert(id.clone(), RemoteTerm { channel: on_event, input: tx });
        let params = serde_json::json!({
            "termId": id, "sessionId": sid, "cols": cols, "rows": rows, "authMethod": auth_method,
        });
        let opened = state.mesh.rpc(&host, "term.open", params).await;
        // Closed while the open was in flight (a revoke), or its reply was lost though the host
        // may have opened it: close it there.
        if opened.is_err() || !state.remote_terms.lock().unwrap().contains_key(&id) {
            let _ = state.mesh.rpc(&host, "term.close", serde_json::json!({ "termId": id })).await;
        }
        opened?;
        return Ok(());
    }
    let sink: terminal::TermSink = Arc::new(move |ev| on_event.send(ev));
    if let Some(method) = auth_method {
        let sid = session_id.ok_or_else(|| CmdError("a sign-in terminal needs its session".into()))?;
        let program = state.code.terminal_auth(&sid, method).await?;
        return Ok(state.terminals.open_program(&id, &cwd, &program, cols, rows, sink)?);
    }
    let shell = prefs::load(&state.db).terminal_shell;
    Ok(state.terminals.open(&id, &cwd, Some(&shell), cols, rows, sink)?)
}

type TermInput = (String, serde_json::Value);

/// Merge `first`, when it is a write, with the writes already queued behind it. The first
/// queued message that is not a write is left in `held`, to go next.
fn coalesce_term_input(
    first: TermInput,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<TermInput>,
    held: &mut Option<TermInput>,
) -> TermInput {
    let (method, mut params) = first;
    if method != "term.write" {
        return (method, params);
    }
    let mut data = params["data"].as_str().unwrap_or_default().to_owned();
    while let Ok(next) = rx.try_recv() {
        match next.1["data"].as_str().filter(|_| next.0 == "term.write") {
            Some(more) => data.push_str(more),
            None => {
                *held = Some(next);
                break;
            }
        }
    }
    params["data"] = data.into();
    (method, params)
}

/// Source-level stand-in for running a build without the scratch overlay (nothing is launched, no
/// HOME is overridden): the real build's identifier IS the default folder's name, so it gets
/// unscoped keychain names and the live data; the overlay's identifier is not, so it is scoped.
#[cfg(test)]
#[test]
fn only_the_overlay_identifier_is_scoped_away_from_the_live_folder() {
    let id_of = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap()["identifier"].as_str().unwrap().to_owned();
    let real = id_of(include_str!("../tauri.conf.json"));
    let scratch = id_of(include_str!("../tauri.scratch.conf.json"));
    assert_eq!(real, DEFAULT_APP_ID, "the real app's data folder is the default one");
    assert_ne!(scratch, DEFAULT_APP_ID);
    let base = default_data_dir().unwrap().parent().unwrap().to_owned();
    assert_eq!(mesh::keys::data_dir_scope(&base.join(&real)), None, "overlay removed: the live folder, unscoped names");
    assert!(mesh::keys::data_dir_scope(&base.join(&scratch)).is_some(), "overlay applied: its own scope");
}

/// Opening a state on a non-default folder sets the keychain scope (deleting that call used to
/// leave every non-ignored test green). Every folder tests open is non-default.
#[cfg(test)]
#[test]
fn opening_a_state_on_a_non_default_folder_sets_the_keychain_scope() {
    let dir = crate::test_support::TestDir::new("pb", "scope-open");
    let state = open_state(dir.to_path_buf(), std::sync::Arc::new(|_: &str, _: serde_json::Value| {})).unwrap();
    assert!(matches!(providers::keyring_scope_for_tests(), Some(Some(_))), "{:?}", providers::keyring_scope_for_tests());
    drop(state);
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(test)]
#[test]
fn coalesce_term_input_merges_writes_in_order() {
    let w = |d: &str| ("term.write".to_owned(), serde_json::json!({ "termId": "t", "data": d }));
    let resize = ("term.resize".to_owned(), serde_json::json!({ "termId": "t", "cols": 100, "rows": 30 }));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    for m in [w("b"), w("c"), resize.clone(), w("d")] {
        tx.send(m).unwrap();
    }
    let mut held = None;
    let (method, params) = coalesce_term_input(w("a"), &mut rx, &mut held);
    assert_eq!((method.as_str(), params["data"].as_str()), ("term.write", Some("abc")));
    assert_eq!(held.take(), Some(resize.clone()));
    let next = rx.try_recv().unwrap();
    assert_eq!(coalesce_term_input(next, &mut rx, &mut held).1["data"], "d");
    assert_eq!(coalesce_term_input(resize.clone(), &mut rx, &mut held), resize);
}

#[cfg(test)]
#[test]
fn force_send_needs_a_host_that_advertises_it() {
    let attach = |running: bool, ext: serde_json::Value| {
        serde_json::json!({ "running": running, "events": [{ "type": "sessionReady", "extensions": ext }] })
    };
    assert!(attach_has_force_send(&attach(true, serde_json::json!({ "steering": true, "forceSend": true }))));
    // A host from before force send: it would queue a forced prompt and not know `code.send_now`.
    assert!(!attach_has_force_send(&attach(true, serde_json::json!({ "steering": true }))));
    assert!(!attach_has_force_send(&attach(false, serde_json::json!({ "forceSend": true }))));
    assert!(!attach_has_force_send(&serde_json::json!({ "running": true, "events": [] })));
}

#[cfg(test)]
#[test]
fn menu_commands_keeps_only_what_a_menu_shows() {
    let cmds = serde_json::json!([
        { "name": "review", "description": "Review changes", "input": { "hint": "path", "extra": 1 }, "secret": "x" },
        { "name": "compact", "description": "Compact" },
        { "name": "", "description": "no name" },
        { "description": "no name at all" },
    ]);
    assert_eq!(
        menu_commands(Some(&cmds)),
        serde_json::json!([
            { "name": "review", "description": "Review changes", "input": { "hint": "path" } },
            { "name": "compact", "description": "Compact" },
        ])
    );
    // Nothing advertised yet, or not an array: an empty list, so the phone shows no menu.
    assert_eq!(menu_commands(None), serde_json::json!([]));
    assert_eq!(menu_commands(Some(&serde_json::json!("x"))), serde_json::json!([]));
}

/// Queue input for a remote terminal; false when `id` is local.
fn remote_term(state: &AppState, id: &str, method: &str, params: serde_json::Value) -> bool {
    match state.remote_terms.lock().unwrap().get(id) {
        Some(t) => {
            let _ = t.input.send((method.to_owned(), params));
            true
        }
        None => false,
    }
}

async fn term_write(state: &AppState, id: String, data: String) -> CmdResult<()> {
    guard_login_term(&id)?;
    if remote_term(state, &id, "term.write", serde_json::json!({ "termId": id, "data": data })) {
        return Ok(());
    }
    Ok(state.terminals.write(&id, &data)?)
}

async fn term_resize(state: &AppState, id: String, cols: u16, rows: u16) -> CmdResult<()> {
    guard_login_term(&id)?;
    if remote_term(state, &id, "term.resize", serde_json::json!({ "termId": id, "cols": cols, "rows": rows })) {
        return Ok(());
    }
    Ok(state.terminals.resize(&id, cols, rows)?)
}

async fn term_close(state: &AppState, id: String) -> CmdResult<()> {
    guard_login_term(&id)?;
    if remote_term(state, &id, "term.close", serde_json::json!({ "termId": id })) {
        state.remote_terms.lock().unwrap().remove(&id);
        return Ok(());
    }
    state.terminals.close(&id);
    Ok(())
}

// ---------------- code session extras ----------------

async fn get_code_transcript(state: &AppState, id: String) -> CmdResult<Option<String>> {
    Ok(state.db.code_transcript(&id)?)
}

/// Cache of the rendered transcript, so a session shows its history before (or without) the
/// agent replaying it.
/// Largest transcript cache kept, in bytes.
const TRANSCRIPT_MAX: usize = 4 * 1024 * 1024;

async fn save_code_transcript(state: &AppState, id: String, json: String) -> CmdResult<()> {
    if json.len() > TRANSCRIPT_MAX {
        return Err(CmdError("transcript too large to cache".into()));
    }
    // The cache is a single synced cell, and only the node hosting the session writes it: a
    // window on another computer hands its save to the host. Such a window doesn't save a view
    // known to be missing events (`partial`, see `code_attach_catch_up` and `code_resume`).
    if let Some(host) = remote_host(state, &id)? {
        if state.mesh.connected(&host) {
            let p = serde_json::json!({ "id": id, "json": json });
            state.mesh.rpc(&host, "code.save_transcript", p).await?;
        }
        return Ok(());
    }
    Ok(state.db.set_code_transcript(&id, &json)?)
}

/// Files under `cwd` for @-mentions; with `session_id`, on whichever node hosts that session.
async fn list_project_files(state: &AppState, cwd: String, session_id: Option<String>) -> CmdResult<Vec<String>> {
    if let Some(id) = session_id
        && let Some(host) = remote_host(state, &id)?
    {
        let v = state.mesh.rpc(&host, "code.files", serde_json::json!({ "id": id })).await?;
        return Ok(serde_json::from_value(v)?);
    }
    let data_dir = state.data_dir.clone();
    Ok(tokio::task::spawn_blocking(move || files::list(&data_dir, std::path::Path::new(&cwd))).await??)
}

/// A picture a reply linked, read on the computer that holds the session.
async fn code_session_image(state: &AppState, id: String, path: String) -> CmdResult<String> {
    code_session_image_for(state, id, path, false).await
}

/// [`code_session_image`] for a browser (`api::call` routes `Caller::Web` here): only a picture inside
/// the session's folder. On a session hosted elsewhere the host confines it too (`code.image`).
async fn code_session_image_web(state: &AppState, id: String, path: String) -> CmdResult<String> {
    code_session_image_for(state, id, path, true).await
}

async fn code_session_image_for(state: &AppState, id: String, path: String, confine: bool) -> CmdResult<String> {
    if let Some(host) = remote_host(state, &id)? {
        let v = state.mesh.rpc(&host, "code.image", serde_json::json!({ "id": id, "path": path })).await?;
        return v.as_str().map(str::to_owned).ok_or_else(|| CmdError("no image".into()));
    }
    let s = state.db.get_code_session(&id)?.ok_or_else(|| CmdError("no such session".into()))?;
    let data_dir = state.data_dir.clone();
    Ok(tokio::task::spawn_blocking(move || {
        let cwd = std::path::Path::new(&s.cwd);
        if confine { files::session_image_confined(&data_dir, cwd, &path) } else { files::session_image(&data_dir, cwd, &path) }
    })
    .await??)
}

async fn list_mcp_servers(state: &AppState) -> CmdResult<Vec<McpServer>> {
    Ok(code::mcp::list_redacted(&state.db)?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpServerInput {
    id: Option<String>,
    name: String,
    enabled: bool,
    config: code::mcp::McpConfig,
}

async fn save_mcp_server(state: &AppState, input: McpServerInput) -> CmdResult<McpServer> {
    let saved = code::mcp::save(&state.db, input.id, &input.name, input.enabled, input.config)?;
    state.mesh.secrets_changed();
    Ok(saved)
}

async fn delete_mcp_server(state: &AppState, id: String) -> CmdResult<()> {
    code::mcp::delete(&state.db, &id)?;
    state.mesh.secrets_changed();
    Ok(())
}

/// Grok Bot's status row: whether `gbot` runs here and what its own preflight says.
async fn gbot_status(state: &AppState) -> CmdResult<grok_bot::Status> {
    let paths = prefs::load(&state.db).agent_paths;
    Ok(grok_bot::status(paths, gbot_npx()).await)
}

/// Add (or refresh) the "Grok Bot" MCP preset: a managed npm install under the data dir, then
/// a stdio server pointing into it. Repeated clicks update the same row.
async fn gbot_setup_mcp(state: &AppState) -> CmdResult<McpServer> {
    let root = grok_bot::install(&state.data_dir).await?;
    let cfg = grok_bot::mcp_config(&root)?;
    let id = state
        .db
        .list_mcp_servers()?
        .into_iter()
        .find(|s| s.name == "Grok Bot")
        .map(|s| s.id);
    let saved = code::mcp::save(&state.db, id, "Grok Bot", true, cfg)?;
    state.mesh.secrets_changed();
    Ok(saved)
}

async fn list_permission_rules(state: &AppState) -> CmdResult<Vec<PermissionRule>> {
    Ok(state.db.list_permission_rules()?)
}

async fn add_permission_rule(
    state: &AppState,
    cwd: String,
    tool_kind: String,
    pattern: String,
) -> CmdResult<PermissionRule> {
    if tool_kind.trim().is_empty() {
        return Err(CmdError("tool kind is required".into()));
    }
    Ok(state.db.add_permission_rule(cwd.trim(), tool_kind.trim(), pattern.trim())?)
}

async fn delete_permission_rule(state: &AppState, id: String) -> CmdResult<()> {
    Ok(state.db.delete_permission_rule(&id)?)
}

// ---------------- sidebar layout ----------------

async fn list_sidebar_layout(state: &AppState) -> CmdResult<Vec<SidebarEntry>> {
    Ok(state.db.list_sidebar_layout()?)
}

async fn apply_sidebar_layout(state: &AppState, put: Vec<SidebarEntry>, remove: Vec<String>) -> CmdResult<()> {
    for e in &put {
        if e.key.is_empty() {
            return Err(CmdError("key is required".into()));
        }
        if e.kind != "group" && e.kind != "folder" {
            return Err(CmdError(format!("unknown layout kind {}", e.kind)));
        }
    }
    let put: Vec<SidebarEntry> = put
        .into_iter()
        .map(|mut e| {
            e.name = e.name.trim().to_owned();
            e
        })
        .collect();
    Ok(state.db.apply_sidebar_layout(&put, &remove)?)
}

// ---------------- prompts ----------------

async fn list_prompts(state: &AppState) -> CmdResult<Vec<Prompt>> {
    Ok(state.db.list_prompts()?)
}

async fn save_prompt(state: &AppState, id: Option<String>, name: String, content: String) -> CmdResult<Prompt> {
    if name.trim().is_empty() {
        return Err(CmdError("name is required".into()));
    }
    Ok(state.db.save_prompt(id.as_deref(), name.trim(), &content)?)
}

async fn delete_prompt(state: &AppState, id: String) -> CmdResult<()> {
    Ok(state.db.delete_prompt(&id)?)
}

// ---------------- usage ----------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UsageReport {
    chat: Vec<ChatUsageRow>,
    code: Vec<CodeUsageRow>,
}

async fn usage_report(state: &AppState, days: u32) -> CmdResult<UsageReport> {
    let since = db::now_ms() - i64::from(days.clamp(1, 3650)) * 86_400_000;
    Ok(UsageReport {
        chat: state.db.chat_usage_since(since)?,
        code: state.db.code_usage_rows()?,
    })
}

/// The identifier of the real app: `tauri.conf.json` carries it, and the folder named after it is
/// the one `default_data_dir` returns, which is what keeps its keychain names unscoped.
pub const DEFAULT_APP_ID: &str = "dev.patchbay.app";

/// Where the desktop app keeps its data (Tauri's `app_data_dir` for `dev.patchbay.app`), so the
/// daemon can take over a computer's existing setup. Its mesh secrets use the keyring's unscoped
/// names (see `OsKeyStore`).
pub fn default_data_dir() -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    const ID: &str = DEFAULT_APP_ID;
    let home = || std::env::var_os("HOME").map(PathBuf::from).context("HOME is not set");
    if cfg!(target_os = "macos") {
        return Ok(home()?.join("Library/Application Support").join(ID));
    }
    if cfg!(windows) {
        let appdata = std::env::var_os("APPDATA").context("APPDATA is not set")?;
        return Ok(PathBuf::from(appdata).join(ID));
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map_or_else(|| home().map(|h| h.join(".local/share")), Ok)?;
    Ok(base.join(ID))
}

/// Opens the database and mesh under `data_dir` and wires them into a fresh `AppState`. Both
/// the desktop app and the daemon start here; `emit` reaches their windows or web clients.
pub fn open_state(data_dir: PathBuf, emit: mesh::node::UiSink) -> anyhow::Result<AppState> {
    if !lock_data_dir(&data_dir)? {
        anyhow::bail!("{}", data_dir_busy(&data_dir));
    }
    open_locked_state(data_dir, emit)
}

/// Take this process's lock on `data_dir`, held until it exits. One process per data folder: two
/// would share a mesh identity and fight over sessions. False when another process (the app or
/// patchbayd) holds it; a desktop app then attaches to a daemon that holds it (see ipc.rs).
pub fn lock_data_dir(data_dir: &std::path::Path) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    // 0700: the socket and the tokens in it are for this user (pb-20261201-04 F1).
    owner_file::private_dir(data_dir)?;
    let lock = owner_file::open_lock(&data_dir.join("instance.lock"))?;
    match lock.try_lock() {
        Ok(()) => {
            std::mem::forget(lock);
            Ok(true)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("locking the data folder"),
    }
}

/// Why a data folder can't be opened while another process holds its lock.
pub fn data_dir_busy(data_dir: &std::path::Path) -> String {
    format!("another Patchbay (the app or patchbayd) is already using {}", data_dir.display())
}

/// Point the stdio MCP child registry at `data_dir` and sweep what a previous instance left
/// behind. Returns the registry folder.
#[doc(hidden)]
pub fn open_mcp_registry(data_dir: &std::path::Path) -> PathBuf {
    let dir = data_dir.join("mcp-children");
    let _ = patchbay_agent::set_child_registry(dir.clone());
    patchbay_agent::sweep_child_registry(&dir);
    dir
}

/// `open_state` for a caller that already holds the folder's lock (`lock_data_dir`).
pub fn open_locked_state(data_dir: PathBuf, emit: mesh::node::UiSink) -> anyhow::Result<AppState> {
    let db = Arc::new(Db::open(&data_dir.join("patchbay.sqlite"))?);
    providers::set_keyring_scope(mesh::keys::data_dir_scope(&data_dir))?;
    // The migration and the copy have their own tests with a fake keychain.
    #[cfg(not(test))]
    {
        providers::migrate_to_vault(&db);
        providers::copy_unscoped_keys(&db);
    }
    let keys = Arc::new(mesh::keys::OsKeyStore::new(&data_dir));
    let mesh = Mesh::new(db.clone(), data_dir.clone(), keys)?;
    let mcp_log_path = data_dir.join("logs").join("agent-messaging-mcp.log");
    // Sweep stdio MCP children a previous instance left behind when it died hard, before this one
    // starts any of its own. Entries carry pid + start time + command, so a reused pid is never killed.
    open_mcp_registry(&data_dir);
    let state = AppState::new(db, data_dir, mesh.clone(), emit);
    // A desktop app (or a daemon built without `web`) owns the data folder itself, so it must
    // serve artifact shares from its own loopback HTTP server. A `web`-enabled daemon serves
    // them from its main axum server instead (web.rs), and tests must not bind any port.
    #[cfg(all(not(feature = "web"), not(test)))]
    shares::spawn(&state);
    let (agent_messaging, message_listener) =
        agent_messaging::AgentMessagingBridge::bind(Some(mcp_log_path))?;
    let _ = state.agent_message_bridge.set(agent_messaging.clone());
    // First one wins in a process (tests open many states); the app and daemon open exactly one.
    let _ = patchbay_agent::set_observer(agent_messaging.supervisor_observer());
    agent_messaging.log_app_start();
    agent_messaging.serve(message_listener, state.clone());
    if mesh.is_member() {
        api::spawn(async move { mesh.start() });
    }
    // Not in tests: they open many states, and the indexer has its own.
    #[cfg(not(test))]
    transcript_search::spawn(state.db.clone());
    let sweeper = state.clone();
    api::spawn(async move {
        loop {
            if let Err(e) = auto_archive_sweep(&sweeper).await {
                tracing::warn!("auto-archive: {e:#}");
            }
            tokio::time::sleep(AUTO_ARCHIVE_EVERY).await;
        }
    });
    let resumer = state.clone();
    api::spawn(async move {
        loop {
            tokio::time::sleep(RESUME_EVERY).await;
            usage_reset::reset_tick(&resumer, code::plan_limits::now());
            announce_limits(&resumer);
        }
    });
    let cursor_poller = state.clone();
    let stall_watch = state.clone();
    api::spawn(async move {
        loop {
            tokio::time::sleep(code::stall::TICK).await;
            check_stalls(&stall_watch);
        }
    });
    api::spawn(async move {
        loop {
            tokio::time::sleep(code::cursor_plan::TICK).await;
            poll_cursor_plan(&cursor_poller).await;
        }
    });
    let grok_poller = state.clone();
    api::spawn(async move {
        // Once at start, for the gauge before the first turn; then while a session runs on a Grok
        // login, so a limit reached between its model calls still shows.
        for (home, base_url) in grok_logins(&grok_poller.db) {
            poll_grok_plan(&grok_poller, home, base_url, true).await;
        }
        loop {
            tokio::time::sleep(code::grok_plan::TICK).await;
            for id in grok_poller.code.busy_sessions() {
                if let Some((home, base_url)) = grok_login_of_session(&grok_poller, &id) {
                    poll_grok_plan(&grok_poller, home, base_url, false).await;
                }
            }
        }
    });
    let antigravity_poller = state.clone();
    api::spawn(async move {
        loop {
            tokio::time::sleep(code::antigravity_plan::TICK).await;
            poll_antigravity_plan(&antigravity_poller).await;
        }
    });
    Ok(state)
}

impl AppState {
    /// Stop everything this node runs: agents, terminals and the mesh.
    pub fn shutdown(&self) {
        // First: a quit is not a mid-session death — the active-turn flags stay set so the
        // relaunch offers those sessions (pb-20261111-22), and the bridge can tell the two apart.
        self.shutting_down.store(true, std::sync::atomic::Ordering::Relaxed);
        // First, so the children that die with the app are told apart from mid-session deaths.
        if let Some(bridge) = self.agent_message_bridge.get() {
            bridge.begin_shutdown();
        }
        self.code.stop_all();
        self.terminals.close_all();
        self.mesh.stop();
    }
}

fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env("PATCHBAY_LOG").unwrap_or_else(|_| "info".into())
}

pub fn init_tracing() {
    // A panic leaves a record in `<data dir>/logs/panic.log` even when the process aborts
    // from it (see `panic_log`); each entry point sets the data dir once it knows it.
    panic_log::install();
    tracing_subscriber::fmt().with_env_filter(log_filter()).init();
}

/// Like [`init_tracing`], but appends plain (no ANSI color) log lines to `path` instead of
/// writing to stdout. The Windows service has no console, so its log goes to a file in the data
/// folder. The file is created, and its folder made, if needed.
pub fn init_tracing_to_file(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct SharedFile(Arc<Mutex<std::fs::File>>);
    struct SharedFileWriter(Arc<Mutex<std::fs::File>>);
    impl std::io::Write for SharedFileWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).flush()
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedFile {
        type Writer = SharedFileWriter;
        fn make_writer(&'a self) -> Self::Writer {
            SharedFileWriter(self.0.clone())
        }
    }

    panic_log::install();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let writer = SharedFile(Arc::new(Mutex::new(file)));
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_ansi(false)
        .with_writer(writer)
        .init();
    Ok(())
}

#[cfg(feature = "desktop")]
pub use desktop::run;

pub use mesh::node::UiSink;

#[cfg(test)]
mod provider_sign_in_guard_tests {
    use super::*;

    /// The sign-in terminal streams the authorize link and the code prompt, and the status names the workspace:
    /// only the desktop window may use them, not Browser access, the CLI socket, or code off a command (mesh RPC).
    #[tokio::test]
    async fn provider_sign_in_is_for_the_desktop_window_only() {
        assert!(api::as_caller(api::Caller::Desktop, async { desktop_only() }).await.is_ok());
        for c in [api::Caller::Web, api::Caller::Socket] {
            assert!(api::as_caller(c, async { desktop_only() }).await.is_err(), "{c:?}");
        }
        assert!(desktop_only().is_err(), "off a command (mesh, scheduler)");
    }
}
