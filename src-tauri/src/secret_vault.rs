//! Patchbay's own secrets (provider keys, MCP and web-search secrets, the mesh passphrase and data
//! key) in ONE keychain item on macOS.
//!
//! Why: macOS builds are ad-hoc signed, so after every update macOS asks once PER keychain item
//! Patchbay reads. One item is one prompt. The item holds a JSON map account -> value, read once
//! per process and kept in memory; every write rewrites the whole item under a process lock.
//! Windows and Linux keep one item per account: Windows Credential Manager caps a credential blob
//! at 2560 bytes (a handful of keys would not fit) and Secret Service does not prompt per item.
//!
//! The old per-account items are moved by `Store::migrate` (copy, read back, only then delete) and
//! are read as a fallback until that has fully succeeded.
//!
//! shortcut: no cross-process lock. The data-folder lock gives one process per folder and the item
//! is per folder scope; take a file lock here if two processes ever share a scope.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::Deserialize;

/// How a message names the place secrets are kept, whichever system this is.
pub(crate) const PASSWORD_STORE: &str = "your system's password store (Keychain, Credential Manager or keyring)";

/// The keychain service every Patchbay item lives under.
pub(crate) const SERVICE: &str = "dev.patchbay.app";
/// The account of the combined item (scoped by the caller for a non-default data folder).
pub(crate) const VAULT: &str = "secrets-v1";

/// One keychain, as the store needs it. Errors never carry a secret.
pub(crate) trait Raw {
    /// A missing item is `Ok(None)`.
    fn get(&self, account: &str) -> Result<Option<String>, String>;
    fn set(&self, account: &str, value: &str) -> Result<(), String>;
    /// Deleting a missing item is `Ok`.
    fn delete(&self, account: &str) -> Result<(), String>;
}

/// The OS keychain. Under `cfg(test)` an in-memory one, so no test run can touch a real keychain.
pub(crate) struct Os;

#[cfg(not(test))]
impl Raw for Os {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        match keyring::Entry::new(SERVICE, account).and_then(|e| e.get_password()) {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, account).and_then(|e| e.set_password(value)).map_err(|e| e.to_string())
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        match keyring::Entry::new(SERVICE, account).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
static MEMORY: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// Writes to the combined item fail on this thread (tests of callers that use the process keychain).
    static FAIL_VAULT_WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// This many more writes work on this thread, then ONE fails and writes work again.
    static FAIL_VAULT_WRITE_AFTER: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    /// This many more writes work on this thread, then EVERY write fails until `fail_vault_writes_on_this_thread(false)`.
    static FAIL_VAULT_WRITES_FROM: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Make this thread's writes to the combined item fail (true) or work again (false).
#[cfg(test)]
pub(crate) fn fail_vault_writes_on_this_thread(on: bool) {
    FAIL_VAULT_WRITES.with(|f| f.set(on));
    if !on {
        FAIL_VAULT_WRITES_FROM.with(|f| f.set(None));
    }
}

/// Let `n` writes to the combined item work on this thread, then fail every one after (a keychain that locks mid-way).
#[cfg(test)]
pub(crate) fn fail_vault_writes_after(n: u32) {
    FAIL_VAULT_WRITES_FROM.with(|f| f.set(Some(n)));
}

/// Let `n` writes to the combined item work on this thread, fail the next one, then work again.
#[cfg(test)]
pub(crate) fn fail_one_vault_write_after(n: u32) {
    FAIL_VAULT_WRITE_AFTER.with(|f| f.set(Some(n)));
}

#[cfg(test)]
impl Raw for Os {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        Ok(MEMORY.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).get(account).cloned())
    }

    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        if account.starts_with(VAULT) {
            if FAIL_VAULT_WRITES.with(|f| f.get()) {
                return Err("write refused".into());
            }
            if let Some(n) = FAIL_VAULT_WRITES_FROM.with(|f| f.get()) {
                if n == 0 {
                    return Err("write refused".into());
                }
                FAIL_VAULT_WRITES_FROM.with(|f| f.set(Some(n - 1)));
            }
            if let Some(n) = FAIL_VAULT_WRITE_AFTER.with(|f| f.get()) {
                if n == 0 {
                    FAIL_VAULT_WRITE_AFTER.with(|f| f.set(None));
                    return Err("write refused".into());
                }
                FAIL_VAULT_WRITE_AFTER.with(|f| f.set(Some(n - 1)));
            }
        }
        MEMORY.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(account.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        MEMORY.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).remove(account);
        Ok(())
    }
}

fn parse(s: &str) -> Result<HashMap<String, String>, String> {
    #[derive(Deserialize)]
    struct Item {
        v: u32,
        secrets: HashMap<String, String>,
    }
    // The parse error is dropped: it could quote the item.
    let item: Item = serde_json::from_str(s).map_err(|_| "the item is not Patchbay's secret map".to_owned())?;
    if item.v != 1 {
        return Err(format!("unknown secret map version {}", item.v));
    }
    Ok(item.secrets)
}

fn render(m: &HashMap<String, String>) -> String {
    serde_json::json!({ "v": 1, "secrets": m }).to_string()
}

/// Every message this module logs goes through here, so a test can read what was said.
fn warn(msg: String) {
    #[cfg(test)]
    LOG.with(|l| l.borrow_mut().push(msg.clone()));
    tracing::warn!("{msg}");
}

#[cfg(test)]
thread_local! {
    static LOG: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn present(v: Option<String>) -> Option<String> {
    v.filter(|v| !v.is_empty())
}

/// What `Store::delete` did. Never carries a secret; `Failed` carries the keychain's own reason.
#[derive(Debug, PartialEq)]
#[must_use = "a failed delete means the secret is still stored"]
pub(crate) enum Deleted {
    /// It was stored and is gone from every item that could return it.
    Removed,
    /// Nothing was stored under that name.
    NotFound,
    /// Something that could bring the secret back is still there (or could not be checked).
    Failed(String),
}

impl Deleted {
    /// For a caller that removes a key at the user's request: the error to show, or Ok.
    pub fn into_result(self) -> anyhow::Result<()> {
        match self {
            Deleted::Failed(why) => Err(anyhow::anyhow!("could not remove from the keychain: {why}")),
            _ => Ok(()),
        }
    }
}

#[derive(PartialEq)]
enum Fail {
    /// The keychain refused the read (a denied prompt, a locked keychain): a write asks again.
    Refused,
    /// The item is there and is not Patchbay's: never overwrite it.
    NotOurs,
}

struct Inner {
    /// None until read. Err once the read failed or the item is not ours: kept, so a denied prompt
    /// is not asked again by a read and an item we cannot parse is never overwritten.
    vault: Option<Result<HashMap<String, String>, Fail>>,
    /// Old per-account items already read successfully (a hit or a miss), so each is asked for once.
    legacy: HashMap<String, Option<String>>,
    /// Read the old per-account items for accounts the combined item lacks. On until a migration
    /// has fully succeeded.
    fallback: bool,
}

pub(crate) struct Store<R: Raw> {
    raw: R,
    /// False: one item per account, as on Windows and Linux.
    use_vault: bool,
    vault_account: String,
    inner: Mutex<Inner>,
}

impl<R: Raw> Store<R> {
    pub fn new(raw: R, use_vault: bool, vault_account: String) -> Self {
        Self { raw, use_vault, vault_account, inner: Mutex::new(Inner { vault: None, legacy: HashMap::new(), fallback: true }) }
    }

    /// The combined item's own account is not a secret's name: as a key it would read, overwrite or
    /// delete the whole item through the per-account fallback.
    fn reserved(&self, account: &str) -> bool {
        self.use_vault && account == self.vault_account
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the combined item once.
    fn ensure(&self, g: &mut Inner) {
        if g.vault.is_some() {
            return;
        }
        g.vault = Some(match self.raw.get(&self.vault_account) {
            Ok(None) => Ok(HashMap::new()),
            Ok(Some(s)) => parse(&s).map_err(|e| {
                warn(format!("secrets: not using the keychain item {}: {e}", self.vault_account));
                Fail::NotOurs
            }),
            Err(e) => {
                warn(format!("secrets: could not read the keychain item {}: {e}", self.vault_account));
                Err(Fail::Refused)
            }
        });
    }

    /// Write the whole map, read the item back and compare it with `next`. On a failed or wrong
    /// write the previous item (`before`) is put back where possible; the caller drops its cache.
    /// True only when the item verifiably holds `next`.
    fn commit(&self, next: &HashMap<String, String>, before: &HashMap<String, String>) -> bool {
        if let Err(e) = self.raw.set(&self.vault_account, &render(next)) {
            warn(format!("secrets: could not write the keychain item {}: {e}", self.vault_account));
            return false;
        }
        match self.raw.get(&self.vault_account) {
            Ok(Some(s)) if parse(&s).is_ok_and(|back| back == *next) => true,
            _ => {
                warn(format!("secrets: the keychain item {} did not read back; putting the previous one back", self.vault_account));
                let restored = self.raw.set(&self.vault_account, &render(before)).is_ok()
                    && matches!(self.raw.get(&self.vault_account), Ok(Some(s)) if parse(&s).is_ok_and(|back| back == *before));
                if !restored {
                    warn(format!("secrets: could NOT put the previous keychain item {} back; its secrets may be missing", self.vault_account));
                }
                false
            }
        }
    }

    pub fn get(&self, account: &str) -> Option<String> {
        if self.reserved(account) {
            return None;
        }
        if !self.use_vault {
            return present(self.raw.get(account).ok().flatten());
        }
        let mut guard = self.lock();
        let g = &mut *guard;
        self.ensure(g);
        if let Some(Ok(m)) = &g.vault
            && let Some(v) = present(m.get(account).cloned())
        {
            return Some(v);
        }
        if !g.fallback {
            return None;
        }
        if let Some(hit) = g.legacy.get(account) {
            return hit.clone();
        }
        // Only a successful read is remembered: a refused one must not turn into a "missing" secret.
        let v = present(self.raw.get(account).ok()?);
        g.legacy.insert(account.to_owned(), v.clone());
        v
    }

    /// `get` that tells "not there" from "could not read": a caller about to overwrite must not
    /// take a read failure for an absent secret.
    pub fn try_get(&self, account: &str) -> Result<Option<String>, String> {
        if self.reserved(account) {
            return Ok(None);
        }
        if !self.use_vault {
            return Ok(present(self.raw.get(account)?));
        }
        let mut guard = self.lock();
        let g = &mut *guard;
        self.ensure(g);
        let Some(Ok(m)) = &g.vault else { return Err("the combined keychain item cannot be read".into()) };
        if let Some(v) = present(m.get(account).cloned()) {
            return Ok(Some(v));
        }
        if !g.fallback {
            return Ok(None);
        }
        if let Some(hit) = g.legacy.get(account) {
            return Ok(hit.clone());
        }
        let v = present(self.raw.get(account)?);
        g.legacy.insert(account.to_owned(), v.clone());
        Ok(v)
    }

    /// False when the secret could not be stored (the caller keeps its own fallback).
    pub fn set(&self, account: &str, value: &str) -> bool {
        if self.reserved(account) {
            return false;
        }
        if !self.use_vault {
            return self.raw.set(account, value).is_ok();
        }
        let mut guard = self.lock();
        let g = &mut *guard;
        // A refused read is asked again: a denied prompt must not push every new key into the
        // database (the caller's fallback) for the rest of the process.
        if g.vault == Some(Err(Fail::Refused)) {
            g.vault = None;
        }
        self.ensure(g);
        let Some(Ok(m)) = g.vault.as_mut() else { return false };
        let before = m.clone();
        m.insert(account.to_owned(), value.to_owned());
        if !self.commit(m, &before) {
            // What is stored is unknown now: read it again on the next use.
            g.vault = None;
            return false;
        }
        // The old per-account item holds an older value now: drop it, so a later migration does
        // not find two values for one secret.
        if g.fallback {
            if let Err(e) = self.raw.delete(account) {
                warn(format!("secrets: could not delete the superseded old keychain item {account}: {e}"));
            }
            g.legacy.insert(account.to_owned(), None);
        }
        true
    }

    /// Remove a secret. Nothing else is touched when the combined item cannot be updated and read
    /// back: the old per-account item is then the only copy the next start could use, and deleting
    /// it would leave the key half removed while the user is told it is gone.
    pub fn delete(&self, account: &str) -> Deleted {
        if self.reserved(account) {
            return Deleted::NotFound;
        }
        if !self.use_vault {
            return match self.raw.delete(account) {
                Ok(()) => Deleted::Removed,
                Err(e) => Deleted::Failed(e),
            };
        }
        let mut guard = self.lock();
        let g = &mut *guard;
        // As in `set`: a refused read is asked again, or the key would come back next start.
        if g.vault == Some(Err(Fail::Refused)) {
            g.vault = None;
        }
        self.ensure(g);
        let mut before = HashMap::new();
        let had_vault = match g.vault.as_mut() {
            Some(Ok(m)) => {
                before = m.clone();
                let had = m.remove(account).is_some();
                if had && !self.commit(m, &before) {
                    g.vault = None;
                    warn(format!("secrets: could not remove {account} from the keychain item {}", self.vault_account));
                    return Deleted::Failed("the combined keychain item could not be updated".into());
                }
                had
            }
            // Unreadable, or not ours: the key may still be in it, so nothing is removed.
            _ => {
                warn(format!("secrets: not removing {account}: the keychain item {} could not be read", self.vault_account));
                return Deleted::Failed("the combined keychain item could not be read".into());
            }
        };
        let mut had_old = false;
        if g.fallback {
            // Unknown (never read) counts as present: the delete below cannot tell.
            had_old = !matches!(g.legacy.get(account), Some(None));
            if let Err(e) = self.raw.delete(account) {
                warn(format!("secrets: could not delete the old keychain item {account}: {e}"));
                // The value stays where it was: put it back in the combined item, or a stale old item would win.
                if had_vault {
                    let removed = g.vault.as_ref().and_then(|v| v.as_ref().ok()).cloned().unwrap_or_default();
                    if self.commit(&before, &removed) {
                        g.vault = Some(Ok(before));
                    } else {
                        g.vault = None;
                    }
                }
                return Deleted::Failed(format!("the old keychain item could not be deleted: {e}"));
            }
            g.legacy.insert(account.to_owned(), None);
        }
        if had_vault || had_old { Deleted::Removed } else { Deleted::NotFound }
    }

    /// Another folder scope's secret: its combined item `vault_account`, else its old per-account
    /// item. Not cached; used once at startup to copy the default app's secrets.
    pub fn get_foreign(&self, vault_account: &str, account: &str) -> Result<Option<String>, String> {
        if self.use_vault
            && let Some(s) = self.raw.get(vault_account)?
            && let Some(v) = present(parse(&s)?.remove(account))
        {
            return Ok(Some(v));
        }
        Ok(present(self.raw.get(account)?))
    }

    /// Stop reading old per-account items: they were all moved (recorded by the caller).
    pub fn stop_legacy_fallback(&self) {
        let mut guard = self.lock();
        let g = &mut *guard;
        g.fallback = false;
        g.legacy.clear();
    }

    /// Move the old per-account items `accounts` into the combined item. Copy, read the item back
    /// and compare the whole map, and only then delete the old items. Any failure before the deletes leaves every
    /// old item in place and keeps reading them. True when every item is moved and gone.
    pub fn migrate(&self, accounts: &[String]) -> bool {
        if !self.use_vault {
            return true;
        }
        let mut guard = self.lock();
        let g = &mut *guard;
        self.ensure(g);
        let Some(Ok(m)) = g.vault.as_mut() else { return false };
        // The whole item as it was: put back if the rewrite does not read back right.
        let before = m.clone();
        let (mut moved, mut added, mut ok) = (Vec::new(), Vec::new(), true);
        for a in accounts.iter().filter(|a| !self.reserved(a)) {
            match self.raw.get(a) {
                Ok(None) => {}
                Ok(Some(old)) if old.is_empty() => {}
                Ok(Some(old)) => match m.get(a) {
                    // A partial earlier run already copied it: only the delete is left.
                    Some(cur) if *cur == old => moved.push(a),
                    Some(_) => {
                        warn(format!("secrets: {a} differs between its old keychain item and the combined one; keeping both"));
                        ok = false;
                    }
                    None => {
                        m.insert(a.clone(), old);
                        added.push(a);
                        moved.push(a);
                    }
                },
                Err(e) => {
                    warn(format!("secrets: could not read the old keychain item {a}: {e}"));
                    ok = false;
                }
            }
        }
        let undo = |m: &mut HashMap<String, String>| added.iter().for_each(|a| drop(m.remove(*a)));
        if ok && !added.is_empty() && !self.commit(m, &before) {
            warn("secrets: the combined keychain item is not verified; keeping the old items".to_owned());
            undo(m);
            // What is stored is unknown now: read it again on the next use.
            g.vault = None;
            return false;
        }
        if !ok {
            undo(m);
            return false;
        }
        for a in moved {
            if let Err(e) = self.raw.delete(a) {
                warn(format!("secrets: could not delete the old keychain item {a}: {e}"));
                ok = false;
            }
        }
        if ok {
            g.fallback = false;
            g.legacy.clear();
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const V: &str = "secrets-v1";

    /// A keychain in memory with an operation log, read counts and failure switches.
    #[derive(Default)]
    struct Mock {
        items: Mutex<HashMap<String, String>>,
        log: Mutex<Vec<String>>,
        fail_set: Mutex<Vec<String>>,
        fail_get: Mutex<Vec<String>>,
        fail_delete: Mutex<Vec<String>>,
        /// A write to the combined item is acknowledged but not stored.
        drop_vault_writes: Mutex<bool>,
        /// The NEXT write to the combined item is stored without the secret named here.
        lose_in_vault_writes: Mutex<Option<String>>,
        /// EVERY write to the combined item is stored without the secret named here.
        always_lose_in_vault_writes: Mutex<Option<String>>,
    }

    impl Mock {
        fn with(items: &[(&str, &str)]) -> Arc<Self> {
            let m = Mock::default();
            m.items.lock().unwrap().extend(items.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
            Arc::new(m)
        }
        fn reads(&self, account: &str) -> usize {
            self.log.lock().unwrap().iter().filter(|l| **l == format!("get {account}")).count()
        }
        fn has(&self, account: &str) -> bool {
            self.items.lock().unwrap().contains_key(account)
        }
        fn vault(&self) -> HashMap<String, String> {
            self.items.lock().unwrap().get(V).map(|s| parse(s).unwrap()).unwrap_or_default()
        }
        fn pos(&self, op: &str) -> Option<usize> {
            self.log.lock().unwrap().iter().position(|l| l == op)
        }
    }

    impl Raw for Arc<Mock> {
        fn get(&self, a: &str) -> Result<Option<String>, String> {
            self.log.lock().unwrap().push(format!("get {a}"));
            if self.fail_get.lock().unwrap().iter().any(|f| f == a) {
                return Err("denied".into());
            }
            Ok(self.items.lock().unwrap().get(a).cloned())
        }
        fn set(&self, a: &str, v: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("set {a}"));
            if self.fail_set.lock().unwrap().iter().any(|f| f == a) {
                return Err("write refused".into());
            }
            if a == V && *self.drop_vault_writes.lock().unwrap() {
                return Ok(());
            }
            let mut v = v.to_owned();
            let lost = self.lose_in_vault_writes.lock().unwrap().take().or_else(|| self.always_lose_in_vault_writes.lock().unwrap().clone());
            if a == V && let Some(lost) = lost {
                let mut map = parse(&v).unwrap();
                map.remove(&lost);
                v = render(&map);
            }
            self.items.lock().unwrap().insert(a.to_owned(), v);
            Ok(())
        }
        fn delete(&self, a: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("delete {a}"));
            if self.fail_delete.lock().unwrap().iter().any(|f| f == a) {
                return Err("delete refused".into());
            }
            self.items.lock().unwrap().remove(a);
            Ok(())
        }
    }

    fn store(m: &Arc<Mock>) -> Store<Arc<Mock>> {
        Store::new(m.clone(), true, V.to_owned())
    }

    fn accts(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_item_is_read_once_per_process() {
        let m = Mock::with(&[(V, &render(&HashMap::from([("a".into(), "1".into()), ("b".into(), "2".into())])))]);
        let s = store(&m);
        for _ in 0..5 {
            assert_eq!(s.get("a").as_deref(), Some("1"));
            assert_eq!(s.get("b").as_deref(), Some("2"));
        }
        assert_eq!(m.reads(V), 1);
        assert_eq!(m.reads("a"), 0, "a secret the combined item has is never read from its old item");
    }

    #[test]
    fn migration_moves_every_old_item_reads_back_then_deletes() {
        let m = Mock::with(&[("p1", "k1"), ("p2", "k2"), ("mesh:passphrase", "pw")]);
        let s = store(&m);
        // "p3" has no old item: nothing to move for it.
        assert!(s.migrate(&accts(&["p1", "p2", "p3", "mesh:passphrase"])));
        assert_eq!(m.vault(), HashMap::from([("p1".into(), "k1".into()), ("p2".into(), "k2".into()), ("mesh:passphrase".into(), "pw".into())]));
        for a in ["p1", "p2", "mesh:passphrase"] {
            assert!(!m.has(a), "{a} deleted");
        }
        let (write, readback) = (m.pos(&format!("set {V}")).unwrap(), m.log.lock().unwrap().iter().rposition(|l| *l == format!("get {V}")).unwrap());
        let first_delete = m.pos("delete p1").unwrap();
        assert!(write < readback && readback < first_delete, "write, then read back, then delete: {:?}", m.log.lock().unwrap());
        assert_eq!(s.get("p1").as_deref(), Some("k1"));
        assert_eq!(s.get("p3"), None);
    }

    #[test]
    fn a_partial_earlier_run_is_finished() {
        // The earlier run copied p1 and died before deleting; p2 was never copied.
        let m = Mock::with(&[("p1", "k1"), ("p2", "k2"), (V, &render(&HashMap::from([("p1".into(), "k1".into())])))]);
        let s = store(&m);
        assert!(s.migrate(&accts(&["p1", "p2"])));
        assert_eq!(m.vault().len(), 2);
        assert!(!m.has("p1") && !m.has("p2"));
    }

    #[test]
    fn a_write_failure_keeps_every_old_item_and_keeps_reading_them() {
        let m = Mock::with(&[("p1", "k1"), ("p2", "k2")]);
        m.fail_set.lock().unwrap().push(V.into());
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1", "p2"])));
        assert!(m.has("p1") && m.has("p2"));
        assert!(!m.has(V));
        assert_eq!(s.get("p1").as_deref(), Some("k1"), "still read through the old item");
        assert_eq!(s.get("p2").as_deref(), Some("k2"));
    }

    #[test]
    fn a_failed_read_back_keeps_every_old_item() {
        let m = Mock::with(&[("p1", "k1")]);
        *m.drop_vault_writes.lock().unwrap() = true;
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1"])));
        assert!(m.has("p1"));
        assert_eq!(s.get("p1").as_deref(), Some("k1"));
    }

    #[test]
    fn a_partial_write_that_drops_an_existing_secret_keeps_every_old_item() {
        // "keep" lives only in the combined item; the write keeps p1 but loses it.
        let m = Mock::with(&[("p1", "k1"), (V, &render(&HashMap::from([("keep".into(), "only-copy".into())])))]);
        *m.lose_in_vault_writes.lock().unwrap() = Some("keep".into());
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1"])));
        assert!(m.has("p1"), "the old item stays");
        assert_eq!(m.vault().get("keep").map(String::as_str), Some("only-copy"), "the lost secret is put back");
        assert_eq!(s.get("keep").as_deref(), Some("only-copy"));
        assert_eq!(s.get("p1").as_deref(), Some("k1"));
    }

    #[test]
    fn try_get_tells_missing_from_unreadable() {
        let m = Mock::with(&[("here", "v")]);
        let s = store(&m);
        assert_eq!(s.try_get("here"), Ok(Some("v".into())), "through the old item");
        assert_eq!(s.try_get("gone"), Ok(None));
        let m2 = Mock::with(&[]);
        m2.fail_get.lock().unwrap().push("x".into());
        assert!(store(&m2).try_get("x").is_err(), "an unreadable old item is an error");
        let m3 = Mock::with(&[]);
        m3.fail_get.lock().unwrap().push(V.into());
        assert!(store(&m3).try_get("x").is_err(), "so is an unreadable combined item");
        let m4 = Mock::with(&[("p", "v")]);
        m4.fail_get.lock().unwrap().push("p".into());
        assert!(Store::new(m4.clone(), false, V.to_owned()).try_get("p").is_err());
    }

    #[test]
    fn one_unreadable_old_item_means_nothing_is_deleted() {
        let m = Mock::with(&[("p1", "k1"), ("p2", "k2")]);
        m.fail_get.lock().unwrap().push("p2".into());
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1", "p2"])));
        assert!(m.has("p1") && m.has("p2"));
        assert!(!m.has(V), "nothing half-written");
    }

    #[test]
    fn a_failed_delete_leaves_a_complete_combined_item_and_the_fallback_on() {
        let m = Mock::with(&[("p1", "k1"), ("p2", "k2")]);
        m.fail_delete.lock().unwrap().push("p2".into());
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1", "p2"])));
        assert_eq!(m.vault().len(), 2, "everything is in the combined item");
        assert!(m.has("p2"));
        // The next start finishes it.
        m.fail_delete.lock().unwrap().clear();
        let s2 = store(&m);
        assert!(s2.migrate(&accts(&["p1", "p2"])));
        assert!(!m.has("p2"));
    }

    #[test]
    fn differing_values_keep_both_items_and_the_newer_combined_value() {
        let m = Mock::with(&[("p1", "old"), (V, &render(&HashMap::from([("p1".into(), "new".into())])))]);
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1"])));
        assert!(m.has("p1"));
        assert_eq!(s.get("p1").as_deref(), Some("new"));
    }

    #[test]
    fn a_set_that_does_not_read_back_keeps_the_old_item_and_the_previous_combined_item() {
        // A write acknowledged but dropped.
        let m = Mock::with(&[("p1", "old")]);
        let s = store(&m);
        *m.drop_vault_writes.lock().unwrap() = true;
        assert!(!s.set("p1", "new"), "not reported as stored");
        assert!(m.has("p1"), "the old item is not deleted on an unverified write");
        *m.drop_vault_writes.lock().unwrap() = false;
        assert_eq!(s.get("p1").as_deref(), Some("old"));
        // A partial write that loses a secret only the combined item holds.
        let m2 = Mock::with(&[("p2", "old-2"), (V, &render(&HashMap::from([("keep".into(), "only-copy".into())])))]);
        let s2 = store(&m2);
        *m2.lose_in_vault_writes.lock().unwrap() = Some("keep".into());
        assert!(!s2.set("p2", "new-2"));
        assert!(m2.has("p2"));
        assert_eq!(m2.vault().get("keep").map(String::as_str), Some("only-copy"), "put back");
        assert_eq!(s2.get("keep").as_deref(), Some("only-copy"));
        // And a good write still goes through and supersedes the old item.
        assert!(s2.set("p2", "new-2"));
        assert!(!m2.has("p2"));
        assert_eq!(s2.get("p2").as_deref(), Some("new-2"));
    }

    #[test]
    fn a_restore_that_also_fails_is_said_loudly_and_reported_as_a_failed_set() {
        LOG.with(|l| l.borrow_mut().clear());
        let m = Mock::with(&[(V, &render(&HashMap::from([("keep".into(), "only-copy".into())])))]);
        let s = store(&m);
        *m.always_lose_in_vault_writes.lock().unwrap() = Some("keep".into());
        assert!(!s.set("p", "v"));
        let out = LOG.with(|l| l.borrow().join("\n"));
        assert!(out.contains("could NOT put the previous keychain item"), "{out}");
        assert!(!out.contains("only-copy") && !out.contains("\"v\""), "no secret in the log: {out}");
    }

    #[test]
    fn a_secret_named_like_the_combined_item_cannot_read_overwrite_or_delete_it() {
        let m = Mock::with(&[(V, &render(&HashMap::from([("keep".into(), "only-copy".into())])))]);
        let s = store(&m);
        assert_eq!(s.get(V), None);
        assert_eq!(s.try_get(V), Ok(None));
        assert!(!s.set(V, "x"));
        assert_eq!(s.delete(V), Deleted::NotFound);
        assert!(s.migrate(&accts(&[V, "p1"])), "the colliding name is skipped");
        assert_eq!(m.vault().get("keep").map(String::as_str), Some("only-copy"), "the item is intact");
        assert!(m.has(V));
        // Without the combined item the name is an ordinary account again.
        let plain = Store::new(Mock::with(&[(V, "legacy")]), false, V.to_owned());
        assert_eq!(plain.get(V).as_deref(), Some("legacy"));
    }

    #[test]
    fn a_delete_asks_a_refused_read_again_so_the_key_does_not_come_back() {
        let m = Mock::with(&[(V, &render(&HashMap::from([("a".into(), "1".into()), ("b".into(), "2".into())])))]);
        m.fail_get.lock().unwrap().push(V.into());
        let s = store(&m);
        assert_eq!(s.get("a"), None, "refused");
        m.fail_get.lock().unwrap().clear();
        assert_eq!(s.delete("a"), Deleted::Removed);
        assert_eq!(m.vault(), HashMap::from([("b".to_owned(), "2".to_owned())]));
        assert_eq!(store(&m).get("a"), None, "still gone next process");
    }

    #[test]
    fn a_delete_that_does_not_read_back_puts_the_previous_item_back() {
        let m = Mock::with(&[]);
        let s = store(&m);
        assert!(s.set("a", "1") && s.set("b", "2"));
        *m.lose_in_vault_writes.lock().unwrap() = Some("b".into());
        assert!(matches!(s.delete("a"), Deleted::Failed(_)));
        assert_eq!(m.vault().len(), 2, "both secrets are still there");
    }

    #[test]
    fn a_failed_write_is_undone_in_memory() {
        let m = Mock::with(&[]);
        let s = store(&m);
        assert!(s.set("a", "1"));
        m.fail_set.lock().unwrap().push(V.into());
        assert!(!s.set("a", "2"), "the caller sees the failure");
        assert!(!s.set("b", "3"));
        assert_eq!(s.get("a").as_deref(), Some("1"), "the previous value is back");
        assert_eq!(s.get("b"), None);
    }

    #[test]
    fn an_item_that_is_not_ours_is_never_overwritten() {
        for foreign in ["not json", r#"{"v":2,"secrets":{}}"#, r#"["x"]"#] {
            let m = Mock::with(&[(V, foreign)]);
            let s = store(&m);
            assert!(!s.set("a", "1"));
            assert_eq!(m.items.lock().unwrap().get(V).map(String::as_str), Some(foreign));
            assert!(!s.migrate(&accts(&["a"])));
        }
    }

    #[test]
    fn a_refused_old_item_read_is_not_remembered_as_missing() {
        let m = Mock::with(&[("p1", "k1")]);
        m.fail_get.lock().unwrap().push("p1".into());
        let s = store(&m);
        assert_eq!(s.get("p1"), None, "refused now");
        assert!(s.try_get("p1").is_err());
        m.fail_get.lock().unwrap().clear();
        assert_eq!(s.get("p1").as_deref(), Some("k1"), "found once the keychain answers");
        assert_eq!(s.try_get("p1"), Ok(Some("k1".into())));
    }

    #[test]
    fn a_denied_read_is_not_asked_again_by_a_get_but_a_set_asks_again() {
        let m = Mock::with(&[]);
        m.fail_get.lock().unwrap().push(V.into());
        let s = store(&m);
        for _ in 0..4 {
            assert_eq!(s.get("a"), None);
        }
        assert_eq!(m.reads(V), 1, "gets do not re-prompt");
        assert!(!s.set("a", "1"), "still denied");
        assert_eq!(m.reads(V), 2, "the write asked again");
        // The user allows it this time: the key goes into the keychain, not the caller's fallback.
        m.fail_get.lock().unwrap().clear();
        assert!(s.set("a", "1"));
        assert_eq!(m.vault().get("a").map(String::as_str), Some("1"));
    }

    #[test]
    fn a_set_supersedes_the_old_item_so_a_later_migration_is_not_stuck() {
        // An earlier migration failed (one old item was refused); the user then changed a key.
        let m = Mock::with(&[("p1", "old-1"), ("p2", "old-2")]);
        m.fail_get.lock().unwrap().push("p2".into());
        let s = store(&m);
        assert!(!s.migrate(&accts(&["p1", "p2"])));
        assert!(s.set("p1", "new-1"));
        assert!(!m.has("p1"), "the stale old item is gone");
        m.fail_get.lock().unwrap().clear();
        let s2 = store(&m);
        assert!(s2.migrate(&accts(&["p1", "p2"])), "no differing values left to get stuck on");
        assert_eq!(s2.get("p1").as_deref(), Some("new-1"));
        assert_eq!(s2.get("p2").as_deref(), Some("old-2"));
        assert!(!m.has("p2"));
    }

    #[test]
    fn concurrent_writes_keep_every_value() {
        let m = Mock::with(&[]);
        let s = Arc::new(store(&m));
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || assert!(s.set(&format!("acct-{i}"), &format!("val-{i}"))))
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        let stored = m.vault();
        for i in 0..16 {
            assert_eq!(stored.get(&format!("acct-{i}")), Some(&format!("val-{i}")));
            assert_eq!(s.get(&format!("acct-{i}")), Some(format!("val-{i}")));
        }
    }

    #[test]
    fn delete_removes_it_everywhere_and_it_does_not_come_back() {
        let m = Mock::with(&[("p1", "k1")]);
        let s = store(&m);
        assert_eq!(s.delete("p1"), Deleted::Removed);
        assert!(!m.has("p1"));
        assert_eq!(s.get("p1"), None);
        assert!(s.set("p2", "k2"));
        assert_eq!(s.delete("p2"), Deleted::Removed);
        assert!(!m.vault().contains_key("p2"));
        assert_eq!(store(&m).get("p2"), None);
    }

    /// pb-20261203-25: a delete says what happened, and a failed one leaves the old item alone.
    #[test]
    fn a_failed_vault_commit_keeps_the_old_item_and_says_so() {
        // The combined item holds "a" AND an old per-account item still exists for it.
        let m = Mock::with(&[("a", "old"), (V, &render(&HashMap::from([("a".into(), "new".into()), ("b".into(), "2".into())])))]);
        let s = store(&m);
        m.fail_set.lock().unwrap().push(V.into());
        let out = s.delete("a");
        assert!(matches!(out, Deleted::Failed(_)), "{out:?}");
        assert!(m.has("a"), "the old per-account item is NOT deleted when the vault write failed");
        assert_eq!(m.vault().get("a").map(String::as_str), Some("new"), "the combined item still holds it");
        assert!(out.into_result().unwrap_err().to_string().starts_with("could not remove from the keychain"));
        // The write recovers: the same delete now goes through.
        m.fail_set.lock().unwrap().clear();
        assert_eq!(s.delete("a"), Deleted::Removed);
        assert!(!m.has("a") && !m.vault().contains_key("a"));
    }

    #[test]
    fn a_vault_that_does_not_read_back_is_a_failed_delete_and_keeps_the_old_item() {
        let m = Mock::with(&[("a", "old")]);
        let s = store(&m);
        assert!(s.set("b", "2") && s.set("a", "1"));
        assert!(!m.has("a"), "set superseded the old item");
        m.items.lock().unwrap().insert("a".into(), "old-again".into());
        *m.lose_in_vault_writes.lock().unwrap() = Some("b".into());
        assert!(matches!(s.delete("a"), Deleted::Failed(_)));
        assert!(m.has("a"), "the old item stays");
        assert_eq!(m.vault().len(), 2, "the previous combined item was put back");
    }

    #[test]
    fn an_unreadable_or_foreign_vault_is_a_failed_delete_and_touches_nothing() {
        let m = Mock::with(&[("a", "old"), (V, &render(&HashMap::from([("a".into(), "1".into())])))]);
        m.fail_get.lock().unwrap().push(V.into());
        let out = store(&m).delete("a");
        assert!(matches!(out, Deleted::Failed(_)), "{out:?}");
        assert!(m.has("a") && m.has(V), "nothing was deleted");
        let m = Mock::with(&[("a", "old"), (V, "not ours")]);
        assert!(matches!(store(&m).delete("a"), Deleted::Failed(_)));
        assert!(m.has("a") && m.has(V));
    }

    #[test]
    fn a_failed_old_item_delete_is_a_failed_delete() {
        let m = Mock::with(&[("a", "old"), (V, &render(&HashMap::from([("a".into(), "1".into())])))]);
        m.fail_delete.lock().unwrap().push("a".into());
        let s = store(&m);
        let out = s.delete("a");
        assert!(matches!(out, Deleted::Failed(_)), "{out:?}");
        assert_eq!(m.vault().get("a").map(String::as_str), Some("1"), "the current value is put back in the combined item");
        assert!(m.has("a"), "the old item stays");
        assert_eq!(s.get("a").as_deref(), Some("1"), "and the current value wins over the stale old item");
    }

    #[test]
    fn deleting_what_is_not_there_is_not_found_and_reserved_names_are_untouched() {
        let m = Mock::with(&[(V, &render(&HashMap::from([("b".into(), "2".into())])))]);
        let s = store(&m);
        s.stop_legacy_fallback();
        assert_eq!(s.delete("nope"), Deleted::NotFound);
        assert_eq!(s.delete(V), Deleted::NotFound, "the reserved account is not a secret");
        assert_eq!(m.vault().len(), 1);
        assert!(!m.log.lock().unwrap().iter().any(|l| l == &format!("delete {V}")));
    }

    #[test]
    fn a_failed_delete_message_holds_no_secret() {
        let m = Mock::with(&[(V, &render(&HashMap::from([("a".into(), "SECRET-DEL".into())])))]);
        m.fail_set.lock().unwrap().push(V.into());
        let msg = format!("{:?}", store(&m).delete("a"));
        assert!(!msg.contains("SECRET"), "{msg}");
    }

    #[test]
    fn after_a_full_migration_old_items_are_no_longer_read() {
        let m = Mock::with(&[("p1", "k1")]);
        let s = store(&m);
        assert!(s.migrate(&accts(&["p1"])));
        let before = m.log.lock().unwrap().len();
        assert_eq!(s.get("unknown"), None);
        assert_eq!(m.log.lock().unwrap().len(), before, "a miss does not touch the keychain");
    }

    #[test]
    fn foreign_reads_use_the_other_scopes_combined_item_then_its_old_item() {
        let m = Mock::with(&[
            ("secrets-v1", &render(&HashMap::from([("p1".into(), "in-vault".into())]))),
            ("p2", "old-item"),
        ]);
        let s = Store::new(m.clone(), true, "secrets-v1#s1".to_owned());
        assert_eq!(s.get_foreign("secrets-v1", "p1"), Ok(Some("in-vault".into())));
        assert_eq!(s.get_foreign("secrets-v1", "p2"), Ok(Some("old-item".into())));
        assert_eq!(s.get_foreign("secrets-v1", "p3"), Ok(None));
        m.fail_get.lock().unwrap().push("secrets-v1".into());
        assert!(s.get_foreign("secrets-v1", "p1").is_err(), "an unreadable item is an error, not 'nothing to copy'");
    }

    #[test]
    fn without_the_combined_item_each_account_keeps_its_own_item() {
        let m = Mock::with(&[("p1", "k1")]);
        let s = Store::new(m.clone(), false, V.to_owned());
        assert_eq!(s.get("p1").as_deref(), Some("k1"));
        assert!(s.set("p2", "k2"));
        assert!(m.has("p2") && !m.has(V));
        assert_eq!(s.delete("p1"), Deleted::Removed);
        assert!(!m.has("p1"));
        assert!(s.migrate(&accts(&["p1"])), "nothing to migrate");
    }

    /// What this module logs (`warn`) never holds a secret value, on any failure path.
    #[test]
    fn secrets_are_never_logged() {
        LOG.with(|l| l.borrow_mut().clear());
        // Differing values, a refused write, an item that is not ours, a refused delete and read.
        let m = Mock::with(&[("p1", "SECRET-OLD"), ("p2", "SECRET-TWO"), (V, &render(&HashMap::from([("p1".into(), "SECRET-NEW".into())])))]);
        let s = store(&m);
        s.migrate(&accts(&["p1", "p2"]));
        m.fail_set.lock().unwrap().push(V.into());
        s.set("p3", "SECRET-THREE");
        let m2 = Mock::with(&[("p9", "SECRET-NINE"), (V, "SECRET-JUNK")]);
        let s2 = store(&m2);
        s2.set("p4", "SECRET-FOUR");
        s2.migrate(&accts(&["p9"]));
        let m3 = Mock::with(&[("p5", "SECRET-FIVE")]);
        m3.fail_delete.lock().unwrap().push("p5".into());
        store(&m3).migrate(&accts(&["p5"]));
        m3.fail_get.lock().unwrap().push("p5".into());
        store(&m3).migrate(&accts(&["p5"]));
        *m3.drop_vault_writes.lock().unwrap() = true;
        store(&Mock::with(&[("p6", "SECRET-SIX")])).migrate(&accts(&["p6"]));
        let out = LOG.with(|l| l.borrow().join("\n"));
        assert!(out.matches("secrets:").count() >= 5, "the failure paths said something: {out}");
        assert!(!out.contains("SECRET"), "a secret reached the log: {out}");
    }

    #[test]
    fn the_test_keychain_is_in_memory() {
        Os.set("pb-test-in-memory", "v").unwrap();
        assert_eq!(Os.get("pb-test-in-memory"), Ok(Some("v".into())));
        Os.delete("pb-test-in-memory").unwrap();
        assert_eq!(Os.get("pb-test-in-memory"), Ok(None));
    }
}
