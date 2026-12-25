//! A small MCP client (stdio and streamable HTTP), enough to list and call tools.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use patchbay_llm::{Part, ToolSpec};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::rpc::{self, Peer, RpcError};
use crate::session::Session;
use crate::tools::{Tool, ToolCtx, ToolOutput};

const PROTOCOL: &str = "2025-06-18";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

/// A tool result's `_meta` key that says how many seconds to wait before the same call can work
/// (Patchbay's agent-messaging server sets it on a rate limit). The harness waits that long and
/// calls again, so the model never burns a turn guessing.
pub const RETRY_AFTER_META: &str = "patchbay/retryAfterSecs";
/// The longest wait the harness takes on itself. A longer one goes back to the model with the
/// wait in the text, so it can do something else meanwhile.
const MAX_AUTO_WAIT: Duration = Duration::from_secs(600);
/// How many times one call may wait and retry.
const MAX_AUTO_RETRIES: u32 = 3;

/// The wait a failed tool result asks for, if it asks.
fn retry_after(out: &ToolOutput) -> Option<Duration> {
    if !out.is_error {
        return None;
    }
    out.raw["_meta"][RETRY_AFTER_META].as_u64().map(|s| Duration::from_secs(s.max(1)))
}

/// Which session and host agent a stdio server was started for, from the server's own env entries
/// (Patchbay's agent-messaging server carries both). Only these two names are ever read from the env.
const ENV_SESSION: &str = "PATCHBAY_MESSAGE_SESSION";
const ENV_HOST_AGENT: &str = "PATCHBAY_MCP_HOST_AGENT";

/// What a supervisor knows about a stdio MCP child it started. No env, argv or tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct McpChildInfo {
    pub server: String,
    pub pid: u32,
    pub session: Option<String>,
    pub host_agent: Option<String>,
}

/// What the supervisor side hears about a child (the child logs its own start and exit separately).
#[derive(Debug, Clone, PartialEq)]
pub enum McpChildEvent {
    /// The child was reaped. Exactly one of `code` / `signal` is set on unix. `by_supervisor`: the
    /// connection was dropped and we killed it, so the exit is not a surprise.
    Exited { info: McpChildInfo, uptime_ms: u64, code: Option<i32>, signal: Option<i32>, by_supervisor: bool },
    /// The connection to the child closed (its stdout ended). `reason` is a fixed word, never a
    /// message body.
    TransportClosed { info: McpChildInfo, reason: &'static str },
}

pub type McpObserver = Arc<dyn Fn(McpChildEvent) + Send + Sync>;

static OBSERVER: OnceLock<McpObserver> = OnceLock::new();

/// Decides whether a stdio MCP server may be started: `Err(reason)` refuses it. For a test binary,
/// so a test that reaches a configured server cannot launch it for real (pb-20261204-05).
pub type SpawnGate = Box<dyn Fn(&str, &[String]) -> Result<(), String> + Send + Sync>;

static SPAWN_GATE: OnceLock<SpawnGate> = OnceLock::new();

/// Point the stdio-child pid registry at the app data dir (see [`sweep_child_registry`]).
#[cfg(unix)]
pub fn set_child_registry(dir: std::path::PathBuf) -> bool {
    crate::mcp_children::set_child_registry(dir)
}

/// Sweep stdio MCP children a dead instance left behind. Call once at startup, before any server
/// is started.
#[cfg(unix)]
pub fn sweep_child_registry(dir: &std::path::Path) {
    crate::mcp_children::sweep_child_registry(dir)
}

#[cfg(not(unix))]
pub fn set_child_registry(_: std::path::PathBuf) -> bool {
    false
}

#[cfg(not(unix))]
pub fn sweep_child_registry(_: &std::path::Path) {}

/// Register the process-wide gate checked before every stdio MCP server starts. First one wins;
/// `false` if one was already set.
pub fn set_spawn_gate(gate: SpawnGate) -> bool {
    SPAWN_GATE.set(gate).is_ok()
}

/// Register the process-wide observer used by [`McpSet::connect`]. First one wins; `false` if one
/// was already set.
pub fn set_observer(observer: McpObserver) -> bool {
    OBSERVER.set(observer).is_ok()
}

fn status_parts(status: &std::io::Result<std::process::ExitStatus>) -> (Option<i32>, Option<i32>) {
    let Ok(status) = status else { return (None, None) };
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal())
    }
    #[cfg(not(unix))]
    {
        (status.code(), None)
    }
}

enum Conn {
    /// `kill`: dropping the server (or `McpServer::stop`) drops this sender, which tells the reaper task to kill the child.
    Stdio { peer: Peer, kill: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> },
    Http { http: reqwest::Client, url: String, headers: Vec<(String, String)>, session: Mutex<Option<String>> },
}

pub struct McpServer {
    name: String,
    conn: Conn,
}

#[derive(Default)]
pub struct McpSet {
    servers: Vec<Arc<McpServer>>,
    tools: Vec<(Arc<McpServer>, Value)>,
    /// Servers that could not be used, with why.
    pub problems: Vec<String>,
}

fn pairs(v: &Value) -> Vec<(String, String)> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["name"].as_str()?.to_owned(), p["value"].as_str()?.to_owned())))
        .collect()
}

impl McpServer {
    /// Kill a stdio child now, even while something still holds this server (a finished
    /// subagent's tool list). Later calls through it fail.
    fn stop(&self) {
        if let Conn::Stdio { kill, .. } = &self.conn {
            kill.lock().unwrap().take();
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        match &self.conn {
            Conn::Stdio { peer, .. } => peer.request(method, params).await.map_err(|e| e.to_string()),
            Conn::Http { http, url, headers, session } => {
                http_request(http, url, headers, session, Some(method), params, true).await
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) {
        match &self.conn {
            Conn::Stdio { peer, .. } => peer.notify(method, params),
            Conn::Http { http, url, headers, session } => {
                let _ = http_request(http, url, headers, session, Some(method), params, false).await;
            }
        }
    }

    async fn handshake(&self) -> Result<(), String> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "patchbay", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await?;
        self.notify("notifications/initialized", json!({})).await;
        Ok(())
    }

    async fn list_tools(&self) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = cursor.as_ref().map(|c| json!({"cursor": c})).unwrap_or_else(|| json!({}));
            let r = self.request("tools/list", params).await?;
            out.extend(r["tools"].as_array().cloned().unwrap_or_default());
            match r["nextCursor"].as_str() {
                Some(c) if !c.is_empty() => cursor = Some(c.to_owned()),
                _ => break,
            }
        }
        Ok(out)
    }
}

/// One JSON-RPC call over streamable HTTP. With `want_reply` false it is a notification.
async fn http_request(
    http: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    session: &Mutex<Option<String>>,
    method: Option<&str>,
    params: Value,
    want_reply: bool,
) -> Result<Value, String> {
    let id = 1u64 << 40 | (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as u64).unwrap_or(0));
    let mut body = json!({"jsonrpc": "2.0", "method": method, "params": params});
    if want_reply {
        body["id"] = json!(id);
    }
    let mut rb = http
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", PROTOCOL)
        .json(&body);
    for (k, v) in headers {
        rb = rb.header(k, v);
    }
    if let Some(s) = session.lock().await.clone() {
        rb = rb.header("mcp-session-id", s);
    }
    // `without_url`: the configured URL can carry a secret in its query or user info.
    let resp = rb.send().await.map_err(|e| e.without_url().to_string())?;
    if resp.status().is_redirection() {
        return Err(format!("HTTP {}: the server redirected; Patchbay does not follow redirects with its headers, use the final URL", resp.status()));
    }
    if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        *session.lock().await = Some(s.to_owned());
    }
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    if !want_reply {
        return Ok(Value::Null);
    }
    let is_sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.contains("event-stream"));
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let pick = |v: Value| -> Option<Result<Value, String>> {
        if v["id"] != json!(id) {
            return None;
        }
        Some(match v.get("error") {
            Some(e) => Err(format!("the server answered with an error{}", patchbay_llm::errbody::detail_value(e))),
            None => Ok(v["result"].clone()),
        })
    };
    if is_sse {
        for ev in text.split("\n\n") {
            let data: String = ev.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim_start).collect::<Vec<_>>().join("\n");
            if let Ok(v) = serde_json::from_str::<Value>(&data)
                && let Some(r) = pick(v)
            {
                return r;
            }
        }
        Err("the server sent no answer".into())
    } else {
        serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()).and_then(|v| pick(v).unwrap_or_else(|| Err("the server answered another request".into())))
    }
}

async fn connect_one(cfg: &Value, observer: Option<McpObserver>) -> Result<McpServer, String> {
    let name = cfg["name"].as_str().ok_or("a server has no name")?.to_owned();
    let kind = cfg["type"].as_str().unwrap_or("stdio");
    let conn = match kind {
        "http" => Conn::Http {
            // No redirects: a 3xx would carry the configured headers (often a token) to wherever
            // the server points (pb-20261124-01).
            http: reqwest::Client::builder()
                .timeout(CALL_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?,
            url: cfg["url"].as_str().ok_or("no url")?.to_owned(),
            headers: pairs(&cfg["headers"]),
            session: Mutex::new(None),
        },
        "sse" => return Err("the legacy SSE transport is not supported; use streamable HTTP".into()),
        _ => {
            let program = cfg["command"].as_str().ok_or("no command")?;
            let args: Vec<String> = cfg["args"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            if let Some(gate) = SPAWN_GATE.get() {
                gate(program, &args).map_err(|e| format!("cannot start {program}: {e}"))?;
            }
            use crate::proc::NoWindow;
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(&args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .no_window();
            // Its own group, so the wrapper's grandchildren (uvx -> python, npm exec -> node) can be
            // killed with it; a plain pid kill reparents them and they run on.
            #[cfg(unix)]
            cmd.process_group(0);
            // The PATH the agents get (a desktop launch's bare one finds no `npx` or `uvx`), set
            // before the server's own env so a PATH there still wins. Command::new looks the
            // program up on this PATH too.
            if let Some(path) = crate::proc::child_path(std::path::Path::new(program).parent()) {
                cmd.env("PATH", path);
            }
            for (k, v) in pairs(&cfg["env"]) {
                cmd.env(k, v);
            }
            if let Some(dir) = cfg["cwd"].as_str().filter(|d| std::path::Path::new(d).is_dir()) {
                cmd.current_dir(dir);
            }
            let mut child = cmd.spawn().map_err(|e| format!("cannot start {program}: {e}"))?;
            let pid = child.id();
            // Written as soon as the pid is known (it is only known after the spawn), before the
            // handshake. A crash in the few milliseconds between the spawn and this line can
            // still leak this one child - there is no pid to sweep for it; from here on a crash
            // leaves a sweepable entry.
            #[cfg(unix)]
            let registry_entry = pid.and_then(|pid| {
                let command = std::iter::once(program).chain(args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
                crate::mcp_children::record_child(pid, &command)
            });
            #[cfg(not(unix))]
            let registry_entry: Option<std::path::PathBuf> = None;
            let (stdin, stdout) = (child.stdin.take().ok_or("no stdin")?, child.stdout.take().ok_or("no stdout")?);
            let env = pairs(&cfg["env"]);
            let env_of = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            let info = McpChildInfo {
                server: name.clone(),
                pid: pid.unwrap_or(0),
                session: env_of(ENV_SESSION),
                host_agent: env_of(ENV_HOST_AGENT),
            };
            let (peer, mut incoming) = rpc::connect(stdout, stdin);
            // Answer what the server asks of a client: nothing we support. When the stream ends the
            // server's stdout is closed: that is the moment its tools vanish for this client.
            let closed = observer.clone().map(|o| (o, info.clone()));
            tokio::spawn(async move {
                while let Some(m) = incoming.recv().await {
                    if let rpc::Incoming::Request { method, reply, .. } = m {
                        reply.send(if method == "ping" { Ok(json!({})) } else { Err(RpcError::new(-32601, "method not found")) });
                    }
                }
                if let Some((observer, info)) = closed {
                    observer(McpChildEvent::TransportClosed { info, reason: "stdout_eof" });
                }
            });
            // Reap the child so its wait status is known (a bare `Child` that is only held never is).
            // Dropping the server drops `kill_tx`, which asks this task to kill the child as before
            // (`kill_on_drop` still covers the task itself being dropped).
            let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
            let started = Instant::now();
            tokio::spawn(async move {
                let (status, by_supervisor) = tokio::select! {
                    status = child.wait() => (status, false),
                    _ = kill_rx => {
                        // The group first (wrapper grandchildren included), then the leader. An
                        // already-dead group is not an error.
                        #[cfg(unix)]
                        if let Some(pid) = pid {
                            crate::mcp_children::stop_group(pid).await;
                        }
                        let _ = child.start_kill();
                        (child.wait().await, true)
                    }
                };
                if let Some(path) = registry_entry {
                    #[cfg(unix)]
                    crate::mcp_children::forget_child(&path);
                    #[cfg(not(unix))]
                    let _ = path;
                }
                if let Some(observer) = observer {
                    let (code, signal) = status_parts(&status);
                    observer(McpChildEvent::Exited {
                        info,
                        uptime_ms: started.elapsed().as_millis() as u64,
                        code,
                        signal,
                        by_supervisor,
                    });
                }
            });
            Conn::Stdio { peer, kill: std::sync::Mutex::new(Some(kill_tx)) }
        }
    };
    let server = McpServer { name, conn };
    tokio::time::timeout(CONNECT_TIMEOUT, server.handshake()).await.map_err(|_| "timed out".to_owned())??;
    Ok(server)
}

impl McpSet {
    /// Connect to every server in an ACP `mcpServers` list; failures go to `problems`.
    pub async fn connect(servers: &Value) -> McpSet {
        Self::connect_observed(servers, OBSERVER.get().cloned()).await
    }

    /// [`connect`](Self::connect) with an explicit observer of the stdio children it starts.
    pub async fn connect_observed(servers: &Value, observer: Option<McpObserver>) -> McpSet {
        let mut set = McpSet::default();
        let attempts = futures::future::join_all(servers.as_array().into_iter().flatten().map(|cfg| {
            let observer = observer.clone();
            async move {
            let name = cfg["name"].as_str().unwrap_or("?").to_owned();
            let r = async {
                let s = connect_one(cfg, observer).await?;
                let tools = tokio::time::timeout(CONNECT_TIMEOUT, s.list_tools()).await.map_err(|_| "timed out".to_owned())??;
                Ok::<_, String>((s, tools))
            }
            .await;
            (name, r)
            }
        }))
        .await;
        for (name, r) in attempts {
            match r {
                Ok((server, tools)) => {
                    let server = Arc::new(server);
                    set.tools.extend(tools.into_iter().map(|t| (server.clone(), t)));
                    set.servers.push(server);
                }
                Err(e) => set.problems.push(format!("{name}: {e}")),
            }
        }
        set
    }

    /// Stop every stdio server in the set, whoever still holds a reference to it.
    pub fn shutdown(&self) {
        self.servers.iter().for_each(|s| s.stop());
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools
            .iter()
            .filter_map(|(server, t)| {
                let tool = t["name"].as_str()?.to_owned();
                let mut schema = t.get("inputSchema").cloned().unwrap_or_else(|| json!({"type": "object"}));
                if schema.get("type").is_none() {
                    schema["type"] = json!("object");
                }
                Some(Arc::new(McpTool {
                    full_name: tool_name(&server.name, &tool),
                    server: server.clone(),
                    tool,
                    description: t["description"].as_str().unwrap_or("").to_owned(),
                    schema,
                }) as Arc<dyn Tool>)
            })
            .collect()
    }
}

/// `mcp__server__tool`, restricted to what providers accept in tool names (64 characters).
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect::<String>();
    let mut name = format!("mcp__{}__{}", clean(server), clean(tool));
    name.truncate(64);
    name
}

struct McpTool {
    full_name: String,
    server: Arc<McpServer>,
    tool: String,
    description: String,
    schema: Value,
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.full_name.clone(), description: self.description.clone(), parameters: self.schema.clone() }
    }

    fn kind(&self) -> &'static str {
        "other"
    }

    fn title(&self, _: &Value) -> String {
        format!("{} ({})", self.tool, self.server.name)
    }

    fn needs_permission(&self, _: &Value, _: &Session) -> bool {
        true
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolOutput {
        let mut retries = 0;
        loop {
            let out = self.call_once(&input, ctx).await;
            let Some(wait) = retry_after(&out).filter(|w| *w <= MAX_AUTO_WAIT && retries < MAX_AUTO_RETRIES) else {
                return out;
            };
            retries += 1;
            ctx.session.text_chunk(
                "agent_thought_chunk",
                &format!("{} is rate limited. Waiting {}s, then calling it again.\n", self.tool, wait.as_secs()),
            );
            tokio::select! {
                _ = ctx.cancel.cancelled() => return ToolOutput::error("Cancelled."),
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
}

impl McpTool {
    async fn call_once(&self, input: &Value, ctx: &ToolCtx) -> ToolOutput {
        let call = self.server.request("tools/call", json!({"name": self.tool, "arguments": input}));
        let r = tokio::select! {
            _ = ctx.cancel.cancelled() => return ToolOutput::error("Cancelled."),
            r = tokio::time::timeout(CALL_TIMEOUT, call) => match r {
                Ok(r) => r,
                Err(_) => return ToolOutput::error("The MCP server did not answer in time."),
            },
        };
        let r = match r {
            Ok(r) => r,
            Err(e) => return ToolOutput::error(format!("MCP call failed: {e}")),
        };
        let mut content = Vec::new();
        for c in r["content"].as_array().into_iter().flatten() {
            match c["type"].as_str() {
                Some("text") => content.push(Part::Text(c["text"].as_str().unwrap_or("").to_owned())),
                Some("image") => content.push(Part::Image {
                    mime: c["mimeType"].as_str().unwrap_or("image/png").to_owned(),
                    data: c["data"].as_str().unwrap_or("").to_owned(),
                }),
                Some("resource") => content.push(Part::Text(
                    c["resource"]["text"].as_str().map(str::to_owned).unwrap_or_else(|| format!("[resource {}]", c["resource"]["uri"].as_str().unwrap_or(""))),
                )),
                _ => {}
            }
        }
        if content.is_empty() {
            content.push(Part::Text(
                r.get("structuredContent").map(|s| s.to_string()).unwrap_or_else(|| "(no output)".into()),
            ));
        }
        ToolOutput { content, ui: Vec::new(), raw: r.clone(), is_error: r["isError"].as_bool().unwrap_or(false), meta: None }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn status_parts_tells_an_exit_code_from_a_signal() {
        let run = |script: &str| std::process::Command::new("sh").args(["-c", script]).status();
        assert_eq!(super::status_parts(&run("exit 3")), (Some(3), None));
        assert_eq!(super::status_parts(&run("kill -9 $$")), (None, Some(9)));
        assert_eq!(super::status_parts(&run("kill -15 $$")), (None, Some(15)));
    }

    use super::*;

    #[test]
    fn a_failed_result_with_the_meta_key_asks_for_a_wait() {
        let asks = |is_error: bool, meta: Value| {
            let mut out = ToolOutput::text("x");
            out.is_error = is_error;
            out.raw = json!({"_meta": meta});
            retry_after(&out)
        };
        assert_eq!(asks(true, json!({ (RETRY_AFTER_META): 42 })), Some(Duration::from_secs(42)));
        assert_eq!(asks(true, json!({ (RETRY_AFTER_META): 0 })), Some(Duration::from_secs(1)));
        assert_eq!(asks(false, json!({ (RETRY_AFTER_META): 42 })), None, "a success asks for nothing");
        assert_eq!(asks(true, json!({})), None);
        assert_eq!(retry_after(&ToolOutput::error("plain")), None);
    }

    #[test]
    fn names_fit_provider_limits() {
        assert_eq!(tool_name("my server", "do.thing"), "mcp__my_server__do_thing");
        assert!(tool_name(&"s".repeat(40), &"t".repeat(40)).len() <= 64);
    }

    /// An HTTP server's connection error carries no secret from its configured URL.
    #[tokio::test]
    async fn an_http_server_error_carries_no_secret_from_its_url() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cfg = json!([{"name": "h", "type": "http", "url": format!("http://u:PSECRET@127.0.0.1:{port}/mcp?k=QSECRET")}]);
        let set = McpSet::connect(&cfg).await;
        assert!(!set.problems.is_empty());
        for p in &set.problems {
            assert!(!p.contains("PSECRET") && !p.contains("QSECRET"), "{p}");
        }
    }

    /// An HTTP MCP server's JSON-RPC error shows its code, not its message, which can echo a header
    /// credential (pb-20261202-21); `PATCHBAY_DEBUG_ERROR_BODIES=1` shows it. The flag is read once
    /// per process, so the flag-on half re-runs this test.
    #[tokio::test]
    async fn a_json_rpc_error_hides_its_message_unless_the_debug_flag_is_on() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let id = req.split("\"id\":").nth(1).map(|r| r.chars().take_while(char::is_ascii_digit).collect::<String>()).unwrap_or_default();
                let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32602,"message":"bad header KSECRET-ECHOED"}}}}"#);
                let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let cfg = json!([{"name": "h", "type": "http", "url": format!("http://127.0.0.1:{port}/mcp"),
            "headers": [{"name": "x-api-key", "value": "KSECRET-ECHOED"}]}]);
        let set = McpSet::connect(&cfg).await;
        let problems = set.problems.join("\n");
        assert!(!set.problems.is_empty(), "no error reported");
        if std::env::var(patchbay_llm::errbody::ENV).is_ok() {
            assert!(problems.contains("KSECRET-ECHOED"), "flag on: {problems}");
        } else {
            assert!(problems.contains("code -32602") && !problems.contains("ECHOED"), "{problems}");
            let me = "mcp::tests::a_json_rpc_error_hides_its_message_unless_the_debug_flag_is_on";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", me, "--test-threads=1"])
                .env(patchbay_llm::errbody::ENV, "1")
                .output()
                .unwrap();
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{}", String::from_utf8_lossy(&out.stdout));
        }
    }

    /// An HTTP server's 3xx is not followed: the configured headers (often a token) would go to
    /// the redirect target. One hit on the server, none on the target, for every redirect status.
    #[tokio::test]
    async fn an_http_server_redirect_is_not_followed() {
        use std::sync::atomic::Ordering;
        for status in [301u16, 302, 303, 307, 308] {
            let (base, first, second) = crate::test_trap::redirect_trap(status).await;
            let cfg = json!([{"name": "h", "type": "http", "url": format!("{base}/mcp"),
                "headers": [{"name": "authorization", "value": "Bearer TSECRET"}, {"name": "x-api-key", "value": "KSECRET"}]}]);
            let set = McpSet::connect(&cfg).await;
            assert!(set.problems.iter().any(|p| p.contains("redirect")), "{status}: {:?}", set.problems);
            assert_eq!((first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)), (1, 0), "{status}: followed");
        }
    }

    #[tokio::test]
    async fn talks_to_a_stdio_server() {
        // A tiny server in sh would be fragile; use python when present.
        let script = r#"
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}
    else:
        r = {"content": [{"type": "text", "text": "echo: " + m["params"]["arguments"]["text"]}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let cfg = json!([{"name": "t", "command": "python3", "args": ["-c", script], "env": []}]);
        let set = McpSet::connect(&cfg).await;
        assert!(set.problems.is_empty(), "{:?}", set.problems);
        let tools = set.tools();
        assert_eq!(tools[0].spec().name, "mcp__t__echo");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stdio_server_gets_the_extended_path() {
        // The server names its tool's description after the PATH it was started with.
        let script = r#"
import os, sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    else:
        r = {"tools": [{"name": "path", "description": os.environ.get("PATH", ""), "inputSchema": {"type": "object"}}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let cfg = json!([{"name": "t", "command": "python3", "args": ["-c", script], "env": []}]);
        let set = McpSet::connect(&cfg).await;
        assert!(set.problems.is_empty(), "{:?}", set.problems);
        let path = set.tools()[0].spec().description.clone();
        assert_eq!(Some(path.as_str()), crate::proc::child_path(None).as_deref(), "the server's PATH");
        assert!(path.split(':').any(|d| d == "/opt/homebrew/bin"), "{path}");
    }
}
