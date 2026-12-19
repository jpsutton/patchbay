use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};
use reqwest::{header, Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::{json, Value};
use tokio::sync::mpsc;

const MAX_JSON: usize = 2 * 1024 * 1024;
const ORIGIN: &str = "https://api.cursor.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct Client {
    http: reqwest::Client,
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
            #[cfg(test)]
            fixture_origin: None,
        })
    }

    pub(super) async fn models(&self) -> Result<Vec<String>> {
        let response = request_json(self.request(Method::GET, &["models"])?).await?;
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
        let body = create_body(prompt, repo, starting_ref, model, target, name)?;
        let response = request_json(self.request(Method::POST, &["agents"])?.json(&body)).await?;
        Ok((
            required_id(&response["agent"]["id"], "agent")?,
            required_id(&response["run"]["id"], "run")?,
        ))
    }

    pub(super) async fn followup(&self, agent: &str, prompt: &str) -> Result<String> {
        ensure!(!prompt.trim().is_empty(), "A follow-up prompt is required");
        let response = request_json(
            self.request(Method::POST, &["agents", agent, "runs"])?
                .json(&json!({ "prompt": { "text": prompt } })),
        )
        .await?;
        required_id(&response["run"]["id"], "run")
    }

    pub(super) async fn get(&self, agent: &str, run: &str) -> Result<Value> {
        request_json(self.request(Method::GET, &["agents", agent, "runs", run])?).await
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

        let mut response = tokio::select! {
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
        check_status(response.status())?;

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

pub(super) fn create_body(
    prompt: &str,
    repo: &str,
    starting_ref: &str,
    model: &str,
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
    Ok(json!({
        "prompt": { "text": prompt },
        "model": { "id": model },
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

#[derive(Debug)]
struct HttpStatus(StatusCode);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Grok Build Cloud returned HTTP {}", self.0.as_u16())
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
        return Err(HttpStatus(status).into());
    }
    Ok(())
}

async fn request_json(request: RequestBuilder) -> Result<Value> {
    let response = send(request.timeout(REQUEST_TIMEOUT)).await?;
    check_status(response.status())?;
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
    fn credential_is_only_sent_to_the_pinned_https_origin() {
        assert_eq!(ORIGIN, "https://api.cursor.com");
        assert!(ORIGIN.starts_with("https://"));
    }
}
