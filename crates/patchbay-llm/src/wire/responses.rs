//! OpenAI Responses (`/responses`).

use serde_json::{Value, json};

use super::*;

pub fn body(cfg: &Config, req: &Request) -> Value {
    let mut input = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::User => user_items(m, &mut input),
            Role::Assistant => assistant_items(m, &mut input),
        }
    }
    let mut b = json!({
        "model": cfg.model,
        "input": input,
        "stream": true,
        // Stateless: every turn resends the history, reasoning included (encrypted).
        "store": false,
        "include": ["reasoning.encrypted_content"],
    });
    let sys = system_text(req);
    if !sys.is_empty() {
        b["instructions"] = json!(sys);
    }
    if let Some(n) = cfg.max_output_tokens {
        b["max_output_tokens"] = json!(n);
    }
    if let Some(t) = cfg.temperature {
        b["temperature"] = json!(t);
    }
    if let Some(p) = cfg.top_p {
        b["top_p"] = json!(p);
    }
    let mut reasoning = serde_json::Map::new();
    if let Some(e) = cfg.effort {
        reasoning.insert("effort".into(), json!(e.as_str()));
    }
    if let Some(s) = cfg.summary.filter(|s| *s != Summary::None) {
        reasoning.insert("summary".into(), json!(s.as_str()));
    }
    if !reasoning.is_empty() {
        b["reasoning"] = Value::Object(reasoning);
    }
    // OpenAI has no thinking budget and rejects the field; Gufo and llama.cpp read it.
    if let Some(n) = cfg.reasoning_budget.filter(|_| !cfg.base_url.contains("api.openai.com")) {
        b["reasoning_budget_tokens"] = json!(n);
    }
    if let Some(k) = req.cache_key.as_ref().filter(|_| cfg.send_cache_key) {
        b["prompt_cache_key"] = json!(k);
    }
    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters}))
        .collect();
    if req.web_search {
        tools.push(json!({"type": "web_search"}));
    }
    if !tools.is_empty() {
        b["tools"] = json!(tools);
    }
    if !req.tools.is_empty() {
        b["tool_choice"] = match &req.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::Required => json!("required"),
            ToolChoice::None => json!("none"),
            ToolChoice::Tool(n) => json!({"type": "function", "name": n}),
        };
    }
    b
}

fn input_part(p: &Part) -> Option<Value> {
    match p {
        Part::Text(t) if !t.is_empty() => Some(json!({"type": "input_text", "text": t})),
        Part::Image { mime, data } => Some(json!({"type": "input_image", "image_url": data_uri(image_media_type(mime, data), data)})),
        Part::Document { mime, name, data } => {
            Some(json!({"type": "input_file", "filename": name, "file_data": data_uri(mime, data)}))
        }
        _ => None,
    }
}

fn user_items(m: &Message, out: &mut Vec<Value>) {
    let (results, rest) = split_results(&m.parts);
    let mut result_images = Vec::new();
    for r in results {
        let mut text = r.joined_text();
        if r.is_error && !text.starts_with("Error") {
            text = format!("Error: {text}");
        }
        let images: Vec<&Part> = r.content.iter().filter(|p| matches!(p, Part::Image { .. })).collect();
        if !images.is_empty() {
            text.push_str(&format!("\n[{} image(s) attached below]", images.len()));
            result_images.extend(images.into_iter().filter_map(input_part));
        }
        out.push(json!({"type": "function_call_output", "call_id": r.call_id, "output": text}));
    }
    if !result_images.is_empty() {
        result_images.insert(0, json!({"type": "input_text", "text": "Images returned by the tools above:"}));
        out.push(json!({"role": "user", "content": result_images}));
    }
    let parts: Vec<Value> = rest.into_iter().filter_map(input_part).collect();
    if !parts.is_empty() {
        out.push(json!({"role": "user", "content": parts}));
    }
}

fn assistant_items(m: &Message, out: &mut Vec<Value>) {
    for p in &m.parts {
        match p {
            // Only a Responses reasoning item: an Anthropic block (redacted thinking, a search and
            // its result) from before a model switch would be refused here.
            Part::Reasoning { opaque: Some(item), .. } if item["type"] == "reasoning" => out.push(item.clone()),
            Part::Text(t) if !t.is_empty() => {
                out.push(json!({"role": "assistant", "content": [{"type": "output_text", "text": t}]}))
            }
            Part::ToolCall(c) => out.push(json!({
                "type": "function_call",
                "call_id": c.id,
                "name": c.name,
                "arguments": match &c.arguments {
                    Value::String(s) => s.clone(),
                    v => v.to_string(),
                },
            })),
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct ResponsesParser {
    parts: Vec<Part>,
    streamed_text: bool,
    usage: Option<Usage>,
    status: Option<String>,
    incomplete: Option<String>,
    model: Option<String>,
    got_any: bool,
    log: UsageLog,
}

impl ResponsesParser {
    pub(crate) fn with_log(log: UsageLog) -> Self {
        Self { log, ..Self::default() }
    }
}

impl Parser for ResponsesParser {
    fn event(&mut self, name: Option<&str>, data: &str, out: &mut Vec<Event>) -> Result<()> {
        let v = json_parse(data)?;
        let kind = v.get("type").and_then(Value::as_str).or(name).unwrap_or("");
        let delta = || v.get("delta").and_then(Value::as_str).filter(|d| !d.is_empty());
        match kind {
            "response.output_text.delta" => {
                if let Some(d) = delta() {
                    self.streamed_text = true;
                    out.push(Event::Text(d.to_owned()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = delta() {
                    out.push(Event::Reasoning(d.to_owned()));
                }
            }
            "response.reasoning_summary_part.added" => {
                // Keep summary paragraphs apart in the UI.
                if self.got_any {
                    out.push(Event::Reasoning("\n\n".into()));
                }
                self.got_any = true;
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    self.item_done(item, out);
                }
            }
            "response.completed" | "response.incomplete" => {
                let r = v.get("response").unwrap_or(&v);
                self.status = r.get("status").and_then(Value::as_str).map(str::to_owned);
                self.incomplete = r
                    .get("incomplete_details")
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.model = r.get("model").and_then(Value::as_str).map(str::to_owned);
                if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
                    if let Some(line) = usage_log_line(u, &self.log) {
                        eprintln!("{line}");
                    }
                    self.usage = Some(Usage {
                        input: u64_at(u, &["input_tokens"]),
                        cached_read: u64_at(u, &["input_tokens_details", "cached_tokens"]),
                        cache_write: u64_at(u, &["input_tokens_details", "cache_write_tokens"]),
                        output: u64_at(u, &["output_tokens"]),
                        reasoning: u64_at(u, &["output_tokens_details", "reasoning_tokens"]),
                        // xAI reports the price of the call in ten-billionths of a dollar.
                        cost_usd: u
                            .get("cost_in_usd_ticks")
                            .and_then(Value::as_i64)
                            .filter(|t| *t > 0)
                            .map(|t| t as f64 / 1e10),
                    });
                }
            }
            "response.failed" => {
                let error = v.pointer("/response/error");
                let resets_at = error.and_then(super::stream_reset);
                let (message, code) = match error {
                    Some(e) => super::safe_error("the response failed", e),
                    None => ("the response failed".to_owned(), None),
                };
                return Err(Error { message, status: None, code, retryable: false, cancelled: false, retry_after: None, hints: Hints { resets_at, ..Hints::default() } });
            }
            "error" => {
                // ChatGPT nests the error object inside the event; the flat documented shape has it at the top.
                let e = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
                return Err(stream_error(&json!({"error": e}))
                    .unwrap_or_else(|| Error::new("provider error")));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<Response> {
        if self.status.is_none() && self.parts.is_empty() {
            return Err(Error {
                message: "the stream ended without a reply".into(),
                status: None,
                code: None,
                retryable: true,
                cancelled: false,
                retry_after: None, hints: Hints::default(),
            });
        }
        let has_calls = self.parts.iter().any(|p| matches!(p, Part::ToolCall(_)));
        let stop = if has_calls {
            StopReason::ToolUse
        } else {
            match self.incomplete.as_deref() {
                Some("max_output_tokens") => StopReason::MaxTokens,
                Some("content_filter") => StopReason::Refusal,
                Some(o) => StopReason::Other(o.to_owned()),
                None => StopReason::EndTurn,
            }
        };
        let stop_details = (stop == StopReason::Refusal).then(|| StopDetails { category: Some("content_filter".into()), ..Default::default() });
        Ok(Response {
            message: Message { role: Role::Assistant, parts: self.parts },
            usage: self.usage,
            stop,
            stop_details,
            model: self.model,
            fallback: None,
            plan: None,
        })
    }
}

impl ResponsesParser {
    fn item_done(&mut self, item: &Value, out: &mut Vec<Event>) {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let text = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|s| s.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n\n"))
                    .unwrap_or_default();
                self.parts.push(Part::Reasoning { text, signature: None, opaque: Some(item.clone()) });
            }
            Some("message") => {
                let text: String = item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|c| c.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect())
                    .unwrap_or_default();
                if !text.is_empty() {
                    if !self.streamed_text {
                        out.push(Event::Text(text.clone()));
                    }
                    self.parts.push(Part::Text(text));
                }
                self.streamed_text = false;
            }
            Some("web_search_call") => {
                if let Some(q) = item.pointer("/action/query").and_then(Value::as_str).filter(|q| !q.is_empty()) {
                    out.push(Event::Search(q.to_owned()));
                }
            }
            Some("function_call") => {
                let args = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                self.parts.push(Part::ToolCall(ToolCall {
                    id: item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    name: item.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    arguments: parse_args(args),
                    signature: None,
                }));
            }
            _ => {}
        }
    }
}

/// The switch that prints raw usage counters and cache hashes (`PATCHBAY_DEBUG_USAGE=1`) for a live
/// cache diagnosis.
fn debug_usage() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PATCHBAY_DEBUG_USAGE").is_ok_and(|v| matches!(v.trim(), "1" | "true")))
}

/// What the usage log line may say about the request that produced it: hashes only, never the raw
/// prompt cache key. `enabled` is false unless `PATCHBAY_DEBUG_USAGE` is on, so the off path hashes
/// nothing.
#[derive(Default)]
pub(crate) struct UsageLog {
    enabled: bool,
    key: Option<String>,
    head: Option<String>,
    prefix: Option<String>,
    full: Option<String>,
    items: Option<usize>,
    item_hashes: Option<String>,
}

impl UsageLog {
    /// Counters only, for a parser with no request body at hand.
    pub(crate) fn counters_only() -> Self {
        Self { enabled: debug_usage(), ..Default::default() }
    }

    /// Hashes of the cache key and of the reusable prefix, or nothing when the switch is off.
    pub(crate) fn from_body(body: &Value) -> Self {
        if !debug_usage() {
            return Self::default();
        }
        Self::hashed(body)
    }

    fn hashed(body: &Value) -> Self {
        let input = body.get("input").and_then(Value::as_array);
        Self {
            enabled: true,
            key: body.get("prompt_cache_key").and_then(Value::as_str).map(hash12),
            head: Some(hash12(&material(body, 0))),
            prefix: Some(hash12(&prefix_material(body))),
            full: Some(hash12(&full_material(body))),
            items: input.map(Vec::len),
            item_hashes: input.map(|items| item_hashes(items)),
        }
    }
}

/// Most input items whose hash one line carries; the rest is elided.
const ITEM_HASH_CAP: usize = 64;

/// One 12-hex hash per input item, in order, capped so a huge conversation cannot bloat the line.
fn item_hashes(items: &[Value]) -> String {
    let mut out: Vec<String> = items.iter().take(ITEM_HASH_CAP).map(|i| hash12(&i.to_string())).collect();
    if items.len() > ITEM_HASH_CAP {
        out.push("...".to_owned());
    }
    out.join(",")
}

/// 12 hex characters of a stable 64-bit hash. The input is a session id, never a credential, and the
/// raw value never reaches the log.
fn hash12(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())[..12].to_owned()
}

/// What the server can reuse across calls: model, instructions, tools and the input items before the
/// newest user message. Growing after that message (tool results) does not change it.
fn prefix_material(body: &Value) -> String {
    let cut = body
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().rposition(|i| i.get("role").and_then(Value::as_str) == Some("user")))
        .unwrap_or(usize::MAX);
    material(body, cut)
}

/// The whole request prefix: the same material with every input item, newest user message included.
fn full_material(body: &Value) -> String {
    material(body, usize::MAX)
}

fn material(body: &Value, cut: usize) -> String {
    let mut s = String::new();
    for k in ["model", "instructions"] {
        if let Some(v) = body.get(k) {
            s.push_str(&format!("{k}={v}\n"));
        }
    }
    if let Some(t) = body.get("tools") {
        s.push_str(&format!("tools={t}\n"));
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for i in items.iter().take(cut) {
            s.push_str(&i.to_string());
            s.push('\n');
        }
    }
    s
}

/// A request sequence number for this process, so a live log can be ordered.
fn next_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn counter(v: Option<&Value>) -> String {
    v.and_then(Value::as_u64).map_or_else(|| "absent".to_owned(), |n| n.to_string())
}

/// Usage counters (plus cache-key, prefix and full hashes) as one log line, or `None` when the
/// switch is off. Only counters and hashes are printed, and a missing `input_tokens_details` says
/// `absent`, so it can never read as a present-but-zero cache.
pub(crate) fn usage_log_line(u: &Value, log: &UsageLog) -> Option<String> {
    if !log.enabled {
        return None;
    }
    let details = match u.get("input_tokens_details") {
        None => "input_tokens_details=absent".to_owned(),
        Some(d) => format!(
            "input_tokens_details: cached_tokens={} cache_write_tokens={}",
            counter(d.get("cached_tokens")),
            counter(d.get("cache_write_tokens")),
        ),
    };
    Some(format!(
        "usage: seq={} prompt_cache_key_hash={} head_hash={} prefix_hash={} full_hash={} items={} item_hashes={} input_tokens={} output_tokens={} total_tokens={} {details}",
        next_seq(),
        log.key.as_deref().unwrap_or("absent"),
        log.head.as_deref().unwrap_or("absent"),
        log.prefix.as_deref().unwrap_or("absent"),
        log.full.as_deref().unwrap_or("absent"),
        log.items.map_or_else(|| "absent".to_owned(), |n| n.to_string()),
        log.item_hashes.as_deref().unwrap_or("absent"),
        counter(u.get("input_tokens")),
        counter(u.get("output_tokens")),
        counter(u.get("total_tokens")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_stateless_request_with_reasoning_round_trip() {
        let mut cfg = Config::new(WireFormat::Responses, "https://api.openai.com/v1", "gpt");
        cfg.effort = Some(Effort::High);
        cfg.summary = Some(Summary::Auto);
        let call = ToolCall { id: "c1".into(), name: "ls".into(), arguments: json!({}), signature: None };
        let mut req = Request::simple("sys", "hi");
        req.messages.push(Message::with_parts(
            Role::Assistant,
            vec![
                Part::Reasoning { text: "t".into(), signature: None, opaque: Some(json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "zz", "summary": []})) },
                Part::ToolCall(call.clone()),
            ],
        ));
        req.messages.push(Message::with_parts(Role::User, vec![Part::ToolResult(ToolResult::text(&call, "out", false))]));
        let b = body(&cfg, &req);
        assert_eq!(b["store"], false);
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["reasoning"], json!({"effort": "high", "summary": "auto"}));
        assert_eq!(b["input"][1]["encrypted_content"], "zz");
        assert_eq!(b["input"][2]["type"], "function_call");
        assert_eq!(b["input"][3], json!({"type": "function_call_output", "call_id": "c1", "output": "out"}));
    }

    #[test]
    fn xai_reports_the_cost_of_a_call_in_ticks() {
        let mut p: Box<dyn Parser> = Box::new(ResponsesParser::default());
        let mut out = Vec::new();
        p.event(
            None,
            r#"{"type":"response.completed","response":{"status":"completed","model":"grok-4.7","usage":{"input_tokens":448,"output_tokens":297,"input_tokens_details":{"cached_tokens":384},"output_tokens_details":{"reasoning_tokens":269},"cost_in_usd_ticks":21020000}}}"#,
            &mut out,
        )
        .unwrap();
        let usage = p.finish().unwrap().usage.unwrap();
        assert_eq!(usage.cost_usd, Some(0.002102));
        assert_eq!(usage.cached_read, 384);

        let mut p: Box<dyn Parser> = Box::new(ResponsesParser::default());
        p.event(None, r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}}"#, &mut out).unwrap();
        assert_eq!(p.finish().unwrap().usage.unwrap().cost_usd, None, "no ticks, no cost");
    }

    #[test]
    fn parses_stream() {
        let mut p: Box<dyn Parser> = Box::new(ResponsesParser::default());
        let mut out = Vec::new();
        for e in [
            r#"{"type":"response.reasoning_summary_text.delta","delta":"think"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":"think"}],"encrypted_content":"e"}}"#,
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"Hi"}]}}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"c","name":"ls","arguments":"{\"a\":1}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","model":"m","usage":{"input_tokens":9,"output_tokens":3,"input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":1}}}}"#,
        ] {
            p.event(None, e, &mut out).unwrap();
        }
        let r = p.finish().unwrap();
        assert_eq!(out, vec![Event::Reasoning("think".into()), Event::Text("Hi".into())]);
        assert!(matches!(&r.message.parts[0], Part::Reasoning { opaque: Some(_), .. }));
        assert_eq!(r.message.text(), "Hi");
        assert_eq!(r.stop, StopReason::ToolUse);
        assert_eq!(r.usage.unwrap().cached_read, 2);
    }
    #[test]
    fn raw_usage_log_is_guarded_and_never_confuses_absent_with_zero() {
        let log = UsageLog::hashed(&json!({"prompt_cache_key": "k"}));
        let present = json!({"input_tokens": 100, "output_tokens": 5, "total_tokens": 105, "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 7}});
        let line = usage_log_line(&present, &log).unwrap();
        assert!(line.contains("cached_tokens=0") && line.contains("cache_write_tokens=7"), "{line}");
        assert!(!line.contains("input_tokens_details=absent"), "{line}");

        let absent = json!({"input_tokens": 100});
        let line = usage_log_line(&absent, &log).unwrap();
        assert!(line.contains("input_tokens_details=absent"), "{line}");
        assert!(!line.contains("cached_tokens=0"), "{line}");

        let empty = json!({"input_tokens_details": {}});
        let line = usage_log_line(&empty, &log).unwrap();
        assert!(line.contains("input_tokens_details:") && line.contains("cached_tokens=absent"), "{line}");

        assert!(usage_log_line(&present, &UsageLog::default()).is_none(), "the log must be off unless the switch is on");
    }

    fn request_body(instructions: &str, tools: Value, last_user: &str) -> Value {
        json!({
            "model": "gpt",
            "instructions": instructions,
            "tools": tools,
            "prompt_cache_key": "raw-session-key-do-not-log",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "first"}]},
                {"role": "assistant", "content": [{"type": "output_text", "text": "answer"}]},
                {"role": "user", "content": [{"type": "input_text", "text": last_user}]},
                {"type": "function_call", "call_id": "c1", "name": "ls", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "out"},
            ]
        })
    }

    #[test]
    fn the_cache_key_is_logged_only_as_a_hash() {
        let body = request_body("sys", json!([]), "hi");
        let line = usage_log_line(&json!({"input_tokens": 1}), &UsageLog::hashed(&body)).unwrap();
        assert!(!line.contains("raw-session-key-do-not-log"), "{line}");
        assert!(line.contains("prompt_cache_key_hash=") && !line.contains("prompt_cache_key_hash=absent"), "{line}");
        assert!(line.contains("seq="), "{line}");
    }

    #[test]
    fn the_prefix_hash_ignores_the_trailing_user_message_and_tracks_instructions_and_tools() {
        let tools = json!([{"type": "function", "name": "ls"}]);
        let base = request_body("sys", tools.clone(), "hi");
        let same_prefix = request_body("sys", tools.clone(), "a totally different last message");
        assert_eq!(UsageLog::hashed(&base).prefix, UsageLog::hashed(&same_prefix).prefix, "the trailing message is not prefix");
        assert_ne!(UsageLog::hashed(&base).prefix, UsageLog::hashed(&request_body("other system", tools.clone(), "hi")).prefix);
        assert_ne!(UsageLog::hashed(&base).prefix, UsageLog::hashed(&request_body("sys", json!([{"type": "function", "name": "cat"}]), "hi")).prefix);
    }

    #[test]
    fn the_head_hash_covers_model_instructions_and_tools_but_not_input() {
        let tools = json!([{"type": "function", "name": "ls"}]);
        let h = |i: &str, t: Value, u: &str| UsageLog::hashed(&request_body(i, t, u)).head;
        assert_eq!(h("sys", tools.clone(), "a"), h("sys", tools.clone(), "b"));
        assert_ne!(h("sys", tools.clone(), "a"), h("other", tools.clone(), "a"));
        assert_ne!(h("sys", tools, "a"), h("sys", json!([]), "a"));
    }

    #[test]
    fn an_append_only_sequence_links_the_prefix_to_the_previous_full_request() {
        let body = |instructions: &str, tools: Value, items: Value| {
            json!({"model": "gpt", "instructions": instructions, "tools": tools, "prompt_cache_key": "k", "input": items})
        };
        let tools = json!([{"type": "function", "name": "ls"}]);
        let one = json!([{"role": "user", "content": [{"type": "input_text", "text": "one"}]}]);
        let two = json!([
            {"role": "user", "content": [{"type": "input_text", "text": "one"}]},
            {"role": "user", "content": [{"type": "input_text", "text": "two"}]}
        ]);
        let first = UsageLog::hashed(&body("sys", tools.clone(), one));
        let second = UsageLog::hashed(&body("sys", tools.clone(), two.clone()));
        assert_eq!(second.prefix, first.full, "an append-only turn must start from the previous full request");
        assert_ne!(second.prefix, second.full, "prefix must not include the trailing message");

        let rewritten = json!([
            {"role": "user", "content": [{"type": "input_text", "text": "ONE CHANGED"}]},
            {"role": "user", "content": [{"type": "input_text", "text": "two"}]}
        ]);
        assert_ne!(UsageLog::hashed(&body("sys", tools.clone(), rewritten)).prefix, first.full, "a rewritten earlier item breaks the link");
        assert_ne!(UsageLog::hashed(&body("other system", tools.clone(), two.clone())).prefix, first.full, "instructions changed");
        assert_ne!(UsageLog::hashed(&body("sys", json!([{"type": "function", "name": "cat"}]), two)).prefix, first.full, "tools changed");
    }

    #[test]
    fn item_hashes_are_per_item_and_survive_appends() {
        let body = |items: Value| json!({"model": "gpt", "instructions": "s", "tools": [], "input": items});
        let a = json!({"role": "user", "content": [{"type": "input_text", "text": "SUPER-SECRET-ITEM-TEXT"}]});
        let b = json!({"role": "assistant", "content": [{"type": "output_text", "text": "answer"}]});
        let c = json!({"role": "user", "content": [{"type": "input_text", "text": "next"}]});
        let hashes = |l: &UsageLog| l.item_hashes.clone().unwrap().split(',').map(str::to_owned).collect::<Vec<_>>();

        let one = UsageLog::hashed(&body(json!([a.clone(), b.clone()])));
        let two = UsageLog::hashed(&body(json!([a, b.clone(), c])));
        assert_eq!(hashes(&one), hashes(&two)[..2], "appending leaves earlier hashes identical");
        assert_eq!((one.items, two.items), (Some(2), Some(3)));

        let changed = json!({"role": "user", "content": [{"type": "input_text", "text": "CHANGED"}]});
        let rewritten = UsageLog::hashed(&body(json!([changed, b])));
        assert_ne!(hashes(&rewritten)[0], hashes(&one)[0], "a changed item changes its hash");
        assert_eq!(hashes(&rewritten)[1], hashes(&one)[1], "and only its own");

        let line = usage_log_line(&json!({"input_tokens": 1}), &one).unwrap();
        assert!(!line.contains("SUPER-SECRET-ITEM-TEXT"), "{line}");
    }

    #[test]
    fn item_hashes_are_capped() {
        let items: Vec<Value> = (0..ITEM_HASH_CAP + 5).map(|i| json!({"role": "user", "content": i})).collect();
        let log = UsageLog::hashed(&json!({"model": "m", "input": items}));
        assert_eq!(log.items, Some(ITEM_HASH_CAP + 5));
        let hashes = log.item_hashes.unwrap();
        assert!(hashes.ends_with(",..."), "{hashes}");
        assert_eq!(hashes.split(',').filter(|h| *h != "...").count(), ITEM_HASH_CAP);
    }

    #[test]
    fn parses_cache_write_tokens_and_defaults_to_zero_when_absent() {
        let cache_write = |details: Value| {
            let event = json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 10, "output_tokens": 2, "input_tokens_details": details}}});
            let mut p: Box<dyn Parser> = Box::new(ResponsesParser::default());
            p.event(None, &event.to_string(), &mut Vec::new()).unwrap();
            p.finish().unwrap().usage.unwrap().cache_write
        };
        assert_eq!(cache_write(json!({"cache_write_tokens": 7})), 7);
        assert_eq!(cache_write(json!({"cached_tokens": 3})), 0);
        assert_eq!(cache_write(json!({})), 0);
    }

    #[test]
    fn offers_hosted_search_and_reports_its_queries() {
        let cfg = Config::new(WireFormat::Responses, "https://api.openai.com/v1", "gpt");
        let mut req = Request::simple("sys", "news?");
        req.web_search = true;
        let b = body(&cfg, &req);
        assert_eq!(b["tools"], json!([{"type": "web_search"}]));
        assert!(b.get("tool_choice").is_none());

        let mut p: Box<dyn Parser> = Box::new(ResponsesParser::default());
        let mut out = Vec::new();
        for e in [
            r#"{"type":"response.output_item.done","item":{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"rust release"}}}"#,
            r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"Hi","annotations":[]}]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ] {
            p.event(None, e, &mut out).unwrap();
        }
        let r = p.finish().unwrap();
        assert_eq!(out, vec![Event::Search("rust release".into()), Event::Text("Hi".into())]);
        assert_eq!(r.message.parts, vec![Part::Text("Hi".into())]);
    }

}
