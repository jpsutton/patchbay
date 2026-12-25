//! A stop in the middle of a tool call, then going on with the same history. The stand-in model
//! answers from a script and, as the providers do, refuses a history that holds a tool call without
//! its result or a result without its call.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use patchbay_llm::{Message, Part, Role, ToolCall, ToolResult};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::host::{ClaudeConfig, Host, ModelClient, ModelInfo, Settings};
use crate::rpc::{self, Incoming, Peer};
use crate::session::{Mode, Session, open_calls, restore};
use crate::store::{Entry, Store};
use crate::test_dir::TestDir;
use crate::tools::task::{SendMessage, Task};
use crate::tools::{Tool, ToolCtx};

/// The messages of every request the model got.
type Requests = Arc<Mutex<Vec<Vec<Value>>>>;

/// A reply that asks for these tools: id, name, arguments.
fn calls(calls: &[(&str, &str, Value)]) -> Value {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (id, name, args))| json!({"index": i, "id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}}))
        .collect();
    json!({"tool_calls": calls})
}

/// A command that waits for a permission nobody gives.
fn bash(id: &str) -> (&str, &str, Value) {
    (id, "Bash", json!({"command": "echo hi", "description": "say hi"}))
}

/// A reply that is only text.
fn text(t: &str) -> Value {
    json!({"content": t})
}

/// What a provider would refuse about the messages of a request.
fn refused(messages: &[Value]) -> Option<String> {
    let mut open: Vec<&str> = Vec::new();
    for m in messages {
        if m["role"] == "tool" {
            let id = m["tool_call_id"].as_str().unwrap_or("");
            let Some(at) = open.iter().position(|o| *o == id) else { return Some(format!("a result without its call: {id}")) };
            open.remove(at);
            continue;
        }
        if !open.is_empty() {
            break;
        }
        open = m["tool_calls"].as_array().into_iter().flatten().filter_map(|c| c["id"].as_str()).collect();
    }
    (!open.is_empty()).then(|| format!("calls without a result: {open:?}"))
}

/// A host whose only model is the scripted one.
struct ScriptedHost {
    url: String,
    data: PathBuf,
}

impl ScriptedHost {
    /// Serve `script`, one reply per accepted request: a delta, which may name its `finish` reason and
    /// its `usage`, or an error's `status` alone. The context window is 1,000 tokens, compacted at half.
    async fn new(data: PathBuf, script: Vec<Value>) -> (Arc<ScriptedHost>, Requests) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
        let requests = Requests::default();
        let seen = requests.clone();
        tokio::spawn(async move {
            let mut script = script.into_iter();
            while let Ok((sock, _)) = listener.accept().await {
                let mut sock = BufReader::new(sock);
                let (mut line, mut length) = (String::new(), 0);
                while sock.read_line(&mut line).await.is_ok_and(|n| n > 2) {
                    if let Some((_, n)) = line.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")) {
                        length = n.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut body = vec![0; length];
                if length == 0 || sock.read_exact(&mut body).await.is_err() {
                    continue;
                }
                let body: Value = serde_json::from_slice(&body).unwrap();
                let messages = body["messages"].as_array().cloned().unwrap_or_default();
                let reply = if refused(&messages).is_none() { script.next() } else { None };
                seen.lock().unwrap().push(messages);
                let (status, reply) = match reply {
                    Some(error) if error["status"] == 413 => ("413 Payload Too Large", "{}".to_owned()),
                    Some(delta) => {
                        let end = json!({"choices": [{"delta": {}, "finish_reason": delta["finish"].as_str().unwrap_or("stop")}], "usage": delta["usage"]});
                        let delta = json!({"choices": [{"delta": delta, "finish_reason": null}]});
                        ("200 OK", format!("data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n"))
                    }
                    None => ("400 Bad Request", "{}".to_owned()),
                };
                let head = format!("HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", reply.len());
                let _ = sock.write_all(format!("{head}{reply}").as_bytes()).await;
            }
        });
        (Arc::new(ScriptedHost { url, data }), requests)
    }
}

#[async_trait::async_trait]
impl Host for ScriptedHost {
    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo { id: "mock-model".into(), name: "Mock".into(), effort: None }]
    }

    fn default_model(&self) -> Option<String> {
        Some("mock-model".into())
    }

    async fn model_client(&self, _: &str) -> Result<ModelClient, String> {
        let mut cfg = patchbay_llm::Config::new(patchbay_llm::WireFormat::ChatCompletions, &self.url, "mock-model");
        cfg.max_retries = 0;
        Ok(ModelClient {
            client: patchbay_llm::Client::new(cfg),
            system_prefix: Vec::new(),
            context_window: Some(1000),
            auto_compact_percent: Some(50),
            auto_compact_cap: None,
            plan_guarded: false,
            chatgpt: None,
            on_unauthorized: None,
        })
    }

    fn data_dir(&self) -> PathBuf {
        self.data.clone()
    }

    /// Nothing from the setup of whoever runs the tests, hooks above all.
    fn settings(&self) -> Settings {
        let claude = ClaudeConfig { skills: false, instructions: false, agents: false, mcp_servers: false, hooks: false, plugins: false, ..Default::default() };
        Settings { claude, ..Default::default() }
    }
}

/// Wait until a call asks for permission. It then stays open.
async fn until_a_call_waits(incoming: &mut UnboundedReceiver<Incoming>, requests: &Requests) {
    let wait = async {
        loop {
            match incoming.recv().await.expect("the connection is open") {
                Incoming::Request { method, .. } if method == "session/request_permission" => return,
                _ => {}
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(20), wait).await.is_err() {
        let requests = requests.lock().unwrap();
        panic!("no call asked for permission; request {} was refused for: {:?}", requests.len(), requests.last().and_then(|r| refused(r)));
    }
}

/// The last request was fine, and holds results for these calls, each told it was interrupted.
fn assert_interrupted(requests: &Requests, ids: &[&str]) {
    let requests = requests.lock().unwrap();
    let last = requests.last().unwrap();
    assert_eq!(refused(last), None, "{last:#?}");
    let results: Vec<&Value> = last.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(results.iter().map(|m| m["tool_call_id"].as_str().unwrap()).collect::<Vec<_>>(), ids);
    for r in results {
        assert!(r["content"].as_str().is_some_and(|t| t.contains("Interrupted") && t.contains("may have")), "{r}");
    }
}

/// The transcript answers every call by itself: reading it back has nothing to repair.
fn assert_stored_whole(store: &Store) -> Vec<Message> {
    let entries = store.load();
    let stored: Vec<Message> = entries.iter().filter_map(|e| if let Entry::Msg { m } = e { Some(m.clone()) } else { None }).collect();
    assert_eq!(restore(&entries).messages, stored);
    stored
}

/// Two stops, each followed by a message; the first message of calls has one that finished.
fn stopped_twice(dir: &TestDir) -> Vec<Value> {
    std::fs::write(dir.join("a.txt"), "text").unwrap();
    vec![
        calls(&[("c1", "Read", json!({"file_path": dir.join("a.txt")})), bash("c2")]),
        calls(&[bash("c3")]),
        text("all done"),
    ]
}

#[tokio::test]
async fn a_subagent_stopped_during_tool_calls_can_be_continued_twice() {
    let dir = TestDir::new("stop-subagent");
    let (host, requests) = ScriptedHost::new(dir.join("data"), stopped_twice(&dir)).await;
    let (a, b) = tokio::io::duplex(1 << 16);
    // Its own requests come back to it, and stay unanswered.
    let (peer, mut incoming) = rpc::connect(a, b);
    let parent = Session::new("stop-subagent".into(), dir.to_path_buf(), host, peer, "mock-model".into(), Mode::Default);
    let ctx = ToolCtx { session: parent.clone(), call_id: "t".into(), cancel: Default::default() };

    let task = json!({"description": "job", "prompt": "go", "name": "worker", "run_in_background": true});
    let started = Task::default().run(task, &ctx).await;
    assert!(!started.is_error, "{}", started.text_of());
    for (message, background) in [("go on", true), ("and again", false)] {
        until_a_call_waits(&mut incoming, &requests).await;
        parent.agents.stop_background();
        let stopped = async {
            while parent.agents.pending() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), stopped).await.expect("the subagent must stop");
        let r = SendMessage.run(json!({"to": "worker", "message": message, "run_in_background": background}), &ctx).await;
        assert!(!r.is_error && (background || r.text_of().contains("all done")), "{}", r.text_of());
    }
    assert_interrupted(&requests, &["c1", "c2", "c3"]);
    let child = parent.agents.find("worker").unwrap().child.clone();
    let stored = assert_stored_whole(&child.store);
    assert_eq!(child.state.lock().await.messages, stored);
}

/// An ACP client of an agent of its own, as after a start of the app.
fn connect(host: Arc<ScriptedHost>) -> (Peer, UnboundedReceiver<Incoming>) {
    let (to_agent, from_client) = tokio::io::duplex(1 << 20);
    let (to_client, from_agent) = tokio::io::duplex(1 << 20);
    tokio::spawn(crate::serve(host, from_client, to_client));
    rpc::connect(from_agent, to_agent)
}

fn prompt(sid: &str, text: &str) -> Value {
    json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]})
}

/// Send a prompt and stop it while a call waits. `steer`: a message sent into the turn before the stop.
async fn prompt_and_stop(peer: &Peer, incoming: &mut UnboundedReceiver<Incoming>, requests: &Requests, sid: &str, text: &str, steer: Option<&str>) {
    let turn = tokio::spawn({
        let (peer, params) = (peer.clone(), prompt(sid, text));
        async move { peer.request("session/prompt", params).await }
    });
    until_a_call_waits(incoming, requests).await;
    if let Some(t) = steer {
        assert_eq!(peer.request("session/steering", prompt(sid, t)).await.unwrap()["outcome"], "injected");
    }
    peer.notify("session/cancel", json!({"sessionId": sid}));
    let r = tokio::time::timeout(Duration::from_secs(20), turn).await.expect("the turn must end").unwrap().unwrap();
    assert_eq!(r["stopReason"], "cancelled");
}

/// A stopped main session stays in memory: nothing reads its history back before the next prompt.
#[tokio::test]
async fn a_main_session_stopped_during_tool_calls_goes_on_in_memory() {
    let dir = TestDir::new("stop-main");
    let (host, requests) = ScriptedHost::new(dir.join("data"), stopped_twice(&dir)).await;
    let (peer, mut incoming) = connect(host.clone());
    let s = peer.request("session/new", json!({"cwd": dir.to_path_buf(), "mcpServers": []})).await.unwrap();
    let sid = s["sessionId"].as_str().unwrap();
    prompt_and_stop(&peer, &mut incoming, &requests, sid, "go", Some("steered in")).await;
    prompt_and_stop(&peer, &mut incoming, &requests, sid, "go on", None).await;
    let r = peer.request("session/prompt", prompt(sid, "and again")).await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    assert_interrupted(&requests, &["c1", "c2", "c3"]);
    let stored = assert_stored_whole(&Store::new(&host.data_dir(), sid));
    assert!(stored.iter().any(|m| m.text().contains("steered in")));
}

/// A refusal takes its turn out of the history. After a compaction in that turn only the summary is
/// older than the turn, wherever the turn once began.
#[tokio::test]
async fn a_refusal_after_a_compaction_in_the_same_turn_leaves_the_summary() {
    let dir = TestDir::new("refusal-compacted");
    std::fs::write(dir.join("a.txt"), "text").unwrap();
    let read = |id| calls(&[(id, "Read", json!({"file_path": dir.join("a.txt")}))]);
    let mut full = read("c1");
    full["usage"] = json!({"prompt_tokens": 900, "completion_tokens": 1});
    let refusal = json!({"finish": "content_filter"});
    let script = vec![text("hello"), full, text("what happened"), read("c2"), read("c3"), refusal, text("all done")];
    let (host, requests) = ScriptedHost::new(dir.join("data"), script).await;
    let (peer, _incoming) = connect(host.clone());
    let s = peer.request("session/new", json!({"cwd": dir.to_path_buf(), "mcpServers": []})).await.unwrap();
    let sid = s["sessionId"].as_str().unwrap();
    for (text, stop) in [("one", "end_turn"), ("two", "refusal"), ("three", "end_turn")] {
        let r = peer.request("session/prompt", prompt(sid, text)).await.unwrap();
        assert_eq!(r["stopReason"], stop);
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    let last = serde_json::to_string(&requests[6]).unwrap();
    assert!(last.contains("what happened") && last.contains("three"), "{last}");
    assert!(!last.contains("tool_calls") && !last.contains("tool_call_id"), "{last}");
    let stored = restore(&Store::new(&host.data_dir(), sid).load()).messages;
    assert_eq!(stored.len(), 3, "the summary, the prompt and its answer: {stored:?}");
}

/// The same after an overflow, where the compaction keeps the turn's messages behind the summary: the
/// refusal takes them out of the history and of the transcript alike.
#[tokio::test]
async fn a_refusal_after_an_overflow_in_the_same_turn_leaves_the_summary_after_a_reload_too() {
    let dir = TestDir::new("refusal-overflow");
    std::fs::write(dir.join("a.txt"), "text").unwrap();
    let read = calls(&[("c1", "Read", json!({"file_path": dir.join("a.txt")}))]);
    let refusal = json!({"finish": "content_filter"});
    let script = vec![text("hello"), read, json!({"status": 413}), text("what happened"), refusal, text("all done")];
    let (host, requests) = ScriptedHost::new(dir.join("data"), script).await;
    let (a, b) = tokio::io::duplex(1 << 16);
    let (peer, _incoming) = rpc::connect(a, b);
    let session = Session::new("refusal-overflow".into(), dir.to_path_buf(), host, peer, "mock-model".into(), Mode::Default);
    for (text, stop, left) in [("one", "end_turn", 2), ("two", "refusal", 1), ("three", "end_turn", 3)] {
        let prompt = json!([{"type": "text", "text": text}]);
        let r = crate::turn::run_turn(session.clone(), &prompt, Default::default()).await.unwrap();
        assert_eq!(r.stop_reason, stop);
        let messages = session.state.lock().await.messages.clone();
        assert_eq!(messages.len(), left, "{messages:?}");
        assert_eq!(restore(&session.store.load()).messages, messages, "after {text}");
        assert_eq!(messages[0].text().contains("what happened"), text != "one", "{messages:?}");
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    let sent = |i: usize| serde_json::to_string(&requests[i]).unwrap();
    assert!(sent(4).contains("what happened") && sent(4).contains("c1"), "the retry holds the kept turn: {}", sent(4));
    assert!(sent(5).contains("what happened") && sent(5).contains("three") && !sent(5).contains("c1"), "{}", sent(5));
}

/// The app was closed during a call. The answer the reload adds is stored with the next prompt, so
/// a rewind counts the same messages in memory and in the transcript.
#[tokio::test]
async fn a_session_closed_during_a_call_goes_on_after_a_reload() {
    let dir = TestDir::new("stop-reload");
    let (host, requests) = ScriptedHost::new(dir.join("data"), vec![text("all done")]).await;
    let sid = "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69";
    let store = Store::new(&host.data_dir(), sid);
    store.append(&Entry::Meta { cwd: dir.to_string_lossy().into(), model: "mock-model".into(), mode: "default".into(), minify: None, effort: None });
    store.append(&Entry::Msg { m: Message::user("go") });
    let call = ToolCall { id: "c1".into(), name: "Bash".into(), arguments: json!({"command": "echo hi"}), signature: None };
    store.append(&Entry::Msg { m: Message::with_parts(Role::Assistant, vec![Part::ToolCall(call)]) });

    let (peer, _incoming) = connect(host.clone());
    peer.request("session/load", json!({"sessionId": sid, "cwd": dir.to_path_buf(), "mcpServers": []})).await.unwrap();
    let r = peer.request("session/prompt", prompt(sid, "go on")).await.unwrap();
    assert_eq!(r["stopReason"], "end_turn");
    assert_interrupted(&requests, &["c1"]);
    assert_stored_whole(&store);

    peer.request("patchbay/rewind/execute", json!({"sessionId": sid, "targetPromptIndex": 1})).await.unwrap();
    let left = restore(&store.load()).messages;
    assert_eq!(left.len(), 3, "the prompt, the call and its answer: {left:?}");
    assert!(matches!(&left[2].parts[..], [Part::ToolResult(_)]), "{left:?}");
}

/// A refused request says how many calls its history left open, as a number for the log.
#[tokio::test]
async fn a_refused_request_reports_its_open_calls() {
    let dir = TestDir::new("refused-count");
    let (host, _) = ScriptedHost::new(dir.join("data"), Vec::new()).await;
    let (peer, _incoming) = connect(host);
    let s = peer.request("session/new", json!({"cwd": dir.to_path_buf(), "mcpServers": []})).await.unwrap();
    let err = peer.request("session/prompt", prompt(s["sessionId"].as_str().unwrap(), "go")).await.unwrap_err();
    assert_eq!((err.code, err.data), (-32603, Some(json!({"openCalls": 0}))));

    let call = |id: &str| Part::ToolCall(ToolCall { id: id.into(), name: "Bash".into(), arguments: json!({}), signature: None });
    let open = [Message::user("go"), Message::with_parts(Role::Assistant, vec![call("a"), call("b")]), Message::user("go on")];
    assert_eq!((open_calls(&open), open_calls(&open[..1])), (2, 0));
}

/// Some calls of a message have results and one has none: only that one is answered, beside them.
#[test]
fn a_partly_answered_message_gets_only_what_is_missing() {
    let call = |id: &str| ToolCall { id: id.into(), name: "Bash".into(), arguments: json!({}), signature: None };
    let done = Part::ToolResult(ToolResult::text(&call("a"), "fine", false));
    let entries = [
        Message::user("go"),
        Message::with_parts(Role::Assistant, vec![Part::ToolCall(call("a")), Part::ToolCall(call("b"))]),
        Message::with_parts(Role::User, vec![done.clone(), Part::Text("note".into())]),
    ]
    .map(|m| Entry::Msg { m });
    let r = restore(&entries).messages;
    assert_eq!(r.len(), 3);
    let [first, Part::ToolResult(second), Part::Text(_)] = &r[2].parts[..] else { panic!("{:?}", r[2]) };
    assert_eq!(first, &done);
    assert!(second.call_id == "b" && second.is_error && second.joined_text().contains("may have"), "{second:?}");
}

/// A stop while the provider had paused its own search: the search call has no result, and the
/// next message is the user's. While the model goes on itself, the result is still to come.
#[test]
fn a_paused_search_that_never_went_on_is_dropped() {
    let block = |v: Value| Part::Reasoning { text: String::new(), signature: None, opaque: Some(v) };
    let search = |id: &str| block(json!({"type": "server_tool_use", "id": id, "name": "web_search", "input": {}}));
    let found = |id: &str| block(json!({"type": "web_search_tool_result", "tool_use_id": id, "content": []}));
    let said = Part::Text("looking".into());
    let history = [
        Message::user("go"),
        Message::with_parts(Role::Assistant, vec![search("s1")]),
        Message::with_parts(Role::Assistant, vec![found("s1"), search("s2"), found("s2"), said.clone(), search("s3")]),
        Message::user("go on"),
        Message::with_parts(Role::Assistant, vec![said.clone(), search("s4")]),
    ];
    let r = restore(&history.clone().map(|m| Entry::Msg { m })).messages;
    assert_eq!(r.len(), history.len());
    assert_eq!(r[1], history[1]);
    assert_eq!(r[2].parts, [found("s1"), search("s2"), found("s2"), said.clone()]);
    assert_eq!(r[4].parts, [said]);
}
