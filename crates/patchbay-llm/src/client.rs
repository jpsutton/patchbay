//! The HTTP client: request, retry, idle timeout, cancellation.

use std::time::Duration;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::diag;
use crate::sse::Sse;
use crate::types::*;
use crate::wire;

/// Everything about the endpoint and the sampling parameters; the conversation is the [`Request`].
#[derive(Clone)]
pub struct Config {
    pub format: WireFormat,
    pub base_url: String,
    pub model: String,
    pub key: Option<String>,
    pub auth: AuthScheme,
    pub extra_headers: Vec<(String, String)>,
    /// Query parameters added to every request URL (Azure OpenAI's `api-version`, a gateway's key).
    pub extra_query: Vec<(String, String)>,
    /// Headers that carry the request's `cache_key` (the session id), for endpoints that group
    /// a conversation's requests by header (Grok's `x-grok-conv-id`, `x-grok-session-id`).
    pub session_headers: Vec<String>,
    /// When a request has no `cache_key`, generate a fallback session id anyway. Needed by
    /// OpenCode Go, which requires `x-opencode-session` on every request; other headers (ChatGPT's
    /// session-id, Grok's) are only sent when the request actually has a cache key.
    pub fallback_session_id: bool,
    /// A header that carries a fresh id on every attempt (Grok's `x-grok-req-id`).
    pub request_id_header: Option<String>,
    /// Use Google's internal Cloud Code `v1internal` envelope for Gemini requests.
    pub cloud_code: bool,
    /// Optional Workspace project required by Cloud Code, cached per Antigravity login.
    pub cloud_code_project: Option<String>,
    /// Stable local login identity used only as the in-memory project-cache key.
    pub cloud_code_login_id: Option<String>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub effort: Option<Effort>,
    pub summary: Option<Summary>,
    /// Chat Completions: send earlier turns' reasoning back as `reasoning_content`, so models
    /// with interleaved thinking (Qwen3.x, DeepSeek, GLM) keep it across tool calls. Other
    /// formats ignore it; they always return reasoning the way their API requires.
    pub send_reasoning: bool,
    /// Cap on thinking tokens, sent as `reasoning_budget_tokens` by the Chat Completions and
    /// Responses formats to servers other than OpenAI's (Gufo, llama.cpp). Others ignore it.
    pub reasoning_budget: Option<u32>,
    /// Fields merged into the request body after Patchbay builds it (`top_k`, `min_p`,
    /// `chat_template_kwargs`...). An object merges one level deep into Patchbay's object.
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    /// Send the request's `cache_key` as `prompt_cache_key` (Chat Completions, Responses).
    pub send_cache_key: bool,
    /// Nonsecret provider identity for cloud concurrency. Local servers ignore this scope.
    /// Callers using cloud accounts must set this; None is a shared unscoped library bucket.
    pub concurrency_scope: Option<String>,
    /// Concurrency hint within the local server or cloud provider scope. The lowest limit wins,
    /// including clients with no limit of their own.
    pub max_concurrent: Option<u32>,
    /// Retries after the first attempt, for failures before any output arrived.
    pub max_retries: u32,
    /// Give up when the stream is silent this long, once it has started.
    pub idle_timeout: Duration,
    /// Give up when the server has sent nothing this long after the request: the response headers
    /// and the first chunk. A local server prefilling a long prompt can be silent for minutes.
    pub first_byte_timeout: Duration,
    /// How long Anthropic keeps this request's cache entries. Other formats ignore it.
    pub cache_ttl: CacheTtl,
}

/// Never prints a secret: the key, header values and query values show only that they are set.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn names(l: &[(String, String)]) -> Vec<&str> {
            l.iter().map(|(n, _)| n.as_str()).collect()
        }
        f.debug_struct("Config")
            .field("format", &self.format)
            .field("base_url", &diag::url_for_errors(&self.base_url))
            .field("model", &self.model)
            .field("key", &self.key.as_ref().map(|_| "<redacted>"))
            .field("auth", &self.auth)
            .field("extra_headers", &names(&self.extra_headers))
            .field("extra_query", &names(&self.extra_query))
            .field("session_headers", &self.session_headers)
            .field("request_id_header", &self.request_id_header)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("max_retries", &self.max_retries)
            .field("idle_timeout", &self.idle_timeout)
            .field("first_byte_timeout", &self.first_byte_timeout)
            .field("max_concurrent", &self.max_concurrent)
            .finish_non_exhaustive()
    }
}

impl Config {
    pub fn new(format: WireFormat, base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Config {
            format,
            base_url: base_url.into().trim().trim_end_matches('/').to_owned(),
            model: model.into(),
            key: None,
            auth: match format {
                WireFormat::Anthropic => AuthScheme::XApiKey,
                WireFormat::Gemini => AuthScheme::GoogApiKey,
                _ => AuthScheme::Bearer,
            },
            extra_headers: Vec::new(),
            extra_query: Vec::new(),
            session_headers: Vec::new(),
            fallback_session_id: false,
            request_id_header: None,
            cloud_code: false,
            cloud_code_project: None,
            cloud_code_login_id: None,
            max_output_tokens: None,
            temperature: None,
            top_p: None,
            effort: None,
            summary: None,
            send_reasoning: true,
            reasoning_budget: None,
            extra_body: None,
            send_cache_key: true,
            concurrency_scope: None,
            max_concurrent: None,
            max_retries: 2,
            idle_timeout: Duration::from_secs(180),
            first_byte_timeout: Duration::from_secs(180),
            cache_ttl: CacheTtl::Default,
        }
    }

    /// Whether `base_url` points at this machine or a private network: a local model server,
    /// which may take minutes to prefill a long prompt before it sends anything.
    pub fn is_local(&self) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.base_url) else { return false };
        let Some(host) = url.host_str() else { return false };
        // An IPv6 host comes back in brackets.
        let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        match host.parse::<std::net::IpAddr>() {
            // 100.64.0.0/10 is carrier-grade NAT, which Tailscale uses for its addresses.
            Ok(std::net::IpAddr::V4(ip)) => {
                ip.is_loopback() || ip.is_private() || ip.is_link_local() || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xc0) == 64)
            }
            // fc00::/7 is the unique local range.
            Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
            Err(_) => {
                // A bare name (`http://gufo:8080`) resolves on the local network only.
                !host.contains('.')
                    || [".localhost", ".local", ".lan", ".internal", ".home.arpa", ".ts.net"].iter().any(|s| host.ends_with(s))
            }
        }
    }

    /// Seconds the prompt cache lives after its last use, for the wire format that lets the
    /// client know it (Anthropic). `None`: the endpoint decides, so there is nothing to count down.
    pub fn cache_ttl_secs(&self) -> Option<u64> {
        (self.format == WireFormat::Anthropic).then(|| self.cache_ttl.secs())
    }
}

/// The Google token goes only to `https://*.googleapis.com`: `base_url` syncs over the mesh and a
/// peer or a typo could otherwise send every node's login token anywhere, over http too. The one
/// check every place that attaches that token passes through (pb-20261117-10).
pub fn require_google_https(base_url: &str) -> Result<()> {
    // What is checked is what is sent, so nothing a parser would quietly normalize is let through:
    // surrounding whitespace, a backslash (some parsers read it as a slash), userinfo, and a query
    // or fragment (a token or key could ride in one, and it would reach logs and error text).
    // `Url` takes the host after any `user@`, so `https://x.googleapis.com@evil.example` is evil.example.
    let ok = base_url == base_url.trim()
        && !base_url.contains('\\')
        && reqwest::Url::parse(base_url).is_ok_and(|u| {
            u.scheme() == "https"
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
                && u.host_str().is_some_and(|h| h.ends_with(".googleapis.com"))
        });
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            "Antigravity login refused: its base URL must be https on a *.googleapis.com host, so the Google token is never sent anywhere else. Fix the provider's base URL.",
        ))
    }
}

/// The session id that goes under `cfg.session_headers`. When a request has no `cache_key` and
/// the endpoint requires a session header (OpenCode Go), generate a fallback once per request.
fn session_id(cfg: &Config, cache_key: Option<&str>) -> Option<String> {
    cache_key
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| (cfg.fallback_session_id && !cfg.session_headers.is_empty()).then(request_id))
}

/// The headers that differ per request: the session id under each of `cfg.session_headers`
/// (when the request has one), and a fresh id under `cfg.request_id_header`. A header the user
/// already supplied in `cfg.extra_headers` (in any case) is left to the user's value.
fn request_headers(cfg: &Config, session: Option<&str>) -> Vec<(String, String)> {
    let user_supplied = |name: &str| cfg.extra_headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
    let mut out = Vec::new();
    if let Some(s) = session.filter(|s| !s.is_empty()) {
        for name in &cfg.session_headers {
            if !user_supplied(name) {
                out.push((name.clone(), s.to_owned()));
            }
        }
    }
    if let Some(name) = &cfg.request_id_header {
        if !user_supplied(name) {
            out.push((name.clone(), request_id()));
        }
    }
    out
}

/// The complete list of request-specific headers Patchbay adds on top of the content-type,
/// accept and auth headers: wire defaults, the user's extras, then Patchbay's generated headers.
/// Header names are case-insensitive, so only the first value for each name is kept, and a
/// user-supplied header wins over a generated one of the same name.
fn outgoing_headers(cfg: &Config, session: Option<&str>, drop_binding: bool) -> Vec<(String, String)> {
    let user_supplied = |name: &str| cfg.extra_headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
    let mut headers: Vec<(String, String)> = wire::default_headers(cfg)
        .into_iter()
        .filter(|(name, _)| !user_supplied(name))
        .collect();
    headers.extend(cfg.extra_headers.iter().cloned());
    headers.extend(request_headers(cfg, session));
    if drop_binding {
        wire::anthropic::add_binding_beta(&mut headers);
    }
    let mut seen = std::collections::HashSet::new();
    headers.retain(|(name, _)| seen.insert(name.to_ascii_lowercase()));
    headers
}

/// A random id in UUID layout. It needs no uniqueness guarantee beyond "different each time", so
/// it draws on the standard library's per-process random hasher keys instead of a new dependency.
pub(crate) fn request_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let word = || std::collections::hash_map::RandomState::new().build_hasher().finish();
    let (a, b) = (word(), word());
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (a >> 32) as u32,
        (a >> 16) as u16,
        a & 0xfff,
        ((b >> 48) as u16 & 0x3fff) | 0x8000,
        b & 0xffff_ffff_ffff,
    )
}

/// How long the server wants us to wait, in milliseconds, from whatever it told us.
///
/// The `Retry-After` header first (seconds, or an HTTP date). Then the body: providers name a
/// reset time in their own shape, and a 429 body often says more than the header does, e.g.
/// `{"error":{"code":"rate_limit","reset_at":...}}`, `{"retry_after_ms":...}`, or Gemini's
/// `RetryInfo` detail `{"retryDelay":"12s"}`. Last, a "try again in 12.5s" / "reset in 30 seconds"
/// phrase in the error text. Zero hints are dropped: they mean "no idea", not "now".
fn retry_hint(headers: &reqwest::header::HeaderMap, body: &str, message: &str) -> Option<u64> {
    if let Some(ms) = stated_wait(headers, body) {
        return Some(ms);
    }
    // Last resort: a number in the message, when the message talks about retrying or a reset.
    let lower = message.to_ascii_lowercase();
    if !(lower.contains("retry") || lower.contains("reset") || lower.contains("try again")) {
        return None;
    }
    let secs = message
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter_map(|w| w.parse::<f64>().ok())
        .next();
    secs.filter(|s| *s > 0.0).map(|s| (s * 1000.0) as u64)
}

/// The wait in milliseconds the response states in a header or a field of its own, never one guessed
/// from its text.
fn stated_wait(headers: &reqwest::header::HeaderMap, body: &str) -> Option<u64> {
    let header = headers.get("retry-after").and_then(|v| v.to_str().ok());
    let from_header = header.and_then(|v| {
        if let Ok(s) = v.trim().parse::<u64>() {
            return Some(s);
        }
        // The header may be an HTTP date instead of a number of seconds.
        let when = http_date_epoch(v)?;
        let now = unix_now_secs();
        when.checked_sub(now)
    });
    if let Some(s) = from_header.filter(|s| *s > 0) {
        return Some(s.saturating_mul(1000));
    }
    body_wait(&serde_json::from_str(body).ok()?)
}

/// The wait in milliseconds a body names: any key whose name says "retry after" or "reset", at any
/// nesting depth, since provider shapes differ.
pub(crate) fn body_wait(body: &serde_json::Value) -> Option<u64> {
    let mut found = None;
    walk(body, &mut |value| {
        if found.is_some() {
            return;
        }
        let Some(obj) = value.as_object() else { return };
        for (k, v) in obj {
            let k = k.to_ascii_lowercase();
            let n = v.as_u64().or_else(|| v.as_f64().map(|f| f as u64));
            let wait = if k.contains("retry_after_ms")
                || (k.ends_with("_ms") && (k.contains("reset_after") || k.contains("reset_in")))
            {
                n.or_else(|| v.as_str().and_then(duration_string_ms))
            } else if k.contains("retry_after") || k.contains("retrydelay") || k.contains("reset_after") {
                // A number is seconds. Gemini writes a protobuf duration, `"12s"`.
                n.map(|s| s.saturating_mul(1000))
                    .or_else(|| v.as_str().and_then(duration_string_ms))
            } else if k.contains("reset") && (k.contains("at") || k.contains("in")) {
                // Epoch seconds, epoch ms or a plain duration: only a timestamp is that large.
                let now = unix_now_secs();
                n.map(|n| {
                    if n > 1_000_000_000_000 {
                        n.saturating_sub(now * 1000)
                    } else if n > 1_000_000_000 {
                        n.saturating_sub(now).saturating_mul(1000)
                    } else {
                        n.saturating_mul(1000)
                    }
                })
            } else {
                None
            };
            if let Some(ms) = wait.filter(|ms| *ms > 0) {
                found = Some(ms);
            }
        }
    });
    found
}

/// The longest wait taken for a limit's reset: a monthly window. A longer one is a bad value.
const MAX_RESET_MS: u64 = 31 * 24 * 3600 * 1000;

/// The epoch second at which a wait of `ms` stated just now is over, or `None` for a wait that is not
/// a believable reset.
pub(crate) fn reset_time(ms: u64) -> Option<u64> {
    (1..=MAX_RESET_MS).contains(&ms).then(|| unix_now_secs() + ms.div_ceil(1000))
}

/// `"12s"`, `"12.5s"`, `"500ms"`. Anything else is not a duration.
fn duration_string_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, millis) = if let Some(n) = s.strip_suffix("ms") {
        (n, true)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, false)
    } else {
        return None;
    };
    let n: f64 = num.trim().parse().ok()?;
    if n <= 0.0 {
        return None;
    }
    Some(if millis { n as u64 } else { (n * 1000.0) as u64 })
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Visit every value of the JSON tree, depth first.
fn walk(v: &serde_json::Value, f: &mut impl FnMut(&serde_json::Value)) {
    f(v);
    match v {
        serde_json::Value::Object(o) => o.values().for_each(|c| walk(c, f)),
        serde_json::Value::Array(a) => a.iter().for_each(|c| walk(c, f)),
        _ => {}
    }
}

/// Seconds since the epoch for an IMF-fixdate ("Sun, 06 Nov 1994 08:49:37 GMT"), the date form
/// `Retry-After` allows. No date crate here, so the arithmetic is spelled out.
fn http_date_epoch(s: &str) -> Option<u64> {
    fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        // `doy` is a day count (`u32`). The year terms are `i64`.
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + i64::from(doy);
        era * 146_097 + doe - 719_468
    }
    let s = s.trim();
    // "Sun, 06 Nov 1994 08:49:37 GMT": the weekday and the zone are not needed. The weekday may be
    // missing, so the day is the first plain number.
    let mut words = s.split_whitespace();
    let first = words.next()?;
    let d: u32 = match first.parse() {
        Ok(d) => d,
        Err(_) => words.next()?.parse().ok()?,
    };
    if !(1..=31).contains(&d) {
        return None;
    }
    let mon = match words.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let y: i64 = words.next()?.parse().ok()?;
    let mut hms = words.next()?.split(':').filter_map(|n| n.parse::<i64>().ok());
    let (h, m, sec) = (hms.next()?, hms.next().unwrap_or(0), hms.next().unwrap_or(0));
    let days = days_from_civil(y, mon, d);
    u64::try_from(days * 86_400 + h * 3600 + m * 60 + sec).ok()
}

/// How long to wait before retry `attempt` (1-based), for an error with status `status`.
///
/// A hint from the server wins over the guess: the `Retry-After` header, or a reset time in the body
/// (`retry_after_ms`, `retryDelay`, `reset_at`...). On a 429 the window it names is the real one,
/// while a guess may land inside it and burn a retry.
///
/// Without a hint: exponential from a floor. A rate limit is a per-minute window, so a 1s first try
/// is always wasted: a 429 starts at 30s and doubles to a 60s cap (30s, 60s), which outlasts one
/// window even with two retries. Other errors start at 1s and cap at 20s.
/// Every wait is capped, so a bad header cannot stall the turn for long.
fn backoff(attempt: u32, status: Option<u16>, hint: Option<u64>) -> Duration {
    if let Some(ms) = hint {
        return Duration::from_millis(ms.min(60_000));
    }
    let (floor, cap) = if status == Some(429) { (30_000u64, 60_000u64) } else { (1_000, 20_000) };
    Duration::from_millis((floor << (attempt - 1)).min(cap))
}

/// Capacity identity, not a request URL: scheme, lowercase host, explicit/default port, and
/// case-sensitive path with trailing slashes removed. Credentials, query and fragment do not
/// create more capacity. DNS aliases are deliberately not resolved or merged.
pub fn normalized_server(base_url: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(base_url.trim())
        && let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default())
    {
        return format!("{}://{}:{}{}", url.scheme(), host.to_ascii_lowercase(), port, url.path().trim_end_matches('/'));
    }
    // Invalid URLs are still refused by the HTTP client; normalization grants no destination access.
    base_url.trim().trim_end_matches('/').to_owned()
}

/// One counting semaphore per normalized server. Unlimited requests also acquire a guard, so
/// introducing a limit cannot overlook calls that were already in flight. A stricter limit
/// never cancels admitted calls; it stops new admissions until those calls drain below the cap.
#[derive(Default)]
struct RequestSlots {
    state: Mutex<SlotState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct SlotState {
    active: usize,
    next_id: u64,
    limits: BTreeMap<u64, Option<u32>>,
}

impl RequestSlots {
    fn register(self: &Arc<Self>, limit: Option<u32>) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.next_id;
        state.next_id += 1;
        state.limits.insert(id, limit.filter(|n| *n > 0));
        id
    }

    async fn acquire(self: &Arc<Self>, cancel: &CancellationToken) -> Result<RequestSlot> {
        loop {
            // Register the wakeup before checking capacity, so a release cannot be lost between
            // the check and the await. notify_waiters wakes all to recheck the current minimum.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let limit = state.limits.values().filter_map(|n| *n).min();
                if limit.is_none_or(|n| state.active < n as usize) {
                    state.active += 1;
                    return Ok(RequestSlot(self.clone()));
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::cancelled()),
                _ = changed => {}
            }
        }
    }
}

struct RequestSlot(Arc<RequestSlots>);

impl Drop for RequestSlot {
    fn drop(&mut self) {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner()).active -= 1;
        self.0.changed.notify_waiters();
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SlotKey {
    server: String,
    provider: Option<String>,
}

impl SlotKey {
    fn new(config: &Config) -> Self {
        Self {
            server: normalized_server(&config.base_url),
            provider: if config.is_local() { None } else { config.concurrency_scope.clone() },
        }
    }
}

fn request_slots(key: &SlotKey) -> Arc<RequestSlots> {
    type Slots = BTreeMap<SlotKey, Weak<RequestSlots>>;
    static SLOTS: OnceLock<Mutex<Slots>> = OnceLock::new();
    let mut map = SLOTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, slots| slots.strong_count() > 0);
    if let Some(slots) = map.get(key).and_then(Weak::upgrade) {
        return slots;
    }
    let slots = Arc::new(RequestSlots::default());
    map.insert(key.clone(), Arc::downgrade(&slots));
    slots
}

/// A live client's contribution, removed when that client goes away. This allows a raised or
/// removed model limit to recover capacity instead of leaving a permanent process-low watermark.
struct SlotRegistration {
    key: SlotKey,
    slots: Arc<RequestSlots>,
    id: u64,
}

impl SlotRegistration {
    fn new(config: &Config) -> Self {
        let key = SlotKey::new(config);
        let slots = request_slots(&key);
        let id = slots.register(config.max_concurrent);
        Self { key, slots, id }
    }

    fn sync(&mut self, config: &Config) -> Arc<RequestSlots> {
        if self.key != SlotKey::new(config) {
            *self = Self::new(config);
        } else {
            self.slots.state.lock().unwrap_or_else(|e| e.into_inner()).limits
                .insert(self.id, config.max_concurrent.filter(|n| *n > 0));
            self.slots.changed.notify_waiters();
        }
        self.slots.clone()
    }
}

impl Drop for SlotRegistration {
    fn drop(&mut self) {
        self.slots.state.lock().unwrap_or_else(|e| e.into_inner()).limits.remove(&self.id);
        self.slots.changed.notify_waiters();
    }
}

pub struct Client {
    pub(crate) http: reqwest::Client,
    pub config: Config,
    slots: Mutex<SlotRegistration>,
    /// Set only by `ChatgptClient`: the pinned origin, the ChatGPT-plan body and the strict stream parser.
    pub(crate) profile: Option<crate::chatgpt::Profile>,
}

impl Clone for Client {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            config: self.config.clone(),
            slots: Mutex::new(SlotRegistration::new(&self.config)),
            profile: self.profile.clone(),
        }
    }
}

impl Client {
    pub fn new(config: Config) -> Self {
        let builder = reqwest::Client::builder();
        // Fixture servers are on 127.0.0.1: no system proxy in tests.
        #[cfg(test)]
        let builder = builder.no_proxy();
        let http = builder
            .connect_timeout(Duration::from_secs(30))
            // A redirect would carry the key (and any Google token) to wherever the server says.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("patchbay/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client");
        let slots = Mutex::new(SlotRegistration::new(&config));
        Client { http, config, slots, profile: None }
    }

    /// One reply, streamed through `on_event`. Failures before the first output are retried.
    pub async fn complete(
        &self,
        req: &Request,
        cancel: &CancellationToken,
        on_event: impl FnMut(Event) + Send,
    ) -> Result<Response> {
        self.complete_with(None, req, cancel, on_event).await
    }

    /// [`Client::complete`] with the credential given per call instead of read from `config.key`.
    pub(crate) async fn complete_with(
        &self,
        key: Option<&str>,
        req: &Request,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(Event) + Send,
    ) -> Result<Response> {
        let cfg = &self.config;
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner()).sync(cfg);
        // Generate a fallback session id once so retries of this request share it.
        let session = session_id(cfg, req.cache_key.as_deref());
        let (mut body, url) = match &self.profile {
            Some(p) => (crate::chatgpt::body(cfg, req)?, p.url(crate::chatgpt::RESPONSES_PATH)),
            None => (wire::body(cfg, req), wire::url(cfg)),
        };
        let mut attempt = 0u32;
        let mut project_fallback_attempted = false;
        let mut drop_binding = false;
        loop {
            let mut emitted = false;
            // The slot is held for one attempt only, so a request waiting out a backoff blocks no one.
            let result = {
                let _slot = slots.acquire(cancel).await?;
                self.attempt(key, &url, &body, session.as_deref(), drop_binding, cancel, &mut emitted, &mut on_event).await
            };
            match result {
                Ok(resp) => return Ok(resp),
                Err(e) if e.cancelled => return Err(e),
                Err(e)
                    if cfg.cloud_code
                        && cfg.cloud_code_project.as_deref().is_none_or(str::is_empty)
                        && !project_fallback_attempted
                        && e.hints.project_required =>
                {
                    project_fallback_attempted = true;
                    let Some(project) = self.load_code_assist_project().await? else {
                        return Err(e);
                    };
                    body["project"] = serde_json::Value::String(project);
                    continue;
                }
                // Some Anthropic models refuse adaptive thinking; ask again with a token budget.
                Err(e)
                    if cfg.format == WireFormat::Anthropic
                        && e.hints.adaptive_refused
                        && !emitted
                        && wire::anthropic::downgrade_thinking(&mut body) =>
                {
                    continue;
                }
                // Signed thinking no longer matches its prefix: once, never on a first attempt, drop it.
                Err(e) if cfg.format == WireFormat::Anthropic && e.hints.prefix_mismatch && !drop_binding && !emitted => {
                    drop_binding = true;
                    wire::anthropic::drop_mismatched_thinking(&mut body);
                    continue;
                }
                Err(e) if e.retryable && !emitted && attempt < cfg.max_retries => {
                    attempt += 1;
                    on_event(Event::Retrying {
                        attempt,
                        max: cfg.max_retries,
                        reason: e.to_string(),
                    });
                    let wait = backoff(attempt, e.status, e.retry_after);
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(Error::cancelled()),
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The visible text of one reply; reasoning is dropped.
    pub async fn complete_text(&self, req: &Request, cancel: &CancellationToken) -> Result<String> {
        Ok(self.complete(req, cancel, |_| {}).await?.message.text())
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt(
        &self,
        key: Option<&str>,
        url: &str,
        body: &serde_json::Value,
        session: Option<&str>,
        drop_binding: bool,
        cancel: &CancellationToken,
        emitted: &mut bool,
        on_event: &mut (impl FnMut(Event) + Send),
    ) -> Result<Response> {
        let cfg = &self.config;
        let key = key.or(cfg.key.as_deref());
        if cfg.cloud_code && key.is_some_and(|k| !k.is_empty()) {
            require_google_https(&cfg.base_url)?;
        }
        // The parsed URL is checked before the bearer is attached to anything.
        if let Some(p) = &self.profile {
            crate::chatgpt::check(url, &p.origin)?;
        }
        let mut rb = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .json(body);
        if !cfg.extra_query.is_empty() {
            rb = rb.query(&cfg.extra_query);
        }
        if let Some(k) = key.filter(|k| !k.is_empty()) {
            rb = match cfg.auth {
                AuthScheme::Bearer => rb.bearer_auth(k),
                AuthScheme::XApiKey => rb.header("x-api-key", k),
                AuthScheme::GoogApiKey => rb.header("x-goog-api-key", k),
            };
        }
        let headers = outgoing_headers(cfg, session, drop_binding);
        for (k, v) in &headers {
            rb = rb.header(k, v);
        }
        // Until the first chunk the server may still be reading the prompt: `first_byte_timeout`
        // covers the headers and that chunk together. After it, each gap gets `idle_timeout`.
        let started = std::time::Instant::now();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::cancelled()),
            // The connect timeout covers the handshake only; a server that takes the request and
            // never answers would otherwise hold the call open for good.
            r = tokio::time::timeout(cfg.first_byte_timeout, rb.send()) => match r {
                Err(_) => return Err(Error {
                    message: format!("no response for {}s", cfg.first_byte_timeout.as_secs()),
                    status: None,
                    code: None,
                    retryable: true,
                    cancelled: false,
                    retry_after: None, hints: Hints::default(),
                }),
                // `without_url`: reqwest prints the full URL, and the query may hold a secret. The
                // host and path (no query) are put back, so the message still says where it failed.
                Ok(r) => r.map_err(|e| {
                    let retryable = e.is_connect() || e.is_timeout() || e.is_request();
                    let target = url.split('?').next().unwrap_or(url);
                    Error {
                        message: format!("request failed: {} (POST {target})", diag::chain(&e.without_url())),
                        status: None,
                        code: None,
                        retryable,
                        cancelled: false,
                        retry_after: None, hints: Hints::default(),
                    }
                })?,
            },
        };
        let status = resp.status();
        if status.is_redirection() {
            return Err(Error::new(format!("the server answered a redirect (HTTP {}); Patchbay does not follow redirects with credentials", status.as_u16())));
        }
        if !status.is_success() {
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            // `raw` is the server's own text: read for classification and the retry hint, never kept.
            let (code, raw) = wire::error_details(&text);
            let hint = retry_hint(&headers, &text, &raw);
            // Taken now, while the wait counts from this response. Only a stated time: the retry wait may be
            // a guess from the text, this one is shown and acted on.
            let resets_at = stated_wait(&headers, &text).and_then(reset_time);
            let mut e = if self.profile.is_some() {
                crate::chatgpt::error_from(status.as_u16(), &text, key.unwrap_or(""), crate::errbody::debug())
            } else {
                Error::from_answer(status.as_u16(), code.as_deref(), &raw, &text, resets_at.is_some(), crate::errbody::debug())
            };
            // Carried on the error instead of slept here: only `complete` knows whether the call is
            // retried at all, and it can be cancelled while it waits.
            e.retry_after = hint.filter(|_| e.retryable);
            e.hints.resets_at = resets_at.filter(|_| !e.hints.billing);
            return Err(e);
        }

        let plan = PlanUsage::from_headers(|name| resp.headers().get(name).and_then(|v| v.to_str().ok()));
        let mut parser: Box<dyn wire::Parser> = if self.profile.is_some() {
            crate::chatgpt::parser(key.unwrap_or(""), crate::wire::responses::UsageLog::from_body(body))
        } else {
            wire::parser(cfg)
        };
        let mut sse = Sse::default();
        let mut watch = if self.profile.is_some() { diag::Stream::inert() } else { diag::Stream::new(url, &resp) };
        let mut stream = resp.bytes_stream();
        // The unfinished event of a ChatGPT-plan stream could echo the bearer: never shown.
        let pending = |s: &Sse| if self.profile.is_some() { String::new() } else { s.pending() };
        let mut events = Vec::new();
        let mut got_chunk = false;
        loop {
            let wait = if got_chunk {
                cfg.idle_timeout
            } else {
                cfg.first_byte_timeout.saturating_sub(started.elapsed()).max(Duration::from_secs(1))
            };
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(Error::cancelled()),
                c = tokio::time::timeout(wait, stream.next()) => match c {
                    Err(_) => return Err(Error {
                        message: watch.failure(&format!("no data for {}s", wait.as_secs()), &pending(&sse)),
                        status: None,
                        code: None,
                        retryable: true,
                        cancelled: false,
                        retry_after: None, hints: Hints::default(),
                    }),
                    Ok(c) => c,
                },
            };
            let (sse_events, ended) = match chunk {
                Some(Ok(bytes)) => {
                    got_chunk = true;
                    // A ChatGPT-plan stream is never captured to disk: the server could echo the bearer.
                    if self.profile.is_none() {
                        watch.chunk(&bytes);
                    }
                    (sse.push(&bytes), false)
                }
                Some(Err(e)) => {
                    return Err(Error {
                        message: watch.failure(&format!("stream error: {}", diag::chain(&e.without_url())), &pending(&sse)),
                        status: None,
                        code: None,
                        retryable: true,
                        cancelled: false,
                        retry_after: None, hints: Hints::default(),
                    });
                }
                None => (sse.flush().into_iter().collect::<Vec<_>>(), true),
            };
            for ev in sse_events {
                if ev.data.trim() == "[DONE]" {
                    continue;
                }
                if let Err(e) = parser.event(ev.name.as_deref(), &ev.data, &mut events) {
                    watch.keep(&e.message);
                    return Err(e);
                }
                for e in events.drain(..) {
                    *emitted = true;
                    on_event(e);
                }
            }
            if ended {
                break;
            }
        }
        let mut response = match parser.finish() {
            Ok(r) => r,
            Err(e) => {
                watch.keep(&e.message);
                return Err(e);
            }
        };
        response.plan = plan;
        for part in &response.message.parts {
            if let Part::ToolCall(c) = part {
                on_event(Event::ToolCall(c.clone()));
            }
        }
        Ok(response)
    }

    async fn load_code_assist_project(&self) -> Result<Option<String>> {
        let cfg = &self.config;
        if let Some(login) = cfg.cloud_code_login_id.as_deref()
            && let Some(project) = cloud_code_project_cache().lock().unwrap_or_else(|e| e.into_inner()).get(login).cloned()
        {
            return Ok(Some(project));
        }
        require_google_https(&cfg.base_url)?;
        let url = format!("{}/v1internal:loadCodeAssist", cfg.base_url.trim_end_matches('/'));
        let metadata = serde_json::json!({
            "ideType": "ANTIGRAVITY",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI"
        });
        let mut request = self
            .http
            .post(&url)
            .header("content-type", "application/json")
            .json(&serde_json::json!({"metadata": metadata}));
        if let Some(token) = cfg.key.as_deref().filter(|s| !s.is_empty()) {
            request = request.bearer_auth(token);
        }
        for (name, value) in &cfg.extra_headers {
            request = request.header(name, value);
        }
        let response = request
            .send()
            .await
            .map_err(|e| Error::new(format!("loadCodeAssist request failed: {}", e.without_url())))?;
        if response.status().is_redirection() {
            return Err(Error::new(format!("loadCodeAssist answered a redirect (HTTP {}); Patchbay does not follow redirects with a login token", response.status().as_u16())));
        }
        if !response.status().is_success() {
            return Ok(None);
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| Error::new(format!("parse loadCodeAssist response: {}", e.without_url())))?;
        let project = value
            .pointer("/cloudaicompanionProject/id")
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("cloudaicompanionProject").and_then(serde_json::Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let (Some(login), Some(project)) = (cfg.cloud_code_login_id.as_deref(), project.as_ref()) {
            cloud_code_project_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(login.to_owned(), project.clone());
        }
        Ok(project)
    }
}

fn cloud_code_project_cache() -> &'static Mutex<BTreeMap<String, String>> {
    static PROJECTS: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    PROJECTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_servers_are_told_apart_from_hosted_ones() {
        let local = |u: &str| Config::new(WireFormat::ChatCompletions, u, "m").is_local();
        for u in [
            "http://localhost:8080/v1",
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
            "http://192.168.1.20:8080/v1",
            "http://10.0.0.5/v1",
            "http://100.101.102.103:8080/v1",
            "http://gufo:8080/v1",
            "http://gufo.local:8080/v1",
            "http://box.tail1234.ts.net/v1",
        ] {
            assert!(local(u), "{u}");
        }
        for u in ["https://api.openai.com/v1", "https://openrouter.ai/api/v1", "http://8.8.8.8/v1", "not a url"] {
            assert!(!local(u), "{u}");
        }
    }

    fn limited_client(base: &str, limit: Option<u32>) -> Client {
        let mut config = Config::new(WireFormat::ChatCompletions, base, "mock");
        config.max_concurrent = limit;
        config.max_retries = 0;
        Client::new(config)
    }

    fn slots(client: &Client) -> Arc<RequestSlots> {
        client.slots.lock().unwrap().sync(&client.config)
    }

    #[tokio::test]
    async fn server_limits_normalize_equivalent_urls_and_keep_other_servers_independent() {
        let a_client = limited_client("HTTP://SLOTS-NORMALIZED.TEST:80/v1/", Some(1));
        let b_client = limited_client("http://slots-normalized.test/v1", Some(2));
        let unlimited_client = limited_client("http://slots-normalized.test:80/v1///", None);
        let (a, b, unlimited) = (slots(&a_client), slots(&b_client), slots(&unlimited_client));
        assert!(Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&a, &unlimited), "equivalent server URLs must share capacity");
        let cancel = CancellationToken::new();
        let held = a.acquire(&cancel).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(25), unlimited.acquire(&cancel)).await.is_err());
        for base in ["https://slots-normalized.test/v1", "http://slots-normalized.test:81/v1", "http://other.test/v1", "http://slots-normalized.test/V1"] {
            let other_client = limited_client(base, Some(1));
            let other = slots(&other_client);
            assert!(!Arc::ptr_eq(&a, &other), "{base}");
            let _independent = tokio::time::timeout(Duration::from_secs(1), other.acquire(&cancel)).await.unwrap().unwrap();
        }
        drop(held);
        assert!(tokio::time::timeout(Duration::from_secs(1), b.acquire(&cancel)).await.unwrap().is_ok());
        assert_eq!(normalized_server("HTTPS://slots-normalized.test:443/v1/?q=one#fragment"), "https://slots-normalized.test:443/v1");
        assert_eq!(normalized_server("https://user:password@slots-normalized.test/v1?q=two"), "https://slots-normalized.test:443/v1");
        assert_eq!(normalized_server("http://[::1]/"), "http://[::1]:80");
    }

    /// Real requests exercise Client::complete, including the unlimited branch that used to
    /// bypass the limiter. A held server response keeps the first request observably in flight.
    #[tokio::test]
    async fn server_limits_one_and_two_and_unlimited_admit_only_one_http_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let arrived = arrived.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "request closed before headers");
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    let (release, released) = tokio::sync::oneshot::channel();
                    arrived.send(release).unwrap();
                    released.await.unwrap();
                    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        let local = |provider: &str, limit| {
            let mut client = limited_client(&base, limit);
            client.config.concurrency_scope = Some(provider.into());
            Arc::new(client)
        };
        let unlimited = local("local-unlimited", None);
        let two = local("local-two", Some(2));
        let one = local("local-one", Some(1));
        let start = |client: Arc<Client>| tokio::spawn(async move {
            client.complete_text(&Request::default(), &CancellationToken::new()).await
        });
        let first = start(two.clone());
        let release = tokio::time::timeout(Duration::from_secs(5), arrivals.recv()).await.unwrap().unwrap();
        let others = [start(two.clone()), start(unlimited.clone()), start(one.clone())];
        assert!(tokio::time::timeout(Duration::from_millis(50), arrivals.recv()).await.is_err(), "one server must admit only one request despite differing/unlimited model limits");
        release.send(()).unwrap();
        for _ in 0..others.len() {
            let release = tokio::time::timeout(Duration::from_secs(5), arrivals.recv()).await.unwrap().unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(25), arrivals.recv()).await.is_err(), "server cap must stay one until each response completes");
            release.send(()).unwrap();
        }
        assert_eq!(first.await.unwrap().unwrap(), "ok");
        for task in others { assert_eq!(task.await.unwrap().unwrap(), "ok"); }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn cloud_server_limits_isolate_providers_but_share_models_over_http() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://cloud-limits.test:{}/v1", addr.port());
        let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let arrived = arrived.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                        let mut chunk = [0; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        assert!(n > 0, "request closed before headers");
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    let (release, released) = tokio::sync::oneshot::channel();
                    arrived.send(release).unwrap();
                    released.await.unwrap();
                    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        let scoped = |provider: &str, limit| {
            let mut client = limited_client(&base, limit);
            client.config.concurrency_scope = Some(provider.into());
            // A public hostname exercises cloud classification without external network I/O.
            client.http = reqwest::Client::builder().no_proxy()
                .resolve("cloud-limits.test", addr)
                .redirect(reqwest::redirect::Policy::none()).build().unwrap();
            Arc::new(client)
        };
        let one = scoped("provider-a", Some(1));
        let unlimited = scoped("provider-a", None);
        let two = scoped("provider-b", Some(2));
        let start = |client: Arc<Client>| tokio::spawn(async move {
            client.complete_text(&Request::default(), &CancellationToken::new()).await
        });
        let first = start(one.clone());
        let release_a = tokio::time::timeout(Duration::from_secs(5), arrivals.recv()).await.unwrap().unwrap();
        let same_provider = start(unlimited.clone());
        assert!(tokio::time::timeout(Duration::from_millis(50), arrivals.recv()).await.is_err(), "same-provider unlimited model must share the minimum");
        let independent = start(two.clone());
        let release_b = tokio::time::timeout(Duration::from_secs(2), arrivals.recv()).await
            .expect("different cloud providers must admit independently").unwrap();
        release_b.send(()).unwrap();
        assert_eq!(independent.await.unwrap().unwrap(), "ok");
        assert!(tokio::time::timeout(Duration::from_millis(50), arrivals.recv()).await.is_err(), "another provider completing must not release provider-a capacity");
        release_a.send(()).unwrap();
        let release_next = tokio::time::timeout(Duration::from_secs(5), arrivals.recv()).await.unwrap().unwrap();
        release_next.send(()).unwrap();
        assert_eq!(first.await.unwrap().unwrap(), "ok");
        assert_eq!(same_provider.await.unwrap().unwrap(), "ok");
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn server_limits_drain_existing_unlimited_calls_and_release_on_cancel_and_drop() {
        let unlimited = limited_client("http://slots-drain.test/v1", None);
        let slots = slots(&unlimited);
        let cancel = CancellationToken::new();
        let first = slots.acquire(&cancel).await.unwrap();
        let second = slots.acquire(&cancel).await.unwrap();
        let limited = limited_client("http://slots-drain.test/v1", Some(1));
        let limited_clone = limited.clone();
        let pending = slots.acquire(&cancel);
        tokio::pin!(pending);
        assert!(tokio::time::timeout(Duration::from_millis(25), &mut pending).await.is_err());
        drop(first);
        assert!(tokio::time::timeout(Duration::from_millis(25), &mut pending).await.is_err(), "one admitted call still occupies the only slot");
        cancel.cancel();
        assert!(pending.await.err().expect("cancelled waiter must fail").cancelled);
        let next_cancel = CancellationToken::new();
        let pending = slots.acquire(&next_cancel);
        tokio::pin!(pending);
        assert!(tokio::time::timeout(Duration::from_millis(25), &mut pending).await.is_err());
        drop(limited);
        assert!(tokio::time::timeout(Duration::from_millis(25), &mut pending).await.is_err(), "the clone still contributes its limit");
        drop(limited_clone);
        let third = tokio::time::timeout(Duration::from_secs(1), pending).await.unwrap().unwrap();
        drop(second);
        drop(third);
        assert_eq!(slots.state.lock().unwrap().active, 0, "all admitted guards returned capacity");
    }

    #[test]
    fn config_debug_redacts_base_url_credentials() {
        for base in [
            "https://USERSECRET:PASSSECRET@example.test:8443/v1?key=QUERYSECRET#FRAGMENTSECRET",
            "http://us%40er:PASSSECRET@[::1]:8080/v1?key=QUERYSECRET#FRAGMENTSECRET",
            "not a URL QUERYSECRET",
        ] {
            let cfg = Config::new(WireFormat::ChatCompletions, base, "model");
            for shown in [format!("{cfg:?}"), format!("{cfg:#?}")] {
                for secret in ["USERSECRET", "PASSSECRET", "QUERYSECRET", "FRAGMENTSECRET", "us%40er"] {
                    assert!(!shown.contains(secret), "URL credential leaked into Config Debug");
                }
                assert!(shown.contains(&diag::url_for_errors(base)), "safe URL remains useful");
            }
            assert_eq!(cfg.base_url, base, "diagnostics must not rewrite request URL");
        }
    }

    /// A configured secret never shows in a `{:?}` of the config (a log line, a panic message).
    #[test]
    fn debug_output_hides_the_key_header_values_and_query_values() {
        let mut cfg = Config::new(WireFormat::ChatCompletions, "http://x/v1", "m");
        cfg.key = Some("SECRET-KEY-123".into());
        cfg.extra_headers = vec![("api-key".into(), "SECRET-HEADER-456".into())];
        cfg.extra_query = vec![("code".into(), "SECRET-QUERY-789".into()), ("api-version".into(), "2024-10-21".into())];
        let shown = format!("{cfg:?}");
        for secret in ["SECRET-KEY-123", "SECRET-HEADER-456", "SECRET-QUERY-789", "2024-10-21"] {
            assert!(!shown.contains(secret), "{secret} leaked into: {shown}");
        }
        for name in ["api-key", "code", "api-version"] {
            assert!(shown.contains(name), "{name} (a name, not a secret) should show: {shown}");
        }
    }

    /// The extra headers and query parameters reach the server: the request line carries the query
    /// (and keeps one already on the base URL's path), the headers carry the values.
    #[tokio::test]
    async fn extra_headers_and_query_parameters_reach_the_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let _ = sock.write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/openai/deployments/d"), "m");
        cfg.max_retries = 0;
        cfg.key = Some("the-key".into());
        cfg.extra_headers = vec![("api-key".into(), "azure-value".into())];
        cfg.extra_query = vec![("api-version".into(), "2024-10-21".into()), ("code".into(), "a b&c".into())];
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let _ = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await;
        let seen = server.await.unwrap();
        let first = seen.lines().next().unwrap();
        assert!(first.starts_with("POST /openai/deployments/d/chat/completions?"), "{first}");
        assert!(first.contains("api-version=2024-10-21"), "{first}");
        assert!(first.contains("code=a+b%26c") || first.contains("code=a%20b%26c"), "the value is URL-encoded: {first}");
        let lower = seen.to_ascii_lowercase();
        assert!(lower.contains("api-key: azure-value"), "{seen}");
        assert!(lower.contains("authorization: bearer the-key"), "{seen}");
    }

    /// reqwest prints the full URL in "error sending request", and the query may hold a secret.
    /// Every error string (the Retrying reason and the final message) must be URL-stripped, yet
    /// still say which host failed.
    #[tokio::test]
    async fn a_refused_connection_does_not_leak_query_values_into_error_text() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port() // dropped: nothing listens, the connect is refused
        };
        let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/openai/deployments/d"), "m");
        cfg.max_retries = 1;
        cfg.extra_query = vec![("code".into(), "SECRET-Q".into())];
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let reasons = std::sync::Mutex::new(Vec::<String>::new());
        let err = Client::new(cfg)
            .complete(&req, &CancellationToken::new(), |e| {
                if let Event::Retrying { reason, .. } = e {
                    reasons.lock().unwrap().push(reason);
                }
            })
            .await
            .unwrap_err();
        let reasons = reasons.into_inner().unwrap();
        assert_eq!(reasons.len(), 1, "one retry was reported: {reasons:?}");
        for text in reasons.iter().chain(std::iter::once(&err.message)) {
            assert!(!text.contains("SECRET-Q"), "query value leaked: {text}");
            assert!(!text.contains("code="), "query string leaked: {text}");
        }
        assert!(err.message.starts_with("request failed:"), "{}", err.message);
        let target = format!("(POST http://127.0.0.1:{port}/openai/deployments/d/chat/completions)");
        assert!(err.message.ends_with(&target), "still names the host and path: {}", err.message);
        assert!(err.message.contains("Connection refused") || err.message.contains("connect"), "and the cause: {}", err.message);
    }

    /// The same for a body that breaks after the headers: the stream error must not carry the URL.
    /// pb-20261203-17: a chat error's text never carries the server's body; overflow and `Retry-After`
    /// style hints are still read from it first.
    #[tokio::test]
    async fn an_error_body_never_reaches_the_error_text_but_overflow_and_retry_hints_still_work() {
        let _flag = crate::errbody::testing::debug_flag(false);
        use tokio::io::AsyncWriteExt;
        async fn answer(status: u16, body: &'static str) -> Error {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                read_test_request(&mut sock).await;
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
            });
            let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/v1"), "m");
            cfg.max_retries = 0;
            let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
            Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await.unwrap_err()
        }
        let shown = |e: &Error| format!("{e} {e:?}");

        let overflow = answer(400, r#"{"error":{"message":"bad key KSECRET-ECHOED: prompt is too long","code":"context_length_exceeded"}}"#).await;
        assert!(overflow.is_context_overflow(), "{overflow}");
        assert!(!shown(&overflow).contains("ECHOED"), "{}", shown(&overflow));

        let by_phrase = answer(400, r#"{"error":{"message":"KSECRET-ECHOED: maximum context length is 8192 tokens"}}"#).await;
        assert!(by_phrase.is_context_overflow() && !shown(&by_phrase).contains("ECHOED"), "{}", shown(&by_phrase));

        let limited = answer(429, r#"{"error":{"message":"KSECRET-ECHOED. Rate limited, try again in 12.5s","code":"rate_limit_exceeded"}}"#).await;
        assert!(limited.retryable && limited.retry_after.is_some(), "{limited:?}");
        assert!(!shown(&limited).contains("ECHOED") && limited.to_string().contains("rate_limit_exceeded"), "{}", shown(&limited));

        let plain = answer(401, "bad key KSECRET-ECHOED").await;
        assert_eq!(plain.status, Some(401));
        assert!(!shown(&plain).contains("ECHOED") && !plain.is_context_overflow(), "{}", shown(&plain));
    }

    /// The same refusal arriving as a stream error event (a proxy can report it there): still retried
    /// with a budget, and its text kept out of the error.
    #[tokio::test]
    async fn a_streamed_adaptive_thinking_refusal_is_still_retried_with_a_budget() {
        let _flag = crate::errbody::testing::debug_flag(false);
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = sent.clone();
        tokio::spawn(async move {
            for n in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let len = sock.read(&mut buf).await.unwrap_or(0);
                seen.lock().unwrap().push(String::from_utf8_lossy(&buf[..len]).into_owned());
                let body = if n == 0 {
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"adaptive thinking is not supported on this model; KSECRET-ECHOED\"}}\n\n"
                } else {
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                };
                let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let mut cfg = Config::new(WireFormat::Anthropic, format!("http://127.0.0.1:{port}/v1"), "claude-future-x");
        cfg.effort = Some(Effort::High);
        cfg.max_output_tokens = Some(8000);
        cfg.max_retries = 0;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let res = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await;
        assert!(res.is_ok(), "{res:?}");
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "asked again once");
        assert!(sent[0].contains("\"adaptive\"") && sent[1].contains("budget_tokens"), "{sent:?}");
        // And the error itself, had it been shown, kept no text of the server's.
        let e = wire::stream_error(&serde_json::json!({"error": {"message": "adaptive thinking is not supported KSECRET-ECHOED"}})).unwrap();
        assert!(!e.message.contains("ECHOED") && e.hints.adaptive_refused, "{e:?}");
    }

    async fn read_test_request(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut reader = BufReader::new(sock);
            let mut headers = String::new();
            let mut limited = (&mut reader).take(16 * 1024);
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(limited.read_line(&mut headers).await.unwrap(), 0, "incomplete request headers");
            }
            let length = headers.lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("request content length");
            assert!(length <= 64 * 1024, "test request body too large");
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            headers.push_str(std::str::from_utf8(&body).unwrap());
            headers
        })
        .await
        .expect("timed out reading test request")
    }

    /// Answer every request with `status`, `headers` and `body`. Returns how many requests came, the
    /// reason of each announced retry, and the final error. Without `wait` the call is cancelled at
    /// its first announced retry, so no test sits out a real 30 s backoff.
    async fn ask_failing(status: u16, headers: &str, body: &str, wait: bool) -> (usize, Vec<String>, Error) {
        // The default of `max_retries`.
        ask_failing_with(status, headers, body, wait, 2).await
    }

    async fn ask_failing_with(status: u16, headers: &str, body: &str, wait: bool, max_retries: u32) -> (usize, Vec<String>, Error) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        let requests = Arc::new(AtomicUsize::new(0));
        let n = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                n.fetch_add(1, Ordering::SeqCst);
                read_test_request(&mut sock).await;
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/v1"), "m");
        cfg.max_retries = max_retries;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let cancel = CancellationToken::new();
        let mut reasons = Vec::new();
        let client = Client::new(cfg);
        let call = client.complete(&req, &cancel, |ev| {
            if let Event::Retrying { reason, .. } = ev {
                reasons.push(reason);
                if !wait {
                    cancel.cancel();
                }
            }
        });
        let err = tokio::time::timeout(Duration::from_secs(20), call).await.expect("no real backoff").unwrap_err();
        server.abort();
        (requests.load(Ordering::SeqCst), reasons, err)
    }

    const BILLING: &str = "The provider needs payment or credit. ";
    const LIMITING: &str = "The provider is limiting requests. ";

    /// pb-20261223-49: a used-up quota or a spend limit does not clear in a retry's wait.
    #[tokio::test]
    async fn a_429_that_names_a_spent_limit_is_asked_once_and_is_billing() {
        let _flag = crate::errbody::testing::debug_flag(false);
        let mut bodies = Vec::new();
        for code in [
            "insufficient_quota", "credit_balance_exhausted", "organization_spend_limit_exceeded", "project_spend_limit_exceeded",
            "api_key_spend_limit_exceeded", "organization_usage_limit_exceeded",
        ] {
            bodies.push(format!(r#"{{"error":{{"message":"KSECRET-ECHOED","type":"KSECRET-ECHOED","code":"{code}"}}}}"#));
        }
        bodies.push(r#"{"error":{"message":"KSECRET-ECHOED","type":"insufficient_quota","code":"credit_KSECRET"}}"#.to_owned());
        bodies.push(r#"{"type":"error","error":{"type":"rate_limit_error","message":"KSECRET-ECHOED","details":{"error_code":"enforced_spend_limit_reached"}}}"#.to_owned());
        for kind in ["FreeUsageLimitError", "GoUsageLimitError", "BudgetLimitError", "FreeLimitGoActiveError"] {
            bodies.push(format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"KSECRET-ECHOED"}}}}"#));
        }
        for body in &bodies {
            let (requests, reasons, e) = ask_failing(429, "", body, false).await;
            assert_eq!((requests, reasons.len()), (1, 0), "{body}");
            assert_eq!((e.status, e.error_kind(), e.retryable), (Some(429), Some("billing"), false), "{body}");
            assert!(e.to_string().starts_with(BILLING), "{e}");
            assert!(!format!("{e} {e:?}").contains("KSECRET"), "{e:?}");
        }
        // A reset hint changes nothing for a code that needs payment.
        let (requests, _, e) = ask_failing(429, "retry-after: 7\r\n", &bodies[0], false).await;
        assert_eq!((requests, e.error_kind()), (1, Some("billing")));
    }

    #[tokio::test]
    async fn billing_codes_in_provider_error_forms_ignore_retry_after() {
        let _flag = crate::errbody::testing::debug_flag(false);
        let bodies = [
            r#"{"error":{"code":"billing_not_active"}}"#,
            r#"{"error":{"type":"billing_error"}}"#,
            r#"{"error":"insufficient_quota"}"#,
            r#"{"detail":{"code":"credit_balance_exhausted","message":"KSECRET-ECHOED"}}"#,
            r#"[{"error":{"code":"project_spend_limit_exceeded","message":"KSECRET-ECHOED"}}]"#,
            r#"{"error":{"code":"INSUFFICIENT_QUOTA"}}"#,
        ];
        for body in bodies {
            let e = Error::from_answer(429, None, "", body, true, false);
            assert_eq!((e.error_kind(), e.retryable), (Some("billing"), false), "{body}");
        }
        for body in bodies {
            let (requests, reasons, e) = ask_failing(429, "retry-after: 7\r\n", body, false).await;
            assert_eq!((requests, reasons.len(), e.error_kind()), (1, 0, Some("billing")), "{body}");
            assert_eq!((e.retryable, e.retry_after, e.resets_at(), e.hints.resets_at), (false, None, None, None), "{body}");
            assert!(!format!("{e} {e:?}").contains("KSECRET"), "{e:?}");
        }
    }

    #[tokio::test]
    async fn opencode_credits_error_uses_the_http_status_and_ignores_retry_after() {
        let body = r#"{"type":"error","error":{"type":"CreditsError","message":"KSECRET-ECHOED"}}"#;
        let cases = [(429, "billing"), (401, "auth")];
        for (status, kind) in cases {
            let e = Error::from_answer(status, None, "", body, true, false);
            assert_eq!((e.error_kind(), e.retryable), (Some(kind), false), "{status}");
        }
        for (status, kind) in cases {
            let (requests, reasons, e) = ask_failing(status, "retry-after: 7\r\n", body, false).await;
            assert_eq!((requests, reasons.len(), e.error_kind()), (1, 0, Some(kind)), "{status}");
            assert_eq!((e.retryable, e.retry_after, e.resets_at()), (false, None, None), "{status}");
        }
    }

    /// An OpenCode limit that says when it resets is not a payment problem, and is still not retried.
    #[tokio::test]
    async fn an_opencode_limit_with_a_reset_hint_is_asked_once_and_is_not_billing() {
        let _flag = crate::errbody::testing::debug_flag(false);
        for kind in ["FreeUsageLimitError", "GoUsageLimitError", "BudgetLimitError", "FreeLimitGoActiveError"] {
            let plain = format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"KSECRET-ECHOED"}}}}"#);
            let in_body = format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"KSECRET-ECHOED"}},"metadata":{{"reset_at":{}}}}}"#, unix_now_secs() + 3600);
            for (headers, body) in [("retry-after: 3600\r\n", &plain), ("", &in_body)] {
                let (requests, reasons, e) = ask_failing(429, headers, body, false).await;
                assert_eq!((requests, reasons.len()), (1, 0), "{headers}{body}");
                assert_eq!((e.status, e.error_kind(), e.retryable), (Some(429), Some("rate_limit"), false), "{headers}{body}");
                assert!(e.to_string().starts_with(LIMITING), "{e}");
                assert!(!format!("{e} {e:?}").contains("KSECRET"), "{e:?}");
            }
        }
    }

    /// Only the exact name in the error's own code or type field counts; everything else is a plain 429.
    #[tokio::test]
    async fn a_plain_429_and_near_miss_names_are_still_retried() {
        let _flag = crate::errbody::testing::debug_flag(false);
        for body in [
            "",
            "insufficient_quota",
            r#""insufficient_quota""#,
            r#"{"error":"insufficient_quota: KSECRET-ECHOED"}"#,
            r#"{"error":{"message":"slow down","code":"rate_limit_exceeded"}}"#,
            r#"{"error":{"message":"slow down","code":"violet_river"}}"#,
            r#"{"error":{"message":"insufficient_quota: FreeUsageLimitError, enforced_spend_limit_reached"}}"#,
            r#"{"error":{"message":"x","code":"insufficient_quota_soon"}}"#,
            r#"{"error":{"message":"x","code":"insufficient"}}"#,
            r#"{"error":{"message":"x","type":"creditserror"}}"#,
            r#"{"error":{"message":"x","code":" insufficient_quota"}}"#,
            r#"{"error":{"message":"x","code":["insufficient_quota"]}}"#,
            r#"{"error":{"message":"x","param":"insufficient_quota"}}"#,
            r#"{"error":{"message":"x","type":"freeusagelimiterror"}}"#,
            r#"{"error":{"message":"x","type":"GoUsageLimitErrors"}}"#,
            r#"{"error":{"message":"x","code":"enforced_spend_limit_reached"}}"#,
            r#"{"error":{"type":"rate_limit_error","message":"x","details":{"error_code":"enforced_spend_limit"}}}"#,
            r#"{"error":{"type":"rate_limit_error","message":"x","details":"enforced_spend_limit_reached"}}"#,
        ] {
            let (requests, reasons, e) = ask_failing(429, "", body, false).await;
            assert_eq!((requests, reasons.len(), e.cancelled), (1, 1, true), "a retry was announced, then cancelled: {body}");
            assert!(reasons[0].starts_with(LIMITING), "{}", reasons[0]);
            assert!(!reasons[0].contains("KSECRET"), "{}", reasons[0]);
        }
        // The retries really happen, and the last error is what it was before.
        let (requests, reasons, e) = ask_failing(429, "", r#"{"error":{"message":"x","code":"rate_limit_exceeded","retry_after_ms":1}}"#, true).await;
        assert_eq!((requests, reasons.len()), (3, 2));
        assert_eq!((e.error_kind(), e.retryable, e.retry_after), (Some("rate_limit"), true, Some(1)));
        assert_eq!(e.to_string(), format!("{LIMITING}error response (code rate_limit_exceeded) (HTTP 429)"));
    }

    /// A limit gives its kind, and a reset time only when the response states one that can be true. A
    /// limit that needs payment never gives either, whatever the response says about a wait.
    #[tokio::test]
    async fn a_429_gives_the_limit_kind_and_only_a_stated_believable_reset_time() {
        let _flag = crate::errbody::testing::debug_flag(false);
        const DAY: u64 = 86_400;
        let plain = r#"{"error":{"message":"KSECRET-ECHOED","code":"rate_limit_exceeded"}}"#.to_owned();
        let quota = r#"{"error":{"message":"KSECRET-ECHOED","code":"insufficient_quota"}}"#.to_owned();
        let open = |rest: &str| format!(r#"{{"error":{{"type":"GoUsageLimitError","message":"KSECRET-ECHOED {rest}"}}}}"#);
        let at = |t: u64| format!(r#"{{"error":{{"message":"KSECRET-ECHOED","code":"rate_limit_exceeded","resets_at":{t}}}}}"#);
        let open_at = |t: u64| format!(r#"{{"error":{{"type":"GoUsageLimitError","message":"KSECRET-ECHOED"}},"metadata":{{"reset_at":{t}}}}}"#);
        let now = unix_now_secs();
        let retry_after = |s: u64| format!("retry-after: {s}\r\n");
        for (what, headers, body, kind, wait) in [
            ("no hint", String::new(), plain.clone(), "rate_limit", None),
            ("Retry-After", retry_after(600), plain.clone(), "rate_limit", Some(600)),
            ("a field", String::new(), at(now + 3600), "rate_limit", Some(3600)),
            ("a field in ms", String::new(), at((now + 3600) * 1000), "rate_limit", Some(3600)),
            ("less than a second", String::new(), plain.replace("}}", r#","retry_after_ms":20}}"#), "rate_limit", Some(1)),
            ("the past", String::new(), at(now - 3600), "rate_limit", None),
            ("a past date", "retry-after: Sun, 06 Nov 1994 08:49:37 GMT\r\n".into(), plain.clone(), "rate_limit", None),
            ("zero", retry_after(0), plain.clone(), "rate_limit", None),
            ("31 days", retry_after(31 * DAY), plain.clone(), "rate_limit", Some(31 * DAY)),
            ("over 31 days", retry_after(31 * DAY + 1), plain.clone(), "rate_limit", None),
            ("absurd", retry_after(u64::MAX), plain.clone(), "rate_limit", None),
            ("prose", String::new(), plain.replace("ECHOED", "ECHOED. Limit 500, try again in 20s"), "rate_limit", None),
            ("quota with Retry-After", retry_after(600), quota.clone(), "billing", None),
            ("quota with a field", String::new(), at(now + 3600).replace("rate_limit_exceeded", "insufficient_quota"), "billing", None),
            ("OpenCode, no hint", String::new(), open(""), "billing", None),
            ("OpenCode, Retry-After", retry_after(3600), open(""), "rate_limit", Some(3600)),
            ("OpenCode, a field", String::new(), open_at(now + 3600), "rate_limit", Some(3600)),
            ("OpenCode, the past", String::new(), open_at(now - 3600), "billing", None),
            ("OpenCode, absurd", retry_after(400 * DAY), open(""), "billing", None),
            ("OpenCode, prose", String::new(), open("try again in 5 hours"), "billing", None),
        ] {
            let before = unix_now_secs();
            let (_, _, e) = ask_failing_with(429, &headers, &body, false, 0).await;
            let after = unix_now_secs();
            assert_eq!((e.status, e.error_kind()), (Some(429), Some(kind)), "{what}");
            match (e.resets_at(), wait) {
                // One second of slack: a stated instant is turned into a wait and back, over two clock reads.
                (Some(got), Some(w)) => assert!((before + w - 1..=after + w + 1).contains(&got), "{what}: {got}"),
                (got, want) => assert_eq!(got, want, "{what}"),
            }
            assert!(!format!("{e} {e:?}").contains("KSECRET"), "{what}: {e:?}");
        }
        // Another status keeps its own kind and never has a reset time.
        let (_, _, e) = ask_failing_with(503, "retry-after: 600\r\n", "", false, 0).await;
        assert_eq!((e.error_kind(), e.resets_at()), (Some("overloaded"), None));
    }

    /// The same names on another status change nothing: the status alone decides.
    #[tokio::test]
    async fn a_spent_limit_name_on_another_status_changes_nothing() {
        let _flag = crate::errbody::testing::debug_flag(false);
        for body in [
            r#"{"error":{"message":"x","code":"insufficient_quota"}}"#,
            r#"{"error":{"message":"x","type":"rate_limit_error","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
            r#"{"error":{"message":"x","type":"GoUsageLimitError"}}"#,
        ] {
            let (requests, reasons, e) = ask_failing(400, "", body, false).await;
            assert_eq!((requests, reasons.len(), e.error_kind()), (1, 0, None), "{body}");
            assert!(e.to_string().starts_with("error response"), "{e}");
            let (requests, reasons, _) = ask_failing(500, "", body, false).await;
            assert_eq!((requests, reasons.len()), (1, 1), "a 500 is still retried: {body}");
            assert!(reasons[0].starts_with("The provider had a problem. Try again later. "), "{}", reasons[0]);
        }
    }

    /// `inference_failed` never causes a retry and never stops one: requests are counted for each status.
    #[tokio::test]
    async fn inference_failed_leaves_the_retry_to_the_status() {
        let _flag = crate::errbody::testing::debug_flag(false);
        for field in ["code", "type"] {
            let body = format!(r#"{{"error":{{"message":"KSECRET-ECHOED","{field}":"inference_failed"}}}}"#);
            for (status, retries) in [(400, 0), (401, 0), (402, 0), (403, 0), (404, 0), (410, 0), (422, 0), (409, 1), (429, 1), (500, 1), (503, 1)] {
                let (requests, reasons, e) = ask_failing(status, "", &body, false).await;
                assert_eq!((requests, reasons.len()), (1, retries), "HTTP {status} {field}");
                let shown = reasons.first().cloned().unwrap_or_else(|| e.to_string());
                assert!(shown.contains(&format!("({field} inference_failed)")), "{shown}");
                assert!(!format!("{shown} {e:?}").contains("KSECRET"), "{shown} {e:?}");
            }
        }
        // In a stream there is no status, and the word is no reason to ask again either.
        let (requests, reasons, e) = ask_failing(200, "", "data: {\"error\":{\"message\":\"KSECRET\",\"code\":\"inference_failed\"}}\n\n", false).await;
        assert_eq!((requests, reasons.len()), (1, 0));
        assert_eq!(e.to_string(), "provider error (code inference_failed)");
    }

    /// Serve `replies` in order (one per connection); returns the raw requests seen.
    async fn serve_replies(replies: Vec<(u16, &'static str)>) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = sent.clone();
        tokio::spawn(async move {
            for (status, body) in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let len = sock.read(&mut buf).await.unwrap_or(0);
                seen.lock().unwrap().push(String::from_utf8_lossy(&buf[..len]).into_owned());
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (port, sent)
    }

    const MISMATCH: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: thinking block is bound to a different conversation"}}"#;
    const OTHER_400: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: too large"}}"#;
    const OK: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    async fn run_mismatch(replies: Vec<(u16, &'static str)>, effort: Option<Effort>) -> (Result<Response>, Vec<String>) {
        let (port, sent) = serve_replies(replies).await;
        let mut cfg = Config::new(WireFormat::Anthropic, format!("http://127.0.0.1:{port}/v1"), "claude-opus-5-6");
        cfg.effort = effort;
        cfg.max_retries = 0;
        cfg.extra_headers.push(("anthropic-beta".into(), "other-beta".into()));
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let res = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await;
        let sent = sent.lock().unwrap().clone();
        (res, sent)
    }

    #[tokio::test]
    async fn a_prefix_mismatch_400_is_retried_once_with_drop_block() {
        // Effort off: the first attempt has no thinking object at all.
        let (res, sent) = run_mismatch(vec![(400, MISMATCH), (200, OK)], None).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(sent.len(), 2);
        assert!(!sent[0].contains("drop_block") && !sent[0].contains("thinking-binding-controls"), "{}", sent[0]);
        assert!(sent[1].contains("\"drop_block\"") && sent[1].contains("\"adaptive\""), "{}", sent[1]);
        let lower = sent[1].to_ascii_lowercase();
        assert!(lower.contains("other-beta,thinking-binding-controls-2026-08-01"), "{}", sent[1]);
    }

    #[tokio::test]
    async fn a_failed_retry_is_a_clear_error_and_does_not_loop() {
        let (res, sent) = run_mismatch(vec![(400, MISMATCH), (400, MISMATCH)], Some(Effort::High)).await;
        let e = res.unwrap_err().to_string();
        assert_eq!(sent.len(), 2, "one retry only");
        assert!(e.contains("start a new session") && !e.contains("{"), "{e}");
    }

    #[tokio::test]
    async fn another_400_is_not_retried_for_prefix_mismatch() {
        let (res, sent) = run_mismatch(vec![(400, OTHER_400)], Some(Effort::High)).await;
        assert!(res.is_err());
        assert_eq!(sent.len(), 1);
        assert!(!sent[0].contains("drop_block"));
    }

    /// A refusal that arrives after text already reached the caller is not retried: the second attempt
    /// would append a fresh reply to the partial one.
    #[tokio::test]
    async fn an_adaptive_refusal_after_output_is_not_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"adaptive thinking is not supported on this model\"}}\n\n";
                let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let mut cfg = Config::new(WireFormat::Anthropic, format!("http://127.0.0.1:{port}/v1"), "claude-future-x");
        cfg.effort = Some(Effort::High);
        cfg.max_output_tokens = Some(8000);
        cfg.max_retries = 0;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let texts = std::sync::Mutex::new(Vec::<String>::new());
        let err = Client::new(cfg)
            .complete(&req, &CancellationToken::new(), |ev| {
                if let Event::Text(t) = ev {
                    texts.lock().unwrap().push(t);
                }
            })
            .await
            .unwrap_err();
        assert!(err.hints.adaptive_refused, "{err:?}");
        assert_eq!(texts.lock().unwrap().join(""), "partial");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1, "not asked again after output");
    }

    /// A stream that stalls or breaks in the middle of an event the server wrote with an echoed secret in
    /// it: the error names how far the stream got, never the event's text (pb-20261203-17).
    #[tokio::test]
    async fn a_broken_stream_error_does_not_quote_the_unfinished_event() {
        let _flag = crate::errbody::testing::debug_flag(false);
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; x=KSECRET-HEADER\r\ntransfer-encoding: chunked\r\n\r\n29\r\ndata: {\"error\": \"KSECRET-ECHOED\r\n")
                .await;
            // then the connection drops
        });
        let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/v1"), "m");
        cfg.max_retries = 0;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let err = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await.unwrap_err();
        assert!(!err.message.contains("ECHOED") && !err.message.contains("KSECRET"), "{}", err.message);
        assert!(err.message.contains("stream error") || err.message.contains("bytes"), "{}", err.message);
    }

    /// Adaptive thinking refused: the text that says so is read before it is dropped, so the request is
    /// still asked again with a token budget (and the error text, had it been shown, kept no body).
    #[tokio::test]
    async fn an_adaptive_thinking_refusal_is_still_retried_with_a_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = bodies.clone();
        tokio::spawn(async move {
            for n in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let len = sock.read(&mut buf).await.unwrap_or(0);
                seen.lock().unwrap().push(String::from_utf8_lossy(&buf[..len]).into_owned());
                let reply = if n == 0 {
                    let body = r#"{"error":{"type":"invalid_request_error","message":"adaptive thinking is not supported on this model; KSECRET-ECHOED"}}"#;
                    format!("HTTP/1.1 400 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                } else {
                    let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
                    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                };
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let mut cfg = Config::new(WireFormat::Anthropic, format!("http://127.0.0.1:{port}/v1"), "claude-future-x");
        cfg.effort = Some(Effort::High);
        cfg.max_output_tokens = Some(8000);
        cfg.max_retries = 0;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let res = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await;
        assert!(res.is_ok(), "{res:?}");
        let sent = bodies.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "asked again once");
        assert!(sent[0].contains("\"adaptive\"") && sent[1].contains("budget_tokens") && !sent[1].contains("\"adaptive\""), "{sent:?}");
    }

    #[tokio::test]
    async fn a_broken_stream_does_not_leak_query_values_into_error_text() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            // A chunk that promises more bytes than it sends, then the connection drops.
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n20\r\ndata: {")
                .await;
        });
        let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/v1"), "m");
        cfg.max_retries = 0;
        cfg.extra_query = vec![("code".into(), "SECRET-Q".into())];
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let err = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await.unwrap_err();
        assert!(!err.message.contains("SECRET-Q") && !err.message.contains("code="), "{}", err.message);
    }

    /// Azure OpenAI through a query string on the base URL (the row's UNKNOWN, now measured): the path
    /// is appended after the query, so the URL is wrong. Use `extra_query` instead.
    #[test]
    fn the_google_token_goes_only_to_https_googleapis() {
        for ok in ["https://daily-cloudcode-pa.googleapis.com", "https://cloudcode-pa.googleapis.com/", "HTTPS://Daily-CloudCode-PA.GoogleAPIs.com"] {
            assert!(require_google_https(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://daily-cloudcode-pa.googleapis.com",
            "https://evil.example",
            "https://evil.googleapis.com.example.com",
            "https://googleapis.com.evil.example",
            "https://daily-cloudcode-pa.googleapis.com@evil.example",
            "https://googleapis.com",
            "http://127.0.0.1:9",
            "not a url",
            "",
            // A trailing dot is a different spelling of the host: refused, not guessed at.
            "https://daily-cloudcode-pa.googleapis.com.",
            "https://[::1]",
            "https://[2001:db8::1]/",
            "https://evil.example\\@daily-cloudcode-pa.googleapis.com",
            "https://daily-cloudcode-pa.googleapis.com\\.evil.example",
            " https://daily-cloudcode-pa.googleapis.com",
            "https://daily-cloudcode-pa.googleapis.com ",
            "https://daily-cloudcode-pa.googleapis.com\n",
            "https://daily-cloudcode-pa.googleapis.com?key=SECRET",
            "https://daily-cloudcode-pa.googleapis.com/v1?a=b",
            "https://daily-cloudcode-pa.googleapis.com?",
            "https://daily-cloudcode-pa.googleapis.com/#frag",
            "https://daily-cloudcode-pa.googleapis.com#",
            "https://user:pw@daily-cloudcode-pa.googleapis.com",
        ] {
            let e = require_google_https(bad).unwrap_err().message;
            assert!(e.contains("Antigravity login refused"), "{bad}");
            assert!(!e.contains("SECRET") && !e.contains("frag"), "the refusal never echoes the URL: {e}");
        }
    }

    /// The request path refuses before anything is sent: the error is the refusal, not a connect
    /// failure, so the token never left the process.
    #[tokio::test]
    async fn a_cloud_code_request_to_another_host_is_refused_before_the_token_is_sent() {
        let mut cfg = Config::new(WireFormat::Gemini, "http://127.0.0.1:9", "m");
        cfg.cloud_code = true;
        cfg.key = Some("TOKEN".into());
        cfg.max_retries = 0;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let err = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await.unwrap_err();
        assert!(err.message.contains("Antigravity login refused") && !err.message.contains("TOKEN"), "{}", err.message);
    }

    /// A server that answers 302/307 is NOT followed: the key would go with it. One hit on the
    /// origin, none on the place it points at, and the error says why.
    #[tokio::test]
    async fn a_redirect_is_never_followed_with_the_key() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in [302u16, 307] {
            let (first, second) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target_port = target.local_addr().unwrap().port();
            let hits = second.clone();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = target.accept().await {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                }
            });
            let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin_port = origin.local_addr().unwrap().port();
            let hits = first.clone();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = origin.accept().await {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0u8; 16384];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(format!("HTTP/1.1 {status} Redirect\r\nlocation: http://127.0.0.1:{target_port}/x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes()).await;
                }
            });
            let mut cfg = Config::new(WireFormat::Gemini, format!("http://127.0.0.1:{origin_port}"), "m");
            cfg.key = Some("KEY".into());
            cfg.max_retries = 0;
            let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
            let err = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await.unwrap_err();
            assert!(err.message.contains("redirect") && !err.message.contains("KEY"), "{status}: {}", err.message);
            assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{status}: followed or retried");
        }
    }

    #[test]
    fn a_query_string_on_the_base_url_ends_up_before_the_path() {
        let cfg = Config::new(WireFormat::ChatCompletions, "https://x.openai.azure.com/openai/deployments/d?api-version=2024-10-21", "m");
        assert_eq!(wire::url(&cfg), "https://x.openai.azure.com/openai/deployments/d?api-version=2024-10-21/chat/completions");
    }

    #[test]
    fn the_session_id_goes_under_each_named_header() {
        let mut cfg = Config::new(WireFormat::Responses, "http://x/v1", "m");
        assert!(request_headers(&cfg, Some("s1")).is_empty(), "nothing configured, nothing sent");
        cfg.session_headers = vec!["x-conv-id".into(), "x-session-id".into()];
        let h = request_headers(&cfg, Some("s1"));
        assert_eq!(h, vec![("x-conv-id".to_owned(), "s1".to_owned()), ("x-session-id".to_owned(), "s1".to_owned())]);
        assert!(request_headers(&cfg, None).is_empty(), "a request with no session sends none");
        assert!(request_headers(&cfg, Some("")).is_empty());
    }

    #[test]
    fn a_session_header_uses_the_cache_key_and_a_user_supplied_header_wins_once() {
        let mut cfg = Config::new(WireFormat::ChatCompletions, "https://opencode.ai/inference/go/openai/v1", "m");
        cfg.session_headers = vec!["x-opencode-session".into()];
        let session = session_id(&cfg, Some("557ae7d7-454f-4d69-acd7-fa34add9fc15")).unwrap();
        assert_eq!(outgoing_headers(&cfg, Some(&session), false), vec![("x-opencode-session".to_owned(), session)]);

        // A user-supplied header in any case is kept, and Patchbay does not add a second one.
        cfg.extra_headers = vec![("X-OpenCode-Session".into(), "ses_user_value".into())];
        let headers = outgoing_headers(&cfg, Some("557ae7d7-454f-4d69-acd7-fa34add9fc15"), false);
        let matching: Vec<_> = headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session")).collect();
        assert_eq!(matching, vec![&("X-OpenCode-Session".to_owned(), "ses_user_value".to_owned())]);
        assert_eq!(headers.len(), 1, "{headers:?}");
    }

    #[test]
    fn no_cache_key_generates_a_fallback_session_id_only_when_configured() {
        let mut cfg = Config::new(WireFormat::ChatCompletions, "https://opencode.ai/inference/go/openai/v1", "m");
        cfg.session_headers = vec!["x-opencode-session".into()];
        assert_eq!(session_id(&cfg, None), None, "fallback is off by default");
        cfg.fallback_session_id = true;
        let fallback = session_id(&cfg, None).expect("fallback when no cache_key");
        assert_eq!(fallback.len(), 36, "{fallback}");
        assert_eq!(fallback.matches('-').count(), 4, "{fallback}");
        assert!(fallback.chars().all(|c| c == '-' || c.is_ascii_hexdigit()), "{fallback}");
        assert_eq!(outgoing_headers(&cfg, Some(&fallback), false), vec![("x-opencode-session".to_owned(), fallback)]);

        let plain = Config::new(WireFormat::ChatCompletions, "https://opencode.ai/inference/openai/v1", "m");
        assert_eq!(session_id(&plain, None), None, "nothing configured, nothing generated");
    }

    #[tokio::test]
    async fn a_request_without_cache_key_sends_one_fallback_id_across_retries() {
        let ok_body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (port, sent) = serve_replies(vec![(500, "{\"error\":\"retry me\"}"), (200, ok_body)]).await;
        let mut cfg = Config::new(WireFormat::ChatCompletions, format!("http://127.0.0.1:{port}/inference/go/openai/v1"), "m");
        cfg.max_retries = 1;
        cfg.session_headers = vec!["x-opencode-session".into()];
        cfg.fallback_session_id = true;
        let req = Request { messages: vec![Message::user("hi")], ..Default::default() };
        let res = Client::new(cfg).complete(&req, &CancellationToken::new(), |_| {}).await;
        assert!(res.is_ok(), "{res:?}");
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        let session_headers = |raw: &str| {
            raw.lines()
                .filter_map(|line| line.split_once(':'))
                .filter(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
                .map(|(_, value)| value.trim().to_owned())
                .collect::<Vec<_>>()
        };
        let first = session_headers(&sent[0]);
        let second = session_headers(&sent[1]);
        assert_eq!(first.len(), 1, "{}", sent[0]);
        assert_eq!(first, second, "the fallback id is shared by retries");
        assert_eq!(first[0].len(), 36, "{}", first[0]);
    }

    /// A 429 window is longer than a 1s/2s guess, so a hint wins when the server sends one, and a
    /// 429 without one starts from a floor a per-minute limit can actually clear.
    #[test]
    fn a_hint_wins_and_a_429_waits_longer_than_other_errors() {
        assert_eq!(backoff(1, Some(429), Some(12_000)), Duration::from_secs(12));
        assert_eq!(backoff(3, Some(429), Some(500)), Duration::from_millis(500));
        assert_eq!(backoff(1, Some(429), None), Duration::from_secs(30), "a 429 starts at 30s");
        assert_eq!(backoff(2, Some(429), None), Duration::from_secs(60));
        assert_eq!(backoff(4, Some(429), None), Duration::from_secs(60), "capped at one window");
        assert_eq!(backoff(1, Some(503), None), Duration::from_secs(1), "other errors keep a 1s floor");
        assert_eq!(backoff(3, Some(503), None), Duration::from_secs(4));
        assert_eq!(backoff(1, Some(429), Some(3_600_000)), Duration::from_secs(60), "and a wild hint is capped");
    }

    /// Every shape a provider uses to say when the limit resets: header, body keys at any depth,
    /// and the message text. A body with nothing useful yields no hint, so the guess applies.
    #[test]
    fn the_retry_hint_is_read_from_the_header_then_the_body_then_the_message() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, HeaderValue::from_static("7"));
        assert_eq!(retry_hint(&h, "", ""), Some(7_000), "the header, in ms");
        assert_eq!(retry_hint(&HeaderMap::new(), "", ""), None, "nothing said, nothing assumed");

        let body = r#"{"error":{"code":"rate_limit_exceeded","retry_after_ms":2500}}"#;
        assert_eq!(retry_hint(&HeaderMap::new(), body, "rate limited"), Some(2_500));

        let gemini = r#"{"error":{"code":429,"details":[{"@type":"RetryInfo","retryDelay":"12s"}]}}"#;
        assert_eq!(retry_hint(&HeaderMap::new(), gemini, "quota"), Some(12_000));

        let reset_at = format!(r#"{{"error":{{"reset_at":{}}}}}"#, unix_now_secs() + 30);
        let got = retry_hint(&HeaderMap::new(), &reset_at, "").unwrap();
        assert!((29_000..=30_000).contains(&got), "an epoch reset becomes a wait: {got}");

        assert_eq!(
            retry_hint(&HeaderMap::new(), "", "Input tokens per minute limit exceeded for model 'x' (HTTP 429)"),
            None,
            "no time in the message, no hint invented from its numbers"
        );
        assert_eq!(
            retry_hint(&HeaderMap::new(), "", "Rate limited, try again in 12.5s"),
            Some(12_500),
            "a phrase with a time is used"
        );
    }

    #[test]
    fn millisecond_reset_hints_survive_later_unreadable_fields() {
        for key in ["reset_after_ms", "reset_in_ms"] {
            assert_eq!(body_wait(&serde_json::json!({(key): 2500})), Some(2500), "{key}");
        }
        let body = serde_json::json!({"reset_after": 3, "reset_in_ms": null, "retry_after": "unknown"});
        assert_eq!(body_wait(&body), Some(3000));
    }

    #[test]
    fn http_dates_reject_day_zero_and_day_32() {
        for day in ["00", "32"] {
            assert_eq!(http_date_epoch(&format!("Sun, {day} Mar 1994 08:49:37 GMT")), None);
        }
    }

    /// RFC 9110's example IMF-fixdate. A date in the past is not a wait, so this checks the parser
    /// itself: the header path only returns a wait when the instant is still ahead.
    #[test]
    fn an_http_date_is_seconds_since_the_epoch() {
        assert_eq!(
            http_date_epoch("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(http_date_epoch("06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(http_date_epoch("not a date"), None);
    }

    #[test]
    fn every_attempt_gets_its_own_request_id() {
        let mut cfg = Config::new(WireFormat::Responses, "http://x/v1", "m");
        cfg.request_id_header = Some("x-req-id".into());
        let a = request_headers(&cfg, None);
        let b = request_headers(&cfg, None);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, "x-req-id");
        assert_ne!(a[0].1, b[0].1);
        let id = &a[0].1;
        assert_eq!(id.len(), 36, "{id}");
        assert_eq!(id.matches('-').count(), 4, "{id}");
        assert!(id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()), "{id}");
        assert_eq!(id.as_bytes()[14], b'4', "version nibble: {id}");
    }
}
