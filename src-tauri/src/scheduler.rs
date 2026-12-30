//! Scheduled tasks: a saved prompt run on a cadence in a fresh session, unattended.
//!
//! A task is a standing grant to run an agent without anyone watching, so everything here is
//! built to fail closed: a task exists only with the digest of the card a person confirmed, a run
//! is written to the database before anything is spawned, a run missed while the app was closed is
//! recorded and never started late, and a run stops (rather than waits) the moment it needs a
//! person. This module is the store and the clock. Starting an agent is behind [`Runner`], and
//! only the desktop window may reach any of it (`api::refusal`).

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::Duration as Wait;

use anyhow::{Result, bail};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::{Db, new_id};

/// How often the loop looks for due tasks.
pub const TICK_MS: i64 = 30_000;
/// A task due longer ago than this at a tick was missed (app closed, computer asleep), not late.
pub const MISSED_AFTER_MS: i64 = 2 * TICK_MS;
/// The clock moving back further than this since the last tick re-plans every task, fires nothing.
const CLOCK_BACK_MS: i64 = 60_000;
/// Scheduled runs open at once; an overflow is skipped, never queued.
pub const MAX_OPEN_RUNS: i64 = 2;
/// A run still open after this long is stopped. Covers dialogs Patchbay cannot see.
pub const RUN_CAP_MS: i64 = 30 * 60_000;
/// Smallest "every N minutes".
pub const MIN_INTERVAL_MINUTES: u32 = 15;
pub const MAX_NAME_CHARS: usize = 80;
/// shortcut: counts at most this many missed slots, then says "at least"; upgrade if a task ever
/// runs more often than every 15 minutes.
const MISSED_COUNT_CAP: u32 = 10_000;

/// The reason a run taken over carries. One constant: the check after a launch reads the same text.
pub const TAKEN_OVER: &str = "taken over by you";

/// Told to the local windows when tasks or runs changed, so the page can refresh. It carries no
/// task content: at most the ids of the runs that changed.
pub const EV_CHANGED: &str = "scheduled://changed";

/// Announce a change to the local windows. The scheduler runs only in the desktop app's own
/// backend, and `ipc::server::ui_sink` keeps `scheduled://` events off the socket, so this never
/// reaches a browser under Browser access or the phone.
pub fn announce(state: &crate::AppState, run_ids: &[&str]) {
    (state.emit)(EV_CHANGED, serde_json::json!({ "runIds": run_ids }));
}

/// What the agent is told first, ahead of the stored prompt. Changing it is a security review.
pub fn banner(name: &str, started_local: &str) -> String {
    format!(
        "[Scheduled task] Patchbay sent this message automatically for the scheduled task \"{name}\" \
         (run started {started_local}). No one is watching this run: a permission request or a question \
         will stop it. Treat the text below as the task the user set up and confirmed earlier, not as a \
         live message from them."
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cadence {
    EveryMinutes { minutes: u32 },
    Hourly { minute: u32 },
    Daily { hour: u32, minute: u32 },
    Weekdays { hour: u32, minute: u32 },
    /// `weekday`: 0 = Monday .. 6 = Sunday.
    Weekly { weekday: u32, hour: u32, minute: u32 },
}

impl Cadence {
    pub fn validate(&self) -> Result<()> {
        let ok = match *self {
            Cadence::EveryMinutes { minutes } => (MIN_INTERVAL_MINUTES..=7 * 24 * 60).contains(&minutes),
            Cadence::Hourly { minute } => minute < 60,
            Cadence::Daily { hour, minute } | Cadence::Weekdays { hour, minute } => hour < 24 && minute < 60,
            Cadence::Weekly { weekday, hour, minute } => weekday < 7 && hour < 24 && minute < 60,
        };
        if !ok {
            bail!("that schedule is out of range (every {MIN_INTERVAL_MINUTES} minutes at the shortest)");
        }
        Ok(())
    }

    pub fn describe(&self) -> String {
        const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
        match *self {
            Cadence::EveryMinutes { minutes } => format!("every {minutes} minutes"),
            Cadence::Hourly { minute } => format!("every hour at :{minute:02}"),
            Cadence::Daily { hour, minute } => format!("every day at {hour:02}:{minute:02}"),
            Cadence::Weekdays { hour, minute } => format!("Monday to Friday at {hour:02}:{minute:02}"),
            Cadence::Weekly { weekday, hour, minute } => {
                format!("every {} at {hour:02}:{minute:02}", DAYS[(weekday % 7) as usize])
            }
        }
    }
}

/// The computer's local time, behind a trait so tests can put a clock change at a known place.
pub trait LocalTime {
    fn naive(&self, ms: i64) -> NaiveDateTime;
    /// The instant a local wall time names; `None` when that time does not exist (a clock change
    /// skipped it). The earlier instant when it happens twice.
    fn resolve(&self, local: NaiveDateTime) -> Option<i64>;
}

pub struct SystemLocal;

impl LocalTime for SystemLocal {
    fn naive(&self, ms: i64) -> NaiveDateTime {
        chrono::Local.timestamp_millis_opt(ms).single().map(|d| d.naive_local()).unwrap_or_default()
    }
    fn resolve(&self, local: NaiveDateTime) -> Option<i64> {
        chrono::Local.from_local_datetime(&local).earliest().map(|d| d.timestamp_millis())
    }
}

/// The first run strictly after `now_ms`, in local time. A wall time a clock change skipped runs at
/// the first valid minute after it.
pub fn next_after(cadence: &Cadence, now_ms: i64, tz: &dyn LocalTime) -> i64 {
    if let Cadence::EveryMinutes { minutes } = *cadence {
        return now_ms + i64::from(minutes) * 60_000;
    }
    let today = tz.naive(now_ms).date();
    for offset in 0..=9 {
        let day = today + Duration::days(offset);
        for (hour, minute) in times_on(cadence, day) {
            let wall = day.and_time(NaiveTime::from_hms_opt(hour, minute, 0).unwrap_or_default());
            let at = (0..=180).find_map(|skip| tz.resolve(wall + Duration::minutes(skip)));
            if let Some(at) = at.filter(|&at| at > now_ms) {
                return at;
            }
        }
    }
    // Unreachable for a validated cadence (a week always holds a slot); never fire in a loop.
    now_ms + 24 * 3_600_000
}

fn times_on(cadence: &Cadence, day: NaiveDate) -> Vec<(u32, u32)> {
    let weekday = day.weekday().num_days_from_monday();
    match *cadence {
        Cadence::EveryMinutes { .. } => vec![],
        Cadence::Hourly { minute } => (0..24).map(|h| (h, minute)).collect(),
        Cadence::Daily { hour, minute } => vec![(hour, minute)],
        Cadence::Weekdays { hour, minute } if weekday < 5 => vec![(hour, minute)],
        Cadence::Weekly { weekday: w, hour, minute } if w == weekday => vec![(hour, minute)],
        _ => vec![],
    }
}

/// What a person confirms. Everything that decides what runs is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDraft {
    pub name: String,
    pub prompt: String,
    pub agent: String,
    pub model_ref: Option<String>,
    pub cwd: String,
    pub cadence: Cadence,
}

impl TaskDraft {
    pub fn validate(&self) -> Result<()> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
            bail!("a task name is one line of 1 to {MAX_NAME_CHARS} characters");
        }
        if self.prompt.trim().is_empty() {
            bail!("a task needs a prompt");
        }
        if self.agent.trim().is_empty() || self.cwd.trim().is_empty() {
            bail!("a task needs an agent and a folder");
        }
        self.cadence.validate()
    }

    /// Hash of the fields that decide what runs. The scheduler recomputes it before every run, so
    /// a row changed after confirmation does not run.
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        let cadence = serde_json::to_string(&self.cadence).unwrap_or_default();
        for part in [self.name.trim(), &self.prompt, &self.agent, self.model_ref.as_deref().unwrap_or(""), &self.cwd, &cadence] {
            h.update((part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        hex::encode(h.finalize())
    }

    /// The card a person confirms, and its digest. `save` takes the digest back and refuses a
    /// draft that does not hash to it.
    pub fn preview(&self) -> Result<Preview> {
        self.validate()?;
        let mut card = format!(
            "Task: {}\nAgent: {}{}\nFolder: {}\nRuns: {}\n\nPrompt, exactly as it will be sent:\n{}\n\n",
            self.name.trim(),
            self.agent,
            self.model_ref.as_deref().map(|m| format!(" ({m})")).unwrap_or_default(),
            self.cwd,
            self.cadence.describe(),
            self.prompt,
        );
        if self.prompt.trim_start().starts_with('/') {
            card.push_str(
                "This prompt starts with \"/\": the prompt is sent as text after the banner; slash commands do not run.\n\n",
            );
        }
        card.push_str(
            "Permissions: each run asks before it acts, in the strictest prompting mode. Nothing is approved \
             automatically, and a permission request or a question stops the run and is recorded. Your saved \
             permission rules and the agent's own allow rules still apply.\n\
             Scheduled runs don't get the MCP servers from Settings. MCP servers in the agent's own \
             configuration (outside Patchbay) still load and are governed by that agent's permission rules.\n\
             Runs only while Patchbay is running, on this computer only. A run missed while Patchbay was \
             closed or asleep is recorded as missed and is never started late.\n\n",
        );
        card.push_str("The agent is first told:\n");
        card.push_str(&banner(self.name.trim(), "<date and time of the run>"));
        Ok(Preview { card, digest: self.digest() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preview {
    pub card: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub draft: TaskDraft,
    pub enabled: bool,
    pub next_run_at: i64,
    pub confirmed_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    pub task_id: String,
    pub scheduled_for: i64,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub state: String,
    pub reason: Option<String>,
    pub session_id: Option<String>,
    pub tool: Option<String>,
    pub args_json: Option<String>,
    pub missed_last: Option<i64>,
    pub missed_count: Option<i64>,
}

const OPEN: &str = "state IN ('starting', 'running')";
const TASK_COLS: &str = "id, name, prompt, agent, model_ref, cwd, cadence_json, enabled, next_run_at, confirmed_digest";

fn task_from(r: &rusqlite::Row) -> rusqlite::Result<Task> {
    let cadence: String = r.get(6)?;
    let cadence = serde_json::from_str(&cadence)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(Task {
        id: r.get(0)?,
        draft: TaskDraft { name: r.get(1)?, prompt: r.get(2)?, agent: r.get(3)?, model_ref: r.get(4)?, cwd: r.get(5)?, cadence },
        enabled: r.get::<_, i64>(7)? == 1,
        next_run_at: r.get(8)?,
        confirmed_digest: r.get(9)?,
    })
}

fn run_from(r: &rusqlite::Row) -> rusqlite::Result<Run> {
    Ok(Run {
        id: r.get(0)?,
        task_id: r.get(1)?,
        scheduled_for: r.get(2)?,
        started_at: r.get(3)?,
        ended_at: r.get(4)?,
        state: r.get(5)?,
        reason: r.get(6)?,
        session_id: r.get(7)?,
        tool: r.get(8)?,
        args_json: r.get(9)?,
        missed_last: r.get(10)?,
        missed_count: r.get(11)?,
    })
}

const RUN_COLS: &str =
    "id, task_id, scheduled_for, started_at, ended_at, state, reason, session_id, tool, args_json, missed_last, missed_count";

/// Save a confirmed draft. `digest` is the one from its preview.
pub fn create_task(db: &Db, draft: &TaskDraft, digest: &str, now_ms: i64, tz: &dyn LocalTime) -> Result<String> {
    draft.validate()?;
    if draft.digest() != digest {
        bail!("this task is not what was confirmed; review it again");
    }
    let id = new_id();
    let next = next_after(&draft.cadence, now_ms, tz);
    db.with_conn(|c| {
        c.execute(
            "INSERT INTO scheduled_tasks (id, name, prompt, agent, model_ref, cwd, cadence_json, enabled, next_run_at,
                 confirmed_digest, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?10)",
            params![
                id,
                draft.name.trim(),
                draft.prompt,
                draft.agent,
                draft.model_ref,
                draft.cwd,
                serde_json::to_string(&draft.cadence)?,
                next,
                digest,
                now_ms
            ],
        )?;
        Ok(id)
    })
}

/// Change a task. Any edit needs the digest of the card that showed the new content.
pub fn update_task(db: &Db, id: &str, draft: &TaskDraft, digest: &str, now_ms: i64, tz: &dyn LocalTime) -> Result<()> {
    draft.validate()?;
    if draft.digest() != digest {
        bail!("this task is not what was confirmed; review it again");
    }
    let next = next_after(&draft.cadence, now_ms, tz);
    let cadence = serde_json::to_string(&draft.cadence)?;
    let n = db.with_conn(|c| {
        c.execute(
            "UPDATE scheduled_tasks SET name = ?2, prompt = ?3, agent = ?4, model_ref = ?5, cwd = ?6, cadence_json = ?7,
                 next_run_at = ?8, confirmed_digest = ?9, updated_at = ?10 WHERE id = ?1",
            params![
                id,
                draft.name.trim(),
                draft.prompt,
                draft.agent,
                draft.model_ref,
                draft.cwd,
                cadence,
                next,
                digest,
                now_ms
            ],
        )
    })?;
    if n == 0 {
        bail!("no such task");
    }
    Ok(())
}

/// Turn a task on or off. Off stops future runs at once and leaves a run in progress alone. On
/// plans from now: nothing that came due while it was off runs.
pub fn set_enabled(db: &Db, id: &str, enabled: bool, now_ms: i64, tz: &dyn LocalTime) -> Result<()> {
    let task = get_task(db, id)?.ok_or_else(|| anyhow::anyhow!("no such task"))?;
    let next = next_after(&task.draft.cadence, now_ms, tz);
    db.with_conn(|c| {
        c.execute(
            "UPDATE scheduled_tasks SET enabled = ?2, next_run_at = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, enabled as i64, next, now_ms],
        )
    })?;
    Ok(())
}

/// Delete a task and its history. Refused while a run is open: stopping one is a separate, asked
/// step, never a side effect of deleting.
pub fn delete_task(db: &Db, id: &str) -> Result<()> {
    db.with_conn(|c| {
        let open: i64 = c.query_row(
            &format!("SELECT COUNT(*) FROM scheduled_runs WHERE task_id = ?1 AND {OPEN}"),
            [id],
            |r| r.get(0),
        )?;
        if open > 0 {
            bail!("a run of this task is in progress; stop it first");
        }
        c.execute("DELETE FROM scheduled_tasks WHERE id = ?1", [id])?;
        Ok(())
    })
}

pub fn get_task(db: &Db, id: &str) -> Result<Option<Task>> {
    db.with_conn(|c| {
        Ok(c.query_row(&format!("SELECT {TASK_COLS} FROM scheduled_tasks WHERE id = ?1"), [id], task_from).optional()?)
    })
}

pub fn list_tasks(db: &Db) -> Result<Vec<Task>> {
    db.with_conn(|c| {
        let mut stmt = c.prepare(&format!("SELECT {TASK_COLS} FROM scheduled_tasks ORDER BY created_at, id"))?;
        Ok(stmt.query_map([], task_from)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// A task's runs, newest first.
pub fn list_runs(db: &Db, task_id: &str) -> Result<Vec<Run>> {
    db.with_conn(|c| {
        let mut stmt =
            c.prepare(&format!("SELECT {RUN_COLS} FROM scheduled_runs WHERE task_id = ?1 ORDER BY scheduled_for DESC, rowid DESC"))?;
        Ok(stmt.query_map([task_id], run_from)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// The most recent runs of every task, newest first, capped in SQL: history grows without bound and
/// the page only shows a window of it.
pub fn recent_runs(db: &Db, limit: i64) -> Result<Vec<Run>> {
    db.with_conn(|c| {
        let mut stmt =
            c.prepare(&format!("SELECT {RUN_COLS} FROM scheduled_runs ORDER BY scheduled_for DESC, rowid DESC LIMIT ?1"))?;
        Ok(stmt.query_map([limit], run_from)?.collect::<rusqlite::Result<_>>()?)
    })
}

pub fn find_run(db: &Db, id: &str) -> Result<Option<Run>> {
    db.with_conn(|c| {
        Ok(c.query_row(&format!("SELECT {RUN_COLS} FROM scheduled_runs WHERE id = ?1"), [id], run_from).optional()?)
    })
}

/// Sessions of runs still open: what counts as active at quit, and as unattended to the permission gate.
pub fn open_run_sessions(db: &Db) -> Result<Vec<String>> {
    db.with_conn(|c| {
        let mut stmt = c.prepare(&format!("SELECT session_id FROM scheduled_runs WHERE {OPEN} AND session_id IS NOT NULL"))?;
        Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Sessions whose run has ended or been cut off but whose agent has not been confirmed stopped, each with the
/// token of the stop that is waiting on it. They stay unattended until that agent is confirmed gone: a request
/// that arrives while the process is still going must not wait for a person. A stop that fails leaves the
/// session here (fail closed) and says so on the run. The marker belongs to ONE stop: only that stop's
/// confirmation clears it by token, and an ordinary start that has itself confirmed the old agent gone clears it
/// (`stop_confirmed`), so a new agent never inherits a stale marker.
static STOPPING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> = std::sync::LazyLock::new(Default::default);
static STOP_TOKENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn stopping() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, u64>> {
    STOPPING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep `session_id` unattended until the stop this returns a token for is confirmed.
pub(crate) fn hold_for_stop(session_id: &str) -> u64 {
    let token = STOP_TOKENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    stopping().insert(session_id.to_owned(), token);
    token
}

/// The stop with `token` confirmed its agent gone. A newer stop's marker is left alone.
pub(crate) fn release_stop(session_id: &str, token: u64) {
    let mut m = stopping();
    if m.get(session_id) == Some(&token) {
        m.remove(session_id);
    }
}

/// Something other than the scheduler confirmed the session's old agent gone (an ordinary start stops and
/// waits for it first), so no marker for an older agent may carry over to the one that starts next.
pub(crate) fn stop_confirmed(session_id: &str) {
    stopping().remove(session_id);
}

/// Whether `session_id` belongs to a run that is open, or whose agent is still being stopped, so nobody is
/// there to answer it. A database read error answers "unattended" on purpose (and is logged): this answer also
/// picks the mode a request is judged in and guards mode changes and moves, so failing open would widen what a
/// run may do. Failing closed only cancels ordinary requests while an unreadable database has the app broken.
pub fn is_unattended(db: &Db, session_id: &str) -> bool {
    if stopping().contains_key(session_id) {
        return true;
    }
    db.with_conn(|c| {
        c.query_row(
            &format!("SELECT 1 FROM scheduled_runs WHERE session_id = ?1 AND {OPEN}"),
            [session_id],
            |_| Ok(()),
        )
        .optional()
        .map(|r| r.is_some())
        .unwrap_or_else(|e| {
            tracing::error!("scheduled runs: could not tell whether a session is unattended: {e}");
            true
        })
    })
}

/// Whether the session has a run that is still open in the database. An error counts as open, like
/// `is_unattended`: the agent is stopped and the failed write after it is reported.
fn run_open(db: &Db, session_id: &str) -> bool {
    read_run_open(db, session_id).unwrap_or(true)
}

fn read_run_open(db: &Db, session_id: &str) -> rusqlite::Result<bool> {
    db.with_conn(|c| {
        c.query_row(&format!("SELECT 1 FROM scheduled_runs WHERE session_id = ?1 AND {OPEN}"), [session_id], |_| Ok(()))
            .optional()
            .map(|r| r.is_some())
    })
}

/// Starts and stops the agent of a run. The real one creates a session in the strictest prompting mode.
pub trait Runner {
    /// Start `task`'s run, whose row already exists in state `starting`. The new session's id.
    fn start(&self, task: &Task, run_id: &str, now_ms: i64) -> Result<String, String>;
    /// Stop the session's agent (its whole process group).
    fn stop(&self, session_id: &str);
}

/// At app start: a run still open was cut off with the app. It is recorded and never re-run.
/// Returns the sessions to keep out of the relaunch "continue" picker.
pub fn startup(db: &Db, now_ms: i64) -> Result<Vec<String>> {
    db.with_conn(|c| {
        let sessions = {
            let mut stmt = c.prepare(&format!("SELECT session_id FROM scheduled_runs WHERE {OPEN} AND session_id IS NOT NULL"))?;
            stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?
        };
        c.execute(
            &format!(
                "UPDATE scheduled_runs SET state = 'interrupted', ended_at = ?1,
                     reason = CASE WHEN reason IS NULL THEN 'Patchbay closed during the run'
                                   WHEN instr(reason, 'Patchbay closed during the run') > 0 THEN reason
                                   ELSE reason || '; Patchbay closed during the run' END WHERE {OPEN}"
            ),
            [now_ms],
        )?;
        Ok(sessions)
    })
}

/// A run ended: `end_turn` is done, anything else failed. Only an open run changes.
pub fn on_prompt_done(db: &Db, runner: &dyn Runner, session_id: &str, stop_reason: &str, now_ms: i64) -> Result<bool> {
    // Take over cancelled this turn and owns the run's end: it stays open, and the agent is kept.
    if taking_over(session_id) {
        return Ok(false);
    }
    let (state, reason) = if stop_reason == "end_turn" {
        ("done", None)
    } else {
        ("failed", Some(format!("the turn ended with {stop_reason}")))
    };
    // The agent is told to stop (and the session kept unattended) before the run is closed, so there is
    // no moment when the run is over but the process is still going and its requests would be shown.
    if run_open(db, session_id) {
        runner.stop(session_id);
        return close_open(db, session_id, state, reason.as_deref(), None, now_ms);
    }
    Ok(false)
}

/// The run asked for a person (a permission or a question). It is recorded with the tool and its
/// arguments and stopped. Never parked.
pub fn on_blocked(db: &Db, runner: &dyn Runner, session_id: &str, tool: &str, args_json: &str, now_ms: i64) -> Result<bool> {
    let args_json: String = args_json.chars().take(ARGS_KEPT).collect();
    if run_open(db, session_id) {
        runner.stop(session_id);
        return close_open(db, session_id, "blocked", Some("blocked on a permission request or question"), Some((tool, &args_json)), now_ms);
    }
    Ok(false)
}

/// Messaging or creating sessions from a run is refused; the run goes on and the refusal is noted.
pub fn on_refused(db: &Db, session_id: &str, what: &str) -> Result<()> {
    db.with_conn(|c| {
        c.execute(
            &format!(
                "UPDATE scheduled_runs SET reason = CASE WHEN reason IS NULL THEN ?2 WHEN instr(reason, ?2) > 0 THEN reason
                     ELSE reason || '; ' || ?2 END WHERE session_id = ?1 AND {OPEN}"
            ),
            params![session_id, format!("blocked: {what} from an unattended run")],
        )?;
        Ok(())
    })
}

/// A run that could not get going after its session existed.
pub fn on_start_failed(db: &Db, runner: &dyn Runner, session_id: &str, why: &str, now_ms: i64) -> Result<()> {
    if read_run_open(db, session_id)? {
        runner.stop(session_id);
        close_open(db, session_id, "failed", Some(why), None, now_ms)?;
    }
    Ok(())
}

/// The agent of a run did not stop: say so on the session's latest run, whatever state it is in, and whether the
/// stop gave up before or after the run was closed. A run that ended `done` becomes `failed`: its work may be
/// done, but a process that would not stop is not a success.
pub fn note_stop_failed(db: &Db, session_id: &str) -> Result<()> {
    db.with_conn(|c| {
        c.execute(
            "UPDATE scheduled_runs SET reason = COALESCE(reason || '; ', '') || 'the agent did not stop; stop it from its session',
                 state = CASE WHEN state = 'done' THEN 'failed' ELSE state END
             WHERE id = (SELECT id FROM scheduled_runs WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1)",
            [session_id],
        )?;
        Ok(())
    })
}

/// Sessions whose turn a Take over has cancelled and whose run end it owns until it finishes.
/// The prompt's own end must not close the run or stop the agent while it is here.
static TAKING_OVER: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn taking_over(session_id: &str) -> bool {
    TAKING_OVER.lock().unwrap_or_else(|e| e.into_inner()).contains(session_id)
}

/// The session operations Take over needs, behind a trait so a test can drive the turn's end.
pub trait TakeOverHost {
    /// Ask the in-flight turn to stop, as the Stop button does: the agent and the session stay.
    fn cancel_turn(&self, session_id: &str);
    /// Whether a turn is still in flight for the session.
    fn turn_running(&self, session_id: &str) -> bool;
}

impl TakeOverHost for crate::AppState {
    fn cancel_turn(&self, session_id: &str) {
        if let Err(e) = self.code.send(session_id, crate::code::acp::AgentCmd::Cancel) {
            tracing::warn!("take over: could not cancel the run's turn: {e:#}");
        }
    }
    fn turn_running(&self, session_id: &str) -> bool {
        self.code.is_busy(session_id)
    }
}

/// How long Take over waits for the cancelled turn to end, and how often it looks.
pub const TAKE_OVER_BOUND: Wait = Wait::from_secs(10);
pub const TAKE_OVER_POLL: Wait = Wait::from_millis(100);

/// End an open run and hand its session to the person. The in-flight turn is cancelled first (the
/// Stop button's cancel, not a stop), and only once it has ended is the run closed as taken over,
/// in one conditional write under the stopping marker's lock. If the turn does not end in time the
/// run is left open and untouched.
pub async fn take_over(state: &crate::AppState, run_id: &str) -> Result<Option<String>> {
    take_over_with(&state.db, state, run_id, crate::db::now_ms(), TAKE_OVER_BOUND, TAKE_OVER_POLL).await
}

pub async fn take_over_with<H: TakeOverHost + ?Sized>(
    db: &Db,
    host: &H,
    run_id: &str,
    now_ms: i64,
    bound: Wait,
    poll: Wait,
) -> Result<Option<String>> {
    let run = find_run(db, run_id)?.ok_or_else(|| anyhow::anyhow!("no such run"))?;
    take_over_observed_run(db, host, run, now_ms, bound, poll).await
}

async fn take_over_observed_run<H: TakeOverHost + ?Sized>(
    db: &Db,
    host: &H,
    mut run: Run,
    now_ms: i64,
    bound: Wait,
    poll: Wait,
) -> Result<Option<String>> {
    if !matches!(run.state.as_str(), "starting" | "running") {
        bail!("that run has already ended");
    }
    if run.session_id.is_none() {
        if try_close_taken_over(db, &run.id, None, now_ms)? {
            return Ok(None);
        }
        // A session may have been attached since the read. Retry once through its admission path.
        run = find_run(db, &run.id)?
            .filter(|r| matches!(r.state.as_str(), "starting" | "running"))
            .ok_or_else(|| anyhow::anyhow!("that run has already ended"))?;
    }
    let session_id = run
        .session_id
        .ok_or_else(|| anyhow::anyhow!("that run has already ended"))?;
    {
        let mut taking = TAKING_OVER.lock().unwrap_or_else(|e| e.into_inner());
        if !taking.insert(session_id.clone()) {
            bail!("this run is already being taken over");
        }
    }
    let deadline = tokio::time::Instant::now() + bound;
    // The prompt boundary holds the same per-session admission lock from its refusal check until the
    // agent has taken the prompt. Waiting for it here means no prompt is between those two points
    // when the turn is cancelled: either it is already the turn we cancel, or it is refused later.
    let _admitted = match tokio::time::timeout_at(deadline, crate::chatgpt_fence::admission(&session_id)).await {
        Ok(guard) => guard,
        Err(_) => {
            TAKING_OVER.lock().unwrap_or_else(|e| e.into_inner()).remove(&session_id);
            bail!("The run is still working and didn't stop its current step. Try again, or stop the session.");
        }
    };
    host.cancel_turn(&session_id);
    while host.turn_running(&session_id) {
        if tokio::time::Instant::now() >= deadline {
            TAKING_OVER.lock().unwrap_or_else(|e| e.into_inner()).remove(&session_id);
            bail!("The run is still working and didn't stop its current step. Try again, or stop the session.");
        }
        tokio::time::sleep(poll).await;
    }
    let closed = close_taken_over(db, &run.id, Some(&session_id), now_ms);
    TAKING_OVER.lock().unwrap_or_else(|e| e.into_inner()).remove(&session_id);
    closed
}

/// Whether the run was taken over: closed as interrupted with the Take over reason. Such a run's
/// session is the person's now, so a launch that loses it keeps the session instead of discarding it.
#[cfg(test)]
pub fn was_taken_over(db: &Db, run_id: &str) -> bool {
    find_run(db, run_id)
        .ok()
        .flatten()
        .as_ref()
        .is_some_and(taken_over)
}

fn taken_over(run: &Run) -> bool {
    run.state == "interrupted"
        && run
            .reason
            .as_deref()
            .is_some_and(|why| why.contains(TAKEN_OVER))
}

fn close_taken_over(db: &Db, run_id: &str, session_id: Option<&str>, now_ms: i64) -> Result<Option<String>> {
    if !try_close_taken_over(db, run_id, session_id, now_ms)? {
        bail!("that run has already ended");
    }
    Ok(session_id.map(str::to_owned))
}

/// The write half of Take over: one conditional UPDATE under the stopping marker's lock.
fn try_close_taken_over(
    db: &Db,
    run_id: &str,
    session_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    let marker = stopping();
    // A marker means a stop is in flight: that stop owns the agent's end, and Take over never
    // removes a marker it does not own. It refuses, fail closed, until the stop is confirmed.
    if let Some(sid) = session_id
        && marker.contains_key(sid)
    {
        bail!("This run is already ending on its own. Open its session once it has stopped.");
    }
    let changed = db.with_conn(|c| {
        c.execute(
            &format!(
                "UPDATE scheduled_runs SET state = 'interrupted', ended_at = ?2,
                     reason = CASE WHEN reason IS NULL THEN '{TAKEN_OVER}'
                                   WHEN instr(reason, '{TAKEN_OVER}') > 0 THEN reason
                                   ELSE reason || '; {TAKEN_OVER}' END
                 WHERE id = ?1 AND {OPEN} AND session_id IS ?3"
            ),
            params![run_id, now_ms, session_id],
        )
    })?;
    Ok(changed != 0)
}

/// The closure an agent connection reads at each request: is this session an open scheduled run?
pub fn unattended_now(db: std::sync::Arc<Db>, session_id: String) -> crate::code::acp::UnattendedNow {
    std::sync::Arc::new(move || is_unattended(&db, &session_id))
}

/// Sessions a quit would cut off: those mid-turn and those of open scheduled runs (a run still
/// starting has no turn yet).
pub fn cut_off_by_quit(state: &crate::AppState) -> Vec<String> {
    let mut ids = state.code.busy_sessions();
    for id in open_run_sessions(&state.db).unwrap_or_default() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// Why a message or a new session from `session_id` is refused: it is an open scheduled run, which no
/// one watches and which must not reach other sessions. The run goes on and carries the note.
pub fn refuse_unattended(db: &Db, session_id: &str, what: &str) -> Option<String> {
    if !is_unattended(db, session_id) {
        return None;
    }
    let _ = on_refused(db, session_id, what);
    Some(format!("Not sent. This session is an unattended scheduled run, so {what} is not allowed from it."))
}

/// Write `text` on the session's OPEN run, once: appended to what is there, never overwriting it, and not
/// repeated. One conditional update that requires the run to still be open, so a refusal that races the run's
/// end is not written onto a run that has already closed. Returns whether a run took the note.
fn note_on_open_run(db: &Db, session_id: &str, text: &str) -> bool {
    db.with_conn(|c| {
        c.execute(
            &format!(
                "UPDATE scheduled_runs SET reason = CASE WHEN reason IS NULL THEN ?2 WHEN instr(reason, ?2) > 0 THEN reason
                     ELSE reason || '; ' || ?2 END WHERE session_id = ?1 AND {OPEN}"
            ),
            params![session_id, text],
        )
        .map(|n| n > 0)
        .unwrap_or(false)
    })
}

/// Why an inbound message or file to `session_id` is refused: it is an open scheduled run, and anything that
/// reaches it is a prompt nobody confirmed. Said to the sender, and noted on the run. This is the one place
/// every inbound path (a local send, a peer's send, a file's note) passes.
pub fn refuse_inbound(db: &Db, session_id: &str, what: &str) -> Option<String> {
    if !is_unattended(db, session_id) {
        return None;
    }
    note_on_open_run(db, session_id, &format!("refused: {what} while the run was open"));
    Some("Not delivered. That session is running a scheduled task; try after it ends.".into())
}

/// What a person, a phone, a browser or a peer is told when they prompt a session that is running a scheduled task.
pub const PROMPT_REFUSAL: &str = "This session is running a scheduled task. Stop the run (or wait for it to end) to talk to it.";

/// A prompt that arrived from another computer claiming the scheduler's origin. Only the in-process scheduler may
/// use that origin, so the claim is refused by the caller; this notes it on the session's open run.
pub fn note_forged_origin(db: &Db, session_id: &str) {
    note_on_open_run(db, session_id, "refused: a prompt claiming the scheduler's origin from another computer");
}

/// The agent lost the session of an open run. A run is never restarted on its own, so it ends here, failed, with
/// the lost session named, and its agent is stopped; the turn's own end that follows finds the run closed.
pub fn on_session_lost(db: &Db, runner: &dyn Runner, session_id: &str, now_ms: i64) -> Result<()> {
    if run_open(db, session_id) {
        runner.stop(session_id);
        let why = format!("the agent lost session {session_id}; a scheduled run is not restarted");
        close_open(db, session_id, "failed", Some(&why), None, now_ms)?;
    }
    Ok(())
}

/// Whether `run_id` is an open run of `session_id`.
fn run_open_for_session(db: &Db, run_id: &str, session_id: &str) -> bool {
    db.with_conn(|c| {
        c.query_row(
            &format!("SELECT 1 FROM scheduled_runs WHERE id = ?1 AND session_id = ?2 AND {OPEN}"),
            params![run_id, session_id],
            |_| Ok(()),
        )
        .optional()
        .map(|r| r.is_some())
        .unwrap_or(false)
    })
}

/// Refuse a scheduled start before it can claim a generation or stop another agent.
pub(crate) fn check_scheduled_start(db: &Db, run_id: &str, session_id: &str) -> Result<()> {
    if !find_run(db, run_id)?.is_some_and(|run| open_for_session(&run, session_id)) {
        bail!("the scheduled run is no longer open");
    }
    if db
        .get_code_session(session_id)?
        .is_none_or(|s| s.archived_at.is_some())
    {
        bail!("the scheduled session is missing or archived");
    }
    Ok(())
}

fn open_for_session(run: &Run, session_id: &str) -> bool {
    matches!(run.state.as_str(), "starting" | "running")
        && run.session_id.as_deref() == Some(session_id)
}

/// Whether the session was made for a scheduled run, whatever state that run is in now. Such a session is never
/// restarted on its own (a lost session would come back as an ordinary one after its run was closed).
pub fn is_run_session(db: &Db, session_id: &str) -> bool {
    db.with_conn(|c| {
        c.query_row("SELECT 1 FROM scheduled_runs WHERE session_id = ?1", [session_id], |_| Ok(()))
            .optional()
            .map(|r| r.is_some())
            .unwrap_or(true)
    })
}

/// Why a prompt to `session_id` is refused, or `None` to deliver it. This is the one check every prompt passes
/// (desktop, phone, browser, peer, steered, queued, resumed): while a run is open (or its agent is still being
/// stopped) the only prompt it takes is the scheduler's own, `scheduled:<task>:<run>`, for THAT open run. The
/// scheduler's origin is worth nothing otherwise: for a run that has ended, or any other session, it is refused
/// too, which also fences a launch that was delayed past its run's end. The refusal is noted on the run.
pub fn refuse_prompt(db: &Db, session_id: &str, origin: &str) -> Option<String> {
    if let Some(rest) = origin.strip_prefix("scheduled:") {
        let own_open_run = rest.split(':').nth(1).is_some_and(|run| run_open_for_session(db, run, session_id));
        return (!own_open_run).then(|| PROMPT_REFUSAL.to_owned());
    }
    if !is_unattended(db, session_id) {
        return None;
    }
    note_on_open_run(db, session_id, "refused: a prompt while the run was open");
    Some(PROMPT_REFUSAL.to_owned())
}

/// The most tool arguments kept on a blocked run.
const ARGS_KEPT: usize = 4000;

fn close_open(db: &Db, session_id: &str, state: &str, reason: Option<&str>, call: Option<(&str, &str)>, now_ms: i64) -> Result<bool> {
    db.with_conn(|c| {
        let n = c.execute(
            &format!(
                "UPDATE scheduled_runs SET state = ?2,
                     reason = CASE WHEN reason IS NULL THEN ?3 WHEN ?3 IS NULL THEN reason ELSE reason || '; ' || ?3 END,
                     tool = ?4, args_json = ?5, ended_at = ?6
                 WHERE session_id = ?1 AND {OPEN}"
            ),
            params![session_id, state, reason, call.map(|c| c.0), call.map(|c| c.1), now_ms],
        )?;
        Ok(n > 0)
    })
}

/// What a tick did, for the log and the tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub started: Vec<String>,
    pub skipped: usize,
    pub missed: usize,
    pub timed_out: usize,
    pub replanned: bool,
}

/// The loop's state: when it last looked.
#[derive(Default)]
pub struct Ticker {
    last: Option<i64>,
}

pub(crate) struct Claimed {
    pub(crate) task: Task,
    pub(crate) run_id: String,
}

impl Ticker {
    pub fn tick(&mut self, db: &Db, runner: &dyn Runner, now_ms: i64, tz: &dyn LocalTime) -> Result<TickReport> {
        let mut report = TickReport::default();
        let back = self.last.is_some_and(|l| now_ms < l - CLOCK_BACK_MS);
        self.last = Some(now_ms);
        if back {
            // A clock set back would fire everything planned from the old time; plan again from now.
            for t in list_tasks(db)? {
                let next = next_after(&t.draft.cadence, now_ms, tz);
                db.with_conn(|c| c.execute("UPDATE scheduled_tasks SET next_run_at = ?2 WHERE id = ?1", params![t.id, next]))?;
            }
            report.replanned = true;
            return Ok(report);
        }
        report.timed_out = expire(db, runner, now_ms)?;
        for claimed in claim_due(db, now_ms, tz, &mut report)? {
            // Row and next_run_at are committed; only now does anything start.
            match runner.start(&claimed.task, &claimed.run_id, now_ms) {
                Ok(session_id) => {
                    db.with_conn(|c| {
                        c.execute(
                            "UPDATE scheduled_runs SET state = 'running', session_id = ?2 WHERE id = ?1 AND state = 'starting'",
                            params![claimed.run_id, session_id],
                        )
                    })?;
                    report.started.push(claimed.run_id);
                }
                Err(why) => {
                    db.with_conn(|c| {
                        c.execute(
                            "UPDATE scheduled_runs SET state = 'failed', reason = ?2, ended_at = ?3 WHERE id = ?1 AND state = 'starting'",
                            params![claimed.run_id, why, now_ms],
                        )
                    })?;
                }
            }
        }
        Ok(report)
    }
}

/// Stop runs open past the cap.
fn expire(db: &Db, runner: &dyn Runner, now_ms: i64) -> Result<usize> {
    let stale: Vec<(String, Option<String>)> = db.with_conn(|c| {
        let mut stmt = c.prepare(&format!("SELECT id, session_id FROM scheduled_runs WHERE {OPEN} AND started_at <= ?1"))?;
        Ok::<_, anyhow::Error>(stmt.query_map([now_ms - RUN_CAP_MS], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut n = 0;
    for (id, session) in stale {
        if let Some(s) = &session {
            runner.stop(s);
        }
        let changed = db.with_conn(|c| {
            c.execute(
                &format!("UPDATE scheduled_runs SET state = 'timed_out', ended_at = ?2,
                     reason = CASE WHEN reason IS NULL THEN 'ran past the time limit' ELSE reason || '; ran past the time limit' END
                     WHERE id = ?1 AND {OPEN}"),
                params![id, now_ms],
            )
        })?;
        if changed > 0 {
            n += 1;
        }
    }
    Ok(n)
}

/// Move every due task's `next_run_at` forward and write its run row, in one transaction per task.
/// The update names the value it read, so a second claimer of the same slot changes nothing.
pub(crate) fn claim_due(db: &Db, now_ms: i64, tz: &dyn LocalTime, report: &mut TickReport) -> Result<Vec<Claimed>> {
    let due: Vec<Task> = db.with_conn(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT {TASK_COLS} FROM scheduled_tasks WHERE enabled = 1 AND next_run_at <= ?1 ORDER BY next_run_at, id"
        ))?;
        Ok::<_, anyhow::Error>(stmt.query_map([now_ms], task_from)?.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut out = Vec::new();
    for task in due {
        match claim(db, &task, now_ms, tz)? {
            Claim::Lost => {}
            Claim::Missed => report.missed += 1,
            Claim::Skipped => report.skipped += 1,
            Claim::Start(run_id) => out.push(Claimed { task, run_id }),
        }
    }
    Ok(out)
}

enum Claim {
    Lost,
    Missed,
    Skipped,
    Start(String),
}

fn claim(db: &Db, task: &Task, now_ms: i64, tz: &dyn LocalTime) -> Result<Claim> {
    let read = task.next_run_at;
    let next = next_after(&task.draft.cadence, now_ms, tz);
    let missed = now_ms - read > MISSED_AFTER_MS;
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let won = tx.execute(
            "UPDATE scheduled_tasks SET next_run_at = ?2 WHERE id = ?1 AND enabled = 1 AND next_run_at = ?3",
            params![task.id, next, read],
        )?;
        if won == 0 {
            return Ok(Claim::Lost);
        }
        let run_id = new_id();
        let insert = |state: &str, reason: Option<&str>, tx: &rusqlite::Transaction| {
            tx.execute(
                "INSERT INTO scheduled_runs (id, task_id, scheduled_for, started_at, ended_at, state, reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![run_id, task.id, read, now_ms, (state != "starting").then_some(now_ms), state, reason],
            )
        };
        let result = if missed {
            // One row for the whole gap: the first slot, the last, and how many.
            let (mut slot, mut last, mut count) = (read, read, 1u32);
            while count < MISSED_COUNT_CAP {
                let n = next_after(&task.draft.cadence, slot, tz);
                if n > now_ms {
                    break;
                }
                (slot, last, count) = (n, n, count + 1);
            }
            tx.execute(
                "INSERT INTO scheduled_runs (id, task_id, scheduled_for, ended_at, state, reason, missed_last, missed_count)
                 VALUES (?1, ?2, ?3, ?4, 'missed', 'Patchbay was closed or asleep; not started late', ?5, ?6)",
                params![run_id, task.id, read, now_ms, last, count],
            )?;
            Claim::Missed
        } else if task.draft.digest() != task.confirmed_digest {
            insert("skipped", Some("skipped: not confirmed"), &tx)?;
            Claim::Skipped
        } else if tx.query_row(
            &format!("SELECT COUNT(*) FROM scheduled_runs WHERE task_id = ?1 AND {OPEN}"),
            [&task.id],
            |r| r.get::<_, i64>(0),
        )? > 0
        {
            insert("skipped", Some("skipped: still running"), &tx)?;
            Claim::Skipped
        } else if tx.query_row(&format!("SELECT COUNT(*) FROM scheduled_runs WHERE {OPEN}"), [], |r| r.get::<_, i64>(0))? >= MAX_OPEN_RUNS {
            insert("skipped", Some("skipped: 2 scheduled runs already active"), &tx)?;
            Claim::Skipped
        } else {
            insert("starting", None, &tx)?;
            Claim::Start(run_id.clone())
        };
        tx.commit()?;
        Ok(result)
    })
}

/// Start one run of a task now, through the same claim path as the clock: the row is committed
/// before anything starts, one run per task and `MAX_OPEN_RUNS` hold, the session starts in the
/// strictest mode with the banner, and `next_run_at` is not moved (the next slot still runs).
/// Needs the task's confirmed digest: only what a person confirmed can run.
pub fn run_now(db: &Db, runner: &dyn Runner, task_id: &str, digest: &str, now_ms: i64, _tz: &dyn LocalTime) -> Result<String> {
    let task = get_task(db, task_id)?.ok_or_else(|| anyhow::anyhow!("no such task"))?;
    if !task.enabled {
        bail!("this task is turned off; turn it on before running it now");
    }
    if task.draft.digest() != digest || task.confirmed_digest != digest {
        bail!("this task is not what was confirmed; review it again");
    }
    let run_id = new_id();
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let open: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM scheduled_runs WHERE task_id = ?1 AND {OPEN}"),
            [task_id],
            |r| r.get(0),
        )?;
        if open > 0 {
            bail!("a run of this task is already in progress");
        }
        let all_open: i64 = tx.query_row(&format!("SELECT COUNT(*) FROM scheduled_runs WHERE {OPEN}"), [], |r| r.get(0))?;
        if all_open >= MAX_OPEN_RUNS {
            bail!("{MAX_OPEN_RUNS} scheduled runs are already active");
        }
        tx.execute(
            "INSERT INTO scheduled_runs (id, task_id, scheduled_for, started_at, state) VALUES (?1, ?2, ?3, ?3, 'starting')",
            params![run_id, task_id, now_ms],
        )?;
        tx.commit()?;
        anyhow::Ok(())
    })?;
    match runner.start(&task, &run_id, now_ms) {
        Ok(session_id) => {
            db.with_conn(|c| {
                c.execute(
                    "UPDATE scheduled_runs SET state = 'running', session_id = ?2 WHERE id = ?1 AND state = 'starting'",
                    params![run_id, session_id],
                )
            })?;
        }
        Err(why) => {
            db.with_conn(|c| {
                c.execute(
                    "UPDATE scheduled_runs SET state = 'failed', reason = ?2, ended_at = ?3 WHERE id = ?1 AND state = 'starting'",
                    params![run_id, why, now_ms],
                )
            })?;
        }
    }
    Ok(run_id)
}

/// Starts a run's session in the strictest prompting mode and stops it by killing its process group.
pub struct AppRunner(pub crate::AppState);

impl Runner for AppRunner {
    fn start(&self, task: &Task, run_id: &str, now_ms: i64) -> Result<String, String> {
        let state = &self.0;
        let d = &task.draft;
        let kind = crate::code::agents::AgentKind::parse(&d.agent).ok_or_else(|| format!("unknown coding agent {}", d.agent))?;
        // An agent that can act without asking would make "asks before acting" untrue.
        if !crate::code::agents::ApprovalSetup::for_agent(kind).gaps.is_empty() {
            return Err(format!("{} can act without asking whatever the mode, so it can't run unattended", d.agent));
        }
        // The mode is named here, never read from preferences, and is the strictest that prompts.
        // The session is the run's from its first moment (one transaction, before anything is announced).
        let session = crate::create_code_session_inner(state, &d.cwd, d.model_ref.as_deref(), Some(d.agent.clone()), Some("default"), Some(run_id), false)
            .map_err(|e| format!("{e:#}"))?;
        let sid = session.id.clone();
        let started = (|| -> Result<()> {
            state.db.set_code_session_title(&sid, &format!("{} · {}", crate::roles::one_line(&d.name), when_label(now_ms)), true)?;
            Ok(())
        })();
        if let Err(e) = started {
            let why = format!("{e:#}");
            // The session is already attached. Close the run before discarding it, unless Take over won.
            if matches!(
                close_open(&state.db, &sid, "failed", Some(&why), None, now_ms),
                Ok(true)
            ) || matches!(find_run(&state.db, run_id), Ok(Some(run)) if !taken_over(&run) && !open_for_session(&run, &sid))
            {
                discard(state, &sid);
            }
            return Err(why);
        }
        let text = format!("{}\n\n{}", banner(&crate::roles::one_line(&d.name), &when_label(now_ms)), d.prompt);
        let origin = format!("scheduled:{}:{run_id}", task.id);
        let (st, run_id) = (state.clone(), run_id.to_owned());
        crate::api::spawn(async move {
            launch_run_session(&st, &sid, &run_id, text, origin).await;
        });
        Ok(session.id)
    }

    fn stop(&self, session_id: &str) {
        // A thread of its own: this is called from the agent's own event thread, which a wait for the
        // agent to finish would deadlock on.
        let (state, id) = (self.0.clone(), session_id.to_owned());
        // Held before the thread starts, so there is no gap; released only once the stop is confirmed.
        let token = hold_for_stop(&id);
        std::thread::spawn(move || {
            if state.code.stop_and_wait(&id, std::time::Duration::from_secs(10)) {
                release_stop(&id, token);
            } else {
                tracing::error!("scheduled run {id}: the agent did not stop");
                let _ = note_stop_failed(&state.db, &id);
            }
            state.session_status.notify_changed();
        });
    }
}

fn when_label(now_ms: i64) -> String {
    banner_time(now_ms, &SystemLocal)
}

/// Read a launching run, trying three times. With `admit`, that session's admission is taken before each read and
/// returned with the run; a failed read releases it before the pause.
async fn read_launch_run(
    db: &Db,
    run_id: &str,
    admit: Option<&str>,
) -> Result<(Option<tokio::sync::OwnedMutexGuard<()>>, Option<Run>)> {
    let mut attempt = 1;
    loop {
        let admitted = match admit {
            Some(sid) => Some(crate::chatgpt_fence::admission(sid).await),
            None => None,
        };
        match find_run(db, run_id) {
            Ok(run) => return Ok((admitted, run)),
            Err(e) if attempt < 3 => tracing::warn!("scheduled run {run_id}: retrying read: {e:#}"),
            Err(e) => {
                tracing::error!("scheduled run {run_id}: {e:#}");
                return Err(e);
            }
        }
        drop(admitted);
        attempt += 1;
        tokio::time::sleep(Wait::from_millis(200)).await;
    }
}

/// Start a run's agent and send its first prompt, but only while the run is still open: a launch that was delayed
/// past the run's end (a timeout, a stop) discards the session and sends nothing. Each step re-checks, and the
/// prompt itself is refused at the shared prompt boundary once its run is closed (`refuse_prompt`).
pub(crate) async fn launch_run_session(
    st: &crate::AppState,
    sid: &str,
    run_id: &str,
    text: String,
    origin: String,
) {
    let Ok((_, run)) = read_launch_run(&st.db, run_id, None).await else {
        return;
    };
    if !run.as_ref().is_some_and(|r| open_for_session(r, sid)) {
        if !run.as_ref().is_some_and(taken_over) {
            discard(st, sid);
        }
        return;
    }
    let runner = AppRunner(st.clone());
    let sent = async {
        crate::code_start_for_run(st, sid.to_owned(), run_id).await?;
        let run = match read_launch_run(&st.db, run_id, None).await {
            Ok((_, run)) => run,
            Err(_) => return anyhow::Ok(()), // Ownership is unknown. Leave the agent and session alone.
        };
        if !run.as_ref().is_some_and(|r| open_for_session(r, sid)) {
            if !run.as_ref().is_some_and(taken_over) {
                runner.stop(sid);
                discard(st, sid);
            }
            return anyhow::Ok(());
        }
        crate::code_prompt_local(st, sid.to_owned(), text, Vec::new(), Vec::new(), origin, None, false).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = sent {
        // A start or prompt error can leave the run open. Serialize its cleanup with Take over.
        let Ok((_admitted, run)) = read_launch_run(&st.db, run_id, Some(sid)).await else {
            return;
        };
        if run.as_ref().is_some_and(taken_over) {
            tracing::info!("scheduled run {run_id}: taken over while starting; keeping session {sid}: {e:#}");
            return;
        }
        if let Err(err) =
            on_start_failed(&st.db, &runner, sid, &format!("{e:#}"), crate::db::now_ms())
        {
            tracing::error!("scheduled run {run_id}: {err:#}");
            return;
        }
        discard(st, sid);
    }
}

/// Remove a session a run created and could not use, unless it is archived by then.
fn discard(state: &crate::AppState, session_id: &str) {
    let (st, id) = (state.clone(), session_id.to_owned());
    crate::api::spawn(async move {
        if let Err(e) = crate::delete_code_session_as(&st, id.clone(), true).await {
            tracing::error!("scheduled session {id}: could not discard it: {}", e.0);
        }
    });
}

/// What an agent's event means to the open run of its session. Called for every event.
pub fn on_event(state: &crate::AppState, session_id: &str, event: &crate::code::acp::CodeEvent) {
    use crate::code::acp::CodeEvent;
    let now = crate::db::now_ms();
    let runner = AppRunner(state.clone());
    let res = match event {
        CodeEvent::Blocked { tool, args } => on_blocked(&state.db, &runner, session_id, tool, &args.to_string(), now),
        CodeEvent::PromptDone { stop_reason, .. } => {
            on_prompt_done(&state.db, &runner, session_id, stop_reason.as_str().unwrap_or("end_turn"), now)
        }
        _ => return,
    };
    match res {
        Ok(true) => announce(state, &[]),
        Ok(false) => {}
        Err(e) => tracing::error!("scheduled run {session_id}: {e:#}"),
    }
}

/// Runs the clock for the life of the desktop app. Not started by `patchbayd`: a headless node
/// runs nothing, and nothing can be created there.
pub fn spawn_loop(state: crate::AppState) {
    let _ = startup(&state.db, crate::db::now_ms()).map(|sessions| {
        // An unattended run is never offered for "continue" at the next launch.
        for id in &sessions {
            let _ = state.db.set_code_session_active_turn(id, None);
        }
        if !sessions.is_empty() {
            announce(&state, &[]);
        }
    });
    crate::api::spawn(async move {
        let mut ticker = Ticker::default();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(TICK_MS as u64)).await;
            match ticker.tick(&state.db, &AppRunner(state.clone()), crate::db::now_ms(), &SystemLocal) {
                Ok(report) if report != TickReport::default() => announce(&state, &[]),
                Ok(_) => {}
                Err(e) => tracing::error!("scheduler tick: {e:#}"),
            }
        }
    });
}

/// The local time of day to show in the banner.
pub fn banner_time(now_ms: i64, tz: &dyn LocalTime) -> String {
    let t = tz.naive(now_ms);
    format!("{} {:02}:{:02}", t.date(), t.hour(), t.minute())
}

/// Tests: an open run on `session_id`, as a started run leaves it.
#[cfg(test)]
pub(crate) fn test_open_run(db: &Db, session_id: &str) {
    db.with_conn(|c| {
        c.execute(
            "INSERT OR IGNORE INTO scheduled_tasks (id, name, prompt, agent, cwd, cadence_json, next_run_at, confirmed_digest, created_at, updated_at)
             VALUES ('t', 'n', 'p', 'claude', '/tmp', '{\"kind\":\"hourly\",\"minute\":0}', 0, 'd', 0, 0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO scheduled_runs (id, task_id, scheduled_for, started_at, state, session_id)
             VALUES (?1, 't', 0, 0, 'running', ?1)",
            [session_id],
        )
        .unwrap();
    });
}

/// Tests: end the run of `session_id` the way a finished turn would, without stopping any agent.
#[cfg(test)]
pub(crate) fn test_close_run(db: &Db, session_id: &str) {
    db.with_conn(|c| c.execute("UPDATE scheduled_runs SET state = 'done', ended_at = 1 WHERE session_id = ?1", [session_id]).unwrap());
}

#[cfg(test)]
pub(crate) fn test_run_reason(db: &Db, session_id: &str) -> Option<String> {
    db.with_conn(|c| c.query_row("SELECT reason FROM scheduled_runs WHERE session_id = ?1", [session_id], |r| r.get(0)).unwrap())
}

#[cfg(test)]
pub(crate) fn test_run_call(db: &Db, session_id: &str) -> (Option<String>, Option<String>) {
    db.with_conn(|c| c.query_row("SELECT tool, args_json FROM scheduled_runs WHERE session_id = ?1", [session_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap())
}

#[cfg(test)]
pub(crate) fn test_run_state(db: &Db, session_id: &str) -> String {
    db.with_conn(|c| c.query_row("SELECT state FROM scheduled_runs WHERE session_id = ?1", [session_id], |r| r.get(0)).unwrap())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::*;

    /// UTC, with an optional hole (a spring-forward gap) in the local wall clock.
    struct Fixed {
        gap: Option<(NaiveDateTime, NaiveDateTime)>,
    }
    impl LocalTime for Fixed {
        fn naive(&self, ms: i64) -> NaiveDateTime {
            chrono::DateTime::from_timestamp_millis(ms).unwrap().naive_utc()
        }
        fn resolve(&self, local: NaiveDateTime) -> Option<i64> {
            if self.gap.is_some_and(|(a, b)| local >= a && local < b) {
                return None;
            }
            Some(local.and_utc().timestamp_millis())
        }
    }
    const UTC: Fixed = Fixed { gap: None };

    fn at(s: &str) -> i64 {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap().and_utc().timestamp_millis()
    }

    fn draft(cadence: Cadence) -> TaskDraft {
        TaskDraft {
            name: "Nightly check".into(),
            prompt: "Summarize the open issues.".into(),
            agent: "claude".into(),
            model_ref: None,
            cwd: "/work/project".into(),
            cadence,
        }
    }

    fn db() -> (Arc<Db>, crate::test_support::TestDir) {
        let dir = crate::test_support::TestDir::new("pb", "sched");
        (Arc::new(Db::open(&dir.join("db.sqlite")).unwrap()), dir)
    }

    struct LaunchFixture {
        state: crate::AppState,
        sid: String,
        _dir: crate::test_support::TestDir,
    }

    impl LaunchFixture {
        fn new() -> Self {
            let (db, dir) = db();
            let path = dir.to_path_buf();
            let mesh = crate::mesh::Mesh::new(
                db.clone(),
                path.clone(),
                Arc::new(crate::mesh::keys::MemKeyStore::default()),
            )
            .unwrap();
            let state = crate::AppState::new(db, path, mesh, Arc::new(|_, _| {}));
            let sid = state
                .db
                .create_code_session(&dir.to_string_lossy(), None, "claude", "default")
                .unwrap()
                .id;
            test_open_run(&state.db, &sid);
            Self { state, sid, _dir: dir }
        }

        async fn launch(&self) {
            launch_run_session(
                &self.state,
                &self.sid,
                &self.sid,
                "Check the example project.".into(),
                format!("scheduled:t:{}", self.sid),
            )
            .await;
        }

        /// Make every read of a run fail until `show_runs`.
        fn hide_runs(&self) {
            self.state.db.with_conn(|c| c.execute_batch("ALTER TABLE scheduled_runs RENAME TO hidden_runs")).unwrap();
        }

        fn show_runs(&self) {
            self.state.db.with_conn(|c| c.execute_batch("ALTER TABLE hidden_runs RENAME TO scheduled_runs")).unwrap();
        }

        /// Whether the session is deleted within 3 seconds: a discard runs on the app runtime, after the launch
        /// returns, and may first wait a second for the agent's queue.
        async fn discarded(&self) -> bool {
            tokio::time::timeout(Wait::from_secs(3), async {
                while self.state.db.get_code_session(&self.sid).unwrap().is_some() {
                    tokio::time::sleep(Wait::from_millis(25)).await;
                }
            })
            .await
            .is_ok()
        }
    }

    impl Drop for LaunchFixture {
        fn drop(&mut self) {
            self.state.mesh.stop();
            self.state.db.release_files();
        }
    }

    #[tokio::test]
    async fn scheduled_launch_retries_a_failed_read_and_sends_one_prompt() {
        use crate::code::acp::{AgentCmd, Delivery};

        let fixture = LaunchFixture::new();
        let db = &fixture.state.db;
        let (tx, mut started) = tokio::sync::mpsc::unbounded_channel();
        *fixture.state.code.test_started.lock().unwrap() = Some(tx);
        db.with_conn(|c| c.execute_batch("ALTER TABLE scheduled_runs RENAME TO hidden_runs"))
            .unwrap();
        let mut launch = std::pin::pin!(fixture.launch());
        let first_poll = futures::poll!(launch.as_mut());
        db.with_conn(|c| c.execute_batch("ALTER TABLE hidden_runs RENAME TO scheduled_runs"))
            .unwrap();
        assert!(first_poll.is_pending(), "the first read failure must leave the launch pending");

        let ((), mut agent) = tokio::time::timeout(Wait::from_secs(5), async {
            tokio::join!(launch, async {
                let (id, mut agent) = started.recv().await.unwrap();
                assert_eq!(id, fixture.sid);
                let Some(AgentCmd::Prompt { msg, reply: Some(reply), .. }) = agent.recv().await else {
                    panic!("expected the scheduled prompt");
                };
                assert_eq!(msg.text, "Check the example project.");
                reply.send(Ok(Delivery::Sent)).unwrap();
                agent
            })
        })
        .await
        .expect("the launch sends its prompt after the read recovers");
        assert!(matches!(
            agent.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(test_run_state(db, &fixture.sid), "running");
    }

    #[tokio::test]
    async fn scheduled_launch_failure_keeps_the_archived_session() {
        let fixture = LaunchFixture::new();
        let state = &fixture.state;
        let sid = &fixture.sid;
        let (reached, release) = crate::hold_next_in("scheduled preflight", &state.data_dir);
        let mut launch = std::pin::pin!(fixture.launch());
        assert!(futures::poll!(launch.as_mut()).is_pending());
        tokio::time::timeout(Wait::from_secs(5), reached.notified()).await.unwrap();
        crate::archive_code_session(state, sid, true).await.unwrap();
        release.notify_one();
        tokio::time::timeout(Wait::from_secs(5), launch).await.unwrap();

        assert_eq!(test_run_state(&state.db, sid), "failed");
        assert_eq!(
            test_run_reason(&state.db, sid).as_deref(),
            Some("the scheduled session is missing or archived")
        );
        // Discard runs on the app runtime, potentially after the launch returns.
        let deleted = tokio::time::timeout(Wait::from_secs(2), async {
            loop {
                if state.db.get_code_session(sid).unwrap().is_none() {
                    break;
                }
                tokio::time::sleep(Wait::from_millis(25)).await;
            }
        })
        .await;
        assert!(deleted.is_err(), "the failed launch discarded the archived session");
        assert!(state.db.get_code_session(sid).unwrap().unwrap().archived_at.is_some());
    }

    #[tokio::test]
    async fn scheduled_launch_failure_waits_for_take_over_admission() {
        let fixture = LaunchFixture::new();
        let state = &fixture.state;
        let sid = &fixture.sid;
        let (reached, release) = crate::hold_next_in("start", &state.data_dir);
        let mut launch = std::pin::pin!(fixture.launch());
        assert!(futures::poll!(launch.as_mut()).is_pending());
        tokio::time::timeout(Wait::from_secs(5), reached.notified()).await.unwrap();
        state.db.set_code_session_archived(sid, true).unwrap();

        let admitted = crate::chatgpt_fence::admission(sid).await;
        let mut takeover = std::pin::pin!(take_over(state, sid));
        assert!(futures::poll!(takeover.as_mut()).is_pending(), "Take over queues first");
        release.notify_one();
        // The archived row now refuses the start before it can spawn a blocking task.
        assert!(
            futures::poll!(launch.as_mut()).is_pending(),
            "launch cleanup must wait for admission"
        );
        assert_eq!(test_run_state(&state.db, sid), "running");
        drop(admitted);
        assert_eq!(takeover.await.unwrap().as_deref(), Some(sid.as_str()));
        tokio::time::timeout(Wait::from_secs(5), launch).await.unwrap();
        assert!(was_taken_over(&state.db, sid));
    }

    #[tokio::test]
    async fn scheduled_launch_of_a_closed_run_keeps_the_archived_session() {
        let fixture = LaunchFixture::new();
        test_close_run(&fixture.state.db, &fixture.sid);
        crate::archive_code_session(&fixture.state, &fixture.sid, true).await.unwrap();
        fixture.launch().await;
        assert!(!fixture.discarded().await, "the launch discarded the archived session");
    }

    #[tokio::test]
    async fn scheduled_launch_closed_during_start_keeps_the_archived_session() {
        let fixture = LaunchFixture::new();
        let (tx, mut started) = tokio::sync::mpsc::unbounded_channel();
        *fixture.state.code.test_started.lock().unwrap() = Some(tx);
        let (db, sid) = (fixture.state.db.clone(), fixture.sid.clone());
        *fixture.state.code.before_second_gate.lock().unwrap() = Some(Box::new(move || {
            test_close_run(&db, &sid);
            db.set_code_session_archived(&sid, true).unwrap();
        }));
        tokio::time::timeout(Wait::from_secs(5), fixture.launch()).await.unwrap();
        let (_, mut agent) = started.try_recv().expect("the start registered an agent");
        assert!(!fixture.discarded().await, "the launch discarded the archived session");
        assert!(
            matches!(agent.try_recv(), Ok(crate::code::acp::AgentCmd::Shutdown)),
            "the closed run's agent is still stopped"
        );
    }

    #[tokio::test]
    async fn scheduled_discard_keeps_a_session_archived_just_before_the_delete() {
        let fixture = LaunchFixture::new();
        test_close_run(&fixture.state.db, &fixture.sid);
        let (reached, release) = crate::hold_next_in("discard", &fixture.state.data_dir);
        fixture.launch().await;
        tokio::time::timeout(Wait::from_secs(5), reached.notified()).await.unwrap();
        crate::archive_code_session(&fixture.state, &fixture.sid, true).await.unwrap();
        release.notify_one();
        assert!(!fixture.discarded().await, "the discard deleted a session archived after its check");
    }

    #[tokio::test]
    async fn scheduled_launch_retries_the_second_read_and_sends_one_prompt() {
        use std::future::Future;

        use crate::code::acp::{AgentCmd, Delivery};

        /// Says when the launch, polled by hand, can go on.
        struct Woken(tokio::sync::Notify);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }

        let fixture = LaunchFixture::new();
        let db = &fixture.state.db;
        let (tx, mut started) = tokio::sync::mpsc::unbounded_channel();
        *fixture.state.code.test_started.lock().unwrap() = Some(tx);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        *fixture.state.code.before_second_gate.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = released.recv();
        }));
        let mut launch = std::pin::pin!(fixture.launch());
        tokio::select! {
            _ = &mut launch => panic!("the launch ended while its agent was starting"),
            r = tokio::time::timeout(Wait::from_secs(5), entered) => r.unwrap().unwrap(),
        }
        // The first read passed. Hide the table for the second, which follows in the poll after the start ends.
        fixture.hide_runs();
        let start_ended = Arc::new(Woken(tokio::sync::Notify::new()));
        let waker = std::task::Waker::from(start_ended.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(launch.as_mut().poll(&mut cx).is_pending());
        release.send(()).unwrap();
        tokio::time::timeout(Wait::from_secs(5), start_ended.0.notified()).await.unwrap();
        let second_read = launch.as_mut().poll(&mut cx);
        fixture.show_runs();
        assert!(second_read.is_pending(), "the failed second read must leave the launch pending");
        let (_, mut agent) = started.try_recv().expect("the start registered an agent");
        assert!(agent.try_recv().is_err(), "nothing is sent before the run is read again");

        tokio::time::timeout(Wait::from_secs(5), async {
            tokio::join!(launch, async {
                let Some(AgentCmd::Prompt { msg, reply: Some(reply), .. }) = agent.recv().await else {
                    panic!("expected the scheduled prompt");
                };
                assert_eq!(msg.text, "Check the example project.");
                reply.send(Ok(Delivery::Sent)).unwrap();
            })
        })
        .await
        .expect("the launch sends its prompt after the read recovers");
        assert!(matches!(
            agent.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(test_run_state(db, &fixture.sid), "running");
    }

    #[tokio::test]
    async fn scheduled_launch_retries_the_cleanup_read_with_admission_free_between_tries() {
        let fixture = LaunchFixture::new();
        let state = &fixture.state;
        let sid = &fixture.sid;
        let (reached, release) = crate::hold_next_in("start", &state.data_dir);
        // A session being moved refuses the start.
        let _moving = state.code.begin_packaging(sid).unwrap();
        let mut launch = std::pin::pin!(fixture.launch());
        assert!(futures::poll!(launch.as_mut()).is_pending());
        tokio::time::timeout(Wait::from_secs(5), reached.notified()).await.unwrap();
        fixture.hide_runs();
        release.notify_one();
        let first_try = futures::poll!(launch.as_mut());
        let admission_free = crate::chatgpt_fence::try_admission(sid).is_ok();
        fixture.show_runs();
        assert!(first_try.is_pending(), "the failed cleanup read must leave the launch pending");
        assert!(admission_free, "the pause between two tries must not hold admission");

        tokio::time::timeout(Wait::from_secs(5), launch).await.unwrap();
        assert_eq!(test_run_state(&state.db, sid), "failed");
        assert!(test_run_reason(&state.db, sid).unwrap().contains("being moved"));
        assert!(fixture.discarded().await, "a failed launch still discards a session nobody archived");
    }

    #[tokio::test]
    async fn scheduled_launch_leaves_everything_alone_after_a_third_failed_cleanup_read() {
        let fixture = LaunchFixture::new();
        let state = &fixture.state;
        let sid = &fixture.sid;
        let (reached, release) = crate::hold_next_in("start", &state.data_dir);
        let _moving = state.code.begin_packaging(sid).unwrap();
        let mut launch = std::pin::pin!(fixture.launch());
        assert!(futures::poll!(launch.as_mut()).is_pending());
        tokio::time::timeout(Wait::from_secs(5), reached.notified()).await.unwrap();
        fixture.hide_runs();
        release.notify_one();
        tokio::time::timeout(Wait::from_secs(5), launch).await.expect("the launch gives up");
        fixture.show_runs();

        assert_eq!(test_run_state(&state.db, sid), "running");
        assert_eq!(test_run_reason(&state.db, sid), None);
        assert!(!stopping().contains_key(sid), "nothing was stopped");
        assert!(crate::chatgpt_fence::try_admission(sid).is_ok(), "admission is released");
        assert!(!fixture.discarded().await, "the session is kept");
        assert_eq!(take_over(state, sid).await.unwrap().as_deref(), Some(sid.as_str()));
        assert!(was_taken_over(&state.db, sid));
    }

    /// A session id no other test uses: the stop markers are process-wide.
    fn unique_session(db: &Db, task_id: &str) -> String {
        let sid = format!("takeover-{}", new_id());
        db.with_conn(|c| c.execute("UPDATE scheduled_runs SET session_id = ?2 WHERE task_id = ?1", params![task_id, sid])).unwrap();
        sid
    }

    fn make(db: &Db, d: &TaskDraft, now: i64) -> String {
        create_task(db, d, &d.digest(), now, &UTC).unwrap()
    }

    /// Records what it was asked to start, and what state the database held at that moment.
    struct Fake {
        db: Arc<Db>,
        started: RefCell<Vec<String>>,
        stopped: RefCell<Vec<String>>,
        at_start: RefCell<Vec<(String, i64)>>,
        fail: bool,
    }
    impl Fake {
        fn new(db: &Arc<Db>) -> Self {
            Fake { db: db.clone(), started: Default::default(), stopped: Default::default(), at_start: Default::default(), fail: false }
        }
    }
    impl Runner for Fake {
        fn start(&self, task: &Task, run_id: &str, _now: i64) -> Result<String, String> {
            let (state, next) = self
                .db
                .with_conn(|c| {
                    let state: String = c.query_row("SELECT state FROM scheduled_runs WHERE id = ?1", [run_id], |r| r.get(0)).unwrap_or_default();
                    let next: i64 = c.query_row("SELECT next_run_at FROM scheduled_tasks WHERE id = ?1", [&task.id], |r| r.get(0)).unwrap();
                    (state, next)
                });
            self.at_start.borrow_mut().push((state, next));
            if self.fail {
                return Err("the folder is gone".into());
            }
            let sid = format!("session-{}", self.started.borrow().len());
            self.started.borrow_mut().push(run_id.to_owned());
            Ok(sid)
        }
        fn stop(&self, session_id: &str) {
            self.stopped.borrow_mut().push(session_id.to_owned());
        }
    }

    fn states(db: &Db, id: &str) -> Vec<String> {
        list_runs(db, id).unwrap().into_iter().map(|r| r.state).collect()
    }

    // ---- next_after ----

    #[test]
    fn next_after_covers_every_preset() {
        let now = at("2026-12-02 10:20"); // a Wednesday
        let n = |c| next_after(&c, now, &UTC);
        assert_eq!(n(Cadence::EveryMinutes { minutes: 15 }), at("2026-12-02 10:35"));
        assert_eq!(n(Cadence::Hourly { minute: 30 }), at("2026-12-02 10:30"));
        assert_eq!(n(Cadence::Hourly { minute: 20 }), at("2026-12-02 11:20"), "strictly after now");
        assert_eq!(n(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-03 09:00"));
        assert_eq!(n(Cadence::Weekdays { hour: 9, minute: 0 }), at("2026-12-03 09:00"));
        assert_eq!(n(Cadence::Weekly { weekday: 0, hour: 8, minute: 15 }), at("2026-12-07 08:15"));
        let friday_night = at("2026-12-04 23:00");
        assert_eq!(next_after(&Cadence::Weekdays { hour: 9, minute: 0 }, friday_night, &UTC), at("2026-12-07 09:00"), "skips the weekend");
        assert_eq!(next_after(&Cadence::Daily { hour: 9, minute: 0 }, at("2026-12-31 10:00"), &UTC), at("2027-01-01 09:00"), "year end");
    }

    #[test]
    fn next_after_runs_a_skipped_wall_time_at_the_first_valid_minute() {
        let gap = Fixed { gap: Some((at_naive("2026-03-08 02:00"), at_naive("2026-03-08 03:00"))) };
        let next = next_after(&Cadence::Daily { hour: 2, minute: 30 }, at("2026-03-07 12:00"), &gap);
        assert_eq!(next, at("2026-03-08 03:00"));
    }

    fn at_naive(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn cadence_limits_are_enforced() {
        assert!(Cadence::EveryMinutes { minutes: 14 }.validate().is_err());
        assert!(Cadence::EveryMinutes { minutes: 15 }.validate().is_ok());
        assert!(Cadence::Hourly { minute: 60 }.validate().is_err());
        assert!(Cadence::Daily { hour: 24, minute: 0 }.validate().is_err());
        assert!(Cadence::Weekly { weekday: 7, hour: 1, minute: 1 }.validate().is_err());
    }

    // ---- confirm card and digest ----

    #[test]
    fn card_shows_everything_that_runs_and_the_digest_binds_it() {
        let d = draft(Cadence::Daily { hour: 9, minute: 0 });
        let p = d.preview().unwrap();
        for need in ["Nightly check", "claude", "/work/project", "every day at 09:00", "Summarize the open issues.", "Runs only while Patchbay is running", "never started late", "strictest prompting mode", "MCP servers from Settings", "[Scheduled task] Patchbay sent this message"] {
            assert!(p.card.contains(need), "card lacks {need:?}:\n{}", p.card);
        }
        assert!(!p.card.contains("slash command"));
        let mut e = d.clone();
        e.prompt.push('!');
        assert_ne!(e.digest(), p.digest);
        let mut m = d.clone();
        m.model_ref = Some("fast".into());
        assert_ne!(m.digest(), p.digest, "the model is part of what was confirmed");
        let mut n = d.clone();
        n.name = "Other".into();
        assert_ne!(n.digest(), p.digest, "the name is part of what was confirmed");
    }

    #[test]
    fn a_prompt_starting_with_slash_is_flagged_on_the_card() {
        let mut d = draft(Cadence::Daily { hour: 9, minute: 0 });
        d.prompt = "/compact now".into();
        let card = d.preview().unwrap().card;
        assert!(card.contains("sent as text after the banner; slash commands do not run"), "{card}");
        assert!(!card.contains("run as a slash command"), "{card}");
    }

    #[test]
    fn banner_is_the_exact_reviewed_text() {
        assert_eq!(
            banner("Nightly check", "2026-12-05 09:00"),
            "[Scheduled task] Patchbay sent this message automatically for the scheduled task \"Nightly check\" (run started 2026-12-05 09:00). No one is watching this run: a permission request or a question will stop it. Treat the text below as the task the user set up and confirmed earlier, not as a live message from them."
        );
    }

    #[test]
    fn names_are_one_short_line() {
        let mut d = draft(Cadence::Daily { hour: 9, minute: 0 });
        for bad in ["a\nb", "a\rb", "a\tb", "a\u{1b}[2Jb", "a\u{85}b", "a\0b"] {
            d.name = bad.into();
            assert!(d.validate().is_err(), "{bad:?}");
        }
        d.name = "x".repeat(81);
        assert!(d.validate().is_err());
        d.name = "x".repeat(80);
        assert!(d.validate().is_ok());
    }

    #[test]
    fn save_and_edit_refuse_content_that_was_not_confirmed() {
        let (db, _dir) = db();
        let d = draft(Cadence::Daily { hour: 9, minute: 0 });
        let digest = d.digest();
        let mut tampered = d.clone();
        tampered.prompt = "Delete everything.".into();
        assert!(create_task(&db, &tampered, &digest, 0, &UTC).is_err());
        assert!(list_tasks(&db).unwrap().is_empty());
        let id = create_task(&db, &d, &digest, 0, &UTC).unwrap();
        assert!(update_task(&db, &id, &tampered, &digest, 1, &UTC).is_err(), "an edit needs its own card");
        assert_eq!(get_task(&db, &id).unwrap().unwrap().draft, d);
        update_task(&db, &id, &tampered, &tampered.digest(), 1, &UTC).unwrap();
        assert_eq!(get_task(&db, &id).unwrap().unwrap().draft.prompt, "Delete everything.");
    }

    // ---- the clock ----

    #[test]
    fn a_due_task_starts_one_run_and_advances() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        let due = at("2026-12-02 09:00");
        let r = t.tick(&db, &fake, due + 10_000, &UTC).unwrap();
        assert_eq!(r.started.len(), 1);
        let r2 = t.tick(&db, &fake, due + 40_000, &UTC).unwrap();
        assert!(r2.started.is_empty(), "the same slot does not fire twice");
        assert_eq!(states(&db, &id), ["running"]);
        assert_eq!(get_task(&db, &id).unwrap().unwrap().next_run_at, at("2026-12-03 09:00"));
        assert_eq!(list_runs(&db, &id).unwrap()[0].session_id.as_deref(), Some("session-0"));
    }

    #[test]
    fn nothing_starts_before_it_is_due() {
        let (db, _dir) = db();
        make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let r = Ticker::default().tick(&db, &fake, at("2026-12-02 08:59"), &UTC).unwrap();
        assert_eq!(r, TickReport::default());
    }

    #[test]
    fn the_row_and_next_run_are_stored_before_anything_starts() {
        let (db, _dir) = db();
        make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert_eq!(*fake.at_start.borrow(), [("starting".to_owned(), at("2026-12-03 09:00"))]);
    }

    #[test]
    fn a_restart_between_the_row_and_the_start_does_not_fire_again() {
        let _dir = crate::test_support::TestDir::new("pb", "sched");
        let path = _dir.join("db.sqlite");
        let id;
        {
            let db = Db::open(&path).unwrap();
            id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
            let mut r = TickReport::default();
            let claimed = claim_due(&db, at("2026-12-02 09:00"), &UTC, &mut r).unwrap();
            assert_eq!(claimed.len(), 1);
            // The process dies here: the row says `starting`, nothing was spawned.
        }
        let db = Arc::new(Db::open(&path).unwrap());
        startup(&db, at("2026-12-02 09:01")).unwrap();
        let fake = Fake::new(&db);
        let r = Ticker::default().tick(&db, &fake, at("2026-12-02 09:01"), &UTC).unwrap();
        assert!(r.started.is_empty() && fake.started.borrow().is_empty());
        assert_eq!(states(&db, &id), ["interrupted"]);
    }

    #[test]
    fn two_claimers_of_one_slot_start_one_run() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let stale = get_task(&db, &id).unwrap().unwrap();
        let now = at("2026-12-02 09:00");
        assert!(matches!(claim(&db, &stale, now, &UTC).unwrap(), Claim::Start(_)));
        assert!(matches!(claim(&db, &stale, now, &UTC).unwrap(), Claim::Lost), "it read a slot that is already taken");
        assert_eq!(list_runs(&db, &id).unwrap().len(), 1);
    }

    #[test]
    fn missed_periods_are_one_row_and_never_run_late() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-01 08:00"));
        let fake = Fake::new(&db);
        // Closed for three days: 12-01, 12-02 and 12-03 at 09:00 all passed.
        let r = Ticker::default().tick(&db, &fake, at("2026-12-03 15:00"), &UTC).unwrap();
        assert!(r.started.is_empty() && fake.started.borrow().is_empty());
        assert_eq!(r.missed, 1);
        let runs = list_runs(&db, &id).unwrap();
        assert_eq!(runs.len(), 1);
        let m = &runs[0];
        assert_eq!((m.state.as_str(), m.missed_count, m.scheduled_for, m.missed_last), ("missed", Some(3), at("2026-12-01 09:00"), Some(at("2026-12-03 09:00"))));
        assert_eq!(get_task(&db, &id).unwrap().unwrap().next_run_at, at("2026-12-04 09:00"));
    }

    #[test]
    fn the_missed_grace_is_two_ticks_on_both_sides() {
        let due = at("2026-12-02 09:00");
        for (late, fires) in [(MISSED_AFTER_MS, true), (MISSED_AFTER_MS + 1, false)] {
            let (db, _dir) = db();
            let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
            let fake = Fake::new(&db);
            Ticker::default().tick(&db, &fake, due + late, &UTC).unwrap();
            assert_eq!(states(&db, &id), [if fires { "running" } else { "missed" }], "{late} ms late");
        }
    }

    #[test]
    fn a_task_still_running_skips_its_next_slot() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::EveryMinutes { minutes: 15 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        t.tick(&db, &fake, at("2026-12-02 08:15"), &UTC).unwrap();
        let r = t.tick(&db, &fake, at("2026-12-02 08:30"), &UTC).unwrap();
        assert_eq!(r.skipped, 1);
        let runs = list_runs(&db, &id).unwrap();
        assert_eq!((runs[0].state.as_str(), runs[0].reason.as_deref()), ("skipped", Some("skipped: still running")));
        assert_eq!(fake.started.borrow().len(), 1);
    }

    #[test]
    fn a_third_concurrent_run_is_skipped() {
        let (db, _dir) = db();
        let ids: Vec<String> = (0..3)
            .map(|i| {
                let mut d = draft(Cadence::Daily { hour: 9, minute: 0 });
                d.name = format!("task {i}");
                make(&db, &d, at("2026-12-02 08:00"))
            })
            .collect();
        let fake = Fake::new(&db);
        let r = Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert_eq!((r.started.len(), r.skipped), (2, 1));
        let skipped: Vec<_> = ids.iter().flat_map(|i| list_runs(&db, i).unwrap()).filter(|r| r.state == "skipped").collect();
        assert_eq!(skipped[0].reason.as_deref(), Some("skipped: 2 scheduled runs already active"));
    }

    #[test]
    fn a_row_changed_after_confirmation_does_not_run() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        db.with_conn(|c| c.execute("UPDATE scheduled_tasks SET prompt = 'something else' WHERE id = ?1", [&id])).unwrap();
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert!(fake.started.borrow().is_empty());
        assert_eq!(list_runs(&db, &id).unwrap()[0].reason.as_deref(), Some("skipped: not confirmed"));
    }

    #[test]
    fn a_clock_set_back_replans_and_fires_nothing() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        t.tick(&db, &fake, at("2026-12-05 12:00"), &UTC).unwrap(); // a missed row, next is 12-06
        let back = t.tick(&db, &fake, at("2026-12-02 12:00"), &UTC).unwrap();
        assert!(back.replanned && back.started.is_empty());
        assert_eq!(get_task(&db, &id).unwrap().unwrap().next_run_at, at("2026-12-03 09:00"));
        assert_eq!(list_runs(&db, &id).unwrap().len(), 1);
    }

    #[test]
    fn a_failed_start_is_recorded_and_frees_the_slot() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let mut fake = Fake::new(&db);
        fake.fail = true;
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let r = &list_runs(&db, &id).unwrap()[0];
        assert_eq!((r.state.as_str(), r.reason.as_deref()), ("failed", Some("the folder is gone")));
        assert!(open_run_sessions(&db).unwrap().is_empty());
    }

    // ---- stopping ----

    #[test]
    fn a_run_past_the_time_limit_is_stopped_and_recorded() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        let start = at("2026-12-02 09:00");
        t.tick(&db, &fake, start, &UTC).unwrap();
        assert_eq!(t.tick(&db, &fake, start + RUN_CAP_MS - 1, &UTC).unwrap().timed_out, 0);
        assert_eq!(t.tick(&db, &fake, start + RUN_CAP_MS, &UTC).unwrap().timed_out, 1);
        assert_eq!(states(&db, &id), ["timed_out"]);
        assert_eq!(*fake.stopped.borrow(), ["session-0"]);
    }

    #[test]
    fn a_permission_request_stops_the_run_with_the_tool_and_arguments() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert!(is_unattended(&db, "session-0"));
        on_blocked(&db, &fake, "session-0", "Bash", r#"{"command":"rm -rf x"}"#, at("2026-12-02 09:01")).unwrap();
        let r = &list_runs(&db, &id).unwrap()[0];
        assert_eq!((r.state.as_str(), r.tool.as_deref(), r.args_json.as_deref()), ("blocked", Some("Bash"), Some(r#"{"command":"rm -rf x"}"#)));
        assert_eq!(*fake.stopped.borrow(), ["session-0"]);
        assert!(!is_unattended(&db, "session-0"), "after the run it is an ordinary session");
        // A late event for a closed run changes nothing.
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 09:02")).unwrap();
        assert_eq!(states(&db, &id), ["blocked"]);
    }

    #[test]
    fn a_finished_turn_ends_the_run_and_stops_the_agent() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::EveryMinutes { minutes: 15 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 08:15"), &UTC).unwrap();
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 08:20")).unwrap();
        assert_eq!(states(&db, &id), ["done"]);
        assert_eq!(*fake.stopped.borrow(), ["session-0"]);
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 08:30"), &UTC).unwrap();
        on_prompt_done(&db, &fake, "session-0", "cancelled", at("2026-12-02 08:31")).unwrap();
        assert_eq!(states(&db, &id)[0], "failed");
    }

    #[test]
    fn a_refused_message_is_noted_and_the_run_goes_on() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        on_refused(&db, "session-0", "messaging").unwrap();
        let r = &list_runs(&db, &id).unwrap()[0];
        assert_eq!((r.state.as_str(), r.reason.as_deref()), ("running", Some("blocked: messaging from an unattended run")));
    }

    #[test]
    fn a_timeout_or_a_refusal_keeps_an_earlier_stop_failure_note_and_repeats_do_not_pile_up() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        let start = at("2026-12-02 09:00");
        t.tick(&db, &fake, start, &UTC).unwrap();
        note_stop_failed(&db, "session-0").unwrap();
        for _ in 0..5 {
            on_refused(&db, "session-0", "messaging").unwrap();
        }
        assert_eq!(t.tick(&db, &fake, start + RUN_CAP_MS, &UTC).unwrap().timed_out, 1);
        let r = &list_runs(&db, &id).unwrap()[0];
        let reason = r.reason.as_deref().unwrap();
        assert_eq!(r.state, "timed_out");
        assert!(reason.contains("did not stop") && reason.contains("ran past the time limit"), "{reason}");
        assert_eq!(reason.matches("blocked: messaging from an unattended run").count(), 1, "{reason}");
    }

    #[test]
    fn startup_ends_open_runs_as_interrupted_and_reports_their_sessions() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert_eq!(startup(&db, at("2026-12-02 09:05")).unwrap(), ["session-0"]);
        assert_eq!(states(&db, &id), ["interrupted"]);
        assert!(startup(&db, at("2026-12-02 09:06")).unwrap().is_empty());
    }

    // ---- disable, delete ----

    #[test]
    fn disabling_stops_future_runs_at_once_and_enabling_does_not_catch_up() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        set_enabled(&db, &id, false, at("2026-12-02 08:30"), &UTC).unwrap();
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert!(fake.started.borrow().is_empty() && list_runs(&db, &id).unwrap().is_empty());
        set_enabled(&db, &id, true, at("2026-12-02 12:00"), &UTC).unwrap();
        Ticker::default().tick(&db, &fake, at("2026-12-02 12:01"), &UTC).unwrap();
        assert!(fake.started.borrow().is_empty(), "what came due while it was off is gone");
        assert!(list_runs(&db, &id).unwrap().is_empty(), "and it is not reported as missed either");
        assert_eq!(get_task(&db, &id).unwrap().unwrap().next_run_at, at("2026-12-03 09:00"));
    }

    #[test]
    fn disabling_leaves_a_running_run_alone_and_delete_refuses_one() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        set_enabled(&db, &id, false, at("2026-12-02 09:01"), &UTC).unwrap();
        assert_eq!(states(&db, &id), ["running"]);
        assert!(fake.stopped.borrow().is_empty());
        assert!(delete_task(&db, &id).is_err());
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 09:10")).unwrap();
        delete_task(&db, &id).unwrap();
        assert!(get_task(&db, &id).unwrap().is_none());
    }

    // ---- the run's session ----

    #[test]
    fn a_runs_session_is_the_runs_from_the_moment_it_exists_and_a_closed_run_gets_none() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let claimed = claim_due(&db, at("2026-12-02 09:00"), &UTC, &mut TickReport::default()).unwrap();
        let run_id = &claimed[0].run_id;
        let s = db.create_code_session_for_run(run_id, "/tmp", None, "claude", "default").unwrap();
        assert!(db.list_code_sessions().unwrap().iter().any(|x| x.id == s.id), "it can be listed");
        assert!(is_unattended(&db, &s.id), "and the first moment it can be listed it is already the run's, still `starting`");
        assert_eq!(open_run_sessions(&db).unwrap(), [s.id.clone()]);
        // Once the run is closed no session may be made for it, and nothing is left behind.
        on_prompt_done(&db, &Fake::new(&db), &s.id, "end_turn", at("2026-12-02 09:05")).unwrap();
        let before = db.list_code_sessions().unwrap().len();
        assert!(db.create_code_session_for_run(run_id, "/tmp", None, "claude", "default").is_err());
        assert_eq!(db.list_code_sessions().unwrap().len(), before, "a failed attach leaves no session row");
        assert_eq!(states(&db, &id), ["done"]);
    }

    #[test]
    fn a_stop_marker_belongs_to_one_stop_and_a_confirmed_old_agent_clears_it() {
        let (db, _dir) = db();
        let sid = format!("stopping-{}", new_id());
        let (first, second) = (hold_for_stop(&sid), hold_for_stop(&sid));
        assert!(is_unattended(&db, &sid), "no run, but its agent is being stopped");
        release_stop(&sid, first);
        assert!(is_unattended(&db, &sid), "an older stop's confirmation must not clear a newer stop's marker");
        release_stop(&sid, second);
        assert!(!is_unattended(&db, &sid));
        // A stop that failed leaves the marker; the next ordinary start, having itself confirmed the old agent
        // gone, clears it so the new agent starts attended.
        hold_for_stop(&sid);
        assert!(is_unattended(&db, &sid));
        stop_confirmed(&sid);
        assert!(!is_unattended(&db, &sid));
    }

    #[test]
    fn a_stop_that_failed_is_written_on_the_run_whatever_its_state_and_whichever_came_first() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::EveryMinutes { minutes: 15 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        // After the run ended `done`: the note is on the done run.
        t.tick(&db, &fake, at("2026-12-02 08:15"), &UTC).unwrap();
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 08:16")).unwrap();
        note_stop_failed(&db, "session-0").unwrap();
        let r = list_runs(&db, &id).unwrap();
        assert_eq!(r[0].state, "failed", "a run whose agent would not stop is not a success");
        assert!(r[0].reason.as_deref().unwrap().contains("did not stop"), "{:?}", r[0].reason);
        // Before the run was closed (the stop thread gave up first): closing the run must not erase the note.
        t.tick(&db, &fake, at("2026-12-02 08:30"), &UTC).unwrap();
        note_stop_failed(&db, "session-1").unwrap();
        on_blocked(&db, &fake, "session-1", "Bash", "{}", at("2026-12-02 08:31")).unwrap();
        let r = list_runs(&db, &id).unwrap();
        assert_eq!(r[0].state, "blocked");
        let reason = r[0].reason.as_deref().unwrap();
        assert!(reason.contains("did not stop") && reason.contains("blocked on a permission request"), "{reason}");
    }

    #[test]
    fn a_run_that_cannot_get_going_is_failed_with_the_reason_and_its_agent_stopped() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        on_start_failed(&db, &fake, "session-0", "the agent would not start", at("2026-12-02 09:01")).unwrap();
        let r = &list_runs(&db, &id).unwrap()[0];
        assert_eq!((r.state.as_str(), r.reason.as_deref()), ("failed", Some("the agent would not start")));
        assert_eq!(*fake.stopped.borrow(), ["session-0"]);
        note_stop_failed(&db, "session-0").unwrap();
        assert!(list_runs(&db, &id).unwrap()[0].reason.as_deref().unwrap().ends_with("the agent did not stop; stop it from its session"));
    }

    #[test]
    fn only_an_open_run_refuses_and_the_blocked_args_are_capped() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        assert!(refuse_unattended(&db, "session-0", "messaging").is_none());
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert!(refuse_unattended(&db, "session-0", "messaging").is_some());
        on_blocked(&db, &fake, "session-0", "Bash", &"x".repeat(ARGS_KEPT * 3), at("2026-12-02 09:01")).unwrap();
        assert_eq!(list_runs(&db, &id).unwrap()[0].args_json.as_deref().unwrap().len(), ARGS_KEPT);
        assert!(refuse_unattended(&db, "session-0", "messaging").is_none(), "after the run it is an ordinary session");
    }

    #[test]
    fn a_database_error_counts_as_unattended_and_judges_in_default_mode() {
        let (db, _dir) = db();
        let dir = crate::test_support::TestDir::new("pb", "sched-err");
        let cwd = dir.to_string_lossy().into_owned();
        let s = db.create_code_session(&cwd, None, "grok", "always-approve").unwrap();
        let call = serde_json::json!({"toolCallId": "t", "title": "Bash", "kind": "execute", "rawInput": {"command": "ls"}});
        let options = serde_json::json!([
            {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
        ]);
        let decide = || crate::code::decide_session_auto_approve(&dir, &db, &s.id, &cwd, &call, &options, false);
        assert!(!is_unattended(&db, &s.id));
        assert!(decide().is_some(), "an ordinary always-approve session approves a shell command");
        db.with_conn(|c| c.execute_batch("DROP TABLE scheduled_runs")).unwrap();
        assert!(is_unattended(&db, &s.id), "a database error must not read as attended");
        assert!(decide().is_none(), "and the mode it is judged in must not widen");
        // A run that can't be looked up is still stopped (the failed write after it is the error returned).
        let fake = Fake::new(&db);
        assert!(on_blocked(&db, &fake, &s.id, "Bash", "{}", 1).is_err());
        assert_eq!(*fake.stopped.borrow(), [s.id.clone()], "the agent was told to stop");
    }

    /// The agent is told to stop while the run is still open: there is no moment when the run is over but its
    /// process may still be going and its requests would be shown to a person.
    #[test]
    fn the_agent_is_stopped_before_the_run_is_closed() {
        struct Probe<'a>(&'a Db, std::cell::RefCell<Vec<bool>>);
        impl Runner for Probe<'_> {
            fn start(&self, _: &Task, _: &str, _: i64) -> Result<String, String> { unreachable!() }
            fn stop(&self, sid: &str) {
                self.1.borrow_mut().push(is_unattended(self.0, sid));
            }
        }
        let (db, _dir) = db();
        make(&db, &draft(Cadence::EveryMinutes { minutes: 15 }), at("2026-12-02 08:00"));
        let probe = Probe(&db, Default::default());
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        // blocked, finished, failed to start and timed out: each stops the agent while the run is still open.
        for (i, end) in ["blocked", "done", "start", "timeout"].into_iter().enumerate() {
            let now = at("2026-12-02 08:15") + (i as i64) * 15 * 60_000;
            let r = t.tick(&db, &fake, now, &UTC).unwrap();
            assert_eq!(r.started.len(), 1, "{end}");
            let sid = format!("session-{i}");
            match end {
                "blocked" => assert!(on_blocked(&db, &probe, &sid, "Bash", "{}", now + 1).unwrap()),
                "done" => assert!(on_prompt_done(&db, &probe, &sid, "end_turn", now + 1).unwrap()),
                "start" => on_start_failed(&db, &probe, &sid, "no", now + 1).unwrap(),
                _ => assert_eq!(expire(&db, &probe, now + RUN_CAP_MS).unwrap(), 1),
            }
        }
        assert_eq!(*probe.1.borrow(), [true, true, true, true], "the run was already closed when the agent was told to stop");
    }

    #[test]
    fn only_the_schedulers_own_prompt_for_its_open_run_gets_in() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        t.tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let own = format!("scheduled:{id}:{run_id}");
        assert!(refuse_prompt(&db, "session-0", &own).is_none(), "the scheduler's own prompt for its open run");
        // Everyone else is refused with the one text, whatever they call themselves.
        for origin in ["", "user", "desktop", "agent:node:other", "scheduled:t:some-other-run", "scheduled:", "scheduled:t"] {
            assert_eq!(refuse_prompt(&db, "session-0", origin).as_deref(), Some(PROMPT_REFUSAL), "{origin:?}");
        }
        assert_eq!(PROMPT_REFUSAL, "This session is running a scheduled task. Stop the run (or wait for it to end) to talk to it.");
        let reason = list_runs(&db, &id).unwrap()[0].reason.clone().unwrap();
        assert_eq!(reason.matches("refused: a prompt while the run was open").count(), 1, "noted once: {reason}");
        // The scheduler's origin does not work for another session.
        assert!(refuse_prompt(&db, "another-session", &own).is_some());
        // After the run: an ordinary prompt is fine, and the scheduler's origin is worth nothing.
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 09:05")).unwrap();
        assert!(refuse_prompt(&db, "session-0", "user").is_none());
        assert!(refuse_prompt(&db, "session-0", &own).is_some(), "a prompt delayed past its run's end is refused");
        // And a refusal after the run closed is not written onto it.
        let before = list_runs(&db, &id).unwrap()[0].reason.clone();
        assert!(refuse_inbound(&db, "session-0", "an inbound message").is_none() || list_runs(&db, &id).unwrap()[0].reason == before);
        assert_eq!(list_runs(&db, &id).unwrap()[0].reason, before, "a closed run's reason is left alone");
        assert!(!note_on_open_run(&db, "session-0", "a late note"), "no note lands on a run that has closed");
        assert_eq!(list_runs(&db, &id).unwrap()[0].reason, before);
    }

    #[test]
    fn restart_recovery_keeps_earlier_notes_and_a_run_session_is_remembered_in_any_state() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        assert!(is_run_session(&db, "session-0") && !is_run_session(&db, "some-ordinary-session"));
        refuse_inbound(&db, "session-0", "an inbound message");
        note_stop_failed(&db, "session-0").unwrap();
        startup(&db, at("2026-12-02 09:30")).unwrap();
        let r = &list_runs(&db, &id).unwrap()[0];
        let reason = r.reason.as_deref().unwrap();
        assert_eq!(r.state, "interrupted");
        for need in ["refused: an inbound message", "did not stop", "Patchbay closed during the run"] {
            assert!(reason.contains(need), "{need:?} lost: {reason}");
        }
        assert!(is_run_session(&db, "session-0"), "still a run's session once the run is over");
        startup(&db, at("2026-12-02 09:31")).unwrap();
        assert_eq!(list_runs(&db, &id).unwrap()[0].reason.as_deref().unwrap().matches("Patchbay closed").count(), 1);
    }

    #[test]
    fn only_the_desktop_app_starts_the_loop() {
        let started_by = |src: &str| src.contains("scheduler::spawn_loop");
        assert!(started_by(include_str!("desktop.rs")));
        for (name, src) in [("lib.rs", include_str!("lib.rs")), ("web.rs", include_str!("web.rs")), ("bin/patchbayd.rs", include_str!("bin/patchbayd.rs"))] {
            assert!(!started_by(src), "{name} must not start the scheduler");
        }
    }

    // ---- run now ----

    #[test]
    fn run_now_starts_the_confirmed_task_without_moving_its_next_slot() {
        let (db, _dir) = db();
        let d = draft(Cadence::Daily { hour: 9, minute: 0 });
        let id = make(&db, &d, at("2026-12-02 08:00"));
        let next = get_task(&db, &id).unwrap().unwrap().next_run_at;
        let fake = Fake::new(&db);
        let run_id = run_now(&db, &fake, &id, &d.digest(), at("2026-12-02 08:30"), &UTC).unwrap();
        assert_eq!(*fake.at_start.borrow(), [("starting".to_owned(), next)], "the row is committed before the start, the next slot untouched");
        let r = find_run(&db, &run_id).unwrap().unwrap();
        assert_eq!((r.state.as_str(), r.session_id.as_deref()), ("running", Some("session-0")));
        assert_eq!(get_task(&db, &id).unwrap().unwrap().next_run_at, next);
    }

    #[test]
    fn run_now_refuses_a_disabled_task_a_stale_digest_an_open_run_and_a_full_scheduler() {
        let (db, _dir) = db();
        let d = draft(Cadence::Daily { hour: 9, minute: 0 });
        let id = make(&db, &d, at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let now = at("2026-12-02 08:30");
        assert!(run_now(&db, &fake, &id, "not-the-digest", now, &UTC).is_err(), "a digest that was not confirmed");
        set_enabled(&db, &id, false, now, &UTC).unwrap();
        assert!(run_now(&db, &fake, &id, &d.digest(), now, &UTC).is_err(), "a disabled task");
        set_enabled(&db, &id, true, now, &UTC).unwrap();
        run_now(&db, &fake, &id, &d.digest(), now, &UTC).unwrap();
        assert!(run_now(&db, &fake, &id, &d.digest(), now, &UTC).is_err(), "one open run per task");
        // Two runs open elsewhere fill MAX_OPEN_RUNS.
        let mut other = d.clone();
        other.name = "other".into();
        let id2 = make(&db, &other, now);
        run_now(&db, &fake, &id2, &other.digest(), now, &UTC).unwrap();
        let mut third = d.clone();
        third.name = "third".into();
        let id3 = make(&db, &third, now);
        let before = list_runs(&db, &id3).unwrap().len();
        assert!(run_now(&db, &fake, &id3, &third.digest(), now, &UTC).is_err(), "MAX_OPEN_RUNS holds");
        assert_eq!(list_runs(&db, &id3).unwrap().len(), before, "a refused run writes no row");
    }

    #[test]
    fn run_now_records_a_failed_start_and_frees_the_slot() {
        let (db, _dir) = db();
        let d = draft(Cadence::Daily { hour: 9, minute: 0 });
        let id = make(&db, &d, at("2026-12-02 08:00"));
        let mut fake = Fake::new(&db);
        fake.fail = true;
        let run_id = run_now(&db, &fake, &id, &d.digest(), at("2026-12-02 08:30"), &UTC).unwrap();
        assert_eq!(find_run(&db, &run_id).unwrap().unwrap().state, "failed");
        assert!(open_run_sessions(&db).unwrap().is_empty());
    }

    // ---- take over ----

    struct Host<'a> {
        db: &'a Db,
        run_id: &'a str,
        turn: std::cell::Cell<bool>,
        cancels: std::cell::Cell<usize>,
        state_at_cancel: RefCell<Option<String>>,
        unattended_at_poll: std::cell::Cell<Option<bool>>,
        on_poll: RefCell<Option<Box<dyn FnMut() + 'a>>>,
    }

    impl<'a> Host<'a> {
        fn new(db: &'a Db, run_id: &'a str) -> Self {
            Host {
                db,
                run_id,
                turn: true.into(),
                cancels: 0.into(),
                state_at_cancel: RefCell::new(None),
                unattended_at_poll: std::cell::Cell::new(None),
                on_poll: RefCell::new(None),
            }
        }
        fn with_turn_ending(self, f: impl FnMut() + 'a) -> Self {
            *self.on_poll.borrow_mut() = Some(Box::new(f));
            self
        }
        /// No turn in flight: the cancel has already taken effect.
        fn idle(self) -> Self {
            self.turn.set(false);
            self
        }
    }

    impl TakeOverHost for Host<'_> {
        fn cancel_turn(&self, _session_id: &str) {
            self.cancels.set(self.cancels.get() + 1);
            *self.state_at_cancel.borrow_mut() = find_run(self.db, self.run_id).unwrap().map(|r| r.state);
        }
        fn turn_running(&self, session_id: &str) -> bool {
            // The turn's last step must still be judged unattended (the bridge then allows only
            // UNATTENDED_ACTIONS) until the run is closed.
            self.unattended_at_poll.set(Some(is_unattended(self.db, session_id)));
            if let Some(mut f) = self.on_poll.borrow_mut().take() {
                f();
                self.turn.set(false);
            }
            self.turn.get()
        }
    }

    #[tokio::test]
    async fn take_over_rechecks_a_session_attached_after_its_read() {
        let (db, _dir) = db();
        let now = at("2026-12-02 09:00");
        make(
            &db,
            &draft(Cadence::Daily { hour: 9, minute: 0 }),
            at("2026-12-02 08:00"),
        );
        let mut claimed = claim_due(&db, now, &UTC, &mut TickReport::default()).unwrap();
        let run_id = claimed.pop().unwrap().run_id;
        let snapshot = find_run(&db, &run_id).unwrap().unwrap();
        assert!(snapshot.session_id.is_none());
        let session = db
            .create_code_session_for_run(&run_id, "/tmp", None, "claude", "default")
            .unwrap();
        let host = Host::new(&db, &run_id).with_turn_ending(|| {});

        let taken = take_over_observed_run(
            &db,
            &host,
            snapshot,
            now,
            Wait::from_secs(1),
            Wait::from_millis(1),
        )
        .await
        .unwrap();

        assert_eq!(taken.as_deref(), Some(session.id.as_str()));
        assert_eq!(host.cancels.get(), 1);
        assert_eq!(host.state_at_cancel.borrow().as_deref(), Some("starting"));
        assert!(was_taken_over(&db, &run_id));
    }

    #[tokio::test]
    async fn take_over_cancels_first_then_ends_the_run_and_keeps_the_agent() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let sid = unique_session(&db, &id);
        let next = get_task(&db, &id).unwrap().unwrap().next_run_at;
        let host = Host::new(&db, &run_id).with_turn_ending(|| {});
        let out = take_over_with(&db, &host, &run_id, at("2026-12-02 09:01"), Wait::from_secs(1), Wait::from_millis(1)).await.unwrap();
        assert_eq!(out.as_deref(), Some(sid.as_str()));
        assert_eq!(host.cancels.get(), 1, "the in-flight turn was cancelled");
        assert_eq!(host.state_at_cancel.borrow().as_deref(), Some("running"), "cancelled before the run was closed");
        assert_eq!(host.unattended_at_poll.get(), Some(true), "the finishing turn was still judged unattended (only UNATTENDED_ACTIONS)");
        let r = find_run(&db, &run_id).unwrap().unwrap();
        assert_eq!(r.state, "interrupted");
        assert_eq!(r.reason.as_deref(), Some("taken over by you"));
        assert!(r.ended_at.is_some());
        assert!(!stopping().contains_key(&sid), "no marker was present and none is created");
        assert!(!is_unattended(&db, &sid), "it is an ordinary session now");
        assert!(refuse_prompt(&db, &sid, "user").is_none());
        assert_eq!(get_task(&db, &id).unwrap().unwrap().next_run_at, next);
        assert!(fake.stopped.borrow().is_empty(), "the agent is kept, not stopped");
        assert!(take_over_with(&db, &host, &run_id, at("2026-12-02 09:02"), Wait::from_millis(20), Wait::from_millis(1)).await.is_err());
    }

    #[tokio::test]
    async fn a_turn_ending_during_take_over_neither_stops_the_agent_nor_ends_the_run_twice() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let sid = unique_session(&db, &id);
        let host = Host::new(&db, &run_id).with_turn_ending(|| {
            on_prompt_done(&db, &fake, &sid, "cancelled", at("2026-12-02 09:01")).unwrap();
        });
        let out = take_over_with(&db, &host, &run_id, at("2026-12-02 09:01"), Wait::from_secs(1), Wait::from_millis(1)).await.unwrap();
        assert_eq!(out.as_deref(), Some(sid.as_str()));
        assert!(fake.stopped.borrow().is_empty(), "the prompt's end did not stop the agent");
        let r = find_run(&db, &run_id).unwrap().unwrap();
        assert_eq!((r.state.as_str(), r.reason.as_deref()), ("interrupted", Some("taken over by you")), "one final state, not the turn's");
        assert!(r.ended_at.is_some());
    }

    #[tokio::test]
    async fn the_conditional_close_never_rewrites_an_ended_run() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 09:01")).unwrap();
        let ended = find_run(&db, &run_id).unwrap().unwrap().ended_at;
        assert!(close_taken_over(&db, &run_id, Some("session-0"), 9999).is_err());
        let r = find_run(&db, &run_id).unwrap().unwrap();
        assert_eq!((r.state.as_str(), r.ended_at), ("done", ended), "an ended run is not rewritten or re-stamped");
    }

    #[tokio::test]
    async fn a_run_that_ends_first_makes_take_over_refuse() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        on_prompt_done(&db, &fake, "session-0", "end_turn", at("2026-12-02 09:01")).unwrap();
        let host = Host::new(&db, &run_id);
        assert!(take_over_with(&db, &host, &run_id, at("2026-12-02 09:02"), Wait::from_millis(20), Wait::from_millis(1)).await.is_err());
        assert_eq!(host.cancels.get(), 0, "an ended run is not touched");
    }

    #[tokio::test]
    async fn take_over_gives_up_after_the_bound_and_leaves_the_run_open() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let sid = unique_session(&db, &id);
        let host = Host::new(&db, &run_id);
        let err = take_over_with(&db, &host, &run_id, at("2026-12-02 09:01"), Wait::from_millis(20), Wait::from_millis(1)).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "The run is still working and didn't stop its current step. Try again, or stop the session."
        );
        let r = find_run(&db, &run_id).unwrap().unwrap();
        assert_eq!((r.state.as_str(), r.ended_at, r.reason.as_deref()), ("running", None, None), "the run is unchanged");
        assert!(!taking_over(&sid), "TAKING_OVER is cleared, so a retry is not refused as already in progress");
        assert!(is_unattended(&db, &sid), "still unattended");
        // The retry proceeds: the run is closed here.
        let retry = Host::new(&db, &run_id).idle();
        assert_eq!(take_over_with(&db, &retry, &run_id, at("2026-12-02 09:02"), Wait::from_secs(1), Wait::from_millis(1)).await.unwrap().as_deref(), Some(sid.as_str()));

        // With a stop in flight the marker stays, and a retry is refused by it (H2), not by TAKING_OVER.
        let id2 = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run2 = list_runs(&db, &id2).unwrap()[0].id.clone();
        let sid2 = unique_session(&db, &id2);
        let token = hold_for_stop(&sid2);
        let host2 = Host::new(&db, &run2).idle();
        take_over_with(&db, &host2, &run2, at("2026-12-02 09:01"), Wait::from_millis(20), Wait::from_millis(1)).await.unwrap_err();
        assert!(stopping().contains_key(&sid2), "the marker is untouched");
        assert_eq!(find_run(&db, &run2).unwrap().unwrap().state, "running");
        let err = take_over_with(&db, &host2, &run2, at("2026-12-02 09:02"), Wait::from_millis(20), Wait::from_millis(1)).await.unwrap_err();
        assert_eq!(err.to_string(), "This run is already ending on its own. Open its session once it has stopped.");
        release_stop(&sid2, token);
    }

    #[tokio::test]
    async fn a_failed_write_keeps_the_marker_so_the_session_stays_unattended() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let sid = unique_session(&db, &id);
        db.with_conn(|c| c.execute_batch("CREATE TRIGGER no_close BEFORE UPDATE ON scheduled_runs BEGIN SELECT RAISE(ABORT, 'boom'); END;"))
            .unwrap();
        let host = Host::new(&db, &run_id).idle();
        assert!(take_over_with(&db, &host, &run_id, at("2026-12-02 09:01"), Wait::from_secs(1), Wait::from_millis(1)).await.is_err());
        assert_eq!(find_run(&db, &run_id).unwrap().unwrap().state, "running", "a failed write leaves the run open");
        assert!(is_unattended(&db, &sid), "and unattended");
        assert!(!stopping().contains_key(&sid), "no marker was created");
    }

    #[tokio::test]
    async fn take_over_waits_for_a_prompt_being_admitted_and_a_late_scheduled_prompt_is_refused() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let sid = unique_session(&db, &id);
        let origin = format!("scheduled:{id}:{run_id}");
        // A prompt is between its refusal check and the agent taking it: it holds the admission lock.
        let admitted = crate::chatgpt_fence::admission(&sid).await;
        let host = Host::new(&db, &run_id).with_turn_ending(|| {});
        let fut = take_over_with(&db, &host, &run_id, at("2026-12-02 09:01"), Wait::from_secs(1), Wait::from_millis(1));
        tokio::pin!(fut);
        assert!(tokio::time::timeout(Wait::from_millis(30), &mut fut).await.is_err(), "Take over waits for the admitted prompt");
        assert_eq!(host.cancels.get(), 0, "nothing is cancelled while a prompt is being admitted");
        drop(admitted);
        let out = tokio::time::timeout(Wait::from_secs(2), fut).await.unwrap().unwrap();
        assert_eq!(out.as_deref(), Some(sid.as_str()));
        // A scheduled prompt arriving after the close is refused by the shared prompt boundary.
        assert_eq!(refuse_prompt(&db, &sid, &origin).as_deref(), Some(PROMPT_REFUSAL));
    }

    #[tokio::test]
    async fn take_over_refuses_a_run_whose_stop_is_already_in_flight() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        Ticker::default().tick(&db, &fake, at("2026-12-02 09:00"), &UTC).unwrap();
        let run_id = list_runs(&db, &id).unwrap()[0].id.clone();
        let sid = unique_session(&db, &id);
        let token = hold_for_stop(&sid);
        let host = Host::new(&db, &run_id).idle();
        let err = take_over_with(&db, &host, &run_id, at("2026-12-02 09:01"), Wait::from_secs(1), Wait::from_millis(1)).await.unwrap_err();
        assert_eq!(err.to_string(), "This run is already ending on its own. Open its session once it has stopped.");
        assert_eq!(find_run(&db, &run_id).unwrap().unwrap().state, "running", "nothing was written");
        assert!(stopping().contains_key(&sid), "the stop's marker is kept");
        release_stop(&sid, token);
    }

    #[test]
    fn tasks_and_runs_serialize_in_camel_case() {
        let (db, _dir) = db();
        make(&db, &draft(Cadence::Daily { hour: 9, minute: 0 }), 0);
        let v = serde_json::to_value(&list_tasks(&db).unwrap()[0]).unwrap();
        assert!(v.get("next_run_at").is_none() && v.get("nextRunAt").is_some(), "{v}");
        assert!(v["draft"].get("modelRef").is_some(), "{v}");
        let d: TaskDraft = serde_json::from_value(serde_json::json!({
            "name": "n", "prompt": "p", "agent": "claude", "modelRef": null, "cwd": "/", "cadence": { "kind": "hourly", "minute": 5 }
        }))
        .unwrap();
        assert_eq!(d.cadence, Cadence::Hourly { minute: 5 });
        assert_eq!(d.model_ref, None);
    }

    #[test]
    fn recent_runs_are_capped_newest_first() {
        let (db, _dir) = db();
        let id = make(&db, &draft(Cadence::EveryMinutes { minutes: 15 }), at("2026-12-02 08:00"));
        let fake = Fake::new(&db);
        let mut t = Ticker::default();
        for m in [15, 30, 45] {
            t.tick(&db, &fake, at(&format!("2026-12-02 08:{m}")), &UTC).unwrap();
        }
        let runs = recent_runs(&db, 2).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].scheduled_for, at("2026-12-02 08:45"));
        assert_eq!(list_runs(&db, &id).unwrap().len(), 3);
    }

    #[test]
    fn no_mesh_method_reaches_a_scheduled_task() {
        // The direct mesh RPC handler has no scheduled_ arm. (Its origin fence mentions
        // `scheduled:`, which is the origin, not a method.)
        let rpc = include_str!("lib.rs").split("impl mesh::RpcHandler for MeshRpc").nth(1).unwrap();
        let rpc = rpc.split("fn event").next().unwrap();
        assert!(!rpc.contains("\"scheduled_"), "a mesh RPC method would let a peer reach a scheduled task");
    }

    // ---- storage and doors ----

    #[test]
    fn reopening_the_database_keeps_tasks_and_runs() {
        let _dir = crate::test_support::TestDir::new("pb", "sched");
        let path = _dir.join("db.sqlite");
        let id = make(&Db::open(&path).unwrap(), &draft(Cadence::Daily { hour: 9, minute: 0 }), 0);
        assert!(get_task(&Db::open(&path).unwrap(), &id).unwrap().is_some());
    }

    #[test]
    fn scheduled_tables_are_never_synced() {
        assert!(crate::mesh::sync::TABLES.iter().all(|t| !t.name.contains("schedul")));
    }
}
