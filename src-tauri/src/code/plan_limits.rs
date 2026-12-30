//! Claude subscription limits (the 5-hour and weekly windows) as Claude Code and Patchbay's agent report them, and
//! the guard that stops its turns before they run past the plan into extra usage.
//!
//! claude-agent-acp forwards the SDK's `rate_limit_event` as a `usage_update` carrying
//! `_meta["_claude/rateLimit"]`. The SDK sends one only when the numbers change, and the adapter
//! drops one that comes before the turn's first reply, so a crossing can show up a step late.
//! Patchbay's own agent, on a Claude login, reads the same numbers from Anthropic's
//! `anthropic-ratelimit-unified-*` response headers and reports them in the same shape.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::prefs::UsageLimit;

/// One usage window: the fraction used (0 to 1) and when it resets (unix seconds).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub utilization: f64,
    pub resets_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanLimits {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
    /// Turns are billed as extra usage, past the plan, until this time (unix seconds).
    pub overage_until: Option<i64>,
    /// When Claude Code reported these (unix seconds).
    pub observed_at: i64,
}

/// One report kept for the usage panel's history of busy periods.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    pub at: i64,
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

/// Samples older than this can't fall in a live window any more (the longest is seven days).
const HISTORY_SECS: i64 = 8 * 86400;

/// Adds a report to the history unless it repeats the last one, and drops samples too old to matter.
pub fn push_sample(history: &mut Vec<Sample>, limits: &PlanLimits) -> bool {
    let sample = Sample { at: limits.observed_at, five_hour: limits.five_hour, seven_day: limits.seven_day };
    if sample.five_hour.is_none() && sample.seven_day.is_none() {
        return false;
    }
    if history.last().is_some_and(|l| l.five_hour == sample.five_hour && l.seven_day == sample.seven_day) {
        return false;
    }
    history.push(sample);
    history.retain(|s| s.at > limits.observed_at - HISTORY_SECS);
    true
}

/// The window over the limit, for the message that explains a stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub what: &'static str,
    pub percent: u32,
    pub resets_at: i64,
}

impl PlanLimits {
    /// The limits in an ACP `usage_update`, if it carries any.
    pub fn from_update(update: &Value) -> Option<Self> {
        let info = &update["_meta"]["_claude/rateLimit"];
        if !info.is_object() {
            return None;
        }
        let window = |w: &Value| {
            Some(Window { utilization: w["utilization"].as_f64()?, resets_at: w["resetsAt"].as_i64()? })
        };
        let unified = &info["unifiedWindows"];
        let mut l = PlanLimits {
            five_hour: window(&unified["five_hour"]),
            seven_day: window(&unified["seven_day"]),
            overage_until: None,
            observed_at: now(),
        };
        // Older CLIs report only the window that is closest to its limit.
        if l.five_hour.is_none() && l.seven_day.is_none()
            && let Some(w) = window(info)
        {
            match info["rateLimitType"].as_str() {
                Some("five_hour") => l.five_hour = Some(w),
                Some(t) if t.starts_with("seven_day") => l.seven_day = Some(w),
                _ => {}
            }
        }
        if info["isUsingOverage"] == true {
            l.overage_until = info["resetsAt"]
                .as_i64()
                .or(l.five_hour.map(|w| w.resets_at))
                .or(l.seven_day.map(|w| w.resets_at));
        }
        Some(l)
    }

    /// The window at or past `percent` that resets last, ignoring windows that have reset.
    pub fn hit(&self, percent: u8, now: i64) -> Option<Hit> {
        let over = |what, w: Option<Window>| {
            w.filter(|w| w.resets_at > now && w.utilization * 100.0 >= f64::from(percent) - 1e-9)
                .map(|w| Hit { what, percent: (w.utilization * 100.0).round() as u32, resets_at: w.resets_at })
        };
        let overage = self
            .overage_until
            .filter(|t| *t > now)
            .map(|t| Hit { what: "extra usage", percent: 100, resets_at: t });
        [over("5-hour", self.five_hour), over("weekly", self.seven_day), overage]
            .into_iter()
            .flatten()
            .max_by_key(|h| h.resets_at)
    }
}

impl Hit {
    /// `account` names the account this hit belongs to (a provider or the login's own name),
    /// so the stop can never be read as another account's limit; empty keeps the generic
    /// wording for callers with no name to give.
    pub fn message(&self, limit: u8, now: i64, account: &str) -> String {
        let used = if self.what == "extra usage" {
            if account.is_empty() {
                "Your Claude plan is past its limits and using extra usage".to_owned()
            } else {
                format!("Your {account} plan is past its limits and using extra usage")
            }
        } else {
            let subject = if account.is_empty() { "your Claude plan's".to_owned() } else { format!("{account}'s") };
            format!("You have used {}% of {subject} {} limit", self.percent, self.what)
        };
        format!(
            "{used}, so Patchbay stops its turns at {limit}%. The limit resets in {}. Change this under Settings › Coding agents.",
            fmt_wait(self.resets_at - now)
        )
    }

    /// What the agent and the senders of its messages are told the stop was for (pb-20261121-01):
    /// no account name, since that can be an email.
    pub fn reason(&self, now: i64) -> String {
        if self.what == "extra usage" {
            format!("the plan is past its limits and using extra usage; it resets in {}", fmt_wait(self.resets_at - now))
        } else {
            format!(
                "the {} usage limit was reached ({}%); it resets in {}",
                self.what, self.percent, fmt_wait(self.resets_at - now)
            )
        }
    }

    /// The refusal an agent's message gets when the RECIPIENT's account is over: it names the
    /// recipient and its account, and never says the sender used anything.
    pub fn recipient_message(&self, limit: u8, now: i64, target: &str) -> String {
        let over = if self.what == "extra usage" {
            "is past its limits and using extra usage".to_owned()
        } else {
            format!("is at {}% of its {} limit", self.percent, self.what)
        };
        format!(
            "{target}'s plan account {over}, so Patchbay stops its turns at {limit}% and won't start one for your message. This is the recipient's account, not yours. The limit resets in {}. Change this under Settings › Coding agents.",
            fmt_wait(self.resets_at - now)
        )
    }
}

pub(super) fn fmt_wait(secs: i64) -> String {
    let m = (secs.max(60) + 59) / 60;
    match (m / 1440, m / 60 % 24, m % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// One Claude account's latest limits and their history.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Account {
    pub latest: Option<PlanLimits>,
    pub history: Vec<Sample>,
    /// The organization's name, when known: names an account no provider here uses.
    pub name: Option<String>,
}

/// Without the name: a personal organization's holds the owner's email.
impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").field("latest", &self.latest).field("history", &self.history).finish_non_exhaustive()
    }
}

impl Account {
    /// Fold another report of the same account into this one (newer latest wins; histories merge).
    pub fn absorb(&mut self, other: Self) {
        if self.name.is_none() {
            self.name = other.name;
        }
        match (&self.latest, other.latest) {
            (Some(a), Some(b)) if b.observed_at >= a.observed_at => self.latest = Some(b),
            (None, Some(b)) => self.latest = Some(b),
            _ => {}
        }
        let mut samples = std::mem::take(&mut self.history);
        samples.extend(other.history);
        samples.sort_by_key(|s| s.at);
        self.history.clear();
        for s in samples {
            let _ = push_sample(
                &mut self.history,
                &PlanLimits {
                    five_hour: s.five_hour,
                    seven_day: s.seven_day,
                    observed_at: s.at,
                    ..Default::default()
                },
            );
        }
    }
}

/// Each Claude account's limits, keyed by `claude_auth::account`, shared by every session on
/// that account on this node. Accounts never count against each other.
#[derive(Default)]
pub struct PlanGuard {
    accounts: Mutex<BTreeMap<String, Account>>,
    pub sessions: PlanSessions,
}

/// Each provider owns a separate set of stopped turns and pending resumes.
#[derive(Default)]
pub struct PlanSessions {
    /// Sessions cancelled for the limit whose turn hasn't ended yet.
    stopping: Mutex<HashSet<String>>,
    /// Sessions the guard stopped, to prompt again once the limit lifts: id -> when it resets.
    resume: Mutex<BTreeMap<String, i64>>,
}

impl PlanGuard {
    /// Records a report for `account`; true if it changed the account's history.
    pub fn record(&self, account: &str, name: Option<String>, limits: PlanLimits) -> bool {
        let mut accounts = self.accounts.lock().unwrap();
        let a = accounts.entry(account.to_owned()).or_default();
        if name.is_some() {
            a.name = name;
        }
        let changed = push_sample(&mut a.history, &limits);
        a.latest = Some(limits);
        changed
    }

    pub fn accounts(&self) -> BTreeMap<String, Account> {
        self.accounts.lock().unwrap().clone()
    }

    pub fn set_accounts(&self, accounts: BTreeMap<String, Account>) {
        *self.accounts.lock().unwrap() = accounts;
    }

    pub fn account(&self, account: &str) -> Account {
        self.accounts.lock().unwrap().get(account).cloned().unwrap_or_default()
    }

    pub(crate) fn any_hit(&self, limit: &UsageLimit, now: i64) -> bool {
        limit.enabled && self.accounts.lock().unwrap().values()
            .any(|a| a.latest.as_ref().is_some_and(|report| report.hit(limit.percent, now).is_some()))
    }

    pub fn hit(&self, account: &str, limit: &UsageLimit, now: i64) -> Option<Hit> {
        if !limit.enabled {
            return None;
        }
        self.accounts.lock().unwrap().get(account)?.latest.as_ref()?.hit(limit.percent, now)
    }
}

impl PlanSessions {
    /// True the first time; the guard stops a turn once.
    pub fn start_stopping(&self, code_session_id: &str) -> bool {
        self.stopping.lock().unwrap().insert(code_session_id.to_owned())
    }

    pub fn turn_ended(&self, code_session_id: &str) {
        self.stopping.lock().unwrap().remove(code_session_id);
    }

    /// Prompt the session again once `resets_at` has passed and the limit no longer holds.
    pub fn schedule_resume(&self, code_session_id: &str, resets_at: i64) {
        self.resume.lock().unwrap().insert(code_session_id.to_owned(), resets_at);
    }

    /// The user prompted the session themselves, so it needn't be resumed. True if it was waiting.
    pub fn cancel_resume(&self, code_session_id: &str) -> bool {
        self.resume.lock().unwrap().remove(code_session_id).is_some()
    }

    /// Drop every waiting session; true if there were any.
    pub fn clear_resumes(&self) -> bool {
        let mut r = self.resume.lock().unwrap();
        let any = !r.is_empty();
        r.clear();
        any
    }

    pub fn resumes(&self) -> BTreeMap<String, i64> {
        self.resume.lock().unwrap().clone()
    }

    pub fn set_resumes(&self, resumes: BTreeMap<String, i64>) {
        *self.resume.lock().unwrap() = resumes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape Claude Code 2.1 sends, through claude-agent-acp.
    fn update(five: f64, seven: f64, overage: bool) -> Value {
        json!({
            "sessionUpdate": "usage_update", "used": 1000, "size": 200000,
            "_meta": { "_claude/rateLimit": {
                "status": "allowed", "resetsAt": 5000, "rateLimitType": "five_hour",
                "isUsingOverage": overage,
                "unifiedWindows": {
                    "five_hour": { "utilization": five, "resetsAt": 5000 },
                    "seven_day": { "utilization": seven, "resetsAt": 90000 }
                }
            }}
        })
    }

    #[test]
    fn parses_windows_and_ignores_plain_usage() {
        let l = PlanLimits::from_update(&update(0.19, 0.2, false)).unwrap();
        assert_eq!(l.five_hour, Some(Window { utilization: 0.19, resets_at: 5000 }));
        assert_eq!(l.seven_day.map(|w| w.resets_at), Some(90000));
        assert_eq!(l.overage_until, None);
        assert!(PlanLimits::from_update(&json!({ "used": 1, "size": 2 })).is_none());
    }

    /// A recorded update (made-up numbers) through the parser and the guard: the account the gauge, the
    /// stored setting and the mesh get.
    #[test]
    fn a_recorded_update_gives_this_account() {
        let mut l = PlanLimits::from_update(&update(0.19, 0.2, true)).unwrap();
        assert!((now() - l.observed_at).abs() < 60);
        l.observed_at = 1000;
        let g = PlanGuard::default();
        assert!(g.record("org", Some("Team".into()), l));
        let five = json!({"utilization": 0.19, "resetsAt": 5000});
        let seven = json!({"utilization": 0.2, "resetsAt": 90000});
        assert_eq!(serde_json::to_value(g.accounts()).unwrap(), json!({"org": {
            "latest": {"fiveHour": five, "sevenDay": seven, "overageUntil": 5000, "observedAt": 1000},
            "history": [{"at": 1000, "fiveHour": five, "sevenDay": seven}],
            "name": "Team"
        }}));
    }

    #[test]
    fn history_skips_repeats_and_old_samples() {
        let at = |t: i64, five: f64| PlanLimits {
            five_hour: Some(Window { utilization: five, resets_at: t + 100 }),
            observed_at: t,
            ..Default::default()
        };
        let mut h = Vec::new();
        assert!(push_sample(&mut h, &at(1000, 0.1)));
        // The same windows reported later add nothing, and neither does a report with no windows.
        let repeat = PlanLimits { observed_at: 2000, ..at(1000, 0.1) };
        assert!(!push_sample(&mut h, &repeat));
        assert!(!push_sample(&mut h, &PlanLimits { observed_at: 3000, ..Default::default() }));
        assert!(push_sample(&mut h, &at(1000 + HISTORY_SECS + 5, 0.2)));
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn falls_back_to_the_representative_window() {
        let u = json!({ "_meta": { "_claude/rateLimit": {
            "status": "allowed_warning", "utilization": 0.97, "resetsAt": 9000, "rateLimitType": "seven_day"
        }}});
        let l = PlanLimits::from_update(&u).unwrap();
        assert_eq!(l.five_hour, None);
        assert_eq!(l.seven_day, Some(Window { utilization: 0.97, resets_at: 9000 }));
    }

    #[test]
    fn hits_at_the_threshold_until_the_window_resets() {
        let l = PlanLimits::from_update(&update(0.95, 0.4, false)).unwrap();
        let hit = l.hit(95, 1000).unwrap();
        assert_eq!((hit.what, hit.percent, hit.resets_at), ("5-hour", 95, 5000));
        assert!(l.hit(96, 1000).is_none());
        // Once the 5-hour window has reset, its old numbers no longer count.
        assert!(l.hit(95, 5000).is_none());
    }

    #[test]
    fn reports_the_window_that_resets_last() {
        let l = PlanLimits::from_update(&update(0.99, 0.96, false)).unwrap();
        assert_eq!(l.hit(95, 1000).unwrap().what, "weekly");
    }

    #[test]
    fn extra_usage_always_hits() {
        let l = PlanLimits::from_update(&update(0.5, 0.5, true)).unwrap();
        let hit = l.hit(100, 1000).unwrap();
        assert_eq!((hit.what, hit.resets_at), ("extra usage", 5000));
        assert!(hit.message(100, 1000, "").contains("extra usage"));
        assert!(hit.message(100, 1000, "Claude (Teams)").contains("Your Claude (Teams) plan"));
    }

    #[test]
    fn absorb_keeps_the_newer_report_and_merges_history() {
        let older = PlanLimits {
            five_hour: Some(Window { utilization: 0.5, resets_at: 5000 }),
            observed_at: 1000,
            ..Default::default()
        };
        let newer = PlanLimits {
            five_hour: Some(Window { utilization: 0.9, resets_at: 5000 }),
            observed_at: 2000,
            ..Default::default()
        };
        let mut a = Account { name: None, latest: Some(older.clone()), history: vec![] };
        push_sample(&mut a.history, &older);
        let mut b = Account { name: Some("Vizius".into()), latest: Some(newer.clone()), history: vec![] };
        push_sample(&mut b.history, &newer);
        a.absorb(b);
        assert_eq!(a.name.as_deref(), Some("Vizius"));
        assert_eq!(a.latest.unwrap().five_hour.unwrap().utilization, 0.9);
        assert_eq!(a.history.len(), 2);
    }

    #[test]
    fn guard_respects_the_switch_and_stops_once() {
        let g = PlanGuard::default();
        g.record("/a", None, PlanLimits::from_update(&update(0.97, 0.1, false)).unwrap());
        let on = UsageLimit { enabled: true, percent: 95, auto_resume: false };
        assert!(g.hit("/a", &on, 1000).is_some());
        assert!(g.hit("/b", &on, 1000).is_none(), "another account's usage doesn't count");
        assert!(g.hit("/a", &UsageLimit { enabled: false, ..on }, 1000).is_none());
        assert!(g.sessions.start_stopping("s1"));
        assert!(!g.sessions.start_stopping("s1"));
        g.sessions.turn_ended("s1");
        assert!(g.sessions.start_stopping("s1"));
    }

    #[test]
    fn message_says_when_it_resets() {
        let hit = Hit { what: "5-hour", percent: 96, resets_at: 1000 + 72 * 60 };
        assert_eq!(
            hit.message(95, 1000, ""),
            "You have used 96% of your Claude plan's 5-hour limit, so Patchbay stops its turns at 95%. The limit resets in 1h 12m. Change this under Settings › Coding agents."
        );
        assert_eq!(fmt_wait(3 * 86400 + 7200), "3d 2h");
        assert_eq!(fmt_wait(10), "1m");
    }

    /// The account's name in the message is what tells two Claude logins apart: the stop
    /// must never read as another account's limit.
    #[test]
    fn message_names_the_account_it_belongs_to() {
        let hit = Hit { what: "5-hour", percent: 99, resets_at: 1000 + 3 * 60 };
        assert_eq!(
            hit.message(95, 1000, "Claude (Teams)"),
            "You have used 99% of Claude (Teams)'s 5-hour limit, so Patchbay stops its turns at 95%. The limit resets in 3m. Change this under Settings › Coding agents."
        );
        let over = Hit { what: "extra usage", percent: 100, resets_at: 1000 + 60 };
        assert!(over.message(95, 1000, "Vizius").starts_with("Your Vizius plan is past its limits"));
    }
}
