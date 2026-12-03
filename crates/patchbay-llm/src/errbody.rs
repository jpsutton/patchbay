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

/// The longest code or type shown, and the longest run of letters and digits in one (a key is
/// long and unbroken; a code such as `insufficient_quota` is words joined by `_`).
const MAX_CODE: usize = 48;
const MAX_RUN: usize = 24;

fn debug_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var(ENV).is_ok_and(|v| matches!(v.trim(), "1" | "true"));
        if on {
            tracing::warn!("{ENV} is on: error bodies are shown in errors and logs and can expose secrets");
        }
        on
    })
}

/// A short token that reads as an error code: nothing a server could use to carry a secret.
fn code(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let runs_ok = s.split(|c: char| !c.is_ascii_alphanumeric()).all(|r| r.len() <= MAX_RUN);
    (!s.is_empty()
        && s.len() <= MAX_CODE
        && runs_ok
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')))
    .then_some(s)
}

/// The code, type and status an error object (or a whole response body) names.
fn known(v: &Value) -> Vec<String> {
    let e = v.get("error").filter(|e| e.is_object()).unwrap_or(v);
    let mut out = Vec::new();
    for (label, keys) in [("code", ["code", "error"]), ("type", ["type", "status"])] {
        let found = keys.iter().find_map(|k| e.get(k).or_else(|| v.get(k)).and_then(code));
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
        let echo = r#"{"error":{"message":"bad key sk-ant-ECHOEDSECRET1234567890","code":"invalid_api_key","type":"invalid_request_error"}}"#;
        let d = detail(echo);
        assert_eq!(d, " (code invalid_api_key, type invalid_request_error)");
        assert!(!d.contains("ECHOED"));
        // OAuth style, a number, and Google's status.
        assert_eq!(detail(r#"{"error":"invalid_grant","error_description":"key ECHOEDSECRET"}"#), " (code invalid_grant)");
        assert_eq!(detail(r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"ECHOEDSECRET"}}"#), " (code 429, type RESOURCE_EXHAUSTED)");
        // A long unbroken token is not a code, and prose and non-JSON never show.
        let key = "x".repeat(40);
        assert!(!detail(&format!(r#"{{"error":{{"code":"{key}"}}}}"#)).contains(&key));
        assert!(!detail("the key ECHOEDSECRET is wrong").contains("ECHOED"));
        assert!(!detail(r#"{"error":{"code":"has spaces ECHOEDSECRET"}}"#).contains("ECHOED"));
        assert_eq!(detail("  "), "");
        assert_eq!(detail_value(&serde_json::json!({"code": -32602, "message": "ECHOEDSECRET"})), " (code -32602)");
        // The debug flag restores the raw, clipped body.
        assert!(detail_with(echo, true).contains("ECHOEDSECRET"));
        assert!(detail_value_with(&serde_json::json!({"message": "ECHOEDSECRET"}), true).contains("ECHOEDSECRET"));
        assert!(detail_with(&"y".repeat(1000), true).len() < 500);
    }
}
