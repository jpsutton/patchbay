//! Cursor subscription plan usage, polled from Cursor's dashboard API (not over ACP).
//!
//! `cursor-agent acp` does not emit `usage_update` or plan limits. The interactive TUI and the
//! web dashboard get them from Connect RPCs on `api2.cursor.sh`. Patchbay polls
//! `GetCurrentPeriodUsage` (included plan + "free on us" bonus),
//! `GetUsageLimitStatusAndActiveGrants` (credit grants / slow pool — the IDE's "free credits"),
//! and `GetHardLimit` (whether on-demand spend is allowed). It shows Auto / API percentages plus
//! those free pools, and can stop Cursor ACP turns once included plan, plan bonus, and credit
//! grants are all gone and on-demand is off (`prefs.cursor_usage_limit`, off by default).
//!
//! Reports are tagged with the Cursor account id and fan out over the mesh so peers on the same
//! account can skip re-polling. A peer on a different account ignores the report.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use super::plan_limits::now;
use super::plan_limits::{PlanSessions, fmt_wait};
use super::usage_reading::{PollError, Report, Reports, poll_client, poll_json};
use crate::prefs::UsageLimit;

/// How long a report stays fresh enough that this node (or a peer on the same account) need not poll.
pub const FRESH_SECS: i64 = 270;
/// How often the background loop considers whether to poll.
pub const TICK: Duration = Duration::from_secs(30);

pub(super) const DASHBOARD_URL: &str = "https://api2.cursor.sh/aiserver.v1.DashboardService";

/// One promotional / free-credit grant from `GetUsageLimitStatusAndActiveGrants` (IDE "free credits").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorCreditGrant {
    /// Cents still available on this grant.
    pub remaining_cents: i64,
    /// Original grant size, in cents.
    pub total_cents: i64,
    /// When the grant expires (unix seconds), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/// One Cursor account's plan usage as the dashboard reports it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorPlanLimits {
    /// Stable account key: Cursor `userId` when known, else email, else a token fingerprint.
    pub account_id: String,
    /// Display email when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub observed_at: i64,
    /// End of the billing cycle (unix seconds), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    /// Auto / first-party pool, 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<f64>,
    /// API / named-model pool, 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<f64>,
    /// Combined included usage, 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    /// Included-plan spend so far, in cents (`planUsage.includedSpend`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_spend_cents: Option<i64>,
    /// Included-plan allowance, in cents (`planUsage.limit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_cents: Option<i64>,
    /// "Free usage on us" already consumed, in cents (`planUsage.bonusSpend`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_spend_cents: Option<i64>,
    /// Whether Cursor still has bonus / free-on-us capacity (`planUsage.remainingBonus`).
    /// Absent on older mesh reports; the guard only treats an explicit `true` as still available.
    /// This is not the IDE's separate credit-grant pool — see `grants`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_bonus: Option<bool>,
    /// Cursor's dashboard sentence for the period (`displayMessage`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_message: Option<String>,
    /// Unexpired credit grants (IDE "free credits"), from `GetUsageLimitStatusAndActiveGrants`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<CursorCreditGrant>,
    /// Sum of `grants[].remaining_cents`. `Some(0)` means the grants RPC returned none left;
    /// absent means that RPC was not polled (older mesh reports) or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants_remaining_cents: Option<i64>,
    /// Cursor is serving from the slow pool (`usageLimitPolicyStatus.isInSlowPool`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_pool: Option<bool>,
    /// On-demand / usage-based spend is allowed (`!GetHardLimit.noUsageBasedAllowed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_demand_allowed: Option<bool>,
}

/// Without the account, the email and Cursor's sentence.
impl std::fmt::Debug for CursorPlanLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorPlanLimits")
            .field("observed_at", &self.observed_at)
            .field("resets_at", &self.resets_at)
            .field("auto", &self.auto)
            .field("api", &self.api)
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

impl Report for CursorPlanLimits {
    fn account_id(&self) -> &str {
        &self.account_id
    }
    fn observed_at(&self) -> i64 {
        self.observed_at
    }
}

/// Included plan, free-on-us bonus, and credit grants are all spent (and on-demand is off); turns should stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub resets_at: i64,
}

impl CursorPlanLimits {
    /// Parse a `GetCurrentPeriodUsage` JSON body. `None` when there is no `planUsage` (team seats
    /// often omit it).
    pub fn from_response(account_id: String, email: Option<String>, body: &Value, observed_at: i64) -> Option<Self> {
        let plan = body.get("planUsage")?;
        if !plan.is_object() {
            return None;
        }
        let pct = |k: &str| plan.get(k).and_then(|v| v.as_f64()).filter(|n| n.is_finite());
        let cents = |k: &str| {
            plan.get(k).and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_f64().map(|n| n.round() as i64))
                    .or_else(|| v.as_str()?.parse().ok())
            })
        };
        let auto = pct("autoPercentUsed");
        let api = pct("apiPercentUsed");
        let total = pct("totalPercentUsed");
        let included_spend_cents = cents("includedSpend");
        let limit_cents = cents("limit");
        let bonus_spend_cents = cents("bonusSpend");
        let remaining_bonus = plan.get("remainingBonus").and_then(Value::as_bool);
        if auto.is_none()
            && api.is_none()
            && total.is_none()
            && included_spend_cents.is_none()
            && bonus_spend_cents.is_none()
        {
            return None;
        }
        let resets_at = ms_to_secs(body.get("billingCycleEnd"));
        let display_message = body
            .get("displayMessage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(Self {
            account_id,
            email,
            observed_at,
            resets_at,
            auto,
            api,
            total,
            included_spend_cents,
            limit_cents,
            bonus_spend_cents,
            remaining_bonus,
            display_message,
            grants: Vec::new(),
            grants_remaining_cents: None,
            slow_pool: None,
            on_demand_allowed: None,
        })
    }

    /// Fold in `GetUsageLimitStatusAndActiveGrants`: credit grants and slow-pool flag.
    pub fn apply_grants(&mut self, body: &Value, now: i64) {
        self.slow_pool = body
            .pointer("/usageLimitPolicyStatus/isInSlowPool")
            .and_then(Value::as_bool);
        let mut grants = Vec::new();
        let mut remaining_sum = 0i64;
        if let Some(arr) = body.get("activeGrants").and_then(Value::as_array) {
            for g in arr {
                let remaining = json_cents(g.get("remainingCents")).unwrap_or(0);
                let total = json_cents(g.get("totalCents")).unwrap_or(0);
                let expires_at = ms_to_secs(g.get("expiresAtMs"));
                if expires_at.is_some_and(|t| t <= now) {
                    continue;
                }
                remaining_sum = remaining_sum.saturating_add(remaining.max(0));
                grants.push(CursorCreditGrant {
                    remaining_cents: remaining.max(0),
                    total_cents: total.max(0),
                    expires_at,
                });
            }
        }
        self.grants = grants;
        self.grants_remaining_cents = Some(remaining_sum);
    }

    /// Fold in `GetHardLimit`: whether on-demand spend is allowed.
    pub fn apply_hard_limit(&mut self, body: &Value) {
        if let Some(blocked) = body.get("noUsageBasedAllowed").and_then(Value::as_bool) {
            self.on_demand_allowed = Some(!blocked);
        }
    }

    /// True when this report is new enough that another poll would be wasteful.
    pub fn is_fresh(&self, now: i64) -> bool {
        now.saturating_sub(self.observed_at) < FRESH_SECS
    }

    /// Included plan allowance is used up (`includedSpend >= limit`).
    pub fn plan_exhausted(&self) -> bool {
        match (self.included_spend_cents, self.limit_cents) {
            (Some(used), Some(limit)) if limit > 0 => used >= limit,
            // No dollar fields: treat a pool at 100% as the included plan being done.
            _ => [self.auto, self.api, self.total]
                .into_iter()
                .flatten()
                .any(|p| p >= 100.0 - 1e-9),
        }
    }

    /// Cursor still has "free usage on us" capacity. Only an explicit `true` counts; absent means unknown.
    pub fn bonus_available(&self) -> bool {
        self.remaining_bonus == Some(true)
    }

    /// IDE credit grants still have balance. Unknown (`None`) does not count as available.
    pub fn grant_available(&self) -> bool {
        self.grants_remaining_cents.is_some_and(|n| n > 0)
    }

    /// Stop once included plan, free-on-us bonus, and credit grants are all gone, and on-demand is
    /// not allowed. While any of those still covers requests, Cursor keeps serving — so we must
    /// not stop on `remainingBonus: false` alone. If grants were never polled (`None`), refuse to
    /// stop: an incomplete reading used to false-stop accounts that still had free credits.
    /// After `resets_at`, nothing hits. No percent threshold — Cursor's pools are not request caps.
    pub fn hit(&self, now: i64) -> Option<Hit> {
        if self.resets_at.is_some_and(|t| t <= now) {
            return None;
        }
        if self.bonus_available() || !self.plan_exhausted() || self.grant_available() {
            return None;
        }
        // Only when Cursor said it is off: a failed call or a missing field is not a "no".
        if self.on_demand_allowed != Some(false) {
            return None;
        }
        if self.grants_remaining_cents.is_none() {
            return None;
        }
        Some(Hit { resets_at: self.resets_at.unwrap_or(now + 7 * 86400) })
    }
}

impl Hit {
    pub fn message(&self, now: i64) -> String {
        format!(
            "Your Cursor plan's included usage, free-on-us bonus, and free credits are used up, so Patchbay stops its Cursor turns. The cycle resets in {}. Change this under Settings › Coding agents › Cursor CLI.",
            fmt_wait(self.resets_at - now)
        )
    }

    /// What the agent and the senders of its messages are told the stop was for (pb-20261121-01).
    pub fn reason(&self, now: i64) -> String {
        format!("the Cursor plan's usage is used up; it resets in {}", fmt_wait(self.resets_at - now))
    }

    /// The refusal an agent's message gets when the RECIPIENT's Cursor plan is used up.
    pub fn recipient_message(&self, now: i64, target: &str) -> String {
        format!(
            "{target}'s Cursor plan (included usage, free-on-us bonus and free credits) is used up, so Patchbay stops its Cursor turns and won't start one for your message. This is the recipient's plan, not yours. The cycle resets in {}.",
            fmt_wait(self.resets_at - now)
        )
    }
}

fn ms_to_secs(v: Option<&Value>) -> Option<i64> {
    let n = match v? {
        Value::String(s) => s.parse::<i64>().ok()?,
        Value::Number(n) => n.as_i64()?,
        _ => return None,
    };
    Some(if n > 10_000_000_000 { n / 1000 } else { n })
}

fn json_cents(v: Option<&Value>) -> Option<i64> {
    v.and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|n| n.round() as i64))
            .or_else(|| v.as_str()?.parse().ok())
    })
}

/// Cursor plan reports on this node, plus who is watching the blade and which sessions are stopping.
#[derive(Default)]
pub struct CursorPlanGuard {
    pub(super) reports: Reports<CursorPlanLimits>,
    pub sessions: PlanSessions,
    /// The Cursor plan blade is open in some window on this node.
    blade_open: AtomicBool,
}

impl CursorPlanGuard {
    pub fn record(&self, limits: CursorPlanLimits) {
        self.reports.record(limits);
    }

    pub fn latest(&self) -> Option<CursorPlanLimits> {
        self.reports.latest()
    }

    pub fn set_blade_open(&self, open: bool) {
        self.blade_open.store(open, Ordering::Relaxed);
    }

    pub fn blade_open(&self) -> bool {
        self.blade_open.load(Ordering::Relaxed)
    }

    pub fn hit(&self, limit: &UsageLimit, now: i64) -> Option<Hit> {
        if !limit.enabled {
            return None;
        }
        self.latest()?.hit(now)
    }

    /// Adopt a peer's report when it is for the same account and newer than ours. One for another
    /// account is only kept (`Reports::adopt_mesh`).
    pub fn adopt_mesh(&self, limits: CursorPlanLimits, local_account: Option<&str>) -> bool {
        self.reports.adopt_mesh(limits, local_account)
    }
}

/// Local Cursor login: access token plus account identity for tagging reports.
#[derive(Clone)]
pub struct CursorAuth {
    pub access_token: String,
    pub account_id: String,
    pub email: Option<String>,
}

impl std::fmt::Debug for CursorAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorAuth").finish_non_exhaustive()
    }
}

/// Read the Cursor CLI / IDE login from disk and, when needed, `cursor-agent status`.
pub fn load_auth(cursor_agent: Option<&Path>) -> Option<CursorAuth> {
    let (token, email_hint) = read_access_token()?;
    let (account_id, email) = identity(cursor_agent, &token, email_hint);
    Some(CursorAuth { access_token: token, account_id, email })
}

fn read_access_token() -> Option<(String, Option<String>)> {
    for path in auth_json_paths() {
        if let Some(v) = read_json(&path) {
            let token = v.get("accessToken").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            let email = v.get("email").and_then(Value::as_str).map(str::to_owned);
            return Some((token.to_owned(), email));
        }
    }
    read_vscdb_token()
}

/// `$XDG_CONFIG_HOME` / `$HOME` for the places Cursor keeps its login. Tests read neither the
/// shell's variables nor the developer's real files: no XDG, and the pinned (else scratch) home.
fn env_xdg_config_home() -> Option<std::ffi::OsString> {
    #[cfg(test)]
    if !crate::test_support::real_home_requested() {
        return None;
    }
    std::env::var_os("XDG_CONFIG_HOME")
}

fn env_home() -> Option<std::ffi::OsString> {
    #[cfg(test)]
    if !crate::test_support::real_home_requested() {
        return crate::claude_auth::home().ok().map(Into::into);
    }
    std::env::var_os("HOME")
}

fn auth_json_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg) = env_xdg_config_home() {
        out.push(PathBuf::from(xdg).join("cursor/auth.json"));
    }
    if let Some(home) = env_home() {
        let home = PathBuf::from(home);
        out.push(home.join(".config/cursor/auth.json"));
        out.push(home.join(".cursor/auth.json"));
    }
    out
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_vscdb_token() -> Option<(String, Option<String>)> {
    for path in vscdb_paths() {
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        let token: String = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = 'cursorAuth/accessToken'",
                [],
                |r| r.get(0),
            )
            .ok()?;
        if token.is_empty() {
            continue;
        }
        let email: Option<String> = conn
            .query_row(
                "SELECT value FROM ItemTable WHERE key = 'cursorAuth/cachedEmail'",
                [],
                |r| r.get(0),
            )
            .ok();
        return Some((token, email));
    }
    None
}

fn vscdb_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push = |base: PathBuf, out: &mut Vec<PathBuf>| {
        out.push(base.join("Cursor/User/globalStorage/state.vscdb"));
        out.push(base.join("cursor/User/globalStorage/state.vscdb"));
    };
    if let Some(xdg) = env_xdg_config_home() {
        push(PathBuf::from(xdg), &mut out);
    }
    if let Some(home) = env_home() {
        let home = PathBuf::from(home);
        push(home.join(".config"), &mut out);
        #[cfg(target_os = "macos")]
        push(home.join("Library/Application Support"), &mut out);
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        out.push(PathBuf::from(appdata).join("Cursor/User/globalStorage/state.vscdb"));
    }
    out
}

fn identity(cursor_agent: Option<&Path>, token: &str, email_hint: Option<String>) -> (String, Option<String>) {
    if let Some(status) = agent_status(cursor_agent) {
        let user = &status["userInfo"];
        let email = user.get("email").and_then(Value::as_str).map(str::to_owned).or(email_hint.clone());
        if let Some(id) = user
            .get("userId")
            .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .filter(|s| !s.is_empty())
        {
            return (id, email);
        }
        if let Some(email) = email.clone() {
            return (email.clone(), Some(email));
        }
    }
    if let Some(claims) = jwt_claims(token) {
        let email = claims
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(email_hint.clone());
        if let Some(sub) = claims.get("sub").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return (sub.to_owned(), email);
        }
        if let Some(email) = email.clone() {
            return (email.clone(), Some(email));
        }
    }
    if let Some(email) = email_hint {
        return (email.clone(), Some(email));
    }
    // Last resort: a hash of the token, so mesh peers with the same login still match and no token text is shared.
    (crate::antigravity_auth::token_id(token), None)
}

fn agent_status(cursor_agent: Option<&Path>) -> Option<Value> {
    let program = cursor_agent
        .map(|p| p.to_path_buf())
        .or_else(|| crate::code::agents::which("cursor-agent"))?;
    use patchbay_agent::proc::NoWindow;
    let mut cmd = Command::new(program);
    cmd.args(["status", "--format", "json"]).no_window();
    #[cfg(test)]
    {
        let shown: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        crate::test_support::gate_probe(cmd.get_program().as_ref(), &shown).ok()?;
        crate::test_support::isolate_std(&mut cmd);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let padded = match payload.len() % 4 {
        0 => payload.to_owned(),
        2 => format!("{payload}=="),
        3 => format!("{payload}="),
        _ => return None,
    };
    let bytes = base64_url_decode(&padded)?;
    serde_json::from_slice(&bytes).ok()
}

fn base64_url_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s))
        .or_else(|_| {
            let std = s.replace('-', "+").replace('_', "/");
            base64::engine::general_purpose::STANDARD.decode(std)
        })
        .ok()
}

fn dashboard_client() -> Result<reqwest::Client> {
    Ok(poll_client(Duration::from_secs(20))?)
}

async fn dashboard_post(client: &reqwest::Client, auth: &CursorAuth, url: &str) -> Result<Value, PollError> {
    let request = client
        .post(url)
        .header("Authorization", format!("Bearer {}", auth.access_token))
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .body("{}");
    poll_json(&format!("Cursor dashboard ({})", crate::providers::url_for_errors(url)), request).await
}

/// Fetch period usage, credit grants, and on-demand allowance for the local Cursor login.
pub async fn fetch(auth: &CursorAuth) -> Result<CursorPlanLimits> {
    fetch_from(DASHBOARD_URL, auth).await
}

/// `fetch` against `base` (a test points it at a loopback server).
pub(super) async fn fetch_from(base: &str, auth: &CursorAuth) -> Result<CursorPlanLimits> {
    let client = dashboard_client()?;
    let (usage_url, grants_url, hard_limit_url) = (
        format!("{base}/GetCurrentPeriodUsage"),
        format!("{base}/GetUsageLimitStatusAndActiveGrants"),
        format!("{base}/GetHardLimit"),
    );
    let (usage, grants, hard) = tokio::join!(
        dashboard_post(&client, auth, &usage_url),
        dashboard_post(&client, auth, &grants_url),
        dashboard_post(&client, auth, &hard_limit_url),
    );
    let observed = now();
    let mut limits = CursorPlanLimits::from_response(
        auth.account_id.clone(),
        auth.email.clone(),
        &usage.map_err(|e| e.of(&auth.account_id))?,
        observed,
    )
    .ok_or_else(|| anyhow!("Cursor usage response has no planUsage (team seats often omit it)"))?;
    match grants {
        Ok(body) => limits.apply_grants(&body, observed),
        Err(e) => tracing::debug!("cursor plan grants: {e:#}"),
    }
    match hard {
        Ok(body) => limits.apply_hard_limit(&body),
        Err(e) => tracing::debug!("cursor plan hard limit: {e:#}"),
    }
    Ok(limits)
}

/// Resolve the `cursor-agent` binary from prefs overrides, else PATH.
pub fn cursor_agent_bin(overrides: &crate::code::agents::AgentPaths) -> Option<PathBuf> {
    crate::code::agents::resolve(crate::code::agents::AgentKind::Cursor, overrides)
        .ok()
        .map(|r| r.program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The dashboard calls do not follow a 3xx: the login token would go with it. One hit on the
    /// endpoint, none on the target, and an error.
    #[tokio::test]
    async fn the_dashboard_does_not_follow_a_redirect() {
        use std::sync::atomic::Ordering;
        let auth = CursorAuth { access_token: "TSECRET".into(), account_id: "a".into(), email: None };
        for status in [301u16, 302, 303, 307, 308] {
            let (base, first, second) = crate::test_support::redirect_trap(status).await;
            assert!(dashboard_post(&dashboard_client().unwrap(), &auth, &format!("{base}/usage")).await.is_err(), "{status}");
            assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{status}: followed");
        }
    }

    /// The dashboard error names the status and the short code, not the body (pb-20261202-21), and
    /// not the raw URL either; the same with the debug flag on, which has no effect on a usage read.
    #[tokio::test]
    async fn the_dashboard_error_hides_the_body_with_and_without_the_debug_flag() {
        let auth = CursorAuth { access_token: "TSECRET".into(), account_id: "a".into(), email: None };
        let base = crate::test_support::error_server(401, r#"{"code":"unauthenticated","message":"token TSECRET-ECHOED"}"#).await;
        let e = format!("{:#}", dashboard_post(&dashboard_client().unwrap(), &auth, &format!("{base}/usage")).await.unwrap_err());
        if crate::test_support::error_bodies_debug_on() {
            assert!(e.contains("401") && e.contains("code unauthenticated") && !e.contains("ECHOED"), "flag on: {e}");
        } else {
            assert!(e.contains("401") && e.contains("code unauthenticated") && !e.contains("ECHOED"), "{e}");
            crate::test_support::with_error_bodies_debug("code::cursor_plan::tests::the_dashboard_error_hides_the_body_with_and_without_the_debug_flag");
        }
    }

    /// Every account-id form `identity` can produce without running `cursor-agent` passes the sender gate
    /// (the `userId` form comes from `cursor-agent status` and is covered by the id table in the mesh
    /// tests): JWT `sub`, JWT email, the email hint, and the last-resort token fingerprint.
    #[test]
    fn every_identity_form_passes_the_sender_gate() {
        use base64::Engine as _;
        let gone = Path::new("/nonexistent/cursor-agent");
        // `cursor-agent status` is a launch the test gate refuses (it is no fixture): the identity falls back as intended.
        crate::test_support::expect_refusal("/nonexistent/cursor-agent");
        let jwt = |claims: &str| format!("h.{}.s", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims));
        let forms = [
            identity(Some(gone), &jwt(r#"{"sub":"user_01HXYZ","email":"a@b.c"}"#), None).0,
            identity(Some(gone), &jwt(r#"{"email":"me@example.com"}"#), None).0,
            identity(Some(gone), "opaque", Some("hint@example.com".into())).0,
            identity(Some(gone), "crsr_0123456789abcdefghij", None).0,
        ];
        assert_eq!(forms[0], "user_01HXYZ");
        assert_eq!(forms[3], crate::antigravity_auth::token_id("crsr_0123456789abcdefghij"));
        for id in forms {
            assert!(crate::is_portable_provider_account_id(&id), "{id:?} must pass the gate");
        }
    }

    /// The last-resort account id is a hash: no part of the token is in it, and one token always gives one id.
    #[test]
    fn the_last_resort_account_id_holds_no_token_text() {
        let gone = Path::new("/nonexistent/cursor-agent");
        crate::test_support::expect_refusal("/nonexistent/cursor-agent");
        let id = |token: &str| identity(Some(gone), token, None).0;
        let token = "crsr_é_0123456789-TSECRET";
        let got = id(token);
        let hash = got.strip_prefix("token:").expect("the token: form");
        assert!(hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "{got}");
        assert!(!got.contains("crsr") && !got.contains("0123") && !got.contains("TSECRET"), "{got}");
        assert_eq!(got, id(token), "stable per token");
        assert_ne!(got, id("crsr_é_0123456789-OTHER"), "the whole token counts, not its start");
    }

    /// Run by `test_support::tests::an_exported_xdg_config_home_is_ignored` with a decoy exported.
    #[test]
    fn login_paths_ignore_the_exported_xdg_config_home() {
        if crate::test_support::real_home_requested() {
            return;
        }
        let _env = crate::claude_auth::ENV_LOCK.blocking_lock();
        assert!(env_xdg_config_home().is_none());
        if let Some(decoy) = std::env::var_os("XDG_CONFIG_HOME") {
            let decoy = PathBuf::from(decoy);
            assert!(auth_json_paths().iter().chain(vscdb_paths().iter()).all(|p| !p.starts_with(&decoy)));
        }
    }

    /// Run by `test_support::tests::the_real_home_hatch_lets_children_inherit_home` with
    /// PB_TEST_REAL_HOME=1 and a decoy HOME: the child must then see that HOME. (Without the hatch it
    /// does nothing, so the plain suite passes it trivially.)
    #[test]
    fn agent_status_inherits_home_under_the_hatch() {
        if !crate::test_support::real_home_requested() {
            return;
        }
        let dir = crate::test_support::TestDir::new("pb", "cursor-hatch");
        std::fs::create_dir_all(&dir).unwrap();
        // A stand-in `cursor-agent` that records the HOME it was given: a shell script, or on
        // Windows a batch file (`set /p` writes the value without a line ending).
        #[cfg(unix)]
        let script = {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.join("cursor-agent");
            std::fs::write(&script, "#!/bin/sh\nprintf '%s' \"$HOME\" > \"$(dirname \"$0\")/home.txt\"\necho '{}'\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            script
        };
        #[cfg(windows)]
        let script = {
            let script = dir.join("cursor-agent.cmd");
            std::fs::write(&script, "@echo off\r\n<nul set /p=\"%HOME%\" > \"%~dp0home.txt\"\r\necho {}\r\n").unwrap();
            script
        };
        assert!(agent_status(Some(&script)).is_some());
        let seen = std::fs::read_to_string(dir.join("home.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(seen, std::env::var("HOME").unwrap());
    }

    /// `cursor-agent status` runs with the scratch home, not the developer's.
    #[cfg(unix)]
    #[test]
    fn agent_status_runs_with_the_scratch_home() {
        use std::os::unix::fs::PermissionsExt;
        if crate::test_support::real_home_requested() {
            return;
        }
        let dir = crate::test_support::TestDir::new("pb", "cursor-status");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("cursor-agent");
        std::fs::write(&script, "#!/bin/sh\nprintf '%s' \"$HOME\" > \"$(dirname \"$0\")/home.txt\"\necho '{}'\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(agent_status(Some(&script)).is_some());
        let seen = std::fs::read_to_string(dir.join("home.txt")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(seen, crate::test_support::sandbox_home().to_string_lossy());
    }

    fn sample(auto: f64, api: f64, total: f64, resets: i64) -> CursorPlanLimits {
        CursorPlanLimits {
            account_id: "42".into(),
            email: Some("a@b.c".into()),
            observed_at: 1000,
            resets_at: Some(resets),
            auto: Some(auto),
            api: Some(api),
            total: Some(total),
            // Exhausted included plan, no bonus, no grants, on-demand off: the guard may stop.
            included_spend_cents: Some(40000),
            limit_cents: Some(40000),
            bonus_spend_cents: Some(1200),
            remaining_bonus: Some(false),
            display_message: Some("You've hit your usage limit".into()),
            grants: Vec::new(),
            grants_remaining_cents: Some(0),
            slow_pool: Some(false),
            on_demand_allowed: Some(false),
        }
    }

    #[test]
    fn parses_dashboard_body() {
        let body = json!({
            "billingCycleEnd": "1795191155000",
            "displayMessage": "You've hit your usage limit",
            "planUsage": {
                "autoPercentUsed": 0.91,
                "apiPercentUsed": 100,
                "totalPercentUsed": 16.7,
                "includedSpend": 40000,
                "limit": 40000,
                "bonusSpend": 24201,
                "remainingBonus": false
            }
        });
        let l = CursorPlanLimits::from_response("42".into(), Some("a@b.c".into()), &body, 50).unwrap();
        assert_eq!(l.auto, Some(0.91));
        assert_eq!(l.api, Some(100.0));
        assert_eq!(l.resets_at, Some(1795191155));
        assert_eq!(l.bonus_spend_cents, Some(24201));
        assert_eq!(l.remaining_bonus, Some(false));
        assert_eq!(l.display_message.as_deref(), Some("You've hit your usage limit"));
        assert!(l.plan_exhausted());
        assert!(!l.bonus_available());
        assert!(CursorPlanLimits::from_response("42".into(), None, &json!({}), 1).is_none());
    }

    /// A recorded answer (made-up numbers) through the whole fetch: the report the window, the stored
    /// setting and the mesh get. The loopback server gives all three calls the same document.
    #[tokio::test]
    async fn a_recorded_answer_gives_this_report() {
        let base = crate::test_support::error_server(200, r#"{
            "billingCycleEnd": "4102444800000", "displayMessage": " Some usage left ",
            "planUsage": {"autoPercentUsed": 12.5, "totalPercentUsed": 40, "includedSpend": "1500", "limit": 2000, "bonusSpend": 3.6, "remainingBonus": true},
            "usageLimitPolicyStatus": {"isInSlowPool": false},
            "activeGrants": [{"remainingCents": "700", "totalCents": 1000, "expiresAtMs": "4102444800000"}, {"remainingCents": 5, "expiresAtMs": "1000"}],
            "noUsageBasedAllowed": true, "somethingNew": {"a": 1}
        }"#).await;
        let auth = CursorAuth { access_token: "TSECRET".into(), account_id: "42".into(), email: Some("a@b.c".into()) };
        let mut got = fetch_from(&base, &auth).await.unwrap();
        assert!((now() - got.observed_at).abs() < 60);
        got.observed_at = 1000;
        assert_eq!(serde_json::to_value(&got).unwrap(), json!({
            "accountId": "42", "email": "a@b.c", "observedAt": 1000, "resetsAt": 4102444800i64,
            "auto": 12.5, "total": 40.0, "includedSpendCents": 1500, "limitCents": 2000, "bonusSpendCents": 4,
            "remainingBonus": true, "displayMessage": "Some usage left",
            "grants": [{"remainingCents": 700, "totalCents": 1000, "expiresAt": 4102444800i64}],
            "grantsRemainingCents": 700, "slowPool": false, "onDemandAllowed": false
        }));
    }

    #[test]
    fn applies_grants_and_hard_limit() {
        let mut l = sample(12.0, 96.0, 40.0, 9000);
        l.apply_grants(
            &json!({
                "usageLimitPolicyStatus": { "isInSlowPool": true },
                "activeGrants": [{
                    "remainingCents": "18903",
                    "totalCents": "30000",
                    "expiresAtMs": "1795191155000"
                }]
            }),
            1000,
        );
        assert_eq!(l.slow_pool, Some(true));
        assert_eq!(l.grants_remaining_cents, Some(18903));
        assert_eq!(l.grants.len(), 1);
        assert!(l.grant_available());
        assert!(l.hit(1000).is_none(), "grant still covers requests");

        l.apply_hard_limit(&json!({ "noUsageBasedAllowed": true }));
        assert_eq!(l.on_demand_allowed, Some(false));
        l.grants.clear();
        l.grants_remaining_cents = Some(0);
        assert!(l.hit(1000).is_some());

        l.apply_hard_limit(&json!({ "noUsageBasedAllowed": false }));
        assert_eq!(l.on_demand_allowed, Some(true));
        assert!(l.hit(1000).is_none(), "on-demand still allowed");
    }

    #[test]
    fn hits_only_when_plan_bonus_and_grants_are_gone() {
        let l = sample(12.0, 96.0, 40.0, 5000);
        assert!(l.hit(1000).is_some());
        assert!(l.hit(5000).is_none(), "past reset");
        let mut early = l.clone();
        early.included_spend_cents = Some(20000);
        assert!(early.hit(1000).is_none(), "included plan still has room");
        let mut unknown_grants = l.clone();
        unknown_grants.grants_remaining_cents = None;
        assert!(unknown_grants.hit(1000).is_none(), "incomplete grants reading must not stop");
    }

    /// Cursor may leave `noUsageBasedAllowed` out, and that call can fail on its own.
    #[test]
    fn an_unknown_on_demand_setting_does_not_stop_turns() {
        let mut l = sample(12.0, 96.0, 40.0, 5000);
        l.on_demand_allowed = None;
        l.apply_hard_limit(&json!({}));
        assert_eq!(l.on_demand_allowed, None);
        assert!(l.hit(1000).is_none());
        l.apply_hard_limit(&json!({ "noUsageBasedAllowed": true }));
        assert!(l.hit(1000).is_some());
    }

    #[test]
    fn session_limit_cursor_uses_only_the_real_reset() {
        use crate::code::session_limit::{SessionLimit, cursor_limit};
        let mut plan = sample(12.0, 96.0, 40.0, 5000);
        assert_eq!(cursor_limit(&plan, 1000), Some(SessionLimit { until: Some(5000), reason: crate::mesh::remote::LimitReason::Cursor }));
        assert_eq!(cursor_limit(&plan, 5000), None);
        plan.resets_at = None;
        assert_eq!(cursor_limit(&plan, 1000), Some(SessionLimit { until: None, reason: crate::mesh::remote::LimitReason::Cursor }));
    }

    #[test]
    fn guard_waits_while_bonus_remains() {
        let mut l = sample(12.0, 99.0, 50.0, 9000);
        l.remaining_bonus = Some(true);
        assert!(l.hit(1000).is_none(), "bonus still available");
        l.remaining_bonus = Some(false);
        assert!(l.hit(1000).is_some());
    }

    #[test]
    fn without_dollars_falls_back_to_full_pools() {
        let mut l = sample(12.0, 100.0, 40.0, 9000);
        l.included_spend_cents = None;
        l.limit_cents = None;
        assert!(l.hit(1000).is_some());
        l.api = Some(50.0);
        l.auto = Some(12.0);
        l.total = Some(20.0);
        assert!(l.hit(1000).is_none(), "no pool at 100%");
    }

    #[test]
    fn fresh_within_window() {
        let l = sample(1.0, 1.0, 1.0, 9000);
        assert!(l.is_fresh(1000 + FRESH_SECS - 1));
        assert!(!l.is_fresh(1000 + FRESH_SECS));
    }

    #[test]
    fn mesh_adopt_same_account_only() {
        let g = CursorPlanGuard::default();
        let newer = CursorPlanLimits { observed_at: 2000, auto: Some(50.0), ..sample(1.0, 1.0, 1.0, 9000) };
        assert!(g.adopt_mesh(newer.clone(), Some("42")));
        assert!(!g.adopt_mesh(sample(99.0, 99.0, 99.0, 9000), Some("42")), "older ignored");
        assert!(!g.adopt_mesh(CursorPlanLimits { account_id: "other".into(), ..newer }, Some("42")));
        assert_eq!(g.latest().unwrap().auto, Some(50.0));
    }

    #[test]
    fn guard_switch_and_stop_once() {
        let g = CursorPlanGuard::default();
        g.record(sample(10.0, 97.0, 20.0, 9000));
        let on = UsageLimit { enabled: true, percent: 95, auto_resume: false };
        assert!(g.hit(&on, 1000).is_some());
        assert!(g.hit(&UsageLimit { enabled: false, ..on }, 1000).is_none());
        assert!(g.sessions.start_stopping("s1"));
        assert!(!g.sessions.start_stopping("s1"));
        g.sessions.turn_ended("s1");
        assert!(g.sessions.start_stopping("s1"));
    }

    #[test]
    fn message_says_when_it_resets() {
        let hit = Hit { resets_at: 1000 + 3600 };
        assert!(hit.message(1000).contains("1h"));
        assert!(hit.message(1000).contains("free credits"));
    }
}
