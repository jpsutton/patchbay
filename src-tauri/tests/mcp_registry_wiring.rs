#![cfg(unix)]

//! The startup wiring that points the stdio MCP child registry at the data folder and sweeps it.
//! An integration test, so its process owns the registry: no other test can re-point it.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STUB: &str = r#"
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    else:
        r = {"tools": []}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pb-mcp-registry-wiring-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn entry_left(registry: &Path, marker: &str) -> bool {
    std::fs::read_dir(registry)
        .map(|es| es.flatten().any(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(marker))))
        .unwrap_or(false)
}

/// `open_mcp_registry` sweeps the data folder's registry, and it is the registry a spawned stdio
/// server records itself in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_points_the_registry_at_the_data_dir_and_sweeps_it() {
    let data = scratch();
    let registry = patchbay_lib::open_mcp_registry(&data);
    std::fs::create_dir_all(&registry).unwrap();
    // A leftover a dead instance could have written (unreadable is enough to prove the sweep ran).
    std::fs::write(registry.join("999999.json"), "not an entry").unwrap();
    let registry = patchbay_lib::open_mcp_registry(&data);
    assert!(!registry.join("999999.json").exists(), "the startup sweep ran on the data dir's registry");

    if std::process::Command::new("python3").arg("--version").output().is_err() {
        let _ = std::fs::remove_dir_all(&data);
        return;
    }
    let stub = data.join("stub.py");
    std::fs::write(&stub, STUB).unwrap();
    let cfg = serde_json::json!([{
        "name": "t",
        "command": "python3",
        "args": [stub.to_string_lossy()],
        "env": [],
    }]);
    let set = patchbay_agent::McpSet::connect(&cfg).await;
    assert!(set.problems.is_empty(), "{:?}", set.problems);
    let marker = stub.to_string_lossy().into_owned();
    assert!(entry_left(&registry, &marker), "a spawned MCP child was recorded in the data dir's registry");
    drop(set);
    let _ = std::fs::remove_dir_all(&data);
}
