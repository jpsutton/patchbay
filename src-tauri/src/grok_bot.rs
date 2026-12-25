//! Grok Bot (Cursor's cloud agent) support: locating the `gbot` CLI, its local preflight, and
//! the managed npm install behind the "Grok Bot" MCP preset. Design and rationale:
//! docs/design/grok-bot.md. Everything shells out to the MIT-licensed `grok-bot-cli` package —
//! the gateway protocol and the Grok Bot app's session format are not ours to reimplement.

use std::path::{Path, PathBuf};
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

/// A poll's worth of new messages, persisted.
#[derive(Debug, Default, PartialEq)]
pub struct Delta {
    /// What was persisted, as `(role, text)` — the caller streams the assistant ones.
    pub persisted: Vec<(String, String)>,
    /// The cursor to read from next; `None` when the poll named none.
    pub cursor: Option<String>,
    pub gap_reset: bool,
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

/// One poll: read the thread after `after`, persist what is new (skipping our own send coming
/// back as an echo when `echo` is the text just sent), and advance the conversation's cursor.
///
/// A `gapReset` after a known cursor means the server answered with one bounded snapshot of
/// unknown provenance instead of a delta. Importing it could duplicate messages already here,
/// so the snapshot is dropped: only its cursor is taken, and the conversation catches up from
/// there on the next poll.
async fn sync_once(
    resolved: &Resolved,
    db: &Db,
    conversation_id: &str,
    target: &str,
    after: Option<&str>,
    echo: Option<&str>,
    limit: usize,
) -> Result<Delta> {
    let t = thread(resolved, target, after, limit).await?;
    let mut delta = Delta { persisted: Vec::new(), cursor: t.cursor.clone(), gap_reset: t.gap_reset };
    if t.gap_reset && after.is_some() {
        if let Some(c) = &t.cursor {
            db.set_gbot_cursor(conversation_id, c)?;
        }
        return Ok(delta);
    }
    let mut leaf: Option<String> = None;
    for e in t.entries {
        if echo == Some(e.text.as_str()) && e.role.as_deref() == Some("user") {
            continue;
        }
        let role = if e.role.as_deref() == Some("user") { "user" } else { "assistant" };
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
        delta.persisted.push((role.to_owned(), e.text));
    }
    if let Some(c) = &t.cursor {
        db.set_gbot_cursor(conversation_id, c)?;
    }
    if !delta.persisted.is_empty() {
        db.touch_conversation(conversation_id)?;
    }
    Ok(delta)
}

/// Read whatever the thread has gained since this node last looked (opening a conversation,
/// or catching up after a pause). Returns how many messages were persisted.
pub async fn refresh(db: &Db, paths: &AgentPaths, conversation_id: &str) -> Result<usize> {
    let conv = db
        .get_conversation(conversation_id)?
        .ok_or_else(|| anyhow!("no such conversation"))?;
    if conv.kind != "gbot" {
        bail!("not a Grok Bot conversation");
    }
    let target = conv.gbot_target.ok_or_else(|| anyhow!("conversation has no Grok Bot target"))?;
    let resolved = resolve(paths, true)?;
    let delta = sync_once(&resolved, db, conversation_id, &target, conv.gbot_cursor.as_deref(), None, 200).await?;
    Ok(delta.persisted.len())
}

/// One turn of a Grok Bot conversation: persist the user's message, send it, poll the thread
/// for what comes back, persist those entries as chat messages and stream them to `emit`.
/// Ends when the bot goes quiet after replying, [`TURN_DEADLINE`] passes, or `cancel` fires —
/// the caller registers `cancel` with the `ChatManager` first, so `cancel_chat` finds it.
///
/// Everything after `Started` is finished and emitted here (the assistant row never stays
/// empty); only a failure before that point returns `Err`, which the caller turns into an
/// `Error` event.
pub async fn turn(
    db: &Db,
    paths: &AgentPaths,
    conversation_id: &str,
    target: &str,
    start_cursor: Option<&str>,
    text: &str,
    parent_id: Option<&str>,
    emit: &chat::Emit,
    cancel: CancellationToken,
) -> Result<()> {
    let resolved = resolve(paths, true)?;
    let user_id = db.insert_message(conversation_id, parent_id, "user", text, None, &[])?;
    let assistant_id = db.insert_message(conversation_id, Some(&user_id), "assistant", "", None, &[])?;
    db.touch_conversation(conversation_id)?;
    let _ = emit.send(ChatEvent::Started {
        user_message_id: user_id,
        assistant_message_id: assistant_id.clone(),
    });

    let outcome = turn_inner(&resolved, db, conversation_id, target, start_cursor, text, emit, cancel).await;
    let (content, error) = match outcome {
        Ok(content) => (content, None),
        Err(e) => (String::new(), Some(format!("{e:#}"))),
    };
    if let Some(e) = &error {
        let _ = emit.send(ChatEvent::Error { message: e.clone() });
    } else {
        let _ = emit.send(ChatEvent::Done { stop_reason: None, usage: None, served_model: None });
    }
    db.finish_message(&assistant_id, &content, None, error.as_deref(), None)?;
    db.touch_conversation(conversation_id)?;
    Ok(())
}

/// The send-and-poll half of [`turn`]: the accumulated reply text, or the reason there is none.
async fn turn_inner(
    resolved: &Resolved,
    db: &Db,
    conversation_id: &str,
    target: &str,
    start_cursor: Option<&str>,
    text: &str,
    emit: &chat::Emit,
    cancel: CancellationToken,
) -> Result<String> {
    // A conversation with no cursor yet must not import the bot's whole thread history: prime
    // a cursor at today's end first, so the first poll only sees what the send produces.
    let cursor = match start_cursor {
        Some(c) => Some(c.to_owned()),
        None => thread(resolved, target, None, 1).await.ok().and_then(|t| t.cursor),
    };
    let _ = emit.send(ChatEvent::Status { message: format!("Sending to {target}…") });
    send_message(resolved, target, text).await?;
    let _ = emit.send(ChatEvent::Status { message: format!("Waiting for {target}…") });

    let deadline = Instant::now() + TURN_DEADLINE;
    let mut cursor = cursor;
    let mut content = String::new();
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
        match sync_once(resolved, db, conversation_id, target, cursor.as_deref(), Some(text), 40).await {
            Ok(delta) => {
                if let Some(c) = &delta.cursor {
                    cursor = Some(c.clone());
                }
                if delta.gap_reset {
                    let _ = emit.send(ChatEvent::Status {
                        message: "Grok Bot's thread history reset; continuing from here.".into(),
                    });
                }
                let mut new_any = false;
                for (role, t) in delta.persisted {
                    new_any = true;
                    if role == "assistant" {
                        replied = true;
                        if !content.is_empty() {
                            content.push_str("\n\n");
                        }
                        content.push_str(&t);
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
        return Ok(content);
    }
    if timed_out && !replied {
        bail!(
            "{target} has not replied yet — the thread may still be working. Send again later or open it in Grok Bot."
        );
    }
    Ok(content)
}



#[cfg(test)]
mod tests {
    use super::*;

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
