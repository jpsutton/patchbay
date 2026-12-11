//! Anthropic profiles: the Console OAuth sign-in of `ant auth login` (the Claude Platform CLI), for workspaces that
//! allow no API keys (a Cyber Verification Program grant, for one).
//!
//! Patchbay holds no token at rest and never refreshes or writes ant's credentials: when it needs a bearer it asks
//! `ant auth print-credentials --profile <p> --access-token`, which renews the token itself. The token goes only to
//! `https://api.anthropic.com` (checked at every use, see [`check_host`]), as `Authorization: Bearer`.
//! If ant, Claude Code or another tool renews the same profile at the same moment, one renewal can lose and the
//! profile then needs `ant auth login` again; Patchbay shows that as [`renew_error`] and never retries in a loop.
//! A profile of its own (e.g. `defense-patchbay`) avoids it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use tokio::io::AsyncReadExt;

/// An ant token is remembered this long at most, so a sign-out or re-login elsewhere is picked up within a minute.
const MEMO_TTL: Duration = Duration::from_secs(60);
/// How long one caller waits for ant before it is told ant is still renewing.
const ANT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long ant may run before the task that owns it stops it (see [`fetch`]).
const ANT_CEILING: Duration = Duration::from_secs(5 * 60);
const MAX_OUT: u64 = 16 * 1024;

/// The only host that may receive the token.
const API_HOST: &str = "api.anthropic.com";

/// Variables the `ant` child may see. Everything else (above all `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`,
/// `ANTHROPIC_PROFILE` and the federation variables) is dropped, so only the named profile can be used.
const CHILD_ENV: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "ANTHROPIC_CONFIG_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Variables that would make a sign-in use something other than the profile.
const COMPETING_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
];

const NO_ANT: &str = "Not sent: this provider signs in with the ant CLI, and Patchbay can't find `ant` on this computer. Install it (https://platform.claude.com/docs/en/manage-claude/authentication#sign-in-with-the-cli) and try again.";
const NO_PROFILE: &str = "Not sent: this provider signs in with the ant CLI, but no ant profile is set for it on this computer. Set one in Settings → Providers.";
const BAD_HOST: &str = "Not sent: an Anthropic profile sign-in may only be used with https://api.anthropic.com. Set the provider's base URL to it.";

fn renew_error(profile: &str) -> String {
    format!(
        "Not sent: the ant sign-in for profile \"{profile}\" has expired or was signed out. Run `ant auth login --profile {profile}` in a terminal, then try again."
    )
}

fn login_open_error(profile: &str) -> String {
    format!("Not sent: a sign-in for profile \"{profile}\" is open in a Patchbay terminal. Finish or close it, then try again.")
}

fn renewing_error(profile: &str) -> String {
    format!("ant is renewing the sign-in for profile \"{profile}\"; try again in a moment.")
}

const STILL_RENEWING: &str = "Not sent: ant is still renewing the sign-in; try again in a moment.";

fn stopped_error(profile: &str) -> String {
    format!(
        "Not sent: the ant CLI did not finish renewing the sign-in for profile \"{profile}\" and was stopped after 5 minutes. Run `ant auth status --profile {profile}` in a terminal; if it says you are signed out, run `ant auth login --profile {profile}`."
    )
}

/// The token may go only to `https://api.anthropic.com`: no other scheme, host, port or credentials in the URL.
/// Called before the token is fetched and again where it is attached, never trusting what was checked at save
/// (a provider's base URL also arrives by mesh sync).
pub fn check_host(base_url: &str) -> Result<()> {
    let ok = reqwest::Url::parse(base_url.trim()).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.host_str() == Some(API_HOST)
            && u.port().is_none()
            && u.username().is_empty()
            && u.password().is_none()
    });
    if ok { Ok(()) } else { bail!(BAD_HOST) }
}

/// A profile name `ant` accepts, safe as an argument (never starts with `-`) and as a file name.
fn valid_profile(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// The profile a provider names. There is no default: an unset profile would follow `ant profile activate`.
pub fn profile_name(setting: Option<&str>) -> Result<String> {
    let name = setting.map(str::trim).filter(|p| !p.is_empty()).ok_or_else(|| anyhow!(NO_PROFILE))?;
    if !valid_profile(name) {
        bail!("Anthropic profile name {name:?} is not valid: start with a letter or digit, then letters, digits, '-', '_' and '.' (64 at most)");
    }
    Ok(name.to_owned())
}

/// The Anthropic config directory a provider names: an absolute path with no `..`, else none (ant's own default,
/// or `$ANTHROPIC_CONFIG_DIR` of the Patchbay process). Checked at save and at every use.
pub fn config_dir(setting: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(d) = setting.map(str::trim).filter(|d| !d.is_empty()) else { return Ok(None) };
    let p = PathBuf::from(d);
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        bail!("The Anthropic config directory must be an absolute path (no `~`, no `..`); leave it empty for ant's default");
    }
    Ok(Some(p.components().collect()))
}

/// The directory ant actually uses for this setting: the provider's own, else `$ANTHROPIC_CONFIG_DIR`, else the
/// platform default.
fn base_dir(setting: Option<&str>) -> Option<PathBuf> {
    if let Some(d) = config_dir(setting).ok()? {
        return Some(d);
    }
    let env = std::env::var("ANTHROPIC_CONFIG_DIR").ok().map(PathBuf::from).filter(|d| d.is_absolute());
    env.or_else(|| {
        let home = crate::claude_auth::home().ok()?;
        Some(if cfg!(windows) { home.join("AppData").join("Roaming").join("Anthropic") } else { home.join(".config").join("anthropic") })
    })
}

/// Where ant keeps its profile files, for reading the workspace's display name only.
fn credentials_dir(setting: Option<&str>) -> Option<PathBuf> {
    Some(base_dir(setting)?.join("credentials"))
}

/// `ant` on this computer. On Windows only `ant.exe`: a `.cmd`/`.bat` shim runs through `cmd.exe` with its own
/// argument parsing.
fn locate_ant() -> Option<PathBuf> {
    crate::code::agents::which("ant").filter(|p| exe_ok(p))
}

fn exe_ok(p: &Path) -> bool {
    !cfg!(windows) || p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

/// The environment `ant` runs with: the allowlisted names of `parent`, a PATH, and the provider's config directory.
fn child_env(parent: impl Iterator<Item = (String, String)>, dir: Option<&Path>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> =
        parent.filter(|(k, _)| CHILD_ENV.iter().any(|a| a.eq_ignore_ascii_case(k))).collect();
    if let Some(path) = patchbay_agent::proc::child_path(None) {
        env.push(("PATH".to_owned(), path));
    }
    if let Some(d) = dir {
        env.retain(|(k, _)| !k.eq_ignore_ascii_case("ANTHROPIC_CONFIG_DIR"));
        env.push(("ANTHROPIC_CONFIG_DIR".to_owned(), d.to_string_lossy().into_owned()));
    }
    env
}

/// One line, `sk-ant-` prefixed, no whitespace or control characters, 20..=4096 bytes.
fn token_shape(out: &str) -> Option<&str> {
    let t = out.trim_end_matches(['\n', '\r']);
    let ok = (20..=4096).contains(&t.len()) && t.starts_with("sk-ant-") && t.bytes().all(|b| b.is_ascii_graphic());
    ok.then_some(t)
}

/// An access token. `Debug` never shows it.
#[derive(Clone, PartialEq)]
struct AntToken(String);

impl AntToken {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AntToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AntToken(<redacted>)")
    }
}

static MEMO: StdMutex<BTreeMap<String, (Instant, AntToken)>> = StdMutex::new(BTreeMap::new());
/// One lock per credential identity (config directory + profile), held for the whole life of an `ant` that renews or
/// signs in that profile: two renewals, or a renewal and a sign-in, never overlap. Entries are never removed (a
/// handful of profiles at most).
static LOCKS: StdMutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>> = StdMutex::new(BTreeMap::new());

fn lock_for(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(key.to_owned()).or_default().clone()
}

/// A credential's identity: the directory ant really uses (the default and `$ANTHROPIC_CONFIG_DIR` resolved, symlinks
/// followed when the directory exists) and the profile, so an unset directory, the explicit default and an alias of
/// it share one lock. shortcut: a case-insensitive filesystem path that differs only in case is not folded.
fn memo_key(dir: Option<&str>, profile: &str) -> String {
    let d = base_dir(dir).map(|p| std::fs::canonicalize(&p).unwrap_or(p).to_string_lossy().into_owned()).unwrap_or_else(|| "unknown".to_owned());
    format!("{d}\n{profile}")
}

fn memo_get(key: &str) -> Option<AntToken> {
    let g = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    g.get(key).filter(|(at, _)| at.elapsed() < MEMO_TTL).map(|(_, t)| t.clone())
}

/// Forget the remembered token (after a new sign-in, or a 401).
pub fn invalidate(dir: Option<&str>, profile: Option<&str>) {
    if let Some(p) = profile.map(str::trim) {
        MEMO.lock().unwrap_or_else(|e| e.into_inner()).remove(&memo_key(dir, p));
    }
}

#[cfg(test)]
pub(crate) fn test_seed(dir: Option<&str>, profile: &str) {
    MEMO.lock().unwrap().insert(memo_key(dir, profile), (Instant::now(), AntToken("sk-ant-oat01-SEEDED-TEST-TOKEN".into())));
}

#[cfg(test)]
pub(crate) fn test_remembered(dir: Option<&str>, profile: &str) -> bool {
    memo_get(&memo_key(dir, profile)).is_some()
}

/// A bearer for the provider's profile, from `ant`. `base_url` is checked first, before `ant` is started.
pub async fn access_token(base_url: &str, dir: Option<&str>, profile: Option<&str>) -> Result<String> {
    check_host(base_url)?;
    let name = profile_name(profile)?;
    let key = memo_key(dir, &name);
    // Before the memo: during a sign-in the old account's remembered token must not be used either.
    if LOGINS.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        bail!(login_open_error(&name));
    }
    if let Some(t) = memo_get(&key) {
        return Ok(t.expose().to_owned());
    }
    let ant = locate_ant().ok_or_else(|| anyhow!(NO_ANT))?;
    let env = child_env(std::env::vars(), config_dir(dir)?.as_deref());
    Ok(fetch(ant, name, key, env, ANT_TIMEOUT, ANT_CEILING).await?.expose().to_owned())
}

/// Keys whose ant was stopped at the ceiling; the next caller is told once, then ant is tried again.
static STOPPED: StdMutex<BTreeSet<String>> = StdMutex::new(BTreeSet::new());

/// Set when the caller that wanted a renewal is gone (timed out, or its future was dropped).
struct Abandon(Arc<AtomicBool>);

impl Drop for Abandon {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Run ant in a task of its own that holds the credential's lock until ant exits, and wait for it at most `wait`. A
/// caller that times out or goes away leaves a running ant alone (it may be renewing: killing it after the server
/// spent the refresh token and before ant saved the new one would sign the profile out), and the next caller waits
/// behind the lock instead of starting a second renewal. A task still queued for the lock when its caller has gone
/// does nothing when it gets it: no ant, and no claim on the stopped notice. The token ant finishes with is
/// remembered for the next caller. Only the owning task stops ant, after `ceiling`, and then the next live caller
/// is told so ([`stopped_error`]).
async fn fetch(ant: PathBuf, name: String, key: String, env: Vec<(String, String)>, wait: Duration, ceiling: Duration) -> Result<AntToken> {
    if LOGINS.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        bail!(login_open_error(&name));
    }
    let lock = lock_for(&key);
    let profile = name.clone();
    let gone = Arc::new(AtomicBool::new(false));
    let _abandon = Abandon(gone.clone());
    let task = tokio::spawn(async move {
        let _one = lock.lock_owned().await;
        if gone.load(Ordering::SeqCst) {
            bail!(STILL_RENEWING);
        }
        // A renewal that ran while this one waited has already stored its token, or was stopped.
        if let Some(t) = memo_get(&key) {
            return Ok(t);
        }
        if STOPPED.lock().unwrap_or_else(|e| e.into_inner()).remove(&key) {
            bail!(stopped_error(&profile));
        }
        match run_ant(&ant, &profile, env, ceiling).await? {
            Some(token) => {
                MEMO.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), token.clone()));
                Ok(token)
            }
            None => {
                STOPPED.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
                bail!(stopped_error(&profile))
            }
        }
    });
    match tokio::time::timeout(wait, task).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err(anyhow!(renew_error(&name))),
        Err(_) => Err(anyhow!(STILL_RENEWING)),
    }
}

/// Credentials with a sign-in terminal open: token requests for them fail at once instead of waiting.
static LOGINS: StdMutex<BTreeSet<String>> = StdMutex::new(BTreeSet::new());

/// A sign-in terminal's claim on its profile: while it lives no renewal runs and none starts, and when it ends the
/// remembered token (and any stopped notice) is dropped so the new sign-in is used at once.
pub struct LoginLease {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    key: String,
}

impl Drop for LoginLease {
    fn drop(&mut self) {
        LOGINS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        MEMO.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        STOPPED.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

/// A [`LoginLease`] the terminal's output sink holds: released when the sign-in process exits, not only when the
/// tab is closed.
pub struct LoginHold(StdMutex<Option<LoginLease>>);

impl LoginHold {
    pub fn new(lease: Option<LoginLease>) -> Self {
        LoginHold(StdMutex::new(lease))
    }

    pub fn release(&self) {
        drop(self.0.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

/// Claim the profile for `ant auth login`. Refused while a renewal (or another sign-in) is running.
pub fn begin_login(dir: Option<&str>, profile: Option<&str>) -> Result<LoginLease> {
    let name = profile_name(profile)?;
    config_dir(dir)?;
    let key = memo_key(dir, &name);
    if LOGINS.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        bail!(login_open_error(&name));
    }
    let guard = lock_for(&key).try_lock_owned().map_err(|_| anyhow!(renewing_error(&name)))?;
    LOGINS.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone());
    Ok(LoginLease { _guard: guard, key })
}

/// `ant auth print-credentials --profile <name> --access-token`, to the end, or `Ok(None)` if `ceiling` ran out and
/// ant was stopped. stdout is the token; stderr is discarded (it can hold authorize URLs); nothing ant prints
/// enters an error or the log.
async fn run_ant(ant: &Path, name: &str, env: Vec<(String, String)>, ceiling: Duration) -> Result<Option<AntToken>> {
    let mut cmd = tokio::process::Command::new(ant);
    // No kill_on_drop, on purpose: the app quitting (or the runtime shutting down) must not interrupt a renewal that
    // has spent the refresh token and not yet saved the new one. ant finishes on its own; only the ceiling stops it.
    cmd.args(["auth", "print-credentials", "--profile", name, "--access-token"])
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().map_err(|_| anyhow!(NO_ANT))?;
    let mut stdout = child.stdout.take().ok_or_else(|| anyhow!(renew_error(name)))?;
    let work = async {
        let mut out = Vec::new();
        // One byte over the cap, so an oversized answer is told from one that fits.
        (&mut stdout).take(MAX_OUT + 1).read_to_end(&mut out).await?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, out))
    };
    let (status, out) = match tokio::time::timeout(ceiling, work).await {
        Ok(Ok(done)) => done,
        Ok(Err(_)) => bail!(renew_error(name)),
        Err(_) => {
            let _ = child.kill().await;
            tracing::warn!("anthropic profile: ant was stopped at the renewal ceiling");
            return Ok(None);
        }
    };
    // A profile that does not exist or is signed out exits non-zero or prints nothing usable: both mean "sign in".
    let fits = status.success() && out.len() as u64 <= MAX_OUT;
    let out = String::from_utf8(out).ok().filter(|_| fits);
    out.as_deref().and_then(token_shape).map(|t| Some(AntToken(t.to_owned()))).ok_or_else(|| anyhow!(renew_error(name)))
}

/// What Settings shows for a profile provider. Never a token.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub signed_in: bool,
    pub profile: Option<String>,
    pub workspace_name: Option<String>,
    pub error: Option<String>,
}

/// Ask `ant` for a token (renewing it) and discard it; then read the workspace's name from the profile.
pub async fn status(base_url: &str, dir: Option<&str>, profile: Option<&str>) -> Status {
    let mut s = Status { signed_in: false, profile: profile.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()), workspace_name: None, error: None };
    invalidate(dir, profile);
    match access_token(base_url, dir, profile).await {
        Ok(_) => {
            s.signed_in = true;
            s.workspace_name = profile.and_then(|p| workspace_name(dir, p.trim()));
        }
        Err(e) => s.error = Some(e.to_string()),
    }
    s
}

/// The `workspace_name` ant stored with the credentials (display only: nothing else is read from that file).
fn workspace_name(dir: Option<&str>, profile: &str) -> Option<String> {
    if !valid_profile(profile) {
        return None;
    }
    let path = credentials_dir(dir)?.join(format!("{profile}.json"));
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v.get("workspace_name")?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Names of `parent` that a sign-in terminal must not inherit: everything except the allowlist and PATH. (The
/// terminal builder starts from the app's environment and can only remove names.)
fn login_env_remove(parent: impl Iterator<Item = String>) -> Vec<String> {
    let mut gone: Vec<String> = parent
        .filter(|k| !CHILD_ENV.iter().chain(&["PATH"]).any(|a| a.eq_ignore_ascii_case(k)))
        .collect();
    gone.extend(COMPETING_ENV.iter().map(|v| (*v).to_owned()));
    gone.sort();
    gone.dedup();
    gone
}

/// `ant auth login --profile <p>` for a provider's profile, to run in a terminal: it opens the browser (or prints a
/// link and asks for the code) and writes the profile into ant's directory. Same profile validation and
/// environment allowlist as the token path; Patchbay never runs `ant auth logout`.
pub fn login_program(dir: Option<&str>, profile: Option<&str>) -> Result<crate::terminal::Program> {
    let name = profile_name(profile)?;
    let ant = locate_ant().ok_or_else(|| anyhow!(NO_ANT))?;
    let mut env = Vec::new();
    if let Some(d) = config_dir(dir)? {
        std::fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
        env.push(("ANTHROPIC_CONFIG_DIR".to_owned(), d.to_string_lossy().into_owned()));
    }
    if let Some(path) = patchbay_agent::proc::child_path(None) {
        env.push(("PATH".to_owned(), path));
    }
    Ok(crate::terminal::Program {
        program: ant.to_string_lossy().into_owned(),
        args: vec!["auth".into(), "login".into(), "--profile".into(), name],
        env,
        env_remove: login_env_remove(std::env::vars().map(|(k, _)| k)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    const FAKE: &str = "sk-ant-oat01-FAKE-TOKEN-FOR-TESTS";

    /// A fake `ant` (never the real one): runs `body` as a shell script.
    #[cfg(unix)]
    fn fake_ant(t: &TestDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = t.join("ant");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn env() -> Vec<(String, String)> {
        child_env(std::env::vars(), None)
    }

    #[test]
    fn only_https_api_anthropic_com_may_receive_the_token() {
        for ok in ["https://api.anthropic.com", "https://api.anthropic.com/v1", "https://api.anthropic.com:443/v1"] {
            assert!(check_host(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://api.anthropic.com",
            "https://proxy.example/v1",
            "https://api.anthropic.com.evil.example",
            "https://api.anthropic.com@evil.example",
            "https://user:pw@api.anthropic.com",
            "https://api.anthropic.com:8443",
            "http://127.0.0.1:9",
            "",
        ] {
            assert!(check_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn profile_names_are_explicit_and_safe_as_arguments() {
        assert_eq!(profile_name(Some(" defense ")).unwrap(), "defense");
        assert_eq!(profile_name(Some("a.b_c-1")).unwrap(), "a.b_c-1");
        for bad in [None, Some(""), Some("  "), Some("-x"), Some("--profile"), Some("--admin"), Some(".hidden"), Some("a b"), Some("../x"), Some("a/b"), Some("a\\b"), Some(&*"a".repeat(65))] {
            assert!(profile_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_child_sees_only_allowlisted_names() {
        let parent = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_PROFILE", "ANTHROPIC_FEDERATION_RULE_ID", "FOO", "HOME", "https_proxy", "HTTPS_PROXY"]
            .map(|k| (k.to_owned(), "v".to_owned()));
        let names: Vec<String> = child_env(parent.into_iter(), Some(Path::new("/d"))).into_iter().map(|(k, _)| k).collect();
        for gone in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_PROFILE", "ANTHROPIC_FEDERATION_RULE_ID", "FOO"] {
            assert!(!names.iter().any(|n| n == gone), "{gone} reached ant: {names:?}");
        }
        for kept in ["HOME", "HTTPS_PROXY", "ANTHROPIC_CONFIG_DIR"] {
            assert!(names.iter().any(|n| n == kept), "{kept} missing: {names:?}");
        }
    }

    #[test]
    fn token_shape_rejects_anything_but_one_token_line() {
        assert_eq!(token_shape(&format!("{FAKE}\n")), Some(FAKE));
        for bad in ["", "sk-ant-short", "no-prefix-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", "sk-ant-oat01-a b-xxxxxxxxxxxxxxxxxxxx", "sk-ant-oat01-xxxxxxxxxxxxxxxxxx\nsk-ant-oat01-yyyy", &format!("sk-ant-{}", "x".repeat(5000))] {
            assert!(token_shape(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_config_dir_is_an_absolute_path_without_dotdot_or_nothing() {
        assert_eq!(config_dir(None).unwrap(), None);
        assert_eq!(config_dir(Some("  ")).unwrap(), None);
        let abs = if cfg!(windows) { "C:\\ant\\cfg" } else { "/ant/cfg" };
        assert_eq!(config_dir(Some(abs)).unwrap().unwrap(), PathBuf::from(abs));
        for bad in ["~", "~/ant", "ant/cfg", "./cfg", "/a/../b", "relative"] {
            assert!(config_dir(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_sign_in_terminal_inherits_only_the_allowlist() {
        let parent = ["ANTHROPIC_API_KEY", "ANTHROPIC_PROFILE", "FOO", "HOME", "PATH", "HTTPS_PROXY"].map(str::to_owned);
        let gone = login_env_remove(parent.into_iter());
        for g in ["ANTHROPIC_API_KEY", "ANTHROPIC_PROFILE", "FOO", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"] {
            assert!(gone.iter().any(|n| n == g), "{g} must be removed: {gone:?}");
        }
        for kept in ["HOME", "PATH", "HTTPS_PROXY"] {
            assert!(!gone.iter().any(|n| n == kept), "{kept} must stay: {gone:?}");
        }
    }

    #[test]
    fn windows_runs_only_exe() {
        if cfg!(windows) {
            assert!(exe_ok(Path::new("C:/x/ant.exe")) && exe_ok(Path::new("C:/x/ANT.EXE")));
            assert!(!exe_ok(Path::new("C:/x/ant.cmd")) && !exe_ok(Path::new("C:/x/ant.bat")));
        } else {
            assert!(exe_ok(Path::new("/x/ant")));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_comes_from_ant_with_the_fixed_argv_and_a_clean_env() {
        let t = TestDir::new("pb-ant", "ok");
        let dump = t.join("seen");
        let ant = fake_ant(&t, &format!("echo \"$@\" > '{0}'; env >> '{0}'; echo {FAKE}", dump.display()));
        let got = run_ant(&ant, "defense", env(), Duration::from_secs(30)).await.unwrap().unwrap();
        assert_eq!(got.expose(), FAKE);
        assert!(!format!("{got:?}").contains(FAKE), "Debug must redact the token");
        let seen = std::fs::read_to_string(&dump).unwrap();
        assert!(seen.starts_with("auth print-credentials --profile defense --access-token\n"), "{seen}");
        for line in seen.lines().skip(1) {
            let name = line.split('=').next().unwrap();
            assert!(
                CHILD_ENV.iter().chain(&["PATH", "PWD", "SHLVL", "_", "OLDPWD"]).any(|a| a.eq_ignore_ascii_case(name)),
                "unexpected env name {name}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_or_unusable_ant_means_sign_in_again_and_never_echoes_its_output() {
        let t = TestDir::new("pb-ant", "bad");
        for (body, what) in [
            ("echo oops-stderr >&2; exit 1", "exit 1"),
            ("exit 0", "exit 0, nothing printed"),
            ("echo junk-not-a-token-line-at-all", "junk"),
            (&format!("echo {FAKE}; exit 3"), "token but non-zero exit"),
        ] {
            let ant = fake_ant(&t, body);
            let e = run_ant(&ant, "p1", env(), Duration::from_secs(30)).await.unwrap_err().to_string();
            assert_eq!(e, renew_error("p1"), "{what}");
            assert!(!e.contains("junk") && !e.contains(FAKE) && !e.contains("oops"), "{what}: {e}");
        }
    }

    fn run_c(ant: &Path, profile: &str, wait: Duration, ceiling: Duration) -> impl std::future::Future<Output = Result<AntToken>> {
        fetch(ant.to_owned(), profile.to_owned(), memo_key(None, profile), env(), wait, ceiling)
    }

    fn run(ant: &Path, profile: &str, wait: Duration) -> impl std::future::Future<Output = Result<AntToken>> {
        run_c(ant, profile, wait, Duration::from_secs(60))
    }

    fn lines(p: &Path) -> Vec<String> {
        std::fs::read_to_string(p).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_ant_makes_the_caller_wait_text_not_an_error_about_the_sign_in() {
        let t = TestDir::new("pb-ant", "hang");
        let ant = fake_ant(&t, "sleep 2");
        let start = Instant::now();
        let e = run(&ant, "p2", Duration::from_millis(300)).await.unwrap_err();
        assert_eq!(e.to_string(), STILL_RENEWING);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// K-4 (a)+(b): while ant runs, a second caller starts no second ant; the token ant finishes with serves the
    /// second caller and a third one without another start.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_caller_starts_no_second_ant_and_the_late_token_is_kept() {
        let t = TestDir::new("pb-ant", "once");
        let log = t.join("starts");
        let ant = fake_ant(&t, &format!("echo start >> '{}'; sleep 1; echo {FAKE}", log.display()));
        let first = run(&ant, "p3", Duration::from_millis(200)).await.unwrap_err();
        assert_eq!(first.to_string(), STILL_RENEWING);
        let second = run(&ant, "p3", Duration::from_secs(10)).await.unwrap();
        assert_eq!(second.expose(), FAKE, "the second caller gets the token the first ant finished with");
        let third = run(&ant, "p3", Duration::from_secs(10)).await.unwrap();
        assert_eq!(third.expose(), FAKE);
        assert_eq!(lines(&log), ["start"], "exactly one ant was started");
    }

    /// A caller that goes away (its own deadline drops the future) leaves ant running too.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_caller_does_not_stop_ant() {
        let t = TestDir::new("pb-ant", "abandon");
        let marker = t.join("saved");
        let ant = fake_ant(&t, &format!("sleep 1; touch '{}'; echo {FAKE}", marker.display()));
        assert!(tokio::time::timeout(Duration::from_millis(100), run(&ant, "p5", Duration::from_secs(30))).await.is_err());
        for _ in 0..80 {
            if marker.exists() && memo_get(&memo_key(None, "p5")).is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("ant was stopped when its caller went away, or its token was not kept");
    }

    /// K-2: the app quitting (the runtime that owns the task shutting down) does not stop a renewal in progress.
    #[cfg(unix)]
    #[tokio::test]
    async fn quitting_the_app_does_not_stop_ant() {
        let t = TestDir::new("pb-ant", "quit");
        let (marker, started) = (t.join("saved"), t.join("started"));
        let ant = fake_ant(&t, &format!("touch '{}'; sleep 1; touch '{}'; echo {FAKE}", started.display(), marker.display()));
        let seen = started.clone();
        let quit = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                // The spawn lock is shared with other tests: wait until ant really runs, then the caller gives up.
                let call = run(&ant, "p8", Duration::from_secs(60));
                let _ = tokio::time::timeout(Duration::from_secs(15), async {
                    tokio::pin!(call);
                    loop {
                        tokio::select! {
                            _ = &mut call => break,
                            _ = tokio::time::sleep(Duration::from_millis(50)) => if seen.exists() { break },
                        }
                    }
                })
                .await;
            });
            // The runtime (the app) shuts down with ant still running.
            drop(rt);
        });
        quit.join().unwrap();
        assert!(started.exists(), "ant never started");
        for _ in 0..80 {
            if marker.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("ant was killed when the runtime shut down");
    }

    /// Codex round 2: a caller that timed out while queued leaves no task that starts ant later.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_caller_that_gave_up_while_queued_starts_no_ant() {
        let t = TestDir::new("pb-ant", "queued");
        let log = t.join("starts");
        let ant = fake_ant(&t, &format!("echo start >> '{}'; sleep 1; exit 1", log.display()));
        let w = Duration::from_millis(100);
        assert_eq!(run(&ant, "p9", w).await.unwrap_err().to_string(), STILL_RENEWING);
        assert_eq!(run(&ant, "p9", w).await.unwrap_err().to_string(), STILL_RENEWING, "queued, then gives up");
        let third = run(&ant, "p9", Duration::from_secs(10)).await.unwrap_err();
        assert_eq!(third.to_string(), renew_error("p9"));
        assert_eq!(lines(&log), ["start", "start"], "the abandoned caller's task must not start ant");
    }

    /// One profile's slow ant does not hold up another profile.
    #[cfg(unix)]
    #[tokio::test]
    async fn another_profile_is_not_held_up_by_a_slow_ant() {
        let t = TestDir::new("pb-ant", "perkey");
        let slow = fake_ant(&t, "sleep 3; echo never-a-token");
        let t2 = TestDir::new("pb-ant", "perkey2");
        let quick = fake_ant(&t2, &format!("echo {FAKE}"));
        assert_eq!(run(&slow, "p10", Duration::from_millis(100)).await.unwrap_err().to_string(), STILL_RENEWING);
        let start = Instant::now();
        let got = run(&quick, "p11", Duration::from_secs(10)).await.unwrap();
        assert_eq!(got.expose(), FAKE);
        assert!(start.elapsed() < Duration::from_secs(2), "p11 waited for p10's ant");
    }

    /// Codex round 2: a sign-in and a renewal are serialized for the whole life of both.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sign_in_and_a_renewal_exclude_each_other() {
        let t = TestDir::new("pb-ant", "login");
        let log = t.join("starts");
        let ant = fake_ant(&t, &format!("echo start >> '{}'; echo {FAKE}", log.display()));
        let key = memo_key(None, "p12");
        // A renewal that is running refuses a sign-in.
        let slow_dir = TestDir::new("pb-ant", "login2");
        let slow = fake_ant(&slow_dir, "sleep 1; echo never-a-token");
        assert_eq!(run(&slow, "p12", Duration::from_millis(100)).await.unwrap_err().to_string(), STILL_RENEWING);
        assert_eq!(begin_login(None, Some("p12")).err().unwrap().to_string(), renewing_error("p12"));
        // Once it ends, the sign-in gets the profile.
        let lease = loop {
            match begin_login(None, Some("p12")) {
                Ok(l) => break l,
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        assert_eq!(begin_login(None, Some("p12")).err().unwrap().to_string(), login_open_error("p12"), "one sign-in at a time");
        // A token request fails at once (it does not wait 15 s) and starts no ant.
        let asked = Instant::now();
        assert_eq!(run(&ant, "p12", Duration::from_secs(15)).await.unwrap_err().to_string(), login_open_error("p12"));
        assert!(asked.elapsed() < Duration::from_millis(500), "must fail fast");
        assert!(lines(&log).is_empty(), "no ant may start during a sign-in");
        // The sign-in ending drops what was remembered, so the new login is used.
        MEMO.lock().unwrap().insert(key.clone(), (Instant::now(), AntToken("stale".into())));
        STOPPED.lock().unwrap().insert(key.clone());
        drop(lease);
        assert!(memo_get(&key).is_none(), "a token from before the sign-in must not survive it");
        assert!(!STOPPED.lock().unwrap().contains(&key), "a stopped notice must not survive it");
        assert!(begin_login(None, Some("p12")).is_ok(), "released");
    }

    /// The hold the terminal's sink keeps lets go when the sign-in process exits.
    #[test]
    fn the_login_hold_is_released_by_the_exit_not_only_the_tab_closing() {
        let hold = LoginHold::new(Some(begin_login(None, Some("p13")).unwrap()));
        assert_eq!(begin_login(None, Some("p13")).err().unwrap().to_string(), login_open_error("p13"));
        hold.release();
        assert!(begin_login(None, Some("p13")).is_ok());
        hold.release(); // twice is harmless
    }

    #[test]
    fn a_credential_identity_is_the_directory_ant_really_uses_and_the_profile() {
        let default = base_dir(None).expect("a default directory");
        let default = default.to_string_lossy().into_owned();
        assert_eq!(memo_key(None, "p"), memo_key(Some(&default), "p"), "unset and explicit default are one credential");
        assert_eq!(memo_key(Some("  "), "p"), memo_key(None, "p"));
        assert_eq!(memo_key(Some(&format!(" {default} ")), "p"), memo_key(None, "p"));
        let other = if cfg!(windows) { "C:\\ant-other" } else { "/ant-other" };
        assert_ne!(memo_key(Some(other), "p"), memo_key(None, "p"));
        assert_ne!(memo_key(None, "p"), memo_key(None, "q"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_directory_is_the_same_credential() {
        let t = TestDir::new("pb-ant", "alias");
        let real = t.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = t.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(memo_key(Some(real.to_str().unwrap()), "p"), memo_key(Some(link.to_str().unwrap()), "p"));
    }

    /// Codex round 3: during a sign-in even a remembered token is not handed out.
    #[tokio::test]
    async fn a_remembered_token_is_not_used_while_a_sign_in_is_open() {
        test_seed(None, "p14");
        assert!(test_remembered(None, "p14"));
        let lease = begin_login(None, Some("p14")).unwrap();
        let e = access_token("https://api.anthropic.com/v1", None, Some("p14")).await.unwrap_err().to_string();
        assert_eq!(e, login_open_error("p14"));
        drop(lease);
        assert!(!test_remembered(None, "p14"), "dropped with the sign-in");
    }

    /// Two renewals never overlap, even when the first one fails.
    #[cfg(unix)]
    #[tokio::test]
    async fn renewals_do_not_overlap() {
        let t = TestDir::new("pb-ant", "serial");
        let log = t.join("log");
        let ant = fake_ant(&t, &format!("echo start >> '{0}'; sleep 1; echo end >> '{0}'; exit 1", log.display()));
        let first = run(&ant, "p6", Duration::from_millis(200)).await.unwrap_err();
        assert_eq!(first.to_string(), STILL_RENEWING);
        let second = run(&ant, "p6", Duration::from_secs(10)).await.unwrap_err();
        assert_eq!(second.to_string(), renew_error("p6"));
        assert_eq!(lines(&log), ["start", "end", "start", "end"], "renewals must not overlap");
    }

    /// K-4 (c): past the ceiling the owning task stops ant, and the next caller is told so, once.
    #[cfg(unix)]
    #[tokio::test]
    async fn past_the_ceiling_ant_is_stopped_and_the_next_caller_is_told() {
        let t = TestDir::new("pb-ant", "ceiling");
        let (marker, log) = (t.join("finished"), t.join("starts"));
        let ant = fake_ant(&t, &format!("echo start >> '{}'; sleep 2; touch '{}'; echo {FAKE}", log.display(), marker.display()));
        let ceiling = Duration::from_millis(300);
        let first = run_c(&ant, "p7", Duration::from_millis(100), ceiling).await.unwrap_err();
        assert_eq!(first.to_string(), STILL_RENEWING);
        // A caller that gave up while queued must not use up the notice, nor start ant.
        let gone = run_c(&ant, "p7", Duration::from_millis(50), ceiling).await.unwrap_err();
        assert_eq!(gone.to_string(), STILL_RENEWING);
        let second = run_c(&ant, "p7", Duration::from_secs(10), ceiling).await.unwrap_err();
        assert_eq!(second.to_string(), stopped_error("p7"));
        assert_eq!(lines(&log), ["start"], "telling the caller must not start ant again");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!marker.exists(), "ant must have been stopped at the ceiling");
        // Told once: the next caller tries ant again.
        let t2 = TestDir::new("pb-ant", "ceiling2");
        let ant_ok = fake_ant(&t2, &format!("echo {FAKE}"));
        assert_eq!(run_c(&ant_ok, "p7", Duration::from_secs(10), ceiling).await.unwrap().expose(), FAKE);
    }

    #[tokio::test]
    async fn a_changed_base_url_is_refused_before_anything_runs() {
        // The host check comes first: no ant is looked up, so this holds on a machine without one.
        for bad in ["http://api.anthropic.com/v1", "https://proxy.example/v1"] {
            let e = access_token(bad, None, Some("defense")).await.unwrap_err().to_string();
            assert_eq!(e, BAD_HOST, "{bad}");
        }
        let e = access_token("https://api.anthropic.com/v1", None, None).await.unwrap_err().to_string();
        assert_eq!(e, NO_PROFILE);
    }

    #[test]
    fn the_memo_expires_and_can_be_dropped() {
        let key = memo_key(Some("/d"), "memo-test");
        MEMO.lock().unwrap().insert(key.clone(), (Instant::now(), AntToken("t".into())));
        assert_eq!(memo_get(&key).map(|t| t.expose().to_owned()).as_deref(), Some("t"));
        invalidate(Some("/d"), Some("memo-test"));
        assert!(memo_get(&key).is_none());
        let old = Instant::now().checked_sub(MEMO_TTL + Duration::from_secs(1)).unwrap();
        MEMO.lock().unwrap().insert(key.clone(), (old, AntToken("t".into())));
        assert!(memo_get(&key).is_none(), "a token older than the TTL must not be reused");
    }

    #[test]
    fn status_json_has_no_token_email_or_organization() {
        let s = Status { signed_in: true, profile: Some("defense".into()), workspace_name: Some("Defense".into()), error: None };
        let shown = serde_json::to_string(&s).unwrap();
        assert_eq!(shown, r#"{"signedIn":true,"profile":"defense","workspaceName":"Defense","error":null}"#);
    }

    #[test]
    fn only_the_workspace_name_is_read_from_the_credentials_file() {
        let t = TestDir::new("pb-ant", "ws");
        std::fs::create_dir_all(t.join("credentials")).unwrap();
        std::fs::write(
            t.join("credentials").join("defense.json"),
            serde_json::json!({"access_token": FAKE, "workspace_name": "Defense", "account_email": "a@b.c"}).to_string(),
        )
        .unwrap();
        let dir = t.to_string_lossy().into_owned();
        assert_eq!(workspace_name(Some(&dir), "defense").as_deref(), Some("Defense"));
        // A name that climbs out of credentials/ finds a file there, and must still be refused.
        std::fs::write(t.join("outside.json"), serde_json::json!({"workspace_name": "Leak"}).to_string()).unwrap();
        assert!(workspace_name(Some(&dir), "../outside").is_none());
    }
}
