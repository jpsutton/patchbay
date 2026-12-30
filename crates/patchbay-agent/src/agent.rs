//! The ACP server: methods in, session updates and permission requests out.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use patchbay_llm::Effort;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::host::Host;
use crate::rpc::{self, Incoming, Peer, RpcError};
use crate::session::{self, Mode, Session};
use crate::turn;

type Sessions = Arc<Mutex<HashMap<String, Arc<Session>>>>;

/// The ACP config option that turns minified prompts on and off.
const MINIFY_OPTION: &str = "minify_prompts";
/// The ACP config option that sets the session's reasoning effort.
const EFFORT_OPTION: &str = "effort";

const EFFORTS: [(Effort, &str, &str); 7] = [
    (Effort::None, "Off", "No extended thinking"),
    (Effort::Minimal, "Minimal", "Barely any thinking"),
    (Effort::Low, "Low", "Quick answers"),
    (Effort::Medium, "Medium", "Balanced"),
    (Effort::High, "High", "Thinks longer on hard problems"),
    (Effort::Xhigh, "Extra high", "Thinks longer still"),
    (Effort::Max, "Max", "As much thinking as the model allows"),
];

fn effort_name(e: Effort) -> &'static str {
    EFFORTS.iter().find(|(x, ..)| *x == e).map_or("", |(_, n, _)| n)
}

/// The session's options. `model_default` is the effort the current model is set up with.
fn config_options(s: &Session, model_default: Option<Effort>) -> Value {
    let default_name = match model_default {
        Some(e) => format!("Model default ({})", effort_name(e)),
        None => "Model default".to_owned(),
    };
    let mut efforts = vec![json!({"value": "default", "name": default_name, "description": "The effort set for this model in Settings"})];
    efforts.extend(EFFORTS.iter().map(|(e, name, desc)| json!({"value": e.as_str(), "name": name, "description": desc})));
    let effort = *s.effort.lock().unwrap();
    json!([{
        "id": EFFORT_OPTION,
        "name": "Thinking",
        "description": "How hard the model reasons before it answers. Models without reasoning ignore it.",
        "category": "thought_level",
        "type": "select",
        "currentValue": effort.map_or("default", Effort::as_str),
        "options": efforts,
    }, {
        "id": MINIFY_OPTION,
        "name": "Compact prompts",
        "description": "Send the agent's own prompts in a shortened form to save input tokens, and ask it to reply tersely, like caveman.",
        "type": "select",
        "currentValue": if s.minifying() { "on" } else { "off" },
        "options": [
            {"value": "off", "name": "Off", "description": "Full prompts"},
            {"value": "on", "name": "On", "description": "Terse prompts and terse replies"},
        ],
    }])
}

impl Agent {
    /// The effort `model_id` is set up with.
    fn model_effort(&self, model_id: &str) -> Option<Effort> {
        self.host.models().into_iter().find(|m| m.id == model_id).and_then(|m| m.effort)
    }

    async fn options_of(&self, s: &Session) -> Value {
        let model = s.state.lock().await.model_id.clone();
        config_options(s, self.model_effort(&model))
    }
}

struct Agent {
    host: Arc<dyn Host>,
    peer: Peer,
    sessions: Sessions,
    /// The client keeps `session/prompt` open for background subagents.
    subagents_cap: std::sync::atomic::AtomicBool,
}

/// Serve ACP on `reader` and `writer` until the client hangs up.
pub async fn serve(
    host: Arc<dyn Host>,
    reader: impl AsyncRead + Unpin + Send + 'static,
    writer: impl AsyncWrite + Unpin + Send + 'static,
) -> anyhow::Result<()> {
    let (peer, incoming) = rpc::connect(reader, writer);
    serve_agent(Arc::new(Agent { host, peer, sessions: Sessions::default(), subagents_cap: Default::default() }), incoming).await
}

async fn serve_agent(agent: Arc<Agent>, mut incoming: tokio::sync::mpsc::UnboundedReceiver<Incoming>) -> anyhow::Result<()> {
    // Every request handler, so the end of the connection can abort and await them: a detached
    // handler would keep its `Arc<Session>` (and with it the session's MCP child set) alive.
    let mut handlers = tokio::task::JoinSet::new();
    // By session id: what the next stop cancels. A prompt gets its token here, where messages are
    // read in order, so a stop right behind it also covers a turn that has not started yet.
    let mut stops: HashMap<String, CancellationToken> = HashMap::new();
    while let Some(msg) = incoming.recv().await {
        while handlers.try_join_next().is_some() {}
        match msg {
            Incoming::Request { method, params, reply } => {
                let agent = agent.clone();
                let stop = match params["sessionId"].as_str() {
                    Some(id) if agent.session(id).is_some() => stops.entry(id.to_owned()).or_default().child_token(),
                    _ => CancellationToken::new(),
                };
                handlers.spawn(async move { reply.send(agent.handle(&method, params, stop).await) });
            }
            Incoming::Notification { method, params } => {
                if method == "session/cancel"
                    && let Some(s) = params["sessionId"].as_str().and_then(|id| agent.session(id))
                {
                    if let Some(t) = stops.remove(&s.id) {
                        t.cancel();
                    }
                    if let Some(t) = s.cancel.lock().unwrap().as_ref() {
                        t.cancel();
                    }
                    // Cancellation is cooperative; a turn stuck in a tool or subagent ignores
                    // it and would hold the session past the stop. Its saved state is on disk.
                    s.abort_turn();
                    let (foreground, background) = tokio::join!(s.shells.stop_foreground(), s.shells.kill_background());
                    // Its commands have been told to stop; that alone must not end the connection.
                    for error in [foreground, background].into_iter().filter_map(Result::err) {
                        tracing::warn!(session = %s.id, %error, "a stopped command could not be confirmed ended; the session goes on");
                    }
                    s.agents.stop_background();
                }
            }
        }
    }
    // The client is gone: stop whatever still runs.
    let sessions: Vec<_> = agent.sessions.lock().unwrap().values().cloned().collect();
    let mut first_stop_error = None;
    for s in sessions {
        if let Err(error) = end_session(&s).await {
            if first_stop_error.is_none() { first_stop_error = Some(error); }
        }
    }
    handlers.abort_all();
    while handlers.join_next().await.is_some() {}
    if let Some(error) = first_stop_error { return Err(error); }
    Ok(())
}

/// Stop whatever still runs in a session whose client is gone.
pub(crate) async fn end_session(s: &Session) -> anyhow::Result<()> {
    if let Some(t) = s.cancel.lock().unwrap().as_ref() {
        t.cancel();
    }
    s.abort_turn();
    let stopped = s.shells.kill_all().await;
    s.agents.stop_background();
    s.agents.close_status(&s.agents_status_path());
    stopped
}

fn param_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params[key].as_str().ok_or_else(|| RpcError::invalid_params(format!("{key} is required")))
}

impl Agent {
    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    fn need_session(&self, params: &Value) -> Result<Arc<Session>, RpcError> {
        let id = param_str(params, "sessionId")?;
        self.session(id).ok_or_else(|| RpcError::invalid_params(format!("unknown session {id}")))
    }

    /// `stop` is cancelled by the first stop of the session that comes after this request.
    async fn handle(&self, method: &str, params: Value, stop: CancellationToken) -> Result<Value, RpcError> {
        // Extension methods may arrive with ACP's leading underscore.
        match method.trim_start_matches('_') {
            "initialize" => {
                self.subagents_cap.store(params["clientCapabilities"]["_meta"]["subagents"].as_bool().unwrap_or(false), Ordering::SeqCst);
                Ok(json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                    "mcpCapabilities": {"http": true, "sse": false},
                },
                "agentInfo": {"name": "patchbay", "title": "Patchbay", "version": env!("CARGO_PKG_VERSION")},
                "authMethods": [],
                "_meta": {"steering": {"supported": true}},
                }))
            }
            "authenticate" => Ok(json!({})),
            "session/new" => self.new_session(&params).await,
            "session/load" => self.load_session(&params).await,
            "session/prompt" => self.prompt(&params, stop).await,
            "session/set_model" => {
                let s = self.need_session(&params)?;
                let id = param_str(&params, "modelId")?;
                if !self.host.models().iter().any(|m| m.id == id) {
                    return Err(RpcError::invalid_params(format!("unknown model {id}")));
                }
                let mode = {
                    let mut st = s.state.lock().await;
                    st.model_id = id.to_owned();
                    st.mode
                };
                s.save_meta(id, mode);
                // Each model has its own cache.
                s.cache_reset();
                // The "model default" effort follows the model.
                s.update(json!({"sessionUpdate": "config_option_update", "configOptions": self.options_of(&s).await}));
                Ok(json!({}))
            }
            "session/set_mode" => {
                let s = self.need_session(&params)?;
                let mode = Mode::parse(param_str(&params, "modeId")?).ok_or_else(|| RpcError::invalid_params("unknown mode"))?;
                let model = {
                    let mut st = s.state.lock().await;
                    st.mode = mode;
                    st.model_id.clone()
                };
                s.save_meta(&model, mode);
                s.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": mode.id()}));
                Ok(json!({}))
            }
            "session/set_config_option" => {
                let s = self.need_session(&params)?;
                match param_str(&params, "configId")? {
                    MINIFY_OPTION => {
                        let on = match param_str(&params, "value")? {
                            "on" | "true" => true,
                            "off" | "false" => false,
                            other => return Err(RpcError::invalid_params(format!("{other:?} is not on or off"))),
                        };
                        *s.minify.lock().unwrap() = Some(on);
                    }
                    EFFORT_OPTION => {
                        let effort = match param_str(&params, "value")? {
                            "default" => None,
                            v => Some(Effort::parse(v).ok_or_else(|| RpcError::invalid_params(format!("unknown effort {v:?}")))?),
                        };
                        *s.effort.lock().unwrap() = effort;
                        // Changing the thinking settings changes the request's cached prefix.
                        s.cache_reset();
                    }
                    other => return Err(RpcError::invalid_params(format!("unknown config option {other}"))),
                }
                let (model, mode) = {
                    let st = s.state.lock().await;
                    (st.model_id.clone(), st.mode)
                };
                s.save_meta(&model, mode);
                Ok(json!({"configOptions": self.options_of(&s).await}))
            }
            "session/steering" => self.steer(&params),
            "patchbay/rewind/points" => {
                let s = self.need_session(&params)?;
                let points: Vec<Value> = s
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(i, p)| json!({"prompt_index": i, "prompt_preview": p.preview}))
                    .collect();
                Ok(json!({"rewind_points": points}))
            }
            "patchbay/rewind/execute" => self.rewind(&params).await,
            "patchbay/fork" => self.fork(&params),
            // Stop one running tool call; the turn goes on and the model sees it was stopped.
            "patchbay/cancel_tool" => {
                let s = self.need_session(&params)?;
                let id = param_str(&params, "toolCallId")?;
                // `subagent:<id>` stops a background subagent instead (the client's Stop button on
                // its row), so the client needs no method of its own for it.
                if let Some(agent) = id.strip_prefix("subagent:") {
                    return Ok(json!({"cancelled": s.agents.stop(agent)}));
                }
                let token = s.calls.lock().unwrap().get(id).cloned();
                if let Some(t) = &token {
                    t.cancel();
                }
                Ok(json!({"cancelled": token.is_some()}))
            }
            // Stop one background shell started with Bash `run_in_background`.
            "patchbay/kill_shell" => {
                let s = self.need_session(&params)?;
                Ok(json!({"killed": s.shells.kill(param_str(&params, "shellId")?)}))
            }
            // Move the running foreground shell commands to the background, so the turn goes on
            // and reads a steered message (the host's forced send).
            "patchbay/background_tools" => {
                let s = self.need_session(&params)?;
                s.shells.background_foreground();
                Ok(json!({}))
            }
            _ => Err(RpcError::new(-32601, format!("method not found: {method}"))),
        }
    }

    /// Drop a prompt and everything after it; with `mode: "all"` also put back the files they changed.
    async fn rewind(&self, params: &Value) -> Result<Value, RpcError> {
        let s = self.need_session(params)?;
        if s.busy.load(Ordering::SeqCst) {
            return Err(RpcError::invalid_params("a turn is running; stop it first"));
        }
        let target = params["targetPromptIndex"].as_u64().ok_or_else(|| RpcError::invalid_params("targetPromptIndex is required"))? as usize;
        let revert_files = params["mode"] == "all";
        let (msg_index, failed) = {
            let mut prompts = s.prompts.lock().unwrap();
            if target >= prompts.len() {
                return Err(RpcError::invalid_params("no rewind point for that prompt"));
            }
            let mut failed = Vec::new();
            if revert_files {
                // Refuse before touching anything, so history and snapshots survive for a retry.
                let data = s.host.data_dir();
                if let Some(path) = prompts[target..].iter().flat_map(|p| p.files.keys()).find(|k| crate::tools::protected_path(&data, k)) {
                    return Err(RpcError::invalid_params(&format!("cannot revert {}: one of Patchbay's own data files", path.display())));
                }
                for p in prompts[target..].iter().rev() {
                    for (path, old) in &p.files {
                        let r = match old {
                            Some(bytes) => std::fs::write(path, bytes),
                            None => match std::fs::remove_file(path) {
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                                r => r,
                            },
                        };
                        if let Err(e) = r {
                            failed.push(format!("{}: {e}", path.display()));
                        }
                    }
                }
            }
            let msg_index = prompts[target].msg_index;
            prompts.truncate(target);
            (msg_index, failed)
        };
        s.state.lock().await.messages.truncate(msg_index);
        s.store.append(&crate::store::Entry::Truncate { len: msg_index });
        s.files.lock().unwrap().clear();
        s.notified.lock().unwrap().clear();
        *s.told.lock().unwrap() = None; // the message that carried a change note may be gone
        if failed.is_empty() {
            Ok(json!({}))
        } else {
            Err(RpcError::internal(format!("could not restore some files: {}", failed.join("; "))))
        }
    }

    /// `patchbay/fork`: copy this session into a new stored one and return its id, which
    /// `session/load` then opens. With `targetPromptIndex` (a rewind point) the copy stops just
    /// before that prompt, as a rewind there would; without it, it has the whole conversation. The
    /// source is not changed. Files are not touched: the fork works in the folder as it is now.
    fn fork(&self, params: &Value) -> Result<Value, RpcError> {
        let s = self.need_session(params)?;
        if s.busy.load(Ordering::SeqCst) {
            return Err(RpcError::invalid_params("a turn is running; stop it first"));
        }
        let keep = match params["targetPromptIndex"].as_u64() {
            None => None,
            Some(t) => {
                let prompts = s.prompts.lock().unwrap();
                Some(prompts.get(t as usize).ok_or_else(|| RpcError::invalid_params("no fork point for that prompt"))?.msg_index)
            }
        };
        let entries = crate::store::fork_entries(&s.store.load(), keep);
        if !entries.iter().any(|e| matches!(e, crate::store::Entry::Meta { .. })) {
            return Err(RpcError::internal("this session has nothing stored to fork yet"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        crate::store::Store::new(&self.host.data_dir(), &id)
            .create_with(&entries)
            .map_err(|e| RpcError::internal(format!("could not write the fork: {e}")))?;
        Ok(json!({"sessionId": id}))
    }

    /// `session/steering`: a message for the running turn, read before its next model request.
    fn steer(&self, params: &Value) -> Result<Value, RpcError> {
        let s = self.need_session(params)?;
        let parts = turn::blocks_to_parts(&params["prompt"]);
        if parts.is_empty() {
            return Err(RpcError::invalid_params("the message is empty"));
        }
        let mut inbox = s.steer.lock().unwrap();
        if !inbox.open {
            // No turn will read it: the client sends it as a prompt of its own.
            return Ok(json!({"outcome": "promptRequired"}));
        }
        inbox.queued.push(parts);
        drop(inbox);
        s.steered.notify_one();
        Ok(json!({"outcome": "injected"}))
    }

    /// Load the session's Claude Code setup, run its SessionStart hooks (`source`: startup or
    /// resume) and announce its slash commands.
    async fn start_claude(&self, s: &Session, source: &str) {
        s.reload_claude();
        let setup = s.claude();
        if setup.has_hooks("SessionStart") {
            let mode = s.state.lock().await.mode;
            let mut input = s.hook_input(mode);
            input["source"] = json!(source);
            let r = crate::claude::run_hooks(&setup.hooks, "SessionStart", None, input, &s.cwd).await;
            s.hook_notes(&r.notes);
            s.start_context.lock().unwrap().extend(r.context);
        }
        s.announce_commands();
    }

    async fn session_info(&self, s: &Session) -> Value {
        let st = s.state.lock().await;
        json!({
            "configOptions": config_options(s, self.model_effort(&st.model_id)),
            "models": {
                "currentModelId": st.model_id,
                "availableModels": self.host.models().iter().map(|m| json!({"modelId": m.id, "name": m.name})).collect::<Vec<_>>(),
            },
            "modes": {
                "currentModeId": st.mode.id(),
                "availableModes": [
                    {"id": "default", "name": "Default", "description": "Asks before changing files or running commands"},
                    {"id": "plan", "name": "Plan", "description": "Reads and plans; changes nothing until the plan is approved"},
                ],
            },
        })
    }

    /// Connect the MCP servers the client passed and the ones in the user's Claude Code setup
    /// (the client's win on a name clash). Call after `start_claude`.
    async fn attach_mcp(&self, s: &Arc<Session>, params: &Value) {
        let mut servers: Vec<Value> = params["mcpServers"].as_array().cloned().unwrap_or_default();
        for e in &s.claude().mcp {
            if !servers.iter().any(|v| v["name"] == e.name.as_str()) {
                servers.push(e.config.clone());
            }
        }
        if servers.is_empty() {
            return;
        }
        *s.mcp_cfg.lock().unwrap() = Some(Value::Array(servers));
        crate::park::connect(s).await;
        crate::park::spawn_parker(s);
    }

    async fn new_session(&self, params: &Value) -> Result<Value, RpcError> {
        let cwd = PathBuf::from(param_str(params, "cwd")?);
        let model = params["_meta"]["model"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| self.host.default_model())
            .ok_or_else(|| RpcError::internal("add a provider and model in Settings first"))?;
        let id = uuid::Uuid::new_v4().to_string();
        let s = Session::new(id.clone(), cwd, self.host.clone(), self.peer.clone(), model.clone(), Mode::Default);
        if let Some(on) = params["_meta"]["minifyPrompts"].as_bool() {
            *s.minify.lock().unwrap() = Some(on);
        }
        s.save_meta(&model, Mode::Default);
        s.keep_open.store(self.subagents_cap.load(Ordering::SeqCst), Ordering::SeqCst);
        self.start_claude(&s, "startup").await;
        self.attach_mcp(&s, params).await;
        self.sessions.lock().unwrap().insert(id.clone(), s.clone());
        crate::cache::spawn_auto(&s);
        let mut info = self.session_info(&s).await;
        info["sessionId"] = json!(id);
        Ok(info)
    }

    async fn load_session(&self, params: &Value) -> Result<Value, RpcError> {
        let id = param_str(params, "sessionId")?.to_owned();
        // The id becomes a file path below, so only one this agent minted may pass.
        if !crate::store::valid_session_id(&id) {
            return Err(RpcError::invalid_params(format!("invalid sessionId {id}")));
        }
        if let Some(s) = self.session(&id) {
            return Ok(self.session_info(&s).await);
        }
        let probe = crate::store::Store::new(&self.host.data_dir(), &id);
        if !probe.exists() {
            return Err(RpcError::invalid_params(format!("no stored session {id}")));
        }
        let entries = probe.load();
        let restored = session::restore(&entries);
        let cwd = params["cwd"].as_str().map(PathBuf::from).or_else(|| restored.cwd.clone().map(PathBuf::from));
        let Some(cwd) = cwd else { return Err(RpcError::invalid_params("cwd is required")) };
        // The client's pin wins over the transcript's: the model may have been changed while the
        // session was stopped. A removed model is refused, never swapped for one nobody picked.
        let model = match params["_meta"]["model"].as_str().or(restored.model.as_deref()) {
            Some(m) if self.host.models().iter().any(|k| k.id == m) => m.to_owned(),
            Some(m) => return Err(RpcError::model_removed(m)),
            None => self
                .host
                .default_model()
                .ok_or_else(|| RpcError::internal("add a provider and model in Settings first"))?,
        };
        let mode = restored.mode.unwrap_or(Mode::Default);
        let s = Session::new(id.clone(), cwd, self.host.clone(), self.peer.clone(), model.clone(), mode);
        s.keep_open.store(self.subagents_cap.load(Ordering::SeqCst), Ordering::SeqCst);
        // The session's own choice is remembered; a caller may set it again on load.
        *s.minify.lock().unwrap() = params["_meta"]["minifyPrompts"].as_bool().or(restored.minify);
        *s.effort.lock().unwrap() = restored.effort;
        *s.prompts.lock().unwrap() = session::prompts_of(&restored.messages);
        let mut messages = restored.messages;
        if restored.answered {
            // The next prompt adds it again and stores it. Opening a session should not write it.
            messages.pop();
        }
        s.state.lock().await.messages = messages;
        *s.goal.lock().unwrap() = restored.goal;
        *s.frozen.lock().unwrap() = restored.frozen.map(Arc::new);
        s.replay(&entries);
        if restored.model.as_deref() != Some(model.as_str()) {
            s.save_meta(&model, mode);
        }
        crate::goal::announce(&s);
        self.start_claude(&s, "resume").await;
        self.attach_mcp(&s, params).await;
        self.sessions.lock().unwrap().insert(id, s.clone());
        crate::cache::spawn_auto(&s);
        Ok(self.session_info(&s).await)
    }

    /// Run a turn; `token` cancels it.
    async fn prompt(&self, params: &Value, token: CancellationToken) -> Result<Value, RpcError> {
        let s = self.need_session(params)?;
        if s.busy.swap(true, Ordering::SeqCst) {
            return Err(RpcError::invalid_params("a turn is already running in this session"));
        }
        *s.cancel.lock().unwrap() = Some(token.clone());
        s.steer.lock().unwrap().open = true;
        // The turn is its own task so a stop can abort it even when it ignores cancellation.
        let prompt = params["prompt"].clone();
        let turn = spawn_turn(&s, &token.clone(), {
            let s = s.clone();
            // Inside the task so a stop can abort a restart of the servers, and `busy` still
            // clears through the normal path below.
            async move {
                crate::park::unpark(&s).await;
                s.answer_open_calls().await;
                turn::run_turn(s, &prompt, token).await
            }
        });
        let ended = {
            let _guard = TurnGuard(&s);
            let ended = turn.await;
            *s.turn.lock().unwrap() = None;
            ended
        };
        let result = match ended {
            Ok(r) => r,
            // Aborted by a stop: report it as the cancellation the client expects, with what its
            // subagents used (`run_turn` did not get to add that, and the next turn must not).
            Err(e) if e.is_cancelled() => {
                let usage = std::mem::take(&mut *s.extra_usage.lock().unwrap());
                Ok(turn::TurnResult { stop_reason: "cancelled", usage, stop_details: None })
            }
            Err(e) => Err(patchbay_llm::Error::new(format!("the turn ended without a result: {e}"))),
        };
        // A message steered in after the turn's last step (it stopped early, failed or was
        // cancelled) still goes into the history, so the next turn sees what the user saw sent.
        let left = s.take_steered(true);
        s.steer.lock().unwrap().open = false;
        // Counted before the repair below: it tells a refused history from other refused requests.
        let open_calls = match &result {
            Err(e) if e.status == Some(400) => Some(session::open_calls(&s.state.lock().await.messages)),
            _ => None,
        };
        // A stop during a tool call leaves the call without a result.
        s.answer_open_calls().await;
        if !left.is_empty() {
            s.record(patchbay_llm::Message::with_parts(patchbay_llm::Role::User, left)).await;
        }
        *s.cancel.lock().unwrap() = None;
        *s.idle_since.lock().unwrap() = std::time::Instant::now();
        s.busy.store(false, Ordering::SeqCst);
        match result {
            Ok(r) => Ok(json!({
                "stopReason": r.stop_reason,
                "_meta": r.stop_details.as_ref().map(|d| json!({"stopDetails": d})),
                "usage": {
                    "inputTokens": r.usage.input,
                    "outputTokens": r.usage.output,
                    "thoughtTokens": r.usage.reasoning,
                    "cachedReadTokens": r.usage.cached_read,
                    "cachedWriteTokens": r.usage.cache_write,
                    "totalTokens": r.usage.input + r.usage.output,
                },
            })),
            Err(e) => {
                let mut rpc = provider_turn_error(e);
                if let Some(n) = open_calls {
                    rpc.data.get_or_insert_with(|| json!({}))["openCalls"] = json!(n);
                }
                Err(rpc)
            }
        }
    }
}

/// Stops the registered turn when the request handler waiting for it is dropped (the connection
/// ended): the turn's `JoinHandle` goes with the handler, and that alone would detach the turn.
struct TurnGuard<'a>(&'a Session);

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.0.abort_turn();
    }
}

/// Run a turn as a task of its own, registered so a stop can abort it. A stop cancels `token`
/// before it looks for the turn, so one that looked before the turn was registered is seen here.
fn spawn_turn<T: Send + 'static>(s: &Session, token: &CancellationToken, turn: impl Future<Output = T> + Send + 'static) -> tokio::task::JoinHandle<T> {
    let task = tokio::spawn(turn);
    *s.turn.lock().unwrap() = Some(task.abort_handle());
    if token.is_cancelled() {
        s.abort_turn();
    }
    task
}

/// A failed turn as the client sees it. `data` holds only our own fixed kind and, for a limit whose
/// response said when it clears, that time in epoch seconds.
fn provider_turn_error(error: patchbay_llm::Error) -> RpcError {
    let mut rpc = RpcError::internal(error.to_string());
    rpc.data = error.error_kind().map(|kind| match error.resets_at() {
        Some(at) => json!({"errorKind": kind, "resetsAt": at}),
        None => json!({"errorKind": kind}),
    });
    rpc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_turn_error_sends_only_safe_text_and_kind() {
        let _flag = patchbay_llm::errbody::testing::debug_flag(false);
        let marker = "sk-test-ECHOED-KEY";
        let body = r#"{"error":{"message":"sk-test-ECHOED-KEY","code":"sk-test-ECHOED-KEY"}}"#;
        for (status, data) in [(410, Some(json!({"errorKind": "model_unavailable"}))), (429, Some(json!({"errorKind": "rate_limit"}))), (418, None)] {
            let error = patchbay_llm::Error::from_response(status, Some(marker), marker, body);
            let rpc = provider_turn_error(error);
            assert_eq!(rpc.code, -32603);
            assert_eq!(rpc.data, data);
            assert!(rpc.message.ends_with(&format!("(HTTP {status})")));
            assert!(!rpc.message.contains(marker));
        }
        // A reset time goes out with a limit, as a number, and with nothing else.
        let hints = patchbay_llm::Hints { resets_at: Some(1_794_449_520), ..Default::default() };
        let limited = |status| patchbay_llm::Error { hints, ..patchbay_llm::Error::from_response(status, Some(marker), marker, body) };
        assert_eq!(provider_turn_error(limited(429)).data, Some(json!({"errorKind": "rate_limit", "resetsAt": 1_794_449_520u64})));
        assert_eq!(provider_turn_error(limited(503)).data, Some(json!({"errorKind": "overloaded"})));
        let mut spent = limited(429);
        spent.hints.billing = true;
        assert_eq!(provider_turn_error(spent).data, Some(json!({"errorKind": "billing"})));
    }

    /// The host a test agent runs against: no model is called, only `data_dir` and the model ids.
    struct TestHost(PathBuf, &'static [&'static str]);

    #[async_trait::async_trait]
    impl Host for TestHost {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            self.1.iter().map(|id| crate::host::ModelInfo { id: (*id).into(), name: (*id).into(), effort: None }).collect()
        }

        async fn model_client(&self, _: &str) -> Result<crate::host::ModelClient, String> {
            Err("no model in tests".into())
        }

        fn data_dir(&self) -> PathBuf {
            self.0.clone()
        }
    }

    /// An agent with nowhere to talk to: the peer's reader is held for the test's life.
    fn test_agent(data: PathBuf) -> (Agent, tokio::task::JoinHandle<()>) {
        test_agent_with(data, &[])
    }

    fn test_agent_with(data: PathBuf, models: &'static [&'static str]) -> (Agent, tokio::task::JoinHandle<()>) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (peer, mut incoming) = rpc::connect(a, b);
        let keep = tokio::spawn(async move { let _ = incoming.recv().await; });
        (Agent { host: Arc::new(TestHost(data, models)), peer, sessions: Sessions::default(), subagents_cap: Default::default() }, keep)
    }

    /// `session/load` names a file with the id it is given, so only an id this agent
    /// could have minted (a canonical UUID) is allowed to reach the store.
    #[tokio::test]
    async fn session_load_refuses_ids_that_could_name_another_file() {
        let data = crate::test_dir::TestDir::new("load");
        let (agent, keep) = test_agent(data.to_path_buf());
        for bad in ["", "..", "../secrets", "../../etc/passwd", "a/b", "a\\b"] {
            let err = agent.load_session(&json!({"sessionId": bad})).await.unwrap_err();
            assert_eq!(err.code, -32602, "{bad:?}");
            assert!(err.message.contains("invalid sessionId"), "{bad:?} reached the store: {err}");
        }
        // A well-formed id passes the format check and fails only because nothing is stored.
        let id = "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69";
        let err = agent.load_session(&json!({"sessionId": id})).await.unwrap_err();
        assert!(err.message.contains("no stored session"), "{err}");
        keep.abort();
    }

    const STORED: &str = "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69";

    /// Load a stored session last on `stored` (`None`: a transcript that names no model) with
    /// `requested` as `_meta.model`. Returns the answer, whether the agent now holds the session, and
    /// the model the transcript names afterwards.
    async fn load_with(
        stored: Option<&str>,
        requested: Option<&str>,
        models: &'static [&'static str],
    ) -> (Result<Value, RpcError>, bool, Option<String>) {
        let data = crate::test_dir::TestDir::new("load-model");
        let (agent, keep) = test_agent_with(data.to_path_buf(), models);
        let store = crate::store::Store::new(&agent.host.data_dir(), STORED);
        if let Some(m) = stored {
            store.append(&crate::store::Entry::Meta {
                cwd: data.to_string_lossy().into_owned(),
                model: m.into(),
                mode: "default".into(),
                minify: None,
                effort: None,
            });
        }
        store.append(&crate::store::Entry::Msg { m: patchbay_llm::Message::user("hi") });
        let got = agent
            .load_session(&json!({"sessionId": STORED, "cwd": data.to_string_lossy(), "_meta": {"model": requested}}))
            .await;
        let held = agent.session(STORED).is_some();
        let saved = session::restore(&store.load()).model;
        keep.abort();
        (got, held, saved)
    }

    fn assert_removed(got: Result<Value, RpcError>, model: &str) {
        let err = got.expect_err("a removed model must not load");
        assert_eq!(err.code, -32602);
        assert_eq!(err.message, format!("model {model} was removed; pick another model"));
        assert_eq!(err.data, Some(json!({"kind": "model_removed", "model": model})));
    }

    #[tokio::test]
    async fn session_load_refuses_removed_stored_model_without_switching() {
        let (got, held, saved) = load_with(Some("pb-gone"), None, &["pb-kept"]).await;
        assert_removed(got, "pb-gone");
        assert!(!held);
        assert_eq!(saved.as_deref(), Some("pb-gone"));
    }

    #[tokio::test]
    async fn session_load_uses_a_valid_requested_model_over_a_removed_stored_one() {
        let (got, held, saved) = load_with(Some("pb-gone"), Some("pb-kept"), &["pb-other", "pb-kept"]).await;
        assert_eq!(got.unwrap()["models"]["currentModelId"], "pb-kept");
        assert!(held);
        assert_eq!(saved.as_deref(), Some("pb-kept"), "the transcript must name the new model");
    }

    #[tokio::test]
    async fn session_load_refuses_an_unknown_requested_model() {
        let (got, held, saved) = load_with(Some("pb-kept"), Some("pb-gone"), &["pb-kept"]).await;
        assert_removed(got, "pb-gone");
        assert!(!held);
        assert_eq!(saved.as_deref(), Some("pb-kept"));
    }

    #[tokio::test]
    async fn session_load_keeps_a_valid_stored_model() {
        let (got, held, _) = load_with(Some("pb-kept"), None, &["pb-other", "pb-kept"]).await;
        assert_eq!(got.unwrap()["models"]["currentModelId"], "pb-kept");
        assert!(held);
    }

    #[tokio::test]
    async fn session_load_legacy_transcript_uses_default_model() {
        let (got, held, saved) = load_with(None, None, &["pb-kept", "pb-other"]).await;
        assert_eq!(got.unwrap()["models"]["currentModelId"], "pb-kept");
        assert!(held);
        assert_eq!(saved.as_deref(), Some("pb-kept"));
        let (got, held, _) = load_with(None, None, &[]).await;
        assert_eq!(got.unwrap_err().message, "add a provider and model in Settings first");
        assert!(!held);
    }

    fn test_session(data: &crate::test_dir::TestDir) -> (Arc<Session>, tokio::task::JoinHandle<()>) {
        let (agent, keep) = test_agent(data.to_path_buf());
        let s = Session::new(
            "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69".into(),
            data.to_path_buf(),
            agent.host.clone(),
            agent.peer.clone(),
            "mock-model".into(),
            Mode::Default,
        );
        (s, keep)
    }

    /// A stop must abort a turn that ignores its cancel token (a stuck tool or subagent):
    /// otherwise the task keeps its `Arc<Session>`, and the session's MCP children with it.
    #[tokio::test]
    async fn stop_aborts_a_turn_that_ignores_cancellation() {
        let data = crate::test_dir::TestDir::new("abort-turn");
        let (s, keep) = test_session(&data);
        let weak = Arc::downgrade(&s);
        let turn = tokio::spawn({
            let s = s.clone();
            async move {
                std::future::pending::<()>().await;
                drop(s);
            }
        });
        *s.turn.lock().unwrap() = Some(turn.abort_handle());
        s.abort_turn();
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), turn).await.expect("the turn must end");
        assert!(joined.unwrap_err().is_cancelled());
        assert_eq!(weak.strong_count(), 1, "the aborted turn must release its Session");
        drop(s);
        assert!(weak.upgrade().is_none());
        keep.abort();
    }

    /// An abort lands at an await point, and each store entry is written whole before that:
    /// what the turn already saved survives.
    #[tokio::test]
    async fn an_aborted_turn_keeps_what_was_already_saved() {
        let data = crate::test_dir::TestDir::new("abort-keeps-state");
        let (s, keep) = test_session(&data);
        let kept = patchbay_llm::Message::user("kept");
        let turn = tokio::spawn({
            let (s, kept) = (s.clone(), kept.clone());
            async move {
                s.store.append(&crate::store::Entry::Msg { m: kept });
                std::future::pending::<()>().await;
            }
        });
        *s.turn.lock().unwrap() = Some(turn.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while s.store.load().is_empty() {
                tokio::task::yield_now().await;
            }
        }).await.expect("the turn must save its entry");
        s.abort_turn();
        let _ = turn.await;
        assert!(matches!(s.store.load().as_slice(), [crate::store::Entry::Msg { m }] if m == &kept));
        keep.abort();
    }

    /// A host whose model never answers and ignores cancellation, so a turn on it never ends by itself.
    struct StuckHost(PathBuf);

    #[async_trait::async_trait]
    impl Host for StuckHost {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            Vec::new()
        }

        async fn model_client(&self, _: &str) -> Result<crate::host::ModelClient, String> {
            std::future::pending().await
        }

        fn data_dir(&self) -> PathBuf {
            self.0.clone()
        }
    }

    /// An agent holding one session (`STORED`) whose turns get stuck.
    fn stuck_agent(data: &crate::test_dir::TestDir) -> (Agent, Arc<Session>, tokio::task::JoinHandle<()>) {
        let (mut agent, keep) = test_agent(data.to_path_buf());
        agent.host = Arc::new(StuckHost(data.to_path_buf()));
        let s = Session::new(STORED.into(), data.to_path_buf(), agent.host.clone(), agent.peer.clone(), "mock-model".into(), Mode::Default);
        agent.sessions.lock().unwrap().insert(STORED.into(), s.clone());
        (agent, s, keep)
    }

    fn a_prompt() -> Value {
        json!({"sessionId": STORED, "prompt": [{"type": "text", "text": "hi"}]})
    }

    /// The end of the connection looks for a turn, finds none yet, and then drops the request
    /// handler that has just started one: the turn must end with its handler.
    #[tokio::test]
    async fn a_turn_the_stop_did_not_see_ends_with_its_request_handler() {
        let data = crate::test_dir::TestDir::new("drop-handler");
        let (agent, s, keep) = stuck_agent(&data);
        let params = a_prompt();
        s.abort_turn();
        {
            let mut handler = Box::pin(agent.prompt(&params, CancellationToken::new()));
            assert!(futures::poll!(handler.as_mut()).is_pending());
        }
        agent.sessions.lock().unwrap().clear();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while Arc::strong_count(&s) > 1 {
                tokio::task::yield_now().await;
            }
        }).await.expect("the turn must not run on detached, holding its Session");
        keep.abort();
    }

    /// `session/cancel` cancels the token and looks for the turn before the turn is registered.
    #[tokio::test]
    async fn a_turn_registered_after_a_stop_is_aborted() {
        let data = crate::test_dir::TestDir::new("late-register");
        let (_agent, s, keep) = stuck_agent(&data);
        let token = CancellationToken::new();
        token.cancel();
        s.abort_turn();
        let turn = spawn_turn(&s, &token, std::future::pending::<()>());
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), turn).await.expect("the turn must end");
        assert!(joined.unwrap_err().is_cancelled());
        keep.abort();
    }

    #[tokio::test]
    async fn an_aborted_turn_reports_its_subagents_usage_and_leaves_none_behind() {
        let data = crate::test_dir::TestDir::new("abort-usage");
        let (agent, s, keep) = stuck_agent(&data);
        let params = a_prompt();
        // `join!` polls the prompt first, so its turn is registered when the stop runs.
        let (answer, ()) = tokio::join!(agent.prompt(&params, CancellationToken::new()), async {
            *s.extra_usage.lock().unwrap() = session::Totals { input: 7, output: 2, ..Default::default() };
            s.abort_turn();
        });
        let answer = answer.unwrap();
        assert_eq!(answer["stopReason"], "cancelled");
        assert_eq!(s.extra_usage.lock().unwrap().input, 0, "the next turn must not be charged for this one");
        assert_eq!((&answer["usage"]["inputTokens"], &answer["usage"]["outputTokens"]), (&json!(7), &json!(2)));
        keep.abort();
    }

    /// Stop ends the turn, not the connection, when a foreground command cannot be confirmed ended.
    #[tokio::test]
    async fn a_stop_that_cannot_confirm_a_command_ended_keeps_the_session() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let data = crate::test_dir::TestDir::new("stop-unconfirmed");
        let (mut to, agent_in) = tokio::io::duplex(1 << 16);
        let (agent_out, from) = tokio::io::duplex(1 << 16);
        let (peer, incoming) = rpc::connect(agent_in, agent_out);
        let host = Arc::new(StuckHost(data.to_path_buf()));
        let s = Session::new(STORED.into(), data.to_path_buf(), host.clone(), peer.clone(), "mock-model".into(), Mode::Default);
        let agent = Arc::new(Agent { host, peer, sessions: Sessions::default(), subagents_cap: Default::default() });
        agent.sessions.lock().unwrap().insert(STORED.into(), s.clone());
        let serving = tokio::spawn(serve_agent(agent, incoming));
        let mut lines = tokio::io::BufReader::new(from).lines();
        s.shells.add_unconfirmed_foreground();
        // The second round shows that the same session takes the next prompt, and stops it too.
        for id in [1, 2] {
            let prompt = json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": a_prompt()});
            to.write_all(format!("{prompt}\n").as_bytes()).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while s.turn.lock().unwrap().is_none() {
                    assert!(!serving.is_finished(), "the agent stopped serving before prompt {id}");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }).await.expect("the turn starts");
            let stop = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": STORED}});
            to.write_all(format!("{stop}\n").as_bytes()).await.unwrap();
            let answer = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let line = lines.next_line().await.unwrap().expect("the agent is connected");
                    let m: Value = serde_json::from_str(&line).unwrap();
                    if m["id"] == id {
                        return m;
                    }
                }
            }).await.unwrap_or_else(|_| panic!("prompt {id} is not answered; the agent still serves: {}", !serving.is_finished()));
            assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
        }
        drop(to);
        tokio::time::timeout(std::time::Duration::from_secs(5), serving).await.expect("the agent ends").unwrap().unwrap();
    }

    /// Collects the fields of every event as text.
    struct Log(Arc<std::sync::Mutex<String>>);

    impl tracing::Subscriber for Log {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields<'a>(&'a mut String);
            impl tracing::field::Visit for Fields<'_> {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.push_str(&format!("{field}={value:?} "));
                }
            }
            event.record(&mut Fields(&mut self.0.lock().unwrap()));
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Stop logs a background command that cannot be confirmed ended, and the agent serves on.
    #[tokio::test]
    async fn a_stop_that_cannot_confirm_a_background_command_ended_keeps_the_connection() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let log = Arc::new(std::sync::Mutex::new(String::new()));
        let _log = tracing::subscriber::set_default(Log(log.clone()));
        let data = crate::test_dir::TestDir::new("stop-unconfirmed-bg");
        let (mut to, agent_in) = tokio::io::duplex(1 << 16);
        let (agent_out, from) = tokio::io::duplex(1 << 16);
        let (peer, incoming) = rpc::connect(agent_in, agent_out);
        let host = Arc::new(StuckHost(data.to_path_buf()));
        let s = Session::new(STORED.into(), data.to_path_buf(), host.clone(), peer.clone(), "mock-model".into(), Mode::Default);
        let agent = Arc::new(Agent { host, peer, sessions: Sessions::default(), subagents_cap: Default::default() });
        agent.sessions.lock().unwrap().insert(STORED.into(), s.clone());
        let serving = tokio::spawn(serve_agent(agent, incoming));
        let mut lines = tokio::io::BufReader::new(from).lines();
        s.shells.add_unconfirmed_background();
        // The second round stops the session with the unconfirmed command still on its list.
        for id in [1, 2] {
            let stop = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": STORED}});
            let ask = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {}});
            to.write_all(format!("{stop}\n{ask}\n").as_bytes()).await.unwrap();
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line()).await;
            let line = line.unwrap_or_else(|_| panic!("request {id} is not answered; the agent still serves: {}", !serving.is_finished()));
            let answer: Value = serde_json::from_str(&line.unwrap().expect("the agent is connected")).unwrap();
            assert_eq!((&answer["id"], &answer["result"]["protocolVersion"]), (&json!(id), &json!(1)), "{answer}");
        }
        let logged = log.lock().unwrap().clone();
        assert_eq!(logged.matches("could not be confirmed ended").count(), 1, "{logged}");
        drop(to);
        tokio::time::timeout(std::time::Duration::from_secs(5), serving).await.expect("the agent ends").unwrap()
            .expect_err("the end of the session reports the unconfirmed command");
    }
}
