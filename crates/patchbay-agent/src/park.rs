//! Park the MCP servers of an idle session: drop its `McpSet` (killing the ~11 processes and
//! closing ~22 pipes it holds) and rebuild it when the next turn starts.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value;

use crate::mcp::McpSet;
use crate::session::Session;

const TICK: Duration = Duration::from_secs(30);

/// Connect the servers in `mcp_cfg` and install the set.
pub(crate) async fn connect(s: &Session) {
    let cfg = s.mcp_cfg.lock().unwrap().clone();
    let Some(cfg) = cfg else { return };
    let set = McpSet::connect(&cfg).await;
    for p in &set.problems {
        s.text_chunk("agent_thought_chunk", &format!("MCP server unavailable: {p}\n"));
    }
    *s.mcp.lock().await = Arc::new(set);
    s.mcp_parked.store(false, Ordering::SeqCst);
}

/// Rebuild a parked set. Call after `busy` is set, so `try_park` cannot interleave.
pub(crate) async fn unpark(s: &Session) {
    if !s.mcp_parked.load(Ordering::SeqCst) {
        return;
    }
    let mut set = s.mcp.lock().await;
    if !s.mcp_parked.load(Ordering::SeqCst) {
        return;
    }
    let cfg = s.mcp_cfg.lock().unwrap().clone().unwrap_or(Value::Null);
    let started = std::time::Instant::now();
    let fresh = McpSet::connect(&cfg).await;
    for p in &fresh.problems {
        s.text_chunk("agent_thought_chunk", &format!("MCP server unavailable: {p}\n"));
    }
    *set = Arc::new(fresh);
    s.mcp_parked.store(false, Ordering::SeqCst);
    tracing::info!(session = %s.id, ms = started.elapsed().as_millis() as u64, "MCP servers restarted for a new turn");
}

/// Idle long enough and nothing running that uses the servers.
pub(crate) fn should_park(busy: bool, subagents: usize, shells: bool, parked: bool, has_cfg: bool, idle: Duration, limit_min: u32) -> bool {
    limit_min > 0 && has_cfg && !parked && !busy && subagents == 0 && !shells && idle >= Duration::from_secs(u64::from(limit_min) * 60)
}

/// Park now if `should_park`. Returns whether it did.
pub(crate) async fn try_park(s: &Session) -> bool {
    let limit = s.host.settings().mcp_park_minutes;
    if limit == 0 {
        return false;
    }
    let mut set = s.mcp.lock().await;
    // Checked under the lock: a turn sets `busy` before its task asks `unpark` for this lock.
    let idle = s.idle_since.lock().unwrap().elapsed();
    let ok = should_park(
        s.busy.load(Ordering::SeqCst),
        s.agents.pending(),
        s.shells.any_running(),
        s.mcp_parked.load(Ordering::SeqCst),
        s.mcp_cfg.lock().unwrap().is_some(),
        idle,
        limit,
    );
    if ok {
        // A finished subagent still holds this set (its session and tool list), so dropping our
        // reference would not stop the servers.
        std::mem::replace(&mut *set, Arc::new(McpSet::default())).shutdown();
        s.mcp_parked.store(true, Ordering::SeqCst);
        tracing::info!(session = %s.id, idle_secs = idle.as_secs(), "parked idle MCP servers");
    }
    ok
}

pub(crate) fn spawn_parker(session: &Arc<Session>) {
    let weak: Weak<Session> = Arc::downgrade(session);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(s) = weak.upgrade() else { return };
            try_park(&s).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(16 * 60);

    #[test]
    fn parks_only_when_idle_long_enough_and_nothing_runs() {
        assert!(should_park(false, 0, false, false, true, LONG, 15));
        assert!(!should_park(false, 0, false, false, true, Duration::from_secs(60), 15), "not idle long enough");
        assert!(!should_park(true, 0, false, false, true, LONG, 15), "turn running");
        assert!(!should_park(false, 1, false, false, true, LONG, 15), "background subagent");
        assert!(!should_park(false, 0, true, false, true, LONG, 15), "background shell");
        assert!(!should_park(false, 0, false, true, true, LONG, 15), "already parked");
        assert!(!should_park(false, 0, false, false, false, LONG, 15), "no servers");
        assert!(!should_park(false, 0, false, false, true, LONG, 0), "disabled");
    }

    struct H;
    #[async_trait::async_trait]
    impl crate::host::Host for H {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            Vec::new()
        }
        async fn model_client(&self, _: &str) -> Result<crate::host::ModelClient, String> {
            Err("not used".into())
        }
        fn data_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
    }

    /// A real stdio server: parked after the idle limit (process gone), never during a turn,
    /// rebuilt with its tools on the next turn.
    #[cfg(unix)] // probes the server's pid with libc::kill, which Windows does not link
    #[tokio::test]
    async fn an_idle_session_parks_its_server_and_the_next_turn_brings_it_back() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let dir = crate::test_dir::TestDir::new("park-live");
        let stub = dir.join("stub.py");
        std::fs::write(
            &stub,
            r#"
import sys, json, os
open(sys.argv[1], "a").write(str(os.getpid()) + "\n")
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    else:
        r = {"tools": [{"name": "ping", "inputSchema": {"type": "object"}}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#,
        )
        .unwrap();
        let pids = dir.join("pids");
        let (a, b) = tokio::io::duplex(1024);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let s = Session::new("park-live".into(), dir.to_path_buf(), Arc::new(H), peer, "m".into(), crate::session::Mode::Default);
        *s.mcp_cfg.lock().unwrap() = Some(serde_json::json!([{
            "name": "stub", "command": "python3", "args": [stub.to_string_lossy(), pids.to_string_lossy()], "env": []
        }]));
        connect(&s).await;
        assert_eq!(s.mcp.lock().await.tools().len(), 1);
        let pid: i32 = std::fs::read_to_string(&pids).unwrap().trim().parse().unwrap();
        let alive = |p: i32| unsafe { libc::kill(p, 0) == 0 };
        assert!(alive(pid));

        // A finished subagent keeps a reference to the set; parking must still stop the servers.
        let _child = s.child(dir.to_path_buf(), "c:".into(), Vec::new(), crate::session::Mode::Default).await;
        let old = std::time::Instant::now() - Duration::from_secs(16 * 60);
        *s.idle_since.lock().unwrap() = old;
        s.busy.store(true, Ordering::SeqCst);
        assert!(!try_park(&s).await, "must not park during a turn");
        assert!(alive(pid));
        s.busy.store(false, Ordering::SeqCst);
        assert!(try_park(&s).await);
        assert!(s.mcp.lock().await.tools().is_empty());
        for _ in 0..100 {
            if !alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(pid), "parking left the server running");

        unpark(&s).await;
        assert_eq!(s.mcp.lock().await.tools().len(), 1);
        assert!(!s.mcp_parked.load(Ordering::SeqCst));
    }
}
