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
