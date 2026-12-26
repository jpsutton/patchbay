//! Grok Bot (Cursor's cloud agent) support: locating the `gbot` CLI, its local preflight, and
//! the managed npm install behind the "Grok Bot" MCP preset. Design and rationale:
//! docs/design/grok-bot.md. Everything shells out to the MIT-licensed `grok-bot-cli` package —
//! the gateway protocol and the Grok Bot app's session format are not ours to reimplement.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use patchbay_agent::proc::NoWindow;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::chat::{self, ChatEvent};
use crate::code::agents::{AgentPaths, Resolved, Source, which};
use crate::code::mcp::{KeyValue, McpConfig};
use crate::db::Db;

/// `AgentPaths` key for a Settings override of the `gbot` program (same map the coding agents
/// use; an entry here is inert to `agents::resolve`, which only reads its own ids).
const OVERRIDE_KEY: &str = "gbot";
const PACKAGE: &str = "grok-bot-cli";
/// The managed install stays on the 0.12 line: upstream ships the MCP entry under a per-build
/// hashed file name, so a major bump may move it, and we would rather find out deliberately.
const PACKAGE_SPEC: &str = "grok-bot-cli@^0.12";
/// Long enough for a cold npm cache, short enough that a hung network shows up in the UI.
const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
const DOCTOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// What Settings shows: whether `gbot` runs, how it was found, and what its own preflight says.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// A runnable `gbot` was found (any source).
    pub available: bool,
    /// The program, or the npx invocation, as the status row shows it.
    pub program: String,
    /// `override` | `path` | `npx` | `missing`.
    pub source: &'static str,
    /// The installed `gbot` version, when it was found without going through npx.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why `gbot` or its doctor failed; also set when `available` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `gbot doctor --json`, when it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doctor: Option<Doctor>,
}

/// The local half of `gbot doctor --json` (no gateway round trip).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Doctor {
    pub gateway_auth_present: bool,
    pub grok_bot_app_session: AppSession,
    pub note: Option<String>,
}

/// Whether the Grok Bot desktop app's session is there and usable — the signal for "signed in".
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSession {
    pub present: bool,
    pub usable: bool,
}

/// Locate `gbot`: Settings override, then PATH, then `npx` downloading the package on first use
/// — the shape `code::agents::resolve` uses for the npm-published ACP adapters. Without `npx`
/// only an installed `gbot` is found: a status or roster read from anywhere but the desktop window
/// must not download a package.
pub fn resolve(paths: &AgentPaths, npx: bool) -> Result<Resolved> {
    if let Some(p) = paths
        .get(OVERRIDE_KEY)
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
    {
        let program = PathBuf::from(p);
        if !program.is_file() {
            bail!("gbot path {p} does not exist");
        }
        return Ok(Resolved { program, args: Vec::new(), source: Source::Override });
    }
    if let Some(program) = which("gbot") {
        return Ok(Resolved { program, args: Vec::new(), source: Source::Path });
    }
    if !npx {
        bail!("Grok Bot's CLI (`gbot`) was not found. Install it with `npm install --global grok-bot-cli`.");
    }
    // `grok-bot-cli` has three bins (`gbot`, `grok-bot`, `gbot-install`), so npx cannot guess
    // which to run: name it.
    if let Some(npx) = which("npx") {
        return Ok(Resolved {
            program: npx,
            // Pinned like the managed install.
            args: vec!["-y".into(), format!("--package={PACKAGE_SPEC}"), "gbot".into()],
            source: Source::Npx,
        });
    }
    bail!(
        "Grok Bot's CLI (`gbot`) was not found. Install Node.js 22.19 or newer, or `npm install --global grok-bot-cli`."
    )
}

/// The status row: resolve, then ask the CLI about itself. Never fails — every problem lands in
/// `Status.error` so the UI always has something to render. `npx`: see [`resolve`].
pub async fn status(paths: AgentPaths, npx: bool) -> Status {
    let resolved = match resolve(&paths, npx) {
        Ok(r) => r,
        Err(e) => {
            return Status {
                available: false,
                program: String::new(),
                source: "missing",
                error: Some(e.to_string()),
                ..Default::default()
            };
        }
    };
    let source = match resolved.source {
        Source::Override => "override",
        Source::Path => "path",
        _ => "npx",
    };
    let program = display_program(&resolved);
    // Version probe only when the program is local: `--version` through npx would download the
    // package just to print it, and doctor below already proves npx works.
    let version = if matches!(resolved.source, Source::Override | Source::Path) {
        run(&resolved, &["--version"], std::time::Duration::from_secs(30))
            .await
            .ok()
            .and_then(|out| parse_version(&out))
    } else {
        None
    };
    match run(&resolved, &["doctor", "--json"], DOCTOR_TIMEOUT).await {
        Ok(stdout) => match serde_json::from_str::<Doctor>(&stdout) {
            Ok(doctor) => Status {
                available: true,
                program,
                source,
                version,
                doctor: Some(doctor),
                ..Default::default()
            },
            Err(e) => Status {
                available: true,
                program,
                source,
                version,
                error: Some(format!("`gbot doctor --json` answered with something unreadable: {e}")),
                ..Default::default()
            },
        },
        Err(e) => Status { available: true, program, source, version, error: Some(e.to_string()), ..Default::default() },
    }
}

fn display_program(r: &Resolved) -> String {
    match r.source {
        Source::Npx => format!("npx {} gbot", r.args.first().map(String::as_str).unwrap_or("")),
        _ => r.program.display().to_string(),
    }
}

/// `gbot 0.12.5` -> `0.12.5`. A banner without a leading digit (`grok (dev)`) is not a version.
fn parse_version(out: &str) -> Option<String> {
    let v = out.lines().next()?.split_whitespace().nth(1)?;
    v.bytes().next().is_some_and(|b| b.is_ascii_digit()).then(|| v.to_owned())
}

/// Run `gbot` with a hard deadline: the child is killed when the timeout drops the future.
async fn run(resolved: &Resolved, args: &[&str], timeout: Duration) -> Result<String> {
    let (ok, stdout, stderr) = run_raw(resolved, args, timeout).await?;
    if ok {
        return Ok(stdout);
    }
    // `send` reports failures as JSON on stdout, but a plain command's story is stderr
    // (upstream already redacts credentials in it).
    let err = if stderr.trim().is_empty() { stdout } else { stderr.trim().to_owned() };
    bail!("`gbot` failed: {err}")
}

/// The raw outcome: exit status aside, whatever the CLI wrote. `send` puts its failure document
/// on stdout even when it exits 1, so callers that parse JSON want this, not [`run`].
async fn run_raw(resolved: &Resolved, args: &[&str], timeout: Duration) -> Result<(bool, String, String)> {
    let mut cmd = tokio::process::Command::new(&resolved.program);
    cmd.args(&resolved.args).args(args).kill_on_drop(true).no_window();
    if let Some(path) = patchbay_agent::proc::child_path(resolved.program.parent()) {
        cmd.env("PATH", path);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(test)]
    {
        let shown: Vec<String> = cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        crate::test_support::gate_probe(cmd.as_std().get_program().as_ref(), &shown).map_err(|e| anyhow!(e))?;
        crate::test_support::isolate_tokio(&mut cmd);
    }
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow!("`gbot` did not answer within {}s", timeout.as_secs()))?
        .with_context(|| format!("run {}", resolved.program.display()))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

// --- the managed install behind the MCP preset ---

/// Where the managed npm install lives: `<data dir>/grok-bot`.
pub fn managed_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("grok-bot")
}

/// The installed package root inside it.
pub fn package_root(data_dir: &Path) -> PathBuf {
    managed_dir(data_dir).join("node_modules").join(PACKAGE)
}

/// Install (or refresh) the managed copy with npm. Returns the package root.
///
/// A managed install, not an npx probe, because a saved MCP config must keep pointing at a file
/// that survives npm's cache housekeeping — and because the configured version is ours.
pub async fn install(data_dir: &Path) -> Result<PathBuf> {
    let dir = managed_dir(data_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let npm = which("npm")
        .ok_or_else(|| anyhow!("npm was not found. Install Node.js 22.19 or newer (it brings npm), then try again."))?;
    let mut cmd = tokio::process::Command::new(&npm);
    cmd.arg("install")
        .arg("--prefix")
        .arg(&dir)
        .arg(PACKAGE_SPEC)
        .arg("--no-audit")
        .arg("--no-fund")
        .arg("--loglevel=error")
        .kill_on_drop(true)
        .no_window();
    if let Some(path) = patchbay_agent::proc::child_path(npm.parent()) {
        cmd.env("PATH", path);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(test)]
    {
        let shown: Vec<String> = cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        crate::test_support::gate_probe(cmd.as_std().get_program().as_ref(), &shown).map_err(|e| anyhow!(e))?;
        crate::test_support::isolate_tokio(&mut cmd);
    }
    let out = tokio::time::timeout(INSTALL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("`npm install` timed out after {}s — check your network", INSTALL_TIMEOUT.as_secs()))?
        .with_context(|| format!("run {}", npm.display()))?;
    if !out.status.success() {
        bail!("`npm install {PACKAGE_SPEC}` failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let root = package_root(data_dir);
    if !root.join("package.json").is_file() {
        bail!("npm reported success but {} is missing", root.display());
    }
    Ok(root)
}

/// The stdio MCP entry inside an installed package. Upstream names it
/// `mcp/mcp-grok-bot-<hash>.mjs` (a per-build hash), so resolve it by glob, never hardcode it.
pub fn mcp_entry(root: &Path) -> Result<PathBuf> {
    let dir = root.join("dist").join("mcp");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with("mcp-grok-bot-") && n.ends_with(".mjs") && !n.ends_with("-flight.mjs")
            })
        })
        .collect();
    entries.sort();
    entries.pop().ok_or_else(|| {
        anyhow!(
            "the installed {PACKAGE} has no MCP server under {} (expected mcp-grok-bot-*.mjs); it may be too old — rerun the preset install",
            dir.display()
        )
    })
}

/// The preset's `McpConfig`: a stable absolute path into the managed install, with the plugin
/// root the server expects. Upstream also sets `cwd` to the package; absolute args plus
/// `AGENT_BUNDLE_PLUGIN_ROOT` cover that, since `McpConfig` has no cwd field.
pub fn mcp_config(root: &Path) -> Result<McpConfig> {
    let entry = mcp_entry(root)?;
    let dist = root.join("dist");
    // A concrete node keeps the config independent of whatever PATH the spawning agent has.
    let command = which("node").unwrap_or_else(|| PathBuf::from("node"));
    Ok(McpConfig {
        transport: "stdio".into(),
        command: command.to_string_lossy().into_owned(),
        args: vec![entry.to_string_lossy().into_owned()],
        env: vec![KeyValue {
            name: "AGENT_BUNDLE_PLUGIN_ROOT".into(),
            value: dist.to_string_lossy().into_owned(),
            secret: false,
            stored: false,
        }],
        url: String::new(),
        headers: Vec::new(),
    })
}

// --- talking to Grok Bot threads (docs/design/grok-bot.md, chat integration) ---

/// How long the CLI gets for the commands below: long enough for a cold npx and a slow
/// gateway, short enough that the UI's status line stays honest.
const ROSTER_TIMEOUT: Duration = Duration::from_secs(60);
const SEND_TIMEOUT: Duration = Duration::from_secs(90);
const THREAD_TIMEOUT: Duration = Duration::from_secs(45);
/// One turn's total budget: send plus every poll, then report rather than spin.
const TURN_DEADLINE: Duration = Duration::from_secs(180);

/// A Grok Bot target (a bot or a group) as the target picker lists it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    /// `"bot"` | `"group"`.
    pub kind: String,
    pub name: String,
    pub id: String,
}

/// The roster: `gbot bots list` and `gbot groups list`, joined. `npx`: see [`resolve`].
pub async fn roster(paths: &AgentPaths, npx: bool) -> Result<Vec<Target>> {
    let resolved = resolve(paths, npx)?;
    let (ok, out, err) = run_raw(&resolved, &["bots", "list", "--json"], ROSTER_TIMEOUT).await?;
    let mut targets = parse_targets(&out, ok, &err, "bot")?;
    let (ok, out, err) = run_raw(&resolved, &["groups", "list", "--json"], ROSTER_TIMEOUT).await?;
    targets.extend(parse_targets(&out, ok, &err, "group")?);
    targets.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(targets)
}

/// One entry of a Grok Bot thread, as `gbot thread --json --full` reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub role: Option<String>,
    pub text: String,
    #[serde(default)]
    pub timestamp_ms: Option<u64>,
}

/// What one `gbot thread` poll answered.
#[derive(Debug, Default, PartialEq)]
pub struct Thread {
    pub entries: Vec<Entry>,
    /// The opaque cursor for the next `--after`; also written to the conversation.
    pub cursor: Option<String>,
    /// The cursor expired and the server sent one bounded snapshot instead of a delta.
    pub gap_reset: bool,
}

struct TurnReply<'a> {
    user_text: &'a str,
    assistant_id: &'a str,
    content: &'a mut String,
}

/// `gbot send <target> <text>` — one JSON document, failures included.
pub async fn send_message(resolved: &Resolved, target: &str, text: &str) -> Result<()> {
    // `--json` is reserved anywhere before `--`; put `--` before flag-like message text.
    let mut args = vec!["send", "--json", target];
    if text.starts_with('-') {
        args.push("--");
    }
    args.push(text);
    let (ok, out, err) = run_raw(resolved, &args, SEND_TIMEOUT).await?;
    check_send(ok, &out, &err)
}

/// A send's outcome: `send` prints one JSON document either way (`delivery`, `exitCode`), and
/// failures are that document with `error` — not stderr.
fn check_send(ok: bool, out: &str, err: &str) -> Result<()> {
    match serde_json::from_str::<Value>(out) {
        Ok(v) => {
            if let Some(e) = v.get("error") {
                bail!("{}", error_text(e));
            }
            if v.get("exitCode").and_then(Value::as_i64).unwrap_or(0) != 0 {
                bail!("`gbot send` failed: {}", out.trim());
            }
            Ok(())
        }
        // No JSON document: a clean exit is enough, anything else carries the reason.
        Err(_) if ok => Ok(()),
        Err(_) => bail!("`gbot send` failed: {}", if err.trim().is_empty() { out.trim() } else { err.trim() }),
    }
}

/// `gbot thread <target> --json --full`, after `after` (exclusive) when given.
pub async fn thread(resolved: &Resolved, target: &str, after: Option<&str>, limit: usize) -> Result<Thread> {
    let limit = limit.to_string();
    let mut args = vec!["thread", target, "--json", "--full", "--limit", limit.as_str()];
    if let Some(c) = after {
        args.extend(["--after", c]);
    }
    let out = run(resolved, &args, THREAD_TIMEOUT).await?;
    parse_thread(&out)
}

/// The roster's JSON: a top-level array, or an object holding one under a plausible key.
/// Success shapes are not observable without a Grok Bot account, so accept every shape the
/// documented fields allow and fail loudly on anything else.
fn parse_targets(out: &str, ok: bool, err: &str, kind: &str) -> Result<Vec<Target>> {
    if !ok {
        bail!("`gbot {kind} list` failed: {}", if err.trim().is_empty() { out.trim() } else { err.trim() });
    }
    let v: Value = serde_json::from_str(out)
        .map_err(|e| anyhow!("`gbot {kind} list` answered with something unreadable: {e}"))?;
    if let Some(e) = v.get("error") {
        bail!("{}", error_text(e));
    }
    let arr: Vec<Value> = match &v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => ["bots", "groups", "items", "entries", "targets", "agents"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_array))
            .cloned()
            .ok_or_else(|| anyhow!("`gbot {kind} list` returned no list: {}", out.trim()))?,
        _ => bail!("`gbot {kind} list` returned no list: {}", out.trim()),
    };
    Ok(arr
        .iter()
        .filter_map(|t| {
            let id = t.get("id").and_then(Value::as_str)?.to_owned();
            let name = t.get("name").and_then(Value::as_str).unwrap_or(&id).to_owned();
            Some(Target { kind: kind.to_owned(), name, id })
        })
        .collect())
}

/// A thread's JSON: entries at the top level or under a plausible key, plus the cursor fields
/// the README documents (`cursor`, `entryCount`, `gapReset`).
fn parse_thread(out: &str) -> Result<Thread> {
    let v: Value = serde_json::from_str(out)
        .map_err(|e| anyhow!("`gbot thread` answered with something unreadable: {e}"))?;
    if let Some(e) = v.get("error") {
        bail!("{}", error_text(e));
    }
    let arr: &[Value] = match &v {
        Value::Array(a) => a,
        Value::Object(o) => {
            if o.get("entryCount").and_then(Value::as_u64) == Some(0) {
                &[]
            } else {
                ["entries", "items", "messages", "transcript"]
                    .iter()
                    .find_map(|k| o.get(*k).and_then(Value::as_array))
                    .map(Vec::as_slice)
                    .ok_or_else(|| anyhow!("`gbot thread` returned no entries: {}", out.trim()))?
            }
        }
        _ => bail!("`gbot thread` returned no entries: {}", out.trim()),
    };
    let entries = arr
        .iter()
        .filter_map(|e| {
            let id = e.get("id").and_then(Value::as_str)?.to_owned();
            let text = ["text", "content", "body", "message"]
                .iter()
                .find_map(|k| e.get(*k).and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            Some(Entry {
                id,
                kind: e.get("kind").and_then(Value::as_str).unwrap_or_default().to_owned(),
                role: e.get("role").and_then(Value::as_str).map(str::to_owned),
                text,
                timestamp_ms: e.get("timestampMs").or_else(|| e.get("timestamp_ms")).and_then(Value::as_u64),
            })
        })
        .collect();
    Ok(Thread {
        entries,
        cursor: v.get("cursor").and_then(Value::as_str).map(str::to_owned),
        gap_reset: v.get("gapReset").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// The `error` field of a failure document: `{code, message}` or a plain string.
fn error_text(e: &Value) -> String {
    match e {
        Value::String(s) => s.clone(),
        Value::Object(o) => o
            .get("message")
            .or_else(|| o.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| Value::Object(o.clone()).to_string()),
        other => other.to_string(),
    }
}

/// Persist a poll's new entries and advance the cursor. During a turn, skip our own echo and
/// save assistant entries together in the reply before advancing the cursor.
fn sync_once(
    db: &Db,
    conversation_id: &str,
    entries: Vec<Entry>,
    cursor: Option<&str>,
    mut reply: Option<&mut TurnReply<'_>>,
) -> Result<Vec<(&'static str, String)>> {
    let mut persisted = Vec::new();
    let mut leaf: Option<String> = None;
    for e in entries {
        let role = if e.role.as_deref() == Some("user") { "user" } else { "assistant" };
        if let Some(reply) = reply.as_mut() {
            if role == "assistant" {
                persisted.push((role, e.text));
                continue;
            }
            if e.text == reply.user_text {
                continue;
            }
        }
        let parent = match &leaf {
            Some(id) => id.clone(),
            None => db.active_leaf(conversation_id)?.unwrap_or_default(),
        };
        let id = db.insert_message(
            conversation_id,
            Some(parent.as_str()).filter(|p| !p.is_empty()),
            role,
            &e.text,
            None,
            &[],
        )?;
        leaf = Some(id);
        persisted.push((role, e.text));
    }
    if let Some(reply) = reply {
        let mut texts = persisted.iter().filter(|(role, _)| *role == "assistant").peekable();
        if texts.peek().is_some() {
            let mut content = reply.content.clone();
            for (_, text) in texts {
                if !content.is_empty() {
                    content.push_str("\n\n");
                }
                content.push_str(text);
            }
            db.finish_message(reply.assistant_id, &content, None, None, None)?;
            *reply.content = content;
        }
    }
    if let Some(c) = cursor {
        db.set_gbot_cursor(conversation_id, c)?;
    }
    if !persisted.is_empty() {
        db.touch_conversation(conversation_id)?;
    }
    Ok(persisted)
}

fn conversation_lock(conversation_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    type Lock = tokio::sync::Mutex<()>;
    static LOCKS: Mutex<BTreeMap<String, Weak<Lock>>> = Mutex::new(BTreeMap::new());
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = locks.get(conversation_id).and_then(Weak::upgrade) {
        return lock;
    }
    // An owned guard or a waiter keeps the lock alive. Prune idle keys on insertion.
    locks.retain(|_, lock| lock.strong_count() != 0);
    let lock = Arc::new(Lock::new(()));
    locks.insert(conversation_id.to_owned(), Arc::downgrade(&lock));
    lock
}

async fn prime_cursor(
    resolved: &Resolved,
    db: &Db,
    conversation_id: &str,
    target: &str,
) -> Result<Option<String>> {
    let cursor = thread(resolved, target, None, 1).await?.cursor;
    if let Some(c) = &cursor {
        db.set_gbot_cursor(conversation_id, c)?;
    }
    Ok(cursor)
}

/// Read whatever the thread has gained since this node last looked (opening a conversation,
/// or catching up after a pause). Returns how many messages were persisted.
pub async fn refresh(db: &Db, paths: &AgentPaths, conversation_id: &str) -> Result<usize> {
    let Ok(_guard) = conversation_lock(conversation_id).try_lock_owned() else {
        return Ok(0);
    };
    let conv = db
        .get_conversation(conversation_id)?
        .ok_or_else(|| anyhow!("no such conversation"))?;
    if conv.kind != "gbot" {
        bail!("not a Grok Bot conversation");
    }
    let target = conv.gbot_target.ok_or_else(|| anyhow!("conversation has no Grok Bot target"))?;
    let resolved = resolve(paths, true)?;
    let Some(cursor) = conv.gbot_cursor else {
        prime_cursor(&resolved, db, conversation_id, &target).await?;
        return Ok(0);
    };
    let mut poll = thread(&resolved, &target, Some(&cursor), 200).await?;
    // A reset after a known cursor may contain messages already here. Take only its cursor.
    if poll.gap_reset {
        poll.entries.clear();
    }
    Ok(sync_once(db, conversation_id, poll.entries, poll.cursor.as_deref(), None)?.len())
}

/// One turn of a Grok Bot conversation: persist the user's message, send it, poll the thread
/// for what comes back, and stream and save the reply in one assistant message.
/// Ends when the bot goes quiet after replying, [`TURN_DEADLINE`] passes, or `cancel` fires —
/// the caller registers `cancel` with the `ChatManager` first, so `cancel_chat` finds it.
///
/// After `Started`, save the reply collected so far along with any turn error.
pub async fn turn(
    db: &Db,
    paths: &AgentPaths,
    conversation_id: &str,
    target: &str,
    text: &str,
    parent_id: Option<&str>,
    emit: &chat::Emit,
    cancel: CancellationToken,
) -> Result<()> {
    let leaf = db.active_leaf(conversation_id)?;
    let _guard = conversation_lock(conversation_id).lock_owned().await;
    // A catch-up that held the lock may have added messages at the end. Continue after them.
    let new_leaf = if parent_id == leaf.as_deref() { db.active_leaf(conversation_id)? } else { None };
    let parent_id = new_leaf.as_deref().or(parent_id);
    let cursor = db
        .get_conversation(conversation_id)?
        .ok_or_else(|| anyhow!("no such conversation"))?
        .gbot_cursor;
    let resolved = resolve(paths, true)?;
    let user_id = db.insert_message(conversation_id, parent_id, "user", text, None, &[])?;
    let assistant_id = db.insert_message(conversation_id, Some(&user_id), "assistant", "", None, &[])?;
    db.touch_conversation(conversation_id)?;
    let _ = emit.send(ChatEvent::Started {
        user_message_id: user_id,
        assistant_message_id: assistant_id.clone(),
    });

    let mut content = String::new();
    let mut reply = TurnReply { user_text: text, assistant_id: &assistant_id, content: &mut content };
    let error = turn_inner(&resolved, db, conversation_id, target, cursor, &mut reply, emit, cancel)
        .await
        .err()
        .map(|e| format!("{e:#}"));
    if let Some(e) = &error {
        let _ = emit.send(ChatEvent::Error { message: e.clone() });
    } else {
        let _ = emit.send(ChatEvent::Done { stop_reason: None, usage: None, served_model: None });
    }
    db.finish_message(&assistant_id, &content, None, error.as_deref(), None)?;
    db.touch_conversation(conversation_id)?;
    Ok(())
}

/// The send-and-poll half of [`turn`] fills the reply as entries arrive.
async fn turn_inner(
    resolved: &Resolved,
    db: &Db,
    conversation_id: &str,
    target: &str,
    mut cursor: Option<String>,
    reply: &mut TurnReply<'_>,
    emit: &chat::Emit,
    cancel: CancellationToken,
) -> Result<()> {
    // A conversation with no cursor yet must not import the bot's whole thread history: prime
    // a cursor at today's end first, so the first poll only sees what the send produces.
    if cursor.is_none() {
        cursor = prime_cursor(resolved, db, conversation_id, target).await?;
    }
    // Stopped while waiting for a catch-up or the first read: nothing was sent yet.
    if cancel.is_cancelled() {
        return Ok(());
    }
    let _ = emit.send(ChatEvent::Status { message: format!("Sending to {target}…") });
    send_message(resolved, target, reply.user_text).await?;
    let _ = emit.send(ChatEvent::Status { message: format!("Waiting for {target}…") });

    let deadline = Instant::now() + TURN_DEADLINE;
    let mut replied = false;
    let mut quiet = 0u32;
    let mut delay = Duration::from_secs(1);
    let mut cancelled = false;
    let mut timed_out = false;
    loop {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => { cancelled = true; break; }
            _ = tokio::time::sleep(delay) => {}
        }
        match thread(resolved, target, cursor.as_deref(), 40).await {
            Ok(mut poll) => {
                if poll.gap_reset {
                    if cursor.is_some() {
                        poll.entries.clear();
                    }
                    let _ = emit.send(ChatEvent::Status {
                        message: "Grok Bot's thread history reset; continuing from here.".into(),
                    });
                }
                let persisted = sync_once(
                    db,
                    conversation_id,
                    poll.entries,
                    poll.cursor.as_deref(),
                    Some(&mut *reply),
                )?;
                if poll.cursor.is_some() {
                    cursor = poll.cursor;
                }
                let new_any = !persisted.is_empty();
                for (role, t) in persisted {
                    if role == "assistant" {
                        replied = true;
                        let _ = emit.send(ChatEvent::Text { text: t });
                    }
                }
                if new_any {
                    quiet = 0;
                    delay = Duration::from_secs(1);
                } else if replied {
                    // The reply is in and the thread went quiet twice: done.
                    quiet += 1;
                    if quiet >= 2 {
                        break;
                    }
                    delay = Duration::from_secs(2);
                } else {
                    delay = (delay + Duration::from_secs(1)).min(Duration::from_secs(8));
                }
            }
            Err(e) => {
                // A transient poll failure is a status line, not a dead turn: back off and retry
                // until the deadline.
                let _ = emit.send(ChatEvent::Status { message: format!("Polling failed: {e:#}") });
                delay = (delay + Duration::from_secs(1)).min(Duration::from_secs(8));
            }
        }
    }
    if cancelled {
        return Ok(());
    }
    if timed_out && !replied {
        bail!(
            "{target} has not replied yet — the thread may still be working. Send again later or open it in Grok Bot."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBot {
        db: Db,
        id: String,
        paths: AgentPaths,
        dir: crate::test_support::TestDir,
    }

    impl FakeBot {
        fn new() -> Option<Self> {
            let Some(python) = ["python3", "python"].into_iter().find_map(|name| {
                let path = which(name)?;
                std::process::Command::new(&path)
                    .arg("--version")
                    .output()
                    .is_ok_and(|out| out.status.success())
                    .then_some(path)
            }) else {
                eprintln!("skipped: no python");
                return None;
            };
            let dir = crate::test_support::TestDir::new("pb", "bot-thread");
            let script = dir.join("bot.py");
            std::fs::write(&script, r#"
import json
import sys
from pathlib import Path

ready = Path(__file__).with_name("ready")
args = sys.argv[1:]
if args[0] == "send":
    ready.write_text("sent")
    print(json.dumps({"exitCode": 0}))
else:
    assert args[0] == "thread"
    def entry(id, role, text):
        return {"id": id, "role": role, "text": text}

    after = args[args.index("--after") + 1] if "--after" in args else None
    if ready.exists() and ready.read_text() == "broken":
        sys.exit("thread unavailable")
    if ready.exists() and ready.read_text() == "reset":
        print(json.dumps({"cursor": "after-reset", "gapReset": True,
                          "entries": [entry("old", "assistant", "old history")]}))
        sys.exit()
    if after is None:
        assert args[args.index("--limit") + 1] == "1"
        cursor, entries = "seed", [entry("seed", "assistant", "old history")]
    elif after == "seed" and ready.exists() and ready.read_text() == "external":
        cursor, entries = "first", [entry("first", "assistant", "external reply")]
    elif after == "seed" and ready.exists():
        cursor, entries = "first", [
            entry("echo", "user", "hello"),
            entry("first", "assistant", "first reply"),
        ]
    elif after == "first":
        cursor, entries = "second", [entry("second", "assistant", "second reply")]
    else:
        cursor, entries = after, []
    print(json.dumps({"cursor": cursor, "entries": entries}))
"#).unwrap();
            #[cfg(unix)]
            let program = {
                use std::os::unix::fs::PermissionsExt;
                let program = dir.join("fake-bot");
                std::fs::write(&program, format!(
                    "#!/bin/sh\nexec '{}' '{}' \"$@\"\n",
                    python.to_string_lossy().replace('\'', "'\"'\"'"),
                    script.to_string_lossy().replace('\'', "'\"'\"'"),
                )).unwrap();
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
                program
            };
            #[cfg(windows)]
            let program = {
                let program = dir.join("fake-bot.cmd");
                std::fs::write(&program, format!(
                    "@\"{}\" \"{}\" %*\r\n", python.display(), script.display(),
                )).unwrap();
                program
            };
            let mut paths = AgentPaths::new();
            paths.insert(OVERRIDE_KEY.into(), program.to_string_lossy().into_owned());
            let db = Db::open(&dir.join("test.db")).unwrap();
            let id = db.create_gbot_conversation("test-bot", None).unwrap().id;
            Some(Self { db, id, paths, dir })
        }

        fn cursor(&self) -> Option<String> {
            self.db.get_conversation(&self.id).unwrap().unwrap().gbot_cursor
        }

        async fn turn(&self, emit: &chat::Emit, cancel: CancellationToken) {
            turn(&self.db, &self.paths, &self.id, "test-bot", "hello", None, emit, cancel)
                .await
                .unwrap();
        }

        fn reply_error(&self) -> Option<String> {
            self.db.with_conn(|conn| {
                conn.query_row("SELECT error FROM messages WHERE conversation_id = ?1 AND role = 'assistant'",
                    [&self.id], |row| row.get(0)).unwrap()
            })
        }

        async fn refresh(&self) -> usize {
            refresh(&self.db, &self.paths, &self.id).await.unwrap()
        }

        fn assert_messages(&self, expected: &[(&str, &str)]) {
            let messages = self.db.list_messages(&self.id).unwrap();
            let actual: Vec<_> = messages.iter().map(|m| (m.role.as_str(), m.content.as_str())).collect();
            assert_eq!(actual, expected);
            let total: usize = self.db.with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM messages WHERE conversation_id = ?1",
                    [&self.id], |row| row.get::<_, i64>(0)).unwrap() as usize
            });
            assert_eq!(total, expected.len());
        }
    }

    #[tokio::test]
    async fn turn_stores_two_reply_entries_in_one_message() {
        let Some(bot) = FakeBot::new() else { return };
        let emit = chat::Emit(Arc::new(|_| {}));
        tokio::time::timeout(Duration::from_secs(30), bot.turn(&emit, CancellationToken::new()))
            .await.unwrap();
        bot.assert_messages(&[("user", "hello"), ("assistant", "first reply\n\nsecond reply")]);
    }

    #[tokio::test]
    async fn placeholder_is_saved_before_cursor_and_survives_cancel() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.with_conn(|conn| conn.execute_batch(
            "CREATE TEMP TABLE cursor_audit (content TEXT);
             CREATE TEMP TRIGGER audit_reply_cursor BEFORE UPDATE OF gbot_cursor ON conversations
             WHEN NEW.gbot_cursor = 'first'
             BEGIN
                 INSERT INTO cursor_audit SELECT m.content FROM messages m
                 JOIN messages parent ON parent.id = m.parent_id
                 WHERE m.conversation_id = NEW.id AND m.role = 'assistant' AND parent.role = 'user';
             END;"
        )).unwrap();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let emit = chat::Emit(Arc::new(move |event| {
            if matches!(event, ChatEvent::Text { .. }) {
                stop.cancel();
            }
        }));
        tokio::time::timeout(Duration::from_secs(6), bot.turn(&emit, cancel)).await.unwrap();
        assert_eq!(bot.cursor().as_deref(), Some("first"));
        let at_cursor: String = bot.db.with_conn(|conn| {
            conn.query_row("SELECT content FROM cursor_audit", [], |row| row.get(0)).unwrap()
        });
        assert_eq!(at_cursor, "first reply");
        bot.assert_messages(&[("user", "hello"), ("assistant", "first reply")]);
    }

    #[tokio::test]
    async fn refresh_primes_without_importing_and_then_inserts_a_delta() {
        let Some(bot) = FakeBot::new() else { return };
        assert_eq!(bot.refresh().await, 0);
        assert_eq!(bot.cursor().as_deref(), Some("seed"));
        bot.assert_messages(&[]);
        std::fs::write(bot.dir.join("ready"), "external").unwrap();
        assert_eq!(bot.refresh().await, 1);
        assert_eq!(bot.cursor().as_deref(), Some("first"));
        bot.assert_messages(&[("assistant", "external reply")]);
    }

    #[tokio::test]
    async fn turn_continues_after_messages_a_catch_up_added_while_it_waited() {
        let Some(bot) = FakeBot::new() else { return };
        let guard = conversation_lock(&bot.id).lock_owned().await;
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let emit = chat::Emit(Arc::new(move |event| {
            if matches!(event, ChatEvent::Text { .. }) {
                stop.cancel();
            }
        }));
        let turn = bot.turn(&emit, cancel);
        tokio::pin!(turn);
        tokio::select! {
            biased;
            _ = &mut turn => panic!("turn did not wait for the lock"),
            _ = tokio::task::yield_now() => {}
        }
        bot.db.insert_message(&bot.id, None, "assistant", "caught up", None, &[]).unwrap();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(6), turn).await.unwrap();
        bot.assert_messages(&[("assistant", "caught up"), ("user", "hello"), ("assistant", "first reply")]);
    }

    #[tokio::test]
    async fn a_turn_stopped_while_it_waits_sends_nothing() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.set_gbot_cursor(&bot.id, "seed").unwrap();
        let guard = conversation_lock(&bot.id).lock_owned().await;
        let emit = chat::Emit(Arc::new(|_| {}));
        let cancel = CancellationToken::new();
        let turn = bot.turn(&emit, cancel.clone());
        tokio::pin!(turn);
        tokio::select! {
            biased;
            _ = &mut turn => panic!("turn did not wait for the lock"),
            _ = tokio::task::yield_now() => {}
        }
        cancel.cancel();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(30), turn).await.unwrap();
        assert!(!bot.dir.join("ready").exists(), "the message was sent after Stop");
        bot.assert_messages(&[("user", "hello"), ("assistant", "")]);
    }

    #[tokio::test]
    async fn a_turn_that_waited_reads_from_the_position_the_catch_up_left() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.set_gbot_cursor(&bot.id, "seed").unwrap();
        let guard = conversation_lock(&bot.id).lock_owned().await;
        let emit = chat::Emit(Arc::new(|_| {}));
        let turn = bot.turn(&emit, CancellationToken::new());
        tokio::pin!(turn);
        tokio::select! {
            biased;
            _ = &mut turn => panic!("turn did not wait for the lock"),
            _ = tokio::task::yield_now() => {}
        }
        bot.db.set_gbot_cursor(&bot.id, "first").unwrap();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(30), turn).await.unwrap();
        bot.assert_messages(&[("user", "hello"), ("assistant", "second reply")]);
    }

    #[tokio::test]
    async fn a_turn_keeps_the_parent_it_was_given() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.set_gbot_cursor(&bot.id, "seed").unwrap();
        let insert = |parent: Option<&str>, role, text| {
            bot.db.insert_message(&bot.id, parent, role, text, None, &[]).unwrap()
        };
        let first = insert(None, "user", "one");
        insert(Some(&first), "assistant", "two");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let emit = chat::Emit(Arc::new(|_| {}));
        turn(&bot.db, &bot.paths, &bot.id, "test-bot", "hello", Some(&first), &emit, cancel).await.unwrap();
        let parent: String = bot.db.with_conn(|conn| {
            conn.query_row("SELECT parent_id FROM messages WHERE content = 'hello'", [], |row| row.get(0)).unwrap()
        });
        assert_eq!(parent, first);
    }

    #[tokio::test]
    async fn a_first_read_that_fails_stops_the_send() {
        let Some(bot) = FakeBot::new() else { return };
        std::fs::write(bot.dir.join("ready"), "broken").unwrap();
        let emit = chat::Emit(Arc::new(|_| {}));
        tokio::time::timeout(Duration::from_secs(30), bot.turn(&emit, CancellationToken::new())).await.unwrap();
        assert_eq!(std::fs::read_to_string(bot.dir.join("ready")).unwrap(), "broken", "the message was sent");
        assert!(bot.reply_error().is_some());
    }

    #[tokio::test]
    async fn a_position_that_cannot_be_saved_ends_the_turn_and_keeps_the_text() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.with_conn(|conn| conn.execute_batch(
            "CREATE TEMP TRIGGER refuse_cursor BEFORE UPDATE OF gbot_cursor ON conversations
             WHEN NEW.gbot_cursor = 'first'
             BEGIN SELECT RAISE(ABORT, 'disk trouble'); END;"
        )).unwrap();
        let emit = chat::Emit(Arc::new(|_| {}));
        tokio::time::timeout(Duration::from_secs(30), bot.turn(&emit, CancellationToken::new())).await.unwrap();
        bot.assert_messages(&[("user", "hello"), ("assistant", "first reply")]);
        assert_eq!(bot.cursor().as_deref(), Some("seed"));
        assert!(bot.reply_error().unwrap().contains("disk trouble"));
    }

    #[tokio::test]
    async fn a_catch_up_after_a_reset_takes_only_the_position() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.set_gbot_cursor(&bot.id, "seed").unwrap();
        std::fs::write(bot.dir.join("ready"), "reset").unwrap();
        assert_eq!(bot.refresh().await, 0);
        assert_eq!(bot.cursor().as_deref(), Some("after-reset"));
        bot.assert_messages(&[]);
    }

    #[tokio::test]
    async fn refresh_skips_while_turn_owns_the_thread() {
        let Some(bot) = FakeBot::new() else { return };
        bot.db.set_gbot_cursor(&bot.id, "seed").unwrap();
        let waiting = Arc::new(tokio::sync::Notify::new());
        let signal = waiting.clone();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let emit = chat::Emit(Arc::new(move |event| match event {
            ChatEvent::Status { message } if message.starts_with("Waiting for ") => signal.notify_one(),
            ChatEvent::Text { .. } => stop.cancel(),
            _ => {}
        }));
        let turn = bot.turn(&emit, cancel);
        tokio::pin!(turn);
        tokio::select! {
            biased;
            result = tokio::time::timeout(Duration::from_secs(6), waiting.notified()) => result.unwrap(),
            _ = &mut turn => panic!("turn ended before polling"),
        }
        assert!(bot.dir.join("ready").is_file());
        assert_eq!(bot.cursor().as_deref(), Some("seed"));
        // The send has published a reply, but the turn future is suspended before its first poll.
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), bot.refresh()).await.unwrap(), 0);
        tokio::time::timeout(Duration::from_secs(6), turn).await.unwrap();
        bot.assert_messages(&[("user", "hello"), ("assistant", "first reply")]);
    }

    /// The exact document `gbot doctor --json` printed on 2026-12-05 (no Grok Bot app signed in).
    const DOCTOR_JSON: &str = r#"{"candidates":["/home/box/agent-data/agents","/Users/x/.grokbot/agent-data/agents"],"found":[],"gatewayAuthPresent":true,"grokBotAppSession":{"present":false,"usable":false},"note":"Live roster is on the box. A missing cached route can reconnect through the active Grok Bot account.","resolved":null}"#;

    #[test]
    fn reads_doctor_json() {
        let d: Doctor = serde_json::from_str(DOCTOR_JSON).unwrap();
        assert!(d.gateway_auth_present);
        assert!(!d.grok_bot_app_session.present);
        assert!(!d.grok_bot_app_session.usable);
        assert!(d.note.as_deref().is_some_and(|n| n.starts_with("Live roster")));
    }

    /// A doctor without the optional fields still parses (upstream may drop them).
    #[test]
    fn reads_a_bare_doctor_json() {
        let d: Doctor = serde_json::from_str(r#"{"gatewayAuthPresent":false}"#).unwrap();
        assert!(!d.gateway_auth_present);
        assert!(!d.grok_bot_app_session.present);
        assert!(d.note.is_none());
    }

    #[test]
    fn reads_gbots_version_banner() {
        assert_eq!(parse_version("gbot 0.12.5\n").as_deref(), Some("0.12.5"));
        assert_eq!(parse_version("grok (dev)"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn an_override_path_must_exist() {
        let mut paths = AgentPaths::new();
        paths.insert("gbot".into(), "/no/such/gbot".into());
        let err = resolve(&paths, true).unwrap_err().to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn an_override_file_wins_over_path() {
        let dir = crate::test_support::TestDir::new("pb", "gbot-override");
        let file = dir.join("gbot");
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&file, perms).unwrap();
        }

        let mut paths = AgentPaths::new();
        paths.insert("gbot".into(), file.to_string_lossy().into_owned());
        let r = resolve(&paths, true).unwrap();
        assert_eq!(r.source, Source::Override);
        assert_eq!(r.program, file);
    }

    /// A fake installed package: the preset must pick the plain entry, not the `-flight` variant.
    #[test]
    fn finds_the_mcp_entry_by_glob() {
        let root = crate::test_support::TestDir::new("pb", "gbot-pkg");
        let mcp = root.join("dist").join("mcp");
        std::fs::create_dir_all(&mcp).unwrap();
        std::fs::write(mcp.join("mcp-grok-bot-b8c2461e.mjs"), "").unwrap();
        std::fs::write(mcp.join("mcp-grok-bot-b8c2461e-flight.mjs"), "").unwrap();
        std::fs::write(mcp.join("mcp-claude-channel-8029413c.mjs"), "").unwrap();

        let entry = mcp_entry(&root).unwrap();
        assert!(entry.ends_with("dist/mcp/mcp-grok-bot-b8c2461e.mjs"), "{}", entry.display());

        let cfg = mcp_config(&root).unwrap();
        assert_eq!(cfg.transport, "stdio");
        assert_eq!(cfg.args, [entry.to_string_lossy().into_owned()]);
        assert_eq!(cfg.env.len(), 1);
        assert_eq!(cfg.env[0].name, "AGENT_BUNDLE_PLUGIN_ROOT");
        assert!(cfg.env[0].value.ends_with("dist"), "{}", cfg.env[0].value);
        assert!(!cfg.env[0].secret);
    }

    #[test]
    fn a_package_without_the_entry_is_an_error_not_a_guess() {
        let root = crate::test_support::TestDir::new("pb", "gbot-empty");
        let mcp = root.join("dist").join("mcp");
        std::fs::create_dir_all(&mcp).unwrap();
        std::fs::write(mcp.join("mcp-grok-bot-x-flight.mjs"), "").unwrap();
        assert!(mcp_entry(&root).is_err());
    }

    // --- roster / thread / send parsing (success shapes are assumed, not observed: see
    // docs/design/grok-bot.md; every shape the documented fields allow is accepted) ---

    #[test]
    fn reads_a_roster_array() {
        let t = parse_targets(r#"[{"id":"b1","name":"Researcher"}]"#, true, "", "bot").unwrap();
        assert_eq!(t, vec![Target { kind: "bot".into(), name: "Researcher".into(), id: "b1".into() }]);
        // No name: the id stands in, so a target is always pickable.
        let t = parse_targets(r#"[{"id":"b2"}]"#, true, "", "group").unwrap();
        assert_eq!(t[0].name, "b2");
        assert_eq!(t[0].kind, "group");
    }

    #[test]
    fn reads_a_roster_object_envelope() {
        let t = parse_targets(r#"{"bots":[{"id":"b1","name":"A"},{"id":"b2","name":"B"}]}"#, true, "", "bot").unwrap();
        assert_eq!(t.len(), 2);
        let t = parse_targets(r#"{"items":[{"id":"g1","name":"Room"}]}"#, true, "", "group").unwrap();
        assert_eq!(t[0].id, "g1");
    }

    #[test]
    fn a_roster_failure_says_why() {
        let e = parse_targets("", false, "node: not found", "bot").unwrap_err().to_string();
        assert!(e.contains("node: not found"), "{e}");
        let e = parse_targets(r#"{"error":{"code":"render-failed","message":"listAgents failed: 404"}}"#, true, "", "bot")
            .unwrap_err()
            .to_string();
        assert!(e.contains("404"), "{e}");
        let e = parse_targets(r#"{"something":1}"#, true, "", "bot").unwrap_err().to_string();
        assert!(e.contains("no list"), "{e}");
    }

    #[test]
    fn reads_a_thread_delta() {
        let out = r#"{"cursor":"c7","entryCount":2,"gapReset":false,
            "entries":[{"id":"e1","kind":"message","role":"user","text":"hi"},
                       {"id":"e2","kind":"message","role":"assistant","text":"hello"}]}"#;
        let t = parse_thread(out).unwrap();
        assert_eq!(t.cursor.as_deref(), Some("c7"));
        assert!(!t.gap_reset);
        assert_eq!(t.entries.len(), 2);
        assert_eq!(t.entries[1].role.as_deref(), Some("assistant"));
        assert_eq!(t.entries[1].text, "hello");
    }

    #[test]
    fn reads_an_empty_thread() {
        let t = parse_thread(r#"{"cursor":"c1","entryCount":0,"gapReset":false}"#).unwrap();
        assert!(t.entries.is_empty());
        assert_eq!(t.cursor.as_deref(), Some("c1"));
        // A reset answers with one bounded snapshot and says so.
        let t = parse_thread(r#"{"cursor":"c2","entryCount":1,"gapReset":true,"entries":[{"id":"e9","text":"old"}]}"#).unwrap();
        assert!(t.gap_reset);
        assert_eq!(t.entries[0].text, "old");
    }

    #[test]
    fn a_thread_failure_is_an_error() {
        let e =
            parse_thread(r#"{"error":{"code":"render-failed","message":"The operation was aborted"}}"#).unwrap_err();
        assert!(e.to_string().contains("aborted"), "{e}");
        assert!(parse_thread(r#"{"nonsense":true}"#).is_err());
        assert!(parse_thread("not json").is_err());
    }

    #[test]
    fn a_send_is_judged_by_its_document_not_its_exit_code() {
        // The observed failure shape: exit 1, reason on stdout.
        let e = check_send(false, r#"{"delivery":"rejected","error":"The operation was aborted due to timeout","exitCode":1}"#, "")
            .unwrap_err()
            .to_string();
        assert!(e.contains("aborted"), "{e}");
        // A gateway error document, even with a clean exit.
        let e = check_send(true, r#"{"error":{"code":"render-failed","message":"404"}}"#, "").unwrap_err();
        assert!(e.to_string().contains("404"), "{e}");
        // Success documents pass; so does plain text from a clean exit.
        assert!(check_send(true, r#"{"delivery":"accepted","messageId":"m1","exitCode":0}"#, "").is_ok());
        assert!(check_send(true, "sent", "").is_ok());
        // No document and a failure exit: the reason, whichever stream carried it.
        let e = check_send(false, "", "stderr reason").unwrap_err().to_string();
        assert!(e.contains("stderr reason"), "{e}");
    }

    /// The status and roster the web/socket callers may read carry flags and names only: no
    /// token, no credentialed gateway URL, no auth-source secret, even when `gbot` prints them.
    #[test]
    fn status_and_roster_carry_no_credentials() {
        const SENTINEL: &str = "pb-sentinel-7f3a9c";
        let doctor = format!(
            r#"{{"gatewayAuthPresent":true,"gatewayUrl":"https://user:{SENTINEL}@cursor.sh","token":"{SENTINEL}",
                "authSource":"{SENTINEL}","grokBotAppSession":{{"present":true,"usable":true}},"note":null}}"#
        );
        let status = Status {
            available: true,
            program: "gbot".into(),
            source: "path",
            doctor: Some(serde_json::from_str(&doctor).unwrap()),
            ..Default::default()
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains(SENTINEL), "status leaked a credential: {json}");

        let roster = parse_targets(
            &format!(
                r#"[{{"id":"b1","name":"Researcher","token":"{SENTINEL}",
                    "gatewayUrl":"https://user:{SENTINEL}@cursor.sh","authSource":"{SENTINEL}"}}]"#
            ),
            true,
            "",
            "bot",
        )
        .unwrap();
        let json = serde_json::to_string(&roster).unwrap();
        assert!(!json.contains(SENTINEL), "roster leaked a credential: {json}");
    }
}
