//! Usage limits: what the session lists show of them, and messages held until they reset.
use super::*;
use code::plan_limits::{PlanLimits, Window, now};

/// `percent` of the 5-hour window used, reset at `resets_at`.
fn five_hour(percent: u32, resets_at: i64) -> PlanLimits {
    PlanLimits {
        five_hour: Some(Window { utilization: f64::from(percent) / 100.0, resets_at }),
        observed_at: now(),
        ..Default::default()
    }
}

/// The list carries the reason, and the percentage is the session's own account's: the accounts
/// filed before and after it are over the limit too, by other amounts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_gives_the_reason_with_the_sessions_own_percentage() {
    use crate::mesh::remote::{LimitReason, PlanWindow};
    let _env = TempClaudeEnv::new(None, None).await;
    let a = node("limit-reason-list");
    let s = a.state.db.create_code_session(&a.dir.to_string_lossy(), None, "claude-code", "default").unwrap();
    let own = default_plan_account().0;
    let reset = now() + 3600;
    a.state.code.plan.record("!first", None, five_hour(99, reset + 60));
    a.state.code.plan.record(&own, None, five_hour(96, reset));
    a.state.code.plan.record("~last", None, five_hour(98, reset + 60));
    let accounts: Vec<String> = a.state.code.plan.accounts().into_keys().collect();
    assert_eq!(accounts, ["!first", own.as_str(), "~last"], "one account sorts on each side");

    let row = &gateway::live_map(&a.state, std::slice::from_ref(&s))[&s.id];
    assert_eq!((row.limited, row.limited_until), (true, Some(reset * 1000)));
    let setting = prefs::load(&a.state.db).usage_limit.percent;
    assert_eq!(row.limit_reason, Some(LimitReason::Plan { percent: 96, setting, window: PlanWindow::FiveHour }));
}

/// A host on a later version may give a reason this one doesn't know. Its answer to a returning link
/// covers all its sessions, so that one reason must not cost the others their state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hosts_unknown_limit_reason_does_not_stop_the_refresh() {
    struct LaterHost(Value);
    #[async_trait::async_trait]
    impl mesh::RpcHandler for LaterHost {
        async fn call(&self, _from: String, method: String, _p: Value) -> anyhow::Result<Value> {
            anyhow::ensure!(method == "code.live", "unknown request {method}");
            Ok(self.0.clone())
        }
    }
    let (a, b) = (node("limit-later-host"), node("limit-older-viewer"));
    link(&a, &b).await;
    let mk = || a.state.db.create_code_session(&a.dir.to_string_lossy(), None, "codex", "default").unwrap().id;
    let (odd, plain) = (mk(), mk());
    until("synced sessions", 10, || [&odd, &plain].iter().all(|id| b.state.db.get_code_session(id).unwrap().is_some())).await;
    let bn = b.state.mesh.node_id().to_owned();
    b.state.mesh.stop();
    until("viewer disconnected", 40, || !a.state.mesh.connected(&bn)).await;
    let row = json!({ "status": "ready", "busy": true, "permissions": ["p"], "limited": true, "last": 1 });
    let mut unknown = row.clone();
    unknown["limitReason"] = json!({ "cause": "monthlySpend", "percent": 3 });
    a.state.mesh.set_handler(Arc::new(LaterHost(json!({ (odd.as_str()): unknown, (plain.as_str()): row }))));
    b.state.mesh.start();
    until("both sessions refreshed", 30, || {
        let live = b.state.mesh.live();
        [&odd, &plain].iter().all(|id| live.get(*id).is_some_and(|l| l.busy && l.limited && l.permissions.contains("p")))
    })
    .await;
    assert_eq!(b.state.mesh.live()[&odd].limit_reason, None);
}

// ---- messages held until the reset ----

type Prompts = Arc<Mutex<Vec<(String, code::acp::UserMessage)>>>;

/// Stand-ins for every agent `state` starts. Like the real loop they report the prompt before they take
/// it, and a cancelled turn as cancelled; the turn then runs until the test ends it. Returns what they
/// were asked, in order.
fn stand_ins(state: &AppState) -> Prompts {
    use code::acp::{AgentCmd, CodeEvent, Delivery};
    let prompts = Prompts::default();
    let (tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    *state.code.test_started.lock().unwrap() = Some(tx);
    let (state, all) = (state.clone(), prompts.clone());
    tokio::spawn(async move {
        while let Some((id, mut rx)) = started.recv().await {
            let (state, all) = (state.clone(), all.clone());
            tokio::spawn(async move {
                let say = |event| on_code_event(&state, code::acp::Envelope { code_session_id: id.clone(), event });
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        AgentCmd::Prompt { msg, reply, .. } => {
                            say(CodeEvent::UserPrompt {
                                prompt_id: msg.id.clone(),
                                text: msg.text.clone(),
                                origin: msg.origin.clone(),
                                attachments: json!([]),
                                delivery: Delivery::Sent,
                            });
                            all.lock().unwrap().push((id.clone(), msg));
                            let _ = reply.unwrap().send(Ok(Delivery::Sent));
                        }
                        AgentCmd::Cancel => say(CodeEvent::PromptDone { stop_reason: json!("cancelled"), stop_details: None }),
                        AgentCmd::DrainQueuedAgent { reply } => {
                            let _ = reply.send(Vec::new());
                        }
                        AgentCmd::Shutdown => break,
                        _ => {}
                    }
                }
            });
        }
    });
    prompts
}

/// What `id`'s agent was asked, as (prompt id, text).
fn asked(prompts: &Prompts, id: &str) -> Vec<(String, String)> {
    prompts.lock().unwrap().iter().filter(|(s, _)| s == id).map(|(_, m)| (m.id.clone(), m.text.clone())).collect()
}

fn session(n: &Node, agent: &str) -> String {
    n.state.db.create_code_session(&n.dir.to_string_lossy(), None, agent, "default").unwrap().id
}

/// A provider limit until `reset`, and its end.
fn limit(n: &Node, id: &str, reset: i64) {
    emit(n, id, provider_limit_failure(Some(reset)));
}

fn lift(n: &Node, id: &str) {
    n.state.provider_limits.clear(&n.state.db, id, false);
}

fn end_turn(n: &Node, id: &str) {
    emit(n, id, code::acp::CodeEvent::PromptDone { stop_reason: json!("end_turn"), stop_details: None });
}

async fn tick(state: &AppState, now: i64) {
    for t in usage_reset::reset_tick(state, now) {
        t.await.unwrap();
    }
}

/// Ticks over enough time for one start per account: a new queue starts within a minute.
async fn settle(state: &AppState) {
    for s in [0, 30, 60] {
        tick(state, now() + s).await;
    }
}

async fn send(n: &Node, source: &str, target: &str, text: &str) -> anyhow::Result<Value> {
    send_agent_message(&n.state, n.state.mesh.node_id(), source, target, text).await
}

/// Send `text`, which must be held; its id.
async fn held(n: &Node, source: &str, target: &str, text: &str) -> String {
    let r = send(n, source, target, text).await.unwrap();
    assert_eq!(r["delivery"], "held", "{r}");
    r["messageId"].as_str().unwrap().to_owned()
}

/// (state, body, attempts, reholds) of a row.
fn row(state: &AppState, id: &str) -> Option<(String, String, i64, i64)> {
    use rusqlite::OptionalExtension;
    state.db.with_conn(|c| {
        c.query_row("SELECT state, body, attempts, reholds FROM held_messages WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()
            .unwrap()
    })
}

fn state_of(n: &Node, id: &str) -> String {
    row(&n.state, id).unwrap_or_else(|| panic!("no row {id}")).0
}

fn rows(n: &Node) -> i64 {
    n.state.db.with_conn(|c| c.query_row("SELECT count(*) FROM held_messages", [], |r| r.get(0)).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_limited_stopped_session_is_held_and_starts_nothing() {
    let (n, log) = logging_node("held-stopped");
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "codex"));
    let reset = now() + 3600;
    limit(&n, &target, reset);
    let r = send(&n, &source, &target, "SECRET-WORK").await.unwrap();
    assert_eq!((&r["delivery"], &r["accepted"], &r["heldUntil"]), (&json!("held"), &json!(true), &json!(reset * 1000)), "{r}");
    let local = chrono::DateTime::parse_from_rfc3339(r["heldUntilLocal"].as_str().unwrap()).unwrap();
    assert_eq!(local.timestamp(), reset);
    assert!(r["note"].as_str().unwrap().contains("do not resend"));
    let id = r["messageId"].as_str().unwrap();
    assert_eq!(state_of(&n, id), "held");
    // Nothing ran, and nothing says it is about to.
    settle(&n.state).await;
    assert!(!n.state.code.is_running(&target) && prompts.lock().unwrap().is_empty());
    assert!(!n.events.lock().unwrap().iter().any(|(_, p)| p["event"]["type"] == "restarting"));
    // The same text again is the same message, however long it waits.
    let again = send(&n, &source, &target, " SECRET-WORK ").await.unwrap();
    assert_eq!((&again["delivery"], again["messageId"].as_str()), (&json!("duplicate"), Some(id)));
    assert_eq!(rows(&n), 1);
    assert_eq!(lines_with(&log, "msg_held").len(), 1);
    assert!(!log_text(&log).contains("SECRET-WORK"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_is_one_prompt_with_the_same_id_and_sender() {
    let (n, log) = logging_node("held-release");
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "codex"));
    limit(&n, &target, now() + 3600);
    let first = held(&n, &source, &target, "SECRET first\n\nwith a second paragraph").await;
    let second = held(&n, &source, &target, "SECRET second").await;
    lift(&n, &target);
    settle(&n.state).await;
    // The second waits for the first one's turn to end.
    let got = asked(&prompts, &target);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, first);
    let origin = prompts.lock().unwrap()[0].1.origin.clone();
    assert_eq!(origin, format!("agent:{}:{source}", n.state.mesh.node_id()));
    assert!(got[0].1.starts_with("Patchbay agent message from Code session"), "{}", got[0].1);
    let body = turn_failure::sent_peer_body(&got[0].1).unwrap();
    assert!(body.starts_with("SECRET first\n\nwith a second paragraph\n\n(Patchbay held this message since "), "{body}");
    assert_eq!(row(&n.state, &first).unwrap().1, "", "the text is gone once delivered");
    assert_eq!(state_of(&n, &second), "held");
    // A retry of what was just delivered is still recognised.
    assert_eq!(send(&n, &source, &target, "SECRET second").await.unwrap()["messageId"], json!(second));
    end_turn(&n, &target);
    settle(&n.state).await;
    end_turn(&n, &target);
    settle(&n.state).await;
    let ids: Vec<String> = asked(&prompts, &target).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [first, second], "each once, oldest first");
    assert!(!log_text(&log).contains("SECRET"));
}

/// The app dies and starts again with one message waiting, one taken but not yet prompted, and one whose
/// prompt was already reported: the first two are delivered once, the third is not sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_neither_loses_nor_repeats_a_message() {
    let n = node("held-restart");
    let source = session(&n, "codex");
    let targets = [session(&n, "codex"), session(&n, "grok"), session(&n, "opencode")];
    let mut ids = Vec::new();
    for t in &targets {
        limit(&n, t, now() + 3600);
        ids.push(held(&n, &source, t, "work").await);
        lift(&n, t);
    }
    crate::held::claim(&n.state.db, &ids[1]).unwrap().unwrap();
    crate::held::claim(&n.state.db, &ids[2]).unwrap().unwrap();
    let origin = format!("agent:{}:{source}", n.state.mesh.node_id());
    emit(&n, &targets[2], user_prompt(&ids[2], &origin, code::acp::Delivery::Sent));
    assert_eq!(state_of(&n, &ids[2]), "delivered", "marked by the event, before the agent has it");

    let again = AppState::new(n.state.db.clone(), n.dir.to_path_buf(), n.state.mesh.clone(), Arc::new(|_: &str, _: Value| {}));
    let prompts = stand_ins(&again);
    settle(&again).await;
    settle(&again).await;
    for (i, want) in [1, 1, 0].into_iter().enumerate() {
        assert_eq!(asked(&prompts, &targets[i]).len(), want, "message {i}");
        assert_eq!(state_of(&n, &ids[i]), "delivered");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_released_while_any_window_holds_and_everything_once_the_limit_is_off() {
    let _env = TempClaudeEnv::new(None, None).await;
    let n = node("held-windows");
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "claude-code"));
    let account = default_plan_account().0;
    let t = now();
    let record = |five: i64, seven: Option<i64>| {
        n.state.code.plan.record(&account, None, PlanLimits {
            seven_day: seven.map(|resets_at| Window { utilization: 0.97, resets_at }),
            ..five_hour(97, five)
        });
    };
    record(t + 600, None);
    let id = held(&n, &source, &target, "work").await;
    // The reset moved.
    record(t + 5000, None);
    settle(&n.state).await;
    // The 5-hour window reset, the weekly one is full.
    record(t - 600, Some(t + 5000));
    settle(&n.state).await;
    // It reset less than a minute ago: the provider may still count the old window. By the second tick a
    // queue formed at the first one would have started.
    record(t, None);
    tick(&n.state, t).await;
    tick(&n.state, t + 59).await;
    assert!(prompts.lock().unwrap().is_empty());
    assert_eq!(state_of(&n, &id), "held");
    // Still limited, but the person switched the limit off.
    record(t + 5000, None);
    let mut p = prefs::load(&n.state.db);
    p.usage_limit.enabled = false;
    prefs::save(&n.state.db, &p).unwrap();
    settle(&n.state).await;
    assert_eq!(asked(&prompts, &target).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ten_sessions_on_one_account_start_a_minute_apart_until_it_is_full_again() {
    let _env = TempClaudeEnv::new(None, None).await;
    let n = node("held-stagger");
    let prompts = stand_ins(&n.state);
    let source = session(&n, "codex");
    let account = default_plan_account().0;
    let t = now();
    n.state.code.plan.record(&account, None, five_hour(97, t + 3600));
    let other = session(&n, "grok");
    limit(&n, &other, t + 3600);
    held(&n, &source, &other, "work").await;
    let targets: Vec<String> = (0..10).map(|_| session(&n, "claude-code")).collect();
    for target in &targets {
        held(&n, &source, target, "work").await;
    }
    n.state.code.plan.record(&account, None, five_hour(1, t + 9000));
    lift(&n, &other);
    let (mut starts, mut other_start) = (Vec::new(), None);
    let mut before = 0;
    let started = || prompts.lock().unwrap().iter().filter(|(s, _)| targets.contains(s)).count();
    for at in (0..600).step_by(30) {
        if before == 4 {
            // The sessions started so far used the new window up.
            n.state.code.plan.record(&account, None, five_hour(97, t + 9000));
        }
        tick(&n.state, t + at).await;
        if started() > before {
            assert_eq!(started(), before + 1, "one at a time");
            before += 1;
            starts.push(at);
        }
        if other_start.is_none() && !asked(&prompts, &other).is_empty() {
            other_start = Some(at);
        }
    }
    assert_eq!(other_start, starts.first().copied(), "another account does not wait for this one");
    assert_eq!(starts.len(), 4, "none once the account is over again: {starts:?}");
    assert!(starts.windows(2).all(|w| w[1] - w[0] >= 60), "{starts:?}");
    let order: Vec<String> = prompts.lock().unwrap().iter().map(|(s, _)| s.clone()).filter(|s| targets.contains(s)).collect();
    assert_eq!(order, targets[..4], "oldest first");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_or_a_reset_too_far_away_is_refused_without_a_start() {
    let _env = TempClaudeEnv::new(None, None).await;
    let n = node("held-refused");
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "claude-code"));
    let account = default_plan_account().0;
    let weekly = |resets_at| PlanLimits { seven_day: Some(Window { utilization: 0.97, resets_at }), observed_at: now(), ..Default::default() };
    n.state.code.plan.record(&account, None, weekly(now() + 7 * 86_400 + 60));
    let e = send(&n, &source, &target, "far").await.unwrap_err().to_string();
    assert!(e.starts_with("Not sent. ") && e.contains("more than 7 days away"), "{e}");
    n.state.code.plan.record(&account, None, weekly(now() + 7 * 86_400 - 60));
    for i in 0..crate::held::MAX_PER_PAIR {
        held(&n, &source, &target, &format!("m{i}")).await;
    }
    let e = send(&n, &source, &target, "one more").await.unwrap_err().to_string();
    assert!(e.starts_with("Not sent. ") && e.contains("5 messages from you already wait"), "{e}");
    assert_eq!(rows(&n), crate::held::MAX_PER_PAIR);
    assert!(!n.state.code.is_running(&target) && prompts.lock().unwrap().is_empty());

    // Its account never frees up in time: the sender is told, once, for all of them.
    tick(&n.state, now() + 8 * 86_400).await;
    let told = asked(&prompts, &source);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].1.contains("24 hours past the reset"), "{told:?}");
}

/// Time passes between the tick's choice and the start, so the release asks everything itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_asks_again_right_before_the_start() {
    let n = node("held-recheck");
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "codex"));
    limit(&n, &target, now() + 3600);
    let id = held(&n, &source, &target, "work").await;
    let waits = |why: &str| {
        let r = row(&n.state, &id).unwrap();
        assert_eq!((r.0.as_str(), r.2), ("held", 0), "{why}: waits, and it counts as no failure");
        assert!(asked(&prompts, &target).is_empty(), "{why}");
    };
    usage_reset::release(&n.state, &id, now()).await;
    waits("limited");
    lift(&n, &target);
    code_start_local(&n.state, target.clone()).await.unwrap();
    n.state.code.set_busy(&target, true);
    usage_reset::release(&n.state, &id, now()).await;
    waits("mid-turn");
    n.state.code.set_busy(&target, false);
    n.state.code.set_moving(&target, true);
    usage_reset::release(&n.state, &id, now()).await;
    waits("moving");
    n.state.code.set_moving(&target, false);
    crate::scheduler::test_open_run(&n.state.db, &target);
    usage_reset::release(&n.state, &id, now()).await;
    waits("in a scheduled run");
    n.state.db.with_conn(|c| c.execute("UPDATE scheduled_runs SET state = 'done', ended_at = 1", []).unwrap());
    // Two releases at once are one delivery.
    tokio::join!(usage_reset::release(&n.state, &id, now()), usage_reset::release(&n.state, &id, now()));
    assert_eq!(asked(&prompts, &target).len(), 1);
    assert_eq!(state_of(&n, &id), "delivered");
}

/// The mode is the saved one when the agent starts, not the one when the message was sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_starts_under_the_approval_mode_saved_now() {
    let n = node("held-mode");
    let prompts = stand_ins(&n.state);
    let source = session(&n, "codex");
    let target = n.state.db.create_code_session(&n.dir.to_string_lossy(), None, "codex", "always-approve").unwrap().id;
    limit(&n, &target, now() + 3600);
    held(&n, &source, &target, "work").await;
    let columns: Vec<String> = n.state.db.with_conn(|c| {
        c.prepare("SELECT name FROM pragma_table_info('held_messages')").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    });
    assert!(!columns.iter().any(|c| c.contains("mode") || c.contains("permission")), "the row can't carry a mode: {columns:?}");
    set_permission_mode_local(&n.state, &target, "default").await.unwrap();
    lift(&n, &target);
    let at_start = Arc::new(Mutex::new(None));
    let (db, id, seen) = (n.state.db.clone(), target.clone(), at_start.clone());
    *n.state.code.before_second_gate.lock().unwrap() =
        Some(Box::new(move || *seen.lock().unwrap() = Some(db.get_code_session(&id).unwrap().unwrap().permission_mode)));
    settle(&n.state).await;
    assert_eq!(asked(&prompts, &target).len(), 1);
    assert_eq!(at_start.lock().unwrap().as_deref(), Some("default"));
    assert_eq!(n.state.db.get_code_session(&target).unwrap().unwrap().permission_mode, "default");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn neither_a_scheduled_run_nor_a_fenced_session_gets_a_held_message() {
    let n = node("held-fences");
    let prompts = stand_ins(&n.state);
    catalog(&n, &["plain", "fenced"]);
    n.state.db.with_conn(|c| {
        c.execute("INSERT INTO providers (id, name, kind, base_url, created_at, auth_mode) VALUES ('cg', 'cg', 'openai', 'https://example.invalid', 0, 'chatgpt_login')", []).unwrap();
        c.execute("UPDATE models SET provider_id = 'cg' WHERE id = 'fenced'", []).unwrap();
    });
    let source = session(&n, "codex");
    let (run, chat) = (session(&n, "codex"), session_on(&n, "plain", 1, None));
    for t in [&run, &chat] {
        limit(&n, t, now() + 3600);
    }
    let (to_run, to_chat) = (held(&n, &source, &run, "a").await, held(&n, &source, &chat, "b").await);
    crate::scheduler::test_open_run(&n.state.db, &run);
    n.state.db.with_conn(|c| c.execute("UPDATE code_sessions SET model_ref = 'fenced' WHERE id = ?1", [&chat]).unwrap());
    // Refused on arrival, and no row is written.
    assert!(send(&n, &source, &run, "c").await.unwrap_err().to_string().contains("scheduled task"));
    assert!(send(&n, &source, &chat, "d").await.is_err());
    assert_eq!(rows(&n), 2);
    for t in [&run, &chat] {
        lift(&n, t);
    }
    settle(&n.state).await;
    assert!(asked(&prompts, &run).is_empty() && asked(&prompts, &chat).is_empty());
    // The fence stays: dropped, and the sender told. The run ends some time: the message waits for it.
    assert_eq!((state_of(&n, &to_chat), state_of(&n, &to_run)), ("dropped".into(), "held".into()));
    assert!(asked(&prompts, &source)[0].1.contains(&to_chat));
    n.state.db.with_conn(|c| c.execute("UPDATE scheduled_runs SET state = 'done', ended_at = 1 WHERE session_id = ?1", [&run]).unwrap());
    settle(&n.state).await;
    assert_eq!(asked(&prompts, &run).len(), 1);
}

/// Who sent it is asked again at the release: an archived sender, or a computer that left, sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_that_may_no_longer_send_is_not_delivered() {
    let (a, b) = (node("held-sender-host"), node("held-sender-gone"));
    link(&a, &b).await;
    let prompts = stand_ins(&a.state);
    let an = a.state.mesh.node_id().to_owned();
    let (local, remote) = (session(&a, "codex"), session(&b, "codex"));
    let (t1, t2) = (session(&a, "codex"), session(&a, "grok"));
    until("sessions replicate", 10, || {
        [&t1, &t2].iter().all(|t| b.state.db.get_code_session(t).unwrap().is_some()) && a.state.db.get_code_session(&remote).unwrap().is_some()
    })
    .await;
    until("B's session with A", 30, || b.state.mesh.connected(&an)).await;
    for t in [&t1, &t2] {
        limit(&a, t, now() + 3600);
    }
    let (from_a, from_b) = (held(&a, &local, &t1, "a").await, held(&b, &remote, &t2, "b").await);
    a.state.db.set_code_session_archived(&local, true).unwrap();
    mesh_remove(&a.state, b.state.mesh.node_id().to_owned()).await.unwrap();
    for t in [&t1, &t2] {
        lift(&a, t);
    }
    settle(&a.state).await;
    assert!(prompts.lock().unwrap().is_empty());
    assert_eq!((state_of(&a, &from_a), state_of(&a, &from_b)), ("dropped".into(), "dropped".into()));
}

/// A creator at its cap of running sessions: the stopped child is tried again, later each time, and after
/// the fifth failure its sender is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_keeps_failing_is_given_up_and_told() {
    let n = node("held-failing");
    let prompts = stand_ins(&n.state);
    let (creator, source, target) = (session(&n, "codex"), session(&n, "grok"), session(&n, "codex"));
    let mut running = Vec::new();
    for _ in 0..MAX_CREATED_SESSIONS {
        let child = session(&n, "codex");
        n.state.db.set_code_session_created_by(&child, &creator).unwrap();
        running.push(n.state.code.attach_test_agent(&child));
    }
    n.state.db.set_code_session_created_by(&target, &creator).unwrap();
    limit(&n, &target, now() + 3600);
    let id = held(&n, &source, &target, "work").await;
    lift(&n, &target);
    let t = now();
    let mut tries = Vec::new();
    for at in (0..2 * 3600).step_by(30) {
        let before = row(&n.state, &id).unwrap();
        tick(&n.state, t + at).await;
        let after = row(&n.state, &id).unwrap();
        if (&after.0, after.2) != (&before.0, before.2) {
            tries.push(at);
        }
    }
    assert_eq!(tries.len(), crate::held::MAX_ATTEMPTS as usize, "{tries:?}");
    assert!(tries[4] - tries[0] > 45 * 60, "a cap can be full for a while: {tries:?}");
    assert_eq!(state_of(&n, &id), "dropped");
    assert!(!n.state.code.is_running(&target));
    let told = asked(&prompts, &source);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].1.contains(&id) && told[0].1.contains("could not be started"), "{told:?}");
}
