//! "Sign in with ChatGPT" backend (pb-20261121-04, PR A; design: docs/design/codex-login.md).
//!
//! OAuth + PKCE with a 127.0.0.1 loopback listener, the local host id, the keyring record, serialized
//! refresh, revocation and sign-out. Nothing here is reachable from the webview: no command, no UI and no
//! provider wiring (PR B and C). Tokens live only in memory and the OS keyring: never in argv, files, logs,
//! traces or error text.
//!
//! Facts from the authorized run 2 (2026-12-05) that shape this file:
//! - OpenAI does NOT reject a replayed old refresh token (200 plus a new refresh token), so every refresh
//!   token is long-lived: each superseded one is revoked after a refresh, and sign-out revokes every one held.
//! - The revocation endpoint answers an empty 200 even for an already-invalid token, so a 200 proves nothing
//!   more than "OpenAI accepted the sign-out". No text here says "verified".
//! - A Disconnect in ChatGPT is not notified to the app: a terminal refresh failure means sign in again.
//!
//! Contract: ONE `Auth` per registration per process (PR B keeps it in app state). The refresh/sign-out lock, the stop
//! flag and the sign-out generation are per instance, and the data-folder lock gives one process per folder; two
//! instances for one registration would not exclude each other. Tests build several only to simulate a restart.
//! PR B requirement: app state holds a single shared `Auth` per registration id (get-or-create map behind one lock,
//! with a test that two lookups for one id return the same instance).
//!
//! shortcut: tokens are not zeroized on drop; upgrade when the threat model includes memory scraping.

// Wired up by PR B (provider) and PR C (commands); until then nothing calls it.
#![allow(dead_code)]

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::secret_vault::Deleted;

pub const ISSUER: &str = "https://auth.openai.com";
const AUTH_HOST: &str = "auth.openai.com";
const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
pub const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
const AGENT_NAME: &str = "Patchbay";
/// Written over a record that could not be deleted when the signed-out marker could not be written either.
const TOMBSTONE: &str = "signed-out";
const HOST_FILE: &str = "chatgpt-host.json";
/// Non-secret list of registration ids whose sign-out has not finished deleting locally (see `Auth::sign_out`).
const SIGNED_OUT_FILE: &str = "chatgpt-signed-out.json";
/// Windows Credential Manager's blob limit, in bytes of the raw secret (keyring 3 windows.rs `set_secret`).
const WINDOWS_BLOB_LIMIT: usize = 2560;
/// Renew this long before expiry.
const SKEW_SECS: i64 = 60;
/// Replaced refresh tokens whose revocation is unconfirmed; more than this blocks refresh until they are revoked.
const MAX_PENDING: usize = 4;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// What a user is told. Every string says what happened, why in user terms, and what to do.
pub mod text {
    /// The place to look in ChatGPT. It is NOT a promise of a Disconnect button: ChatGPT's own screens decide what
    /// is offered there, so every text says "if Patchbay is listed with a remove option".
    pub const LOGIN_CONNECTIONS: &str = "ChatGPT > Settings > Security and login > Login connections";

    /// "open <place>; if Patchbay is listed with a remove option, remove it" (a clause to build a sentence on).
    pub fn check_connections() -> String {
        format!("open {LOGIN_CONNECTIONS}; if Patchbay is listed with a remove option, remove it")
    }

    pub fn not_removed() -> String {
        format!("Signing out in Patchbay alone does not remove Patchbay's access to your ChatGPT plan. To remove it, {}.", check_connections())
    }
}

#[derive(Debug, PartialEq)]
pub enum AuthError {
    NotSignedIn,
    /// Refresh failed for good (disconnected, expired or revoked). No other account or API key is tried.
    SignInAgain,
    /// Network error, 429 or 5xx: the stored sign-in is kept.
    Temporary(String),
    /// Access expired and `earliest_refresh_at` is not reached.
    TooEarly,
    Storage(String),
    TooLarge { bytes: usize, limit: usize },
    /// A refresh worked but the replacement could not be saved; requests stop until it is.
    NotPersisted,
    /// Consent without the plan scope. An OAuth success would not establish eligibility.
    PlanNotEnabled,
    AccountMismatch,
    Declined,
    Timeout,
    Protocol(String),
    /// A sign-in was refused and the revoke of the token it minted was not confirmed: the token may stay live.
    Unrevoked { cause: Box<AuthError>, why: String },
    /// A refresh answered with an explicit scope that lacks the plan permission (M3).
    PlanRemoved,
    /// Sign-out ran while a sign-in was finishing; the sign-in was discarded (M1).
    SignedOutDuring,
    /// A stored sign-in or pending token exists without its registration (H, round 8).
    UnregisteredSignIn,
    /// Too many replaced tokens are still unrevoked; refusing BEFORE spending the refresh token.
    TooManyUnrevoked,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::NotSignedIn => write!(f, "You are not signed in to ChatGPT in Patchbay. Sign in with ChatGPT to use your plan."),
            AuthError::SignInAgain => write!(
                f,
                "Your ChatGPT sign-in is no longer valid: it expired or was disconnected in ChatGPT. Sign in with ChatGPT again. Patchbay does not switch to another account or an API key."
            ),
            AuthError::Temporary(why) => write!(f, "Patchbay could not renew your ChatGPT sign-in right now ({why}). Your sign-in is kept; try again in a moment."),
            AuthError::TooEarly => write!(f, "Your ChatGPT access has expired and OpenAI does not allow renewing it yet. Try again in a minute; your sign-in is kept."),
            AuthError::Storage(why) => write!(f, "Patchbay could not use your system password store for the ChatGPT sign-in ({why}). Unlock it or allow access, then try again."),
            AuthError::TooLarge { .. } => write!(f, "Patchbay can't store a ChatGPT sign-in on Windows yet: it's too big for Windows Credential Manager. Use an API key on this computer."),
            AuthError::NotPersisted => write!(
                f,
                "OpenAI renewed your ChatGPT sign-in but Patchbay could not save it to your system password store. Requests stay stopped until it is saved: unlock the password store and try again. Patchbay never reuses the replaced token."
            ),
            AuthError::PlanNotEnabled => write!(
                f,
                "Signing in finished, but ChatGPT did not enable your plan for Patchbay (the plan permission was not granted): an OAuth success would not establish eligibility. Sign in again and approve the plan permission."
            ),
            AuthError::AccountMismatch => write!(f, "This is a different ChatGPT account than the one Patchbay is registered with here. Sign out first to switch accounts."),
            AuthError::Declined => write!(f, "The ChatGPT sign-in was cancelled or declined. Try again when you are ready."),
            AuthError::Timeout => write!(f, "The ChatGPT sign-in was not finished in the browser in time. Start it again."),
            AuthError::PlanRemoved => write!(
                f,
                "ChatGPT no longer lets Patchbay use your plan: the plan permission was removed. Sign in with ChatGPT again and approve the plan permission. Patchbay does not switch to another account or an API key."
            ),
            AuthError::SignedOutDuring => write!(f, "You signed out while the ChatGPT sign-in was finishing, so Patchbay discarded that sign-in. Sign in again if you want to use ChatGPT."),
            AuthError::Unrevoked { cause, why } => write!(
                f,
                "{cause} Patchbay also could not confirm that OpenAI revoked the sign-in token this attempt created ({why}), so it may stay valid at OpenAI. To be sure, {}.",
                text::check_connections()
            ),
            AuthError::UnregisteredSignIn => write!(
                f,
                "Patchbay found a stored ChatGPT sign-in that has no registration, so it cannot be replaced safely. Sign out of ChatGPT in Patchbay first, then sign in again."
            ),
            AuthError::TooManyUnrevoked => write!(
                f,
                "Patchbay can't renew your ChatGPT sign-in: OpenAI has not confirmed that several older sign-in tokens were revoked, and renewing now would leave more of them valid. Sign out in Patchbay, or {}, then sign in again.",
                text::check_connections()
            ),
            AuthError::Protocol(why) => write!(f, "OpenAI's sign-in answered in a way Patchbay does not accept ({why}). Nothing was changed; try again later."),
        }
    }
}

impl std::error::Error for AuthError {}

// ---- keyring ----------------------------------------------------------------------------------------------

/// The keyring as this module needs it. Production is [`Keyring`]; tests inject failures.
pub trait Vault: Send + Sync {
    fn try_get(&self, account: &str) -> Result<Option<String>, String>;
    fn set(&self, account: &str, value: &str) -> bool;
    fn delete(&self, account: &str) -> Deleted;
}

/// `providers::keyring_*`: one item per data-folder scope on macOS, per account elsewhere. Never the inline-DB fallback.
/// Windows: THIS module's accounts use the raw-bytes API (`set_secret`), whose limit is 2,560 bytes; `set_password`
/// stores UTF-16 and would halve it. They are never written or read the other way (a NUL byte in a value read
/// back means another format and is an error).
pub struct Keyring;

#[cfg(windows)]
impl Vault for Keyring {
    fn try_get(&self, account: &str) -> Result<Option<String>, String> {
        let e = keyring::Entry::new(crate::secret_vault::SERVICE, &crate::providers::scoped(account)).map_err(|e| e.to_string())?;
        match e.get_secret() {
            Ok(b) => from_raw_bytes(b).map(Some),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn set(&self, account: &str, value: &str) -> bool {
        keyring::Entry::new(crate::secret_vault::SERVICE, &crate::providers::scoped(account)).and_then(|e| e.set_secret(value.as_bytes())).is_ok()
    }
    fn delete(&self, account: &str) -> Deleted {
        match keyring::Entry::new(crate::secret_vault::SERVICE, &crate::providers::scoped(account)).and_then(|e| e.delete_credential()) {
            Ok(()) => Deleted::Removed,
            Err(keyring::Error::NoEntry) => Deleted::NotFound,
            Err(e) => Deleted::Failed(e.to_string()),
        }
    }
}

/// Raw bytes back to the stored text. A UTF-16 password (written by `set_password`) has NUL bytes and is refused.
fn from_raw_bytes(b: Vec<u8>) -> Result<String, String> {
    if b.contains(&0) {
        return Err("the stored value is in another format".into());
    }
    String::from_utf8(b).map_err(|_| "the stored value is in another format".to_owned())
}

#[cfg(not(windows))]
impl Vault for Keyring {
    fn try_get(&self, account: &str) -> Result<Option<String>, String> {
        crate::providers::keyring_try_get(account)
    }
    fn set(&self, account: &str, value: &str) -> bool {
        crate::providers::keyring_set(account, value)
    }
    fn delete(&self, account: &str) -> Deleted {
        crate::providers::keyring_delete(account)
    }
}

/// A fresh opaque id for one local registration.
pub fn new_registration_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn record_account(reg: &str) -> String {
    format!("chatgpt-login:{reg}")
}
fn pending_account(reg: &str) -> String {
    format!("chatgpt-login-revoke:{reg}")
}
fn reg_account(reg: &str) -> String {
    format!("chatgpt-login-reg:{reg}")
}

fn gate(value: &str, limit: Option<usize>) -> Result<(), AuthError> {
    match limit {
        Some(limit) if value.len() > limit => Err(AuthError::TooLarge { bytes: value.len(), limit }),
        _ => Ok(()),
    }
}

/// The credential record. No ID token (validated once at sign-in, advisor 4fc55534) and no scope (a record exists only
/// for a sign-in whose plan permission was verified; a refresh that explicitly drops it is refused), so it stays
/// inside the Windows blob limit. It carries its own client id: the token is always revoked and refreshed with the
/// client it was issued to, whatever the registration account holds. Short keys. Debug never shows a token.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct Record {
    #[serde(rename = "c")]
    client_id: String,
    #[serde(rename = "a")]
    access: String,
    #[serde(rename = "r")]
    refresh: String,
    /// Absolute epoch seconds.
    #[serde(rename = "x")]
    expires_at: i64,
    /// Absolute epoch seconds: never refresh before this.
    #[serde(rename = "e")]
    earliest_refresh_at: i64,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Record(expires_at {}, tokens redacted)", self.expires_at)
    }
}

/// The non-token registration: the issued client id and, once verified, the account's claims.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct Registration {
    #[serde(rename = "c")]
    client_id: String,
    #[serde(rename = "u", default)]
    subject: Option<String>,
    /// Verified claims kept from the ID token, which is not stored: issuer, session id and a minimal account label.
    #[serde(rename = "i", default)]
    issuer: Option<String>,
    #[serde(rename = "d", default)]
    sid: Option<String>,
    #[serde(rename = "l", default)]
    label: Option<String>,
}

// ---- host id ----------------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct HostFile {
    v: u32,
    host_id: String,
}

/// This computer's `ext_agent_host_id` (`urn:uuid:<v4>`): made once, before the first sign-in, in an atomic
/// owner-only file in the locked data folder. A damaged file is an error, never a silent new identity.
pub fn host_id(dir: &Path) -> Result<String, AuthError> {
    let path = dir.join(HOST_FILE);
    match crate::owner_file::read_private(&path) {
        Ok(s) => {
            let f: HostFile = serde_json::from_str(&s).map_err(|_| AuthError::Storage(format!("{HOST_FILE} is damaged")))?;
            if f.v == 1 && f.host_id.strip_prefix("urn:uuid:").is_some_and(|u| uuid::Uuid::parse_str(u).is_ok()) {
                Ok(f.host_id)
            } else {
                Err(AuthError::Storage(format!("{HOST_FILE} is damaged")))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let f = HostFile { v: 1, host_id: format!("urn:uuid:{}", uuid::Uuid::new_v4()) };
            let bytes = serde_json::to_vec(&f).map_err(|e| AuthError::Storage(e.to_string()))?;
            crate::owner_file::write_atomic(&path, &bytes).map_err(|e| AuthError::Storage(format!("could not write {HOST_FILE}: {}", e.kind())))?;
            Ok(f.host_id)
        }
        Err(e) => Err(AuthError::Storage(format!("could not read {HOST_FILE}: {}", e.kind()))),
    }
}

// ---- signed-out marker -------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Default)]
struct SignedOut {
    v: u32,
    ids: Vec<String>,
}

fn read_marks(dir: &Path) -> Result<SignedOut, AuthError> {
    match crate::owner_file::read_private(&dir.join(SIGNED_OUT_FILE)) {
        Ok(s) => serde_json::from_str(&s).map_err(|_| AuthError::Storage(format!("{SIGNED_OUT_FILE} is damaged"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SignedOut::default()),
        Err(e) => Err(AuthError::Storage(format!("could not read {SIGNED_OUT_FILE}: {}", e.kind()))),
    }
}

/// Add (`on`) or remove this registration's mark; owner-only atomic file, ids only, no secret.
fn set_mark(dir: &Path, reg: &str, on: bool) -> Result<(), AuthError> {
    let mut m = read_marks(dir)?;
    m.v = 1;
    m.ids.retain(|i| i != reg);
    if on {
        m.ids.push(reg.to_owned());
    }
    let bytes = serde_json::to_vec(&m).map_err(|e| AuthError::Storage(e.to_string()))?;
    crate::owner_file::write_atomic(&dir.join(SIGNED_OUT_FILE), &bytes).map_err(|e| AuthError::Storage(format!("could not write {SIGNED_OUT_FILE}: {}", e.kind())))
}

// ---- endpoints --------------------------------------------------------------------------------------------

/// The OAuth endpoints, every one on `https://auth.openai.com:443` and nothing else.
#[derive(Clone, Debug)]
pub struct Endpoints {
    authorize: String,
    token: String,
    jwks: String,
    revoke: String,
}

fn on_auth_origin(u: &str) -> bool {
    url::Url::parse(u).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str() == Some(AUTH_HOST)
            && u.port_or_known_default() == Some(443)
            && u.port().is_none()
            && u.username().is_empty()
            && u.password().is_none()
    })
}

impl Endpoints {
    /// From the OIDC metadata; one endpoint off the auth origin refuses all of it (a refresh token goes nowhere else).
    pub fn from_discovery(doc: &Value) -> Result<Self, AuthError> {
        let get = |k: &str| -> Result<String, AuthError> {
            let v = doc.get(k).and_then(Value::as_str).unwrap_or_default();
            if on_auth_origin(v) { Ok(v.to_owned()) } else { Err(AuthError::Protocol(format!("sign-in metadata names {k} outside {AUTH_HOST}"))) }
        };
        if doc.get("issuer").and_then(Value::as_str) != Some(ISSUER) {
            return Err(AuthError::Protocol("sign-in metadata names another issuer".into()));
        }
        Ok(Endpoints { authorize: get("authorization_endpoint")?, token: get("token_endpoint")?, jwks: get("jwks_uri")?, revoke: get("revocation_endpoint")? })
    }

    #[cfg(test)]
    fn for_test(base: &str) -> Self {
        Endpoints { authorize: format!("{base}/authorize"), token: format!("{base}/token"), jwks: format!("{base}/jwks"), revoke: format!("{base}/revoke") }
    }
}

fn client() -> reqwest::Client {
    // No redirects: a 307/308 would replay a refresh token to wherever it points (pb-20261124-01).
    reqwest::Client::builder().timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).build().expect("reqwest client")
}

/// Fetch and validate the metadata.
pub async fn discover() -> Result<Endpoints, AuthError> {
    let r = send(client().get(DISCOVERY_URL)).await?;
    if r.status != 200 {
        return Err(protocol(&r));
    }
    let doc: Value = serde_json::from_str(&r.body).map_err(|_| AuthError::Protocol("sign-in metadata is not JSON".into()))?;
    Endpoints::from_discovery(&doc)
}

struct Resp {
    status: u16,
    body: String,
}

async fn send(rb: reqwest::RequestBuilder) -> Result<Resp, AuthError> {
    // The error text of a failed request can carry the URL; only a fixed phrase is kept.
    let r = rb.send().await.map_err(|e| AuthError::Temporary(if e.is_timeout() { "OpenAI did not answer in time".into() } else { "OpenAI could not be reached".into() }))?;
    let status = r.status().as_u16();
    let body = r.text().await.unwrap_or_default();
    Ok(Resp { status, body })
}

/// Status and a documented code, never the server's words or body (#622), and no advice about models.
fn protocol(r: &Resp) -> AuthError {
    // `false`: never the debug-body opt-in; auth responses stay credential-safe even under it.
    AuthError::Protocol(format!("HTTP {}: error response{}", r.status, patchbay_llm::errbody::detail_with(&r.body, false)))
}

// ---- refresh outcome ----------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct TokenResp {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: i64,
    earliest_refresh_at: i64,
    #[serde(default)]
    scope: Option<String>,
}

struct Unpersisted {
    rec: Record,
    superseded: Option<String>,
}

#[derive(Default)]
struct Inner {
    unpersisted: Option<Unpersisted>,
    terminal: bool,
    notices: Vec<String>,
    /// Refresh tokens neither revoked nor saved anywhere (R1): kept in memory only.
    orphans: Vec<String>,
}

fn unconfirmed_notice(why: &str) -> String {
    format!(
        "Patchbay renewed your ChatGPT sign-in but could not confirm that OpenAI revoked the replaced sign-in token ({why}). That token may stay valid at OpenAI. Patchbay keeps it until you sign out and tries again then. To be sure, {}.",
        text::check_connections()
    )
}

/// The bare reason inside a storage error, for a sentence that already says what failed.
fn why(e: &AuthError) -> String {
    match e {
        AuthError::Storage(w) => w.clone(),
        other => other.to_string(),
    }
}

/// What sign-out did. [`SignOut::message`] is the text to show.
#[derive(Debug, PartialEq)]
pub struct SignOut {
    /// Refresh tokens OpenAI answered 200 for.
    pub accepted: usize,
    /// Refresh tokens whose revocation failed. Patchbay's copies are deleted anyway (OpenAI's guide); the user is told.
    pub unconfirmed: usize,
    /// Why local removal failed, if it did.
    pub local_failure: Option<String>,
}

impl SignOut {
    pub fn message(&self) -> String {
        let mut m = String::new();
        if self.unconfirmed == 0 && self.accepted == 0 {
            m.push_str("Signed out of ChatGPT on this computer. Patchbay held no sign-in token to revoke, so nothing was sent to OpenAI.");
        } else if self.unconfirmed == 0 {
            m.push_str("Signed out of ChatGPT on this computer. OpenAI accepted the sign-out.");
        } else {
            m.push_str(&format!(
                "Signed out of ChatGPT on this computer, but Patchbay could not confirm that OpenAI accepted the sign-out for {} sign-in token(s): the request to OpenAI failed. The sign-in may still be valid at OpenAI. Patchbay deleted its own copies, so it cannot try again.",
                self.unconfirmed
            ));
        }
        if let Some(why) = &self.local_failure {
            m.push_str(&format!(
                " Patchbay could not remove the sign-in from your system password store ({why}). It stopped using it for now, but it may come back when Patchbay restarts: remove it in your password store, then sign out again."
            ));
        }
        m.push(' ');
        m.push_str(&text::not_removed());
        if self.unconfirmed > 0 || self.local_failure.is_some() {
            m.push_str(&format!(" To be sure OpenAI no longer accepts this sign-in, {}.", text::check_connections()));
        }
        m
    }
}

pub struct Auth<V: Vault> {
    vault: V,
    reg: String,
    /// The locked Patchbay data folder: holds the signed-out marker.
    dir: PathBuf,
    #[cfg(test)]
    keep: Option<Box<dyn std::any::Any + Send + Sync>>,
    ep: Endpoints,
    http: reqwest::Client,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    backoff: Vec<Duration>,
    limit: Option<usize>,
    stopped: AtomicBool,
    /// Bumped when a sign-out starts; a sign-in begun before it is discarded (M1).
    signout_gen: std::sync::atomic::AtomicU64,
    /// Held across every refresh, persistence retry and sign-out: they never overlap.
    inner: Mutex<Inner>,
}

fn epoch_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl<V: Vault> Auth<V> {
    pub fn new(vault: V, registration_id: String, endpoints: Endpoints, data_dir: PathBuf) -> Self {
        Auth {
            vault,
            reg: registration_id,
            dir: data_dir,
            #[cfg(test)]
            keep: None,
            ep: endpoints,
            http: client(),
            now: Box::new(epoch_now),
            backoff: vec![Duration::from_secs(1), Duration::from_secs(3)],
            limit: cfg!(windows).then_some(WINDOWS_BLOB_LIMIT),
            stopped: AtomicBool::new(false),
            signout_gen: std::sync::atomic::AtomicU64::new(0),
            inner: Mutex::new(Inner::default()),
        }
    }

    // -- storage --

    fn read<T: for<'a> Deserialize<'a>>(&self, account: &str) -> Result<Option<T>, AuthError> {
        match self.vault.try_get(account) {
            Err(e) => Err(AuthError::Storage(e)),
            Ok(None) => Ok(None),
            Ok(Some(s)) => serde_json::from_str(&s).map(Some).map_err(|_| AuthError::Storage("the stored sign-in is unreadable".into())),
        }
    }

    /// Write, size-gated, and read back; no splitting, no plaintext fallback.
    fn write<T: Serialize>(&self, account: &str, v: &T) -> Result<(), AuthError> {
        self.write_staged(account, v).map_err(|(e, _)| e)
    }

    /// `write`, telling whether a failure may have changed the stored value (false: gated before the store was
    /// asked; true: the store refused or the value did not read back, and may have landed all the same).
    fn write_staged<T: Serialize>(&self, account: &str, v: &T) -> Result<(), (AuthError, bool)> {
        let s = serde_json::to_string(v).map_err(|e| (AuthError::Storage(e.to_string()), false))?;
        gate(&s, self.limit).map_err(|e| (e, false))?;
        if !self.vault.set(account, &s) {
            // The store may still have committed it (secret_vault: "storage is unknown after a failed commit").
            return Err((AuthError::Storage("the write was refused".into()), true));
        }
        match self.vault.try_get(account) {
            Ok(Some(back)) if back == s => Ok(()),
            _ => Err((AuthError::Storage("the saved value did not read back".into()), true)),
        }
    }

    /// Make the stored record unusable by the best means left: signed-out marker, else delete, else tombstone (U1).
    /// True when one of them held.
    fn retire_record(&self) -> bool {
        if set_mark(&self.dir, &self.reg, true).is_ok() {
            return true;
        }
        if matches!(self.vault.delete(&record_account(&self.reg)), Deleted::Removed | Deleted::NotFound) {
            return true;
        }
        self.vault.set(&record_account(&self.reg), TOMBSTONE)
    }

    fn load(&self) -> Result<Option<Record>, AuthError> {
        // A sign-out tombstone (see `sign_out`) is "no sign-in".
        if matches!(self.vault.try_get(&record_account(&self.reg)), Ok(Some(ref v)) if v == TOMBSTONE) {
            return Ok(None);
        }
        self.read(&record_account(&self.reg))
    }
    fn pending(&self) -> Result<Vec<String>, AuthError> {
        Ok(self.read(&pending_account(&self.reg))?.unwrap_or_default())
    }
    fn save_pending(&self, list: &[String]) -> Result<(), AuthError> {
        if list.is_empty() {
            return match self.vault.delete(&pending_account(&self.reg)) {
                Deleted::Failed(w) => Err(AuthError::Storage(w)),
                _ => Ok(()),
            };
        }
        self.write(&pending_account(&self.reg), &list)
    }
    fn registration(&self) -> Result<Option<Registration>, AuthError> {
        self.read(&reg_account(&self.reg))
    }

    /// The pending-revocation list first (so a spent token is never lost), then the record.
    fn persist(&self, rec: &Record, superseded: Option<&str>) -> Result<(), AuthError> {
        self.persist_pending(superseded)?;
        self.write(&record_account(&self.reg), rec)
    }

    /// The first stage of `persist`: list the superseded token. A failure here has not touched the stored record.
    fn persist_pending(&self, superseded: Option<&str>) -> Result<(), AuthError> {
        if let Some(old) = superseded {
            let mut p = self.pending()?;
            if !p.iter().any(|t| t == old) {
                if p.len() >= MAX_PENDING {
                    return Err(AuthError::Storage("too many replaced sign-in tokens are still unrevoked".into()));
                }
                p.push(old.to_owned());
            }
            self.save_pending(&p)?;
        }
        Ok(())
    }

    /// A rotation that cannot be used (malformed answer, plan permission removed): the sign-in ends, durably. The
    /// signed-out mark makes a restart refuse the stored record, and the stored (now useless) refresh token is revoked
    /// along with any replacement the answer minted, so no live chain is left behind (T1).
    async fn end_chain(&self, g: &mut Inner, rec: &Record, minted: Option<String>, e: AuthError) -> AuthError {
        g.terminal = true;
        let _ = self.retire_record();
        let mut e = e;
        if let Some(m) = minted.filter(|m| *m != rec.refresh) {
            e = self.revoked(g, &m, &rec.client_id, e).await;
        }
        self.revoked(g, &rec.refresh, &rec.client_id, e).await
    }

    /// A sign-out whose local deletion did not finish leaves a marker: the sign-in must not come back after a
    /// restart. A damaged marker refuses too.
    fn marked(&self) -> bool {
        read_marks(&self.dir).map_or(true, |m| m.ids.iter().any(|i| *i == self.reg))
    }

    pub fn is_signed_in(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst) && !self.marked() && matches!(self.load(), Ok(Some(_)))
    }

    /// Notices the user must see (an unconfirmed revocation of a replaced token), each once.
    pub async fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().await.notices)
    }

    // -- access token --

    /// A usable access token, renewed first when needed. Never refreshes before `earliest_refresh_at`.
    pub async fn access_token(&self) -> Result<String, AuthError> {
        if self.stopped.load(Ordering::SeqCst) || self.marked() {
            return Err(AuthError::NotSignedIn);
        }
        let mut g = self.inner.lock().await;
        // Sign-out may have run while this waited.
        if self.stopped.load(Ordering::SeqCst) || self.marked() {
            return Err(AuthError::NotSignedIn);
        }
        let out = self.access_locked(&mut g).await;
        // R4: a sign-out that started during any await above has the last word; no token is handed out.
        if out.is_ok() && self.stopped.load(Ordering::SeqCst) {
            return Err(AuthError::NotSignedIn);
        }
        out
    }

    async fn access_locked(&self, g: &mut Inner) -> Result<String, AuthError> {
        if g.unpersisted.is_some() {
            self.retry_persist(g).await?;
        }
        if g.terminal {
            return Err(AuthError::SignInAgain);
        }
        let rec = self.load()?.ok_or(AuthError::NotSignedIn)?;
        let now = (self.now)();
        if now < rec.expires_at - SKEW_SECS {
            return Ok(rec.access);
        }
        if now < rec.earliest_refresh_at {
            return if now < rec.expires_at { Ok(rec.access) } else { Err(AuthError::TooEarly) };
        }
        self.refresh_locked(g, rec).await
    }

    /// Save the replacement kept in memory. The spent refresh token is never sent again.
    async fn retry_persist(&self, g: &mut Inner) -> Result<(), AuthError> {
        let u = g.unpersisted.as_ref().expect("checked");
        self.persist(&u.rec, u.superseded.as_deref()).map_err(|_| AuthError::NotPersisted)?;
        let u = g.unpersisted.take().expect("checked");
        if let Some(old) = u.superseded {
            self.revoke_superseded(g, &old, &u.rec.client_id).await;
        }
        Ok(())
    }

    /// At the cap of unrevoked replaced tokens, try to revoke them first; still capped means refuse BEFORE the refresh
    /// token is spent (a rotation that cannot be recorded would strand the chain).
    async fn make_room(&self, g: &mut Inner, rec: &Record) -> Result<(), AuthError> {
        let mut p = self.pending()?;
        if p.len() < MAX_PENDING {
            return Ok(());
        }
        let mut left = Vec::new();
        for t in p.drain(..) {
            if t == rec.refresh {
                left.push(t); // never revoke the token in use
                continue;
            }
            if let Err(why) = self.revoke(&t, &rec.client_id).await {
                // R5: a failed revoke is told to the user even when the refresh then goes ahead.
                g.notices.push(unconfirmed_notice(&why));
                left.push(t);
            }
        }
        self.save_pending(&left)?;
        if left.len() >= MAX_PENDING { Err(AuthError::TooManyUnrevoked) } else { Ok(()) }
    }

    async fn refresh_locked(&self, g: &mut Inner, rec: Record) -> Result<String, AuthError> {
        self.settle_orphans(g, &rec.client_id).await?;
        self.make_room(g, &rec).await?;
        let form = [("grant_type", "refresh_token"), ("refresh_token", rec.refresh.as_str()), ("client_id", rec.client_id.as_str()), ("resource", RESOURCE)];
        let r = send(self.http.post(&self.ep.token).form(&form)).await?;
        match r.status {
            200 => {}
            400 | 401 | 403 => {
                g.terminal = true;
                // Durable: a restart must not retry the rejected token. The record stays for sign-out to revoke.
                let _ = set_mark(&self.dir, &self.reg, true);
                return Err(AuthError::SignInAgain);
            }
            429 | 500..=599 => return Err(AuthError::Temporary(format!("OpenAI answered {}", r.status))),
            _ => return Err(protocol(&r)),
        }
        let t: TokenResp = match serde_json::from_str(&r.body) {
            Ok(t) => t,
            Err(_) => {
                // H2: a malformed 200 may still have minted a replacement; it is revoked (or queued), never dropped.
                let minted = serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.get("refresh_token").and_then(Value::as_str).map(str::to_owned));
                let e = AuthError::Protocol("the renewed sign-in was not understood".into());
                return Err(match minted.filter(|m| *m != rec.refresh) {
                    // The stored refresh token is now spent in a rotation that cannot be used: sign in again.
                    Some(m) => self.end_chain(g, &rec, Some(m), e).await,
                    None => e,
                });
            }
        };
        // M3: only an EXPLICIT scope without the plan permission is refused (RFC 6749 5.1: an absent scope is unchanged).
        if t.scope.as_deref().is_some_and(|sc| !sc.split_whitespace().any(|x| x == PLAN_SCOPE)) {
            return Err(self.end_chain(g, &rec, t.refresh_token.clone(), AuthError::PlanRemoved).await);
        }
        let now = (self.now)();
        let superseded = t.refresh_token.as_ref().filter(|n| **n != rec.refresh).map(|_| rec.refresh.clone());
        let new = Record {
            client_id: rec.client_id.clone(),
            access: t.access_token,
            refresh: t.refresh_token.unwrap_or(rec.refresh),
            expires_at: now + t.expires_in,
            earliest_refresh_at: t.earliest_refresh_at,
        };
        if self.persist(&new, superseded.as_deref()).is_err() {
            // Keep the replacement in protected memory; block inference until it is saved.
            g.unpersisted = Some(Unpersisted { rec: new, superseded });
            return Err(AuthError::NotPersisted);
        }
        if let Some(old) = superseded {
            self.revoke_superseded(g, &old, &new.client_id).await;
        }
        Ok(new.access)
    }

    /// Revoke a replaced token and record the outcome; a failure is told to the user, never swallowed.
    async fn revoke_superseded(&self, g: &mut Inner, old: &str, client_id: &str) {
        match self.revoke(old, client_id).await {
            Ok(()) => {
                // H4: fail closed. An unreadable list is left untouched (never read as empty and deleted); a revoked
                // token left listed is harmless and is retried.
                if let Ok(p) = self.pending() {
                    let left: Vec<String> = p.into_iter().filter(|t| t != old).collect();
                    let _ = self.save_pending(&left);
                }
            }
            Err(why) => g.notices.push(unconfirmed_notice(&why)),
        }
    }

    /// RFC 7009 revocation with backoff on a network error, 429 or 5xx. Ok means only "OpenAI accepted it".
    async fn revoke(&self, token: &str, client_id: &str) -> Result<(), String> {
        let form = [("token", token), ("token_type_hint", "refresh_token"), ("client_id", client_id)];
        let mut last = String::new();
        for attempt in 0..=self.backoff.len() {
            if attempt > 0 {
                tokio::time::sleep(self.backoff[attempt - 1]).await;
            }
            match send(self.http.post(&self.ep.revoke).form(&form)).await {
                Ok(r) if r.status == 200 => return Ok(()),
                Ok(r) if r.status == 429 || r.status >= 500 => last = format!("OpenAI answered {}", r.status),
                Ok(r) => return Err(format!("OpenAI answered {}", r.status)),
                Err(_) => last = "OpenAI could not be reached".into(),
            }
        }
        Err(last)
    }

    // -- sign-out --

    /// Stop requests, revoke every refresh token held (current, still-superseded, unsaved), check local deletion.
    /// Serialized with refresh.
    pub async fn sign_out(&self) -> SignOut {
        self.signout_gen.fetch_add(1, Ordering::SeqCst);
        self.stopped.store(true, Ordering::SeqCst);
        let mut g = self.inner.lock().await;
        // M1: a sign-in that held the lock may have lifted the stop meanwhile; sign-out has the last word.
        self.stopped.store(true, Ordering::SeqCst);
        let mut unreadable = 0usize;
        let mut tokens: Vec<String> = Vec::new();
        let mut client_id: Option<String> = None;
        let mut local_failure: Option<String> = None;
        // Mark first: if anything below fails to delete, a restart must not bring the sign-in back.
        let mut marker_failed = false;
        let mut tombstoned = false;
        if let Err(e) = set_mark(&self.dir, &self.reg, true) {
            marker_failed = true;
            local_failure = Some(why(&e));
        }
        let add = |t: &str, tokens: &mut Vec<String>| {
            if !t.is_empty() && !tokens.iter().any(|x| x == t) {
                tokens.push(t.to_owned());
            }
        };
        match self.load() {
            Ok(Some(r)) => {
                add(&r.refresh, &mut tokens);
                client_id = Some(r.client_id);
            }
            Ok(None) => {}
            Err(e) => {
                // M2: a token that could not be read could not be revoked: not "accepted".
                unreadable += 1;
                local_failure = Some(why(&e));
            }
        }
        for o in std::mem::take(&mut g.orphans) {
            add(&o, &mut tokens);
        }
        if let Some(u) = g.unpersisted.take() {
            add(&u.rec.refresh, &mut tokens);
            if let Some(s) = &u.superseded {
                add(s, &mut tokens);
            }
            client_id.get_or_insert(u.rec.client_id);
        }
        match self.pending() {
            Ok(p) => p.iter().for_each(|t| add(t, &mut tokens)),
            Err(e) => {
                unreadable += 1;
                local_failure = Some(why(&e));
            }
        }
        if client_id.is_none() {
            client_id = self.registration().ok().flatten().map(|r| r.client_id);
        }
        let (mut accepted, mut keep) = (0usize, Vec::new());
        for t in &tokens {
            let ok = match &client_id {
                Some(c) => self.revoke(t, c).await.is_ok(),
                None => false,
            };
            if ok { accepted += 1 } else { keep.push(t.clone()) }
        }
        // OpenAI's guide: finish signing out locally and tell the user revocation was not confirmed. So the pending
        // list goes too, even for tokens it could not revoke; the user's Disconnect in ChatGPT closes them.
        if let Err(e) = self.save_pending(&[]) {
            local_failure.get_or_insert(why(&e));
        }
        if let Deleted::Failed(w) = self.vault.delete(&record_account(&self.reg)) {
            local_failure.get_or_insert(w);
            // R3: the delete failed; if the signed-out marker could not be written either, overwrite the record with a
            // tombstone so a restart still finds no sign-in. If even that fails, the failure text says it may come back.
            if marker_failed && self.vault.set(&record_account(&self.reg), TOMBSTONE) {
                tombstoned = true;
            }
        }
        let _ = tombstoned; // still reported as a failure: the stored bytes remain, but a restart finds no sign-in
        if local_failure.is_none() {
            // Everything local is deleted: the mark has done its job.
            if let Err(e) = set_mark(&self.dir, &self.reg, false) {
                local_failure = Some(why(&e));
            }
        }
        g.terminal = false;
        g.notices.clear();
        SignOut { accepted, unconfirmed: keep.len() + unreadable, local_failure }
    }

    // -- sign-in --

    /// Start sign-in: bind the loopback listener and build the authorization URL.
    pub async fn begin_sign_in(&self, host_id: &str) -> Result<SignIn, AuthError> {
        let reg = self.registration()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|_| AuthError::Storage("could not open the local sign-in listener".into()))?;
        let port = listener.local_addr().map_err(|_| AuthError::Storage("no local port".into()))?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
        let (verifier, state, nonce) = (random_b64(32), random_b64(24), random_b64(24));
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut u = url::Url::parse(&self.ep.authorize).map_err(|_| AuthError::Protocol("bad authorization endpoint".into()))?;
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", reg.as_ref().map_or(DYNAMIC_CLIENT, |r| r.client_id.as_str()))
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("scope", SCOPES)
                .append_pair("state", &state)
                .append_pair("nonce", &nonce)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("resource", RESOURCE);
            if reg.is_none() {
                q.append_pair("agent_name_hint", AGENT_NAME).append_pair("ext_agent_host_id", host_id);
            }
        }
        Ok(SignIn { url: u.to_string(), listener, redirect_uri, verifier, state, nonce, known_client: reg.map(|r| r.client_id), began: self.signout_gen.load(Ordering::SeqCst) })
    }

    /// Exchange the callback's code, verify the ID token and the plan scope, then save. A refresh token obtained
    /// for an unverified or unwanted sign-in is revoked, not kept.
    pub async fn complete_sign_in(&self, si: &SignIn, cb: Callback) -> Result<Option<String>, AuthError> {
        let mut g = self.inner.lock().await;
        if self.signout_gen.load(Ordering::SeqCst) != si.began {
            return Err(AuthError::SignedOutDuring);
        }
        // H3: an unsaved replacement is the only copy of a live token; save it before anything can clear it.
        if g.unpersisted.is_some() {
            self.retry_persist(&mut g).await?;
        }
        let client_id = match (&si.known_client, cb.client_id) {
            (Some(k), _) => k.clone(),
            (None, Some(c)) if !c.is_empty() => c,
            _ => return Err(AuthError::Protocol("the callback carried no client id".into())),
        };
        self.settle_orphans(&mut g, &client_id).await?;
        // The issued id is kept before the exchange: a code can fail after registration succeeded. Re-read under the
        // lock: a first sign-in that finished meanwhile owns the registration and is never overwritten.
        if si.known_client.is_none() {
            match self.registration()? {
                Some(r) if r.client_id != client_id => {
                    return Err(AuthError::Protocol("another sign-in registered this computer first; start the sign-in again".into()));
                }
                Some(_) => {}
                None => {
                    // H: a record or pending token without a registration must not be re-bound to a new client.
                    if self.has_unregistered_tokens() {
                        return Err(AuthError::UnregisteredSignIn);
                    }
                    self.write(&reg_account(&self.reg), &Registration { client_id: client_id.clone(), subject: None, issuer: None, sid: None, label: None })?
                }
            }
        }
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", cb.code.as_str()),
            ("code_verifier", si.verifier.as_str()),
            ("redirect_uri", si.redirect_uri.as_str()),
            ("resource", RESOURCE),
        ];
        let r = send(self.http.post(&self.ep.token).form(&form)).await?;
        if r.status != 200 {
            return Err(protocol(&r));
        }
        // From here on, any refusal revokes the refresh token this exchange just minted: it is never kept unused.
        let t: TokenResp = match serde_json::from_str(&r.body) {
            Ok(t) => t,
            Err(_) => {
                let minted = serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.get("refresh_token").and_then(Value::as_str).map(str::to_owned));
                let e = AuthError::Protocol("the sign-in answer was not understood".into());
                return Err(match minted {
                    Some(m) => self.revoked(&mut g, &m, &client_id, e).await,
                    None => e,
                });
            }
        };
        let (Some(id_token), Some(refresh)) = (t.id_token.clone(), t.refresh_token.clone()) else {
            let e = AuthError::Protocol("the sign-in answer lacked a token".into());
            return Err(match t.refresh_token {
                Some(m) => self.revoked(&mut g, &m, &client_id, e).await,
                None => e,
            });
        };
        let claims = match self.vet(&id_token, &client_id, &si.nonce, t.scope.as_deref().unwrap_or_default()).await {
            Ok(c) => c,
            Err(e) => return Err(self.revoked(&mut g, &refresh, &client_id, e).await),
        };
        let reg = match self.registration() {
            Ok(r) => r.unwrap_or(Registration { client_id: client_id.clone(), subject: None, issuer: None, sid: None, label: None }),
            Err(e) => return Err(self.revoked(&mut g, &refresh, &client_id, e).await),
        };
        match &reg.subject {
            Some(s) if *s != claims.sub => return Err(self.revoked(&mut g, &refresh, &client_id, AuthError::AccountMismatch).await),
            Some(_) => {}
            None => {
                let named = Registration { client_id: client_id.clone(), subject: Some(claims.sub.clone()), issuer: Some(ISSUER.into()), sid: claims.sid.clone(), label: claims.email.clone() };
                if let Err(e) = self.write(&reg_account(&self.reg), &named) {
                    return Err(self.revoked(&mut g, &refresh, &client_id, e).await);
                }
            }
        }
        if self.signout_gen.load(Ordering::SeqCst) != si.began {
            return Err(self.revoked(&mut g, &refresh, &client_id, AuthError::SignedOutDuring).await);
        }
        // R2: an unreadable existing record is an error, not "no record" (its token would be overwritten unrevoked).
        let old = match self.load() {
            Ok(r) => r.filter(|r| r.refresh != refresh).map(|r| (r.refresh, r.client_id)),
            Err(e) => return Err(self.revoked(&mut g, &refresh, &client_id, e).await),
        };
        let rec = Record {
            client_id: client_id.clone(),
            access: t.access_token,
            refresh,
            expires_at: (self.now)() + t.expires_in,
            earliest_refresh_at: t.earliest_refresh_at,
        };
        // T2: a failure before the record write leaves the stored record (and its refresh token) untouched.
        if let Err(e) = self.persist_pending(old.as_ref().map(|o| o.0.as_str())) {
            return Err(self.revoked(&mut g, &rec.refresh, &client_id, e).await);
        }
        if let Err((e, may_have_written)) = self.write_staged(&record_account(&self.reg), &rec) {
            // H1: the signed-out mark stays until the new record is saved, so an old record cannot come back.
            // A write whose read-back failed may still have replaced the record: retire it so the (now revoked) tokens
            // in it are never served. A failure before the store changed (U2) leaves the existing record alone.
            if may_have_written {
                let _ = self.retire_record();
            } else if let (Some((o, _)), Ok(p)) = (&old, self.pending()) {
                // The old record stays current, so its token leaves the revocation queue again (a full queue would
                // revoke the token in use).
                let _ = self.save_pending(&p.into_iter().filter(|t| t != o).collect::<Vec<_>>());
            }
            return Err(self.revoked(&mut g, &rec.refresh, &client_id, e).await);
        }
        // Only a completed sign-in clears the signed-out mark, and only after the record is saved and read back.
        if let Err(e) = set_mark(&self.dir, &self.reg, false) {
            // The record is saved but the mark could not be lifted; the token is revoked, so retire the record by checked means.
            let _ = self.retire_record();
            return Err(self.revoked(&mut g, &rec.refresh, &client_id, e).await);
        }
        g.terminal = false;
        g.unpersisted = None;
        self.lift_stop(si.began);
        if let Some((o, old_client)) = old {
            // The superseded token is revoked with the client it was issued to, not the new sign-in's.
            self.revoke_superseded(&mut g, &o, &old_client).await;
        }
        Ok(claims.email)
    }

    /// A stored (non-tombstone) record or a non-empty pending list. Unreadable counts as present: fail closed.
    fn has_unregistered_tokens(&self) -> bool {
        let record = match self.vault.try_get(&record_account(&self.reg)) {
            Ok(None) => false,
            Ok(Some(v)) => v != TOMBSTONE,
            Err(_) => true,
        };
        record || self.pending().map_or(true, |p| !p.is_empty())
    }

    /// Revoke a refresh token that will not be kept; hands the original error back, extended when the revoke fails.
    /// A failed revoke is told to the user in the returned error, never swallowed. A token that can be neither revoked
    /// nor saved to the pending list is held in memory (`Inner::orphans`) for sign-out and the next attempt (R1).
    async fn revoked(&self, g: &mut Inner, refresh: &str, client_id: &str, e: AuthError) -> AuthError {
        match self.revoke(refresh, client_id).await {
            Ok(()) => e,
            Err(why) => {
                if !self.queue_pending(refresh) {
                    g.orphans.push(refresh.to_owned());
                }
                // Several unconfirmed revokes for one failure stay one Unrevoked, with every reason.
                match e {
                    AuthError::Unrevoked { cause, why: prior } => AuthError::Unrevoked { cause, why: format!("{prior}; {why}") },
                    other => AuthError::Unrevoked { cause: Box::new(other), why },
                }
            }
        }
    }

    /// Add `token` to the pending-revocation list (true when it is durably listed).
    fn queue_pending(&self, token: &str) -> bool {
        match self.pending() {
            Ok(mut p) => {
                if p.iter().any(|t| t == token) {
                    return true;
                }
                p.push(token.to_owned());
                self.save_pending(&p).is_ok()
            }
            Err(_) => false,
        }
    }

    /// Orphaned tokens get another try (revoke, else list); while one cannot be handled, nothing new is started.
    async fn settle_orphans(&self, g: &mut Inner, client_id: &str) -> Result<(), AuthError> {
        for t in std::mem::take(&mut g.orphans) {
            if let Err(why) = self.revoke(&t, client_id).await {
                g.notices.push(unconfirmed_notice(&why));
                if !self.queue_pending(&t) {
                    g.orphans.push(t);
                }
            }
        }
        if g.orphans.is_empty() {
            Ok(())
        } else {
            Err(AuthError::Storage("a sign-in token that could not be revoked cannot be saved either".into()))
        }
    }

    /// Lift the sign-out stop after a completed sign-in, unless a sign-out began meanwhile (it bumps the generation
    /// before it stops, so checking after the store closes the window).
    fn lift_stop(&self, began: u64) {
        self.stopped.store(false, Ordering::SeqCst);
        if self.signout_gen.load(Ordering::SeqCst) != began {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    async fn fetch_jwks(&self) -> Result<Value, AuthError> {
        let r = send(self.http.get(&self.ep.jwks)).await?;
        if r.status != 200 {
            return Err(protocol(&r));
        }
        serde_json::from_str(&r.body).map_err(|_| AuthError::Protocol("the signing keys were not understood".into()))
    }

    /// Check the ID token and the plan scope. An unknown key id triggers at most ONE refetch of the signing keys.
    async fn vet(&self, id_token: &str, client_id: &str, nonce: &str, scope: &str) -> Result<Claims, AuthError> {
        let check = |jwks: &Value| verify_id_token(id_token, jwks, ISSUER, client_id, nonce, (self.now)());
        let claims = match check(&self.fetch_jwks().await?) {
            Err(IdTokenError::UnknownKey) => check(&self.fetch_jwks().await?),
            other => other,
        };
        let claims = claims.map_err(|e| match e {
            IdTokenError::UnknownKey => AuthError::Protocol("the ID token is signed by an unknown key".into()),
            IdTokenError::Refused(w) => AuthError::Protocol(w),
        })?;
        if !scope.split_whitespace().any(|s| s == PLAN_SCOPE) {
            return Err(AuthError::PlanNotEnabled);
        }
        Ok(claims)
    }
}

fn random_b64(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::rngs::OsRng.fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

// ---- ID token ---------------------------------------------------------------------------------------------

pub struct Claims {
    pub sub: String,
    pub sid: Option<String>,
    pub email: Option<String>,
}

/// Seconds of clock slack on `exp`.
const EXP_LEEWAY_SECS: i64 = 30;

/// Why an ID token was refused. `UnknownKey` is the one case worth a single JWKS refetch (key rotation).
#[derive(Debug, PartialEq)]
pub enum IdTokenError {
    UnknownKey,
    Refused(String),
}

/// Signature (RS256 only, whatever the header says; against the JWKS key named by `kid` whose own `kty`/`alg`/`use`
/// agree), issuer, audience, expiry and nonce. Anything else fails.
pub fn verify_id_token(jwt: &str, jwks: &Value, issuer: &str, client_id: &str, nonce: &str, now: i64) -> Result<Claims, IdTokenError> {
    let bad = |w: &str| IdTokenError::Refused(format!("the ID token {w}"));
    let parts: Vec<&str> = jwt.split('.').collect();
    let [h, p, s] = parts[..] else { return Err(bad("is malformed")) };
    let dec = |x: &str| URL_SAFE_NO_PAD.decode(x).map_err(|_| bad("is malformed"));
    let header: Value = serde_json::from_slice(&dec(h)?).map_err(|_| bad("is malformed"))?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err(bad("uses an unsupported signature"));
    }
    let kid = header.get("kid").and_then(Value::as_str).ok_or_else(|| bad("names no key"))?;
    let key = jwks
        .get("keys")
        .and_then(Value::as_array)
        .and_then(|ks| ks.iter().find(|k| k.get("kid").and_then(Value::as_str) == Some(kid)))
        .ok_or(IdTokenError::UnknownKey)?;
    let field = |k: &str| key.get(k).and_then(Value::as_str);
    if field("kty") != Some("RSA") || field("alg").is_some_and(|a| a != "RS256") || field("use").is_some_and(|u| u != "sig") {
        return Err(bad("is signed by a key that does not match its algorithm"));
    }
    let part = |k: &str| key.get(k).and_then(Value::as_str).ok_or_else(|| bad("is signed by a malformed key")).and_then(dec);
    let (n, e) = (part("n")?, part("e")?);
    let msg = format!("{h}.{p}");
    ring::rsa::PublicKeyComponents { n: &n, e: &e }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, msg.as_bytes(), &dec(s)?)
        .map_err(|_| bad("has a bad signature"))?;
    let c: Value = serde_json::from_slice(&dec(p)?).map_err(|_| bad("is malformed"))?;
    if c.get("iss").and_then(Value::as_str) != Some(issuer) {
        return Err(bad("has the wrong issuer"));
    }
    let aud_ok = match c.get("aud") {
        Some(Value::String(a)) => a == client_id,
        Some(Value::Array(a)) => a.iter().any(|a| a.as_str() == Some(client_id)),
        _ => false,
    };
    if !aud_ok {
        return Err(bad("is for another client"));
    }
    // OIDC Core 3.1.3.7: with several audiences, `azp` must name this client.
    if c.get("aud").and_then(Value::as_array).is_some_and(|a| a.len() > 1) && c.get("azp").and_then(Value::as_str) != Some(client_id) {
        return Err(bad("has several audiences and no matching authorized party"));
    }
    if c.get("exp").and_then(Value::as_i64).is_none_or(|e| e + EXP_LEEWAY_SECS <= now) {
        return Err(bad("has expired"));
    }
    if c.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return Err(bad("has the wrong nonce"));
    }
    let sub = c.get("sub").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| bad("names no account"))?;
    Ok(Claims { sub: sub.to_owned(), sid: c.get("sid").and_then(Value::as_str).map(str::to_owned), email: c.get("email").and_then(Value::as_str).map(str::to_owned) })
}

// ---- loopback callback ------------------------------------------------------------------------------------

pub struct SignIn {
    /// Open this in the system browser.
    pub url: String,
    listener: tokio::net::TcpListener,
    redirect_uri: String,
    verifier: String,
    state: String,
    nonce: String,
    known_client: Option<String>,
    /// `Auth::signout_gen` when this sign-in began.
    began: u64,
}

pub struct Callback {
    code: String,
    client_id: Option<String>,
}

impl SignIn {
    /// Wait for the browser's callback on `/auth/callback`. A request with another path, host or state is
    /// answered and ignored; the flow ends on a valid code, an `error`, or the timeout.
    pub async fn wait(&self) -> Result<Callback, AuthError> {
        tokio::time::timeout(CALLBACK_TIMEOUT, self.accept_loop()).await.map_err(|_| AuthError::Timeout)?
    }

    async fn accept_loop(&self) -> Result<Callback, AuthError> {
        let port = self.listener.local_addr().map(|a| a.port()).unwrap_or(0);
        loop {
            let Ok((mut sock, _)) = self.listener.accept().await else { continue };
            let mut buf = vec![0u8; 8192];
            let mut n = 0;
            while n < buf.len() {
                match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf[n..])).await {
                    Ok(Ok(k)) if k > 0 => n += k,
                    _ => break,
                }
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let target = req.lines().next().and_then(|l| l.strip_prefix("GET ")).and_then(|l| l.split(' ').next()).unwrap_or_default().to_owned();
            let host_ok = req.lines().any(|l| l.eq_ignore_ascii_case(&format!("host: 127.0.0.1:{port}")));
            let parsed = url::Url::parse(&format!("http://127.0.0.1{target}")).ok().filter(|u| u.path() == "/auth/callback" && host_ok);
            let Some(u) = parsed else {
                reply(&mut sock, 404, "Not found").await;
                continue;
            };
            let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
            if q.get("state") != Some(&self.state) {
                reply(&mut sock, 400, "This sign-in link does not belong to the current Patchbay sign-in.").await;
                continue;
            }
            if q.contains_key("error") {
                reply(&mut sock, 200, "Sign-in was not completed. You can close this tab and return to Patchbay.").await;
                return Err(AuthError::Declined);
            }
            let Some(code) = q.get("code").filter(|c| !c.is_empty()) else {
                reply(&mut sock, 400, "No sign-in code was received.").await;
                continue;
            };
            reply(&mut sock, 200, "Signed in. You can close this tab and return to Patchbay.").await;
            return Ok(Callback { code: code.clone(), client_id: q.get("client_id").cloned() });
        }
    }
}

/// A fixed page: nothing from the request is echoed back.
async fn reply(sock: &mut tokio::net::TcpStream, status: u16, msg: &str) {
    let body = format!("<!doctype html><meta charset=utf-8><title>Patchbay</title><p>{msg}");
    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body.as_bytes()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
    use std::sync::{Arc, Mutex as StdMutex};

    /// TEST-ONLY RSA key, generated for this file. It signs nothing real; no OpenAI or user key is involved.
    const KEY_B64: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCfK8HWozn77c1d9750axWh3KS+9rMAZATHXewUWfma0LNG4tBocXIHgtwGfW+EGvVGqe/TBO0o/m6/rLQnitbtdUffoei/tcNQJo1FGP7ER5lSfmAFPTmgnj+mKjlqw2i6UCCZMaeW97BjL8pzRasFPBCV4zwTvVTLNpJI5Mfk2Cg6r9xrofsTRouSA2/+8odi8A2XzMY9iUcwZL01r3H8U84UfRQSaOC2gy5QPRNFbNLPeKUwC1tCPHvJTKGSEzxumElXSWD+CYkSpcJNdrSNtarfTMQT9MrH0KjiVUMPsFhVW+OlbJERRRbPvl2F87K1xHbluSQNXavsKQYDcxWnAgMBAAECggEAdlFEiZRT6d1fJ1adkFR5hBRLslgXv1aZ5sj+UDKBxH8WhL7dRIXvyX2QqJJdbsnLQXfY+fdTg4F+OaTbVflywpjHkIj+RmOKh+3gXVizKJxAcH3YSoy0ZZy8m3wPqjkPhE9DrBypAyOjTlecGgvTkNSRT5nWcqXufhBWtTC7FnQbeHBKbS27e0zn2ooVSz2nMTMSEHlCPBKbu6edy5FdkJkh8HSk3gr6WbJl9HXWg3TciqKVhUHCESTjgaCLI+lJ0FhFcl/iS82WykcW0C0lDwhbbaS/MwfIIloeZPT5PALSTqejC/vqe7dwz4XwrVkB+A8k/kZJ30GFZ1ns6Vx9QQKBgQDKAKO4rwiD+WoND0uBxM5Ulyte+gDuzl1Z2/pXCUAe4NjjGtSXNxgbZ3VcsdErN7kSs3NM76pT9NvpSg0B77aD7dM9b0uFgxXWLuXbeFQI5tc/Uq6ZZdxpuVQ6zubPrQHrBRrtRUWpIPlPm2vNeqh9y7U62luNVNT0Uz7Tv4TOCQKBgQDJuBVUygfAqjPAc95K5Xqum8oLx0r525Dy/kJJJkfNLhGIR2r0som2FkEsB+vBE3cA1P/mWJj8m+RB/8NkgM/2kNwjSY75dMXR6mHKVWX9i0MtEWYfn/RK4/jiXLsTzaaYcDbysvmzU/uVurAD/jXq0F4TAZ29iUjly1LlABeyLwKBgDTazfv48IV3sWQRaHRgBozjsRl82NmjbZGhmXNEnF53/sgNsSqP4+LnwzGp5U0lm2tlQPoUi8DEBPaZxaWID32dsPQWNvCMSB5uzv4KEhLyM8gB3mWM3YtcTsnEcWhNoH7aKx2CTqPeWN2XkTGGsqeXsafgkqv8UmxLi9jj99/hAoGAA5E811YHUxHvflzONpbeV44rwY+RtN98Lb/vXinOJUPGTZmtu4wYwV6dYnD1a2GzvhEGQYWZlwYOwFgMlY9tnhervPgFDkZRZUf22MQv3I8E7hwbqT2D7XsgoKgxKsV9R77cSeh+X/yBO4GksT1iqLdsontp1btCzcWNvr0ErkMCgYEAqgk254w2frwjdX8DpH/0w5G+0OL81ouaKn/c9j3DDvqttvchipb1ez1/PsidriuxMR/K+9S3DCDwvcvZQFcSRGV2ysXPnnPXo8JR7khDhuR0FqGWJFfPeih5g9rxjfoTQkb+Wvl9C43YiD83qp4Uk3Px6dYUSeSSuGvZBX+oV7o=";
    const REG: &str = "reg1";
    const CLIENT: &str = "oaiapp_test";

    // ---- fakes ----

    #[derive(Default)]
    struct MemVault {
        m: StdMutex<HashMap<String, String>>,
        /// Writes to this exact account fail.
        fail_set: StdMutex<Option<String>>,
        fail_delete: AtomicBool,
        /// Reads of this exact account fail.
        fail_get: StdMutex<Option<String>>,
        /// (account, n): after n successful reads of it, every read fails.
        fail_get_after: StdMutex<Option<(String, usize)>>,
    }
    impl MemVault {
        fn get(&self, a: &str) -> Option<String> {
            self.m.lock().unwrap().get(a).cloned()
        }
        fn put(&self, a: &str, v: &str) {
            self.m.lock().unwrap().insert(a.into(), v.into());
        }
    }
    impl Vault for Arc<MemVault> {
        fn try_get(&self, a: &str) -> Result<Option<String>, String> {
            if self.fail_get.lock().unwrap().as_deref() == Some(a) {
                return Err("read refused".into());
            }
            if let Some((acct, n)) = self.fail_get_after.lock().unwrap().as_mut() {
                if acct == a {
                    if *n == 0 {
                        return Err("read refused".into());
                    }
                    *n -= 1;
                }
            }
            Ok(self.get(a))
        }
        fn set(&self, a: &str, v: &str) -> bool {
            if self.fail_set.lock().unwrap().as_deref() == Some(a) {
                return false;
            }
            self.put(a, v);
            true
        }
        fn delete(&self, a: &str) -> Deleted {
            if self.fail_delete.load(SeqCst) {
                return Deleted::Failed("locked".into());
            }
            if self.m.lock().unwrap().remove(a).is_some() { Deleted::Removed } else { Deleted::NotFound }
        }
    }

    type Handler = Arc<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;
    struct Mock {
        base: String,
        log: Arc<StdMutex<Vec<(String, String)>>>,
    }
    impl Mock {
        fn count(&self, path: &str) -> usize {
            self.bodies(path).len()
        }
        fn bodies(&self, path: &str) -> Vec<String> {
            self.log.lock().unwrap().iter().filter(|(p, _)| p == path).map(|(_, b)| b.clone()).collect()
        }
    }
    async fn mock(h: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> Mock {
        let h: Handler = Arc::new(h);
        let log = Arc::new(StdMutex::new(Vec::new()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let lg = log.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (h, lg) = (h.clone(), lg.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let (head_end, len) = loop {
                        let n = s.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                            let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                            break (i + 4, len);
                        }
                    };
                    while buf.len() < head_end + len {
                        let n = s.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let path = head.split(' ').nth(1).unwrap_or("").split('?').next().unwrap_or("").to_owned();
                    let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
                    lg.lock().unwrap().push((path.clone(), body.clone()));
                    let (status, out) = h(&path, &body);
                    let r = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}", out.len());
                    let _ = s.write_all(r.as_bytes()).await;
                });
            }
        });
        Mock { base, log }
    }

    fn tok(access: &str, refresh: &str, expires_in: i64, earliest: i64) -> String {
        serde_json::json!({"access_token": access, "refresh_token": refresh, "expires_in": expires_in, "earliest_refresh_at": earliest, "token_type": "Bearer", "scope": SCOPES}).to_string()
    }

    fn auth_for(vault: &Arc<MemVault>, base: &str, clock: &Arc<AtomicI64>) -> Auth<Arc<MemVault>> {
        let d = crate::test_support::TestDir::new("chatgpt-auth", "a");
        let path: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let mut a = auth_in(vault, base, clock, path);
        a.keep = Some(Box::new(d));
        a
    }

    fn auth_in(vault: &Arc<MemVault>, base: &str, clock: &Arc<AtomicI64>, dir: PathBuf) -> Auth<Arc<MemVault>> {
        let mut a = Auth::new(vault.clone(), REG.into(), Endpoints::for_test(base), dir);
        a.backoff = vec![Duration::ZERO; 2];
        a.limit = None;
        let c = clock.clone();
        a.now = Box::new(move || c.load(SeqCst));
        a
    }

    fn seed(v: &MemVault, refresh: &str, expires_at: i64, earliest: i64) {
        let r = Record { client_id: CLIENT.into(), access: "A1".into(), refresh: refresh.into(), expires_at, earliest_refresh_at: earliest };
        v.put(&record_account(REG), &serde_json::to_string(&r).unwrap());
        let g = Registration { client_id: CLIENT.into(), subject: Some("sub1".into()), issuer: Some(ISSUER.into()), sid: None, label: None };
        v.put(&reg_account(REG), &serde_json::to_string(&g).unwrap());
    }

    fn pending_of(v: &MemVault) -> Vec<String> {
        v.get(&pending_account(REG)).map(|s| serde_json::from_str(&s).unwrap()).unwrap_or_default()
    }

    fn clock(t: i64) -> Arc<AtomicI64> {
        Arc::new(AtomicI64::new(t))
    }

    fn ok_refresh() -> impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static {
        |path, _| match path {
            "/token" => (200, tok("A2", "R2", 3600, 4000)),
            _ => (200, String::new()),
        }
    }

    // ---- refresh / revoke ----

    #[tokio::test]
    async fn a_refresh_revokes_the_superseded_token() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await.unwrap(), "A2");
        let rv = m.bodies("/revoke");
        assert_eq!(rv.len(), 1, "the replaced token must be revoked");
        assert!(rv[0].contains("token=R1") && !rv[0].contains("R2"), "{rv:?}");
        assert!(rv[0].contains("client_id=oaiapp_test"));
        assert!(v.get(&record_account(REG)).unwrap().contains("\"R2\""));
        assert!(pending_of(&v).is_empty());
        assert!(a.take_notices().await.is_empty());
        let t = m.bodies("/token");
        assert!(t[0].contains("grant_type=refresh_token") && t[0].contains("resource=") && !t[0].contains("scope="), "{t:?}");
    }

    #[tokio::test]
    async fn an_unconfirmed_revoke_is_retried_recorded_and_told() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let m = mock(|p, _| if p == "/token" { (200, tok("A2", "R2", 3600, 4000)) } else { (503, String::new()) }).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await.unwrap(), "A2");
        assert_eq!(m.count("/revoke"), 3, "one try and two retries");
        assert_eq!(pending_of(&v), vec!["R1".to_string()], "kept for the next sign-out");
        let n = a.take_notices().await;
        assert_eq!(n.len(), 1);
        assert!(n[0].contains("could not confirm") && n[0].contains(text::LOGIN_CONNECTIONS), "{n:?}");
        assert!(a.take_notices().await.is_empty(), "told once");
    }

    #[tokio::test]
    async fn no_refresh_before_earliest_refresh_at() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1100));
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        // Expired, earliest not reached: refuse, no request.
        seed(&v, "R1", 1000, 1200);
        assert_eq!(a.access_token().await, Err(AuthError::TooEarly));
        // Near expiry but still valid and earliest not reached: the old token, no request.
        seed(&v, "R1", 1130, 1200);
        assert_eq!(a.access_token().await.unwrap(), "A1");
        assert_eq!(m.count("/token"), 0);
        // Earliest reached: refresh.
        c.store(1200, SeqCst);
        seed(&v, "R1", 1230, 1200);
        assert_eq!(a.access_token().await.unwrap(), "A2");
        assert_eq!(m.count("/token"), 1);
    }

    #[tokio::test]
    async fn a_fresh_token_needs_no_request() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        let m = mock(ok_refresh()).await;
        assert_eq!(auth_for(&v, &m.base, &c).access_token().await.unwrap(), "A1");
        assert_eq!(m.count("/token"), 0);
    }

    #[tokio::test]
    async fn a_terminal_failure_says_sign_in_again_and_stops_asking() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let m = mock(|_, _| (400, r#"{"error":"invalid_grant"}"#.into())).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::SignInAgain));
        // The sign-in is now ended durably (marker), so later calls, and a restart, say not signed in without asking OpenAI.
        assert_eq!(a.access_token().await, Err(AuthError::NotSignedIn));
        assert_eq!(m.count("/token"), 1, "no second request for a dead sign-in");
        let t = AuthError::SignInAgain.to_string();
        assert!(t.contains("does not switch to another account or an API key"));
    }

    #[tokio::test]
    async fn a_temporary_failure_keeps_the_credentials_and_retries_later() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let before = v.get(&record_account(REG));
        let m = mock(|_, _| (503, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        assert!(matches!(a.access_token().await, Err(AuthError::Temporary(_))));
        assert!(matches!(a.access_token().await, Err(AuthError::Temporary(_))));
        assert_eq!(m.count("/token"), 2);
        assert_eq!(v.get(&record_account(REG)), before);
    }

    #[tokio::test]
    async fn a_refresh_that_cannot_be_saved_blocks_and_never_resends_the_spent_token() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        *v.fail_set.lock().unwrap() = Some(record_account(REG));
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::NotPersisted));
        assert_eq!(a.access_token().await, Err(AuthError::NotPersisted));
        assert_eq!(m.count("/token"), 1, "the spent refresh token is never sent again");
        assert_eq!(m.count("/revoke"), 0, "not revoked until the replacement is saved");
        *v.fail_set.lock().unwrap() = None;
        assert_eq!(a.access_token().await.unwrap(), "A2", "saved from memory");
        assert_eq!(m.count("/token"), 1);
        assert_eq!(m.bodies("/revoke").len(), 1);
        assert!(v.get(&record_account(REG)).unwrap().contains("\"R2\""));
    }

    #[tokio::test]
    async fn concurrent_requests_refresh_once() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let m = mock(ok_refresh()).await;
        let a = Arc::new(auth_for(&v, &m.base, &c));
        let hs: Vec<_> = (0..4).map(|_| { let a = a.clone(); tokio::spawn(async move { a.access_token().await }) }).collect();
        for h in hs {
            assert_eq!(h.await.unwrap().unwrap(), "A2");
        }
        assert_eq!(m.count("/token"), 1);
    }

    // ---- sign-out ----

    #[tokio::test]
    async fn sign_out_revokes_every_token_held_and_deletes_them() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        v.put(&pending_account(REG), r#"["R0"]"#);
        let m = mock(|_, _| (200, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let o = a.sign_out().await;
        assert_eq!((o.accepted, o.unconfirmed, o.local_failure.clone()), (2, 0, None));
        let all = m.bodies("/revoke").join(" ");
        assert!(all.contains("token=R1") && all.contains("token=R0"), "{all}");
        assert!(v.get(&record_account(REG)).is_none() && v.get(&pending_account(REG)).is_none(), "no token left");
        let msg = o.message();
        assert!(msg.contains("OpenAI accepted the sign-out") && msg.contains(text::LOGIN_CONNECTIONS), "{msg}");
        assert!(msg.contains("does not remove Patchbay's access to your ChatGPT plan"));
        assert!(!msg.to_lowercase().contains("verified"), "a revoke 200 proves nothing more: {msg}");
        assert_eq!(a.access_token().await, Err(AuthError::NotSignedIn), "requests stop");
    }

    #[tokio::test]
    async fn sign_out_also_revokes_an_unsaved_replacement_and_its_predecessor() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        *v.fail_set.lock().unwrap() = Some(record_account(REG));
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::NotPersisted));
        *v.fail_set.lock().unwrap() = None;
        let o = a.sign_out().await;
        let all = m.bodies("/revoke").join(" ");
        assert!(all.contains("token=R1") && all.contains("token=R2"), "{all}");
        assert_eq!(o.unconfirmed, 0);
    }

    #[tokio::test]
    async fn an_unconfirmed_sign_out_says_so_and_still_clears_every_local_token() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        v.put(&pending_account(REG), r#"["R0"]"#);
        let m = mock(|_, _| (503, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let o = a.sign_out().await;
        assert_eq!((o.accepted, o.unconfirmed), (0, 2));
        let msg = o.message();
        assert!(msg.contains("could not confirm that OpenAI accepted the sign-out") && msg.contains(text::LOGIN_CONNECTIONS), "{msg}");
        assert!(!msg.contains("OpenAI accepted the sign-out.") && !msg.to_lowercase().contains("verified"));
        assert!(v.get(&record_account(REG)).is_none() && v.get(&pending_account(REG)).is_none(), "no token left locally");
        assert_eq!(m.count("/revoke"), 6, "each token tried with backoff");
    }

    #[tokio::test]
    async fn a_sign_in_that_could_not_be_deleted_does_not_come_back_after_a_restart() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let d = crate::test_support::TestDir::new("chatgpt-restart", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let m = mock(ok_refresh()).await;
        v.fail_delete.store(true, SeqCst);
        let o = auth_in(&v, &m.base, &c, dir.clone()).sign_out().await;
        assert!(o.local_failure.is_some());
        assert!(v.get(&record_account(REG)).is_some(), "the delete failed: the token is still stored");
        // "Restart": a new Auth over the same keyring and data folder.
        v.fail_delete.store(false, SeqCst);
        let again = auth_in(&v, &m.base, &c, dir.clone());
        assert!(!again.is_signed_in());
        assert_eq!(again.access_token().await, Err(AuthError::NotSignedIn));
        assert_eq!(m.count("/token"), 0, "a signed-out sign-in is never refreshed");
        // A retried sign-out finishes the deletion and lifts the mark.
        let o2 = again.sign_out().await;
        assert_eq!(o2.local_failure, None);
        assert!(v.get(&record_account(REG)).is_none());
        assert!(!read_marks(&dir).unwrap().ids.contains(&REG.to_string()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join(SIGNED_OUT_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn a_marker_that_cannot_be_written_is_part_of_the_failure_text() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        let m = mock(|_, _| (200, String::new())).await;
        let a = auth_in(&v, &m.base, &c, PathBuf::from("/nonexistent-patchbay-dir/x"));
        let o = a.sign_out().await;
        assert!(o.local_failure.as_deref().is_some_and(|w| w.contains(SIGNED_OUT_FILE)), "{o:?}");
        assert!(o.message().contains("could not remove the sign-in"));
    }

    #[tokio::test]
    async fn a_new_sign_in_clears_the_mark() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (500, String::new())).await;
        let d = crate::test_support::TestDir::new("chatgpt-mark", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        set_mark(&dir, REG, true).unwrap();
        let a = auth_in(&v, &m.base, &c, dir.clone());
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        assert!(!a.is_signed_in());
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        a.complete_sign_in(&si, cb.unwrap()).await.unwrap();
        assert!(a.is_signed_in());
        assert_eq!(a.access_token().await.unwrap(), "A1");
    }

    #[tokio::test]
    async fn at_the_pending_cap_a_refresh_is_refused_before_the_token_is_spent() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        v.put(&pending_account(REG), r#"["P1","P2","P3","P4"]"#);
        let m = mock(|p, _| if p == "/token" { (200, tok("A2", "R2", 3600, 4000)) } else { (503, String::new()) }).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::TooManyUnrevoked));
        assert_eq!(m.count("/token"), 0, "the refresh token must not be spent");
        assert_eq!(m.count("/revoke"), 12, "each pending token retried with backoff");
        assert_eq!(pending_of(&v).len(), 4);
        assert!(v.get(&record_account(REG)).unwrap().contains("\"R1\""));
        let t = AuthError::TooManyUnrevoked.to_string();
        assert!(t.contains("Sign out in Patchbay") && t.contains(text::LOGIN_CONNECTIONS), "{t}");
    }

    #[tokio::test]
    async fn at_the_pending_cap_a_successful_retry_lets_the_refresh_go_ahead() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        v.put(&pending_account(REG), r#"["P1","P2","P3","P4"]"#);
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await.unwrap(), "A2");
        assert_eq!(m.count("/token"), 1);
        assert_eq!(m.count("/revoke"), 5, "four pending plus the replaced token");
        assert!(pending_of(&v).is_empty());
    }

    #[tokio::test]
    async fn sign_out_reports_a_failed_local_deletion() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        v.fail_delete.store(true, SeqCst);
        let m = mock(|_, _| (200, String::new())).await;
        let o = auth_for(&v, &m.base, &c).sign_out().await;
        assert_eq!(o.local_failure.as_deref(), Some("locked"));
        let msg = o.message();
        assert!(msg.contains("could not remove the sign-in from your system password store") && msg.contains(text::LOGIN_CONNECTIONS), "{msg}");
    }

    #[tokio::test]
    async fn every_user_text_with_a_sign_out_names_the_disconnect_path() {
        let n = text::not_removed();
        assert!(n.contains("ChatGPT > Settings > Security and login > Login connections") && n.contains("if Patchbay is listed with a remove option"), "{n}");
        for o in [SignOut { accepted: 1, unconfirmed: 0, local_failure: None }, SignOut { accepted: 0, unconfirmed: 1, local_failure: Some("x".into()) }] {
            assert!(o.message().contains(text::LOGIN_CONNECTIONS));
        }
        // C1: no text promises a Disconnect button; ChatGPT's screens may not have one.
        let texts = [
            text::not_removed(),
            SignOut { accepted: 0, unconfirmed: 2, local_failure: Some("x".into()) }.message(),
            SignOut { accepted: 1, unconfirmed: 0, local_failure: None }.message(),
            SignOut { accepted: 0, unconfirmed: 0, local_failure: None }.message(),
            unconfirmed_notice("OpenAI answered 500"),
            AuthError::TooManyUnrevoked.to_string(),
            AuthError::Unrevoked { cause: Box::new(AuthError::PlanRemoved), why: "x".into() }.to_string(),
        ];
        for t in &texts {
            assert!(!t.contains("Disconnect") && !t.contains("Sign in with ChatGPT >"), "{t}");
        }
    }

    // ---- network and secrets ----

    #[tokio::test]
    async fn the_refresh_and_revoke_calls_do_not_follow_a_redirect() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let (base, first, second) = crate::test_support::redirect_trap(307).await;
        let a = auth_for(&v, &base, &c);
        assert!(a.access_token().await.is_err());
        assert!(first.load(SeqCst) >= 1);
        let o = a.sign_out().await;
        assert_eq!(o.unconfirmed, 1);
        assert_eq!(second.load(SeqCst), 0, "a redirect target must never see a token");
    }

    #[tokio::test]
    async fn an_error_body_never_reaches_the_error_text() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let base = crate::test_support::error_server(418, r#"{"error":{"message":"your token SECRET-R1 is bad","code":"x"}}"#).await;
        let e = auth_for(&v, &base, &c).access_token().await.unwrap_err();
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains("SECRET") && !shown.contains("R1"), "{shown}");
        assert!(shown.contains("418"));
        if !crate::test_support::error_bodies_debug_on() {
            // The same must hold with the debug-body opt-in on.
            crate::test_support::with_error_bodies_debug("chatgpt_auth::tests::an_error_body_never_reaches_the_error_text");
        }
    }

    #[test]
    fn a_record_never_shows_a_token_in_debug() {
        let r = Record { client_id: "c".into(), access: "ACCESS-SECRET".into(), refresh: "REFRESH-SECRET".into(), expires_at: 1, earliest_refresh_at: 2 };
        assert!(!format!("{r:?}").contains("SECRET"));
    }

    #[test]
    fn discovery_must_name_endpoints_on_the_auth_origin() {
        let good = |k: &str, v: &str| {
            let mut d = serde_json::json!({"issuer": ISSUER, "authorization_endpoint": "https://auth.openai.com/api/accounts/authorize", "token_endpoint": "https://auth.openai.com/api/accounts/oauth/token", "jwks_uri": "https://auth.openai.com/.well-known/jwks.json", "revocation_endpoint": "https://auth.openai.com/api/accounts/oauth/revoke"});
            d[k] = Value::String(v.into());
            d
        };
        assert!(Endpoints::from_discovery(&good("issuer", ISSUER)).is_ok());
        for bad in ["http://auth.openai.com/x", "https://auth.openai.com:8443/x", "https://user@auth.openai.com/x", "https://auth.openai.com.evil.com/x", "https://evil.com/x", "https://127.0.0.1/x", "not a url"] {
            for k in ["authorization_endpoint", "token_endpoint", "jwks_uri", "revocation_endpoint"] {
                assert!(Endpoints::from_discovery(&good(k, bad)).is_err(), "{k} {bad}");
            }
        }
        assert!(Endpoints::from_discovery(&good("issuer", "https://auth.openai.com.evil.com")).is_err());
    }

    // ---- storage ----

    #[test]
    fn a_record_over_the_gate_is_refused_and_nothing_is_written() {
        let v = Arc::new(MemVault::default());
        let d = crate::test_support::TestDir::new("chatgpt-gate", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let mut a = Auth::new(v.clone(), REG.into(), Endpoints::for_test("http://127.0.0.1:1"), dir);
        a.limit = Some(WINDOWS_BLOB_LIMIT);
        let rec = |n: usize| Record { client_id: CLIENT.into(), access: "a".repeat(n), refresh: "r".repeat(120), expires_at: 1, earliest_refresh_at: 2 };
        assert!(a.write(&record_account(REG), &rec(1500)).is_ok(), "a worst-case JWT-sized access token fits");
        v.m.lock().unwrap().clear();
        let e = a.write(&record_account(REG), &rec(3000)).unwrap_err();
        assert!(matches!(e, AuthError::TooLarge { limit: 2560, .. }));
        assert!(v.get(&record_account(REG)).is_none(), "no splitting, no fallback");
        assert!(e.to_string().contains("Use an API key on this computer"));
    }

    #[test]
    fn c3_a_worst_case_record_keeps_a_margin_under_the_windows_gate() {
        // Run 3 sizes: access 2,106 B, refresh 196 B, a 47-character client id. No scope is stored; the client id is.
        let rec = Record { client_id: format!("oaiapp_{}", "a".repeat(40)), access: "a".repeat(2106), refresh: "r".repeat(196), expires_at: 1_800_000_000, earliest_refresh_at: 1_800_000_000 };
        let json = serde_json::to_string(&rec).unwrap();
        assert!(json.len() <= 2420, "{} bytes: too little margin under 2,560", json.len());
        assert!(json.contains("oaiapp") && !json.contains("\"s\":"), "the client id is stored, the scope is not");
        assert!(gate(&json, Some(WINDOWS_BLOB_LIMIT)).is_ok());
    }

    #[tokio::test]
    async fn w1_a_stored_sign_in_without_its_registration_is_never_re_bound_to_a_new_client() {
        for (record, pending) in [(true, false), (false, true)] {
            let (v, c) = (Arc::new(MemVault::default()), clock(1000));
            if record {
                seed(&v, "OLD", 5000, 3000);
            }
            if pending {
                v.put(&pending_account(REG), r#"["P1"]"#);
            }
            v.m.lock().unwrap().remove(&reg_account(REG)); // the registration is gone
            let m = mock(|_, _| (500, String::new())).await;
            let a = auth_for(&v, &m.base, &c);
            let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
            let m = token_and_revoke(sign_in_answer("MINTED"), 200, || {}).await;
            let a = auth_for(&v, &m.base, &c);
            let cb = Callback { code: "C".into(), client_id: Some("oaiapp_new".into()) };
            assert_eq!(a.complete_sign_in(&si, cb).await, Err(AuthError::UnregisteredSignIn), "record {record} pending {pending}");
            assert!(v.get(&reg_account(REG)).is_none(), "no registration is written");
            assert_eq!(m.count("/token"), 0);
            assert!(AuthError::UnregisteredSignIn.to_string().contains("Sign out of ChatGPT in Patchbay first"));
            // Sign-out clears it, after which a sign-in may register.
            let o = a.sign_out().await;
            assert!(v.get(&record_account(REG)).is_none() && v.get(&pending_account(REG)).is_none(), "{o:?}");
        }
    }

    #[tokio::test]
    async fn w2_sign_out_revokes_the_stored_token_even_when_the_registration_is_unreadable() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        *v.fail_set.lock().unwrap() = Some(record_account(REG));
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::NotPersisted)); // R2 is held in memory only; R1 is stored
        *v.fail_set.lock().unwrap() = None;
        *v.fail_get.lock().unwrap() = Some(reg_account(REG)); // the registration cannot be read
        let o = a.sign_out().await;
        let rv = m.bodies("/revoke");
        assert!(rv.iter().any(|b| b.contains("token=R1") && b.contains("client_id=oaiapp_test")), "stored token revoked with its client: {rv:?}");
        assert!(rv.iter().any(|b| b.contains("token=R2") && b.contains("client_id=oaiapp_test")), "{rv:?}");
        assert_eq!(o.unconfirmed, 0, "{o:?}");
    }

    #[tokio::test]
    async fn w3_the_superseded_token_is_revoked_with_the_client_it_was_issued_to() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        // A record issued to an older client; the registration (and so the new sign-in) uses another.
        let old = Record { client_id: "oaiapp_old".into(), access: "A0".into(), refresh: "OLDTOK".into(), expires_at: 5000, earliest_refresh_at: 3000 };
        v.put(&record_account(REG), &serde_json::to_string(&old).unwrap());
        v.put(&reg_account(REG), &serde_json::to_string(&Registration { client_id: CLIENT.into(), subject: Some("sub1".into()), issuer: Some(ISSUER.into()), sid: None, label: None }).unwrap());
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_for(&v, &m.base, &c);
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        a.complete_sign_in(&si, cb.unwrap()).await.unwrap();
        let rv = m.bodies("/revoke");
        assert!(rv.len() == 1 && rv[0].contains("token=OLDTOK") && rv[0].contains("client_id=oaiapp_old"), "{rv:?}");
    }

    #[tokio::test]
    async fn c2_the_registration_survives_sign_out_and_the_next_sign_in_reuses_it() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        let m = mock(|_, _| (200, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let _ = a.sign_out().await;
        let g: Registration = serde_json::from_str(&v.get(&reg_account(REG)).expect("kept across sign-out")).unwrap();
        assert_eq!(g.client_id, CLIENT);
        let si = a.begin_sign_in("urn:uuid:another-host-id").await.unwrap();
        let q: HashMap<_, _> = url::Url::parse(&si.url).unwrap().query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], CLIENT, "the issued client id, not a new registration");
        assert!(!q.contains_key("agent_name_hint") && !q.contains_key("ext_agent_host_id"), "{q:?}");
    }

    #[test]
    fn a_failed_or_unverified_write_is_an_error() {
        let v = Arc::new(MemVault::default());
        *v.fail_set.lock().unwrap() = Some("x".into());
        let d = crate::test_support::TestDir::new("chatgpt-write", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let a = Auth::new(v.clone(), REG.into(), Endpoints::for_test("http://127.0.0.1:1"), dir);
        assert!(matches!(a.write("x", &"v"), Err(AuthError::Storage(_))));
    }

    #[test]
    fn raw_bytes_in_another_format_are_refused() {
        assert!(from_raw_bytes(b"{\"c\":1}".to_vec()).is_ok());
        let utf16: Vec<u8> = "{\"c\":1}".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert!(from_raw_bytes(utf16).is_err());
    }

    #[test]
    fn the_keyring_round_trips_and_removes_under_a_test_scoped_account() {
        let k = Keyring;
        let a = format!("chatgpt-login-test:{}", new_registration_id());
        assert_eq!(k.try_get(&a), Ok(None));
        assert!(k.set(&a, "v"));
        assert_eq!(k.try_get(&a), Ok(Some("v".into())));
        assert_eq!(k.delete(&a), Deleted::Removed);
        assert_eq!(k.try_get(&a), Ok(None));
    }

    #[test]
    fn the_host_id_is_made_once_kept_and_never_silently_replaced() {
        let d = crate::test_support::TestDir::new("chatgpt-host", "a");
        let dir: &std::path::Path = d.as_ref();
        let id = host_id(dir).unwrap();
        assert!(id.starts_with("urn:uuid:") && uuid::Uuid::parse_str(&id[9..]).is_ok());
        assert_eq!(host_id(dir).unwrap(), id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join(HOST_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(dir.join(HOST_FILE), "{broken").unwrap();
        assert!(matches!(host_id(dir), Err(AuthError::Storage(_))), "a damaged file is an error, not a new identity");
    }

    // ---- ID token ----

    fn keypair() -> ring::signature::RsaKeyPair {
        use base64::engine::general_purpose::STANDARD;
        ring::signature::RsaKeyPair::from_pkcs8(&STANDARD.decode(KEY_B64).unwrap()).unwrap()
    }

    /// (n, e) from a DER `RSAPublicKey` (SEQUENCE { INTEGER n, INTEGER e }), leading zeros dropped.
    fn rsa_parts(der: &[u8]) -> (Vec<u8>, Vec<u8>) {
        fn int(d: &[u8]) -> (Vec<u8>, &[u8]) {
            assert_eq!(d[0], 2);
            let (len, off) = if d[1] & 0x80 != 0 { let n = (d[1] & 0x7f) as usize; (d[2..2 + n].iter().fold(0usize, |a, b| a << 8 | *b as usize), 2 + n) } else { (d[1] as usize, 2) };
            let v: Vec<u8> = d[off..off + len].iter().copied().skip_while(|b| *b == 0).collect();
            (v, &d[off + len..])
        }
        let off = if der[1] & 0x80 != 0 { 2 + (der[1] & 0x7f) as usize } else { 2 };
        let (n, rest) = int(&der[off..]);
        (n, int(rest).0)
    }

    fn jwks(kid: &str, extra: Value) -> Value {
        let kp = keypair();
        let (n, e) = rsa_parts(kp.public().as_ref());
        let mut k = serde_json::json!({"kty": "RSA", "kid": kid, "n": URL_SAFE_NO_PAD.encode(n), "e": URL_SAFE_NO_PAD.encode(e)});
        if let (Some(o), Some(e)) = (k.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        serde_json::json!({"keys": [k]})
    }

    fn jwt(header: Value, claims: Value) -> String {
        let kp = keypair();
        let msg = format!("{}.{}", URL_SAFE_NO_PAD.encode(header.to_string()), URL_SAFE_NO_PAD.encode(claims.to_string()));
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), msg.as_bytes(), &mut sig).unwrap();
        format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig))
    }

    fn claims(now: i64) -> Value {
        serde_json::json!({"iss": ISSUER, "aud": CLIENT, "exp": now + 600, "nonce": "N", "sub": "sub1", "sid": "S1", "email": "me@example.com"})
    }

    fn hdr() -> Value {
        serde_json::json!({"alg": "RS256", "kid": "k1"})
    }

    fn check(t: &str, j: &Value, now: i64) -> Result<Claims, IdTokenError> {
        verify_id_token(t, j, ISSUER, CLIENT, "N", now)
    }

    #[test]
    fn a_good_id_token_is_accepted() {
        let c = check(&jwt(hdr(), claims(1000)), &jwks("k1", Value::Null), 1000).unwrap();
        assert_eq!((c.sub.as_str(), c.sid.as_deref(), c.email.as_deref()), ("sub1", Some("S1"), Some("me@example.com")));
    }

    #[test]
    fn a_bad_id_token_is_refused() {
        let k = jwks("k1", Value::Null);
        let good = jwt(hdr(), claims(1000));
        let refused = |t: &str| matches!(check(t, &k, 1000), Err(IdTokenError::Refused(_)));
        // tampered signature, and tampered payload under the old signature
        let mut parts: Vec<String> = good.split('.').map(str::to_owned).collect();
        let mut sig = URL_SAFE_NO_PAD.decode(&parts[2]).unwrap();
        sig[0] ^= 1;
        assert!(refused(&format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(sig))), "tampered signature");
        let mut c2 = claims(1000);
        c2["sub"] = "someone-else".into();
        parts[1] = URL_SAFE_NO_PAD.encode(c2.to_string());
        assert!(refused(&parts.join(".")), "tampered payload");
        // algorithms other than RS256, whatever the header says
        for alg in ["none", "HS256", "RS512", "ES256"] {
            assert!(refused(&jwt(serde_json::json!({"alg": alg, "kid": "k1"}), claims(1000))), "alg {alg}");
        }
        assert!(refused(&format!("{}.{}.", URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#), URL_SAFE_NO_PAD.encode(claims(1000).to_string()))));
        let mut wrong = claims(1000);
        wrong["aud"] = "other".into();
        assert!(refused(&jwt(hdr(), wrong)), "wrong aud");
        let mut wrong = claims(1000);
        wrong["aud"] = serde_json::json!(["x", "y"]);
        assert!(refused(&jwt(hdr(), wrong)), "aud list without the client");
        let multi = |azp: Option<&str>| {
            let mut c = claims(1000);
            c["aud"] = serde_json::json!([CLIENT, "other"]);
            if let Some(a) = azp {
                c["azp"] = a.into();
            }
            jwt(hdr(), c)
        };
        assert!(refused(&multi(None)), "several audiences need azp");
        assert!(refused(&multi(Some("other"))), "azp must be this client");
        assert!(check(&multi(Some(CLIENT)), &k, 1000).is_ok());
        let mut one = claims(1000);
        one["aud"] = serde_json::json!([CLIENT]);
        assert!(check(&jwt(hdr(), one), &k, 1000).is_ok(), "a single audience needs no azp");
        let mut wrong = claims(1000);
        wrong["nonce"] = "other".into();
        assert!(refused(&jwt(hdr(), wrong)), "wrong nonce");
        let mut wrong = claims(1000);
        wrong["iss"] = "https://evil.example".into();
        assert!(refused(&jwt(hdr(), wrong)), "wrong issuer");
        let mut wrong = claims(1000);
        wrong["sub"] = "".into();
        assert!(refused(&jwt(hdr(), wrong)), "no subject");
        assert!(refused("a.b"), "malformed");
        // expiry: past the leeway refused, inside it accepted
        let t = jwt(hdr(), claims(1000));
        assert!(matches!(check(&t, &k, 1600 + EXP_LEEWAY_SECS), Err(IdTokenError::Refused(_))));
        assert!(check(&t, &k, 1600 + EXP_LEEWAY_SECS - 1).is_ok());
        // a key whose own alg/kty/use disagree
        for extra in [serde_json::json!({"alg": "RS512"}), serde_json::json!({"use": "enc"}), serde_json::json!({"kty": "EC"})] {
            assert!(matches!(check(&good, &jwks("k1", extra), 1000), Err(IdTokenError::Refused(_))));
        }
    }

    #[test]
    fn an_unknown_key_id_is_its_own_error() {
        let t = jwt(serde_json::json!({"alg": "RS256", "kid": "rotated"}), claims(1000));
        assert_eq!(check(&t, &jwks("k1", Value::Null), 1000).err(), Some(IdTokenError::UnknownKey));
    }

    // ---- sign-in ----

    fn signin_mock(id_token: String, scope: &'static str, key_calls: Arc<std::sync::atomic::AtomicUsize>) -> impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static {
        move |path, _| match path {
            "/token" => (200, serde_json::json!({"access_token": "A1", "refresh_token": "R1", "id_token": id_token, "expires_in": 3600, "earliest_refresh_at": 2000, "scope": scope}).to_string()),
            "/jwks" => {
                key_calls.fetch_add(1, SeqCst);
                (200, jwks("k1", Value::Null).to_string())
            }
            _ => (200, String::new()),
        }
    }

    async fn browse(si: &SignIn, query: String) -> u16 {
        let port = si.listener.local_addr().unwrap().port();
        reqwest::get(format!("http://127.0.0.1:{port}/auth/callback?{query}")).await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn sign_in_registers_exchanges_verifies_and_stores_no_id_token() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:11111111-1111-4111-8111-111111111111").await.unwrap();
        let u = url::Url::parse(&si.url).unwrap();
        let q: HashMap<_, _> = u.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], DYNAMIC_CLIENT);
        assert_eq!((q["agent_name_hint"].as_str(), q["code_challenge_method"].as_str(), q["resource"].as_str()), (AGENT_NAME, "S256", RESOURCE));
        assert_eq!(q["ext_agent_host_id"], "urn:uuid:11111111-1111-4111-8111-111111111111");
        assert_eq!(q["scope"], SCOPES);
        assert!(q["redirect_uri"].starts_with("http://127.0.0.1:") && q["redirect_uri"].ends_with("/auth/callback"));
        assert_eq!(q["code_challenge"], URL_SAFE_NO_PAD.encode(Sha256::digest(si.verifier.as_bytes())));
        assert!(!q.contains_key("id_token_hint"));
        // A stray or wrong-state request is answered and ignored; the right one ends the wait.
        let m2 = mock(signin_mock(jwt(hdr(), claims(1000).as_object().map(|_| { let mut x = claims(1000); x["nonce"] = si.nonce.clone().into(); x }).unwrap()), SCOPES, calls.clone())).await;
        let a = auth_for(&v, &m2.base, &c);
        let port = si.listener.local_addr().unwrap().port();
        let drive = async {
            assert_eq!(reqwest::get(format!("http://127.0.0.1:{port}/other")).await.unwrap().status(), 404);
            assert_eq!(browse(&si, "code=X&state=wrong".into()).await, 400);
            browse(&si, format!("code=CODE1&state={}&client_id={CLIENT}", si.state)).await
        };
        let (wait, status) = tokio::join!(si.wait(), drive);
        assert_eq!(status, 200);
        let cb = wait.unwrap();
        let label = a.complete_sign_in(&si, cb).await.unwrap();
        assert_eq!(label.as_deref(), Some("me@example.com"));
        let t = m2.bodies("/token");
        assert!(t[0].contains("grant_type=authorization_code") && t[0].contains("client_id=oaiapp_test") && t[0].contains("code=CODE1") && t[0].contains(&format!("code_verifier={}", si.verifier)), "{t:?}");
        let rec = v.get(&record_account(REG)).unwrap();
        assert!(rec.contains("\"R1\"") && rec.contains("\"A1\"") && !rec.contains("eyJ"), "no ID token stored: {rec}");
        let g: Registration = serde_json::from_str(&v.get(&reg_account(REG)).unwrap()).unwrap();
        assert_eq!((g.client_id.as_str(), g.subject.as_deref(), g.sid.as_deref()), (CLIENT, Some("sub1"), Some("S1")));
        assert_eq!(a.access_token().await.unwrap(), "A1");
        // Re-sign-in uses the issued client id and no registration hints.
        let si2 = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let q2: HashMap<_, _> = url::Url::parse(&si2.url).unwrap().query_pairs().into_owned().collect();
        assert_eq!(q2["client_id"], CLIENT);
        assert!(!q2.contains_key("agent_name_hint") && !q2.contains_key("ext_agent_host_id") && !q2.contains_key("id_token_hint"));
    }

    async fn run_sign_in(v: &Arc<MemVault>, c: &Arc<AtomicI64>, scope: &'static str, sub: &str) -> (Result<Option<String>, AuthError>, Mock) {
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(v, &m.base, c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        cl["sub"] = sub.into();
        let m = mock(signin_mock(jwt(hdr(), cl), scope, Arc::new(Default::default()))).await;
        let a = auth_for(v, &m.base, c);
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        (a.complete_sign_in(&si, cb.unwrap()).await, m)
    }

    #[tokio::test]
    async fn a_sign_in_without_the_plan_scope_stores_nothing_and_revokes() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let (r, m) = run_sign_in(&v, &c, "openid profile", "sub1").await;
        assert_eq!(r, Err(AuthError::PlanNotEnabled));
        assert!(v.get(&record_account(REG)).is_none());
        assert!(m.bodies("/revoke")[0].contains("token=R1"));
        assert!(AuthError::PlanNotEnabled.to_string().contains("an OAuth success would not establish eligibility"));
    }

    #[tokio::test]
    async fn an_exchange_that_minted_a_refresh_token_but_no_id_token_revokes_it() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        for (body, name) in [
            (serde_json::json!({"access_token": "A1", "refresh_token": "MINTED1", "expires_in": 3600, "earliest_refresh_at": 2000, "scope": SCOPES}).to_string(), "no id_token"),
            (serde_json::json!({"access_token": "A1", "refresh_token": "MINTED2", "id_token": "x.y.z"}).to_string(), "answer not understood"),
        ] {
            let m = mock(move |p, _| if p == "/token" { (200, body.clone()) } else { (200, String::new()) }).await;
            let a = auth_for(&v, &m.base, &c);
            let cb = Callback { code: "C".into(), client_id: Some(CLIENT.into()) };
            assert!(matches!(a.complete_sign_in(&si, cb).await, Err(AuthError::Protocol(_))), "{name}");
            let rv = m.bodies("/revoke");
            assert_eq!(rv.len(), 1, "{name}: the minted token must be revoked");
            assert!(rv[0].contains("token=MINTED"), "{name}: {rv:?}");
            assert!(v.get(&record_account(REG)).is_none(), "{name}");
        }
    }

    // ---- Codex review findings H1-H4, M1-M3 ----

    /// A mock whose /token answers `body` and whose /revoke answers `revoke` (and runs `on_revoke`).
    async fn token_and_revoke(body: String, revoke: u16, on_revoke: impl Fn() + Send + Sync + 'static) -> Mock {
        mock(move |p, _| match p {
            "/token" => (200, body.clone()),
            "/revoke" => {
                on_revoke();
                (revoke, String::new())
            }
            _ => (500, String::new()),
        })
        .await
    }

    fn sign_in_answer(refresh: &str) -> String {
        serde_json::json!({"access_token": "A9", "refresh_token": refresh, "expires_in": 3600, "earliest_refresh_at": 2000, "scope": SCOPES}).to_string()
    }

    #[tokio::test]
    async fn h1_a_failed_sign_in_keeps_the_signed_out_mark_so_the_old_record_stays_dead() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let d = crate::test_support::TestDir::new("chatgpt-h1", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        set_mark(&dir, REG, true).unwrap(); // a sign-out whose local delete failed
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        *v.fail_set.lock().unwrap() = Some(record_account(REG)); // the new record cannot be saved
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        assert!(a.complete_sign_in(&si, cb.unwrap()).await.is_err());
        // "Restart": the old record is still stored but must not come back.
        *v.fail_set.lock().unwrap() = None;
        let again = auth_in(&v, &m.base, &c, dir.clone());
        assert!(!again.is_signed_in());
        assert_eq!(again.access_token().await, Err(AuthError::NotSignedIn));
        assert!(read_marks(&dir).unwrap().ids.contains(&REG.to_string()), "the mark stays on a failed sign-in");
    }

    #[tokio::test]
    async fn h2_a_malformed_refresh_answer_that_minted_a_token_revokes_or_queues_it() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        // 200 with a new refresh token but no earliest_refresh_at / expires_in.
        let body = serde_json::json!({"access_token": "A2", "refresh_token": "NEWTOK"}).to_string();
        let m = token_and_revoke(body.clone(), 200, || {}).await;
        let e = auth_for(&v, &m.base, &c).access_token().await.unwrap_err();
        assert!(matches!(e, AuthError::Protocol(_)), "{e:?}");
        assert!(m.bodies("/revoke")[0].contains("token=NEWTOK"));
        assert!(v.get(&record_account(REG)).unwrap().contains("\"R1\""), "the stored record is untouched");
        // A revoke that fails is surfaced and the token is queued for sign-out.
        let m = token_and_revoke(body, 500, || {}).await;
        let e = auth_for(&v, &m.base, &c).access_token().await.unwrap_err();
        assert!(matches!(&e, AuthError::Unrevoked { .. }) && e.to_string().contains(text::LOGIN_CONNECTIONS), "{e:?}");
        assert_eq!(pending_of(&v), vec!["NEWTOK".to_string(), "R1".to_string()], "the minted and the spent token are both queued");
        // Sign-out then revokes it.
        let m = mock(|_, _| (200, String::new())).await;
        let o = auth_for(&v, &m.base, &c).sign_out().await;
        assert!(m.bodies("/revoke").join(" ").contains("token=NEWTOK") && o.unconfirmed == 0);
    }

    #[tokio::test]
    async fn h3_a_sign_in_does_not_discard_an_unsaved_refresh_replacement() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        *v.fail_set.lock().unwrap() = Some(record_account(REG));
        let m = mock(ok_refresh()).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::NotPersisted)); // R2 now lives only in memory
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let cb = Callback { code: "C".into(), client_id: Some(CLIENT.into()) };
        assert_eq!(a.complete_sign_in(&si, cb).await, Err(AuthError::NotPersisted), "refused while the replacement is unsaved");
        assert_eq!(m.count("/token"), 1, "the exchange was not even attempted");
        // The replacement is still accounted for: sign-out revokes it.
        *v.fail_set.lock().unwrap() = None;
        let o = a.sign_out().await;
        assert!(m.bodies("/revoke").join(" ").contains("token=R2") && o.unconfirmed == 0);
    }

    #[tokio::test]
    async fn h4_an_unreadable_pending_list_is_left_untouched_not_read_as_empty() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        v.put(&pending_account(REG), r#"["P1"]"#);
        let vc = v.clone();
        // The first revoke succeeds; from then on the pending list cannot be read.
        let m = token_and_revoke(tok("A2", "R2", 3600, 4000), 200, move || *vc.fail_get.lock().unwrap() = Some(pending_account(REG))).await;
        assert_eq!(auth_for(&v, &m.base, &c).access_token().await.unwrap(), "A2");
        *v.fail_get.lock().unwrap() = None;
        let left = pending_of(&v);
        assert!(left.contains(&"P1".to_string()), "another unrevoked token must survive: {left:?}");
    }

    #[tokio::test]
    async fn m1_a_sign_in_begun_before_a_sign_out_is_discarded_and_its_token_revoked() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = token_and_revoke(sign_in_answer("MINTED"), 200, || {}).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let _ = a.sign_out().await; // the user signs out while the browser flow is open
        let cb = Callback { code: "C".into(), client_id: Some(CLIENT.into()) };
        let e = a.complete_sign_in(&si, cb).await;
        assert_eq!(e, Err(AuthError::SignedOutDuring));
        assert_eq!(m.count("/token"), 0, "a sign-in begun before the sign-out never exchanges its code");
        assert!(v.get(&record_account(REG)).is_none());
    }

    #[tokio::test]
    async fn m1_sign_out_keeps_requests_stopped_even_if_a_sign_in_finishes_first() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        let m = mock(|_, _| (200, String::new())).await;
        let a = Arc::new(auth_for(&v, &m.base, &c));
        // A sign-in holds the lock; sign-out starts and waits; the sign-in finishes and lifts the stop.
        let held = a.inner.lock().await;
        let h = tokio::spawn({
            let a = a.clone();
            async move { a.sign_out().await }
        });
        while a.signout_gen.load(SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        a.stopped.store(false, SeqCst);
        drop(held);
        let _ = h.await.unwrap();
        assert!(a.stopped.load(SeqCst), "sign-out has the last word");
        assert_eq!(a.access_token().await, Err(AuthError::NotSignedIn));
    }

    #[tokio::test]
    async fn m2_sign_out_does_not_claim_acceptance_for_tokens_it_could_not_read() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        *v.fail_get.lock().unwrap() = Some(record_account(REG));
        let m = mock(|_, _| (200, String::new())).await;
        let o = auth_for(&v, &m.base, &c).sign_out().await;
        assert!(o.unconfirmed >= 1, "{o:?}");
        let msg = o.message();
        assert!(msg.contains("could not confirm") && !msg.contains("OpenAI accepted the sign-out."), "{msg}");
        assert_eq!(m.count("/revoke"), 0, "nothing could be revoked");
    }

    #[tokio::test]
    async fn m3_a_refresh_with_an_explicit_scope_lacking_the_plan_permission_is_refused() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let body = serde_json::json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 3600, "earliest_refresh_at": 4000, "scope": "openid profile"}).to_string();
        let m = token_and_revoke(body.clone(), 200, || {}).await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await, Err(AuthError::PlanRemoved));
        assert!(m.bodies("/revoke")[0].contains("token=R2"), "the minted token is revoked");
        assert!(v.get(&record_account(REG)).unwrap().contains("\"A1\""), "A2 is never stored");
        // The first error said to sign in again; the sign-in is now ended durably (marker), so later calls say not signed in.
        assert_eq!(a.access_token().await, Err(AuthError::NotSignedIn), "no further attempt, no fallback");
        assert_eq!(m.count("/token"), 1);
        // A failed revoke is surfaced with the Disconnect path.
        let m = token_and_revoke(body, 500, || {}).await;
        let e = auth_for(&v, &m.base, &c).access_token().await.unwrap_err();
        assert!(matches!(&e, AuthError::Unrevoked { cause, .. } if **cause == AuthError::PlanRemoved) && e.to_string().contains(text::LOGIN_CONNECTIONS), "{e:?}");
    }

    #[tokio::test]
    async fn m3_an_absent_scope_keeps_the_stored_one() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let body = serde_json::json!({"access_token": "A2", "refresh_token": "R2", "expires_in": 3600, "earliest_refresh_at": 4000}).to_string();
        let m = token_and_revoke(body, 200, || {}).await;
        assert_eq!(auth_for(&v, &m.base, &c).access_token().await.unwrap(), "A2");
        let stored = v.get(&record_account(REG)).unwrap();
        assert!(stored.contains("\"R2\"") && !stored.contains("openid"), "refreshed, and no scope is stored: {stored}");
    }

    // ---- Codex review round 2 (R1-R6) ----

    #[tokio::test]
    async fn r1_a_token_that_can_be_neither_revoked_nor_listed_is_held_and_revoked_at_sign_out() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        *v.fail_set.lock().unwrap() = Some(pending_account(REG)); // the pending list cannot be written
        let body = serde_json::json!({"access_token": "A2", "refresh_token": "NEWTOK"}).to_string(); // malformed 200
        let m = token_and_revoke(body, 500, || {}).await;
        let a = auth_for(&v, &m.base, &c);
        let e = a.access_token().await.unwrap_err();
        assert!(matches!(e, AuthError::Unrevoked { .. }), "{e:?}");
        assert!(pending_of(&v).is_empty(), "it is in no stored list");
        assert!(a.inner.lock().await.orphans.contains(&"NEWTOK".to_string()), "held in memory instead");
        // The unusable rotation also ends the sign-in (S5/T1); and an unsettled orphan blocks anything new:
        assert_eq!(a.access_token().await, Err(AuthError::NotSignedIn));
        let m4 = mock(|p, _| if p == "/token" { (200, tok("A2", "R2", 3600, 4000)) } else { (500, String::new()) }).await;
        let a3 = auth_for(&v, &m4.base, &c);
        a3.inner.lock().await.orphans.push("NEWTOK".into());
        assert!(matches!(a3.access_token().await, Err(AuthError::Storage(_))));
        assert_eq!(m4.count("/token"), 0, "nothing new starts while a token is unsettled");
        // Sign-out still revokes it.
        let m2 = mock(|_, _| (200, String::new())).await;
        let a2 = auth_for(&v, &m2.base, &c);
        a2.inner.lock().await.orphans.push("NEWTOK".into());
        let o = a2.sign_out().await;
        assert!(m2.bodies("/revoke").join(" ").contains("token=NEWTOK") && o.unconfirmed == 0, "{o:?}");
    }

    #[tokio::test]
    async fn r2_a_sign_in_that_cannot_read_the_existing_record_does_not_overwrite_it() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_for(&v, &m.base, &c);
        *v.fail_get.lock().unwrap() = Some(record_account(REG)); // a transient read refusal
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        let e = a.complete_sign_in(&si, cb.unwrap()).await;
        assert!(e.is_err(), "{e:?}");
        assert!(m.bodies("/revoke")[0].contains("token=R1"), "the token this attempt minted is revoked");
        *v.fail_get.lock().unwrap() = None;
        assert!(v.get(&record_account(REG)).unwrap().contains("\"OLD\""), "the old record is not overwritten");
    }

    #[tokio::test]
    async fn r3_if_neither_the_marker_nor_the_delete_works_a_tombstone_keeps_a_restart_signed_out() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 5000, 3000);
        let m = mock(|_, _| (200, String::new())).await;
        let bad_dir = PathBuf::from("/nonexistent-patchbay-dir/x"); // the marker cannot be written
        v.fail_delete.store(true, SeqCst);
        let o = auth_in(&v, &m.base, &c, bad_dir.clone()).sign_out().await;
        assert!(o.local_failure.is_some());
        // "Restart": a new Auth over the same keyring and folder.
        let again = auth_in(&v, &m.base, &c, bad_dir);
        assert!(!again.is_signed_in());
        assert_eq!(again.access_token().await, Err(AuthError::NotSignedIn));
        assert_eq!(m.count("/token"), 0);
    }

    #[tokio::test]
    async fn r4_a_refresh_that_finishes_after_sign_out_started_does_not_hand_out_its_token() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let m = mock(ok_refresh()).await;
        let a = Arc::new(auth_for(&v, &m.base, &c));
        let h1 = tokio::spawn({
            let a = a.clone();
            async move { a.access_token().await }
        });
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        let h2 = tokio::spawn({
            let a = a.clone();
            async move { a.sign_out().await }
        });
        assert_eq!(h1.await.unwrap(), Err(AuthError::NotSignedIn));
        let _ = h2.await.unwrap();
        assert!(m.bodies("/revoke").join(" ").contains("token=R2"), "the renewed token is revoked by the sign-out");
        assert!(v.get(&record_account(REG)).is_none());
    }

    #[tokio::test]
    async fn r5_a_failed_revoke_at_the_cap_is_told_even_when_the_refresh_goes_ahead() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        v.put(&pending_account(REG), r#"["P1","P2","P3","P4"]"#);
        // Only P1's revoke fails; the others free slots and the refresh proceeds.
        let m = mock(|p, b| match p {
            "/token" => (200, tok("A2", "R2", 3600, 4000)),
            "/revoke" if b.contains("token=P1") => (500, String::new()),
            _ => (200, String::new()),
        })
        .await;
        let a = auth_for(&v, &m.base, &c);
        assert_eq!(a.access_token().await.unwrap(), "A2");
        let n = a.take_notices().await;
        assert!(n.iter().any(|x| x.contains("could not confirm") && x.contains(text::LOGIN_CONNECTIONS)), "{n:?}");
        assert!(pending_of(&v).contains(&"P1".to_string()));
    }

    #[tokio::test]
    async fn r6_a_sign_out_with_no_token_does_not_claim_openai_accepted_anything() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (200, String::new())).await;
        let o = auth_for(&v, &m.base, &c).sign_out().await;
        assert_eq!((o.accepted, o.unconfirmed), (0, 0));
        let msg = o.message();
        assert!(!msg.contains("OpenAI accepted the sign-out") && msg.contains("nothing was sent to OpenAI") && msg.contains(text::LOGIN_CONNECTIONS), "{msg}");
        assert_eq!(m.count("/revoke"), 0);
    }

    // ---- Codex review round 3 (S-findings) ----

    #[tokio::test]
    async fn s1_a_sign_in_whose_record_write_cannot_be_read_back_does_not_leave_a_usable_record() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let d = crate::test_support::TestDir::new("chatgpt-s1", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        // load() reads the record twice (tombstone check + read); the read-back after the write is the third.
        *v.fail_get_after.lock().unwrap() = Some((record_account(REG), 2));
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        assert!(a.complete_sign_in(&si, cb.unwrap()).await.is_err());
        *v.fail_get_after.lock().unwrap() = None;
        // Whatever the keyring now holds, the revoked new tokens are not served.
        let again = auth_in(&v, &m.base, &c, dir);
        assert_ne!(again.access_token().await, Ok("A1".to_string()));
        assert!(again.access_token().await.is_err());
    }

    #[tokio::test]
    async fn s2_a_second_first_sign_in_never_overwrites_the_registration() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si1 = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let si2 = a.begin_sign_in("urn:uuid:x").await.unwrap(); // both flows begun before any registration exists
        let mut cl = claims(1000);
        cl["nonce"] = si1.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_for(&v, &m.base, &c);
        let (cb1, _) = tokio::join!(si1.wait(), browse(&si1, format!("code=C&state={}&client_id={CLIENT}", si1.state)));
        a.complete_sign_in(&si1, cb1.unwrap()).await.unwrap();
        let (cb2, _) = tokio::join!(si2.wait(), browse(&si2, format!("code=C2&state={}&client_id=oaiapp_other", si2.state)));
        let e = a.complete_sign_in(&si2, cb2.unwrap()).await;
        assert!(matches!(e, Err(AuthError::Protocol(_))), "{e:?}");
        assert_eq!(m.count("/token"), 1, "the second code is never exchanged");
        let g: Registration = serde_json::from_str(&v.get(&reg_account(REG)).unwrap()).unwrap();
        assert_eq!((g.client_id.as_str(), g.subject.as_deref()), (CLIENT, Some("sub1")));
    }

    #[tokio::test]
    async fn s3_a_persistence_retry_that_finishes_after_sign_out_started_hands_out_nothing() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        *v.fail_set.lock().unwrap() = Some(record_account(REG));
        let m = mock(ok_refresh()).await;
        let a = Arc::new(auth_for(&v, &m.base, &c));
        assert_eq!(a.access_token().await, Err(AuthError::NotPersisted));
        *v.fail_set.lock().unwrap() = None; // the retry will now save, then revoke R1 over the network
        let h1 = tokio::spawn({
            let a = a.clone();
            async move { a.access_token().await }
        });
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        let h2 = tokio::spawn({
            let a = a.clone();
            async move { a.sign_out().await }
        });
        assert_eq!(h1.await.unwrap(), Err(AuthError::NotSignedIn));
        let _ = h2.await.unwrap();
    }

    #[tokio::test]
    async fn s4_a_finishing_sign_in_does_not_lift_a_stop_a_sign_out_just_set() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let a = auth_for(&v, "http://127.0.0.1:1", &c);
        let began = a.signout_gen.load(SeqCst);
        a.signout_gen.fetch_add(1, SeqCst); // a sign-out starts after the sign-in's last generation check
        a.stopped.store(true, SeqCst);
        a.lift_stop(began);
        assert!(a.stopped.load(SeqCst));
        let b = auth_for(&v, "http://127.0.0.1:1", &c);
        b.stopped.store(true, SeqCst);
        b.lift_stop(b.signout_gen.load(SeqCst));
        assert!(!b.stopped.load(SeqCst), "with no sign-out in between, the stop is lifted");
    }

    #[tokio::test]
    async fn s5_after_an_unusable_rotation_the_spent_token_is_not_reused() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let body = serde_json::json!({"access_token": "A2", "refresh_token": "NEWTOK"}).to_string();
        let m = token_and_revoke(body, 200, || {}).await;
        let a = auth_for(&v, &m.base, &c);
        assert!(matches!(a.access_token().await, Err(AuthError::Protocol(_))));
        assert_eq!(a.access_token().await, Err(AuthError::NotSignedIn));
        assert_eq!(m.count("/token"), 1, "R1 is not sent again");
        let rv = m.bodies("/revoke").join(" ");
        assert!(rv.contains("token=NEWTOK") && rv.contains("token=R1"), "the minted and the spent token are both revoked: {rv}");
    }

    #[tokio::test]
    async fn t1_an_unusable_rotation_ends_the_sign_in_durably_across_a_restart() {
        for body in [
            serde_json::json!({"access_token": "A2", "refresh_token": "NEWTOK"}).to_string(), // malformed
            serde_json::json!({"access_token": "A2", "refresh_token": "NEWTOK", "expires_in": 3600, "earliest_refresh_at": 4000, "scope": "openid"}).to_string(), // plan removed
        ] {
            let (v, c) = (Arc::new(MemVault::default()), clock(1000));
            seed(&v, "R1", 1030, 900);
            let d = crate::test_support::TestDir::new("chatgpt-t1", "a");
            let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
            let m = token_and_revoke(body, 500, || {}).await; // even with every revoke failing
            assert!(auth_in(&v, &m.base, &c, dir.clone()).access_token().await.is_err());
            // "Restart": a new Auth. The old record must not be refreshed again.
            let again = auth_in(&v, &m.base, &c, dir.clone());
            assert!(!again.is_signed_in());
            assert_eq!(again.access_token().await, Err(AuthError::NotSignedIn));
            assert_eq!(m.count("/token"), 1, "the spent token is never sent again, even after a restart");
        }
    }

    #[tokio::test]
    async fn u1_if_the_marker_cannot_be_written_an_ended_sign_in_is_deleted_or_tombstoned() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let body = serde_json::json!({"access_token": "A2", "refresh_token": "NEWTOK", "expires_in": 3600, "earliest_refresh_at": 4000, "scope": "openid"}).to_string();
        let m = token_and_revoke(body, 200, || {}).await;
        let bad_dir = PathBuf::from("/nonexistent-patchbay-dir/x"); // the marker cannot be written
        assert!(auth_in(&v, &m.base, &c, bad_dir.clone()).access_token().await.is_err());
        let again = auth_in(&v, &m.base, &c, bad_dir);
        assert!(!again.is_signed_in(), "the old record is gone or tombstoned");
        assert_eq!(again.access_token().await, Err(AuthError::NotSignedIn));
        assert_eq!(m.count("/token"), 1);
    }

    #[tokio::test]
    async fn v1_a_refused_store_write_that_may_have_landed_does_not_leave_a_usable_record() {
        // `fail_set` on the record account models a refused set; the store may have committed it anyway.
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let d = crate::test_support::TestDir::new("chatgpt-v1", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_in(&v, &m.base, &c, dir.clone());
        *v.fail_set.lock().unwrap() = Some(record_account(REG));
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        assert!(a.complete_sign_in(&si, cb.unwrap()).await.is_err());
        let again = auth_in(&v, &m.base, &c, dir);
        assert!(!again.is_signed_in(), "a refused write is treated as possibly landed: fail closed");
    }

    #[tokio::test]
    async fn v2_if_the_mark_cannot_be_lifted_after_a_save_the_record_is_retired_not_served() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (500, String::new())).await;
        let bad_dir = PathBuf::from("/nonexistent-patchbay-dir/x"); // the mark cannot be written, lifted or read as set
        let a = auth_in(&v, &m.base, &c, bad_dir.clone());
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_in(&v, &m.base, &c, bad_dir.clone());
        v.fail_delete.store(true, SeqCst); // and the plain delete fails too
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        assert!(a.complete_sign_in(&si, cb.unwrap()).await.is_err());
        let again = auth_in(&v, &m.base, &c, bad_dir);
        assert!(again.access_token().await.is_err(), "the saved-then-revoked record is not served");
    }

    #[tokio::test]
    async fn v3_a_failed_replacement_sign_in_takes_the_old_token_out_of_the_queue_again() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let mut a = auth_for(&v, &m.base, &c);
        a.limit = Some(30); // the new record is over the gate: a failure before the store changed
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        assert!(a.complete_sign_in(&si, cb.unwrap()).await.is_err());
        assert!(pending_of(&v).is_empty(), "OLD is still the current token and must not stay queued for revocation");
    }

    #[tokio::test]
    async fn v4_the_cap_cleanup_never_revokes_the_token_in_use() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        v.put(&pending_account(REG), r#"["P1","P2","P3","R1"]"#); // the current token is (wrongly) queued, at the cap
        let m = mock(|p, b| match p {
            "/token" => (200, tok("A2", "R2", 3600, 4000)),
            "/revoke" if b.contains("token=R1") => (200, String::new()),
            _ => (200, String::new()),
        })
        .await;
        let _ = auth_for(&v, &m.base, &c).access_token().await;
        let first_revoke_of_r1 = m.log.lock().unwrap().iter().position(|(p, b)| p == "/revoke" && b.contains("token=R1"));
        let token_call = m.log.lock().unwrap().iter().position(|(p, _)| p == "/token");
        assert!(token_call.is_some_and(|t| first_revoke_of_r1.is_none_or(|r| r > t)), "R1 is only revoked after it has been used to refresh");
    }

    #[tokio::test]
    async fn v5_a_rejected_refresh_ends_the_sign_in_across_a_restart() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        let d = crate::test_support::TestDir::new("chatgpt-v5", "a");
        let dir: PathBuf = { let p: &Path = d.as_ref(); p.to_path_buf() };
        let m = mock(|_, _| (400, r#"{"error":"invalid_grant"}"#.into())).await;
        assert_eq!(auth_in(&v, &m.base, &c, dir.clone()).access_token().await, Err(AuthError::SignInAgain));
        let again = auth_in(&v, &m.base, &c, dir);
        assert!(!again.is_signed_in());
        assert_eq!(again.access_token().await, Err(AuthError::NotSignedIn));
        assert_eq!(m.count("/token"), 1, "the rejected token is not retried after a restart");
    }

    #[tokio::test]
    async fn u2_a_replacement_rejected_by_the_size_gate_keeps_the_existing_record() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let mut a = auth_for(&v, &m.base, &c);
        a.limit = Some(30); // the new record is over this; the pending list ["OLD"] is not
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        let e = a.complete_sign_in(&si, cb.unwrap()).await;
        assert!(matches!(&e, Err(AuthError::TooLarge { .. })), "{e:?}");
        assert!(v.get(&record_account(REG)).unwrap().contains("\"OLD\""), "the existing sign-in is not lost to a size rejection");
        assert!(a.is_signed_in(), "and it is not marked signed out either");
    }

    #[tokio::test]
    async fn t2_a_sign_in_that_fails_before_the_record_write_keeps_the_existing_record() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let m = mock(signin_mock(jwt(hdr(), cl), SCOPES, Arc::new(Default::default()))).await;
        let a = auth_for(&v, &m.base, &c);
        *v.fail_set.lock().unwrap() = Some(pending_account(REG)); // listing the old token fails: the record is not written
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        assert!(a.complete_sign_in(&si, cb.unwrap()).await.is_err());
        assert!(v.get(&record_account(REG)).unwrap().contains("\"OLD\""), "the existing refresh token is not discarded");
    }

    #[tokio::test]
    async fn s6_a_failed_orphan_revoke_is_told_even_when_the_token_is_then_listed() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "R1", 1030, 900);
        // Only the orphan's revoke fails, so any notice comes from it.
        let m = mock(|p, b| match p {
            "/token" => (200, tok("A2", "R2", 3600, 4000)),
            "/revoke" if b.contains("token=O1") => (500, String::new()),
            _ => (200, String::new()),
        })
        .await;
        let a = auth_for(&v, &m.base, &c);
        a.inner.lock().await.orphans.push("O1".into());
        assert!(a.access_token().await.is_ok());
        let n = a.take_notices().await;
        assert!(n.iter().any(|x| x.contains("could not confirm") && x.contains(text::LOGIN_CONNECTIONS)), "{n:?}");
        assert!(pending_of(&v).contains(&"O1".to_string()), "now listed for sign-out");
    }

    #[tokio::test]
    async fn a_failed_revoke_after_a_refused_sign_in_is_told_to_the_user() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let body = serde_json::json!({"access_token": "A1", "refresh_token": "MINTED", "expires_in": 3600, "earliest_refresh_at": 2000, "scope": SCOPES}).to_string();
        let m = mock(move |p, _| if p == "/token" { (200, body.clone()) } else { (500, String::new()) }).await;
        let a = auth_for(&v, &m.base, &c);
        let cb = Callback { code: "C".into(), client_id: Some(CLIENT.into()) };
        let e = a.complete_sign_in(&si, cb).await.unwrap_err();
        assert!(matches!(&e, AuthError::Unrevoked { cause, .. } if matches!(**cause, AuthError::Protocol(_))), "{e:?}");
        let t = e.to_string();
        assert!(t.contains("could not confirm that OpenAI revoked") && t.contains(text::LOGIN_CONNECTIONS) && t.contains("OpenAI answered 500"), "{t}");
        assert!(!t.contains("MINTED"));
        assert_eq!(m.count("/revoke"), 3, "tried with backoff");
    }

    #[tokio::test]
    async fn a_different_account_is_refused_and_its_token_revoked() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        seed(&v, "OLD", 5000, 3000);
        v.m.lock().unwrap().remove(&record_account(REG));
        let (r, m) = run_sign_in(&v, &c, SCOPES, "someone-else").await;
        assert_eq!(r, Err(AuthError::AccountMismatch));
        assert!(v.get(&record_account(REG)).is_none());
        assert!(m.bodies("/revoke")[0].contains("token=R1"));
    }

    #[test]
    fn a_sign_in_error_gives_no_model_advice() {
        let e = protocol(&Resp { status: 404, body: r#"{"error":"invalid_grant"}"#.into() });
        assert_eq!(e, AuthError::Protocol("HTTP 404: error response (code invalid_grant)".into()));
    }

    #[tokio::test]
    async fn an_unknown_key_refetches_the_keys_once_then_refuses() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let m = mock(|_, _| (500, String::new())).await;
        let a = auth_for(&v, &m.base, &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let mut cl = claims(1000);
        cl["nonce"] = si.nonce.clone().into();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = jwt(serde_json::json!({"alg": "RS256", "kid": "rotated"}), cl);
        let m = mock(signin_mock(t, SCOPES, calls.clone())).await;
        let a = auth_for(&v, &m.base, &c);
        let (cb, _) = tokio::join!(si.wait(), browse(&si, format!("code=C&state={}&client_id={CLIENT}", si.state)));
        let r = a.complete_sign_in(&si, cb.unwrap()).await;
        assert!(matches!(r, Err(AuthError::Protocol(_))));
        assert_eq!(calls.load(SeqCst), 2, "one refetch, no more");
        assert!(v.get(&record_account(REG)).is_none());
    }

    #[tokio::test]
    async fn a_declined_sign_in_is_reported() {
        let (v, c) = (Arc::new(MemVault::default()), clock(1000));
        let a = auth_for(&v, "http://127.0.0.1:1", &c);
        let si = a.begin_sign_in("urn:uuid:x").await.unwrap();
        let (r, _) = tokio::join!(si.wait(), browse(&si, format!("error=access_denied&state={}", si.state)));
        assert!(matches!(r, Err(AuthError::Declined)));
    }
}
