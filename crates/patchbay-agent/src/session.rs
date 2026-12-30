//! One conversation: its history, settings and the handles tools need.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use patchbay_llm::{Effort, Message, Part, Role};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::host::{Host, ModelClient};
use crate::prompts::Prompts;
use crate::mcp::McpSet;
use crate::rpc::Peer;
use crate::store::{Entry, Store, effective};
use crate::tools::shell;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Todo {
    pub content: String,
    pub status: String,
    #[serde(default, rename = "activeForm")]
    pub active_form: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Default,
    /// Read-only: explore and write a plan, then ask to leave.
    Plan,
}

impl Mode {
    pub fn id(self) -> &'static str {
        match self {
            Mode::Default => "default",
            Mode::Plan => "plan",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "default" => Some(Mode::Default),
            "plan" => Some(Mode::Plan),
            _ => None,
        }
    }
}

/// Token totals over a session.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

pub struct State {
    pub messages: Vec<Message>,
    pub model_id: String,
    pub mode: Mode,
    pub todos: Vec<Todo>,
    /// Tokens the last request put in the context window.
    pub context_tokens: u64,
    /// The model the last request used, to tell the model when it changes.
    pub last_model: Option<String>,
    /// The model the provider served the last reply with when it was not the one asked for.
    pub last_served: Option<String>,
    /// Model requests since TodoWrite was last used.
    pub since_todo_write: usize,
}

/// One user prompt, for rewinding: where it sits in the history and what files it changed.
pub struct PromptRec {
    /// Index of the prompt's message in `State::messages`.
    pub msg_index: usize,
    pub preview: String,
    /// File contents from before the prompt first changed them (`None`: it did not exist).
    pub files: HashMap<PathBuf, Option<Vec<u8>>>,
}

/// What a file looked like when the agent last read or wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub mtime: SystemTime,
    pub len: u64,
}

pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    pub host: Arc<dyn Host>,
    pub peer: Peer,
    pub state: tokio::sync::Mutex<State>,
    /// Cancels the running turn.
    pub cancel: Mutex<Option<CancellationToken>>,
    /// The running turn's task, so a stop can abort it even if it ignores cancellation.
    pub turn: Mutex<Option<tokio::task::AbortHandle>>,
    /// Cancels one running tool call, by tool call id, without ending the turn.
    pub calls: Mutex<HashMap<String, CancellationToken>>,
    pub busy: AtomicBool,
    pub files: Mutex<HashMap<PathBuf, Stamp>>,
    /// Changes of files the agent read that it was already told about.
    pub notified: Mutex<HashMap<PathBuf, Stamp>>,
    pub prompts: Mutex<Vec<PromptRec>>,
    /// Tokens subagents used, added to the turn's total when it ends.
    pub extra_usage: Mutex<Totals>,
    /// Shared, so a subagent's command can be stopped when the subagent itself is gone.
    pub shells: Arc<shell::Registry>,
    pub mcp: tokio::sync::Mutex<Arc<McpSet>>,
    /// The `mcpServers` list `mcp` was built from, so a parked set can be rebuilt. `None` = no servers.
    pub mcp_cfg: Mutex<Option<Value>>,
    /// `mcp` was dropped for idleness and is rebuilt by the next turn.
    pub mcp_parked: AtomicBool,
    /// When the last turn ended (or the session started): the idle clock for parking.
    pub idle_since: Mutex<std::time::Instant>,
    pub store: Store,
    /// Subagents this session started.
    pub agents: crate::subagent::Agents,
    /// What this session is doing now and when it last did something, for telling a stuck
    /// subagent from a busy one.
    pub live: crate::subagent::Liveness,
    /// Prefix of this session's tool-call ids on the client ("" for the main session), so a
    /// subagent's calls never collide with the main agent's.
    pub card_prefix: String,
    /// The client keeps `session/prompt` open for background subagents (`_meta.subagents`).
    pub keep_open: AtomicBool,
    /// This session's own choice about minified prompts; `None` follows the host's setting.
    pub minify: Mutex<Option<bool>>,
    /// This session's own reasoning effort; `None` follows the model's setting.
    pub effort: Mutex<Option<Effort>>,
    /// Messages the user sent into the running turn (`session/steering`).
    pub steer: Mutex<SteerInbox>,
    /// Woken when a message is steered in, for a turn that waits on background subagents.
    pub steered: tokio::sync::Notify,
    /// What the endpoint reported this session's requests cost so far, in USD (`None`: it
    /// reports no cost, and the host prices the tokens itself).
    pub cost_usd: Mutex<Option<f64>>,
    /// What this session loads from the user's Claude Code setup; reloaded with each prompt.
    pub claude: Mutex<Arc<crate::claude::Setup>>,
    /// The user was told that the project turns its hooks off.
    pub hooks_off_noted: AtomicBool,
    /// Context the SessionStart hooks gave, for the first prompt.
    pub start_context: Mutex<Vec<String>>,
    /// When the provider's prompt cache was last used (see `cache.rs`).
    pub cache: Mutex<crate::cache::CacheState>,
    /// Watches for a prompt cache that never hits (see `cachewatch.rs`).
    pub cache_watch: Mutex<crate::cachewatch::CacheWatch>,
    /// The standing `/goal`, if one is set (see `goal.rs`).
    pub goal: Mutex<Option<crate::goal::Goal>>,
    /// The date the session started (`YYYY-MM-DD`, UTC). With `Settings::stable_prefix` the
    /// system prompt shows this one instead of today's, so it does not change at midnight.
    pub started_on: String,
    /// With `Settings::stable_prefix`: the conversation was last told plan mode is on.
    pub plan_noted: AtomicBool,
    /// The system prompt and tools this session sends, fixed at its first request (see
    /// [`Frozen`]); `None` until then.
    pub frozen: Mutex<Option<Arc<Frozen>>>,
    /// What the conversation was last told about the prompt, when that differs from `frozen`
    /// (see `turn::prefix_note`). Not stored: a reload tells once more.
    pub told: Mutex<Option<Told>>,
}

/// The prefix of every request the session sends: `system` and `tools`. A signed thinking block
/// is bound to the prefix it was produced under, and a later model refuses a replayed block when
/// `system`, `tools` or an earlier message changed. So both are fixed at the first request, stored
/// (a reload sends the same bytes) and everything that changes later (date, plan mode, model,
/// instruction files, skills, tool list) reaches the model as a reminder in the conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frozen {
    pub system: Vec<patchbay_llm::SystemBlock>,
    pub tools: Vec<patchbay_llm::ToolSpec>,
    pub web_search: bool,
    /// The dynamic system sections as frozen: what a later change is compared with.
    pub sections: Vec<crate::prompt::Section>,
    /// The date the system prompt shows (`YYYY-MM-DD`, UTC).
    pub date: String,
}

/// What the conversation knows of the prompt now.
#[derive(Debug, Clone)]
pub struct Told {
    pub sections: Vec<crate::prompt::Section>,
    pub tools: Vec<patchbay_llm::ToolSpec>,
}

/// Messages steered into a running turn, waiting for the next step.
#[derive(Default)]
pub struct SteerInbox {
    /// A turn is running and will still read the inbox. Cleared, under the same lock, by the
    /// last look a turn takes before it ends, so no message is accepted and then dropped.
    pub open: bool,
    pub queued: Vec<Vec<Part>>,
}

pub fn stamp_of(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some(Stamp { mtime: m.modified().ok()?, len: m.len() })
}

impl Session {
    pub fn new(
        id: String,
        cwd: PathBuf,
        host: Arc<dyn Host>,
        peer: Peer,
        model_id: String,
        mode: Mode,
    ) -> Arc<Session> {
        let store = Store::new(&host.data_dir(), &id);
        Arc::new(Session {
            id,
            cwd,
            host,
            peer,
            state: tokio::sync::Mutex::new(State {
                messages: Vec::new(),
                model_id,
                mode,
                todos: Vec::new(),
                context_tokens: 0,
                last_model: None,
                last_served: None,
                since_todo_write: 0,
            }),
            cancel: Mutex::new(None),
            turn: Mutex::new(None),
            calls: Mutex::default(),
            busy: AtomicBool::new(false),
            files: Mutex::default(),
            notified: Mutex::default(),
            prompts: Mutex::default(),
            extra_usage: Mutex::default(),
            shells: Default::default(),
            mcp: tokio::sync::Mutex::new(Arc::new(McpSet::default())),
            mcp_cfg: Mutex::new(None),
            mcp_parked: AtomicBool::new(false),
            idle_since: Mutex::new(std::time::Instant::now()),
            store,
            agents: Default::default(),
            live: Default::default(),
            card_prefix: String::new(),
            keep_open: AtomicBool::new(false),
            minify: Mutex::new(None),
            effort: Mutex::new(None),
            steer: Mutex::default(),
            steered: tokio::sync::Notify::new(),
            cost_usd: Mutex::new(None),
            claude: Mutex::default(),
            hooks_off_noted: AtomicBool::new(false),
            start_context: Mutex::default(),
            cache: Mutex::default(),
            cache_watch: Mutex::default(),
            goal: Mutex::new(None),
            started_on: crate::prompt::today(),
            plan_noted: AtomicBool::new(false),
            frozen: Mutex::new(None),
            told: Mutex::new(None),
        })
    }

    /// Whether prompts go out minified: the session's own choice, else the host's setting.
    pub fn minifying(&self) -> bool {
        (*self.minify.lock().unwrap()).unwrap_or_else(|| self.host.settings().minify_prompts)
    }

    /// `model_id` ready to call, with this session's own overrides applied.
    pub async fn model_client(&self, model_id: &str) -> Result<ModelClient, String> {
        let mut mc = self.host.model_client(model_id).await?;
        if let Some(e) = *self.effort.lock().unwrap() {
            mc.client.config.effort = Some(e);
            if let Some(c) = &mut mc.chatgpt {
                c.client = (c.with_effort)(e)?;
            }
        }
        Ok(mc)
    }

    /// Stop the running turn for good, even one that ignores its cancel token. The goal is
    /// paused first (that is state the turn would otherwise never write), and every entry the
    /// turn already made is on disk: `Store::append` writes a whole line before the turn can
    /// reach its next await, so an abort cannot lose or half-write one.
    pub fn abort_turn(&self) {
        let Some(turn) = self.turn.lock().unwrap().take() else { return };
        crate::goal::interrupted(self, "cancelled");
        turn.abort();
    }

    /// Answer the tool calls a stop left without a result, here and in the transcript. Call before
    /// anything is added to a history whose turn may have been aborted.
    pub async fn answer_open_calls(&self) {
        let mut st = self.state.lock().await;
        if answer_dangling_calls(&mut st.messages)
            && let Some(m) = st.messages.last()
        {
            self.store.append(&Entry::Msg { m: m.clone() });
        }
    }

    /// Add a message to the history and to the transcript. The lock comes first: a turn aborted
    /// while it waits for it has then written neither, so the two never differ.
    pub async fn record(&self, m: Message) {
        let mut st = self.state.lock().await;
        self.store.append(&Entry::Msg { m: m.clone() });
        st.messages.push(m);
    }

    /// Take the messages steered in so far, as parts for the next user message: each behind a
    /// note that says it arrived mid-turn. Empty when none came. `close`: the turn ends unless
    /// something came, so stop taking more.
    pub fn take_steered(&self, close: bool) -> Vec<Part> {
        let mut inbox = self.steer.lock().unwrap();
        let queued = std::mem::take(&mut inbox.queued);
        if close && queued.is_empty() {
            inbox.open = false;
        }
        drop(inbox);
        let note = self.prompts().msg("steered", &[]);
        queued
            .into_iter()
            .flat_map(|parts| std::iter::once(Part::Text(crate::prompt::reminder(&note))).chain(parts))
            .collect()
    }

    /// The Claude Code setup this session uses.
    pub fn claude(&self) -> Arc<crate::claude::Setup> {
        self.claude.lock().unwrap().clone()
    }

    /// Read the Claude Code setup again (it may have changed on disk or in Settings). Returns
    /// whether the slash commands changed.
    pub fn reload_claude(&self) -> bool {
        let cfg = self.host.settings().claude;
        let setup = Arc::new(crate::claude::Setup::load(&cfg, &self.cwd, &self.host.data_dir()));
        let mut cur = self.claude.lock().unwrap();
        let changed = cur.commands != setup.commands || cur.skills != setup.skills;
        *cur = setup;
        changed
    }

    /// Tell the client the slash commands: `/compact`, the user's commands and skills.
    pub fn announce_commands(&self) {
        let setup = self.claude();
        let mut list = vec![json!({
            "name": "compact",
            "description": "Summarize the conversation to free up context",
            "input": {"hint": "what the summary should focus on"},
        })];
        list.push(json!({
            "name": "keepwarm",
            "description": "Refresh the prompt cache now; \"auto\" toggles automatic refresh",
            "input": {"hint": "auto"},
        }));
        list.push(json!({
            "name": "goal",
            "description": "Work on an objective across rounds until an independent check confirms it is done",
            "input": {"hint": "<objective> [--budget 500k] | pause | resume | clear"},
        }));
        for c in &setup.commands {
            let mut v = json!({"name": c.name, "description": c.description});
            if let Some(h) = &c.argument_hint {
                v["input"] = json!({"hint": h});
            }
            list.push(v);
        }
        for s in &setup.skills {
            list.push(json!({"name": s.name, "description": s.description}));
        }
        self.update(json!({"sessionUpdate": "available_commands_update", "availableCommands": list}));
    }

    /// Fields every hook gets on stdin.
    pub fn hook_input(&self, mode: Mode) -> Value {
        json!({
            "session_id": self.id,
            "transcript_path": "",
            "permission_mode": if mode == Mode::Plan { "plan" } else { "default" },
        })
    }

    /// Show hook notes (failures, `systemMessage`s) to the user.
    pub fn hook_notes(&self, notes: &[String]) {
        for n in notes {
            self.text_chunk("agent_thought_chunk", &format!("{n}\n"));
        }
    }

    /// Add a reported cost to the session's total; the total so far.
    pub fn add_cost(&self, cost: Option<f64>) -> Option<f64> {
        let mut total = self.cost_usd.lock().unwrap();
        if let Some(c) = cost {
            *total = Some(total.unwrap_or(0.0) + c);
        }
        *total
    }

    /// The prompt texts to use, in the form this session wants.
    pub fn prompts(&self) -> Prompts {
        Prompts::new(self.minifying())
    }

    /// A subagent's own session: same client, model and MCP servers, but its own history, files,
    /// shells and working directory. `prefix` keeps its tool-call ids apart.
    pub async fn child(&self, cwd: PathBuf, prefix: String, messages: Vec<Message>, mode: Mode) -> Arc<Session> {
        let model_id = self.state.lock().await.model_id.clone();
        Arc::new(Session {
            id: self.id.clone(),
            cwd,
            host: self.host.clone(),
            peer: self.peer.clone(),
            state: tokio::sync::Mutex::new(State {
                messages,
                model_id,
                mode,
                todos: Vec::new(),
                context_tokens: 0,
                last_model: None,
                last_served: None,
                since_todo_write: 0,
            }),
            cancel: Mutex::new(None),
            turn: Mutex::new(None),
            calls: Mutex::default(),
            busy: AtomicBool::new(false),
            files: Mutex::default(),
            notified: Mutex::default(),
            prompts: Mutex::default(),
            extra_usage: Mutex::default(),
            shells: Default::default(),
            mcp: tokio::sync::Mutex::new(self.mcp.lock().await.clone()),
            mcp_cfg: Mutex::new(None),
            mcp_parked: AtomicBool::new(false),
            idle_since: Mutex::new(std::time::Instant::now()),
            store: Store::at(crate::store::subagents_dir(&self.host.data_dir(), &self.id).join(format!("{}.jsonl", prefix.trim_end_matches(':')))),
            agents: Default::default(),
            live: Default::default(),
            card_prefix: prefix,
            keep_open: AtomicBool::new(false),
            // A subagent speaks the way its parent does, whatever the setting becomes later.
            minify: Mutex::new(Some(self.minifying())),
            effort: Mutex::new(*self.effort.lock().unwrap()),
            steer: Mutex::default(),
            steered: tokio::sync::Notify::new(),
            cost_usd: Mutex::new(None),
            claude: Mutex::new(self.claude()),
            hooks_off_noted: AtomicBool::new(false),
            start_context: Mutex::default(),
            cache: Mutex::default(),
            cache_watch: Mutex::default(),
            goal: Mutex::new(None),
            // A fork shares its parent's prompt cache, so it shows the same date.
            started_on: self.started_on.clone(),
            plan_noted: AtomicBool::new(false),
            frozen: Mutex::new(None),
            told: Mutex::new(None),
        })
    }

    /// Where the state of this session's subagents is written, for anyone looking from outside.
    pub fn agents_status_path(&self) -> PathBuf {
        crate::store::subagents_dir(&self.host.data_dir(), &self.id).join("status.json")
    }

    /// Whether reading `p` needs no approval: it is in the working directory, or it is this
    /// session's own history (its transcript or its subagents'), which summaries point the model at.
    pub fn may_read(&self, p: &std::path::Path) -> bool {
        use crate::tools::inside;
        let data = self.host.data_dir();
        inside(&self.cwd, p)
            || inside(&crate::store::sessions_dir(&data).join(format!("{}.jsonl", self.id)), p)
            || inside(&crate::store::subagents_dir(&data, &self.id), p)
    }

    /// Show the subagents' state: to the client, as a `subagents_update`, and in `status.json`.
    pub fn publish_agents(&self) {
        self.agents.write_status(&self.agents_status_path());
        let agents = self.agents.status();
        if !agents.is_empty() {
            self.update(json!({"sessionUpdate": "subagents_update", "agents": agents}));
        }
    }

    /// Send a `session/update`.
    pub fn update(&self, update: Value) {
        self.peer.notify("session/update", json!({"sessionId": self.id, "update": update}));
    }

    pub fn text_chunk(&self, kind: &str, text: &str) {
        self.update(text_update(kind, text));
    }

    pub fn save_meta(&self, model: &str, mode: Mode) {
        self.store.append(&Entry::Meta {
            cwd: self.cwd.to_string_lossy().into_owned(),
            model: model.to_owned(),
            mode: mode.id().to_owned(),
            minify: *self.minify.lock().unwrap(),
            effort: *self.effort.lock().unwrap(),
        });
    }

    /// Before a tool changes `path`: keep what it holds, once per prompt, so a rewind can restore it.
    pub fn snapshot_file(&self, path: &Path) {
        let mut prompts = self.prompts.lock().unwrap();
        if let Some(p) = prompts.last_mut() {
            p.files.entry(path.to_path_buf()).or_insert_with(|| std::fs::read(path).ok());
        }
    }

    /// Resolve a model path against the session directory before opening it.
    pub fn resolve(&self, p: &str) -> PathBuf {
        crate::tools::normalize_windows_path(&self.joined_path(p)).into_owned()
    }

    pub(crate) fn joined_path(&self, p: &str) -> PathBuf {
        let p = crate::tools::verbatim_separators(Path::new(p));
        if p.is_absolute() { p.into_owned() } else { self.cwd.join(p) }
    }

    /// Show the stored conversation to the client: what `session/load` replays. Each update is
    /// marked, so a window that already read the same turns from the session file can skip it.
    pub fn replay(&self, entries: &[Entry]) {
        for e in &effective(entries) {
            for mut u in entry_updates(e) {
                u["_meta"]["sessionLoadReplay"] = json!(true);
                self.update(u);
            }
        }
    }
}

fn text_update(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

/// The `session/update` values that show one stored entry to a client, in order: what
/// `session/load` replays, and what the paged history (`history.rs`) sends. One function for both,
/// so a window that reads history back shows the same cards a replay would.
pub(crate) fn entry_updates(e: &Entry) -> Vec<Value> {
    match e {
        Entry::Msg { m } => message_updates(m),
        Entry::Tool { call } => vec![call.clone()],
        Entry::Compacted { summary, .. } => vec![text_update(
            "agent_message_chunk",
            &format!("— Earlier conversation summarized —\n{}", summary.text()),
        )],
        // The goal reaches a client through `goal::announce`, not as history: an old state in an
        // older page of history must not replace the current one.
        Entry::Notice { kind, text, details, .. } => {
            let mut u = text_update("agent_message_chunk", "");
            u["sessionUpdate"] = json!("notice");
            u["kind"] = json!(kind);
            u["content"]["text"] = json!(text);
            if let Some(d) = details {
                u["details"] = d.clone();
            }
            vec![u]
        }
        Entry::Meta { .. } | Entry::Truncate { .. } | Entry::Req(_) | Entry::CacheMiss { .. } | Entry::Goal { .. } | Entry::Prefix(_) => Vec::new(),
    }
}

fn message_updates(m: &Message) -> Vec<Value> {
    m.parts
        .iter()
        .filter_map(|p| match (m.role, p) {
            (Role::User, Part::Text(t)) if !crate::prompt::is_reminder(t) => Some(text_update("user_message_chunk", t)),
            (Role::Assistant, Part::Text(t)) => Some(text_update("agent_message_chunk", t)),
            (Role::Assistant, Part::Reasoning { text, .. }) if !text.is_empty() => {
                Some(text_update("agent_thought_chunk", text))
            }
            _ => None,
        })
        .collect()
}

/// The state a stored session ends in.
pub struct Restored {
    pub minify: Option<bool>,
    pub effort: Option<Effort>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub mode: Option<Mode>,
    pub messages: Vec<Message>,
    pub goal: Option<crate::goal::Goal>,
    pub frozen: Option<Frozen>,
    /// The last message answers calls the transcript leaves open; it is not in the transcript.
    pub answered: bool,
}

/// A message the user wrote, as opposed to tool results and compaction summaries.
pub fn is_user_prompt(m: &Message) -> bool {
    m.role == Role::User
        && !m.parts.is_empty()
        && !m.parts.iter().any(|p| matches!(p, Part::ToolResult(_)))
        && !m.text().starts_with(crate::compact::SUMMARY_MARK)
        // Harness notes stored as messages (step budget, cut-off reply) are not the user's.
        && !m.parts.iter().all(|p| matches!(p, Part::Text(t) if crate::prompt::is_reminder(t)))
}

/// The rewind points of a restored conversation (their file snapshots are gone).
pub fn prompts_of(messages: &[Message]) -> Vec<PromptRec> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_user_prompt(m))
        .map(|(i, m)| PromptRec {
            msg_index: i,
            preview: m.text().chars().take(80).collect(),
            files: HashMap::new(),
        })
        .collect()
}

pub fn restore(entries: &[Entry]) -> Restored {
    let mut r = Restored { minify: None, effort: None, cwd: None, model: None, mode: None, messages: Vec::new(), goal: None, frozen: None, answered: false };
    for e in &effective(entries) {
        match e {
            Entry::Meta { cwd, model, mode, minify, effort } => {
                r.minify = *minify;
                r.effort = *effort;
                r.cwd = Some(cwd.clone());
                r.model = Some(model.clone());
                r.mode = Mode::parse(mode);
            }
            Entry::Msg { m } => r.messages.push(m.clone()),
            Entry::Compacted { summary, kept } => {
                r.messages = vec![summary.clone()];
                r.messages.extend_from_slice(kept);
            }
            Entry::Goal { goal } => r.goal = goal.clone(),
            Entry::Prefix(f) => r.frozen = Some(f.clone()),
            Entry::Notice { rollback, .. } => r.messages.truncate(r.messages.len().saturating_sub(*rollback)),
            Entry::Tool { .. } | Entry::Truncate { .. } | Entry::Req(_) | Entry::CacheMiss { .. } => {}
        }
    }
    // No turn survives a restart, so a goal that was running is paused.
    if let Some(g) = r.goal.as_mut()
        && g.status == crate::goal::GoalStatus::Active
    {
        g.status = crate::goal::GoalStatus::Paused;
        g.reason = "the session was closed while it ran".into();
    }
    r.answered = answer_dangling_calls(&mut r.messages);
    r
}

/// The calls of message `i` that the message after it has no result for.
fn unanswered(messages: &[Message], i: usize) -> impl Iterator<Item = &patchbay_llm::ToolCall> {
    let answered: Vec<&str> = messages
        .get(i + 1)
        .filter(|m| m.role == Role::User)
        .map(|m| m.parts.iter().filter_map(|p| if let Part::ToolResult(r) = p { Some(r.call_id.as_str()) } else { None }).collect())
        .unwrap_or_default();
    messages[i].tool_calls().filter(move |c| messages[i].role == Role::Assistant && !answered.contains(&c.id.as_str()))
}

/// How many calls in the history have no result: a provider refuses a request that has any.
pub fn open_calls(messages: &[Message]) -> usize {
    (0..messages.len()).map(|i| unanswered(messages, i).count()).sum()
}

/// For a call whose result was never recorded. It may have run, wholly or in part.
const INTERRUPTED: &str = "Interrupted: the turn was stopped before this call's result was recorded. The call may have run, in part or in full, so check what it did before you repeat it.";
/// The same for a call an earlier version left open in the middle of a transcript. The words stay
/// as they were first sent: signed thinking after it is bound to them.
const INTERRUPTED_EARLIER: &str = "Interrupted: Patchbay stopped before this call finished.";

/// A turn cut off between its tool calls and their results (it was stopped, or the app quit or
/// crashed) leaves calls no message answers, and providers refuse the whole conversation after
/// that. Answer each with an error, at the front of the next user message as the APIs require.
/// Whether that took a new message at the end. Never call it while a turn runs: its open calls are
/// still being worked on.
fn answer_dangling_calls(messages: &mut Vec<Message>) -> bool {
    drop_unfinished_searches(messages);
    let open_end = messages.last().is_some_and(|m| m.role == Role::Assistant && m.tool_calls().next().is_some());
    let mut i = 0;
    while i < messages.len() {
        let missing: Vec<Part> = {
            let earlier = messages.get(i + 1).is_some_and(|m| !m.parts.iter().any(|p| matches!(p, Part::ToolResult(_))));
            let note = if earlier { INTERRUPTED_EARLIER } else { INTERRUPTED };
            unanswered(messages, i).map(|c| Part::ToolResult(patchbay_llm::ToolResult::text(c, note, true))).collect()
        };
        if !missing.is_empty() {
            match messages.get_mut(i + 1).filter(|m| m.role == Role::User) {
                Some(next) => {
                    let at = next.parts.iter().take_while(|p| matches!(p, Part::ToolResult(_))).count();
                    next.parts.splice(at..at, missing);
                }
                None => messages.insert(i + 1, Message::with_parts(Role::User, missing)),
            }
        }
        i += 1;
    }
    open_end
}

/// A search the provider runs itself and had paused, in a turn that then ended: its call has no
/// result in the model's messages up to the next one of the user, and the API refuses half a pair.
fn drop_unfinished_searches(messages: &mut [Message]) {
    fn id<'a>(p: &'a Part, kind: &str, key: &str) -> Option<&'a str> {
        match p {
            Part::Reasoning { opaque: Some(v), .. } if v["type"] == kind => v[key].as_str(),
            _ => None,
        }
    }
    for reply in messages.chunk_by_mut(|a, b| a.role == Role::Assistant && b.role == Role::Assistant) {
        let found: Vec<String> =
            reply.iter().flat_map(|m| &m.parts).filter_map(|p| id(p, "web_search_tool_result", "tool_use_id").map(str::to_owned)).collect();
        for m in reply {
            m.parts.retain(|p| id(p, "server_tool_use", "id").is_none_or(|s| found.iter().any(|f| f == s)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn file_tools_use_normalized_windows_paths_with_a_verbatim_cwd() {
        use crate::tools::{Tool, ToolCtx, fs::{Read, Write}};

        let base = crate::test_dir::TestDir::new("verbatim-file-tools");
        let cwd = base.join("work");
        std::fs::create_dir_all(cwd.join("notes")).unwrap();
        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data: base.join("data") });
        let cwd = cwd.canonicalize().unwrap();
        let session = Session::new(uuid::Uuid::new_v4().to_string(), cwd.clone(), host, peer, "pb-mock".into(), Mode::Default);
        let ctx = ToolCtx { session, call_id: "c".into(), cancel: Default::default() };

        let file = format!(r"{}\notes/file.txt", cwd.display());
        let result = Write.run(json!({"file_path": file, "content": "sample text"}), &ctx).await;
        assert!(!result.is_error, "{:?}", result.content);
        assert_eq!(std::fs::read_to_string(cwd.join("notes").join("file.txt")).unwrap(), "sample text");

        let slash_prefix = file.replace('\\', "/");
        assert!(slash_prefix.starts_with("//?/"));
        for file in [file.as_str(), slash_prefix.as_str(), "notes/file.txt"] {
            let args = json!({"file_path": file});
            assert!(!Read.needs_permission(&args, &ctx.session));
            let result = Read.run(args, &ctx).await;
            assert!(!result.is_error, "{:?}", result.content);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn file_tools_refuse_unjudged_windows_write_paths() {
        use crate::tools::{Tool, ToolCtx, fs::Write};

        let base = crate::test_dir::TestDir::new("windows-write-names");
        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data: base.join("data") });
        let session = Session::new(uuid::Uuid::new_v4().to_string(), base.to_path_buf(), host, peer, "pb-mock".into(), Mode::Default);
        let ctx = ToolCtx { session, call_id: "c".into(), cancel: Default::default() };

        for file in ["missing./file.txt", "file.txt:summary"] {
            assert!(crate::tools::protected_path(&base.join("data"), &base.join(file)));
            let result = Write.run(json!({"file_path": file, "content": "sample text"}), &ctx).await;
            assert!(result.is_error, "{file}");
            assert!(!base.join("missing").exists());
            assert!(!base.join("file.txt").exists());
        }

        let cwd = base.canonicalize().unwrap();
        for dot in [".", ".."] {
            let file = format!(r"{}\new-folder/{dot}/file.txt", cwd.display());
            let result = Write.run(json!({"file_path": file, "content": "sample text"}), &ctx).await;
            assert!(result.is_error);
            assert!(!base.join("new-folder").exists());
        }
    }

    #[test]
    fn restore_answers_calls_a_crash_left_open() {
        let call = |id: &str| Part::ToolCall(patchbay_llm::ToolCall { id: id.into(), name: "Read".into(), arguments: json!({}), signature: None });
        let results = |m: &Message| -> Vec<(String, bool)> {
            m.parts.iter().filter_map(|p| if let Part::ToolResult(r) = p { Some((r.call_id.clone(), r.is_error)) } else { None }).collect()
        };
        // Cut off, then the user typed on: the results go before their text.
        let entries = vec![
            Entry::Msg { m: Message::user("go") },
            Entry::Msg { m: Message::with_parts(Role::Assistant, vec![call("a"), call("b")]) },
            Entry::Msg { m: Message::user("continue") },
        ];
        let r = restore(&entries);
        assert_eq!(r.messages.len(), 3);
        assert_eq!(results(&r.messages[2]), vec![("a".into(), true), ("b".into(), true)]);
        assert!(matches!(r.messages[2].parts[2], Part::Text(ref t) if t == "continue"));
        // Cut off at the very end: a message of results follows.
        let r = restore(&entries[..2]);
        assert_eq!(r.messages.len(), 3);
        assert_eq!(results(&r.messages[2]).len(), 2);
        // A finished turn is left alone.
        let done = Message::with_parts(Role::User, vec![Part::ToolResult(patchbay_llm::ToolResult {
            call_id: "a".into(),
            name: "Read".into(),
            content: vec![Part::Text("ok".into())],
            is_error: false,
        })]);
        let entries = vec![Entry::Msg { m: Message::with_parts(Role::Assistant, vec![call("a")]) }, Entry::Msg { m: done.clone() }];
        assert_eq!(restore(&entries).messages[1], done);
    }

    #[test]
    fn compaction_replaces_history_on_restore() {
        let entries = vec![
            Entry::Meta { cwd: "/p".into(), model: "m".into(), mode: "plan".into(), minify: Some(true), effort: Some(Effort::High) },
            Entry::Msg { m: Message::user("one") },
            Entry::Msg { m: Message::assistant("two") },
            Entry::Compacted { summary: Message::user("summary"), kept: Vec::new() },
            Entry::Msg { m: Message::user("three") },
        ];
        let r = restore(&entries);
        assert_eq!(r.messages.len(), 2);
        assert_eq!(r.messages[0].text(), "summary");
        assert_eq!(r.mode, Some(Mode::Plan));
        assert_eq!(r.minify, Some(true));
        assert_eq!(r.effort, Some(Effort::High));
    }

    /// Reminder-only messages stored in the log (step budget, cut-off reply) are not rewind points.
    #[test]
    fn a_stored_harness_note_is_not_a_prompt_after_a_reload() {
        let note = Message::user(crate::prompt::reminder("step_budget_low"));
        let live = vec![Message::user("one"), Message::assistant("a"), note.clone(), Message::assistant("b"), Message::user("two")];
        let entries: Vec<Entry> = live.iter().map(|m| Entry::Msg { m: m.clone() }).collect();
        let restored = restore(&entries);
        let idx: Vec<usize> = prompts_of(&restored.messages).iter().map(|p| p.msg_index).collect();
        assert_eq!(idx, vec![0, 4], "the live session's rewind points");
        assert!(!is_user_prompt(&note));
    }

    /// The reads `may_read` lets through without approval: the working directory, the
    /// session's own transcript, and its subagents' files. Everything else — including
    /// a symlink in the working directory combined with `..`, which walks out of it —
    /// still needs permission.
    #[tokio::test]
    async fn may_read_keeps_the_session_readable_and_the_symlink_escape_out() {
        let base = crate::test_dir::TestDir::new("mayread");
        let cwd = base.join("work");
        let data = base.join("data");
        let id = "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69";
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        let transcript = crate::store::sessions_dir(&data).join(format!("{id}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "").unwrap();
        let subagent = crate::store::subagents_dir(&data, id).join("a1b2c3d4.jsonl");
        std::fs::create_dir_all(subagent.parent().unwrap()).unwrap();
        std::fs::write(&subagent, "").unwrap();
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::fs::write(base.join("stolen.txt"), "s").unwrap();

        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data });
        let s = Session::new(id.into(), cwd.clone(), host, peer, "pb-mock".into(), Mode::Default);

        // Inside the working directory, and the session's own history.
        assert!(s.may_read(&cwd.join("src/main.rs")));
        assert!(s.may_read(&cwd.join("src/../src/main.rs")));
        assert!(s.may_read(&transcript));
        assert!(s.may_read(&subagent));
        // Everything else asks first.
        assert!(!s.may_read(&outside.join("secret.txt")));
        #[cfg(unix)]
        {
            // The link sits in the working directory, but `link/..` leaves it: the path
            // reads as `<work>/stolen.txt` and lands on `base/stolen.txt`, which exists.
            std::os::unix::fs::symlink(&outside, cwd.join("link")).unwrap();
            assert!(!s.may_read(&cwd.join("link/../stolen.txt")), "symlink + .. escaped the cwd");
            assert!(!s.may_read(&cwd.join("link/secret.txt")));
        }
    }

    /// Only the stored turns are marked as a replay: a note made while the session loads (a hook's,
    /// an MCP server that is down) is not in the session file, so a window must not skip it.
    #[tokio::test]
    async fn a_replay_is_marked_and_a_note_made_while_loading_is_not() {
        let base = crate::test_dir::TestDir::new("replay-mark");
        // Its own notifications come back to it.
        let (a, b) = tokio::io::duplex(1 << 16);
        let (peer, mut incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data: base.join("data") });
        let s = Session::new("replay-mark".into(), base.to_path_buf(), host, peer, "pb-mock".into(), Mode::Default);
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "t", "_meta": {"timing": {"run_ms": 1}}});
        let entries = [Entry::Msg { m: Message::user("hello") }, Entry::Tool { call }];
        s.replay(&entries);
        s.hook_notes(&["a hook failed".into()]);
        let mut sent = Vec::new();
        while sent.len() < 3 {
            if let Some(crate::rpc::Incoming::Notification { mut params, .. }) = incoming.recv().await {
                sent.push(params["update"].take());
            }
        }
        assert_eq!(sent[0]["_meta"]["sessionLoadReplay"], true, "{sent:?}");
        assert_eq!(sent[1]["_meta"], json!({"timing": {"run_ms": 1}, "sessionLoadReplay": true}), "{sent:?}");
        assert_eq!(sent[2]["sessionUpdate"], "agent_thought_chunk");
        assert!(sent[2]["_meta"].is_null(), "{sent:?}");
        // The page a window reads from the file is the same, without the mark.
        assert!(entries.iter().flat_map(entry_updates).all(|u| u["_meta"]["sessionLoadReplay"].is_null()));
    }

    /// Pb-20261201-06: the file tools refuse Patchbay's own data files, however the path is spelled,
    /// and still write under `data_dir/agent/worktrees`.
    #[tokio::test]
    async fn protected_data_files_are_refused() {
        use crate::tools::{Tool, protected_refusal};
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }
        let base = crate::test_dir::TestDir::new("protect");
        let _cleanup = Cleanup(base.to_path_buf());
        let (cwd, data) = (base.join("work"), base.join("data"));
        let wt = data.join("agent").join("worktrees").join("a-1");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(data.join("mesh")).unwrap();
        std::fs::write(data.join("ipc-token"), "t").unwrap();
        std::fs::write(data.join("mesh/secrets.json"), "{}").unwrap();
        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data: data.clone() });
        let s = Session::new("0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a6b".into(), cwd.clone(), host, peer, "pb-mock".into(), Mode::Default);
        let d = |f: &str| data.join(f).to_string_lossy().into_owned();
        for f in ["db.sqlite", "db.sqlite-wal", "patchbay.sqlite", "ipc-token", "web-token", "patchbayd.sock", "shares.json", "shares.json.tmp", "teams.db", "teams.db-wal", "mesh", "mesh/secrets.json", "mesh/identity.json", "mesh/secrets.json.tmp", "browser-devices.json", "browser-devices.tmp", "agent/sessions/x.jsonl", "agent/subagents/s/a.jsonl"] {
            assert!(protected_refusal(&s, &d(f)).is_some(), "{f}");
        }
        // Under a missing protected name: a directory of that name would pre-empt the file.
        assert!(protected_refusal(&s, &d("mesh/secrets.json/child")).is_some());
        assert!(protected_refusal(&s, &d("ipc-token/x/y")).is_some());
        assert!(protected_refusal(&s, &d("ipc-token/../notes.txt")).is_some(), "dotdot after a missing protected name");
        assert!(protected_refusal(&s, &d("mesh/../notes.txt")).is_some());
        assert!(protected_refusal(&s, &d("agent/worktrees/../worktrees/a-1/f.txt")).is_none());
        // `..`, a missing file, and a relative path from the cwd.
        assert!(protected_refusal(&s, &format!("{}/agent/../web-token", data.display())).is_some());
        assert!(protected_refusal(&s, "../data/db.sqlite").is_some());
        assert!(protected_refusal(&s, &format!("{}/agent/../mesh/secrets.json", data.display())).is_some());
        assert!(protected_refusal(&s, &format!("{}/DATA/IPC-Token", base.display())).is_some(), "case-flipped dir");
        assert!(protected_refusal(&s, &d("mesh/other.json")).is_some());
        // Writable: the worktrees, and other data-dir files.
        assert!(protected_refusal(&s, &wt.join("db.sqlite").to_string_lossy()).is_none());
        assert!(protected_refusal(&s, &d("notes.txt")).is_none());
        #[cfg(unix)]
        {
            // A link, even dangling, to a protected file.
            std::os::unix::fs::symlink(data.join("ipc-token"), cwd.join("l1")).unwrap();
            std::os::unix::fs::symlink(data.join("web-token"), wt.join("l2")).unwrap();
            assert!(protected_refusal(&s, "l1").is_some());
            // A hard link to an existing protected file, placed in the worktrees.
            std::fs::hard_link(data.join("ipc-token"), wt.join("hl")).unwrap();
            assert!(protected_refusal(&s, &wt.join("hl").to_string_lossy()).is_some());
            // A protected entry that is itself a link into the worktrees: both ends are protected.
            std::fs::write(wt.join("real-teams"), "x").unwrap();
            std::os::unix::fs::symlink(wt.join("real-teams"), data.join("teams.db")).unwrap();
            assert!(protected_refusal(&s, &d("teams.db")).is_some());
            assert!(protected_refusal(&s, &wt.join("real-teams").to_string_lossy()).is_some());
            // A link to mesh/secrets.json from the worktrees.
            std::os::unix::fs::symlink(data.join("mesh/secrets.json"), wt.join("ms")).unwrap();
            assert!(protected_refusal(&s, &wt.join("ms").to_string_lossy()).is_some());
            // mesh/ linked elsewhere, secrets.json not created yet: still refused.
            let elsewhere = base.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::fs::remove_dir_all(data.join("mesh")).unwrap();
            std::os::unix::fs::symlink(&elsewhere, data.join("mesh")).unwrap();
            assert!(protected_refusal(&s, &d("mesh/secrets.json")).is_some());
            assert!(protected_refusal(&s, &d("mesh/secrets.json.tmp")).is_some());
            assert!(protected_refusal(&s, &elsewhere.join("secrets.json/child").to_string_lossy()).is_some());
            assert!(protected_refusal(&s, &elsewhere.join("secrets.json").to_string_lossy()).is_some());
            assert!(protected_refusal(&s, &d("mesh/other.json")).is_some());
            // A protected entry that is a link loop does not block unrelated files.
            std::os::unix::fs::symlink(data.join("shares.json"), data.join("shares.json")).ok();
            assert!(protected_refusal(&s, &wt.join("f2.txt").to_string_lossy()).is_none());
            // A dangling chain longer than the hop limit fails closed.
            let mut prev = data.join("web-token");
            for i in 0..20 {
                let l = cwd.join(format!("chain{i}"));
                std::os::unix::fs::symlink(&prev, &l).unwrap();
                prev = l;
            }
            assert!(protected_refusal(&s, &prev.to_string_lossy()).is_some());
            assert!(protected_refusal(&s, &wt.join("l2").to_string_lossy()).is_some());
        }
        // The tools: refused for Write/Edit, allowed in the worktree.
        let ctx = |s: &Arc<Session>| crate::tools::ToolCtx { session: s.clone(), call_id: "c".into(), cancel: Default::default() };
        let s = Arc::new(s);
        let bad = crate::tools::fs::Write.run(serde_json::json!({"file_path": d("shares.json"), "content": "x"}), &ctx(&s)).await;
        assert!(bad.is_error);
        let bad = crate::tools::fs::Edit.run(serde_json::json!({"file_path": d("ipc-token"), "old_string": "t", "new_string": "u"}), &ctx(&s)).await;
        assert!(bad.is_error);
        assert_eq!(std::fs::read_to_string(data.join("ipc-token")).unwrap(), "t");
        let ok = crate::tools::fs::Write.run(serde_json::json!({"file_path": wt.join("f.txt").to_string_lossy(), "content": "x"}), &ctx(&s)).await;
        assert!(!ok.is_error);
        assert!(wt.join("f.txt").exists());
    }

    /// The app's live databases are never opened by Read, by Write's preview or by a Grep that starts
    /// above the data folder; transcripts and a project's own file of the same name are.
    #[tokio::test]
    async fn live_databases_are_not_read_by_the_tools() {
        use crate::tools::{Tool, ToolCtx, fs::{Read, Write}, search::Grep};
        let base = crate::test_dir::TestDir::new("live-db");
        let (cwd, data) = (base.join("work"), base.join("data"));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(data.join("agent/sessions")).unwrap();
        let databases = ["patchbay.sqlite", "patchbay.sqlite-wal", "patchbay.sqlite-shm", "db.sqlite", "teams.db", "teams.db-shm"];
        for f in databases.iter().chain(&["patchbay.sqlite.pdf", "agent/sessions/s.jsonl"]) {
            std::fs::write(data.join(f), "NEEDLE").unwrap();
        }
        let png = b"\x89PNG\r\n\x1a\nrest";
        std::fs::write(data.join("patchbay.sqlite.png"), png).unwrap();
        std::fs::write(cwd.join("patchbay.sqlite"), "NEEDLE").unwrap();
        std::fs::write(cwd.join("doc.pdf"), "NEEDLE").unwrap();
        #[allow(unused_mut)]
        let mut refused: Vec<PathBuf> = databases.iter().chain(&["patchbay.sqlite.pdf", "patchbay.sqlite.png"]).map(|f| data.join(f)).collect();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(data.join("patchbay.sqlite-shm"), cwd.join("soft.txt")).unwrap();
            std::fs::hard_link(data.join("patchbay.sqlite-shm"), cwd.join("hard.txt")).unwrap();
            std::fs::hard_link(data.join("patchbay.sqlite-wal"), cwd.join("hard.pdf")).unwrap();
            refused.extend(["soft.txt", "hard.txt", "hard.pdf"].map(|f| cwd.join(f)));
        }
        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data: data.clone() });
        let s = Session::new("0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a6c".into(), cwd.clone(), host, peer, "pb-mock".into(), Mode::Default);
        let ctx = ToolCtx { session: s.clone(), call_id: "c".into(), cancel: Default::default() };

        for p in &refused {
            let out = Read.run(serde_json::json!({"file_path": p}), &ctx).await;
            assert!(out.is_error && out.text_of().contains("is a database Patchbay has open"), "{}: {}", p.display(), out.text_of());
            let shown = Write.preview(&serde_json::json!({"file_path": p, "content": "new"}), &s).await;
            assert!(shown.is_empty(), "{}: {shown:?}", p.display());
        }
        for p in [data.join("agent/sessions/s.jsonl"), cwd.join("patchbay.sqlite"), cwd.join("doc.pdf")] {
            let out = Read.run(serde_json::json!({"file_path": p}), &ctx).await;
            assert!(!out.is_error && out.text_of().contains("NEEDLE"), "{}: {}", p.display(), out.text_of());
        }

        let out = Grep.run(serde_json::json!({"pattern": "NEEDLE", "path": base.to_path_buf()}), &ctx).await.text_of();
        let mut found: Vec<PathBuf> = out.lines().map(|l| cwd.join(l)).collect();
        found.sort();
        assert_eq!(found, [data.join("agent/sessions/s.jsonl"), cwd.join("doc.pdf"), cwd.join("patchbay.sqlite")], "{out}");
        let out = Grep.run(serde_json::json!({"pattern": "NEEDLE", "path": data.join("patchbay.sqlite-shm")}), &ctx).await.text_of();
        assert_eq!(out, "No matches found", "a database named as the root");
    }

    /// A database in the data folder may be a link: the files SQLite keeps beside the real one are refused by
    /// the editing tools too, as are links to a database. An ordinary linked file can still be edited.
    #[cfg(unix)]
    #[tokio::test]
    async fn live_databases_are_not_edited_by_the_tools() {
        use crate::tools::{Tool, ToolCtx, fs::{Edit, Read, Write}, notebook::NotebookEdit};
        use std::os::unix::fs::symlink;
        let base = crate::test_dir::TestDir::new("live-edit");
        let (cwd, data) = (base.join("work"), base.join("data"));
        for d in [&cwd, &data] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in ["data/patchbay.sqlite", "real.db", "real.db-wal", "real.db-shm", "ordinary.txt"] {
            std::fs::write(base.join(f), "old").unwrap();
        }
        symlink(base.join("real.db"), data.join("teams.db")).unwrap();
        let mut refused = vec![base.join("real.db"), base.join("real.db-wal"), base.join("real.db-shm")];
        for (i, target) in ["data/patchbay.sqlite", "real.db", "real.db-wal"].iter().enumerate() {
            let (soft, hard) = (cwd.join(format!("soft{i}.ipynb")), cwd.join(format!("hard{i}.ipynb")));
            symlink(base.join(target), &soft).unwrap();
            std::fs::hard_link(base.join(target), &hard).unwrap();
            refused.extend([soft, hard]);
        }
        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data: data.clone() });
        let s = Session::new("0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a6d".into(), cwd.clone(), host, peer, "pb-mock".into(), Mode::Default);
        let ctx = ToolCtx { session: s.clone(), call_id: "c".into(), cancel: Default::default() };
        for p in &refused {
            for out in [
                Write.run(json!({"file_path": p, "content": "new"}), &ctx).await,
                Edit.run(json!({"file_path": p, "old_string": "old", "new_string": "new"}), &ctx).await,
                NotebookEdit.run(json!({"notebook_path": p, "cell_id": "0", "new_source": "new"}), &ctx).await,
            ] {
                assert!(out.is_error && out.text_of().contains("one of Patchbay's own data files"), "{}: {}", p.display(), out.text_of());
            }
        }
        let link = cwd.join("link.txt");
        symlink(base.join("ordinary.txt"), &link).unwrap();
        assert!(!Read.run(json!({"file_path": link}), &ctx).await.is_error);
        let out = Edit.run(json!({"file_path": link, "old_string": "old", "new_string": "new"}), &ctx).await;
        assert!(!out.is_error, "{}", out.text_of());
        assert_eq!(std::fs::read_to_string(base.join("ordinary.txt")).unwrap(), "new");
    }

    /// The host a test session runs against: no model is called, only `data_dir`.
    struct TestHost {
        data: PathBuf,
    }

    #[async_trait::async_trait]
    impl Host for TestHost {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            Vec::new()
        }

        async fn model_client(&self, _: &str) -> Result<ModelClient, String> {
            Err("no model in tests".into())
        }

        fn data_dir(&self) -> PathBuf {
            self.data.clone()
        }

        fn read_pdf(&self, path: &Path, _: Option<&str>) -> Result<String, String> {
            std::fs::read_to_string(path).map_err(|e| e.to_string())
        }
    }

    /// The escape directions of `may_read`, on their own (the test above stops at its first
    /// in-root assert on Windows, so these never ran there): what lies outside the working
    /// directory asks first, however the path is spelled.
    #[tokio::test]
    async fn may_read_refuses_what_lies_outside_the_working_directory() {
        let base = crate::test_dir::TestDir::new("mayread-out");
        let cwd = base.join("work");
        let data = base.join("data");
        let id = "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a6a";
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::fs::write(base.join("stolen.txt"), "s").unwrap();
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}").unwrap();

        let (a, b) = tokio::io::duplex(64);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(TestHost { data });
        let s = Session::new(id.into(), cwd.clone(), host, peer, "pb-mock".into(), Mode::Default);

        assert!(!s.may_read(&outside.join("secret.txt")));
        assert!(!s.may_read(&base.join("stolen.txt")));
        assert!(!s.may_read(&cwd.join("../stolen.txt")));
        assert!(!s.may_read(&cwd.join("src/../../stolen.txt")));
        // The control, so the refusals are not just "everything is refused": an existing file in the cwd.
        assert!(s.may_read(&cwd.join("src/main.rs")));
        #[cfg(windows)]
        {
            let r = cwd.display();
            assert!(!s.may_read(std::path::Path::new(&format!("{r}\\src/..\\../stolen.txt"))), "mixed separators");
            // A junction in the cwd that points outside it.
            // Audited for pb-20261111-10 (cmd /C quote escaping): mklink's arguments are paths,
            // which cannot contain `"`, and the /C tail starts with `mklink`, never a quote — so
            // std's own quoting of the paths is exactly what cmd needs; nothing is mangled here.
            let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(cwd.join("link")).arg(&outside).output().unwrap();
            assert!(out.status.success(), "mklink /J failed");
            assert!(!s.may_read(&cwd.join("link/secret.txt")), "a file behind a junction");
            assert!(!s.may_read(&cwd.join("link/newfile.txt")), "a new file behind a junction");
        }
    }

}
