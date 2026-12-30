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

/// A running Claude session with a peer message in its turn, over which the usage guard then trips.
struct Guarded {
    n: Node,
    log: PathBuf,
    prompts: Prompts,
    source: String,
    target: String,
    id: String,
    reset: i64,
    _env: TempClaudeEnv,
}

async fn guarded(tag: &str, auto_resume: bool, tool_call: bool) -> Guarded {
    let _env = TempClaudeEnv::new(None, None).await;
    let (n, log) = logging_node(tag);
    let mut p = prefs::load(&n.state.db);
    p.usage_limit.auto_resume = auto_resume;
    prefs::save(&n.state.db, &p).unwrap();
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "claude-code"));
    let r = send(&n, &source, &target, "SECRET do it").await.unwrap();
    assert_eq!(r["delivery"], "sent");
    let id = r["messageId"].as_str().unwrap().to_owned();
    if tool_call {
        emit(&n, &target, code::acp::CodeEvent::Update { update: json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "status": "completed" }) });
    }
    let reset = now() + 3600;
    emit(&n, &target, code::acp::CodeEvent::PlanLimits { limits: five_hour(97, reset) });
    // The sender hears of it, whatever comes next.
    until("the sender is told", 20, || !asked(&prompts, &source).is_empty()).await;
    let g = Guarded { n, log, prompts, source, target, id, reset, _env };
    g.idle().await;
    g
}

impl Guarded {
    /// The message is held and its sender told before the session stops counting as busy, and a reset
    /// passes over a busy session.
    async fn idle(&self) {
        until("the stopped session is idle", 20, || !self.n.state.code.is_busy(&self.target)).await;
    }

    fn notice(&self) -> Value {
        let got = asked(&self.prompts, &self.source);
        assert_eq!(got.len(), 1, "told once: {got:?}");
        let body = turn_failure::sent_peer_body(&got[0].1).unwrap();
        serde_json::from_str(body.strip_prefix(turn_failure::NOTICE_TAG).unwrap().trim()).unwrap()
    }

    /// The account has room again.
    fn reset(&self) {
        self.n.state.code.plan.record(&default_plan_account().0, None, five_hour(1, self.reset + 9000));
        // Its "continue" waits for the reset it was given.
        let resumes = self.n.state.code.plan.sessions.resumes().into_keys().map(|id| (id, now() - 600)).collect();
        self.n.state.code.plan.sessions.set_resumes(resumes);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guard_stop_before_any_tool_call_holds_the_message_again() {
    let g = guarded("held-guard", false, false).await;
    let notice = g.notice();
    assert_eq!((&notice["errorKind"], &notice["rewakeAt"], &notice["resetsAt"]), (&json!("usage_limit_stop"), &json!(g.reset), &json!(g.reset)), "{notice}");
    assert!(notice["message"].as_str().unwrap().contains("Do not resend"));
    let r = row(&g.n.state, &g.id).unwrap();
    assert_eq!((r.0.as_str(), r.1.as_str(), r.3), ("held", "SECRET do it", 1), "the text as sent, without the wrapper");
    settle(&g.n.state).await;
    assert_eq!(asked(&g.prompts, &g.target).len(), 1, "not before the reset");

    // Released, the same turn hits the limit again, twice more; the fourth time it is given up.
    for reholds in 2..=4 {
        g.reset();
        settle(&g.n.state).await;
        assert_eq!(asked(&g.prompts, &g.target).len(), reholds, "delivered once per reset");
        let text = asked(&g.prompts, &g.target).pop().unwrap().1;
        assert_eq!((text.matches("SECRET do it").count(), text.matches("Patchbay held this message").count()), (1, 1), "{text}");
        emit(&g.n, &g.target, code::acp::CodeEvent::PlanLimits { limits: five_hour(97, g.reset) });
        if reholds <= 3 {
            until("held again", 20, || state_of(&g.n, &g.id) == "held").await;
            g.idle().await;
            assert_eq!(asked(&g.prompts, &g.source).len(), 1, "told once that it waits");
        }
    }
    until("the sender hears the end", 20, || {
        end_turn(&g.n, &g.source);
        asked(&g.prompts, &g.source).len() == 2
    })
    .await;
    let last = asked(&g.prompts, &g.source).pop().unwrap().1;
    assert!(last.contains("\"rewakeAt\":null") && last.contains(&g.id), "{last}");
    assert_eq!(state_of(&g.n, &g.id), "delivered");
    assert!(!log_text(&g.log).contains("SECRET"));
}

const CONTINUE_FAILED_NOTICE: &str = "The usage limit has reset, but Patchbay could not continue this session. Send a message to continue.";

fn due_continue(n: &Node) -> String {
    let mut p = prefs::load(&n.state.db);
    p.usage_limit.auto_resume = true;
    prefs::save(&n.state.db, &p).unwrap();
    let target = session(n, "codex");
    n.state
        .code
        .plan
        .sessions
        .schedule_resume(&target, now() - 600);
    target
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_continue_leaves_one_notice_and_is_not_retried() {
    let n = node("continue-refused");
    let prompts = stand_ins(&n.state);
    let target = due_continue(&n);
    crate::scheduler::test_open_run(&n.state.db, &target);
    settle(&n.state).await;
    assert_eq!(notices(&n, &target), [CONTINUE_FAILED_NOTICE]);
    assert!(asked(&prompts, &target).is_empty());

    n.state.db.with_conn(|c| {
        c.execute(
            "UPDATE scheduled_runs SET state = 'done', ended_at = 1 WHERE session_id = ?1",
            [&target],
        )
        .unwrap();
    });
    tick(&n.state, now() + 120).await;
    tick(&n.state, now() + 180).await;
    assert_eq!(notices(&n, &target), [CONTINUE_FAILED_NOTICE]);
    assert!(asked(&prompts, &target).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_continue_waits_for_long_packaging() {
    let n = node("continue-moving");
    let prompts = stand_ins(&n.state);
    let target = due_continue(&n);
    let packaging = n.state.code.begin_packaging(&target).unwrap();
    n.state.code.age_move(&target, Duration::from_secs(16 * 60));
    settle(&n.state).await;
    let sessions = &n.state.code.plan.sessions;
    assert!(sessions.resumes().contains_key(&target));
    assert!(!n.state.code.is_running(&target));
    assert!(asked(&prompts, &target).is_empty());

    drop(packaging);
    settle(&n.state).await;
    assert!(!sessions.resumes().contains_key(&target));
    let got = asked(&prompts, &target);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("continue where you left off"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guard_stop_that_continues_by_itself_does_not_get_the_message_again() {
    let g = guarded("held-guard-continue", true, false).await;
    assert_eq!(g.notice()["rewakeAt"], Value::Null);
    assert_eq!(rows(&g.n), 0);
    // A message sent meanwhile waits behind the continue.
    let later = held(&g.n, &g.source, &g.target, "and this").await;
    // The limit lifts before the time the continue was given: the message still doesn't overtake it.
    g.n.state.code.plan.record(&default_plan_account().0, None, five_hour(1, g.reset + 9000));
    settle(&g.n.state).await;
    assert_eq!(asked(&g.prompts, &g.target).len(), 1);
    g.reset();
    settle(&g.n.state).await;
    settle(&g.n.state).await;
    let texts: Vec<String> = asked(&g.prompts, &g.target).into_iter().map(|(_, t)| t).collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[1].contains("continue where you left off"), "{texts:?}");
    end_turn(&g.n, &g.target);
    settle(&g.n.state).await;
    assert_eq!(asked(&g.prompts, &g.target).last().unwrap().0, later);
    assert_eq!(asked(&g.prompts, &g.target).len(), 3, "one continue");

    assert!(
        !notices(&g.n, &g.target)
            .iter()
            .any(|notice| notice == CONTINUE_FAILED_NOTICE)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_used_a_tool_or_failed_on_payment_is_not_repeated() {
    let g = guarded("held-guard-tool", false, true).await;
    assert_eq!(g.notice()["rewakeAt"], Value::Null);
    assert_eq!(rows(&g.n), 0);
    for (kind, want) in [("billing", 0), ("rate_limit", 1)] {
        let m = turn_failure::TurnMessage {
            id: db::new_id(),
            origin: format!("agent:{}:{}", g.n.state.mesh.node_id(), g.source),
            text: agent_messaging::peer_prompt_text("S", &g.source, "Mac", "node", kind),
            acted: false,
        };
        let failure = turn_failure::Failure { kind: kind.into(), resets_at: Some(g.reset as u64) };
        assert_eq!(usage_reset::hold_again(&g.n.state, &g.target, &m, &failure, 0).is_some(), want == 1, "{kind}");
        assert_eq!(rows(&g.n), want, "{kind}");
    }
}

/// A Cursor plan with nothing left, until `resets_at`.
fn cursor_used_up(resets_at: Option<i64>) -> code::cursor_plan::CursorPlanLimits {
    code::cursor_plan::CursorPlanLimits { resets_at, remaining_bonus: Some(false), included_spend_cents: Some(40000), ..cursor_report("42", 100.0) }
}

/// Cursor did not say when its cycle resets: there is nothing to wait for, and the sender gets no date.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cursor_stop_without_a_known_reset_holds_nothing() {
    let (n, _log) = logging_node("held-cursor-unknown");
    let mut p = prefs::load(&n.state.db);
    p.cursor_usage_limit.enabled = true;
    p.cursor_usage_limit.auto_resume = false;
    prefs::save(&n.state.db, &p).unwrap();
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "cursor"));
    assert_eq!(send(&n, &source, &target, "work").await.unwrap()["delivery"], "sent");
    n.state.code.cursor_plan.record(cursor_used_up(None));
    enforce_cursor_plan_limit(&n.state);
    until("the sender is told", 20, || !asked(&prompts, &source).is_empty()).await;
    let told = asked(&prompts, &source).remove(0).1;
    let notice: Value = serde_json::from_str(turn_failure::sent_peer_body(&told).unwrap().strip_prefix(turn_failure::NOTICE_TAG).unwrap().trim()).unwrap();
    assert_eq!((&notice["errorKind"], &notice["rewakeAt"], &notice["resetsAt"]), (&json!("usage_limit_stop"), &Value::Null, &Value::Null), "{notice}");
    assert_eq!(rows(&n), 0);
}

/// The end of a stopped turn asks whether the session continues by itself, so that is settled before the
/// cancel. The cancel needs the lock held here; the scheduling does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continue_is_scheduled_before_the_turn_is_cancelled() {
    let _env = TempClaudeEnv::new(None, None).await;
    let n = node("held-order");
    let mut p = prefs::load(&n.state.db);
    p.usage_limit.auto_resume = true;
    p.cursor_usage_limit.enabled = true;
    p.cursor_usage_limit.auto_resume = true;
    prefs::save(&n.state.db, &p).unwrap();
    let (claude, cursor) = (session(&n, "claude-code"), session(&n, "cursor"));
    let _agents = [&claude, &cursor].map(|id| {
        n.state.code.set_busy(id, true);
        n.state.code.attach_test_agent(id)
    });
    n.state.code.plan.record(&default_plan_account().0, None, five_hour(97, now() + 3600));
    n.state.code.cursor_plan.record(cursor_used_up(Some(now() + 3600)));
    let guards: [(&String, &code::plan_limits::PlanSessions, fn(&AppState)); 2] = [
        (&claude, &n.state.code.plan.sessions, enforce_plan_limit),
        (&cursor, &n.state.code.cursor_plan.sessions, enforce_cursor_plan_limit),
    ];
    for (id, sessions, enforce) in guards {
        let cancel_waits = n.state.code.pending.lock().unwrap();
        let (state, runtime) = (n.state.clone(), tokio::runtime::Handle::current());
        let stop = std::thread::spawn(move || {
            let _runtime = runtime.enter();
            enforce(&state);
        });
        let give_up = std::time::Instant::now() + Duration::from_secs(10);
        while !sessions.resumes().contains_key(id) && std::time::Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(5));
        }
        let scheduled = sessions.resumes().contains_key(id);
        drop(cancel_waits);
        stop.join().unwrap();
        assert!(scheduled, "{id} was cancelled first");
    }
}

#[tokio::test]
async fn a_scheduled_turn_stopped_at_the_plan_limit_does_not_resume() {
    use code::acp::{AgentCmd, EVENT};

    let n = node("scheduled-plan-limit");
    let state = &n.state;
    let mut p = prefs::load(&state.db);
    p.usage_limit.enabled = true;
    p.usage_limit.auto_resume = true;
    prefs::save(&state.db, &p).unwrap();

    let home = n.dir.join("grok-home");
    let provider = sign_in_provider(
        "grok",
        db::AuthMode::GrokLogin,
        &home,
        "https://example.invalid",
    );
    state.db.upsert_provider(&provider, None).unwrap();
    let model = db::Model {
        id: "test-model".into(),
        provider_id: provider.id,
        model_id: "test-model".into(),
        display_name: "Test model".into(),
        vision: false,
        context_window: None,
        params: Default::default(),
        params_error: None,
    };
    state.db.upsert_model(&model).unwrap();
    let make_session = || {
        state
            .db
            .create_code_session(&n.dir.to_string_lossy(), Some(&model.id), "grok", "default")
            .unwrap()
            .id
    };
    let (scheduled, attended) = (make_session(), make_session());
    scheduler::test_open_run(&state.db, &scheduled);
    assert!(scheduler::is_unattended(&state.db, &scheduled));
    let [mut scheduled_agent, mut attended_agent] = [&scheduled, &attended].map(|id| {
        state.code.set_busy(id, true);
        state.code.attach_test_agent(id)
    });
    let reset = now() + 3600;
    let (account, _) = grok_auth::account(&home);
    state
        .code
        .plan
        .record(&account, None, five_hour(100, reset));

    enforce_plan_limit(state);

    assert!(matches!(scheduled_agent.try_recv(), Ok(AgentCmd::Cancel)));
    assert!(matches!(attended_agent.try_recv(), Ok(AgentCmd::Cancel)));
    let resumes = state.code.plan.sessions.resumes();
    assert_eq!(resumes.get(&attended), Some(&reset));
    let events = n.events.lock().unwrap();
    let notice = |id: &str| {
        events
            .iter()
            .find(|(name, event)| {
                name == EVENT && event["codeSessionId"] == id && event["event"]["type"] == "notice"
            })
            .and_then(|(_, event)| event["event"]["message"].as_str())
            .expect("the usage-limit notice was emitted")
    };
    let promise = "Patchbay will tell the agent to continue once the limit resets.";
    assert!(notice(&attended).contains(promise));
    assert!(notice(&scheduled).starts_with("Stopped."));
    assert!(
        !resumes.contains_key(&scheduled),
        "an unattended run must not be resumed"
    );
    assert!(!notice(&scheduled).contains(promise));
}

/// The notice that a message was dropped, in a turn that ends on a limit: it is held again as a notice, so
/// it still arrives although the session it is about is archived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notice_held_again_stays_a_notice() {
    let n = node("held-notice-again");
    let prompts = stand_ins(&n.state);
    let (desk, archived) = (session(&n, "codex"), session(&n, "opencode"));
    limit(&n, &archived, now() + 3600);
    held(&n, &desk, &archived, "never started").await;
    archive_code_session(&n.state, &archived, true).await.unwrap();
    let (id, text) = asked(&prompts, &desk).remove(0);
    let m = turn_failure::TurnMessage { id: id.clone(), origin: format!("agent:{}:{archived}", n.state.mesh.node_id()), text, acted: false };
    let failure = turn_failure::Failure { kind: "rate_limit".into(), resets_at: Some((now() + 3600) as u64) };
    assert!(usage_reset::hold_again(&n.state, &desk, &m, &failure, 0).is_some());
    end_turn(&n, &desk);
    settle(&n.state).await;
    let ids: Vec<String> = asked(&prompts, &desk).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [id.clone(), id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_sending_session_on_its_own_computer_cancels() {
    let (a, b) = (node("held-cancel-host"), node("held-cancel-sender"));
    link(&a, &b).await;
    let _prompts = stand_ins(&a.state);
    let (an, bn) = (a.state.mesh.node_id().to_owned(), b.state.mesh.node_id().to_owned());
    let (local, target) = (session(&a, "codex"), session(&a, "codex"));
    let (remote, remote_other) = (session(&b, "codex"), session(&b, "codex"));
    until("sessions replicate", 10, || {
        b.state.db.get_code_session(&target).unwrap().is_some()
            && [&remote, &remote_other].iter().all(|id| a.state.db.get_code_session(id).unwrap().is_some())
    })
    .await;
    until("B's session with A", 30, || b.state.mesh.connected(&an)).await;
    limit(&a, &target, now() + 3600);
    let from_b = held(&b, &remote, &target, "from b").await;
    let from_a = held(&a, &local, &target, "from a").await;
    let rpc = MeshRpc { state: a.state.clone() };
    let ask = |from: &str, source: &str, id: &str| {
        let p = json!({ "sourceSessionId": source, "targetSessionId": target, "messageId": id });
        mesh::RpcHandler::call(&rpc, from.to_owned(), "code.held_cancel".into(), p)
    };
    // Another session of the same computer; a computer naming a session that is not its own.
    for (from, source, id) in [(&bn, &remote_other, &from_b), (&bn, &local, &from_a), (&an, &remote, &from_b)] {
        let e = ask(from, source, id).await.unwrap_err().to_string();
        assert!(e.contains("you have no message with that id"), "{e}");
    }
    assert!(usage_reset::cancel_held_message(&b.state, &remote_other, &target, &from_b).await.is_err());
    assert_eq!((state_of(&a, &from_a), state_of(&a, &from_b)), ("held".into(), "held".into()));
    // On its way: too late, and it says so.
    crate::held::claim(&a.state.db, &from_b).unwrap().unwrap();
    let e = usage_reset::cancel_held_message(&b.state, &remote, &target, &from_b).await.unwrap_err().to_string();
    assert!(e.contains("being delivered"), "{e}");
    crate::held::put_back(&a.state.db, &from_b, false).unwrap();
    let r = usage_reset::cancel_held_message(&b.state, &remote, &target, &from_b).await.unwrap();
    assert_eq!(r["cancelled"], true);
    assert_eq!(row(&a.state, &from_b).map(|r| (r.0, r.1)), Some(("cancelled".into(), String::new())));
    usage_reset::cancel_held_message(&a.state, &local, &target, &from_a).await.unwrap();
    lift(&a, &target);
    settle(&a.state).await;
    assert!(!a.state.code.is_running(&target), "nothing left to deliver");
}

/// An older host has no such request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_on_an_older_host_says_to_update_it() {
    struct OlderHost;
    #[async_trait::async_trait]
    impl mesh::RpcHandler for OlderHost {
        async fn call(&self, _from: String, method: String, _p: Value) -> anyhow::Result<Value> {
            anyhow::bail!("unknown request {method}")
        }
    }
    let (a, b) = (node("held-older-host"), node("held-newer-sender"));
    link(&a, &b).await;
    let an = a.state.mesh.node_id().to_owned();
    let (target, source) = (session(&a, "codex"), session(&b, "codex"));
    until("session replicates", 10, || b.state.db.get_code_session(&target).unwrap().is_some()).await;
    until("B's session with A", 30, || b.state.mesh.connected(&an)).await;
    a.state.mesh.set_handler(Arc::new(OlderHost));
    let e = usage_reset::cancel_held_message(&b.state, &source, &target, "m").await.unwrap_err().to_string();
    assert!(e.contains("older Patchbay") && e.contains("update it"), "{e}");
}

/// A running agent for `id` that queues every prompt, as one does whose turn began just before. Returns the
/// ids it was asked, in order.
fn queueing(n: &Node, id: &str) -> Arc<Mutex<Vec<String>>> {
    use code::acp::{AgentCmd, Delivery, QueuedAgentMessage};
    let mut rx = n.state.code.attach_test_agent(id);
    let all = Arc::new(Mutex::new(Vec::new()));
    let seen = all.clone();
    tokio::spawn(async move {
        let mut queue: Vec<code::acp::UserMessage> = Vec::new();
        while let Some(cmd) = rx.recv().await {
            match cmd {
                AgentCmd::Prompt { msg, reply, .. } => {
                    seen.lock().unwrap().push(msg.id.clone());
                    queue.push(msg);
                    let _ = reply.unwrap().send(Ok(Delivery::Queued));
                }
                AgentCmd::Unqueue { prompt_id, reply } => {
                    let before = queue.len();
                    queue.retain(|m| m.id != prompt_id);
                    let _ = reply.unwrap().send(queue.len() < before);
                }
                AgentCmd::DrainQueuedAgent { reply } => {
                    let gone = queue.drain(..).map(|m| QueuedAgentMessage { message_id: m.id, preview: m.text, origin: m.origin });
                    let _ = reply.send(gone.collect());
                }
                AgentCmd::Shutdown => break,
                _ => {}
            }
        }
    });
    all
}

/// A released message that had to queue, and that the user then takes out of the queue, is over: here, or
/// asked by another computer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_message_the_user_removes_from_the_queue_does_not_come_back() {
    let n = node("held-unqueued");
    let prompts = stand_ins(&n.state);
    for remote in [false, true] {
        let (source, other, target) = (session(&n, "codex"), session(&n, "codex"), session(&n, "opencode"));
        limit(&n, &target, now() + 3600);
        let first = held(&n, &source, &target, "first").await;
        let second = held(&n, &other, &target, "second").await;
        lift(&n, &target);
        let queued = queueing(&n, &target);
        settle(&n.state).await;
        assert_eq!((queued.lock().unwrap().clone(), state_of(&n, &first)), (vec![first.clone()], "delivering".into()));
        if remote {
            let rpc = MeshRpc { state: n.state.clone() };
            let p = json!({ "id": target, "promptId": first });
            mesh::RpcHandler::call(&rpc, "node-b".into(), "code.unqueue".into(), p).await.unwrap();
        } else {
            assert!(code_unqueue(&n.state, target.clone(), first.clone()).await.is_ok());
        }
        assert_eq!(row(&n.state, &first).map(|r| (r.0, r.1)), Some(("dropped".into(), String::new())), "remote: {remote}");
        let told = asked(&prompts, &source);
        assert_eq!(told.len(), 1, "told once: {told:?}");
        assert!(told[0].1.contains(&first) && told[0].1.contains("removed by the user"), "{told:?}");
        // The next one is not blocked by it, and a restart does not bring it back.
        settle(&n.state).await;
        assert_eq!(*queued.lock().unwrap(), [first.clone(), second.clone()]);
        crate::held::accepted(&n.state.db, &second, &target).unwrap();
        crate::held::recover(&n.state.db).unwrap();
        settle(&n.state).await;
        assert_eq!(*queued.lock().unwrap(), [first, second]);
        assert!(asked(&prompts, &other).is_empty() && asked(&prompts, &source).len() == 1);
    }
}

/// However the session goes, its senders are told once, in one notice each, and nothing wakes it later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_delete_and_move_tell_each_sender_once() {
    let n = node("held-gone");
    let prompts = stand_ins(&n.state);
    for how in ["archived", "deleted", "moved", "archived behind its back"] {
        let (one, two, target) = (session(&n, "codex"), session(&n, "codex"), session(&n, "opencode"));
        limit(&n, &target, now() + 3600);
        let ids = [held(&n, &one, &target, "1").await, held(&n, &one, &target, "2").await, held(&n, &two, &target, "3").await];
        match how {
            "archived" => archive_code_session(&n.state, &target, true).await.unwrap(),
            "deleted" => delete_code_session(&n.state, target.clone()).await.unwrap(),
            "moved" => {
                repo(&n.dir);
                package_local(&n.state, &target, "handoff", Vec::new()).await.unwrap();
            }
            // By another computer while this one was away: only the row says so.
            _ => n.state.db.set_code_session_archived(&target, true).unwrap(),
        }
        let at_once = if how == "archived behind its back" { "held" } else { "dropped" };
        assert!(ids.iter().all(|id| state_of(&n, id) == at_once), "{how}");
        settle(&n.state).await;
        let told = [asked(&prompts, &one), asked(&prompts, &two)];
        assert_eq!((told[0].len(), told[1].len()), (1, 1), "{how}: {told:?}");
        assert!(told[0][0].1.contains(&ids[0]) && told[0][0].1.contains(&ids[1]) && !told[0][0].1.contains(&ids[2]), "{how}: {told:?}");
        assert!(told[1][0].1.contains(&ids[2]) && told[1][0].1.contains(how.split(' ').next().unwrap()), "{how}: {told:?}");
        for id in &ids {
            let r = row(&n.state, id).unwrap();
            assert_eq!((r.0.as_str(), r.1.as_str()), ("dropped", ""), "{how}");
        }
        assert!(asked(&prompts, &target).is_empty(), "{how}");
    }
}

/// An agent's archive that is refused at the last check (here: pinned meanwhile) changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_archive_keeps_the_held_messages() {
    let n = node("held-archive-refused");
    let prompts = stand_ins(&n.state);
    let (source, target, agent) = (session(&n, "codex"), session(&n, "codex"), session(&n, "codex"));
    limit(&n, &target, now() + 3600);
    let id = held(&n, &source, &target, "work").await;
    n.state.db.set_code_session_pinned(&target, true).unwrap();
    let archive = || archive_code_session_guarded(&n.state, &target, true, None, Some(&agent), NOTICE_BUDGET);
    let e = archive().await.unwrap_err().to_string();
    assert!(e.contains("pinned"), "{e}");
    assert_eq!(row(&n.state, &id).map(|r| (r.0, r.1)), Some(("held".into(), "work".into())));
    assert!(asked(&prompts, &source).is_empty(), "nobody is told of an archive that did not happen");
    n.state.db.set_code_session_pinned(&target, false).unwrap();
    archive().await.unwrap();
    assert_eq!((state_of(&n, &id), asked(&prompts, &source).len()), ("dropped".into(), 1));
}

/// The senders' agents take the notice and never answer: the archive goes on at its deadline, and every
/// message has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn senders_that_never_answer_do_not_hold_up_an_archive() {
    let (n, log) = logging_node("held-archive-slow");
    let (one, two, target) = (session(&n, "codex"), session(&n, "codex"), session(&n, "opencode"));
    limit(&n, &target, now() + 3600);
    let ids = [held(&n, &one, &target, "SECRET 1").await, held(&n, &two, &target, "SECRET 2").await];
    let _silent = [n.state.code.attach_test_agent(&one), n.state.code.attach_test_agent(&two)];
    let archive = archive_code_session_guarded(&n.state, &target, true, None, None, Duration::from_millis(300));
    tokio::time::timeout(Duration::from_secs(15), archive).await.expect("the archive waited for a sender").unwrap();
    assert!(n.state.db.get_code_session(&target).unwrap().unwrap().archived_at.is_some());
    for id in &ids {
        assert_eq!(row(&n.state, id).map(|r| (r.0, r.1)), Some(("dropped".into(), String::new())));
    }
    let skipped = lines_with(&log, "msg_notice_failed");
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    for sender in [&one, &two] {
        assert!(log_text(&log).contains(sender.as_str()));
    }
    assert!(!log_text(&log).contains("SECRET"));
}

/// While the senders are told, the session is not archived yet, so a message can still start its agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_started_during_the_archive_notices_is_stopped_too() {
    use code::acp::{AgentCmd, Delivery};
    let n = node("held-archive-started");
    let (source, target) = (session(&n, "codex"), session(&n, "opencode"));
    limit(&n, &target, now() + 3600);
    held(&n, &source, &target, "work").await;
    let mut rx = n.state.code.attach_test_agent(&source);
    let (state, id) = (n.state.clone(), target.clone());
    let started = tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if let AgentCmd::Prompt { reply, .. } = cmd {
                let agent = state.code.attach_test_agent(&id);
                assert!(state.code.is_running(&id));
                let _ = reply.unwrap().send(Ok(Delivery::Sent));
                return Some(agent);
            }
        }
        None
    });
    archive_code_session(&n.state, &target, true).await.unwrap();
    let _agent = started.await.unwrap().expect("the sender was told");
    assert!(!n.state.code.is_running(&target));
}

/// A direct message whose turn hit the limit is remembered as delivered. Once it is withdrawn or dropped,
/// the same text sent again is a new message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_text_can_be_sent_again_after_a_cancel_or_a_drop() {
    let g = guarded("held-resend", false, false).await;
    assert_eq!(state_of(&g.n, &g.id), "held");
    let again = send(&g.n, &g.source, &g.target, "SECRET do it").await.unwrap();
    assert_eq!((&again["delivery"], again["messageId"].as_str()), (&json!("duplicate"), Some(g.id.as_str())), "it waits");
    usage_reset::cancel_held_message(&g.n.state, &g.source, &g.target, &g.id).await.unwrap();
    let second = held(&g.n, &g.source, &g.target, "SECRET do it").await;
    assert_ne!(second, g.id);
    // As after a delivery that ended on the limit again.
    agent_messaging::remember_delivery(&g.source, &g.target, "SECRET do it", &second);
    usage_reset::drop_waiting(&g.n.state, &g.target, "dropped", std::time::Instant::now() + NOTICE_BUDGET).await;
    assert_ne!(held(&g.n, &g.source, &g.target, "SECRET do it").await, second);
}

/// A stop keeps the messages. The stop before an archive ends them, also from another computer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_keeps_the_messages_and_a_remote_archive_ends_them() {
    let (a, b) = (node("held-remote-archive-host"), node("held-remote-archiver"));
    link(&a, &b).await;
    let prompts = stand_ins(&a.state);
    let (an, bn) = (a.state.mesh.node_id().to_owned(), b.state.mesh.node_id().to_owned());
    let (source, target) = (session(&a, "codex"), session(&a, "codex"));
    until("session replicates", 10, || b.state.db.get_code_session(&target).unwrap().is_some()).await;
    until("B's session with A", 30, || b.state.mesh.connected(&an)).await;
    limit(&a, &target, now() + 3600);
    let id = held(&a, &source, &target, "work").await;
    let rpc = MeshRpc { state: a.state.clone() };
    mesh::RpcHandler::call(&rpc, bn, "code.stop".into(), json!({ "id": target })).await.unwrap();
    assert_eq!(state_of(&a, &id), "held");
    archive_code_session(&b.state, &target, true).await.unwrap();
    assert_eq!(state_of(&a, &id), "dropped");
    until("the sender is told", 10, || asked(&prompts, &source).len() == 1).await;
    settle(&a.state).await;
    assert_eq!(asked(&prompts, &source).len(), 1);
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
    let packaging = n.state.code.begin_packaging(&target).unwrap();
    usage_reset::release(&n.state, &id, now()).await;
    waits("moving");
    drop(packaging);
    let earlier = crate::chatgpt_fence::admission(&target).await;
    usage_reset::release(&n.state, &id, now()).await;
    waits("still taking an earlier message");
    drop(earlier);
    crate::scheduler::test_open_run(&n.state.db, &target);
    usage_reset::release(&n.state, &id, now()).await;
    waits("in a scheduled run");
    n.state.db.with_conn(|c| c.execute("UPDATE scheduled_runs SET state = 'done', ended_at = 1", []).unwrap());
    // Two releases at once are one delivery.
    tokio::join!(usage_reset::release(&n.state, &id, now()), usage_reset::release(&n.state, &id, now()));
    assert_eq!(asked(&prompts, &target).len(), 1);
    assert_eq!(state_of(&n, &id), "delivered");
}

#[tokio::test(start_paused = true)]
async fn a_held_message_waits_without_a_failed_attempt_while_another_child_starts() {
    let n = node("held-creator-starting");
    let prompts = stand_ins(&n.state);
    let (creator, target) = (session(&n, "codex"), session(&n, "codex"));
    // A child without readable team history may not start.
    crate::teams::TeamsDb::open(&n.state.data_dir).unwrap();
    n.state.db.set_code_session_created_by(&target, &creator).unwrap();
    limit(&n, &target, now() + 3600);
    let id = held(&n, &creator, &target, "work").await;
    lift(&n, &target);

    let starting = creator_slot_lock(&creator).await.unwrap();
    tokio::time::timeout(CREATOR_SLOT_WAIT + Duration::from_secs(1), usage_reset::release(&n.state, &id, now()))
        .await
        .expect("the release gives up waiting for the creator");
    let (state, _, attempts, _) = row(&n.state, &id).unwrap();
    assert_eq!((state.as_str(), attempts), ("held", 0));
    assert!(!n.state.code.is_running(&target));
    assert!(asked(&prompts, &target).is_empty());

    drop(starting);
    usage_reset::release(&n.state, &id, now()).await;
    assert_eq!(state_of(&n, &id), "delivered");
    let got = asked(&prompts, &target);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, id);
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

/// The sender itself is limited when its worker fails, or is archived: it hears of both after its reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notice_to_a_limited_sender_waits_for_its_reset() {
    let n = node("held-notice");
    let prompts = stand_ins(&n.state);
    let (desk, failing, archived) = (session(&n, "codex"), session(&n, "grok"), session(&n, "opencode"));
    limit(&n, &archived, now() + 3600);
    let lost = held(&n, &desk, &archived, "never started").await;
    limit(&n, &desk, now() + 3600);
    let ended = turn_failure::TurnEnded {
        session_id: failing.clone(),
        turn_id: "t".into(),
        outcome: "error",
        messages: vec![turn_failure::TurnMessage { id: "m-crashed".into(), origin: format!("agent:{}:{desk}", n.state.mesh.node_id()), text: "do it".into(), acted: false }],
        tool_calls: 0,
        failure: Some(turn_failure::Failure { kind: "crash".into(), resets_at: None }),
    };
    notify_turn_failure(&n.state, ended).await;
    archive_code_session(&n.state, &archived, true).await.unwrap();
    assert!(!n.state.code.is_running(&desk) && prompts.lock().unwrap().is_empty());
    lift(&n, &desk);
    settle(&n.state).await;
    end_turn(&n, &desk);
    settle(&n.state).await;
    let got = asked(&prompts, &desk);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].1.contains("m-crashed") && got[1].1.contains(&lost), "{got:?}");
    assert!(got.iter().all(|(_, t)| turn_failure::is_notice_text(t)), "still recognised, so nothing answers them");
}

/// One turn with a message that is held for the reset and one that can't be (its text is not a message as
/// Patchbay wraps it): one notice, which offers only the second for sending again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notice_tells_held_messages_from_lost_ones() {
    held_and_lost("held-mixed-notice", true).await;
    // The failure gives no reset: the notice names the one the message is held for.
    held_and_lost("held-mixed-known", false).await;
}

async fn held_and_lost(name: &str, reset_given: bool) {
    let n = node(name);
    let prompts = stand_ins(&n.state);
    let (source, target) = (session(&n, "codex"), session(&n, "grok"));
    let origin = format!("agent:{}:{source}", n.state.mesh.node_id());
    let wrapped = agent_messaging::peer_prompt_text("S", &source, "Mac", "node", "do it");
    let message = |id: &str, text: &str| turn_failure::TurnMessage { id: id.into(), origin: origin.clone(), text: text.into(), acted: false };
    let reset = (now() + 42 * 60) as u64;
    let resets_at = reset_given.then_some(reset * 1000);
    if !reset_given {
        limit(&n, &target, reset as i64);
    }
    let ended = turn_failure::TurnEnded {
        session_id: target.clone(),
        turn_id: "lost".into(),
        outcome: "error",
        messages: vec![message("lost", "do it"), message("kept", &wrapped)],
        tool_calls: 0,
        failure: Some(turn_failure::Failure { kind: "rate_limit".into(), resets_at }),
    };
    notify_turn_failure(&n.state, ended).await;
    assert_eq!((rows(&n), state_of(&n, "kept")), (1, "held".into()));
    let got = asked(&prompts, &source);
    assert_eq!(got.len(), 1, "{got:?}");
    let notice = notice_of(&got[0].1);
    assert_eq!((&notice["messageIds"], &notice["rewakeAt"], &notice["resetsAt"]), (&json!(["kept", "lost"]), &json!(reset), &json!(resets_at)));
    let text = notice["message"].as_str().unwrap();
    assert!(text.contains("deliver again after the reset: kept. Do not resend it.") && text.contains("Not started: lost."), "{text}");
    assert!(text.contains(" (in 42m).") && !text.contains("No reset time") && !text.contains(&reset.to_string()), "{text}");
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
