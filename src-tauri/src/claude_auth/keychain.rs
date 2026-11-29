//! Claude Code's macOS login Keychain items, read and written in a worker process so a Keychain
//! wait or dialog never blocks the app.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::process::Stdio;
use std::time::{Duration, Instant};

#[cfg(not(test))]
use anyhow::anyhow;
use anyhow::{Context, Result, ensure};
use security_framework::os::macos::keychain::{SecKeychain, SecPreferencesDomain};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::{
    Candidates, ClaudeAiOauth, KeychainLogin, note_keychain_choice, parse_oauth, read_candidates, rotate_login,
};

const WORKER_FLAG: &str = "--claude-keychain-worker";
#[cfg(not(test))]
const IO_TIMEOUT: Duration = Duration::from_secs(4);
/// Long enough to read and answer the macOS access dialog.
#[cfg(not(test))]
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);
/// A read still waiting on its dialog after this is stopped, so a hung worker cannot hold the item.
#[cfg(not(test))]
const DIALOG_LIMIT: Duration = Duration::from_secs(30 * 60);
const TIER_TTL: Duration = Duration::from_secs(60);
const ACCESS_HELP: &str = "Claude Code Keychain access failed. On the Mac, unlock the login Keychain and choose Always Allow when macOS asks whether Patchbay may use the Claude Code item. For unattended use, set CLAUDE_CODE_OAUTH_TOKEN in Patchbay's environment and leave the provider's Claude config directory blank, or use an Anthropic API key.";

#[derive(Serialize, Deserialize)]
enum Request {
    /// `interactive`: the read serves a login request, so macOS may ask the user for access.
    /// Background tier lookups pass false and never show a dialog.
    Read { candidates: Candidates, interactive: bool },
    /// Save a login the server already rotated. Always interactive, never killed, and only
    /// applied while the item still holds `spent_refresh`, so a newer sign-in is not overwritten.
    Update { service: String, spent_refresh: String, access_token: String, refresh_token: String, expires_at: i64 },
}

impl Request {
    fn interactive(&self) -> bool {
        !matches!(self, Request::Read { interactive: false, .. })
    }

    /// The item a dialog would name: the login's primary service for a read.
    #[cfg_attr(test, allow(dead_code))]
    fn item(&self) -> &str {
        match self {
            Request::Read { candidates, .. } => &candidates.primary,
            Request::Update { service, .. } => service,
        }
    }
}

type Response = std::result::Result<Option<KeychainLogin>, String>;

/// Run before desktop or daemon initialization. The legacy Keychain UI switch is process-wide,
/// so only the worker changes it. Secrets travel over private pipes, never arguments or logs.
pub fn run_keychain_worker() -> Option<Result<()>> {
    (std::env::args_os().nth(1).as_deref() == Some(WORKER_FLAG.as_ref())).then(|| {
        ensure!(
            launched_by_patchbay()?,
            "the Claude Keychain worker must be launched by Patchbay"
        );
        let request = serde_json::from_reader(std::io::stdin().lock())
            .context("read Claude Keychain request")?;
        let result: Response = handle(request).map_err(|e| format!("{e:#}"));
        serde_json::to_writer(std::io::stdout().lock(), &result)
            .context("write Claude Keychain response")
    })
}

fn launched_by_patchbay() -> Result<bool> {
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most the supplied buffer length.
    let len =
        unsafe { libc::proc_pidpath(libc::getppid(), path.as_mut_ptr().cast(), path.len() as u32) };
    let executable = std::env::current_exe()?.canonicalize()?;
    Ok(len > 0 && path.get(..len as usize) == Some(executable.as_os_str().as_bytes()))
}

/// Claude Code's item names: `Claude Code-credentials`, optionally `-` and 8 lowercase hex digits.
fn is_claude_item(service: &str) -> bool {
    service == "Claude Code-credentials"
        || service.strip_prefix("Claude Code-credentials-").is_some_and(|h| {
            h.len() == 8 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

fn handle(request: Request) -> Result<Option<KeychainLogin>> {
    // Any same-user process can start this binary under a Patchbay parent, so the worker itself
    // must refuse anything but Claude Code's items: no dialogs or writes for other secrets.
    let named = match &request {
        Request::Read { candidates, .. } => {
            is_claude_item(&candidates.primary) && candidates.fallback.as_deref().is_none_or(is_claude_item)
        }
        Request::Update { service, .. } => is_claude_item(service),
    };
    ensure!(named, "the Claude Keychain worker only handles Claude Code login items");
    let interactive = request.interactive();
    // Only "Always Allow" on this dialog adds Patchbay to the item's partition list; Keychain
    // Access cannot, and an ad-hoc signed update needs it again.
    let _no_ui = (!interactive).then(SecKeychain::disable_user_interaction).transpose()?;
    let account = std::env::var("USER").context("USER is not set")?;
    ensure!(!account.is_empty(), "USER is empty");
    let keychain = SecKeychain::default_for_domain(SecPreferencesDomain::User)?;
    match request {
        Request::Read { candidates, .. } => {
            let primary_found = std::cell::Cell::new(false);
            read_candidates(&candidates, |service| {
                // After the primary is found the fallback is read only to log a conflict: never ask for it.
                let _quiet = (interactive && primary_found.get())
                    .then(SecKeychain::disable_user_interaction)
                    .transpose()?;
                let found = match keychain.find_generic_password(service, &account) {
                    Ok((password, _)) => Some(std::str::from_utf8(&password)?.to_owned()),
                    Err(e) if e.code() == -25300 => None, // errSecItemNotFound
                    Err(e) => return Err(e.into()),
                };
                if service == candidates.primary {
                    primary_found.set(found.is_some());
                }
                Ok(found)
            })
        }
        Request::Update { service, spent_refresh, access_token, refresh_token, expires_at } => {
            let (current, mut item) = keychain.find_generic_password(&service, &account)?;
            let updated = rotate_login(std::str::from_utf8(&current)?, &service, &spent_refresh, &access_token, &refresh_token, expires_at)?;
            item.set_password(updated.as_bytes())?;
            Ok(None)
        }
    }
}

async fn exchange(
    command: tokio::process::Command,
    input: Vec<u8>,
    deadline: Duration,
) -> Result<Vec<u8>> {
    tokio::time::timeout(deadline, run_worker(command, input, true))
        .await
        .context("Claude Keychain worker timed out")?
}

async fn run_worker(mut command: tokio::process::Command, input: Vec<u8>, kill_on_drop: bool) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(kill_on_drop)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .context("Claude Keychain worker has no input pipe")?;
    stdin.write_all(&input).await?;
    drop(stdin);
    let output = child.wait_with_output().await?;
    ensure!(
        output.status.success(),
        "Claude Keychain worker exited with {}",
        output.status
    );
    Ok(output.stdout)
}

/// Keychain items with a macOS dialog waiting for an answer.
static OPEN_DIALOGS: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());

/// Held while an interactive worker runs; dropping it lets the next request for `0` ask again.
struct OpenDialog(String);

impl OpenDialog {
    /// Refuse a second dialog for the same item: it would stack on the first.
    fn claim(item: &str) -> Result<Self> {
        let mut open = OPEN_DIALOGS.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(
            open.insert(item.to_owned()),
            "a macOS Keychain dialog for {item} is waiting for an answer on this Mac; choose Always Allow there, then retry"
        );
        Ok(Self(item.to_owned()))
    }
}

impl Drop for OpenDialog {
    fn drop(&mut self) {
        OPEN_DIALOGS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

#[cfg(not(test))]
async fn request(request: Request) -> Result<Option<KeychainLogin>> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg(WORKER_FLAG)
        .env_clear()
        .env("USER", std::env::var_os("USER").context("USER is not set")?);
    let input = serde_json::to_vec(&request)?;
    let output = if request.interactive() {
        let dialog = OpenDialog::claim(request.item())?;
        let read = matches!(request, Request::Read { .. });
        // The caller gives up after PROMPT_TIMEOUT, the worker does not: macOS applies a late
        // Always Allow only for the process that asked, so killing it leaves a dialog that grants nothing.
        let worker = tokio::spawn(async move {
            let _dialog = dialog;
            if read {
                tokio::time::timeout(DIALOG_LIMIT, run_worker(command, input, true))
                    .await
                    .context("the macOS Keychain dialog was not answered in 30 minutes")?
            } else {
                // A rotated login is saved even if Patchbay quits meanwhile: its old refresh token is spent.
                run_worker(command, input, false).await
            }
        });
        tokio::time::timeout(PROMPT_TIMEOUT, worker).await.map_err(|_| {
            anyhow!("the macOS Keychain dialog was not answered within {} s; it stays open and still works", PROMPT_TIMEOUT.as_secs())
        })???
    } else {
        // Background lookups can be asked for many directories at once (plan reports): cap the workers.
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let _slot = SLOTS.acquire().await?;
        exchange(command, input, IO_TIMEOUT).await?
    };
    serde_json::from_slice::<Response>(&output)?.map_err(anyhow::Error::msg)
}

#[cfg(test)]
async fn request(request: Request) -> Result<Option<KeychainLogin>> {
    match request {
        Request::Read { candidates, .. } => fake_read(&candidates),
        Request::Update { service, spent_refresh, access_token, refresh_token, expires_at } => {
            let mut entries = super::FAKE_KEYCHAIN
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let raw = entries.get_mut(&service).context("item not found")?;
            *raw = rotate_login(raw, &service, &spent_refresh, &access_token, &refresh_token, expires_at)?;
            Ok(None)
        }
    }
}

#[cfg(test)]
fn fake_read(candidates: &Candidates) -> Result<Option<KeychainLogin>> {
    let entries = super::FAKE_KEYCHAIN
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    read_candidates(candidates, |service| Ok(entries.get(service).cloned()))
}

async fn read(candidates: Candidates, interactive: bool) -> Result<(String, Value, ClaudeAiOauth)> {
    let item = request(Request::Read { candidates, interactive })
        .await
        .with_context(|| ACCESS_HELP)?
        .context("Claude Code login not found in the Keychain. Run `claude` and sign in.")?;
    note_keychain_choice(&item.service, &item.outcome);
    let (root, oauth) = parse_oauth(&item.raw, &format!("Keychain item {}", item.service))?;
    Ok((item.service, root, oauth))
}

fn plan_tier(root: &Value) -> Option<String> {
    root["claudeAiOauth"]["rateLimitTier"]
        .as_str()
        .map(str::to_owned)
}

struct Tier {
    next_lookup: Instant,
    value: Option<String>,
}

static TIERS: std::sync::Mutex<BTreeMap<Candidates, Tier>> = std::sync::Mutex::new(BTreeMap::new());

pub(super) async fn load(candidates: Candidates) -> Result<(String, Value, ClaudeAiOauth)> {
    let login = read(candidates.clone(), true).await?;
    let tier = Tier {
        next_lookup: Instant::now() + TIER_TTL,
        value: plan_tier(&login.1),
    };
    TIERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(candidates, tier);
    Ok(login)
}

/// A cold or stale account display schedules at most one lookup per minute. The synchronous
/// caller gets the last known tier immediately, even while macOS is servicing the read.
pub(super) fn cached_tier(candidates: Candidates) -> Option<String> {
    let mut tiers = TIERS.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let tier = tiers.entry(candidates.clone()).or_insert(Tier {
        next_lookup: now,
        value: None,
    });
    if now >= tier.next_lookup
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        // Reserve the slot before releasing the lock. A later login read takes precedence.
        let next_lookup = now + TIER_TTL;
        tier.next_lookup = next_lookup;
        runtime.spawn(async move {
            if let Ok((_, root, _)) = read(candidates.clone(), false).await {
                let mut tiers = TIERS.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tier) = tiers.get_mut(&candidates)
                    && tier.next_lookup == next_lookup
                {
                    tier.value = plan_tier(&root);
                }
            }
        });
    }
    tier.value.clone()
}

pub(super) async fn write(service: &str, spent_refresh: &str, access_token: &str, refresh_token: &str, expires_at: i64) -> Result<()> {
    request(Request::Update {
        service: service.to_owned(),
        spent_refresh: spent_refresh.to_owned(),
        access_token: access_token.to_owned(),
        refresh_token: refresh_token.to_owned(),
        expires_at,
    })
    .await
    .with_context(|| ACCESS_HELP)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_dialog_blocks_a_second_one_for_the_same_item_until_it_closes() {
        let first = OpenDialog::claim("item-a").unwrap();
        assert!(OpenDialog::claim("item-a").err().unwrap().to_string().contains("waiting for an answer"));
        let other = OpenDialog::claim("item-b").unwrap();
        drop(first);
        drop(OpenDialog::claim("item-a").unwrap());
        drop(other);
    }

    #[test]
    fn the_worker_only_accepts_claude_code_item_names() {
        assert!(is_claude_item("Claude Code-credentials"));
        assert!(is_claude_item("Claude Code-credentials-b9100862"));
        for other in ["Claude Code-credentials-B9100862", "Claude Code-credentials-b910086", "Claude Code-credentials-b9100862x", "login", "Claude Code-credentials-"] {
            assert!(!is_claude_item(other), "{other}");
        }
    }

    #[test]
    fn only_background_tier_reads_are_silent() {
        let candidates = || Candidates { primary: "p".into(), fallback: None };
        assert!(!Request::Read { candidates: candidates(), interactive: false }.interactive());
        assert!(Request::Read { candidates: candidates(), interactive: true }.interactive());
        let update = Request::Update { service: "p".into(), spent_refresh: "r".into(), access_token: "a".into(), refresh_token: "n".into(), expires_at: 1 };
        assert!(update.interactive());
    }

    #[tokio::test]
    async fn hung_worker_leaves_runtime_responsive_and_times_out() {
        let mut slow = tokio::process::Command::new("/bin/sleep");
        slow.arg("30");
        let blocked = exchange(slow, Vec::new(), Duration::from_millis(250));
        let independent_request = async {
            let command = tokio::process::Command::new("/bin/cat");
            exchange(command, b"control".to_vec(), Duration::from_secs(2))
                .await
                .unwrap()
        };
        let (blocked, control) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(blocked, independent_request)
        })
        .await
        .unwrap();
        assert_eq!(control, b"control");
        assert_eq!(
            blocked.unwrap_err().to_string(),
            "Claude Keychain worker timed out"
        );
    }
}
