//! A foreground shell command ends with the turn, the connection or the subagent it belongs to.
//! Each test drives `serve` like an ACP client would, against a small scripted model, on one
//! thread like the app does.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use patchbay_agent::{ClaudeConfig, Host, ModelClient, ModelInfo, Settings};
use patchbay_llm::{Client, Config, WireFormat};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::task::JoinHandle;

#[path = "../src/test_dir.rs"]
mod test_dir;
use test_dir::TestDir;

/// How long a stopped command may take to be gone. Far below the 30 s it would run by itself.
const GONE_WITHIN: Duration = Duration::from_secs(8);
/// Writes the id of its process group (the shell leads it), then runs two processes in it. All
/// three ignore SIGTERM, so stopping them takes a moment: a caller that does not wait is caught.
const COMMAND: &str = "trap '' TERM; echo $$ > pgid; sleep 30 & sleep 30";

struct TestHost {
    base_url: String,
    data: PathBuf,
}

#[async_trait]
impl Host for TestHost {
    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo { id: "mock".into(), name: "Mock".into(), effort: None }]
    }

    async fn model_client(&self, _: &str) -> Result<ModelClient, String> {
        let mut cfg = Config::new(WireFormat::ChatCompletions, &self.base_url, "mock");
        cfg.max_retries = 0;
        Ok(ModelClient {
            client: Client::new(cfg),
            system_prefix: Vec::new(),
            context_window: None,
            auto_compact_percent: None,
            auto_compact_cap: None,
            plan_guarded: false,
            chatgpt: None,
            on_unauthorized: None,
        })
    }

    fn data_dir(&self) -> PathBuf {
        self.data.clone()
    }

    fn settings(&self) -> Settings {
        // Nothing of the machine's own setup.
        let claude = ClaudeConfig { skills: false, instructions: false, agents: false, mcp_servers: false, hooks: false, plugins: false, ..Default::default() };
        Settings { claude, ..Default::default() }
    }
}

/// The main agent makes `calls` one after the other, a subagent (the one that is not offered Task)
/// runs [`COMMAND`], and then each says it is done.
async fn model(calls: Vec<(&'static str, Value)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let body: Value = loop {
                match sock.read(&mut chunk).await {
                    Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                    _ => break Value::Null,
                }
                // The body is whole once it parses.
                if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    && let Ok(v) = serde_json::from_slice(&buf[at + 4..])
                {
                    break v;
                }
            };
            let answered = body["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["role"] == "tool").count());
            let main = body["tools"].as_array().is_some_and(|t| t.iter().any(|t| t["function"]["name"] == "Task"));
            let call = if main { calls.get(answered).cloned() } else { (answered == 0).then(|| ("Bash", bash(json!({})))) };
            let (delta, reason) = match call {
                None => (json!({"content": "done"}), "stop"),
                Some((name, args)) => {
                    let function = json!({"name": name, "arguments": args.to_string()});
                    (json!({"tool_calls": [{"index": 0, "id": format!("call_{answered}"), "type": "function", "function": function}]}), "tool_calls")
                }
            };
            let events = [json!({"choices": [{"delta": delta, "finish_reason": null}]}), json!({"choices": [{"delta": {}, "finish_reason": reason}]})];
            let sse = format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n", events[0], events[1]);
            let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", sse.len());
            let _ = sock.write_all((head + &sse).as_bytes()).await;
        }
    });
    base
}

/// The arguments of a Bash call for [`COMMAND`], with `extra` ones.
fn bash(extra: Value) -> Value {
    let mut args = json!({"command": COMMAND, "description": "Wait"});
    args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    args
}

/// An ACP client with one session, whose prompt has the id 2.
struct Running {
    to: DuplexStream,
    lines: tokio::io::Lines<BufReader<DuplexStream>>,
    session: String,
    serve: JoinHandle<anyhow::Result<()>>,
    /// Every session holds the host, so it is gone only when they all are.
    host: Weak<TestHost>,
}

impl Running {
    async fn start(dir: &Path, call: (&'static str, Value)) -> Running {
        Running::start_with(dir, vec![call]).await
    }

    async fn start_with(dir: &Path, calls: Vec<(&'static str, Value)>) -> Running {
        let mut c = Running::open(dir, calls).await;
        let prompt = c.prompt();
        c.send(prompt).await;
        c
    }

    /// A session without a prompt.
    async fn open(dir: &Path, calls: Vec<(&'static str, Value)>) -> Running {
        let host = Arc::new(TestHost { base_url: model(calls).await, data: dir.join("data") });
        let weak = Arc::downgrade(&host);
        let (to, agent_in) = tokio::io::duplex(1 << 20);
        let (agent_out, from) = tokio::io::duplex(1 << 20);
        let serve = tokio::spawn(patchbay_agent::serve(host, agent_in, agent_out));
        let mut c = Running { to, lines: BufReader::new(from).lines(), session: String::new(), serve, host: weak };
        c.send(json!({"id": 1, "method": "session/new", "params": {"cwd": dir, "mcpServers": []}})).await;
        let created = c.until(|m| m["id"] == 1 && m.get("method").is_none()).await;
        c.session = created["result"]["sessionId"].as_str().expect("a session").to_owned();
        c
    }

    fn prompt(&self) -> Value {
        json!({"id": 2, "method": "session/prompt", "params": {"sessionId": self.session, "prompt": [{"type": "text", "text": "go"}]}})
    }

    async fn send(&mut self, mut m: Value) {
        m["jsonrpc"] = json!("2.0");
        self.to.write_all(format!("{m}\n").as_bytes()).await.unwrap();
    }

    /// Read messages, allowing every tool call, until one matches.
    async fn until(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let line = self.lines.next_line().await.unwrap().expect("the agent is connected");
                let m: Value = serde_json::from_str(&line).unwrap();
                if m["method"] == "session/request_permission" {
                    self.send(json!({"id": m["id"], "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}})).await;
                }
                if matches(&m) {
                    return m;
                }
            }
        })
        .await
        .expect("the message arrives")
    }

    /// Wait until the command runs; returns its process group.
    async fn group(&mut self, dir: &Path) -> Group {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < end, "the command starts");
            // Keep answering the agent's requests while waiting.
            let _ = tokio::time::timeout(Duration::from_millis(50), self.until(|m| m["method"] == "session/request_permission")).await;
            if let Some(id) = pgid(dir).and_then(|t| t.trim().parse().ok()) {
                let group = Group(id);
                if group.members() == 3 {
                    return group;
                }
            }
        }
    }
}

/// What the command wrote, in `dir` or in a subagent's worktree.
fn pgid(dir: &Path) -> Option<String> {
    let worktrees = std::fs::read_dir(dir.join("data/agent/worktrees")).into_iter().flatten().flatten().map(|e| e.path());
    std::iter::once(dir.to_path_buf()).chain(worktrees).find_map(|d| std::fs::read_to_string(d.join("pgid")).ok())
}

/// A command's process group, stopped when the test ends in any way.
struct Group(i32);

impl Group {
    /// Its processes that still run.
    fn members(&self) -> usize {
        let out = std::process::Command::new("/bin/ps").args(["-A", "-o", "pgid=", "-o", "stat="]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| {
                let mut f = l.split_whitespace();
                f.next().and_then(|g| g.parse().ok()) == Some(self.0) && f.next().is_some_and(|s| !s.starts_with('Z'))
            })
            .count()
    }

    async fn assert_gone(&self) {
        let end = Instant::now() + GONE_WITHIN;
        while self.members() > 0 {
            assert!(Instant::now() < end, "{} processes of the command still run", self.members());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: plain syscalls. The group is a test command's own, checked to still have members.
        if self.0 > 1 && self.0 != unsafe { libc::getpgrp() } && self.members() > 0 {
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }
}

#[tokio::test]
async fn cancelling_the_turn_ends_its_running_command() {
    let dir = TestDir::new("stop-cancel");
    let mut c = Running::start(&dir, ("Bash", bash(json!({})))).await;
    let group = c.group(&dir).await;
    let params = json!({"sessionId": c.session});
    c.send(json!({"method": "session/cancel", "params": params})).await;
    let end = c.until(|m| m["id"] == 2 && m.get("method").is_none()).await;
    assert_eq!(end["result"]["stopReason"], "cancelled", "{end}");
    group.assert_gone().await;
    assert!(!c.serve.is_finished(), "the agent serves on");
}

#[tokio::test]
async fn the_end_of_the_connection_ends_the_command_and_releases_the_session() {
    let dir = TestDir::new("stop-disconnect");
    let mut c = Running::start(&dir, ("Bash", bash(json!({})))).await;
    let group = c.group(&dir).await;
    let Running { to, lines, serve, host, .. } = c;
    drop((to, lines));
    tokio::time::timeout(GONE_WITHIN, serve).await.expect("the agent stops").unwrap().unwrap();
    assert_eq!(group.members(), 0, "the agent waits for the command to end");
    let end = Instant::now() + GONE_WITHIN;
    while host.strong_count() > 0 {
        assert!(Instant::now() < end, "the session is still held");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn stopping_a_background_subagent_ends_its_running_command() {
    let dir = TestDir::new("stop-subagent");
    let task = json!({"description": "wait", "prompt": "run it", "run_in_background": true});
    let mut c = Running::start(&dir, ("Task", task)).await;
    let group = c.group(&dir).await;
    let params = json!({"sessionId": c.session});
    c.send(json!({"method": "session/cancel", "params": params})).await;
    c.until(|m| m["params"]["update"]["agents"][0]["status"] == "stopped").await;
    assert_eq!(group.members(), 0, "the subagent counts as stopped once its command is gone");
}

#[tokio::test]
async fn cancelling_the_turn_ends_the_command_of_its_subagent() {
    let dir = TestDir::new("stop-nested");
    let mut c = Running::start(&dir, ("Task", json!({"description": "wait", "prompt": "run it"}))).await;
    let group = c.group(&dir).await;
    let params = json!({"sessionId": c.session});
    c.send(json!({"method": "session/cancel", "params": params})).await;
    group.assert_gone().await;
}

#[test]
fn the_end_of_the_runtime_ends_the_whole_command() {
    let dir = TestDir::new("stop-runtime");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let (_client, group) = rt.block_on(async {
        let mut c = Running::start(&dir, ("Bash", bash(json!({})))).await;
        let group = c.group(&dir).await;
        (c, group)
    });
    drop(rt);
    let end = Instant::now() + GONE_WITHIN;
    while group.members() > 0 {
        assert!(Instant::now() < end, "{} processes of the command still run", group.members());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
async fn a_command_past_its_timeout_ends() {
    let dir = TestDir::new("stop-timeout");
    let mut c = Running::start(&dir, ("Bash", bash(json!({"timeout": 3000})))).await;
    let group = c.group(&dir).await;
    let end = c.until(|m| m["id"] == 2 && m.get("method").is_none()).await;
    assert_eq!(end["result"]["stopReason"], "end_turn", "{end}");
    group.assert_gone().await;
}

/// A command moved to the background outlives the call and the turn, until it is stopped by id.
#[tokio::test]
async fn a_command_moved_to_the_background_lives_on() {
    let dir = TestDir::new("stop-moved");
    let mut c = Running::start(&dir, ("Bash", bash(json!({})))).await;
    let group = c.group(&dir).await;
    let params = json!({"sessionId": c.session});
    c.send(json!({"id": 3, "method": "patchbay/background_tools", "params": params})).await;
    let end = c.until(|m| m["id"] == 2 && m.get("method").is_none()).await;
    assert_eq!(end["result"]["stopReason"], "end_turn", "{end}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(group.members(), 3, "the command still runs");
    let params = json!({"sessionId": c.session, "shellId": "bash_1"});
    c.send(json!({"id": 4, "method": "patchbay/kill_shell", "params": params})).await;
    let killed = c.until(|m| m["id"] == 4 && m.get("method").is_none()).await;
    assert_eq!(killed["result"]["killed"], true, "{killed}");
    group.assert_gone().await;
}

/// Stop also covers a prompt sent just before it, whose turn has not started yet.
#[tokio::test]
async fn a_prompt_sent_just_before_the_stop_does_not_run() {
    let dir = TestDir::new("stop-early");
    let mut c = Running::open(&dir, vec![("Bash", bash(json!({})))]).await;
    // In one write, so the agent has both before it looks at the first.
    let (mut prompt, mut stop) = (c.prompt(), json!({"method": "session/cancel", "params": {"sessionId": c.session}}));
    prompt["jsonrpc"] = json!("2.0");
    stop["jsonrpc"] = json!("2.0");
    c.to.write_all(format!("{prompt}\n{stop}\n").as_bytes()).await.unwrap();
    let mut asked = false;
    let end = c.until(|m| {
        asked |= m["method"] == "session/request_permission";
        asked || (m["id"] == 2 && m.get("method").is_none())
    }).await;
    assert!(!asked, "the turn started and asks to run its command");
    assert_eq!(end["result"]["stopReason"], "cancelled", "{end}");
    // The stop was for that prompt only: the next one runs.
    let prompt = c.prompt();
    c.send(prompt).await;
    let group = c.group(&dir).await;
    c.send(json!({"method": "session/cancel", "params": {"sessionId": c.session}})).await;
    group.assert_gone().await;
}

/// Stopping only the call that runs a subagent ends its command, and the subagent counts as stopped.
#[tokio::test]
async fn stopping_a_subagents_call_ends_its_command_and_its_run() {
    let dir = TestDir::new("stop-call");
    let task = json!({"description": "wait", "prompt": "run it"});
    let mut c = Running::start_with(&dir, vec![("Task", task), ("TaskStatus", json!({}))]).await;
    let group = c.group(&dir).await;
    let params = json!({"sessionId": c.session, "toolCallId": "call_0"});
    c.send(json!({"id": 3, "method": "patchbay/cancel_tool", "params": params})).await;
    let status = c.until(|m| m["params"]["update"]["toolCallId"] == "call_1" && m["params"]["update"]["status"] == "completed").await;
    let text = status["params"]["update"]["rawOutput"].as_str().unwrap_or_default().to_owned();
    assert!(text.contains(") stopped ["), "{text}");
    group.assert_gone().await;
}

/// Also when only its call is stopped, a subagent's worktree is closed, once its command is gone.
#[tokio::test]
async fn a_stopped_subagents_worktree_is_closed_after_its_command() {
    let dir = TestDir::new("stop-worktree-call");
    for args in [&["init", "-q", "-b", "main"][..], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]] {
        assert!(patchbay_agent::proc::git_command().arg("-C").arg(&*dir).args(args).status().unwrap().success());
    }
    // The command's own file must not count as a change, or the worktree is kept.
    std::fs::create_dir_all(dir.join(".git/info")).unwrap();
    std::fs::write(dir.join(".git/info/exclude"), "pgid\n").unwrap();
    let task = json!({"description": "wait", "prompt": "run it", "isolation": "worktree"});
    let mut c = Running::start(&dir, ("Task", task)).await;
    let group = c.group(&dir).await;
    let params = json!({"sessionId": c.session, "toolCallId": "call_0"});
    c.send(json!({"id": 3, "method": "patchbay/cancel_tool", "params": params})).await;
    let end = Instant::now() + Duration::from_secs(20);
    while pgid(&dir).is_some() {
        assert!(Instant::now() < end, "the worktree is still there");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(group.members(), 0, "the command ends before its worktree goes");
}
