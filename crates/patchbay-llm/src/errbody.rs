//! What an error message may say about a server's error response (pb-20261202-21).
//!
//! A server that echoes a credential back in its error body would leak it into the user's errors
//! and logs, and scrubbing a body for secrets can be got around. So by default an error shows the
//! HTTP status and the known short error code/type the body names, never the body. Set
//! `PATCHBAY_DEBUG_ERROR_BODIES=1` to put the raw (clipped) body back, for local diagnosis only:
//! it can expose secrets.

use serde_json::Value;

/// The environment variable that restores raw error bodies in errors and logs.
pub const ENV: &str = "PATCHBAY_DEBUG_ERROR_BODIES";

/// How much of a raw body the debug flag keeps.
const DEBUG_CHARS: usize = 400;

/// The longest code or type shown, its most words, and the longest word.
const MAX_CODE: usize = 48;
const MAX_WORDS: usize = 6;
const MAX_WORD: usize = 20;

/// Whether the debug flag is on in this process.
pub fn debug() -> bool {
    debug_on()
}

fn debug_on() -> bool {
    #[cfg(any(test, feature = "test-debug"))]
    if let Some(on) = testing::forced() {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var(ENV).is_ok_and(|v| matches!(v.trim(), "1" | "true"));
        if on {
            tracing::warn!("{ENV} is on: error bodies are shown in errors and logs and can expose secrets");
        }
        on
    })
}

/// Tests of the flag. The real flag is read once per process from the environment, and the Patchbay
/// app exports it to its shells, so a test of the default text must not depend on it: hold
/// [`testing::debug_flag`] for the test's length. The guard serialises the tests that hold it and
/// restores the real flag when dropped, panic included.
#[cfg(any(test, feature = "test-debug"))]
pub mod testing {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());
    /// 0 = follow the environment, 1 = forced off, 2 = forced on.
    static FORCED: AtomicU8 = AtomicU8::new(0);

    pub(super) fn forced() -> Option<bool> {
        match FORCED.load(Ordering::SeqCst) {
            0 => None,
            v => Some(v == 2),
        }
    }

    pub struct DebugFlag(#[allow(dead_code)] MutexGuard<'static, ()>);

    /// Force the debug flag on or off until the guard drops.
    pub fn debug_flag(on: bool) -> DebugFlag {
        let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        FORCED.store(if on { 2 } else { 1 }, Ordering::SeqCst);
        DebugFlag(g)
    }

    impl Drop for DebugFlag {
        fn drop(&mut self) {
            FORCED.store(0, Ordering::SeqCst);
        }
    }
}

/// The error codes, types and statuses the providers and OAuth servers document. Only these show:
/// a value the server picked (a credential it echoed, a message it spelled in code words) is not
/// on the list, so it cannot appear. An unknown code costs the user a detail, never a secret.
/// [`OPENAI_SPENT`], [`ANTHROPIC_TYPES`] and (in a type only) [`OPENCODE_TYPES`] show too.
const KNOWN: &[&str] = &[
    // OpenAI-compatible
    "invalid_api_key", "rate_limit_exceeded", "rate_limit", "model_not_found",
    "context_length_exceeded", "server_error",
    "invalid_organization", "engine_overloaded", "access_terminated", "invalid_authentication", "unsupported_country_region_territory",
    "subscription_sharing_usage_limit_exceeded", "misalignment_policy_violation", "service_unavailable_error", "server_is_overloaded",
    "previous_response_not_found",
    // OpenCode. Seen on several statuses and documented nowhere: it says nothing about the cause.
    "inference_failed",
    // Anthropic, also a type; not in `ANTHROPIC_TYPES`, see there.
    "request_too_large",
    // Google
    "invalid_argument", "failed_precondition", "permission_denied", "not_found", "already_exists", "resource_exhausted", "cancelled",
    "unauthenticated", "unavailable", "deadline_exceeded", "internal", "unknown", "aborted", "out_of_range", "unimplemented", "data_loss",
    // OAuth and HTTP-style
    "invalid_request", "invalid_client", "invalid_grant", "unauthorized_client", "unsupported_grant_type", "invalid_scope", "access_denied",
    "temporarily_unavailable", "invalid_token", "expired_token", "authorization_pending", "slow_down", "unauthorized", "forbidden",
    "bad_request", "conflict", "too_many_requests", "internal_error", "service_unavailable",
];

/// Anthropic's `error.type` values: its errors have no `error.code`, so the type is the code (see
/// [`type_code`]). `request_too_large` is left out: as a code it makes the agent shorten the
/// conversation and ask again, which its HTTP status (413) already decides.
const ANTHROPIC_TYPES: &[&str] = &[
    "invalid_request_error", "authentication_error", "billing_error", "permission_error", "not_found_error", "conflict_error",
    "rate_limit_error", "api_error", "timeout_error", "overloaded_error",
];

/// OpenCode's other `error.type` values, beside [`OPENCODE_SPENT`]. Its names are CamelCase, which
/// [`code`] refuses, so they are matched by exact equality, case included.
const OPENCODE_TYPES: &[&str] = &["MissingSessionID", "CreditsError"];

fn opencode_type(s: &str) -> bool {
    OPENCODE_TYPES.contains(&s) || OPENCODE_SPENT.contains(&s)
}

/// A known error code (case-insensitive: Google writes `RESOURCE_EXHAUSTED`), or a number in the
/// HTTP or JSON-RPC server error ranges. Nothing else, so nothing a server could use to carry a secret.
fn code(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_i64().filter(|n| (100..=599).contains(n) || (-32768..=-32000).contains(n)).map(|n| n.to_string()),
        Value::String(s) => {
            let words: Vec<&str> = s.split('_').collect();
            let letters = || s.chars().filter(|c| *c != '_');
            let one_case = letters().all(|c| c.is_ascii_lowercase()) || letters().all(|c| c.is_ascii_uppercase());
            (s.len() <= MAX_CODE
                && (1..=MAX_WORDS).contains(&words.len())
                && words.iter().all(|w| (1..=MAX_WORD).contains(&w.len()) && w.chars().all(|c| c.is_ascii_alphabetic()))
                && one_case
                && [KNOWN, OPENAI_SPENT, ANTHROPIC_TYPES].iter().any(|list| list.contains(&s.to_ascii_lowercase().as_str())))
                .then(|| s.clone())
        }
        _ => None,
    }
}

/// `s` when it is a documented error code (see [`KNOWN`]), else `None`: the only form a server-chosen
/// code string may take once it is stored on an error.
pub fn known_code(s: &str) -> Option<String> {
    code(&Value::String(s.to_owned()))
}

/// The documented `type` that stands for the code in an error object (or a whole response body) that
/// names no code: Anthropic and OpenCode put it there. A body with a code of its own, known or not,
/// has none.
pub(crate) fn type_code(v: &Value) -> Option<String> {
    let e = v.get("error").filter(|e| e.is_object()).unwrap_or(v);
    if e.get("code").is_some_and(|c| !c.is_null()) {
        return None;
    }
    let t = e.get("type")?.as_str()?;
    (ANTHROPIC_TYPES.contains(&t) || opencode_type(t)).then(|| t.to_owned())
}

/// What a code means, in our words, where its provider's documentation or source says so and the HTTP
/// status alone does not. Only text: it decides neither a retry nor the error's kind.
pub(crate) fn sentence(c: &str) -> Option<&'static str> {
    Some(match c {
        "conflict_error" => "The request conflicts with the current state of a resource.",
        "misalignment_policy_violation" => "The provider's safety monitoring blocked this request.",
        "server_is_overloaded" => "The model is temporarily overloaded. Try again later.",
        "MissingSessionID" => "The provider needs a session id with the request.",
        "CreditsError" => "The provider needs payment or credit.",
        _ => return None,
    })
}

/// The plain message for a known code whose server wording is not shown, such as a ChatGPT plan
/// limit, which otherwise reads as a bare code.
pub fn meaning(c: &str) -> Option<&'static str> {
    is_plan_limit(c)
        .then_some("ChatGPT subscription usage limit reached; try again after it resets")
}

/// Whether `c` is the code of a ChatGPT plan's usage limit, which clears at a set time.
pub(crate) fn is_plan_limit(c: &str) -> bool {
    c == "subscription_sharing_usage_limit_exceeded"
}

/// A limit a 429 names that no retry wait outlasts: a used-up quota, a spend limit, a spent plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpentLimit {
    /// Clears only with payment, credit or a higher limit.
    Billing,
    /// An OpenCode limit: it may reset by itself, and then the response says when.
    OpenCode,
}

/// OpenAI-compatible billing and quota codes.
const OPENAI_SPENT: &[&str] = &[
    "insufficient_quota", "credit_balance_exhausted", "organization_spend_limit_exceeded", "project_spend_limit_exceeded",
    "api_key_spend_limit_exceeded", "organization_usage_limit_exceeded", "billing_not_active", "billing_error",
];
/// OpenCode's `error.type`.
const OPENCODE_SPENT: &[&str] = &["FreeUsageLimitError", "GoUsageLimitError", "BudgetLimitError", "FreeLimitGoActiveError"];
/// Anthropic's `error.details.error_code`; its `error.type` is the ordinary `rate_limit_error`.
const ANTHROPIC_SPENT: &str = "enforced_spend_limit_reached";

/// The spent limit named by a 429. Only whole code or type strings count.
pub(crate) fn spent_limit(body: &str) -> Option<SpentLimit> {
    let v: Value = serde_json::from_str(body).ok()?;
    let entries = v.as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(&v));
    entries.iter().find_map(|entry| {
        let error = entry.get("error");
        let e = error.filter(|e| e.is_object()).unwrap_or(entry);
        let detail_code = entry.pointer("/detail/code").and_then(Value::as_str);
        let mut names = ["code", "type"].into_iter().filter_map(|k| e.get(k)?.as_str()).chain(detail_code);
        let billing = names.clone().chain(error.and_then(Value::as_str))
            .any(|name| OPENAI_SPENT.iter().any(|code| code.eq_ignore_ascii_case(name)));
        if billing || e.get("type").and_then(Value::as_str) == Some("CreditsError")
            || e.pointer("/details/error_code").and_then(Value::as_str) == Some(ANTHROPIC_SPENT)
        {
            Some(SpentLimit::Billing)
        } else {
            names.any(|name| OPENCODE_SPENT.contains(&name)).then_some(SpentLimit::OpenCode)
        }
    })
}

/// The code, type and status an error object (or a whole response body) names.
fn known(v: &Value) -> Vec<String> {
    let e = v.get("error").filter(|e| e.is_object()).unwrap_or(v);
    let mut out = Vec::new();
    for (label, keys) in [("code", ["code", "error"]), ("type", ["type", "status"])] {
        let found = keys.iter().find_map(|k| {
            let x = e.get(k).or_else(|| v.get(k))?;
            code(x).or_else(|| x.as_str().filter(|s| *k == "type" && opencode_type(s)).map(str::to_owned))
        });
        if let Some(c) = found {
            out.push(format!("{label} {c}"));
        }
    }
    out
}

/// The text to put after an HTTP status (or a JSON-RPC failure) for the response body `body`:
/// empty or ` (code invalid_api_key, type invalid_request_error)` by default, or the raw clipped
/// body when the debug flag is on.
pub fn detail(body: &str) -> String {
    detail_with(body, debug_on())
}

/// [`detail`] with the debug flag given (the flag is read once per process, so tests pass it).
pub fn detail_with(body: &str, debug: bool) -> String {
    let body = body.trim();
    if body.is_empty() {
        return String::new();
    }
    if debug {
        return format!(": {}", body.chars().take(DEBUG_CHARS).collect::<String>());
    }
    match serde_json::from_str::<Value>(body).map(|v| known(&v)) {
        Ok(parts) if !parts.is_empty() => format!(" ({})", parts.join(", ")),
        _ => format!(" (error body not shown; {ENV}=1 shows it)"),
    }
}

/// [`detail`] for an error that already arrived as JSON (an MCP server's JSON-RPC `error`).
pub fn detail_value(v: &Value) -> String {
    detail_value_with(v, debug_on())
}

/// [`detail_value`] with the debug flag given.
pub fn detail_value_with(v: &Value, debug: bool) -> String {
    if debug {
        return format!(": {}", v.to_string().chars().take(DEBUG_CHARS).collect::<String>());
    }
    let parts = known(&Value::Object(
        ["code", "type", "status"].iter().filter_map(|k| v.get(k).map(|x| ((*k).to_owned(), x.clone()))).collect(),
    ));
    if parts.is_empty() { format!(" (error body not shown; {ENV}=1 shows it)") } else { format!(" ({})", parts.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_default_only_a_short_code_or_type_shows() {
        let _flag = super::testing::debug_flag(false);
        let echo = r#"{"error":{"message":"bad key sk-ant-ECHOEDSECRET1234567890","code":"invalid_api_key","type":"invalid_request_error"}}"#;
        let d = detail(echo);
        assert_eq!(d, " (code invalid_api_key, type invalid_request_error)");
        assert!(!d.contains("ECHOED"));
        // OAuth style, a number, and Google's status.
        assert_eq!(detail(r#"{"error":"invalid_grant","error_description":"key ECHOEDSECRET"}"#), " (code invalid_grant)");
        assert_eq!(detail(r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"ECHOEDSECRET"}}"#), " (code 429, type RESOURCE_EXHAUSTED)");
        // Anything shaped like a credential is not a code: dashes, digits, mixed case, long words.
        for key in ["violet_river", "VIOLET_RIVER", "hunter_two", "sk-secret_1234567890", "abc123", "Hunter_Two", "9f1c2e7a-3b4d-4e5f-8a6b-7c8d9e0f1a2b", "alllowercasebutwaytoolongforaword", "x".repeat(40).as_str(), "a_b_c_d_e_f_g"] {
            assert!(!detail(&format!(r#"{{"error":{{"code":"{key}"}}}}"#)).contains(key), "{key}");
        }
        assert!(!detail(r#"{"error":{"code":12345}}"#).contains("12345"));
        assert!(!detail("the key ECHOEDSECRET is wrong").contains("ECHOED"));
        assert!(!detail(r#"{"error":{"code":"has spaces ECHOEDSECRET"}}"#).contains("ECHOED"));
        assert_eq!(detail("  "), "");
        assert_eq!(detail_value(&serde_json::json!({"code": -32602, "message": "ECHOEDSECRET"})), " (code -32602)");
        // The debug flag restores the raw, clipped body.
        assert!(detail_with(echo, true).contains("ECHOEDSECRET"));
        assert!(detail_value_with(&serde_json::json!({"message": "ECHOEDSECRET"}), true).contains("ECHOEDSECRET"));
        assert!(detail_with(&"y".repeat(1000), true).len() < 500);
    }

    /// Every documented name shows where its provider puts it.
    #[test]
    fn the_documented_codes_and_types_show() {
        let _flag = super::testing::debug_flag(false);
        for c in [
            "inference_failed", "conflict_error", "credit_balance_exhausted", "organization_spend_limit_exceeded", "project_spend_limit_exceeded",
            "api_key_spend_limit_exceeded", "organization_usage_limit_exceeded", "insufficient_quota", "misalignment_policy_violation",
            "service_unavailable_error", "server_is_overloaded", "previous_response_not_found",
        ] {
            assert_eq!(known_code(c).as_deref(), Some(c));
            assert_eq!(detail(&format!(r#"{{"error":{{"message":"ECHOED","code":"{c}"}}}}"#)), format!(" (code {c})"));
            assert_eq!(detail(&format!(r#"{{"error":{{"message":"ECHOED","type":"{c}"}}}}"#)), format!(" (type {c})"));
        }
        for t in ["FreeUsageLimitError", "GoUsageLimitError", "BudgetLimitError", "FreeLimitGoActiveError", "MissingSessionID", "CreditsError"] {
            let body = format!(r#"{{"type":"error","error":{{"message":"ECHOED","type":"{t}"}}}}"#);
            assert_eq!(detail(&body), format!(" (type {t})"));
            // Only as a type: OpenCode never puts them anywhere else.
            assert_eq!(known_code(t), None);
            for field in ["code", "status", "message", "param"] {
                assert!(!detail(&format!(r#"{{"error":{{"{field}":"{t}"}}}}"#)).contains(t), "{field} {t}");
            }
        }
        assert_eq!(sentence("inference_failed"), None, "nobody documents what it means");
    }

    /// Anything but a listed name stays hidden, in every field either list is read from.
    #[test]
    fn near_misses_and_secrets_around_a_listed_name_stay_hidden() {
        let _flag = super::testing::debug_flag(false);
        let long = format!("CreditsError{}", "x".repeat(500));
        for s in [
            // The snake_case list.
            "inference_failed_KSECRET", "inference_failed_soon", "xinference_failed", "inference_faile", "inference-failed", "inference failed",
            " inference_failed", "inference_failed ", "inference_failed\n", "Inference_Failed", "inferencefailed", "inference_failed:sk-abc123",
            "conflict_errors", "server_is_overloaded_now", "sk_inference_failed", "code: conflict_error",
            // The CamelCase list.
            "CreditsErrorKSECRET", "CreditsErrors", "creditserror", "CREDITSERROR", "creditsError", "Credits_Error", " CreditsError", "CreditsError ",
            "CreditsError\n", "XCreditsError", "MissingSessionId", "missingsessionid", "MissingSessionID=KSECRET", "FreeUsageLimitError,GoUsageLimitError",
            "GoUsageLimitErrors", "gousagelimiterror", "GoUsageLimit", "UnlistedError", long.as_str(),
            // Tokens and keys.
            "sk-ant-KSECRET1234567890", "eyJhbGciOiJIUzI1NiJ9.e30.KSECRET", "AKIAIOSFODNN7EXAMPLE", "VioletRiverKey", "Bearer CreditsError", "",
        ] {
            let hidden = format!(" (error body not shown; {ENV}=1 shows it)");
            for field in ["code", "type", "status"] {
                let e = serde_json::json!({(field): s, "message": s});
                assert_eq!(detail(&serde_json::json!({"error": e}).to_string()), hidden, "{field} {s:?}");
                assert_eq!(detail(&e.to_string()), hidden, "{field} {s:?}");
                assert_eq!(detail_value(&e), hidden, "{field} {s:?}");
                assert_eq!(type_code(&serde_json::json!({"error": e})), None, "{field} {s:?}");
            }
            assert_eq!(known_code(s), None, "{s:?}");
        }
        // Not a string: never read as one.
        for t in [serde_json::json!(["CreditsError"]), serde_json::json!({"CreditsError": 1})] {
            assert_eq!(type_code(&serde_json::json!({"error": {"type": t}})), None);
            assert!(!detail(&serde_json::json!({"error": {"type": t}}).to_string()).contains("CreditsError"));
        }
    }

    #[test]
    fn a_type_is_the_code_only_where_its_provider_names_no_code() {
        let of = |body: &str| type_code(&serde_json::from_str(body).unwrap());
        assert_eq!(of(r#"{"type":"error","error":{"type":"conflict_error","message":"x"}}"#).as_deref(), Some("conflict_error"));
        assert_eq!(of(r#"{"type":"error","error":{"type":"CreditsError","message":"x"}}"#).as_deref(), Some("CreditsError"));
        assert_eq!(of(r#"{"type":"MissingSessionID","message":"x"}"#).as_deref(), Some("MissingSessionID"));
        assert_eq!(of(r#"{"error":{"type":"invalid_request_error","code":null}}"#).as_deref(), Some("invalid_request_error"));
        for body in [
            r#"{"error":{"type":"conflict_error","code":"violet_river"}}"#,
            r#"{"error":{"type":"conflict_error","code":409}}"#,
            // Codes something acts on: read from the code field only, as before.
            r#"{"error":{"type":"request_too_large"}}"#,
            r#"{"error":{"type":"context_length_exceeded"}}"#,
            r#"{"error":{"type":"subscription_sharing_usage_limit_exceeded"}}"#,
            // Shown, but documented nowhere as a type.
            r#"{"error":{"type":"inference_failed"}}"#,
        ] {
            assert_eq!(of(body), None, "{body}");
        }
    }
}
