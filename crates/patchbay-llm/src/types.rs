//! The neutral conversation model shared by every wire format.

use crate::errbody;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The API a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    /// OpenAI Chat Completions, and every server that imitates it (Ollama, LM Studio, vLLM,
    /// OpenRouter, Groq, xAI, DeepSeek, Mistral, Gemini's compatibility endpoint…).
    ChatCompletions,
    /// OpenAI Responses.
    Responses,
    /// Anthropic Messages.
    Anthropic,
    /// Google Gemini `generateContent`.
    Gemini,
}

/// How the API key travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthScheme {
    /// `Authorization: Bearer <key>`.
    #[default]
    Bearer,
    /// `x-api-key: <key>` (Anthropic).
    XApiKey,
    /// `x-goog-api-key: <key>` (Gemini).
    GoogApiKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    None,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn parse(s: &str) -> Option<Effort> {
        serde_json::from_value(Value::String(s.trim().to_lowercase())).ok()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::None => "none",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

/// Responses API reasoning summary detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Summary {
    None,
    #[default]
    Auto,
    Concise,
    Detailed,
}

impl Summary {
    pub fn parse(s: &str) -> Option<Summary> {
        serde_json::from_value(Value::String(s.trim().to_lowercase())).ok()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Summary::None => "none",
            Summary::Auto => "auto",
            Summary::Concise => "concise",
            Summary::Detailed => "detailed",
        }
    }
}

/// Where the prompt cache may cut. Anthropic gets a `cache_control` breakpoint after a block
/// marked `Breakpoint`; the other formats ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cache {
    #[default]
    None,
    Breakpoint,
}

/// How long Anthropic keeps a prompt cache entry after its last read. The default is the API's
/// own (5 minutes); `OneHour` asks for the longer entry, whose writes cost more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTtl {
    #[default]
    Default,
    OneHour,
}

impl CacheTtl {
    /// Seconds an Anthropic cache entry lives after its last use.
    pub fn secs(self) -> u64 {
        match self {
            CacheTtl::Default => 300,
            CacheTtl::OneHour => 3600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemBlock {
    pub text: String,
    #[serde(default)]
    pub cache: Cache,
}

impl SystemBlock {
    pub fn new(text: impl Into<String>) -> Self {
        SystemBlock { text: text.into(), cache: Cache::None }
    }

    pub fn cached(text: impl Into<String>) -> Self {
        SystemBlock { text: text.into(), cache: Cache::Breakpoint }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Message { role: Role::User, parts: vec![Part::Text(text.into())] }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Message { role: Role::Assistant, parts: vec![Part::Text(text.into())] }
    }

    pub fn with_parts(role: Role, parts: Vec<Part>) -> Self {
        Message { role, parts }
    }

    /// The visible text of the message.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if let Part::Text(t) = p {
                out.push_str(t);
            }
        }
        out
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.parts.iter().filter_map(|p| match p {
            Part::ToolCall(c) => Some(c),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Part {
    Text(String),
    /// Base64 image data.
    Image { mime: String, data: String },
    /// A base64 document (PDF). Only Anthropic, Gemini and OpenAI read these natively.
    Document { mime: String, name: String, data: String },
    /// Model reasoning. `signature` (Anthropic, Gemini) and `opaque` (a Responses reasoning
    /// item, or an Anthropic redacted block) must go back to the provider unchanged.
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<Value>,
    },
    ToolCall(ToolCall),
    ToolResult(ToolResult),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    /// Gemini's `thoughtSignature` for this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    /// `Text` and `Image` parts only.
    pub content: Vec<Part>,
    #[serde(default)]
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(call: &ToolCall, text: impl Into<String>, is_error: bool) -> Self {
        ToolResult {
            call_id: call.id.clone(),
            name: call.name.clone(),
            content: vec![Part::Text(text.into())],
            is_error,
        }
    }

    pub fn joined_text(&self) -> String {
        let mut out = String::new();
        for p in &self.content {
            if let Part::Text(t) = p {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// A JSON Schema object.
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum ToolChoice {
    #[default]
    Auto,
    Required,
    None,
    Tool(String),
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub system: Vec<SystemBlock>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub tool_choice: ToolChoice,
    /// Offer the provider's own web search (Anthropic `web_search`, OpenAI Responses
    /// `web_search`, Gemini `google_search`). The provider runs it inside the same reply, so no
    /// tool call comes back. Wire formats without one ignore this.
    pub web_search: bool,
    /// Groups requests that share a prefix (OpenAI `prompt_cache_key`).
    pub cache_key: Option<String>,
}

impl Request {
    /// One system prompt and one user message.
    pub fn simple(system: &str, user: impl Into<String>) -> Request {
        Request {
            system: vec![SystemBlock::new(system)],
            messages: vec![Message::user(user)],
            ..Default::default()
        }
    }
}

/// Token counts of one call. `input` includes the cached buckets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    /// Cost the endpoint itself reported, in USD.
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    Other(String),
}

impl StopReason {
    pub fn label(&self) -> &str {
        match self {
            StopReason::EndTurn => "end_turn",
            StopReason::ToolUse => "tool_use",
            StopReason::MaxTokens => "max_tokens",
            StopReason::Refusal => "refusal",
            StopReason::Other(s) => s,
        }
    }
}

/// Why a provider declined a request, parsed from untrusted server text: the category is an
/// allowlisted code, the explanation is bounded, the model id is charset-limited.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_model: Option<String>,
}

impl StopDetails {
    pub const MAX_EXPLANATION: usize = 500;
    const CATEGORIES: [&'static str; 12] = [
        "cyber", "bio", "chem", "csam", "violence", "self_harm", "safety", "recitation", "blocklist",
        "prohibited_content", "spii", "image_safety",
    ];

    /// Clean raw server fields; `None` when nothing usable remains. Unknown categories become `other`.
    pub fn sanitize(category: Option<&str>, explanation: Option<&str>, recommended_model: Option<&str>) -> Option<Self> {
        let category = category.map(str::trim).filter(|c| !c.is_empty()).map(|c| {
            let c = c.to_ascii_lowercase();
            if Self::CATEGORIES.contains(&c.as_str()) { c } else { "other".to_owned() }
        });
        let explanation = explanation
            .map(|e| e.chars().filter(|c| !c.is_control() || *c == '\n').collect::<String>())
            .map(|e| e.trim().chars().take(Self::MAX_EXPLANATION).collect::<String>())
            .filter(|e| !e.is_empty());
        let recommended_model = recommended_model
            .map(str::trim)
            .filter(|m| !m.is_empty() && m.len() <= 100 && m.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/@".contains(c)))
            .map(str::to_owned);
        let d = StopDetails { category, explanation, recommended_model };
        (d != StopDetails::default()).then_some(d)
    }
}

/// The user-facing line for a refusal. Plain text only: the explanation is the server's.
pub fn refusal_text(details: Option<&StopDetails>) -> String {
    let mut text = "The model declined this request.".to_owned();
    if let Some(d) = details {
        if let Some(c) = &d.category {
            text = format!("The model declined this request ({c}).");
        }
        if let Some(e) = &d.explanation {
            text = format!("{text} {e}");
        }
    }
    text
}

/// A provider that served a call with a different model than the one asked for (Anthropic
/// server-side fallback). Parsed from untrusted server text, so every field is sanitized.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_model: Option<String>,
    /// An allowlisted code, as in [`StopDetails`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_category: Option<String>,
    /// The turn was routed by an earlier fallback (`usage.iterations` says `fallback_message`),
    /// not by a `fallback` block in this reply.
    #[serde(default)]
    pub sticky: bool,
}

impl FallbackInfo {
    pub fn sanitize(from: Option<&str>, to: Option<&str>, category: Option<&str>, sticky: bool) -> Self {
        FallbackInfo {
            from_model: from.and_then(clean_model_id),
            to_model: to.and_then(clean_model_id),
            trigger_category: StopDetails::sanitize(category, None, None).and_then(|d| d.category),
            sticky,
        }
    }
}

/// A model id from a server, kept only if it is short and made of id characters.
pub fn clean_model_id(m: &str) -> Option<String> {
    let m = m.trim();
    (!m.is_empty() && m.len() <= 100 && m.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/@".contains(c))).then(|| m.to_owned())
}

/// The model id without a provider prefix and a trailing snapshot marker: `-20251001`,
/// `-2025-04-16`, `@20251001`, `-0613` (MMDD), Gemini `-preview-05-20` / `-preview-09-2025`,
/// `-latest`, and a 3-digit revision (`-001`) only after a word such as `flash` or `pro`, so a
/// number that is part of a name (`llama-3-405`) is never dropped.
fn model_family(m: &str) -> String {
    let m = m.trim().to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    let m = m.split('@').next().unwrap_or(m);
    let digits = |p: &str, n: usize| p.len() == n && p.bytes().all(|b| b.is_ascii_digit());
    let mut parts: Vec<&str> = m.split('-').collect();
    loop {
        let n = parts.len();
        let last = if n >= 2 { parts[n - 1] } else { "" };
        if n >= 4 && parts[n - 3] == "preview" && digits(parts[n - 2], 2) && (digits(last, 2) || digits(last, 4)) {
            parts.truncate(n - 3);
        } else if n >= 4 && digits(last, 2) && digits(parts[n - 2], 2) && digits(parts[n - 3], 4) {
            parts.truncate(n - 3);
        } else if n >= 2 && (digits(last, 8) || digits(last, 4) || last == "latest") {
            parts.truncate(n - 1);
        } else if n >= 3 && digits(last, 3) && parts[n - 2].bytes().all(|b| b.is_ascii_alphabetic()) {
            parts.truncate(n - 1);
        } else {
            break;
        }
    }
    parts.join("-")
}

/// Whether `served` is a different model than `requested`, not just the same one under a dated
/// snapshot id. Unknown or empty ids are never "routed".
pub fn model_routed(requested: &str, served: &str) -> bool {
    !requested.trim().is_empty() && !served.trim().is_empty() && model_family(requested) != model_family(served)
}

/// The final result of a call.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub message: Message,
    pub usage: Option<Usage>,
    pub stop: StopReason,
    /// Why the provider refused, when `stop` is `Refusal` and it said.
    pub stop_details: Option<StopDetails>,
    pub model: Option<String>,
    /// Set when the provider routed this call to another model.
    pub fallback: Option<FallbackInfo>,
    /// Claude subscription usage, from the response headers of a Claude login.
    pub plan: Option<PlanUsage>,
}

impl Response {
    /// The model that served this reply when it is not the one asked for: the fallback's target,
    /// else the reported model if it is a different model (not just a dated snapshot of the same one).
    pub fn served_model(&self, requested: &str) -> Option<String> {
        let served = self.fallback.as_ref().and_then(|f| f.to_model.as_deref()).or(self.model.as_deref())?;
        let served = clean_model_id(served)?;
        model_routed(requested, &served).then_some(served)
    }
}

/// One Claude subscription window: the fraction used (0 to 1) and when it resets (unix seconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanWindow {
    pub utilization: f64,
    pub resets_at: i64,
}

/// Claude subscription limits, from Anthropic's `anthropic-ratelimit-unified-*` response headers
/// (sent to Claude logins, not to API keys).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PlanUsage {
    pub five_hour: Option<PlanWindow>,
    pub seven_day: Option<PlanWindow>,
    /// The plan's limits are used up and requests bill extra usage.
    pub using_overage: bool,
    /// When the binding limit resets (unix seconds).
    pub resets_at: Option<i64>,
}

impl PlanUsage {
    /// Read the headers through `get`; `None` when there are none.
    pub fn from_headers<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Option<PlanUsage> {
        const P: &str = "anthropic-ratelimit-unified-";
        let h = |name: &str| get(&format!("{P}{name}")).map(str::trim);
        let window = |w: &str| {
            Some(PlanWindow {
                utilization: h(&format!("{w}-utilization"))?.parse().ok()?,
                resets_at: h(&format!("{w}-reset"))?.parse().ok()?,
            })
        };
        let u = PlanUsage {
            five_hour: window("5h"),
            seven_day: window("7d"),
            // Past the plan ("rejected"), a request that still goes through runs on extra usage.
            using_overage: h("status").is_some_and(|s| s == "rejected") && h("overage-status").is_some_and(|s| s.starts_with("allowed")),
            resets_at: h("reset").and_then(|r| r.parse().ok()),
        };
        (u.five_hour.is_some() || u.seven_day.is_some() || u.resets_at.is_some()).then_some(u)
    }
}

/// Progress while a reply streams.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Text(String),
    Reasoning(String),
    /// A tool call whose arguments are complete. Sent after the stream ends, in order.
    ToolCall(ToolCall),
    /// The provider ran its own web search for this query while the reply streamed.
    Search(String),
    Retrying { attempt: u32, max: u32, reason: String },
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}{}", status.map(|s| format!(" (HTTP {s})")).unwrap_or_default())]
pub struct Error {
    pub message: String,
    pub status: Option<u16>,
    pub code: Option<String>,
    pub retryable: bool,
    pub cancelled: bool,
    /// The server's `Retry-After`, in seconds: it knows when the limit resets, a backoff only guesses.
    pub retry_after: Option<u64>,
    /// What the server's own text said that a caller acts on, read before the words were dropped.
    pub hints: Hints,
}

/// The recoveries the text of a server's error asks for (read from the raw text in
/// [`Error::from_response`]). Independent: one text can say both, and each caller takes its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hints {
    /// Cloud Code wants a project id: look it up and ask again.
    pub project_required: bool,
    /// The model cannot do adaptive thinking: ask again with a token budget.
    pub adaptive_refused: bool,
    /// Preserved thinking is signed against the prefix it was made under, and system, tools or an
    /// earlier message has changed since: ask again once with the bad blocks dropped.
    pub prefix_mismatch: bool,
    /// A 429 that names a used-up quota or spend limit: it needs payment or credit, like a 402.
    pub billing: bool,
    /// When the limit clears (epoch seconds), from a time the response stated in a header or field and
    /// counted from its arrival. Read it through [`Error::resets_at`].
    pub resets_at: Option<u64>,
}

/// The `code` an error carries once its HTTP status and text say the prompt did not fit.
pub const CONTEXT_OVERFLOW_CODE: &str = "context_length_exceeded";

/// The error kind of a limit that clears by itself.
const RATE_LIMIT: &str = "rate_limit";

const GROK_HINT: &str = " (the plan's usage is used up, or this account has no Grok subscription)";

/// Grok's proxy answers a spent plan, or an account without one, with a bare 403.
fn grok_hint(status: u16, raw: &str) -> &'static str {
    if status == 403 && raw.contains("active Grok subscription") { GROK_HINT } else { "" }
}

/// The recovery an error's own text asks for (a stream error has no status: only the status-free one applies).
pub(crate) fn hints(status: Option<u16>, raw: &str) -> Hints {
    let lower = raw.to_ascii_lowercase();
    Hints {
        project_required: matches!(status, Some(400 | 403))
            && lower.contains("project")
            && ["required", "missing", "provide"].iter().any(|w| lower.contains(w)),
        adaptive_refused: crate::wire::anthropic::refuses_adaptive(raw),
        prefix_mismatch: status == Some(400) && lower.contains("bound to a different conversation"),
        // Never read from the text: see `Error::from_answer` and `Client::attempt`.
        billing: false,
        resets_at: None,
    }
}

/// Whether a 400/413 answer says the prompt did not fit: the provider's phrases, read from its own text.
fn says_overflow(status: u16, raw: &str) -> bool {
    if status != 400 && status != 413 {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "context_length_exceeded",
        "prompt is too long",
        "maximum context length",
        "context length exceeded",
        "context window exceeded",
        "input is too long",
        "exceeds context length",
        // llama.cpp's server: "the request exceeds the available context size, try increasing it".
        "exceeds the available context size",
        "exceed_context_size_error",
        // Gufo and other local servers answer an oversized prompt with a 413.
        "prompt too large",
        "prompt is too large",
    ];
    PHRASES.iter().any(|p| lower.contains(p))
}

impl Error {
    fn http_diagnosis(&self) -> Option<(&'static str, &'static str)> {
        Some(match self.status? {
            401 => ("auth", "The provider refused the key or sign-in. Check your key or sign-in."),
            402 => ("billing", "The provider needs payment or credit."),
            429 if self.hints.billing => ("billing", "The provider needs payment or credit."),
            403 => ("forbidden", "The provider does not allow this request for this account or model."),
            404 | 410 => ("model_unavailable", "The model or endpoint is unavailable. Pick another model or check the address."),
            429 => (RATE_LIMIT, "The provider is limiting requests."),
            500..=599 => ("overloaded", "The provider had a problem. Try again later."),
            _ => return None,
        })
    }

    /// Patchbay's error kind for this HTTP status (and, for a 429, the limit it named), or for the
    /// plan limit a stream reported by its code.
    pub fn error_kind(&self) -> Option<&'static str> {
        match self.http_diagnosis() {
            Some((kind, _)) => Some(kind),
            None => self.code.as_deref().filter(|c| errbody::is_plan_limit(c)).map(|_| RATE_LIMIT),
        }
    }

    /// When a rate or usage limit clears (epoch seconds), if the response said so. `None` for every
    /// other kind of error, whatever its response stated.
    pub fn resets_at(&self) -> Option<u64> {
        self.hints.resets_at.filter(|_| self.error_kind() == Some(RATE_LIMIT))
    }

    pub fn new(message: impl Into<String>) -> Self {
        Error { message: message.into(), status: None, code: None, retryable: false, cancelled: false, retry_after: None, hints: Hints::default() }
    }

    pub fn cancelled() -> Self {
        Error { message: "cancelled".into(), status: None, code: None, retryable: false, cancelled: true, retry_after: None, hints: Hints::default() }
    }

    /// An HTTP error whose `message` is our own text or a provider's, taken as it is. What a server
    /// answered goes through [`Error::from_response`], which never keeps its words.
    pub fn http(status: u16, message: impl Into<String>) -> Self {
        let mut message: String = message.into();
        let code = says_overflow(status, &message).then(|| CONTEXT_OVERFLOW_CODE.to_owned());
        message.push_str(grok_hint(status, &message));
        Error {
            message,
            status: Some(status),
            code,
            retryable: matches!(status, 408 | 409 | 425 | 429) || status >= 500,
            cancelled: false,
            retry_after: None, hints: Hints::default(),
        }
    }

    /// The error for a server's answer `status` with `body` (`raw` is the human text it carries, and
    /// `server_code` the code it named), classified here from the RAW text and then reduced: the
    /// message keeps only what [`errbody`] allows (the status, and a documented code or type), so a
    /// credential the server echoed reaches no chat error, request log or synced row. Overflow (a
    /// `code`), the Grok hint and `retryable` are read before the words are dropped; the caller reads
    /// `Retry-After` and the retry phrases from the same raw text. `PATCHBAY_DEBUG_ERROR_BODIES=1`
    /// keeps the raw (clipped) body in the message.
    pub fn from_response(status: u16, server_code: Option<&str>, raw: &str, body: &str) -> Self {
        Self::from_response_with(status, server_code, raw, body, errbody::debug())
    }

    /// [`Error::from_response`] with the debug flag given (it is read once per process, so tests pass it).
    pub fn from_response_with(status: u16, server_code: Option<&str>, raw: &str, body: &str, debug: bool) -> Self {
        Self::from_answer(status, server_code, raw, body, false, debug)
    }

    /// [`Error::from_response_with`] for a caller that has the whole response: `resets` is whether it
    /// (headers included) states a usable time at which the limit clears.
    pub(crate) fn from_answer(status: u16, server_code: Option<&str>, raw: &str, body: &str, resets: bool, debug: bool) -> Self {
        let mut e = Error::http(status, raw);
        // llama.cpp names the overflow in the error's `type`, not its message or code.
        if e.code.is_none() && status == 400 && body.contains("exceed_context_size_error") {
            e.code = Some(CONTEXT_OVERFLOW_CODE.to_owned());
        }
        e.hints = hints(Some(status), raw);
        // A spent quota or spend limit does not clear in a retry's wait, so a 429 that names one is final.
        if let Some(limit) = (status == 429).then(|| errbody::spent_limit(body)).flatten() {
            e.retryable = false;
            // An OpenCode limit that says when it resets needs waiting, not payment. No other recovery
            // applies: each of them asks again.
            e.hints = Hints { billing: limit == errbody::SpentLimit::Billing || !resets, ..Hints::default() };
        }
        // Overflow read from the provider's words (it named no code) is still said, in our own words.
        let overflow = if e.is_context_overflow() { " (the prompt did not fit the model's context window)" } else { "" };
        e.message = if e.hints.prefix_mismatch {
            "the saved thinking no longer matches this conversation's system prompt, tools or earlier messages (the model rejected it as bound to a different conversation); start a new session or switch models".to_owned()
        } else {
            format!("error response{}{overflow}{}", errbody::detail_with(body, debug), grok_hint(status, raw))
        };
        if e.code.is_none() {
            e.code = match server_code {
                Some(c) => errbody::known_code(c),
                None => serde_json::from_str(body).ok().and_then(|v| errbody::type_code(&v)),
            };
        }
        // What the code means says more than the status does.
        let sentence = e.code.as_deref().and_then(errbody::sentence).or(e.http_diagnosis().map(|(_, s)| s));
        if let Some(sentence) = sentence {
            e.message = format!("{sentence} {}", e.message);
        }
        e
    }

    /// Whether an API error says the prompt did not fit (provider context overflow). Gates on HTTP 400
    /// or 413 and a code set at construction, from the provider's code or its phrases.
    pub fn is_context_overflow(&self) -> bool {
        matches!(self.status, Some(400 | 413)) && self.code.as_deref() == Some(CONTEXT_OVERFLOW_CODE)
    }

    /// Whether the request body was too big for the provider (HTTP 413 whatever the body says, or
    /// the `request_too_large` code). Not a token overflow, but shrinking the history cures it too.
    pub fn is_request_too_large(&self) -> bool {
        self.status == Some(413) || self.code.as_deref() == Some("request_too_large")
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_gives_safe_sentence_and_kind() {
        let _flag = errbody::testing::debug_flag(false);
        let raw = "sk-test-ECHOED-KEY";
        let body = r#"{"error":{"message":"sk-test-ECHOED-KEY","code":"model_not_found","type":"sk-test-ECHOED-KEY"}}"#;
        for (status, kind, sentence, retryable) in [
            (401, Some("auth"), "The provider refused the key or sign-in. Check your key or sign-in.", false),
            (402, Some("billing"), "The provider needs payment or credit.", false),
            (403, Some("forbidden"), "The provider does not allow this request for this account or model.", false),
            (404, Some("model_unavailable"), "The model or endpoint is unavailable. Pick another model or check the address.", false),
            (410, Some("model_unavailable"), "The model or endpoint is unavailable. Pick another model or check the address.", false),
            (418, None, "", false),
            (429, Some("rate_limit"), "The provider is limiting requests.", true),
            (500, Some("overloaded"), "The provider had a problem. Try again later.", true),
            (529, Some("overloaded"), "The provider had a problem. Try again later.", true),
            (599, Some("overloaded"), "The provider had a problem. Try again later.", true),
        ] {
            let e = Error::from_response(status, Some("model_not_found"), raw, body);
            assert_eq!(e.error_kind(), kind, "HTTP {status}");
            let prefix = if sentence.is_empty() { String::new() } else { format!("{sentence} ") };
            assert_eq!(e.to_string(), format!("{prefix}error response (code model_not_found) (HTTP {status})"));
            assert_eq!(e.retryable, retryable, "HTTP {status}");
        }
        let unknown = Error::from_response(418, Some(raw), raw, raw);
        assert_eq!(unknown.to_string(), "error response (error body not shown; PATCHBAY_DEBUG_ERROR_BODIES=1 shows it) (HTTP 418)");
    }

    #[test]
    fn snapshot_ids_are_not_routing_but_other_models_are() {
        for (a, b) in [
            ("claude-opus-5-5", "claude-opus-5-5-20261001"),
            ("gpt-5", "gpt-5-2026-08-07"),
            ("gemini-2.5-flash", "gemini-2.5-flash-001"),
            ("claude-haiku-4-5@20251001", "claude-haiku-4-5"),
            ("anthropic/claude-opus-5-5", "claude-opus-5-5-20261001"),
            ("gpt-5-latest", "gpt-5"),
            ("gpt-4", "gpt-4-0613"),
            ("gemini-2.5-flash", "gemini-2.5-flash-preview-05-20"),
            ("gemini-2.5-flash", "gemini-2.5-flash-preview-09-2025"),
        ] {
            assert!(!model_routed(a, b), "{a} vs {b}");
        }
        for (a, b) in [
            ("claude-opus-5-5", "claude-opus-4-8"),
            ("claude-opus-5-5", "claude-sonnet-5-5-20261001"),
            ("gpt-5", "gpt-5-mini-2026-08-07"),
            ("gemini-2.5-pro", "gemini-2.5-flash"),
            ("gpt-4", "gpt-4-turbo-2024-04-09"),
            ("gpt-4", "gpt-4o-0513"),
            ("llama-3-405", "llama-3"),
            ("gemini-2.5-flash", "gemini-2.5-flash-lite-preview-06-17"),
            ("gpt-5", "gpt-5-mini"),
        ] {
            assert!(model_routed(a, b), "{a} vs {b}");
        }
        assert!(!model_routed("gpt-5", "") && !model_routed("", "gpt-5"));
    }

    #[test]
    fn a_grok_403_says_what_it_means() {
        let e = Error::http(403, "You have either run out of available resources or do not have an active Grok subscription.");
        assert!(e.message.contains("usage is used up"), "{}", e.message);
        assert!(!e.retryable);
        assert_eq!(Error::http(403, "forbidden").message, "forbidden");
    }

    /// pb-20261203-17: a server's answer keeps its status and a documented code or type, never its words;
    /// what the words said (overflow, the Grok hint) is read before they are dropped.
    #[test]
    fn a_response_keeps_its_status_and_a_known_code_never_its_words() {
        let raw = "bad key sk-ant-ECHOED; prompt is too long";
        let echo = r#"{"error":{"message":"bad key sk-ant-ECHOED; prompt is too long","code":"violet_river","type":"invalid_request_error"}}"#;
        let e = Error::from_response_with(400, Some("violet_river"), raw, echo, false);
        assert_eq!(e.to_string(), "error response (type invalid_request_error) (the prompt did not fit the model's context window) (HTTP 400)");
        assert!(!format!("{e:?}").contains("ECHOED") && !format!("{e:?}").contains("violet_river"), "{e:?}");
        assert!(e.is_context_overflow(), "read from the phrase before the words were dropped");
        assert_eq!(e.code.as_deref(), Some(CONTEXT_OVERFLOW_CODE));

        // The server's own documented code is kept, and says overflow too.
        let by_code = r#"{"error":{"message":"ECHOED","code":"context_length_exceeded"}}"#;
        let e = Error::from_response_with(400, Some("context_length_exceeded"), "ECHOED", by_code, false);
        assert!(e.is_context_overflow() && !e.to_string().contains("ECHOED"), "{e}");
        // A code that is not documented is dropped, and then there is no overflow to read.
        let e = Error::from_response_with(400, Some("violet_river"), "ECHOED", r#"{"error":{"code":"violet_river"}}"#, false);
        assert_eq!((e.code.clone(), e.is_context_overflow()), (None, false));
        // Not a 400/413: never overflow, whatever it says.
        assert!(!Error::from_response_with(429, None, raw, echo, false).is_context_overflow());
        // The recoveries the text asks for are read before it is dropped.
        let p = Error::from_response_with(403, None, "Cloud Code: a project is required KSECRET", "{}", false);
        assert_eq!((p.hints, p.message.contains("KSECRET")), (Hints { project_required: true, ..Hints::default() }, false));
        let a = Error::from_response_with(400, None, "adaptive thinking is not supported on this model KSECRET", "{}", false);
        assert_eq!((a.hints, a.message.contains("KSECRET")), (Hints { adaptive_refused: true, ..Hints::default() }, false));
        assert_eq!(Error::from_response_with(401, None, "a project is required", "{}", false).hints, Hints::default(), "only on 400/403");
        assert_eq!(Error::from_response_with(400, None, "nothing special", "{}", false).hints, Hints::default());
        // One text can say both: each recovery is judged on its own.
        let both = Error::from_response_with(400, None, "the project field is required; adaptive thinking is not supported", "{}", false);
        assert_eq!(both.hints, Hints { project_required: true, adaptive_refused: true, ..Hints::default() });
        // An overflow the provider only worded (no code) is still named in the message, in our words.
        let worded = Error::from_response_with(400, None, "KSECRET: prompt is too long", r#"{"error":{"message":"KSECRET: prompt is too long"}}"#, false);
        assert!(worded.is_context_overflow() && worded.to_string().contains("did not fit") && !worded.to_string().contains("KSECRET"), "{worded}");
        // The Grok hint is ours, added after the words are dropped.
        let g = Error::from_response_with(403, None, "no active Grok subscription ECHOED", "no active Grok subscription ECHOED", false);
        assert!(g.message.contains("usage is used up") && !g.message.contains("ECHOED"), "{}", g.message);
        // Retryable is read from the status as before.
        assert!(Error::from_response_with(429, None, "x", "{}", false).retryable);
        // Only the debug flag brings the body back.
        let d = Error::from_response_with(401, None, "ECHOED", r#"{"error":{"message":"ECHOED"}}"#, true);
        assert!(d.message.contains("ECHOED"), "{}", d.message);
    }

    /// These names leave the status-based retry rules in place, except for OpenCode credit errors on 429.
    #[test]
    fn a_listed_code_or_type_decides_no_retry() {
        let _flag = errbody::testing::debug_flag(false);
        let names = [
            "inference_failed", "conflict_error", "misalignment_policy_violation", "service_unavailable_error", "server_is_overloaded",
            "previous_response_not_found", "overloaded_error", "request_too_large", "MissingSessionID", "CreditsError",
        ];
        for status in [400, 401, 402, 403, 404, 408, 409, 410, 413, 422, 425, 429, 500, 502, 503, 504, 529] {
            let plain = Error::from_response(status, None, "x", r#"{"error":{"message":"x"}}"#);
            assert_eq!(plain.retryable, matches!(status, 408 | 409 | 425 | 429) || status >= 500, "HTTP {status}");
            for name in names {
                for field in ["code", "type"] {
                    let body = format!(r#"{{"error":{{"message":"x","{field}":"{name}"}}}}"#);
                    let e = Error::from_response(status, (field == "code").then_some(name), "x", &body);
                    let acts = |e: &Error| (e.retryable, e.error_kind(), e.hints, e.is_context_overflow());
                    let expected = if (status, field, name) == (429, "type", "CreditsError") {
                        (false, Some("billing"), Hints { billing: true, ..Hints::default() }, false)
                    } else {
                        acts(&plain)
                    };
                    assert_eq!(acts(&e), expected, "HTTP {status} {field} {name}");
                    // The one code that is acted on, and only from the code field, as before.
                    let too_large = status == 413 || (field == "code" && name == "request_too_large");
                    assert_eq!(e.is_request_too_large(), too_large, "HTTP {status} {field} {name}");
                }
            }
        }
    }

    #[test]
    fn a_documented_code_or_type_says_what_it_means() {
        let _flag = errbody::testing::debug_flag(false);
        for (status, code, body, text, kept) in [
            (409, None, r#"{"type":"error","error":{"type":"conflict_error","message":"ECHOED"}}"#,
             "The request conflicts with the current state of a resource. error response (type conflict_error) (HTTP 409)", Some("conflict_error")),
            (403, Some("misalignment_policy_violation"), r#"{"error":{"type":"invalid_request_error","code":"misalignment_policy_violation","message":"ECHOED"}}"#,
             "The provider's safety monitoring blocked this request. error response (code misalignment_policy_violation, type invalid_request_error) (HTTP 403)",
             Some("misalignment_policy_violation")),
            (503, Some("server_is_overloaded"), r#"{"error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"ECHOED"}}"#,
             "The model is temporarily overloaded. Try again later. error response (code server_is_overloaded, type service_unavailable_error) (HTTP 503)",
             Some("server_is_overloaded")),
            (400, None, r#"{"type":"error","error":{"type":"MissingSessionID","message":"ECHOED"}}"#,
             "The provider needs a session id with the request. error response (type MissingSessionID) (HTTP 400)", Some("MissingSessionID")),
            // Not a refused key, whatever the status says.
            (401, None, r#"{"type":"error","error":{"type":"CreditsError","message":"ECHOED"}}"#,
             "The provider needs payment or credit. error response (type CreditsError) (HTTP 401)", Some("CreditsError")),
            // No documented meaning: the code shows and the status alone speaks.
            (400, Some("inference_failed"), r#"{"error":{"code":"inference_failed","message":"ECHOED"}}"#,
             "error response (code inference_failed) (HTTP 400)", Some("inference_failed")),
            (410, Some("inference_failed"), r#"{"error":{"code":"inference_failed","message":"ECHOED"}}"#,
             "The model or endpoint is unavailable. Pick another model or check the address. error response (code inference_failed) (HTTP 410)", Some("inference_failed")),
            // An unlisted code hides itself and its place is not taken by the type.
            (409, Some("ECHOED"), r#"{"error":{"type":"conflict_error","code":"ECHOED"}}"#, "error response (type conflict_error) (HTTP 409)", None),
        ] {
            let e = Error::from_response(status, code, "ECHOED", body);
            assert_eq!((e.to_string().as_str(), e.code.as_deref()), (text, kept), "{body}");
            assert!(!format!("{e:?}").contains("ECHOED"), "{e:?}");
        }
    }

    #[test]
    fn context_overflow_error_classification() {
        // Positives: HTTP 400 or 413 + code context_length_exceeded or specific phrases.
        let mut e = Error::http(400, "invalid request");
        e.code = Some("context_length_exceeded".into());
        assert!(e.is_context_overflow());

        for phrase in [
            "context_length_exceeded",
            "This model's maximum context length is 128000 tokens",
            "prompt is too long: 205000 tokens > 200000 maximum",
            "Context length exceeded",
            "context window exceeded",
            "Input is too long for this model",
            "message exceeds context length",
            "the request exceeds the available context size, try increasing it",
            "Request or prompt too large",
        ] {
            assert!(Error::http(400, phrase).is_context_overflow(), "{phrase}");
            assert!(Error::http(413, phrase).is_context_overflow(), "{phrase} (413)");
        }

        // Negatives:
        // 1. HTTP 429 quota / rate limit (must never trigger compaction)
        assert!(!Error::http(429, "quota exceeds the limit").is_context_overflow());
        assert!(!Error::http(429, "prompt is too long").is_context_overflow());
        // 2. HTTP 400 unrelated invalid_request
        assert!(!Error::http(400, "invalid_request_error: unrecognized field 'foo'").is_context_overflow());
        assert!(!Error::http(400, "parameter 'messages' is required").is_context_overflow());
        // 3. Gemini "Request payload size exceeds the limit" is a byte-payload size limit (e.g. giant image/upload),
        // not a context token overflow, and does not match the prompt/context length phrases.
        assert!(!Error::http(400, "Request payload size exceeds the limit: 10485760 bytes").is_context_overflow());
        // 4. Generic dropped phrases: "exceeds the limit" and "too many tokens"
        assert!(!Error::http(400, "exceeds the limit").is_context_overflow());
        assert!(!Error::http(400, "too many tokens").is_context_overflow());
        // 5. Non-400/413 status codes even with matching phrases
        assert!(!Error::http(401, "prompt is too long").is_context_overflow());
        assert!(!Error::http(403, "maximum context length").is_context_overflow());
        assert!(!Error::http(404, "context_length_exceeded").is_context_overflow());
        assert!(!Error::http(500, "context window exceeded").is_context_overflow());
        assert!(!Error::new("prompt is too long").is_context_overflow()); // status: None

        // A bare 413 is request-too-large, not a context overflow; other statuses are neither.
        let bare = Error::http(413, "");
        assert!(bare.is_request_too_large() && !bare.is_context_overflow());
        assert!(Error::from_response_with(400, Some("request_too_large"), "x", "{}", false).is_request_too_large());
        for s in [400, 401, 403, 429, 500] {
            assert!(!Error::http(s, "").is_request_too_large(), "{s}");
        }
        assert!(!Error::new("x").is_request_too_large());

        // llama.cpp names the overflow only in the error's type.
        let llama = r#"{"error":{"code":400,"message":"ECHOED","type":"exceed_context_size_error","n_prompt_tokens":300000,"n_ctx":262144}}"#;
        assert!(Error::from_response_with(400, None, "ECHOED", llama, false).is_context_overflow());
        assert!(!Error::from_response_with(500, None, "ECHOED", llama, false).is_context_overflow());
    }

    #[test]
    fn plan_usage_comes_from_the_unified_headers() {
        let headers = [
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.07"),
            ("anthropic-ratelimit-unified-5h-reset", "1774933200"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.53"),
            ("anthropic-ratelimit-unified-7d-reset", "1775400000"),
        ];
        let get = |n: &str| headers.iter().find(|(k, _)| *k == n).map(|(_, v)| *v);
        let u = PlanUsage::from_headers(get).unwrap();
        assert_eq!(u.five_hour, Some(PlanWindow { utilization: 0.07, resets_at: 1774933200 }));
        assert_eq!(u.seven_day.unwrap().utilization, 0.53);
        assert!(!u.using_overage);

        let over = [("anthropic-ratelimit-unified-status", "rejected"), ("anthropic-ratelimit-unified-overage-status", "allowed"), ("anthropic-ratelimit-unified-reset", "1774933200")];
        let u = PlanUsage::from_headers(|n| over.iter().find(|(k, _)| *k == n).map(|(_, v)| *v)).unwrap();
        assert!(u.using_overage);
        assert_eq!(u.resets_at, Some(1774933200));

        assert_eq!(PlanUsage::from_headers(|_| None), None);
    }
}
