//! Claude Code subscription OAuth for the Chat tab and Patchbay's agent.
//!
//! Reads a Claude Code config directory's login: `<dir>/.credentials.json` (what Claude Code
//! writes on Linux and Windows), or on macOS the Keychain item Claude Code keeps for that
//! directory. Refreshes the access token when it is near expiry, and writes rotated tokens
//! back to the same place so Claude Code stays signed in.
//!
//! Each provider may name its own directory (another `CLAUDE_CONFIG_DIR`), so one machine can
//! use several Claude accounts side by side.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;

#[cfg(target_os = "macos")]
mod keychain;
#[cfg(target_os = "macos")]
pub use keychain::run_keychain_worker;

/// Claude Code's public OAuth client id (from the Claude Code binary).
const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const OAUTH_BETA: &str = "oauth-2025-04-20";
/// Refresh when fewer than this many ms remain until expiry.
const REFRESH_SKEW_MS: i64 = 5 * 60 * 1000;

struct Cached {
    token: String,
    expires_at_ms: i64,
}

/// Tokens by config directory: one entry per Claude account in use.
static CACHE: RwLock<BTreeMap<PathBuf, Cached>> = RwLock::new(BTreeMap::new());
static REFRESH_LOCKS: std::sync::Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>> =
    std::sync::Mutex::new(BTreeMap::new());

fn refresh_lock(dir: &Path) -> Arc<Mutex<()>> {
    let path = canonical_dir(dir);
    let mut locks = REFRESH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = locks.get(&path).and_then(Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, lock| lock.strong_count() != 0);
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path, Arc::downgrade(&lock));
    lock
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn token_endpoint() -> String {
    std::env::var("PATCHBAY_CLAUDE_TOKEN_URL")
        .unwrap_or_else(|_| "https://api.anthropic.com/v1/oauth/token".into())
}

#[cfg(test)]
pub(crate) static ENV_LOCK: Mutex<()> = Mutex::const_new(());
#[cfg(test)]
static TEST_HOME: RwLock<Option<PathBuf>> = RwLock::new(None);
#[cfg(test)]
static TEST_CONFIG_DIR: RwLock<Option<String>> = RwLock::new(None);

#[cfg(test)]
pub(crate) fn set_test_env(home: Option<PathBuf>, config_dir: Option<String>) {
    // A poisoned lock still holds a valid pin: restoring must not panic a second test.
    *TEST_HOME.write().unwrap_or_else(|e| e.into_inner()) = home;
    *TEST_CONFIG_DIR.write().unwrap_or_else(|e| e.into_inner()) = config_dir;
}

/// The current pin, so a guard can restore exactly what it replaced.
#[cfg(test)]
pub(crate) fn test_pin() -> (Option<PathBuf>, Option<String>) {
    (
        TEST_HOME.read().unwrap_or_else(|e| e.into_inner()).clone(),
        TEST_CONFIG_DIR.read().unwrap_or_else(|e| e.into_inner()).clone(),
    )
}

fn raw_config_dir_env() -> Option<String> {
    #[cfg(test)]
    if let Some(dir) = TEST_CONFIG_DIR.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(dir);
    }
    std::env::var("CLAUDE_CONFIG_DIR").ok()
}

pub(crate) fn home() -> Result<PathBuf> {
    // A test sees its pin, else the shared scratch home: never the developer's real one.
    #[cfg(test)]
    return Ok(TEST_HOME
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(crate::test_support::test_home));
    #[cfg(not(test))]
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("cannot find home directory"))
}

/// Directory Claude Code stores config in (`$CLAUDE_CONFIG_DIR` or `~/.claude`).
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = raw_config_dir_env() {
        let d = dir.trim();
        if !d.is_empty() {
            let p: PathBuf = if d == "~" {
                home()?
            } else if let Some(rest) = d.strip_prefix("~/") {
                home()?.join(rest)
            } else {
                PathBuf::from(d)
            }
            .components()
            .collect();
            if !p.as_os_str().is_empty() {
                return Ok(p);
            }
        }
    }
    Ok(home()?.join(".claude").components().collect())
}

/// A provider's Claude config directory (`~/` expanded), or the default when it names none.
pub fn resolve_dir(dir: Option<&str>) -> Result<PathBuf> {
    let raw = match dir.map(str::trim).filter(|d| !d.is_empty()) {
        None => return config_dir(),
        Some("~") => home()?,
        Some(d) => match d.strip_prefix("~/") {
            Some(rest) => home()?.join(rest),
            None => PathBuf::from(d),
        },
    };
    Ok(raw.components().collect())
}

/// Normalize `path` for directory-identity comparisons: strip trailing slashes and `.`
/// components, and resolve symlinks on the path (or its longest existing ancestor when the
/// leaf directory has not been created yet).
pub fn canonical_dir(path: &Path) -> PathBuf {
    fn resolve(p: &Path, depth: u8) -> PathBuf {
        let cleaned: PathBuf = p.components().collect();
        if cleaned.as_os_str().is_empty() {
            return PathBuf::new();
        }
        if let Ok(c) = std::fs::canonicalize(&cleaned) {
            return c;
        }
        if depth < 8
            && let Ok(target) = std::fs::read_link(&cleaned)
        {
            let next = if target.is_absolute() {
                target
            } else {
                cleaned.parent().unwrap_or_else(|| Path::new("")).join(target)
            };
            return resolve(&next, depth + 1);
        }
        let mut cur = cleaned.as_path();
        let mut tail = Vec::new();
        while let Some(parent) = cur.parent() {
            if let Some(name) = cur.file_name() {
                tail.push(name.to_os_string());
            }
            if parent.as_os_str().is_empty() {
                break;
            }
            if let Ok(mut base) = std::fs::canonicalize(parent) {
                for part in tail.into_iter().rev() {
                    base.push(part);
                }
                return base;
            }
            if depth < 8
                && let Ok(target) = std::fs::read_link(parent)
            {
                let mut next = if target.is_absolute() {
                    target
                } else {
                    parent.parent().unwrap_or_else(|| Path::new("")).join(target)
                };
                for part in tail.into_iter().rev() {
                    next.push(part);
                }
                return resolve(&next, depth + 1);
            }
            cur = parent;
        }
        cleaned
    }
    resolve(path, 0)
}

/// True when `a` and `b` refer to the same directory after resolving symlinks and trailing slashes.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    canonical_dir(a) == canonical_dir(b)
}

/// True when `key` is a config-directory path fallback, not Claude Code's portable
/// `<accountUuid>:<organizationUuid>`. Path keys are machine-local: the same login on another
/// computer has a different path, so the mesh must not keep them as separate accounts.
/// A Windows drive path counts even on unix receivers, where `Path::is_absolute` says no, and so
/// does any rooted path on Windows receivers, where one without a drive is not absolute either: a
/// unix path from a Mac or Linux member (`/Users/...`), and that path as Windows spells it once
/// resolved here (`\Users\...`, the key `account` then gives it).
pub fn is_path_account_key(key: &str) -> bool {
    let b = key.as_bytes();
    let drive = b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    key.starts_with("~/") || key.starts_with(['/', '\\']) || Path::new(key).is_absolute() || drive
}

/// The Claude account a config directory is signed in to, as a key that is the same on every
/// computer (`<accountUuid>:<organizationUuid>`, from Claude Code's `.claude.json`), and the
/// organization's name. Falls back to the directory's path when Claude Code hasn't recorded one.
///
/// The profile alone is not enough to name the account: the usage a session reports comes from
/// the login in the credentials store (file or Keychain), and after a re-sign-in the two can
/// disagree — `.claude.json` still describing the previous login. Keying a report by that stale
/// profile records one account's numbers under another account's key, and every session on that
/// key (the usage guard included) then counts against it. When the stored login's rate-limit
/// tier matches neither of the profile's tiers, the directory's own path is used instead: the
/// account is left unidentified rather than misidentified, and the logins stay apart until the
/// profile catches up (the portable key returns, and `fold_plan_accounts` merges the history on
/// the next load).
pub fn account(dir: &Path) -> (String, Option<String>) {
    let guess = home().ok().and_then(|h| tier_setting_guess(dir, raw_config_dir_env().as_deref(), &h));
    account_with(dir, guess.as_deref())
}

/// `account` for a directory setting as given (`None`: the ambient one): the setting reaches the
/// Keychain lookup untouched, so the tier is read from the item `access_token` would read.
pub fn account_for(setting: Option<&str>) -> Result<(String, Option<String>)> {
    Ok(account_with(&resolve_dir(setting)?, setting))
}

/// The setting a resolved path stands for, for callers that only have the path (a path-keyed
/// plan report, the default directory): the path itself, except the default directory when no
/// variable is set, which is `None`. Everything else that has the setting passes it (`account_for`).
fn tier_setting_guess(dir: &Path, ambient: Option<&str>, home: &Path) -> Option<String> {
    let unset = ambient.is_none_or(str::is_empty);
    (!(unset && same_dir(dir, &home.join(".claude")))).then(|| dir.to_string_lossy().into_owned())
}

fn account_with(dir: &Path, setting: Option<&str>) -> (String, Option<String>) {
    #[derive(Clone)]
    struct Profile {
        key: String,
        name: Option<String>,
        tiers: Vec<String>,
    }
    #[derive(Clone, Default)]
    struct Seen {
        modified: Option<SystemTime>,
        current: Option<Profile>,
        verified: Option<Profile>,
    }
    fn parse_profile(path: &Path) -> Option<Profile> {
        let v = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())?;
        let a = &v["oauthAccount"];
        let (user, org) = (a["accountUuid"].as_str()?, a["organizationUuid"].as_str()?);
        let key = format!("{user}:{org}");
        let name = a["organizationName"].as_str().map(str::to_owned);
        let tiers = [a["userRateLimitTier"].as_str(), a["organizationRateLimitTier"].as_str()]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Some(Profile { key, name, tiers })
    }
    static SEEN: std::sync::Mutex<BTreeMap<PathBuf, Seen>> = std::sync::Mutex::new(BTreeMap::new());
    let fallback = || (dir.to_string_lossy().into_owned(), None);
    // `~/.claude` keeps it beside the directory; any other directory, inside it.
    let file = match home() {
        Ok(h) if same_dir(dir, &h.join(".claude")) => canonical_dir(&h).join(".claude.json"),
        _ => canonical_dir(dir).join(".claude.json"),
    };
    let tier = login_plan_tier(dir, setting);
    let resolve = |seen: &mut Seen| -> (String, Option<String>) {
        let Some(cur) = seen.current.clone() else {
            return fallback();
        };
        if let Some(ref t) = tier
            && !cur.tiers.is_empty()
        {
            if cur.tiers.iter().any(|x| x == t) {
                seen.verified = Some(cur.clone());
                return (cur.key, cur.name);
            }
            if let Some(ref v) = seen.verified
                && v.tiers.iter().any(|x| x == t)
            {
                return (v.key.clone(), v.name.clone());
            }
            return fallback();
        }
        (cur.key, cur.name)
    };
    let Ok(modified) = std::fs::metadata(&file).and_then(|m| m.modified()) else {
        let mut guard = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        return guard.get_mut(&file).map_or_else(fallback, resolve);
    };
    // The file can run to megabytes, so read it again only when it changes.
    if let Some(seen) = SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&file)
        && seen.modified == Some(modified)
    {
        return resolve(seen);
    }
    let Some(profile) = parse_profile(&file) else {
        // Claude Code rewrites the file often: a read that lands mid-write keeps the last account seen.
        let mut guard = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        return guard.get_mut(&file).map_or_else(fallback, resolve);
    };
    let mut guard = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = guard.entry(file).or_default();
    seen.modified = Some(modified);
    seen.current = Some(profile);
    resolve(seen)
}

/// The rate-limit tier the login stored for `dir` reports: from the credentials file when it
/// holds a Claude login, otherwise (macOS) the last tier seen in Claude Code's Keychain item.
/// Account attribution runs on synchronous app and mesh paths, so it cannot wait on Keychain.
fn login_plan_tier(dir: &Path, setting: Option<&str>) -> Option<String> {
    type FileTier = Option<Option<String>>; // Outer Some means the file contains a Claude login.
    static TIERS: std::sync::RwLock<BTreeMap<PathBuf, (std::time::Instant, Option<SystemTime>, FileTier)>> =
        std::sync::RwLock::new(BTreeMap::new());
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    let file = dir.join(".credentials.json");
    let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
    let now = std::time::Instant::now();
    let cached = TIERS.read().ok().and_then(|g| {
        let (at, fm, tier) = g.get(dir)?;
        (*fm == mtime && now.duration_since(*at) < TTL).then(|| tier.clone())
    });
    let tier = cached.unwrap_or_else(|| {
        let tier = std::fs::read_to_string(&file).ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("claudeAiOauth").map(|o| o["rateLimitTier"].as_str().map(str::to_owned)));
        if let Ok(mut g) = TIERS.write() {
            g.insert(dir.to_owned(), (now, mtime, tier.clone()));
        }
        tier
    });
    tier.unwrap_or_else(|| keychain_login_tier(setting))
}

#[cfg(target_os = "macos")]
fn keychain_login_tier(setting: Option<&str>) -> Option<String> {
    if env_token(setting, std::env::var(ENV_TOKEN).ok()).is_some() {
        return None;
    }
    keychain::cached_tier(keychain_candidates(setting, raw_config_dir_env().as_deref(), &home().ok()?).ok()?)
}

#[cfg(not(target_os = "macos"))]
fn keychain_login_tier(_setting: Option<&str>) -> Option<String> {
    None
}

/// The tier stored in the item `chosen_service` picks.
#[cfg(test)]
fn keychain_tier_with(setting: Option<&str>, ambient: Option<&str>, home: &Path, get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let service = chosen_service(setting, ambient, home, get).ok()?;
    let (root, _) = parse_oauth(&get(&service)?, &service).ok()?;
    root.get("claudeAiOauth")
        .and_then(|o| o.get("rateLimitTier"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Where a config directory's login lives.
enum Store {
    File(PathBuf),
    #[cfg(target_os = "macos")]
    Keychain(String),
}

/// Whether `file` holds a `claudeAiOauth` login (as opposed to being absent or MCP-only).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn has_file_login(file: &Path) -> bool {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|v| v.get("claudeAiOauth").is_some())
}

impl Store {
    /// Read the credentials file or the matching Keychain login, retaining its source for refresh.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    async fn load(dir: &Path, setting: Option<&str>) -> Result<(Self, Value, ClaudeAiOauth)> {
        let file = dir.join(".credentials.json");
        #[cfg(target_os = "macos")]
        if !has_file_login(&file) {
            let candidates = keychain_candidates(setting, raw_config_dir_env().as_deref(), &home()?)?;
            let (service, root, oauth) = keychain::load(candidates).await?;
            return Ok((Self::Keychain(service), root, oauth));
        }
        let (root, oauth) = read_oauth(&file)?;
        Ok((Self::File(file), root, oauth))
    }

    /// Whether a rotated login can be saved back: checked BEFORE the refresh, because the refresh spends the
    /// refresh token. A Keychain item too big even for the argv fallback could not be saved, and Claude Code
    /// would be left holding a dead refresh token.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    fn can_save(&self, root: &Value) -> bool {
        match self {
            Store::File(_) => true,
            #[cfg(target_os = "macos")]
            Store::Keychain(service) => keychain::would_fit(service, serde_json::to_string(root).map_or(usize::MAX / 4, |s| s.len())),
        }
    }

    /// Save a rotated login. `spent_refresh` is the refresh token the rotation used up: the Keychain
    /// write applies only while the item still holds it, merged into the item as it is then.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    async fn write(&self, root: Value, spent_refresh: &str, access_token: &str, refresh_token: &str, expires_at_ms: i64) -> Result<()> {
        match self {
            Store::File(path) => write_oauth(path, root, access_token, refresh_token, expires_at_ms),
            #[cfg(target_os = "macos")]
            Store::Keychain(service) => keychain::write(service, spent_refresh, access_token, refresh_token, expires_at_ms).await,
        }
    }
}

/// Test builds never reach the real Keychain: items live here, by service name.
#[cfg(all(test, target_os = "macos"))]
pub(crate) static FAKE_KEYCHAIN: std::sync::Mutex<BTreeMap<String, String>> = std::sync::Mutex::new(BTreeMap::new());

/// The Keychain items Claude Code could be using for one config-directory setting.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq)]
#[cfg_attr(target_os = "macos", derive(Clone, Eq, PartialOrd, Ord, serde::Serialize, Deserialize))]
struct Candidates {
    primary: String,
    fallback: Option<String>,
}

/// The `CLAUDE_CONFIG_DIR` Claude Code would run with, and so the items it would read. `setting` is
/// the provider's directory (trimmed and `~/` expanded, as a shell would before Claude Code sees
/// it; trimming is deliberate, it is typed into a form); with none, `ambient` is Patchbay's own
/// environment value, which Claude Code inherits untouched, so only an EMPTY one counts as unset
/// (whitespace is truthy and hashed as-is). No variable: the plain item, and nothing else is a
/// candidate. A variable: the item named for exactly that string, and, only when it names the
/// default directory, the plain item as a fallback (a login made without the variable lives
/// there). Never a fallback for any other directory: the plain item is another account's.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn keychain_candidates(setting: Option<&str>, ambient: Option<&str>, home: &Path) -> Result<Candidates> {
    let setting = setting.map(str::trim).filter(|d| !d.is_empty());
    let effective = match setting {
        Some("~") => Some(home.to_string_lossy().into_owned()),
        Some(d) => Some(match d.strip_prefix("~/") {
            Some(rest) => home.join(rest).to_string_lossy().into_owned(),
            None => d.to_owned(),
        }),
        None => ambient.filter(|e| !e.is_empty()).map(str::to_owned),
    };
    let Some(env) = effective else {
        return Ok(Candidates { primary: keychain_service(None), fallback: None });
    };
    let fallback = same_dir(Path::new(&env), &home.join(".claude")).then(|| keychain_service(None));
    Ok(Candidates { primary: keychain_service(Some(&env)), fallback })
}

#[cfg(test)]
fn chosen_service(setting: Option<&str>, ambient: Option<&str>, home: &Path, get: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    Ok(pick_service(&keychain_candidates(setting, ambient, home)?, get))
}

/// Claude Code's Keychain service name (claude-code 2.1.304 `uB`): plain when run with no
/// `CLAUDE_CONFIG_DIR`, else suffixed with the first 8 hex digits of the SHA-256 of that
/// variable's value, NFC-normalized. Not keyed on the path being `~/.claude`: an explicit
/// `CLAUDE_CONFIG_DIR=~/.claude` is suffixed too.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn keychain_service(hash_input: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    use unicode_normalization::UnicodeNormalization;
    let Some(input) = hash_input else {
        return "Claude Code-credentials".into();
    };
    let nfc: String = input.nfc().collect();
    let hash = hex::encode(Sha256::digest(nfc.as_bytes()));
    format!("Claude Code-credentials-{}", &hash[..8])
}

#[cfg(test)]
pub(crate) static KEYCHAIN_CHOICE_LOGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Log once per distinct outcome which item was used, so a fallback or a conflict is visible
/// without a line per lookup. Never logs item contents.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn note_keychain_choice(service: &str, outcome: &str) {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let line = format!("claude keychain: using {service} ({outcome})");
    if SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(line.clone()) {
        tracing::info!("{line}");
        #[cfg(test)]
        KEYCHAIN_CHOICE_LOGS.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }
}

/// The item to read: the primary when it exists (also when the fallback exists too and holds
/// something else: that conflict is logged, the primary still wins). The fallback only when the
/// primary is ABSENT, never when it is present with a different account's login. `get` returns an
/// item's contents, `None` when it is absent.
#[cfg(test)]
fn pick_service(c: &Candidates, get: &dyn Fn(&str) -> Option<String>) -> String {
    read_candidates(c, |service| Ok(get(service))).unwrap().map_or_else(|| c.primary.clone(), |item| {
        note_keychain_choice(&item.service, &item.outcome);
        item.service
    })
}

#[cfg(any(test, target_os = "macos"))]
#[cfg_attr(target_os = "macos", derive(serde::Serialize, Deserialize))]
struct KeychainLogin {
    service: String,
    raw: String,
    outcome: String,
}

#[cfg(any(test, target_os = "macos"))]
fn read_candidates(c: &Candidates, get: impl Fn(&str) -> Result<Option<String>>) -> Result<Option<KeychainLogin>> {
    // A denied primary is not missing. Falling back in that case can select the wrong account.
    if let Some(raw) = get(&c.primary)? {
        let outcome = match c.fallback.as_deref() {
            Some(f) if get(f).ok().flatten().is_some_and(|other| other != raw) => {
                format!("primary; conflict: {f} holds a different login")
            }
            _ => "primary".into(),
        };
        return Ok(Some(KeychainLogin { service: c.primary.clone(), raw, outcome }));
    }
    if let Some(f) = &c.fallback
        && let Some(raw) = get(f)?
    {
        return Ok(Some(KeychainLogin { service: f.clone(), raw, outcome: "fallback; primary absent".into() }));
    }
    Ok(None)
}

/// Claude Code also honours `CLAUDE_SECURESTORAGE_CONFIG_DIR` (its Keychain name hashes that
/// instead). Not modelled here; say so rather than miss silently.
pub(crate) const SECURESTORAGE_WARNING: &str =
    "CLAUDE_SECURESTORAGE_CONFIG_DIR set; unmodelled — Keychain lookups may miss";

fn securestorage_warning(set: bool) -> Option<&'static str> {
    set.then_some(SECURESTORAGE_WARNING)
}

#[cfg(test)]
thread_local! {
    /// Times `warn_unmodelled_env` ran on this thread, so a test can prove startup calls it.
    pub(crate) static STARTUP_ENV_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn warn_unmodelled_env() {
    #[cfg(test)]
    STARTUP_ENV_CHECKS.with(|c| c.set(c.get() + 1));
    if let Some(w) = securestorage_warning(std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_some()) {
        tracing::warn!("{w}");
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAiOauth {
    access_token: String,
    refresh_token: String,
    /// Unix epoch milliseconds.
    expires_at: i64,
}

fn read_oauth(path: &Path) -> Result<(Value, ClaudeAiOauth)> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "Claude Code login not found at {} — run `claude` and sign in",
            path.display()
        )
    })?;
    parse_oauth(&raw, &path.display().to_string())
}

/// `place` names where `raw` came from, for error messages.
fn parse_oauth(raw: &str, place: &str) -> Result<(Value, ClaudeAiOauth)> {
    let root: Value = serde_json::from_str(raw)
        .with_context(|| format!("invalid Claude credentials at {place}"))?;
    let oauth_val = root
        .get("claudeAiOauth")
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "no Claude Code login in {} — run `claude` and sign in",
                place
            )
        })?;
    let oauth: ClaudeAiOauth = serde_json::from_value(oauth_val).with_context(|| {
        format!(
            "Claude credentials at {} are missing access/refresh tokens",
            place
        )
    })?;
    if oauth.access_token.is_empty() || oauth.refresh_token.is_empty() {
        return Err(anyhow!(
            "Claude Code login at {} is incomplete — run `claude` and sign in",
            place
        ));
    }
    Ok((root, oauth))
}

/// `root` with its `claudeAiOauth` tokens replaced, sibling keys kept.
fn set_oauth(mut root: Value, access_token: &str, refresh_token: &str, expires_at_ms: i64) -> Result<Value> {
    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("credentials root must be a JSON object"))?;
    let entry = obj
        .entry("claudeAiOauth".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let oauth = entry
        .as_object_mut()
        .ok_or_else(|| anyhow!("claudeAiOauth must be a JSON object"))?;
    oauth.insert("accessToken".into(), Value::String(access_token.to_owned()));
    oauth.insert("refreshToken".into(), Value::String(refresh_token.to_owned()));
    oauth.insert("expiresAt".into(), Value::Number(expires_at_ms.into()));
    Ok(root)
}

/// `raw` with its login replaced by a rotation of `spent_refresh`, sibling keys kept. Refuses when
/// `raw` no longer holds `spent_refresh`: someone signed in or refreshed since it was read.
#[cfg(any(test, target_os = "macos"))]
fn rotate_login(raw: &str, place: &str, spent_refresh: &str, access_token: &str, refresh_token: &str, expires_at_ms: i64) -> Result<String> {
    let (root, current) = parse_oauth(raw, place)?;
    anyhow::ensure!(current.refresh_token == spent_refresh, "{place} changed since Patchbay read it; not overwritten");
    Ok(serde_json::to_string(&set_oauth(root, access_token, refresh_token, expires_at_ms)?)?)
}

/// Atomically rewrite `path`, preserving sibling top-level JSON keys.
fn write_oauth(path: &Path, root: Value, access_token: &str, refresh_token: &str, expires_at_ms: i64) -> Result<()> {
    let root = set_oauth(root, access_token, refresh_token, expires_at_ms)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("credentials path has no parent directory"))?;
    let tmp = parent.join(format!(
        ".credentials.{}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&root)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: i64,
}

/// The refresh token itself was refused (expired or revoked): only a new sign-in helps.
fn refresh_rejected(status: u16, body: &str) -> bool {
    status == 400
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .is_some_and(|v| v["error"].as_str() == Some("invalid_grant"))
}

async fn refresh_http(refresh_token: &str) -> Result<TokenResponse> {
    // No redirects: a 307/308 would replay the refresh token to wherever it points (pb-20261124-01).
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let url = token_endpoint();
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("anthropic-beta", OAUTH_BETA)
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": CLIENT_ID,
        }))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if refresh_rejected(status.as_u16(), &body) {
            return Err(anyhow!("Claude login expired or was revoked. Run `claude` in a terminal and sign in with /login."));
        }
        return Err(anyhow!(
            "Claude Code token refresh failed ({status}){}",
            patchbay_llm::errbody::detail(&body)
        ));
    }
    resp.json::<TokenResponse>()
        .await
        .context("parse Claude Code token refresh response")
}

fn cache_get(dir: &Path) -> Option<String> {
    let guard = CACHE.read().ok()?;
    let c = guard.get(dir)?;
    if c.expires_at_ms - now_ms() > REFRESH_SKEW_MS {
        Some(c.token.clone())
    } else {
        None
    }
}

fn cache_set(dir: &Path, token: String, expires_at_ms: i64) {
    if let Ok(mut g) = CACHE.write() {
        g.insert(dir.to_owned(), Cached { token, expires_at_ms });
    }
}

/// The environment variable Claude Code reads a long-lived token from (`claude setup-token`).
const ENV_TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// The token to use instead of a login: `env` when the provider names no config directory.
/// Another account's directory keeps its own login. The token has no refresh token, so it is
/// never renewed: it works until it expires or is revoked.
fn env_token(dir: Option<&str>, env: Option<String>) -> Option<String> {
    if dir.map(str::trim).is_some_and(|d| !d.is_empty()) {
        return None;
    }
    env.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Return a usable access token for the Claude login in config directory `dir` (`None`: the
/// default one), refreshing and writing rotated tokens back when needed. For the default login,
/// `CLAUDE_CODE_OAUTH_TOKEN` takes precedence over the credentials file, as in Claude Code.
pub async fn access_token(dir: Option<&str>) -> Result<String> {
    if let Some(t) = env_token(dir, std::env::var(ENV_TOKEN).ok()) {
        return Ok(t);
    }
    let dir_setting = dir;
    let dir = resolve_dir(dir)?;
    if let Some(t) = cache_get(&dir) {
        return Ok(t);
    }
    let guard = refresh_lock(&dir).lock_owned().await;
    // Another waiter may have refreshed while we queued.
    if let Some(t) = cache_get(&dir) {
        return Ok(t);
    }
    let setting = dir_setting.map(str::to_owned);
    // If a caller disconnects during rotation, finish saving the new token before unlocking.
    tokio::spawn(async move {
        let _guard = guard;
        token_from(&dir, setting.as_deref()).await
    }).await?
}

/// Drop the cached token for config directory `dir` (`None`: the default), so the next use reads the login again
/// (after a new sign-in).
pub fn forget(dir: Option<&str>) {
    if let (Ok(dir), Ok(mut g)) = (resolve_dir(dir), CACHE.write()) {
        g.remove(&dir);
    }
}

/// A rotated login whose save failed: its refresh token is the live one, while the store still
/// holds `spent`, which the server already used up.
struct Unsaved {
    spent: String,
    access: String,
    refresh: String,
    expires_at: i64,
}

/// Unsaved rotations by config directory. Lost if Patchbay quits before a retry saves them.
static UNSAVED: std::sync::Mutex<BTreeMap<PathBuf, Unsaved>> = std::sync::Mutex::new(BTreeMap::new());

/// Held while this process rotates a login. The app and a daemon are two processes with a cache each: both
/// can find one login stale, and both rotate it, the second one spending a refresh token the first
/// already replaced (and the second's write is then refused, but the rotation is wasted). One at a time,
/// and the one that waited looks at the store again before rotating anything.
struct RefreshFlock(#[allow(dead_code)] Option<std::fs::File>);

#[cfg_attr(not(unix), allow(unused_variables))]
async fn refresh_flock(dir: &Path) -> RefreshFlock {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // In the login's own folder (not a shared temp folder, where another user could hold it): only that
        // folder's owner can stall a refresh. No folder (a login in the Keychain only) means no lock.
        let Ok(file) = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(dir.join(".patchbay-refresh.lock")) else {
            return RefreshFlock(None);
        };
        for _ in 0..600 {
            // SAFETY: flock on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return RefreshFlock(Some(file));
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    // shortcut: after 60 s (or on Windows, where there is no flock here) the refresh goes on unserialised; the
    // write is still refused over a login that moved on, so the cost is one wasted rotation. Upgrade: a Windows lock.
    RefreshFlock(None)
}

/// Test hook: runs right after the first read of the store, where another process could rotate the login.
#[cfg(test)]
static AFTER_FIRST_READ: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> = std::sync::Mutex::new(None);

async fn token_from(dir: &Path, setting: Option<&str>) -> Result<String> {
    let (store, root, stored) = Store::load(dir, setting).await?;
    let unsaved = UNSAVED.lock().unwrap_or_else(|e| e.into_inner()).remove(dir);
    // An unsaved rotation stands only while the store still holds the token it spent; otherwise a
    // newer sign-in or refresh replaced it.
    let (access, refresh, expires_at) = match unsaved {
        Some(u) if u.spent == stored.refresh_token => {
            save(dir, &store, root.clone(), &u.spent, &u.access, &u.refresh, u.expires_at).await;
            (u.access, u.refresh, u.expires_at)
        }
        _ => (stored.access_token.clone(), stored.refresh_token.clone(), stored.expires_at),
    };
    if expires_at - now_ms() > REFRESH_SKEW_MS {
        cache_set(dir, access.clone(), expires_at);
        return Ok(access);
    }

    #[cfg(test)]
    if let Some(hook) = AFTER_FIRST_READ.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        hook();
    }
    let _one_at_a_time = refresh_flock(dir).await;
    // Another process may have rotated the login while this one waited: its login stands, nothing is rotated again.
    let (store, root, stored, refresh) = match Store::load(dir, setting).await {
        Ok((s, r, now)) if now.refresh_token != stored.refresh_token || now.access_token != stored.access_token => {
            if now.expires_at - now_ms() > REFRESH_SKEW_MS {
                cache_set(dir, now.access_token.clone(), now.expires_at);
                return Ok(now.access_token);
            }
            let refresh = now.refresh_token.clone();
            (s, r, now, refresh)
        }
        _ => (store, root, stored, refresh),
    };
    if !store.can_save(&root) {
        // Not refreshed: the server would spend the refresh token and the login could not be written back.
        if stored.expires_at > now_ms() + 30_000 {
            return Ok(stored.access_token);
        }
        anyhow::bail!("Patchbay couldn't renew your Claude sign-in: it is too big to save back to the macOS Keychain. {SIGNIN_HELP}");
    }
    let tokens = refresh_http(&refresh).await?;
    let expires_at_ms = now_ms() + tokens.expires_in.saturating_mul(1000);
    let rotated = tokens.refresh_token.unwrap_or(refresh);
    save(dir, &store, root, &stored.refresh_token, &tokens.access_token, &rotated, expires_at_ms).await;
    cache_set(dir, tokens.access_token.clone(), expires_at_ms);
    Ok(tokens.access_token)
}

/// What to do when Patchbay cannot renew or save the Claude sign-in; ends every such message.
pub(crate) const SIGNIN_HELP: &str = "Run `claude` in a terminal once to sign in again, or use an Anthropic API key instead.";

/// Write a rotated login back. On failure keep it, so the next refresh uses its refresh token
/// instead of the spent one in the store, and the next token read retries the save.
async fn save(dir: &Path, store: &Store, root: Value, spent: &str, access: &str, refresh: &str, expires_at: i64) {
    if let Err(e) = store.write(root, spent, access, refresh, expires_at).await {
        tracing::warn!("Claude login refreshed but not saved, kept in memory for a retry: {e:#}");
        let unsaved = Unsaved { spent: spent.to_owned(), access: access.to_owned(), refresh: refresh.to_owned(), expires_at };
        UNSAVED.lock().unwrap_or_else(|e| e.into_inner()).insert(dir.to_owned(), unsaved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex as StdMutex;

    /// The refresh call does not follow a 3xx: a 307/308 would replay the refresh token to the
    /// redirect target. One hit on the endpoint, none on the target, and an error.
    #[tokio::test]
    async fn the_refresh_call_does_not_follow_a_redirect() {
        use std::sync::atomic::Ordering;
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        for status in [301u16, 302, 303, 307, 308] {
            let (base, first, second) = crate::test_support::redirect_trap(status).await;
            // SAFETY: TEST_LOCK and ENV_LOCK serialise this file's tests that set it; restored below.
            unsafe { std::env::set_var("PATCHBAY_CLAUDE_TOKEN_URL", format!("{base}/token")) };
            let r = refresh_http("RSECRET").await;
            unsafe { std::env::remove_var("PATCHBAY_CLAUDE_TOKEN_URL") };
            assert!(r.is_err(), "{status}");
            assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{status}: followed");
        }
    }

    #[test]
    fn only_a_refused_refresh_token_reads_as_an_expired_login() {
        assert!(refresh_rejected(400, r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#));
        assert!(!refresh_rejected(400, r#"{"error":"invalid_request"}"#));
        assert!(!refresh_rejected(500, r#"{"error":"invalid_grant"}"#));
        assert!(!refresh_rejected(400, "not json"));
    }

    #[tokio::test]
    async fn an_expired_login_says_to_run_login_and_leaks_nothing() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        let base = crate::test_support::error_server(400, r#"{"error":"invalid_grant","error_description":"Refresh token expired RSECRET"}"#).await;
        // SAFETY: TEST_LOCK and ENV_LOCK serialise this file's tests that set it; restored below.
        unsafe { std::env::set_var("PATCHBAY_CLAUDE_TOKEN_URL", format!("{base}/token")) };
        let r = refresh_http("RSECRET").await;
        unsafe { std::env::remove_var("PATCHBAY_CLAUDE_TOKEN_URL") };
        let text = format!("{:#}", r.err().unwrap());
        assert!(text.contains("/login") && !text.contains("RSECRET") && !text.contains("400"), "{text}");
    }

    /// Serialize tests that touch process-wide cache / env.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    fn clear_cache() {
        if let Ok(mut g) = CACHE.write() {
            g.clear();
        }
        UNSAVED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn write_creds(path: &Path, access: &str, refresh: &str, expires_at: i64) {
        let v = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": access,
                "refreshToken": refresh,
                "expiresAt": expires_at,
                "scopes": ["user:inference"],
                "subscriptionType": "max"
            },
            "otherKey": "keep-me"
        });
        std::fs::write(path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    }

    #[test]
    fn env_token_serves_only_the_default_login() {
        let t = || Some("  sk-ant-oat01-abc\n".to_owned());
        assert_eq!(env_token(None, t()).as_deref(), Some("sk-ant-oat01-abc"));
        assert_eq!(env_token(Some(" "), t()).as_deref(), Some("sk-ant-oat01-abc"));
        assert_eq!(env_token(Some("~/.claude-team"), t()), None);
        assert_eq!(env_token(None, Some("  ".into())), None);
        assert_eq!(env_token(None, None), None);
    }

    #[test]
    fn preserves_sibling_keys_on_write() {
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        write_creds(&path, "old-access", "old-refresh", 1);
        let root = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        write_oauth(&path, root, "new-access", "new-refresh", 99).unwrap();
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after["otherKey"], "keep-me");
        assert_eq!(after["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(after["claudeAiOauth"]["refreshToken"], "new-refresh");
        assert_eq!(after["claudeAiOauth"]["expiresAt"], 99);
        assert_eq!(after["claudeAiOauth"]["scopes"][0], "user:inference");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Service name for a `CLAUDE_CONFIG_DIR` setting as Claude Code 2.1.304 derives it: `uB()` in
    /// the binary hashes `(process.env.CLAUDE_CONFIG_DIR ?? join(homedir(), ".claude")).normalize("NFC")`
    /// untouched, and is plain only when the variable is unset or empty. Expected hex is
    /// `sha256(NFC(value))[:8]`, computed outside this code (python hashlib).
    fn service_for(setting: Option<&str>, ambient: Option<&str>) -> String {
        keychain_candidates(setting, ambient, Path::new("/Users/u")).unwrap().primary
    }

    /// The fake home joined with `rest` the way `~/` expands it: by the OS's own join, as
    /// `resolve_dir` does for the directory Claude Code is given. On macOS and Linux that is
    /// `/Users/u/<rest>` (the pinned hashes); on Windows `/Users/u\<rest>`.
    fn home_join(rest: &str) -> String {
        Path::new("/Users/u").join(rest).to_string_lossy().into_owned()
    }

    #[test]
    fn keychain_service_matches_claude_code() {
        // No variable: the plain item.
        assert_eq!(service_for(None, None), "Claude Code-credentials");
        // A real Claude Code item for a secondary directory.
        assert_eq!(service_for(Some("/Users/dfrazer/.claudetvg"), None), "Claude Code-credentials-986364fc");
        // `~/` is expanded the way a shell does before Claude Code sees it.
        assert_eq!(service_for(Some("~/.claudetvg"), None), service_for(Some(&home_join(".claudetvg")), None));
        // Claude Code hashes the string as given: slash, `.` and `//` variants are different items.
        assert_eq!(service_for(Some("/Users/u/.claudetvg"), None), "Claude Code-credentials-facf62bf");
        assert_eq!(service_for(Some("/Users/u/.claudetvg/"), None), "Claude Code-credentials-23e8fe31");
        assert_eq!(service_for(Some("/Users/u/./.claudetvg"), None), "Claude Code-credentials-12b52fb7");
        assert_eq!(service_for(Some("/Users/u//.claudetvg"), None), "Claude Code-credentials-be26a373");
        // Set to the default path (or a symlink to it) it is still a hashed item, not the plain one.
        assert_eq!(service_for(Some("/Users/u/.claude"), None), "Claude Code-credentials-ff2684fe");
        // The ambient variable stands in when the setting names none.
        assert_eq!(service_for(None, Some("/Users/u/.claudetvg/")), "Claude Code-credentials-23e8fe31");
        // NFC: a decomposed name hashes as its composed form (`caf\u{e9}`).
        assert_eq!(service_for(Some("/Users/u/cafe\u{301}"), None), "Claude Code-credentials-27bcdf80");
    }

    /// The ambient variable is never trimmed: only an empty one counts as unset (Claude Code's falsy
    /// test), whitespace is truthy and hashed as-is. The provider setting IS trimmed (typed into a
    /// form): a deliberate difference.
    #[test]
    fn ambient_variable_is_never_trimmed_but_the_setting_is() {
        assert_eq!(service_for(None, Some("")), "Claude Code-credentials");
        // sha256(" ")[:8], and not the plain item a trim would produce.
        assert_eq!(service_for(None, Some(" ")), "Claude Code-credentials-36a9e7f1");
        assert_eq!(service_for(None, Some("/Users/u/.claudetvg ")), "Claude Code-credentials-c73157f9");
        assert_ne!(service_for(None, Some("/Users/u/.claudetvg ")), service_for(None, Some("/Users/u/.claudetvg")));
        assert_eq!(service_for(Some("  /Users/u/.claudetvg  "), None), "Claude Code-credentials-facf62bf");
    }

    /// Only the default directory has a second candidate: the plain item. Another directory's
    /// fallback would be a different account's login.
    #[test]
    fn only_the_default_directory_has_a_fallback() {
        let home = Path::new("/Users/u");
        let c = |s: Option<&str>, a: Option<&str>| keychain_candidates(s, a, home).unwrap();
        assert_eq!(c(Some("~/.claude"), None).fallback.as_deref(), Some("Claude Code-credentials"));
        assert_eq!(c(None, Some("/Users/u/.claude/")).fallback.as_deref(), Some("Claude Code-credentials"));
        assert_eq!(c(Some("/Users/u/.claudetvg"), None).fallback, None);
        assert_eq!(c(None, None).fallback, None);
    }

    /// The resolver, against a fake store (never the real Keychain): variable set => its hashed item;
    /// unset => plain; primary absent => the fallback; both present => the primary, conflict logged.
    #[test]
    fn keychain_resolver_matrix() {
        let home = Path::new("/Users/u");
        let items = |pairs: &[(&str, &str)]| {
            let m: BTreeMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
            move |svc: &str| m.get(svc).cloned()
        };
        let plain = "Claude Code-credentials";
        // `~/.claude` below: sha256("/Users/u/.claude"), `…-ff2684fe` (pinned above), off Windows.
        let hashed_default = service_for(Some(&home_join(".claude")), None);
        let hashed_default = hashed_default.as_str();
        #[cfg(unix)]
        assert_eq!(hashed_default, "Claude Code-credentials-ff2684fe");
        let tvg = "Claude Code-credentials-facf62bf";
        // env set: its hashed item, even though the plain one exists too (another account's).
        let c = keychain_candidates(Some("/Users/u/.claudetvg"), None, home).unwrap();
        assert_eq!(pick_service(&c, &items(&[(tvg, "tvg"), (plain, "default")])), tvg);
        // env unset: plain.
        let c = keychain_candidates(None, Some(""), home).unwrap();
        assert_eq!(pick_service(&c, &items(&[(plain, "default"), (hashed_default, "x")])), plain);
        // A non-default directory whose item is absent does NOT borrow the plain item.
        let c = keychain_candidates(Some("/Users/u/.claudetvg"), None, home).unwrap();
        assert_eq!(pick_service(&c, &items(&[(plain, "default")])), tvg);
        // Default directory named by the variable, primary absent => fallback to plain, logged.
        let c = keychain_candidates(Some("~/.claude"), None, home).unwrap();
        assert_eq!(pick_service(&c, &items(&[(plain, "default")])), plain);
        assert!(KEYCHAIN_CHOICE_LOGS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l == &format!("claude keychain: using {plain} (fallback; primary absent)")));
        // Both present and different: the primary wins and the conflict is logged.
        assert_eq!(pick_service(&c, &items(&[(plain, "default"), (hashed_default, "other")])), hashed_default);
        let logs = KEYCHAIN_CHOICE_LOGS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(logs.iter().any(|l| l.starts_with(&format!("claude keychain: using {hashed_default} (primary; conflict"))), "{logs:?}");
        // Logged once, not per lookup: count THIS line (other tests log into the same vector
        // concurrently, so the vector's length proves nothing).
        let conflict_line = |logs: &[String]| logs.iter().filter(|l| l.starts_with(&format!("claude keychain: using {hashed_default} (primary; conflict"))).count();
        pick_service(&c, &items(&[(plain, "default"), (hashed_default, "other")]));
        pick_service(&c, &items(&[(plain, "default"), (hashed_default, "other")]));
        assert_eq!(conflict_line(&KEYCHAIN_CHOICE_LOGS.lock().unwrap_or_else(|e| e.into_inner())), 1);
        // Both present and the same: just the primary.
        assert_eq!(pick_service(&c, &items(&[(plain, "same"), (hashed_default, "same")])), hashed_default);
    }

    #[test]
    fn inaccessible_primary_is_not_treated_as_missing() {
        let candidates = Candidates { primary: "primary".into(), fallback: Some("fallback".into()) };
        let read = read_candidates(&candidates, |service| {
            assert_eq!(service, "primary", "must not try a different login after denial");
            Err(anyhow!("interaction denied"))
        });
        assert_eq!(read.err().unwrap().to_string(), "interaction denied");
        let read = read_candidates(&candidates, |service| match service {
            "primary" => Ok(Some("login".into())),
            _ => Err(anyhow!("interaction denied")),
        }).unwrap().unwrap();
        assert_eq!(read.service, "primary");
        assert_eq!(read.raw, "login");
    }

    #[test]
    fn securestorage_variable_is_warned_about() {
        assert_eq!(securestorage_warning(true), Some("CLAUDE_SECURESTORAGE_CONFIG_DIR set; unmodelled — Keychain lookups may miss"));
        assert_eq!(securestorage_warning(false), None);
    }

    /// `access_token` threads the directory setting to the item lookup: a trailing-slash setting
    /// reads the `…-23e8fe31` item, not the one for the normalized path. Fake Keychain only.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn access_token_reads_the_item_named_by_the_setting() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_cache();
        let _env = ENV_LOCK.lock().await;
        set_test_env(Some(PathBuf::from("/Users/u")), Some(String::new()));
        let creds = |t: &str| format!(r#"{{"claudeAiOauth":{{"accessToken":"{t}","refreshToken":"r","expiresAt":{}}}}}"#, now_ms() + 3_600_000);
        *FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()) = BTreeMap::from([
            ("Claude Code-credentials-23e8fe31".to_owned(), creds("tok-slash")),
            ("Claude Code-credentials-facf62bf".to_owned(), creds("tok-normalized")),
        ]);
        let got = access_token(Some("/Users/u/.claudetvg/")).await.unwrap();
        FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        set_test_env(None, None);
        clear_cache();
        assert_eq!(got, "tok-slash");
    }

    /// The tier lookup reads the item the token lookup reads, for every class where the two used to
    /// disagree (a tier-side guess from the resolved path). Same raw setting in, same item out.
    /// Fake store only.
    #[test]
    fn tier_and_token_lookups_pick_the_same_item() {
        let home = Path::new("/Users/u");
        let creds = |tier: &str| format!(r#"{{"claudeAiOauth":{{"accessToken":"t","refreshToken":"r","expiresAt":1,"rateLimitTier":"{tier}"}}}}"#);
        // (setting, ambient, the service Claude Code uses, so the one holding "right")
        let classes: [(Option<&str>, Option<&str>, String); 6] = [
            (Some("~/.claudetvg/"), None, service_for(Some(&home_join(".claudetvg/")), None)),
            (Some("/Users/u/.claudetvg/"), None, "Claude Code-credentials-23e8fe31".into()),
            // `…-ff2684fe` off Windows (pinned in `keychain_service_matches_claude_code`).
            (Some("~/.claude"), None, service_for(Some(&home_join(".claude")), None)),
            (Some("/Users/u/.claude/"), None, "Claude Code-credentials-e28f4e3b".into()),
            (None, Some("/Users/u/.claudetvg "), "Claude Code-credentials-c73157f9".into()),
            (None, Some("/Users/u/.claudetvg"), "Claude Code-credentials-facf62bf".into()),
        ];
        for (setting, ambient, right) in classes {
            // The item Claude Code reads holds "right"; the normalized-path item holds "wrong".
            let store: BTreeMap<String, String> = BTreeMap::from([
                ("Claude Code-credentials-facf62bf".to_owned(), creds("wrong")),
                ("Claude Code-credentials".to_owned(), creds("wrong")),
            ])
            .into_iter()
            .chain([(right.clone(), creds("right"))])
            .collect();
            let get = |svc: &str| store.get(svc).cloned();
            let chosen = chosen_service(setting, ambient, home, &get).unwrap();
            assert_eq!(chosen, right, "token side: {setting:?} {ambient:?}");
            assert_eq!(keychain_tier_with(setting, ambient, home, &get).as_deref(), Some("right"), "tier side: {setting:?} {ambient:?}");
        }
    }

    /// `account_for` carries the setting to the tier lookup: with a trailing-slash setting the
    /// profile's tier matches the item named for that exact string; reading the normalized path's
    /// item or the plain one instead would contradict the profile and leave the account unidentified.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn account_for_reads_the_tier_from_the_item_the_setting_names() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        let base = crate::test_support::TestDir::new("pb", "claude-auth");
        let dir = base.join(".claudetvg");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "u1", "organizationUuid": "o1", "userRateLimitTier": "tier-right"
        }});
        std::fs::write(dir.join(".claude.json"), profile.to_string()).unwrap();
        set_test_env(Some(base.to_path_buf()), Some(String::new()));
        let setting = format!("{}/", dir.to_string_lossy());
        let creds = |tier: &str| format!(r#"{{"claudeAiOauth":{{"accessToken":"t","refreshToken":"r","expiresAt":1,"rateLimitTier":"{tier}"}}}}"#);
        *FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()) = BTreeMap::from([
            (keychain_service(Some(&setting)), creds("tier-right")),
            (keychain_service(Some(&dir.to_string_lossy())), creds("tier-wrong")),
            (keychain_service(None), creds("tier-wrong")),
        ]);
        let (_, _, _) = Store::load(&dir, Some(&setting)).await.unwrap();
        let (_, _, _) = Store::load(&dir, dir.to_str()).await.unwrap();
        assert_eq!(account_for(dir.to_str()).unwrap().0, dir.to_string_lossy());
        let got = account_for(Some(&setting)).unwrap();
        FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        set_test_env(None, None);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(got.0, "u1:o1");
    }

    /// The tier side takes the same fallback as the token side: the default directory named by the
    /// variable (`~/.claude`) with only the plain item present reads its tier from the plain item.
    #[test]
    fn tier_side_falls_back_to_the_plain_item_for_the_default_directory() {
        let home = Path::new("/Users/u");
        let plain = "Claude Code-credentials";
        let store: BTreeMap<String, String> = BTreeMap::from([(
            plain.to_owned(),
            r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r","expiresAt":1,"rateLimitTier":"from-plain"}}"#.to_owned(),
        )]);
        let get = |svc: &str| store.get(svc).cloned();
        assert_eq!(chosen_service(Some("~/.claude"), None, home, &get).unwrap(), plain, "token side");
        assert_eq!(keychain_tier_with(Some("~/.claude"), None, home, &get).as_deref(), Some("from-plain"), "tier side");
        // A directory that is not the default never borrows the plain item.
        assert_eq!(keychain_tier_with(Some("/Users/u/.claudetvg"), None, home, &get), None);
    }

    /// `default_plan_account` has its exact setting (none: the ambient variable), so with the variable
    /// exported WITH a trailing slash its tier comes from the item that exact string names. The old
    /// form (resolve the path, then guess the setting from it) read the normalized path's item, whose
    /// tier here disagrees with the profile and would have left the account unidentified.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn default_plan_account_reads_the_item_the_ambient_variable_names() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        let base = crate::test_support::TestDir::new("pb", "claude-auth");
        let dir = base.join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        // The default directory's profile sits beside it, in HOME.
        let profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "u", "organizationUuid": "o", "userRateLimitTier": "t1"
        }});
        std::fs::write(base.join(".claude.json"), profile.to_string()).unwrap();
        let ambient = format!("{}/", dir.to_string_lossy());
        set_test_env(Some(base.to_path_buf()), Some(ambient.clone()));
        let creds = |tier: &str| format!(r#"{{"claudeAiOauth":{{"accessToken":"t","refreshToken":"r","expiresAt":1,"rateLimitTier":"{tier}"}}}}"#);
        *FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()) = BTreeMap::from([
            // What Claude Code reads for CLAUDE_CONFIG_DIR=<dir>/ : the profile's tier.
            (keychain_service(Some(&ambient)), creds("t1")),
            // What a guess from the normalized path would read: another tier (a different login).
            (keychain_service(Some(&dir.to_string_lossy())), creds("t2")),
            (keychain_service(None), creds("t2")),
        ]);
        let (_, _, _) = Store::load(&dir, None).await.unwrap();
        let (_, _, _) = Store::load(&dir, dir.to_str()).await.unwrap();
        assert_eq!(account_for(dir.to_str()).unwrap().0, dir.to_string_lossy());
        let got = crate::default_plan_account();
        FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        set_test_env(None, None);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(got.0, "u:o");
    }

    #[test]
    fn tier_setting_guess_only_for_callers_with_a_bare_path() {
        let home = Path::new("/Users/u");
        let g = |d: &str, a: Option<&str>| tier_setting_guess(Path::new(d), a, home);
        assert_eq!(g("/Users/u/.claude", None), None);
        assert_eq!(g("/Users/u/.claude", Some("")), None);
        assert_eq!(g("/Users/u/.claude", Some("/Users/u/.claude")), Some("/Users/u/.claude".into()));
        assert_eq!(g("/Users/u/.claudetvg", None), Some("/Users/u/.claudetvg".into()));
    }

    /// `canonical_dir` is bounded on symlink cycles and self-links (it follows links at most 8
    /// deep); run on a thread so a regression fails here instead of hanging the test binary.
    #[cfg(unix)]
    #[test]
    fn canonical_dir_terminates_on_symlink_cycles() {
        let base = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&base).unwrap();
        let (a, b, me) = (base.join("a"), base.join("b"), base.join("me"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        std::os::unix::fs::symlink(&me, &me).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let paths = vec![a.join("x/y"), b.clone(), me.join("z")];
        std::thread::spawn(move || {
            let out: Vec<PathBuf> = paths.iter().map(|p| canonical_dir(p)).collect();
            let _ = tx.send(out);
        });
        let out = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("canonical_dir looped on a symlink cycle");
        assert_eq!(out.len(), 3);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The key `account` produces from a real Claude Code profile (UUIDs) passes the sender gate.
    #[test]
    fn a_real_claude_account_key_passes_the_sender_gate() {
        let _env = ENV_LOCK.blocking_lock();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "d6f72690-3451-4e35-afa6-d653c2ce62ad",
            "organizationUuid": "25c4ff7e-72e8-4c05-b845-c761306a53cc"
        }});
        std::fs::write(dir.join(".claude.json"), profile.to_string()).unwrap();
        let key = account(&dir).0;
        assert_eq!(key, "d6f72690-3451-4e35-afa6-d653c2ce62ad:25c4ff7e-72e8-4c05-b845-c761306a53cc");
        assert!(crate::is_portable_plan_account(&key));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Run by `test_support::tests::an_exported_home_is_ignored` with a decoy HOME exported: with no
    /// pin, `home()` is the scratch home whatever `$HOME` says.
    #[test]
    fn unpinned_home_is_the_scratch_home() {
        if crate::test_support::real_home_requested() {
            return;
        }
        let _env = ENV_LOCK.blocking_lock();
        assert_eq!(test_pin().0, None);
        assert_eq!(home().unwrap(), crate::test_support::sandbox_home());
    }

    #[test]
    fn account_comes_from_claude_json() {
        let _env = ENV_LOCK.blocking_lock();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(account(&dir), (dir.to_string_lossy().into_owned(), None), "no record: the path");
        let v = serde_json::json!({ "oauthAccount": { "accountUuid": "u1", "organizationUuid": "o1", "organizationName": "Team" } });
        std::fs::write(dir.join(".claude.json"), v.to_string()).unwrap();
        assert_eq!(account(&dir), ("u1:o1".into(), Some("Team".into())));
        // Caught mid-write: still the same account.
        std::fs::write(dir.join(".claude.json"), "{\"oauthAcc").unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(dir.join(".claude.json")).unwrap().set_modified(later).unwrap();
        assert_eq!(account(&dir), ("u1:o1".into(), Some("Team".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_account_key_detects_config_dir_fallbacks() {
        assert!(is_path_account_key("/home/molly/.claude"));
        assert!(is_path_account_key("~/foo/.claude"));
        // A Windows member's path key counts as machine-local on a unix receiver too.
        assert!(is_path_account_key(r"C:\Users\DavidFrazer\.claude"));
        // A unix member's path as a Windows receiver resolves it (rooted, no drive).
        assert!(is_path_account_key(r"\home\molly\.claude"));
        assert!(!is_path_account_key("d6f72690-3451-4e35-afa6-d653c2ce62ad:25c4ff7e-72e8-4c05-b845-c761306a53cc"));
        assert!(!is_path_account_key("u2:o2"));
    }

    /// A stored login whose rate-limit tier the profile doesn't describe is a different
    /// account than the profile claims: the directory's path is used instead, so reports
    /// from that login never land under the profile's account key.
    #[test]
    fn a_login_the_profile_does_not_describe_stays_unidentified() {
        let _env = ENV_LOCK.blocking_lock();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "u1", "organizationUuid": "o1", "organizationName": "Team",
            "userRateLimitTier": "default_claude_max_5x", "organizationRateLimitTier": "default_raven"
        }});
        let login = |tier: &str| {
            serde_json::json!({ "claudeAiOauth": {
                "accessToken": "t", "refreshToken": "r", "expiresAt": 1, "rateLimitTier": tier
            }})
            .to_string()
        };
        std::fs::write(dir.join(".claude.json"), profile.to_string()).unwrap();
        std::fs::write(dir.join(".credentials.json"), login("default_claude_max_5x")).unwrap();
        assert_eq!(account(&dir).0, "u1:o1", "a matching tier: the portable account");
        assert_eq!(account(&dir).1.as_deref(), Some("Team"));
        // Re-signed into another plan; `.claude.json` still describes the old login. The
        // credentials' mtime is the re-sign-in signal, so move it explicitly (writes in a
        // test can share a timestamp on coarse filesystems).
        let bump = |at: std::time::SystemTime| {
            let f = std::fs::File::options().write(true).open(dir.join(".credentials.json")).unwrap();
            f.set_modified(at).unwrap();
        };
        std::fs::write(dir.join(".credentials.json"), login("default_claude_ai")).unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(10);
        bump(later);
        assert_eq!(
            account(&dir),
            (dir.to_string_lossy().into_owned(), None),
            "a login the profile doesn't describe: never the profile's key"
        );
        // The login catches up with the profile: the portable key returns.
        std::fs::write(dir.join(".credentials.json"), login("default_claude_max_5x")).unwrap();
        bump(later + std::time::Duration::from_secs(10));
        assert_eq!(account(&dir).0, "u1:o1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A long-running `claude` process on another account can flush its stale in-memory
    /// `oauthAccount` into `.claude.json` even though this directory's credentials have not
    /// changed. Once `account` has verified a profile against this directory's login tier, a
    /// contradicted profile overwrite keeps the verified portable key instead of flipping
    /// accounts or dropping to a path key.
    #[test]
    fn stale_profile_overwrite_keeps_verified_account() {
        let _env = ENV_LOCK.blocking_lock();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let pro_profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "u1", "organizationUuid": "o-pro", "organizationName": "Personal",
            "organizationRateLimitTier": "default_claude_ai"
        }});
        let team_profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "u1", "organizationUuid": "o-team", "organizationName": "Vizius",
            "userRateLimitTier": "default_claude_max_5x", "organizationRateLimitTier": "default_raven"
        }});
        let login = serde_json::json!({ "claudeAiOauth": {
            "accessToken": "t", "refreshToken": "r", "expiresAt": 1, "rateLimitTier": "default_claude_ai"
        }});
        std::fs::write(dir.join(".claude.json"), pro_profile.to_string()).unwrap();
        std::fs::write(dir.join(".credentials.json"), login.to_string()).unwrap();
        assert_eq!(account(&dir), ("u1:o-pro".to_owned(), Some("Personal".to_owned())));

        // Stale writer overwrites `.claude.json` with `o-team`, while `.credentials.json` stays on `default_claude_ai`.
        std::fs::write(dir.join(".claude.json"), team_profile.to_string()).unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(dir.join(".claude.json"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(
            account(&dir),
            ("u1:o-pro".to_owned(), Some("Personal".to_owned())),
            "contradicted overwrite must keep the verified account for this login tier"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_only_credentials_file_is_not_a_claude_login() {
        let _env = ENV_LOCK.lock().await;
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".credentials.json");
        assert!(!has_file_login(&file));
        std::fs::write(&file, r#"{"mcpOAuth":{"srv":{"accessToken":"x"}}}"#).unwrap();
        assert!(!has_file_login(&file));
        // An MCP-only file sends the login lookup to the Keychain, not to the file's parser.
        #[cfg(target_os = "macos")]
        assert!(format!("{:#}", Store::load(&dir, dir.to_str()).await.err().unwrap()).contains("not found in the Keychain"));
        std::fs::write(&file, r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r","expiresAt":1}}"#).unwrap();
        assert!(has_file_login(&file));
        assert!(matches!(Store::load(&dir, dir.to_str()).await.unwrap().0, Store::File(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No credentials at all (or a profile without tiers) leaves the profile's key alone:
    /// there is nothing to contradict it.
    #[test]
    fn without_a_readable_login_the_profile_key_stands() {
        let _env = ENV_LOCK.blocking_lock();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = serde_json::json!({ "oauthAccount": {
            "accountUuid": "u1", "organizationUuid": "o1", "userRateLimitTier": "default_claude_max_5x"
        }});
        std::fs::write(dir.join(".claude.json"), profile.to_string()).unwrap();
        assert_eq!(account(&dir).0, "u1:o1");
        // A profile that names no tiers cannot be contradicted.
        let bare = serde_json::json!({ "oauthAccount": { "accountUuid": "u2", "organizationUuid": "o2" } });
        let dir2 = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir2.join(".claude.json"), bare.to_string()).unwrap();
        std::fs::write(
            dir2.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"r","expiresAt":1,"rateLimitTier":"pro"}}"#,
        )
        .unwrap();
        assert_eq!(account(&dir2).0, "u2:o2");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn resolve_dir_expands_home() {
        let _env = ENV_LOCK.blocking_lock();
        let home = home().unwrap();
        assert_eq!(resolve_dir(Some(" ~/.claudetvg ")).unwrap(), home.join(".claudetvg"));
        assert_eq!(resolve_dir(Some("/x/y")).unwrap(), PathBuf::from("/x/y"));
        assert_eq!(resolve_dir(Some("")).unwrap(), config_dir().unwrap());
    }

    /// Two directories are two accounts: neither's cached token answers for the other.
    #[tokio::test]
    async fn caches_each_account_separately() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_cache();
        let base = crate::test_support::TestDir::new("pb", "claude-auth");
        let (a, b) = (base.join("a"), base.join("b"));
        for (d, t) in [(&a, "token-a"), (&b, "token-b")] {
            std::fs::create_dir_all(d).unwrap();
            write_creds(&d.join(".credentials.json"), t, "r", now_ms() + 60 * 60 * 1000);
        }
        assert_eq!(access_token(a.to_str()).await.unwrap(), "token-a");
        assert_eq!(access_token(b.to_str()).await.unwrap(), "token-b");
        assert_eq!(access_token(a.to_str()).await.unwrap(), "token-a");
        clear_cache();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_oauth_requires_login() {
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        std::fs::write(&path, r#"{"foo":1}"#).unwrap();
        let err = read_oauth(&path).unwrap_err().to_string();
        assert!(err.contains("no Claude Code login"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn returns_fresh_token_without_http() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_cache();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".credentials.json");
        write_creds(&path, "fresh-token", "r", now_ms() + 60 * 60 * 1000);
        let t = access_token(dir.to_str()).await.unwrap();
        assert_eq!(t, "fresh-token");
        clear_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live check against Anthropic with the machine's Claude Code login.
    /// `cargo test --lib live_claude_login -- --ignored --nocapture`
    #[tokio::test]
    // Manual test. If it needs your real home or logins, run it with PB_TEST_REAL_HOME=1 (see test_support).
    #[ignore]
    async fn live_claude_login_models_and_chat() {
        let token = access_token(None).await.expect("Claude Code login");
        let models = crate::providers::discover_models(
            &crate::db::ProviderKind::Anthropic,
            "https://api.anthropic.com/v1",
            Some(&token),
            crate::providers::Auth::ClaudeLogin,
        )
        .await
        .expect("discover models");
        assert!(!models.is_empty(), "expected at least one model");
        eprintln!("discovered {} models; first={}", models.len(), models[0].id);

        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let resp = client
            .post("https://api.anthropic.com/v1/messages")
            .bearer_auth(&token)
            .header("anthropic-version", crate::providers::ANTHROPIC_VERSION)
            .header("anthropic-beta", OAUTH_BETA)
            .json(&serde_json::json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 32,
                "messages": [{"role": "user", "content": "Reply with exactly: ok"}]
            }))
            .send()
            .await
            .expect("messages request");
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        assert!(status.is_success(), "messages {status}: {body}");
        assert!(body.contains("ok") || body.contains("OK") || body.contains("text"), "{body}");
        eprintln!("chat reply ok ({status})");
    }

    #[tokio::test]
    async fn refreshes_expired_token_and_rewrites_file() {
        assert_refresh_persists(false).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn refreshes_expired_token_and_updates_the_same_keychain_item() {
        assert_refresh_persists(true).await;
    }

    async fn assert_refresh_persists(in_keychain: bool) {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        clear_cache();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("refresh_token"));
            assert!(req.contains(CLIENT_ID));
            let body = r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".credentials.json");
        write_creds(&path, "stale", "old-refresh", now_ms() - 1000);
        #[cfg(target_os = "macos")]
        let service = keychain_service(dir.to_str());
        #[cfg(target_os = "macos")]
        if in_keychain {
            let raw = std::fs::read_to_string(&path).unwrap();
            FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).insert(service.clone(), raw);
            std::fs::remove_file(&path).unwrap();
        }

        // SAFETY: single-threaded under TEST_LOCK; restored below.
        unsafe {
            std::env::set_var(
                "PATCHBAY_CLAUDE_TOKEN_URL",
                format!("http://{addr}/v1/oauth/token"),
            );
        }
        let t = access_token(dir.to_str()).await.unwrap();
        unsafe {
            std::env::remove_var("PATCHBAY_CLAUDE_TOKEN_URL");
        }
        assert_eq!(t, "rotated-access");
        let raw = if in_keychain {
            #[cfg(not(target_os = "macos"))]
            unreachable!("Claude Keychain is macOS only");
            #[cfg(target_os = "macos")]
            {
                assert!(!path.exists());
                FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).remove(&service).unwrap()
            }
        } else {
            std::fs::read_to_string(&path).unwrap()
        };
        let after: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(after["claudeAiOauth"]["accessToken"], "rotated-access");
        assert_eq!(after["claudeAiOauth"]["refreshToken"], "rotated-refresh");
        assert_eq!(after["otherKey"], "keep-me");
        server.join().unwrap();
        clear_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another process rotated the login between this one's first read and its refresh: that login is used,
    /// no refresh call goes out and nothing is written.
    #[tokio::test]
    async fn a_login_another_process_just_rotated_is_used_not_rotated_again() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_cache();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".credentials.json");
        write_creds(&path, "stale", "old-refresh", now_ms() - 1000);
        let rewrite = path.clone();
        *AFTER_FIRST_READ.lock().unwrap() = Some(Box::new(move || write_creds(&rewrite, "their-access", "their-refresh", now_ms() + 3_600_000)));
        // SAFETY: serialised by TEST_LOCK; no refresh may be made, so the endpoint is unreachable on purpose.
        unsafe { std::env::set_var("PATCHBAY_CLAUDE_TOKEN_URL", "http://127.0.0.1:9/never") };
        let got = access_token(dir.to_str()).await;
        unsafe { std::env::remove_var("PATCHBAY_CLAUDE_TOKEN_URL") };
        *AFTER_FIRST_READ.lock().unwrap() = None;
        assert_eq!(got.unwrap(), "their-access");
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["claudeAiOauth"]["refreshToken"], "their-refresh", "their login was left as it is");
        clear_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two refreshes of one login in two processes (two descriptors here) run one at a time.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_refresh_of_one_login_waits_for_the_first() {
        let dir = crate::test_support::TestDir::new("pb", "claude-flock");
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let first = refresh_flock(&dir).await;
        assert!(first.0.is_some(), "the lock was taken");
        let blocked = tokio::time::timeout(std::time::Duration::from_millis(300), refresh_flock(&dir)).await;
        assert!(blocked.is_err(), "the second waits while the first is held");
        let other = tokio::time::timeout(std::time::Duration::from_secs(2), refresh_flock(&dir.join("other"))).await;
        assert!(other.is_ok(), "another login is not held up");
        drop(first);
        let second = tokio::time::timeout(std::time::Duration::from_secs(3), refresh_flock(&dir)).await.expect("the second proceeds once the first is released");
        assert!(second.0.is_some());
    }

    /// An item too big to be saved in one `security -i` line is NOT refreshed: the server would spend the refresh
    /// token and the login could not be written back, leaving Claude Code logged out. The token endpoint is never
    /// reached; a still-valid access token is used, otherwise the error says what to do.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_login_too_big_to_save_is_not_refreshed() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        clear_cache();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let service = keychain_service(dir.to_str());
        let big = |expires_at: i64| {
            serde_json::json!({
                "claudeAiOauth": { "accessToken": "still-here", "refreshToken": "r", "expiresAt": expires_at },
                "mcpOAuth": { "pad": "x".repeat(300_000) }
            })
            .to_string()
        };
        // SAFETY: serialised by TEST_LOCK/ENV_LOCK; restored below.
        unsafe { std::env::set_var("PATCHBAY_CLAUDE_TOKEN_URL", format!("http://{addr}/v1/oauth/token")) };
        // Expiring inside the refresh skew but not expired: the access token is used.
        FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).insert(service.clone(), big(now_ms() + 60_000));
        assert_eq!(access_token(dir.to_str()).await.unwrap(), "still-here");
        // Expired: nothing to use, and nothing is refreshed.
        clear_cache();
        FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).insert(service.clone(), big(now_ms() - 1000));
        let e = access_token(dir.to_str()).await.unwrap_err().to_string();
        unsafe { std::env::remove_var("PATCHBAY_CLAUDE_TOKEN_URL") };
        assert_eq!(e, "Patchbay couldn't renew your Claude sign-in: it is too big to save back to the macOS Keychain. Run `claude` in a terminal once to sign in again, or use an Anthropic API key instead.");
        assert!(matches!(listener.accept(), Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock), "the token endpoint was reached");
        FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).remove(&service);
        clear_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_is_saved_only_over_the_login_it_spent() {
        let raw = r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"spent","expiresAt":1,"scopes":["x"]},"mcpOAuth":{"k":1}}"#;
        let saved: Value = serde_json::from_str(&rotate_login(raw, "item", "spent", "a2", "r2", 9).unwrap()).unwrap();
        assert_eq!(saved["claudeAiOauth"]["refreshToken"], "r2");
        assert_eq!(saved["claudeAiOauth"]["scopes"][0], "x");
        assert_eq!(saved["mcpOAuth"]["k"], 1);
        let err = rotate_login(raw, "item", "other", "a2", "r2", 9).unwrap_err().to_string();
        assert!(err.contains("changed since Patchbay read it"), "{err}");
    }

    /// A save that fails after the server rotated must not strand the login on the spent token.
    #[tokio::test]
    async fn unsaved_rotation_is_used_for_the_next_refresh() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = ENV_LOCK.lock().await;
        clear_cache();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            // expires_in 0 makes the second access_token call refresh again.
            for (spent, body) in [
                ("old-refresh", r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":0}"#),
                ("refresh-1", r#"{"access_token":"access-2","refresh_token":"refresh-2","expires_in":3600}"#),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.contains(&format!(r#""refresh_token":"{spent}""#)), "expected {spent}: {req}");
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        let dir = crate::test_support::TestDir::new("pb", "claude-auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".credentials.json");
        write_creds(&path, "stale", "old-refresh", now_ms() - 1000);
        // A directory where write_oauth puts its temp file makes every save fail, even as root.
        std::fs::create_dir(dir.join(format!(".credentials.{}.tmp", std::process::id()))).unwrap();
        // SAFETY: single-threaded under TEST_LOCK; restored below.
        unsafe { std::env::set_var("PATCHBAY_CLAUDE_TOKEN_URL", format!("http://{addr}/v1/oauth/token")) };
        let first = access_token(dir.to_str()).await;
        let second = access_token(dir.to_str()).await;
        unsafe { std::env::remove_var("PATCHBAY_CLAUDE_TOKEN_URL") };
        assert_eq!(first.unwrap(), "access-1");
        assert_eq!(second.unwrap(), "access-2");
        server.join().unwrap();
        let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk["claudeAiOauth"]["refreshToken"], "old-refresh", "the save really failed");
        clear_cache();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
