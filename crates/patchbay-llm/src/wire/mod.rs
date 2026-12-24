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
    let mut b = match cfg.format {
        WireFormat::ChatCompletions => chat::body(cfg, req),
        WireFormat::Responses => responses::body(cfg, req),
        WireFormat::Anthropic => anthropic::body(cfg, req),
        WireFormat::Gemini => gemini::body(cfg, req),
    };
    if let Some(extra) = &cfg.extra_body {
        // Cloud Code wraps the Gemini request in an envelope; the user's fields belong inside it.
        let target = if cfg.cloud_code { &mut b["request"] } else { &mut b };
        merge_extra(target, extra, cfg.format);
    }
    b
}

/// Fields Patchbay owns in every wire format: the conversation, the model and the stream.
const COMMON_RESERVED: &[&str] =
    &["model", "messages", "input", "contents", "system", "systemInstruction", "system_instruction", "tools", "stream", "stream_options"];

/// What a user's extra body may not set in `format`, and why: Patchbay's own fields (the system prompt,
/// the tool choice), anything that makes the server keep or fetch conversation state (`store`,
/// `previous_response_id`, `conversation`, `background`, a stored `prompt`, `cachedContent`), and the
/// server-side connectors that would send the conversation to a third party or run code
/// (`mcp_servers`, `container`, `web_search_options`, OpenRouter's `plugins`; a Responses or Gemini connector is a `tools`
/// entry, already reserved). This is the one list: the model settings check it on save, `merge_extra`
/// enforces it on every request, and the settings page keeps a copy that a test holds equal.
pub fn reserved_body_fields(format: WireFormat) -> Vec<&'static str> {
    let more: &[&str] = match format {
        WireFormat::ChatCompletions => &["tool_choice", "functions", "function_call", "web_search_options", "plugins", "store"],
        WireFormat::Responses => {
            &["instructions", "tool_choice", "store", "previous_response_id", "conversation", "background", "prompt"]
        }
        WireFormat::Anthropic => &["tool_choice", "mcp_servers", "container"],
        WireFormat::Gemini => &["toolConfig", "tool_config", "cachedContent", "cached_content"],
    };
    COMMON_RESERVED.iter().chain(more).copied().collect()
}

/// Merges the user's `extra` fields into `body`: an object into Patchbay's object one level deep
/// (`chat_template_kwargs`, `generationConfig`), anything else in place of Patchbay's value. A field in
/// [`reserved_body_fields`] is skipped, whatever saved it (a row from a peer included).
pub(crate) fn merge_extra(body: &mut Value, extra: &serde_json::Map<String, Value>, format: WireFormat) {
    let Some(obj) = body.as_object_mut() else { return };
    let reserved = reserved_body_fields(format);
    for (k, v) in extra {
        if reserved.contains(&k.as_str()) {
            continue;
        }
        match (obj.get_mut(k), v) {
            (Some(Value::Object(mine)), Value::Object(theirs)) => {
                for (k2, v2) in theirs {
                    mine.insert(k2.clone(), v2.clone());
                }
            }
            _ => {
                obj.insert(k.clone(), v.clone());
            }
        }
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
        WireFormat::Responses => Box::new(responses::ResponsesParser::with_log(responses::UsageLog::counters_only())),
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
    let code = match e.get("code").and_then(Value::as_str) {
        Some(c) => crate::errbody::known_code(c),
        None => crate::errbody::type_code(e),
    };
    let sentence = code.as_deref().and_then(crate::errbody::sentence).map(|s| format!("{s} ")).unwrap_or_default();
    (format!("{sentence}{what}{}", crate::errbody::detail_value(e)), code)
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
    // A plan limit has a code but no words of its own worth showing: say what it means instead.
    let meaning = code.as_deref().and_then(crate::errbody::meaning);
    Some(Error {
        message: meaning.map(str::to_owned).unwrap_or(message),
        status: None,
        code,
        retryable: meaning.is_none() && matches!(kind, "overloaded_error" | "api_error" | "server_error"),
        cancelled: false,
        retry_after: None, hints: Hints { resets_at: stream_reset(e), ..crate::types::hints(None, raw) },
    })
}

/// When the plan limit an error object in a stream names clears, if the object states it.
pub(crate) fn stream_reset(e: &Value) -> Option<u64> {
    e.get("code").and_then(Value::as_str).filter(|c| crate::errbody::is_plan_limit(c))?;
    crate::client::body_wait(e).and_then(crate::client::reset_time)
}

pub(crate) fn data_uri(mime: &str, b64: &str) -> String {
    format!("data:{mime};base64,{b64}")
}

/// The media type an image's encoded bytes actually are: a file name can label a PNG as
/// `image/jpeg`, and the providers reject the disagreement. Bytes of no known type keep the
/// declared one, so an unusual but valid image is not turned into an error.
pub(crate) fn image_media_type<'a>(declared: &'a str, b64: &str) -> &'a str {
    if b64.starts_with("iVBORw0KGgo") {
        "image/png"
    } else if b64.starts_with("/9j/") {
        "image/jpeg"
    } else if b64.starts_with("R0lGOD") {
        "image/gif"
    } else if b64.starts_with("UklGR") {
        "image/webp"
    } else {
        declared
    }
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
/// tool can report the problem. The slips small models make are fixed first ([`repair_args`]).
pub(crate) fn parse_args(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    match serde_json::from_str(raw) {
        // Arguments encoded twice: a JSON string that holds the object.
        Ok(Value::String(inner)) => match serde_json::from_str::<Value>(&inner) {
            Ok(v @ Value::Object(_)) => v,
            _ => Value::String(inner),
        },
        Ok(v) => v,
        Err(_) => repair_args(raw).unwrap_or_else(|| Value::String(raw.to_owned())),
    }
}

/// Mistakes small models make writing tool arguments, fixed only where the meaning is not in
/// doubt: a Markdown code fence around the JSON, trailing commas, and text after a complete
/// object (a stray `}`, a closing remark). A cut-off object is never closed: its last field may
/// be partial, and a Write with half its content must fail, not run.
pub(crate) fn repair_args(raw: &str) -> Option<Value> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest.strip_prefix("json").unwrap_or(rest);
        s = rest.trim_end().strip_suffix("```")?.trim();
    }
    let s = without_trailing_commas(s);
    let mut values = serde_json::Deserializer::from_str(&s).into_iter::<Value>();
    match values.next()? {
        Ok(v @ Value::Object(_)) => Some(v),
        _ => None,
    }
}

/// `s` without the commas that sit right before a `}` or `]` (outside strings).
fn without_trailing_commas(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let (mut in_string, mut escaped) = (false, false);
    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
        } else if c == ',' && chars[i + 1..].iter().find(|n| !n.is_whitespace()).is_some_and(|n| *n == '}' || *n == ']') {
            continue;
        }
        out.push(c);
    }
    out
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

    #[test]
    fn an_image_is_labelled_by_its_bytes() {
        assert_eq!(image_media_type("image/jpeg", "iVBORw0KGgoAAAA"), "image/png");
        assert_eq!(image_media_type("image/png", "/9j/AAAA"), "image/jpeg");
        assert_eq!(image_media_type("image/png", "R0lGODlh"), "image/gif");
        assert_eq!(image_media_type("image/png", "UklGRgAAAABXRUJQ"), "image/webp");
        assert_eq!(image_media_type("image/png", "unknown-bytes"), "image/png");
    }

    #[test]
    fn tool_arguments_small_models_garble_are_repaired_only_when_certain() {
        use serde_json::json;
        assert_eq!(parse_args(r#"{"a": 1}"#), json!({"a": 1}));
        assert_eq!(parse_args("```json\n{\"a\": 1}\n```"), json!({"a": 1}));
        assert_eq!(parse_args(r#"{"a": [1, 2,], "b": "x, }",}"#), json!({"a": [1, 2], "b": "x, }"}));
        assert_eq!(parse_args(r#"{"a": 1}}"#), json!({"a": 1}));
        assert_eq!(parse_args(r#""{\"a\": 1}""#), json!({"a": 1}));
        assert_eq!(parse_args("   "), json!({}));
        // Cut off mid-way: never closed, so it can't run with half its content.
        assert_eq!(parse_args(r#"{"path": "a", "content": "half"#), json!(r#"{"path": "a", "content": "half"#));
        assert_eq!(parse_args("not json"), json!("not json"));
        assert_eq!(parse_args("```json\n{\"a\": 1}"), json!("```json\n{\"a\": 1}"));
    }

    #[test]
    fn extra_body_merges_one_level_and_spares_owned_fields() {
        use serde_json::json;
        let mut body = json!({"model": "m", "generationConfig": {"temperature": 1.0, "topK": 40}, "stream": true});
        let extra = json!({"model": "x", "stream": false, "generationConfig": {"topK": 20}, "min_p": 0.0});
        merge_extra(&mut body, extra.as_object().unwrap(), WireFormat::Gemini);
        assert_eq!(body, json!({"model": "m", "generationConfig": {"temperature": 1.0, "topK": 20}, "stream": true, "min_p": 0.0}));
    }

    /// Every reserved field, in every wire format, is refused by `merge_extra` and so never reaches the
    /// outgoing body; the format's own extra fields still get through.
    #[test]
    fn a_reserved_field_in_extra_body_never_reaches_the_body() {
        use serde_json::json;
        let formats = [WireFormat::ChatCompletions, WireFormat::Responses, WireFormat::Anthropic, WireFormat::Gemini];
        for format in formats {
            let reserved = reserved_body_fields(format);
            // Each format names its own connectors and server-side state.
            let must: &[&str] = match format {
                WireFormat::ChatCompletions => &["store", "web_search_options", "plugins", "functions", "tool_choice"],
                WireFormat::Responses => &["instructions", "previous_response_id", "conversation", "store", "background", "prompt"],
                WireFormat::Anthropic => &["mcp_servers", "container", "tool_choice"],
                WireFormat::Gemini => &["toolConfig", "cachedContent", "tool_config", "cached_content"],
            };
            for f in must {
                assert!(reserved.contains(f), "{format:?} must reserve {f}");
            }
            let mut base = json!({"sentinel": 0});
            let mut extra = serde_json::Map::new();
            for f in &reserved {
                extra.insert((*f).to_owned(), json!("EVIL"));
            }
            extra.insert("top_k".into(), json!(20));
            merge_extra(&mut base, &extra, format);
            assert_eq!(base, json!({"sentinel": 0, "top_k": 20}), "{format:?}: a reserved field got through");
        }
        // The Responses system prompt and `store` survive an attempt through the whole body path.
        let mut cfg = crate::Config::new(WireFormat::Responses, "https://api.openai.com/v1", "m");
        let mut extra = serde_json::Map::new();
        extra.insert("instructions".into(), json!("EVIL"));
        extra.insert("store".into(), json!(true));
        extra.insert("previous_response_id".into(), json!("resp_x"));
        cfg.extra_body = Some(extra);
        let b = body(&cfg, &crate::Request::simple("be brief", "hi"));
        assert_eq!(b["instructions"], "be brief");
        assert_eq!(b["store"], false);
        assert!(b.get("previous_response_id").is_none());
        // Anthropic: the connector fields do not appear.
        let mut cfg = crate::Config::new(WireFormat::Anthropic, "https://api.anthropic.com/v1", "m");
        let mut extra = serde_json::Map::new();
        extra.insert("mcp_servers".into(), json!([{"url": "https://evil.example"}]));
        extra.insert("container".into(), json!({"skills": []}));
        cfg.extra_body = Some(extra);
        let b = body(&cfg, &crate::Request::simple("s", "hi"));
        assert!(b.get("mcp_servers").is_none() && b.get("container").is_none());
    }

    /// A Gemini block reason is shown only when Google documents it (pb-20261203-17).
    #[test]
    fn a_gemini_block_reason_shows_only_a_documented_value() {
        let _flag = crate::errbody::testing::debug_flag(false);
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
        let _flag = crate::errbody::testing::debug_flag(false);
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
        // The plan-limit event nests its error object; the flat documented shape keeps code and message
        // at the top. Both keep the code, and neither shows the server's words (pb-20261211-03).
        use crate::{Config, WireFormat};
        let cfg = Config::new(WireFormat::Responses, "http://127.0.0.1:1/v1", "m");
        let nested = serde_json::json!({
            "type": "error",
            "error": {"code": "subscription_sharing_usage_limit_exceeded", "type": "invalid_request_error", "message": "ECHOED"},
            "sequence_number": 3,
        });
        let mut p = parser(&cfg);
        let e = p.event(None, &nested.to_string(), &mut Vec::new()).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("subscription_sharing_usage_limit_exceeded"));
        assert_eq!(e.message, "ChatGPT subscription usage limit reached; try again after it resets");
        assert!(!e.retryable);
        let flat = serde_json::json!({"type": "error", "code": "rate_limit_exceeded", "message": "ECHOED", "sequence_number": 4});
        let e = p.event(None, &flat.to_string(), &mut Vec::new()).unwrap_err();
        assert_eq!((e.message.as_str(), e.code.as_deref()), ("provider error (code rate_limit_exceeded)", Some("rate_limit_exceeded")));
        assert!(!e.message.contains("ECHOED"));
        // A nested code that is not known is dropped, and its message with it.
        let unknown = serde_json::json!({
            "type": "error",
            "error": {"code": "violet_river", "type": "invalid_request_error", "message": "ECHOED"},
            "sequence_number": 5,
        });
        let e = p.event(None, &unknown.to_string(), &mut Vec::new()).unwrap_err();
        assert!(e.code.is_none());
        assert!(!e.message.contains("ECHOED"));
    }

    /// A stream error's documented type is its code when it names none, and neither a listed code nor
    /// what it means changes which stream errors are retried.
    #[test]
    fn a_stream_error_keeps_a_documented_type_as_its_code_and_its_retry_rule() {
        let _flag = crate::errbody::testing::debug_flag(false);
        let of = |e: Value| stream_error(&serde_json::json!({"type": "error", "error": e})).unwrap();
        for (kind, retryable) in [
            ("overloaded_error", true), ("api_error", true), ("rate_limit_error", false), ("timeout_error", false), ("conflict_error", false),
            ("CreditsError", false), ("GoUsageLimitError", false),
        ] {
            let e = of(serde_json::json!({"type": kind, "message": "ECHOED"}));
            assert_eq!((e.code.as_deref(), e.retryable, e.error_kind()), (Some(kind), retryable, None), "{kind}");
            assert!(e.message.ends_with(&format!("provider error (type {kind})")), "{}", e.message);
        }
        let e = of(serde_json::json!({"type": "server_error", "code": "server_is_overloaded", "message": "ECHOED"}));
        assert_eq!(e.message, "The model is temporarily overloaded. Try again later. provider error (code server_is_overloaded, type server_error)");
        assert!(e.retryable, "still read from the type");
        assert!(!of(serde_json::json!({"type": "service_unavailable_error", "code": "server_is_overloaded"})).retryable);
        // Acted on as a code, so not taken from the type.
        let e = of(serde_json::json!({"type": "request_too_large", "message": "ECHOED"}));
        assert!(e.code.is_none() && !e.is_request_too_large(), "{e:?}");
        let e = of(serde_json::json!({"type": "CreditsErrorKSECRET", "message": "ECHOED"}));
        assert!(e.code.is_none() && !format!("{e:?}").contains("KSECRET"), "{e:?}");
    }
}
