//! Claude Code's macOS login Keychain items, read and written in a worker process so a Keychain
//! wait or dialog never blocks the app.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::{
    SIGNIN_HELP,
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
const ACCESS_HELP: &str = "Claude Code Keychain access failed. On the Mac, unlock the login Keychain and choose Always Allow when macOS asks whether the `security` tool (the way Claude Code itself reaches the item) may use the Claude Code item. For unattended use, set CLAUDE_CODE_OAUTH_TOKEN in Patchbay's environment and leave the provider's Claude config directory blank, or use an Anthropic API key.";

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

/// Run before desktop or daemon initialization. The worker reaches the item only through the
/// `security` tool; secrets travel over private pipes, never arguments or logs.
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

/// Claude Code's own way to its item: the system `security` tool. An item created or last written
/// through it carries the `apple-tool` partition, which is what lets Claude Code read it without a
/// prompt. A write by Patchbay's own code (an ad-hoc signed binary) leaves Patchbay's code hash as
/// the ONLY partition, so every later Claude Code read asks the user. Patchbay therefore reads the
/// login for itself and writes the rotated one back with the same tool and the same command.
const SECURITY: &str = "/usr/bin/security";
/// `security -i` reads one command per line and cuts a longer one; this is the longest line Claude
/// Code itself hands it. For a bigger payload Claude Code (and so Patchbay, only then) falls back to
/// the same command with the hex secret as an ARGUMENT: briefly readable by other processes of the
/// same user, which is why stdin is always preferred.
const SECURITY_LINE_LIMIT: usize = 4032;
/// Longest argv fallback command (bytes): well under macOS ARG_MAX (1 MiB, shared with the environment).
const ARGV_LIMIT: usize = 256 * 1024;
/// Whether an argv fallback command of `len` bytes fits. The environment shares ARG_MAX with argv, and the
/// worker (the process that runs `security`) is started with `env_clear()` plus `USER` only (see `request`),
/// so that one variable is the whole environment counted, not Patchbay's own.
fn fits_argv(len: usize) -> bool {
    let user = std::env::var_os("USER").map_or(0, |v| v.len());
    len + "USER".len() + user + 2 <= ARGV_LIMIT
}
/// `security`'s exit status for "The specified item could not be found in the keychain".
const SECURITY_NOT_FOUND: i32 = 44;

/// `value` for the inside of a double-quoted word of a `security -i` command line: nothing that
/// could end the quote or the line, so the account and service cannot add a command.
fn quotable<'a>(what: &str, value: &'a str) -> Result<&'a str> {
    ensure!(
        !value.is_empty() && !value.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20 || b == 0x7f),
        "the Keychain {what} cannot be put on a security command line"
    );
    Ok(value)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() % 2 != 0 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

/// The first line of what `security` said on stderr: it names the failure. A tool that echoed the command it
/// refused would carry the secret (as hex) with it, so every run of 32 or more hex digits is replaced, THEN the line is cut.
fn first_line(stderr: &[u8]) -> String {
    let line: String = String::from_utf8_lossy(stderr).lines().next().unwrap_or("").trim().to_owned();
    let (mut out, mut run) = (String::new(), String::new());
    for c in line.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_hexdigit() {
            run.push(c);
            continue;
        }
        out.push_str(if run.len() >= 32 { "<hex>" } else { &run });
        run.clear();
        out.push(c);
    }
    out.pop();
    out.chars().take(200).collect()
}

/// The text of the error a `security` stopped at its wait leaves; the app tells that case apart by it.
const SECURITY_TIMEOUT_TEXT: &str = "security did not answer";

/// How long ONE worker request may wait on `security` in total (the dialog is its own), over every call it makes:
/// a little under the worker's own 30 minute limit, so a `security` left waiting on a dialog is stopped here, not
/// left behind when the worker is.
const SECURITY_DIALOG_WAIT: Duration = Duration::from_secs(29 * 60);
/// A background read must not show a dialog that outlives it: `security` cannot be told not to ask, so
/// it is stopped after this long, which also closes any dialog it opened.
/// Two of these (a primary and a fallback read) fit inside the worker's 4 s `IO_TIMEOUT` with room to spawn.
const SECURITY_QUIET_WAIT: Duration = Duration::from_millis(1500);

/// Run `bin args` (stdin: `input`, or nothing) and collect its output, stopping it after `wait`.
fn run_security(bin: &Path, args: &[&str], input: Option<&[u8]>, wait: Duration) -> Result<std::process::Output> {
    let mut child = std::process::Command::new(bin)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {}", bin.display()))?;
    let pid = child.id();
    if let Some(input) = input {
        child.stdin.take().context("security has no input pipe")?.write_all(input)?; // dropped: end of input
    }
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    match finished.recv_timeout(wait) {
        Ok(out) => Ok(out?),
        Err(_) => {
            // SAFETY: SIGKILL to the child this function started. Its reaper thread may have collected it a moment
            // ago and the pid could be reused: the window is microseconds, and an unreaped child holds its pid.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            Err(anyhow!("{SECURITY_TIMEOUT_TEXT} within {} s and was stopped", wait.as_secs()))
        }
    }
}

/// The one `security -i` line that updates the item (Claude Code's own command).
fn command_line(account: &str, service: &str, hex_secret: &str) -> String {
    format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"{hex_secret}\"\n")
}

/// Room for the rotation's new tokens when the stored login is sized up before a refresh.
const GROWTH_MARGIN: usize = 512;

/// Whether a login of `json_len` bytes (plus the margin) can be written back, on stdin or by the argv fallback. Asked
/// BEFORE a refresh: the server spends the refresh token the moment it answers, so a login that then cannot be
/// saved would leave Claude Code holding a dead one.
pub(super) fn would_fit(service: &str, json_len: usize) -> bool {
    let account = std::env::var("USER").unwrap_or_default();
    fits_argv(command_line(&account, service, &"0".repeat(2 * (json_len + GROWTH_MARGIN))).len())
}

/// The item's secret through `security find-generic-password -w`: `None` when there is no such
/// item, an error for anything else (a refused or unanswered dialog is not a missing item). The
/// secret travels on stdout; argv holds only the account and the service. A secret `security`
/// printed in hex (it does that for non-printable bytes) is decoded.
fn security_read(bin: &Path, service: &str, account: &str, wait: Duration) -> Result<Option<String>> {
    let out = run_security(bin, &["find-generic-password", "-a", account, "-s", service, "-w"], None, wait)?;
    match out.status.code() {
        Some(0) => {
            let text = String::from_utf8(out.stdout).context("the Keychain item is not UTF-8")?;
            let text = text.strip_suffix('\n').unwrap_or(&text);
            if !text.starts_with('{') && let Some(decoded) = unhex(text) {
                return Ok(Some(String::from_utf8(decoded).context("the Keychain item is not UTF-8")?));
            }
            Ok(Some(text.to_owned()))
        }
        Some(SECURITY_NOT_FOUND) => Ok(None),
        code => Err(anyhow!("security exited with {}: {}", code.map_or("a signal".into(), |c| c.to_string()), first_line(&out.stderr))),
    }
}

/// Update the item through `security -i`, exactly the command Claude Code runs: the secret, as hex,
/// goes to the tool on STDIN. Only a line over `SECURITY_LINE_LIMIT` (which `-i` would cut) uses the
/// same command as argv, as Claude Code does; over `ARGV_LIMIT` it is an error. The argv is never
/// logged or put in an error: `first_line` redacts any hex `security` echoes.
fn security_write(bin: &Path, service: &str, account: &str, secret: &str, wait: Duration) -> Result<()> {
    let hex_secret = hex(secret.as_bytes());
    let line = command_line(quotable("account", account)?, quotable("service", service)?, &hex_secret);
    ensure!(
        fits_argv(line.len()),
        "Patchbay couldn't save your renewed Claude sign-in: it is too big to save to the macOS Keychain. {SIGNIN_HELP}"
    );
    let out = if line.len() <= SECURITY_LINE_LIMIT {
        run_security(bin, &["-i"], Some(line.as_bytes()), wait)?
    } else {
        run_security(bin, &["add-generic-password", "-U", "-a", account, "-s", service, "-X", &hex_secret], None, wait)?
    };
    ensure!(
        out.status.success(),
        "Patchbay couldn't save your renewed Claude sign-in: the macOS `security` tool refused it (security exited with {}: {}). {SIGNIN_HELP}",
        out.status.code().map_or("a signal".into(), |c| c.to_string()),
        first_line(&out.stderr)
    );
    Ok(())
}

/// Save a rotated login: merge it into the item as it is now (refused when the item no longer holds
/// the refresh token this rotation spent), write it through `security`, then read it back. `security -i`
/// can report success for a command it refused, so the read-back is what proves the item holds the login.
fn security_update(
    bin: &Path,
    service: &str,
    account: &str,
    spent_refresh: &str,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
) -> Result<()> {
    // One budget over the read, the write and the read-back, so the three together stay inside the worker's limit.
    let end = Instant::now() + SECURITY_DIALOG_WAIT;
    let left = || end.saturating_duration_since(Instant::now()).max(Duration::from_secs(1));
    let current = security_read(bin, service, account, left())?.with_context(|| format!("Keychain item {service} not found"))?;
    let updated = rotate_login(&current, service, spent_refresh, access_token, refresh_token, expires_at)?;
    if updated == current {
        return Ok(()); // nothing changed: the item is not touched, so its access list cannot be either
    }
    security_write(bin, service, account, &updated, left())?;
    let stored = security_read(bin, service, account, left())?.unwrap_or_default();
    ensure!(stored == updated, "Patchbay saved your renewed Claude sign-in, but the macOS Keychain does not show it afterwards. {SIGNIN_HELP}");
    Ok(())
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
    let account = std::env::var("USER").context("USER is not set")?;
    ensure!(!account.is_empty(), "USER is empty");
    // Every read and write of the item goes through `security`, so any dialog is the system tool's and
    // Patchbay's own code never lands in the item's access list (see `security_read`).
    match request {
        Request::Read { candidates, .. } => {
            let primary_found = std::cell::Cell::new(false);
            let end = Instant::now() + SECURITY_DIALOG_WAIT;
            read_candidates(&candidates, |service| {
                // Only the primary read of a login request may ask (and the fallback when the primary is absent,
                // with what is left of the one budget). A background lookup, and the fallback read after the
                // primary was found (only to log a conflict), are stopped quickly instead.
                let wait = if interactive && !primary_found.get() {
                    end.saturating_duration_since(Instant::now()).max(Duration::from_secs(1))
                } else {
                    SECURITY_QUIET_WAIT
                };
                let found = security_read(Path::new(SECURITY), service, &account, wait)?;
                if service == candidates.primary {
                    primary_found.set(found.is_some());
                }
                Ok(found)
            })
        }
        Request::Update { service, spent_refresh, access_token, refresh_token, expires_at } => {
            security_update(Path::new(SECURITY), &service, &account, &spent_refresh, &access_token, &refresh_token, expires_at)?;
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
        Request::Read { interactive: false, .. } if QUIET_READ_TIMES_OUT.load(std::sync::atomic::Ordering::SeqCst) => {
            QUIET_READ_STARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(anyhow!("{SECURITY_TIMEOUT_TEXT} within 1 s and was stopped"))
        }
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

/// Items a background read could not open without the user (it was stopped at its wait). While an item is here
/// no background read starts `security` for it: each would flash the same dialog again, once per lookup.
/// An interactive read that succeeds takes it out.
static NEEDS_APPROVAL: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());

#[cfg(test)]
static QUIET_READ_STARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Test hook: a background read behaves as one stopped at its wait.
#[cfg(test)]
static QUIET_READ_TIMES_OUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn read(candidates: Candidates, interactive: bool) -> Result<(String, Value, ClaudeAiOauth)> {
    let primary = candidates.primary.clone();
    if !interactive && NEEDS_APPROVAL.lock().unwrap_or_else(|e| e.into_inner()).contains(&primary) {
        return Err(anyhow!("{primary} needs approval for the security tool first; a login request asks for it"));
    }
    let found = request(Request::Read { candidates, interactive }).await;
    match &found {
        Err(e) if !interactive && format!("{e:#}").contains(SECURITY_TIMEOUT_TEXT) => {
            NEEDS_APPROVAL.lock().unwrap_or_else(|e| e.into_inner()).insert(primary);
        }
        Ok(Some(_)) if interactive => {
            NEEDS_APPROVAL.lock().unwrap_or_else(|e| e.into_inner()).remove(&primary);
        }
        _ => {}
    }
    let item = found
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

    /// A background read stopped at its wait marks the item; no background read starts `security` for it again
    /// (each would flash the same dialog) until a login request reads it successfully.
    #[tokio::test]
    async fn a_background_read_that_timed_out_is_not_repeated_until_a_login_read_succeeds() {
        use std::sync::atomic::Ordering::SeqCst;
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let service = "Claude Code-credentials-deadbeef".to_owned();
        let candidates = || Candidates { primary: service.clone(), fallback: None };
        QUIET_READ_STARTS.store(0, SeqCst);
        QUIET_READ_TIMES_OUT.store(true, SeqCst);
        assert!(read(candidates(), false).await.is_err());
        assert_eq!(QUIET_READ_STARTS.load(SeqCst), 1, "the first background read started security");
        let again = read(candidates(), false).await.unwrap_err();
        assert!(format!("{again:#}").contains("needs approval"), "{again:#}");
        assert!(read(candidates(), false).await.is_err());
        assert_eq!(QUIET_READ_STARTS.load(SeqCst), 1, "two more background reads started security no more");
        QUIET_READ_TIMES_OUT.store(false, SeqCst);
        // A login request is allowed to ask; when it succeeds the mark goes.
        super::super::FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).insert(service.clone(), login("R"));
        read(candidates(), true).await.unwrap();
        QUIET_READ_TIMES_OUT.store(true, SeqCst);
        assert!(format!("{:#}", read(candidates(), false).await.unwrap_err()).contains(SECURITY_TIMEOUT_TEXT), "asked again after the approval");
        assert_eq!(QUIET_READ_STARTS.load(SeqCst), 2);
        QUIET_READ_TIMES_OUT.store(false, SeqCst);
        super::super::FAKE_KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner()).remove(&service);
        NEEDS_APPROVAL.lock().unwrap_or_else(|e| e.into_inner()).remove(&service);
    }

    // ---- the `security` tool path: a fake binary stands in for /usr/bin/security; nothing here touches a real item ----

    const FAKE_ITEM: &str = "Claude Code-credentials-0a1b2c3d";

    struct FakeSecurity {
        dir: std::path::PathBuf,
        bin: std::path::PathBuf,
    }

    impl FakeSecurity {
        /// `write_exit`: what `security -i` exits with; `applies`: whether it really stores what it was given;
        /// `stderr`: what it says when it fails.
        fn new(store: Option<&str>, write_exit: i32, applies: bool, stderr: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("pb-fake-security-{}", crate::db::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(store) = store {
                std::fs::write(dir.join("store"), store).unwrap();
            }
            let apply = if applies {
                r#"sed -n 's/.*-X "\([0-9a-f]*\)".*/\1/p' "$D/in" | xxd -r -p > "$D/store""#
            } else {
                ":"
            };
            let script = format!(
                "#!/bin/sh\nD='{d}'\necho \"$@\" >> \"$D/argv\"\ncase \"$1\" in\n  -i) cat > \"$D/in\"; cat \"$D/in\" >> \"$D/stdin\"; echo x >> \"$D/writes\"; {apply}; \
                 if [ {write_exit} -ne 0 ]; then echo '{stderr}' >&2; fi; exit {write_exit} ;;\n  add-generic-password) echo x >> \"$D/writes\"; echo argvwrite >> \"$D/argvwrites\"; for a in \"$@\"; do last=$a; done; if [ {apply_argv} ]; then printf %s \"$last\" | xxd -r -p > \"$D/store\"; fi; if [ {write_exit} -ne 0 ]; then echo \"{stderr} $last\" >&2; fi; exit {write_exit} ;;\n  find-generic-password)\n    if [ -f \"$D/read_exit\" ]; then echo 'security: denied' >&2; exit \"$(cat \"$D/read_exit\")\"; fi\n    [ -f \"$D/store\" ] || exit 44; cat \"$D/store\"; exit 0 ;;\nesac\nexit 99\n",
                d = dir.display(),
                apply_argv = if applies { "1 -eq 1" } else { "1 -eq 0" }
            );
            let bin = dir.join("security");
            std::fs::write(&bin, script).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir, bin }
        }

        fn argv(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("argv")).unwrap_or_default().lines().map(str::to_owned).collect()
        }

        fn file(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.dir.join(name)).ok()
        }
    }

    impl Drop for FakeSecurity {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn login(refresh: &str) -> String {
        serde_json::json!({
            "claudeAiOauth": { "accessToken": "OLD-ACCESS", "refreshToken": refresh, "expiresAt": 1 },
            "mcpOAuth": { "keep": "me" }
        })
        .to_string()
    }

    /// The point of the change: the rotated login reaches the item through `security -i`, as Claude Code
    /// writes it, with the secret on STDIN only. The command carries -U (update the item that is there).
    #[test]
    fn the_rotated_login_goes_to_security_on_stdin_never_on_the_command_line() {
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 0, true, "");
        security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS-SECRET", "NEW-REFRESH-SECRET", 99).unwrap();
        let read = format!("find-generic-password -a alice -s {FAKE_ITEM} -w");
        assert_eq!(fake.argv(), vec![read.clone(), "-i".to_owned(), read], "the tool's argument list holds no secret");
        let stdin = fake.file("stdin").unwrap();
        assert!(stdin.starts_with(&format!("add-generic-password -U -a \"alice\" -s \"{FAKE_ITEM}\" -X \"")) && stdin.ends_with("\"\n"), "{stdin:?}");
        let payload_hex = stdin.rsplit("-X \"").next().unwrap().trim_end_matches("\"\n");
        let payload = String::from_utf8(unhex(payload_hex).unwrap()).unwrap();
        assert!(payload.contains("NEW-ACCESS-SECRET") && payload.contains("NEW-REFRESH-SECRET"), "the new login is what was sent");
        assert!(payload.contains("\"keep\":\"me\""), "keys that are not Patchbay's are kept");
        assert!(!fake.argv().iter().any(|a| a.contains(payload_hex) || a.contains("NEW-")));
        assert_eq!(fake.file("store").unwrap(), payload, "and the item holds it");
    }

    /// A refused write is an error that names the exit status and `security`'s own words, never the login.
    #[test]
    fn a_failed_security_write_is_an_error_that_does_not_carry_the_secret() {
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 1, false, "security: boom");
        let e = security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS-SECRET", "NEW-REFRESH-SECRET", 99).unwrap_err();
        let text = format!("{e:#}");
        assert_eq!(text, "Patchbay couldn't save your renewed Claude sign-in: the macOS `security` tool refused it (security exited with 1: security: boom). Run `claude` in a terminal once to sign in again, or use an Anthropic API key instead.");
        assert!(!text.contains("NEW-") && !text.contains("OLD-"), "no secret in the error: {text}");
    }

    /// `security -i` can exit 0 for a command it refused; the read-back is the proof.
    #[test]
    fn a_write_security_accepted_but_did_not_apply_is_caught_by_the_read_back() {
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 0, false, "");
        let e = security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS-SECRET", "NEW-REFRESH-SECRET", 99).unwrap_err();
        assert_eq!(e.to_string(), READBACK_MSG);
    }

    /// The spent-token merge guard is unchanged: an item that no longer holds the spent refresh token is not written.
    #[test]
    fn an_item_that_changed_since_the_read_is_not_overwritten() {
        let fake = FakeSecurity::new(Some(&login("SOMEONE-ELSES-REFRESH")), 0, true, "");
        let e = security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS-SECRET", "NEW-REFRESH-SECRET", 99).unwrap_err();
        assert!(e.to_string().contains("changed since Patchbay read it"), "{e:#}");
        assert!(fake.file("writes").is_none(), "security -i was never run");
    }

    #[test]
    fn a_missing_item_is_none_and_any_other_failure_is_an_error() {
        let fake = FakeSecurity::new(None, 0, true, "");
        assert_eq!(security_read(&fake.bin, FAKE_ITEM, "alice", Duration::from_secs(5)).unwrap(), None);
        assert!(security_update(&fake.bin, FAKE_ITEM, "alice", "r", "a", "n", 1).unwrap_err().to_string().contains("not found"));
        std::fs::write(fake.dir.join("read_exit"), "36").unwrap();
        let e = security_read(&fake.bin, FAKE_ITEM, "alice", Duration::from_secs(5)).unwrap_err();
        assert!(e.to_string().contains("exited with 36") && e.to_string().contains("denied"), "a refused read is not a missing item: {e:#}");
    }

    /// `security -w` prints a secret with non-printable bytes in hex.
    #[test]
    fn a_secret_security_printed_in_hex_is_decoded() {
        let json = login("OLD-REFRESH");
        let fake = FakeSecurity::new(Some(&format!("{}\n", hex(json.as_bytes()))), 0, true, "");
        assert_eq!(security_read(&fake.bin, FAKE_ITEM, "alice", Duration::from_secs(5)).unwrap().as_deref(), Some(json.as_str()));
        let plain = FakeSecurity::new(Some(&format!("{json}\n")), 0, true, "");
        assert_eq!(security_read(&plain.bin, FAKE_ITEM, "alice", Duration::from_secs(5)).unwrap().as_deref(), Some(json.as_str()), "a trailing newline is dropped");
    }

    const READBACK_MSG: &str = "Patchbay saved your renewed Claude sign-in, but the macOS Keychain does not show it afterwards. Run `claude` in a terminal once to sign in again, or use an Anthropic API key instead.";

    fn big_login(refresh: &str) -> String {
        serde_json::json!({
            "claudeAiOauth": { "accessToken": "OLD-ACCESS", "refreshToken": refresh, "expiresAt": 1 },
            "mcpOAuth": { "pad": "x".repeat(3000) }
        })
        .to_string()
    }

    /// Over the stdin limit: the same command as argv, read back and verified.
    #[test]
    fn an_oversized_login_is_saved_as_arguments_and_read_back() {
        let fake = FakeSecurity::new(Some(&big_login("OLD-REFRESH")), 0, true, "");
        security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS-SECRET", "NEW-REFRESH-SECRET", 99).unwrap();
        assert!(fake.file("stdin").is_none(), "nothing went through -i");
        assert_eq!(fake.file("argvwrites").unwrap().lines().count(), 1);
        let argv = fake.argv();
        assert!(argv[1].starts_with(&format!("add-generic-password -U -a alice -s {FAKE_ITEM} -X ")), "{}", &argv[1][..60]);
        assert!(fake.file("store").unwrap().contains("NEW-REFRESH-SECRET"));
        assert_eq!(argv.len(), 3, "read, write, read-back");
    }

    /// The fallback is only for lines over the limit: a login that fits never goes to argv.
    #[test]
    fn a_login_that_fits_on_stdin_never_uses_the_argument_form() {
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 0, true, "");
        security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "A", "N", 99).unwrap();
        assert!(fake.file("argvwrites").is_none() && fake.file("stdin").is_some());
    }

    /// A write that did not apply is caught on the argv path too.
    #[test]
    fn an_oversized_write_that_did_not_apply_is_caught_by_the_read_back() {
        let fake = FakeSecurity::new(Some(&big_login("OLD-REFRESH")), 0, false, "");
        let e = security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS", "NEW-REFRESH", 99).unwrap_err();
        assert_eq!(e.to_string(), READBACK_MSG);
    }

    /// A failed argv write echoing its argument leaks no hex into the error.
    #[test]
    fn a_failed_argument_write_does_not_put_the_hex_in_the_error() {
        let fake = FakeSecurity::new(Some(&big_login("OLD-REFRESH")), 1, false, "boom");
        let e = security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS", "NEW-REFRESH", 99).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("<hex>") && !text.contains(&hex(b"NEW-ACCESS")[..20]), "{text}");
        assert!(text.len() < 300, "{text}");
    }

    /// The threshold itself: a line of exactly SECURITY_LINE_LIMIT bytes still goes on stdin, one byte more goes as argv.
    #[test]
    fn the_line_limit_itself_is_the_stdin_argv_boundary() {
        let overhead = command_line("alic", FAKE_ITEM, "").len();
        assert_eq!((SECURITY_LINE_LIMIT - overhead) % 2, 0, "pick an account that makes the limit reachable");
        let n = (SECURITY_LINE_LIMIT - overhead) / 2;
        let at = FakeSecurity::new(None, 0, true, "");
        security_write(&at.bin, FAKE_ITEM, "alic", &"y".repeat(n), Duration::from_secs(5)).unwrap();
        assert!(at.file("stdin").is_some() && at.file("argvwrites").is_none(), "exactly at the limit: stdin");
        assert_eq!(at.file("stdin").unwrap().len(), SECURITY_LINE_LIMIT);
        let over = FakeSecurity::new(None, 0, true, "");
        security_write(&over.bin, FAKE_ITEM, "alic", &"y".repeat(n + 1), Duration::from_secs(5)).unwrap();
        assert!(over.file("stdin").is_none() && over.file("argvwrites").is_some(), "one byte over: argv");
    }

    /// Over the argument limit: refused before security is started; the guard agrees.
    #[test]
    fn a_login_over_the_argument_limit_is_refused_and_not_fitted() {
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 0, true, "");
        let big = "x".repeat(ARGV_LIMIT);
        let e = security_write(&fake.bin, FAKE_ITEM, "alice", &big, Duration::from_secs(5)).unwrap_err();
        assert_eq!(e.to_string(), "Patchbay couldn't save your renewed Claude sign-in: it is too big to save to the macOS Keychain. Run `claude` in a terminal once to sign in again, or use an Anthropic API key instead.");
        assert!(fake.argv().is_empty() && fake.file("writes").is_none(), "security was not started");
        assert!(would_fit(FAKE_ITEM, 4300) && !would_fit(FAKE_ITEM, ARGV_LIMIT));
        let user = std::env::var_os("USER").unwrap().len();
        assert!(fits_argv(1) && fits_argv(ARGV_LIMIT - 6 - user) && !fits_argv(ARGV_LIMIT - 5 - user), "only the worker's USER is counted");
    }

    /// The account and service are put inside quotes of a command line: nothing that could add a command.
    #[test]
    fn an_account_or_service_that_could_add_a_command_is_refused() {
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 0, true, "");
        for bad in ["a\"b", "a\nb", "a\\b", "", "a\u{7f}b"] {
            assert!(security_write(&fake.bin, FAKE_ITEM, bad, "{}", Duration::from_secs(5)).is_err(), "account {bad:?}");
            assert!(security_write(&fake.bin, bad, "alice", "{}", Duration::from_secs(5)).is_err(), "service {bad:?}");
        }
        assert!(fake.file("writes").is_none(), "security was not started");
        assert_eq!(unhex("0a1B"), Some(vec![0x0a, 0x1b]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    /// A `security` that waits on a dialog nobody answers is stopped at the wait, and what it left is an error,
    /// not a missing item (a denied item must not read as absent).
    #[test]
    fn a_security_that_waits_on_a_dialog_is_stopped_and_is_an_error_not_a_missing_item() {
        use std::os::unix::fs::PermissionsExt;
        let fake = FakeSecurity::new(None, 0, true, "");
        std::fs::write(&fake.bin, format!("#!/bin/sh\necho $$ > '{}/pid'\nexec sleep 30\n", fake.dir.display())).unwrap();
        std::fs::set_permissions(&fake.bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t0 = Instant::now();
        let e = security_read(&fake.bin, FAKE_ITEM, "alice", Duration::from_millis(300)).unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(5), "stopped at the wait, not at the sleep");
        assert!(e.to_string().contains("did not answer"), "{e:#}");
        let pid: i32 = fake.file("pid").unwrap().trim().parse().unwrap();
        let gone = (0..40).any(|_| {
            // SAFETY: signal 0 only asks whether the process exists.
            let alive = unsafe { libc::kill(pid, 0) } == 0 && {
                let mut status = 0;
                // SAFETY: reaps the child the thread could not (it was killed); WNOHANG never blocks.
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) == 0 }
            };
            !alive || { std::thread::sleep(Duration::from_millis(50)); false }
        });
        assert!(gone, "the stopped security is not left running behind its dialog");
    }

    /// A `security` that echoes the command it refused must not put the secret (hex) in the error.
    #[test]
    fn an_echoed_command_is_redacted_from_the_error() {
        let secret_hex = hex(b"{\"claudeAiOauth\":{\"accessToken\":\"ECHOED-SECRET\"}}");
        let fake = FakeSecurity::new(Some(&login("OLD-REFRESH")), 1, false, &format!("bad line: add-generic-password -U -X \"{secret_hex}\""));
        let e = security_update(&fake.bin, FAKE_ITEM, "alice", "OLD-REFRESH", "NEW-ACCESS", "NEW-REFRESH", 99).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("<hex>") && !text.contains(&secret_hex[..40]), "{text}");
        assert_eq!(first_line(b"short deadbeef stays\nsecond"), "short deadbeef stays");
    }

    /// Redaction runs before the cut: hex straddling the 200-char boundary is not left half visible.
    #[test]
    fn hex_after_a_long_prefix_is_redacted_before_the_line_is_cut() {
        let line = format!("{} {}", "p".repeat(190), "ab".repeat(40));
        let out = first_line(line.as_bytes());
        assert_eq!(out, format!("{} <hex>", "p".repeat(190)));
    }

    /// Real `/usr/bin/security`, ONE fixed scratch item: `cargo test -p patchbay oversized_login_real_security -- --ignored`.
    /// Never runs in CI or from an agent; David runs it himself. Refuses to start if that item already exists, and
    /// deletes it afterwards only because it created it.
    #[test]
    #[ignore]
    fn oversized_login_real_security_roundtrip() {
        const SERVICE: &str = "Claude Code-credentials-5c4a7c00";
        let account = std::env::var("USER").unwrap();
        let bin = Path::new(SECURITY);
        let wait = Duration::from_secs(60);
        assert!(
            security_read(bin, SERVICE, &account, wait).unwrap().is_none(),
            "scratch item {SERVICE} already exists; delete it yourself first, this test will not touch it"
        );
        struct Cleanup(&'static str, String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::process::Command::new(SECURITY).args(["delete-generic-password", "-a", &self.1, "-s", self.0]).output();
            }
        }
        // Create WITHOUT -U: it fails if the item appeared since the check, and cleanup is armed only on success.
        let seed = serde_json::json!({ "claudeAiOauth": { "accessToken": "SCRATCH-OLD", "refreshToken": "SCRATCH-SPENT", "expiresAt": 1 } }).to_string();
        let created = std::process::Command::new(SECURITY)
            .args(["add-generic-password", "-a", &account, "-s", SERVICE, "-X", &hex(seed.as_bytes())])
            .output()
            .unwrap();
        assert!(created.status.success(), "could not create the scratch item (it may exist): {}", first_line(&created.stderr));
        let _cleanup = Cleanup(SERVICE, account.clone());
        let big = serde_json::json!({
            "claudeAiOauth": { "accessToken": "SCRATCH-OLD", "refreshToken": "SCRATCH-SPENT", "expiresAt": 1 },
            "mcpOAuth": { "pad": "x".repeat(4300) }
        })
        .to_string();
        security_write(bin, SERVICE, &account, &big, wait).unwrap();
        security_update(bin, SERVICE, &account, "SCRATCH-SPENT", "SCRATCH-NEW-ACCESS", "SCRATCH-NEW-REFRESH", 2).unwrap();
        let stored = security_read(bin, SERVICE, &account, wait).unwrap().unwrap();
        assert!(stored.len() > 4200 && stored.contains("SCRATCH-NEW-REFRESH"), "{} bytes", stored.len());
    }

    /// An update that changes nothing is not written: the item, and so its access list, stays as it is.
    #[test]
    fn an_update_that_changes_nothing_does_not_touch_the_item() {
        let current = serde_json::json!({
            "claudeAiOauth": { "accessToken": "SAME-ACCESS", "refreshToken": "SAME-REFRESH", "expiresAt": 7 }
        })
        .to_string();
        let fake = FakeSecurity::new(Some(&current), 0, true, "");
        security_update(&fake.bin, FAKE_ITEM, "alice", "SAME-REFRESH", "SAME-ACCESS", "SAME-REFRESH", 7).unwrap();
        assert!(fake.file("writes").is_none(), "security -i was never run");
    }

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
