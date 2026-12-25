//! Remote members' live view, after mosh's state synchronization: every live event belongs to a
//! topic and carries a point `(stream, seq)`. A remote member that comes back with the last point
//! it applied gets the events after it, merged into the smallest equivalent set, or a snapshot when
//! they're gone. See docs/design/mobile.md, section 3.

use std::collections::{BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Code session events (an envelope with `codeSessionId` and `event`).
pub const EV_CODE: &str = "code://event";
/// Chat stream events (`conversationId`, `streamer`, `streamerName`, `event`).
pub const EV_CHAT: &str = "mesh://chat";
/// Gateway to remote: a Code session's live summary changed (`id`, `live`).
pub const EV_LIVE: &str = "remote://live";
/// Gateway to remote: conversations or Code sessions changed; refetch the lists.
pub const EV_INDEX: &str = "remote://index-changed";
/// Gateway to remote: the gateway lost its feed for a topic (`topic`) and may have missed events
/// since. The phone starts that view over, as for a gap in the points.
pub const EV_STALE: &str = "remote://stale";
/// The topic carrying [`EV_LIVE`] and [`EV_INDEX`].
pub const TOPIC_INDEX: &str = "index";
/// Where an event's point sits in its payload.
pub const POINT_KEY: &str = "_pt";

/// Events kept per topic for resuming.
const RING_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Point {
    /// Stream id: new whenever the topic restarts (an agent start, a new reply, a new host).
    pub s: String,
    /// Sequence within the stream, from 1.
    pub n: u64,
}

pub fn session_topic(id: &str) -> String {
    format!("session:{id}")
}

pub fn chat_topic(id: &str) -> String {
    format!("chat:{id}")
}

/// The topic a live event belongs to, if it has one.
pub fn topic_of(name: &str, payload: &Value) -> Option<String> {
    match name {
        EV_CODE => payload["codeSessionId"].as_str().map(session_topic),
        EV_CHAT => payload["conversationId"].as_str().map(chat_topic),
        _ => None,
    }
}

pub fn point_of(payload: &Value) -> Option<Point> {
    serde_json::from_value(payload.get(POINT_KEY)?.clone()).ok()
}

/// Whether `next` follows `last` with events missing between them: numbers skipped in one
/// stream, or a new stream that doesn't begin at its first event.
pub fn is_gap(last: &Point, next: &Point) -> bool {
    if last.s == next.s { next.n > last.n + 1 } else { next.n > 1 }
}

/// Whether this event begins a new stream on its origin: an agent starting, or a reply starting.
pub fn starts_stream(name: &str, payload: &Value) -> bool {
    let ev = &payload["event"];
    match name {
        EV_CODE => ev["type"] == "status" && ev["state"] == "starting",
        EV_CHAT => ev["type"] == "started",
        _ => false,
    }
}

/// The origin's numbering: assigns points to the events it emits.
#[derive(Default)]
pub struct Numbering(HashMap<String, Point>);

impl Numbering {
    /// Stamp `payload` with the next point of its topic. Returns the topic.
    pub fn stamp(&mut self, name: &str, payload: &mut Value) -> Option<String> {
        let topic = topic_of(name, payload)?;
        let fresh = starts_stream(name, payload);
        let p = self.0.entry(topic.clone()).or_insert_with(|| Point { s: new_stream(), n: 0 });
        if fresh && p.n > 0 {
            *p = Point { s: new_stream(), n: 0 };
        }
        p.n += 1;
        if let Some(o) = payload.as_object_mut() {
            o.insert(POINT_KEY.into(), json!(p));
        }
        Some(topic)
    }
}

fn new_stream() -> String {
    hex::encode(rand::random::<[u8; 8]>())
}

/// Recent events of one topic's current stream.
#[derive(Default)]
pub struct Ring {
    stream: String,
    events: VecDeque<(u64, String, Value)>,
    bytes: usize,
    /// Holds the stream from its first event.
    complete: bool,
    /// What fed it went away: the stream may have gone on without it.
    stale: bool,
}

impl Ring {
    pub fn push(&mut self, pt: &Point, name: &str, payload: &Value) {
        if pt.s != self.stream {
            *self = Ring { stream: pt.s.clone(), complete: pt.n == 1, ..Ring::default() };
        } else if let Some((last, _, _)) = self.events.back() {
            if pt.n <= *last {
                return;
            }
            if pt.n != last + 1 {
                // A gap (events missed while disconnected): what came before no longer resumes.
                self.events.clear();
                self.bytes = 0;
                self.complete = false;
            }
        }
        self.stale = false;
        let size = payload.to_string().len() + name.len();
        self.events.push_back((pt.n, name.to_owned(), payload.clone()));
        self.bytes += size;
        while self.bytes > RING_BYTES && self.events.len() > 1 {
            if let Some((_, n, p)) = self.events.pop_front() {
                self.bytes -= p.to_string().len() + n.len();
                self.complete = false;
            }
        }
    }

    /// The connection it came over dropped. Until the stream continues, a snapshot takes nothing
    /// from it: the saved transcript may already hold the turn it shows unfinished.
    pub fn mark_stale(&mut self) {
        self.stale = true;
    }

    pub fn last(&self) -> Option<Point> {
        self.events.back().map(|(n, _, _)| Point { s: self.stream.clone(), n: *n })
    }

    /// Whether what fed the ring went away and the stream hasn't continued since: events may be
    /// missing after [`Ring::last`].
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    /// The events after `pt`, when this ring still holds all of them. While the ring is stale
    /// it can't tell that nothing came after its last event; the caller decides whether that
    /// answer is good enough (see `plan_subscribe`).
    pub fn since(&self, pt: &Point) -> Option<Vec<(String, Value)>> {
        if pt.s != self.stream {
            return None;
        }
        let first = self.events.front().map(|e| e.0)?;
        let last = self.events.back().map(|e| e.0)?;
        if pt.n >= last {
            return Some(Vec::new());
        }
        if pt.n + 1 < first {
            return None;
        }
        Some(self.events.iter().filter(|e| e.0 > pt.n).map(|(_, n, p)| (n.clone(), p.clone())).collect())
    }

    /// For a snapshot of a session whose saved transcript shows every event up to `through`: the
    /// events after it, which that transcript lacks (turns that ended while no window kept it up to
    /// date). `through` in an earlier stream (the agent has restarted since) means the whole of this
    /// stream is newer, which only a ring that holds it from its first event can give. `None` when the
    /// ring cannot say (stale, or it no longer reaches back to `through`): the caller falls back to
    /// the turn in progress.
    pub fn after_saved(&self, through: &Point) -> Option<Vec<(String, Value)>> {
        if self.stale {
            return None;
        }
        if through.s == self.stream {
            return self.since(through);
        }
        (self.complete && !self.events.is_empty()).then(|| self.events.iter().map(|(_, n, p)| (n.clone(), p.clone())).collect())
    }

    /// For a snapshot: the events after the last one matching `boundary` (a finished turn), or
    /// the whole stream when none matches. `covered` is false when the start of that span is gone.
    pub fn tail(&self, boundary: impl Fn(&str, &Value) -> bool) -> (Vec<(String, Value)>, bool) {
        if self.stale {
            return (Vec::new(), false);
        }
        let cut = self.events.iter().rposition(|(_, n, p)| boundary(n, p));
        let covered = cut.is_some() || self.complete;
        let start = cut.map(|i| i + 1).unwrap_or(0);
        (self.events.iter().skip(start).map(|(_, n, p)| (n.clone(), p.clone())).collect(), covered)
    }
}

fn kind(e: &(String, Value)) -> &str {
    e.1["event"]["type"].as_str().unwrap_or_default()
}

/// Text chunk kind of a Code update (agent, thought or user text), for merging neighbours.
fn code_chunk(e: &(String, Value)) -> Option<&str> {
    if e.0 != EV_CODE || kind(e) != "update" {
        return None;
    }
    let u = &e.1["event"]["update"];
    let k = u["sessionUpdate"].as_str()?;
    (matches!(k, "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk") && u["content"]["type"] == "text")
        .then_some(k)
}

/// Patchbay's own agent marks what it replays while it loads a session (`Session::replay`): a
/// window that has the session file's page skips those, so they must not merge with live events.
fn is_load_replay(e: &(String, Value)) -> bool {
    e.1["event"]["update"]["_meta"]["sessionLoadReplay"] == true
}

fn tool_update_id(e: &(String, Value)) -> Option<String> {
    if e.0 != EV_CODE || kind(e) != "update" {
        return None;
    }
    let u = &e.1["event"]["update"];
    matches!(u["sessionUpdate"].as_str()?, "tool_call" | "tool_call_update").then(|| u["toolCallId"].as_str().map(str::to_owned))?
}

/// Merge a run of events into the smallest set the UI reduces to the same state.
///
/// Neighbouring text chunks join, updates to one tool call fold into its first appearance,
/// only the latest usage and config remain, and permission requests answered meanwhile vanish.
pub fn coalesce(events: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let resolved: BTreeSet<String> = events
        .iter()
        .filter(|e| e.0 == EV_CODE && kind(e) == "permissionResolved")
        .filter_map(|e| e.1["event"]["requestId"].as_str().map(str::to_owned))
        .collect();
    let last_of = |t: &str| events.iter().rposition(|e| e.0 == EV_CODE && kind(e) == t);
    let (last_usage, last_config) = (last_of("usage"), last_of("config"));
    let mut out: Vec<(String, Value)> = Vec::with_capacity(events.len());
    let mut tool_at: HashMap<(String, bool), usize> = HashMap::new();
    for (i, e) in events.into_iter().enumerate() {
        if e.0 == EV_CODE {
            let k = kind(&e);
            let rid = e.1["event"]["requestId"].as_str().unwrap_or_default();
            if (k == "permission" || k == "permissionResolved") && resolved.contains(rid) {
                continue;
            }
            if (k == "usage" && Some(i) != last_usage) || (k == "config" && Some(i) != last_config) {
                continue;
            }
            if let Some(chunk) = code_chunk(&e)
                && let Some(prev) = out.last_mut()
                && code_chunk(prev) == Some(chunk)
                && is_load_replay(prev) == is_load_replay(&e)
            {
                let add = e.1["event"]["update"]["content"]["text"].as_str().unwrap_or_default().to_owned();
                if let Some(t) = prev.1["event"]["update"]["content"]["text"].as_str().map(|t| t.to_owned() + &add) {
                    prev.1["event"]["update"]["content"]["text"] = Value::String(t);
                }
                if let Some(pt) = e.1.get(POINT_KEY) {
                    prev.1[POINT_KEY] = pt.clone();
                }
                continue;
            }
            if let Some(id) = tool_update_id(&e) {
                let key = (id, is_load_replay(&e));
                if let Some(&at) = tool_at.get(&key) {
                    let target = &mut out[at].1["event"]["update"];
                    if let (Some(dst), Some(src)) = (target.as_object_mut(), e.1["event"]["update"].as_object()) {
                        for (k, v) in src {
                            if k != "sessionUpdate" && !v.is_null() {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    continue;
                }
                tool_at.insert(key, out.len());
            }
        } else if e.0 == EV_CHAT {
            let k = kind(&e).to_owned();
            if let Some(prev) = out.last_mut()
                && prev.0 == EV_CHAT
                && kind(prev) == k
            {
                match k.as_str() {
                    "text" | "reasoning" => {
                        let add = e.1["event"]["text"].as_str().unwrap_or_default().to_owned();
                        if let Some(t) = prev.1["event"]["text"].as_str().map(|t| t.to_owned() + &add) {
                            prev.1["event"]["text"] = Value::String(t);
                        }
                        if let Some(pt) = e.1.get(POINT_KEY) {
                            prev.1[POINT_KEY] = pt.clone();
                        }
                        continue;
                    }
                    "status" => {
                        *prev = e;
                        continue;
                    }
                    _ => {}
                }
            }
        }
        out.push(e);
    }
    out
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "cause", rename_all = "camelCase")]
pub enum LimitReason {
    Plan { percent: u32, setting: u8, window: PlanWindow },
    ExtraUsage,
    Cursor,
    Provider,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PlanWindow {
    FiveHour,
    Weekly,
}

/// A reason this version doesn't know (a newer host's cause or window) reads as none: one of them must
/// not fail the whole reply it came in, which carries every session of that host.
fn known_reason<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<LimitReason>, D::Error> {
    Ok(LimitReason::deserialize(Value::deserialize(d)?).ok())
}

/// What the session list shows for a Code session, kept by every gateway from the events it sees.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Live {
    /// `starting`, `ready` or `exited`.
    pub status: String,
    /// Mid-turn.
    pub busy: bool,
    /// Open permission requests.
    pub permissions: BTreeSet<String>,
    /// Open questions the agent asked (AskUserQuestion). Absent from older hosts.
    #[serde(default)]
    pub questions: BTreeSet<String>,
    /// Mid-turn with nothing from the agent for the host's stall limit (a `stalled` event),
    /// until the agent sends anything else. Absent from older hosts.
    #[serde(default)]
    pub stalled: bool,
    /// Usage limit status, independent of agent activity.
    #[serde(default)]
    pub limited: bool,
    #[serde(default)]
    pub limited_until: Option<i64>,
    #[serde(default, deserialize_with = "known_reason", skip_serializing_if = "Option::is_none")]
    pub limit_reason: Option<LimitReason>,
    /// Unix ms of the last activity event.
    pub last: i64,
}

impl Live {
    /// Whether the session list would show the same for both: everything but the time.
    pub fn same_as_shown(&self, other: &Live) -> bool {
        self.status == other.status
            && self.busy == other.busy
            && self.permissions == other.permissions
            && self.questions == other.questions
            && self.stalled == other.stalled
            && self.limited == other.limited
            && self.limited_until == other.limited_until
            && self.limit_reason == other.limit_reason
    }

    /// Fold one Code event in. Returns whether what the list shows changed.
    pub fn apply(&mut self, payload: &Value, now: i64) -> bool {
        let ev = &payload["event"];
        let kind = ev["type"].as_str().unwrap_or_default();
        if kind == "limited" {
            let before = (self.limited, self.limited_until, self.limit_reason);
            self.limited = ev["limited"].as_bool().unwrap_or_default();
            self.limited_until = if self.limited { ev["until"].as_i64() } else { None };
            self.limit_reason = if self.limited {
                LimitReason::deserialize(&ev["reason"]).ok()
            } else {
                None
            };
            return before != (self.limited, self.limited_until, self.limit_reason);
        }
        let before = (self.status.clone(), self.busy, self.permissions.len(), self.questions.len(), self.stalled);
        let rid = ev["requestId"].as_str().map(str::to_owned);
        // Anything but the stall report itself is a sign of life, as on the host.
        self.stalled = kind == "stalled";
        match kind {
            "status" => {
                self.status = ev["state"].as_str().unwrap_or_default().to_owned();
                if self.status == "exited" {
                    self.busy = false;
                    self.permissions.clear();
                    self.questions.clear();
                }
            }
            "userPrompt" => self.busy = true,
            "promptDone" => self.busy = false,
            "permission" => self.permissions.extend(rid),
            "permissionResolved" => {
                if let Some(r) = rid {
                    self.permissions.remove(&r);
                }
            }
            "question" => self.questions.extend(rid),
            "questionResolved" => {
                if let Some(r) = rid {
                    self.questions.remove(&r);
                }
            }
            _ => {}
        }
        let moved = now - self.last > 30_000;
        self.last = now;
        before != (self.status.clone(), self.busy, self.permissions.len(), self.questions.len(), self.stalled) || moved
    }
}

/// How far a saved Code transcript goes: the point of the last event its view applied. The
/// window writes it right after the version, so reading it costs a few bytes, not the transcript.
pub fn saved_through(head: &str) -> Option<Point> {
    let rest = head.strip_prefix("{\"v\":1,\"through\":")?;
    serde_json::Deserializer::from_str(rest).into_iter::<Point>().next()?.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(t: Value) -> (String, Value) {
        (EV_CODE.into(), json!({ "codeSessionId": "s", "event": t }))
    }

    fn chunk(text: &str) -> (String, Value) {
        code(json!({ "type": "update", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } } }))
    }

    #[test]
    fn limited_is_live_state_without_activity_and_old_payloads_parse() {
        let mut live: Live = serde_json::from_value(json!({
            "status": "ready", "busy": true, "permissions": [], "stalled": true, "last": 42
        })).unwrap();
        assert!(!live.limited && live.limited_until.is_none() && live.limit_reason.is_none());
        let before = live.clone();
        let (_, event) = code(json!({ "type": "limited", "limited": true, "until": 120_000 }));
        assert!(live.apply(&event, 90_000));
        assert!(!before.same_as_shown(&live));
        assert_eq!((live.limited, live.limited_until), (true, Some(120_000)));
        assert!(live.stalled && live.busy);
        assert_eq!(live.last, 42);
        assert!(!live.apply(&event, 90_001));
        let mut measured = event;
        measured["event"]["reason"] = json!({ "cause": "plan", "percent": 95, "window": "weekly", "setting": 95 });
        assert!(live.apply(&measured, 90_002));
        let prior = live.clone();
        measured["event"]["reason"]["percent"] = json!(96);
        assert!(live.apply(&measured, 90_003));
        assert!(!live.same_as_shown(&prior));
        let (_, clear) = code(json!({ "type": "limited", "limited": false, "until": null }));
        assert!(live.apply(&clear, 121_000));
        assert_eq!(live, before);
    }

    /// A host's `code.live` reply is read in one go: a cause or a window from a later version costs that
    /// session its reason, never another session its state.
    #[test]
    fn an_unknown_limit_reason_does_not_drop_the_hosts_other_sessions() {
        let row = |reason: Value| json!({
            "status": "ready", "busy": true, "permissions": ["p1"], "limited": true, "limitedUntil": 120_000,
            "limitReason": reason, "last": 42
        });
        let known = json!({ "cause": "plan", "percent": 96, "setting": 95, "window": "weekly" });
        for unknown in [json!({ "cause": "monthly" }), json!({ "cause": "plan", "percent": 96, "setting": 95, "window": "monthly" })] {
            let reply = json!({ "new": row(unknown), "old": row(known.clone()), "none": row(Value::Null) });
            let live: HashMap<String, Live> = serde_json::from_value(reply).unwrap();
            assert!(live["new"].busy && live["new"].limited && live["new"].permissions.contains("p1"));
            assert_eq!((live["new"].limited_until, live["new"].limit_reason), (Some(120_000), None));
            assert_eq!(live["old"].limit_reason, Some(LimitReason::Plan { percent: 96, setting: 95, window: PlanWindow::Weekly }));
            assert_eq!(live["none"].limit_reason, None);
        }
    }

    #[test]
    fn numbering_restarts_on_a_new_stream() {
        let mut n = Numbering::default();
        let mut a = code(json!({ "type": "status", "state": "starting" })).1;
        n.stamp(EV_CODE, &mut a);
        let mut b = chunk("x").1;
        n.stamp(EV_CODE, &mut b);
        let (pa, pb) = (point_of(&a).unwrap(), point_of(&b).unwrap());
        assert_eq!((pa.n, pb.n), (1, 2));
        assert_eq!(pa.s, pb.s);
        let mut c = code(json!({ "type": "status", "state": "starting" })).1;
        n.stamp(EV_CODE, &mut c);
        let pc = point_of(&c).unwrap();
        assert_eq!(pc.n, 1);
        assert_ne!(pc.s, pa.s);
    }

    #[test]
    fn live_state_compares_without_the_time() {
        let a = Live { status: "ready".into(), busy: true, permissions: ["p1".to_string()].into(), last: 5, ..Live::default() };
        let mut b = a.clone();
        b.last = 99;
        assert!(a.same_as_shown(&b));
        b.permissions.clear();
        assert!(!a.same_as_shown(&b));
    }

    #[test]
    fn gap_is_skipped_numbers_or_a_stream_that_starts_late() {
        let p = |s: &str, n: u64| Point { s: s.into(), n };
        assert!(!is_gap(&p("a", 4), &p("a", 5)));
        assert!(!is_gap(&p("a", 4), &p("a", 4)), "a repeat is not a gap");
        assert!(!is_gap(&p("a", 4), &p("a", 2)), "an old one is not a gap");
        assert!(is_gap(&p("a", 4), &p("a", 6)));
        assert!(!is_gap(&p("a", 4), &p("b", 1)), "a new stream from its first event");
        assert!(is_gap(&p("a", 4), &p("b", 3)), "the new stream's start went missing");
    }

    #[test]
    fn ring_resumes_or_asks_for_a_snapshot() {
        let mut r = Ring::default();
        let s = "a".to_string();
        for n in 1..=5 {
            r.push(&Point { s: s.clone(), n }, EV_CODE, &chunk(&n.to_string()).1);
        }
        assert_eq!(r.since(&Point { s: s.clone(), n: 3 }).unwrap().len(), 2);
        assert_eq!(r.since(&Point { s: s.clone(), n: 5 }).unwrap().len(), 0);
        assert!(r.since(&Point { s: "other".into(), n: 3 }).is_none());
        // A gap drops what came before.
        r.push(&Point { s: s.clone(), n: 9 }, EV_CODE, &chunk("9").1);
        assert!(r.since(&Point { s: s.clone(), n: 3 }).is_none());
        assert_eq!(r.since(&Point { s, n: 8 }).unwrap().len(), 1);
    }

    #[test]
    fn ring_tail_starts_after_the_last_finished_turn() {
        let mut r = Ring::default();
        let evs = [
            code(json!({ "type": "status", "state": "starting" })),
            chunk("old"),
            code(json!({ "type": "promptDone", "stopReason": "end_turn" })),
            code(json!({ "type": "userPrompt", "text": "go", "origin": "p" })),
            chunk("new"),
        ];
        for (i, e) in evs.iter().enumerate() {
            r.push(&Point { s: "a".into(), n: i as u64 + 1 }, &e.0, &e.1);
        }
        let (tail, covered) = r.tail(|_, p| p["event"]["type"] == "promptDone");
        assert!(covered);
        assert_eq!(tail.len(), 2);
    }

    #[test]
    fn stale_ring_gives_no_tail_until_the_stream_continues() {
        let mut r = Ring::default();
        let evs = [code(json!({ "type": "userPrompt", "text": "go", "origin": "p" })), chunk("half")];
        for (i, e) in evs.iter().enumerate() {
            r.push(&Point { s: "a".into(), n: i as u64 + 1 }, &e.0, &e.1);
        }
        r.mark_stale();
        let (tail, covered) = r.tail(|_, p| p["event"]["type"] == "promptDone");
        assert!(tail.is_empty() && !covered);
        // Resuming from a point still works: those events did happen. `is_stale` tells the caller
        // that events after the last one may be missing.
        assert!(r.is_stale());
        assert_eq!(r.since(&Point { s: "a".into(), n: 1 }).unwrap().len(), 1);
        // The stream went on meanwhile: the gap drops the old part and the tail is the new one.
        r.push(&Point { s: "a".into(), n: 7 }, EV_CODE, &chunk("next").1);
        let (tail, covered) = r.tail(|_, p| p["event"]["type"] == "promptDone");
        assert_eq!((tail.len(), covered), (1, false));
        // Nothing was missed: the old part holds again.
        let mut r = Ring::default();
        for (i, e) in evs.iter().enumerate() {
            r.push(&Point { s: "a".into(), n: i as u64 + 1 }, &e.0, &e.1);
        }
        r.mark_stale();
        r.push(&Point { s: "a".into(), n: 3 }, EV_CODE, &chunk("on").1);
        assert!(!r.is_stale(), "the stream continued: nothing was missed");
        assert_eq!(r.tail(|_, p| p["event"]["type"] == "promptDone").0.len(), 3);
    }

    #[test]
    fn coalesce_merges_without_changing_the_outcome() {
        let evs = vec![
            chunk("Hel"),
            chunk("lo"),
            code(json!({ "type": "update", "update": { "sessionUpdate": "tool_call", "toolCallId": "t", "title": "Read", "status": "pending" } })),
            code(json!({ "type": "permission", "requestId": "r1", "request": {} })),
            code(json!({ "type": "usage", "usage": 1 })),
            code(json!({ "type": "update", "update": { "sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "completed", "title": null } })),
            code(json!({ "type": "permissionResolved", "requestId": "r1" })),
            code(json!({ "type": "permission", "requestId": "r2", "request": {} })),
            chunk(" world"),
            code(json!({ "type": "usage", "usage": 2 })),
        ];
        let out = coalesce(evs);
        let kinds: Vec<&str> = out.iter().map(kind).collect();
        assert_eq!(kinds, ["update", "update", "permission", "update", "usage"]);
        assert_eq!(out[0].1["event"]["update"]["content"]["text"], "Hello");
        let tool = &out[1].1["event"]["update"];
        assert_eq!((tool["status"].as_str(), tool["title"].as_str()), (Some("completed"), Some("Read")));
        assert_eq!(out[2].1["event"]["requestId"], "r2");
        assert_eq!(out[4].1["event"]["usage"], 2);
    }

    /// A window skips the marked replay when it has the file's page: nothing live may be in it.
    #[test]
    fn coalesce_keeps_a_replay_apart_from_live_events() {
        let marked = |mut e: (String, Value)| {
            e.1["event"]["update"]["_meta"] = json!({ "sessionLoadReplay": true });
            e
        };
        let tool = |status: &str| {
            code(json!({ "type": "update", "update": { "sessionUpdate": "tool_call_update", "toolCallId": "t", "status": status } }))
        };
        let out = coalesce(vec![marked(chunk("a")), marked(chunk("b")), chunk("c"), marked(tool("pending")), tool("completed")]);
        let texts: Vec<&str> = out.iter().filter_map(|e| e.1["event"]["update"]["content"]["text"].as_str()).collect();
        assert_eq!(texts, ["ab", "c"]);
        assert_eq!(out.iter().map(is_load_replay).collect::<Vec<_>>(), [true, false, true, false]);
        assert_eq!(out[3].1["event"]["update"]["status"], "completed");
    }

    #[test]
    fn coalesce_joins_chat_text() {
        let chat = |t: &str, text: &str| (EV_CHAT.to_string(), json!({ "conversationId": "c", "event": { "type": t, "text": text } }));
        let out = coalesce(vec![chat("started", ""), chat("text", "a"), chat("text", "b"), chat("reasoning", "r"), chat("text", "c")]);
        let texts: Vec<&str> = out.iter().map(|e| e.1["event"]["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["", "ab", "r", "c"]);
    }

    #[test]
    fn live_tracks_what_needs_you() {
        let mut l = Live::default();
        assert!(l.apply(&json!({ "event": { "type": "status", "state": "ready" } }), 1));
        assert!(l.apply(&json!({ "event": { "type": "userPrompt" } }), 2));
        assert!(l.apply(&json!({ "event": { "type": "permission", "requestId": "r" } }), 3));
        assert_eq!(l.permissions.len(), 1);
        assert!(!l.apply(&json!({ "event": { "type": "update" } }), 4));
        assert!(l.apply(&json!({ "event": { "type": "permissionResolved", "requestId": "r" } }), 5));
        assert!(l.busy && l.permissions.is_empty());
    }

    #[test]
    fn live_tracks_open_questions() {
        let mut l = Live::default();
        assert!(l.apply(&json!({ "event": { "type": "question", "requestId": "q" } }), 1));
        assert_eq!(l.questions.len(), 1);
        assert!(l.permissions.is_empty());
        assert!(!l.apply(&json!({ "event": { "type": "update" } }), 2));
        assert!(l.apply(&json!({ "event": { "type": "questionResolved", "requestId": "q" } }), 3));
        assert!(l.questions.is_empty());
        // An exiting agent takes its open questions with it.
        l.apply(&json!({ "event": { "type": "question", "requestId": "q2" } }), 4);
        assert!(l.apply(&json!({ "event": { "type": "status", "state": "exited" } }), 5));
        assert!(l.questions.is_empty());
    }

    #[test]
    fn live_tracks_a_stalled_turn_until_the_agent_speaks() {
        let mut l = Live::default();
        l.apply(&json!({ "event": { "type": "userPrompt" } }), 1);
        assert!(l.apply(&json!({ "event": { "type": "stalled", "message": "quiet", "quietSecs": 600 } }), 2));
        assert!(l.stalled && l.busy, "stalled, and the turn is left running");
        assert!(l.apply(&json!({ "event": { "type": "update" } }), 3), "a sign of life changes the list");
        assert!(!l.stalled);
        l.apply(&json!({ "event": { "type": "stalled" } }), 4);
        l.apply(&json!({ "event": { "type": "promptDone" } }), 5);
        assert!(!l.stalled && !l.busy);
        let old: Live = serde_json::from_value(json!({ "status": "ready", "busy": true, "permissions": [], "last": 1 })).unwrap();
        assert!(!old.stalled, "absent from older hosts");
    }

    /// An observer follows only the `index` topic, so only events whose topic is `index` reach
    /// it raw. No event maps there: transcripts and tool output (session and chat topics) never do.
    #[test]
    fn no_event_maps_to_the_index_topic() {
        for name in [EV_CODE, EV_CHAT, EV_LIVE, EV_INDEX, EV_STALE, "x"] {
            for id in ["index", "", "session:index"] {
                let p = serde_json::json!({ "codeSessionId": id, "conversationId": id });
                assert_ne!(topic_of(name, &p).as_deref(), Some(TOPIC_INDEX), "{name} {id}");
            }
        }
    }

    fn point(s: &str, n: u64) -> Point {
        Point { s: s.into(), n }
    }

    fn pushed(ring: &mut Ring, s: &str, ns: std::ops::RangeInclusive<u64>) {
        for n in ns {
            ring.push(&point(s, n), EV_CODE, &json!({ "codeSessionId": "s", "event": { "type": "update", "n": n }, "_pt": point(s, n) }));
        }
    }

    #[test]
    fn a_saved_transcripts_reach_is_read_from_its_head() {
        let j = r#"{"v":1,"through":{"s":"ab","n":7},"entries":[{"kind":"user","text":"hi"}],"toolCalls":{}}"#;
        assert_eq!(saved_through(j), Some(point("ab", 7)));
        assert_eq!(saved_through(r#"{"v":1,"entries":[],"toolCalls":{}}"#), None, "an older save has no reach");
        assert_eq!(saved_through(r#"{"v":1,"through":"junk"}"#), None);
        assert_eq!(saved_through(""), None);
    }

    #[test]
    fn events_after_a_saved_transcripts_reach_come_back_when_the_ring_holds_them() {
        let mut ring = Ring::default();
        pushed(&mut ring, "a", 1..=10);
        let after = |p: Point| ring.after_saved(&p).map(|e| e.iter().map(|x| x.1["event"]["n"].as_u64().unwrap()).collect::<Vec<_>>());
        assert_eq!(after(point("a", 6)), Some(vec![7, 8, 9, 10]), "the turns after the save");
        assert_eq!(after(point("a", 10)), Some(vec![]), "a save that is up to date");
        assert_eq!(after(point("old", 99)), Some((1..=10).collect()), "an earlier stream: this whole run is newer");
    }

    #[test]
    fn a_ring_that_cannot_reach_back_says_so() {
        let mut ring = Ring::default();
        pushed(&mut ring, "a", 5..=10); // starts mid-stream: not complete
        assert_eq!(ring.after_saved(&point("a", 2)), None, "the events between the save and the ring are gone");
        assert_eq!(ring.after_saved(&point("old", 1)), None, "an earlier stream and a ring that lacks its start");
        let mut whole = Ring::default();
        pushed(&mut whole, "a", 1..=3);
        whole.mark_stale();
        assert_eq!(whole.after_saved(&point("a", 1)), None, "a stale ring cannot say nothing came after");
    }
}
