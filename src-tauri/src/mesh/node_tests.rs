//! End-to-end mesh tests: real nodes talking WebSocket on localhost.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use super::keys::{KeyStore, MemKeyStore};
use super::node::{choose_hop, hop_with_preference};
use super::wire::LinkReport;
use super::{Mesh, RpcHandler};
use crate::db::{Db, new_id};

const PASS: &str = "correct horse battery";

struct Node {
    mesh: Mesh,
    db: Arc<Db>,
    keys: Arc<dyn KeyStore>,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    /// LAST, so it drops after the database and mesh above have let go of their files.
    _dir: crate::test_support::TestDir,
}

impl Drop for Node {
    /// Stop the mesh's tasks, then close the database file, before the folder goes: nothing may
    /// hold a file in it (Windows will not delete an open file).
    fn drop(&mut self) {
        self.mesh.stop();
        self.db.release_files();
    }
}

struct Echo;

#[async_trait::async_trait]
impl RpcHandler for Echo {
    async fn call(&self, from: String, method: String, params: Value) -> Result<Value> {
        Ok(json!({ "from": from, "method": method, "params": params }))
    }
}

fn node(name: &str) -> Node {
    node_with_keys(name, Arc::new(MemKeyStore::default()))
}

fn node_with_keys(name: &str, keys: Arc<dyn KeyStore>) -> Node {
    let dir = crate::test_support::TestDir::new("pb-mesh", name);
    let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
    let mesh = Mesh::new(db.clone(), dir.to_path_buf(), keys.clone()).unwrap();
    mesh.set_config(Some(name), Some("127.0.0.1:0"), None).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev = events.clone();
    mesh.set_ui(Arc::new(move |n: &str, p: Value| ev.lock().unwrap().push((n.to_owned(), p))));
    mesh.set_handler(Arc::new(Echo));
    Node { mesh, db, keys, events, _dir: dir }
}

/// A node's folder is gone once the node is dropped (see `a_dropped_node_leaves_no_directory_behind`
/// in the app tests: the same leak, in the mesh crate's own tests).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_node_leaves_no_directory_behind() {
    let tag = format!("leak-{}", new_id());
    assert_eq!(crate::test_support::dirs_named(&tag), 0);
    {
        let n = node(&tag);
        assert_eq!(crate::test_support::dirs_named(&tag), 1, "the folder exists while the node lives");
        assert!(a_dir(&n).join("db.sqlite").exists());
    }
    assert_eq!(crate::test_support::dirs_named(&tag), 0, "dropping the node removes its folder");
}

async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !f() {
        if t0.elapsed() > Duration::from_secs(secs) {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn url(n: &Node) -> String {
    until("listener", 5, || n.mesh.bound_port().is_some()).await;
    format!("127.0.0.1:{}", n.mesh.bound_port().unwrap())
}

fn pending(n: &Node) -> Vec<Value> {
    n.mesh.status()["pending"].as_array().cloned().unwrap_or_default()
}

/// `joiner` asks to join through `via`; `via` approves after checking the codes match.
async fn admit(via: &Node, joiner: &Node) {
    joiner.mesh.join(&url(via).await, PASS, &joiner.mesh.name()).unwrap();
    until("join request", 10, || !pending(via).is_empty()).await;
    let req = pending(via)[0].clone();
    until("joiner code", 5, || joiner.mesh.status()["joining"]["code"].is_string()).await;
    assert_eq!(req["code"], joiner.mesh.status()["joining"]["code"], "both sides show the same code");
    via.mesh.approve(req["nodeId"].as_str().unwrap()).await.unwrap();
    until("membership", 10, || joiner.mesh.is_member()).await;
}

fn member_state(n: &Node, id: &str) -> String {
    n.mesh.status()["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["nodeId"] == id)
        .map(|m| m["state"].as_str().unwrap().to_owned())
        .unwrap_or_default()
}

fn member_field(n: &Node, id: &str, key: &str) -> Option<String> {
    n.mesh.status()["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["nodeId"] == id)
        .and_then(|m| m[key].as_str().map(str::to_owned))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn join_sync_relay_and_rpc() {
    let (a, b, c) = (node("alpha"), node("bravo"), node("charlie"));

    // A provider key on A before the mesh exists still reaches the others, sealed.
    let p = crate::db::Provider {
        id: "prov-a".into(),
        name: "Prov".into(),
        kind: crate::db::ProviderKind::Anthropic,
        base_url: "http://example".into(),
        has_key: false,
            auth_mode: Default::default(),
            claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
    a.db.upsert_provider(&p, None).unwrap();
    a.keys.set("prov-a", "sk-alpha");

    a.mesh.create(PASS, "alpha").unwrap();
    assert!(a.mesh.is_member());
    let conv = a.db.create_conversation(None).unwrap();
    a.db.update_conversation(&conv.id, Some("made on alpha"), None, None).unwrap();

    admit(&a, &b).await;
    until("chat on bravo", 10, || b.db.get_conversation(&conv.id).unwrap().is_some()).await;
    until("key on bravo", 10, || b.keys.get("prov-a").as_deref() == Some("sk-alpha")).await;
    assert_eq!(b.db.list_providers().unwrap().len(), 1);

    // C joins through B. A and C can't reach each other, so they talk through B.
    a.mesh.block_direct(c.mesh.node_id());
    c.mesh.block_direct(a.mesh.node_id());
    admit(&b, &c).await;
    let cid = c.mesh.node_id().to_owned();
    until("chat on charlie", 10, || c.db.get_conversation(&conv.id).unwrap().is_some()).await;
    until("alpha reaches charlie via bravo", 20, || member_state(&a, &cid) == "relay").await;

    let r = a.mesh.rpc(&cid, "echo", json!({ "x": 1 })).await.unwrap();
    assert_eq!(r["from"], a.mesh.node_id());
    assert_eq!(r["params"]["x"], 1);

    // Edits flow both ways, live.
    c.db.update_conversation(&conv.id, Some("renamed on charlie"), None, None).unwrap();
    until("rename reaches alpha", 10, || {
        a.db.get_conversation(&conv.id).unwrap().unwrap().title == "renamed on charlie"
    })
    .await;
    assert!(a.events.lock().unwrap().iter().any(|(n, _)| n == "mesh://changed"));

    // Live events reach every member, relayed ones included.
    a.mesh.broadcast_event("code://event", json!({ "codeSessionId": "s1", "event": { "type": "notice", "message": "hi" } }));
    until("event on charlie", 10, || c.events.lock().unwrap().iter().any(|(n, p)| n == "code://event" && p["codeSessionId"] == "s1")).await;

    // Attachments are fetched from a peer on demand.
    let att = crate::attachments::ingest(&a.db, &a_dir(&a), "note.txt", b"hello from alpha").unwrap();
    until("attachment row on charlie", 10, || c.db.get_attachment(&att.id).unwrap().is_some()).await;
    let got = c.db.get_attachment(&att.id).unwrap().unwrap();
    let path = c.mesh.ensure_file(&got.sha256, &got.name).await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"hello from alpha");

    // Removing a member cuts it off and rotates the data key.
    a.mesh.remove(&cid).unwrap();
    until("charlie stops", 10, || !c.mesh.running()).await;
    until("bravo gets the new key", 10, || {
        b.keys.get("mesh:data_key").is_some_and(|k| k.starts_with("2:"))
    })
    .await;
    assert_eq!(member_state(&b, &cid), "removed");
}

fn a_dir(n: &Node) -> std::path::PathBuf {
    // The attachment store sits next to the database in tests.
    let p: String = n.db.with_conn(|c| c.query_row("PRAGMA database_list", [], |r| r.get(2))).unwrap();
    std::path::Path::new(&p).parent().unwrap().to_path_buf()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_passphrase_fails_to_join() {
    let (a, d) = (node("alpha2"), node("delta"));
    a.mesh.create(PASS, "alpha2").unwrap();
    d.mesh.join(&url(&a).await, "not the passphrase", "delta").unwrap();
    until("join failure", 10, || d.mesh.status()["joining"]["status"] == "failed").await;
    assert!(pending(&a).is_empty());
    assert!(!d.mesh.is_member());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_streams_show_live_and_survive_a_lost_streamer() {
    let (a, b) = (node("alpha3"), node("bravo3"));
    a.mesh.create(PASS, "alpha3").unwrap();
    admit(&a, &b).await;
    let conv = a.db.create_conversation(None).unwrap();
    let u = a.db.insert_message(&conv.id, None, "user", "q", None, &[]).unwrap();
    let r = a.db.insert_message(&conv.id, Some(&u), "assistant", "", None, &[]).unwrap();
    until("reply row on bravo", 10, || b.db.list_messages(&conv.id).unwrap().len() == 2).await;

    a.mesh.chat_event(&conv.id, json!({ "type": "started", "userMessageId": u, "assistantMessageId": r }));
    a.mesh.chat_event(&conv.id, json!({ "type": "text", "text": "partial " }));
    a.mesh.chat_event(&conv.id, json!({ "type": "text", "text": "answer" }));
    until("stream on bravo", 10, || b.mesh.remote_streams().first().is_some_and(|s| s.text == "partial answer")).await;

    // Alpha vanishes mid-reply: bravo keeps what arrived and marks it interrupted.
    a.mesh.stop();
    until("interrupted reply saved", 30, || {
        b.db.list_messages(&conv.id).unwrap().last().is_some_and(|m| m.content == "partial answer" && m.error.is_some())
    })
    .await;
    assert!(b.mesh.remote_streams().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn members_find_each_other_through_gossip() {
    let (a, b, c) = (node("alpha4"), node("bravo4"), node("charlie4"));
    a.mesh.create(PASS, "alpha4").unwrap();
    admit(&a, &b).await;
    // C only ever learns B's address; B tells everyone where it reached C.
    admit(&b, &c).await;
    let cid = c.mesh.node_id().to_owned();
    until("alpha connects to charlie directly", 20, || member_state(&a, &cid) == "direct").await;
    // Versions and OS reach every member through link reports, relayed or not.
    let version = env!("CARGO_PKG_VERSION");
    until("alpha learns charlie's version", 20, || member_field(&a, &cid, "appVersion").as_deref() == Some(version)).await;
    assert_eq!(member_field(&a, a.mesh.node_id(), "appVersion").as_deref(), Some(version));
    assert_eq!(member_field(&a, &cid, "os").as_deref(), Some(std::env::consts::OS), "same report as the version");
    assert_eq!(member_field(&a, a.mesh.node_id(), "os").as_deref(), Some(std::env::consts::OS));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passphrase_mismatch_with_a_member_is_reported_and_fixed() {
    let a = node("pa");
    let b = node("pb");
    a.mesh.create(PASS, "pa").unwrap();
    admit(&a, &b).await;
    let a_id = a.mesh.node_id().to_owned();
    until("connected", 10, || member_state(&b, &a_id) == "direct").await;
    assert!(b.mesh.status()["problem"].is_null());

    // Another instance overwrote this computer's passphrase (the 0.7.1 bug).
    b.mesh.stop();
    b.keys.set("mesh:passphrase", "some other passphrase");
    b.mesh.start();
    until("auth problem", 20, || b.mesh.status()["problem"]["kind"] == "auth").await;
    let st = b.mesh.status();
    let a_row = st["members"].as_array().unwrap().iter().find(|m| m["nodeId"] == a_id.as_str()).unwrap();
    assert_eq!(a_row["authFailed"], true);
    assert_eq!(st["problem"]["title"], "pa rejected this computer's passphrase");
    let errors = |n: &Node| n.events.lock().unwrap().iter().filter(|(e, _)| e == "mesh://error").count();
    let announced = errors(&b);
    assert_eq!(announced, 1, "announced once");

    b.mesh.set_passphrase(PASS).unwrap();
    until("reconnected", 40, || member_state(&b, &a_id) == "direct").await;
    assert!(b.mesh.status()["problem"].is_null());
    assert_eq!(errors(&b), announced, "fixing it announces nothing new");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_that_leaves_drops_off_every_list() {
    let (a, b, c) = (node("alpha5"), node("bravo5"), node("charlie5"));
    a.mesh.create(PASS, "alpha5").unwrap();
    admit(&a, &b).await;
    admit(&a, &c).await;
    let cid = c.mesh.node_id().to_owned();
    until("bravo reaches charlie", 20, || b.mesh.connected(&cid)).await;

    c.mesh.leave().await.unwrap();
    assert!(!c.mesh.is_member());
    for (n, who) in [(&a, "alpha"), (&b, "bravo")] {
        until(&format!("{who} learns charlie left"), 10, || {
            super::members::get(&n.db, &cid).unwrap().is_some_and(|m| m.is_removed())
        })
        .await;
        until(&format!("charlie gone from {who}'s list"), 10, || member_state(n, &cid).is_empty()).await;
        until(&format!("{who} disconnects from charlie"), 10, || !n.mesh.connected(&cid)).await;
    }

    // It can ask to join again, like any new computer.
    admit(&b, &c).await;
    until("charlie back on alpha", 20, || a.mesh.connected(&cid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_member_can_decide_a_join_request() {
    let (a, b, c, d) = (node("alpha5"), node("bravo5"), node("charlie5"), node("delta5"));
    a.mesh.create(PASS, "alpha5").unwrap();
    admit(&a, &b).await;

    // C asks A; B, which C never contacted, sees the request with the same code and approves it.
    c.mesh.join(&url(&a).await, PASS, "charlie5").unwrap();
    let cid = c.mesh.node_id().to_owned();
    until("request on bravo", 10, || pending(&b).iter().any(|r| r["nodeId"] == cid.as_str())).await;
    until("joiner code", 5, || c.mesh.status()["joining"]["code"].is_string()).await;
    let seen = pending(&b).into_iter().find(|r| r["nodeId"] == cid.as_str()).unwrap();
    assert_eq!(seen["code"], c.mesh.status()["joining"]["code"], "the approver compares the joiner's code");
    assert_eq!(seen["host"], a.mesh.node_id());
    b.mesh.approve(&cid).await.unwrap();
    until("charlie joins", 10, || c.mesh.is_member()).await;
    let rec = crate::mesh::members::get(&c.db, &cid).unwrap().unwrap();
    assert_eq!(rec.approver, b.mesh.node_id(), "the admission is bravo's, not the host's");
    until("request clears everywhere", 10, || pending(&a).is_empty() && pending(&b).is_empty()).await;
    until("alpha lists charlie", 10, || member_state(&a, &cid) != "").await;

    // Any member can turn a request away as well.
    d.mesh.join(&url(&a).await, PASS, "delta5").unwrap();
    let did = d.mesh.node_id().to_owned();
    until("request on charlie", 10, || pending(&c).iter().any(|r| r["nodeId"] == did.as_str())).await;
    c.mesh.reject(&did).await.unwrap();
    until("delta is turned away", 10, || d.mesh.status()["joining"]["status"] == "rejected").await;
    assert!(!d.mesh.is_member());
    until("request clears", 10, || pending(&a).is_empty() && pending(&c).is_empty()).await;
    assert!(c.mesh.approve(&did).await.is_err(), "a decided request can't be approved");
}

/// pb-20261203-23: a phone approves nothing. Not through `admit_record`, not through `mesh.admit`,
/// whatever role the record admits; a computer's signature still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_signed_admission_is_refused() {
    use patchbay_mesh::member::PHONE_CANNOT_APPROVE;
    let (a, b, d) = (node("alpha-ph"), node("bravo-ph"), node("delta-ph"));
    a.mesh.create(PASS, "alpha-ph").unwrap();
    admit(&a, &b).await;
    // A phone is a member A trusts (admitted by A, a computer).
    let phone = patchbay_mesh::keys::Identity::generate().unwrap();
    // Signed by A, as a real admission is (a record signed by anyone else is refused on arrival).
    let rec = a.mesh.admitted_by_me_for_test(
        "phone-1", "pocket", &phone.sign_pub_hex(), &phone.noise_pub_hex(), Some(crate::mesh::members::ROLE_REMOTE),
    );
    crate::mesh::members::upsert(&a.db, &rec).unwrap();

    d.mesh.join(&url(&a).await, PASS, "delta-ph").unwrap();
    let did = d.mesh.node_id().to_owned();
    until("request on alpha", 10, || pending(&a).iter().any(|r| r["nodeId"] == did.as_str())).await;
    {
        let role = None;
        let by_phone = a.mesh.signed_admission_for_test(&did, "phone-1", &phone, role);
        let err = format!("{:#}", a.mesh.admit_record_for_test(by_phone.clone()).unwrap_err());
        assert!(err.contains(PHONE_CANNOT_APPROVE), "admit_record: {err}");
        let err = format!("{:#}", a.mesh.serve_rpc_for_test("phone-1", "mesh.admit", json!({ "record": by_phone })).await.unwrap_err());
        assert!(err.contains(PHONE_CANNOT_APPROVE), "mesh.admit: {err}");
        // Sync verify refuses the same record.
        assert!(crate::mesh::members::verify_record(&a.db, &by_phone).is_err(), "sync verify");
    }
    assert!(!d.mesh.is_member());
    // A computer's signature still works, but only once B has heard of the request: the host announces it.
    until("request on bravo", 30, || pending(&b).iter().any(|r| r["nodeId"] == did.as_str())).await;
    b.mesh.approve(&did).await.unwrap();
    until("delta joins", 10, || d.mesh.is_member()).await;
}

/// pb-20261203-28 (B1): older builds stored and synced member rows they never verified, e.g. an
/// admission signed by a phone. A new computer joining through such a node still joins and syncs,
/// does not store or trust that row, and every other row arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_legacy_unverified_member_row_does_not_stop_a_new_computer_from_joining() {
    use patchbay_mesh::keys::Identity;
    let (a, b) = (node("alpha-legacy"), node("bravo-legacy"));
    a.mesh.create(PASS, "alpha-legacy").unwrap();
    // A valid phone, and a computer "admitted" by that phone as pre-#596 builds allowed.
    let phone = Identity::generate().unwrap();
    let phone_rec = a.mesh.admitted_by_me_for_test(
        "phone-1", "pocket", &phone.sign_pub_hex(), &phone.noise_pub_hex(), Some(crate::mesh::members::ROLE_REMOTE),
    );
    crate::mesh::members::upsert(&a.db, &phone_rec).unwrap();
    let old = Identity::generate().unwrap();
    let mesh_id = phone_rec.mesh_id.clone();
    let legacy = crate::mesh::members::Member::admit(
        "phone-1", &phone, &mesh_id, "old-desk", "old desk", &old.sign_pub_hex(), &old.noise_pub_hex(), None,
    );
    crate::mesh::members::upsert(&a.db, &legacy).unwrap();
    let conv = a.db.create_conversation(None).unwrap();

    admit(&a, &b).await;
    until("b is a member", 15, || b.mesh.is_member()).await;
    until("the conversation reaches b", 15, || b.db.get_conversation(&conv.id).unwrap().is_some()).await;
    assert!(crate::mesh::members::get(&b.db, "old-desk").unwrap().is_none(), "b did not store the unverified row");
    for id in [a.mesh.node_id(), "phone-1", b.mesh.node_id()] {
        assert!(crate::mesh::members::get(&b.db, id).unwrap().is_some(), "{id} reached b");
    }
    // Still a working link.
    let conv2 = a.db.create_conversation(None).unwrap();
    until("a later row reaches b", 15, || b.db.get_conversation(&conv2.id).unwrap().is_some()).await;
}

/// pb-20261203-29: a removed member rejoins although this computer's clock is behind the one that
/// admitted it. The new admission is `max(now, stored + 1)`, so it still replaces the removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_member_rejoins_when_the_approving_clock_is_behind() {
    let (a, c) = (node("alpha-sk"), node("charlie-sk"));
    a.mesh.create(PASS, "alpha-sk").unwrap();
    admit(&a, &c).await;
    let cid = c.mesh.node_id().to_owned();
    a.mesh.remove(&cid).unwrap();
    until("charlie stops", 10, || !c.mesh.running()).await;
    // Alpha's stored removal carries an admitted_at an hour ahead of alpha's clock.
    let stored = a.mesh.store_removed_ahead_for_test(&cid, 3_600_000);
    c.mesh.leave().await.unwrap();
    admit(&a, &c).await;
    let rec = crate::mesh::members::get(&a.db, &cid).unwrap().unwrap();
    assert!(!rec.is_removed(), "the rejoin replaced the removal");
    assert_eq!(rec.admitted_at, stored + 1, "max(now, stored + 1)");
    until("charlie holds the new record", 10, || {
        crate::mesh::members::get(&c.db, &cid).unwrap().is_some_and(|m| !m.is_removed() && m.admitted_at == stored + 1)
    })
    .await;
}

fn provider_row(db: &Db, id: &str) {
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

/// pb-20261204-10: removing a synced key removes it from every computer, an older computer refuses the whole
/// removal first (naming it, touching nothing), and a key typed afterwards syncs back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_removal_reaches_the_other_computer_and_an_older_one_blocks_it_up_front() {
    use crate::mesh::secrets;
    let (a, b) = (node("alpha-rm"), node("bravo-rm"));
    a.mesh.create(PASS, "alpha-rm").unwrap();
    admit(&a, &b).await;
    let bid = b.mesh.node_id().to_owned();
    provider_row(&a.db, "p1");
    a.keys.set("p1", "sk-live");
    a.mesh.secrets_changed();
    until("the key reaches bravo", 10, || b.keys.get("p1").as_deref() == Some("sk-live")).await;
    // Bravo announced support in its Hello when it joined.
    until("bravo announced support", 10, || a.mesh.check_secret_removal("p1").is_ok()).await;

    // An older computer (or one never seen): the WHOLE removal is refused, naming it, and nothing changes.
    a.mesh.pretend_legacy(&bid);
    let err = a.mesh.check_secret_removal("p1").unwrap_err().to_string();
    assert_eq!(err, "Update bravo-rm first. Rotate the key at the provider now if it leaked.");
    assert_eq!(a.keys.get("p1").as_deref(), Some("sk-live"), "this keychain is untouched");
    assert_eq!(b.keys.get("p1").as_deref(), Some("sk-live"), "so is the other computer's");
    assert!(secrets::has_synced_secret(&a.db, "p1").unwrap(), "and the row is still a real secret");
    a.mesh.forget_legacy(&bid);
    // A Hello without the feature (a downgrade) counts as unsupported again, even if the stored flag still says yes.
    a.mesh.note_secret_removal_support_for_test(&bid, false);
    a.db.set_setting(&format!("mesh.secret_removal_support.{bid}"), "1").unwrap();
    assert!(a.mesh.check_secret_removal("p1").unwrap_err().to_string().starts_with("Update bravo-rm first."));
    a.mesh.note_secret_removal_support_for_test(&bid, true);

    // Supported: the user removes it on alpha; bravo's copy goes, and a restart-like reseal brings nothing back.
    a.mesh.check_secret_removal("p1").unwrap();
    a.keys.delete("p1");
    a.mesh.secret_removed("p1").unwrap();
    until("the key leaves bravo", 10, || b.keys.get("p1").is_none()).await;
    b.mesh.secrets_changed();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((a.keys.get("p1"), b.keys.get("p1")), (None, None), "nothing resurrects it");

    // A key typed on bravo afterwards reaches alpha.
    b.keys.set("p1", "sk-new");
    secrets::note_local_write(&b.db, "p1").unwrap();
    b.mesh.secrets_changed();
    until("the new key reaches alpha", 10, || a.keys.get("p1").as_deref() == Some("sk-new")).await;
}

/// A phone holds no secrets and syncs nothing: it never blocks a removal, and a marker has nothing to install there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_never_blocks_a_key_removal() {
    use crate::mesh::members::{Member, ROLE_REMOTE};
    let a = node("alpha-ph2");
    a.mesh.create(PASS, "alpha-ph2").unwrap();
    provider_row(&a.db, "p1");
    a.keys.set("p1", "sk-live");
    a.mesh.secrets_changed();
    let phone = patchbay_mesh::keys::Identity::generate().unwrap();
    let mesh_id = crate::mesh::members::get(&a.db, a.mesh.node_id()).unwrap().unwrap().mesh_id;
    let rec = Member::admit(a.mesh.node_id(), &phone, &mesh_id, "phone-2", "pocket", &phone.sign_pub_hex(), &phone.noise_pub_hex(), Some(ROLE_REMOTE));
    crate::mesh::members::upsert(&a.db, &rec).unwrap();
    a.mesh.check_secret_removal("p1").unwrap();
}

/// A key the mesh never held, or that is only a marker already, has nothing to propagate: no gate, no marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_shared_means_no_gate() {
    let (a, b) = (node("alpha-ns"), node("bravo-ns"));
    a.mesh.create(PASS, "alpha-ns").unwrap();
    admit(&a, &b).await;
    a.mesh.pretend_legacy(b.mesh.node_id());
    a.mesh.check_secret_removal("never-shared").unwrap();
    // A key that exists here is shared state we may be behind on: no row is no proof, the gate still applies.
    a.keys.set("fresh", "sk-local");
    assert!(a.mesh.check_secret_removal("fresh").unwrap_err().to_string().starts_with("Update bravo-ns first."));
    // Alone in no mesh: also fine.
    let c = node("charlie-ns");
    c.mesh.check_secret_removal("p1").unwrap();
}

/// Support is read from the last Hello only: a computer that stops announcing it (a downgrade) counts as
/// unsupported again, and removing twice is a retry, not a new gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_hello_decides_and_a_second_removal_is_a_retry() {
    let (a, b) = (node("alpha-lh"), node("bravo-lh"));
    a.mesh.create(PASS, "alpha-lh").unwrap();
    admit(&a, &b).await;
    let bid = b.mesh.node_id().to_owned();
    provider_row(&a.db, "p1");
    a.keys.set("p1", "sk-live");
    a.mesh.secrets_changed();
    until("bravo announced support", 10, || a.mesh.check_secret_removal("p1").is_ok()).await;
    a.mesh.note_secret_removal_support_for_test(&bid, false); // its next Hello lacked the feature
    assert!(a.mesh.check_secret_removal("p1").unwrap_err().to_string().starts_with("Update bravo-lh first."));
    a.mesh.note_secret_removal_support_for_test(&bid, true);
    a.mesh.check_secret_removal("p1").unwrap();
    // First removal wrote the marker; a retry (after a swallowed-looking failure) passes the gate and is idempotent.
    a.keys.delete("p1");
    a.mesh.secret_removed("p1").unwrap();
    a.mesh.check_secret_removal("p1").unwrap();
    a.mesh.secret_removed("p1").unwrap();
    until("the key leaves bravo", 10, || b.keys.get("p1").is_none()).await;
}

/// pb-20261204-03: the host of a join refuses an approval that is not newer than the record it holds
/// (here a removal), leaves the stored row byte-for-byte alone, and still takes a valid newer one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_approval_does_not_overwrite_the_hosts_newer_record() {
    let (a, c) = (node("alpha-st"), node("charlie-st"));
    a.mesh.create(PASS, "alpha-st").unwrap();
    admit(&a, &c).await;
    let cid = c.mesh.node_id().to_owned();
    a.mesh.remove(&cid).unwrap();
    until("charlie stops", 10, || !c.mesh.running()).await;
    // The host's record of charlie is newer than anything this clock can sign now.
    a.mesh.store_removed_ahead_for_test(&cid, 3_600_000);
    c.mesh.leave().await.unwrap();
    c.mesh.join(&url(&a).await, PASS, &c.mesh.name()).unwrap();
    until("join request", 10, || pending(&a).iter().any(|r| r["nodeId"] == cid.as_str())).await;

    let held = crate::mesh::members::get(&a.db, &cid).unwrap().unwrap();
    assert!(held.is_removed());
    let stale = a.mesh.admitted_by_me_for_test(&cid, &held.name, &held.sign_pub, &held.noise_pub, held.role.as_deref());
    assert!(stale.admitted_at < held.admitted_at);
    let err = a.mesh.admit_record_for_test(stale).unwrap_err();
    assert!(format!("{err:#}").contains("not newer"), "{err:#}");
    assert_eq!(crate::mesh::members::get(&a.db, &cid).unwrap().unwrap(), held, "stored row unchanged");
    assert!(!c.mesh.is_member());

    // The host's own approval is bumped past the stored record (pb-20261203-29) and goes through.
    a.mesh.approve(&cid).await.unwrap();
    until("membership", 10, || c.mesh.is_member()).await;
    let now = crate::mesh::members::get(&a.db, &cid).unwrap().unwrap();
    assert!(!now.is_removed() && now.admitted_at == held.admitted_at + 1);
}

/// PR 4 note 1: what another node can enforce is read from its last Hello (`peer_enforces_*`), never from the flooded,
/// unsigned `LinkReport`. A grep guard: no code reads the report's `scopes` or `observer_role` fields (they are informational
/// only), so no authorization can come to depend on them again.
#[test]
fn no_authorization_reads_the_link_reports_claim_about_scopes_or_observers() {
    // Any field read of `.scopes` or `.observer_role` (whatever the binding is called, whatever follows it), not
    // just a few spellings: the LinkReport is built with `scopes:` / `observer_role:` and never read here.
    let src = include_str!("node.rs");
    for needle in [".scopes", ".observer_role"] {
        for (at, _) in src.match_indices(needle) {
            let next = src[at + needle.len()..].chars().next();
            let is_field_read = next.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            assert!(
                !is_field_read,
                "node.rs reads a LinkReport's ability claim near `{}`: read the node's last Hello instead",
                &src[at.saturating_sub(30)..(at + needle.len() + 10).min(src.len())]
            );
        }
    }
}

/// pb-20261204-10 PR 2: a keychain that will not let go of the mesh key is said out loud when a computer leaves.
#[derive(Default)]
struct StuckKeys {
    inner: MemKeyStore,
    stuck: std::sync::atomic::AtomicBool,
}

impl KeyStore for StuckKeys {
    fn get(&self, a: &str) -> Option<String> {
        self.inner.get(a)
    }
    fn set(&self, a: &str, v: &str) -> bool {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_with_a_keychain_that_will_not_let_go_says_so_and_a_retry_finishes() {
    let dir = crate::test_support::TestDir::new("pb-mesh", "stuck-leave");
    let db = Arc::new(Db::open(&dir.join("db.sqlite")).unwrap());
    let keys = Arc::new(StuckKeys::default());
    let mesh = Mesh::new(db.clone(), dir.to_path_buf(), keys.clone()).unwrap();
    mesh.set_config(Some("solo"), Some("127.0.0.1:0"), None).unwrap();
    mesh.create(PASS, "solo").unwrap();
    assert!(keys.get("mesh:passphrase").is_some() && keys.get("mesh:data_key").is_some());
    keys.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = mesh.leave().await.unwrap_err().to_string();
    assert!(err.starts_with("You left the mesh, but this computer could not remove its mesh key from your system's password store (Keychain, Credential Manager or keyring)"), "{err}");
    assert!(err.contains("mesh:passphrase") && err.contains("mesh:data_key"), "both are tried and named: {err}");
    assert!(!err.contains(PASS), "the passphrase is never in the message");
    assert!(!mesh.is_member(), "it did leave");
    assert!(keys.get("mesh:passphrase").is_some(), "and the keychain still holds the key, as the message says");
    keys.stuck.store(false, std::sync::atomic::Ordering::SeqCst);
    mesh.leave().await.unwrap();
    assert_eq!((keys.get("mesh:passphrase"), keys.get("mesh:data_key")), (None, None));
    mesh.stop();
    db.release_files();
}

/// Both mesh keys are tried even when the first is refused, and a refusal is returned (never a key).
#[test]
fn forgetting_the_mesh_keys_tries_both_and_names_what_would_not_go() {
    let keys = StuckKeys::default();
    keys.set("mesh:passphrase", "pass-value");
    keys.set("mesh:data_key", "key-value");
    assert_eq!(super::node::forget_mesh_keys(&keys), None);
    assert_eq!((keys.get("mesh:passphrase"), keys.get("mesh:data_key")), (None, None));
    keys.set("mesh:passphrase", "pass-value");
    keys.set("mesh:data_key", "key-value");
    keys.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
    let why = super::node::forget_mesh_keys(&keys).unwrap();
    assert_eq!(why, "mesh:passphrase: locked; mesh:data_key: locked");
}

/// A grep guard: nothing drops the outcome of deleting the mesh's keys (a removed computer included).
#[test]
fn no_code_deletes_the_mesh_keys_without_checking() {
    let src = include_str!("node.rs");
    for needle in [".delete(PASSPHRASE)", ".delete(DATA_KEY)"] {
        assert!(!src.contains(needle), "node.rs drops the outcome of `{needle}`: use forget_mesh_keys");
    }
}

/// pb-20261204-10 PR 2: a provider deleted on one computer leaves no key and no extra headers in the other's
/// keychain, through the real sync and `after_apply`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_deleted_on_another_computer_leaves_no_key_or_extras_here() {
    let extras = crate::providers::extras_account("p1");
    let (a, b) = (node("alpha-dp"), node("bravo-dp"));
    a.mesh.create(PASS, "alpha-dp").unwrap();
    admit(&a, &b).await;
    provider_row(&a.db, "p1");
    until("the provider reaches bravo", 10, || b.db.get_provider("p1").unwrap().is_some()).await;
    b.keys.set("p1", "sk-bravo");
    b.keys.set(&extras, "{\"headers\":[],\"query\":[]}");
    a.db.delete_provider("p1").unwrap();
    until("the deletion reaches bravo", 10, || b.db.get_provider("p1").unwrap().is_none()).await;
    until("bravo's key and extras are removed", 10, || b.keys.get("p1").is_none() && b.keys.get(&extras).is_none()).await;
    assert!(
        !b.events.lock().unwrap().iter().any(|(n, p)| n == "mesh://error" && p["kind"] == "key"),
        "a clean removal raises no error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_keychain_that_will_not_remove_a_deleted_providers_key_raises_a_key_error_on_that_computer() {
    let extras = crate::providers::extras_account("p1");
    let stuck = Arc::new(StuckKeys::default());
    let (a, b) = (node("alpha-dq"), node_with_keys("bravo-dq", stuck.clone()));
    a.mesh.create(PASS, "alpha-dq").unwrap();
    admit(&a, &b).await;
    provider_row(&a.db, "p1");
    until("the provider reaches bravo", 10, || b.db.get_provider("p1").unwrap().is_some()).await;
    stuck.set("p1", "sk-bravo-secret");
    stuck.set(&extras, "{\"headers\":[],\"query\":[]}");
    stuck.stuck.store(true, std::sync::atomic::Ordering::SeqCst);
    a.db.delete_provider("p1").unwrap();
    until("the key error on bravo", 10, || {
        b.events.lock().unwrap().iter().any(|(n, p)| n == "mesh://error" && p["kind"] == "key" && p["title"] == "Couldn't remove a deleted provider's key")
    })
    .await;
    let msg = b
        .events
        .lock()
        .unwrap()
        .iter()
        .find(|(n, p)| n == "mesh://error" && p["title"] == "Couldn't remove a deleted provider's key")
        .map(|(_, p)| p["message"].as_str().unwrap().to_owned())
        .unwrap();
    assert!(msg.contains("p1: locked") && msg.contains("your system's password store (Keychain, Credential Manager or keyring)"), "{msg}");
    assert!(!msg.contains("sk-bravo-secret"), "no secret in the message");
    assert_eq!(stuck.get("p1").as_deref(), Some("sk-bravo-secret"), "still there, as the message says");
}

// ---- relay preference (pure hop choice) ----

fn report(origin: &str, links: &[(&str, u32)]) -> LinkReport {
    LinkReport {
        origin: origin.to_owned(),
        ver: 1,
        links: links.iter().map(|(p, r)| ((*p).to_owned(), *r)).collect(),
        addrs: Vec::new(),
        peers: Vec::new(),
        remotes: Vec::new(),
        app_version: None,
        remote_versions: Default::default(),
        observer_role: true,
        scopes: true,
        os: None,
    }
}

fn direct(links: &[(&str, u64)]) -> Vec<(String, u64)> {
    links.iter().map(|(n, r)| ((*n).to_owned(), *r)).collect()
}

fn links(reports: Vec<LinkReport>) -> HashMap<String, LinkReport> {
    reports.into_iter().map(|r| (r.origin.clone(), r)).collect()
}

/// The hop choice exactly as it was before relay preference existed.
fn reference_shortest(
    me: &str,
    target: &str,
    direct: &[(String, u64)],
    links: &HashMap<String, LinkReport>,
) -> Option<String> {
    let mut dist: HashMap<String, (u64, String)> = HashMap::new();
    let mut queue: Vec<(u64, String, String)> =
        direct.iter().map(|(n, rtt)| (*rtt, n.clone(), n.clone())).collect();
    while let Some(i) = queue.iter().enumerate().min_by_key(|(_, q)| q.0).map(|(i, _)| i) {
        let (d, node, first) = queue.swap_remove(i);
        if dist.contains_key(&node) || node == me {
            continue;
        }
        dist.insert(node.clone(), (d, first.clone()));
        if node == target {
            return Some(first);
        }
        if let Some(r) = links.get(&node) {
            for (peer, rtt) in &r.links {
                if !dist.contains_key(peer) {
                    queue.push((d + *rtt as u64, peer.clone(), first.clone()));
                }
            }
        }
    }
    None
}

#[test]
fn empty_preference_keeps_the_previous_shortest_rtt_choice() {
    let d = direct(&[("a", 10), ("b", 10)]);
    let l = links(vec![report("a", &[("target", 5)]), report("b", &[("target", 5)])]);
    for _ in 0..20 {
        assert_eq!(
            hop_with_preference("me", "target", &d, &l, &[]),
            reference_shortest("me", "target", &d, &l)
        );
    }
    // Legacy queue order and deterministic node-id order disagree here: b comes first in the
    // queue, a is the smaller id. An empty preference must keep the legacy answer, b.
    let d = direct(&[("b", 10), ("a", 10)]);
    assert_eq!(hop_with_preference("me", "target", &d, &l, &[]).as_deref(), Some("b"));
    // Unique shortest path: the low-RTT hop, as before.
    let d = direct(&[("a", 10), ("b", 20)]);
    assert_eq!(hop_with_preference("me", "target", &d, &l, &[]).as_deref(), Some("a"));
}

#[test]
fn a_configured_preference_reaches_choose_hop() {
    let d = direct(&[("a", 5), ("b", 10)]);
    let l = links(vec![report("a", &[("target", 5)]), report("b", &[("target", 5)])]);
    // Empty: the legacy shortest-RTT hop. Non-empty: the preferred hop wins despite its cost.
    assert_eq!(hop_with_preference("me", "target", &d, &l, &[]).as_deref(), Some("a"));
    assert_eq!(hop_with_preference("me", "target", &d, &l, &["b".into()]).as_deref(), Some("b"));
}

#[test]
fn preferred_hop_wins_among_equal_cost_hops() {
    let d = direct(&[("a", 10), ("b", 10)]);
    let l = links(vec![report("a", &[("target", 5)]), report("b", &[("target", 5)])]);
    assert_eq!(choose_hop("me", "target", &d, &l, &["b".into()]).as_deref(), Some("b"));
    assert_eq!(choose_hop("me", "target", &d, &l, &["a".into()]).as_deref(), Some("a"));
}

#[test]
fn preferred_hop_wins_over_a_slightly_cheaper_non_preferred_one() {
    let d = direct(&[("a", 5), ("b", 10)]);
    let l = links(vec![report("a", &[("target", 5)]), report("b", &[("target", 5)])]);
    assert_eq!(choose_hop("me", "target", &d, &l, &["b".into()]).as_deref(), Some("b"));
}

#[test]
fn unreachable_or_unknown_preferred_hops_are_skipped() {
    let d = direct(&[("a", 5), ("b", 10), ("c", 1)]);
    let l = links(vec![report("a", &[("target", 5)]), report("b", &[("target", 5)])]);
    // c is a direct session but has no path to the target; z is not connected at all.
    for preferred in [vec!["c".to_string()], vec!["z".to_string()]] {
        assert_eq!(choose_hop("me", "target", &d, &l, &preferred).as_deref(), Some("a"));
    }
}

#[test]
fn configured_preference_breaks_ties_deterministically() {
    let d = direct(&[("b", 10), ("a", 10)]);
    let l = links(vec![report("b", &[("target", 5)]), report("a", &[("target", 5)])]);
    // A configured preference that cannot be used still picks one hop, the same one every time.
    let chosen = choose_hop("me", "target", &d, &l, &["z".into()]);
    assert_eq!(chosen.as_deref(), Some("a"), "equal cost breaks by node id");
    for _ in 0..20 {
        assert_eq!(choose_hop("me", "target", &d, &l, &["z".into()]), chosen);
    }
}
