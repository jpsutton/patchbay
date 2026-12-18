//! Provider API keys and MCP secrets, synced sealed under the mesh data key.
//!
//! Locally a secret lives in the OS keyring (account = provider id, or `mcp:<server>:<section>:<name>`).
//! `reseal` copies each one into `mesh_secrets` as XChaCha20-Poly1305 ciphertext; `install` puts a
//! received one back into this node's keyring.

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::keys::KeyStore;
use crate::db::Db;

#[derive(Clone)]
pub struct DataKey {
    pub generation: u32,
    pub key: [u8; 32],
}

impl DataKey {
    pub fn encode(&self) -> String {
        format!("{}:{}", self.generation, hex::encode(self.key))
    }

    pub fn decode(s: &str) -> Option<Self> {
        let (g, k) = s.split_once(':')?;
        Some(Self { generation: g.parse().ok()?, key: super::keys::hex32(k).ok()? })
    }

    /// Orders competing keys: a higher generation wins, ties go to the larger key.
    pub fn rank(&self) -> (u32, [u8; 32]) {
        (self.generation, self.key)
    }

    fn digest(&self, account: &str, value: &str) -> String {
        let mut h = Sha256::new();
        h.update(self.key);
        h.update(account.as_bytes());
        h.update([0]);
        h.update(value.as_bytes());
        hex::encode(h.finalize())
    }
}

/// Every secret this node has, by keyring account.
pub fn local_secrets(db: &Db, keys: &dyn KeyStore) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (p, inline) in db.list_providers()? {
        if let Some(k) = inline.filter(|k| !k.is_empty()).or_else(|| keys.get(&p.id)) {
            out.insert(p.id.clone(), k);
        }
    }
    for s in db.list_mcp_servers()? {
        let cfg: crate::code::mcp::McpConfig = serde_json::from_value(s.config.clone()).unwrap_or_default();
        for (section, list) in [("env", &cfg.env), ("headers", &cfg.headers)] {
            for kv in list.iter().filter(|kv| kv.secret) {
                let account = crate::code::mcp::secret_account(&s.id, section, &kv.name);
                let v = if kv.value.is_empty() { keys.get(&account) } else { Some(kv.value.clone()) };
                if let Some(v) = v.filter(|v| !v.is_empty()) {
                    out.insert(account, v);
                }
            }
        }
    }
    Ok(out)
}

fn seal(dk: &DataKey, account: &str, value: &str) -> Result<(String, String)> {
    let cipher = XChaCha20Poly1305::new((&dk.key).into());
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), chacha20poly1305::aead::Payload { msg: value.as_bytes(), aad: account.as_bytes() })
        .map_err(|_| anyhow!("encrypt failed"))?;
    Ok((hex::encode(nonce), hex::encode(ct)))
}

fn open(dk: &DataKey, account: &str, nonce: &str, ct: &str) -> Option<String> {
    let cipher = XChaCha20Poly1305::new((&dk.key).into());
    let nonce = hex::decode(nonce).ok()?;
    if nonce.len() != 24 {
        return None;
    }
    let plain = cipher
        .decrypt(XNonce::from_slice(&nonce), chacha20poly1305::aead::Payload { msg: &hex::decode(ct).ok()?, aad: account.as_bytes() })
        .ok()?;
    String::from_utf8(plain).ok()
}

/// The digest of a removal marker: not hex, so no real digest can equal it. A row with an empty
/// nonce and ciphertext is a marker ONLY with this digest; any other empty row is malformed and ignored.
pub const REMOVED: &str = "removed";

struct Row {
    generation: u32,
    digest: String,
    /// A removal marker (see [`REMOVED`]).
    marker: bool,
}

fn rows(db: &Db) -> Result<HashMap<String, Row>> {
    db.with_conn(|c| {
        let mut stmt = c.prepare("SELECT account, gen, digest, nonce, ct FROM mesh_secrets")?;
        let rows = stmt.query_map([], |r| {
            let (digest, nonce, ct): (String, String, String) = (r.get(2)?, r.get(3)?, r.get(4)?);
            let marker = nonce.is_empty() && ct.is_empty() && digest == REMOVED;
            Ok((r.get::<_, String>(0)?, Row { generation: r.get(1)?, digest, marker }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Local, never synced: a removal marker for `account` was applied or written HERE and no key has been
/// typed here since. While it is set `reseal` never seals a local value over the marker, so a stale key
/// whose delete failed cannot come back; a key the user writes afterwards clears it ([`note_local_write`]).
fn pending_key(account: &str) -> String {
    format!("mesh.secret_removed.{account}")
}

/// `reseal` fails closed on a read error (counts as pending): a stale key is never sealed over a marker.
fn pending(db: &Db, account: &str) -> bool {
    pending_checked(db, account).unwrap_or(true)
}

/// Local, never synced: WHICH marker (its clock) was last honoured here. `install_all` (join, data-key adoption)
/// re-reads every row; an old marker must not delete a key typed after it, but a NEWER marker (new clock) must
/// still be applied, even if an earlier one was honoured.
fn applied_key(account: &str) -> String {
    format!("mesh.secret_marker_applied.{account}")
}

/// The clock of the marker now in `account`'s row (its digest cell is rewritten by every removal).
fn marker_token(db: &Db, account: &str) -> Option<String> {
    db.with_conn(|c| {
        c.query_row(
            "SELECT hlc || ':' || origin FROM sync_clock WHERE tbl = 'mesh_secrets' AND pk = ?1 AND col = 'digest'",
            [account],
            |r| r.get::<_, String>(0),
        )
        .optional()
    })
    .ok()
    .flatten()
}

fn marker_applied(db: &Db, account: &str, token: &Option<String>) -> bool {
    token.is_some() && db.get_setting(&applied_key(account)).ok().flatten() == *token
}

fn set_applied(db: &Db, account: &str, token: Option<&str>) -> Result<()> {
    db.set_setting(&applied_key(account), token.unwrap_or(""))
}

fn pending_checked(db: &Db, account: &str) -> Result<bool> {
    Ok(db.get_setting(&pending_key(account))?.as_deref() == Some("1"))
}

fn set_pending(db: &Db, account: &str, on: bool) -> Result<()> {
    db.set_setting(&pending_key(account), if on { "1" } else { "" })
}

/// The user stored a new key for `account` on this computer: it may now replace a removal marker.
/// An error is the caller's to show: a flag that stays set means the new key does not sync, and a retry of the
/// removal may delete it again.
pub fn note_local_write(db: &Db, account: &str) -> Result<()> {
    set_pending(db, account, false)
}

/// Is there a synced secret (a real row, not a marker) for `account`?
pub fn has_synced_secret(db: &Db, account: &str) -> Result<bool> {
    Ok(rows(db)?.get(account).is_some_and(|r| !r.marker))
}

/// The user removed `account`'s key: replace its row with a removal marker. It is an ordinary cell
/// write, so a later re-add overwrites it (last writer wins) and the new key syncs. Unsigned: the row
/// only travels between members of the mesh, who can already overwrite any secret row.
pub fn write_marker(db: &Db, account: &str, generation: u32) -> Result<()> {
    set_pending(db, account, true)?;
    if rows(db)?.get(account).is_some_and(|r| r.marker) {
        // Already one, and this is a NEW removal: give every cell a newer clock, or a key another member
        // typed after the first marker (not yet seen here) would win over this later removal. Changed in
        // one transaction so no half-written row is ever visible to sync.
        db.with_conn(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("UPDATE mesh_secrets SET gen = ?2, nonce = 'x', ct = 'x', digest = 'x' WHERE account = ?1", params![account, generation])?;
            tx.execute("UPDATE mesh_secrets SET gen = ?2, nonce = '', ct = '', digest = ?3 WHERE account = ?1", params![account, generation, REMOVED])?;
            tx.commit()
        })?;
        return set_applied(db, account, marker_token(db, account).as_deref()); // our own removal: honoured here already
    }
    db.with_conn(|c| {
        c.execute(
            "INSERT INTO mesh_secrets (account, gen, nonce, ct, digest) VALUES (?1, ?2, '', '', ?3)
             ON CONFLICT(account) DO UPDATE SET gen = ?2, nonce = '', ct = '', digest = ?3",
            params![account, generation, REMOVED],
        )
    })?;
    set_applied(db, account, marker_token(db, account).as_deref()) // our own removal: honoured here already
}

/// Honour a marker here: delete the local key (checked) and the provider's inline copy. On a failed delete
/// the marker stays pending and is retried; only the account name is logged.
fn apply_marker(db: &Db, keys: &dyn KeyStore, account: &str) -> bool {
    // Recorded FIRST and checked: if it cannot be recorded nothing is deleted, and the next retry starts over
    // (otherwise a later `install_all` could not tell this marker was already honoured).
    if let Err(e) = set_applied(db, account, marker_token(db, account).as_deref()) {
        tracing::warn!(account, "mesh: could not record that a removal marker was applied; will retry: {e:#}");
        return false;
    }
    if let Err(e) = set_pending(db, account, true) {
        // Without the flag a failed delete could not be retried and reseal could seal the stale key over the
        // marker: undo the record so the whole application starts over next time.
        tracing::warn!(account, "mesh: could not record a secret removal marker state; will retry: {e:#}");
        let _ = set_applied(db, account, None);
        return false;
    }
    if keys.delete_checked(account).is_err() {
        tracing::warn!(account, "mesh: could not remove a key the mesh removed; will retry");
        return false;
    }
    // Part of applying the marker: a provider that keeps its database copy keeps using the removed key.
    if let Err(e) = db.clear_inline_key(account) {
        tracing::warn!(account, "mesh: could not clear a removed key's database copy; will retry: {e:#}");
        return false;
    }
    true
}

/// Does the provider `account` still hold a key in the database (the no-keyring fallback)?
fn has_inline_key(db: &Db, account: &str) -> bool {
    db.get_provider(account).ok().flatten().is_some_and(|(_, inline)| inline.is_some_and(|k| !k.is_empty()))
}

/// Try again every marker whose local key is still there.
pub fn retry_markers(db: &Db, keys: &dyn KeyStore) -> Result<()> {
    for (account, row) in rows(db)? {
        if !row.marker {
            continue;
        }
        // A marker never applied here (or whose clock is newer than the one applied) is applied now, key or no key:
        // that does not need the data key, so a removal received before it is adopted still counts.
        let token = marker_token(db, &account);
        if token.is_none() {
            continue; // no clock to tell this marker by: never guess, never delete
        }
        if !marker_applied(db, &account, &token) {
            apply_marker(db, keys, &account);
            continue;
        }
        // Applied, but its delete failed: a read error skips this round instead of deleting; deleting is only
        // right when the flag is known to be set.
        if pending_checked(db, &account).unwrap_or(false) && (keys.get(&account).is_some() || has_inline_key(db, &account)) {
            apply_marker(db, keys, &account);
        }
    }
    Ok(())
}

/// Bring `mesh_secrets` in line with this node's local secrets: seal new or changed ones (and
/// everything under a new data key), drop ones whose owner is gone.
pub fn reseal(db: &Db, keys: &dyn KeyStore, dk: &DataKey) -> Result<()> {
    let local = local_secrets(db, keys)?;
    let stored = rows(db)?;
    for (account, value) in &local {
        let digest = dk.digest(account, value);
        if stored.get(account).is_some_and(|r| r.generation == dk.generation && r.digest == digest) {
            continue;
        }
        // A removal marker stands until the user writes a key here after it (a stale local key whose
        // delete failed must not resurrect the secret mesh-wide).
        if stored.get(account).is_some_and(|r| r.marker) && pending(db, account) {
            continue;
        }
        let (nonce, ct) = seal(dk, account, value)?;
        db.with_conn(|c| {
            c.execute(
                "INSERT INTO mesh_secrets (account, gen, nonce, ct, digest) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(account) DO UPDATE SET gen = ?2, nonce = ?3, ct = ?4, digest = ?5",
                params![account, dk.generation, nonce, ct, digest],
            )
        })?;
    }
    // A secret is dropped only once its owner (provider or MCP server) is gone everywhere here.
    let providers: Vec<String> = db.list_providers()?.into_iter().map(|(p, _)| p.id).collect();
    let servers: Vec<String> = db.list_mcp_servers()?.into_iter().map(|s| s.id).collect();
    for account in stored.keys() {
        let owner_exists = match account.strip_prefix("mcp:") {
            Some(rest) => servers.iter().any(|s| rest.starts_with(&format!("{s}:"))),
            None => providers.contains(account),
        };
        if !owner_exists {
            db.with_conn(|c| c.execute("DELETE FROM mesh_secrets WHERE account = ?1", [account]))?;
        }
    }
    retry_markers(db, keys)
}

/// Put a received secret into the local keyring. Returns false when it can't be read yet (sealed
/// under a data key this node doesn't have).
pub fn install(db: &Db, keys: &dyn KeyStore, dk: &DataKey, account: &str) -> Result<bool> {
    let row: Option<(String, String, String)> = db.with_conn(|c| {
        c.query_row("SELECT nonce, ct, digest FROM mesh_secrets WHERE account = ?1", [account], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()
    })?;
    let Some((nonce, ct, digest)) = row else {
        // The mesh dropped this secret (its owner is gone): a keychain that will not let go is an error, never a
        // silent success that leaves a removed key at rest.
        keys.delete_checked(account).map_err(|e| anyhow!("could not remove a key the mesh removed ({account}): {e}"))?;
        return Ok(true);
    };
    if nonce.is_empty() && ct.is_empty() && digest == REMOVED {
        // A marker honoured already is not applied again: a key typed after it (whose reseal has not landed yet)
        // must survive a re-read of every row. A failed delete is retried by `retry_markers`.
        if !marker_applied(db, account, &marker_token(db, account)) {
            apply_marker(db, keys, account);
        }
        return Ok(true);
    }
    // Any other empty row is malformed: never read as a key, never a reason to delete one.
    let Some(value) = open(dk, account, &nonce, &ct) else { return Ok(false) };
    if let Err(e) = set_pending(db, account, false) {
        // Stays set: fail closed, the next local key write clears it.
        tracing::warn!(account, "mesh: could not record a secret removal marker state: {e:#}");
    } // a real key again (a re-add after a removal)
    let _ = set_applied(db, account, None); // best effort: a newer marker has a new clock and is applied anyway
    if keys.get(account).as_deref() == Some(value.as_str()) {
        return Ok(true);
    }
    if !keys.set(account, &value) {
        let is_provider = db.list_providers()?.iter().any(|(p, _)| p.id == account);
        if is_provider {
            // Same fallback as a key typed into Settings on a machine without a keyring.
            db.with_conn(|c| c.execute("UPDATE providers SET inline_key = ?2 WHERE id = ?1", params![account, value]))?;
        } else {
            tracing::warn!(account, "no keyring available; synced MCP secret not stored");
        }
    }
    Ok(true)
}

/// Providers a sync deleted: their keychain entries (the API key and the extra headers) must not stay behind
/// at rest on this computer. A provider that is still there, or whose state cannot be read, loses nothing.
/// Returns each account whose delete failed, with the keychain's reason (never a secret).
pub fn drop_removed_providers(db: &Db, keys: &dyn KeyStore, rows: &[(String, String)]) -> Vec<(String, String)> {
    let mut failed = Vec::new();
    for (_, id) in rows.iter().filter(|(table, _)| table == "providers") {
        if !matches!(db.get_provider(id), Ok(None)) {
            continue;
        }
        for account in [id.clone(), crate::providers::extras_account(id)] {
            if let Err(e) = keys.delete_checked(&account) {
                failed.push((account, e));
            }
        }
    }
    failed
}

/// Install every synced secret (after joining, or after receiving a newer data key).
pub fn install_all(db: &Db, keys: &dyn KeyStore, dk: &DataKey) -> Result<()> {
    for account in rows(db)?.into_keys() {
        install(db, keys, dk, &account)?;
    }
    Ok(())
}

/// An MCP config as it goes to peers: inline secret values (stored inline only when there is no
/// keyring) are blanked, since secrets travel sealed in `mesh_secrets` instead.
pub fn redact_mcp_config(v: &serde_json::Value) -> serde_json::Value {
    let Some(s) = v.as_str() else { return v.clone() };
    let Ok(mut cfg) = serde_json::from_str::<serde_json::Value>(s) else { return v.clone() };
    for section in ["env", "headers"] {
        if let Some(list) = cfg.get_mut(section).and_then(|l| l.as_array_mut()) {
            for kv in list {
                if kv["secret"].as_bool() == Some(true) {
                    kv["value"] = serde_json::Value::String(String::new());
                }
            }
        }
    }
    serde_json::Value::String(cfg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::keys::{MemKeyStore, random32};

    #[test]
    fn seal_and_open_round_trip() {
        let dk = DataKey { generation: 1, key: random32() };
        let (n, ct) = seal(&dk, "acct", "sk-123").unwrap();
        assert_eq!(open(&dk, "acct", &n, &ct).as_deref(), Some("sk-123"));
        assert_eq!(open(&dk, "other", &n, &ct), None, "bound to its account");
        let other = DataKey { generation: 2, key: random32() };
        assert_eq!(open(&other, "acct", &n, &ct), None);
    }

    #[test]
    fn provider_key_moves_between_nodes() {
        let (dir_a, dir_b) = (crate::test_support::TestDir::new("pb", "sec-a"), crate::test_support::TestDir::new("pb", "sec-b"));
        let (a, b) = (Db::open(&dir_a.join("db.sqlite")).unwrap(), Db::open(&dir_b.join("db.sqlite")).unwrap());
        let (ka, kb) = (MemKeyStore::default(), MemKeyStore::default());
        let dk = DataKey { generation: 1, key: random32() };
        let p = crate::db::Provider {
            id: "prov1".into(),
            name: "P".into(),
            kind: crate::db::ProviderKind::OpenaiChat,
            base_url: "http://x".into(),
            has_key: false,
            auth_mode: Default::default(),
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        a.upsert_provider(&p, None).unwrap();
        ka.set("prov1", "sk-secret");
        reseal(&a, &ka, &dk).unwrap();
        let ops = a.with_conn(|c| super::super::sync::ops_since(c, &Default::default(), 1000)).unwrap().ops;
        assert!(!serde_json::to_string(&ops).unwrap().contains("sk-secret"));
        b.with_conn(|c| super::super::sync::apply(c, &ops, &())).unwrap();
        install_all(&b, &kb, &dk).unwrap();
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-secret"));
        // Unchanged secrets aren't rewritten.
        let before = a.with_conn(|c| super::super::sync::version_vector(c)).unwrap();
        reseal(&a, &ka, &dk).unwrap();
        assert_eq!(a.with_conn(|c| super::super::sync::version_vector(c)).unwrap(), before);
    }

    // ---- pb-20261204-10: removal markers ----

    fn temp_db(n: &str) -> crate::test_support::InDir<Db> {
        let d = crate::test_support::TestDir::new("pb", &format!("sec-{n}"));
        crate::test_support::InDir(Db::open(&d.join("db.sqlite")).unwrap(), d)
    }

    fn provider(db: &Db, id: &str) {
        let p = crate::db::Provider {
            id: id.into(),
            name: "P".into(),
            kind: crate::db::ProviderKind::OpenaiChat,
            base_url: "http://x".into(),
            has_key: false,
            auth_mode: Default::default(),
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        db.upsert_provider(&p, None).unwrap();
    }

    fn ship(from: &Db, to: &Db) {
        let ops = from.with_conn(|c| super::super::sync::ops_since(c, &Default::default(), 1000)).unwrap().ops;
        to.with_conn(|c| super::super::sync::apply(c, &ops, &())).unwrap();
    }

    /// A key store whose delete can be made to fail, like a locked keychain.
    #[derive(Default)]
    struct Stuck {
        inner: MemKeyStore,
        stuck: std::sync::atomic::AtomicBool,
        sets: std::sync::atomic::AtomicUsize,
    }

    impl KeyStore for Stuck {
        fn get(&self, a: &str) -> Option<String> {
            self.inner.get(a)
        }
        fn set(&self, a: &str, v: &str) -> bool {
            self.sets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.set(a, v)
        }
        fn delete(&self, a: &str) {
            if !self.stuck.load(std::sync::atomic::Ordering::SeqCst) {
                self.inner.delete(a);
            }
        }
        fn delete_checked(&self, a: &str) -> Result<(), String> {
            if self.stuck.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("locked".into());
            }
            self.inner.delete(a);
            Ok(())
        }
    }

    fn row(db: &Db, account: &str) -> Option<(String, String, String)> {
        db.with_conn(|c| {
            c.query_row("SELECT nonce, ct, digest FROM mesh_secrets WHERE account = ?1", [account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()
        })
        .unwrap()
    }

    #[test]
    fn a_removal_marker_deletes_the_key_on_the_peer_stays_deleted_and_a_re_add_syncs_back() {
        let (a, b) = (temp_db("ma"), temp_db("mb"));
        let (ka, kb) = (MemKeyStore::default(), MemKeyStore::default());
        let dk = DataKey { generation: 1, key: random32() };
        provider(&a, "prov1");
        ka.set("prov1", "sk-1");
        reseal(&a, &ka, &dk).unwrap();
        ship(&a, &b);
        install_all(&b, &kb, &dk).unwrap();
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-1"));
        // The user removes it on A.
        ka.delete("prov1");
        write_marker(&a, "prov1", dk.generation).unwrap();
        reseal(&a, &ka, &dk).unwrap();
        assert_eq!(row(&a, "prov1"), Some((String::new(), String::new(), REMOVED.into())));
        ship(&a, &b);
        install(&b, &kb, &dk, "prov1").unwrap();
        assert_eq!(kb.get("prov1"), None, "the peer's key is gone");
        // B restarts: reseal and install_all bring nothing back, on either side.
        reseal(&b, &kb, &dk).unwrap();
        install_all(&b, &kb, &dk).unwrap();
        ship(&b, &a);
        install_all(&a, &ka, &dk).unwrap();
        assert_eq!((kb.get("prov1"), ka.get("prov1")), (None, None), "not resurrected");
        // The user types a new key on B: it replaces the marker and reaches A.
        kb.set("prov1", "sk-2");
        note_local_write(&b, "prov1").unwrap();
        reseal(&b, &kb, &dk).unwrap();
        assert_ne!(row(&b, "prov1").unwrap().2, REMOVED);
        ship(&b, &a);
        install_all(&a, &ka, &dk).unwrap();
        assert_eq!(ka.get("prov1").as_deref(), Some("sk-2"), "a re-add after a removal syncs");
    }

    #[test]
    fn a_stale_key_whose_delete_failed_is_never_sealed_over_the_marker() {
        let (a, b) = (temp_db("sa"), temp_db("sb"));
        let (ka, kb) = (MemKeyStore::default(), Stuck::default());
        let dk = DataKey { generation: 1, key: random32() };
        provider(&a, "prov1");
        ka.set("prov1", "sk-1");
        reseal(&a, &ka, &dk).unwrap();
        ship(&a, &b);
        install_all(&b, &kb, &dk).unwrap();
        ka.delete("prov1");
        write_marker(&a, "prov1", 1).unwrap();
        ship(&a, &b);
        kb.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
        install(&b, &kb, &dk, "prov1").unwrap();
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-1"), "the delete failed: the stale key is still here");
        // Value differs from the marker's digest, yet reseal must not seal it over the marker.
        reseal(&b, &kb, &dk).unwrap();
        assert_eq!(row(&b, "prov1").unwrap().2, REMOVED, "the marker stands");
        // The keychain lets go: the next retry deletes it.
        kb.stuck.store(false, std::sync::atomic::Ordering::SeqCst);
        retry_markers(&b, &kb).unwrap();
        assert_eq!(kb.get("prov1"), None);
        // A value that appears without a local write since the marker (a stale copy) never wins: it is
        // not sealed, and the next retry removes it again.
        kb.set("prov1", "sk-stale");
        reseal(&b, &kb, &dk).unwrap();
        assert_eq!(row(&b, "prov1").unwrap().2, REMOVED, "no local write since: the marker stands");
        assert_eq!(kb.get("prov1"), None, "and the stale copy is removed again");
        // Only a key written here after the marker may replace it.
        kb.set("prov1", "sk-new");
        note_local_write(&b, "prov1").unwrap();
        reseal(&b, &kb, &dk).unwrap();
        assert_ne!(row(&b, "prov1").unwrap().2, REMOVED);
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-new"));
    }

    #[test]
    fn only_the_exact_marker_is_a_marker_and_it_never_installs_a_key() {
        let b = temp_db("ob");
        let kb = Stuck::default();
        let dk = DataKey { generation: 1, key: random32() };
        provider(&b, "prov1");
        kb.set("prov1", "sk-keep");
        let sets_before = kb.sets.load(std::sync::atomic::Ordering::SeqCst);
        // Empty nonce and ciphertext with any other digest: malformed, ignored, the key stays.
        for digest in ["", "abc123", "REMOVED", "removed "] {
            b.with_conn(|c| {
                c.execute("INSERT OR REPLACE INTO mesh_secrets (account, gen, nonce, ct, digest) VALUES ('prov1', 1, '', '', ?1)", [digest])
            })
            .unwrap();
            assert!(!install(&b, &kb, &dk, "prov1").unwrap(), "malformed row {digest:?}");
            assert_eq!(kb.get("prov1").as_deref(), Some("sk-keep"), "never deletes on {digest:?}");
        }
        // The real marker deletes, and installing it never writes a key (nothing like \"removed\" as a key).
        b.with_conn(|c| c.execute("UPDATE mesh_secrets SET digest = ?1", [REMOVED])).unwrap();
        assert!(install(&b, &kb, &dk, "prov1").unwrap());
        assert_eq!(kb.get("prov1"), None);
        assert_eq!(kb.sets.load(std::sync::atomic::Ordering::SeqCst), sets_before, "a marker writes no key");
        assert_eq!(open(&dk, "prov1", "", ""), None, "an empty row never decrypts to a key");
    }

    #[test]
    fn a_data_key_rotation_keeps_the_marker_and_its_clock() {
        let a = temp_db("ra");
        let ka = MemKeyStore::default();
        let dk1 = DataKey { generation: 1, key: random32() };
        provider(&a, "prov1");
        provider(&a, "prov2");
        ka.set("prov2", "sk-2");
        reseal(&a, &ka, &dk1).unwrap();
        write_marker(&a, "prov1", 1).unwrap();
        let clock = |db: &Db| {
            db.with_conn(|c| c.query_row("SELECT group_concat(hlc) FROM sync_clock WHERE tbl = 'mesh_secrets' AND pk = 'prov1'", [], |r| r.get::<_, Option<String>>(0)))
                .unwrap()
        };
        let before = clock(&a);
        assert!(before.is_some());
        let dk2 = DataKey { generation: 2, key: random32() };
        reseal(&a, &ka, &dk2).unwrap();
        assert_eq!(row(&a, "prov1"), Some((String::new(), String::new(), REMOVED.into())), "still a marker");
        assert_eq!(clock(&a), before, "and keeps its clock");
        assert_eq!(rows(&a).unwrap().get("prov2").map(|r| r.generation), Some(2), "real secrets move to the new key");
    }

    #[test]
    fn a_later_removal_beats_a_key_typed_after_the_first_marker() {
        let (a, b) = (temp_db("la"), temp_db("lb"));
        let (ka, kb) = (MemKeyStore::default(), MemKeyStore::default());
        let dk = DataKey { generation: 1, key: random32() };
        provider(&a, "prov1");
        ka.set("prov1", "sk-1");
        reseal(&a, &ka, &dk).unwrap();
        ship(&a, &b);
        install_all(&b, &kb, &dk).unwrap();
        ka.delete("prov1");
        write_marker(&a, "prov1", 1).unwrap();
        ship(&a, &b);
        install(&b, &kb, &dk, "prov1").unwrap();
        // B types a new key; A has not heard of it yet and removes the key again, later.
        kb.set("prov1", "sk-2");
        note_local_write(&b, "prov1").unwrap();
        reseal(&b, &kb, &dk).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_marker(&a, "prov1", 1).unwrap();
        ship(&b, &a);
        ship(&a, &b);
        assert_eq!(row(&a, "prov1").unwrap().2, REMOVED, "the later removal stands on A");
        assert_eq!(row(&b, "prov1").unwrap().2, REMOVED, "and on B");
        install(&b, &kb, &dk, "prov1").unwrap();
        assert_eq!(kb.get("prov1"), None, "so the earlier re-add is deleted");
    }

    #[test]
    fn a_marker_also_clears_and_retries_the_database_copy_of_a_key() {
        let b = temp_db("ib");
        let kb = MemKeyStore::default();
        let dk = DataKey { generation: 1, key: random32() };
        let p = crate::db::Provider {
            id: "prov1".into(),
            name: "P".into(),
            kind: crate::db::ProviderKind::OpenaiChat,
            base_url: "http://x".into(),
            has_key: false,
            auth_mode: Default::default(),
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        b.upsert_provider(&p, Some("sk-inline")).unwrap(); // no keyring: the key lives in the database
        write_marker(&b, "prov1", 1).unwrap();
        assert!(has_inline_key(&b, "prov1"));
        retry_markers(&b, &kb).unwrap(); // the keyring has nothing, the database copy still counts
        assert!(!has_inline_key(&b, "prov1"), "the database copy is removed too");
        let _ = dk;
    }

    #[test]
    fn a_settings_error_skips_the_retry_instead_of_deleting_a_key() {
        let b = temp_db("eb");
        let kb = MemKeyStore::default();
        provider(&b, "prov1");
        write_marker(&b, "prov1", 1).unwrap();
        kb.set("prov1", "sk-typed");
        // The settings table cannot be read (simulated by renaming it away for the duration).
        b.with_conn(|c| c.execute_batch("ALTER TABLE settings RENAME TO settings_away")).unwrap();
        assert!(pending_checked(&b, "prov1").is_err());
        assert!(pending(&b, "prov1"), "reseal fails closed");
        retry_markers(&b, &kb).unwrap();
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-typed"), "a read error never deletes");
        b.with_conn(|c| c.execute_batch("ALTER TABLE settings_away RENAME TO settings")).unwrap();
        retry_markers(&b, &kb).unwrap();
        assert_eq!(kb.get("prov1"), None, "with the flag readable the stale key goes");
    }

    #[test]
    fn re_reading_an_old_marker_never_deletes_a_key_typed_after_it() {
        let (a, b) = (temp_db("xa"), temp_db("xb"));
        let (ka, kb) = (MemKeyStore::default(), MemKeyStore::default());
        let dk = DataKey { generation: 1, key: random32() };
        provider(&a, "prov1");
        ka.set("prov1", "sk-1");
        reseal(&a, &ka, &dk).unwrap();
        ship(&a, &b);
        install_all(&b, &kb, &dk).unwrap();
        ka.delete("prov1");
        write_marker(&a, "prov1", 1).unwrap();
        ship(&a, &b);
        install(&b, &kb, &dk, "prov1").unwrap(); // the new marker is applied once, by the apply path
        assert_eq!(kb.get("prov1"), None);
        // The user types a new key; its reseal has not landed (the row is still the old marker).
        kb.set("prov1", "sk-typed");
        note_local_write(&b, "prov1").unwrap();
        // A data-key adoption or a join re-reads every row.
        install_all(&b, &kb, &dk).unwrap();
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-typed"), "the old marker is not applied again");
        // A node that never applied this marker does apply it on its first install_all.
        let (c, kc) = (temp_db("xc"), MemKeyStore::default());
        ship(&a, &c);
        kc.set("prov1", "sk-stale");
        install_all(&c, &kc, &dk).unwrap();
        assert_eq!(kc.get("prov1"), None, "a fresh node honours the marker");
    }

    #[test]
    fn a_newer_marker_is_applied_even_after_an_older_one_was_honoured() {
        let (a, b) = (temp_db("na"), temp_db("nb"));
        let (ka, kb) = (MemKeyStore::default(), MemKeyStore::default());
        let dk = DataKey { generation: 1, key: random32() };
        provider(&a, "prov1");
        ka.set("prov1", "sk-1");
        reseal(&a, &ka, &dk).unwrap();
        ship(&a, &b);
        install_all(&b, &kb, &dk).unwrap();
        ka.delete("prov1");
        write_marker(&a, "prov1", 1).unwrap();
        ship(&a, &b);
        retry_markers(&b, &kb).unwrap(); // received before the data key: applied without it
        assert_eq!(kb.get("prov1"), None);
        // B types a key (the reseal has not landed), then a second, later removal arrives from A.
        kb.set("prov1", "sk-typed");
        note_local_write(&b, "prov1").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_marker(&a, "prov1", 1).unwrap();
        ship(&a, &b);
        // The old marker alone would be skipped, but this one has a newer clock: it is applied on adoption.
        install_all(&b, &kb, &dk).unwrap();
        assert_eq!(kb.get("prov1"), None, "the newer removal is honoured");
        assert_eq!(row(&b, "prov1").unwrap().2, REMOVED);
    }

    #[test]
    fn a_marker_with_no_clock_is_never_applied_by_the_retry() {
        let b = temp_db("tb");
        let kb = MemKeyStore::default();
        provider(&b, "prov1");
        write_marker(&b, "prov1", 1).unwrap();
        kb.set("prov1", "sk-typed");
        note_local_write(&b, "prov1").unwrap();
        b.with_conn(|c| c.execute("DELETE FROM sync_clock WHERE tbl = 'mesh_secrets'", [])).unwrap();
        assert_eq!(marker_token(&b, "prov1"), None);
        retry_markers(&b, &kb).unwrap();
        assert_eq!(kb.get("prov1").as_deref(), Some("sk-typed"), "no clock, no guess, no delete");
    }
    /// pb-20261204-10 PR 2: a provider deleted on another computer leaves no key or extra headers in this keychain.
    #[test]
    fn a_provider_the_mesh_deleted_leaves_no_key_or_extras_in_this_keychain() {
        let db = temp_db("dp1");
        let keys = MemKeyStore::default();
        for id in ["gone", "kept"] {
            provider(&db, id);
            keys.set(id, "sk-value");
            keys.set(&crate::providers::extras_account(id), "{\"headers\":[],\"query\":[]}");
        }
        db.delete_provider("gone").unwrap();
        let rows: Vec<(String, String)> = vec![
            ("providers".into(), "gone".into()),
            ("providers".into(), "kept".into()),
            ("mesh_secrets".into(), "gone".into()),
        ];
        assert!(drop_removed_providers(&db, &keys, &rows).is_empty());
        assert_eq!(keys.get("gone"), None, "the key is gone");
        assert_eq!(keys.get(&crate::providers::extras_account("gone")), None, "so are its extras");
        assert_eq!(keys.get("kept").as_deref(), Some("sk-value"), "a provider that is still there loses nothing");
        assert!(keys.get(&crate::providers::extras_account("kept")).is_some());
    }

    #[test]
    fn a_keychain_that_will_not_let_go_of_a_deleted_providers_key_is_reported_not_hidden() {
        let db = temp_db("dp2");
        let keys = Stuck::default();
        provider(&db, "gone");
        keys.set("gone", "sk-secret-value");
        db.delete_provider("gone").unwrap();
        keys.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = drop_removed_providers(&db, &keys, &[("providers".into(), "gone".into())]);
        let accounts: Vec<&str> = failed.iter().map(|(a, _)| a.as_str()).collect();
        assert_eq!(accounts, vec!["gone", crate::providers::extras_account("gone").as_str()]);
        assert!(failed.iter().all(|(_, why)| why == "locked" && !why.contains("sk-secret-value")));
        assert_eq!(keys.get("gone").as_deref(), Some("sk-secret-value"), "still there, and said so");
    }

    #[test]
    fn a_provider_whose_state_cannot_be_read_loses_nothing() {
        let db = temp_db("dp3");
        let keys = MemKeyStore::default();
        provider(&db, "p");
        keys.set("p", "sk");
        db.with_conn(|c| c.execute("ALTER TABLE providers RENAME TO providers_gone", [])).unwrap();
        assert!(db.get_provider("p").is_err());
        assert!(drop_removed_providers(&db, &keys, &[("providers".into(), "p".into())]).is_empty());
        assert_eq!(keys.get("p").as_deref(), Some("sk"), "never delete on a read error");
    }

    /// The mesh dropped a synced secret: a keychain that will not let go is an error, never a silent success.
    #[test]
    fn installing_a_dropped_secret_fails_when_the_keychain_will_not_remove_the_key() {
        let db = temp_db("ins");
        let keys = Stuck::default();
        let dk = DataKey { generation: 1, key: random32() };
        keys.set("ghost", "sk-secret-value");
        keys.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = install(&db, &keys, &dk, "ghost").unwrap_err().to_string();
        assert!(err.contains("could not remove a key the mesh removed (ghost)"), "{err}");
        assert!(!err.contains("sk-secret-value"));
        assert_eq!(keys.get("ghost").as_deref(), Some("sk-secret-value"));
        keys.stuck.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(install(&db, &keys, &dk, "ghost").unwrap());
        assert_eq!(keys.get("ghost"), None);
    }
}
