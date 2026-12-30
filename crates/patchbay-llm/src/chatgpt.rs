//! ChatGPT-plan requests (`Sign in with ChatGPT`): `GET /v1/models` and `POST /v1/responses` on
//! `https://api.openai.com` with a bearer passed in as a plain argument. Knows nothing of where the
//! token came from. The host is pinned, redirects are errors, the body follows OpenAI's preview
//! limitations, and a stream only succeeds on `response.completed`.

use serde_json::{Value, json};

use crate::client::{Client, Config};
use crate::diag;
use crate::types::*;
use crate::wire::{self, Parser, responses::ResponsesParser};

/// The only origin this auth mode talks to.
pub const ORIGIN: &str = "https://api.openai.com";
pub(crate) const RESPONSES_PATH: &str = "/v1/responses";
const MODELS_PATH: &str = "/v1/models";
/// Every local tool is declared inside this one namespace (a flat declaration is not accepted).
const NAMESPACE: &str = "patchbay";
/// Headers that carry the session id (the cache key); hyphenated, as some proxies drop underscores.
const SESSION_HEADERS: &[&str] = &["session-id", "thread-id", "x-client-request-id"];

/// Fields the ChatGPT-plan route rejects. Source: developers.openai.com/siwc/token-sharing-open-source/preview-limitations.
const FORBIDDEN: &[&str] = &[
    "background", "conversation", "max_output_tokens", "max_tool_calls", "metadata", "moderation",
    "multi_agent", "prompt", "prompt_cache_retention", "safety_identifier", "temperature",
    "top_logprobs", "top_p", "truncation", "user", "previous_response_id",
];

#[derive(Clone)]
pub(crate) struct Profile {
    pub origin: String,
}

impl Profile {
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

/// A session id sent as a header value: 1..=64 chars of `[A-Za-z0-9._-]`.
fn check_session_id(id: &str) -> Result<()> {
    let ok = (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(refuse("a session id that is not header-safe (1-64 of A-Z a-z 0-9 . _ -)")) }
}

fn refuse(what: &str) -> Error {
    Error::new(format!("a ChatGPT plan request cannot use {what}"))
}

/// The parsed URL must be exactly `origin` + one of the two paths: no userinfo, query or fragment.
pub(crate) fn check(url: &str, origin: &str) -> Result<()> {
    let bad = || Error::new("the ChatGPT plan request target is not allowed");
    let u = reqwest::Url::parse(url).map_err(|_| bad())?;
    let o = reqwest::Url::parse(origin).map_err(|_| bad())?;
    let ok = u.scheme() == o.scheme()
        && u.host_str().is_some()
        && u.host_str() == o.host_str()
        && u.port_or_known_default() == o.port_or_known_default()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && matches!(u.path(), RESPONSES_PATH | MODELS_PATH);
    if ok { Ok(()) } else { Err(bad()) }
}

/// Refuse (never strip) anything the caller set that this route does not accept.
fn validate(cfg: &Config, req: &Request) -> Result<()> {
    if cfg.format != WireFormat::Responses {
        return Err(refuse("a wire format other than Responses"));
    }
    for (set, name) in [
        (cfg.max_output_tokens.is_some(), "max_output_tokens"),
        (cfg.temperature.is_some(), "temperature"),
        (cfg.top_p.is_some(), "top_p"),
        (cfg.reasoning_budget.is_some(), "a reasoning budget"),
        (cfg.extra_body.as_ref().is_some_and(|m| !m.is_empty()), "extra_body"),
        // `new_at` sets exactly SESSION_HEADERS on its own config; anything else is the caller's.
        (!cfg.extra_headers.is_empty() || !(cfg.session_headers.is_empty() || cfg.session_headers == SESSION_HEADERS) || cfg.request_id_header.is_some(), "extra headers"),
        (!cfg.extra_query.is_empty(), "extra query parameters"),
        (cfg.cloud_code, "Cloud Code"),
        (req.web_search, "hosted web search"),
        (matches!(req.tool_choice, ToolChoice::Tool(_)), "a forced tool"),
    ] {
        if set {
            return Err(refuse(name));
        }
    }
    Ok(())
}

/// The final body, checked once more for every forbidden top-level field.
fn check_body(b: &Value) -> Result<()> {
    for k in FORBIDDEN {
        if b.get(*k).is_some() {
            return Err(refuse(k));
        }
    }
    if b["stream"] != true || b["store"] != false {
        return Err(refuse("a body without stream:true and store:false"));
    }
    Ok(())
}

pub(crate) fn body(cfg: &Config, req: &Request) -> Result<Value> {
    validate(cfg, req)?;
    // The key becomes three request headers: fail closed on anything not header-safe.
    if let Some(k) = req.cache_key.as_deref().filter(|_| cfg.send_cache_key) {
        check_session_id(k)?;
    }
    let mut b = wire::responses::body(cfg, req);
    if let Some(tools) = b.get("tools").and_then(Value::as_array).filter(|t| !t.is_empty()) {
        b["tools"] = json!([{"type": "namespace", "name": NAMESPACE, "description": "Patchbay's local tools", "tools": tools}]);
    }
    if let Some(items) = b.get_mut("input").and_then(Value::as_array_mut) {
        for i in items.iter_mut().filter(|i| i["type"] == "function_call") {
            i["namespace"] = json!(NAMESPACE);
        }
    }
    check_body(&b)?;
    Ok(b)
}

/// Success only on `response.completed` with status `completed`.
struct Strict {
    inner: ResponsesParser,
    completed: bool,
    bearer: String,
}

pub(crate) fn parser(bearer: &str, log: wire::responses::UsageLog) -> Box<dyn Parser> {
    Box::new(Strict { inner: ResponsesParser::with_log(log), completed: false, bearer: bearer.to_owned() })
}

fn redact_value(v: &mut Value, bearer: &str) {
    match v {
        Value::String(s) if s.contains(bearer) => *s = s.replace(bearer, "[redacted]"),
        Value::Array(a) => a.iter_mut().for_each(|x| redact_value(x, bearer)),
        Value::Object(m) => {
            // Keys too: a server may echo the token as a (JSON-escaped) key.
            let old = std::mem::take(m);
            for (k, mut x) in old {
                redact_value(&mut x, bearer);
                m.insert(k.replace(bearer, "[redacted]"), x);
            }
        }
        _ => {}
    }
}

/// `text` without the bearer: in the raw text and, for JSON, in every decoded string (a server may
/// escape the characters of an echoed token, which the raw replacement would miss).
fn scrub(text: &str, bearer: &str) -> String {
    if bearer.is_empty() {
        return text.to_owned();
    }
    let t = text.replace(bearer, "[redacted]");
    match serde_json::from_str::<Value>(&t) {
        Ok(mut v) => {
            redact_value(&mut v, bearer);
            v.to_string()
        }
        Err(_) => t,
    }
}

impl Parser for Strict {
    fn event(&mut self, name: Option<&str>, data: &str, out: &mut Vec<Event>) -> Result<()> {
        let v: Value = serde_json::from_str(data).map_err(|_| Error::new("the stream sent data that is not JSON"))?;
        match v.get("type").and_then(Value::as_str).or(name).unwrap_or("") {
            "response.incomplete" => return Err(Error::new("the response was incomplete")),
            "response.completed" => {
                if v.pointer("/response/status").and_then(Value::as_str) != Some("completed") {
                    return Err(Error::new("the response did not complete"));
                }
                self.completed = true;
            }
            _ => {}
        }
        // An error event's text can reach the message (and, with the debug flag, a log): scrub it first.
        let kind = v.get("type").and_then(Value::as_str).or(name).unwrap_or("");
        if matches!(kind, "error" | "response.failed") {
            return self.inner.event(name, &scrub(data, &self.bearer), out);
        }
        self.inner.event(name, data, out)
    }

    fn finish(self: Box<Self>) -> Result<Response> {
        if !self.completed {
            return Err(Error { retryable: true, ..Error::new("the stream ended before the response completed") });
        }
        Box::new(self.inner).finish()
    }
}

/// An error from a status and body, with the bearer removed from the body first (it could be echoed,
/// and `debug` keeps the clipped body in the message).
pub(crate) fn error_from(status: u16, text: &str, bearer: &str, debug: bool) -> Error {
    let text = scrub(text, bearer);
    let (code, raw) = wire::error_details(&text);
    Error::from_response_with(status, code.as_deref(), &raw, &text, debug)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatgptModel {
    pub slug: String,
    pub display_name: String,
}

/// `models[]` with `visibility == "list"`, in server order.
pub(crate) fn parse_models(body: &str) -> Result<Vec<ChatgptModel>> {
    let v: Value = serde_json::from_str(body).map_err(|_| Error::new("the model list is not JSON"))?;
    let models = v.get("models").and_then(Value::as_array).ok_or_else(|| Error::new("the model list has no models"))?;
    Ok(models
        .iter()
        .filter(|m| m.get("visibility").and_then(Value::as_str) == Some("list"))
        .filter_map(|m| {
            let slug = m.get("slug").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            let display_name = m.get("display_name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(slug);
            Some(ChatgptModel { slug: slug.to_owned(), display_name: display_name.to_owned() })
        })
        .collect())
}

/// An OAuth access token for one call. Redacting `Debug`, no `Display`, no `Clone`, no `Serialize`.
/// Built from a token string in exactly one place per caller (a guard test pins the call sites).
pub struct Bearer(String);

impl std::fmt::Debug for Bearer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bearer(<redacted>)")
    }
}

impl Bearer {
    /// Refuses an empty token or one that is not visible ASCII, so a header error never echoes it.
    pub fn new(token: &str) -> Result<Self> {
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::new("the ChatGPT bearer token is not usable"));
        }
        Ok(Bearer(token.to_owned()))
    }
}

/// One long-lived client (keeps its connection pool); the bearer comes with each call.
pub struct ChatgptClient {
    client: Client,
}

impl std::fmt::Debug for ChatgptClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatgptClient").field("model", &self.client.config.model).finish()
    }
}

impl ChatgptClient {
    /// `cfg` supplies model, effort, summary, retries and timeouts; its `base_url` and `key` are
    /// ignored. Anything the route rejects set on `cfg` (or later on a request) is refused.
    pub fn new(cfg: &Config) -> Result<Self> {
        Self::new_at(ORIGIN, cfg)
    }

    /// Tests of other crates only: a client on a local fixture server, `http://127.0.0.1:<port>` and nothing else.
    /// Not compiled without the `test-origin` feature, which only a [dev-dependencies] table enables.
    #[cfg(feature = "test-origin")]
    pub fn new_at_test_origin(origin: &str, cfg: &Config) -> Result<Self> {
        let port = origin.strip_prefix("http://127.0.0.1:").unwrap_or_default();
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
            return Err(Error::new("a test origin must be http://127.0.0.1:<port>"));
        }
        Self::new_at(origin, cfg)
    }

    fn new_at(origin: &str, cfg: &Config) -> Result<Self> {
        validate(cfg, &Request::default())?;
        if !cfg.session_headers.is_empty() {
            return Err(refuse("extra headers"));
        }
        let mut c = Config::new(WireFormat::Responses, format!("{origin}/v1"), cfg.model.clone());
        c.effort = cfg.effort;
        c.summary = cfg.summary;
        c.send_reasoning = cfg.send_reasoning;
        c.max_retries = cfg.max_retries;
        c.idle_timeout = cfg.idle_timeout;
        c.first_byte_timeout = cfg.first_byte_timeout;
        c.concurrency_scope = cfg.concurrency_scope.clone();
        c.max_concurrent = cfg.max_concurrent;
        c.cache_ttl = cfg.cache_ttl;
        c.send_cache_key = cfg.send_cache_key;
        // The route derives cache affinity from the session headers, not only the body
        // `prompt_cache_key` (the official Codex client sends all three with the same id).
        // Set here, after `validate`, so a caller still cannot add headers of its own.
        if cfg.send_cache_key {
            c.session_headers = SESSION_HEADERS.iter().map(|s| (*s).to_owned()).collect();
        }
        let mut client = Client::new(c);
        client.profile = Some(Profile { origin: origin.to_owned() });
        Ok(ChatgptClient { client })
    }

    /// One reply, streamed through `on_event`; `Ok` only after `response.completed`.
    pub async fn complete(
        &self,
        bearer: &Bearer,
        req: &Request,
        cancel: &tokio_util::sync::CancellationToken,
        on_event: impl FnMut(Event) + Send,
    ) -> Result<Response> {
        self.client.complete_with(Some(&bearer.0), req, cancel, on_event).await
    }

    /// `GET /v1/models`: `visibility == "list"` entries in server order. Show `display_name`, send `slug`.
    /// Not bound to a session: call it only from a local desktop command, never from an agent or
    /// a remote surface.
    pub async fn list_models(&self, bearer: &Bearer, cancel: &tokio_util::sync::CancellationToken) -> Result<Vec<ChatgptModel>> {
        let c = &self.client;
        let p = c.profile.as_ref().expect("profile");
        let url = p.url(MODELS_PATH);
        check(&url, &p.origin)?;
        let key = bearer.0.as_str();
        let rb = c.http.get(&url).bearer_auth(key).header("accept", "application/json");
        let wait = c.config.first_byte_timeout;
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::cancelled()),
            r = tokio::time::timeout(wait, rb.send()) => match r {
                Err(_) => return Err(Error { retryable: true, ..Error::new(format!("no response for {}s", wait.as_secs())) }),
                Ok(r) => r.map_err(|e| Error { retryable: true, ..Error::new(format!("request failed: {} (GET {MODELS_PATH})", diag::chain(&e.without_url()))) })?,
            },
        };
        let status = resp.status();
        if status.is_redirection() {
            return Err(Error::new(format!("the server answered a redirect (HTTP {}); Patchbay does not follow redirects with credentials", status.as_u16())));
        }
        let text = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::cancelled()),
            t = tokio::time::timeout(wait, resp.text()) => t.ok().and_then(|t| t.ok()).unwrap_or_default(),
        };
        if !status.is_success() {
            return Err(error_from(status.as_u16(), &text, key, crate::errbody::debug()));
        }
        parse_models(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::sync::CancellationToken;

    const TOKEN: &str = "fake-bearer-TOKEN-123";

    fn cfg() -> Config {
        let mut c = Config::new(WireFormat::Responses, "https://ignored.example/v1", "gpt-x");
        c.max_retries = 0;
        c
    }

    /// Answers each connection with the next canned response (the last repeats); records each raw request.
    async fn serve(replies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut n = 0;
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0; 8192];
                    let k = s.read(&mut chunk).await.unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len = text[..h]
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if buf.len() >= h + 4 + len {
                            break;
                        }
                    }
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&buf).to_string());
                let r = &replies[n.min(replies.len() - 1)];
                n += 1;
                let _ = s.write_all(r.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        (origin, seen)
    }

    fn http(status: &str, ctype: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    fn sse(events: &[&str]) -> String {
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        http("200 OK", "text/event-stream", &body)
    }

    const TEXT: &str = r#"{"type":"response.output_text.delta","delta":"Hi"}"#;
    const MSG: &str = r#"{"type":"response.output_item.done","item":{"type":"message","content":[{"type":"output_text","text":"Hi"}]}}"#;
    const DONE: &str = r#"{"type":"response.completed","response":{"status":"completed","model":"m"}}"#;

    async fn client(origin: &str, cfg: &Config) -> ChatgptClient {
        ChatgptClient::new_at(origin, cfg).unwrap()
    }

    fn bearer() -> Bearer {
        Bearer::new(TOKEN).unwrap()
    }

    async fn run(c: &ChatgptClient, req: &Request) -> Result<Response> {
        c.complete(&bearer(), req, &CancellationToken::new(), |_| {}).await
    }

    fn body_of(raw: &str) -> Value {
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }

    #[test]
    fn the_parsed_url_must_be_the_pinned_origin_and_path() {
        for ok in ["https://api.openai.com/v1/responses", "https://api.openai.com:443/v1/models", "https://API.OPENAI.COM/v1/models"] {
            assert!(check(ok, ORIGIN).is_ok(), "{ok}");
        }
        for bad in [
            "http://api.openai.com/v1/responses",
            "https://api.openai.com.evil.example/v1/responses",
            "https://api.openai.com@evil.example/v1/responses",
            "https://user:pw@api.openai.com/v1/responses",
            "https://api.openai.com:8443/v1/responses",
            "https://127.0.0.1/v1/responses",
            "https://[::1]/v1/responses",
            "https://api.openai.com/v1/responses?x=1",
            "https://api.openai.com/v1/responses#f",
            "https://api.openai.com/v1/chat/completions",
            "https://api.openai.com/backend-api/codex/responses",
            "https://api.openai.com/v1/responses/../models/x",
            "not a url",
        ] {
            assert!(check(bad, ORIGIN).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_user_base_url_never_reaches_the_target() {
        let mut c = cfg();
        c.base_url = "https://evil.example/v1".into();
        let client = ChatgptClient::new(&c).unwrap();
        assert_eq!(client.client.profile.as_ref().unwrap().url(RESPONSES_PATH), "https://api.openai.com/v1/responses");
        assert_eq!(client.client.config.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn the_body_is_stateless_namespaced_and_free_of_forbidden_fields() {
        let call = ToolCall { id: "call_1".into(), name: "ls".into(), arguments: json!({}), signature: None };
        let mut req = Request::simple("sys", "hi");
        req.tools = vec![ToolSpec { name: "ls".into(), description: "d".into(), parameters: json!({"type": "object"}) }];
        req.cache_key = Some("k".into());
        req.messages.push(Message::with_parts(Role::Assistant, vec![Part::ToolCall(call.clone())]));
        req.messages.push(Message::with_parts(Role::User, vec![Part::ToolResult(ToolResult::text(&call, "out", false))]));
        let mut c = cfg();
        c.effort = Some(Effort::High);
        let b = body(&c, &req).unwrap();
        assert_eq!((&b["stream"], &b["store"], &b["instructions"]), (&json!(true), &json!(false), &json!("sys")));
        for k in FORBIDDEN {
            assert!(b.get(*k).is_none(), "{k}");
        }
        assert_eq!(b["prompt_cache_key"], "k");
        c.send_cache_key = false;
        assert!(body(&c, &req).unwrap().get("prompt_cache_key").is_none());
        assert!(!ChatgptClient::new(&c).unwrap().client.config.send_cache_key);
        assert_eq!(b["tools"][0]["type"], "namespace");
        assert_eq!(b["tools"][0]["tools"][0]["name"], "ls");
        assert_eq!(b["input"][1]["call_id"], "call_1");
        assert_eq!(b["input"][1]["namespace"], NAMESPACE);
        assert_eq!(b["input"][2], json!({"type": "function_call_output", "call_id": "call_1", "output": "out"}));
    }

    #[test]
    fn a_param_the_route_rejects_is_refused_not_stripped() {
        let req = Request::simple("s", "u");
        let mut cases: Vec<Config> = Vec::new();
        for f in [
            (|c: &mut Config| c.max_output_tokens = Some(10)) as fn(&mut Config),
            |c| c.temperature = Some(0.5),
            |c| c.top_p = Some(0.5),
            |c| c.reasoning_budget = Some(5),
            |c| c.extra_body = Some(serde_json::from_value(json!({"previous_response_id": "r", "metadata": {}})).unwrap()),
            |c| c.extra_headers = vec![("Authorization".into(), "Bearer evil".into())],
                        |c| c.extra_query = vec![("a".into(), "b".into())],
            |c| c.session_headers = vec!["x".into()],
            |c| c.cloud_code = true,
            |c| c.format = WireFormat::ChatCompletions,
        ] {
            let mut c = cfg();
            f(&mut c);
            cases.push(c);
        }
        for c in &cases {
            assert!(body(c, &req).is_err(), "{c:?}");
            assert!(ChatgptClient::new(c).is_err(), "{c:?}");
        }
        // Even the exact internal header set is refused when the caller supplies it.
        let mut c = cfg();
        c.session_headers = SESSION_HEADERS.iter().map(|s| (*s).to_owned()).collect();
        assert!(ChatgptClient::new(&c).is_err());
        let mut web = req.clone();
        web.web_search = true;
        assert!(body(&cfg(), &web).is_err());
        let mut forced = req.clone();
        forced.tool_choice = ToolChoice::Tool("ls".into());
        assert!(body(&cfg(), &forced).is_err());
        assert!(check_body(&json!({"stream": true, "store": false, "top_p": 1})).is_err());
        assert!(check_body(&json!({"stream": true, "store": false, "previous_response_id": "r"})).is_err());
    }

    #[tokio::test]
    async fn a_completed_stream_succeeds_and_sends_the_bearer_and_profile() {
        let (origin, seen) = serve(vec![sse(&[TEXT, MSG, DONE])]).await;
        let mut req = Request::simple("sys", "hi");
        req.messages.push(Message::user("again"));
        let r = run(&client(&origin, &cfg()).await, &req).await.unwrap();
        assert_eq!(r.message.text(), "Hi");
        let raw = seen.lock().unwrap()[0].clone();
        let lower = raw.to_ascii_lowercase();
        assert!(raw.starts_with("POST /v1/responses "), "{raw}");
        assert!(lower.contains(&format!("authorization: bearer {}", TOKEN.to_ascii_lowercase())));
        assert!(!lower.contains("chatgpt-account-id"));
        let b = body_of(&raw);
        assert_eq!((&b["stream"], &b["store"]), (&json!(true), &json!(false)));
        for k in FORBIDDEN {
            assert!(b.get(*k).is_none(), "{k}");
        }
    }

    #[tokio::test]
    async fn the_session_headers_carry_the_cache_key_only_when_there_is_one() {
        let (origin, seen) = serve(vec![sse(&[TEXT, MSG, DONE]), sse(&[TEXT, MSG, DONE])]).await;
        let mut req = Request::simple("sys", "hi");
        req.cache_key = Some("sess-1".into());
        run(&client(&origin, &cfg()).await, &req).await.unwrap();
        run(&client(&origin, &cfg()).await, &Request::simple("sys", "hi")).await.unwrap();
        let raws: Vec<String> = seen.lock().unwrap().iter().map(|r| r.to_ascii_lowercase()).collect();
        for h in SESSION_HEADERS {
            assert!(raws[0].contains(&format!("\r\n{h}: sess-1\r\n")), "{h}: {}", raws[0]);
            assert!(!raws[1].contains(&format!("\r\n{h}:")), "{h}: {}", raws[1]);
        }
    }

    #[tokio::test]
    async fn an_unsafe_or_oversize_cache_key_is_refused_before_any_request() {
        let (origin, seen) = serve(vec![sse(&[TEXT, MSG, DONE])]).await;
        for bad in ["", "a b", "a\r\nx: y", "é", &"k".repeat(65)] {
            let mut req = Request::simple("s", "u");
            req.cache_key = Some(bad.into());
            assert!(run(&client(&origin, &cfg()).await, &req).await.is_err(), "{bad:?}");
        }
        assert!(seen.lock().unwrap().is_empty());
        let mut ok = Request::simple("s", "u");
        ok.cache_key = Some("k".repeat(64));
        run(&client(&origin, &cfg()).await, &ok).await.unwrap();
    }

    #[test]
    fn no_session_headers_when_the_cache_key_is_off() {
        let mut c = cfg();
        assert_eq!(ChatgptClient::new(&c).unwrap().client.config.session_headers.len(), SESSION_HEADERS.len());
        c.send_cache_key = false;
        assert!(ChatgptClient::new(&c).unwrap().client.config.session_headers.is_empty());
    }

    #[tokio::test]
    async fn a_stream_that_does_not_complete_is_an_error() {
        let cases = [
            sse(&[TEXT, MSG]),
            sse(&[TEXT, MSG, r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#]),
            sse(&[TEXT, MSG, r#"{"type":"response.completed","response":{"status":"incomplete"}}"#]),
            sse(&[TEXT, MSG, r#"{"type":"response.completed","response":{}}"#]),
            sse(&[TEXT, MSG, r#"{"type":"response.failed","response":{"error":{"code":"server_error"}}}"#]),
            sse(&[TEXT, MSG, r#"{"type":"error","code":"x"}"#]),
            sse(&[]),
        ];
        for (i, reply) in cases.into_iter().enumerate() {
            let (origin, _) = serve(vec![reply]).await;
            let r = run(&client(&origin, &cfg()).await, &Request::simple("s", "u")).await;
            assert!(r.is_err(), "case {i}: {r:?}");
        }
    }

    /// A plan's usage limit, as a 429 or as the one code a stream names it by, is a limit with the reset
    /// time its fields state. Another code in a stream is not taken for one.
    #[tokio::test]
    async fn a_plan_limit_gives_the_limit_kind_and_its_reset_time() {
        let _flag = crate::errbody::testing::debug_flag(false);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let at = now + 7200;
        let near = |t: Option<u64>| t.is_some_and(|t| (at - 1..=at + 2).contains(&t));
        let limit = |code: &str, rest: &str| format!(r#"{{"code":"{code}","type":"usage_limit_reached","message":"KSECRET try again in 5 hours"{rest}}}"#);
        let resets = format!(r#","resets_at":{at}"#);
        const PLAN: &str = "subscription_sharing_usage_limit_exceeded";

        let ask = |reply: String| async move {
            let (origin, _) = serve(vec![reply]).await;
            run(&client(&origin, &cfg()).await, &Request::simple("s", "u")).await.unwrap_err()
        };
        let http429 = |error: String| http("429 Too Many Requests", "application/json", &format!(r#"{{"error":{error}}}"#));
        let e = ask(http429(limit("x", &resets))).await;
        assert!(e.error_kind() == Some("rate_limit") && near(e.resets_at()), "{e:?}");
        let e = ask(http429(limit("x", ""))).await;
        assert_eq!((e.error_kind(), e.resets_at()), (Some("rate_limit"), None));
        let e = ask(http429(limit("insufficient_quota", &resets))).await;
        assert_eq!((e.error_kind(), e.resets_at()), (Some("billing"), None));

        for (start, end) in [(r#"{"type":"error","error":"#, "}"), (r#"{"type":"response.failed","response":{"error":"#, "}}")] {
            let e = ask(sse(&[&format!("{start}{}{end}", limit(PLAN, &resets))])).await;
            assert!(e.error_kind() == Some("rate_limit") && near(e.resets_at()), "{e:?}");
            assert!(!format!("{e} {e:?}").contains("KSECRET"), "{e:?}");
            let e = ask(sse(&[&format!("{start}{}{end}", limit(PLAN, ""))])).await;
            assert_eq!((e.error_kind(), e.resets_at()), (Some("rate_limit"), None), "{start}");
            let e = ask(sse(&[&format!("{start}{}{end}", limit("violet_river", &resets))])).await;
            assert_eq!((e.error_kind(), e.resets_at()), (None, None), "{start}");
        }
    }

    #[tokio::test]
    async fn a_redirect_is_an_error_and_is_not_followed() {
        let (target, hits) = serve(vec![sse(&[TEXT, MSG, DONE])]).await;
        for status in ["301 Moved Permanently", "302 Found", "307 Temporary Redirect", "308 Permanent Redirect"] {
            let redirect = format!("HTTP/1.1 {status}\r\nLocation: {target}/v1/responses\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let (origin, _) = serve(vec![redirect.clone()]).await;
            let c = client(&origin, &cfg()).await;
            let e = run(&c, &Request::simple("s", "u")).await.unwrap_err();
            assert!(e.message.contains("redirect"), "{status}: {}", e.message);
            let e = c.list_models(&bearer(), &CancellationToken::new()).await.unwrap_err();
            assert!(e.message.contains("redirect"), "{status}: {}", e.message);
        }
        assert!(hits.lock().unwrap().is_empty(), "the redirect target was contacted");
    }

    #[tokio::test]
    async fn the_bearer_never_appears_in_an_error_even_with_bodies_kept() {
        let body = format!(r#"{{"error":{{"message":"bad token {TOKEN} and more","code":"invalid_api_key"}}}}"#);
        let e = error_from(401, &body, TOKEN, true);
        assert!(!format!("{e} {e:?}").contains(TOKEN), "{e:?}");
        let (origin, _) = serve(vec![http("401 Unauthorized", "application/json", &body)]).await;
        let c = client(&origin, &cfg()).await;
        let e = run(&c, &Request::simple("s", "u")).await.unwrap_err();
        assert_eq!(e.status, Some(401));
        let e2 = c.list_models(&bearer(), &CancellationToken::new()).await.unwrap_err();
        let dbg = format!("{e} {e:?} {e2} {e2:?} {c:?} {:?} {:?}", c.client.config, bearer());
        assert!(!dbg.contains(TOKEN), "{dbg}");
    }

    #[tokio::test]
    async fn discovery_keeps_listed_models_in_server_order() {
        let list = r#"{"models":[{"slug":"b","display_name":"Bee","visibility":"list"},{"slug":"h","display_name":"Hidden","visibility":"hide"},{"slug":"a","display_name":"Ay","visibility":"list"},{"slug":"n","visibility":"list"},{"display_name":"NoSlug","visibility":"list"}]}"#;
        let (origin, seen) = serve(vec![http("200 OK", "application/json", list)]).await;
        let m = client(&origin, &cfg()).await.list_models(&bearer(), &CancellationToken::new()).await.unwrap();
        let got: Vec<_> = m.iter().map(|m| (m.slug.as_str(), m.display_name.as_str())).collect();
        assert_eq!(got, [("b", "Bee"), ("a", "Ay"), ("n", "n")]);
        let raw = seen.lock().unwrap()[0].to_ascii_lowercase();
        assert!(raw.starts_with("get /v1/models "), "{raw}");
        assert!(raw.contains(&format!("authorization: bearer {}", TOKEN.to_ascii_lowercase())) && !raw.contains("chatgpt-account-id"));
        assert!(parse_models("{}").is_err() && parse_models("x").is_err());
    }

    #[tokio::test]
    async fn a_stream_error_or_escaped_echo_never_carries_the_bearer() {
        // Raw echo in a failed event, and the same token with JSON-escaped characters (`-` as \u002d).
        let escaped = TOKEN.replace('-', "\\u002d");
        for echo in [TOKEN.to_owned(), escaped] {
            let failed = format!(r#"{{"type":"response.failed","response":{{"error":{{"code":"x","message":"bad {echo}"}}}}}}"#);
            let error = format!(r#"{{"type":"error","error":{{"code":"x","message":"bad {echo}"}}}}"#);
            for ev in [failed, error] {
                let mut p = parser(TOKEN, wire::responses::UsageLog::default());
                let e = p.event(None, &ev, &mut Vec::new()).unwrap_err();
                assert!(!format!("{e} {e:?}").contains(TOKEN), "{e:?}");
            }
            let body = format!(r#"{{"error":{{"message":"bad {echo}","code":"x"}}}}"#);
            let keyed = format!(r#"{{"error":{{"{echo}":"v","code":"x"}}}}"#);
            let e = error_from(401, &keyed, TOKEN, true);
            assert!(!format!("{e} {e:?}").contains(TOKEN) && !e.message.contains("u002d"), "{e:?}");
            let e = error_from(401, &body, TOKEN, true);
            assert!(!format!("{e} {e:?}").contains(TOKEN) && !e.message.contains("u002d"), "{e:?}");
        }
    }

    /// `Bearer::new(` is built in one place per caller. B1: only this file. A later PR adds its single
    /// choke-point file to ALLOWED and says why in its body.
    #[test]
    fn bearer_new_has_no_second_call_site() {
        const ALLOWED: &[&str] = &["crates/patchbay-llm/src/chatgpt.rs"];
        // B2: the app's single credential choke point (`chatgpt_bearer`): exactly one call, outside its tests.
        const CHOKE_POINT: &str = "src-tauri/src/chatgpt_fence.rs";
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let needle = ["Bearer", "::new("].concat();
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                let name = e.file_name();
                if name == "target" || name == "node_modules" || name == ".git" {
                    continue;
                }
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        for d in ["crates", "src-tauri/src", "remote/src-tauri/src"] {
            walk(&root.join(d), &mut files);
        }
        assert!(files.iter().any(|f| f.ends_with("chatgpt.rs")), "walk found nothing");
        for f in files {
            let rel = f.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            let rel = rel.trim_start_matches("../").to_owned();
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            if rel.ends_with(CHOKE_POINT) {
                let prod = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                assert_eq!(prod.matches(&needle).count(), 1, "{rel}: exactly one Bearer::new, in chatgpt_bearer");
                assert_eq!(text.matches(&needle).count(), 1, "{rel}: its tests never build one");
            } else if ALLOWED.iter().any(|a| rel.ends_with(a)) {
                // The module's own non-test code never builds one.
                let prod = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                assert!(!prod.contains(&needle), "{rel}: non-test Bearer::new call");
            } else {
                assert!(!text.contains(&needle), "{rel}: unexpected Bearer::new call site");
            }
        }
    }
}
