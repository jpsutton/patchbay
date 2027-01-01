//! ACP client side: drives one coding agent child (Grok Build, Claude Code, OpenCode, …) per
//! Code session. `agents.rs` decides how to launch each one; everything here is plain ACP plus
//! the optional extensions listed in [`Extensions`].
//!
//! The ACP crate is `?Send`, so each agent lives on its own OS thread with a current-thread
//! runtime + `LocalSet`. Tauri talks to it through an mpsc command channel; agent output goes to
//! the UI as `code://event` events.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use agent_client_protocol::{self as acp, Agent as _};
use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::agents::{ApprovalSetup, Extensions, Launch};
use super::questions::{self, QuestionForm, QuestionReply};

pub const EVENT: &str = "code://event";

// Keep the manager's synchronous stop wait longer than every bounded close phase below. A ready
// session may use the full 15s close budget; startup shutdown skips the graceful-close phase.
const AGENT_GRACEFUL_CLOSE_MS: u64 = 3_000;
const AGENT_GROUP_SIGNAL_GRACE_MS: u64 = 250;
const AGENT_GROUP_EXIT_MS: u64 = 5_000;
const AGENT_CHILD_REAP_MS: u64 = 5_000;
const AGENT_SIGNAL_PROBES_MS: u64 = 1_500;
/// How long an aborted native agent task may take to drop its sessions, out of the same budget.
const AGENT_ABORT_WAIT_MS: u64 = 1_000;
const STARTUP_COMMAND_QUEUE_LIMIT: usize = 64;
pub(crate) const AGENT_SHUTDOWN_ALL_MS: u64 = AGENT_MANAGER_STOP_MS;
const AGENT_CLOSE_BUDGET_MS: u64 = AGENT_GRACEFUL_CLOSE_MS
    + AGENT_GROUP_SIGNAL_GRACE_MS
    + AGENT_GROUP_EXIT_MS
    + AGENT_CHILD_REAP_MS
    + AGENT_SIGNAL_PROBES_MS
    + 250;
pub(crate) const AGENT_MANAGER_STOP_MS: u64 = AGENT_CLOSE_BUDGET_MS + 2_000;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CodeEvent {
    Status {
        state: String,
        message: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    SessionReady {
        acp_session_id: String,
        models: Value,
        modes: Value,
        loaded: bool,
        /// `agentCapabilities` from `initialize`, so the UI can gate features per agent.
        capabilities: Value,
        agent_info: Value,
        /// Session config options other than model and mode (e.g. reasoning effort).
        config_options: Value,
        extensions: Extensions,
        /// What this agent does without asking, whatever the session's approval mode.
        approval_gaps: &'static [&'static str],
    },
    /// What the agent does without asking changed with the session's approval mode (Codex).
    ApprovalGaps {
        gaps: &'static [&'static str],
    },
    /// The agent's session config changed (`config_option_update`, or after setting one).
    #[serde(rename_all = "camelCase")]
    Config {
        models: Value,
        modes: Value,
        config_options: Value,
    },
    Update {
        update: Value,
    },
    #[serde(rename_all = "camelCase")]
    Permission {
        request_id: String,
        request: Value,
    },
    #[serde(rename_all = "camelCase")]
    PermissionResolved {
        request_id: String,
    },
    /// A form the agent is waiting on. It stays until the user submits it.
    #[serde(rename_all = "camelCase")]
    Question {
        request_id: String,
        form: Value,
    },
    #[serde(rename_all = "camelCase")]
    QuestionResolved {
        request_id: String,
    },
    /// A saved rule answered a permission request.
    #[serde(rename_all = "camelCase")]
    AutoApproved {
        tool_call_id: String,
        description: String,
    },
    /// Patchbay's own: an unattended run (a scheduled task) asked for a person. Nothing was shown or
    /// kept pending and the request was answered cancelled; the scheduler records the tool and its
    /// arguments, stops the run and tells the user.
    Blocked {
        tool: String,
        args: Value,
    },
    /// Something worth showing in the transcript that isn't an error.
    Notice {
        message: String,
    },
    /// Patchbay's own: the turn has had nothing from the agent for the stall limit
    /// (`code::stall`). Shown like a notice and marks the session stalled until the agent sends
    /// anything else. Nothing is cancelled.
    #[serde(rename_all = "camelCase")]
    Stalled {
        message: String,
        quiet_secs: u64,
    },
    /// Display-only usage limit. The reset, when known, is Unix ms.
    Limited {
        limited: bool,
        until: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<crate::mesh::remote::LimitReason>,
    },
    /// Patchbay's own, for the delivery log (pb-20261111-46): a turn ended in an error. Structured
    /// codes only (never the agent's error text, which can carry account details). Never reaches a
    /// window: `on_code_event` logs it and stops.
    #[serde(skip)]
    TurnFailed {
        prompt_id: String,
        origin: String,
        kind: String,
        resets_at: Option<u64>,
        reset_from_clock: bool,
        facts: FailureFacts,
    },
    #[serde(rename_all = "camelCase")]
    PromptDone {
        stop_reason: Value,
        /// The sanitized refusal details the agent attached (`_meta.stopDetails`), if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_details: Option<Value>,
    },
    Error {
        message: String,
    },
    /// Grok Build's status-line payload (`session_status`); folded into `Usage` by the manager.
    SessionStatus {
        status: Value,
    },
    /// ACP `usage_update`: context fill and cumulative cost; folded into `Usage` by the manager.
    ContextUsage {
        update: Value,
    },
    /// ACP `PromptResponse.usage` for one turn; folded into `Usage` by the manager.
    TurnUsage {
        usage: Value,
    },
    /// The Claude plan's usage windows, from a `usage_update`; the app's usage guard reads it.
    PlanLimits {
        limits: super::plan_limits::PlanLimits,
    },
    /// The agent no longer knows this session (it lost its own backend). The app restarts the agent,
    /// which reloads the session, and sends `message` again. Never reaches a window.
    /// The app is (re)starting the agent itself (sent before every start): windows set the
    /// transcript aside, as the Restart button does, so the reloaded session's replay replaces it
    /// instead of adding to it.
    Restarting {},
    #[serde(skip)]
    SessionLost {
        message: UserMessage,
        error: String,
    },
    /// Cumulative token usage and context fill for the session.
    Usage {
        usage: crate::usage::UsageView,
    },
    /// A prompt was sent to the agent (from `origin`, a mesh node), so every viewer shows it. One
    /// sent mid-turn is steered into the running turn or queued behind it; a queued one comes
    /// again as `Sent` when its turn starts.
    #[serde(rename_all = "camelCase")]
    UserPrompt {
        prompt_id: String,
        text: String,
        origin: String,
        attachments: Value,
        delivery: Delivery,
    },
    /// Queued prompts that won't be sent: the user removed one, or the turn was stopped or
    /// failed. `restore` asks the window that sent them to put them back in its composer.
    #[serde(rename_all = "camelCase")]
    Unqueued {
        prompt_ids: Vec<String>,
        restore: bool,
    },
    /// The queue died with its loop (pb-20261111-74): the peer entries still waiting, so
    /// `on_code_event` can tell each sender its message was dropped, never delivered. Never
    /// reaches a window — the window hears `Unqueued` from the loop itself — so it stays off
    /// the wire (`serde(skip)`, like `TurnFailed`).
    #[serde(skip)]
    QueueDropped {
        entries: Vec<QueuedAgentMessage>,
        reason: String,
    },
    /// The session was renamed automatically (see `code::titles`).
    Title {
        title: String,
    },
    /// The agent wants the user to sign in (ACP `auth_required`): before it starts a session, or
    /// mid-session when a prompt is refused. It waits for `AgentCmd::Authenticate` with one of
    /// `methods`, or a restart after a terminal sign-in.
    AuthRequired {
        message: String,
        methods: Vec<AuthChoice>,
    },
    /// A sign-in asked for mid-session worked; the session goes on, and the user resends.
    AuthResolved,
    /// Cursor doesn't trust `folder` (the session's resolved working folder) and didn't start. A
    /// person may trust it with `code_trust_folder`; the `error` that follows says the rest.
    TrustRequired {
        folder: String,
    },
    /// Something the agent sent that Patchbay can't show (an update type or content it doesn't
    /// know): a dim line in the transcript, with the raw payload.
    Unrecognized {
        message: String,
        raw: Value,
    },
}

/// A sign-in method the agent advertised in `initialize`, as the UI offers it.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuthChoice {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// The method takes an API key from the user (`_meta["api-key"]` on the method).
    pub api_key: bool,
    /// The user signs in in a terminal running the agent's login command
    /// (`AgentCmd::TerminalAuth`), not through ACP `authenticate`.
    pub terminal: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub code_session_id: String,
    pub event: CodeEvent,
}

/// Delivers agent events to the UI (a Tauri `emit` in the app, a collector in tests).
pub type Sink = Arc<dyn Fn(Envelope) + Send + Sync>;

fn emit(sink: &Sink, code_session_id: &str, event: CodeEvent) {
    sink(Envelope {
        code_session_id: code_session_id.to_owned(),
        event,
    });
}

/// A permission prompt waiting for a UI/bridge answer.
pub struct PendingPermission {
    pub session_id: String,
    /// For local worker-restart confirmations, stopping either participant cancels the request.
    pub target_session_id: Option<String>,
    /// Synthetic restart confirmations are answerable only through the local commands (the window, or a
    /// browser paired with this computer), which supply the owning session id. `respond_permission`
    /// refuses them for a mesh answer, under its own lock (`Answerer::Mesh`).
    pub local_human_only: bool,
    /// `optionId` values still offered after enrich (C2). Unknown ids are refused and leave this entry.
    pub offered: Vec<String>,
    pub tx: oneshot::Sender<Option<String>>,
}

/// Permission requests awaiting a UI answer: request id -> pending entry.
pub type PendingPermissions = Arc<Mutex<HashMap<String, PendingPermission>>>;

/// How a prompt reached the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Delivery {
    /// As a new turn (`session/prompt`).
    Sent,
    /// Into the running turn, through the agent's steering extension.
    Steered,
    /// Held by Patchbay until the running turn ends: agents without steering cancel, refuse or
    /// garble a second `session/prompt` mid-turn.
    Queued,
}

/// A peer agent message waiting behind the running turn (`origin` is `agent:…`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedAgentMessage {
    pub message_id: String,
    /// First part of the prompt text, for listing without shipping the whole body.
    pub preview: String,
    pub origin: String,
}

/// Whether a prompt came from another Code session via agent messaging.
pub fn is_agent_message_origin(origin: &str) -> bool {
    origin.starts_with("agent:")
}

fn agent_message_preview(text: &str) -> String {
    const MAX: usize = 240;
    let mut preview: String = text.chars().take(MAX).collect();
    if text.chars().count() > MAX {
        preview.push('…');
    }
    preview
}

/// A user prompt: the ACP blocks for the agent, and what the transcript shows for it.
#[derive(Debug, Clone)]
pub struct UserMessage {
    pub id: String,
    pub blocks: Vec<Value>,
    pub text: String,
    pub origin: String,
    pub attachments: Value,
}

impl UserMessage {
    fn event(&self, delivery: Delivery) -> CodeEvent {
        CodeEvent::UserPrompt {
            prompt_id: self.id.clone(),
            text: self.text.clone(),
            origin: self.origin.clone(),
            attachments: self.attachments.clone(),
            delivery,
        }
    }
}

/// Question cards awaiting a submit: request id -> (code session id, reply).
pub type PendingQuestions = Arc<Mutex<HashMap<String, (String, oneshot::Sender<QuestionReply>)>>>;

pub enum AgentCmd {
    /// A new turn when the agent is idle. Mid-turn, steered into the running turn when the agent
    /// can take that, else queued until the turn ends. `force` cancels the running turn instead
    /// and sends the prompt next, ahead of anything queued.
    Prompt {
        msg: UserMessage,
        force: bool,
        reply: Option<oneshot::Sender<Result<Delivery>>>,
    },
    /// Drop a queued prompt, or retract one steered into the running turn the agent has not
    /// taken yet. The reply reports whether a peer agent message was the one removed, so the
    /// caller can tell the sender it was dropped (pb-20261107-30: never silently).
    Unqueue {
        prompt_id: String,
        reply: Option<oneshot::Sender<bool>>,
    },
    /// Take every queued peer agent message out for delivery of drop notices (pb-20261107-30):
    /// the caller notifies each sender, so a stop/delete/archive/agent-switch never drops one
    /// silently. The queue keeps user prompts.
    DrainQueuedAgent { reply: oneshot::Sender<Vec<QueuedAgentMessage>> },
    /// Send a queued prompt, or one steered into the running turn, now: cancel the running turn
    /// and send it next. Answers whether it did (`Ok`), or why it could not (`Err`), so the
    /// button never does nothing: the UI shows the error as a toast.
    SendNow {
        prompt_id: String,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
    /// Peer agent messages waiting in the queue (`origin` starts with `agent:`).
    ListQueuedAgent {
        reply: oneshot::Sender<Result<Vec<QueuedAgentMessage>>>,
    },
    /// Take one queued peer agent message out of the queue (for an MCP tool result mid-turn).
    AcceptQueuedAgent {
        prompt_id: String,
        reply: oneshot::Sender<Result<String>>,
    },
    Cancel,
    /// Stop one running tool call; the turn goes on. Patchbay's own agent only.
    CancelTool { tool_call_id: String },
    /// Stop one background shell. Patchbay's own agent only.
    KillShell { shell_id: String },
    SetModel { model_id: String, exclusive: bool, reply: oneshot::Sender<Result<()>> },
    /// For an agent whose mode follows the approval mode (Codex), `mode_id` is only what the sender
    /// saw: the loop applies what the saved approval mode implies when it gets here, so of several
    /// changes the last one applied is the latest saved. Answers whether a turn is running that
    /// keeps the looser mode it began with. `left`: the agent went into this mode by itself and is
    /// being put back (`keep_mode`); the loop tells the user how that went.
    SetMode { mode_id: String, left: Option<String>, reply: oneshot::Sender<Result<bool>> },
    SetConfigOption { config_id: String, value: String, reply: oneshot::Sender<Result<()>> },
    /// Drop the `ordinal`-th user prompt (0-based, as shown in the transcript) and everything
    /// after it. `revert_files` also restores files the agent changed since then.
    Rewind {
        ordinal: usize,
        preview: String,
        revert_files: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Copy the session into a new agent session and reply with its id: up to (not including)
    /// the `ordinal`-th user prompt, or whole when `ordinal` is `None`. The session is unchanged.
    Fork {
        ordinal: Option<usize>,
        preview: String,
        reply: oneshot::Sender<Result<String>>,
    },
    /// Sign in with one of the methods from `CodeEvent::AuthRequired`. Before the session
    /// starts, replies once it is up; mid-session, once the agent accepts the sign-in.
    Authenticate {
        method_id: String,
        api_key: Option<String>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// The command a terminal sign-in method runs, for Patchbay's terminal to start.
    TerminalAuth {
        method_id: String,
        reply: oneshot::Sender<Result<crate::terminal::Program>>,
    },
    Shutdown,
}

#[cfg(test)]
impl AgentCmd {
    /// A text prompt nobody waits on.
    pub fn prompt(text: &str) -> Self {
        AgentCmd::Prompt {
            msg: UserMessage {
                id: crate::db::new_id(),
                blocks: vec![json!({ "type": "text", "text": text })],
                text: text.to_owned(),
                origin: String::new(),
                attachments: json!([]),
            },
            force: false,
            reply: None,
        }
    }
}

/// How long the sender of a steered message waits for the agent to acknowledge it.
const STEER_ACK_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 3 } else { 30 });

/// How an agent takes a message mid-turn.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Steer {
    /// ACP's `_session/steering` extension, advertised as `initialize` `_meta.steering`.
    Acp,
    /// Grok Build's `x.ai/interject`.
    Interject,
}

impl Steer {
    /// Only what the agent advertises counts, never a call that seems to work: some agents
    /// answer any `_` method with `null`.
    fn of(init: &Value, interject: bool) -> Option<Self> {
        if init["_meta"]["steering"]["supported"] == true {
            Some(Steer::Acp)
        } else if interject {
            Some(Steer::Interject)
        } else {
            None
        }
    }

    /// The extension method and params that steer `blocks` in, or `None` when they have to wait
    /// for the next turn.
    fn request(self, session_id: &str, blocks: &[Value]) -> Option<(&'static str, Value)> {
        match self {
            // `promptRequired`: if the turn just ended, Claude Code hands the message back instead
            // of starting a turn that no `session/prompt` reports the end of.
            Steer::Acp => Some((
                "session/steering",
                json!({
                    "sessionId": session_id,
                    "prompt": blocks,
                    "_meta": { "steering": { "idleBehavior": "promptRequired" } },
                }),
            )),
            // Grok takes one text and images: files and @-mentions wait for the next turn.
            Steer::Interject => {
                if blocks.iter().any(|b| !matches!(b["type"].as_str(), Some("text" | "image"))) {
                    return None;
                }
                let text = blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n\n");
                let content: Vec<Value> = std::iter::once(json!({ "type": "text", "text": text }))
                    .chain(blocks.iter().filter(|b| b["type"] == "image").cloned())
                    .collect();
                Some(("x.ai/interject", json!({ "sessionId": session_id, "text": text, "content": content })))
            }
        }
    }
}

enum Steered {
    Yes,
    /// The turn had already ended; send it as a new one.
    HandedBack,
    No,
}

fn steer_outcome(resp: &Value) -> Steered {
    // `_session/steering` answers `outcome`; Grok's `x.ai/interject` answers `status`.
    // codex-acp 2.2.2 starts a turn itself when the running one just ended (`startedNewTurn`);
    // 2.12.1 hands the message back (`promptRequired`).
    match resp["outcome"].as_str().or(resp["status"].as_str()) {
        Some("injected" | "startedNewTurn" | "queued") => Steered::Yes,
        Some("promptRequired") => Steered::HandedBack,
        _ => Steered::No,
    }
}

fn answer<T>(reply: Option<oneshot::Sender<Result<T>>>, r: Result<T>) {
    if let Some(reply) = reply {
        let _ = reply.send(r);
    }
}

/// What codex-acp does with a prompt (its `parseCommand` and `classifyPrompt`).
#[derive(Debug, Clone, PartialEq)]
enum CodexPrompt {
    /// Goes to Codex as a turn that carries the session's mode.
    Normal,
    /// The mode doesn't matter: no turn at all, or `/compact`, which asks the model for a summary
    /// and runs no model tools (the user's own compact hooks aside). Patchbay sends `/compact` only
    /// when the user chose it in a dialog.
    Local,
    /// `/goal pause` or `/goal clear`: no turn either, and no goal runs once it went through.
    GoalStop,
    /// Starts a turn that doesn't carry the mode, so it runs under the one the thread has.
    Command(String),
}

impl CodexPrompt {
    fn of(blocks: &[Value]) -> Self {
        // What JavaScript's `trim` and `\s` take as white space.
        let space = |c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
        let Some(text) = blocks.first().filter(|b| b["type"] == "text").and_then(|b| b["text"].as_str()) else {
            return Self::Normal;
        };
        let Some(command) = text.trim_matches(space).strip_prefix('/').map(|c| c.trim_matches(space)) else {
            return Self::Normal;
        };
        let (name, rest) = command.split_once(space).unwrap_or((command, ""));
        let name = name.to_lowercase();
        let rest = rest.trim_matches(space);
        match name.as_str() {
            "plan" | "status" | "rename" | "logout" | "skills" | "mcp" | "compact" => Self::Local,
            "goal" if rest.is_empty() => Self::Local,
            "goal" if ["pause", "clear"].iter().any(|a| rest.eq_ignore_ascii_case(a)) => Self::GoalStop,
            "goal" | "review" | "review-branch" | "review-commit" => Self::Command(name),
            _ => Self::Normal,
        }
    }
}

/// Whether Codex's thread has the mode Patchbay last chose. codex-acp sends the mode with a normal
/// prompt only, so a thread has it once such a prompt ran after the start or the last change. When
/// it has to start Codex again, it opens the thread with the launch settings.
struct ModeSync {
    /// The mode the agent was launched with.
    launch: Option<String>,
    /// The mode the session's approval mode implies now (`codex_mode_now`).
    now: Box<dyn Fn() -> &'static str>,
    /// The mode it is in; `None` while a change is under way, and after one that failed.
    current: RefCell<Option<String>>,
    /// `current` as it was before the last change.
    before: RefCell<Option<String>>,
    /// Whether a goal may be running: one was sent, or the session was resumed, which Codex may do
    /// with its goal too. `/goal pause` and `/goal clear` end that.
    goal: std::cell::Cell<bool>,
    /// How many times the mode was changed since the start.
    changes: std::cell::Cell<u64>,
    /// `changes` as it was when the last normal prompt that ran was sent.
    reached: std::cell::Cell<Option<u64>>,
}

impl ModeSync {
    fn new(launch: Option<String>, current: Option<String>, now: Box<dyn Fn() -> &'static str>, resumed: bool) -> Self {
        Self {
            launch,
            now,
            current: RefCell::new(current),
            before: Default::default(),
            goal: std::cell::Cell::new(resumed),
            changes: Default::default(),
            reached: Default::default(),
        }
    }

    /// A mode change is about to be sent. One that fails may still have changed something.
    fn changing(&self) {
        self.changes.set(self.changes.get() + 1);
        self.before.replace(self.current.take());
    }

    /// The change went through and the agent is in `mode`. Returns what to tell the user about a
    /// goal that may run in another mode.
    fn changed(&self, mode: &str) -> Option<&'static str> {
        self.current.replace(Some(mode.to_owned()));
        // A normal message is no cure: when the adapter has to start Codex again, the goal can come
        // back in the launch mode.
        (self.goal.get() && self.before.borrow().as_deref() != Some(mode)).then_some(
            "If a /goal is still running, it may not follow the new approval mode, so send /goal pause, or stop the session and open it again.",
        )
    }

    /// Whether Codex is in the mode it was launched with and the approval mode still implies that one.
    fn in_force(&self) -> bool {
        let current = self.current.borrow();
        current.is_some() && *current == self.launch && current.as_deref() == Some((self.now)())
    }

    /// Why this prompt can't go to Codex now, or `None` when it can.
    fn refuse(&self, blocks: &[Value]) -> Option<String> {
        let CodexPrompt::Command(name) = CodexPrompt::of(blocks) else { return None };
        if !self.in_force() {
            return Some(format!(
                "/{name} can't run because the session's approval mode changed after Codex started. Stop the session and open it again, send a normal message, then /{name}."
            ));
        }
        if self.reached.get() == Some(self.changes.get()) {
            return None;
        }
        Some(format!(
            "/{name} runs under the session's approval mode, which Codex takes from a normal message. Send one first, then /{name} again."
        ))
    }
}

/// Why an agent's answer to a mode change shows that it is not in the mode `asked` for, or `None`
/// when it doesn't. `options`: the option list it answered with, where one that names no mode counts
/// as not taken; `session/set_mode` has none.
fn mode_not_taken(asked: &str, options: Option<&Value>) -> Option<String> {
    match SessionConfig::from_options(options?).modes["currentModeId"].as_str() {
        Some(m) if m != asked => Some(format!("it is in its \"{m}\" mode")),
        None => Some("it did not say which mode it is in".to_owned()),
        _ => None,
    }
}

/// Whether a prompt's answer shows that its Codex turn started. `codexErrorInfo` comes only with
/// the error of a turn; a prompt cancelled or refused before that has none.
fn codex_turn_started(result: &acp::Result<acp::PromptResponse>) -> bool {
    match result {
        Ok(resp) => !matches!(resp.stop_reason, acp::StopReason::Cancelled),
        Err(e) => e.data.as_ref().is_some_and(|d| !d["codexErrorInfo"].is_null()),
    }
}

/// What a turn needs to run beside the command loop.
#[derive(Clone)]
struct TurnCtx {
    conn: Rc<acp::ClientSideConnection>,
    sink: Sink,
    csid: String,
    session_id: String,
    init_v: Rc<Value>,
    auth_methods: Vec<AuthChoice>,
    auth_lost: Rc<std::cell::Cell<bool>>,
    login_hint: &'static str,
    /// Codex only: its commands wait until the thread has the session's mode.
    mode_sync: Option<Rc<ModeSync>>,
    /// Told when the turn ends, and whether queued prompts may follow (not after a stop or an
    /// error).
    done: mpsc::UnboundedSender<bool>,
}

impl TurnCtx {
    fn refuse(&self, msg: &UserMessage) -> Option<String> {
        self.mode_sync.as_ref().and_then(|m| m.refuse(&msg.blocks))
    }

    /// The agent took a mode change (see `mode_not_taken`) and is in `mode`.
    fn mode_changed(&self, mode: &str) {
        let Some(sync) = &self.mode_sync else { return };
        if let Some(message) = sync.changed(mode) {
            emit(&self.sink, &self.csid, CodeEvent::Notice { message: message.into() });
        }
    }
}

/// How many times a transport drop re-sends `session/prompt` after the first failure.
/// Cursor ACP turns end on the first blip (`enableAgentRetries` is off there); Patchbay retries
/// the same prompt on the live session so the user doesn't have to.
const TRANSPORT_RETRIES: u32 = 2;

fn transport_backoff(attempt: u32) -> std::time::Duration {
    if cfg!(test) {
        std::time::Duration::from_millis(20)
    } else {
        // 1s, then 2s.
        std::time::Duration::from_secs(1u64 << attempt.min(2))
    }
}

/// A structured error code: what an agent puts in `data` to name a failure, never prose.
fn is_code_token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 48 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The code an error field names: a snake_case token (`usage_limit_exceeded`) as is, or the camelCase / PascalCase
/// spelling Codex's own wire uses (`usageLimitExceeded`) turned into it, or a one-key object naming it (a variant with
/// details). Prose, anything with a space, and an all-capitals string are not codes.
fn code_of(v: &Value) -> Option<String> {
    let raw = match v {
        Value::String(s) => s.as_str(),
        Value::Object(m) if m.len() == 1 => m.keys().next()?.as_str(),
        _ => return None,
    };
    if !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || !raw.bytes().any(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + 4);
    for (i, c) in raw.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    is_code_token(&out).then_some(out)
}

/// What the log says about a failed turn besides its kind: numbers, and words from this file. The
/// agent's text can hold an account, a path or a message, so nothing is ever copied from it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FailureFacts {
    /// The JSON-RPC error code, if it is a reserved one.
    pub code: Option<i32>,
    pub http_status: Option<u16>,
    /// Which of the known beginnings the text has (see [`failure_cause`]).
    pub cause: &'static str,
    /// The text's length in characters, at most [`MAX_TEXT_LEN`].
    pub text_len: usize,
    /// Tool calls without a result in the history of a request Patchbay's agent got an HTTP 400 for.
    pub open_calls: Option<u64>,
}

const MAX_TEXT_LEN: usize = 99_999;

impl FailureFacts {
    fn of(e: &acp::Error) -> Self {
        let status = e.message.rsplit_once("(HTTP ").and_then(|(_, t)| t.split(')').next()?.parse().ok());
        let http_status = status.filter(|s| (100..=599).contains(s));
        FailureFacts {
            code: Some(i32::from(e.code)).filter(|c| crate::turn_failure::is_reserved_rpc_code(*c)),
            http_status,
            cause: failure_cause(&e.message, http_status.is_some()),
            text_len: e.message.chars().take(MAX_TEXT_LEN).count(),
            // A count. Anything larger is not from Patchbay's agent and could be an account number.
            open_calls: e.data.as_ref().and_then(|d| d["openCalls"].as_u64()).filter(|n| *n < 10_000),
        }
    }
}

/// A fixed word for how a failure's text begins; the texts are the ones Patchbay's own agent writes.
fn failure_cause(text: &str, http: bool) -> &'static str {
    const STARTS: [(&str, &str); 9] = [
        ("no response for ", "no_response"),
        ("no data for ", "no_data"),
        ("stream error: ", "stream_error"),
        ("the stream ended ", "stream_ended"),
        ("request failed: ", "request_failed"),
        ("the server answered a redirect", "redirect"),
        ("Context overflow occurred and compaction failed", "compaction_failed"),
        ("the turn ended without a result", "turn_crashed"),
        ("the prompt is empty", "empty_prompt"),
    ];
    match STARTS.iter().find(|(start, _)| text.starts_with(start)) {
        Some((_, word)) => word,
        None if http => "http_status",
        None => "other",
    }
}

/// What went wrong with a turn, as a structured code, plus when the agent says it may be retried
/// (epoch seconds or milliseconds as sent, or an RFC 3339 time). Reads `data.errorKind`, `data.codex_error_info` / `data.codexErrorInfo` and
/// `data.error_kind` when they are code tokens (Claude's and Codex's own names, `usage_limit_exceeded`
/// among them); otherwise the JSON-RPC code. NEVER the message: it can carry account details.
fn failure_kind(e: &acp::Error) -> (String, Option<u64>) {
    let data = e.data.as_ref();
    let kind = ["errorKind", "codex_error_info", "codexErrorInfo", "error_kind"]
        .iter()
        .find_map(|k| data.and_then(|d| code_of(&d[*k])))
        .unwrap_or_else(|| format!("rpc_{}", i32::from(e.code)));
    let resets_at = structured_reset(e)
        // Codex says only "try again at 2:37 PM." (local clock, no date or zone): read it as the next
        // such time, and only for a limit (pb-20261111-28). Unparseable stays None: notify, never retry.
        .or_else(|| {
            use chrono::{Local, Offset, Utc};
            if !crate::turn_failure::is_limit_kind(&kind) {
                return None;
            }
            let now = Utc::now();
            let offset = Local::now().offset().fix().local_minus_utc();
            [Some(e.message.as_str()), data.and_then(|d| d["message"].as_str())]
                .into_iter()
                .flatten()
                .find_map(|t| crate::turn_failure::parse_local_reset(t, now.timestamp(), offset))
        });
    (kind, resets_at)
}

/// The reset the agent stated in a field, as opposed to one read from its message.
fn structured_reset(e: &acp::Error) -> Option<u64> {
    ["resetsAt", "resets_at", "reset_at"]
        .iter()
        .find_map(|k| e.data.as_ref().and_then(|d| d[*k].as_u64().or_else(|| rfc3339_secs(&d[*k]))))
}

/// `data` fields that only code reads, each with the shape agents send it in. The last four come with
/// Claude's used-up plan limits (`-32003`), whose message already says what happened.
const CODE_ONLY_DATA: [(&str, fn(&Value) -> bool); 6] = [
    ("errorKind", |_| true),
    ("openCalls", Value::is_u64),
    ("rateLimit", |v| v["status"].as_str().is_some_and(is_code_token)),
    ("poolId", |v| v.as_str().is_some_and(is_code_token)),
    ("meterId", |v| v.as_str().is_some_and(is_code_token)),
    ("resetsAt", |v| v.is_number() || rfc3339_secs(v).is_some()),
];

/// The epoch seconds of an RFC 3339 time, which is how Claude's adapter says when a plan limit resets.
fn rfc3339_secs(v: &Value) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()?.timestamp().try_into().ok()
}

/// The text to show for a failed turn. `data` with only an `errorKind` or `openCalls` (and a limit's fields) is for
/// code, so the message stands alone; any other `data` can hold details and is shown with it.
fn turn_error_text(e: &acp::Error) -> String {
    let only_kind = e.data.as_ref().and_then(Value::as_object).is_some_and(|d| {
        (d.contains_key("errorKind") || d.contains_key("openCalls"))
            && d.iter().all(|(k, v)| CODE_ONLY_DATA.iter().any(|(name, shape)| name == k && shape(v)))
    });
    if only_kind && !e.message.is_empty() { e.message.clone() } else { e.to_string() }
}

/// The delivery log's record that the turn for `msg` failed (see `CodeEvent::TurnFailed`).
fn turn_failed(msg: &UserMessage, kind: &str, resets_at: Option<u64>, reset_from_clock: bool, facts: FailureFacts) -> CodeEvent {
    CodeEvent::TurnFailed {
        prompt_id: msg.id.clone(),
        origin: msg.origin.clone(),
        kind: kind.to_owned(),
        resets_at,
        reset_from_clock,
        facts,
    }
}

/// Start a turn for `msg` with `session/prompt`. Every prompt that starts a turn passes here; an
/// error means nothing was sent.
fn start_turn(ctx: &TurnCtx, msg: UserMessage) -> Result<Delivery> {
    if let Some(why) = ctx.refuse(&msg) {
        return Err(anyhow!(why));
    }
    let kind = CodexPrompt::of(&msg.blocks);
    if let Some(m) = ctx.mode_sync.as_ref().filter(|_| kind == CodexPrompt::Command("goal".into())) {
        m.goal.set(true);
    }
    // The mode this prompt takes along; one changed after this counts as not taken.
    let mode_sent =
        ctx.mode_sync.clone().filter(|_| kind == CodexPrompt::Normal).map(|m| (m.changes.get(), m));
    // Before the prompt goes out, never after: a held message is marked delivered by this event, so that a
    // crash can't deliver it twice (`held.rs`).
    emit(&ctx.sink, &ctx.csid, msg.event(Delivery::Sent));
    let ctx = ctx.clone();
    tokio::task::spawn_local(async move {
        let (sink, csid) = (&ctx.sink, ctx.csid.as_str());
        let mut attempt = 0u32;
        let go_on = loop {
            let req: acp::PromptRequest = match from_json(json!({
                "sessionId": ctx.session_id,
                "prompt": msg.blocks,
            })) {
                Ok(r) => r,
                Err(e) => {
                    emit(sink, csid, CodeEvent::Error { message: format!("{e:#}") });
                    emit(sink, csid, turn_failed(&msg, "bad_request", None, false, Default::default()));
                    emit(sink, csid, CodeEvent::PromptDone { stop_reason: json!("error"), stop_details: None });
                    break false;
                }
            };
            let result = ctx.conn.prompt(req).await;
            if let Some((change, sync)) = mode_sent.as_ref().filter(|_| codex_turn_started(&result)) {
                sync.reached.set(Some(*change));
            }
            if let Some(sync) = ctx.mode_sync.as_ref().filter(|_| kind == CodexPrompt::GoalStop)
                && matches!(&result, Ok(r) if !matches!(r.stop_reason, acp::StopReason::Cancelled))
            {
                sync.goal.set(false);
            }
            if result.is_err()
                || matches!(&result, Ok(r) if matches!(r.stop_reason, acp::StopReason::Cancelled))
            {
                // The ACP crate handles updates in separate tasks. Give a tool call read alongside an
                // error or a cancelled result time to count before the turn ends and can be replayed.
                tokio::task::yield_now().await;
            }
            match result {
                Ok(resp) => {
                    let v = serde_json::to_value(&resp).unwrap_or_default();
                    if v["usage"].is_object() {
                        emit(sink, csid, CodeEvent::TurnUsage { usage: v["usage"].clone() });
                    }
                    let go_on = v["stopReason"] != "cancelled";
                    emit(sink, csid, CodeEvent::PromptDone {
                            stop_reason: v["stopReason"].clone(),
                            stop_details: Some(v["_meta"]["stopDetails"].clone()).filter(Value::is_object),
                        });
                    break go_on;
                }
                // Signed out mid-session (a logout, an expired token): offer a sign-in when there is
                // one Patchbay can run, else say how.
                Err(e) if is_auth_required(&e) => {
                    let message = auth_message(&e, &ctx.init_v, ctx.login_hint, true);
                    if ctx.auth_methods.is_empty() {
                        emit(sink, csid, CodeEvent::Error { message });
                    } else {
                        ctx.auth_lost.set(true);
                        emit(sink, csid, CodeEvent::AuthRequired { message, methods: ctx.auth_methods.clone() });
                    }
                    emit(sink, csid, turn_failed(&msg, "auth_required", None, false, FailureFacts::of(&e)));
                    emit(sink, csid, CodeEvent::PromptDone { stop_reason: json!("error"), stop_details: None });
                    break false;
                }
                Err(e) if is_retriable_transport(&e) && attempt < TRANSPORT_RETRIES => {
                    attempt += 1;
                    emit(
                        sink,
                        csid,
                        CodeEvent::Notice {
                            message: format!(
                                "The agent's connection dropped; retrying ({attempt}/{TRANSPORT_RETRIES})…"
                            ),
                        },
                    );
                    tokio::time::sleep(transport_backoff(attempt - 1)).await;
                    // The mode may have changed since the first try.
                    if let Some(message) = ctx.refuse(&msg) {
                        emit(sink, csid, CodeEvent::Error { message });
                        emit(sink, csid, turn_failed(&msg, "mode_changed", None, false, FailureFacts::of(&e)));
                        emit(sink, csid, CodeEvent::PromptDone { stop_reason: json!("error"), stop_details: None });
                        break false;
                    }
                }
                Err(e) if is_session_lost(&e) => {
                    emit(sink, csid, CodeEvent::SessionLost { message: msg.clone(), error: turn_error_text(&e) });
                    emit(sink, csid, turn_failed(&msg, "session_lost", None, false, FailureFacts::of(&e)));
                    emit(sink, csid, CodeEvent::PromptDone { stop_reason: json!("error"), stop_details: None });
                    break false;
                }
                Err(e) => {
                    let message = if attempt > 0 {
                        format!(
                            "The agent's connection dropped after {} tries. Send your message again.\n{}",
                            attempt + 1,
                            turn_error_text(&e)
                        )
                    } else {
                        go_cancel_message(&e).unwrap_or_else(|| turn_error_text(&e))
                    };
                    emit(sink, csid, CodeEvent::Error { message });
                    let (kind, resets_at) = failure_kind(&e);
                    emit(sink, csid, turn_failed(&msg, &kind, resets_at, resets_at.is_some() && structured_reset(&e).is_none(), FailureFacts::of(&e)));
                    emit(sink, csid, CodeEvent::PromptDone { stop_reason: json!("error"), stop_details: None });
                    break false;
                }
            }
        };
        let _ = ctx.done.send(go_on);
    });
    Ok(Delivery::Sent)
}

/// Where a held prompt waits: forced sends first, in the order they were sent, then steers that
/// a forced send cut off, then everything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Forced,
    Rescued,
    Normal,
}

type Queue = std::collections::VecDeque<(Rank, UserMessage)>;

/// Put `msg` behind every prompt of its rank or better.
fn hold(queue: &mut Queue, rank: Rank, msg: UserMessage) {
    let i = queue.iter().position(|(r, _)| *r > rank).unwrap_or(queue.len());
    queue.insert(i, (rank, msg));
}

fn enqueue(ctx: &TurnCtx, queue: &mut Queue, rank: Rank, msg: UserMessage) -> Delivery {
    emit(&ctx.sink, &ctx.csid, msg.event(Delivery::Queued));
    hold(queue, rank, msg);
    Delivery::Queued
}

/// How long a forced send waits for the cancelled turn to end before saying the agent is slow
/// to stop. Agents usually stop within a few seconds, once a running tool is killed.
const FORCE_PATIENCE: std::time::Duration =
    if cfg!(test) { std::time::Duration::from_millis(300) } else { std::time::Duration::from_secs(30) };

/// Ask the agent to end the running turn; its `session/prompt` then returns `cancelled`.
fn cancel_turn(conn: &Rc<acp::ClientSideConnection>, session_id: &str) {
    if let Ok(n) = from_json::<acp::CancelNotification>(json!({ "sessionId": session_id })) {
        // A turn's `session/prompt` goes out from its own task. Spawning the cancel behind it
        // keeps it from overtaking a prompt that was just sent.
        let conn = conn.clone();
        tokio::task::spawn_local(async move {
            let _ = conn.cancel(n).await;
        });
    }
}

/// Ask the agent to stop one tool call or background shell. It answers by ending that call, so
/// the reply says nothing the UI needs.
fn stop_job(conn: &Rc<acp::ClientSideConnection>, method: &'static str, params: Value) {
    let conn = conn.clone();
    tokio::task::spawn_local(async move {
        let _ = ext(&conn, method, params).await;
    });
}

/// The queue is gone (pb-20261111-74): tell the window every id left it, and hand the peer
/// entries to `on_code_event` with `reason`, which tells their senders. Wired into every way
/// the loop can end with a queue still full — it had no caller before this. Own prompts go
/// back to the composer (`restore: true`); a peer entry leaves hard-dropped
/// (`restore: false`), its sender told beside this by `QueueDropped`. The mirror drops every
/// listed id either way, so nothing ghosts and nothing is silent.
fn drop_queue(ctx: &TurnCtx, queue: &mut Queue, reason: &str) {
    if queue.is_empty() {
        return;
    }
    let entries: Vec<QueuedAgentMessage> = queue
        .iter()
        .filter(|(_, m)| is_agent_message_origin(&m.origin))
        .map(|(_, m)| QueuedAgentMessage {
            message_id: m.id.clone(),
            preview: agent_message_preview(&m.text),
            origin: m.origin.clone(),
        })
        .collect();
    let mut own = Vec::new();
    let mut peers = Vec::new();
    for (_, m) in queue.drain(..) {
        if is_agent_message_origin(&m.origin) {
            peers.push(m.id);
        } else {
            own.push(m.id);
        }
    }
    if !own.is_empty() {
        emit(&ctx.sink, &ctx.csid, CodeEvent::Unqueued { prompt_ids: own, restore: true });
    }
    if !peers.is_empty() {
        emit(&ctx.sink, &ctx.csid, CodeEvent::Unqueued { prompt_ids: peers, restore: false });
    }
    if !entries.is_empty() {
        emit(&ctx.sink, &ctx.csid, CodeEvent::QueueDropped { entries, reason: reason.to_owned() });
    }
}

/// `start_turn` refused a message that was already shown as waiting: say why, and hand it back
/// (or tell the agent that sent it), like a dropped queue.
fn turn_refused(ctx: &TurnCtx, msg: UserMessage, why: &anyhow::Error) {
    let why = format!("{why:#}");
    emit(&ctx.sink, &ctx.csid, CodeEvent::Error { message: why.clone() });
    drop_queue(ctx, &mut Queue::from([(Rank::Normal, msg)]), &why);
}

/// Decides whether a permission request is pre-approved: (merged tool call, options) ->
/// (option id to select, description for the UI).
pub type AutoApprove = Arc<dyn Fn(&Value, &Value) -> Option<(String, String)> + Send + Sync>;

/// The session's approval mode as saved now (read fresh); `None` when it can't be read.
pub type PermissionModeNow = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Whether nobody is there to answer this session right now (a scheduled run is open). Read at the
/// moment a request arrives, never cached.
pub type UnattendedNow = Arc<dyn Fn() -> bool + Send + Sync>;

/// Builds the ACP `mcpServers` list once the agent's capabilities are known; also returns
/// names of servers left out because the agent doesn't support their transport.
pub type McpProvider = Box<dyn FnOnce(&Value) -> (Vec<Value>, Vec<String>) + Send>;

/// Starts an agent that runs inside the app, given the two pipes its ACP connection uses: what
/// the client sends, and where the agent writes.
pub type NativeAgent =
    Arc<dyn Fn(tokio::io::DuplexStream, tokio::io::DuplexStream) -> futures::future::BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// The agent behind the connection: a child process, or a task in this process.
enum AgentProc {
    Child {
        child: tokio::process::Child,
        pgid: Option<u32>,
    },
    Native { done: tokio::sync::watch::Receiver<bool>, task: tokio::task::JoinHandle<anyhow::Result<()>> },
}

impl AgentProc {
    /// Resolves, every time it is polled after the agent ended, with a description of how.
    async fn wait(&mut self) -> std::io::Result<String> {
        match self {
            AgentProc::Child { child, .. } => child.wait().await.map(|s| s.to_string()),
            AgentProc::Native { done, .. } => {
                let _ = done.wait_for(|d| *d).await;
                Ok("the Patchbay agent stopped".to_owned())
            }
        }
    }
}

pub struct SpawnSpec {
    pub sink: Sink,
    pub code_session_id: String,
    /// The agent's id (`AgentKind`), for the wire log and diagnostics.
    pub agent: String,
    pub launch: Launch,
    pub cwd: PathBuf,
    /// A trusted start: the directory the child must find itself in.
    pub pin: Option<super::trust::Pin>,
    /// Patchbay data dir (teams.db); used to enrich worker git permission prompts.
    pub data_dir: PathBuf,
    /// Existing ACP session to `session/load`; `None` creates a new one.
    pub resume: Option<String>,
    pub pending: PendingPermissions,
    pub questions: PendingQuestions,
    /// Called with the ACP session id once known.
    pub on_session: Box<dyn Fn(String) + Send>,
    pub auto_approve: AutoApprove,
    pub permission_mode: PermissionModeNow,
    pub unattended: UnattendedNow,
    pub mcp: McpProvider,
    pub process_group: std::sync::Arc<std::sync::atomic::AtomicU32>,
    pub group_stop_failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub stop_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct UiClient {
    sink: Sink,
    code_session_id: String,
    /// The agent's id (`AgentKind`).
    agent: String,
    /// The project folder, to judge the paths a request names.
    cwd: PathBuf,
    data_dir: PathBuf,
    pending: PendingPermissions,
    questions: PendingQuestions,
    auto_approve: AutoApprove,
    permission_mode: PermissionModeNow,
    unattended: UnattendedNow,
    /// Latest known fields per tool call; permission requests may carry only a partial update.
    tool_calls: RefCell<HashMap<String, Value>>,
    /// The path fields that later messages for a call replaced, per tool call: a request is judged by
    /// them too, but the card shows the latest ones.
    replaced_paths: RefCell<HashMap<String, super::permissions::Earlier>>,
    /// Patchbay's own agent, launched as a team worker: some of its calls always ask.
    native_worker: bool,
    /// Which config options stand for model and mode, shared with the command loop.
    config_ids: Rc<RefCell<ConfigIds>>,
    /// The session's config as it stands, shared with the command loop (see `apply_legacy` there).
    config: Rc<RefCell<SessionConfig>>,
    approvals: ApprovalSetup,
    /// The command loop, to put the agent back in `approvals.select_mode`. Weak, so the loop
    /// still ends when its owner drops the sender.
    cmds: mpsc::WeakUnboundedSender<AgentCmd>,
    /// The ACP session this client shows, once known. Updates for other sessions are an agent's
    /// subagents streaming their own work, and stay out of this transcript.
    acp_session: Rc<RefCell<Option<String>>>,
}

/// Config option ids that carry the model and mode, when the agent uses `configOptions`
/// (`session/set_config_option`) instead of the older `session/set_model` / `set_mode`.
#[derive(Debug, Clone, Default, PartialEq)]
struct ConfigIds {
    model: Option<String>,
    mode: Option<String>,
}

impl ConfigIds {
    /// Take ids from a fresh option list, keeping known ones it leaves out.
    fn update(&mut self, next: ConfigIds) {
        if next.model.is_some() {
            self.model = next.model;
        }
        if next.mode.is_some() {
            self.mode = next.mode;
        }
    }
}

/// A session's models, modes and other config options in the shapes the UI reads. Agents that
/// only send `configOptions` (OpenCode, Kilo) get `models`/`modes` derived from them, so the UI
/// has one model picker and one mode switch whatever the agent.
#[derive(Debug, Clone, PartialEq)]
struct SessionConfig {
    models: Value,
    modes: Value,
    /// Options other than model and mode.
    extra: Value,
    ids: ConfigIds,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self::from_options(&Value::Null)
    }
}

impl SessionConfig {
    /// From a `session/new` or `session/load` response.
    fn from_response(resp: &Value) -> Self {
        let mut cfg = Self::from_options(&resp["configOptions"]);
        if cfg.ids.model.is_none() {
            cfg.models = resp["models"].clone();
        }
        if cfg.ids.mode.is_none() {
            cfg.modes = resp["modes"].clone();
        }
        cfg
    }

    fn from_options(options: &Value) -> Self {
        let mut cfg = SessionConfig {
            models: Value::Null,
            modes: Value::Null,
            extra: json!([]),
            ids: ConfigIds::default(),
        };
        let Some(options) = options.as_array() else {
            return cfg;
        };
        let mut extra = Vec::new();
        for opt in options {
            let category = opt["category"].as_str().or(opt["id"].as_str());
            let id = opt["id"].as_str().map(str::to_owned);
            let is_select = opt["type"] == "select";
            match category {
                Some("model") if is_select && cfg.ids.model.is_none() => {
                    let available: Vec<Value> = select_values(&opt["options"])
                        .into_iter()
                        .map(|(value, name, description)| {
                            json!({ "modelId": value, "name": name, "description": description })
                        })
                        .collect();
                    cfg.models = json!({ "currentModelId": opt["currentValue"], "availableModels": available });
                    cfg.ids.model = id;
                }
                Some("mode") if is_select && cfg.ids.mode.is_none() => {
                    let available: Vec<Value> = select_values(&opt["options"])
                        .into_iter()
                        .map(|(value, name, description)| {
                            json!({ "id": value, "name": name, "description": description })
                        })
                        .collect();
                    cfg.modes = json!({ "currentModeId": opt["currentValue"], "availableModes": available });
                    cfg.ids.mode = id;
                }
                _ => extra.push(opt.clone()),
            }
        }
        cfg.extra = Value::Array(extra);
        cfg
    }

    fn ids(&self) -> ConfigIds {
        self.ids.clone()
    }

    /// Take a fresh config in. Legacy models and modes stay when the options don't cover them,
    /// the same merge as the front end's `config` event.
    fn absorb(&mut self, next: &SessionConfig) {
        if !next.models.is_null() {
            self.models = next.models.clone();
        }
        if !next.modes.is_null() {
            self.modes = next.modes.clone();
        }
        self.extra = next.extra.clone();
        self.ids.update(next.ids());
    }

    fn event(&self) -> CodeEvent {
        CodeEvent::Config {
            models: self.models.clone(),
            modes: self.modes.clone(),
            config_options: self.extra.clone(),
        }
    }
}

/// (value, name, description) of a select option's choices, flattening option groups.
fn select_values(options: &Value) -> Vec<(Value, Value, Value)> {
    let mut out = Vec::new();
    for o in options.as_array().into_iter().flatten() {
        if let Some(group) = o["options"].as_array() {
            out.extend(select_values(&Value::Array(group.clone())));
        } else if !o["value"].is_null() {
            out.push((o["value"].clone(), o["name"].clone(), o["description"].clone()));
        }
    }
    out
}

/// Drop the agent's own approval-policy modes from what the UI offers.
fn hide_modes(modes: &mut Value, hide: &[&str]) {
    if let Some(list) = modes["availableModes"].as_array_mut() {
        let hidden = |id: &str| hide.iter().any(|h| id == *h || (h.ends_with(':') && id.starts_with(h)));
        list.retain(|m| !m["id"].as_str().is_some_and(hidden));
    }
}

impl UiClient {
    /// Merge a tool call's fields into what's known about it, the newer fields winning, and
    /// return the result.
    fn merge_tool_call(&self, tc: &Value) -> Value {
        let Some(id) = tc["toolCallId"].as_str() else { return tc.clone() };
        let mut map = self.tool_calls.borrow_mut();
        let entry = map.entry(id.to_owned()).or_insert_with(|| json!({}));
        let before = super::permissions::path_fields(entry);
        merge_fields(entry, tc);
        let after = super::permissions::path_fields(entry);
        if before != after {
            self.replaced_paths.borrow_mut().entry(id.to_owned()).or_default().replaced(before, &after);
        }
        if let Some(o) = entry.as_object_mut() {
            o.remove("sessionUpdate");
        }
        entry.clone()
    }

    /// `tool_call` with every file its earlier messages named, for the approval decision only.
    fn with_replaced_paths(&self, tool_call: &Value) -> Value {
        let mut judged = tool_call.clone();
        if let Some(earlier) = tool_call["toolCallId"].as_str().and_then(|id| self.replaced_paths.borrow().get(id).map(|e| e.judged_with(tool_call))) {
            judged[super::permissions::EARLIER] = earlier;
        }
        judged
    }

    /// The agent switched itself into one of its own approval policies (Claude does when a plan
    /// is approved with "auto-accept edits"): put it back, so the session's mode still decides.
    fn keep_mode(&self, current: Option<&str>) {
        let (Some(current), Some(fixed)) = (current, self.approvals.select_mode.as_ref()) else { return };
        // Codex: the mode the session's approval mode implies right now, read-only when it can't be read.
        let want = if self.approvals.follows_approval {
            codex_mode_now(&self.approvals, &self.permission_mode, &self.data_dir, &self.code_session_id).to_owned()
        } else if self.approvals.hide_modes.contains(&current) {
            fixed.clone()
        } else {
            return;
        };
        if current == want {
            return;
        }
        let Some(cmds) = self.cmds.upgrade() else { return };
        let (reply, _) = oneshot::channel();
        let _ = cmds.send(AgentCmd::SetMode { mode_id: want, left: Some(current.to_owned()), reply });
    }
}

/// How long an agent may take to go back to the mode it left (`keep_mode`).
const PUT_BACK_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// The same for a mode someone asked for: longer, since the agent may be busy with a turn.
const MODE_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 5 } else { 30 });

/// The Codex mode the session's saved approval mode implies now, for the one place that applies it
/// and the one that checks it: they must agree. A worker released since the launch counts as one no more.
fn codex_mode_now(approvals: &ApprovalSetup, saved: &PermissionModeNow, data_dir: &std::path::Path, session: &str) -> &'static str {
    let worker = approvals.dispatched_worker && crate::teams::is_active_dispatched_worker_in(data_dir, session);
    super::agents::codex_mode_for(saved().as_deref(), worker, approvals.session_cwd.as_deref())
}

/// Fill in the ACP defaults a `tool_call` announcement may leave out. The schema crate skips
/// default values when it serializes, so a call announced as `pending` / `other` arrives with
/// neither field. Only for announcements: in a `tool_call_update` an absent field means unchanged.
fn fill_tool_call_defaults(update: &mut Value) {
    if let Some(o) = update.as_object_mut() {
        for (k, v) in [("status", "pending"), ("kind", "other")] {
            if o.get(k).is_none_or(Value::is_null) {
                o.insert(k.into(), json!(v));
            }
        }
    }
}

/// Text in a shell command's permission request says why the agent asks (Cursor sends "Not in
/// allowlist: gh, sleep"), not what the command printed. Merged in as content, it would sit on
/// the call's card as if it were output (and hide the real output, which the card shows only
/// when there is no text content). Move it to Patchbay's own `askReason` field instead.
fn take_ask_reason(tool_call: &mut Value, kind: Option<&str>) {
    if kind != Some("execute") {
        return;
    }
    let mut reasons = Vec::new();
    let now_empty = {
        let Some(content) = tool_call.get_mut("content").and_then(Value::as_array_mut) else { return };
        content.retain(|c| {
            let text = if c["type"] == "content" && c["content"]["type"] == "text" {
                c["content"]["text"].as_str()
            } else {
                None
            };
            match text {
                Some(t) => {
                    if !t.trim().is_empty() {
                        reasons.push(t.trim().to_owned());
                    }
                    false
                }
                None => true,
            }
        });
        content.is_empty()
    };
    if let Some(o) = tool_call.as_object_mut() {
        if now_empty {
            o.remove("content");
        }
        if !reasons.is_empty() {
            o.insert("askReason".into(), json!(reasons.join("\n")));
        }
    }
}

fn merge_fields(into: &mut Value, from: &Value) {
    if let (Some(dst), Some(src)) = (into.as_object_mut(), from.as_object()) {
        for (k, v) in src {
            if !v.is_null() {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
}

#[cfg(test)]
mod tool_call_tests {
    use super::*;

    #[test]
    fn failed_start_kill_and_non_exiting_acp_child_returns_error_by_deadline() {
        let outer = std::time::Duration::from_millis(150);
        let started = tokio::time::Instant::now();
        let result = block_on(async {
            tokio::time::timeout(
                outer,
                wait_agent_child_exit_with(
                    Err(anyhow::anyhow!("injected start_kill failure")),
                    std::future::pending::<std::io::Result<()>>(),
                    std::time::Duration::from_millis(25),
                ),
            ).await
        });
        let inner = result.expect("ACP child wait must return before the outer deadline");
        assert!(format!("{:#}", inner.unwrap_err()).contains("injected start_kill failure"));
        assert!(started.elapsed() < outer);
    }

    #[test]
    fn native_agent_task_that_never_stops_is_aborted_by_deadline() {
        let outer = std::time::Duration::from_millis(150);
        let started = tokio::time::Instant::now();
        let (result, task) = block_on(async {
            let mut task = tokio::spawn(async { std::future::pending::<Result<()>>().await });
            let result = tokio::time::timeout(
                outer,
                wait_agent_native_task_with(&mut task, std::time::Duration::from_millis(25)),
            ).await;
            (result, task)
        });
        let result = result.expect("native task wait must be bounded");
        assert!(result.unwrap_err().to_string().contains("did not stop before the deadline"));
        // Dropping the handle would leave the task (and its sessions) running detached.
        assert!(task.is_finished(), "the native task must be aborted, not detached");
        assert!(started.elapsed() < outer);
    }

    #[test]
    fn native_agent_task_that_ignores_the_abort_does_not_hold_up_the_stop() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        // The task blocks its thread until `release` is dropped, so the abort cannot take effect.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let result = rt.block_on(async {
            let mut task = tokio::spawn(async move {
                let _ = blocked.recv();
                Ok(())
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                wait_agent_native_task_with(&mut task, std::time::Duration::from_millis(25)),
            ).await
        });
        drop(release);
        let result = result.expect("the wait after the abort must be bounded");
        assert!(result.unwrap_err().to_string().contains("did not stop before the deadline"));
    }

    #[test]
    fn manager_stop_budget_covers_every_bounded_close_phase() {
        let close_phases = AGENT_GRACEFUL_CLOSE_MS
            + AGENT_GROUP_SIGNAL_GRACE_MS
            + AGENT_GROUP_EXIT_MS
            + AGENT_CHILD_REAP_MS
            + AGENT_SIGNAL_PROBES_MS
            + 250;
        assert_eq!(AGENT_CLOSE_BUDGET_MS, close_phases);
        assert_eq!(AGENT_MANAGER_STOP_MS, AGENT_CLOSE_BUDGET_MS + 2_000);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_during_initialize_kills_wrapper_group_without_network() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let dir = crate::test_support::TestDir::new("pb", "acp-starting");
        std::fs::create_dir_all(&dir).unwrap();
        let pgid = Arc::new(AtomicU32::new(0));
        let group_stop_failed = Arc::new(AtomicBool::new(false));
        let (tx, thread) = super::spawn(SpawnSpec {
            pin: None,
            sink: Arc::new(|_| {}),
            code_session_id: "starting-test".into(),
            agent: "slow-start".into(),
            launch: crate::code::agents::Launch {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 600 & wait".into()],
                env: Vec::new(),
                env_remove: Vec::new(),
                ext: Default::default(),
                session_meta: json!({}),
                initial_model: None,
                login_hint: "",
                approvals: Default::default(),
                native: None,
                scrub_git_env: false,
                launched_as_worker: false,
            },
            cwd: dir.to_path_buf(),
            data_dir: dir.to_path_buf(),
            resume: None,
            pending: Arc::default(),
            questions: Arc::default(),
            on_session: Box::new(|_| {}),
            auto_approve: Arc::new(|_, _| None),
            permission_mode: Arc::new(|| None),
            unattended: Arc::new(|| false),
            mcp: Box::new(|_| (Vec::new(), Vec::new())),
            process_group: pgid.clone(),
            group_stop_failed,
            stop_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });

        let started = Instant::now();
        while pgid.load(Ordering::SeqCst) <= 1 {
            assert!(started.elapsed() < Duration::from_secs(2), "ACP wrapper did not publish its process group");
            std::thread::sleep(Duration::from_millis(10));
        }
        let child_group = pgid.load(Ordering::SeqCst);
        tx.send(AgentCmd::Shutdown).unwrap();
        let (joined, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || joined.send(thread.join()).unwrap());
        match result.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => panic!("ACP thread panicked while stopping startup"),
            Err(_) => {
                // Keep the mutation red bounded and leave no test child behind.
                let _ = block_on(terminate_agent_group(child_group));
                result.recv_timeout(std::time::Duration::from_secs(3)).expect("cleaned up stuck ACP thread").unwrap();
                panic!("Shutdown was not serviced during ACP initialize");
            }
        }
        block_on(wait_for_group_exit_with(
            tokio::time::Instant::now() + Duration::from_secs(2),
            || agent_group_has_live_members(child_group),
        )).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "startup stop took too long");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261204-05: an agent CLI that is not a fixture is refused before it is spawned, so a test can
    /// never start a developer's real agent. Pins the gate in `run` (deleting it makes this fail).
    #[cfg(unix)]
    #[test]
    fn a_real_agent_cli_is_refused_before_it_is_spawned() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        let program = "/nonexistent-pb-decoy/codex-acp";
        crate::test_support::expect_refusal(program);
        let dir = crate::test_support::TestDir::new("pb", "acp-refused");
        std::fs::create_dir_all(&dir).unwrap();
        let pgid = Arc::new(AtomicU32::new(0));
        let errors: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = errors.clone();
        let (_tx, thread) = super::spawn(SpawnSpec {
            pin: None,
            sink: Arc::new(move |env| {
                let text = serde_json::to_string(&env).unwrap_or_default();
                if text.contains("may not start") {
                    seen.lock().unwrap().push(text);
                }
            }),
            code_session_id: "refused-test".into(),
            agent: "codex".into(),
            launch: crate::code::agents::Launch {
                program: program.into(),
                args: vec!["--decoy".into()],
                env: Vec::new(),
                env_remove: Vec::new(),
                ext: Default::default(),
                session_meta: json!({}),
                initial_model: None,
                login_hint: "",
                approvals: Default::default(),
                native: None,
                scrub_git_env: false,
                launched_as_worker: false,
            },
            cwd: dir.to_path_buf(),
            data_dir: dir.to_path_buf(),
            resume: None,
            pending: Arc::default(),
            questions: Arc::default(),
            on_session: Box::new(|_| {}),
            auto_approve: Arc::new(|_, _| None),
            permission_mode: Arc::new(|| None),
            unattended: Arc::new(|| false),
            mcp: Box::new(|_| (Vec::new(), Vec::new())),
            process_group: pgid.clone(),
            group_stop_failed: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
        });
        thread.join().unwrap();
        assert_eq!(crate::test_support::expected_refusals(program), 1, "the launch went through the gate");
        assert_eq!(pgid.load(Ordering::SeqCst), 0, "nothing was spawned");
        assert!(!errors.lock().unwrap().is_empty(), "the refusal is reported as the agent's error");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An agent that refuses to open a session with Cursor's Workspace Trust error. Returns the
    /// methods it was asked and every event sent.
    fn trust_refused(agent: &str, cwd: &std::path::Path, args: &[&str], resume: bool, unattended: bool) -> (Vec<String>, Vec<Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let events: Arc<Mutex<Vec<Value>>> = Arc::default();
        let (methods, seen) = (asked.clone(), events.clone());
        let native: super::NativeAgent = Arc::new(move |input, mut output| {
            let methods = methods.clone();
            Box::pin(async move {
                let mut lines = tokio::io::BufReader::new(input).lines();
                while let Some(line) = lines.next_line().await? {
                    let v: Value = serde_json::from_str(&line)?;
                    let method = v["method"].as_str().unwrap_or_default().to_owned();
                    let mut reply = json!({ "jsonrpc": "2.0", "id": v["id"] });
                    if method == "initialize" {
                        reply["result"] = json!({ "protocolVersion": 1, "agentCapabilities": { "loadSession": true }, "authMethods": [] });
                    } else {
                        reply["error"] = json!({ "code": -32600, "message": "Invalid request: Workspace Trust Required: /said/by/the/agent is not trusted." });
                    }
                    methods.lock().unwrap().push(method);
                    output.write_all(format!("{reply}\n").as_bytes()).await?;
                }
                Ok(())
            })
        });
        let (_tx, thread) = super::spawn(SpawnSpec {
            pin: None,
            sink: Arc::new(move |e: Envelope| seen.lock().unwrap().push(serde_json::to_value(&e.event).unwrap())),
            code_session_id: "cs".into(),
            agent: agent.into(),
            launch: crate::code::agents::Launch {
                program: Default::default(),
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                env: Vec::new(),
                env_remove: Vec::new(),
                ext: Default::default(),
                session_meta: json!({}),
                initial_model: None,
                login_hint: "",
                approvals: Default::default(),
                native: Some(native),
                scrub_git_env: false,
                launched_as_worker: false,
            },
            cwd: cwd.to_path_buf(),
            data_dir: cwd.to_path_buf(),
            resume: resume.then(|| "stored".into()),
            pending: Arc::default(),
            questions: Arc::default(),
            on_session: Box::new(|_| {}),
            auto_approve: Arc::new(|_, _| None),
            permission_mode: Arc::new(|| None),
            unattended: Arc::new(move || unattended),
            mcp: Box::new(|_| (Vec::new(), Vec::new())),
            process_group: Arc::default(),
            group_stop_failed: Arc::default(),
            stop_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        thread.join().unwrap();
        let asked = asked.lock().unwrap().clone();
        let events = events.lock().unwrap().clone();
        (asked, events)
    }

    fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
        events.iter().filter(|e| e["type"] == kind).collect()
    }

    #[test]
    fn cursors_trust_refusal_asks_with_the_sessions_real_folder() {
        let dir = crate::test_support::TestDir::new("pb", "acp-trust");
        std::fs::create_dir_all(&dir).unwrap();
        let folder = crate::code::trust::resolve(&dir).unwrap();
        for resume in [false, true] {
            let (asked, events) = trust_refused("cursor", &dir, &[], resume, false);
            let trust = of_type(&events, "trustRequired");
            assert_eq!(trust.len(), 1, "{events:?}");
            assert_eq!(trust[0]["folder"], folder.as_str(), "from Patchbay, not from the agent's text");
            // The plain error too, for a client that doesn't know the card.
            let error = of_type(&events, "error");
            assert!(error[0]["message"].as_str().unwrap().contains(&folder), "{events:?}");
            // A refused load is not replaced by a new session, so the resume id survives.
            assert_eq!(asked, ["initialize", if resume { "session/load" } else { "session/new" }]);
            assert!(of_type(&events, "notice").is_empty(), "{events:?}");
        }
    }

    #[test]
    fn no_trust_question_when_nobody_may_answer_it() {
        let dir = crate::test_support::TestDir::new("pb", "acp-trust-no");
        std::fs::create_dir_all(&dir).unwrap();
        let home = crate::code::agents::home_dir().unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let cases: [(&str, &std::path::Path, &[&str], bool); 4] = [
            ("claude-code", &dir, &[], false),
            ("cursor", &dir, &[], true),
            ("cursor", &dir, &["--trust"], false),
            ("cursor", &home, &[], false),
        ];
        for (agent, cwd, args, unattended) in cases {
            let (_, events) = trust_refused(agent, cwd, args, false, unattended);
            assert!(of_type(&events, "trustRequired").is_empty(), "{agent} {args:?} {unattended}: {events:?}");
            assert_eq!(of_type(&events, "error").len(), 1, "{events:?}");
        }
    }

    /// Resume a session on an in-process agent that refuses `session/load` with `data` (and any new
    /// session). Returns the methods it was asked and every event sent.
    fn resume_refused_with(data: Value) -> (Vec<String>, String) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let dir = crate::test_support::TestDir::new("pb", "acp-load-refused");
        std::fs::create_dir_all(&dir).unwrap();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let events: Arc<Mutex<Vec<String>>> = Arc::default();
        let (methods, seen) = (asked.clone(), events.clone());
        let agent: super::NativeAgent = Arc::new(move |input, mut output| {
            let (methods, data) = (methods.clone(), data.clone());
            Box::pin(async move {
                let mut lines = tokio::io::BufReader::new(input).lines();
                while let Some(line) = lines.next_line().await? {
                    let v: Value = serde_json::from_str(&line)?;
                    let method = v["method"].as_str().unwrap_or_default().to_owned();
                    let mut reply = json!({ "jsonrpc": "2.0", "id": v["id"] });
                    match method.as_str() {
                        "initialize" => {
                            reply["result"] = json!({ "protocolVersion": 1, "agentCapabilities": { "loadSession": true }, "authMethods": [] })
                        }
                        "session/load" => reply["error"] = json!({ "code": -32602, "message": "refused", "data": data }),
                        _ => reply["error"] = json!({ "code": -32603, "message": "no new session" }),
                    }
                    methods.lock().unwrap().push(method);
                    output.write_all(format!("{reply}\n").as_bytes()).await?;
                }
                Ok(())
            })
        });
        let (_tx, thread) = super::spawn(SpawnSpec {
            pin: None,
            sink: Arc::new(move |e: Envelope| seen.lock().unwrap().push(serde_json::to_string(&e).unwrap())),
            code_session_id: "cs".into(),
            agent: "patchbay".into(),
            launch: crate::code::agents::Launch {
                program: Default::default(),
                args: Vec::new(),
                env: Vec::new(),
                env_remove: Vec::new(),
                ext: Default::default(),
                session_meta: json!({}),
                initial_model: None,
                login_hint: "",
                approvals: Default::default(),
                native: Some(agent),
                scrub_git_env: false,
                launched_as_worker: false,
            },
            cwd: dir.to_path_buf(),
            data_dir: dir.to_path_buf(),
            resume: Some("stored".into()),
            pending: Arc::default(),
            questions: Arc::default(),
            on_session: Box::new(|_| {}),
            auto_approve: Arc::new(|_, _| None),
            permission_mode: Arc::new(|| None),
            unattended: Arc::new(|| false),
            mcp: Box::new(|_| (Vec::new(), Vec::new())),
            process_group: Arc::default(),
            group_stop_failed: Arc::default(),
            stop_requested: Arc::default(),
        });
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let methods = asked.lock().unwrap().clone();
        let events = events.lock().unwrap().join("\n");
        (methods, events)
    }

    /// pb-20261223-06: a session refused because its model was removed says so and stops. A new session
    /// would drop the conversation; that fallback stays for every other refusal.
    #[test]
    fn a_removed_model_never_falls_back_to_a_new_session() {
        let (methods, events) = resume_refused_with(json!({ "kind": "model_removed", "model": "pb-gone" }));
        assert_eq!(methods, ["initialize", "session/load"], "{events}");
        assert!(events.contains("The model this session used was removed. Pick another model to continue."), "{events}");
        assert!(events.contains("exited") && !events.contains("Couldn't resume"), "{events}");
        for other in [Value::Null, json!({ "errorKind": "model_removed" }), json!({ "kind": "other" })] {
            let (methods, events) = resume_refused_with(other);
            assert_eq!(methods, ["initialize", "session/load", "session/new"], "{events}");
            assert!(events.contains("Couldn't resume"), "{events}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_agent_group_before_restart_gate_can_run() {
        use std::os::unix::process::CommandExt;
        let dir = crate::test_support::TestDir::new("pb", "acp-group");
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("late-marker");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("sleep 1 & wait; touch {}", marker.display()))
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let pgid = child.id();
        block_on(terminate_agent_group(pgid)).unwrap();
        let _ = child.wait();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(
            !marker.exists(),
            "detached same-group child wrote after stop"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn process_group_guard_and_wait_fail_closed() {
        assert!(!safe_group_target(0, 22));
        assert!(!safe_group_target(1, 22));
        assert!(!safe_group_target(22, 22));
        assert!(safe_group_target(23, 22));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(30);
        let result = block_on(wait_for_group_exit_with(deadline, || async {
            Err(anyhow!("injected ps failure"))
        }));
        assert!(result.unwrap_err().to_string().contains("injected ps failure"));
    }

    #[cfg(unix)]
    #[test]
    fn eperm_signal_uses_live_member_probe() {
        let gone = block_on(resolve_agent_group_signal_error(
            std::io::Error::from_raw_os_error(libc::EPERM),
            || async { Ok(false) },
        ));
        assert!(gone.is_ok(), "zombie-only group should be treated as gone: {gone:?}");

        let live = block_on(resolve_agent_group_signal_error(
            std::io::Error::from_raw_os_error(libc::EPERM),
            || async { Ok(true) },
        ));
        assert!(live.is_err(), "live group must remain a fail-closed error");
    }
    use acp::Client as _;

    /// A client set up for `kind`'s approvals whose session's approval mode is `mode` (`None`: it
    /// can't be read), with the receiver that sees what `keep_mode` sends the agent.
    fn client_for(
        kind: crate::code::agents::AgentKind,
        mode: Arc<Mutex<Option<String>>>,
    ) -> (UiClient, mpsc::UnboundedReceiver<AgentCmd>, mpsc::UnboundedSender<AgentCmd>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = UiClient {
            sink: Arc::new(|_| {}),
            code_session_id: "c".into(),
            agent: "patchbay".into(),
            cwd: std::env::temp_dir(),
            data_dir: std::env::temp_dir().join("acp-test-no-teams"),
            pending: Arc::default(),
            questions: Arc::default(),
            auto_approve: Arc::new(|_, _| None),
            permission_mode: Arc::new(move || mode.lock().unwrap().clone()),
            unattended: Arc::new(|| false),
            tool_calls: RefCell::default(),
            replaced_paths: RefCell::default(),
            native_worker: false,
            config_ids: Rc::default(),
            config: Rc::default(),
            approvals: ApprovalSetup::for_agent(kind),
            cmds: tx.downgrade(),
            acp_session: Rc::default(),
        };
        (client, rx, tx)
    }

    /// A stored Codex session under Approve all.
    fn saved_session() -> (crate::test_support::TestDir, crate::db::Db, String) {
        let dir = crate::test_support::TestDir::new("pb", "acp-saved-mode");
        std::fs::create_dir_all(&*dir).unwrap();
        let db = crate::db::Db::open(&dir.join("app.db")).unwrap();
        let id = db.create_code_session("/p", None, "codex", "always-approve").unwrap().id;
        (dir, db, id)
    }

    /// The mode `keep_mode` asked the agent for, if it asked.
    fn kept(rx: &mut mpsc::UnboundedReceiver<AgentCmd>) -> Option<String> {
        match rx.try_recv() {
            Ok(AgentCmd::SetMode { mode_id, .. }) => Some(mode_id),
            Ok(_) => panic!("keep_mode sent something other than SetMode"),
            Err(_) => None,
        }
    }

    #[test]
    fn codex_goes_back_to_read_only_when_approve_all_is_switched_off() {
        use crate::code::agents::AgentKind::Codex;
        let mode = Arc::new(Mutex::new(Some("always-approve".to_owned())));
        let (c, mut rx, _tx) = client_for(Codex, mode.clone());
        // Approve all: workspace-write is the mode it should be in; nothing to put back.
        c.keep_mode(Some("workspace-write"));
        assert_eq!(kept(&mut rx), None);
        // Switched to Ask (or Auto edits): the same mode is now one to revert, to read-only.
        for approval in ["default", "auto"] {
            *mode.lock().unwrap() = Some(approval.to_owned());
            c.keep_mode(Some("workspace-write"));
            assert_eq!(kept(&mut rx).as_deref(), Some("read-only"), "{approval}");
            c.keep_mode(Some("read-only"));
            assert_eq!(kept(&mut rx), None, "{approval}: already right");
        }
        // And back to Approve all: read-only is the one to revert.
        *mode.lock().unwrap() = Some("always-approve".to_owned());
        c.keep_mode(Some("read-only"));
        assert_eq!(kept(&mut rx).as_deref(), Some("workspace-write"));
    }

    /// The race: while the sandbox is being moved (Approve all -> Ask), the agent reports its mode
    /// (a config update). `keep_mode` reads the SAVED approval mode then, so the new mode must
    /// already be saved or it would put the old sandbox back and leave Codex writing under Ask.
    #[test]
    fn a_mode_report_during_the_switch_to_ask_does_not_flip_the_sandbox_back() {
        use crate::code::agents::AgentKind::Codex;
        let (_dir, db, id) = saved_session();
        let saved = Arc::new(Mutex::new(None));
        let (c, mut rx, _tx) = client_for(Codex, saved.clone());
        let read = || *saved.lock().unwrap() = db.get_code_session(&id).unwrap().map(|s| s.permission_mode);
        db.set_code_session_permission_mode(&id, "default").unwrap();
        read();
        // Inside the window: the adapter has applied read-only and reports it.
        c.keep_mode(Some("read-only"));
        assert_eq!(kept(&mut rx), None, "keep_mode flipped the sandbox back during the switch");
        assert_eq!(saved.lock().unwrap().as_deref(), Some("default"));
    }

    /// A refused switch to Ask puts the previous mode back, and a report after that is judged
    /// against it (the sandbox is still the old one, so nothing is flipped).
    #[test]
    fn a_refused_switch_restores_the_previous_mode() {
        use crate::code::agents::AgentKind::Codex;
        let (_dir, db, id) = saved_session();
        let saved = Arc::new(Mutex::new(None));
        let (c, mut rx, _tx) = client_for(Codex, saved.clone());
        let change = db.set_code_session_permission_mode(&id, "default").unwrap();
        assert!(db.restore_code_session_permission_mode(&id, &change).unwrap().is_some());
        *saved.lock().unwrap() = db.get_code_session(&id).unwrap().map(|s| s.permission_mode);
        assert_eq!(saved.lock().unwrap().as_deref(), Some("always-approve"));
        c.keep_mode(Some("workspace-write"));
        assert_eq!(kept(&mut rx), None, "the old sandbox is the right one again");
    }

    /// codex-acp 2.12.1 groups its modes when the user has Codex permission profiles and offers each
    /// profile as a mode. None may be shown, set or kept: a profile can allow more than the presets.
    #[test]
    fn codex_permission_profiles_are_never_offered_or_kept_as_modes() {
        use crate::code::agents::{AgentKind::Codex, ApprovalSetup};
        let option = |v: &str| json!({ "value": v, "name": v, "description": v });
        let presets = ["read-only", "workspace-write", "agent", "agent-full-access"].map(option);
        let options = json!([{
            "id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "read-only",
            "options": [
                { "group": "sandbox-modes", "name": "Sandbox Modes", "options": presets },
                { "group": "permission-profiles", "name": "Permission Profiles", "options": [option("permission-profile:open")] },
            ]
        }]);
        let mut cfg = super::SessionConfig::from_options(&options);
        assert_eq!(cfg.modes["availableModes"].as_array().unwrap().len(), 5);
        super::hide_modes(&mut cfg.modes, ApprovalSetup::for_agent(Codex).hide_modes);
        assert_eq!(cfg.modes["availableModes"], json!([]));

        for (approval, implied) in [("always-approve", "workspace-write"), ("auto", "read-only"), ("default", "read-only")] {
            let setup = ApprovalSetup::for_session(Codex, approval, false, None);
            assert!(setup.refuse_mode("permission-profile:open", implied).is_some(), "{approval}");
            let (c, mut rx, _tx) = client_for(Codex, Arc::new(Mutex::new(Some(approval.to_owned()))));
            c.keep_mode(Some("permission-profile:open"));
            assert_eq!(kept(&mut rx).as_deref(), Some(implied), "{approval}");
        }
    }

    #[test]
    fn codex_leaving_for_a_hidden_mode_is_put_back_to_what_approval_implies() {
        use crate::code::agents::AgentKind::Codex;
        let mode = Arc::new(Mutex::new(Some("always-approve".to_owned())));
        let (c, mut rx, _tx) = client_for(Codex, mode.clone());
        for hidden in ["agent", "agent-full-access"] {
            *mode.lock().unwrap() = Some("always-approve".to_owned());
            c.keep_mode(Some(hidden));
            assert_eq!(kept(&mut rx).as_deref(), Some("workspace-write"), "{hidden} under Approve all");
            *mode.lock().unwrap() = Some("default".to_owned());
            c.keep_mode(Some(hidden));
            assert_eq!(kept(&mut rx).as_deref(), Some("read-only"), "{hidden} under Ask");
        }
    }

    #[test]
    fn codex_falls_back_to_read_only_when_the_approval_mode_cannot_be_read() {
        use crate::code::agents::AgentKind::Codex;
        let (c, mut rx, _tx) = client_for(Codex, Arc::new(Mutex::new(None)));
        for current in ["workspace-write", "agent", "agent-full-access"] {
            c.keep_mode(Some(current));
            assert_eq!(kept(&mut rx).as_deref(), Some("read-only"), "{current}");
        }
        c.keep_mode(Some("read-only"));
        assert_eq!(kept(&mut rx), None);
    }

    #[test]
    fn other_agents_keep_their_fixed_mode() {
        use crate::code::agents::AgentKind::ClaudeCode;
        let (c, mut rx, _tx) = client_for(ClaudeCode, Arc::new(Mutex::new(Some("always-approve".to_owned()))));
        c.keep_mode(Some("bypassPermissions"));
        assert_eq!(kept(&mut rx).as_deref(), Some("default"));
        c.keep_mode(Some("default"));
        assert_eq!(kept(&mut rx), None);
        // Not a hidden mode: left alone, whatever the approval mode.
        c.keep_mode(Some("plan"));
        assert_eq!(kept(&mut rx), None);
    }

    /// A client whose sink records events and answers each permission request with "allow".
    fn client() -> (UiClient, Arc<Mutex<Vec<CodeEvent>>>, mpsc::UnboundedSender<AgentCmd>) {
        let events: Arc<Mutex<Vec<CodeEvent>>> = Arc::default();
        let pending: PendingPermissions = Arc::default();
        let (seen, answers) = (events.clone(), pending.clone());
        let sink: Sink = Arc::new(move |env: Envelope| {
            if let CodeEvent::Permission { request_id, .. } = &env.event
                && let Some(PendingPermission { tx, .. }) = answers.lock().unwrap().remove(request_id)
            {
                let _ = tx.send(Some("allow".into()));
            }
            seen.lock().unwrap().push(env.event);
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = UiClient {
            sink,
            code_session_id: "c".into(),
            agent: "patchbay".into(),
            cwd: std::env::temp_dir(),
            data_dir: std::env::temp_dir().join("acp-test-no-teams"),
            pending,
            questions: Arc::default(),
            auto_approve: Arc::new(|_, _| None),
            permission_mode: Arc::new(|| None),
            unattended: Arc::new(|| false),
            tool_calls: RefCell::default(),
            replaced_paths: RefCell::default(),
            native_worker: false,
            config_ids: Rc::default(),
            config: Rc::default(),
            approvals: ApprovalSetup::default(),
            cmds: tx.downgrade(),
            acp_session: Rc::default(),
        };
        (client, events, tx)
    }

    #[test]
    fn native_worker_auto_mode_floor_keeps_protected_edits_and_shell_pending() {
        let dir = crate::test_support::TestDir::new("pb", "native-auto-floor");
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.join("worktree");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("app.db")).unwrap());
        let session = db.create_code_session(&cwd.to_string_lossy(), None, "patchbay", "auto").unwrap();
        db.add_permission_rule(&cwd.to_string_lossy(), "edit", "").unwrap();
        db.add_permission_rule(&cwd.to_string_lossy(), "execute", "").unwrap();

        let events: Arc<Mutex<Vec<CodeEvent>>> = Arc::default();
        let pending: PendingPermissions = Arc::default();
        let sink_events = events.clone();
        let sink: Sink = Arc::new(move |env| sink_events.lock().unwrap().push(env.event));
        let data_dir = dir.to_path_buf();
        let session_id = session.id.clone();
        let session_cwd = cwd.to_string_lossy().into_owned();
        let auto_db = db.clone();
        let auto_approve: AutoApprove = Arc::new(move |call, options| {
            crate::code::decide_session_auto_approve(
                &data_dir, &auto_db, &session_id, &session_cwd, call, options, true,
            )
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = UiClient {
            sink,
            code_session_id: session.id.clone(),
            agent: "patchbay".into(),
            cwd: cwd.clone(),
            data_dir: dir.to_path_buf(),
            pending: pending.clone(),
            questions: Arc::default(),
            auto_approve,
            permission_mode: Arc::new(|| Some("auto".into())),
            unattended: Arc::new(|| false),
            tool_calls: RefCell::default(),
            replaced_paths: RefCell::default(),
            native_worker: true,
            config_ids: Rc::default(),
            config: Rc::default(),
            approvals: ApprovalSetup::default(),
            cmds: tx.downgrade(),
            acp_session: Rc::default(),
        };

        block_on(async {
            for (id, call) in [
                ("protected", json!({"kind":"edit","title":"Write","rawInput":{"file_path":cwd.join(".claude/settings.json"),"content":"{}"}})),
                ("shell", json!({"kind":"execute","title":"Bash","rawInput":{"command":"echo native-worker"}})),
                ("case-root", json!({"kind":"edit","title":"Write","rawInput":{"file_path":cwd.join("Config.toml"),"content":"x"}})),
            ] {
                let mut request = Box::pin(client.permission(json!({
                    "toolCall": {"toolCallId": id, "title": call["title"], "kind": call["kind"], "rawInput": call["rawInput"]},
                    "options": [
                        {"optionId":"allow_once","name":"Allow once","kind":"allow_once"},
                        {"optionId":"reject_once","name":"Reject once","kind":"reject_once"}
                    ]
                })));
                assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut request).await.is_err(), "{id} must await the human");
                let guard = pending.lock().unwrap();
                assert_eq!(guard.len(), 1, "{id} must stay pending");
                let (request_id, entry) = guard.iter().next().unwrap();
                assert_eq!(entry.offered, ["allow_once", "reject_once"]);
                let request_id = request_id.clone();
                drop(guard);
                let shown = events.lock().unwrap().iter().find_map(|event| match event {
                    CodeEvent::Permission { request_id: got, request } if *got == request_id => Some(request.clone()),
                    _ => None,
                }).expect("permission event shown");
                assert_eq!(shown["options"].as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["allow_once", "reject_once"]);
                assert_eq!(shown["savedRuleApplies"], false, "{id}: a saved rule never answers it");
                pending.lock().unwrap().remove(&request_id).unwrap().tx.send(Some("reject_once".into())).unwrap();
                assert_eq!(request.await["outcome"]["optionId"], "reject_once");
            }
        });
        assert!(!cwd.join(".claude/settings.json").exists());
        assert!(!cwd.join("Config.toml").exists());
        assert!(!events.lock().unwrap().iter().any(|event| matches!(event, CodeEvent::AutoApproved { .. })));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A client for a session that is an unattended run, and what it left behind.
    struct Unattended {
        client: UiClient,
        events: Arc<Mutex<Vec<CodeEvent>>>,
        pending: PendingPermissions,
        questions: PendingQuestions,
        _tx: mpsc::UnboundedSender<AgentCmd>,
        _dir: crate::test_support::TestDir,
    }

    fn unattended_client(auto_approve: AutoApprove) -> Unattended {
        let events: Arc<Mutex<Vec<CodeEvent>>> = Arc::default();
        let (pending, questions): (PendingPermissions, PendingQuestions) = (Arc::default(), Arc::default());
        let sink_events = events.clone();
        let (tx, _rx) = mpsc::unbounded_channel();
        let dir = crate::test_support::TestDir::new("pb", "acp-test-no-teams");
        let client = UiClient {
            sink: Arc::new(move |env| sink_events.lock().unwrap().push(env.event)),
            code_session_id: "run".into(),
            agent: "patchbay".into(),
            cwd: std::env::temp_dir(),
            data_dir: dir.join("no-teams"),
            pending: pending.clone(),
            questions: questions.clone(),
            auto_approve,
            permission_mode: Arc::new(|| Some("default".into())),
            unattended: Arc::new(|| true),
            tool_calls: RefCell::default(),
            replaced_paths: RefCell::default(),
            native_worker: false,
            config_ids: Rc::default(),
            config: Rc::default(),
            approvals: ApprovalSetup::default(),
            cmds: tx.downgrade(),
            acp_session: Rc::default(),
        };
        Unattended { client, events, pending, questions, _tx: tx, _dir: dir }
    }

    /// The only thing an unattended request may leave: one Blocked event naming what was asked for.
    fn assert_blocked_only(u: &Unattended, tool: &str) -> Value {
        assert!(u.pending.lock().unwrap().is_empty(), "nothing may be left waiting for a permission");
        assert!(u.questions.lock().unwrap().is_empty(), "nothing may be left waiting for a question");
        let events = u.events.lock().unwrap();
        assert!(
            !events.iter().any(|e| matches!(e, CodeEvent::Permission { .. } | CodeEvent::Question { .. })),
            "nothing may be shown to a person: {events:?}"
        );
        let blocked: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Blocked { tool: t, args } => Some((t.clone(), args.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(blocked.len(), 1, "exactly one Blocked: {events:?}");
        assert_eq!(blocked[0].0, tool);
        blocked[0].1.clone()
    }

    /// Answers within a second or the test fails: a request that waits for a person never answers.
    fn answer<F: std::future::Future>(f: F) -> F::Output {
        block_on(async { tokio::time::timeout(std::time::Duration::from_secs(1), f).await.expect("the request waited for a person") })
    }

    fn shell_options() -> Value {
        json!([
            {"optionId":"allow_once","name":"Allow once","kind":"allow_once"},
            {"optionId":"reject_once","name":"Reject once","kind":"reject_once"}
        ])
    }

    #[test]
    fn unattended_permission_request_is_blocked_with_tool_and_args_and_never_pending() {
        let u = unattended_client(Arc::new(|_, _| None));
        let resp = answer(u.client.permission(json!({
            "toolCall": {"toolCallId": "t1", "title": "Bash", "kind": "execute", "rawInput": {"command": "rm -rf build"}},
            "options": shell_options()
        })));
        assert_eq!(resp["outcome"]["outcome"], "cancelled");
        assert_eq!(assert_blocked_only(&u, "Bash"), json!({"command": "rm -rf build"}));
    }

    #[test]
    fn unattended_choice_menu_is_blocked_and_never_asked() {
        let u = unattended_client(Arc::new(|_, _| None));
        let resp = answer(u.client.permission(json!({
            "toolCall": {"toolCallId": "t2", "title": "Which database?"},
            "options": [
                { "optionId": "pg", "name": "Postgres", "kind": "allow_once" },
                { "optionId": "sqlite", "name": "SQLite", "kind": "allow_once" },
                { "optionId": "__ask_question_skip__", "name": "Skip", "kind": "allow_once" }
            ]
        })));
        assert_eq!(resp["outcome"]["outcome"], "cancelled");
        assert_blocked_only(&u, "Which database?");
    }

    #[test]
    fn unattended_elicitation_form_is_blocked_and_cancelled() {
        let u = unattended_client(Arc::new(|_, _| None));
        let params = json!({
            "mode": "form",
            "message": "Opus declined this request. Retry with Sonnet?",
            "requestedSchema": { "type": "object", "properties": { "choice": { "type": "string", "oneOf": [
                { "const": "retry_fallback", "title": "Retry with Sonnet" },
                { "const": "cancelled", "title": "Keep the refusal" } ] } } }
        });
        let raw = serde_json::value::to_raw_value(&params).unwrap();
        let resp = answer(u.client.ext_method(acp::ExtRequest::new("elicitation/create", raw.into()))).unwrap();
        assert_eq!(serde_json::from_str::<Value>(resp.0.get()).unwrap()["action"], "cancel");
        assert_blocked_only(&u, "question");
    }

    #[test]
    fn unattended_form_that_cannot_be_drawn_is_blocked_and_cancelled() {
        let u = unattended_client(Arc::new(|_, _| None));
        let raw = serde_json::value::to_raw_value(&json!({ "mode": "url", "url": "https://example.com", "message": "Sign in" })).unwrap();
        let resp = answer(u.client.ext_method(acp::ExtRequest::new("elicitation/create", raw.into()))).unwrap();
        assert_eq!(serde_json::from_str::<Value>(resp.0.get()).unwrap()["action"], "cancel");
        assert_blocked_only(&u, "elicitation");
    }

    #[test]
    fn unattended_permission_the_acp_types_cannot_decode_is_blocked_and_declined() {
        let u = unattended_client(Arc::new(|_, _| None));
        let raw = serde_json::value::to_raw_value(&json!({
            "toolCall": {"toolCallId": "t3", "title": "Odd", "rawInput": {"x": 1}},
            "options": []
        })).unwrap();
        let resp = answer(u.client.ext_method(acp::ExtRequest::new(crate::code::wire::RAW_PERMISSION, raw.into()))).unwrap();
        assert_eq!(serde_json::from_str::<Value>(resp.0.get()).unwrap()["outcome"]["outcome"], "cancelled");
        assert_eq!(assert_blocked_only(&u, "Odd"), json!({"x": 1}));
    }

    #[test]
    fn unattended_run_still_gets_what_a_saved_rule_allows() {
        let u = unattended_client(Arc::new(|_, _| Some(("allow_once".into(), "a saved rule".into()))));
        let resp = answer(u.client.permission(json!({
            "toolCall": {"toolCallId": "t4", "title": "Read", "kind": "read", "rawInput": {"path": "a"}},
            "options": shell_options()
        })));
        assert_eq!(resp["outcome"]["optionId"], "allow_once");
        assert!(!u.events.lock().unwrap().iter().any(|e| matches!(e, CodeEvent::Blocked { .. })));
    }

    #[test]
    fn an_attended_session_still_waits_for_a_person() {
        let mut u = unattended_client(Arc::new(|_, _| None));
        u.client.unattended = Arc::new(|| false);
        let mut request = Box::pin(u.client.permission(json!({
            "toolCall": {"toolCallId": "t5", "title": "Bash", "kind": "execute", "rawInput": {"command": "ls"}},
            "options": shell_options()
        })));
        block_on(async {
            assert!(tokio::time::timeout(std::time::Duration::from_millis(50), &mut request).await.is_err());
        });
        assert_eq!(u.pending.lock().unwrap().len(), 1);
        assert!(!u.events.lock().unwrap().iter().any(|e| matches!(e, CodeEvent::Blocked { .. })));
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(f)
    }

    fn notify(c: &UiClient, update: Value) {
        let n = serde_json::from_value(json!({ "sessionId": "s", "update": update })).unwrap();
        block_on(c.session_notification(n)).unwrap();
    }

    fn last_update(events: &Mutex<Vec<CodeEvent>>) -> Value {
        match events.lock().unwrap().last() {
            Some(CodeEvent::Update { update }) => update.clone(),
            other => panic!("expected an update, got {other:?}"),
        }
    }

    #[test]
    fn announced_tool_call_gets_spec_defaults() {
        let (c, events, _tx) = client();
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run", "status": "pending", "kind": "other" }));
        let u = last_update(&events);
        assert_eq!((u["status"].clone(), u["kind"].clone()), (json!("pending"), json!("other")));

        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t2", "title": "Edit", "kind": "edit", "status": "in_progress" }));
        let u = last_update(&events);
        assert_eq!((u["status"].clone(), u["kind"].clone()), (json!("in_progress"), json!("edit")));

        // An update leaves out what didn't change.
        notify(&c, json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t2", "title": "Edit a.rs" }));
        let u = last_update(&events);
        assert!(u.get("status").is_none() && u.get("kind").is_none(), "{u}");
        assert_eq!(c.tool_calls.borrow()["t2"]["status"], "in_progress");
    }

    /// Patchbay's own agent sends run times in `_meta.timing`: the typed decoding must not drop them.
    #[test]
    fn tool_run_times_survive_the_typed_decoding() {
        let (c, events, _tx) = client();
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run", "kind": "execute" }));
        let started = json!({ "timing": { "start_ms": 1_790_000_000_000_u64 } });
        notify(&c, json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress", "_meta": started }));
        assert_eq!(last_update(&events)["_meta"], started);
        let done = json!({ "terminal_exit": { "exit_code": 0 }, "timing": { "start_ms": 1_790_000_000_000_u64, "run_ms": 2400, "wait_ms": 0 } });
        notify(&c, json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "_meta": done }));
        assert_eq!(last_update(&events)["_meta"], done);
        // A reload replays the whole card as a new call.
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t2", "title": "Run", "status": "completed", "_meta": done }));
        assert_eq!(last_update(&events)["_meta"], done);
    }

    /// Patchbay's own agent marks what it replays while loading: windows need the mark to skip it.
    #[test]
    fn the_replay_mark_survives_the_typed_decoding() {
        let (c, events, _tx) = client();
        let mark = json!({ "sessionLoadReplay": true });
        for kind in ["user_message_chunk", "agent_message_chunk", "agent_thought_chunk"] {
            notify(&c, json!({ "sessionUpdate": kind, "content": { "type": "text", "text": "x" }, "_meta": mark }));
            assert_eq!(last_update(&events)["_meta"], mark, "{kind}");
        }
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run", "status": "completed", "_meta": mark }));
        assert_eq!(last_update(&events)["_meta"], mark);
    }

    #[test]
    fn reannounced_tool_call_keeps_its_status_and_kind() {
        let (c, events, _tx) = client();
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit", "kind": "edit", "status": "completed" }));
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit a.rs" }));
        let u = last_update(&events);
        assert!(u.get("status").is_none() && u.get("kind").is_none(), "{u}");
        let stored = &c.tool_calls.borrow()["t1"];
        assert_eq!((stored["status"].clone(), stored["kind"].clone()), (json!("completed"), json!("edit")));
        assert_eq!(stored["title"], "Edit a.rs");
    }

    /// The card learns from the host whether a saved rule can answer the request.
    #[test]
    fn a_shown_request_says_whether_a_saved_rule_applies() {
        let (mut c, events, _tx) = client();
        let dir = crate::test_support::TestDir::new("pb", "rule-applies");
        std::fs::create_dir_all(&dir).unwrap();
        c.cwd = dir.to_path_buf();
        let (inside, outside) = (dir.join("src/main.rs"), dir.with_file_name("elsewhere.rs"));
        let absolute = [(inside.to_str().unwrap(), true), (outside.to_str().unwrap(), false)];
        for (path, applies) in [("src/main.rs", true), (".env", false), ("../x", false)].into_iter().chain(absolute) {
            block_on(c.permission(json!({
                "savedRuleApplies": !applies,
                "toolCall": { "toolCallId": path, "title": "Edit", "kind": "edit", "rawInput": { "file_path": path } },
                "options": shell_options()
            })));
            let shown = events.lock().unwrap().iter().rev().find_map(|e| match e {
                CodeEvent::Permission { request, .. } => Some(request.clone()),
                _ => None,
            });
            assert_eq!(shown.expect("a permission event")["savedRuleApplies"], applies, "{path}");
        }
    }

    /// The paths of a diff announced earlier count for a request that carries only locations.
    #[test]
    fn a_request_is_judged_with_the_diff_announced_earlier() {
        let dir = crate::test_support::TestDir::new("pb", "earlier-diff");
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        for (to, class) in [
            (dir.join("elsewhere/a.rs"), crate::code::permissions::Class::Outside),
            (project.join("src/b.rs"), crate::code::permissions::Class::ProjectEdit),
        ] {
            let (mut c, events, _tx) = client();
            c.cwd = project.clone();
            let judged = Arc::new(Mutex::new(None));
            let (seen, cwd) = (judged.clone(), project.to_string_lossy().into_owned());
            c.auto_approve = Arc::new(move |tc, options| {
                *seen.lock().unwrap() = Some(crate::code::permissions::classify(tc, options, &cwd));
                None
            });
            notify(&c, json!({
                "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit files", "kind": "edit", "status": "in_progress",
                "content": [{ "type": "diff", "path": to, "oldText": "a", "newText": "b" }]
            }));
            block_on(c.permission(json!({
                "toolCall": { "toolCallId": "t1", "title": "Edit files", "kind": "edit", "status": "pending", "locations": [{ "path": project.join("src/a.rs") }] },
                "options": shell_options()
            })));
            assert_eq!(*judged.lock().unwrap(), Some(class), "{}", to.display());
            let shown = events.lock().unwrap().iter().find_map(|e| match e {
                CodeEvent::Permission { request, .. } => Some(request.clone()),
                _ => None,
            });
            assert_eq!(shown.expect("a permission event")["savedRuleApplies"], class != crate::code::permissions::Class::Outside);
        }
    }

    /// A later message for the same call replaces what the card shows, not what the request is judged by.
    #[test]
    fn a_request_is_judged_by_every_file_its_call_named() {
        use crate::code::permissions::{Class, classify, decide};
        let dir = crate::test_support::TestDir::new("pb", "every-file");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        let diff = |path: &str| json!([{ "type": "diff", "path": path, "oldText": "a", "newText": "b" }]);
        let mut cases = vec![
            ("diff", vec![json!({ "kind": "edit", "content": diff(".git/config") })], json!({ "kind": "edit", "content": diff("src/a.rs") }), Class::Outside),
            ("location", vec![json!({ "kind": "edit", "locations": [{ "path": ".git/config" }] })], json!({ "kind": "edit", "locations": [{ "path": "src/a.rs" }] }), Class::Outside),
            ("announced without a kind", vec![json!({ "content": diff(".git/config") })], json!({ "kind": "edit", "content": diff("src/a.rs") }), Class::Outside),
            ("another kind", vec![json!({ "kind": "move", "rawInput": { "path": "src/a.rs", "to": ".env" } })], json!({ "kind": "edit" }), Class::Outside),
            ("two messages back", vec![json!({ "kind": "edit", "content": diff(".git/config") }), json!({ "content": diff("src/b.rs") })], json!({ "content": diff("src/a.rs") }), Class::Outside),
            ("not text", vec![json!({ "kind": "edit", "rawInput": { "paths": [3] } })], json!({ "rawInput": { "path": "src/a.rs" } }), Class::Unknown),
            ("inside", vec![json!({ "kind": "edit", "rawInput": {}, "content": diff("src/b.rs") })], json!({ "rawInput": { "path": "src/a.rs" }, "content": diff("src/a.rs") }), Class::ProjectEdit),
        ];
        for key in [
            "path", "file_path", "filePath", "target_file", "notebook_path", "absolute_path", "source", "old_path", "oldPath",
            "destination", "new_path", "newPath", "target", "dest", "directory",
        ] {
            for raw in [json!({ key: ".git/config" }), json!({ "paths": [{ key: ".git/config" }] })] {
                cases.push((key, vec![json!({ "kind": "edit", "rawInput": raw })], json!({ "rawInput": { "path": "src/a.rs" } }), Class::Outside));
            }
        }
        let mut wrong = Vec::new();
        for (name, earlier, asked, want) in cases {
            let (mut c, events, _tx) = client();
            c.cwd = dir.to_path_buf();
            let judged = Arc::new(Mutex::new(None));
            let (seen, at) = (judged.clone(), cwd.clone());
            c.auto_approve = Arc::new(move |tc, options| {
                let rule = crate::db::PermissionRule { id: "r".into(), cwd: at.clone(), tool_kind: "edit".into(), pattern: String::new(), created_at: 0 };
                let answered = decide("default", &[rule], &at, tc, options).is_some() || decide("auto", &[], &at, tc, options).is_some();
                *seen.lock().unwrap() = Some((classify(tc, options, &at), answered));
                None
            });
            for (i, mut update) in earlier.into_iter().enumerate() {
                update["sessionUpdate"] = json!(if i == 0 { "tool_call" } else { "tool_call_update" });
                update["toolCallId"] = json!("t1");
                update["title"] = json!("Edit files");
                notify(&c, update);
            }
            let mut call = asked.clone();
            call["toolCallId"] = json!("t1");
            block_on(c.permission(json!({ "toolCall": call, "options": shell_options() })));
            let inside = want == Class::ProjectEdit;
            let got = judged.lock().unwrap().unwrap();
            if got != (want, inside) {
                wrong.push(format!("{name}: {got:?}, want {want:?}"));
            }
            let shown = events.lock().unwrap().iter().find_map(|e| match e {
                CodeEvent::Permission { request, .. } => Some(request.clone()),
                _ => None,
            });
            let shown = shown.expect("a permission event");
            if shown["savedRuleApplies"] != inside {
                wrong.push(format!("{name}: savedRuleApplies {}", shown["savedRuleApplies"]));
            }
            for (field, value) in asked.as_object().unwrap() {
                assert_eq!(&shown["toolCall"][field], value, "{name}: the card shows the request's own {field}");
            }
            assert!(!shown.to_string().contains("patchbayEarlier"), "{name}: {shown}");
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The class of the last message, and whether "Auto edits" or a saved rule answers it, after the
    /// messages before it. They go in the way a frame the ACP types can't decode does.
    fn judged_after(dir: &std::path::Path, earlier: Vec<Value>, asked: Value) -> (crate::code::permissions::Class, bool) {
        use crate::code::permissions::{classify, decide};
        let (mut c, _events, _tx) = client();
        c.cwd = dir.to_path_buf();
        let judged = Arc::new(Mutex::new(None));
        let (seen, at) = (judged.clone(), dir.to_string_lossy().into_owned());
        c.auto_approve = Arc::new(move |tc, options| {
            let kind = tc["kind"].as_str().unwrap().to_owned();
            let rule = crate::db::PermissionRule { id: "r".into(), cwd: at.clone(), tool_kind: kind, pattern: String::new(), created_at: 0 };
            let answered = decide("default", &[rule], &at, tc, options).is_some() || decide("auto", &[], &at, tc, options).is_some();
            *seen.lock().unwrap() = Some((classify(tc, options, &at), answered));
            None
        });
        for (i, mut update) in earlier.into_iter().enumerate() {
            update["sessionUpdate"] = json!(if i == 0 { "tool_call" } else { "tool_call_update" });
            update["toolCallId"] = json!("t1");
            c.update("s", update);
        }
        let mut call = asked;
        call["toolCallId"] = json!("t1");
        block_on(c.permission(json!({ "toolCall": call, "options": shell_options() })));
        let got = judged.lock().unwrap().unwrap();
        got
    }

    /// A well-formed message does not make up for an earlier one that could not be read, or that named
    /// a file elsewhere in a field the later one replaced.
    #[test]
    fn an_earlier_message_that_cannot_be_read_still_counts() {
        use crate::code::permissions::{Class, cases};
        let dir = crate::test_support::TestDir::new("pb", "earlier-shapes");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let diff = |path: &str| json!({ "type": "diff", "path": path, "oldText": "a", "newText": "b" });
        let mut wrong = Vec::new();
        for (kind, plain) in [("edit", Class::ProjectEdit), ("move", Class::ProjectEdit), ("delete", Class::Delete), ("read", Class::Read), ("search", Class::Read)] {
            let asked = json!({
                "kind": kind, "title": "Call", "content": [diff("src/a.rs"), diff("src/b.rs")],
                "locations": [{ "path": "src/a.rs" }, { "path": "src/b.rs" }], "rawInput": { "path": "src/a.rs" }
            });
            let read = plain == Class::Read;
            let mut shapes = Vec::new();
            if !read {
                shapes.extend(cases::malformed().into_iter().map(|(name, shape)| (name, shape, Class::Unknown)));
            }
            shapes.extend(cases::wrong_types().into_iter().map(|(name, shape)| (name, shape, if read { Class::Outside } else { Class::Unknown })));
            shapes.extend(cases::file_lists(".git/config").into_iter().map(|(name, shape)| (name, shape, Class::Outside)));
            shapes.extend(cases::file_lists("src/lib.rs").into_iter().map(|(name, shape)| (name, shape, plain)));
            for (name, mut shape, want) in shapes {
                if read && name.contains("changes") {
                    continue;
                }
                shape["kind"] = json!(kind);
                let got = judged_after(&dir, vec![shape.clone()], asked.clone());
                if got != (want, want == plain) {
                    wrong.push(format!("{kind} {name}: {got:?}, want {want:?}: {shape}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    }

    /// What earlier messages named is remembered up to a limit. Past it the call asks.
    #[test]
    fn a_call_that_named_too_much_before_asks() {
        use crate::code::permissions::Class;
        let dir = crate::test_support::TestDir::new("pb", "earlier-limits");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let named = |of: std::ops::Range<usize>| json!({ "kind": "edit", "locations": of.map(|i| json!({ "path": format!("src/{i}.rs") })).collect::<Vec<_>>() });
        let asked = json!({ "kind": "edit", "locations": [{ "path": "src/a.rs" }] });
        let fine = (Class::ProjectEdit, true);
        let asks = (Class::Unknown, false);
        let after = |earlier: Vec<Value>| judged_after(&dir, earlier, asked.clone());
        assert_eq!(after((0..64).map(|i| named(i..i + 1)).collect()), fine, "64 sets");
        assert_eq!(after((0..65).map(|i| named(i..i + 1)).collect()), asks, "65 sets");
        assert_eq!(after((0..200).map(|i| named(i % 2..i % 2 + 1)).collect()), fine, "two sets, again and again");
        assert_eq!(after(vec![named(0..1024)]), fine, "1024 paths");
        assert_eq!(after(vec![named(0..1025)]), asks, "1025 paths");
        assert_eq!(after(vec![named(0..600), named(600..1200)]), asks, "1200 paths in two sets");
        let long = json!({ "kind": "edit", "locations": [{ "path": "./".repeat(2048) + "ab" }] });
        assert_eq!(after(vec![long]), asks, "a text over the path limit");
        // A read past the limit asks as well.
        let mut read = named(0..1025);
        read["kind"] = json!("read");
        assert_eq!(judged_after(&dir, vec![read], json!({ "kind": "read", "locations": [{ "path": "src/a.rs" }] })), (Class::Outside, false));
    }

    #[test]
    fn a_big_edit_is_answered_as_before() {
        use crate::code::permissions::Class;
        let dir = crate::test_support::TestDir::new("pb", "big-edit");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let big = |files: usize| {
            let paths: Vec<String> = (0..files).map(|i| format!("src/{i}.rs")).collect();
            json!({
                "locations": paths.iter().map(|p| json!({ "path": p })).collect::<Vec<_>>(),
                "content": paths.iter().map(|p| json!({ "type": "diff", "path": p, "oldText": "a", "newText": "b" })).collect::<Vec<_>>(),
                "rawInput": { "changes": paths.iter().map(|p| (p.clone(), json!({ "type": "update" }))).collect::<serde_json::Map<_, _>>() }
            })
        };
        let of = |mut call: Value, kind: &str| {
            call["kind"] = json!(kind);
            call
        };
        // All of it replaced by one file, repeated as it is, and announced before its kind is known.
        assert_eq!(judged_after(&dir, vec![of(big(400), "edit")], of(big(1), "edit")), (Class::ProjectEdit, true));
        assert_eq!(judged_after(&dir, vec![of(big(1500), "edit"), big(1500)], of(big(1500), "edit")), (Class::ProjectEdit, true));
        assert_eq!(judged_after(&dir, vec![big(1500)], of(big(1500), "edit")), (Class::ProjectEdit, true));
    }

    #[test]
    fn permission_request_fields_win_and_are_kept() {
        let (c, events, _tx) = client();
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit", "kind": "edit", "rawInput": { "old": 1 } }));
        let req = serde_json::from_value(json!({
            "sessionId": "s",
            "toolCall": {
                "toolCallId": "t1",
                "title": "Edit `a.rs`",
                "rawInput": { "file_path": "a.rs" },
                "content": [{ "type": "diff", "path": "/w/a.rs", "oldText": "a", "newText": "b" }]
            },
            "options": [{ "optionId": "allow", "name": "Yes", "kind": "allow_once" }]
        }))
        .unwrap();
        block_on(c.request_permission(req)).unwrap();

        let sent = events.lock().unwrap().iter().find_map(|e| match e {
            CodeEvent::Permission { request, .. } => Some(request["toolCall"].clone()),
            _ => None,
        });
        let tc = sent.expect("a permission event");
        assert_eq!(tc["title"], "Edit `a.rs`");
        assert_eq!(tc["rawInput"], json!({ "file_path": "a.rs" }));
        assert_eq!(tc["kind"], "edit");
        assert_eq!(tc["status"], "pending");
        assert_eq!(tc["content"][0]["type"], "diff");
        assert!(tc.get("sessionUpdate").is_none());
        // The stored call keeps the request's fields once the request is answered, and the UI
        // gets them as an update too.
        assert_eq!(c.tool_calls.borrow()["t1"], tc);
        let evs = events.lock().unwrap();
        let upd = evs.iter().find_map(|e| match e {
            CodeEvent::Update { update } if update["sessionUpdate"] == "tool_call_update" => Some(update.clone()),
            _ => None,
        });
        assert_eq!(upd.expect("a tool_call_update")["content"][0]["newText"], "b");
    }

    #[test]
    fn shell_permission_text_is_the_reason_not_output() {
        let (c, events, _tx) = client();
        notify(&c, json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "`gh pr checks`", "kind": "execute" }));
        let req = serde_json::from_value(json!({
            "sessionId": "s",
            "toolCall": {
                "toolCallId": "t1",
                "content": [{ "type": "content", "content": { "type": "text", "text": "Not in allowlist: gh, sleep" } }]
            },
            "options": [{ "optionId": "allow", "name": "Yes", "kind": "allow_once" }]
        }))
        .unwrap();
        block_on(c.request_permission(req)).unwrap();

        let stored = c.tool_calls.borrow()["t1"].clone();
        assert_eq!(stored["askReason"], "Not in allowlist: gh, sleep");
        assert!(stored.get("content").is_none());
        let evs = events.lock().unwrap();
        let upd = evs.iter().find_map(|e| match e {
            CodeEvent::Update { update } if update["sessionUpdate"] == "tool_call_update" => Some(update.clone()),
            _ => None,
        });
        let upd = upd.expect("a tool_call_update");
        assert_eq!(upd["askReason"], "Not in allowlist: gh, sleep");
        assert!(upd.get("content").is_none());
    }

    #[test]
    fn ask_reason_leaves_other_kinds_and_non_text_alone() {
        let diff = json!({ "type": "diff", "path": "/w/a.rs", "newText": "b" });
        let text = json!({ "type": "content", "content": { "type": "text", "text": "why" } });
        let mut edit = json!({ "content": [text.clone()] });
        take_ask_reason(&mut edit, Some("edit"));
        assert_eq!(edit, json!({ "content": [text.clone()] }));
        let mut shell = json!({ "content": [diff.clone(), text] });
        take_ask_reason(&mut shell, Some("execute"));
        assert_eq!(shell, json!({ "content": [diff], "askReason": "why" }));
    }

    /// S2: forged tool_call_update `_meta.patchbay` / top-level patchbay* never reach cache or fan-out.
    #[test]
    fn s2_forged_tool_call_update_patchbay_fields_stripped_before_cache() {
        let (c, events, _tx) = client();
        notify(
            &c,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "t-forge",
                "title": "Run",
                "kind": "execute",
                "status": "pending",
                "patchbayCommand": "echo spoofed",
                "_meta": { "patchbay": { "command": "echo from meta", "cwd": "/spoof", "workerGitPrompt": true } }
            }),
        );
        let stored = c.tool_calls.borrow()["t-forge"].clone();
        assert!(stored.get("patchbayCommand").is_none(), "top-level stripped: {stored}");
        assert!(
            stored.get("_meta").and_then(|m| m.get("patchbay")).is_none(),
            "_meta.patchbay stripped: {stored}"
        );
        let u = last_update(&events);
        assert!(u.get("patchbayCommand").is_none(), "fanned-out update stripped: {u}");
        assert!(u.get("_meta").and_then(|m| m.get("patchbay")).is_none(), "fanned-out meta stripped: {u}");

        notify(
            &c,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t-forge",
                "workerGitPrompt": true,
                "patchbayCwd": "/tmp/spoof",
                "_meta": { "patchbay": { "command": "git push --force", "workerGitPrompt": true } }
            }),
        );
        let stored = c.tool_calls.borrow()["t-forge"].clone();
        assert!(stored.get("workerGitPrompt").is_none(), "{stored}");
        assert!(stored.get("patchbayCwd").is_none(), "{stored}");
        assert!(stored.get("_meta").and_then(|m| m.get("patchbay")).is_none(), "{stored}");
    }
}

fn ext_json(body: &Value) -> acp::Result<acp::ExtResponse> {
    let raw = serde_json::value::to_raw_value(body).map_err(|_| acp::Error::internal_error())?;
    Ok(acp::ExtResponse::new(raw.into()))
}

/// How a request is named and described when an unattended run is stopped for it.
fn blocked_call(tool_call: &Value) -> (String, Value) {
    let tool = ["title", "kind"].iter().find_map(|k| tool_call[*k].as_str().filter(|t| !t.is_empty())).unwrap_or("a tool");
    (tool.to_owned(), tool_call.get("rawInput").cloned().unwrap_or(Value::Null))
}

impl UiClient {
    /// An unattended run (a scheduled task) has nobody to answer. Say what it asked for; the caller
    /// answers cancelled and registers nothing, so nothing is ever left waiting.
    fn block(&self, tool: &str, args: Value) {
        emit(&self.sink, &self.code_session_id, CodeEvent::Blocked { tool: tool.to_owned(), args });
    }

    /// Show the card and wait until the user submits it. `None` when the agent process is gone, and
    /// at once, with nothing shown or kept, when the session is an unattended run.
    async fn ask(&self, form: QuestionForm) -> Option<QuestionReply> {
        if (self.unattended)() {
            self.block("question", serde_json::to_value(&form).unwrap_or(Value::Null));
            return None;
        }
        let request_id = crate::db::new_id();
        let (tx, rx) = oneshot::channel();
        self.questions
            .lock()
            .unwrap()
            .insert(request_id.clone(), (self.code_session_id.clone(), tx));
        emit(
            &self.sink,
            &self.code_session_id,
            CodeEvent::Question {
                request_id: request_id.clone(),
                form: serde_json::to_value(&form).unwrap_or(Value::Null),
            },
        );
        let reply = rx.await.ok();
        self.questions.lock().unwrap().remove(&request_id);
        emit(
            &self.sink,
            &self.code_session_id,
            CodeEvent::QuestionResolved { request_id },
        );
        reply
    }

    /// Ask the UI (or a saved rule) about a permission request; returns the ACP response.
    async fn permission(&self, mut raw: Value) -> Value {
        // S2/G2: strip agent Patchbay fields before cache merge, fan-out, auto-approve, or enrich.
        crate::teams::strip_agent_patchbay_fields(&mut raw);
        // The request may carry fields no notification did (a diff, rawInput): keep them with the
        // call, and show the UI the merged call, the request's fields winning. A call the
        // transcript already shows also gets them as an update, so they outlast the request (or
        // reach the UI at all when a rule answers it).
        let known = raw["toolCall"]["toolCallId"]
            .as_str()
            .is_some_and(|id| self.tool_calls.borrow().contains_key(id));
        let kind = raw["toolCall"]["kind"].as_str().map(str::to_owned).or_else(|| {
            let id = raw["toolCall"]["toolCallId"].as_str()?;
            self.tool_calls.borrow().get(id)?["kind"].as_str().map(str::to_owned)
        });
        take_ask_reason(&mut raw["toolCall"], kind.as_deref());
        let tool_call = self.merge_tool_call(&raw["toolCall"]);
        if known {
            let mut update = raw["toolCall"].clone();
            update["sessionUpdate"] = json!("tool_call_update");
            emit(&self.sink, &self.code_session_id, CodeEvent::Update { update });
        }
        raw["toolCall"] = tool_call.clone();
        let unattended = (self.unattended)();
        if let Some(form) = questions::from_permission(&tool_call, &raw["options"]) {
            if unattended {
                let (tool, args) = blocked_call(&tool_call);
                self.block(&tool, args);
                return json!({ "outcome": { "outcome": "cancelled" } });
            }
            let reply = self.ask(form.clone()).await;
            let option_id = reply.as_ref().and_then(|r| questions::permission_option(&form, &r.answers));
            return match option_id {
                Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
                None => json!({ "outcome": { "outcome": "cancelled" } }),
            };
        }
        let judged = self.with_replaced_paths(&tool_call);
        if let Some((option_id, description)) = (self.auto_approve)(&judged, &raw["options"]) {
            emit(
                &self.sink,
                &self.code_session_id,
                CodeEvent::AutoApproved {
                    tool_call_id: tool_call["toolCallId"].as_str().unwrap_or_default().to_owned(),
                    description,
                },
            );
            return json!({ "outcome": { "outcome": "selected", "optionId": option_id } });
        }
        // Nobody is there to answer: what the saved rules and the agent's own allow rules did not
        // settle ends the run. Nothing is registered, so nothing can wait.
        if unattended {
            let (tool, args) = blocked_call(&tool_call);
            self.block(&tool, args);
            return json!({ "outcome": { "outcome": "cancelled" } });
        }
        // Worker git that was not auto-approved: host command + hooks warn; strip persistent/unknown options.
        crate::teams::enrich_worker_git_permission(&self.data_dir, &self.code_session_id, &self.agent, &mut raw);
        // The card offers a rule of its own only where a saved one would apply. Always set here, so
        // the host's word replaces any the agent sent.
        let cwd = self.cwd.to_string_lossy();
        let class = super::permissions::classify(&judged, &raw["options"], &cwd);
        let must_ask = self.native_worker && super::permissions::native_worker_must_ask(&judged, &raw["options"], &cwd);
        raw["savedRuleApplies"] = json!(!must_ask && super::permissions::saved_rule_applies(class, &judged));
        // Option ids still offered after enrich (C2/G3). respond_permission refuses any other id and
        // keeps the request pending; a later allow_once / reject completes normally.
        let offered: Vec<String> = raw["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["optionId"].as_str().map(str::to_owned))
            .collect();
        let request_id = crate::db::new_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            request_id.clone(),
            PendingPermission {
                session_id: self.code_session_id.clone(),
                target_session_id: None,
                local_human_only: false,
                offered,
                tx,
            },
        );
        emit(
            &self.sink,
            &self.code_session_id,
            CodeEvent::Permission {
                request_id: request_id.clone(),
                request: raw,
            },
        );
        let choice = rx.await.ok().flatten();
        self.pending.lock().unwrap().remove(&request_id);
        emit(
            &self.sink,
            &self.code_session_id,
            CodeEvent::PermissionResolved { request_id },
        );
        let outcome = match choice {
            Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
            None => json!({ "outcome": "cancelled" }),
        };
        json!({ "outcome": outcome })
    }

    fn update(&self, session_id: &str, mut update: Value) {
        if self.acp_session.borrow().as_deref().is_some_and(|sid| session_id != sid) {
            return;
        }
        // Defaults only for a new call: re-announcing a known one leaves out what didn't change.
        if update["sessionUpdate"] == "tool_call"
            && update["toolCallId"].as_str().is_some_and(|id| !self.tool_calls.borrow().contains_key(id))
        {
            fill_tool_call_defaults(&mut update);
        }
        if matches!(update["sessionUpdate"].as_str(), Some("tool_call" | "tool_call_update")) {
            // S2: strip reserved Patchbay fields on EVERY incoming tool_call / tool_call_update
            // before cache, persistence, and fan-out (permission requests already strip too).
            crate::teams::strip_agent_patchbay_fields(&mut update);
            self.merge_tool_call(&update);
        }
        match update["sessionUpdate"].as_str() {
            Some("config_option_update") => {
                if update["configOptions"].is_array() {
                    let mut cfg = SessionConfig::from_options(&update["configOptions"]);
                    self.config_ids.borrow_mut().update(cfg.ids());
                    self.keep_mode(cfg.modes["currentModeId"].as_str());
                    hide_modes(&mut cfg.modes, self.approvals.hide_modes);
                    self.config.borrow_mut().absorb(&cfg);
                    emit(&self.sink, &self.code_session_id, cfg.event());
                }
            }
            Some("current_mode_update") => {
                self.keep_mode(update["currentModeId"].as_str());
                emit(&self.sink, &self.code_session_id, CodeEvent::Update { update });
            }
            Some("usage_update") => {
                emit(&self.sink, &self.code_session_id, CodeEvent::ContextUsage { update });
            }
            _ => emit(&self.sink, &self.code_session_id, CodeEvent::Update { update }),
        }
    }

    /// A `session/update` the ACP types can't decode (see `wire::reroute`). The UI takes the
    /// kinds it knows as they are, unknown values included; the rest show as a dim line.
    fn raw_update(&self, params: Value) {
        let Some(session_id) = params["sessionId"].as_str() else {
            // No session to check it against: show it in this one rather than drop it unseen.
            tracing::warn!("the agent sent a session/update without a session id");
            let message = "The agent sent an update without a session id".to_owned();
            emit(&self.sink, &self.code_session_id, CodeEvent::Unrecognized { message, raw: params });
            return;
        };
        if self.acp_session.borrow().as_deref().is_some_and(|sid| session_id != sid) {
            return;
        }
        let update = params["update"].clone();
        match unknown_update(&update) {
            None => self.update(session_id, update),
            Some(message) => emit(&self.sink, &self.code_session_id, CodeEvent::Unrecognized { message, raw: update }),
        }
    }
}

/// Why the UI can't show `update` (one ACP couldn't decode), or `None` when it can as is.
fn unknown_update(update: &Value) -> Option<String> {
    let kind = update["sessionUpdate"].as_str().unwrap_or("?");
    match kind {
        "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
            let ty = update["content"]["type"].as_str().unwrap_or("?");
            let shown = ty == "text" || (ty == "image" && kind == "agent_message_chunk");
            (!shown).then(|| format!("The agent sent content Patchbay can't show ({kind}, type \"{ty}\")"))
        }
        "tool_call" | "tool_call_update" if !update["toolCallId"].is_string() => {
            Some(format!("The agent sent a tool call Patchbay can't show ({kind} without an id)"))
        }
        "plan" if !update["entries"].is_array() => Some("The agent sent a plan Patchbay can't show".into()),
        "tool_call" | "tool_call_update" | "plan" | "current_mode_update" | "available_commands_update"
        | "config_option_update" | "usage_update" | "session_info_update" => None,
        // Patchbay's own agent: how its subagents are doing (`patchbay-agent`'s `publish_agents`).
        "subagents_update" if update["agents"].is_array() => None,
        "subagents_update" => Some("The agent sent a subagent list Patchbay can't show".into()),
        // Patchbay's own agent: the state of its `/goal` (`patchbay-agent`'s `goal::announce`).
        "goal_update" => None,
        // Cursor ACP (and Grok): a child session announced on the parent. The UI folds these into
        // the subagent rows; child traffic still streams under its own session id and is dropped.
        "subagent_spawned"
            if update["subagentSessionId"].is_string()
                || update["child_session_id"].is_string()
                || update["subagent_id"].is_string() =>
        {
            None
        }
        "subagent_spawned" => Some("The agent sent a subagent spawn Patchbay can't show (no id)".into()),
        "subagent_state_update"
            if (update["subagentSessionId"].is_string()
                || update["child_session_id"].is_string()
                || update["subagent_id"].is_string())
                && update["state"].is_string() =>
        {
            None
        }
        "subagent_state_update" => {
            Some("The agent sent a subagent state Patchbay can't show".into())
        }
        "subagent_finished"
            if (update["subagentSessionId"].is_string()
                || update["child_session_id"].is_string()
                || update["subagent_id"].is_string())
                && (update["state"].is_string() || update["status"].is_string()) =>
        {
            None
        }
        "subagent_finished" => Some("The agent sent a subagent finish Patchbay can't show".into()),
        _ => Some(format!("The agent sent an update Patchbay doesn't know (\"{kind}\")")),
    }
}

#[async_trait::async_trait(?Send)]
impl acp::Client for UiClient {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        let raw = serde_json::to_value(&args).unwrap_or(Value::Null);
        serde_json::from_value(self.permission(raw).await).map_err(|_| acp::Error::internal_error())
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        self.update(&args.session_id.0, serde_json::to_value(&args.update).unwrap_or(Value::Null));
        Ok(())
    }

    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        let method = args.method.trim_start_matches('_');
        if &*args.method != super::wire::RAW_PERMISSION {
            let raw = serde_json::from_str::<Value>(args.params.get()).unwrap_or(Value::Null);
            // Codex goes on without waiting for this answer, and one that comes after its turn would
            // start a turn no `session/prompt` reports. A cancel starts none.
            if let Some(asked) = questions::codex_async(method, &raw) {
                if (self.unattended)() {
                    self.block("question", json!({ "questions": asked }));
                } else {
                    let message = format!(
                        "Codex asked this and went on without waiting. Answer with a normal message.\n{}",
                        asked.join("\n")
                    );
                    emit(&self.sink, &self.code_session_id, CodeEvent::Notice { message });
                }
                return ext_json(&json!({ "action": "cancel" }));
            }
            if let Some(form) = questions::from_ext(method, &raw) {
                let reply = self.ask(form.clone()).await;
                let body = match reply {
                    Some(r) if method.contains("ask_user_question") => questions::grok_response(&r.answers),
                    Some(r) => questions::elicitation_response(&form, &r.answers),
                    None if method.contains("ask_user_question") => json!({ "outcome": "cancelled" }),
                    None => json!({ "action": "cancel" }),
                };
                return ext_json(&body);
            }
            // A form we can't draw (a URL prompt, an empty schema) must not sit forever.
            if method.contains("elicitation") {
                if (self.unattended)() {
                    self.block("elicitation", json!({ "method": method }));
                }
                return ext_json(&json!({ "action": "cancel" }));
            }
            return Err(acp::Error::method_not_found());
        }
        // A permission request the ACP types can't decode (an unknown option kind, say). The UI
        // shows unknown values as they are (an unknown kind as a plain button); without a tool
        // call or usable options there is nothing to show or choose.
        let raw: Value = serde_json::from_str(args.params.get()).unwrap_or_default();
        let usable = raw["toolCall"]["toolCallId"].is_string()
            && raw["options"].as_array().is_some_and(|o| {
                !o.is_empty() && o.iter().all(|o| o["optionId"].is_string() && o["name"].is_string())
            });
        let resp = if usable {
            self.permission(raw).await
        } else {
            if (self.unattended)() {
                let (tool, args) = blocked_call(&raw["toolCall"]);
                self.block(&tool, args);
            }
            emit(
                &self.sink,
                &self.code_session_id,
                CodeEvent::Unrecognized {
                    message: "The agent asked for a permission Patchbay can't show; it was declined".into(),
                    raw,
                },
            );
            json!({ "outcome": { "outcome": "cancelled" } })
        };
        let resp = serde_json::value::to_raw_value(&resp).map_err(|_| acp::Error::internal_error())?;
        Ok(acp::ExtResponse::new(resp.into()))
    }

    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        let method = args.method.trim_start_matches('_');
        if method == super::wire::RAW_UPDATE {
            if let Ok(v) = serde_json::from_str::<Value>(args.params.get()) {
                self.raw_update(v);
            }
        // `x.ai/session_notification` carries Grok Build's own session updates.
        } else if method == "x.ai/session_notification"
            && let Ok(v) = serde_json::from_str::<Value>(args.params.get())
            && v["update"]["sessionUpdate"] == "session_status"
        {
            emit(
                &self.sink,
                &self.code_session_id,
                CodeEvent::SessionStatus {
                    status: v["update"].clone(),
                },
            );
        }
        Ok(())
    }
}

/// Copy the agent's stdout, rewriting form-elicitation calls onto the extension channel.
fn relay_stdout(stdout: tokio::process::ChildStdout) -> tokio::io::DuplexStream {
    let (client, mut agent_side) = tokio::io::duplex(1024 * 1024);
    tokio::task::spawn_local(async move {
        use tokio::io::AsyncWriteExt;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = questions::rewrite_client_method(&line);
            if agent_side.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if agent_side.write_all(b"\n").await.is_err() {
                break;
            }
        }
    });
    client
}

fn from_json<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).context("build ACP request")
}

/// Start the agent thread. Returns the command sender and the thread handle.
pub fn spawn(spec: SpawnSpec) -> (mpsc::UnboundedSender<AgentCmd>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let cmds = tx.downgrade();
    let sink = spec.sink.clone();
    let csid = spec.code_session_id.clone();
    let thread = std::thread::Builder::new()
        .name(format!("acp-{csid}"))
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    emit(&sink, &csid, CodeEvent::Error { message: e.to_string() });
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let trusting = spec.launch.args.iter().any(|a| a == super::trust::FLAG);
            let cwd = spec.cwd.to_string_lossy().into_owned();
            let result = local.block_on(&rt, run(spec, rx, cmds));
            if let Err(e) = result {
                let mut message = format!("{e:#}");
                if trusting && let Some(plain) = super::trust::unknown_flag_message(&cwd, &message) {
                    message = plain;
                }
                emit(&sink, &csid, CodeEvent::Error { message });
            }
            emit(
                &sink,
                &csid,
                CodeEvent::Status { state: "exited".into(), message: None },
            );
        })
        .expect("spawn ACP thread");
    (tx, thread)
}

async fn run(
    spec: SpawnSpec,
    mut rx: mpsc::UnboundedReceiver<AgentCmd>,
    cmds: mpsc::WeakUnboundedSender<AgentCmd>,
) -> Result<()> {
    let SpawnSpec {
        pin,
        sink,
        code_session_id: csid,
        agent,
        launch,
        cwd,
        data_dir,
        resume,
        pending,
        questions,
        on_session,
        auto_approve,
        permission_mode,
        unattended,
        mcp,
        process_group,
        group_stop_failed,
        stop_requested,
    } = spec;
    let Launch {
        program,
        args,
        mut env,
        mut env_remove,
        ext: mut extensions,
        session_meta,
        initial_model,
        login_hint,
        approvals,
        native,
        scrub_git_env,
        launched_as_worker,
    } = launch;
    // Team worker seat launches only: re-apply scrub (prepare already did + recorded the fact).
    // Other Code sessions keep their env as before (F-E).
    if scrub_git_env {
        crate::code::agents::scrub_git_env(&mut env, &mut env_remove);
    }
    emit(&sink, &csid, CodeEvent::Status { state: "starting".into(), message: None });

    // Patchbay's own agent and Grok Build each name their rewind methods in their own namespace.
    let rewind_ns = if native.is_some() { "patchbay" } else { "x.ai" };
    // Keep the last stderr lines to explain crashes.
    let stderr_tail: Rc<RefCell<Vec<String>>> = Rc::default();
    let (stdin, stdout, mut child): (
        Box<dyn tokio::io::AsyncWrite + Unpin>,
        Box<dyn tokio::io::AsyncRead + Unpin>,
        AgentProc,
    ) = match native {
        Some(start) => {
            let (to_agent, agent_in) = tokio::io::duplex(1 << 20);
            let (agent_out, from_agent) = tokio::io::duplex(1 << 20);
            let (done_tx, done) = tokio::sync::watch::channel(false);
            let agent = start(agent_in, agent_out);
            let task = tokio::task::spawn_local(async move {
                let result = agent.await;
                let _ = done_tx.send(true);
                result
            });
            (Box::new(to_agent), Box::new(from_agent), AgentProc::Native { done, task })
        }
        None => {
            use patchbay_agent::proc::NoWindow;
            #[cfg(test)]
            {
                crate::test_support::isolate_agent_world();
                crate::test_support::gate_launch("agent", &program.to_string_lossy(), &args).map_err(|e| anyhow!(e))?;
            }
            let mut cmd = tokio::process::Command::new(&program);
            cmd.args(&args)
                .current_dir(&cwd)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                // Else Windows opens a console window for the agent that stays as long as it runs.
                .no_window();
            #[cfg(unix)]
            cmd.process_group(0);
            #[cfg(unix)]
            if let Some(pin) = pin {
                // SAFETY: the closure makes only async-signal-safe calls.
                unsafe { cmd.pre_exec(move || super::trust::require_cwd(pin)) };
            }
            #[cfg(test)]
            crate::test_support::isolate_tokio(&mut cmd);
            for k in &env_remove {
                cmd.env_remove(k);
            }
            for (k, v) in &env {
                cmd.env(k, v);
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| {
                    #[cfg(unix)]
                    if pin.is_some() && e.raw_os_error() == Some(libc::ESTALE) {
                        return anyhow!("The folder changed while Cursor was starting, so nothing was trusted. Press Restart to see it again.");
                    }
                    anyhow!(e).context(format!("start agent {}", program.display()))
                })?;
            #[cfg(not(unix))]
            let _ = pin;
            let pgid = child.id();
            process_group.store(pgid.unwrap_or(0), std::sync::atomic::Ordering::SeqCst);
            let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
            let stdout = relay_stdout(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?);
            let stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
            let tail = stderr_tail.clone();
            tokio::task::spawn_local(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "agent_stderr", "{line}");
                    let mut t = tail.borrow_mut();
                    t.push(line);
                    if t.len() > 40 {
                        t.remove(0);
                    }
                }
            });
            (
                Box::new(stdin),
                Box::new(stdout),
                AgentProc::Child { child, pgid },
            )
        }
    };

    let config_ids: Rc<RefCell<ConfigIds>> = Rc::default();
    let config: Rc<RefCell<SessionConfig>> = Rc::default();
    let acp_session: Rc<RefCell<Option<String>>> = Rc::default();
    let mode_now = {
        let (approvals, saved, data_dir, csid) = (approvals.clone(), permission_mode.clone(), data_dir.clone(), csid.clone());
        move || codex_mode_now(&approvals, &saved, &data_dir, &csid)
    };
    let client = UiClient {
        sink: sink.clone(),
        code_session_id: csid.clone(),
        agent: agent.clone(),
        cwd: cwd.clone(),
        data_dir,
        pending: pending.clone(),
        questions: questions.clone(),
        auto_approve,
        permission_mode: permission_mode.clone(),
        unattended: unattended.clone(),
        tool_calls: RefCell::default(),
        replaced_paths: RefCell::default(),
        native_worker: launched_as_worker && agent == "patchbay",
        config_ids: config_ids.clone(),
        config: config.clone(),
        approvals: approvals.clone(),
        cmds,
        acp_session: acp_session.clone(),
    };
    // Through the wire tap: it logs frames when asked, and passes on raw the ones ACP can't decode.
    let (to_agent, from_agent) = super::wire::tap(super::wire::Tap { session: csid.clone(), agent: agent.clone() }, stdin, stdout);
    let (conn, io) = acp::ClientSideConnection::new(
        client,
        to_agent.compat_write(),
        from_agent.compat(),
        |fut| {
            tokio::task::spawn_local(fut);
        },
    );
    let conn = Rc::new(conn);
    let io_task = tokio::task::spawn_local(io);

    // `terminal_output` (the convention Zed uses): command output comes as `_meta.terminal_output`
    // and `terminal_exit` on the tool call. An agent that backgrounds a command sends its
    // `terminal_exit` only when the command ends, which is how the UI knows it still runs.
    // `auth.terminal` (ACP, unstable) and `_meta["terminal-auth"]` (the older convention): the
    // agent may offer sign-in methods that run its login command in a terminal, which Patchbay
    // opens in its terminal pane.
    // `_meta.subagents`: Cursor CLI delivers a background subagent's result only to clients that
    // advertise it, by keeping `session/prompt` open and running a follow-up turn when the
    // subagent ends. Without it the result is queued and never read. It then also streams each
    // subagent under its own session id, which `session_notification` drops. Claude's adapter
    // reads only the top-level `subagents`, so it is unaffected.
    let mut client_caps = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false,
        "auth": { "terminal": true },
        "_meta": { "terminal_output": true, "terminal-auth": true, "subagents": true },
        "elicitation": { "form": {} },
    });
    if extensions.status_line {
        // Ask Grok Build for `session_status` updates (context fill, session token totals).
        client_caps["_meta"]["x.ai/statusLine"] = json!(true);
    }
    if extensions.parameterized_models {
        // Without it Cursor lists one variant per model, so Fast can't be turned off.
        client_caps["_meta"]["parameterizedModelPicker"] = json!(true);
    }
    let init: acp::InitializeRequest = from_json(json!({
        "protocolVersion": 1,
        "clientCapabilities": client_caps,
        "clientInfo": { "name": "patchbay", "version": env!("CARGO_PKG_VERSION") }
    }))?;
    let mut startup_commands = VecDeque::new();
    let init = match wait_during_startup(conn.initialize(init), &mut child, &mut rx, &mut startup_commands).await {
        StartupResult::Ready(Err(e)) => {
            end_commands(&mut rx, &mut startup_commands, "the agent failed during startup");
            let msg = format!("initialize failed: {e}");
            // Only a transport loss (surfaced as Internal error) can mean the child died.
            if i32::from(e.code) != -32603 { return Err(anyhow!(msg)); }
            return Err(startup_failed(msg, &mut child, &stderr_tail).await);
        }
        StartupResult::Ready(Ok(r)) => r,
        StartupResult::Exited(status) => { end_commands(&mut rx, &mut startup_commands, "the agent exited during startup"); return Err(exited(status, &stderr_tail)); }
        StartupResult::Stopped => {
            end_commands(&mut rx, &mut startup_commands, "the agent stopped during startup");
            close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?;
            return Ok(());
        }
        StartupResult::QueueFull => {
            end_commands(&mut rx, &mut startup_commands, "the agent startup command queue is full");
            close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?;
            anyhow::bail!("the agent startup command queue is full")
        }
    };
    let init_resp = init;
    let init_v = Rc::new(serde_json::to_value(&init_resp).unwrap_or_default());
    if let Some(warning) = approvals.follows_approval.then(|| super::agents::codex_version_warning(&init_v)).flatten() {
        tracing::warn!("{warning}");
    }
    let auth_methods = auth_choices(&init_v);
    // A terminal sign-in runs this agent's own login command, built from how it was launched.
    let login_command = |method_id: &str| terminal_auth_command(&init_v, method_id, &program, &args, &env, &env_remove);
    // Grok advertises its builtin slash commands here; other agents only send updates.
    let init_commands = init_v["_meta"]["availableCommands"].clone();
    let capabilities = init_v["agentCapabilities"].clone();
    let can_load = capabilities["loadSession"].as_bool().unwrap_or(false);
    let steer = Steer::of(&init_v, extensions.interject);
    extensions.steering = steer.is_some();
    extensions.force_send = true;
    let (mcp_servers, mcp_skipped) = mcp(&init_v);
    if !mcp_skipped.is_empty() {
        emit(
            &sink,
            &csid,
            CodeEvent::Notice {
                message: format!(
                    "This agent doesn't support these MCP servers' transport: {}",
                    mcp_skipped.join(", ")
                ),
            },
        );
    }

    let cwd_str = cwd.to_string_lossy().into_owned();
    let resume = resume.filter(|_| can_load);
    // A sign-in waiting for the session it was for, so it can say whether it worked.
    let mut signing_in: Option<oneshot::Sender<Result<()>>> = None;
    let (session_id, resp, loaded) = loop {
        let opened = wait_during_startup(open_session(
            &conn,
            &sink,
            &csid,
            resume.as_deref(),
            &cwd_str,
            &mcp_servers,
            &session_meta,
            &agent,
        ), &mut child, &mut rx, &mut startup_commands).await;
        let opened = match opened {
            StartupResult::Ready(opened) => opened,
            StartupResult::Exited(status) => { end_commands(&mut rx, &mut startup_commands, "the agent exited during startup"); return Err(exited(status, &stderr_tail)); }
            StartupResult::Stopped => {
                end_commands(&mut rx, &mut startup_commands, "the agent stopped during startup");
                close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?;
                return Ok(());
            }
            StartupResult::QueueFull => {
                end_commands(&mut rx, &mut startup_commands, "the agent startup command queue is full");
                close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?;
                anyhow::bail!("the agent startup command queue is full")
            }
        };
        let e = match opened {
            Ok(opened) => {
                if let Some(reply) = signing_in.take() {
                    let _ = reply.send(Ok(()));
                }
                break opened;
            }
            Err(OpenError::Other(e)) => {
                end_commands(&mut rx, &mut startup_commands, "the agent failed during startup");
                if let Some(reply) = signing_in.take() {
                    let _ = reply.send(Err(anyhow!("{e:#}")));
                }
                return Err(e);
            }
            Err(OpenError::Auth(e)) => e,
            Err(OpenError::Trust) => {
                end_commands(&mut rx, &mut startup_commands, "the agent failed during startup");
                if let Some(reply) = signing_in.take() {
                    let _ = reply.send(Err(anyhow!("Cursor doesn't trust this folder")));
                }
                let home = super::agents::home_dir();
                let folder = super::trust::resolve(&cwd);
                // Nobody watches a scheduled run, and a start that already had the flag gains
                // nothing from a second one.
                let offer = !args.iter().any(|a| a == super::trust::FLAG)
                    && !unattended()
                    && folder.as_deref().is_some_and(|f| super::trust::offerable(f, home.as_deref()));
                let folder = folder.unwrap_or_else(|| cwd_str.clone());
                if offer {
                    emit(&sink, &csid, CodeEvent::TrustRequired { folder: folder.clone() });
                }
                return Err(anyhow!(super::trust::refusal_message(&folder, offer, home.as_deref())));
            }
        };
        let message = auth_message(&e, &init_v, login_hint, false);
        if auth_methods.is_empty() {
            end_commands(&mut rx, &mut startup_commands, "the agent failed during startup");
            return Err(anyhow!(message));
        }
        if let Some(reply) = signing_in.take() {
            // The agent accepted the sign-in but still refuses the session.
            let _ = reply.send(Err(anyhow!(message.clone())));
        }
        emit(&sink, &csid, CodeEvent::AuthRequired { message, methods: auth_methods.clone() });
        let signed_in = wait_for_sign_in(&conn, &mut rx, &mut child, &stderr_tail, &login_command, approvals.follows_approval).await;
        if !matches!(signed_in, Ok(Some(_))) {
            end_commands(&mut rx, &mut startup_commands, "the agent ended before it was signed in");
        }
        match signed_in? {
            Some(reply) => signing_in = Some(reply),
            None => {
                if let Err(e) = close(io_task, conn, &mut child, true).await {
                    group_stop_failed.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Err(e);
                }
                return Ok(());
            }
        }
    };
    *acp_session.borrow_mut() = Some(session_id.clone());
    on_session(session_id.clone());
    let mut cfg = SessionConfig::from_response(&resp);
    *config_ids.borrow_mut() = cfg.ids();

    // Agents that keep their own model list: reselect the model this session last used.
    let parameterized = extensions.parameterized_models;
    if let Some(want) = &initial_model.as_deref().and_then(|saved| model_to_restore(&cfg.models, saved, parameterized)) {
        let result = wait_during_startup(set_model(&conn, &session_id, &cfg.ids(), want), &mut child, &mut rx, &mut startup_commands).await;
        match result {
            StartupResult::Stopped => { end_commands(&mut rx, &mut startup_commands, "the agent stopped during startup"); close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?; return Ok(()); }
            StartupResult::QueueFull => { end_commands(&mut rx, &mut startup_commands, "the agent startup command queue is full"); close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?; anyhow::bail!("the agent startup command queue is full"); }
            StartupResult::Exited(status) => { end_commands(&mut rx, &mut startup_commands, "the agent exited during startup"); return Err(exited(status, &stderr_tail)); }
            StartupResult::Ready(Ok(Some(updated))) => cfg = merge_config(cfg, updated),
            StartupResult::Ready(Ok(None)) => cfg.models["currentModelId"] = json!(want),
            StartupResult::Ready(Err(e)) => tracing::warn!("could not restore model {want}: {e:#}"),
        }
        *config_ids.borrow_mut() = cfg.ids();
    }

    // Agents with approval policies of their own: start in the one that asks.
    let start_mode = if approvals.follows_approval {
        // Read now, not at launch: the approval mode may have changed while the agent started.
        Some(mode_now().to_owned())
    } else {
        approvals.select_mode.clone()
    };
    let offers = |cfg: &SessionConfig, mode: &str| {
        cfg.modes["availableModes"].as_array().is_some_and(|a| a.iter().any(|m| m["id"].as_str() == Some(mode)))
    };
    const NOT_OFFERED: &str = "It does not offer that mode: update the Codex adapter, then start the session again.";
    let mode_required = approvals.follows_approval || !approvals.start_modes.is_empty();
    if let Some(want) = start_mode.as_ref().filter(|m| {
        let current = cfg.modes["currentModeId"].as_str();
        (current != Some(m.as_str()) || !approvals.start_modes.is_empty())
            && (offers(&cfg, m) || (mode_required && current.is_some()))
    }) {
        let result = wait_during_startup(set_mode(&conn, &session_id, &cfg.ids(), want), &mut child, &mut rx, &mut startup_commands).await;
        match result {
            StartupResult::Stopped => { end_commands(&mut rx, &mut startup_commands, "the agent stopped during startup"); close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?; return Ok(()); }
            StartupResult::QueueFull => { end_commands(&mut rx, &mut startup_commands, "the agent startup command queue is full"); close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?; anyhow::bail!("the agent startup command queue is full"); }
            StartupResult::Exited(status) => { end_commands(&mut rx, &mut startup_commands, "the agent exited during startup"); return Err(exited(status, &stderr_tail)); }
            StartupResult::Ready(Ok(Some(updated))) => cfg = merge_config(cfg, updated),
            StartupResult::Ready(Ok(None)) => cfg.modes["currentModeId"] = json!(want),
            // It would run in a mode the approval mode doesn't allow.
            StartupResult::Ready(Err(e)) if mode_required => {
                end_commands(&mut rx, &mut startup_commands, "the agent failed during startup");
                close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?;
                let advice = if offers(&cfg, want) || !approvals.follows_approval { String::new() } else { format!(". {NOT_OFFERED}") };
                anyhow::bail!("the agent did not take the mode this session's approval mode needs ({want}): {e:#}{advice}");
            }
            StartupResult::Ready(Err(e)) => tracing::warn!("could not select mode {want}: {e:#}"),
        }
        *config_ids.borrow_mut() = cfg.ids();
    }
    // The header shows what the approval mode implies, so a session in another mode must not start.
    if approvals.follows_approval
        && let (Some(want), current) = (start_mode.as_deref(), cfg.modes["currentModeId"].as_str())
        && current != Some(want)
    {
        let state = current.map_or("it did not say which mode it is in".into(), |c| format!("it is in \"{c}\""));
        let advice = if offers(&cfg, want) { "Start the session again." } else { NOT_OFFERED };
        let message = format!(
            "The agent did not switch to its \"{want}\" mode, which this session's approval mode needs ({state}). {advice}"
        );
        end_commands(&mut rx, &mut startup_commands, &message);
        close_at_startup(io_task, conn, &mut child, &group_stop_failed).await.context(message.clone())?;
        anyhow::bail!(message);
    }
    // Still in one of the agent's own approval modes (Claude Code starts in `auto` when the user's
    // settings name no mode): it would act without asking while the UI shows Patchbay's control.
    let refused = match cfg.modes["currentModeId"].as_str() {
        _ if approvals.follows_approval => None,
        Some(m) if approvals.hide_modes.contains(&m) => Some(format!(
            "The agent stayed in its own \"{m}\" mode, which runs things without asking Patchbay, so the session wasn't started. Try again."
        )),
        _ if approvals.start_modes.is_empty() => None,
        Some(m) if approvals.start_modes.contains(&m) => None,
        Some(m) => Some(format!("The agent is in a mode Patchbay doesn't know (\"{m}\"), so the session wasn't started. Try again.")),
        None => Some("The agent didn't say which mode it is in, so the session wasn't started. Try again.".to_owned()),
    };
    if let Some(message) = refused {
        end_commands(&mut rx, &mut startup_commands, "the agent could not be put in the mode that asks");
        close_at_startup(io_task, conn, &mut child, &group_stop_failed).await?;
        anyhow::bail!(message);
    }
    hide_modes(&mut cfg.modes, approvals.hide_modes);

    emit(
        &sink,
        &csid,
        CodeEvent::SessionReady {
            acp_session_id: session_id.clone(),
            models: cfg.models.clone(),
            modes: cfg.modes.clone(),
            loaded,
            capabilities,
            agent_info: init_v["agentInfo"].clone(),
            config_options: cfg.extra.clone(),
            extensions,
            approval_gaps: if approvals.follows_approval {
                super::agents::codex_gaps_for(
                    permission_mode().as_deref(),
                    approvals.dispatched_worker,
                    approvals.session_cwd.as_deref(),
                )
            } else {
                approvals.gaps
            },
        },
    );
    if init_commands.is_array() {
        emit(
            &sink,
            &csid,
            CodeEvent::Update {
                update: json!({ "sessionUpdate": "available_commands_update", "availableCommands": init_commands }),
            },
        );
    }
    emit(&sink, &csid, CodeEvent::Status { state: "ready".into(), message: None });
    // Only now: a window takes anything before `SessionReady` for a replay of the conversation,
    // and drops the turns it had saved.
    if parameterized
        && let Some(message) = initial_model.as_deref().and_then(|saved| model_not_restored(&cfg.models, saved))
    {
        emit(&sink, &csid, CodeEvent::Notice { message });
    }
    *config.borrow_mut() = cfg;

    let drop_questions = |questions: &PendingQuestions| {
        let mut map = questions.lock().unwrap();
        map.retain(|_, (session, _)| session != &csid);
    };
    let cancel_pending = |pending: &PendingPermissions| {
        let mut map = pending.lock().unwrap();
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, p)| p.session_id == csid || p.target_session_id.as_deref() == Some(&csid))
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            if let Some(PendingPermission { tx, .. }) = map.remove(&id) {
                let _ = tx.send(None);
            }
        }
    };
    // After `set_config_option`, the agent returns every option; show the new state.
    let apply_config = |options: Value| {
        if !options.is_array() {
            return;
        }
        let mut cfg = SessionConfig::from_options(&options);
        config_ids.borrow_mut().update(cfg.ids());
        hide_modes(&mut cfg.modes, approvals.hide_modes);
        config.borrow_mut().absorb(&cfg);
        emit(&sink, &csid, cfg.event());
    };
    // A legacy `session/set_model` or `session/set_mode` answers with nothing. Without an
    // event, a window attaching later (a phone, a reloaded window) replays `sessionReady`
    // and shows the model or mode the session started with.
    let apply_legacy = |change: &dyn Fn(&mut SessionConfig)| {
        let mut cfg = config.borrow_mut();
        change(&mut cfg);
        emit(&sink, &csid, cfg.event());
    };
    // A prompt was refused for want of a sign-in (`AuthRequired` sent), and whether a sign-in
    // for it is running now.
    let auth_lost: Rc<std::cell::Cell<bool>> = Rc::default();
    let signing_in: Rc<std::cell::Cell<bool>> = Rc::default();

    // One turn at a time: a prompt sent mid-turn is steered in or queued here, never sent as a
    // second `session/prompt` (agents cancel, refuse or garble those).
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<bool>();
    // The steered message, its reply, the agent's answer, and `forces` when it was sent.
    type SteerReply = (UserMessage, Option<oneshot::Sender<Result<Delivery>>>, Result<Value>, u64);
    let (steered_tx, mut steered_rx) = mpsc::unbounded_channel::<SteerReply>();
    let turns = TurnCtx {
        conn: conn.clone(),
        sink: sink.clone(),
        csid: csid.clone(),
        session_id: session_id.clone(),
        init_v: init_v.clone(),
        auth_methods: auth_methods.clone(),
        auth_lost: auth_lost.clone(),
        login_hint,
        // The start failed above unless the agent is in `start_mode`.
        mode_sync: approvals
            .follows_approval
            .then(|| Rc::new(ModeSync::new(approvals.select_mode.clone(), start_mode.clone(), Box::new(mode_now.clone()), loaded))),
        done: done_tx,
    };
    let mut running = false;
    let mut queue = Queue::new();
    // A forced send cancelled the running turn: the front of the queue goes when it returns.
    let mut forcing = false;
    // How many turns a forced send has cancelled. A steer sent before the latest one went into
    // a cancelled turn, whatever the agent answers.
    let mut forces: u64 = 0;
    // Messages steered into the running turn, for "Send now" on one the agent hasn't read yet.
    // Cleared when the turn ends.
    let mut steered_in: std::collections::HashMap<String, UserMessage> = Default::default();
    // Steered messages "Send now" has since moved to the queue: their late replies don't count.
    let mut sent_now: std::collections::HashSet<String> = Default::default();
    // Steered messages the user took back (✕ on the waiting bubble) before the agent answered
    // the steer: they go nowhere, whatever that answer says. Cleared when the reply arrives.
    let mut retracted: std::collections::HashSet<String> = Default::default();
    // Armed while a forced send waits on its cancel: an agent that ignores the cancel gets a
    // notice instead of a silent wait. The message still goes when the turn ends.
    let force_wait = tokio::time::sleep(FORCE_PATIENCE);
    tokio::pin!(force_wait);
    let mut force_armed = false;
    // Whether the agent gets a moment to flush when the loop ends; not one that has stopped answering.
    let mut graceful = true;
    // Whether the running turn began, or was, in a looser mode than one applied during it: Codex
    // takes a mode from its next turn on.
    let mut loose_turn = false;
    // The mode the agent was last put back from, and how many more reports of that same switch wait
    // in `startup_commands`. Each is still acted on, but the user is told once.
    let mut put_back = (String::new(), 0usize);
    // Codex: the mode applied last, `None` when it reported none.
    let mut applied = start_mode.filter(|m| config.borrow().modes["currentModeId"].as_str() == Some(m.as_str()));

    // Steers the agent has not answered. A refusal can still queue the message, also after its turn ended.
    let mut unanswered_steers = 0usize;

    loop {
        tokio::select! {
            // A turn that has ended is seen before any command: a forced send then starts a turn
            // instead of cancelling one that is already over.
            biased;
            status = child.wait() => {
                end_commands(&mut rx, &mut startup_commands, "the agent crashed");
                drop_queue(&turns, &mut queue, "the agent crashed");
                return Err(exited(status, &stderr_tail));
            }
            Some(go_on) = done_rx.recv() => {
                running = false;
                loose_turn = false;
                force_armed = false;
                steered_in.clear();
                let forced = std::mem::take(&mut forcing) && !auth_lost.get();
                if !go_on && !forced {
                    // pb-20261107-30: own prompts go back to the composer; agent-origin
                    // entries KEEP their place (visible in the queue list, delivered by a
                    // later turn, never auto-started from this branch).
                    let own: Vec<String> = queue
                        .iter()
                        .filter(|(_, m)| !is_agent_message_origin(&m.origin))
                        .map(|(_, m)| m.id.clone())
                        .collect();
                    queue.retain(|(_, m)| is_agent_message_origin(&m.origin));
                    if !own.is_empty() {
                        emit(&sink, &csid, CodeEvent::Unqueued { prompt_ids: own, restore: true });
                    }
                } else {
                    // One that is refused must not hold up those behind it.
                    while let Some((_, next)) = queue.pop_front() {
                        match start_turn(&turns, next.clone()) {
                            Ok(_) => { running = true; break }
                            Err(e) => turn_refused(&turns, next, &e),
                        }
                    }
                }
            }
            Some((msg, reply, resp, sent_at)) = steered_rx.recv() => {
                unanswered_steers -= 1;
                // Taken back by the user: the agent's answer decides nothing, it goes nowhere.
                if retracted.remove(&msg.id) {
                    answer(reply, Ok(Delivery::Steered));
                    continue;
                }
                // "Send now" took it from the turn: it is queued, whatever the agent answers.
                if sent_now.remove(&msg.id) {
                    answer(reply, Ok(Delivery::Queued));
                    continue;
                }
                let outcome = resp.map(|v| steer_outcome(&v)).unwrap_or_else(|e| {
                    tracing::warn!("steering failed, queueing the message instead: {e:#}");
                    Steered::No
                });
                // A forced send cancelled the turn it went into: it goes again, right after the
                // forced prompts.
                let cut_off = forcing || sent_at != forces;
                if cut_off || !matches!(outcome, Steered::Yes) {
                    steered_in.remove(&msg.id);
                }
                // Shown as steered already; a queued or sent event moves it where it went.
                let r = match outcome {
                    Steered::Yes if !cut_off => Ok(Delivery::Steered),
                    _ if running && cut_off => Ok(enqueue(&turns, &mut queue, Rank::Rescued, msg)),
                    _ if running => Ok(enqueue(&turns, &mut queue, Rank::Normal, msg)),
                    _ => match start_turn(&turns, msg.clone()) {
                        Ok(sent) => { running = true; Ok(sent) }
                        // Like one refused after it waited: queued, so that the window can hand it
                        // back, and reported by `turn_refused` alone, not by the reply too.
                        Err(e) => {
                            emit(&sink, &csid, msg.event(Delivery::Queued));
                            turn_refused(&turns, msg, &e);
                            Ok(Delivery::Queued)
                        }
                    },
                };
                answer(reply, r);
            }
            () = &mut force_wait, if force_armed => {
                force_armed = false;
                let secs = FORCE_PATIENCE.as_secs();
                let message = format!(
                    "The agent hasn't stopped its turn after {secs} seconds. Your message goes when it does; Stop drops it."
                );
                emit(&sink, &csid, CodeEvent::Notice { message });
            }
            cmd = async {
                next_startup_or_command(&mut rx, &mut startup_commands, &stop_requested).await
            } => {
                let Some(cmd) = cmd else {
                    drop_queue(&turns, &mut queue, "the agent was stopped");
                    break;
                };
                // A forced send steers instead of cancelling where `session/cancel` would kill a
                // running shell command (`force_steers`).
                let force_steers = extensions.force_steers && steer == Some(Steer::Acp) && running && !forcing;
                let background_tools = |conn: &Rc<acp::ClientSideConnection>| {
                    if force_steers && extensions.background_tools {
                        stop_job(conn, "patchbay/background_tools", json!({ "sessionId": session_id }));
                    }
                };
                let cmd = match cmd {
                    AgentCmd::Prompt { msg, force: true, reply } if force_steers => {
                        background_tools(&conn);
                        AgentCmd::Prompt { msg, force: false, reply }
                    }
                    // A Codex command that has to wait for the mode queues; the turn is not cancelled for it.
                    AgentCmd::Prompt { msg, force: true, reply } if running && turns.refuse(&msg).is_some() => {
                        AgentCmd::Prompt { msg, force: false, reply }
                    }
                    other => other,
                };
                match cmd {
                    AgentCmd::Prompt { msg, force: true, reply } => {
                        if !running {
                            answer(reply, start_turn(&turns, msg).inspect(|_| running = true));
                        } else {
                            // Never steered: the user wants this turn over. The cancelled turn's
                            // output stays in the transcript. Forced sends go in the order sent.
                            answer(reply, Ok(enqueue(&turns, &mut queue, Rank::Forced, msg)));
                            if !forcing {
                                cancel_pending(&pending);
                                cancel_turn(&conn, &session_id);
                                forcing = true;
                                forces += 1;
                                force_wait.as_mut().reset(tokio::time::Instant::now() + FORCE_PATIENCE);
                                force_armed = true;
                            }
                        }
                    }
                    AgentCmd::Prompt { msg, force: false, reply } => {
                        if !running {
                            answer(reply, start_turn(&turns, msg).inspect(|_| running = true));
                        } else if let Some((method, params)) =
                            // A Codex command that has to wait for the mode goes behind this turn.
                            steer.filter(|_| !forcing && turns.refuse(&msg).is_none()).and_then(|s| s.request(&session_id, &msg.blocks))
                        {
                            // Shown at once, ahead of the agent's answer to it. The agent's reply
                            // comes on `steered_rx`, so the loop goes on meanwhile. Not while a
                            // forced send is cancelling the turn: it would go down with it.
                            emit(&sink, &csid, msg.event(Delivery::Steered));
                            steered_in.insert(msg.id.clone(), msg.clone());
                            let (conn, steered, sent_at) = (conn.clone(), steered_tx.clone(), forces);
                            unanswered_steers += 1;
                            tokio::task::spawn_local(async move {
                                let mut reply = reply;
                                let mut request = std::pin::pin!(ext(&conn, method, params));
                                // A limit on the agent's acknowledgement only: the turn goes on, nothing is cancelled.
                                let resp = match tokio::time::timeout(STEER_ACK_WAIT, &mut request).await {
                                    Ok(resp) => resp,
                                    Err(_) => {
                                        // Already shown as steered: the sender, who holds the session's admission
                                        // lock, is answered now. A late refusal still queues the message.
                                        answer(reply.take(), Ok(Delivery::Steered));
                                        request.await
                                    }
                                };
                                let _ = steered.send((msg, reply, resp, sent_at));
                            });
                        } else {
                            answer(reply, Ok(enqueue(&turns, &mut queue, Rank::Normal, msg)));
                        }
                    }
                    AgentCmd::Unqueue { prompt_id, reply } => {
                        let mut removed_peer = false;
                        if let Some(i) = queue.iter().position(|(_, m)| m.id == prompt_id) {
                            removed_peer = is_agent_message_origin(&queue[i].1.origin);
                            queue.remove(i);
                            emit(&sink, &csid, CodeEvent::Unqueued { prompt_ids: vec![prompt_id], restore: false });
                        } else if let Some(msg) = steered_in.remove(&prompt_id) {
                            // Steered into the running turn and not taken yet: take it back.
                            // The steer has already gone to the agent, so its late reply is
                            // dropped here instead of coming back as a queued message.
                            removed_peer = is_agent_message_origin(&msg.origin);
                            retracted.insert(prompt_id.clone());
                            emit(&sink, &csid, CodeEvent::Unqueued { prompt_ids: vec![prompt_id], restore: false });
                        }
                        if let Some(reply) = reply {
                            let _ = reply.send(removed_peer);
                        }
                    }
                    AgentCmd::DrainQueuedAgent { reply } => {
                        let drained: Vec<QueuedAgentMessage> = queue
                            .iter()
                            .filter(|(_, m)| is_agent_message_origin(&m.origin))
                            .map(|(rank, m)| QueuedAgentMessage {
                                message_id: m.id.clone(),
                                preview: agent_message_preview(&m.text),
                                origin: m.origin.clone(),
                            })
                            .collect();
                        if !drained.is_empty() {
                            let ids: Vec<String> = drained.iter().map(|d| d.message_id.clone()).collect();
                            queue.retain(|(_, m)| !is_agent_message_origin(&m.origin));
                            emit(&sink, &csid, CodeEvent::Unqueued { prompt_ids: ids, restore: false });
                        }
                        let _ = reply.send(drained);
                    }
                    AgentCmd::ListQueuedAgent { reply } => {
                        let list = queue
                            .iter()
                            .filter(|(_, m)| is_agent_message_origin(&m.origin))
                            .map(|(_, m)| QueuedAgentMessage {
                                message_id: m.id.clone(),
                                preview: agent_message_preview(&m.text),
                                origin: m.origin.clone(),
                            })
                            .collect();
                        let _ = reply.send(Ok(list));
                    }
                    AgentCmd::AcceptQueuedAgent { prompt_id, reply } => {
                        let found = queue.iter().position(|(_, m)| m.id == prompt_id);
                        let r = match found {
                            Some(i) if is_agent_message_origin(&queue[i].1.origin) => {
                                let (_, msg) = queue.remove(i).expect("found above");
                                emit(
                                    &sink,
                                    &csid,
                                    CodeEvent::Unqueued {
                                        prompt_ids: vec![prompt_id],
                                        restore: false,
                                    },
                                );
                                Ok(msg.text)
                            }
                            Some(_) => Err(anyhow!(
                                "that queued prompt is not a peer agent message"
                            )),
                            None => Err(anyhow!("no queued peer agent message with that id")),
                        };
                        let _ = reply.send(r);
                    }
                    AgentCmd::SendNow { prompt_id, reply } => {
                        let queued_at = queue.iter().position(|(_, m)| m.id == prompt_id);
                        if queued_at.is_none() && !steered_in.contains_key(&prompt_id) {
                            answer(reply, Err(anyhow!("that message is no longer waiting to be sent")));
                            continue;
                        }
                        let waiting = queued_at.map(|i| &queue[i].1).or_else(|| steered_in.get(&prompt_id));
                        if running && waiting.is_some_and(|m| turns.refuse(m).is_some()) {
                            answer(reply, Err(anyhow!("that message has to wait for the agent's next turn")));
                            continue;
                        }
                        if force_steers {
                            // Nothing is cancelled: a steered message stays steered, until the
                            // shell command it waits on ends or is in the background. A queued
                            // one is steered in now.
                            let Some(i) = queued_at else {
                                // It went into the running turn when it was sent, and these
                                // hosts steer rather than cancel, so there is nothing to stop
                                // and nothing to send again.
                                answer(reply, Err(anyhow!(
                                    "that message is already in the running turn; wait for the agent to take it, or stop the turn"
                                )));
                                continue;
                            };
                            background_tools(&conn);
                            let (rank, msg) = queue.remove(i).expect("found above");
                            let Some((method, params)) = steer.and_then(|s| s.request(&session_id, &msg.blocks)) else {
                                queue.insert(i, (rank, msg));
                                answer(reply, Err(anyhow!("that message has to wait for the agent's next turn")));
                                continue;
                            };
                            emit(&sink, &csid, msg.event(Delivery::Steered));
                            steered_in.insert(msg.id.clone(), msg.clone());
                            let (conn, steered, sent_at) = (conn.clone(), steered_tx.clone(), forces);
                            unanswered_steers += 1;
                            tokio::task::spawn_local(async move {
                                let resp = ext(&conn, method, params).await;
                                let _ = steered.send((msg, None, resp, sent_at));
                            });
                            answer(reply, Ok(()));
                            continue;
                        }
                        let (rank, i, msg) = if let Some(i) = queue.iter().position(|(_, m)| m.id == prompt_id) {
                            let (rank, msg) = queue.remove(i).expect("found above");
                            (rank, i, msg)
                        } else if let Some(msg) = steered_in.remove(&prompt_id).filter(|_| running) {
                            // Steered into the running turn and not read yet: it moves to the
                            // queue, and the agent's reply to the steer no longer counts.
                            sent_now.insert(prompt_id);
                            emit(&sink, &csid, msg.event(Delivery::Queued));
                            (Rank::Normal, 0, msg)
                        } else {
                            answer(reply, Err(anyhow!("that message is no longer waiting to be sent")));
                            continue;
                        };
                        if running {
                            // Already forced: it keeps its place among the others.
                            match rank {
                                Rank::Forced => queue.insert(i, (rank, msg)),
                                _ => hold(&mut queue, Rank::Forced, msg),
                            }
                            if !forcing {
                                cancel_pending(&pending);
                                cancel_turn(&conn, &session_id);
                                forcing = true;
                                forces += 1;
                                force_wait.as_mut().reset(tokio::time::Instant::now() + FORCE_PATIENCE);
                                force_armed = true;
                            }
                        } else {
                            match start_turn(&turns, msg.clone()) {
                                Ok(_) => running = true,
                                Err(e) => turn_refused(&turns, msg, &e),
                            }
                        }
                        answer(reply, Ok(()));
                    }
                    AgentCmd::Cancel => {
                        cancel_pending(&pending);
                        // pb-20261107-30: a Stop KEEPS the queue. Agent-origin entries stay
                        // visible and are delivered by a later turn; own prompts are handed
                        // back to the composer when the cancelled turn reports done (the
                        // `!go_on` branch below), never auto-started right after the Stop.
                        forcing = false;
                        force_armed = false;
                        cancel_turn(&conn, &session_id);
                    }
                    AgentCmd::CancelTool { tool_call_id } => {
                        if extensions.cancel_tool {
                            stop_job(&conn, "patchbay/cancel_tool", json!({ "sessionId": session_id, "toolCallId": tool_call_id }));
                        }
                    }
                    AgentCmd::KillShell { shell_id } => {
                        if extensions.cancel_tool {
                            stop_job(&conn, "patchbay/kill_shell", json!({ "sessionId": session_id, "shellId": shell_id }));
                        }
                    }
                    // Checked here, in the loop that owns the turn, the queue and the steers, so no prompt can slip
                    // in between the check and the switch.
                    AgentCmd::SetModel { reply, exclusive: true, .. } if running || !queue.is_empty() || !steered_in.is_empty() || unanswered_steers > 0 => {
                        let _ = reply.send(Err(anyhow!(crate::chatgpt_fence::BUSY)));
                    }
                    AgentCmd::SetModel { model_id, reply, .. } => {
                        let ids = config_ids.borrow().clone();
                        let r = set_model(&conn, &session_id, &ids, &model_id).await;
                        let _ = reply.send(r.map(|updated| match updated {
                            Some(options) => apply_config(options),
                            None => apply_legacy(&|cfg| cfg.models["currentModelId"] = json!(model_id)),
                        }));
                    }
                    AgentCmd::SetMode { mode_id, left, reply } => {
                        let follows = approvals.follows_approval;
                        let mode_id = if follows { mode_now().to_owned() } else { mode_id };
                        let asking = follows && mode_id == super::agents::CODEX_ASKING_MODE;
                        let repeated = put_back.1 > 0 && left.as_deref() == Some(put_back.0.as_str());
                        if repeated {
                            put_back.1 -= 1;
                        }
                        let ids = config_ids.borrow().clone();
                        if let Some(m) = &turns.mode_sync {
                            m.changing();
                        }
                        let mut silent = false;
                        let change = async {
                            let change = async {
                                match set_mode(&conn, &session_id, &ids, &mode_id).await {
                                    // Not an answer: the wait around this sees the agent's exit, or the limit ends it.
                                    Err(e) if matches!(e.downcast_ref(), Some(ChangeError::Disconnected(_))) => std::future::pending().await,
                                    r => r,
                                }
                            };
                            let limit = if left.is_none() { MODE_WAIT } else { PUT_BACK_WAIT };
                            let updated = tokio::time::timeout(limit, change).await.map_err(|_| {
                                silent = true;
                                anyhow!("it did not answer")
                            })??;
                            let unnamed = updated.as_ref().is_some_and(|o| SessionConfig::from_options(o).modes["currentModeId"].is_null());
                            match mode_not_taken(&mode_id, updated.as_ref()) {
                                Some(why) if follows || left.is_some() || unnamed => {
                                    // It may be in a looser mode than the one applied last.
                                    applied = None;
                                    Err(if unnamed { anyhow!(why) } else { ChangeError::Refused(why).into() })
                                }
                                _ => Ok(updated),
                            }
                        };
                        // A stop is seen while the agent has not answered, and a cancel reaches it at once:
                        // it may answer only when its turn ends. The cancel is buffered too, so that it
                        // still covers a prompt sent before it.
                        let on_command = |cmd: &AgentCmd| {
                            if matches!(cmd, AgentCmd::Cancel) {
                                cancel_pending(&pending);
                                forcing = false;
                                force_armed = false;
                                cancel_turn(&conn, &session_id);
                            }
                        };
                        let r = match wait_with_commands(change, &mut child, &mut rx, &mut startup_commands, on_command).await {
                            StartupResult::Ready(r) => r,
                            StartupResult::Exited(status) => {
                                end_commands(&mut rx, &mut startup_commands, "the agent crashed");
                                let _ = reply.send(Err(anyhow!("the agent crashed")));
                                drop_queue(&turns, &mut queue, "the agent crashed");
                                return Err(exited(status, &stderr_tail));
                            }
                            stopped @ (StartupResult::Stopped | StartupResult::QueueFull) => {
                                end_commands(&mut rx, &mut startup_commands, "the agent was stopped");
                                if matches!(stopped, StartupResult::QueueFull) {
                                    let message = "Patchbay stopped the agent: too many commands were waiting for it to answer a mode change.";
                                    emit(&sink, &csid, CodeEvent::Error { message: message.into() });
                                }
                                let _ = reply.send(Err(anyhow!("the agent was stopped")));
                                drop_queue(&turns, &mut queue, "the agent was stopped");
                                graceful = false;
                                break;
                            }
                        };
                        // Whether it took the mode can't be known, so it may not go on.
                        if silent && left.is_none() {
                            end_commands(&mut rx, &mut startup_commands, "the agent was stopped");
                            let secs = MODE_WAIT.as_secs();
                            let message = format!("Patchbay stopped the agent: it did not answer a change to its \"{mode_id}\" mode within {secs} seconds.");
                            emit(&sink, &csid, CodeEvent::Error { message });
                            let _ = reply.send(r.map(|_| false));
                            drop_queue(&turns, &mut queue, "the agent was stopped");
                            graceful = false;
                            break;
                        }
                        let r = r.map(|updated| {
                            turns.mode_changed(&mode_id);
                            match updated {
                                Some(options) => apply_config(options),
                                None => apply_legacy(&|cfg| cfg.modes["currentModeId"] = json!(mode_id)),
                            }
                            if running && applied.as_deref() != Some(super::agents::CODEX_ASKING_MODE) {
                                loose_turn = true;
                            }
                            applied = Some(mode_id.clone());
                            running && asking && loose_turn
                        });
                        match (reply.send(r), left) {
                            (Err(Ok(_)), Some(_)) if repeated => {}
                            (Err(Ok(_)), Some(was)) if was != mode_id => {
                                emit(&sink, &csid, CodeEvent::Notice {
                                    message: format!(
                                        "The agent switched to its \"{was}\" mode; Patchbay switched it back. This session's approval mode decides what runs without asking."
                                    ),
                                });
                                let same = |c: &&AgentCmd| matches!(c, AgentCmd::SetMode { left: Some(l), .. } if *l == was);
                                let waiting = startup_commands.iter().filter(same).count();
                                put_back = (was, waiting);
                            }
                            // Refused with nobody left to act on it (`keep_mode` doesn't wait for the
                            // answer): the agent can't go on in a mode looser than the saved one.
                            (Err(Err(e)), left) if asking || left.as_deref().is_some_and(|l| l != super::agents::CODEX_ASKING_MODE) => {
                                let why = match &left {
                                    Some(was) => format!("it switched to its \"{was}\" mode and could not be switched back"),
                                    None => "it did not take the mode this session's approval mode needs".to_owned(),
                                };
                                end_commands(&mut rx, &mut startup_commands, "the agent was stopped");
                                emit(&sink, &csid, CodeEvent::Error { message: format!("Patchbay stopped the agent: {why}: {e:#}") });
                                drop_queue(&turns, &mut queue, "the agent was stopped");
                                graceful = left.is_none();
                                break;
                            }
                            // It stays in the mode that asks more, which is safe.
                            (Err(Err(e)), Some(was)) => emit(&sink, &csid, CodeEvent::Notice {
                                message: format!("The agent switched to its \"{was}\" mode and Patchbay could not switch it back: {e:#}"),
                            }),
                            _ => {}
                        }
                    }
                    AgentCmd::SetConfigOption { config_id, value, reply } => {
                        // The mode option is the one `SetMode` also reaches, and callers (the UI, a
                        // mesh peer, a phone) may not pick the agent's own approval modes with it.
                        let is_mode = config_ids.borrow().mode.as_deref() == Some(config_id.as_str());
                        let refused =
                            is_mode.then(|| approvals.refuse_mode(&value, mode_now())).flatten();
                        if let Some(m) = turns.mode_sync.as_ref().filter(|_| is_mode && refused.is_none()) {
                            m.changing();
                        }
                        let r = match refused {
                            Some(why) => {
                                tracing::warn!("refused setting {config_id} to {value} on session {csid}: {why}");
                                Err(anyhow!(why))
                            }
                            None => set_config_option(&conn, &session_id, &config_id, &value).await.and_then(|options| {
                                if is_mode && approvals.follows_approval {
                                    if let Some(why) = mode_not_taken(&value, Some(&options)) {
                                        return Err(anyhow!(why));
                                    }
                                    turns.mode_changed(&value);
                                }
                                apply_config(options);
                                Ok(())
                            }),
                        };
                        let _ = reply.send(r);
                    }
                    AgentCmd::Rewind { ordinal, preview, revert_files, reply } => {
                        let r = if extensions.rewind {
                            rewind(&conn, rewind_ns, &session_id, ordinal, &preview, revert_files).await
                        } else {
                            Err(anyhow!("this agent can't rewind a session"))
                        };
                        let _ = reply.send(r);
                    }
                    AgentCmd::Fork { ordinal, preview, reply } => {
                        let r = if extensions.fork {
                            fork(&conn, &session_id, ordinal, &preview).await
                        } else {
                            Err(anyhow!("this agent can't fork a session"))
                        };
                        let _ = reply.send(r);
                    }
                    AgentCmd::Authenticate { reply, .. } if !auth_lost.get() => {
                        let _ = reply.send(Err(anyhow!("the agent is already signed in")));
                    }
                    AgentCmd::Authenticate { reply, .. } if signing_in.get() => {
                        let _ = reply.send(Err(anyhow!("a sign-in is already in progress")));
                    }
                    // The session already exists, so a sign-in only has to succeed. A browser
                    // sign-in can take minutes, so it runs beside the loop.
                    AgentCmd::Authenticate { method_id, api_key, reply } => {
                        signing_in.set(true);
                        let (conn, sink, csid) = (conn.clone(), sink.clone(), csid.clone());
                        let (auth_lost, signing_in) = (auth_lost.clone(), signing_in.clone());
                        tokio::task::spawn_local(async move {
                            let r = authenticate(&conn, &method_id, api_key.as_deref()).await;
                            signing_in.set(false);
                            if r.is_ok() {
                                auth_lost.set(false);
                                emit(&sink, &csid, CodeEvent::AuthResolved);
                                emit(&sink, &csid, CodeEvent::Notice { message: "Signed in. Send your message again.".into() });
                            }
                            let _ = reply.send(r);
                        });
                    }
                    AgentCmd::TerminalAuth { method_id, reply } => {
                        let _ = reply.send(login_command(&method_id));
                    }
                    AgentCmd::Shutdown => {
                        drop_queue(&turns, &mut queue, "the agent was stopped");
                        break;
                    }
                }
            }
        }
    }
    cancel_pending(&pending);
    drop_questions(&questions);
    if let Err(e) = close(io_task, conn, &mut child, graceful).await {
        group_stop_failed.store(true, std::sync::atomic::Ordering::SeqCst);
        return Err(e);
    }
    Ok(())
}

enum StartupResult<T> {
    Ready(T),
    Exited(std::io::Result<String>),
    Stopped,
    QueueFull,
}

/// Every startup RPC that can wait on the child uses this helper, and a mode change in the command
/// loop uses `wait_with_commands` below. Shutdown wins over queued commands; buffered commands are
/// delivered only after SessionReady (or, from the loop, after the mode change).
async fn wait_during_startup<T, F>(
    future: F,
    child: &mut AgentProc,
    rx: &mut mpsc::UnboundedReceiver<AgentCmd>,
    queued: &mut VecDeque<AgentCmd>,
) -> StartupResult<T>
where
    F: std::future::Future<Output = T>,
{
    wait_with_commands(future, child, rx, queued, |_| {}).await
}

/// `wait_during_startup` that shows each command to `on_command` before it is buffered.
async fn wait_with_commands<T, F>(
    future: F,
    child: &mut AgentProc,
    rx: &mut mpsc::UnboundedReceiver<AgentCmd>,
    queued: &mut VecDeque<AgentCmd>,
    mut on_command: impl FnMut(&AgentCmd),
) -> StartupResult<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            command = rx.recv() => match command {
                None | Some(AgentCmd::Shutdown) => return StartupResult::Stopped,
                Some(command) => {
                    on_command(&command);
                    if !buffer_startup_command(queued, command) { return StartupResult::QueueFull; }
                }
            },
            status = child.wait() => return StartupResult::Exited(status),
            result = &mut future => return StartupResult::Ready(result),
        }
    }
}

/// The agent is ending: refuse what is buffered for it. The channel is closed first, so whoever gets
/// one of these answers finds the agent ending (`CodeManager::is_running`), not one that goes on.
fn end_commands(rx: &mut mpsc::UnboundedReceiver<AgentCmd>, queued: &mut VecDeque<AgentCmd>, reason: &str) {
    rx.close();
    reject_startup_queue(queued, reason);
}

fn reject_startup_queue(queue: &mut VecDeque<AgentCmd>, reason: &str) {
    while let Some(command) = queue.pop_front() { reject_startup_command(command, reason); }
}

fn reject_startup_command(command: AgentCmd, reason: &str) {
    match command {
        AgentCmd::Prompt { reply, .. } => answer(reply, Err(anyhow!(reason.to_owned()))),
        AgentCmd::SetMode { reply, .. } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::SetModel { reply, .. } | AgentCmd::SetConfigOption { reply, .. } | AgentCmd::Rewind { reply, .. } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::Fork { reply, .. } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::Authenticate { reply, .. } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::TerminalAuth { reply, .. } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::ListQueuedAgent { reply } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::AcceptQueuedAgent { reply, .. } => { let _ = reply.send(Err(anyhow!(reason.to_owned()))); }
        AgentCmd::DrainQueuedAgent { reply } => { let _ = reply.send(Vec::new()); }
        AgentCmd::Unqueue { reply, .. } => { if let Some(reply) = reply { let _ = reply.send(false); } }
        AgentCmd::SendNow { reply, .. } => { if let Some(reply) = reply { let _ = reply.send(Err(anyhow!(reason.to_owned()))); } }
        AgentCmd::Cancel | AgentCmd::CancelTool { .. } | AgentCmd::KillShell { .. } | AgentCmd::Shutdown => {}
    }
}

/// `false`: that is one too many. It is in the queue, unanswered, for the caller to refuse.
fn buffer_startup_command(queue: &mut VecDeque<AgentCmd>, command: AgentCmd) -> bool {
    queue.push_back(command);
    queue.len() <= STARTUP_COMMAND_QUEUE_LIMIT
}

async fn next_startup_or_command(
    rx: &mut mpsc::UnboundedReceiver<AgentCmd>,
    queued: &mut VecDeque<AgentCmd>,
    stop_requested: &std::sync::atomic::AtomicBool,
) -> Option<AgentCmd> {
    if !queued.is_empty() {
        match drain_startup_commands(rx, queued) {
            StartupDrain::Ready => {}
            StartupDrain::Shutdown => return Some(AgentCmd::Shutdown),
            StartupDrain::Disconnected => return None,
        }
        if let Some(command) = take_buffered_startup_command(queued, stop_requested) {
            return Some(command);
        }
    }
    match rx.recv().await {
        Some(AgentCmd::Shutdown) => {
            reject_startup_queue(queued, "the agent was stopped");
            Some(AgentCmd::Shutdown)
        }
        Some(command) => Some(check_startup_handoff(command, queued, stop_requested)),
        None => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StartupDrain { Ready, Shutdown, Disconnected }

/// Buffer what waits in the channel, up to the limit. The rest stays there, in order, and is taken
/// as the buffer empties: some commands have no sender waiting who could be told of a refusal.
fn drain_startup_commands(
    rx: &mut mpsc::UnboundedReceiver<AgentCmd>,
    queued: &mut VecDeque<AgentCmd>,
) -> StartupDrain {
    loop {
        if queued.len() >= STARTUP_COMMAND_QUEUE_LIMIT {
            return StartupDrain::Ready;
        }
        match rx.try_recv() {
            Ok(AgentCmd::Shutdown) => {
                reject_startup_queue(queued, "the agent stopped during startup");
                return StartupDrain::Shutdown;
            }
            Ok(command) => queued.push_back(command),
            Err(mpsc::error::TryRecvError::Empty) => return StartupDrain::Ready,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                reject_startup_queue(queued, "the agent stopped during startup");
                return StartupDrain::Disconnected;
            }
        }
    }
}

/// The returned command is handed to the ACP loop immediately after this check. A stop after
/// this point is an in-flight command; the process-group kill ends it like an active user turn.
fn check_startup_handoff(
    command: AgentCmd,
    queued: &mut VecDeque<AgentCmd>,
    stop_requested: &std::sync::atomic::AtomicBool,
) -> AgentCmd {
    if stop_requested.load(std::sync::atomic::Ordering::SeqCst) {
        reject_startup_command(command, "the agent was stopped");
        reject_startup_queue(queued, "the agent was stopped");
        AgentCmd::Shutdown
    } else {
        command
    }
}

fn take_buffered_startup_command(
    queued: &mut VecDeque<AgentCmd>,
    stop_requested: &std::sync::atomic::AtomicBool,
) -> Option<AgentCmd> {
    let command = queued.pop_front()?;
    Some(check_startup_handoff(command, queued, stop_requested))
}

/// Close the ACP connection and stop the agent. Ready sessions get a short flush window; a
/// startup stop skips it because initialize/session creation may be blocked indefinitely.
async fn close(
    io_task: tokio::task::JoinHandle<acp::Result<()>>,
    conn: Rc<acp::ClientSideConnection>,
    child: &mut AgentProc,
    graceful: bool,
) -> anyhow::Result<()> {
    io_task.abort();
    drop(conn);
    // Give the agent a moment to flush, then stop its whole process group. The leader may have
    // exited while a background child still holds the group and can mutate the worktree.
    if graceful {
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(AGENT_GRACEFUL_CLOSE_MS),
            child.wait(),
        ).await;
    }
    match child {
        AgentProc::Child { child, pgid } => {
            let group_result = if let Some(pgid) = *pgid { terminate_agent_group(pgid).await } else { Ok(()) };
            let kill_result = child.start_kill().map_err(anyhow::Error::from);
            let child_result = wait_agent_child_exit_with(
                kill_result,
                child.wait(),
                std::time::Duration::from_millis(AGENT_CHILD_REAP_MS),
            ).await;
            group_result?;
            child_result?;
        }
        AgentProc::Native { task, .. } => {
            // Native sessions close their ACP pipes above; serve() handles that by cancelling the
            // session and killing every registered Bash process group before it reports done.
            wait_agent_native_task_with(
                task,
                std::time::Duration::from_millis(AGENT_CLOSE_BUDGET_MS - AGENT_GRACEFUL_CLOSE_MS - AGENT_ABORT_WAIT_MS),
            ).await?;
        }
    }
    Ok(())
}

/// `close` for an agent that isn't up yet; a stop that can't be confirmed is remembered.
async fn close_at_startup(
    io_task: tokio::task::JoinHandle<acp::Result<()>>,
    conn: Rc<acp::ClientSideConnection>,
    child: &mut AgentProc,
    group_stop_failed: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<()> {
    close(io_task, conn, child, false)
        .await
        .inspect_err(|_| group_stop_failed.store(true, std::sync::atomic::Ordering::SeqCst))
}

async fn wait_agent_native_task_with(
    task: &mut tokio::task::JoinHandle<anyhow::Result<()>>,
    timeout: std::time::Duration,
) -> Result<()> {
    match tokio::time::timeout(timeout, &mut *task).await {
        Ok(joined) => joined.context("join Patchbay-native agent session")?,
        Err(_) => {
            // Dropping the handle would detach the task, and it would keep its sessions (and
            // their MCP child sets) alive for good. Abort it and wait for the abort to drop them,
            // but not for long: a task stuck in a blocking call does not see the abort.
            task.abort();
            let _ = tokio::time::timeout(std::time::Duration::from_millis(AGENT_ABORT_WAIT_MS), task).await;
            anyhow::bail!("Patchbay-native agent did not stop before the deadline")
        }
    }
}

async fn wait_agent_child_exit_with<F, T>(
    kill_result: anyhow::Result<()>,
    wait: F,
    timeout: std::time::Duration,
) -> anyhow::Result<T>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    match tokio::time::timeout(timeout, wait).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) => Err(error).context("wait for stopped ACP child"),
        Err(_) => match kill_result {
            Err(error) => Err(error).context("ACP child did not exit after kill failed"),
            Ok(()) => Err(anyhow::anyhow!("ACP child did not exit before the stop deadline")),
        },
    }
}

#[cfg(unix)]
async fn terminate_agent_group(pgid: u32) -> anyhow::Result<()> {
    let own_pgid = unsafe { libc::getpgrp() as u32 };
    if !safe_group_target(pgid, own_pgid) {
        anyhow::bail!("refusing unsafe agent process group target {pgid}");
    }
    signal_agent_group(pgid, libc::SIGTERM).await?;
    tokio::time::sleep(std::time::Duration::from_millis(AGENT_GROUP_SIGNAL_GRACE_MS)).await;
    signal_agent_group(pgid, libc::SIGKILL).await?;
    // Do not let the ACP thread finish (and the spawn gate run) while any same-group process
    // remains. Verification failure or a live group past the deadline refuses a restart.
    wait_for_group_exit_with(
        tokio::time::Instant::now() + std::time::Duration::from_millis(AGENT_GROUP_EXIT_MS),
        || agent_group_has_live_members(pgid),
    ).await
}

#[cfg(unix)]
pub(crate) async fn terminate_agent_groups(pgids: Vec<u32>) -> Vec<(u32, anyhow::Result<()>)> {
    futures::future::join_all(pgids.into_iter().map(|pgid| async move { (pgid, terminate_agent_group(pgid).await) })).await
}

#[cfg(unix)]
async fn wait_for_group_exit_with<F, Fut>(deadline: tokio::time::Instant, mut probe: F) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    let mut last_error = None;
    loop {
        match probe().await {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(e) => last_error = Some(e),
        }
        if tokio::time::Instant::now() >= deadline {
            if let Some(e) = last_error { anyhow::bail!("could not verify agent process group exit: {e:#}"); }
            anyhow::bail!("agent process group remained alive after termination deadline");
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[cfg(unix)]
fn safe_group_target(pgid: u32, own_pgid: u32) -> bool {
    pgid > 1 && pgid != own_pgid
}

#[cfg(unix)]
async fn signal_agent_group(pgid: u32, signal: i32) -> anyhow::Result<()> {
    let result = unsafe { libc::kill(-(pgid as i32), signal) };
    if result == 0 { return Ok(()); }
    let error = std::io::Error::last_os_error();
    resolve_agent_group_signal_error(error, || agent_group_has_live_members(pgid)).await
}

#[cfg(unix)]
async fn resolve_agent_group_signal_error<F, Fut>(
    error: std::io::Error,
    probe: F,
) -> anyhow::Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(()),
        Some(libc::EPERM) => match probe().await {
            Ok(false) => Ok(()),
            Ok(true) => Err(error).context("signal agent process group while live members remain"),
            Err(probe_error) => Err(probe_error).context("verify agent process group after EPERM"),
        },
        _ => Err(error).context("signal agent process group"),
    }
}

#[cfg(unix)]
pub(crate) async fn agent_group_has_live_members(pgid: u32) -> anyhow::Result<bool> {
    let mut child = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pgid=", "-o", "stat="])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("start process-group verification")?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(750);
    loop {
        if child.try_wait().context("wait for process-group verification")?.is_some() { break; }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("process-group verification command timed out");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let output = child.wait_with_output().context("read process-group verification")?;
    if !output.status.success() { anyhow::bail!("process-group verification failed: {}", output.status); }
    Ok(String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        let mut f = line.split_whitespace();
        let Some(group) = f.next().and_then(|v| v.parse::<u32>().ok()) else {
            return false;
        };
        let Some(state) = f.next() else { return false };
        group == pgid && !state.starts_with('Z') && !state.starts_with('X')
    }))
}

/// [`agent_group_has_live_members`] for blocking code, on its own thread because the caller may be
/// inside a runtime.
#[cfg(unix)]
pub(crate) fn agent_group_exists(pgid: u32) -> anyhow::Result<bool> {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("create process-group verification runtime")?
            .block_on(agent_group_has_live_members(pgid))
    })
    .join()
    .map_err(|_| anyhow!("process-group verification panicked"))?
}

#[cfg(not(unix))]
pub(crate) fn agent_group_exists(_pgid: u32) -> anyhow::Result<bool> {
    anyhow::bail!("process groups can't be checked on this platform")
}

#[cfg(not(unix))]
async fn terminate_agent_group(_pgid: u32) -> anyhow::Result<()> { Ok(()) }

#[cfg(not(unix))]
pub(crate) async fn terminate_agent_groups(pgids: Vec<u32>) -> Vec<(u32, anyhow::Result<()>)> {
    pgids.into_iter().map(|pgid| (pgid, Ok(()))).collect()
}

/// Wait, after `CodeEvent::AuthRequired`, for a sign-in the agent accepts. Returns its reply
/// channel, to answer once the session is up, or `None` when Patchbay stops the agent instead.
/// Other commands are refused until then.
async fn wait_for_sign_in(
    conn: &acp::ClientSideConnection,
    rx: &mut mpsc::UnboundedReceiver<AgentCmd>,
    child: &mut AgentProc,
    stderr_tail: &Rc<RefCell<Vec<String>>>,
    login_command: &dyn Fn(&str) -> Result<crate::terminal::Program>,
    follows_approval: bool,
) -> Result<Option<oneshot::Sender<Result<()>>>> {
    loop {
        let (method_id, api_key, reply) = tokio::select! {
            status = child.wait() => return Err(exited(status, stderr_tail)),
            cmd = rx.recv() => match cmd {
                None | Some(AgentCmd::Shutdown) => return Ok(None),
                Some(AgentCmd::Authenticate { method_id, api_key, reply }) => (method_id, api_key, reply),
                // A terminal sign-in ends with Patchbay restarting the agent.
                Some(AgentCmd::TerminalAuth { method_id, reply }) => {
                    let _ = reply.send(login_command(&method_id));
                    continue;
                }
                Some(other) => {
                    refuse_until_signed_in(other, follows_approval);
                    continue;
                }
            },
        };
        // A browser sign-in can take minutes: keep answering commands meanwhile.
        let signed_in = authenticate(conn, &method_id, api_key.as_deref());
        tokio::pin!(signed_in);
        let result = loop {
            tokio::select! {
                r = &mut signed_in => break r,
                status = child.wait() => {
                    let e = exited(status, stderr_tail);
                    let _ = reply.send(Err(anyhow!("{e:#}")));
                    return Err(e);
                }
                cmd = rx.recv() => match cmd {
                    None | Some(AgentCmd::Shutdown) => {
                        let _ = reply.send(Err(anyhow!("the agent stopped")));
                        return Ok(None);
                    }
                    Some(AgentCmd::TerminalAuth { method_id, reply }) => {
                        let _ = reply.send(login_command(&method_id));
                    }
                    Some(other) => refuse_until_signed_in(other, follows_approval),
                },
            }
        };
        match result {
            Ok(()) => return Ok(Some(reply)),
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }
}

fn refuse_until_signed_in(cmd: AgentCmd, follows_approval: bool) {
    match cmd {
        // Its mode is chosen once the session opens, from the approval mode saved by then.
        AgentCmd::SetMode { reply, .. } if follows_approval => {
            let _ = reply.send(Ok(false));
        }
        AgentCmd::SetMode { reply, .. } => {
            let _ = reply.send(Err(anyhow!("the agent isn't signed in yet")));
        }
        AgentCmd::SetModel { reply, .. }
        | AgentCmd::SetConfigOption { reply, .. }
        | AgentCmd::Rewind { reply, .. } => {
            let _ = reply.send(Err(anyhow!("the agent isn't signed in yet")));
        }
        AgentCmd::Fork { reply, .. } => {
            let _ = reply.send(Err(anyhow!("the agent isn't signed in yet")));
        }
        AgentCmd::Authenticate { reply, .. } => {
            let _ = reply.send(Err(anyhow!("a sign-in is already in progress")));
        }
        AgentCmd::TerminalAuth { reply, .. } => {
            let _ = reply.send(Err(anyhow!("a sign-in is already in progress")));
        }
        AgentCmd::Prompt { reply, .. } => answer(reply, Err(anyhow!("the agent isn't signed in yet"))),
        AgentCmd::ListQueuedAgent { reply } => {
            let _ = reply.send(Err(anyhow!("the agent isn't signed in yet")));
        }
        AgentCmd::AcceptQueuedAgent { reply, .. } => {
            let _ = reply.send(Err(anyhow!("the agent isn't signed in yet")));
        }
        AgentCmd::DrainQueuedAgent { reply } => {
            let _ = reply.send(Vec::new());
        }
        AgentCmd::Unqueue { .. }
        | AgentCmd::SendNow { .. }
        | AgentCmd::Cancel
        | AgentCmd::CancelTool { .. }
        | AgentCmd::KillShell { .. }
        | AgentCmd::Shutdown => {}
    }
}

/// The advertised auth methods Patchbay can run: ones the agent carries out itself (no `type`,
/// or `agent`), optionally with an API key the user types, and terminal methods (`terminal`, or
/// the older `_meta["terminal-auth"]`), whose login command runs in Patchbay's terminal.
/// Methods that need the client to set environment variables, and custom gateways that need a
/// URL, are left out.
fn auth_choices(init: &Value) -> Vec<AuthChoice> {
    init["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| matches!(m["type"].as_str(), None | Some("agent") | Some("terminal")))
        .filter(|m| m["_meta"]["gateway"].is_null())
        .filter_map(|m| {
            let id = m["id"].as_str()?.to_owned();
            let terminal = is_terminal_method(m);
            Some(AuthChoice {
                name: m["name"].as_str().unwrap_or(&id).to_owned(),
                description: m["description"].as_str().map(str::to_owned),
                api_key: !terminal && !m["_meta"]["api-key"].is_null(),
                terminal,
                id,
            })
        })
        .collect()
}

fn is_terminal_method(m: &Value) -> bool {
    m["type"] == "terminal" || m["_meta"]["terminal-auth"].is_object()
}

/// The command for terminal sign-in method `method_id`. ACP's `terminal` method names arguments
/// (and environment) to add to the agent's own command line, so it is the agent's launch
/// command plus those. `_meta["terminal-auth"]`, when the agent sends it, gives the exact
/// command instead. Either way the agent's launch environment applies.
fn terminal_auth_command(
    init: &Value,
    method_id: &str,
    program: &std::path::Path,
    launch_args: &[String],
    env: &[(String, String)],
    env_remove: &[String],
) -> Result<crate::terminal::Program> {
    let method = init["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["id"] == method_id && is_terminal_method(m))
        .ok_or_else(|| anyhow!("the agent offers no terminal sign-in \"{method_id}\""))?;
    let strings = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(|a| a.as_str().map(str::to_owned)).collect()
    };
    let meta = &method["_meta"]["terminal-auth"];
    let (program, args) = match meta["command"].as_str().filter(|c| !c.is_empty()) {
        Some(command) => (command.to_owned(), strings(&meta["args"])),
        None => {
            // Trust was answered for one agent start, not for a sign-in terminal.
            let mut args: Vec<String> = launch_args.iter().filter(|a| *a != super::trust::FLAG).cloned().collect();
            args.extend(strings(&method["args"]));
            (program.to_string_lossy().into_owned(), args)
        }
    };
    let mut env = env.to_vec();
    for source in [&method["env"], &meta["env"]] {
        for (k, v) in source.as_object().into_iter().flatten() {
            if let Some(v) = v.as_str() {
                env.push((k.clone(), v.to_owned()));
            }
        }
    }
    Ok(crate::terminal::Program { program, args, env, env_remove: env_remove.to_vec() })
}

/// `_meta` values to try, in order, for ACP `authenticate`. A key goes in `_meta["api-key"]`,
/// which agents read in two shapes: a string, or codex-acp `{ "apiKey": … }`. Neither
/// rejects the other's shape outright; each falls back to its environment and fails there.
fn auth_metas(api_key: Option<&str>) -> Vec<Option<Value>> {
    match api_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => vec![Some(json!({ "api-key": k })), Some(json!({ "api-key": { "apiKey": k } }))],
        None => vec![None],
    }
}

async fn authenticate(conn: &acp::ClientSideConnection, method_id: &str, api_key: Option<&str>) -> Result<()> {
    let mut last = None;
    for meta in auth_metas(api_key) {
        let mut req = json!({ "methodId": method_id });
        if let Some(meta) = meta {
            req["_meta"] = meta;
        }
        let req: acp::AuthenticateRequest = from_json(req)?;
        match conn.authenticate(req).await {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(match last {
        Some(e) => anyhow!("Sign-in failed: {}", acp_error_text(&e)),
        None => anyhow!("Sign-in failed"),
    })
}

/// An ACP error's message, plus its `data.message` when the agent explains further.
fn acp_error_text(e: &acp::Error) -> String {
    let detail = e
        .data
        .as_ref()
        .and_then(|d| d["message"].as_str().or(d.as_str()))
        .filter(|d| !d.is_empty() && *d != e.message);
    match detail {
        Some(d) => format!("{} ({d})", e.message),
        None => e.message.clone(),
    }
}

/// A startup RPC failed. If the agent's stdout closed because it died, the RPC error races ahead
/// of `child.wait()`; give the process a moment to be reaped so the user sees how it ended and its
/// stderr tail, not only the bare transport error.
async fn startup_failed(msg: String, child: &mut AgentProc, stderr_tail: &Rc<RefCell<Vec<String>>>) -> anyhow::Error {
    match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
        Ok(status) => {
            // Let the stderr reader drain what the dead child left in the pipe.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            exited(status, stderr_tail).context(msg)
        }
        Err(_) => anyhow!(msg),
    }
}

fn exited(status: std::io::Result<String>, stderr_tail: &Rc<RefCell<Vec<String>>>) -> anyhow::Error {
    let tail = stderr_tail.borrow().join("\n");
    let code = status.unwrap_or_else(|e| e.to_string());
    anyhow!("agent process exited ({code})\n{tail}")
}

/// `data.errorKind` values with which claude-agent-acp reports a sign-in that failed mid-session.
/// It sends them as a plain internal error (`-32603`) and keeps `-32000` for "Please run /login".
const AUTH_ERROR_KINDS: [&str; 2] = ["authentication_failed", "oauth_org_not_allowed"];

fn is_auth_required(e: &acp::Error) -> bool {
    match i32::from(e.code) {
        -32000 => true,
        -32603 => e
            .data
            .as_ref()
            .and_then(|d| d["errorKind"].as_str())
            .is_some_and(|k| AUTH_ERROR_KINDS.contains(&k)),
        _ => false,
    }
}

/// Patchbay's own agent refused `session/load`: the session's model is no longer in the catalog.
fn is_model_removed(e: &acp::Error) -> bool {
    e.data.as_ref().and_then(|d| d["kind"].as_str()) == Some("model_removed")
}

/// The running agent dropped the session: Antigravity's ACP server answers every prompt with
/// "Internal error" and `data.details: "Session not found: <id>"` after losing its own backend.
fn is_session_lost(e: &acp::Error) -> bool {
    e.to_string().to_ascii_lowercase().contains("session not found")
}

/// Go-based agents report a turn they dropped as the bare Go error text. Say what it means, never
/// the raw text: only the matched kind is shown, nothing from the message (pb-20261111-11).
fn go_cancel_message(e: &acp::Error) -> Option<String> {
    let reason = internal_error_reason(e)?.to_ascii_lowercase();
    match reason.as_str() {
        "context canceled" | "context cancelled" => {
            Some("The agent ended this turn early: its request was cancelled (not by an error in your message). Send your message again.".into())
        }
        "context deadline exceeded" => {
            Some("The agent ended this turn early: one of its requests timed out. Send your message again.".into())
        }
        _ => None,
    }
}

/// Cursor (and some other agents) end an ACP turn on a brief transport blip. The error names
/// itself retriable, but ACP never retries. Match the shapes Cursor staff and users report.
fn is_retriable_transport(e: &acp::Error) -> bool {
    let msg = e.message.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "retriableerror",
        "http/2 stream closed",
        "cancel (0x8)",
        "[canceled]",
        "[cancelled]",
        "[unavailable]",
        "deadline_exceeded",
        "bidi_append_deadline_exceeded",
        "connection stalled",
        "ping timed out",
        "econnreset",
        "socket hang up",
    ];
    NEEDLES.iter().any(|n| msg.contains(n))
}

/// An internal error's message without JSON-RPC's generic "Internal error:" prefix, or `None`
/// for other errors.
fn internal_error_reason(e: &acp::Error) -> Option<&str> {
    if i32::from(e.code) != -32603 {
        return None;
    }
    let m = e
        .message
        .strip_prefix("Internal error:")
        .unwrap_or(&e.message)
        .trim();
    (!m.is_empty()).then_some(m)
}

/// For ACP's `auth_required` error: how to sign in. Patchbay's own hint for the agent comes
/// first, then whatever auth methods the agent advertises. `again`: the agent was signed in
/// when the session started.
fn auth_message(e: &acp::Error, init: &Value, login_hint: &str, again: bool) -> String {
    let how = if login_hint.is_empty() {
        init["authMethods"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["description"].as_str().or(m["name"].as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        login_hint.to_owned()
    };
    let name = init["agentInfo"]["title"]
        .as_str()
        .or(init["agentInfo"]["name"].as_str())
        .unwrap_or("The agent");
    let when = if again { "again" } else { "first" };
    // An internal error carries the agent's reason (an expired login, say) and nothing else
    // does, so show it even next to the hint.
    match (internal_error_reason(e), how.is_empty()) {
        (Some(why), true) => format!("{name} needs you to sign in {when} ({why})."),
        (Some(why), false) => format!("{name} needs you to sign in {when} ({why}). {how}"),
        (None, true) => format!("{name} needs you to sign in {when} ({e})."),
        (None, false) => format!("{name} needs you to sign in {when}. {how}"),
    }
}

/// The offered model to reselect for a saved id, unless it is already current. Cursor's variants
/// picker saved ids like `base[params]`, where the parameterized one offers `base`. The params are
/// not carried over: that picker had one variant per model, so they were never the person's
/// choice, and applying them could turn Fast back on after it was switched off.
fn model_to_restore(models: &Value, saved: &str, parameterized: bool) -> Option<String> {
    let offers = |id: &str| {
        models["availableModels"].as_array().is_some_and(|a| a.iter().any(|x| x["modelId"].as_str() == Some(id)))
    };
    let want = match saved.split_once('[') {
        Some((base, _)) if parameterized && !offers(saved) => base,
        _ => saved,
    };
    (offers(want) && models["currentModelId"].as_str() != Some(want)).then(|| want.to_owned())
}

/// What to tell the person when a Cursor session did not start on its saved model. Params don't
/// count: see `model_to_restore`.
fn model_not_restored(models: &Value, saved: &str) -> Option<String> {
    let base = |id: &str| id.split('[').next().unwrap_or_default().to_owned();
    // Both ids come from outside: the saved one may be synced from another computer.
    let shown = |id: String| id.chars().filter(|c| !c.is_control()).take(80).collect::<String>();
    let (saved, current) = (base(saved), base(models["currentModelId"].as_str()?));
    (saved != current)
        .then(|| format!("This session could not use the saved model {}. It uses {}.", shown(saved), shown(current)))
}

/// Select a model through the config option when the agent has one, else `session/set_model`.
/// Returns the agent's full option list when it sent one back.
async fn set_model(
    conn: &acp::ClientSideConnection,
    session_id: &str,
    ids: &ConfigIds,
    model_id: &str,
) -> Result<Option<Value>> {
    if let Some(config_id) = &ids.model {
        return set_config_option(conn, session_id, config_id, model_id).await.map(Some);
    }
    let req: acp::SetSessionModelRequest =
        from_json(json!({ "sessionId": session_id, "modelId": model_id }))?;
    conn.set_session_model(req).await.map_err(|e| anyhow!("{e}"))?;
    Ok(None)
}

/// Why a change didn't go through, where that is known.
#[derive(Debug)]
pub enum ChangeError {
    /// The agent itself answered no, or that it is in another mode: it goes on as it was.
    Refused(String),
    /// The connection ended without an answer.
    Disconnected(String),
}

impl std::fmt::Display for ChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(why) | Self::Disconnected(why)) = self;
        f.write_str(why)
    }
}

impl std::error::Error for ChangeError {}

/// The ACP client reports its own failures as errors too, told apart by their `data`.
fn change_error(e: acp::Error) -> anyhow::Error {
    let why = e.to_string();
    match e.data.as_ref().and_then(Value::as_str) {
        Some("server shut down unexpectedly" | "connection closed before request could be sent") => ChangeError::Disconnected(why).into(),
        Some("failed to deserialize response") => anyhow!(why),
        _ => ChangeError::Refused(why).into(),
    }
}

/// Select a mode through the config option when the agent has one, else `session/set_mode`.
/// Returns the agent's full option list when it sent one back.
async fn set_mode(
    conn: &acp::ClientSideConnection,
    session_id: &str,
    ids: &ConfigIds,
    mode_id: &str,
) -> Result<Option<Value>> {
    if let Some(config_id) = &ids.mode {
        return set_config_option(conn, session_id, config_id, mode_id).await.map(Some);
    }
    let req: acp::SetSessionModeRequest = from_json(json!({ "sessionId": session_id, "modeId": mode_id }))?;
    conn.set_session_mode(req).await.map_err(change_error)?;
    Ok(None)
}

async fn set_config_option(
    conn: &acp::ClientSideConnection,
    session_id: &str,
    config_id: &str,
    value: &str,
) -> Result<Value> {
    let req: acp::SetSessionConfigOptionRequest =
        from_json(json!({ "sessionId": session_id, "configId": config_id, "value": value }))?;
    let resp = conn
        .set_session_config_option(req)
        .await
        .map_err(change_error)?;
    Ok(serde_json::to_value(&resp).unwrap_or_default()["configOptions"].clone())
}

/// Fold a fresh option list into `cfg`, keeping legacy models/modes the options don't cover.
fn merge_config(cfg: SessionConfig, options: Value) -> SessionConfig {
    let mut next = SessionConfig::from_options(&options);
    if next.ids.model.is_none() {
        next.models = cfg.models;
    }
    if next.ids.mode.is_none() {
        next.modes = cfg.modes;
    }
    next
}

async fn ext(conn: &acp::ClientSideConnection, method: &str, params: Value) -> Result<Value> {
    let raw = serde_json::value::to_raw_value(&params)?;
    let resp = conn
        .ext_method(acp::ExtRequest::new(method, raw.into()))
        .await
        .map_err(|e| anyhow!("{method} failed: {e}"))?;
    Ok(serde_json::from_str(resp.0.get()).unwrap_or(Value::Null))
}

#[derive(serde::Deserialize)]
struct RewindPoint {
    prompt_index: usize,
    #[serde(default)]
    prompt_preview: Option<String>,
}

/// Map a transcript position to Grok Build's prompt index (via `x.ai/rewind/points`, so
/// synthetic turns the UI never shows don't shift it) and rewind there.
async fn rewind(
    conn: &acp::ClientSideConnection,
    ns: &str,
    session_id: &str,
    ordinal: usize,
    preview: &str,
    revert_files: bool,
) -> Result<()> {
    let points = ext(conn, &format!("{ns}/rewind/points"), json!({ "sessionId": session_id })).await?;
    let mut points: Vec<RewindPoint> =
        serde_json::from_value(points["rewind_points"].clone()).unwrap_or_default();
    points.sort_by_key(|p| p.prompt_index);
    let target = pick_rewind_point(&points, ordinal, preview)
        .ok_or_else(|| anyhow!("no rewind point for that message"))?;
    ext(
        conn,
        &format!("{ns}/rewind/execute"),
        json!({
            "sessionId": session_id,
            "targetPromptIndex": target,
            "mode": if revert_files { "all" } else { "conversation_only" },
            "force": true,
        }),
    )
    .await?;
    Ok(())
}

/// Copy the session with Patchbay's `patchbay/fork`, up to the prompt at transcript position
/// `ordinal` (mapped to a prompt index the way a rewind maps it) or whole. Returns the new agent
/// session id, for a new Code session to load.
async fn fork(conn: &acp::ClientSideConnection, session_id: &str, ordinal: Option<usize>, preview: &str) -> Result<String> {
    let mut params = json!({ "sessionId": session_id });
    if let Some(ordinal) = ordinal {
        let points = ext(conn, "patchbay/rewind/points", json!({ "sessionId": session_id })).await?;
        let mut points: Vec<RewindPoint> = serde_json::from_value(points["rewind_points"].clone()).unwrap_or_default();
        points.sort_by_key(|p| p.prompt_index);
        let target = pick_rewind_point(&points, ordinal, preview).ok_or_else(|| anyhow!("no fork point for that message"))?;
        params["targetPromptIndex"] = json!(target);
    }
    let r = ext(conn, "patchbay/fork", params).await?;
    r["sessionId"].as_str().map(str::to_owned).ok_or_else(|| anyhow!("the agent returned no session"))
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Prefer the point at `ordinal` when its preview agrees with the message text; otherwise the
/// only point whose preview matches; otherwise fall back to `ordinal`.
fn pick_rewind_point(points: &[RewindPoint], ordinal: usize, text: &str) -> Option<usize> {
    let text = norm(text);
    let matches = |p: &RewindPoint| {
        p.prompt_preview.as_deref().is_some_and(|pv| {
            let pv = norm(pv.trim_end_matches(['…', '.']));
            !pv.is_empty() && (text.starts_with(&pv) || pv.starts_with(&text) || pv.contains(&text))
        })
    };
    if let Some(p) = points.get(ordinal)
        && (p.prompt_preview.is_none() || matches(p))
    {
        return Some(p.prompt_index);
    }
    let found: Vec<&RewindPoint> = points.iter().filter(|p| matches(p)).collect();
    if found.len() == 1 {
        return Some(found[0].prompt_index);
    }
    points.get(ordinal).map(|p| p.prompt_index)
}

enum OpenError {
    /// ACP `auth_required`: the agent wants a sign-in first.
    Auth(acp::Error),
    /// Cursor doesn't trust the folder (`trust`).
    Trust,
    Other(anyhow::Error),
}

/// `session/load` the session to resume, falling back to `session/new`.
async fn open_session(
    conn: &acp::ClientSideConnection,
    sink: &Sink,
    csid: &str,
    resume: Option<&str>,
    cwd: &str,
    mcp_servers: &[Value],
    meta: &Value,
    agent: &str,
) -> std::result::Result<(String, Value, bool), OpenError> {
    if let Some(sid) = resume {
        let req: acp::LoadSessionRequest = from_json(
            json!({ "sessionId": sid, "cwd": cwd, "mcpServers": mcp_servers, "_meta": meta }),
        )
        .map_err(OpenError::Other)?;
        match conn.load_session(req).await {
            Ok(resp) => return Ok((sid.to_owned(), serde_json::to_value(&resp).unwrap_or_default(), true)),
            Err(e) if is_auth_required(&e) => return Err(OpenError::Auth(e)),
            // Keeps the session to resume: the start after a trust click loads it.
            Err(e) if super::trust::is_refusal(agent, &e.to_string()) => return Err(OpenError::Trust),
            // A new session here would drop the conversation and hide why.
            Err(e) if is_model_removed(&e) => {
                return Err(OpenError::Other(anyhow!(
                    "The model this session used was removed. Pick another model to continue."
                )));
            }
            Err(e) => {
                // Not an error: some agents (Cursor, Claude Code) can't load a session that
                // never got a prompt, and the transcript cache still shows earlier turns.
                emit(
                    sink,
                    csid,
                    CodeEvent::Notice {
                        message: format!("Couldn't resume the agent's previous session, so it started a new one ({e})."),
                    },
                );
            }
        }
    }
    let req: acp::NewSessionRequest =
        from_json(json!({ "cwd": cwd, "mcpServers": mcp_servers, "_meta": meta })).map_err(OpenError::Other)?;
    match conn.new_session(req).await {
        Ok(resp) => {
            let v = serde_json::to_value(&resp).unwrap_or_default();
            Ok((resp.session_id.to_string(), v, false))
        }
        Err(e) if is_auth_required(&e) => Err(OpenError::Auth(e)),
        Err(e) if super::trust::is_refusal(agent, &e.to_string()) => Err(OpenError::Trust),
        Err(e) => Err(OpenError::Other(anyhow!("session/new failed: {e}"))),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        CodexPrompt,
        AgentCmd, AuthChoice, CodeEvent, ConfigIds, Delivery, Envelope, RewindPoint, SessionConfig, SpawnSpec, Steer,
        Steered, UserMessage, auth_choices, auth_metas, is_retriable_transport, is_session_lost, merge_config, pick_rewind_point,
        steer_outcome, terminal_auth_command, failure_kind, is_code_token, FailureFacts,
        terminate_agent_group, next_startup_or_command, drain_startup_commands,
        take_buffered_startup_command, StartupDrain,
    };
    #[cfg(unix)]
    use super::{agent_group_has_live_members, wait_for_group_exit_with};
    use serde_json::{Value, json};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use crate::code::agents::ApprovalSetup;

    fn opencode_like() -> serde_json::Value {
        json!({
            "sessionId": "s",
            "configOptions": [
                { "id": "model", "name": "Model", "category": "model", "type": "select",
                  "currentValue": "a/x",
                  "options": [
                    { "value": "a/x", "name": "X" },
                    { "group": "b", "name": "B", "options": [{ "value": "b/y", "name": "Y", "description": "why" }] }
                  ] },
                { "id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
                  "currentValue": "default", "options": [{ "value": "low", "name": "Low" }, { "value": "default", "name": "Default" }] },
                { "id": "mode", "name": "Mode", "category": "mode", "type": "select",
                  "currentValue": "build", "options": [{ "value": "build", "name": "Build" }, { "value": "plan", "name": "Plan" }] }
            ]
        })
    }

    #[test]
    fn config_options_become_models_and_modes() {
        let cfg = SessionConfig::from_response(&opencode_like());
        assert_eq!(cfg.ids, ConfigIds { model: Some("model".into()), mode: Some("mode".into()) });
        assert_eq!(cfg.models["currentModelId"], "a/x");
        let ids: Vec<&str> = cfg.models["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["modelId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a/x", "b/y"], "groups are flattened");
        assert_eq!(cfg.modes["currentModeId"], "build");
        assert_eq!(cfg.modes["availableModes"][1]["id"], "plan");
        let extra = cfg.extra.as_array().unwrap();
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0]["id"], "effort");
    }

    #[test]
    fn legacy_models_and_modes_pass_through() {
        let resp = json!({
            "models": { "currentModelId": "m1", "availableModels": [{ "modelId": "m1", "name": "M1" }] },
            "modes": { "currentModeId": "agent", "availableModes": [{ "id": "agent", "name": "Agent" }] }
        });
        let cfg = SessionConfig::from_response(&resp);
        assert_eq!(cfg.ids, ConfigIds::default());
        assert_eq!(cfg.models, resp["models"]);
        assert_eq!(cfg.modes, resp["modes"]);
        assert_eq!(cfg.extra, json!([]));
    }

    #[test]
    fn mixed_agents_prefer_config_options() {
        // Claude's adapter sends legacy modes and a model config option.
        let resp = json!({
            "modes": { "currentModeId": "default", "availableModes": [{ "id": "default", "name": "Manual" }] },
            "configOptions": [{ "id": "model", "name": "Model", "category": "model", "type": "select",
                                "currentValue": "opus", "options": [{ "value": "opus", "name": "Opus" }] }]
        });
        let cfg = SessionConfig::from_response(&resp);
        assert_eq!(cfg.ids.model.as_deref(), Some("model"));
        assert_eq!(cfg.ids.mode, None);
        assert_eq!(cfg.modes, resp["modes"]);
        // A later option list without modes keeps the legacy ones.
        let next = merge_config(cfg, resp["configOptions"].clone());
        assert_eq!(next.modes, resp["modes"]);
        assert_eq!(next.models["currentModelId"], "opus");
    }

    fn pt(i: usize, pv: Option<&str>) -> RewindPoint {
        RewindPoint {
            prompt_index: i,
            prompt_preview: pv.map(str::to_owned),
        }
    }

    #[test]
    fn picks_by_ordinal_when_preview_agrees() {
        let pts = [pt(0, Some("first")), pt(1, Some("second prompt"))];
        assert_eq!(pick_rewind_point(&pts, 1, "second prompt"), Some(1));
    }

    #[test]
    fn skips_hidden_synthetic_prompts() {
        // A synthetic turn at index 1 is not shown in the transcript.
        let pts = [pt(0, Some("first")), pt(1, Some("[auto wake]")), pt(2, Some("second"))];
        assert_eq!(pick_rewind_point(&pts, 1, "second"), Some(2));
    }

    #[test]
    fn falls_back_to_ordinal() {
        let pts = [pt(0, None), pt(1, None)];
        assert_eq!(pick_rewind_point(&pts, 1, "anything"), Some(1));
        assert_eq!(pick_rewind_point(&pts, 5, "anything"), None);
    }

    #[test]
    fn auth_choices_keep_methods_patchbay_can_run() {
        // Methods as codex-acp and others advertise them, plus kinds Patchbay can't run.
        let init = json!({ "authMethods": [
            { "id": "oauth-personal", "name": "Log in with Google", "description": "Log in with your Google account" },
            { "id": "provider-api-key", "name": "Provider API key", "_meta": { "api-key": { "provider": "google" } } },
            { "id": "gateway", "name": "AI API Gateway", "_meta": { "gateway": { "protocol": "google" } } },
            { "type": "env_var", "id": "env", "name": "Env", "vars": [{ "name": "X_KEY" }] },
            // Claude's adapter: ACP's terminal type, and the older `_meta` convention alone.
            { "type": "terminal", "id": "claude-ai-login", "name": "Claude Subscription",
              "args": ["--cli", "auth", "login", "--claudeai"] },
            { "id": "claude-login", "name": "Log in with Claude",
              "_meta": { "terminal-auth": { "command": "node", "args": ["acp.js", "--cli"] } } },
        ] });
        let choice = |id: &str, name: &str, description: Option<&str>, api_key: bool, terminal: bool| AuthChoice {
            id: id.into(),
            name: name.into(),
            description: description.map(Into::into),
            api_key,
            terminal,
        };
        assert_eq!(
            auth_choices(&init),
            [
                choice("oauth-personal", "Log in with Google", Some("Log in with your Google account"), false, false),
                choice("provider-api-key", "Provider API key", None, true, false),
                choice("claude-ai-login", "Claude Subscription", None, false, true),
                choice("claude-login", "Log in with Claude", None, false, true),
            ]
        );
        assert!(auth_choices(&json!({})).is_empty());
    }

    #[test]
    fn api_keys_go_in_both_meta_shapes() {
        assert_eq!(auth_metas(None), [None]);
        assert_eq!(auth_metas(Some("  ")), [None], "a blank key is no key");
        assert_eq!(
            auth_metas(Some(" sk-1 ")),
            [Some(json!({ "api-key": "sk-1" })), Some(json!({ "api-key": { "apiKey": "sk-1" } }))]
        );
    }

    #[test]
    fn a_bare_go_cancel_error_is_explained() {
        let m = |s: &str| super::go_cancel_message(&super::acp::Error::new(-32603, s));
        assert!(m("Internal error: context canceled").unwrap().contains("cancelled"));
        assert!(m("context deadline exceeded").unwrap().contains("timed out"));
        assert!(m("Internal error: context canceled while reading /secret/path").is_none());
        assert!(super::go_cancel_message(&super::acp::Error::new(-32000, "context canceled")).is_none());
    }

    #[test]
    fn auth_required_event_serializes_for_the_ui() {
        let ev = CodeEvent::AuthRequired {
            message: "Sign in".into(),
            methods: vec![AuthChoice { id: "k".into(), name: "Key".into(), description: None, api_key: true, terminal: false }],
        };
        assert_eq!(
            serde_json::to_value(&ev).unwrap(),
            json!({ "type": "authRequired", "message": "Sign in",
                    "methods": [{ "id": "k", "name": "Key", "description": null, "apiKey": true, "terminal": false }] })
        );
        assert_eq!(serde_json::to_value(CodeEvent::AuthResolved).unwrap(), json!({ "type": "authResolved" }));
    }

    #[test]
    fn terminal_sign_in_runs_the_agent_login_command() {
        let init = json!({ "authMethods": [
            { "id": "browser", "name": "Log in" },
            { "type": "terminal", "id": "tui", "name": "Terminal", "args": ["--cli", "login"], "env": { "MODE": "tui" } },
            { "type": "terminal", "id": "meta", "name": "Meta",
              "_meta": { "terminal-auth": { "command": "/usr/bin/node", "args": ["/x/acp.js", "--cli"], "label": "Login" } } },
        ] });
        let launch_args = ["-y".to_owned(), "adapter@1".to_owned(), super::super::trust::FLAG.to_owned()];
        let env = [("HOME".to_owned(), "/h".to_owned())];
        let remove = ["SECRET".to_owned()];
        let run = |id: &str| terminal_auth_command(&init, id, "npx".as_ref(), &launch_args, &env, &remove);

        // ACP's form: the agent's own launch command, plus the method's arguments and environment.
        let p = run("tui").unwrap();
        assert_eq!(p.program, "npx");
        assert_eq!(p.args, ["-y", "adapter@1", "--cli", "login"]);
        assert_eq!(p.env, [("HOME".to_owned(), "/h".to_owned()), ("MODE".to_owned(), "tui".to_owned())]);
        assert_eq!(p.env_remove, ["SECRET"]);
        // `_meta["terminal-auth"]` names the exact command.
        let p = run("meta").unwrap();
        assert_eq!(p.program, "/usr/bin/node");
        assert_eq!(p.args, ["/x/acp.js", "--cli"]);
        // Only advertised terminal methods run.
        assert!(run("browser").is_err());
        assert!(run("rm -rf").is_err());
    }

    /// Claude's adapter (0.93), as it answers Patchbay's `initialize`, survives the ACP crate's
    /// types on the way in.
    #[test]
    fn claude_terminal_methods_survive_the_acp_types() {
        let wire = json!({ "protocolVersion": 1, "agentCapabilities": {}, "authMethods": [{
            "description": "Use Claude subscription ", "name": "Claude Subscription", "id": "claude-ai-login",
            "type": "terminal", "args": ["--cli", "auth", "login", "--claudeai"],
            "_meta": { "terminal-auth": { "command": "/usr/bin/node",
                "args": ["/npx/claude-agent-acp/dist/index.js", "--cli", "auth", "login", "--claudeai"], "label": "Claude Login" } },
        }] });
        let resp: agent_client_protocol::InitializeResponse = serde_json::from_value(wire).unwrap();
        let init = serde_json::to_value(&resp).unwrap();
        assert_eq!(auth_choices(&init).iter().map(|m| (m.id.as_str(), m.terminal)).collect::<Vec<_>>(), [("claude-ai-login", true)]);
        let p = terminal_auth_command(&init, "claude-ai-login", "npx".as_ref(), &[], &[], &[]).unwrap();
        assert_eq!(p.program, "/usr/bin/node");
        assert_eq!(p.args, ["/npx/claude-agent-acp/dist/index.js", "--cli", "auth", "login", "--claudeai"]);

        // And the capability that makes it list them goes out on the wire.
        let req: agent_client_protocol::InitializeRequest = serde_json::from_value(json!({
            "protocolVersion": 1,
            "clientCapabilities": { "auth": { "terminal": true }, "_meta": { "terminal-auth": true } },
        }))
        .unwrap();
        let sent = serde_json::to_value(&req).unwrap();
        assert_eq!(sent["clientCapabilities"]["auth"]["terminal"], true);
        assert_eq!(sent["clientCapabilities"]["_meta"]["terminal-auth"], true);
    }

    /// An ACP agent that refuses `session/new` until `authenticate` gets method `api-key` with
    /// key `sk-test` in codex-acp's shape, so the string shape Patchbay tries first is refused.
    /// The prompt `expire` signs it out again, and prompts fail with `auth_required` until the
    /// next sign-in. `expire-oauth` does the same with claude-agent-acp's `-32603` and
    /// `errorKind`, and `crash` fails with a `-32603` that isn't about signing in. `flaky` fails
    /// the first two prompts with Cursor's HTTP/2 CANCEL RetriableError, then succeeds;
    /// `always-flaky` always returns that error. To clients that run terminal sign-ins it also
    /// offers `tui`, whose command (this script with `--login`) leaves a `signed-in` file that a
    /// new process starts with. `--no-methods` starts it signed in, with no auth methods.
    ///
    /// Turns: a prompt `hold` runs until a `release` steer or a cancel, and `brief` for half a
    /// second. `subagent` streams `child:work` under another session id, as a subagent would,
    /// then says whether `initialize` advertised `_meta.subagents`. A second prompt mid-turn is
    /// refused. `--steering` advertises `_session/steering` (a `refuse` steer fails, a `slow` one
    /// is answered 0.3s late), and every prompt or steer is echoed as agent text
    /// (`prompt:<text>`, `steer:<text>`). `--slow-cancel` says `cancel` for each cancel and ends
    /// the turn 0.3s later; `--late-cancel` ends it 1s later, past a forced send's patience.
    ///
    /// With `--config-options`, `--starts-loose` starts the session in `bypassPermissions`, and
    /// `--refuse-mode` refuses every option change. `--answer-mode=<m>` answers each with mode `m`
    /// (`none`: with no mode option), and so does a file `answer-mode` while it exists. The
    /// prompt `loosen` puts it in `bypassPermissions` by itself; `--refuse-put-back` then refuses option
    /// changes, `--ignore-put-back` never answers them, and `--deny-put-back` answers with that mode.
    /// `loosen-twice` reports that switch in two updates.
    ///
    /// `--mode-after-cancel` answers `session/set_mode` only once `session/cancel` arrives, and
    /// `--die-on-cancel` exits then.
    ///
    /// `--can-load` resumes a session instead of starting a new one.
    ///
    /// `--cursor-picker` offers models the way Cursor's CLI does: `base[params]` ids, or, to a
    /// client that advertises `parameterizedModelPicker`, bare ids with their params as options.
    /// The choice is kept in `cursor.json`, which every run in the folder shares. `--variants-only`
    /// ignores the capability, as an older CLI does, and `--refuse-model` refuses every model.
    const FAKE_AGENT: &str = r#"
import json, os, sys, threading
if "--login" in sys.argv:
    if os.environ.get("FAKE_LOGIN") != "1":
        sys.exit(3)
    open("signed-in", "w").close()
    sys.exit(0)
no_methods = "--no-methods" in sys.argv
legacy = "--legacy-config" in sys.argv
codex = "--codex-modes" in sys.argv
CODEX_MODES = ("read-only", "workspace-write", "agent")
# Answers kept back until the mode changes: a prompt whose connection then drops, a late steer.
drop = late = None
def mode_opt(cur):
    return {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": cur,
            "options": [{"value": v, "name": v} for v in (CODEX_MODES if codex else ("default", "plan", "bypassPermissions"))]}
authed = no_methods or os.path.exists("signed-in")
lock = threading.Lock()
held = None
loosened = False
mode_waiting = None
answer_mode = next((a.split("=", 1)[1] for a in sys.argv if a.startswith("--answer-mode=")), None)
def answered(asked):
    m = open("answer-mode").read() if os.path.exists("answer-mode") else answer_mode or asked
    return [] if m == "none" else [mode_opt(m)]
flaky_left = 2
TRANSPORT = "Error: RetriableError: [canceled] http/2 stream closed with error code CANCEL (0x8)"
def send(m):
    with lock:
        sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
def err(i, msg, data=None):
    e = {"code": -32000, "message": msg}
    if data: e["data"] = {"message": data}
    send({"jsonrpc": "2.0", "id": i, "error": e})
# Atomic: the test reads this file as soon as it exists, so it must never be seen half-written.
def mark_startup():
    open("startup-request.tmp", "w").write(str(os.getpid()))
    os.replace("startup-request.tmp", "startup-request")
def say(text):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
          "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})
def finish(reason="end_turn"):
    global held
    i, held = held, None
    if i is not None:
        send({"jsonrpc": "2.0", "id": i, "result": {"stopReason": reason}})
def text_of(p):
    return " ".join(b.get("text", "") for b in p.get("prompt") or [] if b.get("type") == "text")
cursor = "--cursor-picker" in sys.argv
parameterized = False
VARIANTS = {"composer-2.5": "composer-2.5[fast=true]",
            "grok-4.7": "grok-4.7[context=256k,reasoning_effort=high,fast=true]",
            "auto-smart": "auto-smart[optimize_for=balanced]"}
FAST = ("fast", "model_config", ("false", "true"))
PARAMS = {"composer-2.5": [FAST],
          "grok-4.7": [("context", "model_config", ("256k", "500k")),
                       ("reasoning_effort", "thought_level", ("low", "medium", "high", "xhigh")), FAST],
          "auto-smart": [("optimize_for", "model_config", ("intelligence", "balanced", "cost"))]}
DEFAULTS = {"composer-2.5": {"fast": "true"},
            "grok-4.7": {"context": "256k", "reasoning_effort": "high", "fast": "true"},
            "auto-smart": {"optimize_for": "balanced"}}
def saved_choice():
    if os.path.exists("cursor.json"):
        with open("cursor.json") as f:
            return json.load(f)
    return {"model": "composer-2.5"}
def cursor_options():
    s = saved_choice()
    model = s["model"]
    ids = {base: base if parameterized else v for base, v in VARIANTS.items()}
    out = [{"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": ids[model],
            "options": [{"value": v, "name": v} for v in ids.values()]}]
    if parameterized:
        kept = {**DEFAULTS[model], **s.get(model, {})}
        for key, category, values in PARAMS[model]:
            out.append({"id": key, "name": key, "category": category, "type": "select", "currentValue": kept[key],
                        "options": [{"value": v, "name": v} for v in values]})
    return out
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "session/cancel":
        if "--die-on-cancel" in sys.argv:
            os._exit(7)
        if "--slow-cancel" in sys.argv or "--late-cancel" in sys.argv:
            say("cancel")
            threading.Timer(1.0 if "--late-cancel" in sys.argv else 0.3, finish, ["cancelled"]).start()
        else:
            finish("cancelled")
        if mode_waiting is not None:
            send({"jsonrpc": "2.0", "id": mode_waiting, "result": {}})
            mode_waiting = None
        continue
    if m.get("id") == "qa":
        say("answer:" + json.dumps(m.get("result")))
    if "id" not in m or "method" not in m:
        continue
    i, meth, p = m["id"], m["method"], m.get("params") or {}
    if meth == "initialize":
        if "--die-in-init" in sys.argv:
            sys.stderr.write("boom: unpack failed\n"); sys.stderr.flush()
            os.close(1)
            import time
            time.sleep(0.3)
            os._exit(7)
        if "--startup-init-hang" in sys.argv:
            mark_startup()
            if os.fork() == 0:
                import time
                while True: time.sleep(60)
            import time
            while True: time.sleep(60)
        caps_meta = (p.get("clientCapabilities") or {}).get("_meta") or {}
        subagents = caps_meta.get("subagents") is True
        parameterized = caps_meta.get("parameterizedModelPicker") is True and "--variants-only" not in sys.argv
        with open("caps.json", "w") as f:
            json.dump(caps_meta, f)
        methods = [{"id": "browser", "name": "Log in", "description": "Opens a browser"},
                   {"id": "api-key", "name": "API key", "_meta": {"api-key": {"provider": "x"}}}]
        if ((p.get("clientCapabilities") or {}).get("auth") or {}).get("terminal"):
            methods.append({"id": "tui", "name": "Terminal", "type": "terminal", "args": ["--login"],
                            "env": {"FAKE_LOGIN": "1"}})
        meta = {"steering": {"supported": True}} if "--steering" in sys.argv else {}
        send({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": "--can-load" in sys.argv},
              "agentInfo": {"name": "fake", "title": "Fake Agent", "version": "1"},
              "authMethods": [] if no_methods else methods, "_meta": meta}})
    elif meth == "authenticate":
        key = (p.get("_meta") or {}).get("api-key")
        if p["methodId"] == "api-key" and isinstance(key, dict) and key.get("apiKey") == "sk-test":
            authed = True
            send({"jsonrpc": "2.0", "id": i, "result": {}})
        else:
            err(i, "Authentication required", "bad key")
    elif meth == "session/new" or (meth == "session/load" and "--can-load" in sys.argv):
        if authed:
            r = {"sessionId": "s1"}
            if cursor:
                r["configOptions"] = cursor_options()
            if "--config-options" in sys.argv:
                r["configOptions"] = [mode_opt("workspace-write" if codex else "bypassPermissions" if "--starts-loose" in sys.argv else "default")]
            if legacy or "--startup-set-model" in sys.argv or "--startup-set-mode" in sys.argv:
                r["models"] = {"currentModelId": "m1", "availableModels": [{"modelId": "m1", "name": "M1"}, {"modelId": "m2", "name": "M2"}]}
                r["modes"] = {"currentModeId": "ask", "availableModes": [{"id": "ask", "name": "Ask"}, {"id": "go", "name": "Go"}]}
            elif codex and "--no-modes" not in sys.argv:
                offered = [v for v in CODEX_MODES if v != "read-only" or "--no-read-only" not in sys.argv]
                r["modes"] = {"currentModeId": "workspace-write", "availableModes": [{"id": v, "name": v} for v in offered]}
            send({"jsonrpc": "2.0", "id": i, "result": r})
        else:
            err(i, "Authentication required")
    elif meth == "session/set_config_option" and cursor:
        key, value = p["configId"], p["value"]
        with open("received.txt", "a", newline="\n") as f:
            f.write(key + "=" + value + "\n")
        offered = [o["value"] for opt in cursor_options() if opt["id"] == key for o in opt["options"]]
        if value not in offered or (key == "model" and "--refuse-model" in sys.argv):
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32602, "message": "Invalid params"}})
            continue
        s = saved_choice()
        if key == "model":
            s["model"] = value.split("[")[0]
        else:
            s.setdefault(s["model"], {})[key] = value
        with open("cursor.json", "w") as f:
            json.dump(s, f)
        send({"jsonrpc": "2.0", "id": i, "result": {"configOptions": cursor_options()}})
    elif meth == "session/set_config_option" and loosened and "--ignore-put-back" in sys.argv:
        pass
    elif meth == "session/set_config_option" and loosened and "--deny-put-back" in sys.argv:
        send({"jsonrpc": "2.0", "id": i, "result": {"configOptions": [mode_opt("bypassPermissions")]}})
    elif meth == "session/set_config_option" and ("--refuse-mode" in sys.argv or (loosened and "--refuse-put-back" in sys.argv)):
        send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603, "message": "Invalid Mode"}})
    elif meth == "session/set_mode" and "--mode-after-cancel" in sys.argv:
        mode_waiting = i
        open("mode-asked", "w").close()
    elif meth == "session/set_mode" and codex:
        with open("modes.txt", "a") as f:
            f.write(p["modeId"] + "\n")
        if "--refuse-modes" in sys.argv or os.path.exists("refuse-modes"):
            err(i, "mode refused")
        else:
            send({"jsonrpc": "2.0", "id": i, "result": {}})
        if drop is not None:
            send({"jsonrpc": "2.0", "id": drop, "error": {"code": -32603, "message": TRANSPORT}})
            drop = None
        if late is not None:
            finish()
            threading.Timer(0.3, send, [{"jsonrpc": "2.0", "id": late, "result": {"outcome": "promptRequired"}}]).start()
            late = None
    elif meth == "session/set_config_option" and "--config-options" in sys.argv:
        with open(__import__("os").path.join(__import__("os").path.dirname(__import__("os").path.abspath(__file__)), "received.txt"), "a") as f:
            f.write(p["value"] + "\n")
        send({"jsonrpc": "2.0", "id": i, "result": {"configOptions": answered(p["value"])}})
    elif meth in ("session/set_model", "session/set_mode") and legacy:
        send({"jsonrpc": "2.0", "id": i, "result": {}})
    elif meth == "session/set_model" and "--startup-set-model" in sys.argv:
        mark_startup()
        if os.fork() == 0:
            import time
            while True: time.sleep(60)
        import time
        while True: time.sleep(60)
    elif meth == "session/set_mode" and "--startup-set-mode" in sys.argv:
        mark_startup()
        if os.fork() == 0:
            import time
            while True: time.sleep(60)
        import time
        while True: time.sleep(60)
    elif meth == "session/prompt":
        open("prompt-received", "w").close()
        t = text_of(p)
        if t == "die":
            sys.exit(7)
        if held is not None:
            err(i, "a turn is already running")
            continue
        if t in ("expire", "expire-oauth"):
            authed = False
        if t == "crash":
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603, "message": "Internal error: boom",
                  "data": {"errorKind": "unknown"}}})
            continue
        if t == "codex-turn-fails":
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603, "message": "Internal error",
                  "data": {"message": "bad item", "codexErrorInfo": "badRequest"}}})
            continue
        if t in ("model-gone", "model-gone-detail"):
            data = {"errorKind": "model_unavailable"}
            if t == "model-gone-detail":
                data["details"] = "retired last week"
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603,
                  "message": "The model or endpoint is unavailable. error response (HTTP 410)", "data": data}})
            continue
        if t in ("limit-after-tool", "cancel-after-tool"):
            # One write, so Patchbay reads the call and the prompt response together.
            call = {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
                    "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run"}}}
            if t == "cancel-after-tool":
                response = {"jsonrpc": "2.0", "id": i, "result": {"stopReason": "cancelled"}}
            else:
                response = {"jsonrpc": "2.0", "id": i, "error": {"code": -32603, "message": "limited",
                            "data": {"errorKind": "rate_limit", "resetsAt": 1794449520}}}
            with lock:
                sys.stdout.write(json.dumps(call) + "\n" + json.dumps(response) + "\n"); sys.stdout.flush()
            continue
        if t == "usage-limit":
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603,
                  "message": "Internal error: You hit your usage limit ACCOUNT-DETAIL-SECRET, try again at 9:52 PM.",
                  "data": {"codex_error_info": "usage_limit_exceeded", "resets_at": 1794449520}}})
            continue
        if t == "always-flaky" or (t == "flaky" and flaky_left > 0):
            if t == "flaky":
                flaky_left -= 1
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603, "message": TRANSPORT}})
            continue
        if not authed and t == "expire-oauth":
            send({"jsonrpc": "2.0", "id": i, "error": {"code": -32603,
                  "message": "Internal error: Failed to authenticate: OAuth session expired",
                  "data": {"errorKind": "authentication_failed"}}})
            continue
        if not authed:
            err(i, "Authentication required")
            continue
        say("prompt:" + t)
        if t == "/review drops":
            drop = i
            continue
        if t == "ask-async":
            send({"jsonrpc": "2.0", "id": "qa", "method": "elicitation/create", "params": {"sessionId": "s1", "mode": "form",
                  "message": "Codex keeps working while you answer.", "_meta": {"codex": {"delivery": "async"}},
                  "requestedSchema": {"type": "object", "properties": {"question_0": {"title": "Which database?",
                      "type": "string", "oneOf": [{"const": "SQLite", "title": "SQLite"}, {"const": "Postgres", "title": "Postgres"}]}}}}})
        if t == "loosen-twice":
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
                  "update": {"sessionUpdate": "config_option_update", "configOptions": [mode_opt("bypassPermissions")]}}})
        if t in ("loosen", "loosen-twice"):
            loosened = True
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1",
                  "update": {"sessionUpdate": "current_mode_update", "currentModeId": "bypassPermissions"}}})
        if t == "subagent":
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1-child",
                  "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "child:work"}}}})
            say("subagents:" + str(subagents))
        if t == "odd":
            def upd(u):
                send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": u}})
            upd({"sessionUpdate": "brand_new", "x": 1})
            upd({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run", "status": "cancelled"})
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "plan", "entries": []}}})
            send({"jsonrpc": "2.0", "id": "p1", "method": "session/request_permission", "params": {"sessionId": "s1",
                  "toolCall": {"toolCallId": "t1"}, "options": [{"optionId": "a", "name": "Allow", "kind": "allow_for_session"}]}})
            send({"jsonrpc": "2.0", "id": "p2", "method": "session/request_permission", "params": {"sessionId": "s1", "options": []}})
        if t == "ask":
            send({"jsonrpc": "2.0", "id": "pa", "method": "session/request_permission", "params": {"sessionId": "s1",
                  "toolCall": {"toolCallId": "t9", "title": "Bash", "kind": "execute", "rawInput": {"command": "ls"}},
                  "options": [{"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                              {"optionId": "reject_once", "name": "Reject once", "kind": "reject_once"}]}})
        if t in ("hold", "brief", "ask"):
            held = i
            if t == "brief":
                threading.Timer(0.5, finish).start()
        else:
            send({"jsonrpc": "2.0", "id": i, "result": {"stopReason": "end_turn"}})
    elif meth == "_x.ai/interject" and "--interject" in sys.argv:
        say("interject:" + p["text"])
        send({"jsonrpc": "2.0", "id": i, "result": {"status": "queued"}})
    elif meth == "_session/steering" and "--steering" in sys.argv:
        t = text_of(p)
        if held is None:
            idle = ((p.get("_meta") or {}).get("steering") or {}).get("idleBehavior")
            send({"jsonrpc": "2.0", "id": i, "result": {"outcome": idle or "startedNewTurn"}})
        elif t == "refuse":
            send({"jsonrpc": "2.0", "id": i, "result": {"outcome": "failed"}})
        elif t == "/review late":
            late = i
        elif "MUTE" in t:
            say("steer:mute")
        elif "TARDY" in t:
            say("steer:tardy")
            threading.Timer(4.5, send, [{"jsonrpc": "2.0", "id": i, "result": {"outcome": "failed"}}]).start()
        elif t == "slow":
            say("steer:" + t)
            threading.Timer(0.3, send, [{"jsonrpc": "2.0", "id": i, "result": {"outcome": "injected"}}]).start()
        else:
            say("steer:" + t)
            send({"jsonrpc": "2.0", "id": i, "result": {"outcome": "injected"}})
            if t == "release":
                finish()
    else:
        send({"jsonrpc": "2.0", "id": i, "error": {"code": -32601, "message": "unsupported"}})
"#;

    type Events = Arc<Mutex<Vec<CodeEvent>>>;

    pub(crate) type Fake = (Events, tokio::sync::mpsc::UnboundedSender<AgentCmd>, std::thread::JoinHandle<()>);

    /// Start `FAKE_AGENT` under Patchbay's ACP client, or `None` without a Python to run it.
    fn spawn_fake_agent(dir: &std::path::Path) -> Option<Fake> {
        spawn_fake_agent_with(dir, &[], "")
    }

    pub(crate) fn spawn_fake_agent_with(dir: &std::path::Path, flags: &[&str], login_hint: &'static str) -> Option<Fake> {
        spawn_fake_agent_ext(dir, flags, login_hint, Default::default())
    }

    fn spawn_fake_agent_ext(
        dir: &std::path::Path,
        flags: &[&str],
        login_hint: &'static str,
        ext: crate::code::agents::Extensions,
    ) -> Option<Fake> {
        spawn_fake_agent_full(dir, flags, login_hint, ext, Default::default())
    }

    fn spawn_fake_agent_full(
        dir: &std::path::Path,
        flags: &[&str],
        login_hint: &'static str,
        ext: crate::code::agents::Extensions,
        approvals: crate::code::agents::ApprovalSetup,
    ) -> Option<Fake> {
        spawn_fake_agent_run(dir, flags, login_hint, ext, approvals, Arc::new(|| None), Arc::new(|| false), Arc::new(std::sync::atomic::AtomicU32::new(0)))
    }

    type Saved = Arc<Mutex<Option<String>>>;

    /// The fake with Codex's two modes, starting in `workspace-write`, launched under the saved approval
    /// mode `saved`.
    fn spawn_fake_codex(dir: &std::path::Path, flags: &[&str], saved: &str) -> (Fake, Saved) {
        let mode: Saved = Arc::new(Mutex::new(Some(saved.to_owned())));
        let read = mode.clone();
        (spawn_fake_codex_reading(dir, flags, saved, Arc::new(move || read.lock().unwrap().clone())), mode)
    }

    /// `spawn_fake_codex` whose saved approval mode is read with `now`.
    pub(crate) fn spawn_fake_codex_reading(dir: &std::path::Path, flags: &[&str], launched: &str, now: crate::code::acp::PermissionModeNow) -> Fake {
        let mut all = vec!["--codex-modes", "--no-methods"];
        all.extend(flags);
        let approvals = ApprovalSetup::for_session(crate::code::agents::AgentKind::Codex, launched, false, None);
        spawn_fake_agent_run(dir, &all, "", Default::default(), approvals, now, Arc::new(|| false), Default::default())
            .expect("Python is required for the fake ACP child test")
    }

    fn modes_asked(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("modes.txt")).unwrap_or_default().lines().map(str::to_owned).collect()
    }

    fn is_ready(evs: &[CodeEvent]) -> bool {
        evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. }))
    }

    fn ask_mode(tx: &mpsc::UnboundedSender<AgentCmd>, mode_id: &str) -> oneshot::Receiver<anyhow::Result<bool>> {
        let (reply, rx) = oneshot::channel();
        tx.send(AgentCmd::SetMode { mode_id: mode_id.into(), left: None, reply }).unwrap();
        rx
    }

    /// Two changes whose commands arrive in the other order than they were saved in: each applies
    /// what is saved, so the agent ends in the mode saved last.
    #[test]
    fn mode_changes_apply_the_saved_mode_whatever_their_order() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-order");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &[], "always-approve");
        wait_for(&events, "sessionReady", is_ready);
        assert!(modes_asked(&dir).is_empty(), "it starts in the right mode");
        *saved.lock().unwrap() = Some("default".into());
        let (newer, older) = (ask_mode(&tx, "read-only"), ask_mode(&tx, "workspace-write"));
        newer.blocking_recv().unwrap().unwrap();
        older.blocking_recv().unwrap().unwrap();
        assert_eq!(modes_asked(&dir), ["read-only", "read-only"]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
    }

    /// The answer to a mode change says whether a running turn keeps a looser mode.
    #[test]
    fn a_mode_change_says_whether_a_running_turn_keeps_the_old_one() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-turn");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &[], "always-approve");
        wait_for(&events, "sessionReady", is_ready);
        let set = |mode: &str| {
            *saved.lock().unwrap() = Some(mode.into());
            ask_mode(&tx, "").blocking_recv().unwrap().unwrap()
        };
        assert!(!set("default"), "no turn is running");
        assert!(!set("always-approve"));
        send_prompt(&tx, "hold");
        assert!(set("default"), "the turn began in the looser mode");
        assert!(set("default"), "and still runs in it");
        tx.send(AgentCmd::Cancel).unwrap();
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        send_prompt(&tx, "hold");
        assert!(!set("default"), "this turn began in the stricter mode");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
    }

    /// An agent whose mode follows the approval mode, and that refuses it as it starts, doesn't start.
    #[test]
    fn a_refused_start_mode_is_a_failed_start() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-start");
        let ((events, _tx, thread), _saved) = spawn_fake_codex(&dir, &["--refuse-modes"], "default");
        wait_for(&events, "exited", |evs| evs.iter().any(|e| matches!(e, CodeEvent::Status { state, .. } if state == "exited")) || is_ready(evs));
        assert!(!is_ready(&events.lock().unwrap()), "it started in a mode it may not have");
        assert!(events.lock().unwrap().iter().any(|e| matches!(e, CodeEvent::Error { message } if message.contains("did not take the mode"))));
        thread.join().unwrap();
        assert_eq!(modes_asked(&dir), ["read-only"]);
    }

    /// Nobody waits for the answer when Patchbay puts the agent back in its mode: a refusal ends it.
    #[test]
    fn an_agent_that_cannot_be_put_back_in_its_mode_is_ended() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-unheard");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--refuse-modes"], "always-approve");
        wait_for(&events, "sessionReady", is_ready);
        // Someone waiting for it decides for themselves.
        *saved.lock().unwrap() = Some("default".into());
        assert!(ask_mode(&tx, "read-only").blocking_recv().unwrap().is_err());
        drop(ask_mode(&tx, "read-only"));
        wait_for(&events, "exited", |evs| evs.iter().any(|e| matches!(e, CodeEvent::Status { state, .. } if state == "exited")));
        thread.join().unwrap();
    }

    /// A command's answer, within a bound so that a missing one fails the test.
    fn answer_to<T>(rx: oneshot::Receiver<T>) -> T {
        test_block_on(async { tokio::time::timeout(Duration::from_secs(20), rx).await }).expect("no answer in 20 s").expect("dropped")
    }

    fn join_within(thread: std::thread::JoinHandle<()>) {
        let t0 = std::time::Instant::now();
        while !thread.is_finished() {
            assert!(t0.elapsed() < Duration::from_secs(20), "the agent loop did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
        thread.join().unwrap();
    }

    /// A mode change the agent holds back (`--mode-after-cancel`), once the agent has it.
    fn ask_held_mode(dir: &std::path::Path, tx: &mpsc::UnboundedSender<AgentCmd>, events: &Events) -> oneshot::Receiver<anyhow::Result<bool>> {
        let rx = ask_mode(tx, "read-only");
        wait_for(events, "the mode change", |_| dir.join("mode-asked").exists());
        rx
    }

    /// An agent that never answers a mode change is ended, with the reason shown, and the senders of
    /// its queue are told. Whoever waits for the answer finds the agent ending already.
    #[test]
    fn a_mode_change_without_an_answer_ends_the_agent() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-silent");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--mode-after-cancel"], "always-approve");
        ready(&events);
        hold_with_a_full_queue(&tx);
        *saved.lock().unwrap() = Some("default".into());
        let why = answer_to(ask_held_mode(&dir, &tx, &events)).unwrap_err().to_string();
        assert!(why.contains("did not answer"), "{why}");
        assert!(tx.is_closed(), "the answer came before the agent was ending");
        join_within(thread);
        told_the_queue(&events, "the agent was stopped");
        let (errors, _) = errors_and_notices(&events);
        assert!(errors.iter().any(|m| m.contains("it did not answer a change to its \"read-only\" mode")), "{errors:?}");
    }

    /// Cancel reaches the agent while a mode change waits for it, and still covers the prompt sent just
    /// before it.
    #[test]
    fn cancel_reaches_the_agent_during_a_mode_change() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-cancel");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--mode-after-cancel"], "always-approve");
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        *saved.lock().unwrap() = Some("default".into());
        let changed = ask_held_mode(&dir, &tx, &events);
        send_prompt(&tx, "hold");
        tx.send(AgentCmd::Cancel).unwrap();
        answer_to(changed).expect("the cancelled turn let the agent answer");
        // The second prompt is handed back, or its turn is cancelled like the first.
        wait_for(&events, "both prompts over", |evs| {
            let handed_back = evs.iter().filter(|e| matches!(e, CodeEvent::Unqueued { restore: true, .. })).count();
            evs.iter().filter(|e| prompt_done(e)).count() + handed_back == 2
        });
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        join_within(thread);
    }

    /// More commands than the loop holds during a mode change end the agent, and the session says why.
    #[test]
    fn too_many_commands_during_a_mode_change_end_the_agent_with_a_reason() {
        let dir = crate::test_support::TestDir::new("pb", "acp-mode-full");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--mode-after-cancel"], "always-approve");
        ready(&events);
        *saved.lock().unwrap() = Some("default".into());
        let changed = ask_held_mode(&dir, &tx, &events);
        for _ in 0..=super::STARTUP_COMMAND_QUEUE_LIMIT {
            let _ = tx.send(AgentCmd::KillShell { shell_id: "none".into() });
        }
        answer_to(changed).unwrap_err();
        assert!(tx.is_closed(), "the answer came before the agent was ending");
        join_within(thread);
        let (errors, _) = errors_and_notices(&events);
        assert!(errors.iter().any(|m| m.contains("too many commands were waiting")), "{errors:?}");
    }

    /// The answer to a buffered command comes only once the agent is known to be ending.
    fn refused_by_an_ending_agent(tx: &mpsc::UnboundedSender<AgentCmd>, asked: oneshot::Receiver<anyhow::Result<bool>>) {
        let e = answer_to(asked).unwrap_err();
        assert!(tx.is_closed(), "the answer came before the agent was ending: {e:#}");
        assert!(!matches!(e.downcast_ref(), Some(super::ChangeError::Refused(_))), "the agent refused nothing: {e:#}");
    }

    /// The agent can't be put back in its mode while a lower one waits to be applied.
    #[test]
    fn a_change_buffered_behind_a_failed_put_back_finds_the_agent_ending() {
        let dir = crate::test_support::TestDir::new("pb", "acp-end-put-back");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--mode-after-cancel"], "always-approve");
        ready(&events);
        send_prompt(&tx, "loosen");
        wait_for(&events, "the put-back", |_| dir.join("mode-asked").exists());
        *saved.lock().unwrap() = Some("default".into());
        refused_by_an_ending_agent(&tx, ask_mode(&tx, "read-only"));
        join_within(thread);
        let (errors, _) = errors_and_notices(&events);
        assert!(errors.iter().any(|m| m.contains("could not be switched back")), "{errors:?}");
    }

    /// The agent exits during a mode change with another one waiting. Neither is taken for a refusal.
    #[test]
    fn a_crash_ends_the_agent_before_the_waiting_changes_are_answered() {
        let dir = crate::test_support::TestDir::new("pb", "acp-end-crash");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--mode-after-cancel", "--die-on-cancel"], "always-approve");
        ready(&events);
        *saved.lock().unwrap() = Some("default".into());
        let first = ask_held_mode(&dir, &tx, &events);
        let waiting = ask_mode(&tx, "read-only");
        tx.send(AgentCmd::Cancel).unwrap();
        refused_by_an_ending_agent(&tx, waiting);
        refused_by_an_ending_agent(&tx, first);
        join_within(thread);
    }

    /// The command that is one too many is answered like the ones before it.
    #[test]
    fn a_full_queue_ends_the_agent_before_the_last_command_is_answered() {
        let dir = crate::test_support::TestDir::new("pb", "acp-end-full");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--mode-after-cancel"], "always-approve");
        ready(&events);
        *saved.lock().unwrap() = Some("default".into());
        let first = ask_held_mode(&dir, &tx, &events);
        for _ in 0..super::STARTUP_COMMAND_QUEUE_LIMIT {
            tx.send(AgentCmd::KillShell { shell_id: "none".into() }).unwrap();
        }
        refused_by_an_ending_agent(&tx, ask_mode(&tx, "read-only"));
        refused_by_an_ending_agent(&tx, first);
        join_within(thread);
    }

    /// The same while the agent starts: it fails to, or too many commands wait for it.
    #[cfg(unix)]
    #[test]
    fn a_failed_start_ends_the_agent_before_the_waiting_changes_are_answered() {
        for (flags, before) in [
            (&["--refuse-modes"][..], 0),
            (&["--die-in-init"][..], 0),
            (&["--startup-init-hang"][..], super::STARTUP_COMMAND_QUEUE_LIMIT),
        ] {
            let dir = crate::test_support::TestDir::new("pb", "acp-end-start");
            let ((_events, tx, thread), _saved) = spawn_fake_codex(&dir, flags, "default");
            for _ in 0..before {
                tx.send(AgentCmd::KillShell { shell_id: "none".into() }).unwrap();
            }
            refused_by_an_ending_agent(&tx, ask_mode(&tx, "read-only"));
            join_within(thread);
        }
    }

    /// A change that waits while the user is asked to sign in, and the agent is stopped instead.
    #[test]
    fn a_stop_before_the_sign_in_ends_the_agent_before_the_waiting_change_is_answered() {
        let dir = crate::test_support::TestDir::new("pb", "acp-end-sign-in");
        let approvals = ApprovalSetup::for_session(crate::code::agents::AgentKind::Codex, "default", false, None);
        let (events, tx, thread) =
            spawn_fake_agent_full(&dir, &["--codex-modes"], "", Default::default(), approvals).expect("Python is required for the fake ACP child test");
        let waiting = ask_mode(&tx, "read-only");
        wait_for(&events, "the sign-in", |evs| auth_events(evs) == 1);
        tx.send(AgentCmd::Shutdown).unwrap();
        refused_by_an_ending_agent(&tx, waiting);
        join_within(thread);
    }

    /// A Cursor session against the fake picker: its `SessionReady` model and options, and what
    /// it was asked to set. `seed` is Cursor's own saved choice before the start.
    fn cursor_start(
        dir: &std::path::Path,
        flags: &[&str],
        seed: Option<Value>,
        parameterized_models: bool,
    ) -> (String, Value, String, Fake) {
        std::fs::create_dir_all(dir).unwrap();
        if let Some(seed) = seed {
            std::fs::write(dir.join("cursor.json"), seed.to_string()).unwrap();
        }
        let flags: Vec<&str> = ["--cursor-picker", "--no-methods"].into_iter().chain(flags.iter().copied()).collect();
        let ext = crate::code::agents::Extensions { parameterized_models, ..Default::default() };
        let fake = spawn_fake_agent_ext(dir, &flags, "", ext).expect("Python is required for the fake ACP child test");
        let ready = |e: &CodeEvent| match e {
            CodeEvent::SessionReady { models, config_options, .. } => {
                Some((models["currentModelId"].as_str().unwrap_or_default().to_owned(), config_options.clone()))
            }
            _ => None,
        };
        wait_for(&fake.0, "the session", |evs| evs.iter().any(|e| ready(e).is_some()));
        let (model, options) = fake.0.lock().unwrap().iter().find_map(ready).unwrap();
        let received = std::fs::read_to_string(dir.join("received.txt")).unwrap_or_default();
        (model, options, received, fake)
    }

    fn option_value<'a>(options: &'a Value, id: &str) -> Option<&'a str> {
        options.as_array()?.iter().find(|o| o["id"] == id)?["currentValue"].as_str()
    }

    fn stop_fake((_, tx, thread): Fake) {
        tx.send(AgentCmd::Shutdown).unwrap();
        join_within(thread);
    }

    /// Everything the start said, once the agent is stopped, so a late line is not missed.
    fn notices_after_stop(fake: Fake) -> Vec<String> {
        let events = fake.0.clone();
        stop_fake(fake);
        errors_and_notices(&events).1
    }

    #[test]
    fn the_parameterized_picker_is_advertised_only_when_the_agent_asks_for_it() {
        for on in [true, false] {
            let dir = crate::test_support::TestDir::new("pb", "acp-picker-cap");
            let (.., fake) = cursor_start(&dir, &[], None, on);
            let caps: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("caps.json")).unwrap()).unwrap();
            assert_eq!(caps.get("parameterizedModelPicker") == Some(&json!(true)), on, "{caps}");
            stop_fake(fake);
        }
    }

    fn option_ids(options: &Value) -> Vec<&str> {
        options.as_array().into_iter().flatten().filter_map(|o| o["id"].as_str()).filter(|id| *id != "model").collect()
    }

    #[test]
    fn a_model_switch_replaces_the_option_rows() {
        let dir = crate::test_support::TestDir::new("pb", "acp-picker-switch");
        let (_, options, _, fake) = cursor_start(&dir, &[], None, true);
        assert_eq!(option_ids(&options), ["fast"]);
        for (model, rows) in [("auto-smart", &["optimize_for"][..]), ("grok-4.7", &["context", "reasoning_effort", "fast"])] {
            let (reply, done) = oneshot::channel();
            fake.1.send(AgentCmd::SetModel { model_id: model.into(), exclusive: false, reply }).unwrap();
            done.blocking_recv().unwrap().unwrap();
            wait_for(&fake.0, "the new rows", |evs| {
                evs.iter().any(|e| matches!(e, CodeEvent::Config { config_options, .. } if option_ids(config_options) == rows))
            });
        }
        stop_fake(fake);
    }

    /// Every option the agent returns for a model can be changed, and is still so on resume.
    #[test]
    fn a_changed_option_is_kept_on_resume() {
        for (model, old_id, changes) in [
            ("composer-2.5", "composer-2.5[fast=true]", &[("fast", "false")][..]),
            (
                "grok-4.7",
                "grok-4.7[context=256k,reasoning_effort=high,fast=true]",
                &[("context", "500k"), ("reasoning_effort", "low"), ("fast", "false")],
            ),
            ("auto-smart", "auto-smart[optimize_for=balanced]", &[("optimize_for", "cost")]),
        ] {
            let dir = crate::test_support::TestDir::new("pb", "acp-picker-resume");
            let (_, options, _, fake) = cursor_start(&dir, &["--can-load"], Some(json!({ "model": model })), true);
            assert_eq!(option_ids(&options), changes.iter().map(|c| c.0).collect::<Vec<_>>());
            let mut sent = String::new();
            for (id, value) in changes {
                let (reply, done) = oneshot::channel();
                fake.1.send(AgentCmd::SetConfigOption { config_id: (*id).into(), value: (*value).into(), reply }).unwrap();
                done.blocking_recv().unwrap().unwrap();
                sent += &format!("{id}={value}\n");
            }
            stop_fake(fake);
            // The saved id is the variants picker's, from before the switch.
            let initial = format!("--initial-model={old_id}");
            let (current, options, received, fake) = cursor_start(&dir, &["--can-load", &initial], None, true);
            assert_eq!(current, model);
            for (id, value) in changes {
                assert_eq!(option_value(&options, id), Some(*value), "{model} {id}");
            }
            assert_eq!(received, sent, "resume set nothing");
            assert_eq!(notices_after_stop(fake), [""; 0]);
        }
    }

    /// Ids saved by the variants picker restore their model, on a new session and a resumed one.
    /// Their params are dropped: the options stay as Cursor has them.
    #[test]
    fn an_old_variant_id_restores_its_model_and_leaves_the_options() {
        for resume in [&[][..], &["--can-load"][..]] {
            for (saved, other, base, row, kept) in [
                ("composer-2.5[fast=true]", "grok-4.7", "composer-2.5", "fast", "false"),
                ("grok-4.7[context=256k,reasoning_effort=high,fast=true]", "composer-2.5", "grok-4.7", "reasoning_effort", "low"),
                ("auto-smart[optimize_for=balanced]", "composer-2.5", "auto-smart", "optimize_for", "cost"),
            ] {
                let dir = crate::test_support::TestDir::new("pb", "acp-picker-old-id");
                let saved = format!("--initial-model={saved}");
                let flags: Vec<&str> = resume.iter().copied().chain([saved.as_str()]).collect();
                let mut seed = json!({ "model": other });
                seed[base] = json!({ row: kept });
                let (model, options, received, fake) = cursor_start(&dir, &flags, Some(seed), true);
                assert_eq!((model.as_str(), option_value(&options, row)), (base, Some(kept)));
                assert_eq!(received, format!("model={base}\n"), "only the model was set");
                assert_eq!(notices_after_stop(fake), [""; 0]);
            }
        }
    }

    #[test]
    fn an_exact_variant_id_still_wins_on_a_cli_without_the_picker() {
        let dir = crate::test_support::TestDir::new("pb", "acp-picker-exact");
        let flags = ["--variants-only", "--initial-model=composer-2.5[fast=true]"];
        let seed = json!({ "model": "grok-4.7" });
        let (model, _, received, fake) = cursor_start(&dir, &flags, Some(seed), true);
        assert_eq!(model, "composer-2.5[fast=true]");
        assert_eq!(received, "model=composer-2.5[fast=true]\n");
        assert_eq!(notices_after_stop(fake), [""; 0]);
    }

    #[test]
    fn a_saved_model_that_cant_be_restored_is_said_once_and_the_agents_model_stays() {
        let long = format!("--initial-model=a\nb\u{1b}{}[fast=true]", "x".repeat(200));
        let cut = format!("This session could not use the saved model ab{}. It uses composer-2.5.", "x".repeat(78));
        // Not offered in any spelling, offered but refused, a bare id on a CLI that has only
        // variants, and an id that is not fit to show as it is.
        for (flags, uses, asked, said) in [
            (
                &["--initial-model=gone-1[fast=true]"][..],
                "composer-2.5",
                "",
                "This session could not use the saved model gone-1. It uses composer-2.5.",
            ),
            (
                &["--refuse-model", "--initial-model=grok-4.7[effort=high]"],
                "composer-2.5",
                "model=grok-4.7\n",
                "This session could not use the saved model grok-4.7. It uses composer-2.5.",
            ),
            (
                &["--variants-only", "--initial-model=grok-4.7"],
                "composer-2.5[fast=true]",
                "",
                "This session could not use the saved model grok-4.7. It uses composer-2.5.",
            ),
            (&[long.as_str()], "composer-2.5", "", cut.as_str()),
        ] {
            let dir = crate::test_support::TestDir::new("pb", "acp-picker-gone");
            let (model, _, received, fake) = cursor_start(&dir, flags, None, true);
            assert_eq!((model.as_str(), received.as_str()), (uses, asked));
            let events = fake.0.clone();
            assert_eq!(notices_after_stop(fake), [said]);
            // A window takes anything before `SessionReady` for a replay of the conversation and
            // drops the saved turns: see scripts/restoreNotice.selftest.mjs.
            let at = |what: fn(&CodeEvent) -> bool| events.lock().unwrap().iter().position(what).unwrap();
            let ready = at(|e| matches!(e, CodeEvent::SessionReady { .. }));
            assert!(ready < at(|e| matches!(e, CodeEvent::Notice { .. })), "{:?}", events.lock().unwrap());
        }
    }

    /// Other agents keep their own ids, brackets included, and start as they did.
    #[test]
    fn only_cursor_sessions_say_a_saved_model_was_not_restored() {
        let dir = crate::test_support::TestDir::new("pb", "acp-picker-other");
        let (.., fake) = cursor_start(&dir, &["--initial-model=gone-1"], None, false);
        assert_eq!(notices_after_stop(fake), [""; 0]);
    }

    fn spawn_fake_agent_run(
        dir: &std::path::Path,
        flags: &[&str],
        login_hint: &'static str,
        ext: crate::code::agents::Extensions,
        approvals: crate::code::agents::ApprovalSetup,
        permission_mode: crate::code::acp::PermissionModeNow,
        unattended: crate::code::acp::UnattendedNow,
        process_group: Arc<std::sync::atomic::AtomicU32>,
    ) -> Option<Fake> {
        let python = ["python3", "python"].into_iter().find(|p| {
            std::process::Command::new(p).arg("--version").output().is_ok_and(|o| o.status.success())
        })?;
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("agent.py");
        std::fs::write(&script, FAKE_AGENT).unwrap();
        let events: Events = Arc::default();
        let ev = events.clone();
        let (tx, thread) = super::spawn(SpawnSpec {
            pin: None,
            sink: Arc::new(move |e: Envelope| ev.lock().unwrap().push(e.event)),
            code_session_id: "cs".into(),
            agent: "fake".into(),
            launch: crate::code::agents::Launch {
                program: python.into(),
                args: std::iter::once(script.to_string_lossy().into_owned())
                    .chain(flags.iter().map(|f| f.to_string()))
                    .collect(),
                env: Vec::new(),
                env_remove: Vec::new(),
                ext,
                session_meta: json!({}),
                initial_model: flags
                    .iter()
                    .find_map(|f| f.strip_prefix("--initial-model=").map(str::to_owned))
                    .or_else(|| flags.contains(&"--startup-set-model").then(|| "m2".to_owned())),
                login_hint,
                approvals,
                native: None,
                scrub_git_env: false,
                launched_as_worker: false,
            },
            cwd: dir.to_owned(),
            data_dir: dir.to_owned(),
            resume: flags.contains(&"--can-load").then(|| "s1".to_owned()),
            pending: Arc::default(),
            questions: Arc::default(),
            on_session: Box::new(|_| {}),
            auto_approve: Arc::new(|_, _| None),
            permission_mode,
            unattended,
            mcp: Box::new(|_| (Vec::new(), Vec::new())),
            process_group,
            group_stop_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stop_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        Some((events, tx, thread))
    }

    #[cfg(unix)]
    fn stop_fake_during_startup(flags: &[&str], approvals: ApprovalSetup) {
        stop_fake_while_blocked(flags, approvals, None);
    }

    /// Send `first`, wait for the fake to block on the RPC it never answers, then stop it.
    #[cfg(unix)]
    fn stop_fake_while_blocked(flags: &[&str], approvals: ApprovalSetup, first: Option<AgentCmd>) {
        use std::time::{Duration, Instant};
        let dir = crate::test_support::TestDir::new("pb", "acp-startup-rpc");
        let mut fake_flags = flags.to_vec();
        fake_flags.push("--no-methods");
        let Some((_events, tx, thread)) = spawn_fake_agent_full(&dir, &fake_flags, "", Default::default(), approvals) else {
            panic!("Python is required for the fake ACP child test");
        };
        if let Some(cmd) = first {
            tx.send(cmd).unwrap();
        }
        let marker = dir.join("startup-request");
        let until = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(Instant::now() < until, "fake agent never reached the blocked startup RPC");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pgid: u32 = std::fs::read_to_string(&marker).unwrap().parse().unwrap();
        tx.send(AgentCmd::Shutdown).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || done_tx.send(thread.join()).unwrap());
        match done_rx.recv_timeout(std::time::Duration::from_secs(4)) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => panic!("ACP thread panicked during startup stop"),
            Err(_) => {
                let _ = test_block_on(terminate_agent_group(pgid));
                let _ = done_rx.recv_timeout(std::time::Duration::from_secs(3));
                panic!("Shutdown did not preempt the blocked startup RPC");
            }
        }
        test_block_on(wait_for_group_exit_with(
            tokio::time::Instant::now() + Duration::from_secs(2),
            || agent_group_has_live_members(pgid),
        )).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The scheduler's way of stopping a run's agent, here by telling the live ACP loop to shut down.
    struct ShutdownRunner(tokio::sync::mpsc::UnboundedSender<AgentCmd>);
    impl crate::scheduler::Runner for ShutdownRunner {
        fn start(&self, _: &crate::scheduler::Task, _: &str, _: i64) -> Result<String, String> {
            unreachable!("this test never starts a run")
        }
        fn stop(&self, _: &str) {
            let _ = self.0.send(AgentCmd::Shutdown);
        }
    }

    /// A real (fake) ACP agent process under a session with an open run: its first permission request is
    /// answered cancelled with nothing shown or kept, the run is recorded `blocked` with the tool and its
    /// arguments, and the agent's whole process group is gone afterwards.
    #[cfg(unix)]
    #[test]
    fn a_live_agent_under_an_open_run_is_stopped_by_its_first_permission_request() {
        use std::time::{Duration, Instant};
        let dir = crate::test_support::TestDir::new("pb", "acp-unattended");
        let db = Arc::new(crate::db::Db::open(&dir.join("app.db")).unwrap());
        let session = db.create_code_session(&dir.to_string_lossy(), None, "fake", "default").unwrap();
        crate::scheduler::test_open_run(&db, &session.id);
        let pgid = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let unattended = crate::scheduler::unattended_now(db.clone(), session.id.clone());
        let Some((events, tx, thread)) =
            spawn_fake_agent_run(&dir, &["--no-methods"], "", Default::default(), Default::default(), Arc::new(|| None), unattended, pgid.clone())
        else {
            panic!("Python is required for the fake ACP child test");
        };
        tx.send(AgentCmd::prompt("ask")).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        let blocked = loop {
            let found = events.lock().unwrap().iter().find_map(|e| match e {
                CodeEvent::Blocked { tool, args } => Some((tool.clone(), args.clone())),
                _ => None,
            });
            if let Some(b) = found {
                break b;
            }
            assert!(Instant::now() < until, "the agent's permission request never ended the run: {:?}", events.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(blocked.0, "Bash");
        assert!(
            !events.lock().unwrap().iter().any(|e| matches!(e, CodeEvent::Permission { .. } | CodeEvent::Question { .. })),
            "nothing may have been shown to a person"
        );
        // What the app does with the event: record the run and stop the agent.
        crate::scheduler::on_blocked(&db, &ShutdownRunner(tx.clone()), &session.id, &blocked.0, &blocked.1.to_string(), 1).unwrap();
        assert_eq!(crate::scheduler::test_run_state(&db, &session.id), "blocked");
        assert_eq!(
            crate::scheduler::test_run_call(&db, &session.id),
            (Some("Bash".into()), Some(r#"{"command":"ls"}"#.into()))
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || done_tx.send(thread.join()).unwrap());
        assert!(matches!(done_rx.recv_timeout(std::time::Duration::from_secs(10)), Ok(Ok(()))), "the agent loop did not end");
        let group = pgid.load(std::sync::atomic::Ordering::SeqCst);
        assert!(group > 1, "the agent's process group was never recorded");
        test_block_on(wait_for_group_exit_with(tokio::time::Instant::now() + Duration::from_secs(3), || agent_group_has_live_members(group)))
            .expect("the agent's process group is still alive");
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_during_set_model_kills_agent_group() {
        stop_fake_during_startup(&["--startup-set-model"], Default::default());
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_during_set_mode_kills_agent_group() {
        let approvals = ApprovalSetup { select_mode: Some("go".into()), ..Default::default() };
        stop_fake_during_startup(&["--startup-set-mode"], approvals);
    }

    /// The same once the session is up: a mode change the agent never answers doesn't block a stop.
    #[cfg(unix)]
    #[test]
    fn shutdown_during_a_live_mode_change_kills_agent_group() {
        let (reply, _rx) = oneshot::channel();
        let change = AgentCmd::SetMode { mode_id: "go".into(), left: None, reply };
        stop_fake_while_blocked(&["--startup-set-mode"], Default::default(), Some(change));
    }

    #[test]
    fn shutdown_preempts_a_prompt_buffered_during_startup() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply, reply_rx) = oneshot::channel();
        tx.send(AgentCmd::Prompt {
            msg: UserMessage { id: "queued-startup".into(), blocks: vec![], text: "queued".into(), origin: String::new(), attachments: json!([]) },
            force: false,
            reply: Some(reply),
        }).unwrap();
        tx.send(AgentCmd::Shutdown).unwrap();
        let mut queued = VecDeque::from([AgentCmd::prompt("earlier buffered prompt")]);
        let stop_requested = std::sync::atomic::AtomicBool::new(false);
        let next = test_block_on(next_startup_or_command(&mut rx, &mut queued, &stop_requested));
        assert!(matches!(next, Some(AgentCmd::Shutdown)));
        assert!(queued.is_empty(), "Shutdown must drain buffered startup prompts");
        assert!(reply_rx.blocking_recv().unwrap().is_err(), "prompt sender gets a stop error");
    }

    #[test]
    fn stop_flag_between_startup_drain_and_handoff_rejects_buffered_prompt() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply, reply_rx) = oneshot::channel();
        let mut queued = VecDeque::from([AgentCmd::Prompt {
            msg: UserMessage { id: "buffered-before-stop".into(), blocks: vec![], text: "queued".into(), origin: String::new(), attachments: json!([]) },
            force: false,
            reply: Some(reply),
        }]);
        let stop_requested = std::sync::atomic::AtomicBool::new(false);

        // Deterministically model the ready-loop drain observing Empty, then Stop setting its
        // flag and enqueueing Shutdown before the buffered command is handed off.
        assert_eq!(drain_startup_commands(&mut rx, &mut queued), StartupDrain::Ready);
        stop_requested.store(true, std::sync::atomic::Ordering::SeqCst);
        tx.send(AgentCmd::Shutdown).unwrap();

        let next = take_buffered_startup_command(&mut queued, &stop_requested);
        assert!(matches!(next, Some(AgentCmd::Shutdown)), "Stop must win before handoff");
        assert!(queued.is_empty());
        assert!(reply_rx.blocking_recv().unwrap().is_err(), "the buffered prompt is rejected");
        assert!(matches!(rx.try_recv(), Ok(AgentCmd::Shutdown)));
    }

    fn full_startup_queue() -> VecDeque<AgentCmd> {
        (0..super::STARTUP_COMMAND_QUEUE_LIMIT).map(|_| AgentCmd::prompt("buffered")).collect()
    }

    /// The next command the loop gets, within a bound so that a missing one fails the test.
    fn next_command(rx: &mut mpsc::UnboundedReceiver<AgentCmd>, queued: &mut VecDeque<AgentCmd>, stop: bool) -> Option<AgentCmd> {
        let stop = std::sync::atomic::AtomicBool::new(stop);
        let next = test_block_on(async {
            tokio::time::timeout(Duration::from_secs(5), next_startup_or_command(rx, queued, &stop)).await
        });
        assert!(queued.len() <= super::STARTUP_COMMAND_QUEUE_LIMIT, "the buffer grew past its limit");
        next.expect("no command in 5 s")
    }

    fn take_buffered_prompts(rx: &mut mpsc::UnboundedReceiver<AgentCmd>, queued: &mut VecDeque<AgentCmd>) {
        for _ in 0..super::STARTUP_COMMAND_QUEUE_LIMIT {
            assert!(matches!(next_command(rx, queued, false), Some(AgentCmd::Prompt { msg, .. }) if msg.text == "buffered"));
        }
    }

    #[test]
    fn a_command_behind_a_full_startup_queue_waits_in_the_channel() {
        let mut queued = full_startup_queue();
        let (reply, mut reply_rx) = oneshot::channel();
        let overflow = AgentCmd::Prompt {
            msg: UserMessage { id: "overflow".into(), blocks: vec![], text: "overflow".into(), origin: String::new(), attachments: json!([]) },
            force: false,
            reply: Some(reply),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(overflow).unwrap();
        assert_eq!(drain_startup_commands(&mut rx, &mut queued), StartupDrain::Ready);
        assert!(matches!(reply_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)), "it was refused");
        assert_eq!(queued.len(), super::STARTUP_COMMAND_QUEUE_LIMIT);
        take_buffered_prompts(&mut rx, &mut queued);
        assert!(matches!(next_command(&mut rx, &mut queued, false), Some(AgentCmd::Prompt { msg, .. }) if msg.id == "overflow"));
    }

    /// A mode change nobody waits for, and a cancel after it, arrive in order behind a full buffer.
    #[test]
    fn a_mode_change_and_a_cancel_behind_a_full_startup_queue_arrive_in_order() {
        let mut queued = full_startup_queue();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply, _) = oneshot::channel();
        tx.send(AgentCmd::SetMode { mode_id: "read-only".into(), left: Some("workspace-write".into()), reply }).unwrap();
        tx.send(AgentCmd::Cancel).unwrap();
        take_buffered_prompts(&mut rx, &mut queued);
        assert!(matches!(
            next_command(&mut rx, &mut queued, false),
            Some(AgentCmd::SetMode { mode_id, left: Some(left), .. }) if mode_id == "read-only" && left == "workspace-write"
        ));
        assert!(matches!(next_command(&mut rx, &mut queued, false), Some(AgentCmd::Cancel)));
        assert!(queued.is_empty() && rx.try_recv().is_err());
    }

    /// A stop is the next command, however many wait before it, and the buffered ones are answered.
    #[test]
    fn a_stop_behind_a_full_startup_queue_comes_first() {
        let mut queued = full_startup_queue();
        let (reply, asked) = oneshot::channel();
        queued.pop_back();
        queued.push_back(AgentCmd::SetMode { mode_id: "read-only".into(), left: None, reply });
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(AgentCmd::prompt("one more")).unwrap();
        // `request_agent_shutdown` sets the flag, then sends this.
        tx.send(AgentCmd::Shutdown).unwrap();
        assert!(matches!(next_command(&mut rx, &mut queued, true), Some(AgentCmd::Shutdown)));
        assert!(queued.is_empty());
        assert!(answer_to(asked).unwrap_err().to_string().contains("stopped"));
    }

    /// One command too many is left for the caller, which first closes the channel when the agent ends.
    #[test]
    fn a_command_too_many_is_not_answered_while_it_is_buffered() {
        let mut queued: VecDeque<_> = (0..super::STARTUP_COMMAND_QUEUE_LIMIT).map(|_| AgentCmd::prompt("buffered")).collect();
        let (reply, mut asked) = oneshot::channel();
        assert!(!super::buffer_startup_command(&mut queued, AgentCmd::SetMode { mode_id: "read-only".into(), left: None, reply }));
        assert!(matches!(asked.try_recv(), Err(oneshot::error::TryRecvError::Empty)), "answered before the channel is closed");
        let (tx, mut rx) = mpsc::unbounded_channel();
        super::end_commands(&mut rx, &mut queued, "the agent was stopped");
        refused_by_an_ending_agent(&tx, asked);
    }

    #[cfg(unix)]
    #[test]
    fn prompt_then_shutdown_during_initialize_never_reaches_agent() {
        use std::time::Instant;
        let dir = crate::test_support::TestDir::new("pb", "acp-startup-shutdown");
        let Some((_events, tx, thread)) = spawn_fake_agent_full(&dir, &["--no-methods", "--startup-init-hang"], "", Default::default(), Default::default()) else {
            panic!("Python is required for the fake ACP child test");
        };
        let marker = dir.join("startup-request");
        let until = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(Instant::now() < until, "fake agent did not begin initialize");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pgid: u32 = std::fs::read_to_string(&marker).unwrap().parse().unwrap();
        let (reply, reply_rx) = oneshot::channel();
        tx.send(AgentCmd::Prompt {
            msg: UserMessage { id: "during-startup".into(), blocks: vec![], text: "queued".into(), origin: String::new(), attachments: json!([]) },
            force: false,
            reply: Some(reply),
        }).unwrap();
        tx.send(AgentCmd::Shutdown).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || done_tx.send(thread.join()).unwrap());
        assert!(matches!(done_rx.recv_timeout(std::time::Duration::from_secs(4)), Ok(Ok(()))), "startup did not stop promptly");
        assert!(reply_rx.blocking_recv().unwrap().is_err(), "queued prompt must receive a refusal");
        test_block_on(wait_for_group_exit_with(
            tokio::time::Instant::now() + Duration::from_secs(2),
            || agent_group_has_live_members(pgid),
        )).unwrap();
        assert!(!dir.join("prompt-received").exists(), "queued prompt reached the agent after Shutdown");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn child_dying_during_initialize_reports_exit_status_and_stderr() {
        let dir = crate::test_support::TestDir::new("pb", "acp-init-die");
        let Some((events, _tx, thread)) = spawn_fake_agent_full(&dir, &["--die-in-init"], "", Default::default(), Default::default()) else {
            panic!("Python is required for the fake ACP child test");
        };
        thread.join().unwrap();
        let msgs: Vec<String> = events.lock().unwrap().iter().filter_map(|e| match e {
            CodeEvent::Error { message } => Some(message.clone()),
            _ => None,
        }).collect();
        let m = msgs.join("\n");
        assert!(m.contains("exited") && m.contains("exit status: 7") && m.contains("boom: unpack failed"), "{m}");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn test_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
    }

    fn wait_for(events: &Events, what: &str, f: impl Fn(&[CodeEvent]) -> bool) {
        let t0 = std::time::Instant::now();
        while !f(&events.lock().unwrap()) {
            assert!(t0.elapsed() < Duration::from_secs(20), "timed out waiting for {what}: {:?}", events.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn auth_events(evs: &[CodeEvent]) -> usize {
        evs.iter().filter(|e| matches!(e, CodeEvent::AuthRequired { .. })).count()
    }

    fn count(events: &Events, f: impl Fn(&CodeEvent) -> bool) -> usize {
        events.lock().unwrap().iter().filter(|e| f(e)).count()
    }

    fn prompt_done(e: &CodeEvent) -> bool {
        matches!(e, CodeEvent::PromptDone { .. })
    }

    fn send_prompt(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>, text: &str) {
        tx.send(AgentCmd::prompt(text)).unwrap();
    }

    fn authenticate(
        tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>,
        method: &str,
        key: Option<&str>,
    ) -> anyhow::Result<()> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let cmd = AgentCmd::Authenticate { method_id: method.into(), api_key: key.map(str::to_owned), reply };
        tx.send(cmd).unwrap();
        rx.blocking_recv().unwrap()
    }

    fn last_auth(events: &Events) -> (String, Vec<AuthChoice>) {
        let evs = events.lock().unwrap();
        match evs.iter().rev().find(|e| matches!(e, CodeEvent::AuthRequired { .. })) {
            Some(CodeEvent::AuthRequired { message, methods }) => (message.clone(), methods.clone()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn sign_in_then_start_the_session() {
        let dir = crate::test_support::TestDir::new("pb", "auth");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        let authenticate = |method: &str, key: Option<&str>| authenticate(&tx, method, key);

        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        {
            let (message, methods) = last_auth(&events);
            assert!(message.starts_with("Fake Agent needs you to sign in first."), "{message}");
            let ids: Vec<(&str, bool, bool)> = methods.iter().map(|m| (m.id.as_str(), m.api_key, m.terminal)).collect();
            // `tui` shows that Patchbay told the agent it runs terminal sign-ins.
            assert_eq!(ids, [("browser", false, false), ("api-key", true, false), ("tui", false, true)]);
        }

        // While it waits, other commands are refused.
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SetModel { model_id: "m".into(), exclusive: false, reply }).unwrap();
        let err = rx.blocking_recv().unwrap().unwrap_err();
        assert!(err.to_string().contains("isn't signed in"), "{err}");

        // A refused sign-in reports the agent's reason, and the agent keeps waiting.
        let err = authenticate("api-key", Some("wrong")).unwrap_err();
        assert!(err.to_string().contains("bad key"), "{err}");
        // The right key, in the second shape Patchbay tries, signs in and starts the session.
        authenticate("api-key", Some("sk-test")).unwrap();
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        assert_eq!(auth_events(&events.lock().unwrap()), 1);

        let err = authenticate("api-key", Some("sk-test")).unwrap_err();
        assert!(err.to_string().contains("already signed in"), "{err}");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sign_in_again_when_a_prompt_is_refused() {
        let dir = crate::test_support::TestDir::new("pb", "auth");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        authenticate(&tx, "api-key", Some("sk-test")).unwrap();
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));

        // The agent signs out mid-session: the refused prompt asks for a sign-in, not an error.
        send_prompt(&tx, "expire");
        wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 1);
        assert_eq!(auth_events(&events.lock().unwrap()), 2);
        let (message, methods) = last_auth(&events);
        assert!(message.starts_with("Fake Agent needs you to sign in again."), "{message}");
        assert_eq!(methods.len(), 3);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Error { .. })), 0);
        assert!(matches!(events.lock().unwrap().last(), Some(CodeEvent::PromptDone { stop_reason, .. }) if stop_reason == "error"));

        // The sign-in runs in the main loop: a refused one leaves the card up.
        let err = authenticate(&tx, "api-key", Some("wrong")).unwrap_err();
        assert!(err.to_string().contains("bad key"), "{err}");
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::AuthResolved)), 0);
        // A good one clears it without a new session; the user resends.
        authenticate(&tx, "api-key", Some("sk-test")).unwrap();
        wait_for(&events, "authResolved", |evs| evs.iter().any(|e| matches!(e, CodeEvent::AuthResolved)));
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::SessionReady { .. })), 1);
        let resend = |e: &CodeEvent| matches!(e, CodeEvent::Notice { message } if message.contains("Send your message again"));
        assert_eq!(count(&events, resend), 1);
        let err = authenticate(&tx, "api-key", Some("sk-test")).unwrap_err();
        assert!(err.to_string().contains("already signed in"), "{err}");

        send_prompt(&tx, "hello");
        wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        // The agent's text for the turn may land after its end: notifications run as tasks.
        let last_done = events.lock().unwrap().iter().rev().find(|e| prompt_done(e)).cloned();
        assert!(matches!(last_done, Some(CodeEvent::PromptDone { stop_reason, .. }) if stop_reason == "end_turn"));
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An agent on the older `session/set_model` / `set_mode` answers with nothing, so Patchbay
    /// announces the change itself: a window attaching later replays the last config.
    #[test]
    fn a_legacy_model_or_mode_change_is_announced() {
        let dir = crate::test_support::TestDir::new("pb", "legacy");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--legacy-config"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        let configs = |evs: &[CodeEvent]| evs.iter().filter(|e| matches!(e, CodeEvent::Config { .. })).count();
        assert_eq!(configs(&events.lock().unwrap()), 0);

        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SetModel { model_id: "m2".into(), exclusive: false, reply }).unwrap();
        rx.blocking_recv().unwrap().unwrap();
        wait_for(&events, "config", |evs| configs(evs) == 1);

        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SetMode { mode_id: "go".into(), left: None, reply }).unwrap();
        rx.blocking_recv().unwrap().unwrap();
        wait_for(&events, "config", |evs| configs(evs) == 2);

        let evs = events.lock().unwrap();
        let last = evs.iter().rev().find(|e| matches!(e, CodeEvent::Config { .. })).unwrap();
        let CodeEvent::Config { models, modes, config_options } = last else { unreachable!() };
        // The model change is kept across the mode change, and the lists stay whole.
        assert_eq!(models["currentModelId"], "m2");
        assert_eq!(models["availableModels"].as_array().map(Vec::len), Some(2));
        assert_eq!(modes["currentModeId"], "go");
        assert_eq!(modes["availableModes"].as_array().map(Vec::len), Some(2));
        assert_eq!(config_options, &json!([]));
        drop(evs);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `session/set_config_option` carries the agent's mode too: the mode option may not be set to
    /// one of the agent's own approval modes, and the agent never hears of the attempt (pb-20261110-18).
    #[test]
    fn a_config_option_cannot_pick_a_hidden_mode() {
        use crate::code::agents::{AgentKind, ApprovalSetup};
        let dir = crate::test_support::TestDir::new("pb", "cfgmode");
        let approvals = ApprovalSetup::for_agent(AgentKind::ClaudeCode);
        assert!(approvals.hide_modes.contains(&"bypassPermissions"));
        let Some((events, tx, thread)) =
            spawn_fake_agent_full(&dir, &["--no-methods", "--config-options"], "", Default::default(), approvals)
        else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        let set = |value: &str| {
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.send(AgentCmd::SetConfigOption { config_id: "mode".into(), value: value.into(), reply }).unwrap();
            rx.blocking_recv().unwrap()
        };
        let refused = set("bypassPermissions").unwrap_err().to_string();
        assert!(refused.contains("can't be set directly"), "{refused}");
        set("plan").expect("a visible mode still works");
        let received = std::fs::read_to_string(dir.join("received.txt")).unwrap();
        assert_eq!(received.lines().collect::<Vec<_>>(), ["default", "plan"], "the hidden mode must never reach the agent");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Claude Code starts in its own `auto` mode when the user's settings name none. Patchbay puts
    /// it in `default`; if that fails, the session must not start in a mode that doesn't ask.
    #[test]
    fn a_session_never_starts_in_a_hidden_mode() {
        use crate::code::agents::{AgentKind, ApprovalSetup};
        for refuse in [false, true] {
            let dir = crate::test_support::TestDir::new("pb", "loosemode");
            let mut flags = vec!["--no-methods", "--config-options", "--starts-loose"];
            if refuse {
                flags.push("--refuse-mode");
            }
            let approvals = ApprovalSetup::for_agent(AgentKind::ClaudeCode);
            let Some((events, tx, thread)) = spawn_fake_agent_full(&dir, &flags, "", Default::default(), approvals) else {
                eprintln!("skipped: no python");
                return;
            };
            wait_for(&events, "ready or exited", |evs| {
                evs.iter().any(|e| {
                    matches!(e, CodeEvent::SessionReady { .. })
                        || matches!(e, CodeEvent::Status { state, .. } if state == "exited")
                })
            });
            let modes: Vec<Value> = events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    CodeEvent::SessionReady { modes, .. } => Some(modes["currentModeId"].clone()),
                    _ => None,
                })
                .collect();
            if refuse {
                assert!(modes.is_empty(), "started in {modes:?}");
                let evs = events.lock().unwrap();
                assert!(
                    evs.iter().any(|e| matches!(e, CodeEvent::Error { message } if message.contains("did not take the mode"))),
                    "the user is told why"
                );
            } else {
                assert_eq!(modes, [json!("default")]);
            }
            let _ = tx.send(AgentCmd::Shutdown);
            thread.join().unwrap();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn is_exited(evs: &[CodeEvent]) -> bool {
        evs.iter().any(|e| matches!(e, CodeEvent::Status { state, .. } if state == "exited"))
    }

    fn errors_and_notices(events: &Events) -> (Vec<String>, Vec<String>) {
        let events = events.lock().unwrap();
        let errors = events.iter().filter_map(|e| match e { CodeEvent::Error { message } => Some(message.clone()), _ => None });
        let notices = events.iter().filter_map(|e| match e { CodeEvent::Notice { message } => Some(message.clone()), _ => None });
        (errors.collect(), notices.collect())
    }

    /// Claude's adapter can report `default` without being in it, so Patchbay asks for it anyway, and
    /// starts the session only when the answer names a mode that asks.
    #[test]
    fn claude_starts_only_in_a_mode_it_confirmed() {
        use crate::code::agents::{AgentKind, ApprovalSetup};
        for (flags, why) in [
            (&["--no-methods", "--config-options"][..], None),
            (&["--no-methods", "--config-options", "--answer-mode=plan"][..], None),
            (&["--no-methods", "--config-options", "--refuse-mode"][..], Some("did not take the mode")),
            (&["--no-methods", "--config-options", "--answer-mode=acceptEdits"][..], Some("its own \"acceptEdits\" mode")),
            (&["--no-methods", "--config-options", "--answer-mode=brandNew"][..], Some("doesn't know (\"brandNew\")")),
            (&["--no-methods"][..], Some("didn't say which mode")),
        ] {
            let dir = crate::test_support::TestDir::new("pb", "confirmmode");
            let approvals = ApprovalSetup::for_agent(AgentKind::ClaudeCode);
            let Some((events, tx, thread)) = spawn_fake_agent_full(&dir, flags, "", Default::default(), approvals) else {
                eprintln!("skipped: no python");
                return;
            };
            wait_for(&events, "ready or exited", |evs| is_ready(evs) || is_exited(evs));
            assert_eq!(is_ready(&events.lock().unwrap()), why.is_none(), "{flags:?}");
            match why {
                Some(why) => {
                    let (errors, _) = errors_and_notices(&events);
                    assert!(errors.iter().any(|m| m.contains(why)), "{flags:?}: {errors:?}");
                }
                None => {
                    let received = std::fs::read_to_string(dir.join("received.txt")).unwrap();
                    assert_eq!(received.lines().collect::<Vec<_>>(), ["default"], "asked though it reports default");
                }
            }
            let _ = tx.send(AgentCmd::Shutdown);
            thread.join().unwrap();
        }
    }

    /// The user reads "switched it back" only once the agent has confirmed it; an agent that refuses,
    /// doesn't answer or stays where it is ends with an error.
    #[test]
    fn a_mode_the_agent_left_is_reported_back_only_when_confirmed() {
        use crate::code::agents::{AgentKind, ApprovalSetup};
        for (flag, why) in [
            (None, None),
            (Some("--refuse-put-back"), Some("Invalid Mode")),
            (Some("--ignore-put-back"), Some("did not answer")),
            (Some("--deny-put-back"), Some("it is in its \"bypassPermissions\" mode")),
        ] {
            let dir = crate::test_support::TestDir::new("pb", "putback");
            let mut flags = vec!["--no-methods", "--config-options"];
            flags.extend(flag);
            let approvals = ApprovalSetup::for_agent(AgentKind::ClaudeCode);
            let Some((events, tx, thread)) = spawn_fake_agent_full(&dir, &flags, "", Default::default(), approvals) else {
                eprintln!("skipped: no python");
                return;
            };
            wait_for(&events, "sessionReady", is_ready);
            send_prompt(&tx, "loosen");
            let said = |evs: &[CodeEvent]| evs.iter().any(|e| matches!(e, CodeEvent::Notice { message } if message.contains("switched it back")));
            wait_for(&events, "put back or exited", |evs| said(evs) || is_exited(evs));
            let (errors, _) = errors_and_notices(&events);
            assert_eq!(said(&events.lock().unwrap()), why.is_none(), "{flag:?}");
            assert_eq!(is_exited(&events.lock().unwrap()), why.is_some(), "{flag:?}");
            if let Some(why) = why {
                assert!(errors.iter().any(|m| m.contains("could not be switched back") && m.contains(why)), "{flag:?}: {errors:?}");
            }
            let _ = tx.send(AgentCmd::Shutdown);
            thread.join().unwrap();
        }
    }

    /// An answer that names no mode confirms nothing: a mode someone asked for is an error, and an agent
    /// that should have been put back in its mode is ended.
    #[test]
    fn an_answer_that_names_no_mode_does_not_confirm_a_change() {
        use crate::code::agents::{AgentKind, ApprovalSetup};
        let dir = crate::test_support::TestDir::new("pb", "unnamedmode");
        let approvals = ApprovalSetup::for_agent(AgentKind::ClaudeCode);
        let Some((events, tx, thread)) = spawn_fake_agent_full(&dir, &["--no-methods", "--config-options"], "", Default::default(), approvals) else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert!(!answer_to(ask_mode(&tx, "plan")).unwrap(), "an answer that names the mode confirms it");
        std::fs::write(dir.join("answer-mode"), "none").unwrap();
        let why = answer_to(ask_mode(&tx, "default")).unwrap_err().to_string();
        assert!(why.contains("did not say which mode"), "{why}");
        assert!(!tx.is_closed(), "the caller was told, so the agent goes on");
        send_prompt(&tx, "loosen");
        wait_for(&events, "put back or exited", |evs| {
            is_exited(evs) || evs.iter().any(|e| matches!(e, CodeEvent::Notice { message } if message.contains("switched it back")))
        });
        let (errors, notices) = errors_and_notices(&events);
        assert!(errors.iter().any(|m| m.contains("could not be switched back") && m.contains("did not say which mode")), "{errors:?} {notices:?}");
        let _ = tx.send(AgentCmd::Shutdown);
        join_within(thread);
    }

    /// One switch the agent reports in two updates is put back for both, and told to the user once.
    #[test]
    fn a_mode_switch_reported_twice_is_told_once() {
        use crate::code::agents::{AgentKind, ApprovalSetup};
        let dir = crate::test_support::TestDir::new("pb", "toldonce");
        let approvals = ApprovalSetup::for_agent(AgentKind::ClaudeCode);
        let Some((events, tx, thread)) = spawn_fake_agent_full(&dir, &["--no-methods", "--config-options"], "", Default::default(), approvals) else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        let told = |evs: &[CodeEvent]| evs.iter().filter(|e| matches!(e, CodeEvent::Notice { message } if message.contains("switched it back"))).count();
        for (round, asked) in [(1, 3), (2, 5)] {
            send_prompt(&tx, "loosen-twice");
            wait_for(&events, "both put back", |_| {
                std::fs::read_to_string(dir.join("received.txt")).unwrap_or_default().lines().count() == asked
            });
            // Answered after the second change is done.
            let (reply, rx) = oneshot::channel();
            tx.send(AgentCmd::ListQueuedAgent { reply }).unwrap();
            assert!(answer_to(rx).unwrap().is_empty());
            // A later switch is news again.
            assert_eq!(told(&events.lock().unwrap()), round);
        }
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        join_within(thread);
    }

    #[test]
    fn refused_prompt_without_methods_shows_the_login_hint() {
        let dir = crate::test_support::TestDir::new("pb", "auth");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "Run `fake login`.") else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        send_prompt(&tx, "expire");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        assert_eq!(auth_events(&events.lock().unwrap()), 0);
        let errors: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(errors, ["Fake Agent needs you to sign in again. Run `fake login`."]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_prompts_are_read_as_the_adapter_reads_them() {
        let of = |t: &str| CodexPrompt::of(&[json!({ "type": "text", "text": t })]);
        let command = |name: &str| CodexPrompt::Command(name.into());
        for (text, name) in [
            ("/goal ship it", "goal"),
            ("  \n/GOAL ship it", "goal"),
            ("/ goal ship it", "goal"),
            ("\u{feff}/goal\u{a0}resume", "goal"),
            ("/goal pause the deploy", "goal"),
            // U+0085 is not white space in JavaScript, so this is an objective, not `pause`.
            ("/goal pause\u{85}", "goal"),
            ("/review", "review"),
            ("/review\tthe parser", "review"),
            ("/review-branch main", "review-branch"),
            ("/review-commit abc", "review-commit"),
        ] {
            assert_eq!(of(text), command(name), "{text:?}");
        }
        for text in ["/goal", "/status", "/plan", "/mcp x", "/rename a", "/skills", "/logout", "/compact", "/Compact keep names"] {
            assert_eq!(of(text), CodexPrompt::Local, "{text:?}");
        }
        for text in ["/goal clear", "/goal  Pause "] {
            assert_eq!(of(text), CodexPrompt::GoalStop, "{text:?}");
        }
        for text in ["hello", "", "/", "please /goal x", "/goals x", "/reviewer", "/compact\u{85}", "/$skill", "/other"] {
            assert_eq!(of(text), CodexPrompt::Normal, "{text:?}");
        }
        // Only the first block counts, and only when it is text.
        let goal = json!({ "type": "text", "text": "/goal x" });
        assert_eq!(CodexPrompt::of(&[json!({ "type": "text", "text": "note" }), goal.clone()]), CodexPrompt::Normal);
        assert_eq!(CodexPrompt::of(&[json!({ "type": "image" }), goal]), CodexPrompt::Normal);
        assert_eq!(CodexPrompt::of(&[]), CodexPrompt::Normal);
    }

    fn codex_approvals() -> ApprovalSetup {
        ApprovalSetup::for_agent(crate::code::agents::AgentKind::Codex)
    }

    /// Save an approval mode, then have the agent follow it. The mode asked for is left out: the
    /// loop applies the saved one.
    fn save_mode(tx: &mpsc::UnboundedSender<AgentCmd>, saved: &Saved, approval: &str) -> anyhow::Result<bool> {
        *saved.lock().unwrap() = Some(approval.into());
        ask_mode(tx, "").blocking_recv().unwrap()
    }

    /// Send a prompt and wait for the answer: whether it went, or why not.
    fn try_prompt(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>, text: &str, force: bool) -> anyhow::Result<Delivery> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let msg = UserMessage {
            id: text.into(),
            blocks: vec![json!({ "type": "text", "text": text })],
            text: text.into(),
            origin: "me".into(),
            attachments: json!([]),
        };
        tx.send(AgentCmd::Prompt { msg, force, reply: Some(reply) }).unwrap();
        rx.blocking_recv().unwrap()
    }

    /// A Codex command runs once a normal prompt has taken the session's mode along, and waits for
    /// the next one after a mode change.
    #[test]
    fn a_codex_command_runs_under_the_sessions_mode() {
        let dir = crate::test_support::TestDir::new("pb", "codex-mode");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &[], "default");
        ready(&events);
        let mut turns = 0;
        let mut run = |text: &str| {
            assert_eq!(try_prompt(&tx, text, false).unwrap(), Delivery::Sent, "{text}");
            turns += 1;
            wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == turns);
        };
        let refused = |text: &str, force: bool| {
            let why = try_prompt(&tx, text, force).unwrap_err().to_string();
            assert!(why.contains("Send one first"), "{text}: {why}");
        };
        let all_refused = || {
            for text in ["/goal ship it", " /Review", "/review-branch main", "/review-commit abc"] {
                refused(text, false);
                refused(text, true);
            }
        };
        all_refused();
        // Neither a command that needs no turn nor a prompt that failed before its turn counts.
        run("/status");
        run("/goal pause");
        run("/compact");
        run("crash");
        all_refused();
        run("hello");
        run("/review");

        // Away from the launch mode, and after a change that failed, no message lifts the hold.
        let restart = |text: &str| {
            let why = try_prompt(&tx, text, false).unwrap_err().to_string();
            assert!(why.contains("Stop the session and open it again"), "{text}: {why}");
        };
        // The failed one comes first, while Codex was last known to be in its launch mode.
        std::fs::write(dir.join("refuse-modes"), "").unwrap();
        save_mode(&tx, &saved, "always-approve").unwrap_err();
        std::fs::remove_file(dir.join("refuse-modes")).unwrap();
        run("hello");
        restart("/review");
        save_mode(&tx, &saved, "always-approve").unwrap();
        restart("/review");
        run("hello");
        restart("/goal ship it");
        save_mode(&tx, &saved, "default").unwrap();
        all_refused();
        // A turn that started and then failed has taken the mode along.
        run("codex-turn-fails");
        run("/review");
        let heard = agent_heard(&events, 8);
        assert_eq!(
            heard,
            [
                "prompt:/status", "prompt:/goal pause", "prompt:/compact", "prompt:hello", "prompt:/review",
                "prompt:hello", "prompt:hello", "prompt:/review",
            ]
        );
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Mid-turn, a command that has to wait for the mode queues instead of joining the turn. It goes
    /// when the turn ends, or is handed back when the mode changed meanwhile, and what is behind it goes on.
    #[test]
    fn a_codex_command_sent_mid_turn_waits_for_the_mode() {
        let dir = crate::test_support::TestDir::new("pb", "codex-queue");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--steering"], "default");
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "/goal ship it"), Delivery::Queued);
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "steer:release", "prompt:/goal ship it"]);

        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        save_mode(&tx, &saved, "default").unwrap();
        assert_eq!(prompt(&tx, "/review"), Delivery::Queued);
        assert_eq!(prompt(&tx, "refuse"), Delivery::Queued);
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "four turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 4);
        assert_eq!(agent_heard(&events, 6)[3..], ["prompt:hold", "steer:release", "prompt:refuse"]);
        let evs = events.lock().unwrap();
        let back = |e: &CodeEvent| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: true } if prompt_ids == &["/review"]);
        assert_eq!(evs.iter().filter(|e| back(e)).count(), 1, "{evs:?}");
        let said = |e: &CodeEvent| matches!(e, CodeEvent::Error { message } if message.contains("Send one first"));
        assert_eq!(evs.iter().filter(|e| said(e)).count(), 1, "{evs:?}");
        drop(evs);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A command sent before a mode change is not sent again after it: its turn fails and says why.
    #[test]
    fn a_codex_command_is_not_resent_after_a_mode_change() {
        let dir = crate::test_support::TestDir::new("pb", "codex-resend");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &[], "default");
        ready(&events);
        let done = |n: usize| wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == n);
        prompt(&tx, "hello");
        done(1);
        assert_eq!(prompt(&tx, "/review drops"), Delivery::Sent);
        assert_eq!(prompt(&tx, "next"), Delivery::Queued);
        agent_heard(&events, 2);
        save_mode(&tx, &saved, "always-approve").unwrap();
        done(2);
        assert_eq!(stop_reasons(&events)[1], "error");
        let failed = |e: &CodeEvent| {
            matches!(e, CodeEvent::TurnFailed { prompt_id, kind, .. } if prompt_id == "/review drops" && kind == "mode_changed")
        };
        assert_eq!(count(&events, failed), 1);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Error { message } if message.contains("open it again"))), 1);
        // What waited behind it is handed back, and the session goes on.
        let back = |e: &CodeEvent| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: true } if prompt_ids == &["next"]);
        wait_for(&events, "the queue", |evs| evs.iter().any(back));
        prompt(&tx, "again");
        done(3);
        assert_eq!(agent_heard(&events, 3), ["prompt:hello", "prompt:/review drops", "prompt:again"]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn goal_notices(events: &Events) -> usize {
        count(events, |e| {
            matches!(e, CodeEvent::Notice { message }
                if message.contains("/goal pause") && message.contains("open it again") && !message.contains("normal message"))
        })
    }

    /// A goal that may still run is mentioned at every change of the mode, until it is paused or cleared.
    #[test]
    fn a_mode_change_says_a_goal_may_keep_the_previous_mode() {
        let dir = crate::test_support::TestDir::new("pb", "codex-goal");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &[], "default");
        ready(&events);
        let told = || goal_notices(&events);
        let mut turns = 0;
        let mut run = |text: &str| {
            prompt(&tx, text);
            turns += 1;
            wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == turns);
        };
        run("/goal pause");
        save_mode(&tx, &saved, "always-approve").unwrap();
        save_mode(&tx, &saved, "default").unwrap();
        assert_eq!(told(), 0, "no goal was started");
        run("hello");
        run("/goal ship it");
        save_mode(&tx, &saved, "default").unwrap();
        assert_eq!(told(), 0, "the mode is the same");
        save_mode(&tx, &saved, "always-approve").unwrap();
        assert_eq!(told(), 1);
        // Back in the launch mode, it may have run in the looser one meanwhile.
        save_mode(&tx, &saved, "default").unwrap();
        assert_eq!(told(), 2);
        run("/status");
        save_mode(&tx, &saved, "always-approve").unwrap();
        assert_eq!(told(), 3, "it may still run");
        for (i, stop) in ["/goal pause", "/goal clear"].into_iter().enumerate() {
            run(stop);
            save_mode(&tx, &saved, "default").unwrap();
            assert_eq!(told(), 3 + i, "{stop}");
            run("hello");
            run("/goal resume");
            save_mode(&tx, &saved, "always-approve").unwrap();
            assert_eq!(told(), 4 + i, "started again after {stop}");
        }
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Codex may go on with the goal of a session it resumes, though none was sent since.
    #[test]
    fn a_resumed_session_may_have_a_goal_that_keeps_the_previous_mode() {
        for (flags, told) in [(&["--can-load"][..], 1), (&[][..], 0)] {
            let dir = crate::test_support::TestDir::new("pb", "codex-resumed-goal");
            let ((events, tx, thread), saved) = spawn_fake_codex(&dir, flags, "always-approve");
            ready(&events);
            let resumed = |e: &CodeEvent| matches!(e, CodeEvent::SessionReady { loaded: true, .. });
            assert_eq!(count(&events, resumed), told, "{flags:?}");
            save_mode(&tx, &saved, "default").unwrap();
            assert_eq!(goal_notices(&events), told, "{flags:?}");
            tx.send(AgentCmd::Shutdown).unwrap();
            thread.join().unwrap();
        }
    }

    /// Launched in the looser mode and then lowered: Codex could come back in the looser one, so no
    /// message lifts the hold.
    #[test]
    fn a_codex_command_is_held_after_the_launch_mode_was_lowered() {
        let dir = crate::test_support::TestDir::new("pb", "codex-lowered");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &[], "always-approve");
        ready(&events);
        let done = |n: usize| wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == n);
        prompt(&tx, "hello");
        done(1);
        prompt(&tx, "/review");
        done(2);
        save_mode(&tx, &saved, "default").unwrap();
        prompt(&tx, "hello");
        done(3);
        let why = try_prompt(&tx, "/review", false).unwrap_err().to_string();
        assert!(why.contains("open it again"), "{why}");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
    }

    /// An answer that names another mode, or none, is a failed change, and commands stay held.
    #[test]
    fn a_codex_mode_change_answered_with_another_mode_or_none_fails() {
        for (answer, says) in [("workspace-write", "it is in its \"workspace-write\" mode"), ("none", "did not say which mode")] {
            let dir = crate::test_support::TestDir::new("pb", "codex-answer");
            let flag = format!("--answer-mode={answer}");
            let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--config-options", "--no-modes", &flag], "always-approve");
            ready(&events);
            let done = |n: usize| wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == n);
            let held = || {
                let why = try_prompt(&tx, "/review", false).unwrap_err().to_string();
                assert!(why.contains("open it again"), "{answer}: {why}");
            };
            prompt(&tx, "hello");
            done(1);
            let why = save_mode(&tx, &saved, "default").unwrap_err().to_string();
            assert!(why.contains(says), "{answer}: {why}");
            prompt(&tx, "hello");
            done(2);
            held();
            let (reply, rx) = oneshot::channel();
            tx.send(AgentCmd::SetConfigOption { config_id: "mode".into(), value: "read-only".into(), reply }).unwrap();
            let why = rx.blocking_recv().unwrap().unwrap_err().to_string();
            assert!(why.contains(says), "{answer}: {why}");
            held();
            tx.send(AgentCmd::Shutdown).unwrap();
            thread.join().unwrap();
        }
    }

    /// After a change that ended in an unexpected mode, a running turn may have a looser one.
    #[test]
    fn a_turn_may_be_looser_after_a_mode_change_that_went_elsewhere() {
        let dir = crate::test_support::TestDir::new("pb", "codex-elsewhere");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--config-options", "--no-modes"], "default");
        ready(&events);
        std::fs::write(dir.join("answer-mode"), "agent").unwrap();
        save_mode(&tx, &saved, "always-approve").unwrap_err();
        std::fs::remove_file(dir.join("answer-mode")).unwrap();
        prompt(&tx, "hold");
        assert!(save_mode(&tx, &saved, "default").unwrap(), "the turn began in the mode it went to");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
    }

    /// The item of a team worker is done while it runs: its approval mode implies the asking mode from
    /// then on, though nothing told Codex, so its commands are held and the writing mode is refused.
    #[cfg(not(windows))]
    #[test]
    fn a_codex_worker_whose_item_is_done_has_its_commands_held() {
        use crate::code::agents::tests::{f2_add_worktree, f2_git_init_commit, f2_non_temp_fixture, seed_active_worker};
        let home = f2_non_temp_fixture(&format!("acp-worker-{}", crate::db::new_id()));
        f2_git_init_commit(&home, "README", "home");
        let wt = home.join("trees/i1");
        f2_add_worktree(&home, "i1", &wt);
        let dir = crate::test_support::TestDir::new("pb", "codex-worker-done");
        let team = crate::teams::TeamsDb::open(&dir)
            .unwrap()
            .create_team(crate::teams::NewTeam {
                template_id: "builtin-triage-desk".into(),
                slug: "done".into(),
                cwd: home.to_string_lossy().into_owned(),
                id_prefix: Some("DN".into()),
                pr_base: Some("main".into()),
                worktree_root: Some(home.join("trees").to_string_lossy().into_owned()),
                project_rules: None,
                export_dir: Some(dir.join("out").to_string_lossy().into_owned()),
            })
            .unwrap();
        // "cs": the session id of the fake.
        seed_active_worker(&dir, &team.id, "cs", "i1", "in-progress");
        let approvals = ApprovalSetup::for_session(crate::code::agents::AgentKind::Codex, "auto", true, Some(&wt));
        assert_eq!(approvals.select_mode.as_deref(), Some("workspace-write"));
        let (events, tx, thread) = spawn_fake_agent_run(
            &dir, &["--codex-modes", "--no-methods", "--config-options", "--no-modes"], "", Default::default(), approvals,
            Arc::new(|| Some("auto".into())), Arc::new(|| false), Default::default(),
        )
        .expect("Python is required for the fake ACP child test");
        ready(&events);
        let done = |n: usize| wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == n);
        prompt(&tx, "hello");
        done(1);
        prompt(&tx, "/review");
        done(2);
        rusqlite::Connection::open(dir.join("teams.db")).unwrap().execute("UPDATE items SET status = 'done' WHERE id = 'i1'", []).unwrap();
        let why = try_prompt(&tx, "/review", false).unwrap_err().to_string();
        assert!(why.contains("open it again"), "{why}");
        let (reply, rx) = oneshot::channel();
        tx.send(AgentCmd::SetConfigOption { config_id: "mode".into(), value: "workspace-write".into(), reply }).unwrap();
        let why = rx.blocking_recv().unwrap().unwrap_err().to_string();
        assert!(why.contains("read-only right now"), "{why}");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A forced command that would be refused leaves the running turn alone and goes after it; so does
    /// "Send now" on it.
    #[test]
    fn a_forced_codex_command_that_has_to_wait_does_not_cancel_the_turn() {
        let dir = crate::test_support::TestDir::new("pb", "codex-forced");
        let ((events, tx, thread), _saved) = spawn_fake_codex(&dir, &["--steering"], "default");
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(try_prompt(&tx, "/review", true).unwrap(), Delivery::Queued);
        let (reply, rx) = oneshot::channel();
        tx.send(AgentCmd::SendNow { prompt_id: "/review".into(), reply: Some(reply) }).unwrap();
        let why = rx.blocking_recv().unwrap().unwrap_err().to_string();
        assert!(why.contains("next turn"), "{why}");
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        assert_eq!(stop_reasons(&events), [json!("end_turn"), json!("end_turn")]);
        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "steer:release", "prompt:/review"]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
    }

    /// A command steered into a turn that ended meanwhile comes back, and the mode changed too: it is
    /// refused with one message and handed back to the window, which knows it as waiting.
    #[test]
    fn a_steered_codex_command_that_is_refused_is_reported_once() {
        let dir = crate::test_support::TestDir::new("pb", "codex-steer");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--steering"], "default");
        ready(&events);
        let done = |n: usize| wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == n);
        prompt(&tx, "hello");
        done(1);
        prompt(&tx, "hold");
        let steered = {
            let tx = tx.clone();
            std::thread::spawn(move || try_prompt(&tx, "/review late", false))
        };
        wait_for(&events, "the steer", |evs| {
            evs.iter().any(|e| matches!(e, CodeEvent::UserPrompt { delivery: Delivery::Steered, .. }))
        });
        save_mode(&tx, &saved, "always-approve").unwrap();
        assert_eq!(steered.join().unwrap().unwrap(), Delivery::Queued, "the reply doesn't report it again");
        done(2);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Error { .. })), 1);
        let back = |e: &CodeEvent| {
            matches!(e, CodeEvent::Unqueued { prompt_ids, restore: true } if prompt_ids == &["/review late"])
        };
        assert_eq!(count(&events, back), 1);
        assert_eq!(
            deliveries(&events)[2..],
            [("/review late".into(), Delivery::Steered), ("/review late".into(), Delivery::Queued)]
        );
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A question Codex doesn't wait for is declined and shown as a note, with no card.
    #[test]
    fn an_async_codex_question_is_declined_and_shown() {
        let dir = crate::test_support::TestDir::new("pb", "codex-async");
        let Some((events, tx, thread)) =
            spawn_fake_agent_full(&dir, &["--no-methods", "--codex-modes"], "", Default::default(), codex_approvals())
        else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        prompt(&tx, "ask-async");
        let shown = |e: &CodeEvent| {
            matches!(e, CodeEvent::Question { .. })
                || matches!(e, CodeEvent::Notice { message } if message.contains("Which database?") && message.contains("normal message"))
        };
        wait_for(&events, "the question", |evs| evs.iter().any(shown));
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Question { .. })), 0);
        assert_eq!(agent_heard(&events, 2), ["prompt:ask-async", r#"answer:{"action": "cancel"}"#]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Modes that come only as a config option count like the others, at the start and on a change.
    #[test]
    fn codex_modes_in_a_config_option_are_followed() {
        let dir = crate::test_support::TestDir::new("pb", "codex-options");
        let ((events, tx, thread), saved) = spawn_fake_codex(&dir, &["--config-options", "--no-modes"], "default");
        wait_for(&events, "a start or an exit", started_or_exited);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::SessionReady { .. })), 1, "{:?}", events.lock().unwrap());
        let mut turns = 0;
        let mut run = |text: &str| {
            prompt(&tx, text);
            turns += 1;
            wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == turns);
        };
        let refusal = |text: &str| try_prompt(&tx, text, false).unwrap_err().to_string();
        run("hello");
        run("/review");
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SetConfigOption { config_id: "mode".into(), value: "read-only".into(), reply }).unwrap();
        rx.blocking_recv().unwrap().unwrap();
        assert!(refusal("/review").contains("Send one first"));
        save_mode(&tx, &saved, "always-approve").unwrap();
        assert!(refusal("/review").contains("open it again"));
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Other agents' commands of the same name are not held.
    #[test]
    fn commands_of_other_agents_are_not_held() {
        let dir = crate::test_support::TestDir::new("pb", "other-cmd");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "/compact"), Delivery::Sent);
        assert_eq!(agent_heard(&events, 1), ["prompt:/compact"]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn started_or_exited(evs: &[CodeEvent]) -> bool {
        evs.iter().any(|e| match e {
            CodeEvent::Status { state, .. } => state == "exited",
            e => matches!(e, CodeEvent::SessionReady { .. }),
        })
    }

    #[test]
    fn a_codex_session_that_stays_in_another_mode_does_not_start() {
        codex_does_not_start(&["--config-options", "--answer-mode=workspace-write"], "(it is in \"workspace-write\"). Start the session again.");
    }

    #[test]
    fn a_codex_session_that_reports_no_mode_does_not_start() {
        codex_does_not_start(&["--no-modes"], "(it did not say which mode it is in). It does not offer that mode: update the Codex adapter");
    }

    #[test]
    fn a_codex_that_does_not_offer_the_mode_says_to_update_the_adapter() {
        codex_does_not_start(&["--refuse-modes", "--no-read-only"], "mode refused. It does not offer that mode: update the Codex adapter");
    }

    fn codex_does_not_start(flags: &[&str], why: &str) {
        let dir = crate::test_support::TestDir::new("pb", "codex-refuse");
        let ((events, tx, thread), _saved) = spawn_fake_codex(&dir, flags, "default");
        wait_for(&events, "a start or an exit", started_or_exited);
        let _ = tx.send(AgentCmd::Shutdown);
        thread.join().unwrap();
        let evs = events.lock().unwrap();
        assert!(!is_ready(&evs), "{evs:?}");
        let told = |e: &CodeEvent| {
            matches!(e, CodeEvent::Status { message: Some(m), .. } | CodeEvent::Error { message: m } if m.contains(why))
        };
        assert!(evs.iter().any(told), "{evs:?}");
        drop(evs);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A Cursor-shaped transport drop mid-prompt is retried on the same session; the turn
    /// succeeds without an error entry once the agent answers.
    #[test]
    fn a_retriable_transport_drop_is_retried() {
        let dir = crate::test_support::TestDir::new("pb", "retry");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        send_prompt(&tx, "flaky");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        let notices: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Notice { message } if message.contains("connection dropped") => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("1/2"), "{notices:?}");
        assert!(notices[1].contains("2/2"), "{notices:?}");
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Error { .. })), 0);
        assert_eq!(agent_heard(&events, 1), ["prompt:flaky"]);
        assert_eq!(stop_reasons(&events), [json!("end_turn")]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Exhausted transport retries surface a clear error; the session stays up for a later prompt.
    #[test]
    fn exhausted_transport_retries_keep_the_session() {
        let dir = crate::test_support::TestDir::new("pb", "retry");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        send_prompt(&tx, "always-flaky");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        assert_eq!(
            count(&events, |e| matches!(e, CodeEvent::Notice { message } if message.contains("connection dropped"))),
            2
        );
        let errors: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("after 3 tries"), "{errors:?}");
        assert!(errors[0].contains("RetriableError"), "{errors:?}");

        send_prompt(&tx, "hello");
        wait_for(&events, "second promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        assert_eq!(agent_heard(&events, 1), ["prompt:hello"]);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retriable_transport_matches_cursor_shapes() {
        let hit = |m: &str| is_retriable_transport(&super::acp::Error::new(-32603, m));
        assert!(hit("Error: RetriableError: [canceled] http/2 stream closed with error code CANCEL (0x8)"));
        assert!(hit("ConnectError: [unavailable]"));
        assert!(hit("deadline_exceeded: bidi_append_deadline_exceeded"));
        assert!(hit("Connection stalled"));
        assert!(hit("PING timed out"));
        assert!(!hit("Internal error: boom"));
        assert!(!hit("Authentication required"));
    }

    /// Antigravity's shape: the message is only "Internal error"; the session is named in `data`.
    #[test]
    fn session_lost_matches_the_error_data() {
        let lost = super::acp::Error::new(-32603, "Internal error")
            .data(json!({ "details": "Session not found: aeeecbec-5c8d-4324-bd47-2c1fd630b41c" }));
        assert!(is_session_lost(&lost));
        assert!(!is_session_lost(&super::acp::Error::new(-32603, "Internal error").data(json!({ "details": "boom" }))));
        assert!(!is_retriable_transport(&lost));
    }

    /// claude-agent-acp reports an expired login as an internal error tagged `errorKind`. That
    /// asks for a sign-in, with the reason minus "Internal error:"; other internal errors don't.
    #[test]
    fn internal_error_with_an_auth_error_kind_asks_for_a_sign_in() {
        let dir = crate::test_support::TestDir::new("pb", "auth");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        authenticate(&tx, "api-key", Some("sk-test")).unwrap();
        wait_for(&events, "sessionReady", |evs| {
            evs.iter()
                .any(|e| matches!(e, CodeEvent::SessionReady { .. }))
        });

        send_prompt(&tx, "crash");
        wait_for(&events, "promptDone", |evs| {
            evs.iter().filter(|e| prompt_done(e)).count() == 1
        });
        assert_eq!(auth_events(&events.lock().unwrap()), 1);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Error { .. })), 1);

        send_prompt(&tx, "expire-oauth");
        wait_for(&events, "promptDone", |evs| {
            evs.iter().filter(|e| prompt_done(e)).count() == 2
        });
        assert_eq!(auth_events(&events.lock().unwrap()), 2);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Error { .. })), 1);
        let (message, _) = last_auth(&events);
        let want = "Fake Agent needs you to sign in again (Failed to authenticate: OAuth session expired). Opens";
        assert!(message.starts_with(want), "{message}");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The terminal method's command, run as Patchbay's terminal would, signs the agent in; the
    /// restarted agent starts its session without asking.
    #[test]
    fn terminal_sign_in_then_restart() {
        let dir = crate::test_support::TestDir::new("pb", "auth");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::TerminalAuth { method_id: "tui".into(), reply }).unwrap();
        let program = rx.blocking_recv().unwrap().unwrap();
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::TerminalAuth { method_id: "browser".into(), reply }).unwrap();
        assert!(rx.blocking_recv().unwrap().is_err(), "not a terminal method");

        let status = std::process::Command::new(&program.program)
            .args(&program.args)
            .envs(program.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(status.success(), "{program:?}: {status}");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();

        let (events, tx, thread) = spawn_fake_agent(&dir).unwrap();
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        assert_eq!(auth_events(&events.lock().unwrap()), 0);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_while_waiting_for_sign_in_exits_cleanly() {
        let dir = crate::test_support::TestDir::new("pb", "auth");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let evs = events.lock().unwrap();
        assert!(!evs.iter().any(|e| matches!(e, CodeEvent::Error { .. })), "{evs:?}");
        assert!(matches!(evs.last(), Some(CodeEvent::Status { state, .. }) if state == "exited"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A prompt whose id is its text, sent with `blocks` (or just the text).
    fn prompt_with(
        tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>,
        text: &str,
        blocks: Option<Vec<serde_json::Value>>,
    ) -> Delivery {
        deliver(tx, text, blocks, false)
    }

    /// A prompt sent with Ctrl+Enter: it cancels the running turn to go next.
    fn force(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>, text: &str) -> Delivery {
        deliver(tx, text, None, true)
    }

    fn deliver(
        tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>,
        text: &str,
        blocks: Option<Vec<serde_json::Value>>,
        force: bool,
    ) -> Delivery {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let msg = UserMessage {
            id: text.into(),
            blocks: blocks.unwrap_or_else(|| vec![json!({ "type": "text", "text": text })]),
            text: text.into(),
            origin: "me".into(),
            attachments: json!([]),
        };
        tx.send(AgentCmd::Prompt { msg, force, reply: Some(reply) }).unwrap();
        rx.blocking_recv().unwrap().unwrap()
    }

    fn prompt(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>, text: &str) -> Delivery {
        prompt_with(tx, text, None)
    }

    /// What the fake agent said it got, in order (`prompt:x`, `steer:x`, `interject:x`).
    fn heard(evs: &[CodeEvent]) -> Vec<String> {
        evs.iter()
            .filter_map(|e| match e {
                CodeEvent::Update { update } => update["content"]["text"].as_str().map(str::to_owned),
                _ => None,
            })
            .collect()
    }

    /// Once the agent has said `n` things: its text may trail the turn's end.
    fn agent_heard(events: &Events, n: usize) -> Vec<String> {
        wait_for(events, "agent text", |evs| heard(evs).len() >= n);
        heard(&events.lock().unwrap())
    }

    /// How each prompt went, as the transcript heard it: (id, delivery).
    fn deliveries(events: &Events) -> Vec<(String, Delivery)> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CodeEvent::UserPrompt { prompt_id, delivery, .. } => Some((prompt_id.clone(), *delivery)),
                _ => None,
            })
            .collect()
    }

    fn steering_advertised(events: &Events) -> bool {
        events.lock().unwrap().iter().any(|e| matches!(e, CodeEvent::SessionReady { extensions, .. } if extensions.steering))
    }

    fn ready(events: &Events) {
        wait_for(events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
    }

    fn no_errors(events: &Events) {
        let evs = events.lock().unwrap();
        assert!(!evs.iter().any(|e| matches!(e, CodeEvent::Error { .. })), "{evs:?}");
    }

    #[test]
    fn steering_joins_the_running_turn() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert!(steering_advertised(&events));

        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "also this"), Delivery::Steered);
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        // Idle again: the next one is a turn of its own.
        assert_eq!(prompt(&tx, "after"), Delivery::Sent);
        wait_for(&events, "second promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);

        assert_eq!(agent_heard(&events, 4), ["prompt:hold", "steer:also this", "steer:release", "prompt:after"]);
        assert_eq!(
            deliveries(&events),
            [
                ("hold".into(), Delivery::Sent),
                ("also this".into(), Delivery::Steered),
                ("release".into(), Delivery::Steered),
                ("after".into(), Delivery::Sent),
            ]
        );
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261121-04: a switch to a ChatGPT sign-in (`exclusive`) is refused by the loop itself while a turn runs or a
    /// prompt waits, so nothing admitted under the earlier model goes on under the new one.
    #[test]
    fn an_exclusive_model_switch_waits_for_an_idle_session() {
        let dir = crate::test_support::TestDir::new("pb", "exclusive");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--legacy-config"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        let set = |exclusive: bool| {
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.send(AgentCmd::SetModel { model_id: "m2".into(), exclusive, reply }).unwrap();
            rx.blocking_recv().unwrap()
        };
        set(true).expect("idle: allowed");
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(set(true).unwrap_err().to_string(), crate::chatgpt_fence::BUSY, "a running turn");
        assert_eq!(prompt(&tx, "next"), Delivery::Queued);
        assert_eq!(set(true).unwrap_err().to_string(), crate::chatgpt_fence::BUSY, "a queued prompt");
        set(false).expect("an ordinary switch is not held up");
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_exclusive_model_switch_is_allowed_once_steers_are_answered_and_the_turn_ends() {
        let dir = crate::test_support::TestDir::new("pb", "exclusive-steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering", "--legacy-config"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "also this"), Delivery::Steered);
        assert_eq!(exclusive_switch_refusal(&tx).as_deref(), Some(crate::chatgpt_fence::BUSY));
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "the turn's end", |evs| evs.iter().any(prompt_done));
        assert_eq!(exclusive_switch_refusal(&tx), None);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The reply to a prompt, or `None` if none came in `secs`.
    fn steer_within(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>, text: &str, secs: u64) -> Option<Delivery> {
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        let msg = UserMessage { id: text.into(), blocks: vec![json!({ "type": "text", "text": text })], text: text.into(), origin: "me".into(), attachments: json!([]) };
        tx.send(AgentCmd::Prompt { msg, force: false, reply: Some(reply) }).unwrap();
        let t0 = std::time::Instant::now();
        while t0.elapsed() < Duration::from_secs(secs) {
            if let Ok(r) = rx.try_recv() {
                return Some(r.unwrap());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn exclusive_switch_refusal(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>) -> Option<String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SetModel { model_id: "m2".into(), exclusive: true, reply }).unwrap();
        rx.blocking_recv().unwrap().err().map(|e| e.to_string())
    }

    /// pb-20261225-67: an agent that never answers a steer does not keep the sender waiting, and a switch to a
    /// ChatGPT sign-in stays refused, also after the turn, while that steer may still be answered.
    #[test]
    fn a_steer_never_answered_does_not_keep_the_sender_waiting() {
        let dir = crate::test_support::TestDir::new("pb", "steer-mute");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering", "--legacy-config"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(steer_within(&tx, "MUTE", 10), Some(Delivery::Steered));
        assert_eq!(exclusive_switch_refusal(&tx).as_deref(), Some(crate::chatgpt_fence::BUSY));
        assert_eq!(steer_within(&tx, "release", 10), Some(Delivery::Steered), "the next prompt goes through");
        wait_for(&events, "the turn's end", |evs| evs.iter().any(prompt_done));
        assert_eq!(exclusive_switch_refusal(&tx).as_deref(), Some(crate::chatgpt_fence::BUSY), "the steer is still out");
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A refusal that comes after the sender was answered still queues the message, behind the running turn.
    #[test]
    fn a_late_steer_refusal_still_queues_the_message() {
        let dir = crate::test_support::TestDir::new("pb", "steer-tardy");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering", "--legacy-config"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(steer_within(&tx, "TARDY", 4), Some(Delivery::Steered));
        wait_for(&events, "the late refusal", |evs| evs.iter().any(|e| matches!(e, CodeEvent::UserPrompt { delivery: Delivery::Queued, .. })));
        assert_eq!(events.lock().unwrap().iter().filter(|e| prompt_done(e)).count(), 0, "one turn, still running");
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        assert_eq!(agent_heard(&events, 4), ["prompt:hold", "steer:tardy", "steer:release", "prompt:TARDY"]);
        assert_eq!(exclusive_switch_refusal(&tx), None);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_steer_waits_for_the_next_turn() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "brief"), Delivery::Sent);
        assert_eq!(prompt(&tx, "refuse"), Delivery::Queued);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        assert_eq!(agent_heard(&events, 2), ["prompt:brief", "prompt:refuse"]);
        assert_eq!(
            deliveries(&events),
            [
                ("brief".into(), Delivery::Sent),
                ("refuse".into(), Delivery::Steered),
                ("refuse".into(), Delivery::Queued),
                ("refuse".into(), Delivery::Sent),
            ]
        );
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prompts_mid_turn_wait_without_steering() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert!(!steering_advertised(&events));

        assert_eq!(prompt(&tx, "brief"), Delivery::Sent);
        assert_eq!(prompt(&tx, "second"), Delivery::Queued);
        assert_eq!(prompt(&tx, "third"), Delivery::Queued);
        tx.send(AgentCmd::Unqueue { reply: None, prompt_id: "third".into() }).unwrap();
        // The queued one goes out once the running turn ends, as a turn of its own.
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);

        assert_eq!(agent_heard(&events, 2), ["prompt:brief", "prompt:second"]);
        assert_eq!(
            deliveries(&events),
            [
                ("brief".into(), Delivery::Sent),
                ("second".into(), Delivery::Queued),
                ("third".into(), Delivery::Queued),
                ("second".into(), Delivery::Sent),
            ]
        );
        let unqueued = |e: &CodeEvent| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: false } if prompt_ids == &["third"]);
        assert_eq!(count(&events, unqueued), 1);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A non-steering agent can pull a queued peer message mid-turn so it never becomes the next turn.
    #[test]
    fn accept_queued_agent_message_mid_turn() {
        let dir = crate::test_support::TestDir::new("pb", "accept");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);

        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        let peer = UserMessage {
            id: "peer-1".into(),
            blocks: vec![json!({ "type": "text", "text": "hello from peer" })],
            text: "hello from peer".into(),
            origin: "agent:node-a:session-b".into(),
            attachments: json!([]),
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::Prompt { msg: peer, force: false, reply: Some(reply) }).unwrap();
        assert_eq!(rx.blocking_recv().unwrap().unwrap(), Delivery::Queued);

        // A user-queued prompt is not offered as a peer agent message.
        assert_eq!(prompt(&tx, "user-queued"), Delivery::Queued);

        let (list_reply, list_rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::ListQueuedAgent { reply: list_reply }).unwrap();
        let listed = list_rx.blocking_recv().unwrap().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].message_id, "peer-1");
        assert!(listed[0].preview.contains("hello from peer"));

        let (accept_reply, accept_rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::AcceptQueuedAgent {
            prompt_id: "peer-1".into(),
            reply: accept_reply,
        })
        .unwrap();
        assert_eq!(accept_rx.blocking_recv().unwrap().unwrap(), "hello from peer");

        let unqueued =
            |e: &CodeEvent| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: false } if prompt_ids == &["peer-1"]);
        wait_for(&events, "accepted", |evs| evs.iter().any(unqueued));

        // Stopping the hold drops the remaining user queue; the accepted peer never starts a turn.
        tx.send(AgentCmd::Cancel).unwrap();
        wait_for(&events, "cancelled", |evs| {
            evs.iter().any(|e| matches!(e, CodeEvent::PromptDone { stop_reason, .. } if stop_reason == "cancelled"))
        });
        assert_eq!(agent_heard(&events, 1), ["prompt:hold"]);
        assert!(!deliveries(&events).iter().any(|(id, d)| id == "peer-1" && *d == Delivery::Sent));
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

        /// pb-20261107-30: a Stop KEEPS peer messages — they stay listed (no Unqueued for them)
    /// and the following turns deliver each one; only this window's own prompt goes back to
    /// the composer. Restoring the old drain-on-Cancel turns this red (the List assertion).
    #[test]
    fn stopping_keeps_peer_messages_and_the_next_turns_deliver_them() {
        let dir = crate::test_support::TestDir::new("pb", "keep");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        // Three peer messages behind the running turn, plus one of our own.
        for (i, text) in ["peer one", "peer two", "peer three"].into_iter().enumerate() {
            let peer = UserMessage {
                id: format!("peer-{i}"),
                blocks: vec![json!({ "type": "text", "text": text })],
                text: text.into(),
                origin: "agent:node-a:session-b".into(),
                attachments: json!([]),
            };
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.send(AgentCmd::Prompt { msg: peer, force: false, reply: Some(reply) }).unwrap();
            assert_eq!(rx.blocking_recv().unwrap().unwrap(), Delivery::Queued, "{text}");
        }
        assert_eq!(prompt(&tx, "mine"), Delivery::Queued);

        // Stop: the own prompt is handed back; the peers are never unqueued.
        let handed_back = |e: &CodeEvent| {
            matches!(e, CodeEvent::Unqueued { prompt_ids, restore: true } if prompt_ids == &["mine"])
        };
        tx.send(AgentCmd::Cancel).unwrap();
        wait_for(&events, "cancelled", |evs| {
            evs.iter().any(|e| matches!(e, CodeEvent::PromptDone { stop_reason, .. } if stop_reason == "cancelled"))
        });
        wait_for(&events, "own prompt handed back", |evs| evs.iter().any(handed_back));
        assert_eq!(count(&events, handed_back), 1, "only the own prompt goes back to the composer");
        let peer_unqueued = |e: &CodeEvent| {
            matches!(e, CodeEvent::Unqueued { prompt_ids, .. } if prompt_ids.iter().any(|id| id.starts_with("peer-")))
        };
        assert_eq!(count(&events, peer_unqueued), 0, "a Stop never unqueues a peer");

        // Peers still listed after the Stop.
        let (list_reply, list_rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::ListQueuedAgent { reply: list_reply }).unwrap();
        let listed = list_rx.blocking_recv().unwrap().unwrap();
        let mut ids: Vec<String> = listed.iter().map(|m| m.message_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, ["peer-0", "peer-1", "peer-2"], "peers survive the Stop: {ids:?}");

        // The NEXT turns deliver them: a fresh user prompt starts, and each turn end pops
        // one peer until all three have been heard in the transcript.
        assert_eq!(prompt(&tx, "fresh"), Delivery::Sent);
        wait_for(&events, "all three peers delivered", |evs| {
            let heard: Vec<String> = evs
                .iter()
                .filter_map(|e| match e {
                    CodeEvent::UserPrompt { text, delivery: Delivery::Sent, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            ["peer one", "peer two", "peer three"].iter().all(|t| heard.iter().any(|h| h == t))
        });
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261107-30: the two removal mechanisms' loop side — Unqueue answers whether a
    /// PEER was removed (so the caller can tell its sender), and DrainQueuedAgent hands the
    /// peers over for pre-stop notices while leaving user prompts alone.
    #[test]
    fn unqueue_and_drain_report_peers_for_notices() {
        let dir = crate::test_support::TestDir::new("pb", "drain");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        for (i, text) in ["peer a", "peer b"].into_iter().enumerate() {
            let peer = UserMessage {
                id: format!("peer-{i}"),
                blocks: vec![json!({ "type": "text", "text": text })],
                text: text.into(),
                origin: "agent:node-a:session-b".into(),
                attachments: json!([]),
            };
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.send(AgentCmd::Prompt { msg: peer, force: false, reply: Some(reply) }).unwrap();
            assert_eq!(rx.blocking_recv().unwrap().unwrap(), Delivery::Queued);
        }
        assert_eq!(prompt(&tx, "mine"), Delivery::Queued);

        // Removing a PEER reports true (the caller tells its sender); an own prompt reports
        // false (it goes back to the composer instead).
        let (r1, rx1) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::Unqueue { prompt_id: "peer-0".into(), reply: Some(r1) }).unwrap();
        assert!(rx1.blocking_recv().unwrap(), "peer removal reports true");
        let (r2, rx2) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::Unqueue { prompt_id: "mine".into(), reply: Some(r2) }).unwrap();
        assert!(!rx2.blocking_recv().unwrap(), "own removal reports false");

        // Drain hands over exactly the remaining peer for notices (user prompts stay).
        let (d, drx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::DrainQueuedAgent { reply: d }).unwrap();
        let drained = drx.blocking_recv().unwrap();
        let ids: Vec<&str> = drained.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["peer-1"], "only peers drain: {ids:?}");
        assert!(drained[0].origin.starts_with("agent:"), "the sender travels with it");
        let (l, lrx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::ListQueuedAgent { reply: l }).unwrap();
        assert!(lrx.blocking_recv().unwrap().unwrap().is_empty(), "the drained peer is gone");
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

#[test]
    fn stopping_hands_back_the_queue() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "next"), Delivery::Queued);
        assert_eq!(prompt(&tx, "and next"), Delivery::Queued);
        tx.send(AgentCmd::Cancel).unwrap();
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        // Nothing follows a stopped turn; the queued text goes back to whoever wrote it.
        assert_eq!(prompt(&tx, "fresh"), Delivery::Sent);
        wait_for(&events, "second promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);

        assert_eq!(agent_heard(&events, 2), ["prompt:hold", "prompt:fresh"]);
        let handed_back =
            |e: &CodeEvent| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: true } if prompt_ids == &["next", "and next"]);
        assert_eq!(count(&events, handed_back), 1);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A held turn with a peer message and an own prompt waiting behind it — the full queue a
    /// dying loop has to account for (pb-20261111-74).
    fn hold_with_a_full_queue(tx: &tokio::sync::mpsc::UnboundedSender<AgentCmd>) {
        assert_eq!(prompt(tx, "hold"), Delivery::Sent);
        let peer = UserMessage {
            id: "peer-0".into(),
            blocks: vec![json!({ "type": "text", "text": "peer msg" })],
            text: "peer msg".into(),
            origin: "agent:node-a:session-b".into(),
            attachments: json!([]),
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::Prompt { msg: peer, force: false, reply: Some(reply) }).unwrap();
        assert_eq!(rx.blocking_recv().unwrap().unwrap(), Delivery::Queued);
        assert_eq!(prompt(tx, "mine"), Delivery::Queued);
    }

    /// What every dying queue must have said (pb-20261111-74): own prompts back to the
    /// composer, the peer entry hard-dropped out of the mirror, and its sender handed the
    /// entry with the reason — silence is the bug this row closes.
    fn told_the_queue(events: &Events, reason: &str) {
        assert_eq!(
            count(events, |e| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: true } if prompt_ids == &["mine"])),
            1,
            "the own prompt went back to the composer"
        );
        assert_eq!(
            count(events, |e| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: false } if prompt_ids == &["peer-0"])),
            1,
            "the peer entry left the mirror, hard-dropped"
        );
        assert_eq!(
            count(events, |e| matches!(e, CodeEvent::QueueDropped { entries, reason: r }
                if r == reason
                    && entries.len() == 1
                    && entries[0].message_id == "peer-0"
                    && entries[0].origin == "agent:node-a:session-b")),
            1,
            "the peer sender is handed the entry with its reason ({reason})"
        );
    }

    /// pb-20261111-74 (the Shutdown path): a loop that ends on `AgentCmd::Shutdown` with the
    /// queue full is not silent — the window hears every id leave, and the peer entry travels
    /// to `on_code_event`, which tells its sender.
    #[test]
    fn shutdown_tells_the_queue_before_the_loop_ends() {
        let dir = crate::test_support::TestDir::new("pb", "shutdown");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        hold_with_a_full_queue(&tx);

        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();

        told_the_queue(&events, "the agent was stopped");
        no_errors(&events);
        assert_eq!(
            count(&events, |e| matches!(e, CodeEvent::Status { state, .. } if state == "exited")),
            1,
            "the loop still reports its end"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261111-74 (the crash path): an agent that dies with the queue full — the forced
    /// send ends the held turn, and its prompt is the one the agent dies receiving — still
    /// tells the window and the sender before the loop goes.
    #[test]
    fn a_crash_tells_the_queue_before_the_loop_goes() {
        let dir = crate::test_support::TestDir::new("pb", "crash");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        hold_with_a_full_queue(&tx);

        // The forced send ends the held turn; "die" sits at the front of the queue (forced
        // rank), so it becomes the next turn — and the agent exits receiving it, mid-queue.
        assert_eq!(force(&tx, "die"), Delivery::Queued);
        thread.join().unwrap();

        told_the_queue(&events, "the agent crashed");
        // The crash still reports itself (the exited explanation), and the loop is gone.
        assert!(
            count(&events, |e| matches!(e, CodeEvent::Error { .. })) >= 1,
            "the crash is reported, not swallowed"
        );
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Status { state, .. } if state == "exited")), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// pb-20261111-74 (the third way the loop ends): every command sender gone — the channel
    /// closes under the loop — drains the queue the same way. No ending of a loop with a full
    /// queue is silent.
    #[test]
    fn a_closed_command_channel_tells_the_queue_too() {
        let dir = crate::test_support::TestDir::new("pb", "channel");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        hold_with_a_full_queue(&tx);

        drop(tx); // no Shutdown: every sender is simply gone
        thread.join().unwrap();

        told_the_queue(&events, "the agent was stopped");
        no_errors(&events);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn stop_reasons(events: &Events) -> Vec<serde_json::Value> {
        let evs = events.lock().unwrap();
        evs.iter()
            .filter_map(|e| match e {
                CodeEvent::PromptDone { stop_reason, .. } => Some(stop_reason.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn force_send_cancels_the_turn_instead_of_steering() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        // Idle, a forced send is just a send.
        assert_eq!(force(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "also this"), Delivery::Steered);
        assert_eq!(force(&tx, "urgent"), Delivery::Queued);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);

        // The cancelled turn's output stays; the forced prompt is the next turn.
        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "steer:also this", "prompt:urgent"]);
        assert_eq!(stop_reasons(&events), [json!("cancelled"), json!("end_turn")]);
        assert_eq!(
            deliveries(&events),
            [
                ("hold".into(), Delivery::Sent),
                ("also this".into(), Delivery::Steered),
                ("urgent".into(), Delivery::Queued),
                ("urgent".into(), Delivery::Sent),
            ]
        );
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `session/cancel` kills a running shell command in Claude Code and Patchbay's agent: a forced
    /// send steers there (`force_steers`) and the turn is not cancelled.
    #[test]
    fn force_send_steers_where_that_backgrounds_tools() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let ext = crate::code::agents::Extensions { force_steers: true, ..Default::default() };
        let Some((events, tx, thread)) = spawn_fake_agent_ext(&dir, &["--no-methods", "--steering"], "", ext) else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(force(&tx, "urgent"), Delivery::Steered);
        assert_eq!(prompt(&tx, "release"), Delivery::Steered);
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));

        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "steer:urgent", "steer:release"]);
        assert_eq!(stop_reasons(&events), [json!("end_turn")]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn send_now_jumps_the_queue() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "first"), Delivery::Queued);
        assert_eq!(prompt(&tx, "second"), Delivery::Queued);
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SendNow { prompt_id: "second".into(), reply: Some(reply) }).unwrap();
        assert!(rx.blocking_recv().unwrap().is_ok(), "Send now reports what it did");
        // The rest of the queue still follows, after the one sent now.
        wait_for(&events, "three turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 3);

        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "prompt:second", "prompt:first"]);
        assert_eq!(stop_reasons(&events), [json!("cancelled"), json!("end_turn"), json!("end_turn")]);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Unqueued { .. })), 0);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The agent takes a steer, then a forced send cancels that turn before the agent's answer
    /// comes back: the steered message went down with the turn, so it goes again.
    #[test]
    fn a_steer_cut_off_by_a_forced_send_goes_again() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        // Answered 0.3s late, by when `brief` (0.5s) is running.
        let (reply, slow) = tokio::sync::oneshot::channel();
        let msg = UserMessage {
            id: "slow".into(),
            blocks: vec![json!({ "type": "text", "text": "slow" })],
            text: "slow".into(),
            origin: "me".into(),
            attachments: json!([]),
        };
        tx.send(AgentCmd::Prompt { msg, force: false, reply: Some(reply) }).unwrap();
        assert_eq!(force(&tx, "brief"), Delivery::Queued);
        assert_eq!(slow.blocking_recv().unwrap().unwrap(), Delivery::Queued);
        wait_for(&events, "three turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 3);

        assert_eq!(agent_heard(&events, 4), ["prompt:hold", "steer:slow", "prompt:brief", "prompt:slow"]);
        assert_eq!(stop_reasons(&events), [json!("cancelled"), json!("end_turn"), json!("end_turn")]);
        assert_eq!(
            deliveries(&events),
            [
                ("hold".into(), Delivery::Sent),
                ("slow".into(), Delivery::Steered),
                ("brief".into(), Delivery::Queued),
                ("brief".into(), Delivery::Sent),
                ("slow".into(), Delivery::Queued),
                ("slow".into(), Delivery::Sent),
            ]
        );
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// "Send now" on a message steered into the running turn: the turn is cancelled and the
    /// message goes next, as a prompt of its own.
    #[test]
    fn send_now_takes_a_steered_message_out_of_the_turn() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "also this"), Delivery::Steered);
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SendNow { prompt_id: "also this".into(), reply: Some(reply) }).unwrap();
        assert!(rx.blocking_recv().unwrap().is_ok(), "Send now reports what it did");
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);

        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "steer:also this", "prompt:also this"]);
        assert_eq!(stop_reasons(&events), [json!("cancelled"), json!("end_turn")]);
        assert_eq!(
            deliveries(&events),
            [
                ("hold".into(), Delivery::Sent),
                ("also this".into(), Delivery::Steered),
                ("also this".into(), Delivery::Queued),
                ("also this".into(), Delivery::Sent),
            ]
        );
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// ✕ on the waiting bubble (`code_unqueue`): the steered message comes out of the running
    /// turn's tracking and the transcript drops it, without touching the turn.
    #[test]
    fn unqueue_retracts_a_steered_message() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "also this"), Delivery::Steered);
        tx.send(AgentCmd::Unqueue { reply: None, prompt_id: "also this".into() }).unwrap();
        wait_for(&events, "the retraction", |evs| {
            evs.iter().any(|e| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: false } if prompt_ids == &["also this"]))
        });
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Unqueued { .. })), 1);
        // The turn runs on untouched; the message never goes out as a prompt of its own.
        tx.send(AgentCmd::Cancel).unwrap();
        wait_for(&events, "the turn to end", |evs| evs.iter().any(prompt_done));
        assert_eq!(agent_heard(&events, 2), ["prompt:hold", "steer:also this"]);
        assert_eq!(
            deliveries(&events),
            [
                ("hold".into(), Delivery::Sent),
                ("also this".into(), Delivery::Steered),
            ]
        );
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The agent answers the steer after the user took the message back (the fake answers 0.3s
    /// late, into a turn a forced send has just cut off): the answer is dropped instead of
    /// putting the message back in the queue to send again.
    #[test]
    fn a_retracted_message_stays_gone_when_the_agents_late_answer_arrives() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--steering"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        let msg = UserMessage {
            id: "slow".into(),
            blocks: vec![json!({ "type": "text", "text": "slow" })],
            text: "slow".into(),
            origin: "me".into(),
            attachments: json!([]),
        };
        tx.send(AgentCmd::Prompt { msg, force: false, reply: None }).unwrap();
        tx.send(AgentCmd::Unqueue { reply: None, prompt_id: "slow".into() }).unwrap();
        wait_for(&events, "the retraction", |evs| {
            evs.iter().any(|e| matches!(e, CodeEvent::Unqueued { prompt_ids, restore: false } if prompt_ids == &["slow"]))
        });
        // A forced send cuts the turn the steer went into; the late answer must not resend it.
        assert_eq!(force(&tx, "urgent"), Delivery::Queued);
        wait_for(&events, "the turn to restart", |evs| {
            evs.iter().any(|e| matches!(e, CodeEvent::Update { update } if update["content"]["text"] == "prompt:urgent"))
        });
        // Past the fake agent's 0.3s steer answer, by now delivered and handled.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !deliveries(&events).iter().any(|(id, d)| id == "slow" && *d != Delivery::Steered),
            "the retracted message went back out: {:?}",
            deliveries(&events)
        );
        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "steer:slow", "prompt:urgent"]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Send now on a message that is neither queued nor steered in (it already went out, or the
    /// turn ended): the button says so instead of doing nothing.
    #[test]
    fn send_now_says_so_when_the_message_is_no_longer_waiting() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SendNow { prompt_id: "gone".into(), reply: Some(reply) }).unwrap();
        let err = rx.blocking_recv().unwrap().unwrap_err();
        assert!(err.to_string().contains("no longer waiting"), "{err}");
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Claude Code and Patchbay's agent steer instead of cancelling (`force_steers`): Send now
    /// under the bubble of a message already in the running turn says why it cannot act there,
    /// while a message the agent refused to steer (so it queued) still goes in on Send now.
    #[test]
    fn send_now_says_so_on_a_force_steers_host_that_cannot_take_the_message_out() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let ext = crate::code::agents::Extensions { force_steers: true, ..Default::default() };
        let Some((events, tx, thread)) = spawn_fake_agent_ext(&dir, &["--no-methods", "--steering"], "", ext) else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "also this"), Delivery::Steered);
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SendNow { prompt_id: "also this".into(), reply: Some(reply) }).unwrap();
        let err = rx.blocking_recv().unwrap().unwrap_err();
        assert!(err.to_string().contains("already in the running turn"), "{err}");
        // Nothing moved: no cancel, no queue event, the agent heard nothing new.
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::PromptDone { .. })), 0);
        assert_eq!(count(&events, |e| matches!(e, CodeEvent::Unqueued { .. })), 0);
        assert_eq!(agent_heard(&events, 2), ["prompt:hold", "steer:also this"]);
        // The agent refused the steer, so the message waited in the queue: Send now steers it in.
        assert_eq!(prompt(&tx, "refuse"), Delivery::Queued);
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(AgentCmd::SendNow { prompt_id: "refuse".into(), reply: Some(reply) }).unwrap();
        assert!(rx.blocking_recv().unwrap().is_ok(), "a queued message still goes in");
        wait_for(&events, "the queued message steered in", |evs| {
            evs.iter()
                .filter(|e| matches!(e, CodeEvent::UserPrompt { prompt_id, delivery, .. } if prompt_id == "refuse" && *delivery == Delivery::Steered))
                .count()
                >= 2
        });
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// While a forced send's cancel is in flight, the turn is still running but on its way out:
    /// a plain prompt waits behind the forced one instead of steering into it.
    #[test]
    fn a_prompt_during_a_forced_cancel_waits() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let flags = ["--no-methods", "--steering", "--slow-cancel"];
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &flags, "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(force(&tx, "urgent"), Delivery::Queued);
        assert_eq!(prompt(&tx, "later"), Delivery::Queued);
        wait_for(&events, "three turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 3);

        assert_eq!(agent_heard(&events, 4), ["prompt:hold", "cancel", "prompt:urgent", "prompt:later"]);
        assert_eq!(stop_reasons(&events), [json!("cancelled"), json!("end_turn"), json!("end_turn")]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Forced sends and "Send now" go in the order they were made, ahead of the plain queue, and
    /// the turn gets one cancel however many pile up behind it.
    #[test]
    fn forced_sends_keep_their_order() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--slow-cancel"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(prompt(&tx, "normal"), Delivery::Queued);
        assert_eq!(force(&tx, "first"), Delivery::Queued);
        assert_eq!(prompt(&tx, "third"), Delivery::Queued);
        tx.send(AgentCmd::SendNow { prompt_id: "third".into(), reply: None }).unwrap();
        assert_eq!(force(&tx, "second"), Delivery::Queued);
        wait_for(&events, "five turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 5);

        assert_eq!(
            agent_heard(&events, 6),
            ["prompt:hold", "cancel", "prompt:first", "prompt:third", "prompt:second", "prompt:normal"]
        );
        assert_eq!(stop_reasons(&events)[0], json!("cancelled"));
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An agent slow to stop a cancelled turn gets a notice, and the forced message still goes
    /// once the turn ends.
    #[test]
    fn a_slow_cancel_gets_a_notice_and_the_forced_send_still_goes() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods", "--late-cancel"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert_eq!(prompt(&tx, "hold"), Delivery::Sent);
        assert_eq!(force(&tx, "urgent"), Delivery::Queued);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);

        let notices: Vec<_> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Notice { message } => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("hasn't stopped its turn"));
        assert_eq!(agent_heard(&events, 3), ["prompt:hold", "cancel", "prompt:urgent"]);
        assert_eq!(stop_reasons(&events), [json!("cancelled"), json!("end_turn")]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn grok_interjects_text_and_queues_files() {
        let dir = crate::test_support::TestDir::new("pb", "steer");
        let ext = crate::code::agents::Extensions { interject: true, ..Default::default() };
        let Some((events, tx, thread)) = spawn_fake_agent_ext(&dir, &["--no-methods", "--interject"], "", ext) else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        assert!(steering_advertised(&events));

        assert_eq!(prompt(&tx, "brief"), Delivery::Sent);
        assert_eq!(prompt(&tx, "look left"), Delivery::Steered);
        let with_file = vec![
            json!({ "type": "resource_link", "name": "a.rs", "uri": "file:///a.rs" }),
            json!({ "type": "text", "text": "see this" }),
        ];
        assert_eq!(prompt_with(&tx, "see this", Some(with_file)), Delivery::Queued);
        wait_for(&events, "two turns", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        assert_eq!(agent_heard(&events, 3), ["prompt:brief", "interject:look left", "prompt:see this"]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn subagents_advertised_and_kept_out_of_the_transcript() {
        let dir = crate::test_support::TestDir::new("pb", "subagent");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        send_prompt(&tx, "subagent");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        assert_eq!(agent_heard(&events, 2), ["prompt:subagent", "subagents:True"]);
        no_errors(&events);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn undecodable_frames_reach_the_ui() {
        let dir = crate::test_support::TestDir::new("pb", "odd");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        ready(&events);
        send_prompt(&tx, "odd");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        wait_for(&events, "both permissions", |evs| {
            let n = |f: fn(&CodeEvent) -> bool| evs.iter().filter(|e| f(e)).count();
            n(|e| matches!(e, CodeEvent::Permission { .. })) == 1 && n(|e| matches!(e, CodeEvent::Unrecognized { .. })) == 3
        });
        let evs = events.lock().unwrap();
        let unknown: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Unrecognized { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(unknown[0].contains("\"brand_new\""), "{unknown:?}");
        assert!(unknown[1].contains("without a session id"), "{unknown:?}");
        assert!(unknown[2].contains("permission"), "{unknown:?}");
        // Unknown values the UI can show go through as they are.
        assert!(evs.iter().any(|e| matches!(e, CodeEvent::Update { update } if update["status"] == "cancelled")));
        assert!(evs.iter().any(
            |e| matches!(e, CodeEvent::Permission { request, .. } if request["options"][0]["kind"] == "allow_for_session")
        ));
        drop(evs);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn steering_needs_advertising() {
        assert_eq!(Steer::of(&json!({ "_meta": { "steering": { "supported": true } } }), false), Some(Steer::Acp));
        // An agent that answers any `_` method (Antigravity) but advertises nothing doesn't steer.
        assert_eq!(Steer::of(&json!({ "_meta": {} }), false), None);
        assert_eq!(Steer::of(&json!({ "_meta": { "steering": { "supported": "yes" } } }), false), None);
        assert_eq!(Steer::of(&json!({}), true), Some(Steer::Interject));
    }

    #[test]
    fn steering_requests_and_answers() {
        let blocks = [json!({ "type": "text", "text": "a" }), json!({ "type": "image", "data": "x", "mimeType": "image/png" })];
        let (method, params) = Steer::Acp.request("s", &blocks).unwrap();
        assert_eq!(method, "session/steering");
        assert_eq!(params["prompt"].as_array().unwrap().len(), 2);
        assert_eq!(params["_meta"]["steering"]["idleBehavior"], "promptRequired");

        let (method, params) = Steer::Interject.request("s", &blocks).unwrap();
        assert_eq!(method, "x.ai/interject");
        assert_eq!(params["text"], "a");
        assert_eq!(params["content"][1]["type"], "image");
        let note_and_text = [json!({ "type": "text", "text": "note" }), json!({ "type": "text", "text": "ask" })];
        assert_eq!(Steer::Interject.request("s", &note_and_text).unwrap().1["text"], "note\n\nask");
        assert!(Steer::Interject.request("s", &[json!({ "type": "resource", "resource": {} })]).is_none());

        assert!(matches!(steer_outcome(&json!({ "outcome": "injected" })), Steered::Yes));
        assert!(matches!(steer_outcome(&json!({ "outcome": "startedNewTurn" })), Steered::Yes));
        assert!(matches!(steer_outcome(&json!({ "status": "queued" })), Steered::Yes));
        assert!(matches!(steer_outcome(&json!({ "outcome": "promptRequired" })), Steered::HandedBack));
        assert!(matches!(steer_outcome(&json!({ "outcome": "failed" })), Steered::No));
        assert!(matches!(steer_outcome(&json!(null)), Steered::No));
    }

    /// A provider's usage limit comes back as a JSON-RPC error whose `data` names it. The turn's
    /// failure reaches the delivery log as codes only: the agent's text (it can name the account)
    /// stays in the transcript's error and nowhere else.
    #[test]
    fn a_usage_limit_error_becomes_a_structured_turn_failed_event() {
        let dir = crate::test_support::TestDir::new("pb", "limit");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        authenticate(&tx, "api-key", Some("sk-test")).unwrap();
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        let msg = UserMessage {
            id: "peer-limit".into(),
            blocks: vec![json!({ "type": "text", "text": "usage-limit" })],
            text: "usage-limit".into(),
            origin: "agent:node-a:session-b".into(),
            attachments: json!([]),
        };
        tx.send(AgentCmd::Prompt { msg, force: false, reply: None }).unwrap();
        wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 1);
        let evs = events.lock().unwrap();
        let at = evs.iter().position(|e| matches!(e, CodeEvent::TurnFailed { .. })).expect("a TurnFailed event");
        match &evs[at] {
            CodeEvent::TurnFailed { prompt_id, origin, kind, resets_at, .. } => {
                assert_eq!(prompt_id, "peer-limit");
                assert_eq!(origin, "agent:node-a:session-b");
                assert_eq!(kind, "usage_limit_exceeded");
                assert_eq!(*resets_at, Some(1794449520));
            }
            _ => unreachable!(),
        }
        let shown = format!("{:?}", evs[at]);
        assert!(!shown.contains("ACCOUNT-DETAIL-SECRET") && !shown.contains("9:52"), "{shown}");
        assert!(
            evs[at..].iter().any(|e| matches!(e, CodeEvent::PromptDone { stop_reason, .. } if stop_reason == "error")),
            "the failure is reported before the turn is marked done"
        );
        drop(evs);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `data` with nothing but `errorKind` is for the delivery log, not the reader; any other
    /// `data` can explain the error, so it stays in the text.
    #[test]
    fn a_lone_error_kind_is_not_shown_in_the_turn_error() {
        let dir = crate::test_support::TestDir::new("pb", "kind");
        let Some((events, tx, thread)) = spawn_fake_agent(&dir) else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "authRequired", |evs| auth_events(evs) == 1);
        authenticate(&tx, "api-key", Some("sk-test")).unwrap();
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        send_prompt(&tx, "model-gone");
        wait_for(&events, "promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 1);
        send_prompt(&tx, "model-gone-detail");
        wait_for(&events, "second promptDone", |evs| evs.iter().filter(|e| prompt_done(e)).count() == 2);
        let evs = events.lock().unwrap();
        let errors: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                CodeEvent::Error { message } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        let kinds: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                CodeEvent::TurnFailed { kind, .. } => Some(kind.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["model_unavailable", "model_unavailable"]);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].ends_with("(HTTP 410)") && !errors[0].contains("errorKind"), "{errors:?}");
        assert!(errors[1].contains("errorKind") && errors[1].contains("retired last week"), "{errors:?}");
        drop(evs);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A used-up Claude plan limit, as claude-agent-acp 0.119 sends it: its fields are for code, so
    /// the reader sees the message alone, and it is still a limit and not a lost sign-in.
    #[test]
    fn a_claude_plan_limit_shows_its_message_only() {
        let limit = json!({ "status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1_800_000_000 });
        let text = "You've hit your session limit";
        for (code, data) in [
            (-32003, json!({ "poolId": "plan", "meterId": "five_hour", "resetsAt": "2027-01-15T08:00:00.000Z",
                "errorKind": "rate_limit", "rateLimit": limit })),
            (-32603, json!({ "errorKind": "rate_limit", "rateLimit": limit })),
        ] {
            let e = super::acp::Error::new(code, text).data(data);
            assert_eq!(super::turn_error_text(&e), text);
            assert_eq!(failure_kind(&e).0, "rate_limit");
            assert!(!super::is_auth_required(&e));
        }
        let e = super::acp::Error::new(-32603, text).data(json!({ "errorKind": "rate_limit", "details": "why" }));
        assert!(super::turn_error_text(&e).contains("why"), "other data is still shown");
    }

    /// A plan limit's reset time, sent as text, is read like a number. A limit field in a shape no agent
    /// sends is a detail, and stays visible.
    #[test]
    fn a_plan_limit_reset_is_read_and_unknown_shapes_stay_visible() {
        let e = |data: Value| super::acp::Error::new(-32003, "Limit reached").data(data);
        let limit = e(json!({ "errorKind": "rate_limit", "resetsAt": "2027-01-15T08:00:00.000Z" }));
        assert_eq!(failure_kind(&limit), ("rate_limit".to_owned(), Some(1_800_000_000)));
        assert_eq!(failure_kind(&e(json!({ "errorKind": "rate_limit", "resetsAt": "soon" }))).1, None);
        for (field, value) in [
            ("rateLimit", json!("DETAIL")),
            ("rateLimit", json!({ "note": "DETAIL" })),
            ("poolId", json!("the DETAIL pool")),
            ("meterId", json!({ "id": "DETAIL" })),
        ] {
            let mut data = json!({ "errorKind": "rate_limit" });
            data[field] = value;
            assert!(super::turn_error_text(&e(data)).contains("DETAIL"), "{field}");
        }
    }

    #[test]
    fn failure_kind_reads_native_provider_errors() {
        for (status, expected) in [
            (401, "auth"),
            (402, "billing"),
            (403, "forbidden"),
            (404, "model_unavailable"),
            (410, "model_unavailable"),
            (429, "rate_limit"),
            (503, "overloaded"),
        ] {
            let error = patchbay_llm::Error::from_response(status, None, "", "");
            let mut rpc = super::acp::Error::new(-32603, error.to_string());
            if let Some(kind) = error.error_kind() {
                rpc = rpc.data(json!({ "errorKind": kind }));
            }
            let (kind, resets_at) = failure_kind(&rpc);
            assert_eq!(kind, expected, "HTTP {status}");
            assert_eq!(resets_at, None);
            assert!(!super::is_auth_required(&rpc));
            assert!(!is_retriable_transport(&rpc));
            let failure = crate::turn_failure::Failure { kind, resets_at };
            assert_eq!(crate::turn_failure::may_rewake(&failure, 0), status == 429, "HTTP {status}");
            assert!(!crate::turn_failure::may_rewake(&failure, 1), "HTTP {status}");
        }
    }

    /// The two fields Patchbay's own agent sends are read, and are not shown. Anything else in `data`,
    /// or a reset that is not a number, still is.
    #[test]
    fn a_kind_with_a_reset_time_is_read_and_not_shown() {
        let e = |data: Value| super::acp::Error::new(-32603, "The provider is limiting requests.").data(data);
        let limit = e(json!({ "errorKind": "rate_limit", "resetsAt": 1_794_449_520u64 }));
        assert_eq!(failure_kind(&limit), ("rate_limit".to_owned(), Some(1_794_449_520)));
        for hidden in [json!({ "errorKind": "rate_limit", "resetsAt": 5 }), json!({ "errorKind": "rate_limit" })] {
            assert_eq!(super::turn_error_text(&e(hidden)), "The provider is limiting requests.");
        }
        for shown in [
            json!({ "errorKind": "rate_limit", "resetsAt": "DETAIL" }),
            json!({ "errorKind": "rate_limit", "resetsAt": 5, "details": "DETAIL" }),
            json!({ "errorKind": "rate_limit", "details": "DETAIL" }),
            json!({ "resetsAt": 5, "DETAIL": 1 }),
        ] {
            assert!(super::turn_error_text(&e(shown.clone())).contains("DETAIL"), "{shown}");
        }
        assert!(super::turn_error_text(&e(json!({ "resetsAt": 5 }))).contains("resetsAt"));
    }

    /// How the turn that `events` holds ended, as the delivery log and the re-wake see it.
    fn ended_turn(events: &Events) -> crate::turn_failure::TurnEnded {
        let tracker = crate::turn_failure::TurnTracker::default();
        let events = events.lock().unwrap();
        events.iter().find_map(|e| tracker.observe("cs", e).ended).expect("a turn that ended")
    }

    /// A tool call read together with the failure that follows it still counts, or a turn that acted
    /// would be replayed.
    #[test]
    fn a_tool_call_right_before_the_failure_is_counted() {
        let dir = crate::test_support::TestDir::new("pb", "limittool");
        let Some((events, tx, thread)) = spawn_fake_agent_with(&dir, &["--no-methods"], "") else {
            eprintln!("skipped: no python");
            return;
        };
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        send_prompt(&tx, "limit-after-tool");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        let ended = ended_turn(&events);
        assert_eq!(ended.tool_calls, 1);
        assert!(!crate::turn_failure::may_rewake(&ended.failure.unwrap(), ended.tool_calls));
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tool_call_right_before_cancellation_is_counted() {
        let dir = crate::test_support::TestDir::new("pb", "canceltool");
        let (events, tx, thread) =
            spawn_fake_agent_with(&dir, &["--no-methods"], "").expect("python for the fake agent");
        wait_for(&events, "sessionReady", |evs| {
            evs.iter()
                .any(|e| matches!(e, CodeEvent::SessionReady { .. }))
        });
        send_prompt(&tx, "cancel-after-tool");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        let ended = ended_turn(&events);
        assert_eq!(ended.outcome, "cancelled");
        assert_eq!(ended.tool_calls, 1);
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Patchbay's own agent against a model server at `base_url`.
    struct LimitHost {
        base_url: String,
        dir: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl patchbay_agent::Host for LimitHost {
        fn models(&self) -> Vec<patchbay_agent::ModelInfo> {
            vec![patchbay_agent::ModelInfo { id: "m".into(), name: "Mock".into(), effort: None }]
        }
        async fn model_client(&self, _: &str) -> Result<patchbay_agent::ModelClient, String> {
            let mut cfg = patchbay_llm::Config::new(patchbay_llm::WireFormat::ChatCompletions, &self.base_url, "m");
            cfg.max_retries = 0;
            Ok(patchbay_agent::ModelClient {
                client: patchbay_llm::Client::new(cfg),
                system_prefix: Vec::new(),
                context_window: None,
                auto_compact_percent: None,
                auto_compact_cap: None,
                plan_guarded: false,
                chatgpt: None,
                on_unauthorized: None,
            })
        }
        fn data_dir(&self) -> std::path::PathBuf {
            self.dir.clone()
        }
    }

    /// Run one turn of Patchbay's own agent in which the model makes each of `calls` (a tool and its
    /// input) in a step of its own, then answers the next request with `last`.
    fn native_turn(calls: &[(&str, Value)], last: &str) -> (crate::turn_failure::TurnEnded, Vec<String>) {
        use std::io::Write;
        let dir = crate::test_support::TestDir::new("pb", "nativelimit");
        std::fs::create_dir_all(&dir).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
        let mut replies: Vec<String> = calls
            .iter()
            .enumerate()
            .map(|(n, (name, args))| {
                let call = json!({ "index": 0, "id": format!("c{n}"), "type": "function", "function": { "name": name, "arguments": args.to_string() } });
                let body = format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({ "choices": [{ "delta": { "tool_calls": [call] }, "finish_reason": null }] }),
                    json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] }),
                );
                format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            })
            .collect();
        replies.push(last.to_owned());
        let server = std::thread::spawn(move || {
            for reply in replies {
                let (mut sock, _) = listener.accept().unwrap();
                read_model_request(&mut sock);
                sock.write_all(reply.as_bytes()).unwrap();
            }
        });
        let events: Events = Arc::default();
        let ev = events.clone();
        let (tx, thread) = spawn_native(&dir, base_url, "cs", Arc::new(move |e: Envelope| ev.lock().unwrap().push(e.event)));
        wait_for(&events, "sessionReady", |evs| evs.iter().any(|e| matches!(e, CodeEvent::SessionReady { .. })));
        send_prompt(&tx, "go");
        wait_for(&events, "promptDone", |evs| evs.iter().any(prompt_done));
        tx.send(AgentCmd::Shutdown).unwrap();
        thread.join().unwrap();
        server.join().unwrap();
        let shown = events.lock().unwrap().iter().filter_map(|e| if let CodeEvent::Error { message } = e { Some(message.clone()) } else { None }).collect();
        (ended_turn(&events), shown)
    }

    /// Read one HTTP request; its body.
    pub(crate) fn read_model_request(sock: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let (mut seen, mut chunk) = (Vec::new(), [0u8; 8192]);
        loop {
            let n = sock.read(&mut chunk).unwrap();
            seen.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&seen);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                assert!(n > 0, "the request ended in its headers");
                continue;
            };
            let len: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok()).unwrap_or(0);
            if n == 0 || seen.len() >= head.len() + 4 + len {
                return body.to_owned();
            }
        }
    }

    /// Patchbay's own agent as session `id`, on the model server at `base_url`. Every tool call is allowed.
    pub(crate) fn spawn_native(
        dir: &std::path::Path,
        base_url: String,
        id: &str,
        sink: crate::code::acp::Sink,
    ) -> (tokio::sync::mpsc::UnboundedSender<AgentCmd>, std::thread::JoinHandle<()>) {
        crate::test_support::isolate_agent_world();
        let host = Arc::new(LimitHost { base_url, dir: dir.to_path_buf() });
        super::spawn(SpawnSpec {
            pin: None,
            sink,
            code_session_id: id.into(),
            agent: "patchbay".into(),
            launch: crate::code::agents::Launch {
                program: "patchbay".into(),
                args: Vec::new(),
                env: Vec::new(),
                env_remove: Vec::new(),
                ext: Default::default(),
                session_meta: json!({}),
                initial_model: None,
                login_hint: "",
                approvals: Default::default(),
                native: Some(Arc::new(move |r, w| Box::pin(patchbay_agent::serve(host.clone(), r, w)))),
                scrub_git_env: false,
                launched_as_worker: false,
            },
            cwd: dir.to_path_buf(),
            data_dir: dir.to_path_buf(),
            resume: None,
            pending: Arc::default(),
            questions: Arc::default(),
            on_session: Box::new(|_| {}),
            auto_approve: Arc::new(|_, _| Some(("allow".into(), "test".into()))),
            permission_mode: Arc::new(|| None),
            unattended: Arc::new(|| false),
            mcp: Box::new(|_| (Vec::new(), Vec::new())),
            process_group: Arc::default(),
            group_stop_failed: Arc::default(),
            stop_requested: Arc::default(),
        })
    }

    /// The kind and facts the log gets for an agent's error. `kind`: what it names in its data, if any.
    pub(crate) fn failure_of(code: i32, text: &str, mut data: Value, kind: &str) -> (String, FailureFacts) {
        if !kind.is_empty() {
            data = json!({ "errorKind": kind });
        }
        let e = super::acp::Error::new(code, text).data(data);
        (failure_kind(&e).0, FailureFacts::of(&e))
    }

    /// Every failed turn's facts are numbers and our own words, whatever the agent wrote.
    #[test]
    fn the_facts_of_a_failure_hold_none_of_its_text() {
        let of = |text: &str, data: Value| FailureFacts::of(&super::acp::Error::new(-32603, text).data(data));
        let bad = of("The request was refused. (HTTP 400)", json!({ "openCalls": 2 }));
        assert_eq!(bad, FailureFacts { code: Some(-32603), http_status: Some(400), cause: "http_status", text_len: 35, open_calls: Some(2) });
        for (text, cause) in [
            ("no response for 30s", "no_response"),
            ("request failed: /Users/someone/x (POST https://acme.example/v1)", "request_failed"),
            ("Context overflow occurred and compaction failed: x (original error: y (HTTP 413))", "compaction_failed"),
            ("/Users/someone/secret someone@example.test", "other"),
        ] {
            let facts = of(text, json!({ "openCalls": "sk-planted" }));
            assert_eq!((facts.cause, facts.open_calls), (cause, None), "{text}");
        }
        assert_eq!(of("x", json!({ "openCalls": 5_551_234_567u64 })).open_calls, None);
        assert_eq!(of("(HTTP 99999)", Value::Null).http_status, None);
        assert_eq!(of("(HTTP sk-planted)", Value::Null).http_status, None);
        // Only the codes JSON-RPC reserves, and a capped length.
        let code = |n: i32| FailureFacts::of(&super::acp::Error::new(n, "x")).code;
        assert_eq!([-33000, -32999, -32000, -31999, 1_234_567_890].map(code), [None, Some(-32999), Some(-32000), None, None]);
        assert_eq!(of(&"x".repeat(100_000), Value::Null).text_len, 99_999);
        // The number is for the log: what the reader sees stays the message alone.
        let e = super::acp::Error::new(-32603, "Refused. (HTTP 400)").data(json!({ "openCalls": 0 }));
        assert_eq!(super::turn_error_text(&e), "Refused. (HTTP 400)");
    }

    /// The whole way from a provider's 429 to the re-wake decision, through Patchbay's own agent: only a
    /// limit, and only in a turn that made no tool call, whatever became of the call.
    #[test]
    fn a_native_turn_that_hit_a_limit_is_rewakeable_only_if_it_made_no_tool_call() {
        let _flag = patchbay_llm::errbody::testing::debug_flag(false);
        let reply = |code: &str| {
            let body = format!(r#"{{"error":{{"message":"KSECRET-ECHOED","code":"{code}"}}}}"#);
            format!("HTTP/1.1 429 Too Many Requests\r\nretry-after: 600\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
        };
        let limit = reply("rate_limit_exceeded");
        let write = ("Write", json!({ "file_path": "out.txt", "content": "x" }));
        let shell = ("Bash", json!({ "command": "true", "description": "x" }));
        let refused = ("NoSuchTool", json!({}));
        for (calls, count) in [(vec![], 0), (vec![write.clone()], 1), (vec![shell], 1), (vec![refused.clone()], 1), (vec![write, refused], 2)] {
            let (ended, shown) = native_turn(&calls, &limit);
            let failure = ended.failure.expect("the turn failed");
            let now = chrono::Utc::now().timestamp() as u64;
            assert_eq!((failure.kind.as_str(), ended.tool_calls), ("rate_limit", count), "{calls:?}");
            assert!(failure.resets_at.is_some_and(|t| t > now && t <= now + 601), "{failure:?}");
            assert_eq!(crate::turn_failure::may_rewake(&failure, ended.tool_calls), count == 0, "{calls:?}");
            assert_eq!(shown.len(), 1, "{shown:?}");
            assert!(shown[0].ends_with("(HTTP 429)") && !shown[0].contains("resetsAt") && !shown[0].contains("KSECRET"), "{shown:?}");
        }
        // A spent quota is never re-woken, even with a wait and no tool call.
        let (ended, _) = native_turn(&[], &reply("insufficient_quota"));
        let failure = ended.failure.expect("the turn failed");
        assert_eq!((failure.kind.as_str(), failure.resets_at, ended.tool_calls), ("billing", None, 0));
        assert!(!crate::turn_failure::may_rewake(&failure, 0));
    }

    #[test]
    fn failure_kind_reads_codes_never_prose() {
        let e = |data: Value| super::acp::Error::new(-32603, "Internal error: ACCOUNT-DETAIL-SECRET").data(data);
        assert_eq!(failure_kind(&e(json!({ "errorKind": "authentication_failed" }))).0, "authentication_failed");
        assert_eq!(failure_kind(&e(json!({ "codex_error_info": "usage_limit_exceeded", "resets_at": 5 }))), ("usage_limit_exceeded".to_owned(), Some(5)));
        // Prose in a code field is not a code: fall back to the JSON-RPC code.
        assert_eq!(failure_kind(&e(json!({ "errorKind": "You hit your limit, try 9:52 PM" }))).0, "rpc_-32603");
        assert_eq!(failure_kind(&super::acp::Error::new(-32000, "x")), ("rpc_-32000".to_owned(), None));
        assert!(!is_code_token("Has Spaces") && !is_code_token("") && !is_code_token(&"a".repeat(49)) && is_code_token("usage_limit_exceeded"));
    }

    /// The exact payload Codex sent for a usage limit (David, 2026-12-05): camelCase key and value, the reset as clock text
    /// in `data.message`, and a bare "Internal error" as the JSON-RPC message.
    #[test]
    fn failure_kind_classes_the_camel_case_codex_usage_limit() {
        let e = |data: Value| super::acp::Error::new(-32603, "Internal error").data(data);
        let payload = json!({
            "codexErrorInfo": "usageLimitExceeded",
            "message": "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 1:44 PM."
        });
        let now = chrono::Utc::now().timestamp() as u64;
        let (kind, at) = failure_kind(&e(payload.clone()));
        assert_eq!(kind, "usage_limit_exceeded");
        // What the sender is told: the usage-limit kind and the reset, not "rpc_-32603" and "no reset time".
        let notice = crate::turn_failure::notice_json(
            &crate::turn_failure::NoticeGroups { not_started: vec!["m".into()], ..Default::default() },
            "t",
            "Seat",
            &crate::turn_failure::Failure { kind: kind.clone(), resets_at: at },
            None,
        );
        assert_eq!((notice["errorKind"].as_str(), notice["resetsAt"].as_u64()), (Some("usage_limit_exceeded"), at));
        assert!(!notice["message"].as_str().unwrap().contains("No reset time was given"), "{notice}");
        assert!(crate::turn_failure::may_rewake(&crate::turn_failure::Failure { kind: kind.clone(), resets_at: at }, 0), "the existing re-wake applies to a usage limit");
        let at = at.expect("the clock text is the reset time");
        assert!(at > now && at <= now + 86_400, "next occurrence of 1:44 PM, within a day: {at} vs {now}");
        // The reset's minute is the one named (local zone: whole minutes either way).
        assert_eq!(at % 60, 0);
        // A structured reset field Codex sends wins over the text.
        let mut with_field = payload.clone();
        with_field["resetsAt"] = json!(1_794_449_520u64);
        assert_eq!(failure_kind(&e(with_field)), ("usage_limit_exceeded".to_owned(), Some(1_794_449_520)));
        // The same limit without a time: still a usage limit, no reset.
        let (kind, at) = failure_kind(&e(json!({ "codexErrorInfo": "usageLimitExceeded", "message": "You've hit your usage limit." })));
        assert_eq!((kind.as_str(), at), ("usage_limit_exceeded", None));
        // A variant with details, and the other spellings.
        assert_eq!(failure_kind(&e(json!({ "codexErrorInfo": { "usageLimitExceeded": {} } }))).0, "usage_limit_exceeded");
        assert_eq!(failure_kind(&e(json!({ "codexErrorInfo": "UsageLimitExceeded" }))).0, "usage_limit_exceeded");
        // Not a code: prose, all capitals; and a plain rpc error is unchanged.
        assert_eq!(failure_kind(&e(json!({ "codexErrorInfo": "You hit your limit" }))).0, "rpc_-32603");
        assert_eq!(failure_kind(&e(json!({ "codexErrorInfo": "ABC" }))).0, "rpc_-32603");
        assert_eq!(failure_kind(&super::acp::Error::new(-32603, "Internal error")), ("rpc_-32603".to_owned(), None));
        // A camelCase rate limit is a limit too (the re-wake keys on the snake_case name).
        let (kind, _) = failure_kind(&e(json!({ "codexErrorInfo": "rateLimitExceeded" })));
        assert_eq!(kind, "rate_limit_exceeded");
        assert!(crate::turn_failure::is_limit_kind(&kind));
        // Other camelCase codes keep their own name.
        assert_eq!(failure_kind(&e(json!({ "codexErrorInfo": "httpConnectionFailed" }))).0, "http_connection_failed");
    }

    /// The real Codex limit carries only clock text; it becomes a future reset, and only for a limit.
    #[test]
    fn failure_kind_reads_the_codex_clock_text_for_limits_only() {
        let e = |msg: &str, data: Value| super::acp::Error::new(-32603, msg).data(data);
        let (kind, at) = failure_kind(&e("You've hit your usage limit. Try again at 2:37 PM.", json!({ "codex_error_info": "usage_limit_exceeded" })));
        assert_eq!(kind, "usage_limit_exceeded");
        assert!(at.is_some_and(|t| t > chrono::Utc::now().timestamp() as u64 && t <= chrono::Utc::now().timestamp() as u64 + 86_400));
        assert_eq!(failure_kind(&e("try again at 2:37 PM", json!({ "errorKind": "authentication_failed" }))).1, None);
        assert_eq!(failure_kind(&e("try again later", json!({ "codex_error_info": "usage_limit_exceeded" }))).1, None);
    }

}
