//! Task, SendMessage and TaskStop: start subagents, talk to them, stop them.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use patchbay_llm::{Message, Part, Role, SystemBlock, ToolSpec};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::session::{Mode, Session};
use crate::subagent::{self, Kind, Note, Status, SubAgent};
use crate::prompt;
use crate::store::Entry;

const READ_ONLY: [&str; 5] = ["Read", "Glob", "Grep", "WebFetch", "WebSearch"];
/// What a subagent never gets: it cannot ask the user, plan, track tasks for the main agent or
/// start subagents of its own.
const WITHHELD: [&str; 8] = ["Task", "SendMessage", "TaskStop", "TaskStatus", "TodoWrite", "ExitPlanMode", "AskUserQuestion", "KillShell"];

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn kind_of(input: &Value) -> Kind {
    match str_arg(input, "subagent_type") {
        Some("explore") => Kind::Explore,
        Some("fork") => Kind::Fork,
        _ => Kind::General,
    }
}

/// How an agent run ended, for the main agent: the report, plus where its worktree is.
async fn conclude(parent: &Arc<Session>, agent: &Arc<SubAgent>, result: Result<String, String>) -> (Status, String) {
    let worktree = agent.worktree.lock().unwrap().take();
    let note = match worktree {
        // A task of its own: a stopped tool call drops this future at its first wait. So the task
        // also sets the status, once the folder is closed: only then may a new run start.
        Some(w) => {
            agent.closing.store(true, Ordering::SeqCst);
            let shells = agent.child.shells.clone();
            let (weak, status) = (Arc::downgrade(agent), ended(&result));
            let closed = tokio::spawn(async move {
                let note = close_worktree(&shells, Some(w)).await;
                if let Some(agent) = weak.upgrade() {
                    *agent.status.lock().unwrap() = status;
                }
                note
            });
            closed.await.ok().flatten()
        }
        None => None,
    };
    report(parent, agent, result, note)
}

/// End the command a stopped or crashed run left behind, then finish with the agent's worktree, if
/// it has one; returns what to tell the main agent about it.
async fn close_worktree(shells: &shell::Registry, worktree: Option<subagent::Worktree>) -> Option<String> {
    let stopped = shells.stop_foreground().await;
    if let Err(error) = &stopped {
        tracing::warn!("a command of a subagent did not stop: {error:#}");
    }
    let w = worktree?;
    if stopped.is_err() {
        tracing::warn!(path = %w.path.display(), "kept a subagent's worktree: its command may still be writing there");
        return Some(format!(
            "Its git worktree was kept, because a command it started may still be running there: {} (branch {}).",
            w.path.display(),
            w.branch
        ));
    }
    tokio::task::spawn_blocking(move || subagent::finish_worktree(&w)).await.ok().flatten()
}

/// The status a run's result leaves its agent in.
fn ended(result: &Result<String, String>) -> Status {
    match result {
        Ok(_) => Status::Done,
        Err(e) if e == "stopped" => Status::Stopped,
        Err(e) => Status::Failed(e.clone()),
    }
}

fn report(parent: &Session, agent: &SubAgent, result: Result<String, String>, worktree_note: Option<String>) -> (Status, String) {
    let status = ended(&result);
    let mut text = match result {
        Err(_) if status == Status::Stopped => "The subagent was stopped before it finished.".to_owned(),
        Ok(t) | Err(t) => t,
    };
    if let Some(note) = worktree_note {
        text.push_str(&format!("\n\n{note}"));
    }
    // The report is the subagent's own account; its transcript says what it actually did.
    if let Some(path) = agent.child.store.file_path() {
        text.push_str(&format!("\n\n{}", parent.prompts().msg("subagent_transcript", &[("path", &path.display().to_string())])));
    }
    *agent.status.lock().unwrap() = status.clone();
    (status, text)
}

/// What a panic said, for the failure the main agent reads.
fn panic_text(e: tokio::task::JoinError) -> String {
    let p = e.into_panic();
    p.downcast_ref::<&str>().map(|s| (*s).to_owned()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "no message".into())
}

/// Run `agent` in the background; its report becomes a notification. `call` is the token of the
/// tool call that starts it. Only the run itself holds the session: once a stop aborts it, the
/// tasks around it must not keep the session (and its MCP servers) alive.
fn spawn_background(parent: Arc<Session>, agent: Arc<SubAgent>, call: &CancellationToken) {
    agent.background.store(true, Ordering::SeqCst);
    tracing::info!(agent = %agent.id, description = %agent.description, "subagent started in the background");
    parent.publish_agents();
    // Keeps the client's view of the agent moving (idle time, current action) while it runs.
    let ticker = {
        let parent = Arc::downgrade(&parent);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                let Some(parent) = parent.upgrade() else { return };
                parent.publish_agents();
            }
        })
    };
    let token = agent.cancel.lock().unwrap().clone();
    // The run is a task of its own, so a panic in it comes back below as an error. Left alone,
    // it would end the task silently: the agent would stay "running" for good and the main
    // agent would wait on a report that never comes.
    let run = tokio::spawn({
        let (parent, agent, token) = (parent.clone(), agent.clone(), token.clone());
        async move { subagent::run(&parent, &agent, &token).await }
    });
    *agent.run.lock().unwrap() = Some(run.abort_handle());
    // A stop that came before the line above had no run to abort. It cancelled the agent's token,
    // or only the turn's (and with it `call`) if the agent was not marked as background yet.
    if token.is_cancelled() || call.is_cancelled() {
        run.abort();
    }
    let worktree = agent.worktree.lock().unwrap().clone();
    // Held apart from the agent, which may be gone when its command has to be stopped.
    let shells = agent.child.shells.clone();
    let (parent, agent) = (Arc::downgrade(&parent), Arc::downgrade(&agent));
    tokio::spawn(async move {
        let result = match run.await {
            Ok(r) => r,
            Err(e) if e.is_panic() => Err(format!("the subagent crashed: {}", panic_text(e))),
            Err(e) if e.is_cancelled() => Err("stopped".into()),
            Err(e) => Err(format!("the subagent's task ended without a report: {e}")),
        };
        ticker.abort();
        if let Some(agent) = agent.upgrade() {
            *agent.run.lock().unwrap() = None;
            *agent.worktree.lock().unwrap() = None;
        }
        let note = close_worktree(&shells, worktree).await;
        // The session may be gone by now: then nobody is left to read the report.
        let (Some(parent), Some(agent)) = (parent.upgrade(), agent.upgrade()) else { return };
        let (status, text) = report(&parent, &agent, result, note);
        tracing::info!(agent = %agent.id, status = status.label(), "subagent finished");
        parent.publish_agents();
        parent.agents.push_note(Note {
            agent_id: agent.name.clone().unwrap_or_else(|| agent.id.clone()),
            description: agent.description.clone(),
            status: match status {
                Status::Done => "completed",
                Status::Stopped => "stopped",
                _ => "failed",
            },
            text,
        });
    });
}

/// Starts subagents. `custom` holds the user's own subagent types (`.claude/agents`), by name
/// and description.
#[derive(Default)]
pub struct Task {
    pub custom: Vec<(String, String)>,
}

#[async_trait]
impl Tool for Task {
    fn spec(&self) -> ToolSpec {
        let mut types = vec!["explore".to_owned(), "general-purpose".to_owned(), "fork".to_owned()];
        types.extend(self.custom.iter().map(|(n, _)| n.clone()));
        let mut type_doc = "Defaults to general-purpose".to_owned();
        if !self.custom.is_empty() {
            type_doc.push_str(". The user's own subagents, each with its own instructions and tools:");
            for (n, d) in &self.custom {
                type_doc.push_str(&format!("\n- {n}: {d}"));
            }
        }
        ToolSpec {
            name: "Task".into(),
            description: "Start a subagent for a self-contained job. Types: `explore` (read-only: Read, Glob, \
Grep, WebFetch, WebSearch) to find things across many files or answer a question about the code; \
`general-purpose` for a multi-step job that needs the shell or edits; `fork` to branch off from this \
conversation with everything said so far as context, for one directive. Others start with no memory of the \
conversation, so give them the whole task: the goal, where to look, what to report. Start several \
`explore` subagents in one message to search in parallel. Set `run_in_background` to carry on while it \
works: its report arrives later as a task notification, so do not wait or poll. Give it a `name` to send it \
follow-ups with SendMessage. `isolation: \"worktree\"` runs it in its own git worktree so its edits do not touch \
this checkout. A subagent cannot ask the user questions or start subagents. Do not use it for a lookup you can \
do with one Grep or Read."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "A short label for the job (3-5 words)"},
                    "prompt": {"type": "string", "description": "The full task for the subagent"},
                    "subagent_type": {"type": "string", "enum": types, "description": type_doc},
                    "name": {"type": "string", "description": "Makes the subagent addressable by SendMessage (letters, digits, - and _)"},
                    "run_in_background": {"type": "boolean", "description": "Return at once; the report comes as a notification"},
                    "isolation": {"type": "string", "enum": ["worktree"], "description": "Run in a separate git worktree"}
                },
                "required": ["description", "prompt"]
            }),
        }
    }

    fn kind(&self) -> &'static str {
        "think"
    }

    fn allowed_in_plan(&self) -> bool {
        true
    }

    /// Searches and background jobs run side by side; ones that may edit files take turns.
    fn concurrent(&self, input: &Value) -> bool {
        kind_of(input) == Kind::Explore || bool_arg(input, "run_in_background")
    }

    fn title(&self, input: &Value) -> String {
        format!("Subagent: {}", str_arg(input, "description").unwrap_or("task"))
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(task) = str_arg(&input, "prompt").filter(|p| !p.trim().is_empty()) else {
            return ToolOutput::error("prompt is required");
        };
        let parent = &ctx.session;
        let description = str_arg(&input, "description").unwrap_or("subagent task").to_owned();
        let mode = parent.state.lock().await.mode;
        // In plan mode nothing may change, so only searching subagents start.
        let kind = if mode == Mode::Plan { Kind::Explore } else { kind_of(&input) };
        let setup = parent.claude();
        // One of the user's own subagent types: a general subagent with its instructions and tools.
        let custom = (kind == Kind::General)
            .then(|| str_arg(&input, "subagent_type"))
            .flatten()
            .and_then(|t| setup.agents.iter().find(|a| a.name == t).cloned());
        let name = match str_arg(&input, "name").filter(|n| !n.is_empty()) {
            Some(n) if !valid_name(n) => return ToolOutput::error("name may use letters, digits, - and _ (up to 40)"),
            Some(n) if parent.agents.name_taken(n) => return ToolOutput::error(format!("a subagent named {n} already exists; pick another name or SendMessage it")),
            Some(n) => Some(n.to_owned()),
            None => None,
        };
        let id = parent.agents.next_id();

        let (worktree, cwd) = if str_arg(&input, "isolation") == Some("worktree") && kind != Kind::Explore {
            let (data, cwd) = (parent.host.data_dir(), parent.shells.cwd(&parent.cwd));
            let id2 = id.clone();
            match tokio::task::spawn_blocking(move || subagent::create_worktree(&cwd, &data, &id2)).await {
                Ok(Ok((w, dir))) => (Some(w), dir),
                Ok(Err(e)) => return ToolOutput::error(e),
                Err(e) => return ToolOutput::error(e.to_string()),
            }
        } else {
            (None, parent.cwd.clone())
        };

        let settings = parent.host.settings();
        let p = parent.prompts();
        let registry = if kind == Kind::Fork {
            // Exactly the main agent's tools, in its order: the tool list heads the cached prefix,
            // so dropping any of them would make the fork pay to cache the whole conversation again.
            let mut r = crate::turn::registry_for(parent).await;
            r.refuse(&WITHHELD);
            r
        } else {
            let model_id = parent.state.lock().await.model_id.clone();
            let search = parent.host.web_search_key().is_some() || parent.host.native_web_search(&model_id);
            let mut registry = Registry::builtin(settings.web_fetch, search);
            if kind != Kind::Explore {
                for t in parent.mcp.lock().await.tools() {
                    registry.push(t);
                }
            }
            if !setup.skills.is_empty() {
                registry.push(Arc::new(super::skill::Skill));
            }
            let allowed = custom.as_ref().and_then(|c| c.tools.clone());
            registry.retain(|n| {
                if kind == Kind::Explore {
                    READ_ONLY.contains(&n) || n == "Skill"
                } else {
                    !WITHHELD.contains(&n) && allowed.as_ref().is_none_or(|a| a.iter().any(|x| x == n))
                }
            });
            registry
        };
        let steps = settings.limits.subagent_max_steps.max(1).to_string();
        let extras = prompt::Extras { claude: settings.claude.clone(), skills: &setup.skills, date: crate::turn::stable_date(&settings, parent), live: LiveDatabases::new(&parent.host.data_dir()) };
        // Built the way the main agent's is, so a fork matches its cache.
        let prompt_mode = crate::turn::prompt_mode(&settings, mode);

        let model_id = parent.state.lock().await.model_id.clone();
        let model_name = parent.host.models().into_iter().find(|m| m.id == model_id).map(|m| m.name).unwrap_or(model_id);
        let (system, mut history) = match kind {
            // The main agent's own prompt and everything said before this step.
            Kind::Fork => {
                let mut h = parent.state.lock().await.messages.clone();
                // The last message is the one holding this very call, which has no result yet.
                h.pop();
                (prompt::system_blocks(&cwd, &model_name, &settings.instructions, prompt_mode, p, &extras), h)
            }
            _ => {
                let mut persona = custom.as_ref().map_or_else(|| p.subagent().trim().to_owned(), |c| c.prompt.clone());
                persona.push_str("\n\n");
                persona.push_str(&p.msg("step_budget", &[("steps", &steps)]));
                if let Some(terse) = p.terse() {
                    persona.push_str("\n\n");
                    persona.push_str(terse.trim());
                }
                let mut s = vec![SystemBlock::cached(persona)];
                s.extend(prompt::system_blocks(&cwd, &model_name, "", prompt_mode, p, &extras).pop());
                (s, Vec::new())
            }
        };
        let first = if kind == Kind::Fork {
            Message::with_parts(Role::User, vec![
                    Part::Text(prompt::reminder(&p.msg("fork_note", &[]))),
                    Part::Text(prompt::reminder(&p.msg("step_budget", &[("steps", &steps)]))),
                    Part::Text(task.to_owned()),
                ])
        } else {
            Message::user(task)
        };
        let first_rec = first.clone();
        history.push(first);
        let child_mode = if kind == Kind::Explore { Mode::Plan } else { Mode::Default };
        let child = parent.child(cwd, format!("{id}:"), history, child_mode).await;
        // A custom subagent's model, when the host has one by that id or name (`sonnet` matches
        // "Claude Sonnet 4.5"); otherwise it runs on the main agent's.
        if let Some(want) = custom.as_ref().and_then(|c| c.model.as_deref()).map(str::to_lowercase) {
            let models = parent.host.models();
            if let Some(m) = models.iter().find(|m| m.id.to_lowercase() == want).or_else(|| models.iter().find(|m| m.name.to_lowercase().contains(&want))) {
                child.state.lock().await.model_id = m.id.clone();
            }
        }
        // Its transcript on disk, so what it did survives a stall or a crash and can be read.
        let child_model = child.state.lock().await.model_id.clone();
        child.save_meta(&child_model, child_mode);
        child.store.append(&Entry::Msg { m: first_rec });
        let agent = Arc::new(SubAgent {
            id: id.clone(),
            name: name.clone(),
            kind,
            description,
            child,
            system,
            registry,
            cache_key: (kind == Kind::Fork).then(|| parent.id.clone()),
            status: std::sync::Mutex::new(Status::Running),
            inbox: Default::default(),
            cancel: std::sync::Mutex::new(CancellationToken::new()),
            worktree: std::sync::Mutex::new(worktree),
            background: Default::default(),
            closing: Default::default(),
            run: Default::default(),
        });
        parent.agents.add(agent.clone());
        let handle = name.as_deref().map(|n| format!("{id} \"{n}\"")).unwrap_or_else(|| id.clone());

        if bool_arg(&input, "run_in_background") {
            spawn_background(parent.clone(), agent, &ctx.cancel);
            return ToolOutput::text(p.msg("bg_started", &[("handle", &handle), ("kind", kind.label())]));
        }
        let result = subagent::run(parent, &agent, &ctx.cancel).await;
        if ctx.cancel.is_cancelled() {
            let _ = conclude(parent, &agent, Err("stopped".into())).await;
            return ToolOutput::error("Cancelled.");
        }
        let failed = result.is_err();
        let (_, text) = conclude(parent, &agent, result).await;
        let out = format!("{text}\n\n{}", p.msg("continue_hint", &[("handle", &handle)]));
        if failed { ToolOutput::error(out) } else { ToolOutput::text(out) }
    }
}

pub struct SendMessage;

#[async_trait]
impl Tool for SendMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "SendMessage".into(),
            description: "Send a message to a subagent you started, by its id or name. A subagent still running in \
the background reads the message before its next step. One that has finished is continued with its \
whole history and the message as its next instruction, and its new report comes back. Set \
`run_in_background` to continue a finished one without waiting."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "The subagent's id or name"},
                    "message": {"type": "string", "description": "What to tell it"},
                    "run_in_background": {"type": "boolean", "description": "Continue a finished subagent in the background"}
                },
                "required": ["to", "message"]
            }),
        }
    }

    fn kind(&self) -> &'static str {
        "think"
    }

    fn allowed_in_plan(&self) -> bool {
        true
    }

    fn title(&self, input: &Value) -> String {
        format!("Message {}", str_arg(input, "to").unwrap_or("a subagent"))
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let (Some(to), Some(message)) = (str_arg(&input, "to"), str_arg(&input, "message").filter(|m| !m.trim().is_empty())) else {
            return ToolOutput::error("to and message are required");
        };
        let parent = &ctx.session;
        let Some(agent) = parent.agents.find(to) else {
            return ToolOutput::error(format!("No subagent {to}. Start one with Task."));
        };
        if *agent.status.lock().unwrap() == Status::Running {
            // Its run is over, so nothing would read the message.
            if agent.closing.load(Ordering::SeqCst) {
                return ToolOutput::error(format!("{to} has ended and its worktree is still being closed; send the message again in a moment."));
            }
            agent.inbox.lock().unwrap().push(message.to_owned());
            return ToolOutput::text(format!("Message queued for {to}; it reads it before its next step."));
        }
        // Continue a finished subagent from where it stopped, which may be in the middle of a call.
        agent.child.answer_open_calls().await;
        agent.child.record(Message::user(message)).await;
        agent.child.live.set("continuing");
        agent.closing.store(false, Ordering::SeqCst);
        *agent.status.lock().unwrap() = Status::Running;
        *agent.cancel.lock().unwrap() = CancellationToken::new();
        if bool_arg(&input, "run_in_background") {
            let label = agent.kind.label();
            spawn_background(parent.clone(), agent, &ctx.cancel);
            return ToolOutput::text(parent.prompts().msg("bg_continuing", &[("to", to), ("kind", label)]));
        }
        let result = subagent::run(parent, &agent, &ctx.cancel).await;
        if ctx.cancel.is_cancelled() {
            let _ = conclude(parent, &agent, Err("stopped".into())).await;
            return ToolOutput::error("Cancelled.");
        }
        let failed = result.is_err();
        let (_, text) = conclude(parent, &agent, result).await;
        if failed { ToolOutput::error(text) } else { ToolOutput::text(text) }
    }
}

pub struct TaskStop;

#[async_trait]
impl Tool for TaskStop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "TaskStop".into(),
            description: "Stop a subagent that is still running in the background, by its id or name.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"task_id": {"type": "string", "description": "The subagent's id or name"}},
                "required": ["task_id"]
            }),
        }
    }

    fn kind(&self) -> &'static str {
        "execute"
    }

    fn allowed_in_plan(&self) -> bool {
        true
    }

    fn title(&self, input: &Value) -> String {
        format!("Stop {}", str_arg(input, "task_id").unwrap_or("a subagent"))
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(id) = str_arg(&input, "task_id") else { return ToolOutput::error("task_id is required") };
        match ctx.session.agents.find(id) {
            Some(a) if *a.status.lock().unwrap() == Status::Running => {
                a.cancel.lock().unwrap().cancel();
                ToolOutput::text(format!("Stopping {id}."))
            }
            Some(_) => ToolOutput::text(format!("{id} is not running.")),
            None => ToolOutput::error(format!("No subagent {id}.")),
        }
    }
}

pub struct TaskStatus;

#[async_trait]
impl Tool for TaskStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "TaskStatus".into(),
            description: "Show how the subagents you started are doing: each one's state (running, completed, failed \
or stopped), how long it has run and been idle, how many model requests it made, and what it is doing now (a model \
call, a tool, or waiting for the user to approve a tool). Use it on a background subagent that has been quiet for a \
while, before you decide to stop it with TaskStop."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"task_id": {"type": "string", "description": "One subagent's id or name; leave out for all"}}
            }),
        }
    }

    fn kind(&self) -> &'static str {
        "think"
    }

    fn allowed_in_plan(&self) -> bool {
        true
    }

    fn title(&self, input: &Value) -> String {
        format!("Check {}", str_arg(input, "task_id").unwrap_or("subagents"))
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let only = str_arg(&input, "task_id");
        match ctx.session.agents.report(only) {
            Some(text) => ToolOutput::text(text),
            None => match only {
                Some(id) => ToolOutput::error(format!("No subagent {id}.")),
                None => ToolOutput::text("No subagents started."),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// A host whose model never answers and ignores cancellation: only an abort ends a run on it.
    struct StuckHost(PathBuf);

    #[async_trait]
    impl crate::host::Host for StuckHost {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            Vec::new()
        }

        async fn model_client(&self, _: &str) -> Result<crate::host::ModelClient, String> {
            std::future::pending().await
        }

        fn data_dir(&self) -> PathBuf {
            self.0.clone()
        }
    }

    /// A session and a subagent of it that has not started yet.
    async fn stuck_subagent(data: &Path, worktree: Option<subagent::Worktree>) -> (Arc<Session>, Arc<SubAgent>) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let id = "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69".to_owned();
        let parent = Session::new(id, data.to_path_buf(), Arc::new(StuckHost(data.to_path_buf())), peer, "mock-model".into(), Mode::Default);
        let child = parent.child(data.to_path_buf(), "agent_1:".into(), vec![Message::user("go")], Mode::Default).await;
        let agent = Arc::new(SubAgent {
            id: "agent_1".into(),
            name: None,
            kind: Kind::General,
            description: "test".into(),
            child,
            system: Vec::new(),
            registry: Registry::builtin(false, false),
            cache_key: None,
            status: std::sync::Mutex::new(Status::Running),
            inbox: Default::default(),
            cancel: Default::default(),
            worktree: std::sync::Mutex::new(worktree),
            background: Default::default(),
            closing: Default::default(),
            run: Default::default(),
        });
        parent.agents.add(agent.clone());
        (parent, agent)
    }

    /// Wherever a stop lands while a background run starts, the run ends, even one that ignores
    /// its cancel token.
    #[tokio::test]
    async fn a_stop_while_a_background_run_starts_ends_the_run() {
        for case in ["before it is marked as background", "before the run is registered", "right after the start"] {
            let data = TestDir::new("stop-start");
            let (parent, agent) = stuck_subagent(&data, None).await;
            let call = CancellationToken::new();
            let stop = || {
                call.cancel();
                parent.agents.stop_background();
            };
            match case {
                "before it is marked as background" => stop(),
                "before the run is registered" => {
                    agent.background.store(true, Ordering::SeqCst);
                    // Only the agent's own token tells the run about this stop.
                    parent.agents.stop_background();
                }
                _ => {}
            }
            spawn_background(parent.clone(), agent.clone(), &call);
            if case == "right after the start" {
                stop();
            }
            tokio::time::timeout(Duration::from_secs(5), parent.agents.wait()).await.unwrap_or_else(|_| panic!("a stop {case} left the run going"));
            assert_eq!(parent.agents.drain_notes()[0].status, "stopped", "{case}");
        }
    }

    /// Cleaning up the worktree of a stopped run can take a while. It must not keep the session
    /// (and its MCP servers) alive, and it still happens when the session is gone.
    #[test]
    fn a_stopped_background_run_releases_its_session_before_the_worktree_is_cleaned_up() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
        let base = TestDir::new("stop-worktree");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]] {
            assert!(crate::proc::git_command().arg("-C").arg(&repo).args(args).status().unwrap().success());
        }
        let (worktree, dir) = subagent::create_worktree(&repo, &base.join("data"), "agent_1").unwrap();
        rt.block_on(async {
            // Holds the only blocking thread, so the clean-up cannot begin until `go` is dropped.
            let (go, wait) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || {
                let _ = wait.recv();
            });
            let (parent, agent) = stuck_subagent(&base, Some(worktree)).await;
            spawn_background(parent.clone(), agent.clone(), &CancellationToken::new());
            while agent.run.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
            let status_path = parent.agents_status_path();
            let on_disk = || serde_json::from_str::<Value>(&std::fs::read_to_string(&status_path).unwrap()).unwrap()["agents"][0].clone();
            assert_eq!(on_disk()["status"], "running");
            assert!(on_disk()["worktree"].is_object());
            crate::agent::end_session(&parent).await.unwrap();
            // The status update that comes every 15 seconds may still find the session.
            parent.publish_agents();
            assert_eq!(on_disk()["status"], "stopped");
            assert!(on_disk()["worktree"].is_null(), "{}", on_disk());
            // From here on the file belongs to whoever loads the session next.
            std::fs::write(&status_path, "next").unwrap();
            parent.publish_agents();
            let weak = Arc::downgrade(&parent);
            drop((parent, agent));
            tokio::time::timeout(Duration::from_secs(5), async {
                while weak.strong_count() > 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the stopped run must release its session");
            assert!(dir.exists(), "the clean-up has not run yet");
            drop(go);
            tokio::time::timeout(Duration::from_secs(20), async {
                while dir.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the untouched worktree must still be removed");
            assert_eq!(std::fs::read_to_string(&status_path).unwrap(), "next", "an ended session must leave the file alone");
        });
    }

    /// A fresh repository under `base` and a subagent's worktree of it.
    fn repo_worktree(base: &Path) -> (subagent::Worktree, PathBuf) {
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]] {
            assert!(crate::proc::git_command().arg("-C").arg(&repo).args(args).status().unwrap().success());
        }
        subagent::create_worktree(&repo, &base.join("data"), "agent_1").unwrap()
    }

    async fn gone(dir: &Path) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while dir.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the untouched worktree must be removed");
    }

    /// Stopping one Task call drops it while its worktree is being closed. The subagent must still
    /// end up stopped, and take messages again, but not before the folder is closed.
    #[test]
    fn a_call_stopped_while_its_worktree_closes_leaves_the_subagent_stopped() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
        let base = TestDir::new("stop-call");
        let (worktree, dir) = repo_worktree(&base);
        rt.block_on(async {
            // Holds the only blocking thread, so the close cannot finish until `go` is dropped.
            let (go, wait) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || {
                let _ = wait.recv();
            });
            let (parent, agent) = stuck_subagent(&base, Some(worktree)).await;
            let call = CancellationToken::new();
            call.cancel();
            // As `turn.rs` does it: the tool is polled once more, then dropped.
            tokio::select! {
                biased;
                _ = conclude(&parent, &agent, Err("stopped".into())) => panic!("the close is held open"),
                _ = call.cancelled() => {}
            }
            let ctx = ToolCtx { session: parent.clone(), call_id: "c1".into(), cancel: CancellationToken::new() };
            let message = json!({"to": "agent_1", "message": "carry on", "run_in_background": true});
            let early = SendMessage.run(message.clone(), &ctx).await;
            let started_early = agent.run.lock().unwrap().is_some();
            let queued_early = !agent.inbox.lock().unwrap().is_empty();
            assert!(dir.exists(), "the close is still held open");
            drop(go);
            tokio::time::timeout(Duration::from_secs(20), async {
                while *agent.status.lock().unwrap() == Status::Running {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the stopped subagent still counts as running");
            assert_eq!(*agent.status.lock().unwrap(), Status::Stopped);
            assert!(!dir.exists(), "the folder is closed before the subagent takes a new run");
            assert!(!started_early, "a run started in a folder that was being closed");
            assert!(early.is_error && !queued_early, "a message nobody will read was queued: {}", early.text_of());

            let later = SendMessage.run(message, &ctx).await;
            assert!(!later.is_error, "{}", later.text_of());
            assert!(agent.run.lock().unwrap().is_some() && agent.inbox.lock().unwrap().is_empty(), "the message starts a new run");
            parent.agents.stop_background();
        });
    }

    /// The command of a stopped run is ended before its worktree is closed, also when the session
    /// and the subagent are gone by then.
    #[tokio::test]
    async fn a_command_is_stopped_before_the_worktree_closes_when_the_subagent_is_gone() {
        let base = TestDir::new("stop-gone");
        let (worktree, dir) = repo_worktree(&base);
        let (parent, agent) = stuck_subagent(&base, Some(worktree)).await;
        let (kill, end) = agent.child.shells.add_held_foreground();
        spawn_background(parent.clone(), agent.clone(), &CancellationToken::new());
        parent.agents.stop_background();
        let weak = Arc::downgrade(&agent);
        drop((parent, agent));
        tokio::time::timeout(Duration::from_secs(3), kill.cancelled()).await.expect("the command was never told to stop");
        assert!(weak.upgrade().is_none(), "the test needs the subagent gone");
        assert!(dir.exists(), "the worktree was closed under a running command");
        end.send(Some(-1)).unwrap();
        gone(&dir).await;
    }

    /// A command that may still be writing keeps its folder.
    #[tokio::test]
    async fn a_worktree_is_kept_when_its_command_may_still_run() {
        let base = TestDir::new("stop-unconfirmed-worktree");
        let (worktree, dir) = repo_worktree(&base);
        let path = worktree.path.display().to_string();
        let (parent, agent) = stuck_subagent(&base, Some(worktree)).await;
        agent.child.shells.add_unconfirmed_foreground();
        let (status, text) = conclude(&parent, &agent, Err("stopped".into())).await;
        assert_eq!(status, Status::Stopped);
        assert!(dir.exists(), "the worktree was removed under a command that may still run");
        assert!(text.starts_with("The subagent was stopped before it finished.") && text.contains(&path), "{text}");
    }
}
