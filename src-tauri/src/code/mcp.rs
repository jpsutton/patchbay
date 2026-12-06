//! MCP servers the user configures once and Patchbay hands to every Code session through ACP's
//! standard `mcpServers` field, so any ACP agent can use them.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::{Db, McpServer};
use crate::providers;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct KeyValue {
    pub name: String,
    /// Blank for secrets once stored (the value lives in the keyring).
    pub value: String,
    pub secret: bool,
    /// Output only: a secret value is stored.
    pub stored: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct McpConfig {
    /// stdio | http | sse
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<KeyValue>,
    pub url: String,
    pub headers: Vec<KeyValue>,
}

impl McpConfig {
    pub fn validate(&self) -> Result<()> {
        match self.transport.as_str() {
            "stdio" if self.command.trim().is_empty() => Err(anyhow!("a stdio server needs a command")),
            "http" | "sse" if !self.url.starts_with("http://") && !self.url.starts_with("https://") => {
                Err(anyhow!("the server URL must start with http:// or https://"))
            }
            "stdio" | "http" | "sse" => Ok(()),
            _ => Err(anyhow!("transport must be stdio, http or sse")),
        }
    }
}

/// Transports the running agent accepts (`agentCapabilities.mcpCapabilities`); stdio is mandatory.
#[derive(Debug, Clone, Copy, Default)]
pub struct McpSupport {
    pub http: bool,
    pub sse: bool,
}

impl McpSupport {
    pub fn from_init(init: &Value) -> Self {
        let caps = &init["agentCapabilities"]["mcpCapabilities"];
        Self {
            http: caps["http"].as_bool().unwrap_or(false),
            sse: caps["sse"].as_bool().unwrap_or(false),
        }
    }
}

pub(crate) fn secret_account(server_id: &str, section: &str, name: &str) -> String {
    format!("mcp:{server_id}:{section}:{name}")
}

/// Persist a server. Secret values move to the keyring (or stay inline when there is none);
/// a blank secret keeps the previously stored value.
pub fn save(db: &Db, id: Option<String>, name: &str, enabled: bool, mut cfg: McpConfig) -> Result<McpServer> {
    cfg.transport = cfg.transport.trim().to_lowercase();
    cfg.validate()?;
    if name.trim().is_empty() {
        return Err(anyhow!("name is required"));
    }
    let _one_at_a_time = KEYCHAIN_EDITS.lock().unwrap_or_else(|e| e.into_inner());
    let id = id.unwrap_or_else(crate::db::new_id);
    let previous: Option<McpConfig> = db
        .list_mcp_servers()?
        .into_iter()
        .find(|s| s.id == id)
        .and_then(|s| serde_json::from_value(s.config).ok());
    for (section, list) in [("env", &mut cfg.env), ("header", &mut cfg.headers)] {
        list.retain(|kv| !kv.name.trim().is_empty());
        for kv in list.iter_mut() {
            kv.name = kv.name.trim().to_owned();
            kv.stored = false;
            if !kv.secret {
                continue;
            }
            let account = secret_account(&id, section, &kv.name);
            if kv.value.is_empty() {
                // Keep what is stored (keyring or the previous inline fallback).
                let prev_inline = previous
                    .as_ref()
                    .map(|p| if section == "env" { &p.env } else { &p.headers })
                    .and_then(|l| l.iter().find(|p| p.name == kv.name && p.secret))
                    .map(|p| p.value.clone())
                    .unwrap_or_default();
                kv.value = prev_inline;
            } else if providers::keyring_set(&account, &kv.value) {
                kv.value.clear();
            }
        }
    }
    // Secrets this edit dropped (removed, renamed, or no longer marked secret) leave the keychain too, or they
    // stay at rest under an account nothing lists any more. Before the write: a keychain that will not let go
    // fails the save with the old config intact, so the user can retry; what was already taken out is put back.
    let dropped: Vec<String> = previous
        .as_ref()
        .map(|p| secret_accounts(&id, p))
        .unwrap_or_default()
        .into_iter()
        .filter(|a| !secret_accounts(&id, &cfg).contains(a))
        .collect();
    let (taken, outcome) = take_out_of_keychain(&dropped);
    if let Err(e) = outcome {
        return Err(put_back(taken, e));
    }
    let server = McpServer {
        id,
        name: name.trim().to_owned(),
        enabled,
        config: serde_json::to_value(&cfg)?,
    };
    if let Err(e) = db.upsert_mcp_server(&server) {
        return Err(put_back(taken, e)); // the old config is still what is saved: it still needs these
    }
    Ok(redact(server))
}

/// One save or delete at a time: a failed save's put-back must not run between another one's removals and its
/// own, or it would bring back a secret that one just took out.
static KEYCHAIN_EDITS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The keychain accounts of a config's secrets.
fn secret_accounts(server_id: &str, cfg: &McpConfig) -> Vec<String> {
    [("env", &cfg.env), ("header", &cfg.headers)]
        .into_iter()
        .flat_map(|(section, list)| list.iter().filter(|kv| kv.secret).map(move |kv| secret_account(server_id, section, &kv.name)))
        .collect()
}

/// Remove `accounts` from the keychain, keeping each value read first. Returns what was removed (to put back if
/// the caller then cannot go through with it) and the outcome. A secret that cannot be read stops everything:
/// it could not be put back.
fn take_out_of_keychain(accounts: &[String]) -> (Vec<(String, String)>, Result<()>) {
    let mut removed: Vec<(String, String)> = Vec::new();
    let mut failed = Ok(());
    for account in accounts {
        let value = match providers::keyring_try_get(account) {
            Ok(v) => v,
            Err(e) => {
                failed = Err(anyhow!("could not remove from {}: could not read it first: {e}", crate::secret_vault::PASSWORD_STORE));
                break;
            }
        };
        match providers::keyring_delete(account) {
            crate::secret_vault::Deleted::Failed(why) => {
                failed = Err(anyhow!("could not remove from {}: {why}", crate::secret_vault::PASSWORD_STORE));
            }
            _ => removed.extend(value.map(|v| (account.clone(), v))),
        }
    }
    (removed, failed)
}

/// Put back what was taken out. A restore the keychain refuses is part of the error the caller returns (account
/// names only): the user must know a secret is gone and has to be entered again.
fn put_back(removed: Vec<(String, String)>, err: anyhow::Error) -> anyhow::Error {
    let lost: Vec<String> = removed
        .into_iter()
        .filter(|(account, value)| !providers::keyring_set(account, value))
        .map(|(account, _)| account)
        .collect();
    if lost.is_empty() {
        return err;
    }
    let notes: Vec<String> = lost.iter().map(|a| format!("could not put back {a}: re-enter it")).collect();
    anyhow!("{err:#}; {}", notes.join("; "))
}

pub fn delete(db: &Db, id: &str) -> Result<()> {
    let _one_at_a_time = KEYCHAIN_EDITS.lock().unwrap_or_else(|e| e.into_inner());
    // The secrets of this server as they are now, to put back if one of them will not leave the keychain.
    let accounts: Vec<String> = db
        .list_mcp_servers()?
        .into_iter()
        .find(|s| s.id == id)
        .and_then(|s| serde_json::from_value::<McpConfig>(s.config).ok())
        .map(|cfg| secret_accounts(id, &cfg))
        .unwrap_or_default();
    let (removed, failed) = take_out_of_keychain(&accounts);
    if let Err(e) = failed {
        // The server stays listed, so it must keep working: restore what was already removed.
        return Err(put_back(removed, e));
    }
    db.delete_mcp_server(id)
}

fn secret_value(server_id: &str, section: &str, kv: &KeyValue) -> Option<String> {
    if !kv.value.is_empty() {
        return Some(kv.value.clone());
    }
    providers::keyring_get(&secret_account(server_id, section, &kv.name))
}

/// For the UI: blank inline secrets and flag which ones have a value.
pub fn redact(mut s: McpServer) -> McpServer {
    if let Ok(mut cfg) = serde_json::from_value::<McpConfig>(s.config.clone()) {
        for (section, list) in [("env", &mut cfg.env), ("header", &mut cfg.headers)] {
            for kv in list.iter_mut().filter(|kv| kv.secret) {
                kv.stored = secret_value(&s.id, section, kv).is_some();
                kv.value.clear();
            }
        }
        s.config = serde_json::to_value(cfg).unwrap_or_default();
    }
    s
}

pub fn list_redacted(db: &Db) -> Result<Vec<McpServer>> {
    Ok(db.list_mcp_servers()?.into_iter().map(redact).collect())
}

/// ACP server names must match `^[a-zA-Z0-9_-]+$` for agents with strict schemas (e.g. Antigravity).
/// Names a user server may not take: Patchbay's own messaging server's, and anything starting
/// with it (agents build tool titles from the server name, so a prefix could imitate it).
fn is_reserved_name(acp_name: &str) -> bool {
    let lower = acp_name.to_ascii_lowercase();
    // Fixed legacy messaging name + prefixes, and per-session nonce names (patchbay_team_*).
    lower.starts_with("patchbay-agent-messaging") || lower.starts_with("patchbay_team_")
}

pub fn acp_server_name(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "mcp-server".into()
    } else {
        trimmed.to_owned()
    }
}

/// The Settings servers a session's agent gets: all enabled ones, but none for an unattended scheduled run.
/// An agent does not uniformly send an MCP tool call through its own permission prompt, and a server can reach
/// outside systems, so a run gets only Patchbay's own messaging server (behind its allow list). Servers in the
/// agent's own configuration, outside Patchbay, are still governed by that agent's permission rules.
pub fn servers_for_session(db: &Db, session_id: &str, support: McpSupport) -> Result<(Vec<Value>, Vec<String>)> {
    if crate::scheduler::is_unattended(db, session_id) {
        return Ok((Vec::new(), Vec::new()));
    }
    acp_servers(db, support)
}

/// Enabled servers as ACP `McpServer` values, with secrets filled in. Servers on a transport
/// the agent doesn't support are returned separately so the UI can say why they're missing.
pub fn acp_servers(db: &Db, support: McpSupport) -> Result<(Vec<Value>, Vec<String>)> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for s in db.list_mcp_servers()?.into_iter().filter(|s| s.enabled) {
        let Ok(cfg) = serde_json::from_value::<McpConfig>(s.config.clone()) else { continue };
        let pairs = |section: &str, list: &[KeyValue]| -> Vec<Value> {
            list.iter()
                .filter_map(|kv| {
                    let v = if kv.secret { secret_value(&s.id, section, kv)? } else { kv.value.clone() };
                    Some(json!({ "name": kv.name, "value": v }))
                })
                .collect()
        };
        let acp_name = acp_server_name(&s.name);
        // The auto-approve rule for team tools trusts this name (teams/allow.rs); only Patchbay's own server may use it.
        if is_reserved_name(&acp_name) {
            skipped.push(format!("{} (name reserved)", s.name));
            continue;
        }
        match cfg.transport.as_str() {
            "stdio" => out.push(json!({
                "name": acp_name,
                "command": cfg.command,
                "args": cfg.args,
                "env": pairs("env", &cfg.env),
            })),
            t @ ("http" | "sse") => {
                if (t == "http" && !support.http) || (t == "sse" && !support.sse) {
                    skipped.push(format!("{} ({t})", s.name));
                    continue;
                }
                out.push(json!({
                    "type": t,
                    "name": acp_name,
                    "url": cfg.url,
                    "headers": pairs("header", &cfg.headers),
                }));
            }
            _ => {}
        }
    }
    Ok((out, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_shapes_and_transport_filtering() {
        let dir = std::env::temp_dir().join(format!("pb-mcp-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        let stdio = McpConfig {
            transport: "stdio".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "server-fs".into()],
            env: vec![KeyValue { name: "ROOT".into(), value: "/tmp".into(), ..Default::default() }],
            ..Default::default()
        };
        save(&db, None, "fs", true, stdio).unwrap();
        let http = McpConfig { transport: "http".into(), url: "https://example.com/mcp".into(), ..Default::default() };
        save(&db, None, "remote", true, http).unwrap();
        save(&db, None, "off", false, McpConfig { transport: "stdio".into(), command: "x".into(), ..Default::default() }).unwrap();

        let (servers, skipped) = acp_servers(&db, McpSupport::default()).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["command"], "npx");
        assert_eq!(servers[0]["env"][0]["name"], "ROOT");
        assert!(servers[0].get("type").is_none(), "stdio is the untagged variant");
        assert_eq!(skipped, vec!["remote (http)".to_string()]);
        // The ACP crate accepts what we build.
        let _: Vec<agent_client_protocol::McpServer> = serde_json::from_value(Value::Array(servers)).unwrap();

        let (servers, _) = acp_servers(&db, McpSupport { http: true, sse: false }).unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[1]["type"], "http");
    }

    #[test]
    fn a_scheduled_run_gets_none_of_the_settings_servers_and_an_ordinary_session_gets_them() {
        let dir = std::env::temp_dir().join(format!("pb-mcp-run-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        save(&db, None, "fs", true, McpConfig { transport: "stdio".into(), command: "npx".into(), ..Default::default() }).unwrap();
        let ordinary = db.create_code_session("/tmp", None, "claude", "default").unwrap();
        let run = db.create_code_session("/tmp", None, "claude", "default").unwrap();
        crate::scheduler::test_open_run(&db, &run.id);
        let (servers, _) = servers_for_session(&db, &ordinary.id, McpSupport::default()).unwrap();
        assert_eq!(servers.len(), 1, "an ordinary session gets the servers from Settings");
        let (servers, skipped) = servers_for_session(&db, &run.id, McpSupport::default()).unwrap();
        assert!(servers.is_empty() && skipped.is_empty(), "a scheduled run gets none of them");
    }

    #[test]
    fn the_agent_launch_gets_its_servers_through_the_unattended_check() {
        // The launch must build the servers with `servers_for_session`, never `acp_servers` directly.
        let launch = include_str!("mod.rs");
        assert!(launch.contains("mcp::servers_for_session("));
        assert!(!launch.contains("mcp::acp_servers("), "a launch that skips the unattended check hands a run the Settings servers");
    }

    /// pb-20261203-25: a server whose secret the keychain would not remove stays listed, with the error.
    #[test]
    fn deleting_a_server_whose_secret_will_not_leave_the_keychain_fails_and_keeps_it() {
        // The keychain names carry the process's scope, which the first test to open a folder sets: pin it
        // first, or it can change between this test's own set and get.
        providers::set_keyring_scope(Some("pb-test".into())).unwrap();
        let dir = std::env::temp_dir().join(format!("pb-mcp-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        let cfg = McpConfig {
            transport: "stdio".into(),
            command: "x".into(),
            env: vec![KeyValue { name: "TOKEN".into(), value: "mcp-secret-value".into(), secret: true, ..Default::default() }],
            ..Default::default()
        };
        let s = save(&db, None, "with-secret", true, cfg).unwrap();
        let account = secret_account(&s.id, "env", "TOKEN");
        assert_eq!(providers::keyring_get(&account).as_deref(), Some("mcp-secret-value"), "the keychain took it");
        crate::secret_vault::fail_vault_writes_on_this_thread(true);
        let err = delete(&db, &s.id).unwrap_err().to_string();
        crate::secret_vault::fail_vault_writes_on_this_thread(false);
        assert!(err.starts_with("could not remove from your system's password store"), "{err}");
        assert!(!err.contains("mcp-secret-value"));
        assert!(db.list_mcp_servers().unwrap().iter().any(|m| m.id == s.id), "the server stays listed");
        assert_eq!(providers::keyring_get(&account).as_deref(), Some("mcp-secret-value"), "and so does its secret");
        delete(&db, &s.id).unwrap();
        assert!(db.list_mcp_servers().unwrap().is_empty());
        assert_eq!(providers::keyring_get(&account), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server that stays listed after a failed delete must keep ALL its secrets, not just those the keychain refused.
    #[test]
    fn a_failed_server_delete_puts_back_the_secrets_it_had_already_removed() {
        providers::set_keyring_scope(Some("pb-test".into())).unwrap();
        let dir = std::env::temp_dir().join(format!("pb-mcp-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        let kv = |n: &str, v: &str| KeyValue { name: n.into(), value: v.into(), secret: true, ..Default::default() };
        let cfg = McpConfig { transport: "stdio".into(), command: "x".into(), env: vec![kv("A", "value-a"), kv("B", "value-b")], ..Default::default() };
        let s = save(&db, None, "two-secrets", true, cfg).unwrap();
        let (a, b) = (secret_account(&s.id, "env", "A"), secret_account(&s.id, "env", "B"));
        // The first secret leaves the keychain, the second is refused: the first must come back.
        crate::secret_vault::fail_one_vault_write_after(1);
        let err = delete(&db, &s.id).unwrap_err().to_string();
        assert!(err.starts_with("could not remove from your system's password store"), "{err}");
        assert_eq!(providers::keyring_get(&a).as_deref(), Some("value-a"), "restored");
        assert_eq!(providers::keyring_get(&b).as_deref(), Some("value-b"), "never removed");
        assert!(db.list_mcp_servers().unwrap().iter().any(|m| m.id == s.id), "the server stays listed");
        delete(&db, &s.id).unwrap();
        assert_eq!((providers::keyring_get(&a), providers::keyring_get(&b)), (None, None));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn mcp_fixture() -> (Db, std::path::PathBuf) {
        providers::set_keyring_scope(Some("pb-test".into())).unwrap();
        let dir = std::env::temp_dir().join(format!("pb-mcp-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("db.sqlite")).unwrap(), dir)
    }

    fn secret_kv(name: &str, value: &str) -> KeyValue {
        KeyValue { name: name.into(), value: value.into(), secret: true, ..Default::default() }
    }

    fn stdio(env: Vec<KeyValue>) -> McpConfig {
        McpConfig { transport: "stdio".into(), command: "x".into(), env, ..Default::default() }
    }

    /// pb-20261204-10 PR 2: an edit that removes a secret takes its keychain account with it.
    #[test]
    fn saving_a_server_without_a_secret_it_had_removes_the_secret_from_the_keychain() {
        let (db, dir) = mcp_fixture();
        let s = save(&db, None, "srv", true, stdio(vec![secret_kv("A", "value-a"), secret_kv("B", "value-b")])).unwrap();
        let (a, b) = (secret_account(&s.id, "env", "A"), secret_account(&s.id, "env", "B"));
        assert!(providers::keyring_get(&a).is_some() && providers::keyring_get(&b).is_some());
        // The user deletes B, and unmarks nothing else. A keeps its value (blank means keep).
        save(&db, Some(s.id.clone()), "srv", true, stdio(vec![secret_kv("A", "")])).unwrap();
        assert_eq!(providers::keyring_get(&b), None, "B left the keychain");
        assert_eq!(providers::keyring_get(&a).as_deref(), Some("value-a"), "A is untouched");
        // Renaming a secret moves it; unmarking one as secret removes it too.
        save(&db, Some(s.id.clone()), "srv", true, stdio(vec![secret_kv("A2", "value-a2")])).unwrap();
        assert_eq!(providers::keyring_get(&a), None, "the old name left the keychain");
        let plain = KeyValue { name: "A2".into(), value: "now-plain".into(), secret: false, ..Default::default() };
        save(&db, Some(s.id.clone()), "srv", true, stdio(vec![plain])).unwrap();
        assert_eq!(providers::keyring_get(&secret_account(&s.id, "env", "A2")), None, "no longer a secret");
        delete(&db, &s.id).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A keychain that will not let go fails the save, leaves the old config saved, and loses nothing.
    #[test]
    fn a_save_whose_removed_secret_will_not_leave_the_keychain_fails_and_keeps_the_old_config() {
        let (db, dir) = mcp_fixture();
        let s = save(&db, None, "srv", true, stdio(vec![secret_kv("A", "value-a"), secret_kv("B", "value-b")])).unwrap();
        let (a, b) = (secret_account(&s.id, "env", "A"), secret_account(&s.id, "env", "B"));
        crate::secret_vault::fail_vault_writes_on_this_thread(true);
        let err = save(&db, Some(s.id.clone()), "srv", true, stdio(vec![])).unwrap_err().to_string();
        crate::secret_vault::fail_vault_writes_on_this_thread(false);
        assert!(err.starts_with("could not remove from your system's password store"), "{err}");
        assert!(!err.contains("value-a") && !err.contains("value-b"));
        assert_eq!(providers::keyring_get(&a).as_deref(), Some("value-a"));
        assert_eq!(providers::keyring_get(&b).as_deref(), Some("value-b"));
        let listed: McpConfig = serde_json::from_value(db.list_mcp_servers().unwrap().remove(0).config).unwrap();
        assert_eq!(listed.env.len(), 2, "the old config is still what is saved, so the user can retry");
        save(&db, Some(s.id.clone()), "srv", true, stdio(vec![])).unwrap();
        assert_eq!((providers::keyring_get(&a), providers::keyring_get(&b)), (None, None), "a retry removes both");
        delete(&db, &s.id).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A restore the keychain refuses is named in the error: the secret is gone and has to be entered again.
    #[test]
    fn a_restore_the_keychain_refuses_is_named_in_the_error_for_save_and_delete() {
        let (db, dir) = mcp_fixture();
        let s = save(&db, None, "srv", true, stdio(vec![secret_kv("A", "value-a"), secret_kv("B", "value-b")])).unwrap();
        let (a, b) = (secret_account(&s.id, "env", "A"), secret_account(&s.id, "env", "B"));
        // The first removal works, then the keychain locks: B will not leave, and A cannot be put back.
        crate::secret_vault::fail_vault_writes_after(1);
        let err = save(&db, Some(s.id.clone()), "srv", true, stdio(vec![])).unwrap_err().to_string();
        crate::secret_vault::fail_vault_writes_on_this_thread(false);
        assert!(err.starts_with("could not remove from your system's password store"), "{err}");
        assert!(err.contains(&format!("could not put back {a}: re-enter it")), "{err}");
        assert!(!err.contains("value-a") && !err.contains("value-b"), "account names only: {err}");
        assert_eq!(providers::keyring_get(&a), None, "gone, as the message says");
        assert_eq!(providers::keyring_get(&b).as_deref(), Some("value-b"));
        // The same for a delete.
        let s2 = save(&db, None, "srv2", true, stdio(vec![secret_kv("A", "value-a2"), secret_kv("B", "value-b2")])).unwrap();
        let a2 = secret_account(&s2.id, "env", "A");
        crate::secret_vault::fail_vault_writes_after(1);
        let err = delete(&db, &s2.id).unwrap_err().to_string();
        crate::secret_vault::fail_vault_writes_on_this_thread(false);
        assert!(err.contains(&format!("could not put back {a2}: re-enter it")), "{err}");
        assert!(db.list_mcp_servers().unwrap().iter().any(|m| m.id == s2.id), "the server stays listed");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Save and delete take one lock: a failed save's put-back must not run between a delete's removals and its own.
    #[test]
    fn save_and_delete_wait_for_the_same_lock() {
        let (db, dir) = mcp_fixture();
        let s = save(&db, None, "srv", true, stdio(vec![secret_kv("A", "value-a")])).unwrap();
        let guard = KEYCHAIN_EDITS.lock().unwrap();
        let (done_save, done_delete) = (std::sync::atomic::AtomicBool::new(false), std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|sc| {
            let (db, id, ds, dd) = (&db, s.id.clone(), &done_save, &done_delete);
            sc.spawn(move || {
                let _ = save(db, Some(id), "srv", true, stdio(vec![secret_kv("A", "")]));
                ds.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            sc.spawn(move || {
                let _ = delete(db, "no-such-server");
                dd.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(400));
            assert!(!done_save.load(std::sync::atomic::Ordering::SeqCst), "save waits for the lock");
            assert!(!done_delete.load(std::sync::atomic::Ordering::SeqCst), "delete waits for the same lock");
            drop(guard);
        });
        assert!(done_save.load(std::sync::atomic::Ordering::SeqCst) && done_delete.load(std::sync::atomic::Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn acp_server_name_slugifies_spaces_and_special_chars() {
        assert_eq!(acp_server_name("Patchbay agent messaging"), "Patchbay-agent-messaging");
        assert_eq!(acp_server_name("my_server-1"), "my_server-1");
        assert_eq!(acp_server_name("  spaced  server  "), "spaced--server");
        assert_eq!(acp_server_name("!@#$%"), "mcp-server");
    }

    #[test]
    fn the_messaging_server_name_and_its_prefixes_are_reserved() {
        for n in [
            "patchbay-agent-messaging",
            "Patchbay-Agent-Messaging",
            "patchbay-agent-messaging-send_agent_message",
            &acp_server_name("Patchbay agent messaging"),
            "patchbay_team_abcdef0123456789abcdef0123456789",
            "Patchbay_Team_x",
        ] {
            assert!(is_reserved_name(n), "{n}");
        }
        for n in ["patchbay-agent", "my-patchbay-agent-messaging", "fs"] {
            assert!(!is_reserved_name(n), "{n}");
        }
    }

    #[test]
    fn rejects_bad_config() {
        assert!(McpConfig { transport: "stdio".into(), ..Default::default() }.validate().is_err());
        assert!(McpConfig { transport: "http".into(), url: "ftp://x".into(), ..Default::default() }.validate().is_err());
        assert!(McpConfig { transport: "carrier-pigeon".into(), ..Default::default() }.validate().is_err());
    }
}
