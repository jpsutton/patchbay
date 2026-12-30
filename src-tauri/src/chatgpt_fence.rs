//! The fence around a ChatGPT plan sign-in (pb-20261121-04, PR B2; design: docs/design/codex-login.md).
//!
//! In v1 a `ChatgptLogin` provider serves ONLY the own turns of a Code session that this computer's user started
//! from the Patchbay window. Two enforcement points:
//! (a) the prompt boundary (`code_prompt_as`, session creation, model switches) refuses with [`FENCED`];
//! (b) [`chatgpt_bearer`], the ONLY place in the app that turns a token into a `Bearer`, re-checks the same fence
//!     on every request and only then asks `Auth::access_token()`. A new prompt path therefore still gets no token.
//! Nothing here is cached per turn: the session row and the scheduler are re-read on every call, and a read
//! error refuses.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use patchbay_llm::{Bearer, ChatgptClient, Effort};
use sha2::{Digest, Sha256};

use crate::chatgpt_auth::{self, AuthError};
use crate::db::{AuthMode, Db};

/// Refused at either fence point. Says what happened, why, and what to do.
pub const FENCED: &str = "Not sent: a ChatGPT plan sign-in only runs sessions you start yourself in the Patchbay window on this computer. This session was started or prompted another way (another computer, a phone, a browser, the command line, an agent or a schedule). Start a new session in this window, or pick another model.";

/// Anything that is not a fenced session's own turn: titles, read-aloud rewrites, model lists, other agents.
pub const BACKGROUND: &str = "A ChatGPT plan sign-in is used only for your own turns in a Code session, not for background work such as titles, read-aloud rewrites or model lists. Pick another model for this in Settings.";

/// The session's stored model names a ChatGPT sign-in this window did not choose (a peer's synced change).
pub const MOVED: &str = "This session's model was changed outside this window. Choose the ChatGPT model again here to use your plan.";

/// A switch to a ChatGPT sign-in model while the session works (approved text).
pub const BUSY: &str = "Not switched: this session is working, and a ChatGPT plan sign-in must not take over a turn or queued messages that started on another model. Wait for it to finish or stop it, then switch.";

/// Chat (not a Code session) in v1.
pub const CHAT: &str = "A ChatGPT plan sign-in works only in Code sessions for now. Pick another model for Chat.";

/// A row synced from another computer, or a provider saved before signing in: no local registration.
fn not_signed_in() -> String {
    AuthError::NotSignedIn.to_string()
}

/// What a token comes from: `chatgpt_auth::Auth` in the app, a fake in tests.
#[async_trait]
pub trait AccessToken: Send + Sync {
    async fn access_token(&self) -> Result<String, AuthError>;
    /// Whether this registration has a stored sign-in on this computer.
    fn is_signed_in(&self) -> bool {
        false
    }
    /// Ends the sign-in on this computer (marker first, then revoke and delete). Fakes script it.
    async fn sign_out(&self) -> chatgpt_auth::SignOut {
        chatgpt_auth::SignOut { accepted: 0, unconfirmed: 0, local_failure: None }
    }
    /// Start a sign-in: bind the loopback listener and build the browser URL.
    async fn begin_sign_in(&self, _host_id: &str) -> Result<chatgpt_auth::SignIn, AuthError> {
        Err(AuthError::Storage("this sign-in source cannot sign in".into()))
    }
    /// Exchange the callback and store the sign-in; the verified account label, if any.
    async fn complete_sign_in(
        &self,
        _si: &chatgpt_auth::SignIn,
        _cb: chatgpt_auth::Callback,
    ) -> Result<Option<String>, AuthError> {
        Err(AuthError::Storage("this sign-in source cannot sign in".into()))
    }
}

#[async_trait]
impl<V: chatgpt_auth::Vault + 'static> AccessToken for chatgpt_auth::Auth<V> {
    async fn access_token(&self) -> Result<String, AuthError> {
        chatgpt_auth::Auth::access_token(self).await
    }
    fn is_signed_in(&self) -> bool {
        chatgpt_auth::Auth::is_signed_in(self)
    }
    async fn sign_out(&self) -> chatgpt_auth::SignOut {
        chatgpt_auth::Auth::sign_out(self).await
    }
    async fn begin_sign_in(&self, host_id: &str) -> Result<chatgpt_auth::SignIn, AuthError> {
        chatgpt_auth::Auth::begin_sign_in(self, host_id).await
    }
    async fn complete_sign_in(
        &self,
        si: &chatgpt_auth::SignIn,
        cb: chatgpt_auth::Callback,
    ) -> Result<Option<String>, AuthError> {
        chatgpt_auth::Auth::complete_sign_in(self, si, cb).await
    }
}

/// (provider id, model id, reasoning effort).
type ClientKey = (String, String, Option<Effort>);

/// The app's ChatGPT state for one data folder: ONE `Auth` per registration id, and one client per model.
#[derive(Default)]
pub struct Registry {
    auths: tokio::sync::Mutex<HashMap<String, Arc<dyn AccessToken>>>,
    clients: Mutex<std::collections::BTreeMap<ClientKey, Arc<ChatgptClient>>>,
    /// SHA-256 of the last token handed to each session, so a renewal after a 401 can tell a new token from the
    /// one just refused. Never the token itself.
    issued: Mutex<HashMap<String, [u8; 32]>>,
}

/// One registry per data folder (the data-folder lock gives one process per folder), so every session's agent
/// and every command of that app share the same `Auth` for a registration.
pub fn registry(data_dir: &Path) -> Arc<Registry> {
    static ALL: LazyLock<Mutex<HashMap<PathBuf, Arc<Registry>>>> = LazyLock::new(Default::default);
    ALL.lock().unwrap_or_else(|e| e.into_inner()).entry(data_dir.to_path_buf()).or_default().clone()
}

impl Registry {
    /// The `Auth` for `registration`, made once (behind one lock) by `make`.
    pub async fn auth<F, Fut>(&self, registration: &str, make: F) -> Result<Arc<dyn AccessToken>, AuthError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Arc<dyn AccessToken>, AuthError>>,
    {
        let mut map = self.auths.lock().await;
        if let Some(a) = map.get(registration) {
            return Ok(a.clone());
        }
        let a = make().await?;
        map.insert(registration.to_owned(), a.clone());
        Ok(a)
    }

    /// The `Auth` for `registration`, made once with this computer's OAuth endpoints (a test may install a fake).
    pub async fn auth_for(&self, registration: &str, data_dir: &Path) -> Result<Arc<dyn AccessToken>, AuthError> {
        let key = registration.to_owned();
        let (registration, data_dir) = (registration.to_owned(), data_dir.to_path_buf());
        self.auth(&key, || async move {
            let endpoints = chatgpt_auth::discover().await?;
            let auth = chatgpt_auth::Auth::new(chatgpt_auth::Keyring, registration.clone(), endpoints, data_dir);
            Ok(Arc::new(auth) as Arc<dyn AccessToken>)
        })
        .await
    }

    /// The long-lived client for `provider`'s `cfg.model` at `cfg.effort`.
    pub fn client(&self, provider: &str, cfg: &patchbay_llm::Config) -> Result<Arc<ChatgptClient>, String> {
        let key = (provider.to_owned(), cfg.model.clone(), cfg.effort);
        let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = map.get(&key) {
            return Ok(c.clone());
        }
        let c = Arc::new(ChatgptClient::new(cfg).map_err(|e| e.message)?);
        map.insert(key, c.clone());
        Ok(c)
    }
}

/// The per-session admission lock. A prompt holds it from its first check until the session's agent has taken it
/// (turn started, steered or queued); a switch to a ChatGPT model holds it across its busy check and the switch. So
/// no prompt admitted under another model can be running or waiting when a session moves onto a ChatGPT sign-in.
/// shortcut: one small entry per session id ever prompted, never removed; prune on session delete if it ever matters.
/// Held only until the agent has taken the prompt (its `Delivery` reply), never across a turn or a permission wait.
pub async fn admission(session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    admission_lock(session_id).lock_owned().await
}

/// For a switch: the lock if no prompt is being admitted right now, else `Err(BUSY)`. Never waits, so a switch
/// can neither hang behind a prompt nor deadlock with one.
pub fn try_admission(session_id: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, &'static str> {
    admission_lock(session_id).try_lock_owned().map_err(|_| BUSY)
}

fn admission_lock(session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(session_id.to_owned()).or_default().clone()
}

/// Why a ChatGPT plan sign-in may not serve `session_id` (always [`FENCED`]), or `None`. Re-read every time.
pub fn refuse(db: &Db, data_dir: &Path, session_id: &str) -> Option<&'static str> {
    // A read error or a missing row refuses.
    let Ok(Some((local_start, created_by, owner))) = db.chatgpt_provenance(session_id) else {
        return Some(FENCED);
    };
    // Only the Patchbay window's own create sets this, locally; nothing copies or syncs it.
    if !local_start {
        return Some(FENCED);
    }
    // Any creator at all: workers, desks, Task subagents, team seats, library roles.
    if created_by.is_some_and(|c| !c.is_empty()) {
        return Some(FENCED);
    }
    // A phone (through a gateway) owns it.
    if owner.is_some() {
        return Some(FENCED);
    }
    // Scheduled or unattended (is_run_session answers true when it cannot tell).
    if crate::scheduler::is_run_session(db, session_id) || crate::scheduler::is_unattended(db, session_id) {
        return Some(FENCED);
    }
    // Any team membership, and any error reading the teams database, refuses.
    let member = crate::teams::TeamsDb::open(data_dir).and_then(|t| t.membership(session_id));
    if !matches!(member, Ok(None)) {
        return Some(FENCED);
    }
    None
}

/// Whether `model_ref` is served by a ChatGPT sign-in provider. A read error counts as yes (fail closed).
pub fn model_is_chatgpt(db: &Db, model_ref: &str) -> bool {
    let Ok(model) = db.get_model(model_ref) else { return true };
    let Some(model) = model else { return false };
    match db.get_provider(&model.provider_id) {
        Ok(p) => p.is_some_and(|(p, _)| p.auth_mode == AuthMode::ChatgptLogin),
        Err(_) => true,
    }
}

/// Whether the session runs on a ChatGPT sign-in model now. A read error counts as yes (fail closed).
fn session_on_chatgpt(db: &Db, session_id: &str) -> bool {
    match db.get_code_session(session_id) {
        Ok(s) => s.and_then(|s| s.model_ref).is_some_and(|r| model_is_chatgpt(db, &r)),
        Err(_) => true,
    }
}

/// Point (a): a prompt (new, steered, queued, resumed) to a session on a ChatGPT sign-in. Only this computer's
/// user at the Patchbay window (`origin` is this node AND the command came from the desktop window), into a
/// session that passes [`refuse`].
pub fn refuse_prompt(db: &Db, data_dir: &Path, session_id: &str, origin: &str, own_node: &str) -> Option<&'static str> {
    if !session_on_chatgpt(db, session_id) {
        return None;
    }
    if origin != own_node || crate::api::caller() != Some(crate::api::Caller::Desktop) {
        return Some(FENCED);
    }
    refuse(db, data_dir, session_id)
}

/// Point (a) for a provider or model switch TO a ChatGPT sign-in model: same rule as a prompt, and never while the
/// session works (`busy`, read under [`admission`]).
pub fn refuse_switch(db: &Db, data_dir: &Path, session_id: &str, model_ref: &str, busy: bool) -> Option<&'static str> {
    if !model_is_chatgpt(db, model_ref) {
        return None;
    }
    if crate::api::caller() != Some(crate::api::Caller::Desktop) {
        return Some(FENCED);
    }
    if let Some(why) = refuse(db, data_dir, session_id) {
        return Some(why);
    }
    busy.then_some(BUSY)
}

/// After a switch through this window (it passed [`refuse_switch`]) or to any other model: remember the ChatGPT model
/// chosen here, or forget it. The one writer of `chatgpt_model_ref` besides the window's create.
pub fn record_switch(db: &Db, session_id: &str, model_ref: &str) -> anyhow::Result<()> {
    db.set_chatgpt_model_ref(session_id, model_is_chatgpt(db, model_ref).then_some(model_ref))
}

/// The credential choke point: the fence, THEN `Auth::access_token()`, THEN the one `Bearer::new` in the app.
/// `provider_id` is re-read too: a provider that is no longer a ChatGPT sign-in, or has no registration on this
/// computer, gets nothing. `after_401`: the last token was refused; only a different (renewed) one is given.
pub async fn chatgpt_bearer(
    registry: &Registry,
    db: &Db,
    data_dir: &Path,
    session_id: &str,
    model_ref: &str,
    after_401: bool,
) -> Result<Bearer, String> {
    if let Some(why) = refuse(db, data_dir, session_id) {
        return Err(why.to_owned());
    }
    // Before any token is read or renewed: the model served is the ChatGPT model THIS window chose and the session's
    // stored model (point (a) admitted its prompts under it), both from one read.
    served_as_chosen(db, session_id, model_ref)?;
    let model = db.get_model(model_ref).map_err(|_| FENCED.to_owned())?.ok_or_else(not_signed_in)?;
    let provider_id = model.provider_id.as_str();
    let (provider, _) = db.get_provider(provider_id).map_err(|_| FENCED.to_owned())?.ok_or_else(not_signed_in)?;
    if provider.auth_mode != AuthMode::ChatgptLogin {
        return Err(not_signed_in());
    }
    let registration = db.chatgpt_registration(provider_id).map_err(|_| FENCED.to_owned())?.ok_or_else(not_signed_in)?;
    let auth = registry.auth_for(&registration, data_dir).await.map_err(|e| e.to_string())?;
    let token = auth.access_token().await.map_err(|e| e.to_string())?;
    // A peer's change that landed while the token was fetched: the token is dropped unused.
    served_as_chosen(db, session_id, model_ref)?;
    let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    {
        let mut issued = registry.issued.lock().unwrap_or_else(|e| e.into_inner());
        // No renewal happened (same token, or earliest_refresh_at not reached): sign in again, no retry.
        if after_401 && issued.get(session_id) == Some(&digest) {
            return Err(AuthError::SignInAgain.to_string());
        }
        issued.insert(session_id.to_owned(), digest);
    }
    issue(&token)
}

/// The one place a token becomes a `Bearer` (a static guard pins this).
fn issue(token: &str) -> Result<Bearer, String> {
    Bearer::new(token).map_err(|e| e.message)
}

/// The credential for a model list of `provider_id`: no session, so no fence and no `issued` digest (it must not
/// poison a session's 401 retry). Only the desktop window's own list command calls this.
#[cfg(feature = "desktop")]
pub async fn chatgpt_bearer_for_discovery(registry: &Registry, db: &Db, data_dir: &Path, provider_id: &str) -> Result<Bearer, String> {
    let (provider, _) = db.get_provider(provider_id).map_err(|_| FENCED.to_owned())?.ok_or_else(not_signed_in)?;
    if provider.auth_mode != AuthMode::ChatgptLogin {
        return Err(not_signed_in());
    }
    let registration = db.chatgpt_registration(provider_id).map_err(|_| FENCED.to_owned())?.ok_or_else(not_signed_in)?;
    let auth = registry.auth_for(&registration, data_dir).await.map_err(|e| e.to_string())?;
    let token = auth.access_token().await.map_err(|e| e.to_string())?;
    issue(&token)
}

/// The window's ChatGPT choice and the stored model, read together (one query), against the model served.
fn served_as_chosen(db: &Db, session_id: &str, model_ref: &str) -> Result<(), String> {
    let (chosen, stored) = db.chatgpt_models(session_id).map_err(|_| FENCED.to_owned())?.ok_or_else(|| FENCED.to_owned())?;
    if chosen.as_deref() != Some(model_ref) {
        return Err(MOVED.to_owned());
    }
    if stored.as_deref() != Some(model_ref) {
        return Err(FENCED.to_owned());
    }
    Ok(())
}

/// Ends `provider_id`'s ChatGPT sign-in on this computer before its row is deleted (A4). `None` when the row is not
/// a ChatGPT sign-in or has no registration here. A mesh peer's delete calls the same path for the local row.
pub async fn sign_out_provider(
    registry: &Registry,
    db: &Db,
    data_dir: &Path,
    provider_id: &str,
) -> Result<Option<chatgpt_auth::SignOut>, String> {
    let (provider, _) = db.get_provider(provider_id).map_err(|e| e.to_string())?.ok_or_else(|| "provider not found".to_owned())?;
    if provider.auth_mode != AuthMode::ChatgptLogin {
        return Ok(None);
    }
    let Some(registration) = db.chatgpt_registration(provider_id).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let auth = registry.auth_for(&registration, data_dir).await.map_err(|e| e.to_string())?;
    Ok(Some(auth.sign_out().await))
}

/// After a synced provider delete: end each captured registration's sign-in whose row is now gone (A4). A row that
/// still exists (a concurrent local re-create) is left alone. Runs off the apply path; a failure is logged, never silent.
pub async fn sign_out_deleted_registrations(db: &Db, data_dir: &Path, deleted: Vec<(String, String)>) {
    let registry = registry(data_dir);
    for (provider_id, registration) in deleted {
        if db.get_provider(&provider_id).ok().flatten().is_some() {
            continue;
        }
        let auth = match registry.auth_for(&registration, data_dir).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("ChatGPT sign-out after a synced provider delete could not run: {e}");
                continue;
            }
        };
        let out = auth.sign_out().await;
        if out.unconfirmed > 0 || out.local_failure.is_some() {
            tracing::warn!("ChatGPT sign-out after a synced provider delete: {}", out.message());
        }
    }
}

/// The agent's per-request credential for one session and provider.
pub struct FenceSource {
    pub registry: Arc<Registry>,
    pub db: Arc<Db>,
    pub data_dir: PathBuf,
    pub session_id: String,
    pub model_ref: String,
}

#[async_trait]
impl patchbay_agent::BearerSource for FenceSource {
    async fn bearer(&self, after_401: bool) -> Result<Bearer, String> {
        chatgpt_bearer(&self.registry, &self.db, &self.data_dir, &self.session_id, &self.model_ref, after_401).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{self, Caller};
    use crate::db::{CodeSession, Model, Provider, ProviderKind};
    use patchbay_agent::Host as _;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const REG: &str = "reg-fake-1";
    const CG_MODEL: &str = "m-cg";
    const KEY_MODEL: &str = "m-key";

    struct Fx {
        dir: crate::test_support::TestDir,
        state: crate::AppState,
    }

    /// A ChatGPT sign-in provider bound to a fake local registration, and an API-key provider. No keyring, no network.
    fn fixture(name: &str) -> Fx {
        let dir = crate::test_support::TestDir::new("pb", name);
        std::fs::create_dir_all(&dir).unwrap();
        let state = crate::open_state(dir.to_path_buf(), Arc::new(|_: &str, _: serde_json::Value| {})).unwrap();
        let db = &state.db;
        for (id, mode) in [("p-cg", AuthMode::ChatgptLogin), ("p-key", AuthMode::ApiKey)] {
            let p = Provider {
                id: id.into(),
                name: id.into(),
                kind: ProviderKind::OpenaiResponses,
                base_url: "https://api.openai.com/v1".into(),
                has_key: false,
                auth_mode: mode,
                claude_config_dir: None,
                grok_home: None,
                gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            };
            db.upsert_provider(&p, None).unwrap();
        }
        db.set_chatgpt_registration("p-cg", Some(REG)).unwrap();
        for (id, provider) in [(CG_MODEL, "p-cg"), (KEY_MODEL, "p-key")] {
            let m = Model {
                id: id.into(),
                provider_id: provider.into(),
                model_id: "gpt-x".into(),
                display_name: id.into(),
                vision: false,
                context_window: None,
                params: Default::default(),
                params_error: None,
            };
            db.upsert_model(&m).unwrap();
        }
        Fx { dir, state }
    }

    impl Fx {
        fn cwd(&self) -> String {
            self.dir.to_string_lossy().into_owned()
        }

        async fn create(&self, caller: Caller, model: &str) -> Result<CodeSession, String> {
            let args = json!({ "cwd": self.cwd(), "modelRef": model, "agent": "patchbay" });
            let chans: api::ChanFactory = Arc::new(|_| None);
            let v = api::call(&self.state, caller, "create_code_session", args, &chans).await.map_err(|e| e.0)?;
            Ok(self.state.db.get_code_session(v["id"].as_str().unwrap()).unwrap().unwrap())
        }

        /// A session the user started in the window, on the ChatGPT model.
        async fn local(&self) -> CodeSession {
            self.create(Caller::Desktop, CG_MODEL).await.unwrap()
        }

        fn refuse(&self, id: &str) -> Option<&'static str> {
            refuse(&self.state.db, &self.state.data_dir, id)
        }

        fn open_run(&self, session: &str) {
            self.state
                .db
                .with_conn(|c| {
                    c.execute_batch("PRAGMA foreign_keys = OFF")?;
                    c.execute(
                        "INSERT INTO scheduled_runs (id, task_id, scheduled_for, state, session_id) VALUES ('run-1', 'task-1', 0, 'running', ?1)",
                        [session],
                    )?;
                    c.execute_batch("PRAGMA foreign_keys = ON")
                })
                .unwrap();
        }
    }

    /// A token source that counts calls and hands out the scripted tokens in order (the last repeats).
    struct Fake {
        tokens: Vec<Result<String, AuthError>>,
        calls: AtomicUsize,
    }

    fn fake(tokens: Vec<Result<String, AuthError>>) -> Arc<Fake> {
        Arc::new(Fake { tokens, calls: AtomicUsize::new(0) })
    }

    #[async_trait]
    impl AccessToken for Fake {
        async fn access_token(&self) -> Result<String, AuthError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.tokens[n.min(self.tokens.len() - 1)] {
                Ok(t) => Ok(t.clone()),
                Err(e) => Err(match e {
                    AuthError::SignInAgain => AuthError::SignInAgain,
                    AuthError::PlanRemoved => AuthError::PlanRemoved,
                    AuthError::TooEarly => AuthError::TooEarly,
                    AuthError::NotPersisted => AuthError::NotPersisted,
                    AuthError::TooManyUnrevoked => AuthError::TooManyUnrevoked,
                    _ => AuthError::NotSignedIn,
                }),
            }
        }
    }

    /// Install `f` as the one `Auth` for the fixture's registration.
    async fn install(fx: &Fx, f: Arc<Fake>) {
        let reg = registry(&fx.state.data_dir);
        let got = reg.auth(REG, || async { Ok(f.clone() as Arc<dyn AccessToken>) }).await.unwrap();
        assert!(Arc::ptr_eq(&got, &(f as Arc<dyn AccessToken>)), "installed before any real lookup");
    }

    async fn bearer(fx: &Fx, session: &str, after_401: bool) -> Result<(), String> {
        let reg = registry(&fx.state.data_dir);
        chatgpt_bearer(&reg, &fx.state.db, &fx.state.data_dir, session, CG_MODEL, after_401).await.map(drop)
    }

    // ---- AC2: one Auth per registration ----

    #[tokio::test]
    async fn one_auth_per_registration() {
        let reg = Registry::default();
        let made = AtomicUsize::new(0);
        let make = || async {
            made.fetch_add(1, Ordering::SeqCst);
            Ok(fake(vec![Ok("t".into())]) as Arc<dyn AccessToken>)
        };
        let a = reg.auth("r1", make).await.unwrap();
        let b = reg.auth("r1", make).await.unwrap();
        assert!(Arc::ptr_eq(&a, &b), "two lookups, one instance");
        assert_eq!(made.load(Ordering::SeqCst), 1);
        let c = reg.auth("r2", make).await.unwrap();
        assert!(!Arc::ptr_eq(&a, &c), "another registration, another instance");
        assert!(Arc::ptr_eq(&registry(Path::new("/x")), &registry(Path::new("/x"))), "one registry per data folder");
    }

    // ---- D1: the local-start marker ----

    #[tokio::test]
    async fn only_the_windows_own_create_marks_a_session() {
        let fx = fixture("cg-marker");
        let db = &fx.state.db;
        let desk = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap();
        assert!(db.chatgpt_provenance(&desk.id).unwrap().unwrap().0, "the window's create");
        for caller in [Caller::Web, Caller::Socket] {
            let s = fx.create(caller, KEY_MODEL).await.unwrap();
            assert!(!db.chatgpt_provenance(&s.id).unwrap().unwrap().0, "{caller:?}");
            assert_eq!(fx.create(caller, CG_MODEL).await.unwrap_err(), FENCED, "{caller:?} on the ChatGPT model");
        }
        // A phone or another computer, through the gateway; and every internal path (fork, import, role swap, teams).
        let g = crate::gateway::create_local(&fx.state, &json!({ "cwd": fx.cwd() })).unwrap();
        assert!(!db.chatgpt_provenance(&g.id).unwrap().unwrap().0, "mesh/gateway create");
        assert_eq!(
            crate::gateway::create_local(&fx.state, &json!({ "cwd": fx.cwd(), "modelRef": CG_MODEL })).unwrap_err().to_string(),
            FENCED
        );
        let internal = crate::create_code_session_local(&fx.state, &fx.cwd(), None, None, None).unwrap();
        assert!(!db.chatgpt_provenance(&internal.id).unwrap().unwrap().0, "internal create");
        // A session made before this column existed, or copied (fork, import): the plain insert.
        let old = db.create_code_session(&fx.cwd(), Some(CG_MODEL), "patchbay", "default").unwrap();
        assert_eq!(fx.refuse(&old.id), Some(FENCED), "pre-PR / forked / imported session");
        assert_eq!(fx.refuse(&desk.id), None, "control: the window's own session");
    }

    /// The marker is written by the create INSERT only, and the window's ChatGPT model choice only by that INSERT and
    /// `record_switch` after the window's switch paths: nothing else in the app writes either.
    #[test]
    fn nothing_else_sets_the_marker() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut hits = Vec::new();
        for e in walk(&root) {
            let text = std::fs::read_to_string(&e).unwrap();
            let rel = e.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            for needle in ["chatgpt_local_start", "create_code_session_marked(", "SET chatgpt_model_ref", "set_chatgpt_model_ref(", "record_switch("] {
                if rel != "chatgpt_fence.rs" && rel != "mesh/sync.rs" {
                    hits.extend(std::iter::repeat_n(format!("{rel}:{needle}"), text.matches(needle).count()));
                }
            }
        }
        hits.sort();
        assert_eq!(
            hits,
            [
                "db.rs:SET chatgpt_model_ref",
                "db.rs:chatgpt_local_start",
                "db.rs:chatgpt_local_start",
                "db.rs:chatgpt_local_start",
                "db.rs:chatgpt_local_start",
                "db.rs:create_code_session_marked(",
                "db.rs:create_code_session_marked(",
                "db.rs:set_chatgpt_model_ref(",
                // The window's switch paths: update_code_session, code_set_model_local (x2), code_set_agent_local.
                "lib.rs:create_code_session_marked(",
                "lib.rs:record_switch(",
                "lib.rs:record_switch(",
                "lib.rs:record_switch(",
                "lib.rs:record_switch(",
            ]
        );
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
        out
    }

    // ---- AC7: the fence, one case each, re-read per call ----

    #[tokio::test]
    async fn fence_refuses_each_provenance_and_rereads_it() {
        let fx = fixture("cg-fence");
        let db = &fx.state.db;
        let control = fx.local().await;
        assert_eq!(fx.refuse(&control.id), None, "control");

        let s = fx.local().await;
        db.set_code_session_created_by(&s.id, "desk-1").unwrap();
        assert_eq!(fx.refuse(&s.id), Some(FENCED), "created_by set");

        let s = fx.local().await;
        db.set_code_session_owner(&s.id, &crate::gateway::owner_key("phone-1")).unwrap();
        assert_eq!(fx.refuse(&s.id), Some(FENCED), "phone gateway");

        let s = fx.local().await;
        assert_eq!(fx.refuse(&s.id), None);
        fx.open_run(&s.id);
        assert_eq!(fx.refuse(&s.id), Some(FENCED), "a run opened on it after launch: re-read, refused");

        assert_eq!(fx.refuse("no-such-session"), Some(FENCED), "missing row");
    }

    #[tokio::test]
    async fn fence_refuses_a_team_seat() {
        let fx = fixture("cg-team");
        let s = fx.local().await;
        assert_eq!(fx.refuse(&s.id), None);
        let t = crate::teams::TeamsDb::open(&fx.state.data_dir).unwrap();
        let team = t
            .create_team(crate::teams::NewTeam {
                template_id: "builtin-tiered-desk".into(),
                slug: "cg".into(),
                cwd: fx.cwd(),
                id_prefix: Some("CG".into()),
                pr_base: None,
                worktree_root: None,
                project_rules: None,
                export_dir: None,
            })
            .unwrap();
        t.attach(&team.id, &s.id, "advisor").unwrap();
        assert_eq!(fx.refuse(&s.id), Some(FENCED), "a team seat, even one the window started");
    }

    /// A browser's prompt caught mid-admission (on the API-key model) holds the switch off: no TOCTOU between the busy
    /// check and the switch.
    #[tokio::test]
    async fn a_prompt_being_admitted_holds_off_the_switch() {
        let fx = fixture("cg-switch-race");
        let chans: api::ChanFactory = Arc::new(|_| None);
        let own = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap();
        let mut rx = fx.state.code.attach_test_agent(&own.id);
        let (reached, release) = crate::hold_next_in("prompt", &fx.state.data_dir);
        let (state, id, c) = (fx.state.clone(), own.id.clone(), chans.clone());
        let web = tokio::spawn(async move {
            let args = json!({ "id": id, "text": "from a browser", "attachmentIds": [], "promptId": "w1" });
            api::call(&state, Caller::Web, "code_prompt", args, &c).await
        });
        reached.notified().await;
        let switch = api::call(&fx.state, Caller::Desktop, "update_code_session", json!({ "id": own.id, "modelRef": CG_MODEL }), &chans);
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), switch).await.expect("refused, not hung");
        assert_eq!(r.unwrap_err().0, BUSY);
        release.notify_one();
        drop(rx.recv().await);
        let _ = web.await;
        assert_eq!(fx.state.db.get_code_session(&own.id).unwrap().unwrap().model_ref.as_deref(), Some(KEY_MODEL));
    }

    #[tokio::test]
    async fn an_unreadable_teams_database_refuses() {
        let fx = fixture("cg-team-broken");
        let s = fx.local().await;
        let broken = fx.dir.join("broken");
        std::fs::create_dir_all(broken.join("teams.db")).unwrap();
        assert_eq!(refuse(&fx.state.db, &broken, &s.id), Some(FENCED));
    }

    /// The switch to a ChatGPT model: never while the session works, never behind (or deadlocked with) a prompt being
    /// admitted, and the agent's own loop re-checks (`exclusive`). Afterwards other senders are refused.
    #[tokio::test]
    async fn a_switch_to_chatgpt_waits_for_an_idle_session() {
        let fx = fixture("cg-switch-busy");
        let chans: api::ChanFactory = Arc::new(|_| None);
        let own = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap();
        let mut rx = fx.state.code.attach_test_agent(&own.id);
        let soon = std::time::Duration::from_secs(5);
        // Bounded: a switch that reached the (silent) test agent instead of being refused fails instead of hanging.
        let switch = || async {
            let call = api::call(&fx.state, Caller::Desktop, "update_code_session", json!({ "id": own.id, "modelRef": CG_MODEL }), &chans);
            tokio::time::timeout(soon, call).await.unwrap_or_else(|_| Err(crate::CmdError("hung: not refused".into())))
        };

        fx.state.code.set_busy(&own.id, true);
        assert_eq!(switch().await.unwrap_err().0, BUSY, "a running turn");
        fx.state.code.set_busy(&own.id, false);

        let (tx, _keep) = tokio::sync::oneshot::channel();
        let pending = crate::code::acp::PendingPermission { session_id: own.id.clone(), target_session_id: None, local_human_only: false, offered: vec![], tx };
        fx.state.code.pending.lock().unwrap().insert("perm-1".into(), pending);
        assert_eq!(switch().await.unwrap_err().0, BUSY, "a pending permission");
        fx.state.code.pending.lock().unwrap().clear();

        let admitting = admission(&own.id).await;
        assert_eq!(switch().await.unwrap_err().0, BUSY, "a prompt being admitted");
        // A stop is never held up by a prompt being admitted.
        tokio::time::timeout(soon, api::call(&fx.state, Caller::Desktop, "code_cancel", json!({ "id": own.id }), &chans))
            .await
            .expect("not blocked")
            .unwrap();
        drop(admitting);

        // The running agent is told to switch only if idle, by its own loop.
        let key = crate::code::grok_config::model_key(CG_MODEL);
        let call = api::call(&fx.state, Caller::Desktop, "code_set_model", json!({ "id": own.id, "modelId": key }), &chans);
        let agent = async {
            loop {
                match rx.recv().await.unwrap() {
                    crate::code::acp::AgentCmd::SetModel { exclusive, reply, .. } => {
                        assert!(exclusive, "a switch to ChatGPT is exclusive");
                        let _ = reply.send(Ok(()));
                        break;
                    }
                    _ => continue,
                }
            }
        };
        // Bounded: a switch that never reaches the agent's loop fails instead of hanging.
        let (r, asked) = tokio::join!(call, tokio::time::timeout(soon, agent));
        assert!(asked.is_ok(), "the switch must reach the agent's own loop");
        r.unwrap();
        assert_eq!(fx.state.db.get_code_session(&own.id).unwrap().unwrap().model_ref.as_deref(), Some(CG_MODEL));

        // Back on the API-key model, the idle agent still holds a queued prompt (a peer message kept after a stopped
        // turn): its own loop refuses the session-update switch, and the row keeps its model.
        fx.state.db.update_code_session(&own.id, None, None, Some(KEY_MODEL)).unwrap();
        let call = switch();
        let agent = async {
            loop {
                if let crate::code::acp::AgentCmd::SetModel { exclusive, reply, .. } = rx.recv().await.unwrap() {
                    assert!(exclusive);
                    let _ = reply.send(Err(anyhow::anyhow!(BUSY)));
                    break;
                }
            }
        };
        // Bounded: a switch that never reaches the agent's loop fails instead of hanging.
        let (r, asked) = tokio::join!(call, tokio::time::timeout(soon, agent));
        assert!(asked.is_ok(), "the switch must reach the agent's own loop");
        assert_eq!(r.unwrap_err().0, BUSY, "the session-update path asks the agent's loop");
        assert_eq!(fx.state.db.get_code_session(&own.id).unwrap().unwrap().model_ref.as_deref(), Some(KEY_MODEL));
        fx.state.db.update_code_session(&own.id, None, None, Some(CG_MODEL)).unwrap();

        // Now on ChatGPT: a browser's or the CLI's prompt, steered or queued, is refused at acceptance.
        for caller in [Caller::Web, Caller::Socket] {
            for force in [false, true] {
                let args = json!({ "id": own.id, "text": "hi", "attachmentIds": [], "promptId": "p2", "force": force });
                assert_eq!(api::call(&fx.state, caller, "code_prompt", args, &chans).await.unwrap_err().0, FENCED, "{caller:?}");
            }
        }
    }

    // ---- point (a): prompts and switches ----

    #[tokio::test]
    async fn prompt_boundary_refuses_every_other_sender() {
        let fx = fixture("cg-prompt");
        let (db, dir, me) = (&fx.state.db, &fx.state.data_dir, fx.state.mesh.node_id().to_owned());
        let s = fx.local().await;
        let ok = api::as_caller(Caller::Desktop, async { refuse_prompt(db, dir, &s.id, &me, &me) }).await;
        assert_eq!(ok, None, "control: the window, this node");
        for caller in [Caller::Web, Caller::Socket] {
            assert_eq!(api::as_caller(caller, async { refuse_prompt(db, dir, &s.id, &me, &me) }).await, Some(FENCED), "{caller:?}");
        }
        assert_eq!(refuse_prompt(db, dir, &s.id, &me, &me), Some(FENCED), "no command at all (spawned, scheduler, teams)");
        for origin in ["peer-node", "phone-1", "agent:n:desk", "scheduled:t:r"] {
            let r = api::as_caller(Caller::Desktop, async { refuse_prompt(db, dir, &s.id, origin, &me) }).await;
            assert_eq!(r, Some(FENCED), "origin-stamped / forwarded {origin}");
        }
        // The real entry: a forwarded mesh prompt (steered or queued alike) into a local ChatGPT session.
        for force in [false, true] {
            let e = crate::code_prompt_as(&fx.state, s.id.clone(), "hi".into(), vec![], vec![], "peer-node".into(), None, force, false, None)
                .await
                .unwrap_err();
            assert_eq!(e.to_string(), FENCED, "forwarded, force={force}");
        }
        // Through the command layer: a browser and the CLI are refused before anything starts.
        let chans: api::ChanFactory = Arc::new(|_| None);
        for caller in [Caller::Web, Caller::Socket] {
            for force in [false, true] {
                let args = json!({ "id": s.id, "text": "hi", "attachmentIds": [], "promptId": "p1", "force": force });
                let e = api::call(&fx.state, caller, "code_prompt", args, &chans).await.unwrap_err();
                assert_eq!(e.0, FENCED, "{caller:?} force={force}");
            }
        }
        // A non-ChatGPT session is untouched by this fence.
        let k = fx.create(Caller::Web, KEY_MODEL).await.unwrap();
        assert_eq!(refuse_prompt(db, dir, &k.id, "peer-node", &me), None);
    }

    #[tokio::test]
    async fn switching_to_chatgpt_is_fenced() {
        let fx = fixture("cg-switch");
        let chans: api::ChanFactory = Arc::new(|_| None);
        let key = crate::code::grok_config::model_key(CG_MODEL);
        // A fenced session (an agent made it) on an API-key model cannot switch to the ChatGPT one, even from the window.
        let s = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap();
        fx.state.db.set_code_session_created_by(&s.id, "desk-1").unwrap();
        for (cmd, args) in [
            ("code_set_model", json!({ "id": s.id, "modelId": key })),
            ("update_code_session", json!({ "id": s.id, "modelRef": CG_MODEL })),
            ("code_set_agent", json!({ "id": s.id, "agent": "opencode", "modelRef": CG_MODEL })),
        ] {
            let e = api::call(&fx.state, Caller::Desktop, cmd, args, &chans).await.unwrap_err();
            assert_eq!(e.0, FENCED, "{cmd}");
        }
        // A browser cannot switch even the window's own session.
        let own = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap();
        let e = api::call(&fx.state, Caller::Web, "update_code_session", json!({ "id": own.id, "modelRef": CG_MODEL }), &chans)
            .await
            .unwrap_err();
        assert_eq!(e.0, FENCED);
        // A peer's mesh `code.set_model` (no command caller).
        let e = crate::code_set_model_local(&fx.state, &own.id, key.clone()).await.unwrap_err();
        assert_eq!(e.to_string(), FENCED);
        // Control: the window switches its own session.
        api::call(&fx.state, Caller::Desktop, "update_code_session", json!({ "id": own.id, "modelRef": CG_MODEL }), &chans).await.unwrap();
        assert_eq!(fx.state.db.get_code_session(&own.id).unwrap().unwrap().model_ref.as_deref(), Some(CG_MODEL));
    }

    /// Deleting a model with a ChatGPT replacement: each session here passes the fence and is recorded, stopped and
    /// archived ones too; a fenced or a remote one keeps the model (pb-20261223-05).
    #[tokio::test]
    async fn delete_model_moves_sessions_to_chatgpt_only_through_the_fence() {
        let fx = fixture("cg-delete-model");
        let db = &fx.state.db;
        let chans: api::ChanFactory = Arc::new(|_| None);
        let delete = || api::call(&fx.state, Caller::Desktop, "delete_model", json!({ "id": KEY_MODEL, "replacementId": CG_MODEL }), &chans);
        let stopped = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap().id;
        let archived = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap().id;
        db.set_code_session_archived(&archived, true).unwrap();
        let on_key = Some((None, Some(KEY_MODEL.to_owned())));
        let unchanged = |why: &str| {
            assert!(db.get_model(KEY_MODEL).unwrap().is_some(), "{why}");
            assert_eq!(db.chatgpt_models(&stopped).unwrap(), on_key, "{why}");
            assert_eq!(db.chatgpt_models(&archived).unwrap(), on_key, "{why}");
        };

        // An agent made this one.
        let fenced = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap().id;
        db.set_code_session_created_by(&fenced, "desk-1").unwrap();
        db.set_code_session_archived(&fenced, true).unwrap();
        let e = delete().await.unwrap_err().0;
        assert!(e.contains(FENCED) && e.contains(&fenced), "{e}");
        unchanged("fenced");
        db.delete_code_session(&fenced).unwrap();

        // Another computer hosts this one, archived or not.
        let far = fx.create(Caller::Desktop, KEY_MODEL).await.unwrap().id;
        db.with_conn(|c| c.execute("UPDATE code_sessions SET host_node = 'far-node' WHERE id = ?1", [&far])).unwrap();
        for archive in [false, true] {
            db.set_code_session_archived(&far, archive).unwrap();
            let e = delete().await.unwrap_err().0;
            assert!(e.contains("ChatGPT") && e.contains("far-node") && e.contains(&far) && !e.contains(&stopped), "{e}");
            unchanged("remote");
        }
        db.delete_code_session(&far).unwrap();

        // Working: refused by the busy check, whatever was already moved goes back.
        let _rx = fx.state.code.attach_test_agent(&stopped);
        fx.state.code.set_busy(&stopped, true);
        let e = delete().await.unwrap_err().0;
        assert!(e.contains(BUSY), "{e}");
        unchanged("busy");
        fx.state.code.set_busy(&stopped, false);
        drop(_rx);

        delete().await.unwrap();
        assert!(db.get_model(KEY_MODEL).unwrap().is_none());
        for id in [&stopped, &archived] {
            assert_eq!(db.chatgpt_models(id).unwrap(), Some((Some(CG_MODEL.into()), Some(CG_MODEL.into()))));
        }
    }

    // ---- point (b): the credential choke point ----

    #[tokio::test]
    async fn choke_point_fences_before_the_token_and_never_falls_back() {
        let fx = fixture("cg-bearer");
        let f = fake(vec![Ok("tok-1".into())]);
        install(&fx, f.clone()).await;
        let s = fx.local().await;
        bearer(&fx, &s.id, false).await.unwrap();
        assert_eq!(f.calls.load(Ordering::SeqCst), 1, "control: one token per request");

        let fenced = fx.local().await;
        fx.state.db.set_code_session_created_by(&fenced.id, "w").unwrap();
        assert_eq!(bearer(&fx, &fenced.id, false).await.unwrap_err(), FENCED);
        assert_eq!(f.calls.load(Ordering::SeqCst), 1, "a fenced session never reaches the token");

        // Background callers have no session: nothing can be asked without one.
        assert_eq!(bearer(&fx, "", false).await.unwrap_err(), FENCED);

        // The stored model must be the one served (the agent kept an older model after the row changed).
        fx.state.db.update_code_session(&s.id, None, None, Some(KEY_MODEL)).unwrap();
        assert_eq!(bearer(&fx, &s.id, false).await.unwrap_err(), FENCED);
        fx.state.db.update_code_session(&s.id, None, None, Some(CG_MODEL)).unwrap();

        // A row synced from another computer has no local registration: not signed in here.
        fx.state.db.set_chatgpt_registration("p-cg", None).unwrap();
        assert_eq!(bearer(&fx, &s.id, false).await.unwrap_err(), AuthError::NotSignedIn.to_string());
        fx.state.db.set_chatgpt_registration("p-cg", Some(REG)).unwrap();
    }

    #[tokio::test]
    async fn auth_errors_fail_with_their_own_text_even_with_an_api_key_stored() {
        let fx = fixture("cg-nofallback");
        let s = fx.local().await;
        // A stale inline key on the row must never stand in.
        fx.state.db.with_conn(|c| c.execute("UPDATE providers SET inline_key = 'sk-stale' WHERE id = 'p-cg'", [])).unwrap();
        for e in [AuthError::SignInAgain, AuthError::PlanRemoved, AuthError::TooEarly, AuthError::NotPersisted, AuthError::TooManyUnrevoked] {
            let text = e.to_string();
            let reg = Registry::default();
            let f = fake(vec![Err(e)]);
            reg.auth(REG, || async { Ok(f.clone() as Arc<dyn AccessToken>) }).await.unwrap();
            let got = chatgpt_bearer(&reg, &fx.state.db, &fx.state.data_dir, &s.id, CG_MODEL, false).await.unwrap_err();
            assert_eq!(got, text);
        }
        // And the generic path never yields a key for it.
        let mut r = crate::providers::resolve(&fx.state.db, CG_MODEL).unwrap();
        assert_eq!(r.key, None);
        assert_eq!(crate::providers::ensure_token(&mut r).await.unwrap_err().to_string(), BACKGROUND);
        assert_eq!(r.key, None);
    }

    #[tokio::test]
    async fn after_a_401_only_a_renewed_token_is_given() {
        let fx = fixture("cg-401");
        let s = fx.local().await;
        let reg = Registry::default();
        let f = fake(vec![Ok("tok-1".into()), Ok("tok-1".into()), Ok("tok-2".into())]);
        reg.auth(REG, || async { Ok(f.clone() as Arc<dyn AccessToken>) }).await.unwrap();
        let b = |after| chatgpt_bearer(&reg, &fx.state.db, &fx.state.data_dir, &s.id, CG_MODEL, after);
        b(false).await.unwrap();
        assert_eq!(b(true).await.unwrap_err(), AuthError::SignInAgain.to_string(), "same token after a 401");
        b(true).await.unwrap();
    }

    // ---- AC8 and D3: background and Chat ----

    #[tokio::test]
    async fn background_and_chat_never_use_it() {
        let fx = fixture("cg-background");
        let db = &fx.state.db;
        let s = fx.local().await;
        let e = crate::code::titles::generate(db, &s, "a conversation".into()).await.unwrap_err();
        assert_eq!(e.to_string(), BACKGROUND, "titles");
        let e = crate::speech::rewrite_for_speech(db, CG_MODEL, "some text").await.unwrap_err();
        assert_eq!(e.to_string(), BACKGROUND, "read-aloud rewrite");
        let mut r = crate::providers::resolve(db, CG_MODEL).unwrap();
        assert_eq!(crate::providers::ensure_token(&mut r).await.unwrap_err().to_string(), BACKGROUND, "no token for generic callers");
        assert_eq!(r.key, None);
        assert_eq!(crate::providers::llm_config(&r).unwrap_err().to_string(), BACKGROUND, "no generic client");
        let chans: api::ChanFactory = Arc::new(|_| None);
        let e = api::call(&fx.state, Caller::Desktop, "discover_models", json!({ "providerId": "p-cg" }), &chans).await.unwrap_err();
        assert_eq!(e.0, BACKGROUND, "model list (PR C)");
        let conv = db.create_conversation(Some(CG_MODEL)).unwrap();
        let e = crate::chat::send(
            fx.state.db.clone(),
            fx.state.data_dir.clone(),
            fx.state.chat.clone(),
            conv.id,
            CG_MODEL.into(),
            crate::chat::Turn::Message { text: "hi".into(), attachment_ids: vec![], parent: None },
            None,
            crate::chat::Emit(Arc::new(|_| {})),
            fx.state.mesh.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(e.to_string(), CHAT);
    }

    /// Other agents never get a ChatGPT sign-in provider, so a stale key on its row can never stand in for it.
    #[test]
    fn other_agents_never_get_it() {
        let fx = fixture("cg-export");
        let db = &fx.state.db;
        db.with_conn(|c| c.execute("UPDATE providers SET inline_key = 'sk-stale' WHERE id = 'p-cg'", [])).unwrap();
        let e = crate::code::agent_providers::setup(db, crate::code::agents::AgentKind::Opencode, CG_MODEL).unwrap_err();
        assert_eq!(e.to_string(), BACKGROUND, "OpenCode on the ChatGPT model");
        let ok = crate::code::agent_providers::setup(db, crate::code::agents::AgentKind::Opencode, KEY_MODEL).unwrap();
        assert!(!serde_json::Value::Object(ok.config).to_string().contains("p-cg") && !ok.env.iter().any(|(_, v)| v == "sk-stale"), "not listed");
        let g = crate::code::grok_config::render(db, Some(CG_MODEL)).unwrap();
        assert!(!g.env.iter().any(|(_, v)| v == "sk-stale") && !g.toml.contains("pb-m-cg"), "Grok Build: not listed");
    }

    /// The window's choice and the stored model come back as one pair from one query.
    #[tokio::test]
    async fn chatgpt_models_reads_the_pair_in_one_query() {
        let fx = fixture("cg-pair");
        let db = &fx.state.db;
        let s = fx.local().await;
        assert_eq!(db.chatgpt_models(&s.id).unwrap(), Some((Some(CG_MODEL.into()), Some(CG_MODEL.into()))));
        db.update_code_session(&s.id, None, None, Some(KEY_MODEL)).unwrap();
        record_switch(db, &s.id, KEY_MODEL).unwrap();
        assert_eq!(db.chatgpt_models(&s.id).unwrap(), Some((None, Some(KEY_MODEL.into()))));
        assert_eq!(db.chatgpt_models("no-such-session").unwrap(), None);
    }

    /// chatgpt_bearer reads the model pair only through `served_as_chosen` (one query), before AND after the token.
    /// Timing between two separate reads is not deterministically testable, so this guard is static.
    #[test]
    fn bearer_reads_the_model_pair_once_before_and_after_the_token() {
        let src = include_str!("chatgpt_fence.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        let body = |start: &str| {
            let from = src.find(start).unwrap();
            let rest = &src[from..];
            rest[..rest.find("\n}\n").unwrap()].to_owned()
        };
        let bearer = body("pub async fn chatgpt_bearer(");
        assert_eq!(bearer.matches("served_as_chosen(").count(), 2, "once before the token, once after");
        let token_at = bearer.find("access_token()").unwrap();
        assert!(bearer[..token_at].contains("served_as_chosen(") && bearer[token_at..].contains("served_as_chosen("));
        assert!(!bearer.contains("get_code_session(") && !bearer.contains("chatgpt_model_ref"), "no separate read");
        let check = body("fn served_as_chosen(");
        assert_eq!(check.matches("db.").count(), 1, "one query");
        assert!(check.contains("db.chatgpt_models("));
    }

    // ---- AC3, AC4, AC6: per-request credential on the real wire ----

    fn http(status: &str, ctype: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    fn ok_reply() -> String {
        let events = [
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"Hi"}]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","model":"gpt-x"}}"#,
        ];
        http("200 OK", "text/event-stream", &events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>())
    }

    fn status(code: &str) -> String {
        http(code, "application/json", r#"{"error":{"message":"no","code":"x"}}"#)
    }

    /// Answers each connection with the next reply (the last repeats); records each request's Authorization header.
    async fn serve(replies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut n = 0;
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0; 8192];
                    let k = s.read(&mut chunk).await.unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len = text[..h]
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if buf.len() >= h + 4 + len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let auth = text.lines().find_map(|l| l.strip_prefix("authorization: ").or(l.strip_prefix("Authorization: "))).unwrap_or("");
                log.lock().unwrap().push(auth.trim().to_owned());
                let r = &replies[n.min(replies.len() - 1)];
                n += 1;
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        (origin, seen)
    }

    /// The app's own `AppHost` for a window-started session, its one ChatGPT client pointed at `origin`.
    async fn host_at(fx: &Fx, origin: &str, f: Arc<Fake>) -> (crate::code::native::AppHost, CodeSession) {
        install(fx, f).await;
        let s = fx.local().await;
        let host = crate::code::native::AppHost::for_test(fx.state.db.clone(), &fx.state.data_dir, &s.id);
        let r = crate::providers::resolve(&fx.state.db, CG_MODEL).unwrap();
        let mut cfg = crate::providers::chatgpt_config(&r).unwrap();
        cfg.max_retries = 0;
        let client = Arc::new(ChatgptClient::new_at_test_origin(origin, &cfg).unwrap());
        registry(&fx.state.data_dir).clients.lock().unwrap().insert(("p-cg".into(), cfg.model.clone(), cfg.effort), client);
        (host, s)
    }

    async fn step(host: &crate::code::native::AppHost) -> patchbay_llm::Result<patchbay_llm::Response> {
        // What every turn step does: a fresh model client, then one request.
        let mc = host.model_client(&crate::code::grok_config::model_key(CG_MODEL)).await.map_err(patchbay_llm::Error::new)?;
        let req = patchbay_llm::Request::simple("sys", "hello".to_owned());
        mc.complete(&req, &tokio_util::sync::CancellationToken::new(), |_| {}).await
    }

    #[tokio::test]
    async fn expiry_mid_loop_renews_once_and_the_loop_goes_on() {
        let fx = fixture("cg-loop");
        let (origin, seen) = serve(vec![ok_reply()]).await;
        // The token source renews after the second request (the access token expired mid-loop).
        let f = fake(vec![Ok("tok-1".into()), Ok("tok-1".into()), Ok("tok-2".into())]);
        let (host, _) = host_at(&fx, &origin, f.clone()).await;
        for _ in 0..4 {
            step(&host).await.unwrap();
        }
        assert_eq!(f.calls.load(Ordering::SeqCst), 4, "asked per request, never cached per turn");
        assert_eq!(*seen.lock().unwrap(), ["Bearer tok-1", "Bearer tok-1", "Bearer tok-2", "Bearer tok-2"]);
    }

    #[tokio::test]
    async fn a_401_renews_once_and_retries_once() {
        let fx = fixture("cg-401-wire");
        let (origin, seen) = serve(vec![status("401 Unauthorized"), ok_reply()]).await;
        let (host, _) = host_at(&fx, &origin, fake(vec![Ok("tok-1".into()), Ok("tok-2".into())])).await;
        step(&host).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), ["Bearer tok-1", "Bearer tok-2"]);
    }

    #[tokio::test]
    async fn a_401_without_renewal_fails_without_retry() {
        let fx = fixture("cg-401-same");
        let (origin, seen) = serve(vec![status("401 Unauthorized"), ok_reply()]).await;
        let (host, _) = host_at(&fx, &origin, fake(vec![Ok("tok-1".into())])).await;
        let e = step(&host).await.unwrap_err();
        assert_eq!(e.message, AuthError::SignInAgain.to_string());
        assert_eq!(seen.lock().unwrap().len(), 1, "no retry");
    }

    #[tokio::test]
    async fn a_second_401_after_the_retry_fails() {
        let fx = fixture("cg-401-twice");
        let (origin, seen) = serve(vec![status("401 Unauthorized")]).await;
        let (host, _) = host_at(&fx, &origin, fake(vec![Ok("tok-1".into()), Ok("tok-2".into()), Ok("tok-3".into())])).await;
        let e = step(&host).await.unwrap_err();
        assert_eq!(e.status, Some(401));
        assert_eq!(seen.lock().unwrap().len(), 2, "one retry, then stop");
    }

    /// A peer's synced model_ref naming the ChatGPT model: at the next launch the agent serves it, and its first request
    /// is refused before any token is read.
    #[tokio::test]
    async fn a_model_chosen_elsewhere_gets_no_token() {
        let fx = fixture("cg-moved");
        let (origin, seen) = serve(vec![ok_reply()]).await;
        let f = fake(vec![Ok("tok-1".into())]);
        let (host, s) = host_at(&fx, &origin, f.clone()).await;
        // The window chose the ChatGPT model; a peer switches the row away and back.
        let op = |c: &str, v: serde_json::Value, h: i64| patchbay_mesh::wire::Op {
            t: "code_sessions".into(),
            k: s.id.clone(),
            c: c.into(),
            v,
            h,
            o: "peer".into(),
            s: 1,
        };
        fx.state.db.with_conn(|c| crate::mesh::sync::apply(c, &[op("model_ref", json!(KEY_MODEL), i64::MAX / 4)], &())).unwrap();
        fx.state.db.with_conn(|c| crate::mesh::sync::apply(c, &[op("model_ref", json!(CG_MODEL), i64::MAX / 2)], &())).unwrap();
        assert_eq!(fx.state.db.get_code_session(&s.id).unwrap().unwrap().model_ref.as_deref(), Some(CG_MODEL));
        let e = step(&host).await.unwrap_err();
        assert_eq!(e.message, MOVED);
        assert_eq!(f.calls.load(Ordering::SeqCst), 0, "no token read, none renewed");
        assert!(seen.lock().unwrap().is_empty(), "nothing sent");
        // Choosing it again in the window restores it.
        crate::chatgpt_fence::record_switch(&fx.state.db, &s.id, CG_MODEL).unwrap();
        step(&host).await.unwrap();
    }

    #[tokio::test]
    async fn a_plan_limit_stops_with_the_usage_link_after_one_request() {
        let fx = fixture("cg-429");
        let (origin, seen) = serve(vec![status("429 Too Many Requests\r\nRetry-After: 600"), ok_reply()]).await;
        let (host, _) = host_at(&fx, &origin, fake(vec![Ok("tok-1".into())])).await;
        let mc = host.model_client(&crate::code::grok_config::model_key(CG_MODEL)).await.unwrap();
        assert_eq!(mc.client.config.max_retries, 0, "the client's own 429 backoff never runs");
        let e = step(&host).await.unwrap_err();
        assert_eq!(e.message, patchbay_agent::CHATGPT_PLAN_LIMIT);
        assert_eq!((e.error_kind(), e.retryable), (Some("rate_limit"), false));
        assert!(e.resets_at().is_some(), "the time the server stated is kept");
        assert_eq!(seen.lock().unwrap().len(), 1, "exactly one request");
    }

    #[tokio::test]
    async fn subagents_and_web_reading_are_refused() {
        let fx = fixture("cg-subagent");
        let (host, _) = host_at(&fx, "http://127.0.0.1:9", fake(vec![Ok("tok-1".into())])).await;
        let mc = host.model_client(&crate::code::grok_config::model_key(CG_MODEL)).await.unwrap();
        assert_eq!(mc.background().err().as_deref(), Some(patchbay_agent::CHATGPT_OWN_TURNS_ONLY));
    }

    // ---- guards ----

    /// `issue` is the only `Bearer::new` site; only the two credential functions call it; and the sessionless
    /// discovery one is called only from the desktop window's command.
    #[test]
    fn one_bearer_site_and_discovery_only_from_the_window() {
        let src = include_str!("chatgpt_fence.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        let body = |start: &str| {
            let from = src.find(start).unwrap();
            let rest = &src[from..];
            rest[..rest.find("\n}\n").unwrap()].to_owned()
        };
        // Built from parts so this test adds no literal call site of its own (patchbay-llm guards the whole file).
        let bearer = ["Bearer", "::new("].concat();
        assert_eq!(src.matches(&bearer).count(), 1, "one Bearer::new site");
        assert_eq!(body("fn issue(").matches(&bearer).count(), 1, "and it is inside issue");
        let callers: Vec<&str> =
            src.lines().filter(|l| l.contains("issue(") && !l.trim_start().starts_with("fn issue")).collect();
        assert_eq!(callers.len(), 2, "{callers:?}");
        assert!(body("pub async fn chatgpt_bearer(").contains("issue("));
        let discovery = body("pub async fn chatgpt_bearer_for_discovery(");
        assert!(discovery.contains("issue("));
        assert!(!discovery.contains("issued"), "never poisons a session's 401 digest");
        assert!(!discovery.contains("session_id"), "never session-bound");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for f in walk(&root) {
            let text = std::fs::read_to_string(&f).unwrap();
            let rel = f.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            if rel == "chatgpt_fence.rs" {
                assert_eq!(text.split("#[cfg(test)]\nmod tests").next().unwrap().matches("chatgpt_bearer_for_discovery").count(), 1, "{rel}");
            } else if rel == "desktop.rs" {
                let main = text.split("#[cfg(test)]\nmod chatgpt_login_tests").next().unwrap();
                assert_eq!(main.matches("chatgpt_bearer_for_discovery").count(), 1, "{rel}");
            } else {
                assert!(!text.contains("chatgpt_bearer_for_discovery"), "{rel}");
            }
        }
    }

    /// The `test-origin` feature (a 127.0.0.1 ChatgptClient) is enabled only from a [dev-dependencies] table.
    #[test]
    fn test_origin_feature_only_in_dev_dependencies() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut tomls = vec![root.join("src-tauri/Cargo.toml"), root.join("remote/src-tauri/Cargo.toml")];
        for e in std::fs::read_dir(root.join("crates")).unwrap().flatten() {
            tomls.push(e.path().join("Cargo.toml"));
        }
        let mut found = 0;
        for t in tomls.iter().filter(|t| t.exists()) {
            let mut table = String::new();
            for line in std::fs::read_to_string(t).unwrap().lines() {
                let l = line.trim();
                if l.starts_with('[') {
                    table = l.to_owned();
                }
                if l.starts_with('#') || !l.contains("test-origin") {
                    continue;
                }
                found += 1;
                let declared = table == "[features]" && l.starts_with("test-origin");
                assert!(declared || table == "[dev-dependencies]", "{}: test-origin under {table}", t.display());
            }
        }
        assert_eq!(found, 2, "declared once, enabled once");
    }

    /// ChatGPT requests leave only from the agent's `ModelClient` ChatGPT path; the plan's model list is never called.
    #[test]
    fn chatgpt_client_calls_only_from_the_agent() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = walk(&root.join("src-tauri/src"));
        files.extend(walk(&root.join("crates/patchbay-agent/src")));
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            let rel = f.to_string_lossy().replace('\\', "/");
            let n = text.matches(&[".complete", "(&bearer"].concat()).count();
            assert_eq!(n, if rel.ends_with("patchbay-agent/src/host.rs") { 2 } else { 0 }, "{rel}");
            // The plan's model list is called only by the desktop window's own command (PR C).
            let lists = text.matches(&[".list_models", "(&"].concat()).count();
            assert_eq!(lists, if rel.ends_with("src-tauri/src/desktop.rs") { 1 } else { 0 }, "{rel}");
        }
        // Subagents, web page reading and cache keep-warm take the plain client only through `background()`.
        for f in ["subagent.rs", "tools/web.rs", "cache.rs"] {
            let text = std::fs::read_to_string(root.join("crates/patchbay-agent/src").join(f)).unwrap();
            assert!(text.contains("mc.background()"), "{f}");
            assert!(!text.contains("mc.client.complete"), "{f}");
        }
    }
}
