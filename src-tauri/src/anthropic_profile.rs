//! Anthropic profiles: the Console OAuth sign-in that `ant auth login` (the Claude Platform CLI) and Claude Code's
//! keyless Console sign-in store, for workspaces that allow no API keys (a Cyber Verification Program grant, for one).
//!
//! A profile lives in an Anthropic config directory (`$ANTHROPIC_CONFIG_DIR`, else `~/.config/anthropic`):
//! `configs/<profile>.json` names the OAuth client, organization and workspace, and `credentials/<profile>.json`
//! holds a short-lived access token (`sk-ant-oat01-`), its expiry in epoch seconds, and a refresh token. The
//! token works only for the profile's workspace, sent as `Authorization: Bearer` with the `oauth-2025-04-20` beta
//! and an `anthropic-workspace-id` header. Refreshing follows Anthropic's SDKs: a `refresh_token` grant to
//! `<base_url>/v1/oauth/token` with the profile's client id, the rotated tokens written back in place so `ant` and
//! Claude Code stay signed in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

/// The `anthropic-beta` value OAuth bearer tokens need, on API requests and on refresh grants.
pub const OAUTH_BETA: &str = "oauth-2025-04-20";
/// The header that scopes a request to the profile's workspace.
pub const WORKSPACE_HEADER: &str = "anthropic-workspace-id";
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// Refresh when fewer than this many seconds remain until expiry.
const REFRESH_SKEW_SECS: i64 = 5 * 60;

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The Anthropic config directory a provider names (`~/` expanded), else `$ANTHROPIC_CONFIG_DIR`, else the
/// platform default (`$XDG_CONFIG_HOME/anthropic` or `~/.config/anthropic`; `%APPDATA%\Anthropic` on Windows),
/// as the SDKs, `ant` and Claude Code look it up.
pub fn resolve_dir(setting: Option<&str>) -> Result<PathBuf> {
    let home = crate::claude_auth::home;
    let expand = |d: &str| -> Result<PathBuf> {
        Ok(match d {
            "~" => home()?,
            d => match d.strip_prefix("~/") {
                Some(rest) => home()?.join(rest),
                None => PathBuf::from(d),
            },
        })
    };
    if let Some(d) = setting.map(str::trim).filter(|d| !d.is_empty()) {
        return Ok(expand(d)?.components().collect());
    }
    #[cfg(not(test))]
    if let Some(d) = std::env::var("ANTHROPIC_CONFIG_DIR").ok().map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()) {
        return Ok(expand(&d)?.components().collect());
    }
    if cfg!(windows) {
        #[cfg(not(test))]
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return Ok(PathBuf::from(appdata).join("Anthropic"));
        }
        return Ok(home()?.join("AppData").join("Roaming").join("Anthropic"));
    }
    #[cfg(not(test))]
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        return Ok(PathBuf::from(xdg).join("anthropic"));
    }
    Ok(home()?.join(".config").join("anthropic"))
}

/// A profile name that is safe to put in a path: what `ant` itself accepts in practice.
fn valid_profile(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// The profile a provider names, else the directory's active one (`active_config`), else `default`.
pub fn resolve_profile(dir: &Path, setting: Option<&str>) -> Result<String> {
    let name = match setting.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => p.to_owned(),
        None => std::fs::read_to_string(dir.join("active_config"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_owned()),
    };
    if !valid_profile(&name) {
        bail!("Anthropic profile name {name:?} is not valid: use letters, digits, '-', '_' and '.'");
    }
    Ok(name)
}

/// A provider's profile, resolved: where it lives and what its config says.
#[derive(Debug, Clone)]
pub struct Profile {
    pub dir: PathBuf,
    pub name: String,
    client_id: Option<String>,
    credentials_path: PathBuf,
    pub workspace_id: Option<String>,
    /// Where the token is refreshed (the profile's `base_url`, else the public API).
    base_url: String,
}

fn str_at<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn sign_in_hint(dir: &Path, name: &str) -> String {
    format!(
        "Sign in from Settings → Providers, or run `ANTHROPIC_CONFIG_DIR={} ant auth login --profile {name}`",
        dir.display()
    )
}

/// Read profile `profile` (`None`: the active one) in config directory `dir` (`None`: the default).
pub fn load(dir: Option<&str>, profile: Option<&str>) -> Result<Profile> {
    let dir = resolve_dir(dir)?;
    let name = resolve_profile(&dir, profile)?;
    let config_path = dir.join("configs").join(format!("{name}.json"));
    let raw = match std::fs::read_to_string(&config_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("No Anthropic profile \"{name}\" in {}. {}", dir.display(), sign_in_hint(&dir, &name))
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", config_path.display())),
    };
    let config: Value = serde_json::from_str(&raw).with_context(|| format!("{} is not valid JSON", config_path.display()))?;
    let auth = &config["authentication"];
    match str_at(auth, "type") {
        Some("user_oauth") => {}
        Some("oidc_federation") => bail!(
            "Anthropic profile \"{name}\" uses Workload Identity Federation, which Patchbay does not support; sign in with `ant auth login` under another profile"
        ),
        other => bail!("Anthropic profile \"{name}\" has an unsupported authentication type {:?}", other.unwrap_or("(none)")),
    }
    let credentials_path = match str_at(auth, "credentials_path") {
        Some(p) => PathBuf::from(p),
        None => dir.join("credentials").join(format!("{name}.json")),
    };
    let base_url = str_at(&config, "base_url").unwrap_or(DEFAULT_BASE_URL).trim_end_matches('/').to_owned();
    Ok(Profile {
        client_id: str_at(auth, "client_id").map(str::to_owned),
        workspace_id: str_at(&config, "workspace_id").map(str::to_owned),
        credentials_path,
        base_url,
        dir,
        name,
    })
}

#[derive(Deserialize)]
struct Credentials {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    /// Epoch seconds; absent means no known expiry.
    #[serde(default)]
    expires_at: Option<i64>,
}

fn read_credentials(p: &Profile) -> Result<(Value, Credentials)> {
    let raw = match std::fs::read_to_string(&p.credentials_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("Anthropic profile \"{}\" is not signed in. {}", p.name, sign_in_hint(&p.dir, &p.name))
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", p.credentials_path.display())),
    };
    let root: Value =
        serde_json::from_str(&raw).with_context(|| format!("{} is not valid JSON", p.credentials_path.display()))?;
    let creds: Credentials = serde_json::from_value(root.clone())
        .with_context(|| format!("{} is not an Anthropic credentials file", p.credentials_path.display()))?;
    if creds.access_token.trim().is_empty() {
        bail!("{} holds no access token. {}", p.credentials_path.display(), sign_in_hint(&p.dir, &p.name));
    }
    Ok((root, creds))
}

/// Rewrite the credentials file atomically (mode 0600), keeping every other key.
fn write_credentials(path: &Path, mut root: Value, access: &str, refresh: &str, expires_at: i64) -> Result<()> {
    let obj = root.as_object_mut().ok_or_else(|| anyhow!("{} is not a JSON object", path.display()))?;
    obj.insert("access_token".into(), Value::String(access.to_owned()));
    obj.insert("refresh_token".into(), Value::String(refresh.to_owned()));
    obj.insert("expires_at".into(), Value::Number(expires_at.into()));
    let parent = path.parent().ok_or_else(|| anyhow!("credentials path has no parent directory"))?;
    let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = parent.join(format!(".{file}.patchbay-{}.tmp", std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        let mut f = opts.open(&tmp).with_context(|| format!("write {}", tmp.display()))?;
        f.write_all(&serde_json::to_vec_pretty(&root)?)?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: i64,
}

/// A refresh token goes only over https (or to a loopback test server).
fn check_token_url(base: &str) -> Result<()> {
    let url = reqwest::Url::parse(base).with_context(|| format!("profile base_url {base:?} is not a URL"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"));
    if url.scheme() == "https" || (url.scheme() == "http" && loopback) {
        Ok(())
    } else {
        bail!("refusing to send an Anthropic refresh token to a non-https base_url")
    }
}

async fn refresh_http(p: &Profile, client_id: &str, refresh_token: &str) -> Result<TokenResponse> {
    check_token_url(&p.base_url)?;
    // No redirects: a 307/308 would replay the refresh token to wherever it points.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let url = format!("{}/v1/oauth/token", p.base_url);
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("anthropic-beta", OAUTH_BETA)
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": client_id,
        }))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if body.contains("invalid_grant") {
            bail!(
                "The sign-in for Anthropic profile \"{}\" has ended. {}",
                p.name,
                sign_in_hint(&p.dir, &p.name)
            );
        }
        bail!("Anthropic profile token refresh failed ({status}){}", patchbay_llm::errbody::detail(&body));
    }
    resp.json::<TokenResponse>().await.context("parse Anthropic token refresh response")
}

struct Cached {
    token: String,
    expires_at: Option<i64>,
}

/// Tokens by credentials file, and one refresh at a time per file.
static CACHE: RwLock<BTreeMap<PathBuf, Cached>> = RwLock::new(BTreeMap::new());
static LOCKS: std::sync::Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>> = std::sync::Mutex::new(BTreeMap::new());

fn lock_for(path: &Path) -> Arc<Mutex<()>> {
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = locks.get(path).and_then(Weak::upgrade) {
        return l;
    }
    locks.retain(|_, l| l.strong_count() != 0);
    let l = Arc::new(Mutex::new(()));
    locks.insert(path.to_owned(), Arc::downgrade(&l));
    l
}

fn fresh(expires_at: Option<i64>) -> bool {
    expires_at.is_none_or(|e| e - now_secs() > REFRESH_SKEW_SECS)
}

fn cache_get(path: &Path) -> Option<String> {
    let g = CACHE.read().ok()?;
    let c = g.get(path)?;
    fresh(c.expires_at).then(|| c.token.clone())
}

fn cache_set(path: &Path, token: &str, expires_at: Option<i64>) {
    if let Ok(mut g) = CACHE.write() {
        g.insert(path.to_owned(), Cached { token: token.to_owned(), expires_at });
    }
}

fn cache_take(path: &Path) -> Option<String> {
    CACHE.write().ok().and_then(|mut g| g.remove(path)).map(|c| c.token)
}

/// A usable access token for a provider's profile and the workspace it is scoped to.
pub struct Token {
    pub access_token: String,
    pub workspace_id: Option<String>,
}

/// A usable access token for profile `profile` in directory `dir`, refreshed (and written back) when near expiry.
/// `force`: the last request with the cached token was refused (401), so refresh even if it looks fresh.
pub async fn access_token(dir: Option<&str>, profile: Option<&str>, force: bool) -> Result<Token> {
    let p = load(dir, profile)?;
    let path = p.credentials_path.clone();
    if !force && let Some(t) = cache_get(&path) {
        return Ok(Token { access_token: t, workspace_id: p.workspace_id });
    }
    let lock = lock_for(&path);
    let guard = lock.lock_owned().await;
    // The token the server refused, if this process handed it out.
    let refused = if force { cache_take(&path) } else { None };
    // If a caller disconnects mid-rotation, the new tokens are still saved before the lock is let go.
    tokio::spawn(async move {
        let _guard = guard;
        token_from(&p, force, refused).await
    })
    .await?
}

async fn token_from(p: &Profile, force: bool, refused: Option<String>) -> Result<Token> {
    let path = &p.credentials_path;
    // Another waiter may have refreshed while this one queued.
    if !force && let Some(t) = cache_get(path) {
        return Ok(Token { access_token: t, workspace_id: p.workspace_id.clone() });
    }
    let (root, creds) = read_credentials(p)?;
    // After a 401 the file may hold a newer token than the refused one (ant or Claude Code renewed it): use it.
    if fresh(creds.expires_at) && (!force || refused.as_deref().is_some_and(|r| r != creds.access_token)) {
        cache_set(path, &creds.access_token, creds.expires_at);
        return Ok(Token { access_token: creds.access_token, workspace_id: p.workspace_id.clone() });
    }
    let (Some(client_id), Some(spent)) = (p.client_id.as_deref(), creds.refresh_token.as_deref().filter(|r| !r.is_empty())) else {
        bail!(
            "The sign-in for Anthropic profile \"{}\" has expired and cannot be renewed. {}",
            p.name,
            sign_in_hint(&p.dir, &p.name)
        );
    };
    let resp = refresh_http(p, client_id, spent).await?;
    let expires_at = now_secs() + resp.expires_in;
    let refresh = resp.refresh_token.clone().filter(|r| !r.is_empty()).unwrap_or_else(|| spent.to_owned());
    // Save only over the login that was read: if ant or Claude Code rotated it meanwhile, theirs stays.
    match read_credentials(p) {
        Ok((_, now)) if now.refresh_token.as_deref() == Some(spent) => {
            if let Err(e) = write_credentials(path, root, &resp.access_token, &refresh, expires_at) {
                tracing::warn!("anthropic profile: could not save the renewed sign-in: {e:#}");
            }
        }
        _ => tracing::info!("anthropic profile: credentials changed during refresh; not overwritten"),
    }
    cache_set(path, &resp.access_token, Some(expires_at));
    Ok(Token { access_token: resp.access_token, workspace_id: p.workspace_id.clone() })
}

/// What Settings shows for a profile provider. Never a token.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub dir: String,
    pub profile: Option<String>,
    pub signed_in: bool,
    pub account_email: Option<String>,
    pub organization_name: Option<String>,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    /// Epoch seconds when the current access token expires.
    pub expires_at: Option<i64>,
    /// Whether the sign-in can renew itself (a refresh token and the profile's client id are present).
    pub renewable: bool,
    pub error: Option<String>,
}

/// The sign-in state of a provider's profile, read from disk (no network).
pub fn status(dir: Option<&str>, profile: Option<&str>) -> Status {
    let shown_dir = resolve_dir(dir).map(|d| d.display().to_string()).unwrap_or_default();
    let mut s = Status {
        dir: shown_dir,
        profile: None,
        signed_in: false,
        account_email: None,
        organization_name: None,
        workspace_id: None,
        workspace_name: None,
        expires_at: None,
        renewable: false,
        error: None,
    };
    let p = match load(dir, profile) {
        Ok(p) => p,
        Err(e) => {
            s.profile = resolve_dir(dir).ok().and_then(|d| resolve_profile(&d, profile).ok());
            s.error = Some(format!("{e:#}"));
            return s;
        }
    };
    s.profile = Some(p.name.clone());
    s.workspace_id = p.workspace_id.clone();
    match read_credentials(&p) {
        Ok((root, creds)) => {
            let text = |k: &str| str_at(&root, k).map(str::to_owned);
            s.account_email = text("account_email");
            s.organization_name = text("organization_name");
            s.workspace_name = text("workspace_name");
            s.expires_at = creds.expires_at;
            s.renewable = p.client_id.is_some() && creds.refresh_token.is_some_and(|r| !r.is_empty());
            s.signed_in = s.renewable || fresh(creds.expires_at);
        }
        Err(e) => s.error = Some(format!("{e:#}")),
    }
    s
}

/// The environment that points Claude Code at a provider's profile: the directory and the profile by name (a
/// profile Claude Code is not told the name of ranks below its own claude.ai login).
pub fn claude_code_env(dir: Option<&str>, profile: Option<&str>) -> Result<Vec<(String, String)>> {
    let d = resolve_dir(dir)?;
    let name = resolve_profile(&d, profile)?;
    Ok(vec![
        ("ANTHROPIC_CONFIG_DIR".to_owned(), d.to_string_lossy().into_owned()),
        ("ANTHROPIC_PROFILE".to_owned(), name),
    ])
}

/// Variables that would make a login or a Claude Code run use something other than the profile.
pub const COMPETING_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
];

/// `ant auth login` for a provider's profile, to run in a terminal: it opens the browser (or prints a link and
/// asks for the code) and writes the profile's config and credentials into the provider's directory.
pub fn login_program(dir: Option<&str>, profile: Option<&str>) -> Result<crate::terminal::Program> {
    let d = resolve_dir(dir)?;
    let name = resolve_profile(&d, profile)?;
    let ant = crate::code::agents::which("ant").ok_or_else(|| {
        anyhow!(
            "The ant CLI (Claude Platform CLI) is not installed. Install it (https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart), then sign in again"
        )
    })?;
    std::fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
    let mut env_remove: Vec<String> = COMPETING_ENV.iter().map(|v| (*v).to_owned()).collect();
    env_remove.push("ANTHROPIC_PROFILE".to_owned());
    Ok(crate::terminal::Program {
        program: ant.to_string_lossy().into_owned(),
        args: vec!["auth".into(), "login".into(), "--profile".into(), name],
        env: vec![("ANTHROPIC_CONFIG_DIR".to_owned(), d.to_string_lossy().into_owned())],
        env_remove,
    })
}

/// Forget any cached token for a provider's profile (after a new sign-in).
pub fn forget(dir: Option<&str>, profile: Option<&str>) {
    if let Ok(p) = load(dir, profile) {
        cache_take(&p.credentials_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    fn write(path: &Path, v: &Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(v).unwrap()).unwrap();
    }

    fn profile_dir(name: &str, expires_at: i64) -> TestDir {
        let t = TestDir::new("pb-anthropic", "profile");
        write(
            &t.join("configs").join(format!("{name}.json")),
            &serde_json::json!({
                "version": "1.0",
                "authentication": {"type": "user_oauth", "client_id": "client-1"},
                "organization_id": "org-1",
                "workspace_id": "wrkspc_1"
            }),
        );
        write(
            &t.join("credentials").join(format!("{name}.json")),
            &serde_json::json!({
                "version": "1.0", "type": "oauth_token",
                "access_token": "sk-ant-oat01-TOKEN", "refresh_token": "sk-ant-ort01-REFRESH",
                "expires_at": expires_at, "workspace_name": "Defense", "account_email": "a@b.c"
            }),
        );
        std::fs::write(t.join("active_config"), name).unwrap();
        t
    }

    #[tokio::test]
    async fn a_fresh_token_is_used_as_stored_with_its_workspace() {
        let t = profile_dir("cvp", now_secs() + 3600);
        let dir = t.to_string_lossy().into_owned();
        let tok = access_token(Some(&dir), Some("cvp"), false).await.unwrap();
        assert_eq!(tok.access_token, "sk-ant-oat01-TOKEN");
        assert_eq!(tok.workspace_id.as_deref(), Some("wrkspc_1"));
        // No profile named: the directory's active one.
        assert_eq!(access_token(Some(&dir), None, false).await.unwrap().access_token, "sk-ant-oat01-TOKEN");
    }

    #[test]
    fn status_shows_the_sign_in_but_never_the_token() {
        let t = profile_dir("cvp", now_secs() + 3600);
        let dir = t.to_string_lossy().into_owned();
        let s = status(Some(&dir), None);
        assert!(s.signed_in && s.renewable, "{s:?}");
        assert_eq!(s.profile.as_deref(), Some("cvp"));
        assert_eq!(s.workspace_name.as_deref(), Some("Defense"));
        let shown = serde_json::to_string(&s).unwrap();
        assert!(!shown.contains("sk-ant"), "{shown}");
    }

    #[test]
    fn a_missing_profile_says_how_to_sign_in() {
        let t = TestDir::new("pb-anthropic", "profile");
        let dir = t.to_string_lossy().into_owned();
        let e = format!("{:#}", load(Some(&dir), Some("cvp")).unwrap_err());
        assert!(e.contains("ant auth login --profile cvp"), "{e}");
        assert!(!status(Some(&dir), Some("cvp")).signed_in);
    }

    #[test]
    fn profile_names_cannot_leave_the_directory() {
        let t = TestDir::new("pb-anthropic", "profile");
        for bad in ["../x", "a/b", "..", "a\\b"] {
            assert!(resolve_profile(&t, Some(bad)).is_err(), "{bad}");
        }
        assert_eq!(resolve_profile(&t, None).unwrap(), "default");
    }

    #[test]
    fn federation_profiles_are_refused() {
        let t = TestDir::new("pb-anthropic", "profile");
        write(
            &t.join("configs").join("wif.json"),
            &serde_json::json!({"authentication": {"type": "oidc_federation", "federation_rule_id": "fdrl_1"}}),
        );
        let dir = t.to_string_lossy().into_owned();
        let e = format!("{:#}", load(Some(&dir), Some("wif")).unwrap_err());
        assert!(e.contains("Workload Identity Federation"), "{e}");
    }

    #[test]
    fn rewriting_keeps_other_keys_and_is_private() {
        let t = profile_dir("cvp", 1);
        let path = t.join("credentials").join("cvp.json");
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        write_credentials(&path, root, "new-access", "new-refresh", 42).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["access_token"], "new-access");
        assert_eq!(v["refresh_token"], "new-refresh");
        assert_eq!(v["expires_at"], 42);
        assert_eq!(v["workspace_name"], "Defense");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn refresh_tokens_go_only_over_https() {
        assert!(check_token_url("https://api.anthropic.com").is_ok());
        assert!(check_token_url("http://127.0.0.1:9").is_ok());
        assert!(check_token_url("http://api.anthropic.com").is_err());
    }
}
