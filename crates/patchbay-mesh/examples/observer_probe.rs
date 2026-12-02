//! Scratch-rig phone: joins a gateway as an observer (or remote with `--remote`), waits for the
//! approval, then calls a few methods and prints each result as one JSON line.
//!
//!   cargo run --example observer_probe -- <host:port> <passphrase-file> <name> [--remote]

use std::sync::Arc;
use std::time::Duration;

use patchbay_mesh::client::{RemoteClient, Sink};
use patchbay_mesh::keys::MemKeyStore;
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url, pass_file, name, rest @ ..] = &args[..] else {
        anyhow::bail!("usage: observer_probe <host:port> <passphrase-file> <name> [--remote]");
    };
    let pass = std::fs::read_to_string(pass_file)?.trim().to_owned();
    let dir = std::env::temp_dir().join(format!("observer-probe-{}", std::process::id()));
    let sink: Sink = Arc::new(|_: &str, _: Value| {});
    let client = RemoteClient::new(dir.clone(), Arc::new(MemKeyStore::default()), sink)?;
    if !rest.iter().any(|a| a == "--remote") {
        client.set_observer();
    }
    client.start();
    client.join(url, &pass, name)?;
    for _ in 0..600 {
        if client.status()["phase"] == "online" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    anyhow::ensure!(client.status()["phase"] == "online", "never came online (was it approved?)");
    for (method, params) in [
        ("remote.index", Value::Null),
        ("remote.session_status", Value::Null),
        ("remote.members", Value::Null),
        ("remote.catalog", Value::Null),
        ("remote.streams", Value::Null),
        ("remote.code", json!({ "id": "x", "method": "code.stop" })),
        ("remote.subscribe", json!({ "topics": [{ "topic": "session:x" }] })),
    ] {
        let line = match client.rpc(method, params).await {
            Ok(v) => json!({ "method": method, "ok": true, "bytes": v.to_string().len() }),
            Err(e) => json!({ "method": method, "ok": false, "error": format!("{e:#}") }),
        };
        println!("{line}");
    }
    std::fs::remove_dir_all(dir).ok();
    Ok(())
}
