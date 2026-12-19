use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};
use reqwest::{header, Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::{json, Value};
use tokio::sync::mpsc;

const MAX_JSON: usize = 2 * 1024 * 1024;
const MAX_ERROR_BODY: usize = 8 * 1024;
const MAX_ERROR_TEXT: usize = 200;
const ORIGIN: &str = "https://api.cursor.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct Client {
    http: reqwest::Client,
    /// Kept only to redact it from upstream error text.
    key: String,
    #[cfg(test)]
    fixture_origin: Option<Url>,
}

pub(super) struct Event {
    pub id: Option<String>,
    pub kind: String,
    pub data: Value,
}

impl Client {
    pub(super) fn new(key: String) -> Result<Self> {
        Self::with_builder(key, reqwest::Client::builder().https_only(true))
    }

    fn with_builder(key: String, builder: reqwest::ClientBuilder) -> Result<Self> {
        ensure!(
            !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()),
            "Invalid Grok Build Cloud API key"
        );
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| anyhow!("Invalid Grok Build Cloud API key"))?;
        authorization.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization);
        let http = builder
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(REQUEST_TIMEOUT)
            .read_timeout(STREAM_IDLE_TIMEOUT)
            .build()
            .map_err(|_| anyhow!("Could not initialize the Grok Build Cloud HTTP client"))?;
        Ok(Self {
            http,
            key,
            #[cfg(test)]
            fixture_origin: None,
        })
    }

    pub(super) async fn models(&self) -> Result<Vec<String>> {
        let response = request_json(&self.key, self.request(Method::GET, &["models"])?).await?;
        let items = response["items"]
            .as_array()
            .ok_or_else(|| anyhow!("Grok Build Cloud returned an invalid model list"))?;
        items
            .iter()
            .map(|item| required_id(&item["id"], "model"))
            .collect()
    }

    pub(super) async fn create(
        &self,
        prompt: &str,
        repo: &str,
        starting_ref: &str,
        model: &str,
        target: &str,
        name: &str,
    ) -> Result<(String, String)> {
        // docs.cursor.com Cloud Agents API: a model without a default variant needs
        // model.params, so send the default variant's params from GET /v1/models.
        // Nothing is dispatched until POST /agents, so any failure here is safe to retry.
        let listing = request_json(&self.key, self.request(Method::GET, &["models"])?)
            .await
            .map_err(|error| NotDispatched::wrap("Could not list Grok Build Cloud models", &error))?;
        let params = variant_params(&listing, model)
            .map_err(|error| NotDispatched::wrap("Could not use the Grok Build Cloud model variant", &error))?;
        let body = create_body(prompt, repo, starting_ref, model, &params, target, name)?;
        let response = request_json(&self.key, self.request(Method::POST, &["agents"])?.json(&body)).await?;
        Ok((
            required_id(&response["agent"]["id"], "agent")?,
            required_id(&response["run"]["id"], "run")?,
        ))
    }

    pub(super) async fn followup(&self, agent: &str, prompt: &str) -> Result<String> {
        ensure!(!prompt.trim().is_empty(), "A follow-up prompt is required");
        let response = request_json(
            &self.key,
            self.request(Method::POST, &["agents", agent, "runs"])?
                .json(&json!({ "prompt": { "text": prompt } })),
        )
        .await?;
        required_id(&response["run"]["id"], "run")
    }

    pub(super) async fn get(&self, agent: &str, run: &str) -> Result<Value> {
        request_json(&self.key, self.request(Method::GET, &["agents", agent, "runs", run])?).await
    }

    pub(super) async fn cancel(&self, agent: &str, run: &str) -> Result<()> {
        let request = self
            .request(Method::POST, &["agents", agent, "runs", run, "cancel"])?
            .timeout(REQUEST_TIMEOUT);
        check_status(send(request).await?.status())
    }

    pub(super) async fn stream(
        &self,
        agent: &str,
        run: &str,
        cursor: Option<&str>,
        tx: mpsc::Sender<Event>,
    ) -> Result<()> {
        let mut request = self
            .request(Method::GET, &["agents", agent, "runs", run, "stream"])?
            .header(header::ACCEPT, "text/event-stream");
        // A cursor the server sent that is not a valid header value is dropped, not sent.
        if let Some(cursor) = cursor.filter(|c| c.len() <= 256 && c.chars().all(|c| c.is_ascii_graphic())) {
            request = request.header("Last-Event-ID", cursor);
        }

        let response = tokio::select! {
            response = send(request) => response?,
            _ = tx.closed() => return Ok(()),
        };
        if response.status() == StatusCode::GONE {
            let _ = tx
                .send(Event {
                    id: None,
                    kind: "expired".into(),
                    data: Value::Null,
                })
                .await;
            return Ok(());
        }
        let mut response = check_response(response, &self.key).await?;

        let mut decoder = EventDecoder::default();
        loop {
            let chunk = tokio::select! {
                chunk = response.chunk() => chunk.map_err(|_| anyhow!("Grok Build Cloud stream disconnected"))?,
                _ = tx.closed() => return Ok(()),
            };
            let Some(chunk) = chunk else {
                bail!("Grok Build Cloud stream ended before the done event");
            };
            for line in chunk.split_inclusive(|&byte| byte == b'\n') {
                if let Some(event) = decoder.push(line)? {
                    let done = event.kind == "done";
                    if tx.send(event).await.is_err() || done {
                        return Ok(());
                    }
                }
            }
        }
    }

    fn request(&self, method: Method, path: &[&str]) -> Result<RequestBuilder> {
        ensure!(
            path.iter().all(|part| !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')),
            "Invalid Grok Build Cloud resource ID"
        );
        let mut url = Url::parse(ORIGIN)?;
        #[cfg(test)]
        if let Some(origin) = &self.fixture_origin {
            url = origin.clone();
        }
        url.path_segments_mut()
            .expect("fixed HTTPS origin supports path segments")
            .push("v1")
            .extend(path.iter().copied());
        Ok(self.http.request(method, url))
    }
}

/// Params of the model's default variant (else its first), from a `GET /v1/models` listing.
/// The docs (cursor.com/docs/cloud-agent/api/endpoints) type `value` as a string, so any
/// other shape is an error rather than a silently dropped param.
pub(super) fn variant_params(listing: &Value, model: &str) -> Result<Vec<Value>> {
    let Some(variants) = listing["items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["id"] == model))
        .and_then(|item| item["variants"].as_array())
    else {
        return Ok(Vec::new());
    };
    let chosen = variants
        .iter()
        .find(|variant| variant["isDefault"] == true)
        .or_else(|| variants.first());
    let Some(params) = chosen.and_then(|variant| variant["params"].as_array()) else {
        return Ok(Vec::new());
    };
    params
        .iter()
        .map(|param| match (param["id"].as_str(), param["value"].as_str()) {
            (Some(id), Some(value)) => Ok(json!({ "id": id, "value": value })),
            _ => bail!("the model variant has a param that is not an id and string value"),
        })
        .collect()
}

pub(super) fn create_body(
    prompt: &str,
    repo: &str,
    starting_ref: &str,
    model: &str,
    params: &[Value],
    target: &str,
    name: &str,
) -> Result<Value> {
    ensure!(!prompt.trim().is_empty(), "An agent prompt is required");
    ensure!(
        !starting_ref.trim().is_empty(),
        "A starting ref is required"
    );
    ensure!(!model.trim().is_empty(), "A model is required");
    let url = Url::parse(repo).map_err(|_| anyhow!("Invalid repository URL"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.path().trim_matches('/').contains('/')
            && !repo.chars().any(char::is_whitespace)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "A credential-free HTTPS repository URL is required"
    );
    let env = match target {
        "cloud" if name.is_empty() => json!({ "type": "cloud" }),
        "cloud" => bail!("A named cloud environment cannot be combined with a repository"),
        "machine" | "pool" => {
            ensure!(
                !name.is_empty() && name == name.trim() && !name.chars().any(char::is_control),
                "An explicit machine or pool name is required"
            );
            json!({ "type": target, "name": name })
        }
        _ => bail!("Invalid Grok Build Cloud execution target"),
    };
    let model = if params.is_empty() {
        json!({ "id": model })
    } else {
        json!({ "id": model, "params": params })
    };
    Ok(json!({
        "prompt": { "text": prompt },
        "model": model,
        "repos": [{ "url": repo, "startingRef": starting_ref }],
        "env": env,
        "workOnCurrentBranch": false,
        "autoCreatePR": false
    }))
}

async fn send(request: RequestBuilder) -> Result<Response> {
    request.send().await.map_err(|error| {
        if error.is_timeout() {
            anyhow!("Grok Build Cloud request timed out")
        } else {
            anyhow!("Grok Build Cloud request failed")
        }
    })
}

/// A failure before anything was sent to `POST /agents`: the run was not created.
#[derive(Debug)]
struct NotDispatched(String);

impl NotDispatched {
    fn wrap(what: &str, error: &anyhow::Error) -> anyhow::Error {
        Self(format!("{what}: {error}")).into()
    }
}

impl std::fmt::Display for NotDispatched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotDispatched {}

pub(super) fn not_dispatched(error: &anyhow::Error) -> bool {
    error.downcast_ref::<NotDispatched>().is_some() || rejected(error)
}

#[derive(Debug)]
struct HttpStatus(StatusCode, Option<String>);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Grok Build Cloud returned HTTP {}", self.0.as_u16())?;
        match &self.1 {
            Some(detail) => write!(f, " (upstream message, untrusted text: \"{detail}\")"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for HttpStatus {}

pub(super) fn rejected(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<HttpStatus>()
        .is_some_and(|status| matches!(status.0.as_u16(), 400 | 401 | 403 | 404 | 422 | 429))
}

fn check_status(status: StatusCode) -> Result<()> {
    // Upstream error bodies may echo request values. Only surface the status.
    if !status.is_success() {
        return Err(HttpStatus(status, None).into());
    }
    Ok(())
}

/// Like `check_status`, plus a short sanitized message from the error body.
async fn check_response(mut response: Response, key: &str) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    body.truncate(MAX_ERROR_BODY);
    Err(HttpStatus(status, error_detail(&body, key)).into())
}

/// Message field of a JSON error body, with the API key, URLs, key-like tokens and
/// control characters removed and the length capped. Raw bodies are never shown.
pub(super) fn error_detail(body: &[u8], key: &str) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let raw = [
        &value["error"]["message"],
        &value["message"],
        &value["error"],
        &value["detail"],
    ]
    .into_iter()
    .find_map(Value::as_str)?;
    let raw = if key.is_empty() {
        raw.to_owned()
    } else {
        raw.replace(key, "[redacted]")
    };
    let mut words = Vec::new();
    let mut hide_next = false;
    for word in raw.split_whitespace() {
        let word: String = word
            .chars()
            .filter(|c| {
                !c.is_control()
                    && *c != '"'
                    && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
            .collect();
        if word.is_empty() {
            continue;
        }
        let scheme = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
        // Runs of token characters anywhere in the word, so `key:<token>` is caught too.
        let token = word
            .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=')))
            .map(|run| run.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
            .any(|run| {
                run.len() >= 32
                    || (run.len() >= 24 && run.chars().all(|c| c.is_ascii_alphabetic()))
                    || (run.len() >= 20 && run.chars().any(|c| c.is_ascii_digit()))
            });
        words.push(if word.contains("://") {
            "[url]".to_owned()
        } else if hide_next || token || word.contains('@') {
            "[redacted]".to_owned()
        } else {
            word
        });
        hide_next = scheme;
    }
    let text: String = words.join(" ").chars().take(MAX_ERROR_TEXT).collect();
    (!text.is_empty()).then_some(text)
}

async fn request_json(key: &str, request: RequestBuilder) -> Result<Value> {
    let response = check_response(send(request.timeout(REQUEST_TIMEOUT)).await?, key).await?;
    let unreadable = || anyhow!("Could not read Grok Build Cloud JSON response");
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unreadable())? {
        if body.len() + chunk.len() > MAX_JSON {
            return Err(anyhow!("Grok Build Cloud response is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| unreadable())
}

fn required_id(value: &Value, resource: &str) -> Result<String> {
    value
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("Grok Build Cloud returned no {resource} ID"))
}

#[derive(Default)]
struct EventDecoder {
    line: Vec<u8>,
    id: Option<String>,
    kind: Option<String>,
    data: String,
}

impl EventDecoder {
    // Retain incomplete lines as bytes so splits inside UTF-8 are lossless.
    fn push(&mut self, part: &[u8]) -> Result<Option<Event>> {
        ensure!(
            self.line.len() + self.data.len() + part.len() <= MAX_FRAME_BYTES,
            "Grok Build Cloud stream event exceeds the size limit"
        );
        self.line.extend_from_slice(part);
        if !part.ends_with(b"\n") {
            return Ok(None);
        }
        let line = std::str::from_utf8(&self.line)
            .map_err(|_| anyhow!("Grok Build Cloud stream contains invalid UTF-8"))?
            .trim_end_matches('\n')
            .trim_end_matches('\r');
        let event = if line.is_empty() {
            let id = self.id.take();
            let kind = self.kind.take().unwrap_or_else(|| "message".into());
            let data = std::mem::take(&mut self.data);
            if data.is_empty() {
                None
            } else {
                let data = if kind == "error" {
                    json!({ "message": "Grok Build Cloud reported a stream error" })
                } else {
                    serde_json::from_str(&data)
                        .map_err(|_| anyhow!("Grok Build Cloud stream contains invalid JSON"))?
                };
                Some(Event { id, kind, data })
            }
        } else {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "id" if !value.contains('\0') => self.id = Some(value.into()),
                "event" => self.kind = Some(value.into()),
                "data" => {
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                _ => {}
            }
            None
        };
        self.line.clear();
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(target: &str, name: &str) -> Result<Value> {
        create_body(
            "Update the README",
            "https://github.com/example/repo",
            "staging",
            "composer-2",
            &[],
            target,
            name,
        )
    }

    #[test]
    fn create_payload_routes_only_to_the_explicit_target() {
        for (target, name, environment) in [
            ("cloud", "", json!({"type":"cloud"})),
            (
                "machine",
                "build-mac",
                json!({"type":"machine","name":"build-mac"}),
            ),
            ("pool", "scratch", json!({"type":"pool","name":"scratch"})),
        ] {
            let body = body(target, name).unwrap();
            assert_eq!(
                body,
                json!({
                    "prompt": {"text": "Update the README"},
                    "model": {"id": "composer-2"},
                    "repos": [{"url": "https://github.com/example/repo", "startingRef": "staging"}],
                    "env": environment,
                    "workOnCurrentBranch": false,
                    "autoCreatePR": false
                })
            );
        }
        for (target, name) in [
            ("cloud", "named"),
            ("machine", ""),
            ("pool", " "),
            ("other", "scratch"),
        ] {
            assert!(body(target, name).is_err());
        }
        assert!(create_body(
            "Update README",
            "https://user:secret@github.com/example/repo",
            "staging",
            "composer-2",
            &[],
            "cloud",
            "",
        )
        .is_err());
    }

    #[test]
    fn sse_frames_survive_split_utf8_crlf_and_multiple_data_lines() {
        let fixture = concat!(
            "event: status\r\ndata: {\"status\":\"RUNNING\"}\r\n\r\n",
            ": ping\n\n",
            "id: opaque-0\nevent: assistant\ndata: {\n",
            "data: \"text\": \"café\"}\n\n",
            "event: done\ndata: {}\n\n"
        );
        let mut decoder = EventDecoder::default();
        let events: Vec<_> = fixture
            .as_bytes()
            .chunks(1)
            .filter_map(|byte| decoder.push(byte).unwrap())
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].kind, "status");
        assert_eq!(events[0].id, None);
        assert_eq!(events[1].kind, "assistant");
        assert_eq!(events[1].id.as_deref(), Some("opaque-0"));
        assert_eq!(events[1].data["text"], "café");
        assert_eq!(events[2].kind, "done");
        assert_eq!(events[2].id, None);
    }

    #[test]
    fn errors_omit_upstream_details_and_credentials() {
        let mut decoder = EventDecoder::default();
        let event = [
            "event: error\n",
            "data: {\"message\":\"echoed-credential\"}\n",
            "\n",
        ]
        .into_iter()
        .find_map(|line| decoder.push(line.as_bytes()).unwrap())
        .unwrap();
        assert_eq!(event.kind, "error");
        assert!(!event.data.to_string().contains("echoed-credential"));
        assert_eq!(
            check_status(StatusCode::UNAUTHORIZED)
                .unwrap_err()
                .to_string(),
            "Grok Build Cloud returned HTTP 401"
        );
        assert!(Client::new("bad\ncredential".into())
            .err()
            .unwrap()
            .to_string()
            .contains("Invalid Grok Build Cloud API key"));
    }

    #[test]
    fn default_variant_params_are_sent_when_the_model_lists_variants() {
        let listing = json!({"items": [
            {"id": "grok-4.7", "variants": [
                {"params": [{"id": "effort", "value": "low"}], "displayName": "Low"},
                {"params": [{"id": "effort", "value": "medium"}, {"id": "context", "value": "500k"}],
                 "displayName": "Medium", "isDefault": true}
            ]},
            {"id": "composer-2", "variants": [{"params": [], "displayName": "Default"}]},
            {"id": "plain"}
        ]});
        let params = variant_params(&listing, "grok-4.7").unwrap();
        assert_eq!(
            params,
            vec![json!({"id":"effort","value":"medium"}), json!({"id":"context","value":"500k"})]
        );
        let body = create_body("p", "https://github.com/o/r", "main", "grok-4.7", &params, "cloud", "").unwrap();
        assert_eq!(body["model"]["params"][1]["value"], "500k");
        // No default flagged: first variant. No variants / unknown model: no params key.
        assert!(variant_params(&listing, "composer-2").unwrap().is_empty());
        assert!(variant_params(&listing, "plain").unwrap().is_empty());
        assert!(variant_params(&listing, "missing").unwrap().is_empty());
        // A non-string value is an error, never a silently dropped param.
        let odd = json!({"items": [{"id": "m", "variants": [
            {"params": [{"id": "effort", "value": "low"}, {"id": "n", "value": 3}], "isDefault": true}]}]});
        assert!(variant_params(&odd, "m").is_err());
        let body = create_body("p", "https://github.com/o/r", "main", "plain", &[], "cloud", "").unwrap();
        assert_eq!(body["model"], json!({"id": "plain"}));
    }

    #[test]
    fn upstream_error_detail_is_short_and_never_echoes_secrets() {
        let key = "crsr_0123456789abcdef0123456789abcdef";
        let body = json!({"error": {"message": format!(
            "Invalid model.params for repos[0].startingRef. Authorization: Bearer {key} see https://example.com/?token=abc x@y.z\u{202e}\n{}",
            "long ".repeat(100)
        )}})
        .to_string();
        let detail = error_detail(body.as_bytes(), key).unwrap();
        assert!(detail.contains("Invalid model.params for repos[0].startingRef"));
        for leaked in [key, "Bearer crsr", "example.com", "token=abc", "x@y.z", "\u{202e}", "\n"] {
            assert!(!detail.contains(leaked), "{leaked}");
        }
        assert!(detail.chars().count() <= MAX_ERROR_TEXT);
        assert_eq!(error_detail(b"<html>nope</html>", key), None);
        assert_eq!(error_detail(br#"{"other": 1}"#, key), None);
        let error: anyhow::Error = HttpStatus(StatusCode::BAD_REQUEST, Some(detail)).into();
        assert!(error.to_string().starts_with("Grok Build Cloud returned HTTP 400 (upstream message, untrusted text: \""));
        assert!(rejected(&error));
    }

    #[test]
    fn key_shaped_and_alpha_tokens_are_redacted_wherever_they_sit() {
        let key = "k-secret-value";
        let alpha = "abcdefghijklmnopqrstuvwxyz";
        let message = format!(
            "key:crsr_0123456789abcdef0123456789abcdef api_key:crsr_0123456789abcdef0123456789abcdef \"key\",tok0123456789abcdef01234 {alpha} exact{key}glued bad model"
        );
        let body = json!({ "message": message }).to_string();
        let detail = error_detail(body.as_bytes(), key).unwrap();
        for leaked in ["crsr_", "0123456789abcdef", "tok0123", alpha, key, "\""] {
            assert!(!detail.contains(leaked), "{leaked}: {detail}");
        }
        assert!(detail.ends_with("bad model"));
    }

    #[test]
    fn listing_failures_are_not_dispatched_and_name_the_models_call() {
        let error = NotDispatched::wrap(
            "Could not list Grok Build Cloud models",
            &HttpStatus(StatusCode::INTERNAL_SERVER_ERROR, None).into(),
        );
        assert!(not_dispatched(&error));
        assert_eq!(
            error.to_string(),
            "Could not list Grok Build Cloud models: Grok Build Cloud returned HTTP 500"
        );
        // A plain POST failure with a 5xx is still unconfirmed.
        let post: anyhow::Error = HttpStatus(StatusCode::BAD_GATEWAY, None).into();
        assert!(!not_dispatched(&post));
    }

    #[test]
    fn credential_is_only_sent_to_the_pinned_https_origin() {
        assert_eq!(ORIGIN, "https://api.cursor.com");
        assert!(ORIGIN.starts_with("https://"));
    }
}
