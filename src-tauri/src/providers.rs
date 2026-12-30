//! Provider configuration: secrets, model discovery, mapping to `patchbay_llm`'s `Config`.

use anyhow::{Context, Result, anyhow, bail};
use patchbay_llm::{AuthScheme, SystemBlock, WireFormat};
use serde::{Deserialize, Serialize};

use crate::db::{AuthMode, Db, Model, Provider, ProviderKind};

use crate::secret_vault::{Deleted, Os, Store, VAULT};

/// macOS keeps all of Patchbay's secrets in one keychain item (one prompt per update, see
/// `secret_vault`); other systems keep one item per account. Tests run the combined path against
/// an in-memory keychain on every system.
const USE_VAULT: bool = cfg!(any(target_os = "macos", test));

/// This process's keychain: the combined item of its scope (`secret_vault::VAULT`, scoped like any
/// other account so another data folder gets its own).
fn store() -> &'static Store<Os> {
    static STORE: std::sync::OnceLock<Store<Os>> = std::sync::OnceLock::new();
    STORE.get_or_init(|| Store::new(Os, USE_VAULT, scoped(VAULT)))
}

/// Set once per process from the data folder (`open_locked_state`): None for the app's default
/// folder, which keeps the unscoped names existing installs use; otherwise a tag so another
/// instance (`patchbayd --data-dir`, a scratch build) cannot read or overwrite this computer's
/// provider, MCP and web-search secrets. The app and daemon open exactly one folder.
static KEYRING_SCOPE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// What `set_keyring_scope` was given: None until some state has been opened in this process.
#[cfg(test)]
pub fn keyring_scope_for_tests() -> Option<Option<String>> {
    KEYRING_SCOPE.get().cloned()
}

/// Record this process's scope. A second call with a DIFFERENT scope is an error, never a silent
/// keep-the-first: two data folders in one process would share one set of keychain names. Tests open
/// many folders in one process, so under `cfg(test)` the first scope silently wins instead.
pub fn set_keyring_scope(scope: Option<String>) -> Result<()> {
    let r = set_scope_in(&KEYRING_SCOPE, scope);
    if cfg!(test) { Ok(()) } else { r }
}

fn set_scope_in(cell: &std::sync::OnceLock<Option<String>>, scope: Option<String>) -> Result<()> {
    let first = cell.get_or_init(|| scope.clone());
    if *first == scope {
        Ok(())
    } else {
        bail!("this process already scopes its keychain names as {first:?}; refusing {scope:?}: one data folder per process")
    }
}

const COPIED_SETTING: &str = "keyring.unscoped_copied";

/// Every keyring account this instance's database refers to: each provider's key and extras, each
/// MCP secret, and the web-search key. The only accounts a migration may look at. An error reading
/// the database is an error, not an empty list: it must not read as "nothing to copy". `strict`
/// also makes an unreadable MCP configuration an error.
fn referenced_accounts(db: &Db, strict: bool) -> Result<Vec<String>> {
    let mut out = Vec::new();
    // `set_web_search_key` always writes the inline setting (blank when the key is in the keychain),
    // so its presence is this database saying it has a web-search key.
    if db.get_setting(WEB_SEARCH_INLINE)?.is_some() {
        out.push(WEB_SEARCH_ACCOUNT.to_owned());
    }
    for (p, _) in db.list_providers()? {
        out.push(extras_account(&p.id));
        out.push(p.id);
    }
    for s in db.list_mcp_servers()? {
        let cfg = match serde_json::from_value::<crate::code::mcp::McpConfig>(s.config) {
            Ok(c) => c,
            // The migration must know every secret it is leaving behind; a copy may skip one.
            Err(_) if strict => bail!("the configuration of MCP server {} does not parse, so its secrets cannot be listed", s.id),
            Err(_) => continue,
        };
        for (section, list) in [("env", &cfg.env), ("header", &cfg.headers)] {
            out.extend(list.iter().filter(|kv| kv.secret).map(|kv| crate::code::mcp::secret_account(&s.id, section, &kv.name)));
        }
    }
    Ok(out)
}

/// One-time COPY of the unscoped keychain entries a non-default data folder stored before keychain
/// accounts were scoped (`patchbayd --data-dir` next to the app). For each account this database
/// refers to that has no scoped entry yet, the unscoped one is copied to the scoped name. Never
/// deletes the original (the default app may own it, and synced provider ids can share it), never
/// reads an account the database does not refer to, never writes an unscoped name. Runs once per
/// instance: recorded in its settings only when nothing failed, so a keychain or database error
/// (as opposed to a missing entry) is retried at the next start and never overwrites a scoped
/// entry it could not read. `get` and `set` take raw account names. Returns how many were copied.
fn copy_unscoped_with(
    db: &Db,
    scope: Option<&str>,
    get: &dyn Fn(&str) -> Result<Option<String>, String>,
    set: &dyn Fn(&str, &str) -> bool,
) -> usize {
    let Some(scope) = scope else { return 0 };
    if matches!(db.get_setting(COPIED_SETTING), Ok(Some(_))) {
        return 0;
    }
    let accounts = match referenced_accounts(db, false) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("keychain copy skipped, could not read the database: {e:#}");
            return 0;
        }
    };
    let (mut copied, mut failed) = (0, false);
    for account in accounts {
        let scoped = scoped_with(Some(scope), &account);
        match get(&scoped) {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("keychain copy: could not read {scoped}: {e}");
                failed = true;
                continue;
            }
        }
        match get(&account) {
            Ok(Some(value)) if set(&scoped, &value) => copied += 1,
            Ok(Some(_)) => failed = true,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("keychain copy: could not read {account}: {e}");
                failed = true;
            }
        }
    }
    if !failed {
        let _ = db.set_setting(COPIED_SETTING, "1");
    }
    copied
}

/// `copy_unscoped_with` against the OS keychain, for this process's scope. Called once at startup
/// (not in tests, which open states against the real keychain).
#[cfg_attr(test, allow(dead_code))]
pub fn copy_unscoped_keys(db: &Db) {
    let scope = KEYRING_SCOPE.get().and_then(|s| s.as_deref());
    let suffix = scope.map(|s| format!("#{s}"));
    // A scoped name is this folder's own; an unscoped one is the default app's, in its combined
    // item or its old per-account item.
    let raw_get = |a: &str| match &suffix {
        Some(sfx) if a.ends_with(sfx.as_str()) => store().try_get(a),
        _ => store().get_foreign(VAULT, a),
    };
    let raw_set = |a: &str, v: &str| store().set(a, v);
    let n = copy_unscoped_with(db, scope, &raw_get, &raw_set);
    if n > 0 {
        tracing::info!("copied {n} keychain entries from the unscoped names to this data folder's; the originals stay");
    }
}

const VAULT_MIGRATED: &str = "keyring.vault_migrated";

/// The marker names the combined item it moved this folder's secrets into, so a database copied
/// or restored into another data folder (another scope, other old items) is migrated again.
fn vault_migrated(db: &Db, vault_account: &str) -> bool {
    matches!(db.get_setting(VAULT_MIGRATED), Ok(Some(done)) if done == vault_account)
}

/// Every account Patchbay's old per-account keychain items can have, under this process's scope:
/// what the database refers to, plus the mesh passphrase and data key (`OsKeyStore` scopes those).
fn old_item_accounts(db: &Db, scope: Option<&str>) -> Result<Vec<String>> {
    let mut out: Vec<String> = referenced_accounts(db, true)?.iter().map(|a| scoped_with(scope, a)).collect();
    for a in ["mesh:passphrase", "mesh:data_key"] {
        out.push(match scope {
            Some(s) => format!("{a}#{s}"),
            None => a.to_owned(),
        });
    }
    Ok(out)
}

/// Move this folder's old per-account keychain items into the combined item (copy, read back,
/// then delete). Runs at every start until it has fully succeeded once, which is recorded in the
/// database; until then the old items are still read. Never run in tests (they have their own).
#[cfg_attr(test, allow(dead_code))]
pub fn migrate_to_vault(db: &Db) {
    if !USE_VAULT {
        return;
    }
    if vault_migrated(db, &scoped(VAULT)) {
        store().stop_legacy_fallback();
        return;
    }
    let accounts = match old_item_accounts(db, KEYRING_SCOPE.get().and_then(|s| s.as_deref())) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("keychain migration skipped, could not read the database: {e:#}");
            return;
        }
    };
    if store().migrate(&accounts) {
        let _ = db.set_setting(VAULT_MIGRATED, &scoped(VAULT));
        tracing::info!("Patchbay's secrets now live in one keychain item");
    }
}

/// The keyring account for `account` under this process's scope. `mesh:` accounts arrive already
/// scoped by `OsKeyStore`, so they pass through (scoping twice would orphan existing daemons' keys).
pub(crate) fn scoped(account: &str) -> String {
    scoped_with(KEYRING_SCOPE.get().and_then(|s| s.as_deref()), account)
}

fn scoped_with(scope: Option<&str>, account: &str) -> String {
    match scope {
        Some(s) if !account.starts_with("mesh:") => format!("{account}#{s}"),
        _ => account.to_owned(),
    }
}
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";

/// Store a provider API key in the OS keyring. Falls back to the DB when no keyring service is
/// available (e.g. headless Linux without a Secret Service daemon).
pub fn store_key(db: &Db, provider: &Provider, key: &str) -> Result<()> {
    if keyring_set(&provider.id, key) {
        db.clear_inline_key(&provider.id)?;
        db.upsert_provider(provider, None)?;
    } else {
        tracing::warn!(provider = %provider.id, "keyring unavailable; storing key in database");
        db.upsert_provider(provider, Some(key))?;
    }
    // Only once the key is really stored: a key typed here after a mesh removal may replace the removal
    // marker (see mesh::secrets::write_marker); a failed write must leave the marker's guard in place.
    crate::mesh::secrets::note_local_write(db, &provider.id).map_err(|e| {
        anyhow!("The key was saved, but could not be marked as newer than a removal made on another computer ({e:#}); it may be removed again. Save it again to retry.")
    })?;
    Ok(())
}

/// Remove a provider's API key from the keychain; check the outcome before telling the user it is gone.
pub fn delete_key(provider_id: &str) -> Deleted {
    keyring_delete(provider_id)
}

pub fn load_key(provider_id: &str, inline: Option<&str>) -> Option<String> {
    if let Some(k) = inline.filter(|k| !k.is_empty()) {
        return Some(k.to_owned());
    }
    keyring_get(provider_id)
}

/// Store a secret under `account`; false when no keyring is available.
pub fn keyring_set(account: &str, value: &str) -> bool {
    store().set(&scoped(account), value)
}

pub fn keyring_get(account: &str) -> Option<String> {
    store().get(&scoped(account))
}

/// Like `keyring_get`, but a read the keychain refused is an error, not a missing secret.
pub fn keyring_try_get(account: &str) -> Result<Option<String>, String> {
    store().try_get(&scoped(account))
}

pub fn keyring_delete(account: &str) -> Deleted {
    store().delete(&scoped(account))
}

const WEB_SEARCH_ACCOUNT: &str = "web-search.brave";
const WEB_SEARCH_INLINE: &str = "web_search.inline_key";

/// The Brave Search API key and where it came from: the `BRAVE_API_KEY` environment variable,
/// else the keychain, else the database (when no keychain is available).
pub fn web_search_key(db: &Db) -> Option<(String, &'static str)> {
    let env = std::env::var("BRAVE_API_KEY").ok().map(|k| k.trim().to_owned()).filter(|k| !k.is_empty());
    if let Some(k) = env {
        return Some((k, "env"));
    }
    if let Some(k) = keyring_get(WEB_SEARCH_ACCOUNT) {
        return Some((k, "keychain"));
    }
    db.get_setting(WEB_SEARCH_INLINE).ok().flatten().filter(|k| !k.is_empty()).map(|k| (k, "database"))
}

pub fn set_web_search_key(db: &Db, key: &str) -> Result<()> {
    let key = key.trim();
    if key.is_empty() {
        return Err(anyhow!("the key is empty"));
    }
    if keyring_set(WEB_SEARCH_ACCOUNT, key) {
        db.set_setting(WEB_SEARCH_INLINE, "")?;
    } else {
        tracing::warn!("keyring unavailable; storing the web search key in the database");
        db.set_setting(WEB_SEARCH_INLINE, key)?;
    }
    Ok(())
}

pub fn clear_web_search_key(db: &Db) -> Result<()> {
    keyring_delete(WEB_SEARCH_ACCOUNT).into_result()?;
    db.set_setting(WEB_SEARCH_INLINE, "")?;
    Ok(())
}

pub fn list_with_key_flag(db: &Db) -> Result<Vec<Provider>> {
    Ok(db
        .list_providers()?
        .into_iter()
        .map(|(mut p, inline)| {
            p.has_key = load_key(&p.id, inline.as_deref()).is_some();
            p
        })
        .collect())
}

pub fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

/// Whether `base_url` is OpenCode Go. OpenCode Go requires a stable per-conversation
/// `x-opencode-session`; OpenCode Models (the plain `/inference/openai/v1` endpoint) does not.
/// Match the parsed URL, not the provider name or preset, and do not match `/inference/gopher`.
fn is_opencode_go_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else { return false };
    url.scheme() == "https"
        && url.host_str() == Some("opencode.ai")
        && (url.path() == "/inference/go" || url.path().starts_with("/inference/go/"))
}

// Shared with configuration Debug: keep one URL redactor for all diagnostics.
pub use patchbay_llm::url_for_errors;

pub fn wire_format(kind: &ProviderKind) -> WireFormat {
    match kind {
        ProviderKind::OpenaiChat => WireFormat::ChatCompletions,
        ProviderKind::OpenaiResponses => WireFormat::Responses,
        ProviderKind::Anthropic => WireFormat::Anthropic,
        ProviderKind::Gemini => WireFormat::Gemini,
    }
}

/// Whether the provider's own web search can be offered to this model: only the vendors' own
/// endpoints have one, not other servers that speak the same wire format.
pub fn native_web_search(r: &Resolved) -> bool {
    // No hosted tools on the ChatGPT plan route in v1.
    if r.auth == Auth::ChatgptLogin {
        return false;
    }
    let url = r.provider.base_url.to_ascii_lowercase();
    match r.provider.kind {
        ProviderKind::Anthropic => r.auth == Auth::ClaudeLogin || url.contains("api.anthropic.com"),
        ProviderKind::OpenaiResponses => url.contains("api.openai.com"),
        ProviderKind::Gemini => url.contains("generativelanguage.googleapis.com"),
        ProviderKind::OpenaiChat => false,
    }
}

/// How a resolved provider authenticates for sampling / discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Key,
    ClaudeLogin,
    GrokLogin,
    AntigravityLogin,
    /// An Anthropic profile's Console OAuth token (`anthropic_profile`), scoped to the profile's workspace.
    AnthropicProfile,
    /// Patchbay's own Sign in with ChatGPT. Never yields a key here: only `chatgpt_fence::chatgpt_bearer` reaches
    /// the token, per request, for a fenced session's own turn.
    ChatgptLogin,
}

impl Auth {
    pub fn of(mode: &AuthMode) -> Self {
        match mode {
            AuthMode::ClaudeLogin => Auth::ClaudeLogin,
            AuthMode::GrokLogin => Auth::GrokLogin,
            AuthMode::AntigravityLogin => Auth::AntigravityLogin,
            AuthMode::AnthropicProfile => Auth::AnthropicProfile,
            AuthMode::ChatgptLogin => Auth::ChatgptLogin,
            AuthMode::ApiKey => Auth::Key,
        }
    }
}

/// A sign-in's token goes only to the provider's own host: https, the default port, no user info, query or
/// fragment. Called before the token is read and again where it is attached, never trusting what was checked at save
/// (a provider's base URL also arrives by mesh sync). The error never repeats the URL, which can hold a secret.
pub fn check_sign_in_host(auth: Auth, base_url: &str) -> Result<()> {
    let base_url = normalize_base_url(base_url);
    let (sign_in, host) = match auth {
        Auth::ClaudeLogin => ("A Claude sign-in", "api.anthropic.com"),
        Auth::AnthropicProfile => ("An Anthropic profile sign-in", "api.anthropic.com"),
        Auth::GrokLogin => ("A Grok sign-in", "cli-chat-proxy.grok.com"),
        Auth::AntigravityLogin => return patchbay_llm::require_google_https(&base_url).map_err(|e| anyhow!(e.message)),
        // No sign-in token goes to the base URL: a key goes where its owner says, and ChatGPT has a fixed route.
        Auth::Key | Auth::ChatgptLogin => return Ok(()),
    };
    // Backslashes and inner whitespace are read differently by other URL parsers (Grok Build gets this URL too).
    let ok = !base_url.contains(|c: char| c == '\\' || c.is_whitespace() || c.is_control())
        && reqwest::Url::parse(&base_url).is_ok_and(|u| {
            u.scheme() == "https"
                && u.host_str() == Some(host)
                && u.port().is_none()
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        });
    if ok {
        Ok(())
    } else {
        bail!("{sign_in} may only be used with https://{host}; to use another server, add an API-key provider for it.")
    }
}

/// A provider's extra request headers and query parameters, with their values. The values are
/// secrets (an `api-key`, a gateway token): they live only in the keyring (`extras_account`), never
/// in the database, the mesh sync or a log line, and `Debug` shows names only.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Extras {
    pub headers: Vec<(String, String)>,
    pub query: Vec<(String, String)>,
}

impl std::fmt::Debug for Extras {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names = |l: &[(String, String)]| l.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        f.debug_struct("Extras").field("headers", &names(&self.headers)).field("query", &names(&self.query)).finish()
    }
}

impl Extras {
    pub fn names(&self) -> crate::db::ExtraNames {
        crate::db::ExtraNames {
            headers: self.headers.iter().map(|(n, _)| n.clone()).collect(),
            query: self.query.iter().map(|(n, _)| n.clone()).collect(),
        }
    }
}

/// One entry typed in Settings. `value` `None` (or empty) keeps the value already stored under the
/// same name, so a provider can be edited without typing its secrets again.
#[derive(Debug, Clone, Deserialize)]
pub struct ExtraEntry {
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
}

/// The keyring account that holds a provider's extras (JSON). Not an account `reseal` syncs.
pub fn extras_account(provider_id: &str) -> String {
    format!("extras:{provider_id}")
}

/// Headers Patchbay sets itself, for every provider. `authorization` is the bearer the key goes
/// out under (Claude login too): a second one would reach the server next to the real one.
const RESERVED_HEADERS: [&str; 7] =
    ["host", "content-length", "content-type", "accept", "transfer-encoding", "connection", "authorization"];

/// Whether `name` (any case) is a header Patchbay sets for this kind of provider. The key header
/// differs by kind (`AuthScheme` in `patchbay-llm` `Config::new`: Anthropic `x-api-key`, Gemini
/// `x-goog-api-key`, everything else a bearer), so only that kind's own key header is reserved.
/// OpenAI-compatible providers, Azure OpenAI included, get nothing but a bearer from their auth
/// mode, so Azure's `api-key` (and `x-api-key` for a gateway) can only arrive through extras.
fn reserved_header(kind: &ProviderKind, name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    RESERVED_HEADERS.contains(&n.as_str())
        || match kind {
            ProviderKind::Anthropic => n == "x-api-key" || n.starts_with("anthropic-"),
            ProviderKind::Gemini => n == "x-goog-api-key",
            _ => false,
        }
}
const MAX_NAME: usize = 128;
const MAX_VALUE: usize = 4096;

fn valid_header_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= MAX_NAME && n.chars().all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c))
}

fn valid_value(v: &str) -> bool {
    v.len() <= MAX_VALUE && !v.chars().any(|c| c.is_control())
}

/// Merge typed entries with what is stored: a new value replaces, no value keeps.
fn merge(kind: &ProviderKind, entries: &[ExtraEntry], old: &[(String, String)], what: &str, header: bool) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    for e in entries {
        let name = e.name.trim();
        if header {
            if !valid_header_name(name) {
                bail!("{name:?} is not a valid header name");
            }
            if reserved_header(kind, name) {
                bail!("the {name} header is set by Patchbay and can't be replaced");
            }
        } else if name.is_empty() || name.len() > MAX_NAME || name.chars().any(|c| c.is_control()) {
            bail!("{name:?} is not a valid query parameter name");
        }
        if out.iter().any(|(n, _)| if header { n.eq_ignore_ascii_case(name) } else { n == name }) {
            bail!("the {what} {name} is listed twice");
        }
        let value = match e.value.as_deref().filter(|v| !v.is_empty()) {
            Some(v) => v.to_owned(),
            None => old
                .iter()
                .find(|(n, _)| if header { n.eq_ignore_ascii_case(name) } else { n == name })
                .map(|(_, v)| v.clone())
                .ok_or_else(|| anyhow!("the {what} {name} has no value yet"))?,
        };
        if !valid_value(&value) {
            bail!("the value of the {what} {name} is too long or has control characters");
        }
        out.push((name.to_owned(), value));
    }
    Ok(out)
}

/// A keyring with no mesh scoping: provider keys and extras are named by their (synced) provider id.
pub struct Keyring;

impl crate::mesh::keys::KeyStore for Keyring {
    fn get(&self, account: &str) -> Option<String> {
        keyring_get(account)
    }
    fn set(&self, account: &str, value: &str) -> bool {
        keyring_set(account, value)
    }
    fn delete(&self, account: &str) {
        // Callers that must know use `delete_checked`; this one is for the mesh's cleanup.
        let _ = keyring_delete(account);
    }
    fn delete_checked(&self, account: &str) -> Result<(), String> {
        keyring_delete(account).into_result().map_err(|e| e.to_string())
    }
}

/// A provider's extras with values, from the keyring; empty when none are stored or readable.
pub fn load_extras(keys: &dyn crate::mesh::keys::KeyStore, provider_id: &str) -> Extras {
    let Some(json) = keys.get(&extras_account(provider_id)) else { return Extras::default() };
    serde_json::from_str(&json).unwrap_or_else(|_| {
        // Never print the stored text: it is the secret.
        tracing::warn!(provider = %provider_id, "the stored extra headers could not be read");
        Extras::default()
    })
}

/// The extras a request needs. A provider with no stored names has none; one WITH names whose
/// values cannot be read from the keyring is an error, never an empty set: the request would go out
/// without its `api-key` and fail as a bare 401.
pub fn required_extras(db: &Db, keys: &dyn crate::mesh::keys::KeyStore, provider_id: &str) -> Result<Extras> {
    if db.provider_extra_names(provider_id)?.is_empty() {
        return Ok(Extras::default());
    }
    keys.get(&extras_account(provider_id))
        .and_then(|stored| serde_json::from_str(&stored).ok())
        .ok_or_else(|| anyhow!("provider headers could not be read from keyring"))
}

/// Save a provider's extra headers and query parameters. Values go to the keyring ONLY: with no
/// keyring this fails (unlike an API key there is no database fallback, since a header value in
/// the database is what must never happen). The names go to the provider row.
pub fn set_extras(
    db: &Db,
    keys: &dyn crate::mesh::keys::KeyStore,
    provider_id: &str,
    headers: &[ExtraEntry],
    query: &[ExtraEntry],
) -> Result<()> {
    let (provider, _) = db.get_provider(provider_id)?.ok_or_else(|| anyhow!("provider not found"))?;
    let old = load_extras(keys, provider_id);
    let next = Extras {
        headers: merge(&provider.kind, headers, &old.headers, "header", true)?,
        query: merge(&provider.kind, query, &old.query, "query parameter", false)?,
    };
    if next == Extras::default() {
        // The names are only cleared once the secrets are really gone, or the UI says they are while they come back.
        keys.delete_checked(&extras_account(provider_id)).map_err(|e| anyhow!(e))?;
    } else if !keys.set(&extras_account(provider_id), &serde_json::to_string(&next)?) {
        bail!("no keyring is available, and header values are never stored in the database");
    }
    db.set_provider_extra_names(provider_id, &next.names())
}

/// Remove a provider's extras (with the provider).
pub fn delete_extras(keys: &dyn crate::mesh::keys::KeyStore, provider_id: &str) -> Result<()> {
    keys.delete_checked(&extras_account(provider_id)).map_err(|e| anyhow!(e))
}

/// Delete a provider: its extras leave the keyring first, then the row (and its names) go.
/// A node that learns of the deletion by sync does not run this: it removes the key and the extras from its own
/// keychain when the deletion arrives (`mesh::secrets::drop_removed_providers`).
/// Refused while code sessions run on its models: the models go with the provider, which would orphan them.
/// Refuse to delete a provider whose models still serve sessions (archived ones count too).
pub fn check_no_sessions(db: &crate::db::Db, provider_id: &str) -> Result<()> {
    let (n, archived) = db.sessions_on_provider(provider_id)?;
    if n > 0 {
        bail!(
            "{n} session{} ({archived} archived) still use this provider's models; move or delete them first",
            if n == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

pub fn delete_provider_with(db: &crate::db::Db, keys: &dyn crate::mesh::keys::KeyStore, provider_id: &str) -> Result<()> {
    check_no_sessions(db, provider_id)?;
    // A keychain that will not let go of the extras keeps the provider listed: retry, rather than orphan them.
    delete_extras(keys, provider_id)?;
    db.delete_provider(provider_id)
}

/// Resolved model + provider + key, ready to sample.
pub struct Resolved {
    pub provider: Provider,
    pub model: Model,
    /// Minimum across usable configured models in this server/scope, even unused models.
    pub server_max_concurrent: Option<u32>,
    pub key: Option<String>,
    /// The provider's extra headers and query parameters (values from the keyring).
    pub extras: Extras,
    pub auth: Auth,
    /// For `Auth::GrokLogin`: the signed-in user, whom Grok's proxy wants named on every request.
    /// Filled by `ensure_token`.
    pub grok_user: Option<String>,
    pub antigravity: Option<crate::antigravity_auth::AntigravityAuth>,
}

pub fn resolve(db: &Db, model_ref: &str) -> Result<Resolved> {
    let model = db
        .get_model(model_ref)?
        .ok_or_else(|| anyhow!("model {model_ref} not found; pick a model in Settings"))?;
    let (provider, inline) = db
        .get_provider(&model.provider_id)?
        .ok_or_else(|| anyhow!("provider for model {} missing", model.display_name))?;
    // Refuse invalid mesh/imported parameters before resolving any credential.
    model.validate_params(wire_format(&provider.kind))?;
    let server = patchbay_llm::normalized_server(&provider.base_url);
    let local = patchbay_llm::Config::new(wire_format(&provider.kind), &provider.base_url, "").is_local();
    let providers = db.list_providers()?;
    let server_max_concurrent = db.list_models()?.iter()
        .filter(|m| m.params_error.is_none())
        .filter(|m| providers.iter().any(|(p, _)| p.id == m.provider_id && (local || p.id == provider.id) && patchbay_llm::normalized_server(&p.base_url) == server))
        .filter_map(|m| m.params.max_concurrent)
        .min();
    let auth = Auth::of(&provider.auth_mode);
    let key = match auth {
        Auth::ClaudeLogin | Auth::GrokLogin | Auth::AntigravityLogin | Auth::AnthropicProfile | Auth::ChatgptLogin => None,
        Auth::Key => load_key(&provider.id, inline.as_deref()),
    };
    // Only a provider that has extras touches the keyring for them.
    let extras = required_extras(db, &Keyring, &provider.id)?;
    Ok(Resolved {
        provider,
        model,
        server_max_concurrent,
        key,
        extras,
        auth,
        grok_user: None,
        antigravity: None,
    })
}

/// Fill `resolved.key` for Claude and Grok login providers (no-op for API-key auth).
pub async fn ensure_token(resolved: &mut Resolved) -> Result<()> {
    // Before any token is read or refreshed.
    check_sign_in_host(resolved.auth, &resolved.provider.base_url)?;
    match resolved.auth {
        Auth::ClaudeLogin => {
            resolved.key = Some(crate::claude_auth::access_token(resolved.provider.claude_config_dir.as_deref()).await?);
        }
        Auth::GrokLogin => {
            let c = crate::grok_auth::credentials(resolved.provider.grok_home.as_deref()).await?;
            resolved.key = Some(c.token);
            resolved.grok_user = Some(c.user_id);
        }
        Auth::AntigravityLogin => {
            let auth = crate::antigravity_auth::credentials(resolved.provider.gemini_home.as_deref()).await?;
            resolved.key = Some(auth.access_token.clone());
            resolved.antigravity = Some(auth);
        }
        Auth::AnthropicProfile => {
            let p = &resolved.provider;
            resolved.key = Some(crate::anthropic_profile::access_token(&p.base_url, p.anthropic_config_dir.as_deref(), p.anthropic_profile.as_deref()).await?);
        }
        // No key, ever, and no fallback: background and generic callers (titles, speech, chat, discovery,
        // other agents) stop here. The native agent's own turn goes through `chatgpt_fence::chatgpt_bearer`.
        Auth::ChatgptLogin => return Err(anyhow!(crate::chatgpt_fence::BACKGROUND)),
        Auth::Key => {}
    }
    Ok(())
}

/// What to do when the server refuses this provider's login token (a 401 on the user's own turn): for an Anthropic
/// profile, forget the remembered ant token so the next request asks ant again. Nothing for other providers.
pub fn unauthorized_hook(r: &Resolved) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
    (r.auth == Auth::AnthropicProfile).then(|| {
        let (dir, profile) = (r.provider.anthropic_config_dir.clone(), r.provider.anthropic_profile.clone());
        std::sync::Arc::new(move || crate::anthropic_profile::invalidate(dir.as_deref(), profile.as_deref())) as std::sync::Arc<dyn Fn() + Send + Sync>
    })
}

/// Grok Build's version as the proxy sees it (`x-grok-client-version`): what the installed
/// `grok --version` reports, else the version this was written against. The proxy turns away
/// clients below its minimum, so a current `grok` keeps Patchbay current too.
const GROK_VERSION_FALLBACK: &str = "1.0.60";

fn grok_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        let Ok(r) = crate::code::agents::resolve(crate::code::agents::AgentKind::Grok, &Default::default()) else {
            return GROK_VERSION_FALLBACK.to_owned();
        };
        #[cfg(test)]
        if !crate::test_support::launch_allowed(&r.program.to_string_lossy(), &["--version".to_owned()]) {
            return GROK_VERSION_FALLBACK.to_owned();
        }
        // A hung `grok` must not hold a request up: ask on a thread and give it a few seconds.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new(&r.program);
            cmd.arg("--version");
            #[cfg(test)]
            crate::test_support::isolate_std(&mut cmd);
            let _ = tx.send(cmd.output());
        });
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .ok()
            .and_then(|o| o.ok())
            .filter(|o| o.status.success())
            .and_then(|o| parse_grok_version(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_else(|| GROK_VERSION_FALLBACK.to_owned())
    })
}

/// `grok 1.0.60 (01a8e1c591c0) [alpha]` -> `1.0.60`.
fn parse_grok_version(out: &str) -> Option<String> {
    let v = out.split_whitespace().nth(1)?;
    (v.split('.').count() >= 2 && v.split('.').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))).then(|| v.to_owned())
}

/// The headers Grok Build sends to its proxy (`cli-chat-proxy.grok.com`), so a request made
/// with a Grok login looks like Grok's own. `user` is the signed-in user's id.
pub(crate) fn grok_headers(user: Option<&str>) -> Vec<(String, String)> {
    let version = grok_version();
    let mut h = vec![
        ("X-XAI-Token-Auth".to_owned(), "xai-grok-cli".to_owned()),
        ("x-authenticateresponse".to_owned(), "authenticate-response".to_owned()),
        ("x-grok-client-version".to_owned(), version.to_owned()),
        ("x-grok-client-identifier".to_owned(), "grok-shell".to_owned()),
        ("x-grok-client-mode".to_owned(), "headless".to_owned()),
        (
            "User-Agent".to_owned(),
            format!("grok-shell/{version} ({}; {})", std::env::consts::OS, std::env::consts::ARCH),
        ),
    ];
    if let Some(u) = user.filter(|u| !u.is_empty()) {
        h.push(("x-userid".to_owned(), u.to_owned()));
        h.push(("x-grok-user-id".to_owned(), u.to_owned()));
    }
    h
}

/// Subscription OAuth tokens only serve requests whose first system block is exactly this line.
/// Anything else (no system prompt, or this text merged into a longer block) gets a bare
/// `429 rate_limit_error: Error`.
pub const CLAUDE_CODE_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// System blocks the provider needs ahead of the caller's own.
pub fn system_prefix(r: &Resolved) -> Vec<SystemBlock> {
    // Its own block, so the caller's system prompt follows untouched.
    if r.auth == Auth::ClaudeLogin { vec![SystemBlock::new(CLAUDE_CODE_IDENTITY)] } else { Vec::new() }
}

/// Make `req` acceptable to the provider before sending it.
pub fn prepare_request(r: &Resolved, req: &mut patchbay_llm::Request) {
    for (i, b) in system_prefix(r).into_iter().enumerate() {
        req.system.insert(i, b);
    }
}

/// How long the coding agent asks Anthropic to keep its prompt cache. A Claude subscription gets
/// the 1-hour cache, as in Claude Code: cache writes cost plan usage there, not dollars, and a
/// long-lived coding session is idle between prompts far more than 5 minutes. A stored API key
/// pays for the dearer 1-hour write, so it keeps the API's 5-minute default.
pub fn agent_cache_ttl(r: &Resolved) -> patchbay_llm::CacheTtl {
    if r.provider.kind == ProviderKind::Anthropic && r.auth == Auth::ClaudeLogin {
        patchbay_llm::CacheTtl::OneHour
    } else {
        patchbay_llm::CacheTtl::Default
    }
}

pub fn llm_config(r: &Resolved) -> Result<patchbay_llm::Config> {
    // A ChatGPT login has no generic client: only the agent's ChatGPT path (`chatgpt_config`) is allowed.
    if r.auth == Auth::ChatgptLogin {
        return Err(anyhow!(crate::chatgpt_fence::BACKGROUND));
    }
    llm_config_any(r)
}

/// The settings a ChatGPT login's `ChatgptClient` takes (model, effort, retries, timeouts); it ignores the
/// base URL and key and refuses anything its route rejects.
pub fn chatgpt_config(r: &Resolved) -> Result<patchbay_llm::Config> {
    if r.auth != Auth::ChatgptLogin {
        return Err(anyhow!("not a ChatGPT sign-in provider"));
    }
    llm_config_any(r)
}

fn llm_config_any(r: &Resolved) -> Result<patchbay_llm::Config> {
    // Recheck at the last boundary: callers can also construct/modify Resolved directly.
    r.model.validate_params(wire_format(&r.provider.kind))?;
    // The bearer is attached below: checked again here, whatever `ensure_token` saw.
    check_sign_in_host(r.auth, &r.provider.base_url)?;
    let mut cfg = patchbay_llm::Config::new(
        wire_format(&r.provider.kind),
        normalize_base_url(&r.provider.base_url),
        r.model.model_id.clone(),
    );
    cfg.concurrency_scope = Some(r.provider.id.clone());
    cfg.key = r.key.clone();
    if r.provider.kind == ProviderKind::Anthropic {
        match r.auth {
            Auth::ClaudeLogin => {
                cfg.auth = AuthScheme::Bearer;
                cfg.extra_headers.push(("anthropic-beta".into(), ANTHROPIC_OAUTH_BETA.into()));
            }
            // An ant token is a plain Console bearer: no oauth beta (docs show only Bearer + anthropic-version).
            Auth::AnthropicProfile => cfg.auth = AuthScheme::Bearer,
            Auth::Key => cfg.auth = AuthScheme::XApiKey,
            // A Claude login on an Anthropic provider only; a Grok login never reaches here.
            Auth::GrokLogin | Auth::AntigravityLogin | Auth::ChatgptLogin => {}
        }
    }
    if r.auth == Auth::GrokLogin {
        cfg.auth = AuthScheme::Bearer;
        cfg.extra_headers.extend(grok_headers(r.grok_user.as_deref()));
        // Grok sends the model's id and groups a session's requests by header as well.
        cfg.extra_headers.push(("x-grok-model-override".into(), r.model.model_id.clone()));
        cfg.session_headers = vec!["x-grok-conv-id".into(), "x-grok-session-id".into()];
        cfg.request_id_header = Some("x-grok-req-id".into());
    }
    if r.auth == Auth::AntigravityLogin {
        cfg.auth = AuthScheme::Bearer;
        cfg.cloud_code = true;
        cfg.cloud_code_login_id = r.antigravity.as_ref().map(|a| a.account_id.clone());
        cfg.extra_headers.extend([
            ("User-Agent".into(), r.antigravity.as_ref().map(|a| a.user_agent()).unwrap_or_else(|| "antigravity/cli/1.4.12".into())),
            ("x-goog-api-client".into(), "google-cloud-sdk vscode_cloudshelleditor/0.1".into()),
            ("client-metadata".into(), r#"{"ideType":"ANTIGRAVITY","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}"#.into()),
        ]);
    }
    // OpenCode Go requires a stable per-conversation session id in `x-opencode-session`,
    // even for requests that have no cache key of their own.
    if is_opencode_go_url(&cfg.base_url) {
        cfg.session_headers.push("x-opencode-session".into());
        cfg.fallback_session_id = true;
    }
    // The user's own headers come after Patchbay's, so an `api-key` for Azure sits beside the bearer.
    cfg.extra_headers.extend(r.extras.headers.iter().cloned());
    cfg.extra_query = r.extras.query.clone();
    let p = &r.model.params;
    cfg.max_output_tokens = p.max_output_tokens;
    cfg.temperature = p.temperature;
    cfg.top_p = p.top_p;
    cfg.effort = p.reasoning_effort();
    cfg.summary = p.reasoning_summary();
    cfg.send_reasoning = p.send_reasoning.unwrap_or(true);
    cfg.reasoning_budget = p.reasoning_budget;
    cfg.extra_body = p.extra_body.clone().filter(|m| !m.is_empty());
    cfg.send_cache_key = p.send_cache_key.unwrap_or(true);
    cfg.max_concurrent = p.max_concurrent.into_iter().chain(r.server_max_concurrent).min();
    // A model server on this machine or the local network may read a long prompt for minutes
    // before it sends anything.
    if cfg.is_local() {
        cfg.first_byte_timeout = LOCAL_FIRST_BYTE_TIMEOUT;
    }
    Ok(cfg)
}

/// How long a local model server may stay silent before its first byte, unless Settings say otherwise.
pub const LOCAL_FIRST_BYTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: String,
    /// Context window when the endpoint reports one (OpenRouter, Fireworks, vLLM, Anthropic…).
    pub context_window: Option<u64>,
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<ModelListItem>,
}

#[derive(Deserialize)]
struct ModelListItem {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

/// Endpoints spell the context window differently; take the first one present.
fn context_window_of(rest: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    const KEYS: &[&str] = &[
        "context_length",
        "context_window",
        "max_input_tokens",
        "max_context_length",
        "max_model_len",
        "input_token_limit",
    ];
    let num = |v: &serde_json::Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    KEYS.iter()
        .find_map(|k| rest.get(*k).and_then(num))
        .or_else(|| rest.get("top_provider")?.get("context_length").and_then(num))
        .filter(|n| *n > 0)
}

/// Gemini lists `{models: [{name: "models/x", displayName, inputTokenLimit, ...}]}`.
fn gemini_models(body: &serde_json::Value) -> Vec<DiscoveredModel> {
    body.get("models")
        .and_then(|m| m.as_array())
        .map(|ms| {
            ms.iter()
                .filter(|m| {
                    m.get("supportedGenerationMethods")
                        .and_then(|g| g.as_array())
                        .is_none_or(|g| g.iter().any(|x| x == "generateContent"))
                })
                .filter_map(|m| {
                    let name = m.get("name")?.as_str()?;
                    let id = name.strip_prefix("models/").unwrap_or(name).to_owned();
                    Some(DiscoveredModel {
                        display_name: m
                            .get("displayName")
                            .and_then(|d| d.as_str())
                            .map(str::to_owned)
                            .unwrap_or_else(|| id.clone()),
                        context_window: m.get("inputTokenLimit").and_then(|n| n.as_u64()).filter(|n| *n > 0),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `GET {base}/models` — works for OpenAI-compatible servers, Anthropic and Gemini.
pub async fn discover_models(
    kind: &ProviderKind,
    base_url: &str,
    key: Option<&str>,
    auth: Auth,
) -> Result<Vec<DiscoveredModel>> {
    discover_models_for(kind, base_url, key, auth, None, &Extras::default()).await
}

/// `discover_models`, naming the signed-in Grok user (`Auth::GrokLogin` only).
pub async fn discover_models_for(
    kind: &ProviderKind,
    base_url: &str,
    key: Option<&str>,
    auth: Auth,
    grok_user: Option<&str>,
    extras: &Extras,
) -> Result<Vec<DiscoveredModel>> {
    check_sign_in_host(auth, base_url)?;
    let mut url = format!("{}/models", normalize_base_url(base_url));
    if *kind == ProviderKind::Gemini {
        url.push_str("?pageSize=1000");
    }
    // No redirects: a 3xx would carry the key, the login token and the extra headers to wherever
    // the server points (pb-20261124-01). The chat client on the same base URL follows none either.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut req = client.get(&url);
    match (kind, auth, key) {
        (ProviderKind::Anthropic, Auth::ClaudeLogin, Some(k)) => {
            req = req
                .bearer_auth(k)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("anthropic-beta", ANTHROPIC_OAUTH_BETA);
        }
        (ProviderKind::Anthropic, Auth::AnthropicProfile, Some(k)) => {
            req = req.bearer_auth(k).header("anthropic-version", ANTHROPIC_VERSION);
        }
        (ProviderKind::Anthropic, Auth::ClaudeLogin, None) => {
            return Err(anyhow!("Claude Code login required to discover models"));
        }
        (ProviderKind::Anthropic, Auth::AnthropicProfile, None) => {
            return Err(anyhow!("Anthropic profile sign-in required to discover models"));
        }
        (ProviderKind::Anthropic, Auth::Key, Some(k)) => {
            req = req
                .header("x-api-key", k)
                .header("anthropic-version", ANTHROPIC_VERSION);
        }
        (ProviderKind::Anthropic, Auth::Key, None) => {
            req = req.header("anthropic-version", ANTHROPIC_VERSION);
        }
        (_, Auth::GrokLogin, Some(k)) => {
            req = req.bearer_auth(k);
            for (name, value) in grok_headers(grok_user) {
                req = req.header(name, value);
            }
        }
        (_, Auth::GrokLogin, None) => return Err(anyhow!("Grok login required to discover models")),
        (ProviderKind::Gemini, _, Some(k)) => req = req.header("x-goog-api-key", k),
        (_, _, Some(k)) => req = req.bearer_auth(k),
        (_, _, None) => {}
    }
    for (name, value) in &extras.headers {
        req = req.header(name, value);
    }
    if !extras.query.is_empty() {
        req = req.query(&extras.query);
    }
    // A copy of the request (auth, extra headers, query) for the llama.cpp `/props` probe below.
    let props_template = req.try_clone().and_then(|r| r.build().ok());
    // `without_url`: reqwest prints the full URL, and an extra query value is a secret.
    let shown = url_for_errors(&url);
    let resp = req.send().await.map_err(reqwest::Error::without_url).with_context(|| format!("GET {shown}"))?;
    let status = resp.status();
    if status.is_redirection() {
        bail!("GET {shown} answered a redirect ({status}); Patchbay does not follow redirects with credentials");
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!("GET {shown} returned {status}{}", patchbay_llm::errbody::detail(&body)));
    }
    if *kind == ProviderKind::Gemini {
        let body: serde_json::Value = resp.json().await.context("parse model list")?;
        let mut out = gemini_models(&body);
        out.sort_by(|a, b| a.id.cmp(&b.id));
        return Ok(out);
    }
    let list: ModelList = resp.json().await.context("parse model list")?;
    // llama.cpp lists only the trained context (`meta.n_ctx_train`); the window the server was started
    // with (`-c`) is on `/props`. Asked only for a llama.cpp list with a model still missing a window.
    let llama = list.data.iter().any(|m| m.rest.get("meta").is_some_and(serde_json::Value::is_object));
    let served_ctx = if llama && list.data.iter().any(|m| context_window_of(&m.rest).is_none()) {
        match props_template {
            Some(r) => llama_served_context(&client, r).await,
            None => None,
        }
    } else {
        None
    };
    let mut out: Vec<DiscoveredModel> = list
        .data
        .into_iter()
        .map(|m| DiscoveredModel {
            display_name: m
                .display_name
                // Grok's list names its models (`name: "Grok 4.7"`).
                .or_else(|| (auth == Auth::GrokLogin).then(|| m.rest.get("name").and_then(|n| n.as_str()).map(str::to_owned)).flatten())
                .unwrap_or_else(|| m.id.clone()),
            context_window: context_window_of(&m.rest).or(served_ctx),
            id: m.id,
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// The `/props` path next to a llama.cpp server's `/v1/models` (`/v1/models` and `/models` both
/// answer there; `/props` sits at the server root).
fn llama_props_path(models_path: &str) -> String {
    let base = models_path.trim_end_matches('/').trim_end_matches("/models");
    let root = base.strip_suffix("/v1").unwrap_or(base);
    format!("{root}/props")
}

/// The per-request context of a llama.cpp server, from `/props`
/// (`default_generation_settings.n_ctx`: one slot's share when it runs several). `None` on any failure.
async fn llama_served_context(client: &reqwest::Client, mut req: reqwest::Request) -> Option<u64> {
    let path = llama_props_path(req.url().path());
    req.url_mut().set_path(&path);
    let resp = client.execute(req).await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    body.get("default_generation_settings")?.get("n_ctx")?.as_u64().filter(|n| *n > 0)
}

pub async fn discover_antigravity_models(base_url: &str, gemini_home: Option<&str>, extras: &Extras) -> Result<Vec<DiscoveredModel>> {
    check_sign_in_host(Auth::AntigravityLogin, base_url)?;
    let auth = crate::antigravity_auth::credentials(gemini_home).await?;
    discover_antigravity_models_with_auth(base_url, &auth, extras).await
}

pub async fn discover_antigravity_models_with_auth(base_url: &str, auth: &crate::antigravity_auth::AntigravityAuth, extras: &Extras) -> Result<Vec<DiscoveredModel>> {
    patchbay_llm::require_google_https(&normalize_base_url(base_url)).map_err(|e| anyhow!(e.message))?;
    fetch_antigravity_models(base_url, auth, extras).await
}

/// The POST itself, past the host check (a test points it at a loopback server).
async fn fetch_antigravity_models(base_url: &str, auth: &crate::antigravity_auth::AntigravityAuth, extras: &Extras) -> Result<Vec<DiscoveredModel>> {
    let url = format!("{}/v1internal:fetchAvailableModels", normalize_base_url(base_url));
    // No redirects: a 3xx would send the bearer token wherever the server points (pb-20261117-10).
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).build()?;
    let mut req = http.post(&url)
        .bearer_auth(&auth.access_token)
        .header("User-Agent", auth.user_agent())
        .header("x-goog-api-client", "google-cloud-sdk vscode_cloudshelleditor/0.1")
        .header("client-metadata", r#"{"ideType":"ANTIGRAVITY","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}"#)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({}));
    for (name, value) in &extras.headers { req = req.header(name, value); }
    // An error names the URL without what can hold a secret (credentials, query, fragment).
    let shown = url_for_errors(&url);
    let resp = req.send().await.map_err(reqwest::Error::without_url).with_context(|| format!("POST {shown}"))?;
    let status = resp.status();
    if status.is_redirection() { bail!("POST {shown} answered a redirect ({status}); Patchbay does not follow redirects with a login token"); }
    let body: serde_json::Value = resp.json().await.context("parse Antigravity model list")?;
    if !status.is_success() { return Err(anyhow!("POST {shown} returned {status}")); }
    let mut out: Vec<_> = body.get("models").and_then(|v| v.as_object()).into_iter().flat_map(|models| models.iter())
        .filter(|(_, model)| model.get("disabled").and_then(|v| v.as_bool()) != Some(true))
        .map(|(id, model)| DiscoveredModel {
            id: id.strip_prefix("models/").unwrap_or(id).to_owned(),
            display_name: model.get("displayName").and_then(|v| v.as_str()).unwrap_or(id).to_owned(),
            context_window: model.get("maxTokens").and_then(|v| v.as_u64()),
        }).collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{context_window_of, llama_props_path, parse_grok_version, scoped_with};
    use super::{Extras, Resolved};

    #[test]
    fn llama_props_sits_at_the_server_root() {
        assert_eq!(llama_props_path("/v1/models"), "/props");
        assert_eq!(llama_props_path("/models"), "/props");
        assert_eq!(llama_props_path("/llama/v1/models"), "/llama/props");
    }

    #[test]
    fn reads_grok_s_version_from_its_banner() {
        assert_eq!(parse_grok_version("grok 1.0.60 (01a8e1c591c0) [alpha]\n").as_deref(), Some("1.0.60"));
        assert_eq!(parse_grok_version("grok 2.1.0").as_deref(), Some("2.1.0"));
        assert_eq!(parse_grok_version("grok (dev)"), None);
        assert_eq!(parse_grok_version("command not found"), None);
        assert_eq!(parse_grok_version(""), None);
    }

    #[test]
    fn antigravity_login_sets_cloud_code_mode_and_headers() {
        use super::*;
        let r = Resolved {
            provider: Provider {
                id: "p".into(), name: "Antigravity".into(), kind: ProviderKind::Gemini,
                base_url: "https://daily-cloudcode-pa.googleapis.com".into(), has_key: false,
                auth_mode: AuthMode::AntigravityLogin, claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model { params_error: None, id: "m".into(), provider_id: "p".into(), model_id: "models/gemini-3".into(), display_name: "Gemini 3".into(), vision: false, context_window: None, params: Default::default() },
            key: Some("fixture-access-token".into()), extras: Extras::default(), auth: Auth::AntigravityLogin,
            server_max_concurrent: None, grok_user: None,
            antigravity: Some(crate::antigravity_auth::AntigravityAuth {
                access_token: "fixture-access-token".into(), refresh_token: None, access_expires_at: None,
                account_id: "account@example.test".into(), email: None, client_version: "9.8.7".into(),
            }),
        };
        let cfg = llm_config(&r).unwrap();
        let get = |name: &str| cfg.extra_headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
        assert!(cfg.cloud_code);
        assert!(matches!(cfg.auth, AuthScheme::Bearer));
        assert_eq!(cfg.key.as_deref(), Some("fixture-access-token"));
        assert_eq!(get("user-agent"), Some("antigravity/cli/9.8.7"));
        assert_eq!(get("x-goog-api-client"), Some("google-cloud-sdk vscode_cloudshelleditor/0.1"));
        assert_eq!(get("client-metadata"), Some(r#"{"ideType":"ANTIGRAVITY","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}"#));
    }

    /// A base URL that is not https on *.googleapis.com never gets the Google token: the token is
    /// not read (`ensure_token`) and not sent (model discovery), and the error says why.
    #[tokio::test]
    async fn an_antigravity_token_is_refused_for_a_base_url_outside_googleapis() {
        use super::*;
        for base in ["http://daily-cloudcode-pa.googleapis.com", "https://evil.example", "https://evil.googleapis.com.example.com"] {
            let mut r = Resolved {
                provider: Provider {
                    id: "p".into(), name: "Antigravity".into(), kind: ProviderKind::Gemini, base_url: base.into(), has_key: false,
                    auth_mode: AuthMode::AntigravityLogin, claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
                },
                model: Model { params_error: None, id: "m".into(), provider_id: "p".into(), model_id: "models/gemini-3".into(), display_name: "Gemini 3".into(), vision: false, context_window: None, params: Default::default() },
                key: None, extras: Extras::default(), auth: Auth::AntigravityLogin, server_max_concurrent: None, grok_user: None, antigravity: None,
            };
            let e = ensure_token(&mut r).await.unwrap_err().to_string();
            assert!(e.contains("Antigravity login refused") && r.key.is_none(), "{base}: {e}");
            let auth = crate::antigravity_auth::AntigravityAuth {
                access_token: "TOKEN".into(), refresh_token: None, access_expires_at: None,
                account_id: "account@example.test".into(), email: None, client_version: "9.8.7".into(),
            };
            let e = discover_antigravity_models_with_auth(base, &auth, &Extras::default()).await.unwrap_err().to_string();
            assert!(e.contains("Antigravity login refused") && !e.contains("TOKEN"), "{base}: {e}");
        }
    }

    /// Error text shows a configured URL without user name, password, query or fragment.
    #[test]
    fn a_url_for_errors_drops_what_can_hold_a_secret() {
        use super::*;
        assert_eq!(url_for_errors("https://u:PSECRET@h.example:8443/v1/models?k=QSECRET#FSECRET"), "https://h.example:8443/v1/models");
        assert_eq!(url_for_errors("https://h.example/v1"), "https://h.example/v1");
        assert_eq!(url_for_errors("not a url QSECRET"), "the configured URL");
        assert_eq!(url_for_errors("http://us%40er:P%23SECRET@[::1]:8080/v1?k=QSECRET"), "http://[::1]:8080/v1");
    }

    /// Discovery's error, on a refused connection and on an HTTP error, carries no secret from the
    /// configured base URL's user info or query.
    #[tokio::test]
    async fn discovery_errors_carry_no_secret_from_the_base_url() {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut [0u8; 16384]).await;
            let _ = s.write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
        });
        for port in [refused, live] {
            let base = format!("http://u:PSECRET@127.0.0.1:{port}/v1?k=QSECRET");
            let e = discover_models_for(&ProviderKind::OpenaiChat, &base, None, Auth::Key, None, &Extras::default()).await.unwrap_err();
            let e = format!("{e:#}");
            assert!(!e.contains("PSECRET") && !e.contains("QSECRET"), "{port}: {e}");
        }
    }

    /// Generic model discovery does not follow any 3xx either: the key header (Gemini's
    /// x-goog-api-key, a bearer) and the extra headers would go with it. One hit on the origin, none
    /// on the target, and the error carries neither.
    #[tokio::test]
    async fn discovery_does_not_follow_a_redirect() {
        use super::*;
        use std::sync::atomic::Ordering;
        let extras = Extras { headers: vec![("x-extra".into(), "HSECRET".into())], query: vec![] };
        for kind in [ProviderKind::Gemini, ProviderKind::OpenaiChat] {
            for status in [301u16, 302, 303, 307, 308] {
                let (base, first, second) = crate::test_support::redirect_trap(status).await;
                let base = base.replace("http://", "http://u:PSECRET@") + "?k=QSECRET";
                let e = discover_models_for(&kind, &base, Some("KSECRET"), Auth::Key, None, &extras).await.unwrap_err();
                let e = format!("{e:#}");
                assert!(e.contains("redirect") && !["KSECRET", "HSECRET", "PSECRET", "QSECRET"].iter().any(|x| e.contains(x)), "{kind:?} {status}: {e}");
                assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{kind:?} {status}: followed");
            }
        }
    }

    /// Model discovery does not follow a 302/307 (the bearer token would go with it): one hit on the
    /// origin, none on the redirect target, and the error says why without the token.
    #[tokio::test]
    async fn antigravity_discovery_does_not_follow_a_redirect() {
        use super::*;
        use std::sync::atomic::Ordering;
        let auth = crate::antigravity_auth::AntigravityAuth {
            access_token: "TOKEN".into(), refresh_token: None, access_expires_at: None,
            account_id: "account@example.test".into(), email: None, client_version: "9.8.7".into(),
        };
        for status in [302u16, 307] {
            let (base, first, second) = crate::test_support::redirect_trap(status).await;
            let e = fetch_antigravity_models(&base, &auth, &Extras::default()).await.unwrap_err().to_string();
            assert!(e.contains("redirect") && !e.contains("TOKEN"), "{status}: {e}");
            assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{status}: followed");
        }
    }

    /// A chat error reaches `messages.error` (a synced column) as `e.to_string()` (chat.rs). With the
    /// server echoing a key in its body, the text the row stores, and the one the request log keeps, has
    /// neither the body nor the key unless the debug flag is on; overflow is still detected from it
    /// (pb-20261203-17). Rows stored before this change are not rewritten.
    #[tokio::test]
    async fn a_chat_error_hides_the_body_in_the_synced_row_unless_the_debug_flag_is_on() {
        use super::*;
        let base = crate::test_support::error_server(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad key KSECRET-ECHOED; prompt is too long"}}"#,
        )
        .await;
        let mut cfg = llm_config(&azure_resolved(&format!("{base}/openai/deployments/d"), Extras::default())).unwrap();
        cfg.max_retries = 0;
        let req = patchbay_llm::Request { messages: vec![patchbay_llm::Message::user("hi")], ..Default::default() };
        let err = patchbay_llm::Client::new(cfg)
            .complete(&req, &tokio_util::sync::CancellationToken::new(), |_| {})
            .await
            .unwrap_err();
        assert!(err.is_context_overflow(), "{err}");

        // What chat.rs stores: `error = Some(e.to_string())`, through `finish_message`, read back as a row.
        let dir = crate::test_support::TestDir::new("pb", "chat-err");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let conv = db.create_conversation(None).unwrap();
        let id = db.insert_message(&conv.id, None, "assistant", "", None, &[]).unwrap();
        db.finish_message(&id, "", None, Some(&err.to_string()), None).unwrap();
        let stored = db.list_messages(&conv.id).unwrap().remove(0).error.expect("the error is stored");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(stored.contains("HTTP 400"), "{stored}");
        if crate::test_support::error_bodies_debug_on() {
            assert!(stored.contains("KSECRET-ECHOED"), "flag on: {stored}");
        } else {
            assert!(!stored.contains("ECHOED") && !err.message.contains("ECHOED") && !format!("{err:?}").contains("ECHOED"), "{stored}");
            assert!(stored.contains("type invalid_request_error"), "{stored}");
            crate::test_support::with_error_bodies_debug("providers::tests::a_chat_error_hides_the_body_in_the_synced_row_unless_the_debug_flag_is_on");
        }
    }

    /// Model discovery's error names the status and the short code, not the server's body, which can
    /// echo the key (pb-20261202-21); the debug flag puts the body back.
    #[tokio::test]
    async fn discovery_error_hides_the_body_unless_the_debug_flag_is_on() {
        use super::*;
        let base = crate::test_support::error_server(401, r#"{"error":{"type":"authentication_error","message":"invalid key KSECRET-ECHOED"}}"#).await;
        let e = format!("{:#}", discover_models(&ProviderKind::OpenaiChat, &base, Some("KSECRET-ECHOED"), Auth::Key).await.unwrap_err());
        assert!(e.contains("401"), "{e}");
        if crate::test_support::error_bodies_debug_on() {
            assert!(e.contains("KSECRET-ECHOED"), "flag on: {e}");
        } else {
            assert!(e.contains("type authentication_error") && !e.contains("ECHOED"), "{e}");
            crate::test_support::with_error_bodies_debug("providers::tests::discovery_error_hides_the_body_unless_the_debug_flag_is_on");
        }
    }

    /// Antigravity model discovery's errors name the URL as `url_for_errors` does: a base URL with
    /// credentials never reaches an error message, on a failed send or a non-success answer
    /// (pb-20261202-25).
    #[tokio::test]
    async fn antigravity_discovery_errors_never_print_url_credentials() {
        use super::*;
        let auth = crate::antigravity_auth::AntigravityAuth {
            access_token: "TOKEN".into(), refresh_token: None, access_expires_at: None,
            account_id: "account@example.test".into(), email: None, client_version: "9.8.7".into(),
        };
        // Nothing listens on port 1: the send fails.
        let e = format!("{:#}", fetch_antigravity_models("http://u:PSECRET@127.0.0.1:1", &auth, &Extras::default()).await.unwrap_err());
        assert!(e.contains("POST http://127.0.0.1:1/") && !e.contains("PSECRET"), "{e}");
        // A server that answers 500: the status error.
        let (base, ..) = crate::test_support::redirect_trap(500).await;
        let base = base.replacen("http://", "http://u:PSECRET@", 1);
        let e = format!("{:#}", fetch_antigravity_models(&base, &auth, &Extras::default()).await.unwrap_err());
        assert!(!e.contains("PSECRET"), "{e}");
    }

    /// A query or fragment on the base URL is refused, and no error text carries it.
    #[tokio::test]
    async fn a_base_url_with_a_query_is_refused_and_never_printed() {
        use super::*;
        let auth = crate::antigravity_auth::AntigravityAuth {
            access_token: "TOKEN".into(), refresh_token: None, access_expires_at: None,
            account_id: "account@example.test".into(), email: None, client_version: "9.8.7".into(),
        };
        for base in ["https://daily-cloudcode-pa.googleapis.com?key=QSECRET", "https://daily-cloudcode-pa.googleapis.com/#FSECRET"] {
            let e = discover_antigravity_models_with_auth(base, &auth, &Extras::default()).await.unwrap_err();
            let shown = format!("{e} | {e:#} | {e:?}");
            assert!(shown.contains("Antigravity login refused") && !shown.contains("SECRET") && !shown.contains("TOKEN"), "{shown}");
        }
    }

    #[test]
    fn a_grok_login_sends_groks_headers_and_session_ids() {
        use super::*;
        let r = Resolved {
            provider: Provider {
                id: "p".into(),
                name: "Grok".into(),
                kind: ProviderKind::OpenaiResponses,
                base_url: "https://cli-chat-proxy.grok.com/v1".into(),
                has_key: false,
                auth_mode: AuthMode::GrokLogin,
                claude_config_dir: None,
                grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model {
                params_error: None,
                id: "m".into(),
                provider_id: "p".into(),
                model_id: "grok-4.7".into(),
                display_name: "Grok 4.7".into(),
                vision: false,
                context_window: None,
                params: Default::default(),
            },
            key: Some("tok".into()),
            extras: Extras::default(),
            auth: Auth::GrokLogin,
            server_max_concurrent: None, grok_user: Some("user-1".into()),
            antigravity: None,
        };
        let cfg = llm_config(&r).unwrap();
        let get = |k: &str| cfg.extra_headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str());
        assert_eq!(cfg.format, patchbay_llm::WireFormat::Responses);
        assert!(matches!(cfg.auth, AuthScheme::Bearer));
        assert_eq!(cfg.key.as_deref(), Some("tok"));
        assert_eq!(get("X-XAI-Token-Auth"), Some("xai-grok-cli"));
        assert_eq!(get("x-grok-client-identifier"), Some("grok-shell"));
        assert_eq!(get("x-userid"), Some("user-1"));
        assert_eq!(get("x-grok-user-id"), Some("user-1"));
        assert_eq!(get("x-grok-model-override"), Some("grok-4.7"));
        assert!(get("x-grok-client-version").is_some_and(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit())));
        assert!(get("user-agent").is_some_and(|v| v.starts_with("grok-shell/")));
        assert_eq!(cfg.session_headers, ["x-grok-conv-id", "x-grok-session-id"]);
        assert_eq!(cfg.request_id_header.as_deref(), Some("x-grok-req-id"));
        // Nothing of Grok's goes to an API-key provider.
        let mut plain = r;
        plain.auth = Auth::Key;
        let cfg = llm_config(&plain).unwrap();
        assert!(cfg.extra_headers.is_empty() && cfg.session_headers.is_empty() && cfg.request_id_header.is_none());
    }

    #[test]
    fn opencode_go_gets_the_session_header_and_other_urls_do_not() {
        use super::*;
        let resolved = |base_url: &str| Resolved {
            provider: Provider {
                id: "p".into(),
                name: "Whatever".into(),
                kind: ProviderKind::OpenaiChat,
                base_url: base_url.into(),
                has_key: true,
                auth_mode: AuthMode::ApiKey,
                claude_config_dir: None,
                grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model {
                params_error: None,
                id: "m".into(),
                provider_id: "p".into(),
                model_id: "subq-savant-1.4-free".into(),
                display_name: "m".into(),
                vision: false,
                context_window: None,
                params: Default::default(),
            },
            key: Some("k".into()),
            extras: Extras::default(),
            auth: Auth::Key,
            server_max_concurrent: None, grok_user: None,
            antigravity: None,
        };
        for base in [
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference/go/",
            "https://opencode.ai/inference/go/openai/v1",
        ] {
            let cfg = llm_config(&resolved(base)).unwrap();
            assert_eq!(cfg.session_headers, vec!["x-opencode-session".to_owned()], "{base}");
            assert!(cfg.fallback_session_id, "{base}");
        }
        for base in [
            "https://opencode.ai/inference/openai/v1",
            "https://opencode.ai/inference/gopher/openai/v1",
            "http://opencode.ai/inference/go/openai/v1",
            "https://opencode.ai.evil.example/inference/go/openai/v1",
            "https://evil.example/inference/go/openai/v1",
        ] {
            let cfg = llm_config(&resolved(base)).unwrap();
            assert!(cfg.session_headers.is_empty(), "{base}: {:?}", cfg.session_headers);
            assert!(!cfg.fallback_session_id, "{base}");
        }
        // Matching is by URL, not by provider name.
        let mut named = resolved("https://example.test/v1");
        named.provider.name = "OpenCode Go".into();
        let cfg = llm_config(&named).unwrap();
        assert!(cfg.session_headers.is_empty() && !cfg.fallback_session_id);
    }

    #[test]
    fn reads_context_window_variants() {
        let m = |j: serde_json::Value| j.as_object().unwrap().clone();
        assert_eq!(context_window_of(&m(serde_json::json!({"context_length": 131072}))), Some(131072));
        assert_eq!(context_window_of(&m(serde_json::json!({"max_model_len": "32768"}))), Some(32768));
        assert_eq!(
            context_window_of(&m(serde_json::json!({"top_provider": {"context_length": 200000}}))),
            Some(200000)
        );
        assert_eq!(context_window_of(&m(serde_json::json!({"owned_by": "x"}))), None);
    }

    #[test]
    fn lists_gemini_models() {
        let body = serde_json::json!({"models": [
            {"name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro", "inputTokenLimit": 1048576,
             "supportedGenerationMethods": ["generateContent", "countTokens"]},
            {"name": "models/embedding-001", "supportedGenerationMethods": ["embedContent"]},
        ]});
        let m = super::gemini_models(&body);
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].id.as_str(), m[0].context_window), ("gemini-2.5-pro", Some(1048576)));
    }

    #[test]
    fn claude_login_leads_with_claude_code_identity() {
        use super::*;
        let resolved = |auth| Resolved {
            extras: Extras::default(),
            provider: Provider {
                id: "p".into(),
                name: "Anthropic".into(),
                kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com/v1".into(),
                has_key: false,
                auth_mode: AuthMode::ClaudeLogin,
                claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model {
                params_error: None,
                id: "m".into(),
                provider_id: "p".into(),
                model_id: "claude-opus-4-8".into(),
                display_name: "Claude Opus 4.8".into(),
                vision: true,
                context_window: None,
                params: Default::default(),
            },
            key: None,
            auth,
            server_max_concurrent: None, grok_user: None,
            antigravity: None,
        };
        let request = || patchbay_llm::Request {
            system: vec![SystemBlock::new("be terse")],
            messages: vec![patchbay_llm::Message::user("hi")],
            ..Default::default()
        };
        let systems = |req: &patchbay_llm::Request| -> Vec<String> {
            req.system.iter().map(|b| b.text.clone()).collect()
        };

        let mut req = request();
        prepare_request(&resolved(Auth::ClaudeLogin), &mut req);
        assert_eq!(req.messages.len(), 1);
        assert_eq!(systems(&req), [CLAUDE_CODE_IDENTITY, "be terse"]);

        let mut req = request();
        prepare_request(&resolved(Auth::Key), &mut req);
        assert_eq!(systems(&req), ["be terse"]);
    }

    #[test]
    fn only_vendor_endpoints_have_native_search() {
        use super::*;
        let on = |kind, url: &str, auth| Resolved {
            extras: Extras::default(),
            provider: Provider { id: "p".into(), name: "n".into(), kind, base_url: url.into(), has_key: false, auth_mode: Default::default(), claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None },
            model: Model {
                params_error: None,
                id: "m".into(),
                provider_id: "p".into(),
                model_id: "x".into(),
                display_name: "x".into(),
                vision: false,
                context_window: None,
                params: Default::default(),
            },
            key: None,
            auth,
            server_max_concurrent: None, grok_user: None,
            antigravity: None,
        };
        assert!(native_web_search(&on(ProviderKind::Anthropic, "https://api.anthropic.com/v1", Auth::Key)));
        assert!(native_web_search(&on(ProviderKind::Anthropic, "https://api.anthropic.com/v1", Auth::ClaudeLogin)));
        assert!(native_web_search(&on(ProviderKind::OpenaiResponses, "https://api.openai.com/v1", Auth::Key)));
        assert!(native_web_search(&on(ProviderKind::Gemini, "https://generativelanguage.googleapis.com/v1beta", Auth::Key)));
        assert!(!native_web_search(&on(ProviderKind::Anthropic, "http://localhost:4000/v1", Auth::Key)));
        assert!(!native_web_search(&on(ProviderKind::OpenaiResponses, "http://localhost:11434/v1", Auth::Key)));
        assert!(!native_web_search(&on(ProviderKind::OpenaiChat, "https://api.openai.com/v1", Auth::Key)));
    }

    // --- extra headers and query parameters (pb-20261111-34) ---

    use crate::mesh::keys::{KeyStore, MemKeyStore};

    const HEADER_SECRET: &str = "HDR-SECRET-9f3a";
    const QUERY_SECRET: &str = "QRY-SECRET-77c1";

    fn provider_in_temp_db() -> (crate::db::Db, crate::test_support::TestDir) {
        use super::*;
        let dir = crate::test_support::short_dir("extras");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let p = Provider {
            id: "azure".into(),
            name: "Azure".into(),
            kind: ProviderKind::OpenaiChat,
            base_url: "https://x.openai.azure.com/openai/deployments/d".into(),
            has_key: false,
            auth_mode: AuthMode::ApiKey,
            claude_config_dir: None,
            grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        db.upsert_provider(&p, None).unwrap();
        (db, dir)
    }

    fn entry(name: &str, value: Option<&str>) -> super::ExtraEntry {
        super::ExtraEntry { name: name.into(), value: value.map(str::to_owned) }
    }

    /// Everything in every table of the database, plus the raw files (the write-ahead log can hold
    /// what the tables no longer do), as one string, for "the secret is nowhere in it".
    fn dump(db: &crate::db::Db, dir: &std::path::Path) -> String {
        let mut out = String::new();
        db.with_conn(|c| -> anyhow::Result<()> {
            let tables: Vec<String> = c
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            for t in tables {
                let mut st = c.prepare(&format!("SELECT * FROM \"{t}\""))?;
                let n = st.column_count();
                let rows = st.query_map([], |r| Ok((0..n).map(|i| format!("{:?}", r.get_ref(i))).collect::<Vec<_>>().join("|")))?;
                for row in rows {
                    out.push_str(&format!("{t}: {}\n", row?));
                }
            }
            Ok(())
        })
        .unwrap();
        for f in std::fs::read_dir(dir).unwrap().flatten() {
            out.push_str(&String::from_utf8_lossy(&std::fs::read(f.path()).unwrap_or_default()));
        }
        out
    }

    #[test]
    fn extras_values_go_to_the_keyring_and_nowhere_else() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let keys = MemKeyStore::default();
        set_extras(&db, &keys, "azure", &[entry("api-key", Some(HEADER_SECRET))], &[entry("api-version", Some("2024-10-21")), entry("code", Some(QUERY_SECRET))]).unwrap();
        let loaded = load_extras(&keys, "azure");
        assert_eq!(loaded.headers, vec![("api-key".to_owned(), HEADER_SECRET.to_owned())]);
        assert_eq!(loaded.query.len(), 2);
        assert_eq!(
            db.provider_extra_names("azure").unwrap(),
            crate::db::ExtraNames { headers: vec!["api-key".into()], query: vec!["api-version".into(), "code".into()] }
        );
        let everything = dump(&db, &dir);
        for secret in [HEADER_SECRET, QUERY_SECRET, "2024-10-21"] {
            assert!(!everything.contains(secret), "{secret} is in the database files");
        }
        assert!(everything.contains("api-key"), "the NAME is what Settings lists");
        let shown = format!("{loaded:?}");
        assert!(!shown.contains(HEADER_SECRET) && !shown.contains(QUERY_SECRET), "{shown}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extras_are_not_synced_to_the_mesh() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let keys = MemKeyStore::default();
        set_extras(&db, &keys, "azure", &[entry("api-key", Some(HEADER_SECRET))], &[]).unwrap();
        let table = crate::mesh::sync::TABLES.iter().find(|t| t.name == "providers").unwrap();
        assert!(!table.cols.iter().any(|c| c.contains("extra")), "{:?}", table.cols);
        let secrets = crate::mesh::secrets::local_secrets(&db, &keys).unwrap();
        assert!(!secrets.contains_key(&extras_account("azure")), "{:?}", secrets.keys().collect::<Vec<_>>());
        assert!(!secrets.values().any(|v| v.contains(HEADER_SECRET)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A store whose keyring is unavailable (headless Linux without a Secret Service).
    struct NoKeyring;
    impl KeyStore for NoKeyring {
        fn get(&self, _: &str) -> Option<String> {
            None
        }
        fn set(&self, _: &str, _: &str) -> bool {
            false
        }
        fn delete(&self, _: &str) {}
    }

    #[test]
    fn without_a_keyring_extras_fail_loudly_and_store_nothing() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let e = set_extras(&db, &NoKeyring, "azure", &[entry("api-key", Some(HEADER_SECRET))], &[]).unwrap_err().to_string();
        assert!(e.contains("keyring"), "{e}");
        assert!(db.provider_extra_names("azure").unwrap().is_empty(), "no names saved for values that were not");
        assert!(!dump(&db, &dir).contains(HEADER_SECRET), "no database fallback for a header value");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_blank_value_keeps_the_stored_one_and_an_empty_list_clears() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let keys = MemKeyStore::default();
        set_extras(&db, &keys, "azure", &[entry("api-key", Some(HEADER_SECRET))], &[entry("api-version", Some("v1"))]).unwrap();
        set_extras(&db, &keys, "azure", &[entry("API-KEY", None), entry("x-team", Some("t"))], &[entry("api-version", Some("v2"))]).unwrap();
        let l = load_extras(&keys, "azure");
        assert_eq!(l.headers, vec![("API-KEY".to_owned(), HEADER_SECRET.to_owned()), ("x-team".to_owned(), "t".to_owned())]);
        assert_eq!(l.query, vec![("api-version".to_owned(), "v2".to_owned())]);
        assert!(set_extras(&db, &keys, "azure", &[entry("new", None)], &[]).is_err(), "no value stored under that name");
        set_extras(&db, &keys, "azure", &[], &[]).unwrap();
        assert_eq!(keys.get(&extras_account("azure")), None);
        assert!(db.provider_extra_names("azure").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_names_and_values_are_refused() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let keys = MemKeyStore::default();
        let set = |h: Vec<ExtraEntry>, q: Vec<ExtraEntry>| set_extras(&db, &keys, "azure", &h, &q);
        assert!(set(vec![entry("bad name", Some("v"))], vec![]).is_err(), "space in a header name");
        assert!(set(vec![entry("x-a", Some("v\r\nx-evil: 1"))], vec![]).is_err(), "header injection through a value");
        assert!(set(vec![entry("Content-Type", Some("text/plain"))], vec![]).is_err(), "a header Patchbay sets");
        assert!(set(vec![entry("host", Some("evil"))], vec![]).is_err());
        for name in ["Authorization", "AUTHORIZATION", "Host", "content-TYPE"] {
            assert!(set(vec![entry(name, Some("v"))], vec![]).is_err(), "{name} is set by Patchbay, in any case");
        }
        assert!(set(vec![entry("x-a", Some("1")), entry("X-A", Some("2"))], vec![]).is_err(), "duplicate header, any case");
        assert!(set(vec![], vec![entry("", Some("v"))]).is_err(), "empty query name");
        assert!(set(vec![], vec![entry("k", Some("v")), entry("k", Some("w"))]).is_err(), "duplicate query name");
        assert!(set(vec![entry("x-a", Some(&"v".repeat(5000)))], vec![]).is_err(), "too long");
        assert_eq!(keys.get(&extras_account("azure")), None, "a refused save stores nothing");
        assert!(set(vec![entry("api-key", Some("v"))], vec![]).is_ok(), "Azure's api-key is not reserved");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extras_reach_the_request_config() {
        use super::*;
        let r = Resolved {
            provider: Provider {
                id: "azure".into(),
                name: "Azure".into(),
                kind: ProviderKind::OpenaiChat,
                base_url: "https://x.openai.azure.com/openai/deployments/d".into(),
                has_key: true,
                auth_mode: AuthMode::ApiKey,
                claude_config_dir: None,
                grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model {
                params_error: None,
                id: "m".into(),
                provider_id: "azure".into(),
                model_id: "gpt-x".into(),
                display_name: "GPT".into(),
                vision: false,
                context_window: None,
                params: Default::default(),
            },
            key: Some("the-key".into()),
            extras: Extras { headers: vec![("api-key".into(), HEADER_SECRET.into())], query: vec![("api-version".into(), "2024-10-21".into())] },
            auth: Auth::Key,
            server_max_concurrent: None, grok_user: None,
            antigravity: None,
        };
        let cfg = llm_config(&r).unwrap();
        assert_eq!(cfg.extra_headers, vec![("api-key".to_owned(), HEADER_SECRET.to_owned())]);
        assert_eq!(cfg.extra_query, vec![("api-version".to_owned(), "2024-10-21".to_owned())]);
        let shown = format!("{cfg:?}");
        assert!(!shown.contains(HEADER_SECRET) && !shown.contains("2024-10-21") && !shown.contains("the-key"), "{shown}");
        let none = Resolved { extras: Extras::default(), ..r };
        assert!(llm_config(&none).unwrap().extra_headers.is_empty() && llm_config(&none).unwrap().extra_query.is_empty());
    }

    /// pb-20261206-01: the models cascade with their provider, so a provider that sessions run on is not deleted.
    #[test]
    fn a_provider_that_sessions_use_is_not_deleted_until_they_leave() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        db.upsert_model(&Model {
            id: "m1".into(),
            provider_id: "azure".into(),
            model_id: "gpt".into(),
            display_name: "GPT".into(),
            vision: false,
            context_window: None,
            params: Default::default(),
            params_error: None,
        })
        .unwrap();
        let s = db.create_code_session("/tmp/x", Some("m1"), "patchbay", "default").unwrap();
        let err = delete_provider_with(&db, &NoKeyring, "azure").unwrap_err().to_string();
        assert!(err.contains("1 session (0 archived)"), "{err}");
        assert!(db.get_provider("azure").unwrap().is_some() && db.get_model("m1").unwrap().is_some());
        // An archived session still blocks, and the count says it is archived.
        let s2 = db.create_code_session("/tmp/y", Some("m1"), "patchbay", "default").unwrap();
        db.set_code_session_archived(&s2.id, true).unwrap();
        let err = delete_provider_with(&db, &NoKeyring, "azure").unwrap_err().to_string();
        assert!(err.contains("2 sessions (1 archived)"), "{err}");
        db.update_code_session(&s2.id, None, None, Some("other")).unwrap();
        db.update_code_session(&s.id, None, None, Some("other")).unwrap();
        delete_provider_with(&db, &NoKeyring, "azure").unwrap();
        assert!(db.get_provider("azure").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261203-25: extras are keychain secrets too; a delete that fails is an error and keeps the provider.
    #[test]
    fn extras_that_will_not_leave_the_keychain_fail_clearing_and_deleting_the_provider() {
        // The names carry the process's keychain scope; pin it before the first keychain call (see the mcp test).
        set_keyring_scope(Some("pb-test".into())).unwrap();
        use super::*;
        use crate::secret_vault::{fail_vault_writes_on_this_thread as fail, Os, Raw};
        let (db, dir) = provider_in_temp_db();
        assert!(Keyring.set(&extras_account("azure"), "{\"headers\":[],\"query\":[]}"));
        Os.set(&scoped(&extras_account("azure")), "old-extras").unwrap();
        fail(true);
        let clear = set_extras(&db, &Keyring, "azure", &[], &[]).unwrap_err().to_string();
        let del = delete_provider_with(&db, &Keyring, "azure").unwrap_err().to_string();
        fail(false);
        assert!(clear.starts_with("could not remove from the keychain"), "{clear}");
        assert!(del.starts_with("could not remove from the keychain"), "{del}");
        assert!(db.get_provider("azure").unwrap().is_some(), "the provider stays listed");
        assert_eq!(Os.get(&scoped(&extras_account("azure"))), Ok(Some("old-extras".into())), "the old item stays");
        delete_provider_with(&db, &Keyring, "azure").unwrap();
        assert!(db.get_provider("azure").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deleting_a_provider_removes_its_extras_from_the_keyring() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let keys = MemKeyStore::default();
        set_extras(&db, &keys, "azure", &[entry("api-key", Some(HEADER_SECRET))], &[]).unwrap();
        assert!(keys.get(&extras_account("azure")).is_some());
        delete_provider_with(&db, &keys, "azure").unwrap();
        assert_eq!(keys.get(&extras_account("azure")), None, "the keyring entry is gone with the provider");
        assert!(db.get_provider("azure").unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn antigravity_discovery_posts_v1internal_headers_and_maps_models() {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let body = r#"{"models":{"gemini-3":{"displayName":"Gemini 3","maxTokens":12345},"disabled-model":{"disabled":true,"maxTokens":99},"claude-sonnet":{"displayName":"Claude Sonnet","maxTokens":200000}}}"#;
            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let auth = crate::antigravity_auth::AntigravityAuth {
            access_token: "fixture-token".into(), refresh_token: None, access_expires_at: None,
            account_id: "account@example.test".into(), email: None, client_version: "9.8.7".into(),
        };
        let found = fetch_antigravity_models(&format!("http://127.0.0.1:{port}"), &auth, &Extras::default()).await.unwrap();
        assert_eq!(found.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["claude-sonnet", "gemini-3"]);
        assert_eq!(found[1].context_window, Some(12345));
        let seen = server.await.unwrap();
        assert!(seen.starts_with("POST /v1internal:fetchAvailableModels "), "{seen}");
        let lower = seen.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer fixture-token"), "{seen}");
        assert!(lower.contains("user-agent: antigravity/cli/9.8.7"), "{seen}");
        assert!(lower.contains("x-goog-api-client: google-cloud-sdk vscode_cloudshelleditor/0.1"), "{seen}");
        assert!(lower.contains("client-metadata: {\"idetype\":\"antigravity\",\"platform\":\"platform_unspecified\",\"plugintype\":\"gemini\"}"), "{seen}");
        assert!(seen.ends_with("{}"), "{seen}");
    }

    #[tokio::test]
    async fn model_discovery_carries_the_extras() {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let body = r#"{"data":[{"id":"gpt-x"}]}"#;
            let _ = sock
                .write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                .await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let extras = Extras {
            headers: vec![("api-key".into(), HEADER_SECRET.into())],
            query: vec![("api-version".into(), "2024-10-21".into())],
        };
        let found = discover_models_for(&ProviderKind::OpenaiChat, &format!("http://127.0.0.1:{port}/openai"), None, Auth::Key, None, &extras)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        let seen = server.await.unwrap();
        assert!(seen.starts_with("GET /openai/models?api-version=2024-10-21 "), "{seen}");
        assert!(seen.to_ascii_lowercase().contains(&format!("api-key: {}", HEADER_SECRET.to_ascii_lowercase())), "{seen}");
    }

    #[tokio::test]
    async fn a_failed_discovery_does_not_print_the_extra_query_values() {
        use super::*;
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let extras = Extras { headers: vec![], query: vec![("code".into(), QUERY_SECRET.into())] };
        let err = discover_models_for(&ProviderKind::OpenaiChat, &format!("http://127.0.0.1:{port}/v1"), None, Auth::Key, None, &extras)
            .await
            .unwrap_err();
        let shown = format!("{err:#} {err:?}");
        assert!(!shown.contains(QUERY_SECRET) && !shown.contains("code="), "{shown}");
        assert!(shown.contains("127.0.0.1"), "still names the host: {shown}");
    }


    #[test]
    fn reserved_headers_follow_the_providers_kind() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        for (id, kind) in [("anth", ProviderKind::Anthropic), ("gem", ProviderKind::Gemini)] {
            let p = Provider {
                id: id.into(),
                name: id.into(),
                kind,
                base_url: "https://h/v1".into(),
                has_key: false,
                auth_mode: AuthMode::ApiKey,
                claude_config_dir: None,
                grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            };
            db.upsert_provider(&p, None).unwrap();
        }
        let keys = MemKeyStore::default();
        let refused = |id: &str, name: &str| set_extras(&db, &keys, id, &[entry(name, Some("v"))], &[]).is_err();
        // Anthropic sends x-api-key and anthropic-* itself.
        for name in ["x-api-key", "X-API-KEY", "anthropic-beta", "Anthropic-Version", "authorization"] {
            assert!(refused("anth", name), "{name} on an Anthropic provider");
        }
        // Gemini sends x-goog-api-key itself.
        assert!(refused("gem", "X-Goog-Api-Key"));
        assert!(refused("gem", "Authorization"));
        // An OpenAI-compatible provider (Azure) gets only a bearer from its auth mode, so Azure's
        // `api-key` and a gateway's `x-api-key` are usable, and are the only way they get sent.
        assert!(!refused("azure", "api-key"), "Azure's api-key must stay possible");
        assert!(!refused("azure", "x-api-key"));
        assert!(refused("azure", "Authorization"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extras_that_cannot_be_read_from_the_keyring_refuse_the_request() {
        use super::*;
        let (db, dir) = provider_in_temp_db();
        let keys = MemKeyStore::default();
        // No names stored: nothing to read, nothing required.
        assert_eq!(required_extras(&db, &keys, "azure").unwrap(), Extras::default());
        set_extras(&db, &keys, "azure", &[entry("api-key", Some(HEADER_SECRET))], &[]).unwrap();
        assert_eq!(required_extras(&db, &keys, "azure").unwrap().headers.len(), 1);
        // Names stored but the keyring holds nothing (unreadable, or another machine's keyring).
        let empty = MemKeyStore::default();
        let e = required_extras(&db, &empty, "azure").unwrap_err().to_string();
        assert_eq!(e, "provider headers could not be read from keyring");
        // Names stored and the keyring entry is garbage.
        let garbled = MemKeyStore::default();
        garbled.set(&extras_account("azure"), &format!("{{not json {HEADER_SECRET}"));
        let e = required_extras(&db, &garbled, "azure").unwrap_err().to_string();
        assert_eq!(e, "provider headers could not be read from keyring", "the stored text is never echoed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    fn azure_resolved(base_url: &str, extras: Extras) -> Resolved {
        use super::*;
        Resolved {
            provider: Provider {
                id: "azure".into(),
                name: "Azure".into(),
                kind: ProviderKind::OpenaiChat,
                base_url: base_url.into(),
                has_key: true,
                auth_mode: AuthMode::ApiKey,
                claude_config_dir: None,
                grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model {
                params_error: None,
                id: "m".into(),
                provider_id: "azure".into(),
                model_id: "gpt-x".into(),
                display_name: "GPT".into(),
                vision: false,
                context_window: None,
                params: Default::default(),
            },
            key: Some("the-key".into()),
            extras,
            auth: Auth::Key,
            server_max_concurrent: None, grok_user: None,
            antigravity: None,
        }
    }

    #[test]
    fn request_config_revalidates_model_params_even_without_a_catalog_read() {
        use super::*;
        let mut resolved = azure_resolved("http://127.0.0.1:1/v1", Extras::default());
        resolved.model.params.max_concurrent = Some(0);
        let error = llm_config(&resolved).err().expect("invalid params must never become Config");
        assert!(error.to_string().contains("GPT") && error.to_string().contains("concurrent requests"));
        resolved.model.params.max_concurrent = Some(2);
        resolved.model.params.extra_body = Some(serde_json::from_value(serde_json::json!({"instructions": "user choice"})).unwrap());
        // Wire-specific validation must be based on the provider used for this request.
        resolved.provider.kind = ProviderKind::OpenaiResponses;
        assert!(llm_config(&resolved).err().expect("Responses owns instructions").to_string().contains("instructions"));
        resolved.model.params.extra_body = None;
        assert_eq!(llm_config(&resolved).unwrap().max_concurrent, Some(2));
    }

    #[test]
    fn server_limits_include_unused_configured_models_and_follow_catalog_edits() {
        use super::*;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        for (id, base) in [
            ("one", "HTTP://CATALOG-LIMIT.LOCAL:80/v1/"),
            ("two", "http://catalog-limit.local/v1"),
            ("unlimited", "http://catalog-limit.local:80/v1///"),
            ("other", "http://other-catalog-limit.local/v1"),
        ] {
            let provider = Provider {
                id: id.into(), name: id.into(), kind: ProviderKind::OpenaiChat,
                base_url: base.into(), has_key: false, auth_mode: AuthMode::ApiKey,
                claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            };
            db.upsert_provider(&provider, None).unwrap();
            db.upsert_model(&Model {
                id: id.into(), provider_id: id.into(), model_id: id.into(), display_name: id.into(),
                vision: false, context_window: None, params_error: None,
                params: crate::db::ModelParams {
                    max_concurrent: match id { "one" | "other" => Some(1), "two" => Some(2), _ => None },
                    ..Default::default()
                },
            }).unwrap();
        }
        // The strict model is never resolved or made into a Client. It still limits both peers.
        for id in ["two", "unlimited"] {
            let resolved = resolve(&db, id).unwrap();
            assert_eq!(llm_config(&resolved).unwrap().max_concurrent, Some(1), "unused configured model must set server minimum");
            assert_eq!(resolved.model.params.max_concurrent, if id == "two" { Some(2) } else { None }, "the model's own setting stays unchanged");
        }
        let mut strict = db.get_model("one").unwrap().unwrap();
        strict.params.max_concurrent = Some(3);
        db.upsert_model(&strict).unwrap();
        assert_eq!(llm_config(&resolve(&db, "unlimited").unwrap()).unwrap().max_concurrent, Some(2), "raising a cap must re-read the catalog");
        db.delete_model("two").unwrap();
        assert_eq!(llm_config(&resolve(&db, "unlimited").unwrap()).unwrap().max_concurrent, Some(3));
        db.delete_model("one").unwrap();
        assert_eq!(llm_config(&resolve(&db, "unlimited").unwrap()).unwrap().max_concurrent, None, "another server must not constrain this one");
        assert_eq!(llm_config(&resolve(&db, "other").unwrap()).unwrap().max_concurrent, Some(1));
    }

    #[test]
    fn cloud_server_limits_minimum_is_within_provider_only() {
        use super::*;
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        for id in ["cloud-a", "cloud-b"] {
            db.upsert_provider(&Provider {
                id: id.into(), name: id.into(), kind: ProviderKind::OpenaiChat,
                base_url: "https://cloud-catalog.test/v1".into(), has_key: false,
                auth_mode: AuthMode::ApiKey, claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            }, None).unwrap();
        }
        for (id, provider, limit) in [("strict", "cloud-a", Some(1)), ("unlimited", "cloud-a", None), ("other", "cloud-b", Some(2))] {
            db.upsert_model(&Model {
                id: id.into(), provider_id: provider.into(), model_id: id.into(), display_name: id.into(),
                vision: false, context_window: None, params_error: None,
                params: crate::db::ModelParams { max_concurrent: limit, ..Default::default() },
            }).unwrap();
        }
        let a = llm_config(&resolve(&db, "unlimited").unwrap()).unwrap();
        let b = llm_config(&resolve(&db, "other").unwrap()).unwrap();
        assert_eq!(a.max_concurrent, Some(1), "unused model contributes within its cloud provider");
        assert_eq!(b.max_concurrent, Some(2), "other cloud provider must not inherit the stricter limit");
        assert_eq!(a.concurrency_scope.as_deref(), Some("cloud-a"));
        assert_eq!(b.concurrency_scope.as_deref(), Some("cloud-b"));
        let mut strict = db.get_model("strict").unwrap().unwrap();
        strict.params.max_concurrent = Some(3);
        db.upsert_model(&strict).unwrap();
        assert_eq!(llm_config(&resolve(&db, "unlimited").unwrap()).unwrap().max_concurrent, Some(3));
        assert_eq!(llm_config(&resolve(&db, "other").unwrap()).unwrap().max_concurrent, Some(2));
    }

    /// The error text of a failed call goes to `messages.error` (a synced column: chat.rs stores
    /// `e.to_string()`), to the session request log (`ReqRec.error` is `e.message`) and to tracing.
    /// None of them may carry an extra query value, on a refused connection or on an HTTP error.
    #[tokio::test]
    async fn query_values_stay_out_of_error_text_and_tracing_on_a_refused_connection_and_a_401() {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let logs = LogBuf::default();
        let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).with_max_level(tracing::Level::TRACE).finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let refused_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"message":"Access denied due to invalid subscription key."}}"#;
            let _ = sock
                .write_all(format!("HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes())
                .await;
        });

        for (label, port, status) in [("refused", refused_port, None), ("401", live_port, Some(401u16))] {
            let extras = Extras {
                headers: vec![("api-key".into(), HEADER_SECRET.into())],
                query: vec![("code".into(), QUERY_SECRET.into())],
            };
            let mut cfg = llm_config(&azure_resolved(&format!("http://127.0.0.1:{port}/openai/deployments/d"), extras)).unwrap();
            cfg.max_retries = if status.is_none() { 1 } else { 0 };
            let debug_of_config = format!("{cfg:?}");
            let req = patchbay_llm::Request { messages: vec![patchbay_llm::Message::user("hi")], ..Default::default() };
            let reasons = std::sync::Mutex::new(Vec::<String>::new());
            let err = patchbay_llm::Client::new(cfg)
                .complete(&req, &tokio_util::sync::CancellationToken::new(), |e| {
                    if let patchbay_llm::Event::Retrying { reason, .. } = e {
                        reasons.lock().unwrap().push(reason);
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.status, status, "{label}: {err}");
            let stored_in_messages_error = err.to_string();
            tracing::warn!("title generation failed: {err}");
            let mut texts = vec![stored_in_messages_error, err.message.clone(), format!("{err:?}"), debug_of_config];
            texts.extend(reasons.into_inner().unwrap());
            for t in &texts {
                for secret in [QUERY_SECRET, HEADER_SECRET, "code="] {
                    assert!(!t.contains(secret), "{label}: {secret} leaked into: {t}");
                }
            }
            if status.is_none() {
                assert!(texts[0].contains("127.0.0.1"), "still names the host: {}", texts[0]);
            }
        }
        let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(logged.contains("title generation failed"), "the log capture works: {logged}");
        for secret in [QUERY_SECRET, HEADER_SECRET, "code="] {
            assert!(!logged.contains(secret), "{secret} reached tracing: {logged}");
        }
    }


    #[test]
    fn a_second_different_scope_is_an_error_not_a_silent_keep_of_the_first() {
        let cell = std::sync::OnceLock::new();
        super::set_scope_in(&cell, Some("aa11".into())).unwrap();
        super::set_scope_in(&cell, Some("aa11".into())).expect("the same scope again is fine");
        let e = super::set_scope_in(&cell, Some("bb22".into())).unwrap_err().to_string();
        assert!(e.contains("aa11") && e.contains("bb22"), "{e}");
        assert!(super::set_scope_in(&cell, None).is_err(), "the default folder after a scoped one is a mismatch too");
        assert_eq!(cell.get(), Some(&Some("aa11".to_owned())), "the first scope stays");
    }

    #[test]
    fn a_scoped_instance_gets_its_own_provider_names_but_the_default_keeps_the_old_ones() {
        // The default folder (no scope) keeps the names existing installs use.
        assert_eq!(scoped_with(None, "prov-1"), "prov-1");
        // Any other folder (a scratch build, `patchbayd --data-dir`) never reads or overwrites them.
        let a = scoped_with(Some("aa11"), "prov-1");
        assert_eq!(a, "prov-1#aa11");
        assert_ne!(a, scoped_with(Some("bb22"), "prov-1"));
        // MCP and web-search secrets are scoped the same way.
        assert_eq!(scoped_with(Some("aa11"), super::WEB_SEARCH_ACCOUNT), "web-search.brave#aa11");
        // `mesh:` accounts arrive already scoped by OsKeyStore; scoping twice would orphan them.
        assert_eq!(scoped_with(Some("aa11"), "mesh:passphrase#aa11"), "mesh:passphrase#aa11");
    }

    /// The combined item is per data folder: a non-default folder gets its own, and the live app's
    /// name (`secrets-v1`) is never written by it. (Tests use an in-memory keychain, so this is
    /// checked on the names; `scratch_rig.py` removes every item ending in `#<scope>`.)
    #[test]
    fn a_migration_marker_copied_from_another_data_folder_does_not_count() {
        let (db, dir) = db_with_provider("prov-1");
        let mine = scoped_with(Some("aa11"), crate::secret_vault::VAULT);
        assert!(!super::vault_migrated(&db, &mine), "nothing recorded yet");
        db.set_setting(super::VAULT_MIGRATED, &mine).unwrap();
        assert!(super::vault_migrated(&db, &mine));
        assert!(!super::vault_migrated(&db, &scoped_with(Some("bb22"), crate::secret_vault::VAULT)), "another scope's marker");
        assert!(!super::vault_migrated(&db, &scoped_with(None, crate::secret_vault::VAULT)), "the default folder's name");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_combined_item_is_named_per_data_folder() {
        assert_eq!(scoped_with(None, crate::secret_vault::VAULT), "secrets-v1");
        assert_eq!(scoped_with(Some("aa11"), crate::secret_vault::VAULT), "secrets-v1#aa11");
        assert_ne!(scoped_with(Some("aa11"), crate::secret_vault::VAULT), scoped_with(Some("bb22"), crate::secret_vault::VAULT));
    }

    use std::cell::RefCell;
    use std::collections::HashMap;

    /// A fake keychain keyed by raw account name, counting reads.
    struct Fake {
        map: RefCell<HashMap<String, String>>,
        reads: RefCell<Vec<String>>,
    }
    impl Fake {
        fn with(entries: &[(&str, &str)]) -> Self {
            Self {
                map: RefCell::new(entries.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()),
                reads: RefCell::default(),
            }
        }
        fn get(&self, a: &str) -> Option<String> {
            self.reads.borrow_mut().push(a.to_owned());
            self.map.borrow().get(a).cloned()
        }
        fn try_get(&self, a: &str) -> Result<Option<String>, String> {
            Ok(self.get(a))
        }
        fn set(&self, a: &str, v: &str) -> bool {
            self.map.borrow_mut().insert(a.to_owned(), v.to_owned());
            true
        }
        fn copy(&self, db: &crate::db::Db, scope: Option<&str>) -> usize {
            super::copy_unscoped_with(db, scope, &|a| self.try_get(a), &|a, v| self.set(a, v))
        }
    }

    fn db_with_provider(id: &str) -> (crate::db::Db, crate::test_support::TestDir) {
        let dir = crate::test_support::TestDir::new("pb", "copy");
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::Db::open(&dir.join("db.sqlite")).unwrap();
        let p = crate::db::Provider {
            id: id.to_owned(),
            name: "p".into(),
            kind: crate::db::ProviderKind::Anthropic,
            base_url: "https://example.invalid".into(),
            has_key: false,
            auth_mode: Default::default(),
            claude_config_dir: None,
            grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        db.upsert_provider(&p, None).unwrap();
        (db, dir)
    }

    #[test]
    fn the_migration_lists_what_the_database_refers_to_and_the_mesh_secrets_under_the_scope() {
        let (db, dir) = db_with_provider("prov-1");
        let default = super::old_item_accounts(&db, None).unwrap();
        for a in ["prov-1", "extras:prov-1", "mesh:passphrase", "mesh:data_key"] {
            assert!(default.contains(&a.to_owned()), "{a} in {default:?}");
        }
        let scoped = super::old_item_accounts(&db, Some("s1")).unwrap();
        for a in ["prov-1#s1", "extras:prov-1#s1", "mesh:passphrase#s1", "mesh:data_key#s1"] {
            assert!(scoped.contains(&a.to_owned()), "{a} in {scoped:?}");
        }
        assert!(!scoped.contains(&"prov-1".to_owned()), "another scope's names are never touched");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_mcp_server_whose_config_does_not_parse_stops_the_migration_inventory() {
        let (db, dir) = db_with_provider("prov-1");
        db.upsert_mcp_server(&crate::db::McpServer { id: "m1".into(), name: "m".into(), enabled: true, config: serde_json::json!("not a config") }).unwrap();
        assert!(super::old_item_accounts(&db, None).is_err(), "a secret could be left behind unseen");
        assert!(super::referenced_accounts(&db, false).is_ok(), "the copy still skips it");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261203-25: a keychain that refuses the combined item's write must not look like a removal.
    #[test]
    fn removing_a_key_reports_a_keychain_that_will_not_commit_and_keeps_the_old_item() {
        // The names carry the process's keychain scope; pin it before the first keychain call (see the mcp test).
        super::set_keyring_scope(Some("pb-test".into())).unwrap();
        use crate::secret_vault::{fail_vault_writes_on_this_thread as fail, Os, Raw};
        let (db, dir) = db_with_provider("prov-nodel");
        assert!(super::keyring_set("prov-nodel", "sk-keep"));
        super::set_web_search_key(&db, "brave-keep").unwrap();
        // An old per-account item for each, as an install before the combined item has.
        Os.set(&super::scoped("prov-nodel"), "sk-old").unwrap();
        Os.set(&super::scoped(super::WEB_SEARCH_ACCOUNT), "brave-old").unwrap();
        fail(true);
        let err = super::delete_key("prov-nodel").into_result().unwrap_err().to_string();
        let web = super::clear_web_search_key(&db).unwrap_err().to_string();
        fail(false);
        assert!(err.starts_with("could not remove from the keychain"), "{err}");
        assert!(web.starts_with("could not remove from the keychain"), "{web}");
        assert!(!err.contains("sk-") && !web.contains("brave-"), "no secret in the message");
        assert_eq!(Os.get(&super::scoped("prov-nodel")), Ok(Some("sk-old".into())), "the old item stays");
        assert_eq!(Os.get(&super::scoped(super::WEB_SEARCH_ACCOUNT)), Ok(Some("brave-old".into())));
        assert_eq!(super::load_key("prov-nodel", None).as_deref(), Some("sk-keep"), "still stored");
        // With the keychain back, the same removal succeeds and the key is gone.
        super::clear_web_search_key(&db).unwrap();
        assert_eq!(super::delete_key("prov-nodel"), super::Deleted::Removed);
        assert_eq!(super::load_key("prov-nodel", None), None);
        assert_eq!(super::web_search_key(&db).map(|k| k.1).filter(|s| *s == "keychain"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn provider_keys_go_through_the_combined_item() {
        super::set_keyring_scope(Some("pb-test".into())).unwrap(); // the names carry the process scope; pin it first
        let (db, dir) = db_with_provider("prov-vault");
        let p = db.list_providers().unwrap().remove(0).0;
        super::store_key(&db, &p, "sk-vault").unwrap();
        assert_eq!(super::load_key("prov-vault", None).as_deref(), Some("sk-vault"));
        assert!(db.list_providers().unwrap()[0].1.is_none(), "not stored inline when the keychain took it");
        assert_eq!(super::delete_key("prov-vault"), super::Deleted::Removed);
        assert_eq!(super::load_key("prov-vault", None), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_referenced_unscoped_key_is_copied_to_the_scoped_name_and_the_original_stays() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("prov-1", "sk-old"), ("extras:prov-1", "{\"api-key\":\"x\"}")]);
        assert_eq!(kc.copy(&db, Some("s1")), 2);
        assert_eq!(kc.get("prov-1#s1").as_deref(), Some("sk-old"), "found under the scoped name");
        assert_eq!(kc.get("extras:prov-1#s1").as_deref(), Some("{\"api-key\":\"x\"}"));
        assert_eq!(kc.get("prov-1").as_deref(), Some("sk-old"), "the original is never deleted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreferenced_unscoped_entry_is_never_read_and_a_scoped_one_is_never_overwritten() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("other-app-id", "secret"), ("prov-1", "sk-old"), ("prov-1#s1", "sk-new")]);
        kc.copy(&db, Some("s1"));
        let reads = kc.reads.borrow().clone();
        assert!(!reads.iter().any(|r| r.starts_with("other-app-id")), "read an account this database does not refer to: {reads:?}");
        assert_eq!(kc.map.borrow()["prov-1#s1"], "sk-new", "an existing scoped entry wins");
        assert!(!reads.contains(&"prov-1".to_owned()), "no unscoped read when the scoped entry exists");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_copy_runs_once_per_instance() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("prov-1", "sk-old")]);
        assert_eq!(kc.copy(&db, Some("s1")), 1);
        kc.map.borrow_mut().remove("prov-1#s1");
        kc.reads.borrow_mut().clear();
        assert_eq!(kc.copy(&db, Some("s1")), 0, "a second start does not copy again");
        assert!(kc.reads.borrow().is_empty(), "and does not touch the keychain");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_default_folder_is_untouched() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("prov-1", "sk-old")]);
        assert_eq!(kc.copy(&db, None), 0);
        assert!(kc.reads.borrow().is_empty());
        assert_eq!(kc.map.borrow().len(), 1, "nothing written");
        assert!(db.get_setting(super::COPIED_SETTING).unwrap().is_none(), "and nothing recorded");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_copy_is_retried_at_the_next_start() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("prov-1", "sk-old")]);
        assert_eq!(super::copy_unscoped_with(&db, Some("s1"), &|a| kc.try_get(a), &|_, _| false), 0);
        assert_eq!(kc.copy(&db, Some("s1")), 1, "not recorded after a failure");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_keychain_entry_is_never_overwritten_and_is_retried() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("prov-1", "sk-old"), ("prov-1#s1", "sk-new")]);
        // The scoped entry cannot be read right now (a denied prompt): it must not look missing.
        let denied = |a: &str| if a == "prov-1#s1" { Err("denied".to_owned()) } else { kc.try_get(a) };
        assert_eq!(super::copy_unscoped_with(&db, Some("s1"), &denied, &|a, v| kc.set(a, v)), 0);
        assert_eq!(kc.map.borrow()["prov-1#s1"], "sk-new", "not overwritten");
        // The unscoped one cannot be read: not recorded as done either.
        let (db2, dir2) = db_with_provider("prov-2");
        let kc2 = Fake::with(&[("prov-2", "sk-old")]);
        let denied2 = |a: &str| if a == "prov-2" { Err("denied".to_owned()) } else { kc2.try_get(a) };
        assert_eq!(super::copy_unscoped_with(&db2, Some("s1"), &denied2, &|a, v| kc2.set(a, v)), 0);
        assert_eq!(kc2.copy(&db2, Some("s1")), 1, "retried at the next start, and copied once readable");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn mcp_secrets_and_the_web_search_key_are_referenced_only_when_the_database_says_so() {
        let (db, dir) = db_with_provider("prov-1");
        let kc = Fake::with(&[("web-search.brave", "bk"), ("mcp:srv-1:env:TOKEN", "t"), ("mcp:srv-1:env:PLAIN", "p")]);
        assert_eq!(kc.copy(&db, Some("s1")), 0, "no web-search setting, no MCP server: neither is looked at");
        assert!(!kc.reads.borrow().iter().any(|r| r.starts_with("web-search.brave") || r.starts_with("mcp:")));
        // (That run was recorded as done, as designed; a fresh database now says it has both.)
        let (db, dir2) = db_with_provider("prov-1");
        db.set_setting(super::WEB_SEARCH_INLINE, "").unwrap();
        let cfg = crate::code::mcp::McpConfig {
            transport: "stdio".into(),
            command: "x".into(),
            env: vec![
                crate::code::mcp::KeyValue { name: "TOKEN".into(), value: String::new(), secret: true, stored: true },
                crate::code::mcp::KeyValue { name: "PLAIN".into(), value: "p".into(), secret: false, stored: false },
            ],
            ..Default::default()
        };
        db.upsert_mcp_server(&crate::db::McpServer {
            id: "srv-1".into(),
            name: "s".into(),
            enabled: true,
            config: serde_json::to_value(&cfg).unwrap(),
        })
        .unwrap();
        assert_eq!(kc.copy(&db, Some("s1")), 2);
        assert_eq!(kc.map.borrow()["web-search.brave#s1"], "bk");
        assert_eq!(kc.map.borrow()["mcp:srv-1:env:TOKEN#s1"], "t");
        assert!(!kc.map.borrow().contains_key("mcp:srv-1:env:PLAIN#s1"), "a non-secret value is not a keychain account");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }
}

#[cfg(test)]
mod anthropic_profile_tests {
    use super::*;

    const SENTINEL: &str = "sk-ant-oat01-SENTINEL-DO-NOT-LEAK";

    fn resolved(base_url: &str, key: Option<&str>) -> Resolved {
        Resolved {
            extras: Extras::default(),
            provider: Provider {
                id: "p".into(), name: "Defense".into(), kind: ProviderKind::Anthropic, base_url: base_url.into(), has_key: false,
                auth_mode: AuthMode::AnthropicProfile, claude_config_dir: None, grok_home: None, gemini_home: None,
                anthropic_config_dir: None, anthropic_profile: Some("defense".into()),
            },
            model: Model { params_error: None, id: "m".into(), provider_id: "p".into(), model_id: "claude-x".into(), display_name: "x".into(), vision: false, context_window: None, params: Default::default() },
            key: key.map(str::to_owned),
            auth: Auth::AnthropicProfile,
            server_max_concurrent: None,
            grok_user: None,
            antigravity: None,
        }
    }

    #[test]
    fn an_ant_token_is_a_plain_bearer_with_no_oauth_beta_and_no_workspace_header() {
        let cfg = llm_config(&resolved("https://api.anthropic.com/v1", Some(SENTINEL))).unwrap();
        assert!(matches!(cfg.auth, AuthScheme::Bearer));
        assert!(!cfg.extra_headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("anthropic-beta") || n.eq_ignore_ascii_case("anthropic-workspace-id")), "{:?}", cfg.extra_headers);
    }

    #[test]
    fn the_bearer_is_never_attached_for_another_host_even_if_the_token_is_already_set() {
        // A base URL changed after save (edit, mesh sync) is caught where the bearer is attached.
        for bad in ["http://api.anthropic.com/v1", "https://proxy.example/v1", "https://api.anthropic.com.evil.example/v1"] {
            let e = llm_config(&resolved(bad, Some(SENTINEL))).unwrap_err().to_string();
            assert!(e.contains("https://api.anthropic.com"), "{bad}: {e}");
            assert!(!e.contains(SENTINEL));
        }
    }

    #[tokio::test]
    async fn the_token_is_not_asked_for_when_the_base_url_was_changed_after_save() {
        let mut r = resolved("https://proxy.example/v1", None);
        let e = ensure_token(&mut r).await.unwrap_err().to_string();
        assert!(e.contains("https://api.anthropic.com"), "{e}");
        assert!(r.key.is_none(), "no token may be read for a refused host");
    }

    #[tokio::test]
    async fn discovery_refuses_the_bearer_for_another_host() {
        let e = discover_models_for(&ProviderKind::Anthropic, "https://proxy.example/v1", Some(SENTINEL), Auth::AnthropicProfile, None, &Extras::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("https://api.anthropic.com") && !e.contains(SENTINEL), "{e}");
    }

    #[test]
    fn a_stored_key_is_never_used_for_an_anthropic_profile() {
        let (db, _dir) = {
            let d = crate::test_support::TestDir::new("pb", "apkey");
            std::fs::create_dir_all(&d).unwrap();
            (crate::db::Db::open(&d.join("db.sqlite")).unwrap(), d)
        };
        let r = resolved("https://api.anthropic.com/v1", None);
        db.upsert_provider(&r.provider, Some("stored-api-key")).unwrap();
        db.upsert_model(&r.model).unwrap();
        let got = resolve(&db, "m").unwrap();
        assert!(got.key.is_none(), "no key fallback");
        assert_eq!(got.auth, Auth::AnthropicProfile);
    }

    #[test]
    fn a_401_drops_the_remembered_ant_token_for_that_profile_only() {
        let mut r = resolved("https://api.anthropic.com/v1", None);
        r.provider.anthropic_profile = Some("hook-p".into());
        crate::anthropic_profile::test_seed(None, "hook-p");
        crate::anthropic_profile::test_seed(None, "hook-other");
        let hook = unauthorized_hook(&r).expect("an Anthropic profile gets the hook");
        assert!(crate::anthropic_profile::test_remembered(None, "hook-p"));
        hook();
        assert!(!crate::anthropic_profile::test_remembered(None, "hook-p"), "the refused token must be dropped");
        assert!(crate::anthropic_profile::test_remembered(None, "hook-other"), "another profile's token stays");
        r.auth = Auth::Key;
        assert!(unauthorized_hook(&r).is_none());
    }

    #[test]
    fn the_token_does_not_show_in_debug_output() {
        let r = resolved("https://api.anthropic.com/v1", Some(SENTINEL));
        let cfg = llm_config(&r).unwrap();
        for shown in [format!("{cfg:?}"), format!("{:?}", r.provider), format!("{:?}", r.extras)] {
            assert!(!shown.contains(SENTINEL), "{shown}");
        }
    }
}

#[cfg(test)]
mod sign_in_host_tests {
    use super::*;

    const SIGN_INS: [(Auth, AuthMode, &str, &str); 2] = [
        (Auth::ClaudeLogin, AuthMode::ClaudeLogin, "A Claude sign-in", "api.anthropic.com"),
        (Auth::GrokLogin, AuthMode::GrokLogin, "A Grok sign-in", "cli-chat-proxy.grok.com"),
    ];

    fn resolved(auth: Auth, mode: AuthMode, base_url: &str, home: &str, key: Option<&str>) -> Resolved {
        Resolved {
            extras: Extras::default(),
            provider: Provider {
                id: "p".into(), name: "n".into(), base_url: base_url.into(), has_key: false, auth_mode: mode,
                kind: if auth == Auth::GrokLogin { ProviderKind::OpenaiResponses } else { ProviderKind::Anthropic },
                claude_config_dir: Some(home.into()), grok_home: Some(home.into()), gemini_home: None,
                anthropic_config_dir: None, anthropic_profile: None,
            },
            model: Model { params_error: None, id: "m".into(), provider_id: "p".into(), model_id: "x".into(), display_name: "x".into(), vision: false, context_window: None, params: Default::default() },
            key: key.map(str::to_owned),
            auth,
            server_max_concurrent: None,
            grok_user: None,
            antigravity: None,
        }
    }

    #[test]
    fn a_sign_in_may_only_use_the_providers_own_host() {
        for (auth, _, sign_in, host) in SIGN_INS {
            let upper = host.to_uppercase();
            for ok in [
                format!("https://{host}"), format!("https://{host}/"), format!("https://{host}/v1"), format!("https://{host}/v1/"),
                format!("https://{host}:443/v1"), format!("https://{upper}/v1"), format!(" https://{host}/v1 "),
            ] {
                assert!(check_sign_in_host(auth, &ok).is_ok(), "{ok}");
            }
            for bad in [
                format!("http://{host}/v1"), "https://proxy.example/v1".into(), format!("https://{host}.proxy.example/v1"),
                format!("https://proxy-{host}/v1"), format!("https://proxy.example/{host}"), format!("https://{host}@proxy.example"),
                format!("https://USECRET:PSECRET@{host}/v1?k=QSECRET"), format!("https://USECRET@{host}"), format!("https://{host}:8443/v1"),
                format!("https://{host}./v1"), format!("https://{host}\\@proxy.example"), format!("https://{host}/\tv1"),
                format!("https://{host}/v1?k=QSECRET"), format!("https://{host}?"), format!("https://{host}/v1#FSECRET"), format!("https://{host}/v1#"),
                "http://127.0.0.1:9/v1".into(), "https://localhost/v1".into(), "https://[::1]/v1".into(), host.into(), String::new(),
            ] {
                let e = check_sign_in_host(auth, &bad).expect_err(&bad).to_string();
                assert_eq!(e, format!("{sign_in} may only be used with https://{host}; to use another server, add an API-key provider for it."), "{bad}");
            }
        }
        assert!(check_sign_in_host(Auth::Key, "http://127.0.0.1:9/v1").is_ok(), "an API-key provider uses any server");
    }

    /// The sign-in is not read for another host: these directories hold none, and the error is not about that.
    #[tokio::test]
    async fn another_host_is_refused_before_the_sign_in_is_read() {
        let dir = crate::test_support::TestDir::new("pb", "sign-in-host");
        let home = dir.join("no-login").to_string_lossy().into_owned();
        for (auth, mode, sign_in, _) in SIGN_INS {
            let mut r = resolved(auth, mode, "https://proxy.example/v1", &home, None);
            let e = ensure_token(&mut r).await.unwrap_err().to_string();
            assert!(e.starts_with(&format!("{sign_in} may only be used with https://")), "{e}");
            assert!(r.key.is_none() && r.grok_user.is_none());
        }
        // The same for a Google sign-in's model list.
        let e = discover_antigravity_models("https://proxy.example", Some(&home), &Extras::default()).await.unwrap_err().to_string();
        assert!(e.contains("Antigravity login refused"), "{e}");
    }

    /// Where the bearer is attached the host is checked again, even with the token already set.
    #[tokio::test]
    async fn a_token_already_read_is_not_attached_for_another_host() {
        let (base, first, _) = crate::test_support::redirect_trap(302).await;
        for (auth, mode, sign_in, _) in SIGN_INS {
            let r = resolved(auth, mode, &base, "/nonexistent", Some("TSECRET"));
            let e = llm_config(&r).unwrap_err().to_string();
            assert!(e.starts_with(sign_in) && !e.contains("TSECRET"), "{e}");
            let e = discover_models_for(&r.provider.kind, &base, Some("TSECRET"), auth, None, &Extras::default()).await.unwrap_err().to_string();
            assert!(e.starts_with(sign_in) && !e.contains("TSECRET"), "{e}");
        }
        assert_eq!(first.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing is sent");
    }
}
