use std::{
    sync::{Arc, atomic::Ordering},
    thread,
    time::Duration,
};

use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    super::acp::{AgentCmd, CodeEvent, Delivery, Envelope, SpawnSpec, UserMessage},
    Job,
    client::{Client, Event},
};
use crate::db::Db;

pub(crate) const DESKTOP_ORIGIN: &str = "grok-cloud-desktop";
const FIRST_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(30);

pub(crate) fn spawn(
    spec: SpawnSpec,
    db: Arc<Db>,
) -> (mpsc::UnboundedSender<AgentCmd>, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let worker = thread::Builder::new()
        .name(format!("grok-cloud-{}", spec.code_session_id))
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| runtime.block_on(run(&spec, &db, rx)));
            if let Err(error) = result {
                emit_error(&spec, error.to_string());
            }
            status(&spec, "exited");
        })
        .expect("spawn Grok Build Cloud thread");
    (tx, worker)
}

async fn run(
    spec: &SpawnSpec,
    db: &Db,
    mut commands: mpsc::UnboundedReceiver<AgentCmd>,
) -> Result<()> {
    let mut job = Job::load(db, &spec.code_session_id)?;
    // Cloud only replays events after the cursor. Restore the cached transcript first.
    emit(
        spec,
        CodeEvent::SessionReady {
            acp_session_id: spec.code_session_id.clone(),
            models: Value::Null,
            modes: Value::Null,
            loaded: !job.agent.is_empty(),
            capabilities: json!({}),
            agent_info: json!({"name":"Grok Build Cloud"}),
            config_options: json!([]),
            extensions: Default::default(),
            approval_gaps: spec.launch.approvals.gaps,
        },
    );
    let (events, mut stream) = mpsc::channel(32);
    let mut watcher = None;
    if job.active {
        watcher = Some(watch(&job, events.clone())?);
    }
    status(spec, if job.active { "busy" } else { "ready" });

    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(AgentCmd::Prompt { msg, force, reply }) => {
                    let result = accept_prompt(spec, db, &mut job, &msg, force).await;
                    let accepted = result.is_ok();
                    if let Some(reply) = reply {
                        let _ = reply.send(result);
                    } else if let Err(error) = result {
                        emit_error(spec, error.to_string());
                    }
                    if accepted {
                        watcher = Some(watch(&job, events.clone())?);
                    }
                }
                Some(AgentCmd::Cancel) if job.active => {
                    if let Err(error) = cancel(&job).await {
                        emit_error(spec, error.to_string());
                    }
                }
                Some(AgentCmd::Cancel) => {}
                Some(AgentCmd::Shutdown) | None => break,
                Some(command) => reject_unsupported(spec, command),
            },
            Some(event) = stream.recv(), if job.active => {
                if let Some(reason) = terminal_reason(&event.kind, &event.data) {
                    let reply = if event.kind == "snapshot" { &event.data["result"] } else { &event.data["text"] };
                    if let Some(text) = reply.as_str().filter(|t| !t.is_empty()) {
                        // A snapshot can arrive after partial output or after the stream expired.
                        // Include only the missing suffix when deltas match the final reply.
                        let missing = text.strip_prefix(&job.reply).unwrap_or(text);
                        emit_text(spec, "agent_message_chunk", &json!(missing));
                    }
                    job.reply.clear();
                    for line in branch_evidence(&event.data) {
                        emit(spec, CodeEvent::Notice { message: line });
                    }
                    job.active = false;
                    job.save(db)?;
                    if let Some(watcher) = watcher.take() {
                        watcher.abort();
                    }
                    if reason == "error" {
                        emit_error(spec, "Grok Build Cloud run failed or expired".into());
                    }
                    emit(spec, CodeEvent::PromptDone {
                        stop_reason: json!(reason),
                        stop_details: None,
                    });
                    status(spec, "ready");
                    continue;
                }
                if event.kind == "assistant" {
                    // Only used to trim a repeated final reply: a longer one just repeats in full.
                    if job.reply.len() < 64 * 1024 {
                        job.reply.push_str(event.data["text"].as_str().unwrap_or_default());
                    }
                }
                apply_event(spec, &event);
                if let Some(cursor) = event.id {
                    job.cursor = Some(cursor);
                    job.save(db)?;
                }
            }
        }
    }

    if let Some(watcher) = watcher {
        watcher.abort();
    }
    Ok(())
}

async fn accept_prompt(
    spec: &SpawnSpec,
    db: &Db,
    job: &mut Job,
    msg: &UserMessage,
    force: bool,
) -> Result<Delivery> {
    ensure!(
        !spec.stop_requested.load(Ordering::SeqCst),
        "Grok Build Cloud session is detaching"
    );
    validate_prompt(msg, force)?;
    ensure!(!job.active, "The Grok Build Cloud run is still active");
    job.submit(db, &msg.text).await?;
    emit(spec, msg.event(Delivery::Sent));
    status(spec, "busy");
    Ok(Delivery::Sent)
}

fn validate_prompt(msg: &UserMessage, force: bool) -> Result<()> {
    ensure!(
        msg.origin == DESKTOP_ORIGIN,
        "Grok Build Cloud prompts require the trusted desktop"
    );
    ensure!(!force, "Grok Build Cloud does not support forced prompts");
    ensure!(!msg.text.trim().is_empty(), "An agent prompt is required");
    ensure!(
        msg.attachments.as_array().is_some_and(Vec::is_empty)
            && msg.blocks.iter().all(|block| block["type"] == "text"),
        "Grok Build Cloud only accepts plain text prompts"
    );
    Ok(())
}

async fn cancel(job: &Job) -> Result<()> {
    let client = job.client()?;
    if let Err(error) = client.cancel(&job.agent, &job.run).await {
        // A terminal transition may have raced the cancellation.
        let terminal = client
            .get(&job.agent, &job.run)
            .await
            .is_ok_and(|run| terminal_reason("snapshot", &run).is_some());
        if !terminal {
            return Err(error);
        }
    }
    Ok(())
}

fn watch(job: &Job, tx: mpsc::Sender<Event>) -> Result<JoinHandle<()>> {
    let client = job.client()?;
    let agent = job.agent.clone();
    let run = job.run.clone();
    let cursor = job.cursor.clone();
    Ok(tokio::spawn(watch_run(client, agent, run, cursor, tx)))
}

async fn watch_run(
    client: Client,
    agent: String,
    run: String,
    mut cursor: Option<String>,
    tx: mpsc::Sender<Event>,
) {
    let mut retry = FIRST_RETRY;
    let mut expired = false;
    loop {
        if !expired {
            let (stream_tx, mut stream_rx) = mpsc::channel(16);
            let resume_cursor = cursor.clone();
            let stream = client.stream(&agent, &run, resume_cursor.as_deref(), stream_tx);
            tokio::pin!(stream);
            // The cursor is consumed by the stream future. Track progress separately
            // until that future and its buffered events have been dropped.
            let mut next_cursor = None;
            let mut stream_finished = false;
            loop {
                tokio::select! {
                    _ = &mut stream, if !stream_finished => {
                        stream_finished = true;
                    }
                    event = stream_rx.recv() => {
                        let Some(event) = event else { break };
                        if event.kind == "expired" {
                            expired = true;
                            break;
                        }
                        let terminal = terminal_reason(&event.kind, &event.data).is_some();
                        if event.id.is_some() {
                            next_cursor.clone_from(&event.id);
                            retry = FIRST_RETRY;
                        }
                        if tx.send(event).await.is_err() || terminal {
                            return;
                        }
                    }
                }
            }
            if next_cursor.is_some() {
                cursor = next_cursor;
            }
        }
        if let Ok(data) = client.get(&agent, &run).await {
            if terminal_reason("snapshot", &data).is_some() {
                let _ = tx
                    .send(Event {
                        id: None,
                        kind: "snapshot".into(),
                        data,
                    })
                    .await;
                return;
            }
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(MAX_RETRY);
    }
}

fn terminal_reason(kind: &str, data: &Value) -> Option<&'static str> {
    // The leading status frame can announce a terminal run before buffered output.
    if !matches!(kind, "result" | "snapshot") {
        return None;
    }
    match data["status"].as_str()? {
        "FINISHED" => Some("end_turn"),
        "CANCELLED" => Some("cancelled"),
        "ERROR" | "EXPIRED" => Some("error"),
        _ => None,
    }
}

fn branch_evidence(data: &Value) -> Vec<String> {
    data["git"]["branches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let repo = entry["repoUrl"].as_str()?;
            let branch = entry["branch"].as_str()?;
            let pr = entry["prUrl"]
                .as_str()
                .map(|url| format!(" · {url}"))
                .unwrap_or_default();
            Some(format!("Agent branch · {repo} · {branch}{pr}"))
        })
        .collect()
}

fn apply_event(spec: &SpawnSpec, event: &Event) {
    match event.kind.as_str() {
        "assistant" => emit_text(spec, "agent_message_chunk", &event.data["text"]),
        "thinking" => emit_text(spec, "agent_thought_chunk", &event.data["text"]),
        "tool_call" => {
            let data = &event.data;
            let (Some(id), Some(name)) = (data["callId"].as_str(), data["name"].as_str()) else {
                return;
            };
            let (kind, status) = match data["status"].as_str() {
                Some("running") => ("tool_call", "in_progress"),
                Some("completed") => ("tool_call_update", "completed"),
                _ => return,
            };
            emit(
                spec,
                CodeEvent::Update {
                    update: json!({
                        "sessionUpdate": kind,
                        "toolCallId": id,
                        "title": name,
                        "status": status
                    }),
                },
            );
        }
        "error" => emit_error(
            spec,
            "Grok Build Cloud stream interrupted. Reconnecting.".into(),
        ),
        _ => {}
    }
}

fn emit_text(spec: &SpawnSpec, kind: &str, text: &Value) {
    if let Some(text) = text.as_str().filter(|text| !text.is_empty()) {
        emit(
            spec,
            CodeEvent::Update {
                update: json!({
                    "sessionUpdate": kind,
                    "content": { "type": "text", "text": text }
                }),
            },
        );
    }
}

fn reject_unsupported(spec: &SpawnSpec, command: AgentCmd) {
    let unsupported = || anyhow!("This action is unavailable for Grok Build Cloud");
    match command {
        AgentCmd::DrainQueuedAgent { reply } => {
            let _ = reply.send(Vec::new());
        }
        AgentCmd::ListQueuedAgent { reply } => {
            let _ = reply.send(Ok(Vec::new()));
        }
        AgentCmd::Unqueue {
            reply: Some(reply), ..
        } => {
            let _ = reply.send(false);
        }
        AgentCmd::Unqueue { reply: None, .. } => {}
        AgentCmd::SendNow {
            reply: Some(reply), ..
        }
        | AgentCmd::SetModel { reply, .. }
        | AgentCmd::SetMode { reply, .. }
        | AgentCmd::SetConfigOption { reply, .. }
        | AgentCmd::Rewind { reply, .. }
        | AgentCmd::Authenticate { reply, .. } => {
            let _ = reply.send(Err(unsupported()));
        }
        AgentCmd::AcceptQueuedAgent { reply, .. } | AgentCmd::Fork { reply, .. } => {
            let _ = reply.send(Err(unsupported()));
        }
        AgentCmd::TerminalAuth { reply, .. } => {
            let _ = reply.send(Err(unsupported()));
        }
        _ => emit_error(spec, unsupported().to_string()),
    }
}

fn status(spec: &SpawnSpec, state: &str) {
    emit(
        spec,
        CodeEvent::Status {
            state: state.into(),
            message: None,
        },
    );
}

fn emit_error(spec: &SpawnSpec, message: String) {
    emit(spec, CodeEvent::Error { message });
}

fn emit(spec: &SpawnSpec, event: CodeEvent) {
    (spec.sink)(Envelope {
        code_session_id: spec.code_session_id.clone(),
        event,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_branch_evidence_preserves_all_repositories() {
        let data = json!({"git":{"branches":[
            {"repoUrl":"example.org/a/b","branch":"cursor/fix","prUrl":"https://example.org/pr/1"},
            {"repoUrl":"example.org/a/c","branch":"cursor/tests"}
        ]}});
        let lines = branch_evidence(&data);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("https://example.org/pr/1"));
        assert!(lines[1].contains("cursor/tests"));
    }

    #[test]
    fn only_terminal_result_or_snapshot_finishes_the_run() {
        for (status, reason) in [
            ("FINISHED", Some("end_turn")),
            ("CANCELLED", Some("cancelled")),
            ("ERROR", Some("error")),
            ("EXPIRED", Some("error")),
            ("WAITING_FOR_BACKGROUND_WORK", None),
            ("RUNNING", None),
        ] {
            let data = json!({ "status": status });
            assert_eq!(terminal_reason("status", &data), None);
            assert_eq!(terminal_reason("result", &data), reason);
            assert_eq!(terminal_reason("snapshot", &data), reason);
        }
    }

    #[test]
    fn prompt_requires_trusted_desktop_and_plain_text() {
        let mut msg = UserMessage {
            id: "fixture".into(),
            origin: DESKTOP_ORIGIN.into(),
            text: "Update README".into(),
            blocks: vec![json!({ "type": "text", "text": "Update README" })],
            attachments: json!([]),
        };
        assert!(validate_prompt(&msg, false).is_ok());
        assert!(validate_prompt(&msg, true).is_err());
        msg.attachments = json!([{ "path": "README.md" }]);
        assert!(validate_prompt(&msg, false).is_err());
        msg.attachments = json!([]);
        msg.blocks.push(json!({ "type": "resource_link" }));
        assert!(validate_prompt(&msg, false).is_err());
        msg.blocks.pop();
        msg.origin = "agent:fixture".into();
        assert!(validate_prompt(&msg, false).is_err());
    }
}
