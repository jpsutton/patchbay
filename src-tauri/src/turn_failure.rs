//! pb-20261111-28: the turn-lifecycle detector for a peer message's turn.
//!
//! ONE place decides a turn ended and how: [`TurnTracker::observe`] reads the code events of a
//! session in order and, when a turn ends, returns one [`TurnEnded`] (outcome `ok`, `cancelled`,
//! `error` or `aborted`, the turn id and every peer message the turn carried, including ones
//! steered into it). The delivery log writes the `msg_turn_ended` / `msg_steered` lines from it
//! and the router (`lib.rs`) turns an `error` end into a `turn_failure_notice` for each origin
//! sender. Neither of them infers a failure on its own.
//!
//! Message text is kept in memory only while its turn runs, so a message whose turn ended on a usage limit
//! can be held for the reset (`usage_reset.rs`). It is never logged and never put in a notice.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use crate::code::acp::{CodeEvent, Delivery, is_agent_message_origin};

/// Notice texts start with one of these. A notice that lands in a turn that then fails bounces
/// nothing back (loop guard): this is the one place that knows what a notice looks like.
pub const NOTICE_TAG: &str = "turn_failure_notice";
const DROPPED_NOTICE_PREFIX: &str = "Patchbay dropped your queued message";
const HELD_DROPPED_PREFIX: &str = "Patchbay dropped your held message";
/// `send_agent_message` wraps every peer message it delivers: a sender header line, a blank
/// line, the body, and a reply footer. The tag therefore never sits at the start of the text
/// the agent receives — see [`peer_body`], which mirrors `agentMessageBody` in
/// `src/lib/agentMessage.ts`.
const PEER_HEADER: &str = "Patchbay agent message from ";
const REPLY_FOOTER: &str = "\n\nTo reply, use the Patchbay send_agent_message tool";

/// A delivered peer message's body: the wrapper stripped when it is recognized, the text
/// itself otherwise, so nothing is lost when the shape is not ours.
fn peer_body(text: &str) -> &str {
    if !text.starts_with(PEER_HEADER) {
        return text;
    }
    let Some(first_blank) = text.find("\n\n") else { return text };
    let rest = &text[first_blank + 2..];
    match rest.find(REPLY_FOOTER) {
        Some(footer) => &rest[..footer],
        None => rest,
    }
}

/// Whether `text` is one of Patchbay's own notices to a sender, raw or as the wrapper delivers
/// it to the agent. Only the id recorded when the notice is sent (`NoticeBook::mark_notice`)
/// is authoritative; this is the second line of defence for text that arrives unwrapped.
pub fn is_notice_text(text: &str) -> bool {
    let t = peer_body(text.trim_start()).trim_start();
    t.starts_with(NOTICE_TAG) || t.starts_with(DROPPED_NOTICE_PREFIX) || t.starts_with(HELD_DROPPED_PREFIX)
}

/// The body of a peer message exactly as it was sent, to send it again; `None` when `text` is not one.
/// The last footer is ours: the body may quote one. A team seat's prompt has a line in front.
pub fn sent_peer_body(text: &str) -> Option<&str> {
    let text = text.strip_prefix(crate::teams::allow::AGENT_ORIGIN_TEAM_PREFIX).unwrap_or(text);
    let (_, rest) = text.strip_prefix(PEER_HEADER)?.split_once("\n\n")?;
    Some(&rest[..rest.rfind(REPLY_FOOTER)?])
}

/// What a sender is told when messages held for `target_id` end undelivered.
pub fn held_dropped_text(ids: &[&str], title: &str, target_id: &str, reason: &str) -> String {
    let (s, it) = if ids.len() == 1 { ("", "It") } else { ("s", "They") };
    format!("{HELD_DROPPED_PREFIX}{s} {} to session '{title}' ({target_id}): {reason}. {it} will not be delivered.", ids.join(", "))
}

/// A peer message that was part of a turn.
#[derive(Clone)]
pub struct TurnMessage {
    pub id: String,
    /// `agent:<node>:<session>`.
    pub origin: String,
    /// Kept only to hold the message again after a usage limit (memory, never logged).
    pub text: String,
    /// The agent called a tool or wrote something after the message joined its turn. It says nothing
    /// about whether that was work on this message.
    pub acted: bool,
}

/// What a failed turn reported: a structured code and, when the agent gave one, the reset time.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub kind: String,
    pub resets_at: Option<u64>,
}

/// A turn that has ended.
#[derive(Clone)]
pub struct TurnEnded {
    pub session_id: String,
    pub turn_id: String,
    /// `ok`, `cancelled`, `error` or `aborted`.
    pub outcome: &'static str,
    pub messages: Vec<TurnMessage>,
    pub tool_calls: u32,
    pub failure: Option<Failure>,
}

/// A peer message joined a running turn.
#[derive(Clone, Debug, PartialEq)]
pub struct Steered {
    pub turn_id: String,
    pub message_id: String,
    pub origin: String,
}

#[derive(Default)]
pub struct Observed {
    pub steered: Option<Steered>,
    pub ended: Option<TurnEnded>,
}

struct OpenTurn {
    turn_id: String,
    messages: Vec<TurnMessage>,
    tool_calls: u32,
    failure: Option<Failure>,
    /// The agent process reported an error during the turn (a crash looks like this before exit).
    errored: bool,
}

#[derive(Default)]
pub struct TurnTracker {
    open: Mutex<HashMap<String, OpenTurn>>,
}

impl TurnTracker {
    pub fn observe(&self, session: &str, event: &CodeEvent) -> Observed {
        let mut open = self.open.lock().unwrap();
        let mut out = Observed::default();
        match event {
            CodeEvent::UserPrompt { prompt_id, text, origin, delivery: Delivery::Sent, .. } => {
                let messages = if is_agent_message_origin(origin) {
                    vec![TurnMessage { id: prompt_id.clone(), origin: origin.clone(), text: text.clone(), acted: false }]
                } else {
                    Vec::new()
                };
                open.insert(
                    session.to_owned(),
                    OpenTurn { turn_id: prompt_id.clone(), messages, tool_calls: 0, failure: None, errored: false },
                );
            }
            CodeEvent::UserPrompt { prompt_id, text, origin, delivery: Delivery::Steered, .. }
                if is_agent_message_origin(origin) =>
            {
                if let Some(t) = open.get_mut(session) {
                    t.messages.push(TurnMessage { id: prompt_id.clone(), origin: origin.clone(), text: text.clone(), acted: false });
                    out.steered = Some(Steered {
                        turn_id: t.turn_id.clone(),
                        message_id: prompt_id.clone(),
                        origin: origin.clone(),
                    });
                }
            }
            // Back in the queue after a steer: it waits for a turn of its own, so this one's end
            // must not tell its sender that it failed.
            CodeEvent::UserPrompt { prompt_id, delivery: Delivery::Queued, .. } => {
                if let Some(t) = open.get_mut(session) {
                    t.messages.retain(|m| m.id != *prompt_id);
                }
            }
            CodeEvent::Update { update } => {
                let tool_call = update["sessionUpdate"] == "tool_call";
                if (tool_call || writes(update))
                    && let Some(t) = open.get_mut(session)
                {
                    t.tool_calls += u32::from(tool_call);
                    for m in &mut t.messages {
                        m.acted = true;
                    }
                }
            }
            CodeEvent::Error { .. } => {
                if let Some(t) = open.get_mut(session) {
                    t.errored = true;
                }
            }
            CodeEvent::TurnFailed { prompt_id, origin, kind, resets_at, .. } => {
                let failure = Failure { kind: kind.clone(), resets_at: *resets_at };
                match open.get_mut(session) {
                    Some(t) => t.failure = Some(failure),
                    // A failure for a turn whose start was never seen (the app restarted into it):
                    // it still ended, and its message still has a sender waiting. What it did is not known.
                    None => {
                        let messages = if is_agent_message_origin(origin) {
                            vec![TurnMessage { id: prompt_id.clone(), origin: origin.clone(), text: String::new(), acted: true }]
                        } else {
                            Vec::new()
                        };
                        open.insert(
                            session.to_owned(),
                            OpenTurn { turn_id: prompt_id.clone(), messages, tool_calls: 0, failure: Some(failure), errored: false },
                        );
                    }
                }
            }
            CodeEvent::PromptDone { stop_reason, .. } => {
                if let Some(t) = open.remove(session) {
                    // A provider refusal is a failed turn: the sender's request was not answered.
                    let refusal = (t.failure.is_none() && stop_reason == "refusal")
                        .then(|| Failure { kind: "refusal".into(), resets_at: None });
                    let outcome = if t.failure.is_some() || refusal.is_some() {
                        "error"
                    } else if stop_reason == "cancelled" {
                        "cancelled"
                    } else {
                        "ok"
                    };
                    out.ended = Some(ended(session, t, outcome, refusal));
                }
            }
            CodeEvent::Status { state, .. } if state == "exited" => {
                if let Some(t) = open.remove(session) {
                    // A crash reports an error before the process goes; a Stop or a quit does not,
                    // and nobody failed then.
                    let crash = t.errored.then(|| Failure { kind: "adapter_crash".into(), resets_at: None });
                    out.ended = Some(ended(session, t, "aborted", crash));
                }
            }
            _ => {}
        }
        out
    }
}

/// Whether an update is something the agent wrote: blank text is not.
fn writes(update: &serde_json::Value) -> bool {
    update["sessionUpdate"] == "agent_message_chunk" && update["content"]["text"].as_str().is_none_or(|t| !t.trim().is_empty())
}

fn ended(session: &str, t: OpenTurn, outcome: &'static str, failure: Option<Failure>) -> TurnEnded {
    TurnEnded {
        session_id: session.to_owned(),
        turn_id: t.turn_id,
        outcome,
        messages: t.messages,
        tool_calls: t.tool_calls,
        failure: t.failure.or(failure),
    }
}

/// The notice ids this node sent, oldest first, bounded: the guard only needs the recent ones,
/// and a long-lived node must not grow this with every notice it ever sent.
#[derive(Default)]
struct SentNotices {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SentNotices {
    /// Ids kept. The 2026-12-05 flood peaked at 257 in one exchange, so this is an order of
    /// magnitude above any live ping-pong while staying flat over a node's lifetime.
    const CAP: usize = 4096;

    fn insert(&mut self, id: String) {
        // A repeat must not push the id along the ring: it is already its own oldest.
        if self.set.insert(id.clone()) {
            self.order.push_back(id);
            while self.order.len() > Self::CAP {
                if let Some(oldest) = self.order.pop_front() {
                    self.set.remove(&oldest);
                }
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }
}

/// Notices one failing session may send one sender in a window (pb-20261205-25). A backstop that
/// does not read the notice text or its id, so it holds whatever shape a wrapper takes and across
/// computers, where each node has its own id book.
pub const RATE_MAX: u32 = 3;
/// The window, in seconds, counted from the pair's first notice.
pub const RATE_WINDOW_SECS: u64 = 600;

/// What to do with the next notice for a pair.
#[derive(Debug, PartialEq, Eq)]
pub enum Admit {
    /// Under the cap: send it.
    Send,
    /// The first one over the cap: send ONE line saying notices are suppressed for this long.
    Suppress { remaining_secs: u64 },
    /// Over the cap and already told: send nothing until the window ends.
    Silent,
}

struct Pair {
    start: u64,
    sent: u32,
    told: bool,
}

/// Per (failing session, sender session) notice counts, bounded: oldest pair out, like the id ring.
/// A pair that falls out starts a fresh window, which only ever allows a few more notices.
#[derive(Default)]
struct PairRates {
    order: VecDeque<(String, String)>,
    map: HashMap<(String, String), Pair>,
}

impl PairRates {
    /// Pairs kept. One entry per pair that has recently had a failing turn: far above any live
    /// mesh, flat over a node's lifetime.
    const CAP: usize = 1024;

    fn admit(&mut self, failing: &str, sender: &str, now: u64) -> Admit {
        let key = (failing.to_owned(), sender.to_owned());
        if !self.map.contains_key(&key) {
            self.order.push_back(key.clone());
            while self.order.len() > Self::CAP {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
        let pair = self.map.entry(key).or_insert(Pair { start: now, sent: 0, told: false });
        if now >= pair.start.saturating_add(RATE_WINDOW_SECS) {
            *pair = Pair { start: now, sent: 0, told: false };
        }
        if pair.sent < RATE_MAX {
            pair.sent += 1;
            Admit::Send
        } else if !pair.told {
            pair.told = true;
            Admit::Suppress { remaining_secs: pair.start + RATE_WINDOW_SECS - now }
        } else {
            Admit::Silent
        }
    }
}

/// What the router has already done, so a message gets one notice of each kind at most.
#[derive(Default)]
pub struct NoticeBook {
    noticed: Mutex<HashSet<String>>,
    /// Prompt ids this node sent AS a notice. The text a failing turn carries is the wrapped
    /// peer message, so the id is the only reliable way to know the message that started the
    /// turn was itself one of our notices (pb-20261205: without it two sessions whose turns
    /// keep failing ping-pong notices at each other until one of them answers the keychain).
    /// Bounded, and per node: across computers only the text guard stands.
    sent_notices: Mutex<SentNotices>,
    /// How many notices each (failing session, sender session) pair has had this window.
    rates: Mutex<PairRates>,
}

impl NoticeBook {
    /// True the first time `message_id` is asked about: exactly one notice per origin message.
    pub fn first_notice(&self, message_id: &str) -> bool {
        self.noticed.lock().unwrap().insert(message_id.to_owned())
    }

    /// Record a notice just sent under `message_id`, so a turn it later starts is never
    /// answered with another notice. `message_id` is the delivered prompt's own id.
    pub fn mark_notice(&self, message_id: &str) {
        self.sent_notices.lock().unwrap().insert(message_id.to_owned());
    }

    /// Whether this node sent the message under `message_id` as a notice: its failure must not
    /// bounce one back (the loop guard's id half).
    pub fn was_notice(&self, message_id: &str) -> bool {
        self.sent_notices.lock().unwrap().contains(message_id)
    }

    /// Whether a notice from failing session `failing` to `sender` may go out at `now` (epoch
    /// seconds): at most [`RATE_MAX`] per window, then one suppression line, then nothing.
    pub fn admit_notice(&self, failing: &str, sender: &str, now: u64) -> Admit {
        self.rates.lock().unwrap().admit(failing, sender, now)
    }
}

/// A usage or rate limit, the provider's or Patchbay's own stop (`usage_limit_stop`): the one class of
/// failure after which a message is sent again.
pub fn is_limit_kind(kind: &str) -> bool {
    matches!(kind, "usage_limit_exceeded" | "usage_limit_stop") || kind.contains("rate_limit")
}

/// Whether an error code is in the reserved range that holds JSON-RPC's and ACP's own codes. Any other
/// number is the agent's own choice.
pub fn is_reserved_rpc_code(code: i32) -> bool {
    (-32999..=-32000).contains(&code)
}

/// A failure kind as the log may show it. A kind can be an adapter's own word, so only the ones known
/// here are written; `unlisted` stands for any other.
pub fn logged_kind(kind: &str) -> &str {
    const KNOWN: [&str; 38] = [
        // Patchbay and its own agent.
        "adapter_crash", "auth", "auth_required", "bad_request", "billing", "forbidden", "mode_changed", "model_unavailable",
        "overloaded", "rate_limit", "refusal", "send_now", "session_lost", "shutdown", "usage_limit_stop",
        // Claude Code.
        "authentication_failed", "billing_error", "invalid_request", "max_output_tokens", "model_not_found", "oauth_org_not_allowed",
        "server_error", "unknown",
        // Codex.
        "context_window_exceeded", "cyber_policy", "http_connection_failed", "internal_server_error", "other",
        "rate_limit_exceeded", "response_stream_connection_failed", "response_stream_disconnected", "response_too_many_failed_attempts",
        "sandbox_error", "server_overloaded", "session_budget_exceeded", "thread_rollback_failed", "unauthorized", "usage_limit_exceeded",
    ];
    // Only as Patchbay writes it: no leading zeros.
    let rpc_code = kind
        .strip_prefix("rpc_")
        .is_some_and(|n| n.parse().is_ok_and(|code: i32| is_reserved_rpc_code(code) && code.to_string() == n));
    if rpc_code || KNOWN.contains(&kind) { kind } else { "unlisted" }
}

/// Whether the messages of a failed turn may be sent again: a limit, and no tool call before it failed (a
/// replay of a turn that acted could repeat its side effects).
pub fn may_rewake(failure: &Failure, tool_calls: u32) -> bool {
    is_limit_kind(&failure.kind) && tool_calls == 0
}

/// The messages of one sender in a failed turn, by what the sender is told about them.
#[derive(Default)]
pub struct NoticeGroups {
    /// Patchbay delivers these again itself, after `rewake_at`.
    pub held: Vec<String>,
    pub rewake_at: Option<u64>,
    /// Nothing happened in the turn after they joined it.
    pub not_started: Vec<String>,
    /// Something did (`TurnMessage::acted`).
    pub read: Vec<String>,
}

/// The one notice a sender gets for a failed turn. Built from structured fields ONLY: error kind, reset
/// time, message ids and the recipient's id and title. Never error text, an account, an org, a plan or
/// a message's text (privacy matrix). `reset` is the reset as [`reset_text`] writes it. `messageId`, for
/// versions from before `messageIds`, is the first id; held ones come first, so `rewakeAt` is about it.
pub fn notice_json(groups: &NoticeGroups, target_id: &str, title: &str, failure: &Failure, reset: Option<&str>) -> serde_json::Value {
    let NoticeGroups { held, rewake_at, not_started, read } = groups;
    let ids: Vec<&String> = held.iter().chain(not_started).chain(read).collect();
    let limit = is_limit_kind(&failure.kind);
    let it = |n: usize| if n == 1 { "it" } else { "them" };
    let mut message = match ids.len() {
        1 => format!("Your message to session '{title}' ({target_id}) was delivered but its turn failed"),
        n => format!("Your {n} messages to session '{title}' ({target_id}) were delivered but their turn failed"),
    };
    message += &format!(" ({}) and did not complete.", failure.kind);
    if let Some(reset) = reset {
        message += &format!(" {} {reset}.", if limit { "The limit resets at" } else { "The reset time given is" });
    }
    if !held.is_empty() {
        message += &format!(" Patchbay holds and will deliver again after the reset: {}. Do not resend {}.", held.join(", "), it(held.len()));
    }
    if !not_started.is_empty() {
        message += &format!(" Not started: {}.", not_started.join(", "));
    }
    if !read.is_empty() {
        let its = if read.len() == 1 { "its" } else { "their" };
        message += &format!(" Read, and work may have started: {}; ask for {its} state before you send {} again.", read.join(", "), it(read.len()));
    }
    let lost = not_started.len() + read.len();
    if lost > 0 {
        let what = if held.is_empty() { it(lost) } else { "what it does not hold" };
        message += &match (failure.resets_at.or(*rewake_at), limit) {
            (Some(_), true) => format!(" Patchbay will not retry {what}. A new message you send now is held until the reset; decide whether to do that, log it or reroute."),
            (Some(_), false) => format!(" Patchbay will not retry {what}; decide whether to wait until the reset, log it or reroute."),
            (None, _) => format!(" No reset time was given and Patchbay will not retry {what}; decide whether to wait, log it or reroute."),
        };
    }
    serde_json::json!({
        "type": NOTICE_TAG,
        "messageId": ids.first(),
        "messageIds": ids,
        "targetSessionId": target_id,
        "targetTitle": title,
        "errorKind": failure.kind,
        "resetsAt": failure.resets_at,
        "rewakeAt": rewake_at,
        "message": message,
    })
}

/// A reset (Unix seconds) as a person reads it: `2:37 PM EST (in 42m)`, on this computer's clock.
pub fn reset_text(at: u64, now: u64) -> Option<String> {
    let (at, now) = (i64::try_from(at).ok()?, i64::try_from(now).ok()?);
    let (offset_secs, zone) = local_zone(at)?;
    reset_clock(at, now, offset_secs, &zone)
}

/// `zone` is the zone's short name; where there is none (`-03`, or empty) the offset stands for it.
fn reset_clock(at: i64, now: i64, offset_secs: i32, zone: &str) -> Option<String> {
    let offset = chrono::FixedOffset::east_opt(offset_secs)?;
    let clock = chrono::DateTime::from_timestamp(at, 0)?.with_timezone(&offset).format("%-I:%M %p");
    let zone = if zone.starts_with(|c: char| c.is_ascii_alphabetic()) { zone.to_owned() } else { format!("UTC{offset}") };
    let left = if at > now { format!("in {}", crate::code::plan_limits::fmt_wait(at - now)) } else { "already passed".into() };
    Some(format!("{clock} {zone} ({left})"))
}

/// This computer's offset from UTC at `at`, and its zone's short name, which `chrono` does not know.
#[cfg(unix)]
fn local_zone(at: i64) -> Option<(i32, String)> {
    // SAFETY: `tm` is plain data, both pointers are valid for the call, and `tm_zone` points at a
    // NUL-terminated name that libc keeps.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&at, &mut tm).is_null() || tm.tm_zone.is_null() {
            return None;
        }
        let zone = std::ffi::CStr::from_ptr(tm.tm_zone).to_string_lossy().into_owned();
        Some((i32::try_from(tm.tm_gmtoff).ok()?, zone))
    }
}

#[cfg(not(unix))]
fn local_zone(at: i64) -> Option<(i32, String)> {
    let local = chrono::DateTime::from_timestamp(at, 0)?.with_timezone(&chrono::Local);
    Some((local.offset().local_minus_utc(), String::new()))
}

/// The one line a sender gets when a failing session's notices to it pass the cap. It carries the
/// notice tag, so the loop guard treats it as a notice.
pub fn suppressed_json(target_id: &str, title: &str, remaining_secs: u64) -> serde_json::Value {
    let left = if remaining_secs >= 60 { format!("{} min", remaining_secs.div_ceil(60)) } else { format!("{remaining_secs} s") };
    serde_json::json!({
        "type": NOTICE_TAG,
        "suppressed": true,
        "targetSessionId": target_id,
        "targetTitle": title,
        "message": format!("further turn-failure notices from '{title}' ({target_id}) are suppressed for {left}"),
    })
}

/// `resets_at` as epoch seconds: agents send seconds or milliseconds, as sent.
pub fn reset_seconds(resets_at: u64) -> u64 {
    if resets_at > 100_000_000_000 { resets_at / 1000 } else { resets_at }
}

/// The reset time as a local clock text, `try again at 2:37 PM`: no date and no zone, so it is the
/// NEXT occurrence of that local time after `now` (a later hour is today, an earlier one tomorrow).
/// `offset_secs` is the local zone's offset from UTC at `now`. Anything else is `None`, and the
/// caller then only notifies, never retries.
pub fn parse_local_reset(text: &str, now: i64, offset_secs: i32) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let after = &lower[lower.find("try again at ")? + "try again at ".len()..];
    let (clock, rest) = after.split_once(' ')?;
    let (h, m) = clock.split_once(':')?;
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    let hour = match rest.trim_start().get(..2)? {
        "am" if (1..=12).contains(&h) => h % 12,
        "pm" if (1..=12).contains(&h) => h % 12 + 12,
        _ => return None,
    };
    if !(0..60).contains(&m) {
        return None;
    }
    let local_now = now + i64::from(offset_secs);
    let mut at = local_now - local_now.rem_euclid(86_400) + hour * 3600 + m * 60;
    if at <= local_now {
        at += 86_400;
    }
    u64::try_from(at - i64::from(offset_secs)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ORIGIN: &str = "agent:node-a:session-src";

    fn prompt(id: &str, origin: &str, delivery: Delivery) -> CodeEvent {
        CodeEvent::UserPrompt { prompt_id: id.into(), text: "BODY".into(), origin: origin.into(), attachments: json!([]), delivery }
    }

    fn failed(id: &str, kind: &str, resets_at: Option<u64>) -> CodeEvent {
        CodeEvent::TurnFailed { prompt_id: id.into(), origin: ORIGIN.into(), kind: kind.into(), resets_at, reset_from_clock: false, facts: Default::default() }
    }

    fn done(reason: &str) -> CodeEvent {
        CodeEvent::PromptDone { stop_reason: json!(reason), stop_details: None }
    }

    fn ends(t: &TurnTracker, events: Vec<CodeEvent>) -> Vec<TurnEnded> {
        events.iter().filter_map(|e| t.observe("tgt", e).ended).collect()
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn not_started(list: &[&str]) -> NoticeGroups {
        NoticeGroups { not_started: ids(list), ..Default::default() }
    }

    fn update(kind: &str, text: &str) -> CodeEvent {
        CodeEvent::Update { update: json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } }) }
    }

    fn acted(e: &TurnEnded) -> Vec<(&str, bool)> {
        e.messages.iter().map(|m| (m.id.as_str(), m.acted)).collect()
    }

    /// A tool call or text marks the messages already in the turn, never one that joins later. Thoughts,
    /// blank text and a tool call's progress mark nothing.
    #[test]
    fn what_happens_after_a_message_joined_marks_that_message_only() {
        for what in [update("tool_call", ""), update("agent_message_chunk", "On it")] {
            let t = TurnTracker::default();
            t.observe("tgt", &prompt("m1", ORIGIN, Delivery::Sent));
            t.observe("tgt", &what);
            t.observe("tgt", &prompt("m2", ORIGIN, Delivery::Steered));
            for quiet in [update("agent_thought_chunk", "hm"), update("agent_message_chunk", " \n"), update("tool_call_update", ""), update("plan", "")] {
                t.observe("tgt", &quiet);
            }
            t.observe("tgt", &failed("m1", "auth_required", None));
            assert_eq!(acted(&t.observe("tgt", &done("error")).ended.unwrap()), [("m1", true), ("m2", false)], "{what:?}");
        }
    }

    /// The message that started the turn and failed at once was not started. A crash tells the two apart
    /// as well, and so does a message that went back to the queue and joined again.
    #[test]
    fn a_turn_that_did_nothing_started_nothing() {
        let t = TurnTracker::default();
        let e = ends(&t, vec![prompt("m1", ORIGIN, Delivery::Sent), failed("m1", "auth_required", None), done("error")]);
        assert_eq!(acted(&e[0]), [("m1", false)]);
        let e = ends(&t, vec![
            prompt("m2", ORIGIN, Delivery::Sent),
            prompt("m3", ORIGIN, Delivery::Steered),
            update("tool_call", ""),
            prompt("m3", ORIGIN, Delivery::Queued),
            prompt("m3", ORIGIN, Delivery::Steered),
            CodeEvent::Error { message: "panicked".into() },
            CodeEvent::Status { state: "exited".into(), message: None },
        ]);
        assert_eq!(acted(&e[0]), [("m2", true), ("m3", false)]);
    }

    /// Nobody saw what a turn did that was already running when the app started: no claim that it did nothing.
    #[test]
    fn a_turn_whose_start_was_not_seen_is_not_called_unstarted() {
        let e = ends(&TurnTracker::default(), vec![failed("m1", "auth_required", None), done("error")]);
        assert_eq!(acted(&e[0]), [("m1", true)]);
    }

    /// The whole text for each case. A group without messages is left out, and only what Patchbay does not
    /// hold is offered for sending again.
    #[test]
    fn the_notice_says_what_became_of_each_message() {
        let text = |g: &NoticeGroups, kind: &str, resets_at: Option<u64>| {
            let n = notice_json(g, "t1", "Seat", &Failure { kind: kind.into(), resets_at }, resets_at.map(|_| "2:37 PM EST (in 42m)"));
            n["message"].as_str().unwrap().to_owned()
        };
        assert_eq!(
            text(&not_started(&["m1"]), "adapter_crash", None),
            "Your message to session 'Seat' (t1) was delivered but its turn failed (adapter_crash) and did not complete. Not started: m1. No reset time was given and Patchbay will not retry it; decide whether to wait, log it or reroute."
        );
        assert_eq!(
            text(&NoticeGroups { read: ids(&["m1"]), ..Default::default() }, "auth_required", Some(5)),
            "Your message to session 'Seat' (t1) was delivered but its turn failed (auth_required) and did not complete. The reset time given is 2:37 PM EST (in 42m). Read, and work may have started: m1; ask for its state before you send it again. Patchbay will not retry it; decide whether to wait until the reset, log it or reroute."
        );
        let both = NoticeGroups { not_started: ids(&["m3"]), read: ids(&["m1", "m2"]), ..Default::default() };
        assert_eq!(
            text(&both, "usage_limit_exceeded", Some(5)),
            "Your 3 messages to session 'Seat' (t1) were delivered but their turn failed (usage_limit_exceeded) and did not complete. The limit resets at 2:37 PM EST (in 42m). Not started: m3. Read, and work may have started: m1, m2; ask for their state before you send them again. Patchbay will not retry them. A new message you send now is held until the reset; decide whether to do that, log it or reroute."
        );
        let held = NoticeGroups { held: ids(&["m1", "m2"]), rewake_at: Some(5), ..Default::default() };
        assert_eq!(
            text(&held, "usage_limit_exceeded", Some(5)),
            "Your 2 messages to session 'Seat' (t1) were delivered but their turn failed (usage_limit_exceeded) and did not complete. The limit resets at 2:37 PM EST (in 42m). Patchbay holds and will deliver again after the reset: m1, m2. Do not resend them."
        );
        let mixed = NoticeGroups { held: ids(&["m2"]), rewake_at: Some(5), not_started: ids(&["m1"]), ..Default::default() };
        assert_eq!(
            text(&mixed, "usage_limit_exceeded", Some(5)),
            "Your 2 messages to session 'Seat' (t1) were delivered but their turn failed (usage_limit_exceeded) and did not complete. The limit resets at 2:37 PM EST (in 42m). Patchbay holds and will deliver again after the reset: m2. Do not resend it. Not started: m1. Patchbay will not retry what it does not hold. A new message you send now is held until the reset; decide whether to do that, log it or reroute."
        );
        let n = notice_json(&mixed, "t1", "Seat", &Failure { kind: "usage_limit_exceeded".into(), resets_at: Some(5) }, None);
        assert_eq!((&n["messageId"], &n["messageIds"], &n["rewakeAt"]), (&json!("m2"), &json!(["m2", "m1"]), &json!(5)), "the first id is the one rewakeAt is about");
    }

    #[test]
    fn the_reset_is_a_local_clock_time_with_its_zone_and_the_time_left() {
        let at = 1_794_441_600 + (14 + 5) * 3600 + 37 * 60; // 2:37 PM at UTC-5
        let tz = -5 * 3600;
        let text = |now: i64, offset: i32, zone: &str| reset_clock(at, now, offset, zone).unwrap();
        assert_eq!(text(at - 42 * 60, tz, "EST"), "2:37 PM EST (in 42m)");
        assert_eq!(text(at - 3 * 86_400 - 7200, tz, "EST"), "2:37 PM EST (in 3d 2h)");
        assert_eq!(text(at - 60, 19_800, "IST"), "1:07 AM IST (in 1m)");
        assert_eq!(text(at - 60, -10_800, "-03"), "4:37 PM UTC-03:00 (in 1m)", "a zone without a name");
        assert_eq!(text(at, tz, "EST"), "2:37 PM EST (already passed)");
        // The machine's own zone, whatever it is: the clock agrees with chrono's.
        let local = chrono::DateTime::from_timestamp(at, 0).unwrap().with_timezone(&chrono::Local);
        let own = reset_text(at as u64, at as u64 - 60).unwrap();
        assert!(own.starts_with(&local.format("%-I:%M %p ").to_string()) && own.ends_with(" (in 1m)"), "{own}");
        assert_eq!(reset_text(u64::MAX, 0), None);
    }

    /// Both shapes are notices, raw and as the agent receives them: one per message, as before, and grouped.
    #[test]
    fn old_and_grouped_notices_are_both_recognised() {
        let old = json!({ "type": NOTICE_TAG, "messageId": "m1", "message": "Your message m1 to session 'Seat' (t1) was delivered but its turn failed (crash) and did not complete." });
        let grouped = notice_json(&not_started(&["m1", "m2"]), "t1", "Seat", &Failure { kind: "crash".into(), resets_at: None }, None);
        for n in [old, grouped] {
            let text = format!("{NOTICE_TAG} {n}");
            assert!(is_notice_text(&text), "{text}");
            assert!(is_notice_text(&crate::agent_messaging::peer_prompt_text("Seat", "t1", "Mac", "node-a", &text)), "{text}");
        }
    }

    /// Only kinds known here and the codes JSON-RPC reserves, as Patchbay writes them, reach the log.
    #[test]
    fn a_logged_kind_is_a_known_word_or_a_reserved_code() {
        for kind in ["rate_limit", "refusal", "adapter_crash", "usage_limit_stop", "send_now", "shutdown", "rpc_-32000", "rpc_-32603", "rpc_-32999"] {
            assert_eq!(logged_kind(kind), kind);
        }
        for kind in ["rpc_1234567890", "rpc_-1234567890", "rpc_0", "rpc_-31999", "rpc_-33000", "rpc_-032603", "rpc_+5", "rpc_32603", "rpc_", "someone"] {
            assert_eq!(logged_kind(kind), "unlisted", "{kind}");
        }
    }

    /// Every way a turn can end says so: ok, cancelled, error and aborted each produce one ended
    /// record naming the turn and its message.
    #[test]
    fn every_outcome_ends_the_turn_with_its_message() {
        let t = TurnTracker::default();
        let ok = ends(&t, vec![prompt("m1", ORIGIN, Delivery::Sent), done("end_turn")]);
        assert_eq!((ok[0].outcome, ok[0].turn_id.as_str(), ok[0].messages[0].id.as_str()), ("ok", "m1", "m1"));
        let stopped = ends(&t, vec![prompt("m2", ORIGIN, Delivery::Sent), done("cancelled")]);
        assert_eq!(stopped[0].outcome, "cancelled");
        assert!(stopped[0].failure.is_none(), "a user Stop is not a failure");
        let err = ends(&t, vec![prompt("m3", ORIGIN, Delivery::Sent), failed("m3", "usage_limit_exceeded", Some(5)), done("error")]);
        assert_eq!(err[0].outcome, "error");
        assert_eq!(err[0].failure, Some(Failure { kind: "usage_limit_exceeded".into(), resets_at: Some(5) }));
        let aborted = ends(&t, vec![prompt("m4", ORIGIN, Delivery::Sent), CodeEvent::Status { state: "exited".into(), message: None }]);
        assert_eq!(aborted[0].outcome, "aborted");
        assert!(aborted[0].failure.is_none(), "a Stop or quit kills the agent without anyone failing");
        // Nothing open: nothing ends.
        assert!(ends(&t, vec![done("end_turn")]).is_empty());
    }

    /// A provider refusal arrives as `stopReason: "refusal"`; the sender must hear it failed.
    #[test]
    fn a_refusal_is_an_error_with_kind_refusal() {
        let t = TurnTracker::default();
        let e = ends(&t, vec![prompt("m1", ORIGIN, Delivery::Sent), done("refusal")]);
        assert_eq!(e[0].outcome, "error");
        assert_eq!(e[0].failure, Some(Failure { kind: "refusal".into(), resets_at: None }));
    }

    /// A message steered into a running turn is correlated with it, and the turn's end covers it.
    #[test]
    fn a_steered_message_joins_the_turn_and_its_end_covers_it() {
        let t = TurnTracker::default();
        t.observe("tgt", &prompt("m1", "me", Delivery::Sent));
        let s = t.observe("tgt", &prompt("m2", ORIGIN, Delivery::Steered)).steered.unwrap();
        assert_eq!((s.turn_id.as_str(), s.message_id.as_str()), ("m1", "m2"));
        t.observe("tgt", &failed("m1", "auth_required", None));
        let e = t.observe("tgt", &done("error")).ended.unwrap();
        assert_eq!(e.outcome, "error");
        assert_eq!(e.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m2"]);
        // A steered message with no running turn joins nothing.
        assert!(t.observe("other", &prompt("m9", ORIGIN, Delivery::Steered)).steered.is_none());
    }

    /// A steer the agent refused, or one a forced send cut off, goes back to the queue: the turn it
    /// had joined no longer answers for it, and its own turn does.
    #[test]
    fn a_steered_message_back_in_the_queue_leaves_the_turn() {
        let t = TurnTracker::default();
        t.observe("tgt", &prompt("m1", ORIGIN, Delivery::Sent));
        t.observe("tgt", &prompt("m2", ORIGIN, Delivery::Steered));
        t.observe("other", &prompt("m2", ORIGIN, Delivery::Queued));
        t.observe("tgt", &prompt("m3", ORIGIN, Delivery::Steered));
        t.observe("tgt", &prompt("m2", ORIGIN, Delivery::Queued));
        t.observe("tgt", &failed("m1", "auth_required", None));
        let e = t.observe("tgt", &done("error")).ended.unwrap();
        assert_eq!(e.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m1", "m3"]);
        t.observe("tgt", &prompt("m2", ORIGIN, Delivery::Sent));
        t.observe("tgt", &failed("m2", "auth_required", None));
        let e = t.observe("tgt", &done("error")).ended.unwrap();
        assert_eq!(e.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m2"]);
    }

    #[test]
    fn tool_calls_are_counted_per_turn() {
        let t = TurnTracker::default();
        t.observe("tgt", &prompt("m1", ORIGIN, Delivery::Sent));
        let call = CodeEvent::Update { update: json!({ "sessionUpdate": "tool_call", "toolCallId": "t1" }) };
        t.observe("tgt", &call);
        t.observe("tgt", &CodeEvent::Update { update: json!({ "sessionUpdate": "agent_message_chunk" }) });
        t.observe("tgt", &failed("m1", "usage_limit_exceeded", None));
        assert_eq!(t.observe("tgt", &done("error")).ended.unwrap().tool_calls, 1);
        t.observe("tgt", &prompt("m2", ORIGIN, Delivery::Sent));
        t.observe("tgt", &failed("m2", "usage_limit_exceeded", None));
        assert_eq!(t.observe("tgt", &done("error")).ended.unwrap().tool_calls, 0, "a new turn starts at zero");
    }

    #[test]
    fn a_crash_is_a_failure_and_a_stop_is_not() {
        let t = TurnTracker::default();
        t.observe("tgt", &prompt("m1", ORIGIN, Delivery::Sent));
        t.observe("tgt", &CodeEvent::Error { message: "panicked".into() });
        let e = t.observe("tgt", &CodeEvent::Status { state: "exited".into(), message: None }).ended.unwrap();
        assert_eq!((e.outcome, e.failure.map(|f| f.kind)), ("aborted", Some("adapter_crash".to_owned())));
    }

    #[test]
    fn a_notice_is_recognised_by_its_text() {
        assert!(is_notice_text("turn_failure_notice {\"type\":\"turn_failure_notice\"}"));
        assert!(is_notice_text("Patchbay dropped your queued message m1 to session 'x'"));
        assert!(!is_notice_text("please run the tests"));
    }

    /// What a failing turn really carries is the WRAPPED peer message (`send_agent_message`
    /// adds the sender header and the reply footer), so the guard has to see through both: a
    /// raw-only check never matched, and two sessions whose turns kept failing bounced notices
    /// at each other for hours (255 each way, 2026-12-05, until the Keychain dialog was answered).
    #[test]
    fn a_notice_is_recognised_through_the_peer_message_wrapper() {
        let wrap = |body: &str| crate::agent_messaging::peer_prompt_text("Desk", "src-id", "LT02", "node-a", body);
        let notice = format!("{NOTICE_TAG} {{\"type\":\"{NOTICE_TAG}\"}}");
        assert!(is_notice_text(&wrap(&notice)), "a notice as the agent receives it");
        assert!(is_notice_text(&wrap("Patchbay dropped your queued message m1 to session 'x'")), "a drop notice too");
        assert!(!is_notice_text(&wrap("please run the tests")), "an ordinary peer message is not a notice");
        assert!(!is_notice_text(&wrap("see turn_failure_notice in the docs")), "merely naming the tag is not a notice");
    }

    /// The id half of the guard: a notice this node sent is recognised even when its text has
    /// been rewritten or wrapped beyond recognition.
    #[test]
    fn a_notice_this_node_sent_is_recognised_by_id() {
        let b = NoticeBook::default();
        assert!(!b.was_notice("p1"), "nothing sent yet");
        b.mark_notice("p1");
        assert!(b.was_notice("p1") && !b.was_notice("p2"));
    }

    /// The id set is bounded, so a long-lived node does not grow it with every notice it ever
    /// sent, and a repeat does not push an id along the ring.
    #[test]
    fn the_notice_id_set_is_bounded_and_keeps_the_newest() {
        let b = NoticeBook::default();
        for i in 0..SentNotices::CAP + 10 {
            b.mark_notice(&format!("n{i}"));
        }
        let last = format!("n{}", SentNotices::CAP + 9);
        assert!(!b.was_notice("n0") && !b.was_notice("n9"), "the oldest ids are dropped");
        assert!(b.was_notice("n10") && b.was_notice(&last), "the newest window is kept");
        for _ in 0..SentNotices::CAP * 2 {
            b.mark_notice("repeat");
        }
        assert!(b.was_notice("repeat"), "recorded once");
        assert!(b.was_notice(&last), "a repeat does not evict the newest ids");
        assert!(!b.was_notice("n10"), "still exactly one ring's worth of ids");
    }

    /// A header field is one line: a blank line in a session title (or a computer name) must
    /// neither shift where the receiver reads the body from nor put the notice tag where an
    /// ordinary message would be judged by it. `strip_forged_tags` strips tags, not newlines.
    #[test]
    fn a_header_field_cannot_shift_the_body_or_forge_the_tag() {
        let notice = format!("{NOTICE_TAG} {{\"type\":\"{NOTICE_TAG}\"}}");
        let wrap = |title: &str, body: &str| crate::agent_messaging::peer_prompt_text(title, "src-id", "LT02", "node-a", body);
        assert!(is_notice_text(&wrap("Desk\n\nextra line", &notice)), "a notice under a hostile title is still found");
        assert!(
            !is_notice_text(&wrap("Desk\n\nturn_failure_notice", "please run the tests")),
            "an ordinary message under that title is not a notice"
        );
        assert!(
            !is_notice_text(&crate::agent_messaging::peer_prompt_text("Desk", "src-id", "LT02\n\nturn_failure_notice", "node-a", "hello")),
            "a computer name cannot forge the tag either"
        );
        assert!(wrap("Desk\n\nline2", "body").contains("'Desk  line2'"), "control characters become spaces");
        assert!(wrap("Desk\r\ntab\tout", "body").contains("'Desk  tab out'"), "and so do CR and tab");
    }

    /// pb-20261205-25: the backstop. Three notices pass, the next is the one suppression line, the
    /// rest send nothing, and the window ending allows notices again.
    #[test]
    fn a_pair_gets_a_few_notices_then_one_suppression_line_then_silence_until_the_window_ends() {
        let b = NoticeBook::default();
        let t0 = 1_000;
        for i in 0..RATE_MAX {
            assert_eq!(b.admit_notice("failing", "sender", t0 + u64::from(i)), Admit::Send, "notice {i}");
        }
        assert_eq!(b.admit_notice("failing", "sender", t0 + 100), Admit::Suppress { remaining_secs: RATE_WINDOW_SECS - 100 });
        for dt in [101, 200, 599] {
            assert_eq!(b.admit_notice("failing", "sender", t0 + dt), Admit::Silent, "silent at +{dt}");
        }
        assert_eq!(b.admit_notice("failing", "sender", t0 + RATE_WINDOW_SECS), Admit::Send, "the window ended");
        assert_eq!(b.admit_notice("failing", "sender", t0 + RATE_WINDOW_SECS + 1), Admit::Send);
    }

    /// Each (failing session, sender session) pair has its own count, in either direction.
    #[test]
    fn rate_counts_are_per_pair() {
        let b = NoticeBook::default();
        for _ in 0..RATE_MAX {
            assert_eq!(b.admit_notice("a", "b", 10), Admit::Send);
        }
        assert!(matches!(b.admit_notice("a", "b", 10), Admit::Suppress { .. }));
        assert_eq!(b.admit_notice("a", "c", 10), Admit::Send, "another sender");
        assert_eq!(b.admit_notice("d", "b", 10), Admit::Send, "another failing session");
        assert_eq!(b.admit_notice("b", "a", 10), Admit::Send, "the reverse pair");
    }

    /// The pair map is bounded: the oldest pair goes first, and an evicted pair simply starts over.
    #[test]
    fn the_pair_map_is_bounded() {
        let mut r = PairRates::default();
        for _ in 0..RATE_MAX {
            assert_eq!(r.admit("first", "s", 10), Admit::Send);
        }
        assert!(matches!(r.admit("first", "s", 10), Admit::Suppress { .. }));
        for i in 0..PairRates::CAP + 10 {
            r.admit(&format!("f{i}"), "s", 10);
        }
        assert_eq!((r.map.len(), r.order.len()), (PairRates::CAP, PairRates::CAP), "one ring's worth of pairs");
        assert_eq!(r.admit("first", "s", 10), Admit::Send, "the oldest pair was dropped and starts a fresh window");
    }

    /// The suppression line carries the tag, so the loop guard takes it for a notice whatever wraps it,
    /// and it says how long.
    #[test]
    fn the_suppression_line_is_a_notice_and_says_for_how_long() {
        let j = suppressed_json("sess-1", "Worker", 500);
        let text = format!("{NOTICE_TAG} {j}");
        assert!(is_notice_text(&text));
        assert!(is_notice_text(&crate::agent_messaging::peer_prompt_text("Worker", "sess-1", "LT02", "node-a", &text)));
        assert_eq!(j["suppressed"], true);
        let m = j["message"].as_str().unwrap();
        assert!(m.starts_with("further turn-failure notices from 'Worker'") && m.ends_with("are suppressed for 9 min"), "{m}");
        assert!(suppressed_json("s", "t", 42)["message"].as_str().unwrap().ends_with("suppressed for 42 s"));
    }

    #[test]
    fn one_notice_per_message() {
        let b = NoticeBook::default();
        assert!(b.first_notice("m1") && !b.first_notice("m1") && b.first_notice("m2"));
    }

    /// Sending a message again needs a limit AND zero tool calls: a turn that acted is NEVER replayed.
    #[test]
    fn a_turn_with_a_tool_call_is_never_replayed() {
        let limit = Failure { kind: "usage_limit_exceeded".into(), resets_at: Some(5) };
        assert!(may_rewake(&limit, 0));
        assert!(!may_rewake(&limit, 1), "one tool call and the turn is not replayable");
        assert!(!may_rewake(&limit, 40));
        for kind in ["auth_required", "adapter_crash", "rpc_-32603"] {
            assert!(!may_rewake(&Failure { kind: kind.into(), resets_at: Some(5) }, 0), "{kind} is not a limit");
        }
    }

    /// Privacy matrix: whatever the error carried, the notice holds only the error kind, the reset
    /// time, and the recipient's id and title.
    #[test]
    fn the_notice_carries_only_the_allowed_fields() {
        let f = Failure { kind: "usage_limit_exceeded".into(), resets_at: Some(1_794_449_520) };
        let held = NoticeGroups { held: vec!["m1".into()], rewake_at: Some(1_794_449_600), ..Default::default() };
        let n = notice_json(&held, "tgt-id", "Build seat", &f, None);
        let mut keys: Vec<_> = n.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["errorKind", "message", "messageId", "messageIds", "resetsAt", "rewakeAt", "targetSessionId", "targetTitle", "type"]);
        assert_eq!((n["errorKind"].as_str(), n["resetsAt"].as_u64(), n["targetTitle"].as_str()), (Some("usage_limit_exceeded"), Some(1_794_449_520), Some("Build seat")));
        // No reset time: the notice says so and offers no re-wake.
        let n = notice_json(&not_started(&["m1"]), "tgt-id", "Build seat", &Failure { kind: "adapter_crash".into(), resets_at: None }, None);
        assert!(n["resetsAt"].is_null() && n["rewakeAt"].is_null());
        assert!(n["message"].as_str().unwrap().contains("will not retry"));
    }

    /// The text sent again is the text sent first, whatever it quotes, also from a team seat's prompt.
    #[test]
    fn the_sent_body_comes_back_whole() {
        let body = format!("first\n\nsecond, quoting:{REPLY_FOOTER} and more");
        let text = crate::agent_messaging::peer_prompt_text("Worker", "s1", "Mac", "node-a", &body);
        assert_eq!(sent_peer_body(&text), Some(body.as_str()));
        assert_eq!(sent_peer_body(&crate::teams::allow::neutralize_agent_origin_for_team_seat(text)), Some(body.as_str()));
        assert_eq!(sent_peer_body("a person's prompt"), None);
    }

    #[test]
    fn a_dropped_held_message_is_a_notice() {
        let one = held_dropped_text(&["m1"], "Seat", "t1", "the session was archived");
        assert_eq!(one, "Patchbay dropped your held message m1 to session 'Seat' (t1): the session was archived. It will not be delivered.");
        let two = held_dropped_text(&["m1", "m2"], "Seat", "t1", "the session was archived");
        assert!(two.contains("messages m1, m2 to") && two.ends_with("They will not be delivered."), "{two}");
        for t in [one, two] {
            assert!(is_notice_text(&crate::agent_messaging::peer_prompt_text("Seat", "t1", "Mac", "node-a", &t)));
        }
    }

    #[test]
    fn only_limit_kinds_are_replayable() {
        assert!(is_limit_kind("usage_limit_exceeded") && is_limit_kind("rate_limit_exceeded") && is_limit_kind("usage_limit_stop"));
        assert!(!is_limit_kind("billing"), "waiting does not fix a payment");
        assert!(!is_limit_kind("auth_required") && !is_limit_kind("adapter_crash") && !is_limit_kind("rpc_-32603"));
        assert_eq!(reset_seconds(1_794_449_520), 1_794_449_520);
        assert_eq!(reset_seconds(1_794_449_520_000), 1_794_449_520);
    }

    /// The exact message Codex sent for a usage limit: the clock text is read past the links in front of it, as the next
    /// occurrence of 1:44 PM local (a later time is today, an earlier or equal one tomorrow).
    #[test]
    fn the_codex_usage_limit_message_gives_its_reset_time() {
        const TEXT: &str = "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 1:44 PM.";
        let day = 1_794_441_600; // a UTC midnight
        let tz = -5 * 3600;
        let local = |h: i64, m: i64| day + h * 3600 + m * 60 - i64::from(tz);
        assert_eq!(parse_local_reset(TEXT, local(10, 0), tz), Some(local(13, 44) as u64), "later today");
        assert_eq!(parse_local_reset(TEXT, local(15, 0), tz), Some(local(13, 44) as u64 + 86_400), "already passed: tomorrow");
        assert_eq!(parse_local_reset(TEXT, local(13, 44), tz), Some(local(13, 44) as u64 + 86_400), "exactly now: tomorrow");
        assert_eq!(parse_local_reset("You've hit your usage limit.", local(10, 0), tz), None, "no time given");
    }

    /// `try again at H:MM AM/PM` is the NEXT occurrence of that local time: later today, or
    /// tomorrow when it already passed (across midnight), in the zone given.
    #[test]
    fn the_reset_clock_text_is_the_next_occurrence_across_midnight() {
        let day = 1_794_441_600; // a UTC midnight
        let tz = -5 * 3600; // local = UTC-5
        let local = |h: i64, m: i64| day + h * 3600 + m * 60 - i64::from(tz); // epoch of local day-0 H:MM
        // 2:00 PM local now; "2:37 PM" is later today, "9:52 AM" already passed: tomorrow.
        let now = local(14, 0) as i64;
        assert_eq!(parse_local_reset("... try again at 2:37 PM.", now, tz), Some(local(14, 37) as u64));
        assert_eq!(parse_local_reset("try again at 9:52 AM.", now, tz), Some(local(9, 52) as u64 + 86_400));
        // 11:30 PM local now: "12:10 AM" is after midnight (tomorrow), "11:45 PM" is still today.
        let late = local(23, 30) as i64;
        assert_eq!(parse_local_reset("try again at 12:10 AM", late, tz), Some(local(0, 10) as u64 + 86_400));
        assert_eq!(parse_local_reset("try again at 11:45 PM", late, tz), Some(local(23, 45) as u64));
        // 12:xx is noon (PM) or just after midnight (AM); a time that is exactly now means tomorrow.
        assert_eq!(parse_local_reset("try again at 12:00 PM", now, tz), Some(local(12, 0) as u64 + 86_400));
        assert_eq!(parse_local_reset("try again at 2:00 PM", now, tz), Some(local(14, 0) as u64 + 86_400));
        // Unparseable: no time, never a guess.
        for bad in ["try again later", "try again at 25:00 PM", "try again at 2:99 PM", "try again at 2:37", "no clock here", ""] {
            assert_eq!(parse_local_reset(bad, now, tz), None, "{bad}");
        }
    }
}
