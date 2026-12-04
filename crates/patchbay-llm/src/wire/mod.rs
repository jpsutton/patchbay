//! One adapter per wire format: build the request body, decode the event stream.

use serde_json::Value;

use crate::client::Config;
use crate::types::*;

pub mod anthropic;
pub mod chat;
pub mod gemini;
pub mod responses;

pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Turns the server's events into [`Event`]s and, at the end, the assembled [`Response`].
pub(crate) trait Parser: Send {
    fn event(&mut self, name: Option<&str>, data: &str, out: &mut Vec<Event>) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<Response>;
}

pub fn url(cfg: &Config) -> String {
    match cfg.format {
        WireFormat::ChatCompletions => format!("{}/chat/completions", cfg.base_url),
        WireFormat::Responses => format!("{}/responses", cfg.base_url),
        WireFormat::Anthropic => format!("{}/messages", cfg.base_url),
        WireFormat::Gemini => gemini::url(cfg),
    }
}

pub fn body(cfg: &Config, req: &Request) -> Value {
    match cfg.format {
        WireFormat::ChatCompletions => chat::body(cfg, req),
        WireFormat::Responses => responses::body(cfg, req),
        WireFormat::Anthropic => anthropic::body(cfg, req),
        WireFormat::Gemini => gemini::body(cfg, req),
    }
}

/// The output cap a request carries, for the formats that always send one. The rest leave it to
/// the server unless the model's settings set it.
pub fn max_output_tokens(cfg: &Config) -> Option<u32> {
    match cfg.format {
        WireFormat::Anthropic => Some(anthropic::max_tokens(cfg)),
        _ => cfg.max_output_tokens,
    }
}

pub(crate) fn parser(cfg: &Config) -> Box<dyn Parser> {
    match cfg.format {
        WireFormat::ChatCompletions => Box::new(chat::ChatParser::default()),
        WireFormat::Responses => Box::new(responses::ResponsesParser::default()),
        WireFormat::Anthropic => Box::new(anthropic::AnthropicParser::default()),
        WireFormat::Gemini => Box::new(gemini::GeminiParser::default()),
    }
}

pub fn default_headers(cfg: &Config) -> Vec<(String, String)> {
    match cfg.format {
        WireFormat::Anthropic => vec![("anthropic-version".into(), ANTHROPIC_VERSION.into())],
        _ => Vec::new(),
    }
}

/// The human-readable part of an error response body, along with any error code. RAW: for reading
/// retry hints only. Never store it, show it or log it; `Error::from_response` is what keeps an error.
pub fn error_details(body: &str) -> (Option<String>, String) {
    let body = body.trim();
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        let e = v.get("error").unwrap_or(&v);
        let code = e.get("code").and_then(Value::as_str).or_else(|| v.get("code").and_then(Value::as_str)).map(ToOwned::to_owned);
        if let Some(m) = e.get("message").and_then(Value::as_str) {
            return (code, m.to_owned());
        }
        if let Some(m) = e.as_str() {
            return (code, m.to_owned());
        }
        if let Some(m) = v.get("message").and_then(Value::as_str) {
            return (code, m.to_owned());
        }
        return (code, body.chars().take(400).collect());
    }
    if body.is_empty() {
        return (None, "empty error response".into());
    }
    (None, body.chars().take(400).collect())
}

/// The message and the documented code of an error object a server sent inside a stream, without the
/// server's own words (see `errbody`).
pub(crate) fn safe_error(what: &str, e: &Value) -> (String, Option<String>) {
    let code = e.get("code").and_then(Value::as_str).and_then(crate::errbody::known_code);
    (format!("{what}{}", crate::errbody::detail_value(e)), code)
}

/// An error carried inside a stream event (`{"error": {...}}`).
pub(crate) fn stream_error(v: &Value) -> Option<Error> {
    let e = v.get("error")?;
    if e.is_null() {
        return None;
    }
    let (message, code) = safe_error("provider error", e);
    let kind = e.get("type").and_then(Value::as_str).unwrap_or("");
    // What the text asks for is read before it is dropped (an adaptive-thinking refusal can arrive as a stream event).
    let raw = e.get("message").and_then(Value::as_str).or_else(|| e.as_str()).unwrap_or("");
    Some(Error {
        message,
        status: None,
        code,
        retryable: matches!(kind, "overloaded_error" | "api_error" | "server_error"),
        cancelled: false,
        retry_after: None, hints: crate::types::hints(None, raw),
    })
}

pub(crate) fn data_uri(mime: &str, b64: &str) -> String {
    format!("data:{mime};base64,{b64}")
}

pub(crate) fn u64_at(v: &Value, path: &[&str]) -> u64 {
    let mut cur = v;
    for k in path {
        match cur.get(*k) {
            Some(n) => cur = n,
            None => return 0,
        }
    }
    cur.as_u64().or_else(|| cur.as_f64().map(|f| f as u64)).unwrap_or(0)
}

/// Joins system blocks the way formats without block lists need them.
pub(crate) fn system_text(req: &Request) -> String {
    req.system
        .iter()
        .map(|b| b.text.as_str())
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Parses tool-call arguments the model streamed as text; broken JSON stays a string so the
/// tool can report the problem.
pub(crate) fn parse_args(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
}

/// Splits a user message into its tool results and everything else; each format places them
/// differently.
pub(crate) fn split_results(parts: &[Part]) -> (Vec<&ToolResult>, Vec<&Part>) {
    let mut results = Vec::new();
    let mut rest = Vec::new();
    for p in parts {
        match p {
            Part::ToolResult(r) => results.push(r),
            other => rest.push(other),
        }
    }
    (results, rest)
}

pub(crate) fn json_parse(data: &str) -> Result<Value> {
    serde_json::from_str(data).map_err(|e| {
        // The event is the server's text, which can echo a credential: only the debug flag quotes it.
        let quoted = if crate::errbody::debug() { format!(": {}", data.chars().take(200).collect::<String>()) } else { String::new() };
        Error::new(format!("bad event from server: {e}{quoted}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Gemini block reason is shown only when Google documents it (pb-20261203-17).
    #[test]
    fn a_gemini_block_reason_shows_only_a_documented_value() {
        use crate::{Config, WireFormat};
        let cfg = Config::new(WireFormat::Gemini, "http://127.0.0.1:1/v1", "m");
        let blocked = |reason: &str| {
            let mut p = parser(&cfg);
            let data = serde_json::json!({"promptFeedback": {"blockReason": reason}}).to_string();
            p.event(None, &data, &mut Vec::new()).unwrap_err().message
        };
        assert_eq!(blocked("PROHIBITED_CONTENT"), "the prompt was blocked: PROHIBITED_CONTENT");
        let hidden = blocked("KSECRET-ECHOED");
        assert!(!hidden.contains("ECHOED") && hidden.contains("reason not shown"), "{hidden}");
    }

    /// A server's error event in a stream keeps no words of its own (pb-20261203-17).
    #[test]
    fn a_stream_error_keeps_only_a_known_code_and_type() {
        let ev = serde_json::json!({"error": {"message": "bad key sk-ant-ECHOED", "type": "overloaded_error", "code": "violet_river"}});
        let e = stream_error(&ev).unwrap();
        assert_eq!(e.message, "provider error (type overloaded_error)");
        assert_eq!(e.code, None);
        assert!(e.retryable, "retryable is still read from the type");
        let known = serde_json::json!({"error": {"message": "ECHOED", "code": "rate_limit_exceeded"}});
        let e = stream_error(&known).unwrap();
        assert_eq!((e.message.as_str(), e.code.as_deref()), ("provider error (code rate_limit_exceeded)", Some("rate_limit_exceeded")));
        let bare = serde_json::json!({"error": "bad key ECHOED"});
        assert!(!stream_error(&bare).unwrap().message.contains("ECHOED"));
        assert!(stream_error(&serde_json::json!({"error": null})).is_none());
    }
}
