//! Code tab: coding agents speaking ACP: Patchbay's own (in-process) and external ones
//! (Grok Build, Claude Code, OpenCode, Cursor CLI, Kilo Code, …) over stdio.

pub mod acp;
pub mod agent_providers;
pub mod agent_state;
pub mod agents;
pub mod grok_config;
pub mod import_claude;
pub mod mcp;
pub mod native;
pub mod opencode_state;
pub mod antigravity_plan;
pub mod cancel_note;
pub mod cursor_plan;
pub mod grok_plan;
pub mod permissions;
pub mod plan_limits;
pub mod questions;
pub(crate) mod session_limit;
pub mod stall;
pub mod titles;
mod trust;
#[cfg(all(test, unix))]
pub(crate) fn resolved_folder(path: &std::path::Path) -> Option<String> {
    trust::resolve(path)
}
pub mod usage_reading;
pub mod wire;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tokio::sync::{mpsc, oneshot};

use self::acp::{
    AgentCmd, PendingPermissions, PendingQuestions, Sink, SpawnSpec,
};
use crate::db::Db;

struct Agent {
    tx: mpsc::UnboundedSender<AgentCmd>,
    stop_requested: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    stopping: bool,
    /// U1: this process was spawned while filling a worker seat. Lives with the agent handle;
    /// retained until stop is confirmed, including after an unverified stop failure. Independent of teams.db.
    launched_as_worker: bool,
    /// Launched with allow rules of its own, which hold until the process ends (`register`).
    launch_allows: bool,
    process_group: Arc<AtomicU32>,
    group_stop_failed: Arc<AtomicBool>,
}

fn request_agent_shutdown(agent: &Agent) {
    // A command whose ready-loop handoff already passed its stop check is in flight; process-group
    // termination ends it like a user turn that was already running when Stop was pressed.
    agent.stop_requested.store(true, Ordering::SeqCst);
    let _ = agent.tx.send(AgentCmd::Shutdown);
}

#[derive(Clone)]
struct LaunchGeneration {
    session_id: String,
    generation: u64,
    generations: Arc<Mutex<HashMap<String, GenerationState>>>,
}

struct GenerationState {
    generation: u64,
    owner_session_id: Option<String>,
}

impl LaunchGeneration {
    fn is_current(&self) -> bool {
        self.generations.lock().unwrap().get(&self.session_id).is_some_and(|s| s.generation == self.generation)
    }

    /// Whether an event of this agent still counts. A stopped or replaced agent goes quiet, except for
    /// the messages that ended with it: their senders have to hear that.
    fn lets_through(&self, event: &acp::CodeEvent) -> bool {
        matches!(event, acp::CodeEvent::QueueDropped { .. }) || self.is_current()
    }
}

/// A session's last turn outcome as the event loop saw it (pb-20261110-04). Affirmative
/// evidence only: `Clean` on a prompt that finished without an error, `Error` when the agent
/// reported one. Nothing recorded proves nothing, so the state maps to `unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnd {
    Clean,
    Error(String),
}

/// Who is answering a permission request. A confirmation that only the human at this computer may
/// give (`PendingPermission::local_human_only`) is refused for [`Answerer::Mesh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answerer {
    /// This computer's own app or a browser paired with it, through the local commands.
    Local,
    /// Another computer or a phone, through the mesh (`code.permission`).
    Mesh,
}

const MOVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

enum MovePhase {
    Packaging(Arc<()>),
    Packaged(String),
}

struct MoveMark {
    phase: MovePhase,
    deadline: Instant,
}

impl MoveMark {
    fn is_live(&self) -> bool {
        matches!(self.phase, MovePhase::Packaging(_)) || self.deadline > Instant::now()
    }
}

/// Keeps the source fenced until packaging returns, including early returns and cancellation.
pub(crate) struct Packaging<'a> {
    manager: &'a CodeManager,
    id: &'a str,
    owner: Arc<()>,
}

impl Packaging<'_> {
    fn owns(&self, mark: &MoveMark) -> bool {
        matches!(&mark.phase, MovePhase::Packaging(owner) if Arc::ptr_eq(owner, &self.owner))
    }

    pub(crate) fn succeeded(self, token: String) {
        let mut moving = self.manager.moving.lock().unwrap();
        if let Some(mark) = moving.get_mut(self.id).filter(|mark| self.owns(mark)) {
            mark.phase = MovePhase::Packaged(token);
            mark.deadline = Instant::now() + MOVE_TIMEOUT;
        }
    }
}

impl Drop for Packaging<'_> {
    fn drop(&mut self) {
        let mut moving = self.manager.moving.lock().unwrap();
        if moving.get(self.id).is_some_and(|mark| self.owns(mark)) {
            moving.remove(self.id);
        }
    }
}

#[derive(Default)]
pub struct CodeManager {
    agents: Mutex<HashMap<String, Agent>>,
    pub pending: PendingPermissions,
    /// Why a turn with a card open was cancelled, until the agent and the senders are told.
    pub cancel_notes: cancel_note::CancelNotes,
    pub questions: PendingQuestions,
    /// The folder each session's agent last asked a person to trust (`trust`). Taken by the click,
    /// dropped at the next start.
    trust_offers: Arc<Mutex<HashMap<String, String>>>,
    /// Sessions whose agent is in the middle of a turn.
    busy: Mutex<std::collections::HashSet<String>>,
    /// The last turn's outcome per session (`None` when no turn ended since the manager started).
    turn_ends: Mutex<HashMap<String, TurnEnd>>,
    /// Sessions being handed to another node: no restarts until the handover settles.
    moving: Mutex<HashMap<String, MoveMark>>,
    /// One lock per session whose model was ever switched (`switch_lock`).
    switching: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The newest agent started for each session. An agent stopped while still starting keeps
    /// running until it reads its `Shutdown`; anything it sends after a newer one starts is dropped.
    generations: Arc<Mutex<HashMap<String, GenerationState>>>,
    next_generation: std::sync::atomic::AtomicU64,
    pub titles: titles::Titles,
    pub plan: plan_limits::PlanGuard,
    pub cursor_plan: cursor_plan::CursorPlanGuard,
    pub antigravity_plan: antigravity_plan::AntigravityPlanGuard,
    pub usage_failures: usage_reading::Failures,
    /// Turns the agent has gone quiet in (`stall`).
    pub stall: stall::StallWatch,
    /// Tests: `start` attaches a stand-in agent and hands its commands out here instead of spawning one.
    #[cfg(test)]
    pub test_started: Mutex<Option<mpsc::UnboundedSender<(String, mpsc::UnboundedReceiver<AgentCmd>)>>>,
    /// Tests: answers whether an agent's process group still exists, in place of the real check.
    #[cfg(test)]
    test_group_exists: Mutex<Option<Arc<dyn Fn(u32) -> Result<bool> + Send + Sync>>>,
    #[cfg(test)]
    pub before_second_gate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Tests: runs once, just before a session being created gets its `created_by`.
    #[cfg(test)]
    pub before_created_by: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CodeManager {
    pub fn set_busy(&self, code_session_id: &str, busy: bool) {
        let mut b = self.busy.lock().unwrap();
        if busy {
            b.insert(code_session_id.to_owned());
        } else {
            b.remove(code_session_id);
        }
    }

    /// Stand in for a running agent: commands for the session come out of the returned channel.
    #[cfg(test)]
    pub fn attach_test_agent(&self, code_session_id: &str) -> mpsc::UnboundedReceiver<AgentCmd> {
        let (agent, rx) = Self::test_agent();
        self.agents.lock().unwrap().insert(code_session_id.to_owned(), agent);
        rx
    }

    /// Tests: run the session on this agent loop.
    #[cfg(test)]
    pub(crate) fn attach_test_loop(&self, id: &str, tx: mpsc::UnboundedSender<AgentCmd>, thread: std::thread::JoinHandle<()>) {
        let agent = Agent { tx, thread, ..Self::test_agent().0 };
        self.agents.lock().unwrap().insert(id.to_owned(), agent);
    }

    #[cfg(test)]
    fn test_agent() -> (Agent, mpsc::UnboundedReceiver<AgentCmd>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let agent = Agent {
            tx,
            stop_requested: Arc::new(AtomicBool::new(false)),
            thread: std::thread::spawn(|| {}),
            stopping: false,
            launched_as_worker: false,
            launch_allows: false,
            process_group: Arc::new(AtomicU32::new(0)),
            group_stop_failed: Arc::new(AtomicBool::new(false)),
        };
        (agent, rx)
    }

    /// Tests: the agent's process group could not be confirmed stopped.
    #[cfg(test)]
    pub(crate) fn fail_group_stop(&self, id: &str) {
        self.agents.lock().unwrap().get(id).unwrap().group_stop_failed.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn attach_test_worker(&self, id: &str) -> mpsc::UnboundedReceiver<AgentCmd> {
        let rx = self.attach_test_agent(id);
        self.agents.lock().unwrap().get_mut(id).unwrap().launched_as_worker = true;
        rx
    }

    /// U1: running agent was launched as a worker (immutable for that process).
    pub fn process_launched_as_worker(&self, code_session_id: &str) -> bool {
        self.agents
            .lock()
            .unwrap()
            .get(code_session_id)
            .is_some_and(|a| a.launched_as_worker && !a.tx.is_closed())
    }

    /// Make the agent launched for `session` (the row its launch was prepared from) and put it in the
    /// map. OpenCode under Approve all gets allow rules in its launch config (`agents::prepare`): not
    /// started when the saved mode has changed since. A mode change saves first and looks in the map
    /// after, and the mode is read here under the map's lock, so one of the two always sees the other.
    /// Made under that lock too: an agent that reads its mode as it starts (Codex) reads one that no
    /// change has yet looked past. The same goes for a model switched since that row was read
    /// (`while_stopped`): the agent would come up on the old one.
    fn register(&self, db: &Db, session: &crate::db::CodeSession, make: impl FnOnce() -> Agent) -> Result<()> {
        let launch_allows = session.agent == agents::AgentKind::Opencode.id() && session.permission_mode == "always-approve";
        let mut agents = self.agents.lock().unwrap();
        if launch_allows && db.get_code_session(&session.id)?.is_none_or(|s| s.permission_mode != "always-approve") {
            anyhow::bail!("the session's approval mode was lowered while its agent was starting; start it again");
        }
        let model = db.get_code_session(&session.id)?.and_then(|s| s.model_ref);
        if model != session.model_ref && agents::AgentKind::parse(&session.agent).is_some_and(|k| k.uses_patchbay_models()) {
            anyhow::bail!("this session's model was changed while its agent was starting; start it again");
        }
        agents.insert(session.id.clone(), Agent { launch_allows, ..make() });
        Ok(())
    }

    /// The session's agent runs some calls without asking because of how it was launched.
    pub fn launched_with_allows(&self, code_session_id: &str) -> bool {
        self.agents.lock().unwrap().get(code_session_id).is_some_and(|a| a.launch_allows)
    }

    /// `Some(true)`: ended, or a working agent. `Some(false)`: ended, but its processes may be alive.
    /// `None`: still ending.
    fn settled(&self, code_session_id: &str) -> Option<bool> {
        match self.agents.lock().unwrap().get(code_session_id) {
            None => Some(true),
            Some(a) if !a.stopping && !a.tx.is_closed() => Some(true),
            Some(a) if a.thread.is_finished() => Some(!a.group_stop_failed.load(Ordering::SeqCst)),
            Some(_) => None,
        }
    }

    /// Whether the session has a working agent, or one that isn't known to have ended.
    pub fn may_be_running(&self, code_session_id: &str) -> bool {
        self.is_running(code_session_id) || self.settled(code_session_id) != Some(true)
    }

    /// Blocking: wait for an agent that is already ending. `false`: not known to have ended.
    pub fn wait_ended(&self, code_session_id: &str, timeout: std::time::Duration) -> bool {
        let t0 = std::time::Instant::now();
        loop {
            match self.settled(code_session_id) {
                Some(ended) => return ended,
                None if t0.elapsed() >= timeout => return false,
                None => std::thread::sleep(std::time::Duration::from_millis(25)),
            }
        }
    }

    pub fn busy_sessions(&self) -> Vec<String> {
        self.busy.lock().unwrap().iter().cloned().collect()
    }

    /// Record how a turn ended, so `done` and `stuck` rest on evidence rather than on the
    /// agent's absence (`session_status`).
    pub fn note_turn_end(&self, code_session_id: &str, end: TurnEnd) {
        self.turn_ends.lock().unwrap().insert(code_session_id.to_owned(), end);
    }

    /// The last turn's outcome, `None` when no turn has ended since the manager started.
    pub fn turn_end(&self, code_session_id: &str) -> Option<TurnEnd> {
        self.turn_ends.lock().unwrap().get(code_session_id).cloned()
    }

    /// A new turn is starting: the previous outcome no longer describes this session, so a
    /// fixed error stops reading as `stuck` (and a fresh error will be recorded again).
    pub fn clear_turn_end(&self, code_session_id: &str) {
        self.turn_ends.lock().unwrap().remove(code_session_id);
    }

    /// Mid-turn, or waiting on a permission answer.
    pub fn is_busy(&self, code_session_id: &str) -> bool {
        self.is_running(code_session_id)
            && (self.busy.lock().unwrap().contains(code_session_id)
                || self.pending.lock().unwrap().values().any(|p| p.session_id == code_session_id))
    }

    /// `None` while this session is already being packed for a move.
    pub(crate) fn begin_packaging<'a>(&'a self, id: &'a str) -> Option<Packaging<'a>> {
        let mut moving = self.moving.lock().unwrap();
        // Only packing itself refuses: a computer whose connection broke afterwards may ask again.
        if moving.get(id).is_some_and(|mark| matches!(mark.phase, MovePhase::Packaging(_))) {
            return None;
        }
        let owner = Arc::new(());
        moving.insert(id.to_owned(), MoveMark {
            phase: MovePhase::Packaging(owner.clone()),
            deadline: Instant::now() + MOVE_TIMEOUT,
        });
        Some(Packaging { manager: self, id, owner })
    }

    /// Only the token issued for this move can renew it or report a failed move.
    pub(crate) fn package_activity(&self, token: &str, keep: bool) {
        self.moving.lock().unwrap().retain(|_, mark| {
            if !matches!(&mark.phase, MovePhase::Packaged(issued) if issued == token) {
                return true;
            }
            if !keep || !mark.is_live() {
                return false;
            }
            mark.deadline = Instant::now() + MOVE_TIMEOUT;
            true
        });
    }

    /// Returns whether the host change settled a live move.
    pub(crate) fn clear_move(&self, id: &str) -> bool {
        self.moving.lock().unwrap().remove(id).is_some_and(|mark| mark.is_live())
    }

    #[cfg(test)]
    pub(crate) fn age_move(&self, id: &str, age: Duration) {
        let mut moving = self.moving.lock().unwrap();
        let mark = moving.get_mut(id).unwrap();
        mark.deadline = mark.deadline.checked_sub(age).unwrap_or_else(Instant::now);
    }

    /// A handover that never completed stops blocking after a while.
    pub fn is_moving(&self, code_session_id: &str) -> bool {
        self.moving
            .lock()
            .unwrap()
            .get(code_session_id)
            .is_some_and(MoveMark::is_live)
    }

    pub fn is_running(&self, code_session_id: &str) -> bool {
        self.agents
            .lock()
            .unwrap()
            .get(code_session_id)
            .is_some_and(|a| !a.stopping && !a.tx.is_closed())
    }

    /// Held across a model switch, from the look at the session's model until the new one is saved.
    pub async fn switch_lock(&self, code_session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self.switching.lock().unwrap().entry(code_session_id.to_owned()).or_default().clone();
        lock.lock_owned().await
    }

    /// Run `save` if no agent runs for the session, and let none register meanwhile: `register` then sees what it saved.
    pub fn while_stopped<T>(&self, code_session_id: &str, save: impl FnOnce() -> T) -> Option<T> {
        let agents = self.agents.lock().unwrap();
        let running = agents.get(code_session_id).is_some_and(|a| !a.stopping && !a.tx.is_closed());
        (!running).then(save)
    }

    /// Mark a new agent as this session's newest. The returned check stays true until another starts.
    fn new_generation(
        &self,
        code_session_id: &str,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<LaunchGeneration> {
        let mut states = self.generations.lock().unwrap();
        check()?;
        let generation = self
            .next_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        states.insert(
            code_session_id.to_owned(),
            GenerationState {
                generation,
                owner_session_id: None,
            },
        );
        Ok(LaunchGeneration {
            session_id: code_session_id.to_owned(),
            generation,
            generations: self.generations.clone(),
        })
    }

    fn invalidate_generation(&self, code_session_id: &str) {
        let mut generations = self.generations.lock().unwrap();
        generations.remove(code_session_id);
        generations.retain(|_, state| state.owner_session_id.as_deref() != Some(code_session_id));
    }

    fn require_current_generation(&self, generation: &LaunchGeneration) -> Result<()> {
        if generation.is_current() {
            Ok(())
        } else {
            anyhow::bail!("worker start cancelled before launch")
        }
    }

    fn lock_current_generation<'a>(
        &'a self,
        generation: &LaunchGeneration,
    ) -> Result<std::sync::MutexGuard<'a, HashMap<String, GenerationState>>> {
        let guard = self.generations.lock().unwrap();
        if guard.get(&generation.session_id).is_some_and(|s| s.generation == generation.generation) {
            Ok(guard)
        } else {
            anyhow::bail!("worker start cancelled before launch")
        }
    }

    fn with_current_generation<T>(
        &self,
        generation: &LaunchGeneration,
        action: impl FnOnce() -> T,
    ) -> Result<T> {
        let _generation_guard = self.lock_current_generation(generation)?;
        Ok(action())
    }

    fn with_spawn_generation<T>(
        &self,
        generation: &LaunchGeneration,
        action: impl FnOnce() -> T,
    ) -> Result<T> {
        let mut states = self.lock_current_generation(generation)?;
        let result = action();
        if let Some(state) = states.get_mut(&generation.session_id) {
            state.owner_session_id = None;
        }
        Ok(result)
    }


    pub fn start(
        &self,
        sink: Sink,
        db: Arc<Db>,
        data_dir: &Path,
        code_session_id: &str,
        message_bridge: Option<crate::agent_messaging::AgentMessagingBridge>,
    ) -> Result<()> {
        self.start_as(
            sink,
            db,
            data_dir,
            code_session_id,
            message_bridge,
            false,
            None,
            None,
        )
    }

    /// The person's click on the trust card: true once, for the folder the card showed.
    pub fn take_trust_offer(&self, code_session_id: &str, folder: &str) -> bool {
        let mut offers = self.trust_offers.lock().unwrap();
        let offered = offers.get(code_session_id).is_some_and(|f| f == folder);
        if offered {
            offers.remove(code_session_id);
        }
        offered
    }

    /// [`Self::start`]; `limited`: the start is a limited phone's, so the agent is judged on the very row the session is
    /// launched from (an agent switched since the check that let the call through can't be launched for it).
    #[allow(clippy::too_many_arguments)]
    pub fn start_as(
        &self,
        sink: Sink,
        db: Arc<Db>,
        data_dir: &Path,
        code_session_id: &str,
        message_bridge: Option<crate::agent_messaging::AgentMessagingBridge>,
        limited: bool,
        scheduled_run: Option<&str>,
        // The folder a person just agreed to trust; this one start gets Cursor's flag.
        trust: Option<&str>,
    ) -> Result<()> {
        // Refused before the preflight stops anything: the row is read again below, on the one the launch uses.
        if limited {
            let row = db.get_code_session(code_session_id)?.ok_or_else(|| anyhow!("no such session"))?;
            crate::gateway::limited_may_steer_row(&row)?;
        }
        let (session, current) = self.preflight_start_with_generation(
            sink.clone(),
            &db,
            data_dir,
            code_session_id,
            scheduled_run,
        )?;
        if limited {
            crate::gateway::limited_may_steer_row(&session)?;
        }
        self.require_current_generation(&current)?;
        self.trust_offers.lock().unwrap().remove(code_session_id);
        let trusted = trust
            .map(|shown| trust::grant(&session.agent, &session.cwd, shown, agents::home_dir().as_deref()))
            .transpose()?;
        #[cfg(test)]
        {
            // Test stand-ins intentionally bypass backend preparation (which can fail when, for
            // example, the fixture has no model configured). They still traverse the final gate.
            if let Some(tx) = self.test_started.lock().unwrap().as_ref() {
                if let Some(hook) = self.before_second_gate.lock().unwrap().take() { hook(); }
                crate::teams::gate_session_start(&db, data_dir, self, &session)?;
                self.with_current_generation(&current, || {
                    let (agent, rx) = Self::test_agent();
                    self.register(&db, &session, || agent)?;
                    tx.send((code_session_id.to_owned(), rx)).map_err(|_| anyhow!("stand-in agent failed to start"))
                })??;
                return Ok(());
            }
        }
        let mut launch = agents::prepare(&db, data_dir, &session)?;
        if trusted.is_some() {
            launch.args.push(trust::FLAG.to_owned());
        }
        #[cfg(test)]
        if let Some(hook) = self.before_second_gate.lock().unwrap().take() { hook(); }
        crate::teams::gate_session_start(&db, data_dir, self, &session)?;
        let process_launched_as_worker = launch.launched_as_worker;
        let process_group = Arc::new(AtomicU32::new(0));
        let group_stop_failed = Arc::new(AtomicBool::new(false));
        let stop_requested = Arc::new(AtomicBool::new(false));
        // A new agent process keeps its own usage ledger; carry earlier totals forward.
        let mut usage = db.code_usage(code_session_id)?;
        usage.roll_over();
        db.set_code_usage(code_session_id, &usage)?;
        let usage = Arc::new(Mutex::new(usage));
        let sink: Sink = {
            let db = db.clone();
            let csid = code_session_id.to_owned();
            let current = current.clone();
            let offers = self.trust_offers.clone();
            Arc::new(move |env: acp::Envelope| {
                if !current.lets_through(&env.event) {
                    return;
                }
                if let acp::CodeEvent::TrustRequired { folder } = &env.event {
                    offers.lock().unwrap().insert(csid.clone(), folder.clone());
                }
                if let acp::CodeEvent::SessionReady { loaded, .. } = &env.event {
                    import_claude::settle_fallback(&db, &csid, *loaded);
                }
                let limits = match &env.event {
                    acp::CodeEvent::ContextUsage { update } => plan_limits::PlanLimits::from_update(update),
                    _ => None,
                };
                let view = {
                    let mut u = usage.lock().unwrap();
                    match &env.event {
                        acp::CodeEvent::SessionStatus { status } => u.apply_status(status),
                        acp::CodeEvent::ContextUsage { update } => u.apply_context(update),
                        acp::CodeEvent::TurnUsage { usage } => u.apply_turn(usage),
                        _ => {
                            drop(u);
                            return sink(env);
                        }
                    }
                    let _ = db.set_code_usage(&csid, &u);
                    u.view()
                };
                sink(acp::Envelope {
                    code_session_id: env.code_session_id.clone(),
                    event: acp::CodeEvent::Usage { usage: view },
                });
                if let Some(limits) = limits {
                    sink(acp::Envelope {
                        code_session_id: env.code_session_id,
                        event: acp::CodeEvent::PlanLimits { limits },
                    });
                }
            })
        };
        let csid = code_session_id.to_owned();
        let db2 = db.clone();
        let interject = launch.ext.interject;
        let session_generation = current.clone();
        // The second gate and all launch preparation are complete. A Stop/archive during the
        // confirmation or preparation invalidates this generation and must prevent ACP spawn.
        let spec = SpawnSpec {
            sink,
            code_session_id: csid.clone(),
            agent: session.agent.clone(),
            launch,
            // With the flag Cursor trusts the process's folder, so it starts in the one shown.
            pin: trusted.as_ref().map(|t| t.1),
            cwd: trusted.map(|t| t.0).unwrap_or_else(|| PathBuf::from(&session.cwd)),
            data_dir: data_dir.to_path_buf(),
            resume: session.acp_session_id.clone(),
            pending: self.pending.clone(),
            questions: self.questions.clone(),
            on_session: {
                let csid = csid.clone();
                Box::new(move |sid| {
                    // A replaced agent's session id would make the new agent try to load it.
                    if session_generation.is_current() {
                        let _ = db2.update_code_session(&csid, Some(&sid), None, None);
                    }
                })
            },
            permission_mode: {
                let db = db.clone();
                let csid = code_session_id.to_owned();
                Arc::new(move || db.get_code_session(&csid).ok().flatten().map(|s| s.permission_mode))
            },
            // Read at each request: a scheduled run is open for this session (nobody can answer it).
            unattended: crate::scheduler::unattended_now(db.clone(), csid.clone()),
            auto_approve: {
                let db = db.clone();
                let cwd = session.cwd.clone();
                let data_dir = data_dir.to_path_buf();
                let csid = csid.clone();
                // U1: immutable for this ACP connection — captured at spawn, not re-read from DB.
                let agent = session.agent.clone();
                Arc::new(move |tool_call, options| {
                    decide_session_auto_approve_as(
                        &agent,
                        &data_dir,
                        &db,
                        &csid,
                        &cwd,
                        tool_call,
                        options,
                        process_launched_as_worker,
                    )
                })
            },
            mcp: {
                let db = db.clone();
                let session_id = code_session_id.to_owned();
                let host_agent = session.agent.clone();
                let data_dir = data_dir.to_path_buf();
                let worker_native = process_launched_as_worker && host_agent == "patchbay";
                Box::new(move |init| {
                    let (mut servers, skipped) = if worker_native { (Vec::new(), Vec::new()) } else {
                        mcp::servers_for_session(&db, &session_id, mcp::McpSupport::from_init(init)).unwrap_or_else(|e| {
                            tracing::warn!("MCP servers: {e:#}");
                            (Vec::new(), Vec::new())
                        })
                    };
                    if !skipped.is_empty() {
                        tracing::warn!("MCP servers skipped for unsupported transports: {}", skipped.join(", "));
                    }
                    // Built after initialize so the tool list can match this agent's steering.
                    if let Some(bridge) = message_bridge {
                        let can_steer = init["_meta"]["steering"]["supported"] == true || interject;
                        // Nonce MCP name only for active team seats; everyone else keeps the fixed name.
                        let team_seat = crate::teams::is_active_team_member(&data_dir, &session_id);
                        match bridge.server_definition(&session_id, &host_agent, can_steer, team_seat) {
                            Ok(server) => servers.insert(0, server),
                            Err(e) => tracing::warn!("agent-messaging MCP: {e:#}"),
                        }
                    }
                    (servers, Vec::new())
                })
            },
            process_group: process_group.clone(),
            group_stop_failed: group_stop_failed.clone(),
            stop_requested: stop_requested.clone(),
        };
        self.with_spawn_generation(&current, || {
            self.register(&db, &session, || {
                let (tx, thread) = acp::spawn(spec);
                Agent {
                    tx,
                    stop_requested,
                    thread,
                    stopping: false,
                    launched_as_worker: process_launched_as_worker,
                    launch_allows: false,
                    process_group,
                    group_stop_failed,
                }
            })
        })?
    }

    /// Claim a fresh worker launch, then run the first spawn gate. Shared by
    /// production start and route-level test starts so tests exercise the same route behavior.
    pub(crate) fn preflight_start(
        &self,
        sink: Sink,
        db: &Db,
        data_dir: &Path,
        code_session_id: &str,
    ) -> Result<crate::db::CodeSession> {
        self.preflight_start_with_generation(sink, db, data_dir, code_session_id, None)
            .map(|(session, _)| session)
    }

    fn preflight_start_with_generation(
        &self,
        sink: Sink,
        db: &Db,
        data_dir: &Path,
        code_session_id: &str,
        scheduled_run: Option<&str>,
    ) -> Result<(crate::db::CodeSession, LaunchGeneration)> {
        let current = self.new_generation(code_session_id, || {
            if let Some(run_id) = scheduled_run {
                crate::scheduler::check_scheduled_start(db, run_id, code_session_id)?;
            }
            Ok(())
        })?;
        let known_worker = crate::teams::allow::daemon_knows_worker_session(code_session_id)
            || self.process_launched_as_worker(code_session_id);
        let (stopped, worker_pgid) = match self.recheck_failed_stop(code_session_id, &current)? {
            Some(rechecked) => rechecked,
            None => self.stop_and_wait_with_group(
                code_session_id,
                std::time::Duration::from_millis(acp::AGENT_MANAGER_STOP_MS),
                scheduled_run.map(|_| &current),
            )?,
        };
        if stopped {
            // The old agent is confirmed gone: a scheduled run's stop marker for it must not carry over to the next.
            crate::scheduler::stop_confirmed(code_session_id);
        }
        if !stopped {
            let pid = worker_pgid.map(|pid| pid.to_string()).unwrap_or_else(|| "unknown".into());
            if known_worker {
                anyhow::bail!("worker could not be stopped (pid {pid}); restart Patchbay before trying again");
            }
            anyhow::bail!("agent could not be stopped (pid {pid}); restart Patchbay before trying again");
        }
        let session = db
            .get_code_session(code_session_id)?
            .ok_or_else(|| anyhow!("code session not found"))?;
        self.require_current_generation(&current)?;
        crate::teams::claim_fresh_worker_start(data_dir, db, self, &session, known_worker)?;
        self.require_current_generation(&current)?;
        crate::teams::gate_session_start(db, data_dir, self, &session)?;
        db.record_session_launched(&session.id)?;
        if scheduled_run.is_some() {
            self.with_current_generation(&current, || {
                sink(acp::Envelope {
                    code_session_id: code_session_id.to_owned(),
                    event: acp::CodeEvent::Restarting {},
                });
            })?;
        }
        Ok((session, current))
    }

    fn sender(&self, code_session_id: &str) -> Result<mpsc::UnboundedSender<AgentCmd>> {
        self.agents
            .lock()
            .unwrap()
            .get(code_session_id)
            .filter(|a| !a.stopping && !a.tx.is_closed())
            .map(|a| a.tx.clone())
            .ok_or_else(|| anyhow!("agent is not running for this session"))
    }

    pub fn send(&self, code_session_id: &str, mut cmd: AgentCmd) -> Result<()> {
        // Send now, a guard stop and a shutdown with a card open are explained to the agent's next
        // prompt and to the senders (pb-20261121-01): the agent CLI would otherwise report it as the
        // user rejecting the call. A user's own Stop leaves no note: it is the human's hard brake, the
        // agent must not be invited to re-run the call, and a Stop is not a failure to tell senders of.
        match &mut cmd {
            AgentCmd::Prompt { msg, force, .. } => {
                if *force {
                    let why = "the user sent a new message with Send now";
                    self.note_cancel(code_session_id, why, "send_now", None, false);
                }
                if let Some(note) = self.cancel_notes.take_for_prompt(code_session_id) {
                    cancel_note::append_reminder(&mut msg.blocks, &note.line());
                }
            }
            _ => {}
        }
        self.send_raw(code_session_id, cmd)
    }

    fn send_raw(&self, code_session_id: &str, cmd: AgentCmd) -> Result<()> {
        self.sender(code_session_id)?
            .send(cmd)
            .map_err(|_| anyhow!("agent stopped"))
    }

    /// Whether a tool-approval card is open for the session: cancelling now answers it "cancelled".
    pub fn has_open_card(&self, code_session_id: &str) -> bool {
        self.pending.lock().unwrap().values().any(|p| {
            !p.local_human_only && (p.session_id == code_session_id || p.target_session_id.as_deref() == Some(code_session_id))
        })
    }

    /// Leave the reason for a cancel that is about to happen. The agent is told only when a card is
    /// open (else no tool call was cancelled); the senders when one is open or `always_senders`.
    fn note_cancel(&self, code_session_id: &str, reason: &str, kind: &'static str, resets_at: Option<u64>, always_senders: bool) {
        let card = self.has_open_card(code_session_id);
        if card || always_senders {
            let note = cancel_note::Note::new(reason, kind, resets_at);
            self.cancel_notes.record(code_session_id, note, card, true);
        }
    }

    /// The plan-limit guard stops a running turn: `reason` says what ran out and when it resets.
    pub fn cancel_for_limit(&self, code_session_id: &str, reason: &str, resets_at: Option<u64>) -> Result<()> {
        self.note_cancel(code_session_id, reason, "usage_limit_stop", resets_at, true);
        self.send_raw(code_session_id, AgentCmd::Cancel)
    }

    /// Send a prompt: a new turn, or mid-turn steered into the running one or queued behind it.
    /// `force` cancels the running turn instead and sends the prompt next.
    pub async fn prompt(&self, code_session_id: &str, msg: acp::UserMessage, force: bool) -> Result<acp::Delivery> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::Prompt { msg, force, reply: Some(reply) })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// Peer agent messages waiting behind the running turn.
    pub async fn list_queued_agent_messages(
        &self,
        code_session_id: &str,
    ) -> Result<Vec<acp::QueuedAgentMessage>> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::ListQueuedAgent { reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// Take every queued peer agent message out for drop notices (pb-20261107-30): the
    /// caller tells each sender, so a stop/delete/archive/agent-switch never drops one
    /// silently. User prompts in the queue are left alone.
    pub async fn drain_queued_agent_messages(&self, code_session_id: &str) -> Result<Vec<acp::QueuedAgentMessage>> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::DrainQueuedAgent { reply })?;
        Ok(rx.await.map_err(|_| anyhow!("agent stopped"))?)
    }

    /// Queue a peer-message drain NOW and hand back its reply: the loop's channel is FIFO,
    /// so a synchronous stop sent right after cannot overtake it (pb-20261107-30).
    /// `None` when no loop is running — there is no queue to drain.
    pub fn begin_drain_queued_agent(
        &self,
        code_session_id: &str,
    ) -> Option<oneshot::Receiver<Vec<acp::QueuedAgentMessage>>> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::DrainQueuedAgent { reply }).ok()?;
        Some(rx)
    }

    /// The sessions whose agent loop is running — the only ones that can hold a queue.
    pub fn running_sessions(&self) -> Vec<String> {
        self.agents.lock().unwrap().iter()
            .filter(|(_, agent)| !agent.stopping && !agent.tx.is_closed())
            .map(|(session, _)| session.clone())
            .collect()
    }

    /// Take one queued peer agent message out of the queue (MCP accept mid-turn).
    pub async fn accept_queued_agent_message(&self, code_session_id: &str, prompt_id: &str) -> Result<String> {
        let (reply, rx) = oneshot::channel();
        self.send(
            code_session_id,
            AgentCmd::AcceptQueuedAgent {
                prompt_id: prompt_id.to_owned(),
                reply,
            },
        )?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// "Send now": a queued prompt goes next (the running turn is cancelled), or one steered
    /// into the running turn is taken out of it. Says what it did, or why it could not, so the
    /// button never does nothing.
    pub async fn send_now(&self, code_session_id: &str, prompt_id: &str) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.send(
            code_session_id,
            AgentCmd::SendNow {
                prompt_id: prompt_id.to_owned(),
                reply: Some(reply),
            },
        )?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// `exclusive`: refused by the agent's loop while a turn runs or anything is queued or steered (a switch to a
    /// ChatGPT sign-in, pb-20261121-04).
    pub async fn set_model(&self, code_session_id: &str, model_id: String, exclusive: bool) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::SetModel { model_id, exclusive, reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// `true`: see `AgentCmd::SetMode`.
    pub async fn set_mode(&self, code_session_id: &str, mode_id: String) -> Result<bool> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::SetMode { mode_id, left: None, reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    pub async fn set_config_option(
        &self,
        code_session_id: &str,
        config_id: String,
        value: String,
    ) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::SetConfigOption { config_id, value, reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    pub async fn rewind(
        &self,
        code_session_id: &str,
        ordinal: usize,
        preview: String,
        revert_files: bool,
    ) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.send(
            code_session_id,
            AgentCmd::Rewind {
                ordinal,
                preview,
                revert_files,
                reply,
            },
        )?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// Copy the session into a new agent session (see `AgentCmd::Fork`); returns its id.
    pub async fn fork(&self, code_session_id: &str, ordinal: Option<usize>, preview: String) -> Result<String> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::Fork { ordinal, preview, reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// Sign in with one of the agent's advertised methods. Resolves once the session is up.
    pub async fn authenticate(
        &self,
        code_session_id: &str,
        method_id: String,
        api_key: Option<String>,
    ) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::Authenticate { method_id, api_key, reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// The login command of the agent's terminal sign-in method `method_id`.
    pub async fn terminal_auth(&self, code_session_id: &str, method_id: String) -> Result<crate::terminal::Program> {
        let (reply, rx) = oneshot::channel();
        self.send(code_session_id, AgentCmd::TerminalAuth { method_id, reply })?;
        rx.await.map_err(|_| anyhow!("agent stopped"))?
    }

    /// Answer a pending permission. An `optionId` not in the offered set is refused with an
    /// error and the request stays pending (nothing reaches the agent). `None` cancels.
    /// `session_id` is required and must equal the pending record's session (G3): a caller cannot
    /// leave it out to skip the binding, whoever it is (the window, a browser, a peer over the mesh).
    /// A local-human-only confirmation is refused for [`Answerer::Mesh`] here, under the same lock that
    /// reads and removes the entry, so no answer can slip between a check and the reply.
    /// Every refusal leaves the request pending.
    pub fn respond_permission(
        &self,
        request_id: &str,
        option_id: Option<String>,
        session_id: &str,
        from: Answerer,
    ) -> Result<()> {
        let mut map = self.pending.lock().unwrap();
        let Some(entry) = map.get(request_id) else {
            return Ok(());
        };
        if entry.local_human_only && from == Answerer::Mesh {
            return Err(anyhow!("this confirmation must be answered on its local host"));
        }
        if entry.session_id != session_id {
            return Err(anyhow!("session does not own this permission request"));
        }
        if let Some(id) = option_id.as_deref()
            && !entry.offered.iter().any(|o| o == id)
        {
            return Err(anyhow!("option not offered for this request: {id}"));
        }
        let acp::PendingPermission { tx, .. } = map.remove(request_id).expect("pending entry");
        let _ = tx.send(option_id);
        Ok(())
    }

    /// Whether `request_id` is a local-human-only confirmation. A client-side convenience (a window on
    /// another computer says so before sending the answer); the host enforces it in `respond_permission`.
    pub(crate) fn is_local_human_confirmation(&self, request_id: &str) -> bool {
        self.pending
            .lock()
            .unwrap()
            .get(request_id)
            .is_some_and(|p| p.local_human_only)
    }

    /// Answer a question card. A reply that isn't the card's shape is ignored, so the card stays.
    /// `session_id` is required and must equal the card's session; mismatch is an error and the card
    /// stays, for every caller (the window, a browser, a peer over the mesh).
    pub fn respond_question(&self, request_id: &str, answers: serde_json::Value, session_id: &str) -> Result<()> {
        let mut map = self.questions.lock().unwrap();
        if let Some((owner, _)) = map.get(request_id)
            && owner != session_id
        {
            return Err(anyhow!("session does not own this question"));
        }
        let Ok(reply) = serde_json::from_value::<questions::QuestionReply>(serde_json::json!({ "answers": answers })) else {
            return Ok(());
        };
        if let Some((_, tx)) = map.remove(request_id) {
            let _ = tx.send(reply);
        }
        Ok(())
    }

    pub fn stop(&self, code_session_id: &str) {
        self.invalidate_generation(code_session_id);
        self.note_cancel(code_session_id, "the session was stopped", "shutdown", None, false);
        if let Some(a) = self.agents.lock().unwrap().get_mut(code_session_id) {
            a.stopping = true;
            request_agent_shutdown(a);
        }
    }

    /// Blocking: stop the agent and wait (up to `timeout`) for its thread to finish.
    pub fn stop_and_wait(&self, code_session_id: &str, timeout: std::time::Duration) -> bool {
        self.invalidate_generation(code_session_id);
        self.stop_and_wait_with_group(code_session_id, timeout, None)
            .is_ok_and(|(stopped, _)| stopped)
    }

    /// Look again, once, at an agent that ended without its process group being confirmed gone. The
    /// stored id may belong to other processes by now: it is only looked up, never signalled, and a
    /// group that still exists (or can't be checked) stays refused. `None`: nothing to look at again.
    fn recheck_failed_stop(&self, code_session_id: &str, generation: &LaunchGeneration) -> Result<Option<(bool, Option<u32>)>> {
        let (checked, pgid) = {
            let agents = self.agents.lock().unwrap();
            let Some(agent) = agents.get(code_session_id) else { return Ok(None) };
            let pgid = agent.process_group.load(Ordering::SeqCst);
            if pgid <= 1 || !agent.thread.is_finished() || !agent.group_stop_failed.load(Ordering::SeqCst) {
                return Ok(None);
            }
            (agent.group_stop_failed.clone(), pgid)
        };
        // No lock is held here: other sessions keep working during the check.
        match self.group_exists(pgid) {
            Ok(false) => {}
            Ok(true) => return Ok(Some((false, Some(pgid)))),
            Err(e) => {
                tracing::warn!(pgid, "could not check the old agent's process group again: {e:#}");
                return Ok(Some((false, Some(pgid))));
            }
        }
        // A newer start may have replaced the agent meanwhile; then this one is over.
        let launch = self.lock_current_generation(generation)?;
        let mut agents = self.agents.lock().unwrap();
        if agents.get(code_session_id).is_some_and(|a| !Arc::ptr_eq(&a.group_stop_failed, &checked)) {
            anyhow::bail!("the agent was replaced while its old process group was being checked");
        }
        let old = agents.remove(code_session_id);
        drop(agents);
        drop(launch);
        if let Some(old) = old {
            let _ = old.thread.join();
        }
        Ok(Some((true, Some(pgid))))
    }

    #[cfg(not(test))]
    fn group_exists(&self, pgid: u32) -> Result<bool> {
        acp::agent_group_exists(pgid)
    }

    /// Tests use made-up group ids, which may be real on this machine: unknown unless a test answers.
    #[cfg(test)]
    fn group_exists(&self, pgid: u32) -> Result<bool> {
        let check = self.test_group_exists.lock().unwrap().clone();
        check.ok_or_else(|| anyhow!("no process-group check in this test"))?(pgid)
    }

    fn stop_and_wait_with_group(
        &self,
        code_session_id: &str,
        timeout: std::time::Duration,
        scheduled_generation: Option<&LaunchGeneration>,
    ) -> Result<(bool, Option<u32>)> {
        // A newer start can win while we wait. Only send Shutdown or remove the agent
        // while the scheduled start still owns its generation.
        let lock_launch = || {
            scheduled_generation
                .map(|g| self.lock_current_generation(g))
                .transpose()
        };
        let process_group = {
            let _launch = lock_launch()?;
            self.note_cancel(
                code_session_id,
                "the session was stopped",
                "shutdown",
                None,
                false,
            );
            let mut agents = self.agents.lock().unwrap();
            let Some(agent) = agents.get_mut(code_session_id) else {
                return Ok((true, None));
            };
            agent.stopping = true;
            request_agent_shutdown(agent);
            agent.process_group.load(Ordering::SeqCst)
        };
        let t0 = std::time::Instant::now();
        loop {
            let finished = {
                let _launch = lock_launch()?;
                self.agents
                    .lock()
                    .unwrap()
                    .get(code_session_id)
                    .is_none_or(|agent| agent.thread.is_finished())
            };
            if finished {
                break;
            }
            if t0.elapsed() >= timeout {
                return Ok((false, (process_group > 1).then_some(process_group)));
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let launch = lock_launch()?;
        let mut agents = self.agents.lock().unwrap();
        let Some(agent) = agents.get(code_session_id) else {
            return Ok((true, None));
        };
        if agent.group_stop_failed.load(Ordering::SeqCst) {
            // Keep the failed handle so retries cannot mistake an empty map for a confirmed stop.
            return Ok((false, (process_group > 1).then_some(process_group)));
        }
        let a = agents.remove(code_session_id).expect("agent was checked under the same lock");
        drop(agents);
        drop(launch);
        let _ = a.thread.join();
        Ok((true, (process_group > 1).then_some(process_group)))
    }

    pub fn stop_all(&self) {
        self.generations.lock().unwrap().clear();
        let agents: Vec<Agent> = self.agents.lock().unwrap().drain().map(|(_, a)| a).collect();
        for a in &agents {
            request_agent_shutdown(a);
        }
        let pgids: Vec<u32> = agents.iter().map(|a| a.process_group.load(Ordering::SeqCst)).filter(|pid| *pid > 1).collect();
        // Stop every external group concurrently; the one deadline does not grow with N.
        let group_thread = if pgids.is_empty() { None } else {
            Some(std::thread::spawn(move || {
                match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => {
                        for (pid, outcome) in runtime.block_on(acp::terminate_agent_groups(pgids)) {
                            if let Err(error) = outcome { tracing::error!(pid, "could not stop agent process group during daemon shutdown: {error:#}"); }
                        }
                    }
                    Err(error) => tracing::error!("could not create shutdown process-group runtime: {error:#}"),
                }
            }))
        };
        let t0 = std::time::Instant::now();
        let deadline = std::time::Duration::from_millis(acp::AGENT_SHUTDOWN_ALL_MS);
        while (agents.iter().any(|a| !a.thread.is_finished()) || group_thread.as_ref().is_some_and(|thread| !thread.is_finished()))
            && t0.elapsed() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        for a in &agents {
            if !a.thread.is_finished() {
                let pid = a.process_group.load(Ordering::SeqCst);
                tracing::error!(pid, "agent did not stop before daemon shutdown deadline");
            }
        }
        if group_thread.as_ref().is_some_and(|thread| !thread.is_finished()) {
            tracing::error!("agent process-group shutdown did not finish before its overall deadline");
        }
        for a in agents { if a.thread.is_finished() { let _ = a.thread.join(); } }
        if let Some(thread) = group_thread.filter(|thread| thread.is_finished()) { let _ = thread.join(); }
    }
}

/// Shared auto-approve closure body (G1/U1). Worker-git floor returns ask (None) before team-tool
/// allow, saved permission rules, and mode policy — no rule or Always mode can approve it.
/// `agent` and `process_launched_as_worker` are the spawn-time captures for this ACP connection (U1).
#[allow(clippy::too_many_arguments)]
pub fn decide_session_auto_approve_as(
    agent: &str,
    data_dir: &Path,
    db: &Db,
    code_session_id: &str,
    session_cwd: &str,
    tool_call: &serde_json::Value,
    options: &serde_json::Value,
    process_launched_as_worker: bool,
) -> Option<(String, String)> {
    let row = db.get_code_session(code_session_id).ok().flatten();
    let same_agent = row.as_ref().is_some_and(|s| s.agent == agent);
    // The floor's team-tool exemption needs the saved agent to be the one that was started, as the
    // approval below does. No agent matches a team tool under an empty name.
    if crate::teams::worker_git_floor_must_ask(
        data_dir,
        code_session_id,
        tool_call,
        process_launched_as_worker,
        if same_agent { agent } else { "" },
    ) {
        return None;
    }
    // A worker asks when its session row is missing or names another agent than the one that was started.
    if process_launched_as_worker && !same_agent {
        return None;
    }
    // An unattended scheduled run gets no standing team approval: the default-mode rules decide, and the
    // first thing they do not settle ends the run.
    let unattended = crate::scheduler::is_unattended(db, code_session_id);
    if !unattended
        && same_agent
        && let Some(hit) =
            crate::teams::allow_team_tool(data_dir, code_session_id, agent, tool_call, options, session_cwd)
    {
        return Some(hit);
    }
    if process_launched_as_worker
        && agent == "patchbay"
        && permissions::native_worker_must_ask(tool_call, options, session_cwd)
    {
        return None;
    }
    let rules = db.list_permission_rules().ok()?;
    // An unattended scheduled run is judged in the strictest mode whatever the session row now says
    // (a mode changed after it started, here or through sync, must not widen what it may do).
    let mode = if unattended {
        "default".into()
    } else {
        // Read again here: the mode may have been lowered since the row was read above.
        db.get_code_session(code_session_id)
            .ok()
            .flatten()
            .map(|s| s.permission_mode)
            .unwrap_or_else(|| "default".into())
    };
    permissions::decide(&mode, &rules, session_cwd, tool_call, options)
}

/// [`decide_session_auto_approve_as`] for a session started with the agent its row names.
#[cfg(test)]
pub fn decide_session_auto_approve(
    data_dir: &Path,
    db: &Db,
    code_session_id: &str,
    session_cwd: &str,
    tool_call: &serde_json::Value,
    options: &serde_json::Value,
    process_launched_as_worker: bool,
) -> Option<(String, String)> {
    let agent = db.get_code_session(code_session_id).ok().flatten().map(|s| s.agent).unwrap_or_default();
    decide_session_auto_approve_as(
        &agent, data_dir, db, code_session_id, session_cwd, tool_call, options, process_launched_as_worker,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::acp::PendingPermission;

    /// A stand-in Cursor CLI for the trust tests: a script set as Cursor's path, and a session on it.
    #[cfg(unix)]
    fn stand_in_cursor(dir: &std::path::Path, body: &str, cwd: &std::path::Path) -> (Arc<Db>, String) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("cursor-agent");
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
        let mut prefs = crate::prefs::load(&db);
        prefs.agent_paths.insert("cursor".into(), script.to_string_lossy().into_owned());
        crate::prefs::save(&db, &prefs).unwrap();
        let session = db.create_code_session(&cwd.to_string_lossy(), None, "cursor", "default").unwrap();
        (db, session.id)
    }

    /// The events of one start, up to the agent's exit.
    #[cfg(unix)]
    fn until_exit(events: &std::sync::mpsc::Receiver<acp::CodeEvent>) -> Vec<acp::CodeEvent> {
        let mut seen = Vec::new();
        loop {
            let e = events.recv_timeout(std::time::Duration::from_secs(20)).expect("the start ends");
            let done = matches!(&e, acp::CodeEvent::Status { state, .. } if state == "exited");
            seen.push(e);
            if done {
                return seen;
            }
        }
    }

    /// The whole path: refused, asked, one click, one `--trust` start in the folder shown.
    #[cfg(unix)]
    #[test]
    fn one_click_gives_one_start_the_trust_flag_in_the_folder_shown() {
        let dir = crate::test_support::TestDir::new("pb", "trust-flow");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&project, &link).unwrap();
        let log = dir.join("starts.txt");
        // Records how it was started, then refuses any session, flag or not.
        let script = format!(
            r#"#!/bin/sh
echo "$(pwd -P) $*" >> '{}'
while read -r line; do
  id=$(echo "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"initialize"'*) echo '{{"jsonrpc":"2.0","id":'$id',"result":{{"protocolVersion":1}}}}' ;;
    *) echo '{{"jsonrpc":"2.0","id":'$id',"error":{{"code":-32600,"message":"Workspace Trust Required"}}}}' ;;
  esac
done
"#,
            log.display()
        );
        let (db, id) = stand_in_cursor(&dir, &script, &link);
        let manager = CodeManager::default();
        let (tx, events) = std::sync::mpsc::channel();
        let sink: Sink = Arc::new(move |e: acp::Envelope| drop(tx.send(e.event)));
        let start = |trust: Option<&str>| manager.start_as(sink.clone(), db.clone(), &dir, &id, None, false, None, trust);
        let asked = |seen: Vec<acp::CodeEvent>| {
            seen.into_iter().find_map(|e| match e {
                acp::CodeEvent::TrustRequired { folder } => Some(folder),
                _ => None,
            })
        };
        let real = trust::resolve(&project).unwrap();
        let starts = || std::fs::read_to_string(&log).unwrap().lines().map(str::to_owned).collect::<Vec<_>>();

        start(None).unwrap();
        assert_eq!(asked(until_exit(&events)).as_deref(), Some(real.as_str()));
        assert_eq!(starts(), [format!("{real} acp")], "never the flag without a click");

        // The link moves between the card and the click: nothing is started, nothing trusted.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &link).unwrap();
        assert!(start(Some(&real)).is_err());
        assert_eq!(starts().len(), 1);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&project, &link).unwrap();

        start(None).unwrap();
        until_exit(&events);
        assert!(!manager.take_trust_offer(&id, "/another/folder"));
        assert!(manager.take_trust_offer(&id, &real));
        assert!(!manager.take_trust_offer(&id, &real), "one click, one start");
        start(Some(&real)).unwrap();
        assert_eq!(asked(until_exit(&events)), None, "refused despite the flag: not asked again");
        assert_eq!(starts().last().unwrap(), &format!("{real} acp --trust"));

        start(None).unwrap();
        until_exit(&events);
        assert_eq!(starts().last().unwrap(), &format!("{real} acp"), "the flag is not kept");
    }

    /// The folder is swapped for a link after every check and before the spawn.
    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_before_the_spawn_starts_nothing() {
        let dir = crate::test_support::TestDir::new("pb", "trust-swap");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let log = dir.join("starts.txt");
        let script = format!("#!/bin/sh\necho started >> '{}'\nexit 1\n", log.display());
        let (db, id) = stand_in_cursor(&dir, &script, &project);
        let shown = trust::resolve(&project).unwrap();
        let manager = CodeManager::default();
        let (from, aside, to) = (project.clone(), dir.join("aside"), dir.join("elsewhere"));
        *manager.before_second_gate.lock().unwrap() = Some(Box::new(move || {
            std::fs::rename(&from, &aside).unwrap();
            std::os::unix::fs::symlink(&to, &from).unwrap();
        }));
        let (tx, events) = std::sync::mpsc::channel();
        let sink: Sink = Arc::new(move |e: acp::Envelope| drop(tx.send(e.event)));
        manager.start_as(sink, db, &dir, &id, None, false, None, Some(&shown)).unwrap();
        let errors: Vec<_> = until_exit(&events)
            .into_iter()
            .filter_map(|e| match e {
                acp::CodeEvent::Error { message } => Some(message),
                _ => None,
            })
            .collect();
        assert!(errors.iter().any(|m| m.contains("folder changed while Cursor was starting")), "{errors:?}");
        assert!(!log.exists(), "the agent ran in a folder nobody was shown");
    }

    /// An older Cursor CLI that doesn't know `--trust` gets the terminal step in plain words.
    #[cfg(unix)]
    #[test]
    fn an_older_cursor_cli_is_answered_in_plain_words() {
        let dir = crate::test_support::TestDir::new("pb", "trust-old");
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let script = "#!/bin/sh\necho \"error: unknown option '--trust'\" >&2\nexit 1\n";
        let (db, id) = stand_in_cursor(&dir, script, &project);
        let (tx, events) = std::sync::mpsc::channel();
        let sink: Sink = Arc::new(move |e: acp::Envelope| drop(tx.send(e.event)));
        let folder = trust::resolve(&project).unwrap();
        // Kept: dropping the manager stops the agent before it can fail.
        let manager = CodeManager::default();
        manager.start_as(sink, db, &dir, &id, None, false, None, Some(&folder)).unwrap();
        let message = until_exit(&events)
            .into_iter()
            .find_map(|e| match e {
                acp::CodeEvent::Error { message } => Some(message),
                _ => None,
            })
            .expect("an error");
        assert!(message.contains("Run `cursor-agent` in "), "{message}");
        assert!(!message.contains("unknown option"), "{message}");
    }

    #[test]
    fn replaced_agent_goes_quiet() {
        let m = CodeManager::default();
        let cursor = m.new_generation("s1", || Ok(())).unwrap();
        let other_session = m.new_generation("s2", || Ok(())).unwrap();
        assert!(m.require_current_generation(&cursor).is_ok());
        // Switching agents starts a new one while the old one may still be starting up.
        let claude = m.new_generation("s1", || Ok(())).unwrap();
        assert!(m.require_current_generation(&cursor).is_err());
        assert!(m.require_current_generation(&claude).is_ok());
        assert!(m.require_current_generation(&other_session).is_ok());
    }

    #[tokio::test]
    async fn scheduled_stop_leaves_the_agent_handle_for_the_new_generation() {
        let manager = Arc::new(CodeManager::default());
        let dir = crate::test_support::TestDir::new("pb-code", "scheduled-stop-generation");
        let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
        let sid = db
            .create_code_session(&dir.to_string_lossy(), None, "claude", "default")
            .unwrap()
            .id;
        crate::scheduler::test_open_run(&db, &sid);

        let (mut old, mut commands) = CodeManager::test_agent();
        let (release, wait) = std::sync::mpsc::channel();
        old.thread = std::thread::spawn(move || {
            let _ = wait.recv();
        });
        manager.agents.lock().unwrap().insert(sid.clone(), old);
        let start = {
            let manager = manager.clone();
            let sid = sid.clone();
            let path = dir.to_path_buf();
            tokio::task::spawn_blocking(move || {
                manager.preflight_start_with_generation(Arc::new(|_| {}), &db, &path, &sid, Some(&sid))
            })
        };
        let shutdown = tokio::time::timeout(Duration::from_secs(5), commands.recv()).await;
        assert!(matches!(shutdown.unwrap(), Some(AgentCmd::Shutdown)));

        // Claim a local start while the scheduled start is waiting for the old agent to exit.
        let user = manager.new_generation(&sid, || Ok(())).unwrap();
        release.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();
        let why = result.err().expect("the scheduled start lost its generation");
        assert_eq!(why.to_string(), "worker start cancelled before launch");
        assert!(user.is_current());
        assert!(
            manager.agents.lock().unwrap().contains_key(&sid),
            "only the new generation may remove the old agent's handle"
        );
        assert!(manager.stop_and_wait(&sid, Duration::from_secs(1)));
    }

    #[test]
    fn scheduled_start_emits_restarting_once() {
        let manager = CodeManager::default();
        let dir = crate::test_support::TestDir::new("pb-code", "scheduled-restarting");
        let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
        let sid = db
            .create_code_session(&dir.to_string_lossy(), None, "claude", "default")
            .unwrap()
            .id;
        crate::scheduler::test_open_run(&db, &sid);
        let (started, mut starts) = mpsc::unbounded_channel();
        *manager.test_started.lock().unwrap() = Some(started);
        let (events, received) = std::sync::mpsc::channel();
        let sink: Sink = Arc::new(move |envelope| {
            if matches!(envelope.event, acp::CodeEvent::Restarting {}) {
                events.send(envelope.code_session_id).unwrap();
            }
        });

        manager
            .start_as(sink, db, &dir, &sid, None, false, Some(&sid), None)
            .unwrap();
        assert_eq!(starts.try_recv().unwrap().0, sid);
        assert_eq!(received.try_iter().collect::<Vec<_>>(), vec![sid]);
    }

    /// A stopped agent goes quiet, but the messages that ended with its queue are still reported.
    #[test]
    fn a_stopped_agent_still_reports_its_dropped_queue() {
        let m = CodeManager::default();
        let agent = m.new_generation("s1", || Ok(())).unwrap();
        let dropped = acp::CodeEvent::QueueDropped { entries: Vec::new(), reason: "the agent was stopped".into() };
        let notice = acp::CodeEvent::Notice { message: "late".into() };
        assert!(agent.lets_through(&dropped) && agent.lets_through(&notice));
        m.stop("s1");
        assert!(agent.lets_through(&dropped));
        assert!(!agent.lets_through(&notice));
    }

    #[test]
    fn timed_out_stop_keeps_agent_registered_until_it_exits() {
        let manager = CodeManager::default();
        let (agent_tx, _agent_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || { let _ = release_rx.recv(); });
        manager.agents.lock().unwrap().insert("slow-agent".into(), Agent {
            tx: agent_tx,
            stop_requested: Arc::new(AtomicBool::new(false)),
            thread,
            stopping: false,
            launched_as_worker: false,
            launch_allows: false,
            process_group: Arc::new(AtomicU32::new(0)),
            group_stop_failed: Arc::new(AtomicBool::new(false)),
        });

        assert!(
            !manager
                .stop_and_wait_with_group("slow-agent", std::time::Duration::from_millis(20), None)
                .unwrap()
                .0
        );
        assert!(manager.agents.lock().unwrap().contains_key("slow-agent"));
        assert!(
            !manager
                .stop_and_wait_with_group("slow-agent", std::time::Duration::from_millis(20), None)
                .unwrap()
                .0
        );
        assert!(
            manager.agents.lock().unwrap().contains_key("slow-agent"),
            "retry must still find the old agent"
        );

        release_tx.send(()).unwrap();
        assert!(
            manager
                .stop_and_wait_with_group("slow-agent", std::time::Duration::from_secs(1), None)
                .unwrap()
                .0
        );
        assert!(!manager.agents.lock().unwrap().contains_key("slow-agent"));
    }

    #[test]
    fn unverified_group_stop_stays_poisoned_across_retries() {
        let manager = CodeManager::default();
        let dir = crate::test_support::TestDir::new("pb-code", "unverified-stop");
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        let (agent_tx, _agent_rx) = mpsc::unbounded_channel();
        let thread = std::thread::spawn(|| {});
        manager.agents.lock().unwrap().insert("uncertain-agent".into(), Agent {
            tx: agent_tx,
            stop_requested: Arc::new(AtomicBool::new(false)),
            thread,
            stopping: false,
            launched_as_worker: true,
            launch_allows: false,
            process_group: Arc::new(AtomicU32::new(456)),
            group_stop_failed: Arc::new(AtomicBool::new(true)),
        });
        let sink: Sink = Arc::new(|_| {});
        let first = manager
            .preflight_start_with_generation(sink.clone(), &db, &dir, "uncertain-agent", None)
            .err()
            .unwrap();
        let expected =
            "worker could not be stopped (pid 456); restart Patchbay before trying again";
        assert!(first.to_string().contains(expected), "{first:#}");
        assert!(
            manager
                .agents
                .lock()
                .unwrap()
                .contains_key("uncertain-agent")
        );
        let second = manager
            .preflight_start_with_generation(sink, &db, &dir, "uncertain-agent", None)
            .err()
            .unwrap();
        assert!(
            second.to_string().contains(expected),
            "retry must surface the same recovery instruction: {second:#}"
        );
        assert!(
            manager
                .agents
                .lock()
                .unwrap()
                .contains_key("uncertain-agent")
        );
    }

    #[test]
    fn next_message_starts_agent_after_failed_group_stop_is_confirmed_gone() {
        retry_failed_group_stop(Ok(false));
    }

    #[test]
    fn next_message_refuses_failed_group_stop_while_group_exists() {
        retry_failed_group_stop(Ok(true));
    }

    #[test]
    fn next_message_refuses_failed_group_stop_when_probe_cannot_confirm_exit() {
        retry_failed_group_stop(Err(anyhow!("could not verify process group")));
    }

    #[test]
    fn overlapping_group_rechecks_keep_the_replacement_agent() {
        let manager = CodeManager::default();
        let dir = crate::test_support::TestDir::new("pb-code", "overlapping-group-rechecks");
        let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
        let session = db.create_code_session(&dir.to_string_lossy(), None, "grok", "auto").unwrap();
        let _old_rx = attach_failed_group(&manager, &session.id).0;
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_probe = Mutex::new(Some(release_rx));
        *manager.test_group_exists.lock().unwrap() = Some(Arc::new(move |_| {
            let release = first_probe.lock().unwrap().take();
            if let Some(release) = release {
                entered_tx.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(false)
        }));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        *manager.test_started.lock().unwrap() = Some(started_tx);

        let start = || manager.start(Arc::new(|_| {}), db.clone(), &dir, &session.id, None);
        std::thread::scope(|scope| {
            let first = scope.spawn(&start);
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let second = start();
            release_tx.send(()).unwrap();
            second.unwrap();
            assert!(first.join().unwrap().is_err());
        });
        let (id, mut new_rx) = started_rx.try_recv().unwrap();
        assert_eq!(id, session.id);
        assert!(matches!(started_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert!(matches!(new_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert!(manager.is_running(&id));
    }

    fn retry_failed_group_stop(probe_result: Result<bool>) {
        let manager = CodeManager::default();
        let dir = crate::test_support::TestDir::new("pb-code", "retry-group-stop");
        let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
        let session = db.create_code_session(&dir.to_string_lossy(), None, "grok", "auto").unwrap();
        let (mut old_rx, stop_requested) = attach_failed_group(&manager, &session.id);

        let should_start = matches!(&probe_result, Ok(false));
        let (checked_tx, checked_rx) = std::sync::mpsc::channel();
        let probe_result = Mutex::new(Some(probe_result));
        *manager.test_group_exists.lock().unwrap() = Some(Arc::new(move |pgid| {
            checked_tx.send(pgid).unwrap();
            probe_result.lock().unwrap().take().unwrap()
        }));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        *manager.test_started.lock().unwrap() = Some(started_tx);

        let result = manager.start(Arc::new(|_| {}), db, &dir, &session.id, None);
        if should_start {
            result.unwrap();
            let (id, mut new_rx) = started_rx.try_recv().unwrap();
            assert_eq!(id, session.id);
            manager.send(&id, AgentCmd::Prompt { msg: user_msg("hello"), force: false, reply: None }).unwrap();
            assert!(matches!(new_rx.try_recv(), Ok(AgentCmd::Prompt { .. })));
            assert!(matches!(old_rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)));
        } else {
            assert_eq!(result.unwrap_err().to_string(),
                "agent could not be stopped (pid 456); restart Patchbay before trying again");
            assert!(manager.agents.lock().unwrap().contains_key(&session.id));
            assert!(matches!(old_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
        assert!(!stop_requested.load(Ordering::SeqCst));
        assert!(matches!(started_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(checked_rx.try_recv().unwrap(), 456);
    }

    /// The real check, on a group this test owns.
    #[cfg(unix)]
    #[test]
    fn failed_group_stop_is_rechecked_against_the_real_process_group() {
        use std::os::unix::process::CommandExt;
        let manager = CodeManager::default();
        let dir = crate::test_support::TestDir::new("pb-code", "real-group-recheck");
        let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
        let session = db.create_code_session(&dir.to_string_lossy(), None, "grok", "auto").unwrap();
        let mut child = std::process::Command::new("/bin/sleep").arg("600").process_group(0).spawn().unwrap();
        let _old_rx = attach_failed_group(&manager, &session.id).0;
        manager.agents.lock().unwrap()[&session.id].process_group.store(child.id(), Ordering::SeqCst);
        *manager.test_group_exists.lock().unwrap() = Some(Arc::new(acp::agent_group_exists));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        *manager.test_started.lock().unwrap() = Some(started_tx);
        let start = || manager.start(Arc::new(|_| {}), db.clone(), &dir, &session.id, None);

        let refused = start();
        let survived = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(refused.unwrap_err().to_string().contains("restart Patchbay before trying again"));
        assert!(survived, "the recheck must not signal the group");
        assert!(started_rx.try_recv().is_err());
        start().unwrap();
        assert_eq!(started_rx.try_recv().unwrap().0, session.id);
    }

    fn attach_failed_group(manager: &CodeManager, id: &str) -> (mpsc::UnboundedReceiver<AgentCmd>, Arc<AtomicBool>) {
        let (mut agent, rx) = CodeManager::test_agent();
        let stop_requested = agent.stop_requested.clone();
        agent.stopping = true;
        agent.process_group.store(456, Ordering::SeqCst);
        agent.group_stop_failed.store(true, Ordering::SeqCst);
        while !agent.thread.is_finished() {
            std::thread::yield_now();
        }
        manager.agents.lock().unwrap().insert(id.into(), agent);
        (rx, stop_requested)
    }

    #[cfg(unix)]
    #[test]
    fn stop_all_kills_two_agent_groups_with_one_shutdown_path() {
        use std::os::unix::process::CommandExt;
        let manager = CodeManager::default();
        let mut children = Vec::new();
        for id in ["shutdown-one", "shutdown-two"] {
            let mut child = std::process::Command::new("/bin/sh").args(["-c", "sleep 600 & wait"]).process_group(0).spawn().unwrap();
            let pgid = child.id();
            let (tx, _rx) = mpsc::unbounded_channel();
            let thread = std::thread::spawn(|| {});
            manager.agents.lock().unwrap().insert(id.into(), Agent {
                tx, stop_requested: Arc::new(AtomicBool::new(false)), thread, stopping: false, launched_as_worker: true, launch_allows: false,
                process_group: Arc::new(AtomicU32::new(pgid)),
                group_stop_failed: Arc::new(AtomicBool::new(false)),
            });
            children.push((pgid, child));
        }
        manager.stop_all();
        let mut live_groups = Vec::new();
        for (pgid, child) in &mut children {
            let live = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(crate::code::acp::agent_group_has_live_members(*pgid)).unwrap();
            if live { live_groups.push(*pgid); unsafe { libc::kill(-(*pgid as i32), libc::SIGKILL); } }
            let _ = child.wait();
        }
        assert!(live_groups.is_empty(), "daemon shutdown left process groups alive: {live_groups:?}");
    }

    fn fake_agent(manager: &CodeManager, id: &str) -> mpsc::UnboundedReceiver<AgentCmd> {
        let (tx, rx) = mpsc::unbounded_channel();
        manager.agents.lock().unwrap().insert(id.into(), Agent {
            tx,
            stop_requested: Arc::new(AtomicBool::new(false)),
            thread: std::thread::spawn(|| {}),
            stopping: false,
            launched_as_worker: false,
            launch_allows: false,
            process_group: Arc::new(AtomicU32::new(0)),
            group_stop_failed: Arc::new(AtomicBool::new(false)),
        });
        rx
    }

    /// A tool-approval card open for `id`, as an agent's `session/request_permission` leaves it.
    fn open_card(manager: &CodeManager, id: &str) {
        let (tx, _rx) = oneshot::channel();
        manager.pending.lock().unwrap().insert(
            "card".into(),
            acp::PendingPermission { session_id: id.into(), target_session_id: None, local_human_only: false, offered: vec![], tx },
        );
    }

    fn user_msg(text: &str) -> acp::UserMessage {
        acp::UserMessage {
            id: "m".into(),
            blocks: vec![serde_json::json!({ "type": "text", "text": text })],
            text: text.into(),
            origin: "user".into(),
            attachments: serde_json::Value::Null,
        }
    }

    /// The text blocks of the next prompt the agent was handed.
    fn next_prompt_blocks(rx: &mut mpsc::UnboundedReceiver<AgentCmd>) -> Vec<String> {
        loop {
            match rx.try_recv().expect("a prompt was sent") {
                AgentCmd::Prompt { msg, .. } => {
                    return msg.blocks.iter().map(|b| b["text"].as_str().unwrap_or_default().to_owned()).collect();
                }
                _ => continue,
            }
        }
    }

    fn assert_told(blocks: &[String], because: &str) {
        assert_eq!(blocks.len(), 2, "the message, then the reminder: {blocks:?}");
        assert_eq!(blocks[0], "carry on", "the message stays first: an agent previews a prompt by its first text");
        assert!(blocks[1].starts_with("<system-reminder>\nPatchbay cancelled your last tool call because "), "{blocks:?}");
        assert!(blocks[1].contains(because), "reason {because:?} missing: {blocks:?}");
        assert!(blocks[1].contains("the user did not reject it. Retry it if still needed.\n</system-reminder>"), "{blocks:?}");
    }

    #[test]
    fn a_plan_limit_stop_with_a_card_open_reminds_the_next_prompt_once() {
        let m = CodeManager::default();
        let mut rx = fake_agent(&m, "s");
        open_card(&m, "s");
        m.cancel_for_limit("s", "the 5-hour usage limit was reached (99%); it resets in 3h 48m", Some(1_800_000_000)).unwrap();
        assert!(matches!(rx.try_recv(), Ok(AgentCmd::Cancel)));
        let sender = m.cancel_notes.take_for_senders("s").expect("the senders are told too");
        assert_eq!((sender.kind, sender.resets_at), ("usage_limit_stop", Some(1_800_000_000)));
        m.send("s", AgentCmd::Prompt { msg: user_msg("carry on"), force: false, reply: None }).unwrap();
        assert_told(&next_prompt_blocks(&mut rx), "usage limit was reached (99%); it resets in 3h 48m");
        m.send("s", AgentCmd::Prompt { msg: user_msg("again"), force: false, reply: None }).unwrap();
        assert_eq!(next_prompt_blocks(&mut rx), ["again"], "used once, then cleared");
    }

    #[test]
    fn a_send_now_with_a_card_open_reminds_that_message() {
        let m = CodeManager::default();
        let mut rx = fake_agent(&m, "s");
        open_card(&m, "s");
        m.send("s", AgentCmd::Prompt { msg: user_msg("carry on"), force: true, reply: None }).unwrap();
        assert_told(&next_prompt_blocks(&mut rx), "Send now");
        assert_eq!(m.cancel_notes.take_for_senders("s").map(|n| n.kind), Some("send_now"));
    }

    #[test]
    fn a_user_stop_with_a_card_open_leaves_no_note() {
        let m = CodeManager::default();
        let mut rx = fake_agent(&m, "s");
        open_card(&m, "s");
        m.send("s", AgentCmd::Cancel).unwrap();
        assert!(matches!(rx.try_recv(), Ok(AgentCmd::Cancel)));
        m.send("s", AgentCmd::Prompt { msg: user_msg("carry on"), force: false, reply: None }).unwrap();
        assert_eq!(next_prompt_blocks(&mut rx), ["carry on"], "the agent is not told to retry a call the user stopped");
        assert!(m.cancel_notes.take_for_senders("s").is_none(), "a user Stop is not a failure for the senders");
    }

    #[test]
    fn a_shutdown_with_a_card_open_leaves_the_note_for_the_restarted_agent() {
        let m = CodeManager::default();
        let _rx = fake_agent(&m, "s");
        open_card(&m, "s");
        m.stop("s");
        // The agent is gone; the manager outlives it, so the next agent's first prompt carries the line.
        let mut rx = fake_agent(&m, "s");
        m.send("s", AgentCmd::Prompt { msg: user_msg("carry on"), force: false, reply: None }).unwrap();
        assert_told(&next_prompt_blocks(&mut rx), "the session was stopped");
        assert_eq!(m.cancel_notes.take_for_senders("s").map(|n| n.kind), Some("shutdown"));
    }

    /// No card, no tool call cancelled: the agent is not told it lost one. A guard stop still tells
    /// the senders, because their message's turn was cut short.
    #[test]
    fn without_a_card_the_agent_is_not_told_but_a_guard_stop_still_tells_the_senders() {
        let m = CodeManager::default();
        let mut rx = fake_agent(&m, "s");
        m.send("s", AgentCmd::Cancel).unwrap();
        m.send("s", AgentCmd::Prompt { msg: user_msg("carry on"), force: true, reply: None }).unwrap();
        assert_eq!(next_prompt_blocks(&mut rx), ["carry on"]);
        assert!(m.cancel_notes.take_for_senders("s").is_none());
        m.cancel_for_limit("s", "the 5-hour usage limit was reached (99%); it resets in 1h", None).unwrap();
        m.send("s", AgentCmd::Prompt { msg: user_msg("carry on"), force: false, reply: None }).unwrap();
        assert_eq!(next_prompt_blocks(&mut rx), ["carry on"]);
        assert_eq!(m.cancel_notes.take_for_senders("s").map(|n| n.kind), Some("usage_limit_stop"));
    }

    /// A restart confirmation is a human-only synthetic card, not a tool call.
    #[test]
    fn a_human_only_confirmation_is_not_a_tool_card() {
        let m = CodeManager::default();
        let _rx = fake_agent(&m, "s");
        let (tx, _r) = oneshot::channel();
        m.pending.lock().unwrap().insert(
            "c".into(),
            acp::PendingPermission { session_id: "s".into(), target_session_id: None, local_human_only: true, offered: vec![], tx },
        );
        assert!(!m.has_open_card("s"));
    }

    fn insert_pending(m: &CodeManager, id: &str, offered: &[&str]) -> oneshot::Receiver<Option<String>> {
        let (tx, rx) = oneshot::channel();
        m.pending.lock().unwrap().insert(
            id.to_owned(),
            PendingPermission {
                session_id: "w1".into(),
                target_session_id: None,
                local_human_only: false,
                offered: offered.iter().map(|s| (*s).to_owned()).collect(),
                tx,
            },
        );
        rx
    }

    /// P5(a): stripped persistent optionId => Err + still pending.
    #[test]
    fn stripped_option_id_is_refused_and_stays_pending() {
        let m = CodeManager::default();
        let mut rx = insert_pending(&m, "r1", &["allow_once", "cancel"]);
        let err = m
            .respond_permission("r1", Some("accept_execpolicy_amendment".into()), "w1", Answerer::Local)
            .expect_err("stripped id must Err");
        assert!(
            err.to_string().contains("option not offered for this request"),
            "{err}"
        );
        assert!(m.pending.lock().unwrap().contains_key("r1"), "must stay pending");
        assert!(rx.try_recv().is_err(), "nothing forwarded to the agent waiter");
    }

    /// P5(b): after a refused stripped id, allow_once completes once.
    #[tokio::test]
    async fn allow_once_after_refused_stripped_id_delivers_once() {
        let m = CodeManager::default();
        let rx = insert_pending(&m, "r1", &["allow_once", "cancel"]);
        m.respond_permission("r1", Some("accept_execpolicy_amendment".into()), "w1", Answerer::Local)
            .expect_err("stripped");
        assert!(m.pending.lock().unwrap().contains_key("r1"));
        m.respond_permission("r1", Some("allow_once".into()), "w1", Answerer::Local).unwrap();
        assert!(!m.pending.lock().unwrap().contains_key("r1"));
        assert_eq!(rx.await.unwrap(), Some("allow_once".into()));
    }

    /// P5(c): unknown garbage optionId => Err + still pending.
    #[test]
    fn unknown_garbage_option_id_is_refused_and_stays_pending() {
        let m = CodeManager::default();
        let _rx = insert_pending(&m, "r1", &["allow_once", "cancel"]);
        let err = m
            .respond_permission("r1", Some("not-a-real-option".into()), "w1", Answerer::Local)
            .expect_err("garbage id must Err");
        assert!(err.to_string().contains("option not offered for this request: not-a-real-option"));
        assert!(m.pending.lock().unwrap().contains_key("r1"));
    }

    /// P5(d): refusing a stripped id does not touch Patchbay's Always (permission_rules) store.
    #[test]
    fn refused_stripped_id_does_not_write_permission_rules() {
        let dir = crate::test_support::TestDir::new("pb", "p5-rules");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("t.db")).unwrap();
        assert!(db.list_permission_rules().unwrap().is_empty());
        let m = CodeManager::default();
        let _rx = insert_pending(&m, "r1", &["allow_once", "cancel"]);
        m.respond_permission("r1", Some("accept_execpolicy_amendment".into()), "w1", Answerer::Local)
            .expect_err("stripped");
        m.respond_permission("r1", Some("allow_always".into()), "w1", Answerer::Local)
            .expect_err("allow_always stripped");
        assert!(
            db.list_permission_rules().unwrap().is_empty(),
            "Patchbay Always rule store must stay unchanged"
        );
        assert!(m.pending.lock().unwrap().contains_key("r1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// pb-20261202-20: the local-human-only refusal for the mesh is made INSIDE `respond_permission`, under
    /// the lock that reads and removes the entry. Mesh answers racing one local answer never win: the
    /// agent hears the local human's option, not the mesh's.
    #[test]
    fn a_local_human_confirmation_is_never_answered_by_the_mesh() {
        let m = Arc::new(CodeManager::default());
        let (tx, mut rx) = oneshot::channel();
        m.pending.lock().unwrap().insert(
            "h".into(),
            PendingPermission { session_id: "s".into(), target_session_id: None, local_human_only: true, offered: vec!["mesh".into(), "local".into()], tx },
        );
        let err = m.respond_permission("h", Some("mesh".into()), "s", Answerer::Mesh).unwrap_err();
        assert!(err.to_string().contains("answered on its local host"), "{err}");
        assert!(m.pending.lock().unwrap().contains_key("h") && rx.try_recv().is_err(), "a refusal leaves it pending");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Two racers that nap between tries: a spinning crowd would starve the timing-sensitive tests beside it.
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let (m, stop) = (m.clone(), stop.clone());
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = m.respond_permission("h", Some("mesh".into()), "s", Answerer::Mesh);
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                })
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(30));
        m.respond_permission("h", Some("local".into()), "s", Answerer::Local).unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        racers.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(rx.try_recv().unwrap(), Some("local".to_owned()), "a mesh answer got through");
    }

    /// pb-20261202-19: a question card answers only for its own session, for every caller.
    #[test]
    fn a_question_answer_for_another_session_leaves_the_card_open() {
        let m = CodeManager::default();
        let (tx, mut rx) = oneshot::channel();
        m.questions.lock().unwrap().insert("q".into(), ("owner".into(), tx));
        let err = m.respond_question("q", serde_json::json!([]), "other").unwrap_err();
        assert!(err.to_string().contains("session does not own this question"), "{err}");
        assert!(m.questions.lock().unwrap().contains_key("q") && rx.try_recv().is_err());
        m.respond_question("q", serde_json::json!([]), "owner").unwrap();
        assert!(rx.try_recv().is_ok());
    }

    /// G3: wrong session id => Err + still pending.
    #[test]
    fn respond_permission_wrong_session_stays_pending() {
        let m = CodeManager::default();
        let _rx = insert_pending(&m, "r1", &["allow_once", "cancel"]);
        let err = m
            .respond_permission("r1", Some("allow_once".into()), "other-session", Answerer::Local)
            .expect_err("wrong session");
        assert!(err.to_string().contains("session does not own this permission request"));
        assert!(m.pending.lock().unwrap().contains_key("r1"));
    }
}
