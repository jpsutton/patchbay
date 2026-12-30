//! Around the reset of a usage limit: messages to a limited session are held (`held.rs`), and one timer
//! ([`reset_tick`]) then starts the waiting sessions one after another, both for held messages and for the
//! "Continue after reset" prompt.
//!
//! A release goes through the same checks and the same delivery as a message sent now
//! ([`check_delivery`], [`start_and_prompt`]): who sent it, what the session is and which approval mode it
//! has are read again at that moment. The row holds only ids, the text and times.

use super::*;
use code::plan_limits::now;
use held::Held;

/// A reset further away than this is not waited for.
const MAX_AHEAD_SECS: i64 = 7 * 24 * 60 * 60;

/// Opens the line a held message ends with. Inside the body: the header and the footer around it are
/// parsed in two places (`turn_failure::peer_body`, `src/lib/agentMessage.ts`).
const HELD_LINE: &str = "\n\n(Patchbay held this message since ";

const PLAN_RESUME_PROMPT: &str = "Patchbay stopped your last turn at the Claude plan's usage limit. The limit has reset, so continue where you left off.";
const CURSOR_RESUME_PROMPT: &str =
    "Patchbay stopped your last turn at the Cursor plan's usage limit. The cycle has reset, so continue where you left off.";

fn local_time(secs: i64) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::from_timestamp(secs, 0).map(|t| t.with_timezone(&chrono::Local))
}

/// Hold a message to `target` when the session is at a usage limit with a reset at most a week away, and
/// answer its sender. `None`: not limited, or nothing to wait for, so it is delivered as usual. Refused
/// without starting the agent when the message can't wait and couldn't be delivered either.
pub(crate) fn hold_if_limited(
    state: &AppState,
    from_node: &str,
    source: &str,
    target: &CodeSession,
    message: &str,
    notice_title: Option<&str>,
) -> anyhow::Result<Option<serde_json::Value>> {
    let (prefs, now) = (prefs::load(&state.db), now());
    let Some(limit) = session_limit(state, &prefs, target, now) else { return Ok(None) };
    let refusal = limit_refusal(state, &prefs, &target.id, &format!("agent:{from_node}:{source}"));
    let Some(until) = limit.until.filter(|t| *t > now && *t - now <= MAX_AHEAD_SECS) else {
        return match refusal {
            Some(why) if limit.until.is_some() => {
                Err(anyhow::anyhow!("{why} The reset is more than 7 days away, too far to hold the message until then."))
            }
            Some(why) => Err(anyhow::anyhow!(why)),
            None => Ok(None),
        };
    };
    let id = new_id();
    let new = held::New { id: &id, target: &target.id, source_node: from_node, source, body: message, notice_title };
    match held::hold(&state.db, &new, until * 1000, db::now_ms())? {
        held::Hold::Held => {
            log_delivery(state, &id, source, &target.id, "held");
            Ok(Some(serde_json::json!({
                "targetSessionId": target.id,
                "targetTitle": target.title,
                "delivery": "held",
                "messageId": id,
                "accepted": true,
                "heldUntil": until * 1000,
                "heldUntilLocal": local_time(until).map(|t| t.to_rfc3339()),
                "note": agent_messaging::delivery_note("held"),
            })))
        }
        held::Hold::Duplicate(prior) => Ok(Some(duplicate_answer(target, &prior))),
        held::Hold::Full { pair } => {
            let why = refusal.unwrap_or_else(|| format!("Not sent. {} is at its usage limit.", recipient_name(state, &target.id)));
            let full = if pair {
                format!("{} messages from you already wait there for the reset", held::MAX_PER_PAIR)
            } else {
                format!("{} messages already wait there for the reset", held::MAX_PER_TARGET)
            };
            anyhow::bail!("{why} It can't be held either: {full}.")
        }
        held::Hold::Spent => Ok(None),
    }
}

fn log_delivery(state: &AppState, id: &str, source: &str, target: &str, delivery: &str) {
    if let Some(bridge) = state.agent_message_bridge.get() {
        bridge.log_message_delivery(id, source, target, delivery);
    }
}

/// The body a peer message was sent with, out of the prompt it was delivered as.
fn sent_body(prompt: &str, held_before: bool) -> Option<&str> {
    let body = turn_failure::sent_peer_body(prompt)?;
    let line = body.rfind(HELD_LINE).filter(|_| held_before && body.ends_with(')'));
    Some(line.map_or(body, |at| &body[..at]))
}

/// Whether the session waits for its own "Continue after reset" prompt: that goes first, and carries on
/// the stopped turn, so its messages are not sent again.
fn continue_pending(state: &AppState, id: &str) -> bool {
    [&state.code.plan.sessions, &state.code.cursor_plan.sessions].iter().any(|s| s.resumes().contains_key(id))
}

/// A turn that carried `m` ended on a usage limit: hold the message again, unless the turn used a tool
/// (a replay could repeat its side effects), the session continues by itself, or it was held too often.
/// Returns the reset it waits for (Unix seconds).
pub(crate) fn hold_again(
    state: &AppState,
    target_id: &str,
    m: &turn_failure::TurnMessage,
    failure: &turn_failure::Failure,
    tool_calls: u32,
) -> Option<u64> {
    if !turn_failure::may_rewake(failure, tool_calls) || continue_pending(state, target_id) {
        return None;
    }
    let (from_node, source) = m.origin.strip_prefix("agent:")?.split_once(':')?;
    // One of Patchbay's own notices, known by the id it was sent under, stays one: it still goes out when the
    // session it is about is archived or gone.
    let notice_title = (from_node == state.mesh.node_id() && state.turn_notices.was_notice(&m.id))
        .then(|| state.db.get_code_session(source).ok().flatten().map_or_else(|| source.to_owned(), |s| s.title));
    let (_, target) = check_delivery(state, from_node, source, target_id, notice_title.as_deref()).ok()?;
    let now = now();
    let until = failure
        .resets_at
        .and_then(|t| i64::try_from(turn_failure::reset_seconds(t)).ok())
        .or_else(|| session_limit(state, &prefs::load(&state.db), &target, now)?.until)?
        .max(now);
    if until - now > MAX_AHEAD_SECS {
        return None;
    }
    let body = sent_body(&m.text, held::known(&state.db, &m.id).ok()?)?;
    let new = held::New { id: &m.id, target: target_id, source_node: from_node, source, body, notice_title: notice_title.as_deref() };
    match held::hold_again(&state.db, &new, until * 1000, db::now_ms()) {
        Ok(held::Hold::Held) => {
            log_delivery(state, &m.id, source, target_id, "held");
            u64::try_from(until).ok()
        }
        Ok(held::Hold::Duplicate(_)) => u64::try_from(until).ok(),
        Ok(held::Hold::Full { .. } | held::Hold::Spent) => None,
        Err(e) => {
            tracing::error!("message {} could not be held again: {e:#}", m.id);
            None
        }
    }
}

/// Withdraw a message `source` (a session on `node`, the computer the call came from) has waiting here.
pub(crate) fn cancel_here(state: &AppState, node: &str, source: &str, target: &str, id: &str) -> anyhow::Result<serde_json::Value> {
    match held::cancel(&state.db, id, target, node, source, db::now_ms())? {
        held::Cancel::Cancelled => {
            log_delivery(state, id, source, target, "cancelled");
            Ok(serde_json::json!({ "targetSessionId": target, "messageId": id, "cancelled": true }))
        }
        held::Cancel::Delivering => anyhow::bail!("not cancelled: the message is being delivered now"),
        held::Cancel::Delivered => anyhow::bail!("not cancelled: the message was already delivered"),
        held::Cancel::Unknown => anyhow::bail!("not cancelled: you have no message with that id waiting for that session"),
    }
}

/// The `cancel_held_agent_message` tool: the session's host has the message.
pub(crate) async fn cancel_held_message(state: &AppState, source: &str, target: &str, id: &str) -> anyhow::Result<serde_json::Value> {
    let me = state.mesh.node_id();
    let host = state.db.get_code_session(target)?.and_then(|s| s.host_node).filter(|h| h != me);
    let Some(host) = host else { return cancel_here(state, me, source, target, id) };
    let params = serde_json::json!({ "sourceSessionId": source, "targetSessionId": target, "messageId": id });
    state.mesh.rpc(&host, "code.held_cancel", params).await.map_err(|e| {
        if e.to_string().contains("unknown request") {
            anyhow::anyhow!("not cancelled: {} runs an older Patchbay that can't cancel messages; update it", state.mesh.member_name(&host))
        } else {
            e
        }
    })
}

/// Take every message waiting for a session that is about to go, for [`drop_claimed`].
pub(crate) fn take_waiting(state: &AppState, target: &str) -> Vec<Held> {
    held::claim_for(&state.db, target).unwrap_or_else(|e| {
        tracing::error!("messages held for {target} could not be dropped: {e:#}");
        Vec::new()
    })
}

/// Drop every message waiting for a session that is about to go, and tell the senders until `deadline`.
pub(crate) async fn drop_waiting(state: &AppState, target: &str, reason: &str, deadline: std::time::Instant) {
    drop_claimed(state, take_waiting(state, target), reason, Some(deadline)).await;
}

/// End messages taken from the table. Each sender is told once, in one notice for all of its own; nobody
/// is told about a notice of Patchbay's own. Told first, ended after: a crash between the two tells a
/// sender twice rather than never. Past the `deadline` nobody more is told, and the rest still ends.
pub(crate) async fn drop_claimed(state: &AppState, rows: Vec<Held>, reason: &str, deadline: Option<std::time::Instant>) {
    let mut by_sender: std::collections::BTreeMap<(String, String, String), Vec<Held>> = Default::default();
    for r in rows {
        by_sender.entry((r.target.clone(), r.source_node.clone(), r.source.clone())).or_default().push(r);
    }
    for ((target, _, source), rows) in by_sender {
        let ids: Vec<&str> = rows
            .iter()
            .filter(|r| r.notice_title.is_none() && !state.turn_notices.was_notice(&r.id) && !turn_failure::is_notice_text(&r.body))
            .map(|r| r.id.as_str())
            .collect();
        if !ids.is_empty() {
            let title = state.db.get_code_session(&target).ok().flatten().map_or_else(|| target.clone(), |s| s.title);
            let text = turn_failure::held_dropped_text(&ids, &title, &target, reason);
            let sent = send_by(deadline, send_agent_message_as(state, state.mesh.node_id(), &target, &source, &text, Some(&title))).await;
            mark_notice_sent(&state.turn_notices, &sent);
            note_notice_failure(state, &source, &target, sent);
        }
        for r in &rows {
            if let Err(e) = held::dropped(&state.db, &r.id, reason, db::now_ms()) {
                tracing::error!("held message {} could not be ended: {e:#}", r.id);
            }
            log_delivery(state, &r.id, &r.source, &r.target, "dropped");
        }
    }
}

/// Whether the computer a message came from still belongs to this mesh.
fn is_member(state: &AppState, node: &str) -> bool {
    node == state.mesh.node_id() || mesh::members::get(&state.db, node).ok().flatten().is_some_and(|m| !m.is_removed())
}

enum NotReleased {
    /// Not now, and nothing is wrong: a later tick tries again.
    Wait,
    /// Never: the reason, and whether the sender hears it.
    Drop { reason: &'static str, tell: bool },
    Failed(&'static str),
}

async fn deliver_held(state: &AppState, row: &Held, now: i64) -> Result<code::acp::Delivery, NotReleased> {
    use NotReleased::{Drop, Failed, Wait};
    if !is_member(state, &row.source_node) {
        return Err(Drop { reason: "the sender's computer left the mesh", tell: false });
    }
    let (title, target) = check_delivery(state, &row.source_node, &row.source, &row.target, row.notice_title.as_deref()).map_err(|e| match e {
        Undeliverable::Closing | Undeliverable::Moving | Undeliverable::Unattended(_) => Wait,
        Undeliverable::Db(_) => Failed("db"),
        Undeliverable::Source(_) => Drop { reason: "the sending session is archived or gone", tell: false },
        Undeliverable::Missing | Undeliverable::Archived => Drop { reason: "the session was archived or deleted", tell: true },
        Undeliverable::Elsewhere => Drop { reason: "the session is no longer on this computer", tell: true },
        Undeliverable::Fenced(_) => Drop { reason: "the session now takes prompts from its own window only", tell: true },
    })?;
    // The limit once more, right before the start: another session on the account may have used it up.
    if limited_at_reset(state, &prefs::load(&state.db), &target, now).is_some() || state.code.is_busy(&target.id) {
        return Err(Wait);
    }
    let since = local_time(row.held_at / 1000).map(|t| t.format("%Y-%m-%d %H:%M %:z").to_string()).unwrap_or_default();
    let text = format!("{}{HELD_LINE}{since}, because this session was at its usage limit.)", row.body);
    start_and_prompt(state, &title, &row.source_node, &row.source, &target, &text, &row.id).await.map_err(|e| {
        // The session is busy taking another message, or cannot be started yet: no failed attempt, a later
        // tick tries again.
        if [crate::STILL_TAKING, crate::STILL_STARTING].contains(&e.to_string().as_str()) { Wait } else { Failed(agent_messaging::notice_failure_kind(&e)) }
    })
}

/// Deliver one waiting message. It is taken first, so nothing else delivers or cancels it meanwhile.
pub(crate) async fn release(state: &AppState, id: &str, now: i64) {
    let row = match held::claim(&state.db, id) {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(e) => return tracing::error!("held message {id} could not be taken: {e:#}"),
    };
    let origin = format!("agent:{}:{}", row.source_node, row.source);
    match deliver_held(state, &row, now).await {
        Ok(delivery) => {
            // `on_code_event` marked it when the prompt went out; this is for a write that failed there.
            // A message queued behind a turn that began meanwhile stays `delivering` until its own.
            if delivery != code::acp::Delivery::Queued
                && let Err(e) = held::delivered(&state.db, id, &row.target, &origin)
            {
                tracing::error!("held message {id} was delivered but not marked: {e:#}");
            }
            agent_messaging::remember_delivery(&row.source, &row.target, &row.body, id);
            let how = if delivery == code::acp::Delivery::Queued { "queued" } else { "sent" };
            log_delivery(state, id, &row.source, &row.target, how);
        }
        Err(NotReleased::Wait) => {
            if let Err(e) = held::put_back(&state.db, id, false) {
                tracing::error!("held message {id} could not be put back: {e:#}");
            }
        }
        Err(NotReleased::Drop { reason, tell: true }) => drop_claimed(state, vec![row], reason, None).await,
        Err(NotReleased::Drop { reason, tell: false }) => {
            tracing::warn!("held message {id} dropped: {reason}");
            if let Err(e) = held::dropped(&state.db, id, reason, db::now_ms()) {
                tracing::error!("held message {id} could not be ended: {e:#}");
            }
            log_delivery(state, id, &row.source, &row.target, "dropped");
        }
        Err(NotReleased::Failed(kind)) => {
            let attempts = held::put_back(&state.db, id, true).unwrap_or_default();
            tracing::warn!(kind, attempts, "held message {id} could not be delivered");
            if attempts < held::MAX_ATTEMPTS {
                state.held.back_off(id, attempts, now);
            } else if let Ok(Some(row)) = held::claim(&state.db, id) {
                drop_claimed(state, vec![row], "the session could not be started", None).await;
            }
        }
    }
}

/// The session's limit, counting one that reset less than a minute ago.
fn limited_at_reset(state: &AppState, prefs: &prefs::Preferences, s: &CodeSession, now: i64) -> Option<code::session_limit::SessionLimit> {
    session_limit(state, prefs, s, now - RESUME_GRACE_SECS)
}

/// The sessions sharing one start a minute: those on the same plan account, or without one, those of the
/// same agent.
fn slot_key(state: &AppState, prefs: &prefs::Preferences, s: &CodeSession) -> String {
    plan_account_for(state, prefs, s).map_or_else(|| format!("agent:{}", s.agent), |(account, _)| account)
}

#[derive(Clone, Copy)]
enum Guard {
    Plan,
    Cursor,
}

impl Guard {
    fn sessions(self, state: &AppState) -> &code::plan_limits::PlanSessions {
        match self {
            Guard::Plan => &state.code.plan.sessions,
            Guard::Cursor => &state.code.cursor_plan.sessions,
        }
    }

    fn save(self, state: &AppState) {
        match self {
            Guard::Plan => save_resumes(state),
            Guard::Cursor => save_cursor_resumes(state),
        }
    }
}

enum Start {
    Continue(Guard, CodeSession),
    Release(String),
}

/// Prompt the session to carry on. Not capped (pb-20261107-12): this restarts a session that was running
/// when the usage limit hit, so it is bounded by the earlier live count; it can only exceed a creator's cap
/// by the replacements that creator made while those children were stopped.
async fn continue_session(state: &AppState, guard: Guard, s: &CodeSession, now: i64) -> anyhow::Result<()> {
    if let Some(limit) = limited_at_reset(state, &prefs::load(&state.db), s, now) {
        guard.sessions(state).schedule_resume(&s.id, limit.until.unwrap_or(now));
        guard.save(state);
        return Ok(());
    }
    if !state.code.is_running(&s.id) {
        code_start_local(state, s.id.clone()).await?;
    }
    tracing::info!("usage limit: resuming {}", s.id);
    let (text, origin) = match guard {
        Guard::Plan => (PLAN_RESUME_PROMPT, state.mesh.node_id()),
        Guard::Cursor => (CURSOR_RESUME_PROMPT, "system"),
    };
    code_prompt_local(state, s.id.clone(), text.into(), Vec::new(), Vec::new(), origin.into(), None, false).await?;
    Ok(())
}

/// The sessions a guard stopped whose limit has reset. One that moved on by itself leaves the list.
fn due_continues(state: &AppState, prefs: &prefs::Preferences, guard: Guard, now: i64) -> Vec<CodeSession> {
    let sessions = guard.sessions(state);
    let setting = match guard {
        Guard::Plan => &prefs.usage_limit,
        Guard::Cursor => &prefs.cursor_usage_limit,
    };
    if !setting.enabled || !setting.auto_resume {
        if sessions.clear_resumes() {
            guard.save(state);
        }
        return Vec::new();
    }
    let (mut due, mut changed) = (Vec::new(), false);
    for (id, _) in sessions.resumes().into_iter().filter(|(_, at)| *at <= now - RESUME_GRACE_SECS) {
        let Ok(session) = state.db.get_code_session(&id) else { continue };
        let Some(s) = session.filter(|s| {
            s.archived_at.is_none()
                && hosted_here(state, s)
                && !state.code.is_busy(&id)
                && (matches!(guard, Guard::Plan) || on_cursor_session(state, &id))
        }) else {
            changed |= sessions.cancel_resume(&id);
            continue;
        };
        if state.code.is_moving(&id) {
            continue;
        }
        // Another of its windows may still hold, or the reset moved.
        match limited_at_reset(state, prefs, &s, now) {
            None => due.push(s),
            Some(l) => {
                if let Some(until) = l.until {
                    sessions.schedule_resume(&id, until);
                    changed = true;
                }
            }
        }
    }
    if changed {
        guard.save(state);
    }
    due
}

/// Every 30 seconds: drop what can't be delivered any more, then start at most one waiting session per
/// account a minute, each only while its account is below the limit. The limit is asked afresh every time
/// and no reset time is stored, so a reset that moves needs nothing. Every start runs in a task of its
/// own: one that hangs holds up no other session. `now` in Unix seconds.
pub(crate) fn reset_tick(state: &AppState, now: i64) -> Vec<tokio::task::JoinHandle<()>> {
    let mut tasks = Vec::new();
    if state.shutting_down.load(std::sync::atomic::Ordering::Relaxed) {
        return tasks;
    }
    let mut spawn_drop = |rows: anyhow::Result<Vec<Held>>, reason: &'static str| match rows {
        Ok(rows) if rows.is_empty() => {}
        Ok(rows) => {
            let state = state.clone();
            tasks.push(tokio::spawn(async move { drop_claimed(&state, rows, reason, None).await }));
        }
        Err(e) => tracing::error!("held messages could not be read: {e:#}"),
    };
    spawn_drop(held::claim_expired(&state.db, now * 1000), "it waited 24 hours past the reset it was held for");
    let _ = held::prune(&state.db, now * 1000);

    let prefs = prefs::load(&state.db);
    let mut due: Vec<(String, Start)> = Vec::new();
    for guard in [Guard::Plan, Guard::Cursor] {
        due.extend(due_continues(state, &prefs, guard, now).into_iter().map(|s| (slot_key(state, &prefs, &s), Start::Continue(guard, s))));
    }
    let waiting = held::waiting(&state.db).unwrap_or_else(|e| {
        tracing::error!("held messages could not be read: {e:#}");
        Vec::new()
    });
    state.held.keep(&waiting);
    let mut seen = std::collections::HashSet::new();
    for (id, target) in waiting {
        // Oldest first: a session's later messages wait for its first.
        if !seen.insert(target.clone()) {
            continue;
        }
        let s = match state.db.get_code_session(&target) {
            Ok(Some(s)) if s.archived_at.is_none() => s,
            Ok(_) => {
                spawn_drop(held::claim_for(&state.db, &target), "the session was archived or deleted");
                continue;
            }
            Err(_) => continue,
        };
        if !hosted_here(state, &s) {
            spawn_drop(held::claim_for(&state.db, &target), "the session is no longer on this computer");
            continue;
        }
        if state.held.may_try(&id, now)
            && !continue_pending(state, &target)
            && !state.code.is_busy(&target)
            && !state.code.is_moving(&target)
            && !scheduler::is_unattended(&state.db, &target)
            && limited_at_reset(state, &prefs, &s, now).is_none()
        {
            due.push((slot_key(state, &prefs, &s), Start::Release(id)));
        }
    }
    for start in state.held.pick(due, held::start_offset(state.mesh.node_id()), now) {
        if let Start::Continue(guard, s) = &start {
            // Off the list before the start, so no later tick starts it a second time.
            guard.sessions(state).cancel_resume(&s.id);
            guard.save(state);
        }
        let state = state.clone();
        tasks.push(tokio::spawn(async move {
            match start {
                Start::Release(id) => release(&state, &id, now).await,
                Start::Continue(guard, s) => {
                    if let Err(e) = continue_session(&state, guard, &s, now).await {
                        tracing::warn!("usage limit: resuming {}: {e:#}", s.id);
                        if let Ok(Some(current)) = state.db.get_code_session(&s.id)
                            && current.archived_at.is_none()
                            && hosted_here(&state, &current)
                        {
                            crate::emit_notice(
                                &state,
                                &s.id,
                                "The usage limit has reset, but Patchbay could not continue this session. Send a message to continue.".into(),
                            );
                        }
                    }
                }
            }
        }));
    }
    tasks
}
