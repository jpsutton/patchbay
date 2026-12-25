//! Every subscription's usage in one shape, whatever provider it came from (pb-20261224-28).
//!
//! A [`UsageReading`] is made on demand from the reports the plan guards hold (`plan_limits`,
//! `cursor_plan`, `antigravity_plan`), so there is one store and nothing can disagree with the window.
//! [`Reader`] is the one way in: which accounts a provider has, and what is known about one of them.
//! Reading sends nothing; the polling loops in `lib.rs` keep the reports current.
//!
//! The polled providers also share their HTTP rules here ([`poll_client`], [`poll_json`]): no redirects, a
//! timeout, a size limit, the status checked before the body is parsed, and errors that name what went
//! wrong but never show what the server sent.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;

use super::CodeManager;
use super::plan_limits::Window;
use super::{antigravity_plan, cursor_plan, grok_plan};

/// A report older than this is stale: the age at which the polled providers are asked again.
const STALE_SECS: i64 = cursor_plan::FRESH_SECS;
const FIVE_HOURS: i64 = 5 * 3600;
const SEVEN_DAYS: i64 = 7 * 86400;
/// The most of an answer that is read; a usage answer is a few KiB.
const MAX_BODY: usize = 256 * 1024;

/// The most accounts one provider keeps a report for.
const MAX_ACCOUNTS: usize = 32;
/// The largest report taken from a peer, in bytes of JSON; a real one is a few KiB.
const MAX_PEER_REPORT: usize = 64 * 1024;

/// One allowance of an account. What the provider did not say is `None`, never 0.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    /// `five_hour`, `seven_day`, `auto`, `api`, `total`, or an Antigravity bucket id.
    pub kind: String,
    /// Percent used. Can pass 100 where the provider counts on.
    pub percent: Option<f64>,
    /// Unix seconds.
    pub resets_at: Option<i64>,
    /// Seconds.
    pub length: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadingState {
    Ok,
    /// Too old, or one of its windows has reset since.
    Stale,
    /// The last poll failed, after the report (if any) the windows are from.
    Error(ErrorKind),
    /// No report, or a login that has no plan quota.
    Unknown,
}

/// Usage limit resets an account can still use. No reader fills it in yet.
#[allow(dead_code)] // named by the plan; the resets step fills it in
#[derive(Debug, Clone, PartialEq)]
pub struct Resets {
    pub count: u32,
    pub next_expiry: Option<i64>,
}

/// One account's usage.
#[derive(Clone, PartialEq)]
pub struct UsageReading {
    pub account_key: String,
    /// The account's name for people: can be an email.
    pub label: String,
    pub windows: Vec<UsageWindow>,
    pub observed_at: Option<i64>,
    pub state: ReadingState,
    pub resets: Option<Resets>,
}

/// Without the key and the label: both can be an email.
impl fmt::Debug for UsageReading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsageReading")
            .field("windows", &self.windows)
            .field("observed_at", &self.observed_at)
            .field("state", &self.state)
            .field("resets", &self.resets)
            .finish_non_exhaustive()
    }
}

/// The providers whose usage Patchbay reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reader {
    /// Pushed by the agent with its turns, never polled.
    #[allow(dead_code)] // like the impl below
    Claude,
    Grok,
    Cursor,
    Antigravity,
}

#[allow(dead_code)] // the way in for the next step (the agents' usage tool); only tests call it now
impl Reader {
    /// The keys of the accounts something is known about.
    pub fn accounts(self, code: &CodeManager) -> Vec<String> {
        let mut keys: Vec<String> = match self {
            Self::Claude | Self::Grok => {
                code.plan.accounts().into_keys().filter(|k| k.starts_with("grok:") == (self == Self::Grok)).collect()
            }
            Self::Cursor => code.cursor_plan.reports.accounts(),
            Self::Antigravity => code.antigravity_plan.reports.accounts(),
        };
        keys.extend(code.usage_failures.accounts(self));
        keys.sort();
        keys.dedup();
        keys
    }

    /// Where the provider is asked; `None` when it is not asked.
    pub fn default_endpoint(self) -> Option<&'static str> {
        match self {
            Self::Claude => None,
            Self::Grok => Some(grok_plan::BASE_URL),
            Self::Cursor => Some(cursor_plan::DASHBOARD_URL),
            Self::Antigravity => Some(antigravity_plan::QUOTA_URL),
        }
    }

    /// What is known about `account` at `now`.
    pub fn read(self, code: &CodeManager, account: &str, now: i64) -> UsageReading {
        // (label, observed_at, windows); no windows for a login without a quota.
        let report = match self {
            Self::Claude | Self::Grok => {
                let a = code.plan.account(account);
                a.latest.map(|l| {
                    let weekly = window("seven_day", l.seven_day, SEVEN_DAYS);
                    let windows = if self == Self::Grok {
                        // Grok leaves a zero out of its answer, so a stored 0 only ever stands for a missing number.
                        vec![UsageWindow { percent: weekly.percent.filter(|p| *p != 0.0), ..weekly }]
                    } else {
                        vec![window("five_hour", l.five_hour, FIVE_HOURS), weekly]
                    };
                    (a.name, l.observed_at, windows)
                })
            }
            Self::Cursor => code.cursor_plan.reports.get(account).map(|l| {
                let windows = [("auto", l.auto), ("api", l.api), ("total", l.total)]
                    .map(|(kind, percent)| UsageWindow { kind: kind.into(), percent, resets_at: l.resets_at, length: None });
                (l.email, l.observed_at, windows.to_vec())
            }),
            Self::Antigravity => code.antigravity_plan.reports.get(account).map(|l| {
                let windows = l.buckets.iter().map(|b| UsageWindow {
                    kind: b.bucket_id.clone(),
                    percent: Some(b.used_pct()),
                    resets_at: b.resets_at,
                    length: match b.window.as_deref() {
                        Some("5h") => Some(FIVE_HOURS),
                        Some("weekly") => Some(SEVEN_DAYS),
                        _ => None,
                    },
                });
                (l.email, l.observed_at, windows.collect())
            }),
        };
        let (name, observed_at, windows) = match report {
            Some((name, at, windows)) => (name, Some(at), windows),
            None => (None, None, Vec::new()),
        };
        let state = match (code.usage_failures.get(self, account), observed_at) {
            (Some((failed, kind)), at) if at.is_none_or(|at| failed > at) => ReadingState::Error(kind),
            (_, Some(at)) if !windows.is_empty() => {
                let reset = windows.iter().any(|w| w.resets_at.is_some_and(|t| t <= now));
                if reset || now.saturating_sub(at) >= STALE_SECS { ReadingState::Stale } else { ReadingState::Ok }
            }
            _ => ReadingState::Unknown,
        };
        let label = name.unwrap_or_else(|| format!("{self:?} account"));
        UsageReading { account_key: account.to_owned(), label, windows, observed_at, state, resets: None }
    }
}

fn window(kind: &str, w: Option<Window>, length: i64) -> UsageWindow {
    UsageWindow {
        kind: kind.into(),
        percent: w.map(|w| w.utilization * 100.0),
        resets_at: w.map(|w| w.resets_at),
        length: Some(length),
    }
}

/// A provider's report for one account.
pub trait Report: Clone + serde::Serialize {
    fn account_id(&self) -> &str;
    fn observed_at(&self) -> i64;
}

/// The last report of each account of one provider, and which account is the one in use here: the
/// window, the usage limit and the stored setting are about that one.
pub struct Reports<T>(Mutex<Slots<T>>);

struct Slots<T> {
    by_account: BTreeMap<String, T>,
    current: Option<String>,
}

impl<T> Default for Reports<T> {
    fn default() -> Self {
        Self(Mutex::new(Slots { by_account: BTreeMap::new(), current: None }))
    }
}

impl<T: Report> Reports<T> {
    /// A report seen here: its account is the one in use.
    pub fn record(&self, report: T) {
        self.0.lock().unwrap().make_current(report);
    }

    /// The report of the account in use.
    pub fn latest(&self) -> Option<T> {
        let slots = self.0.lock().unwrap();
        slots.by_account.get(slots.current.as_ref()?).cloned()
    }

    /// Keep a peer's report if it is newer than the one held. True when it is now the one in use:
    /// with `local` known, a report for another account is only kept under its own key. `local` is the
    /// account the caller saw in use; if that has changed since, the report is dropped.
    pub fn adopt_mesh(&self, report: T, local: Option<&str>) -> bool {
        // The peer chose every text in it.
        if serde_json::to_vec(&report).map_or(true, |json| json.len() > MAX_PEER_REPORT) {
            return false;
        }
        let mut slots = self.0.lock().unwrap();
        if slots.current.is_some() && slots.current.as_deref() != local {
            return false;
        }
        let other = local.is_some_and(|a| a != report.account_id());
        let held = slots.by_account.get(report.account_id());
        if held.is_some_and(|old| old.observed_at() >= report.observed_at()) {
            return false;
        }
        if other {
            slots.insert(report);
        } else {
            slots.make_current(report);
        }
        !other
    }

    pub(super) fn get(&self, account: &str) -> Option<T> {
        self.0.lock().unwrap().by_account.get(account).cloned()
    }

    fn accounts(&self) -> Vec<String> {
        self.0.lock().unwrap().by_account.keys().cloned().collect()
    }
}

impl<T: Report> Slots<T> {
    fn make_current(&mut self, report: T) {
        self.current = Some(report.account_id().to_owned());
        self.insert(report);
    }

    /// Over `MAX_ACCOUNTS`, the oldest report that is not the one in use goes.
    fn insert(&mut self, report: T) {
        self.by_account.insert(report.account_id().to_owned(), report);
        if self.by_account.len() > MAX_ACCOUNTS {
            let others = self.by_account.iter().filter(|(k, _)| Some(*k) != self.current.as_ref());
            let oldest = others.min_by_key(|(_, r)| r.observed_at()).map(|(k, _)| k.clone());
            oldest.and_then(|k| self.by_account.remove(&k));
        }
    }
}

/// The last failed poll of each account, in memory. A newer report outdates it.
#[derive(Default)]
pub struct Failures(Mutex<BTreeMap<(Reader, String), (i64, ErrorKind)>>);

impl Failures {
    /// Note a failed poll. An error that is not about an account's request (no login, no quota in the
    /// answer) leaves the reading as it is.
    pub fn note(&self, reader: Reader, error: &anyhow::Error, at: i64) {
        if let Some(PollError { account: Some(account), kind, .. }) = error.downcast_ref() {
            self.0.lock().unwrap().insert((reader, account.clone()), (at, *kind));
        }
    }

    fn get(&self, reader: Reader, account: &str) -> Option<(i64, ErrorKind)> {
        self.0.lock().unwrap().get(&(reader, account.to_owned())).copied()
    }

    fn accounts(&self, reader: Reader) -> Vec<String> {
        self.0.lock().unwrap().keys().filter(|(r, _)| *r == reader).map(|(_, a)| a.clone()).collect()
    }
}

/// Why a poll failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Redirect,
    Timeout,
    TooLarge,
    Http(u16),
    Network,
    /// Not JSON.
    BadAnswer,
}

/// A failed poll. Its text names the call, the kind and at most a documented error code. It holds nothing
/// else of the answer, with `PATCHBAY_DEBUG_ERROR_BODIES=1` too.
pub struct PollError {
    what: String,
    pub kind: ErrorKind,
    /// ` (code invalid_token)`, or empty.
    code: String,
    account: Option<String>,
}

impl PollError {
    /// The account the failed poll was for ([`Failures::note`]); not in the error's text.
    pub fn of(self, account: &str) -> Self {
        Self { account: Some(account.to_owned()), ..self }
    }
}

impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = &self.what;
        match self.kind {
            ErrorKind::Redirect => write!(f, "{what} answered a redirect; Patchbay does not follow redirects with a login token"),
            ErrorKind::Timeout => write!(f, "{what} timed out"),
            ErrorKind::TooLarge => write!(f, "{what} answered with more than {} KiB", MAX_BODY / 1024),
            ErrorKind::Http(status) => write!(f, "{what} returned HTTP {status}{}", self.code),
            ErrorKind::Network => write!(f, "{what} failed: no connection, or it broke off"),
            ErrorKind::BadAnswer => write!(f, "{what} did not answer with JSON"),
        }
    }
}

impl fmt::Debug for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for PollError {}

/// The client for a poll that carries a login token. No redirects: the token would follow a 3xx.
pub fn poll_client(timeout: Duration) -> Result<reqwest::Client, PollError> {
    let client = reqwest::Client::builder().timeout(timeout).redirect(reqwest::redirect::Policy::none()).build();
    client.map_err(|_| PollError { what: "HTTP client setup".into(), kind: ErrorKind::Network, code: String::new(), account: None })
}

/// Send `request` (made with a [`poll_client`]) and parse the JSON answer. `what` names the call in errors.
pub async fn poll_json(what: &str, request: reqwest::RequestBuilder) -> Result<Value, PollError> {
    let fail = |kind| PollError { what: what.to_owned(), kind, code: String::new(), account: None };
    let sent = |e: reqwest::Error| fail(if e.is_timeout() { ErrorKind::Timeout } else { ErrorKind::Network });
    let resp = request.send().await.map_err(sent)?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(fail(ErrorKind::Redirect));
    }
    let mut body = Vec::new();
    let mut read = Ok(());
    let mut chunks = resp.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(c) if body.len() + c.len() <= MAX_BODY => body.extend_from_slice(&c),
            Ok(_) => read = Err(fail(ErrorKind::TooLarge)),
            Err(e) => read = Err(sent(e)),
        }
        if read.is_err() {
            break;
        }
    }
    if !status.is_success() {
        // `false`: the debug flag does not put a usage answer into an error.
        let detail = patchbay_llm::errbody::detail_with(&String::from_utf8_lossy(&body), false);
        let code = if detail.starts_with(" (code ") || detail.starts_with(" (type ") { detail } else { String::new() };
        return Err(PollError { code, ..fail(ErrorKind::Http(status.as_u16())) });
    }
    read?;
    serde_json::from_slice(&body).map_err(|_| fail(ErrorKind::BadAnswer))
}

#[cfg(test)]
mod tests {
    use super::super::antigravity_plan::AntigravityPlanLimits;
    use super::super::cursor_plan::CursorPlanLimits;
    use super::super::plan_limits::PlanLimits;
    use super::*;
    use serde_json::json;

    async fn poll(base: &str, timeout: Duration) -> Result<Value, PollError> {
        poll_json("Test usage", poll_client(timeout).unwrap().get(base).bearer_auth("TSECRET")).await
    }

    const LONG: Duration = Duration::from_secs(20);

    /// A 3xx is an error of its own, and the address it names is never asked: the token stays.
    #[tokio::test]
    async fn a_poll_does_not_follow_a_redirect() {
        use std::sync::atomic::Ordering;
        for status in [301u16, 302, 303, 307, 308] {
            let (base, first, second) = crate::test_support::redirect_trap(status).await;
            assert_eq!(poll(&base, LONG).await.unwrap_err().kind, ErrorKind::Redirect, "{status}");
            assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{status}: followed");
        }
    }

    /// The limit is on what is read: exactly 256 KiB passes, one byte more does not.
    #[tokio::test]
    async fn an_answer_over_the_limit_is_refused() {
        let of_size = |n: usize| -> &'static str { Box::leak(format!("\"{}\"", "x".repeat(n - 2)).into_boxed_str()) };
        let base = crate::test_support::error_server(200, of_size(MAX_BODY)).await;
        assert!(poll(&base, LONG).await.is_ok());
        let base = crate::test_support::error_server(200, of_size(MAX_BODY + 1)).await;
        assert_eq!(poll(&base, LONG).await.unwrap_err().kind, ErrorKind::TooLarge);
    }

    /// The timeout holds before the answer starts and in the middle of a body.
    #[tokio::test]
    async fn a_poll_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for start in ["", "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.read(&mut [0u8; 4096]).await;
                let _ = sock.write_all(start.as_bytes()).await;
                std::future::pending::<()>().await;
            });
            assert_eq!(poll(&base, Duration::from_millis(300)).await.unwrap_err().kind, ErrorKind::Timeout, "{start:?}");
            server.abort();
        }
    }

    /// The status decides before the body is looked at; a body that is not JSON is its own kind, and so is
    /// a server that is not there.
    #[tokio::test]
    async fn each_failure_has_its_kind() {
        for (status, body, kind) in [
            (401, r#"{"error":{"code":"invalid_token"}}"#, ErrorKind::Http(401)),
            (429, "slow down", ErrorKind::Http(429)),
            (503, "", ErrorKind::Http(503)),
            (200, "<html>", ErrorKind::BadAnswer),
        ] {
            let base = crate::test_support::error_server(status, body).await;
            assert_eq!(poll(&base, LONG).await.unwrap_err().kind, kind, "{status} {body}");
        }
        let gone = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        assert_eq!(poll(&gone, LONG).await.unwrap_err().kind, ErrorKind::Network);
    }

    fn cursor(account: &str, auto: f64, at: i64) -> CursorPlanLimits {
        let body = json!({"planUsage": {"autoPercentUsed": auto}, "billingCycleEnd": "9000"});
        CursorPlanLimits::from_response(account.into(), Some(format!("{account}@example.test")), &body, at).unwrap()
    }

    fn antigravity(account: &str, left: f64, at: i64) -> AntigravityPlanLimits {
        let body = json!({"groups": [{"buckets": [{"bucketId": "gemini-5h", "remainingFraction": left, "window": "5h"}]}]});
        AntigravityPlanLimits::from_response(account.into(), None, &body, at).unwrap()
    }

    fn percent(r: &UsageReading, kind: &str) -> Option<f64> {
        r.windows.iter().find(|w| w.kind == kind).unwrap_or_else(|| panic!("no {kind}: {r:?}")).percent
    }

    /// Two accounts of one provider keep their own readings: switching the login does not lose the first,
    /// and a peer's report for another account is kept without becoming the one shown here.
    #[test]
    fn two_accounts_keep_separate_readings() {
        let code = CodeManager::default();
        code.cursor_plan.record(cursor("one", 10.0, 1000));
        code.cursor_plan.record(cursor("two", 20.0, 1010));
        code.antigravity_plan.record(antigravity("one", 0.75, 1000));
        code.antigravity_plan.record(antigravity("two", 0.5, 1010));
        for (reader, kind, one, two) in [(Reader::Cursor, "auto", 10.0, 20.0), (Reader::Antigravity, "gemini-5h", 25.0, 50.0)] {
            assert_eq!(reader.accounts(&code), ["one", "two"]);
            assert_eq!(percent(&reader.read(&code, "one", 1020), kind), Some(one));
            assert_eq!(percent(&reader.read(&code, "two", 1020), kind), Some(two));
        }
        assert!(!code.cursor_plan.adopt_mesh(cursor("one", 30.0, 1015), Some("two")));
        assert!(!code.cursor_plan.adopt_mesh(cursor("one", 5.0, 900), Some("two")));
        assert!(!code.antigravity_plan.adopt_mesh(antigravity("one", 0.25, 1015), Some("two")));
        assert_eq!(percent(&Reader::Cursor.read(&code, "one", 1020), "auto"), Some(30.0), "the newer one, not the older");
        assert_eq!(percent(&Reader::Antigravity.read(&code, "one", 1020), "gemini-5h"), Some(75.0));
        assert_eq!(code.cursor_plan.latest().unwrap().account_id, "two");
        assert_eq!(code.antigravity_plan.latest().unwrap().account_id, "two");
    }

    /// Peers choose the account ids and the texts of what they send: neither can fill the memory, and what
    /// is known about the account in use stays.
    #[test]
    fn a_peer_cannot_fill_the_store() {
        let store = Reports::default();
        let huge = |account, at| CursorPlanLimits { email: Some("x".repeat(MAX_PEER_REPORT)), ..cursor(account, 1.0, at) };
        assert!(!store.adopt_mesh(huge("mine", 900), None), "too large with nothing held");
        store.record(cursor("mine", 10.0, 1000));
        for i in 0..1000 {
            assert!(!store.adopt_mesh(cursor(&format!("p{i}"), 1.0, 2000 + i), Some("mine")));
        }
        assert_eq!(store.accounts().len(), MAX_ACCOUNTS);
        assert!(store.get("p999").is_some(), "the oldest go, not the newest");
        assert!(!store.adopt_mesh(huge("mine", 9000), Some("mine")), "too large for the account in use");
        assert!(!store.adopt_mesh(huge("p999", 9000), Some("mine")), "too large for another account");
        assert_eq!(store.get("p999").unwrap().observed_at, 2999);
        assert_eq!(store.latest(), Some(cursor("mine", 10.0, 1000)));
    }

    /// The login changed between looking up the account in use and taking a peer's report for the old one.
    #[test]
    fn a_late_peer_report_does_not_bring_back_the_previous_account() {
        let store = Reports::default();
        store.record(cursor("one", 10.0, 1000));
        store.record(cursor("two", 20.0, 1010));
        assert!(!store.adopt_mesh(cursor("one", 99.0, 1020), Some("one")));
        assert_eq!(store.latest().unwrap().account_id, "two");
    }

    /// Each provider's report in the one shape. What a provider did not say is unknown, not 0.
    #[test]
    fn a_reading_says_unknown_for_what_is_missing() {
        let code = CodeManager::default();
        let w = |utilization| Some(Window { utilization, resets_at: 9000 });
        let limits = |five_hour, seven_day| PlanLimits { five_hour, seven_day, overage_until: None, observed_at: 1000 };
        code.plan.record("org", Some("Team".into()), limits(None, w(0.0)));
        code.plan.record("grok:t:u", None, limits(None, w(0.0)));
        code.plan.record("grok:t:v", None, limits(None, w(0.5)));
        code.cursor_plan.record(cursor("42", 0.0, 1000));
        assert_eq!((Reader::Claude.accounts(&code), Reader::Grok.accounts(&code)), (vec!["org".into()], vec!["grok:t:u".to_owned(), "grok:t:v".into()]));

        let claude = Reader::Claude.read(&code, "org", 1001);
        assert_eq!((claude.label.as_str(), claude.state, claude.observed_at), ("Team", ReadingState::Ok, Some(1000)));
        assert_eq!((percent(&claude, "five_hour"), percent(&claude, "seven_day")), (None, Some(0.0)), "Claude does send a zero");
        assert_eq!(claude.windows[1], UsageWindow { kind: "seven_day".into(), percent: Some(0.0), resets_at: Some(9000), length: Some(604_800) });

        let grok = Reader::Grok.read(&code, "grok:t:u", 1001);
        assert_eq!((grok.windows.len(), percent(&grok, "seven_day"), grok.windows[0].resets_at), (1, None, Some(9000)));
        assert_eq!(code.plan.account("grok:t:u").latest.unwrap().seven_day.unwrap().utilization, 0.0, "the gauge still shows 0");
        assert_eq!(percent(&Reader::Grok.read(&code, "grok:t:v", 1001), "seven_day"), Some(50.0));

        let c = Reader::Cursor.read(&code, "42", 1001);
        assert_eq!((percent(&c, "auto"), percent(&c, "api"), percent(&c, "total")), (Some(0.0), None, None));
        assert_eq!((c.label.as_str(), c.windows[0].resets_at, c.windows[0].length), ("42@example.test", Some(9000), None));
    }

    #[test]
    fn the_state_follows_age_resets_and_failures() {
        let code = CodeManager::default();
        let state = |now| Reader::Cursor.read(&code, "42", now).state;
        assert_eq!(state(1000), ReadingState::Unknown, "never heard of");
        let failed = |kind| anyhow::Error::from(PollError { what: "x".into(), kind, code: String::new(), account: None }.of("42"));
        code.usage_failures.note(Reader::Cursor, &failed(ErrorKind::Timeout), 990);
        assert_eq!((state(1000), Reader::Cursor.accounts(&code)), (ReadingState::Error(ErrorKind::Timeout), vec!["42".to_owned()]));
        assert_eq!(Reader::Grok.read(&code, "42", 1000).state, ReadingState::Unknown, "another provider's failure");
        code.cursor_plan.record(cursor("42", 10.0, 1000));
        assert_eq!(state(1000 + STALE_SECS - 1), ReadingState::Ok, "a newer report outdates the failure");
        assert_eq!(state(1000 + STALE_SECS), ReadingState::Stale);
        code.usage_failures.note(Reader::Cursor, &anyhow::anyhow!("no planUsage"), 1100);
        assert_eq!(state(1100), ReadingState::Ok, "not a failed request");
        code.usage_failures.note(Reader::Cursor, &failed(ErrorKind::Http(401)), 1100);
        let r = Reader::Cursor.read(&code, "42", 1100);
        assert_eq!((r.state, percent(&r, "auto")), (ReadingState::Error(ErrorKind::Http(401)), Some(10.0)), "the last numbers stay");
        code.cursor_plan.record(cursor("42", 10.0, 8900));
        assert_eq!((state(8999), state(9000)), (ReadingState::Ok, ReadingState::Stale), "its window reset");

        code.antigravity_plan.record(AntigravityPlanLimits::unavailable("api-key".into(), None, "n/a".into(), 1000));
        assert_eq!(Reader::Antigravity.read(&code, "api-key", 1000).state, ReadingState::Unknown, "a login with no quota");
    }

    #[test]
    fn only_polled_providers_have_an_endpoint() {
        assert_eq!(Reader::Claude.default_endpoint(), None);
        for r in [Reader::Grok, Reader::Cursor, Reader::Antigravity] {
            assert!(r.default_endpoint().unwrap().starts_with("https://"), "{r:?}");
        }
        crate::providers::check_sign_in_host(crate::providers::Auth::GrokLogin, grok_plan::BASE_URL).unwrap();
    }

    #[derive(Clone, Default)]
    struct LogBuf(std::sync::Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for LogBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
        type Writer = LogBuf;
        fn make_writer(&'a self) -> LogBuf {
            self.clone()
        }
    }

    /// A made-up token and email go in with the login and come back in every answer. Neither is in a log
    /// line, an error or a Debug output, with the debug flag on as well (it is read once per process, so
    /// that half runs this test again).
    #[tokio::test]
    async fn no_token_or_email_in_logs_errors_or_debug_output() {
        const TOKEN: &str = "TPLANTED-TOKEN";
        const EMAIL: &str = "planted@example.test";
        let logs = LogBuf::default();
        let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).with_ansi(false).with_max_level(tracing::Level::TRACE).finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let mut seen = Vec::new();

        let cursor_auth = cursor_plan::CursorAuth { access_token: TOKEN.into(), account_id: EMAIL.into(), email: Some(EMAIL.into()) };
        let google = antigravity_plan::AntigravityAuth {
            access_token: TOKEN.into(), refresh_token: Some(TOKEN.into()), access_expires_at: None,
            account_id: EMAIL.into(), email: Some(EMAIL.into()), client_version: "9.8.7".into(),
        };
        let grok = crate::grok_auth::Credentials { token: TOKEN.into(), user_id: EMAIL.into(), team_id: Some(EMAIL.into()) };
        seen.push(format!("{cursor_auth:?} {google:?} {grok:?}"));
        let grok_plan = grok_plan::GrokPlan { account: EMAIL.into(), name: Some(EMAIL.into()), limits: PlanLimits::default() };
        seen.push(format!("{grok_plan:?}"));

        let echo = r#"{"code":"TPLANTED-TOKEN","message":"TPLANTED-TOKEN planted@example.test","error":{"code":"unauthenticated","message":"TPLANTED-TOKEN planted@example.test"}}"#;
        let code = CodeManager::default();
        for (status, body) in [(401, echo), (500, "TPLANTED-TOKEN planted@example.test"), (200, "TPLANTED-TOKEN planted@example.test")] {
            let base = crate::test_support::error_server(status, body).await;
            let errors = [
                (Reader::Cursor, cursor_plan::fetch_from(&base, &cursor_auth).await.unwrap_err()),
                (Reader::Antigravity, antigravity_plan::fetch_from(&base, &google).await.unwrap_err()),
                (Reader::Grok, grok_plan::billing(&base, &grok).await.unwrap_err().of(EMAIL).into()),
            ];
            for (reader, e) in errors {
                // What the polling loops do with it.
                tracing::debug!("{reader:?}: {e:#}");
                code.usage_failures.note(reader, &e, 1000);
                let state = reader.read(&code, EMAIL, 1000).state;
                assert_eq!(state, ReadingState::Error(if status == 200 { ErrorKind::BadAnswer } else { ErrorKind::Http(status) }));
                assert!(status == 200 || e.to_string().contains(&status.to_string()), "{e}");
                seen.push(format!("{e} {e:#} {e:?} {:?}", reader.read(&code, EMAIL, 1000)));
            }
        }

        // Cursor's two extra calls may fail without the report failing: those errors are only logged.
        let base = crate::test_support::error_server(200, r#"{"planUsage":{"autoPercentUsed":1},"displayMessage":"TPLANTED-TOKEN planted@example.test"}"#).await;
        let limits = cursor_plan::fetch_from(&base, &cursor_auth).await.unwrap();
        code.cursor_plan.record(limits.clone());
        let mut quota = antigravity("x", 0.5, 1000);
        (quota.account_id, quota.email) = (EMAIL.into(), Some(EMAIL.into()));
        code.antigravity_plan.record(quota.clone());
        code.plan.record(EMAIL, Some(EMAIL.into()), PlanLimits { observed_at: 1000, ..Default::default() });
        seen.push(format!("{limits:?} {quota:?} {:?}", code.plan.account(EMAIL)));
        for reader in [Reader::Claude, Reader::Cursor, Reader::Antigravity] {
            let r = reader.read(&code, EMAIL, 1000);
            assert_eq!(r.label, EMAIL, "the reading itself has the name");
            seen.push(format!("{r:?}"));
        }

        drop(guard);
        let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("returned HTTP 401"), "the log was captured: {log}");
        seen.push(log);
        for s in &seen {
            assert!(!s.contains("PLANTED") && !s.contains("planted"), "{s}");
        }
        if !crate::test_support::error_bodies_debug_on() {
            crate::test_support::with_error_bodies_debug("code::usage_reading::tests::no_token_or_email_in_logs_errors_or_debug_output");
        }
    }
}
