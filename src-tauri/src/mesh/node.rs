//! The running mesh node: listener, dialer, sessions with peers, sync, relaying and RPC.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use patchbay_mesh::ws::{normalize_url, recv, recv_timed, send, ws_link};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::handshake::{self, HandshakeError, Link, Secure, TICKET_ID_LEN};
use super::keys::{Identity, KeyStore, random32};
use super::members::{self, Member, ROLE_OBSERVER, ROLE_REMOTE};
use super::remote::{self as rmt, Live, Numbering, Ring};
use super::secrets::{self, DataKey};
use super::sync::{self, Applied, LocalDefaults, Op, VersionVector};
use patchbay_mesh::scope::Scope;
use super::wire::{EV_JOIN_REQUEST, EV_JOIN_RESOLVED, FEATURE_GATEWAY, FEATURE_OBSERVER, FEATURE_SCOPE_HOPS, FEATURE_SCOPE_STRICT, FEATURE_SCOPES, FEATURE_SECRET_REMOVAL, Hello, JoinRequest, LinkReport, Msg, PROTOCOL_VERSION, enforces_scopes};
use crate::db::{Db, now_ms};
use crate::net_bind::{BindRetry, Binder};

pub use patchbay_mesh::ws::DEFAULT_PORT;
const PASSPHRASE: &str = "mesh:passphrase";
/// How long a remote member's resume ticket stays valid.
const TICKET_MS: i64 = 24 * 3600 * 1000;
/// A remote member pings every 15 s in the foreground and every 60 s in the background.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(200);
/// Event rings for topics nothing touched for this long are dropped.
const RING_IDLE: Duration = Duration::from_secs(2 * 3600);
const DATA_KEY: &str = "mesh:data_key";

/// Remove the mesh passphrase and data key from the keychain. Both are tried; the reason (never a key) when
/// either would not go.
pub(super) fn forget_mesh_keys(keys: &dyn KeyStore) -> Option<String> {
    let why: Vec<String> = [PASSPHRASE, DATA_KEY]
        .into_iter()
        .filter_map(|account| keys.delete_checked(account).err().map(|e| format!("{account}: {e}")))
        .collect();
    (!why.is_empty()).then(|| why.join("; "))
}
const SYNC_BATCH: usize = 2000;
const RPC_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a sync batch may go unanswered before the next one is sent anyway (see [`Inner::session`]).
const SYNC_ACK_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// Applying one sync batch longer than this, or reading a message that waited longer than this since it came
/// off the socket, is logged: at most one line of each in [`SLOW_LOG_EVERY`].
const SLOW_BATCH: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 1_000 });
const SLOW_WAIT: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 5_000 });
const SLOW_LOG_EVERY: Duration = Duration::from_secs(60);
/// How long a chat stream may go quiet after its streamer disconnects before it is saved as
/// interrupted.
const STREAM_GRACE_MS: i64 = if cfg!(test) { 1_000 } else { 15_000 };
const HOUSEKEEPING: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5_000 });
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// A call that was sent and got no answer. It may still run on the other computer, or have run.
#[derive(Debug, thiserror::Error)]
pub enum NoAnswer {
    #[error("{0} did not answer in time")]
    Late(String),
    #[error("{0} disconnected before it answered")]
    LinkEnded(String),
}

/// A call waiting for its answer.
struct Waiter {
    /// The member that must answer.
    node: String,
    /// The connection the call went out on: an answer can come on no other.
    session: u64,
    tx: oneshot::Sender<std::result::Result<Value, String>>,
}

/// Delivers an event to the UI: (event name, payload).
pub type UiSink = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// App-level requests from other nodes (remote control), and hooks into the app.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait RpcHandler: Send + Sync {
    async fn call(&self, from: String, method: String, params: Value) -> Result<Value>;
    /// Remote changes were written to the database.
    fn synced(&self, _applied: &Applied) {}
    /// A live event arrived from another node, `from` the peer that sent it (before it goes to the UI).
    fn event(&self, _from: &str, _name: &str, _payload: &Value) {}
    /// Live events (name, payload) for a member that just connected, to catch it up.
    fn greeting(&self) -> Vec<(String, Value)> {
        Vec::new()
    }
}

#[derive(Clone)]
pub struct Mesh(Arc<Inner>);

struct Inner {
    db: Arc<Db>,
    data_dir: PathBuf,
    me: String,
    ident: Identity,
    keys: Arc<dyn KeyStore>,
    ui: RwLock<Option<UiSink>>,
    handler: RwLock<Option<Arc<dyn RpcHandler>>>,
    st: Mutex<State>,
    /// Bumped whenever the database has changes peers may lack.
    changed: watch::Sender<u64>,
    /// Outstanding member RPCs by id. The peer is the
    /// authenticated session that must answer; an RpcResult from anyone else is ignored so a
    /// second member cannot steal the waiter by guessing the process-wide id.
    rpc_waiters: Mutex<HashMap<u64, Waiter>>,
    /// Per kind of slow-link warning: when it was last logged, and how many were left out since.
    slow_log: Mutex<HashMap<&'static str, (Instant, u32)>>,
    next_id: AtomicU64,
    run: Mutex<Option<CancellationToken>>,
    /// Port actually bound (tests bind port 0).
    bound_port: Mutex<Option<u16>>,
    /// One admission at a time on this node, so "no older computer beside an observer" is checked
    /// and written atomically here. Across gateways it holds only once records sync.
    admit_lock: Mutex<()>,
    /// Serializes [`Inner::fanout`] (see there).
    fanout_order: Mutex<()>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Sess>,
    /// The id of the last session inserted per node, kept after it ends (see [`Inner::may_drain`]).
    latest_session: HashMap<String, u64>,
    pending: HashMap<String, Pending>,
    /// Join requests waiting on other members (joiner -> request). Any member may decide them.
    foreign: HashMap<String, JoinRequest>,
    joining: Option<Joining>,
    links: HashMap<String, LinkReport>,
    /// Last app version each phone reported, from its own Hello or a gateway's link report. Kept
    /// while the phone is offline.
    remote_versions: HashMap<String, String>,
    /// Failed handshakes per source: (count, blocked until).
    blocked: HashMap<String, (u32, Instant)>,
    /// Relayed connections that end at this node: circuit -> inbound frames.
    circuits: HashMap<u64, mpsc::UnboundedSender<handshake::Frame>>,
    /// URL -> (failures, next attempt).
    backoff: HashMap<String, (u32, Instant)>,
    dialing: HashSet<String>,
    relaying_to: HashSet<String>,
    /// Nodes never dialed directly (tests use it to force relaying).
    no_direct: HashSet<String>,
    /// Peers to treat as predating the observer role (tests).
    #[cfg(test)]
    legacy_peers: HashSet<String>,
    /// Answer a Ping with a Pong for another one (`Some(true)`) or not at all (`Some(false)`) (tests).
    #[cfg(test)]
    bad_pongs: Option<bool>,
    /// Holds the next batch this node applies, then fails it (tests): `(reached, release)`.
    #[cfg(test)]
    fail_apply: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// Send the next sync batch as a message no node can read (tests).
    #[cfg(test)]
    garble_batch: bool,
    /// The most sync batches an ended session had received and not applied (tests).
    #[cfg(test)]
    batches_left: usize,
    /// Holds a session that just read such a message in its loop, before it ends (tests): `(reached, release)`.
    #[cfg(test)]
    unreadable_hold: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// Serve `folders` devices a connection (tests only: until the minting command exists the
    /// gateway refuses them, and this lets a test exercise what they are sent).
    #[cfg(test)]
    serve_folders: bool,
    /// How many peers a node pretending to be legacy has refused for their protocol version (tests): proof that a peer
    /// dialed and was turned away, not merely that nothing happened.
    #[cfg(test)]
    legacy_refusals: u32,
    /// This node announces what a v0.29.0 build did: no `scope-hops`, no `scope-strict` (tests): a computer that can hold a
    /// scoped phone as that release did, yet predates the host-side hop checks.
    #[cfg(test)]
    pre_hops: bool,
    /// This node announces what 0.30.0 did: `scope-hops` but not `scope-strict` (tests).
    #[cfg(test)]
    v030: bool,
    /// How many phone sessions this node has started (tests): proof that a phone dialed, not merely that nothing happened.
    #[cfg(test)]
    phone_sessions: u32,
    /// Holds the NEXT [`Inner::session`] before it is arbitrated and inserted (tests): `(reached, release)`. Stands for a
    /// connection that passed its Hello check and is slow to be inserted.
    #[cfg(test)]
    session_hold: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// Holds the next joining Hello's request for this long before it is listed as pending (tests): a loaded machine
    /// taking a while to set a join up.
    #[cfg(test)]
    join_delay: Option<Duration>,
    /// Holds the next session right after insertion and the unsupporting-session drop, before its loop (and so any sync)
    /// starts (tests): `(reached, release)`.
    #[cfg(test)]
    session_hold_after: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// Whether each computer's LAST Hello announced [`FEATURE_SECRET_REMOVAL`], kept in memory too, so a failed
    /// settings write can never leave an earlier "supported" standing after a downgrade.
    secret_removal_seen: HashMap<String, bool>,
    /// The features each node's LAST Hello announced (computers and phones), kept in memory too, so a failed
    /// settings write can never leave an earlier answer standing after a downgrade. This is what authorization
    /// reads about another node's abilities: never the flooded, unsigned [`LinkReport`] (pb-20261202-16 PR 4 note 1).
    hello_features_seen: HashMap<String, Vec<String>>,
    /// Known URLs per node.
    addrs: HashMap<String, BTreeSet<String>>,
    streams: HashMap<String, Stream>,
    /// Remote members (phones) connected to this node as their gateway.
    remotes: HashMap<String, RemoteSess>,
    tickets: HashMap<[u8; TICKET_ID_LEN], Ticket>,
    /// Recent live events per topic, for remote members resuming; when each was last touched; and
    /// the member it last came from (none when this node originates it).
    rings: HashMap<String, (Ring, Instant, Option<String>)>,
    /// Points for the live events this node originates.
    numbering: Numbering,
    /// What the session list shows per Code session, from the events seen here.
    live: HashMap<String, Live>,
    /// Members (or, for seeds, URLs) whose handshake failed on the passphrase: since when.
    auth_failed: HashMap<String, i64>,
    /// Why the listener isn't up.
    listen_error: Option<String>,
    /// The problem last sent as `mesh://error`, so each one is announced once.
    announced: Option<String>,
}

/// The two sides of a handshake hold different passphrases.
#[derive(Debug)]
struct PassphraseMismatch;

impl std::fmt::Display for PassphraseMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("passphrase mismatch")
    }
}

impl std::error::Error for PassphraseMismatch {}

struct RemoteSess {
    id: u64,
    tx: mpsc::UnboundedSender<Msg>,
    kill: CancellationToken,
    /// Topics it follows.
    subs: HashSet<String>,
    /// A read-only phone: it is not shown join requests or their codes.
    observer: bool,
    /// The folders a `folders` device is limited to; its index subscription is sent the live state of
    /// the sessions inside them only. `None`: every session's, as for everyone else.
    live_roots: Option<Vec<String>>,
    /// A device limited to a scope (`own`, `folders`; also one whose record can't be read): it is not
    /// shown who is waiting to join, nor the member list. Only `all` sees the mesh.
    limited: bool,
}

struct Ticket {
    node: String,
    noise_pub: [u8; 32],
    key: [u8; 32],
    expires: i64,
}

struct Sess {
    id: u64,
    tx: mpsc::UnboundedSender<Msg>,
    kill: CancellationToken,
    via: Option<String>,
    url: Option<String>,
    rtt: Option<u32>,
    /// Node that opened the connection (decides which of two simultaneous connections survives).
    opener: String,
    /// Its Hello announced [`FEATURE_OBSERVER`] / [`enforces_scopes`] (`member-scopes` AND `scope-strict`). A session without them must
    /// never be sent an observer or scoped record, nor stay open once one exists (pb-20261204-13).
    observer_ok: bool,
    scopes_ok: bool,
}

struct Pending {
    name: String,
    code: String,
    sign_pub: String,
    noise_pub: String,
    role: Option<String>,
    /// Its Hello announced [`FEATURE_OBSERVER`]; checked again when it is approved.
    observer_ok: bool,
    /// Its Hello announced [`FEATURE_SCOPES`] and [`FEATURE_SCOPE_STRICT`] ([`enforces_scopes`]); checked again when it is approved.
    scopes_ok: bool,
    /// Its Hello announced [`FEATURE_SECRET_REMOVAL`]; recorded when it is approved (it does not say Hello again).
    secret_removal_ok: bool,
    /// Everything its Hello announced; recorded as its last Hello when it is approved.
    features: Vec<String>,
    tx: mpsc::UnboundedSender<Msg>,
}

struct Joining {
    url: String,
    passphrase: String,
    code: Option<String>,
    status: String,
    error: Option<String>,
}

/// A chat reply streaming on some node, as seen here.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    pub conversation_id: String,
    pub streamer: String,
    pub streamer_name: String,
    pub user_message_id: Option<String>,
    pub assistant_message_id: Option<String>,
    pub text: String,
    pub reasoning: String,
    pub status: Option<String>,
    #[serde(skip)]
    done: bool,
    #[serde(skip)]
    lost_at: Option<i64>,
}

struct Defaults {
    data_dir: PathBuf,
}

impl LocalDefaults for Defaults {
    fn local_defaults(&self, table: &str, cells: &HashMap<String, Value>) -> Vec<(&'static str, Value)> {
        if table != "attachments" {
            return Vec::new();
        }
        let sha = cells.get("sha256").and_then(Value::as_str).unwrap_or_default();
        let name = cells.get("name").and_then(Value::as_str).unwrap_or_default();
        let path = crate::attachments::stored_path(&self.data_dir, sha, name);
        vec![("path", Value::String(path.to_string_lossy().into_owned()))]
    }
}

/// First hop toward `target` from `me` with a relay preference configured: the earliest
/// preferred relay that is a direct session with a path to the target, else the start of the
/// lowest-latency path, ties by node id so the same topology always picks the same hop.
pub(super) fn choose_hop(
    me: &str,
    target: &str,
    direct: &[(String, u64)],
    links: &HashMap<String, LinkReport>,
    preferred: &[String],
) -> Option<String> {
    // Every node that can reach the target, walking the reported links backwards from it.
    let mut reachable: HashSet<String> = HashSet::from([target.to_owned()]);
    let mut stack = vec![target.to_owned()];
    while let Some(node) = stack.pop() {
        for (from, r) in links {
            // Never route a preferred hop back through this computer.
            if from != me && !reachable.contains(from) && r.links.iter().any(|(peer, _)| peer == &node) {
                reachable.insert(from.clone());
                stack.push(from.clone());
            }
        }
    }
    for p in preferred {
        if p != me && reachable.contains(p) && direct.iter().any(|(n, _)| n == p) {
            return Some(p.clone());
        }
    }
    shortest_hop(me, target, direct, links, true)
}

/// The hop choice with the client's relay preference: the legacy shortest-RTT path, unchanged,
/// when nothing is preferred; otherwise [`choose_hop`].
pub(super) fn hop_with_preference(
    me: &str,
    target: &str,
    direct: &[(String, u64)],
    links: &HashMap<String, LinkReport>,
    preferred: &[String],
) -> Option<String> {
    if preferred.is_empty() {
        return default_hop(me, target, direct, links);
    }
    choose_hop(me, target, direct, links, preferred)
}

/// The original choice, unchanged, for when no relay is preferred.
pub(super) fn default_hop(
    me: &str,
    target: &str,
    direct: &[(String, u64)],
    links: &HashMap<String, LinkReport>,
) -> Option<String> {
    shortest_hop(me, target, direct, links, false)
}

/// Dijkstra over a handful of nodes. `deterministic` breaks equal-cost ties by node id; without
/// it the queue order decides, as it always has.
fn shortest_hop(
    me: &str,
    target: &str,
    direct: &[(String, u64)],
    links: &HashMap<String, LinkReport>,
    deterministic: bool,
) -> Option<String> {
    let mut dist: HashMap<String, (u64, String)> = HashMap::new();
    let mut queue: Vec<(u64, String, String)> =
        direct.iter().map(|(n, rtt)| (*rtt, n.clone(), n.clone())).collect();
    loop {
        let i = if deterministic {
            queue.iter().enumerate().min_by_key(|(_, q)| (q.0, q.1.clone(), q.2.clone())).map(|(i, _)| i)
        } else {
            queue.iter().enumerate().min_by_key(|(_, q)| q.0).map(|(i, _)| i)
        };
        let Some(i) = i else { return None };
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
}

#[cfg(test)]
impl Mesh {
    /// An admission of the node waiting here, signed by `signer` as `signer_id`.
    pub(crate) fn signed_admission_for_test(&self, node_id: &str, signer_id: &str, signer: &Identity, role: Option<&str>) -> Member {
        let st = self.0.st.lock().unwrap();
        let p = st.pending.get(node_id).expect("pending request");
        Member::admit(signer_id, signer, &self.0.mesh_id().unwrap(), node_id, &p.name, &p.sign_pub, &p.noise_pub, role)
    }

    /// A member this node itself admitted, signed with its own key: a valid record, unlike one signed by the new member.
    pub(crate) fn admitted_by_me_for_test(&self, node_id: &str, name: &str, sign_pub: &str, noise_pub: &str, role: Option<&str>) -> Member {
        Member::admit(&self.0.me, &self.0.ident, &self.0.mesh_id().unwrap(), node_id, name, sign_pub, noise_pub, role)
    }

    /// A scoped phone record for the node waiting here, signed by this computer itself. No command
    /// can mint one yet, so tests do it here.
    pub(crate) fn scoped_admission_for_test(&self, node_id: &str, scope: &str) -> Member {
        let st = self.0.st.lock().unwrap();
        let p = st.pending.get(node_id).expect("pending request");
        Member::admit_scoped(&self.0.me, &self.0.ident, &self.0.mesh_id().unwrap(), node_id, &p.name, &p.sign_pub, &p.noise_pub, Some(ROLE_REMOTE), Some(scope))
    }

    /// As if a scoped record for the existing phone `node_id` had just synced in from another
    /// computer: stored, then handled as sync applies it.
    pub(crate) fn sync_in_scoped_record_for_test(&self, node_id: &str, scope: &str) {
        let old = members::get(&self.0.db, node_id).unwrap().expect("member");
        let rec = Member::admit_scoped(&self.0.me, &self.0.ident, &old.mesh_id, node_id, &old.name, &old.sign_pub, &old.noise_pub, Some(ROLE_REMOTE), Some(scope));
        members::upsert(&self.0.db, &rec).unwrap();
        let mut applied = super::sync::Applied::default();
        applied.tables.insert("mesh_members".into());
        applied.rows.push(("mesh_members".into(), node_id.to_owned()));
        self.0.after_apply(&applied);
    }

    /// Store a scoped record for the existing phone `node_id` and do nothing else, as when the
    /// revocation after a sync was missed.
    pub(crate) fn store_scoped_record_silently_for_test(&self, node_id: &str, scope: &str) {
        let old = members::get(&self.0.db, node_id).unwrap().expect("member");
        let rec = Member::admit_scoped(&self.0.me, &self.0.ident, &old.mesh_id, node_id, &old.name, &old.sign_pub, &old.noise_pub, Some(ROLE_REMOTE), Some(scope));
        members::upsert(&self.0.db, &rec).unwrap();
    }

    /// This node's own copy of phone `node_id`'s record, replaced by one it signs itself with `scope`
    /// (`None`: unscoped), without telling the other computers: they keep the record they have.
    pub(crate) fn replace_record_here_only_for_test(&self, node_id: &str, scope: Option<&str>) {
        let old = members::get(&self.0.db, node_id).unwrap().expect("member");
        let rec = Member::admit_scoped(&self.0.me, &self.0.ident, &old.mesh_id, node_id, &old.name, &old.sign_pub, &old.noise_pub, Some(ROLE_REMOTE), scope);
        members::upsert_unsynced(&self.0.db, &rec).unwrap();
    }

    /// The same for a phone re-admitted as an observer.
    pub(crate) fn replace_record_with_observer_here_only_for_test(&self, node_id: &str) {
        let old = members::get(&self.0.db, node_id).unwrap().expect("member");
        let rec = self.admitted_by_me_for_test(node_id, &old.name, &old.sign_pub, &old.noise_pub, Some(ROLE_OBSERVER));
        members::upsert_unsynced(&self.0.db, &rec).unwrap();
    }

    /// This node's copy of phone `node_id`'s record, as it is (to put back later).
    pub(crate) fn record_for_test(&self, node_id: &str) -> Member {
        members::get(&self.0.db, node_id).unwrap().expect("member")
    }

    /// Put `rec` back as this node's copy of a record, without telling the other computers.
    pub(crate) fn put_record_here_only_for_test(&self, rec: &Member) {
        members::upsert_unsynced(&self.0.db, rec).unwrap();
    }

    /// Forget phone `node_id`'s record on this node alone, as if it had never synced here.
    pub(crate) fn forget_record_here_only_for_test(&self, node_id: &str) {
        members::remove_unsynced(&self.0.db, node_id).unwrap();
    }

    pub(crate) fn admit_record_for_test(&self, rec: Member) -> Result<()> {
        self.0.admit_record(rec)
    }

    /// As if this node's clock were `behind_ms` behind the one that admitted and removed `node_id`:
    /// its stored record, removed, is re-signed with an `admitted_at` that far ahead of now.
    pub(crate) fn store_removed_ahead_for_test(&self, node_id: &str, behind_ms: i64) -> i64 {
        let old = members::get(&self.0.db, node_id).unwrap().expect("member");
        let mut rec = Member::admit(&self.0.me, &self.0.ident, &old.mesh_id, node_id, &old.name, &old.sign_pub, &old.noise_pub, old.role.as_deref())
            .admitted_after(&self.0.ident, patchbay_mesh::member::now_ms() + behind_ms)
            .unwrap();
        rec.mark_removed(&self.0.me, &self.0.ident);
        members::upsert(&self.0.db, &rec).unwrap();
        rec.admitted_at
    }

    pub(crate) async fn serve_rpc_for_test(&self, from: &str, method: &str, params: Value) -> Result<Value> {
        self.0.clone().serve_rpc(from.to_owned(), method.to_owned(), params).await
    }
}

impl Mesh {
    pub fn new(db: Arc<Db>, data_dir: PathBuf, keys: Arc<dyn KeyStore>) -> Result<Self> {
        let ident = Identity::load_or_create(&data_dir)?;
        let me = db.node_id();
        let (changed, _) = watch::channel(0);
        let inner = Arc::new(Inner {
            db,
            data_dir,
            me,
            ident,
            keys,
            ui: RwLock::new(None),
            handler: RwLock::new(None),
            st: Mutex::new(State::default()),
            changed,
            rpc_waiters: Mutex::default(),
            slow_log: Mutex::default(),
            next_id: AtomicU64::new(1),
            run: Mutex::new(None),
            bound_port: Mutex::new(None),
            admit_lock: Mutex::new(()),
            fanout_order: Mutex::new(()),
        });
        inner.load_addrs();
        Ok(Mesh(inner))
    }

    pub fn set_ui(&self, ui: UiSink) {
        *self.0.ui.write().unwrap() = Some(ui);
    }

    pub fn set_handler(&self, h: Arc<dyn RpcHandler>) {
        *self.0.handler.write().unwrap() = Some(h);
    }

    pub fn node_id(&self) -> &str {
        &self.0.me
    }

    #[cfg(test)]
    pub fn name(&self) -> String {
        self.0.name()
    }

    pub fn is_member(&self) -> bool {
        self.0.my_record().is_some_and(|m| !m.is_removed())
    }

    #[cfg(test)]
    pub fn bound_port(&self) -> Option<u16> {
        *self.0.bound_port.lock().unwrap()
    }

    pub fn running(&self) -> bool {
        self.0.run.lock().unwrap().is_some()
    }

    /// Start networking if this node is a member (or joining).
    pub fn start(&self) {
        let inner = self.0.clone();
        let mut run = inner.run.lock().unwrap();
        if run.is_some() {
            return;
        }
        let token = CancellationToken::new();
        *run = Some(token.clone());
        drop(run);
        tokio::spawn(inner.clone().listen(token.clone()));
        tokio::spawn(inner.clone().connector(token.clone()));
        tokio::spawn(inner.clone().watch_db(token.clone()));
        tokio::spawn(inner.clone().housekeeping(token));
        self.0.emit_status();
    }

    pub fn stop(&self) {
        if let Some(t) = self.0.run.lock().unwrap().take() {
            t.cancel();
        }
        let mut st = self.0.st.lock().unwrap();
        for s in st.sessions.values() {
            s.kill.cancel();
        }
        for r in st.remotes.values() {
            r.kill.cancel();
        }
        st.sessions.clear();
        st.remotes.clear();
        st.pending.clear();
        st.foreign.clear();
        st.circuits.clear();
        st.auth_failed.clear();
        st.listen_error = None;
        drop(st);
        *self.0.bound_port.lock().unwrap() = None;
        self.0.emit_status();
    }

    /// Found a new mesh with this node as its first member.
    pub fn create(&self, passphrase: &str, name: &str) -> Result<()> {
        let inner = &self.0;
        check_passphrase(passphrase)?;
        if self.is_member() {
            bail!("this node is already in a mesh; leave it first");
        }
        let mesh_id = hex::encode(&random32()[..16]);
        inner.set_name(name)?;
        let rec = Member::admit(
            &inner.me,
            &inner.ident,
            &mesh_id,
            &inner.me,
            &inner.name(),
            &inner.ident.sign_pub_hex(),
            &inner.ident.noise_pub_hex(),
            None,
        );
        members::found_mesh(&inner.db, &rec)?;
        if !inner.keys.set(PASSPHRASE, passphrase) {
            bail!("could not store the mesh passphrase");
        }
        let dk = DataKey { generation: 1, key: random32() };
        inner.keys.set(DATA_KEY, &dk.encode());
        secrets::reseal(&inner.db, inner.keys.as_ref(), &dk)?;
        self.start();
        Ok(())
    }

    /// Ask to join the mesh reachable at `url`. A member must approve before data flows.
    pub fn join(&self, url: &str, passphrase: &str, name: &str) -> Result<()> {
        check_passphrase(passphrase)?;
        if self.is_member() {
            bail!("this node is already in a mesh; leave it first");
        }
        self.0.set_name(name)?;
        self.0.st.lock().unwrap().joining = Some(Joining {
            url: normalize_url(url),
            passphrase: passphrase.to_owned(),
            code: None,
            status: "connecting".into(),
            error: None,
        });
        if self.running() {
            self.0.emit_status();
        } else {
            self.start();
        }
        Ok(())
    }

    pub fn cancel_join(&self) {
        let was = self.0.st.lock().unwrap().joining.take();
        if was.is_some() && !self.is_member() {
            self.stop();
        }
        self.0.emit_status();
    }

    /// Admit a node waiting to join. Any member may: the one the node is connected to signs and
    /// admits it directly; any other signs and sends the admission to the one it waits on.
    pub async fn approve(&self, node_id: &str) -> Result<()> {
        self.0.approve(node_id).await
    }

    /// Turn a waiting node away, from any member.
    pub async fn reject(&self, node_id: &str) -> Result<()> {
        self.0.reject(node_id).await
    }

    /// Remove a member: sign its removal, drop its connection and rotate the data key.
    pub fn remove(&self, node_id: &str) -> Result<()> {
        let inner = &self.0;
        // Read, sign and write in one transaction, so an admission that lands in between is not
        // rolled back to the older admission this removal would otherwise have been signed over.
        let Some(m) = members::remove_member(&inner.db, node_id, &inner.me, &inner.ident)? else {
            return Ok(());
        };
        if node_id == inner.me {
            return Ok(());
        }
        inner.drop_session_soon(node_id);
        // A phone never held the data key, so nothing it had needs replacing.
        if m.is_phone() {
            inner.emit_status();
            return Ok(());
        }
        let old = inner.data_key();
        let dk = DataKey { generation: old.map(|d| d.generation).unwrap_or(0) + 1, key: random32() };
        inner.adopt_data_key(dk.clone())?;
        inner.broadcast(Msg::DataKey { key: dk.encode() });
        inner.emit_status();
        Ok(())
    }

    /// Leave the mesh: sign this node's removal (sent if any peer is connected), then forget the
    /// passphrase and data key. Local data stays.
    pub async fn leave(&self) -> Result<()> {
        if self.is_member() {
            self.remove(&self.0.me.clone())?;
            // Give connected peers a moment to receive the removal.
            self.0.changed.send_modify(|v| *v += 1);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.stop();
        // Both are tried even if the first is refused; a keychain that will not let go is reported, never hidden.
        let stuck = forget_mesh_keys(self.0.keys.as_ref());
        self.0.st.lock().unwrap().joining = None;
        let db = &self.0.db;
        db.set_setting("mesh.addrs", "{}")?;
        self.0.emit_status();
        if let Some(why) = stuck {
            bail!("You left the mesh, but this computer could not remove its mesh key from {} ({why}). Remove it there, or leave again.", crate::secret_vault::PASSWORD_STORE);
        }
        Ok(())
    }

    pub fn set_config(&self, name: Option<&str>, listen: Option<&str>, advertise: Option<Vec<String>>) -> Result<()> {
        if let Some(n) = name {
            self.0.set_name(n)?;
            // Members show each other's names from the synced record. Only the name cell is written:
            // writing the whole row back could restore an admission or a removal read earlier.
            members::rename(&self.0.db, &self.0.me, &self.0.name())?;
        }
        let mut restart = false;
        if let Some(l) = listen {
            let l = l.trim();
            if !l.is_empty() {
                l.parse::<std::net::SocketAddr>().context("listen address must look like 0.0.0.0:41890")?;
            }
            restart = self.0.db.get_setting("mesh.listen")?.as_deref().unwrap_or("") != l;
            self.0.db.set_setting("mesh.listen", l)?;
        }
        if let Some(a) = advertise {
            let urls: Vec<String> = a.iter().filter(|u| !u.trim().is_empty()).map(|u| normalize_url(u)).collect();
            self.0.db.set_setting("mesh.advertise", &serde_json::to_string(&urls)?)?;
        }
        if restart && self.running() {
            self.stop();
            self.start();
        }
        self.0.emit_status();
        Ok(())
    }

    /// Store the mesh passphrase again, after this computer lost it or it doesn't match the others'.
    pub fn set_passphrase(&self, passphrase: &str) -> Result<()> {
        check_passphrase(passphrase)?;
        if !self.is_member() {
            bail!("this computer is not in a mesh");
        }
        if !self.0.keys.set(PASSPHRASE, passphrase) {
            bail!("could not store the mesh passphrase");
        }
        {
            // Retry everyone now instead of waiting out the backoff.
            let mut st = self.0.st.lock().unwrap();
            st.auth_failed.clear();
            st.backoff.clear();
            st.blocked.clear();
        }
        self.0.check_problem();
        if !self.running() {
            self.start();
        }
        Ok(())
    }

    /// Remember another address to reach the mesh at.
    pub fn add_address(&self, url: &str) -> Result<()> {
        let mut seeds = self.0.seeds();
        seeds.insert(normalize_url(url));
        self.0.db.set_setting("mesh.seeds", &serde_json::to_string(&seeds)?)?;
        Ok(())
    }

    pub fn status(&self) -> Value {
        self.0.status()
    }

    /// Send a live event to one member; false when it isn't connected.
    pub fn send_event(&self, node: &str, name: &str, payload: Value) -> bool {
        let st = self.0.st.lock().unwrap();
        st.sessions
            .get(node)
            .is_some_and(|s| s.tx.send(Msg::Event { name: name.to_owned(), payload }).is_ok())
    }

    /// Send a live event this node originates to every connected member, and to the phones
    /// following its topic. Returns the payload as sent: with its point, when it has a topic.
    pub fn broadcast_event(&self, name: &str, mut payload: Value) -> Value {
        self.0.st.lock().unwrap().numbering.stamp(name, &mut payload);
        self.0.fanout(None, name, &payload);
        self.0.broadcast(Msg::Event { name: name.to_owned(), payload: payload.clone() });
        payload
    }

    /// What the session list shows for each Code session, as seen from here.
    pub fn live(&self) -> HashMap<String, Live> {
        self.0.st.lock().unwrap().live.clone()
    }

    /// Every chat reply streaming right now, here or elsewhere.
    pub fn all_streams(&self) -> Vec<Stream> {
        self.0.st.lock().unwrap().streams.values().filter(|s| !s.done).cloned().collect()
    }

    /// Member records, known addresses of full members, and who this node reaches: what a phone
    /// needs to find another gateway later.
    /// [`Mesh::remote_members`] for phone `from`: a device limited to a scope is shown the computers (it needs
    /// their addresses to move to another when its gateway goes away) and itself, but not the other phones: their
    /// names, roles and scopes say who else holds a key to this mesh. A device whose record can't be read is limited.
    pub fn remote_members_for(&self, from: &str) -> Value {
        let inner = &self.0;
        let all = matches!(members::trusted_get(&inner.db, from, &inner.me), Ok(Some(m)) if matches!(Scope::from_record(m.scope.as_deref()), Ok(Scope::All)));
        let mut v = self.remote_members();
        if !all && let Some(a) = v["members"].as_array_mut() {
            a.retain(|m| m["role"].is_null() || m["nodeId"].as_str() == Some(from));
        }
        v
    }

    pub fn remote_members(&self) -> Value {
        let inner = &self.0;
        let mesh = inner.mesh_id();
        let mems: Vec<Member> =
            members::list(&inner.db).unwrap_or_default().into_iter().filter(|m| Some(&m.mesh_id) == mesh.as_ref()).collect();
        let st = inner.st.lock().unwrap();
        let mut addrs: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut online: HashMap<String, &str> = HashMap::new();
        for m in mems.iter().filter(|m| !m.is_phone() && !m.is_removed()) {
            if m.node_id == inner.me {
                let mine: BTreeSet<String> = inner.advertise().into_iter().collect();
                addrs.insert(m.node_id.clone(), mine);
                online.insert(m.node_id.clone(), "direct");
            } else {
                addrs.insert(m.node_id.clone(), st.addrs.get(&m.node_id).cloned().unwrap_or_default());
                online.insert(m.node_id.clone(), if st.sessions.contains_key(&m.node_id) { "relay" } else { "offline" });
            }
        }
        json!({ "members": mems, "addrs": addrs, "online": online })
    }

    /// Call `method` on another node.
    pub async fn rpc(&self, node: &str, method: &str, params: Value) -> Result<Value> {
        self.0.rpc(node, method, params, RPC_TIMEOUT).await
    }

    /// An RPC whose caller waits at most `timeout` (a status read that must not hold a phone up).
    pub async fn rpc_within(&self, node: &str, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.0.rpc(node, method, params, timeout).await
    }

    /// An RPC that may take a while (moving a session).
    pub async fn rpc_long(&self, node: &str, method: &str, params: Value) -> Result<Value> {
        self.0.rpc(node, method, params, Duration::from_secs(30 * 60)).await
    }

    /// Never dial `node` directly (tests).
    #[cfg(test)]
    pub fn block_direct(&self, node: &str) {
        self.0.st.lock().unwrap().no_direct.insert(node.to_owned());
    }

    /// Make this node announce what 0.30.0 did (scopes and scope-hops, not scope-strict) from its next Hello on (tests).
    #[cfg(test)]
    pub fn pretend_v030(&self, yes: bool) {
        self.0.st.lock().unwrap().v030 = yes;
    }

    /// Make this node announce what v0.29.0 did (neither `scope-hops` nor `scope-strict`) from its next Hello on (tests).
    #[cfg(test)]
    pub fn pretend_pre_hops(&self, yes: bool) {
        self.0.st.lock().unwrap().pre_hops = yes;
    }

    /// List the next joining phone's request only after `d` (tests).
    #[cfg(test)]
    pub(crate) fn delay_next_join_for_test(&self, d: Duration) {
        self.0.st.lock().unwrap().join_delay = Some(d);
    }

    /// Hold the next session between its Hello check and its insertion (tests). Returns `(reached, release)`: wait on
    /// `reached` for the session to be held, call `release.notify_one()` to let it go on.
    #[cfg(test)]
    pub(crate) fn hold_next_session_for_test(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        self.0.st.lock().unwrap().session_hold = Some(pair.clone());
        pair
    }

    /// Like [`Self::hold_next_session_for_test`], but held after the session is inserted and judged again, before its loop.
    #[cfg(test)]
    pub(crate) fn hold_next_session_after_insert_for_test(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        self.0.st.lock().unwrap().session_hold_after = Some(pair.clone());
        pair
    }

    /// Whether the session with `node` has been told to end (tests); `None` when there is none.
    #[cfg(test)]
    pub(crate) fn session_cancelled_for_test(&self, node: &str) -> Option<bool> {
        self.0.st.lock().unwrap().sessions.get(node).map(|s| s.kill.is_cancelled())
    }

    /// Which session with `node` this is (tests): another number means it was replaced. `None` when there is none.
    #[cfg(test)]
    pub(crate) fn session_id_for_test(&self, node: &str) -> Option<u64> {
        self.0.st.lock().unwrap().sessions.get(node).map(|s| s.id)
    }

    /// The most sync batches an ended session had received and not applied (tests).
    #[cfg(test)]
    pub(crate) fn batches_left_for_test(&self) -> usize {
        self.0.st.lock().unwrap().batches_left
    }

    /// Record `features` as the last Hello of `node` without a session behind it (tests): stands for a Hello of a
    /// connection that was discarded or lost arbitration.
    #[cfg(test)]
    pub(crate) fn record_hello_for_test(&self, node: &str, features: &[&str]) {
        let f: Vec<String> = features.iter().map(|x| (*x).to_owned()).collect();
        self.0.note_hello_features(node, &f);
    }

    /// Hand this node a message as if `from` had sent it over a session (tests).
    #[cfg(test)]
    pub(crate) fn deliver_for_test(&self, from: &str, m: Msg) {
        let (tx, _rx) = mpsc::unbounded_channel();
        self.0.clone().handle(from, m, &tx);
    }

    /// Answer every Ping with a Pong that belongs to another (`true`), or not at all (`false`) (tests).
    #[cfg(test)]
    pub(crate) fn break_pongs_for_test(&self, wrong: bool) {
        self.0.st.lock().unwrap().bad_pongs = Some(wrong);
    }

    /// Hold the next batch this node applies until `release`, then fail it (tests).
    #[cfg(test)]
    pub(crate) fn fail_next_apply_for_test(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        self.0.st.lock().unwrap().fail_apply = Some(pair.clone());
        pair
    }

    /// Send the next sync batch as a message no node can read (tests).
    #[cfg(test)]
    pub(crate) fn garble_next_batch_for_test(&self) {
        self.0.st.lock().unwrap().garble_batch = true;
    }

    /// Hold the next session that reads an unreadable message in its loop, before it ends (tests).
    #[cfg(test)]
    pub(crate) fn hold_at_unreadable_for_test(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        self.0.st.lock().unwrap().unreadable_hold = Some(pair.clone());
        pair
    }

    /// Treat `node` as a computer that predates the observer role (tests).
    #[cfg(test)]
    pub fn pretend_legacy(&self, node: &str) {
        self.0.st.lock().unwrap().legacy_peers.insert(node.to_owned());
    }

    /// How many phone sessions this node has started (tests).
    #[cfg(test)]
    pub fn phone_sessions_for_test(&self) -> u32 {
        self.0.st.lock().unwrap().phone_sessions
    }

    /// How many peers this node, pretending to be legacy, has refused for their protocol version (tests).
    #[cfg(test)]
    pub fn legacy_refusals_for_test(&self) -> u32 {
        self.0.st.lock().unwrap().legacy_refusals
    }

    /// Undo `pretend_legacy` (tests).
    #[cfg(test)]
    pub fn forget_legacy(&self, node: &str) {
        self.0.st.lock().unwrap().legacy_peers.remove(node);
    }

    /// Subscribe in the two steps the real path takes (register, then build the replay), with `gap` run
    /// between them: what a folder moving in that interval does (tests).
    #[cfg(test)]
    pub(crate) async fn subscribe_with_gap_for_test(&self, from: &str, params: &Value, gap: impl FnOnce()) -> Value {
        let plans = self.0.plan_subscribe(from, params);
        gap();
        self.0.clone().finish_subscribe(from, plans).await
    }

    /// [`Inner::withhold_unreachable`] for `from`, as a `folders` device limited to `roots` (tests).
    #[cfg(test)]
    pub(crate) fn withhold_unreachable_for_test(&self, from: &str, roots: &[String], results: Vec<Value>) -> Vec<Value> {
        self.0.withhold_unreachable(from, Some(roots), results)
    }

    /// Let this node serve `folders` devices (tests): production refuses them until they can be minted.
    #[cfg(test)]
    pub fn serve_folders_for_test(&self) {
        self.0.st.lock().unwrap().serve_folders = true;
    }

    /// Cut a phone's connection, as a network change would (tests).
    #[cfg(test)]
    pub fn drop_remote(&self, node: &str) {
        let kill = {
            let mut st = self.0.st.lock().unwrap();
            st.remotes.remove(node).map(|r| r.kill)
        };
        if let Some(kill) = kill {
            kill.cancel();
            self.0.emit_status();
            self.0.send_links();
        }
    }

    pub fn connected(&self, node: &str) -> bool {
        self.0.st.lock().unwrap().sessions.contains_key(node)
    }

    /// Whether this node has a session with `node` over a direct link, not relayed through another member (tests).
    #[cfg(test)]
    pub fn connected_directly(&self, node: &str) -> bool {
        self.0.st.lock().unwrap().sessions.get(node).is_some_and(|s| s.via.is_none())
    }

    /// Whether `node` is connected now and has reported that it enforces member scopes. A call that
    /// carries a phone's scope is never sent to a host that has not.
    pub fn scopes_supported(&self, node: &str) -> bool {
        self.0.scopes_supported(node)
    }

    /// The events of Code session `id` this node recorded after `point`, merged (see
    /// [`rmt::coalesce`]), with the stream's latest point. `None` when the ring no longer holds
    /// all of them, or `point` belongs to an earlier stream.
    pub fn code_events_since(&self, id: &str, point: &rmt::Point) -> Option<(Vec<Value>, Option<rmt::Point>)> {
        let (events, last) = {
            let st = self.0.st.lock().unwrap();
            let (ring, _, _) = st.rings.get(&rmt::session_topic(id))?;
            (ring.since(point)?, ring.last())
        };
        Some((rmt::coalesce(events).into_iter().map(|(_, v)| v).collect(), last))
    }

    /// The latest point of Code session `id`'s event stream recorded here.
    pub fn code_point(&self, id: &str) -> Option<rmt::Point> {
        self.0.st.lock().unwrap().rings.get(&rmt::session_topic(id)).and_then(|(r, _, _)| r.last())
    }

    /// What a window opening Code session `id` needs besides its saved transcript: the events
    /// since the last finished turn, or, without a saved transcript, the agent's whole run when
    /// the ring still holds it. Merged, with whether the span is whole (`covered`) and the
    /// stream's latest point. The same choice a phone's subscribe makes. The last item is the reach of the
    /// saved transcript the events continue from, when they do: the window checks it against the transcript
    /// it loaded, which another window may have saved again meanwhile.
    pub fn code_catch_up(&self, id: &str, has_transcript: bool, use_through: bool) -> (Vec<Value>, bool, Option<rmt::Point>, Option<rmt::Point>) {
        // How far the saved transcript goes: the events after it, when the ring holds them, are
        // what it lacks, including turns that ended while no window kept it up to date. Not for a
        // window that reads the session's own history file: that holds the finished turns already.
        let through = if use_through { self.0.db.code_transcript_through(id) } else { None };
        let (events, covered, last) = {
            let st = self.0.st.lock().unwrap();
            let Some((ring, _, _)) = st.rings.get(&rmt::session_topic(id)) else {
                return (Vec::new(), true, None, None);
            };
            if has_transcript
                && let Some(after) = through.as_ref().and_then(|t| ring.after_saved(t))
            {
                return (rmt::coalesce(after).into_iter().map(|(_, v)| v).collect(), true, ring.last(), through);
            }
            let (tail, covered) =
                ring.tail(|_, p| matches!(p["event"]["type"].as_str(), Some("promptDone" | "sessionReady")));
            let (all, complete) = ring.tail(|_, _| false);
            if !has_transcript && complete && !all.is_empty() {
                (all, true, ring.last())
            } else {
                (tail, covered, ring.last())
            }
        };
        // A saved transcript whose reach the ring cannot continue from lacks the turns in between: not whole.
        (rmt::coalesce(events).into_iter().map(|(_, v)| v).collect(), covered && !(has_transcript && through.is_some()), last, None)
    }

    pub fn member_name(&self, node: &str) -> String {
        self.0.member_name(node)
    }

    /// A local chat stream event: track it and send it to every member.
    pub fn chat_event(&self, conversation_id: &str, event: Value) {
        let mut payload = json!({
            "conversationId": conversation_id,
            "streamer": self.0.me,
            "streamerName": self.0.name(),
            "event": event,
        });
        self.0.st.lock().unwrap().numbering.stamp(rmt::EV_CHAT, &mut payload);
        self.0.track_stream(&payload);
        self.0.fanout(None, rmt::EV_CHAT, &payload);
        self.0.broadcast(Msg::Event { name: rmt::EV_CHAT.into(), payload });
    }

    /// Chat replies streaming on other nodes right now.
    pub fn remote_streams(&self) -> Vec<Stream> {
        let me = &self.0.me;
        self.0.st.lock().unwrap().streams.values().filter(|s| &s.streamer != me && !s.done).cloned().collect()
    }

    /// Node streaming a reply in this conversation, if any.
    pub fn streamer_of(&self, conversation_id: &str) -> Option<String> {
        self.0.st.lock().unwrap().streams.get(conversation_id).filter(|s| !s.done).map(|s| s.streamer.clone())
    }

    /// What a Hello would have recorded (tests).
    #[cfg(test)]
    pub fn note_secret_removal_support_for_test(&self, node: &str, yes: bool) {
        self.0.note_secret_removal_support(node, yes);
    }

    /// Before removing the synced key `account`: refuse the whole removal, touching nothing, while any
    /// computer has not announced it honours removal markers. An older one keeps the key and would
    /// re-seal it over the marker; this node's own install would then bring it back too.
    pub fn check_secret_removal(&self, account: &str) -> Result<()> {
        let Some(mesh_id) = self.0.mesh_id() else { return Ok(()) };
        // Fail closed: this node may be behind on sync, so a missing row is no proof that nobody has the key.
        // Only a key that is already a marker, or that exists nowhere here, has nothing to propagate.
        let local = self.0.keys.get(account).is_some()
            || self.0.db.get_provider(account).ok().flatten().is_some_and(|(_, inline)| inline.is_some_and(|k| !k.is_empty()));
        if !secrets::has_synced_secret(&self.0.db, account)? && !local {
            return Ok(());
        }
        if self.0.data_key().is_none() {
            bail!("The mesh key isn't available on this computer yet, so the removal can't be shared. Try again once it is connected to the others.");
        }
        let blockers = self.0.secret_removal_blockers(&mesh_id);
        if blockers.is_empty() {
            return Ok(());
        }
        bail!("Update {} first. Rotate the key at the provider now if it leaked.", blockers.join(", "))
    }

    /// The user removed the key `account` here (after a verified delete): tell the mesh.
    pub fn secret_removed(&self, account: &str) -> Result<()> {
        match self.0.data_key() {
            Some(dk) if self.0.mesh_id().is_some() => secrets::write_marker(&self.0.db, account, dk.generation),
            _ => Ok(()),
        }
    }

    /// Re-seal local secrets after the user changed a key.
    pub fn secrets_changed(&self) {
        if let Some(dk) = self.0.data_key()
            && let Err(e) = secrets::reseal(&self.0.db, self.0.keys.as_ref(), &dk)
        {
            tracing::warn!("mesh: sealing secrets: {e:#}");
        }
    }

    /// Make sure an attachment's bytes are on this node, fetching them from a peer if needed.
    pub async fn ensure_file(&self, sha: &str, name: &str) -> Result<PathBuf> {
        self.0.clone().ensure_file(sha, name, None).await
    }

    /// [`Mesh::ensure_file`] for a phone: each peer asked for the bytes is told whose request it is and the
    /// scope the gateway attested (`for_phone`: its id and scope record, `None` for `all`), so the peer
    /// re-checks that the phone may see this file. A peer that has not reported scope support is not
    /// asked on behalf of a scoped phone.
    pub async fn ensure_file_for(&self, sha: &str, name: &str, for_phone: (&str, Option<&str>)) -> Result<PathBuf> {
        let (origin, scope) = (for_phone.0.to_owned(), for_phone.1.map(str::to_owned));
        self.0.clone().ensure_file(sha, name, Some((origin, scope))).await
    }

}

fn check_passphrase(p: &str) -> Result<()> {
    if p.chars().count() < 8 {
        bail!("use a passphrase of at least 8 characters");
    }
    Ok(())
}

impl Inner {
    fn ui(&self, name: &str, payload: Value) {
        if let Some(ui) = self.ui.read().unwrap().as_ref() {
            ui(name, payload);
        }
    }

    fn emit_status(&self) {
        self.ui("mesh://status", Value::Null);
    }

    fn name(&self) -> String {
        self.db
            .get_setting("mesh.name")
            .ok()
            .flatten()
            .filter(|n| !n.trim().is_empty())
            .or_else(hostname)
            .unwrap_or_else(|| format!("node-{}", &self.me[..6]))
    }

    fn set_name(&self, name: &str) -> Result<()> {
        let n = name.trim();
        if n.chars().count() > 64 {
            bail!("name is too long");
        }
        self.db.set_setting("mesh.name", n)?;
        Ok(())
    }

    fn my_record(&self) -> Option<Member> {
        members::get(&self.db, &self.me).ok().flatten()
    }

    fn mesh_id(&self) -> Option<String> {
        self.my_record().filter(|m| !m.is_removed()).map(|m| m.mesh_id)
    }

    fn member_name(&self, node: &str) -> String {
        members::get(&self.db, node).ok().flatten().map(|m| m.name).unwrap_or_else(|| node.chars().take(8).collect())
    }

    /// Persist, per computer, whether its last Hello announced [`FEATURE_SECRET_REMOVAL`] (local, not synced).
    fn note_secret_removal_support(&self, node_id: &str, yes: bool) {
        self.st.lock().unwrap().secret_removal_seen.insert(node_id.to_owned(), yes);
        if let Err(e) = self.db.set_setting(&format!("mesh.secret_removal_support.{node_id}"), if yes { "1" } else { "" }) {
            tracing::warn!("mesh: could not record a peer's secret-removal support: {e:#}");
        }
    }

    /// Record the features `node`'s LAST Hello announced (local, not synced). Authorization asks this about
    /// another node's abilities ([`Inner::session_enforces_scopes`], [`Inner::peer_enforces_observer`]); the flooded
    /// [`LinkReport`] is unsigned and ordered by its sender's clock, so nothing that decides access reads it.
    fn note_hello_features(&self, node_id: &str, features: &[String]) {
        let mut st = self.st.lock().unwrap();
        self.record_hello_features(&mut st, node_id, features);
    }

    /// [`Self::note_hello_features`] for a caller already holding the state lock.
    fn record_hello_features(&self, st: &mut State, node_id: &str, features: &[String]) {
        let mut f: Vec<String> = features.to_vec();
        f.sort();
        f.dedup();
        if let Err(e) = self.db.set_setting(&format!("mesh.hello_features.{node_id}"), &f.join(",")) {
            tracing::warn!("mesh: could not record a peer's announced features: {e:#}");
        }
        st.hello_features_seen.insert(node_id.to_owned(), f);
    }

    /// What `node`'s last Hello announced; `None` when it never said (unknown reads as unsupported).
    fn last_hello_features(&self, node_id: &str) -> Option<Vec<String>> {
        if let Some(f) = self.st.lock().unwrap().hello_features_seen.get(node_id) {
            return Some(f.clone());
        }
        let raw = self.db.get_setting(&format!("mesh.hello_features.{node_id}")).ok().flatten()?;
        Some(raw.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect())
    }

    /// Whether the LIVE session with `node_id` can hold a scoped phone ([`enforces_scopes`] of the Hello that session
    /// was opened with). Bound to the session in use, not to a node-level record: a connection that lost arbitration
    /// or was discarded must not vouch for the one that stayed. Not connected reads as unsupported.
    fn session_enforces_scopes(&self, node_id: &str) -> bool {
        let st = self.st.lock().unwrap();
        #[cfg(test)]
        if st.legacy_peers.contains(node_id) {
            return false;
        }
        st.sessions.get(node_id).is_some_and(|s| s.scopes_ok)
    }

    /// Whether `node`'s Hello said it enforces the observer role: the live session's when connected, else the last
    /// one recorded (an offline computer is judged by what it last said; unknown reads as unsupported).
    fn peer_enforces_observer(&self, node_id: &str) -> bool {
        #[cfg(test)]
        if self.st.lock().unwrap().legacy_peers.contains(node_id) {
            return false;
        }
        let live = self.st.lock().unwrap().sessions.get(node_id).map(|s| s.observer_ok);
        live.unwrap_or_else(|| self.last_hello_features(node_id).is_some_and(|f| f.iter().any(|x| x == FEATURE_OBSERVER)))
    }

    /// The computers that have not announced support for removal markers (never seen, or downgraded).
    fn secret_removal_blockers(&self, mesh_id: &str) -> Vec<String> {
        let Ok(mems) = members::list(&self.db) else { return vec!["every other computer".into()] };
        let st = self.st.lock().unwrap();
        mems.iter()
            .filter(|m| m.mesh_id == mesh_id && m.node_id != self.me && !m.is_removed() && !m.is_phone())
            .filter(|m| {
                #[cfg(test)]
                if st.legacy_peers.contains(&m.node_id) {
                    return true;
                }
                match st.secret_removal_seen.get(&m.node_id) {
                    Some(seen) => !*seen,
                    None => self.db.get_setting(&format!("mesh.secret_removal_support.{}", m.node_id)).ok().flatten().as_deref() != Some("1"),
                }
            })
            .map(|m| m.name.clone())
            .collect()
    }

    fn data_key(&self) -> Option<DataKey> {
        self.keys.get(DATA_KEY).and_then(|s| DataKey::decode(&s))
    }

    fn adopt_data_key(&self, dk: DataKey) -> Result<()> {
        if self.data_key().is_some_and(|cur| cur.rank() >= dk.rank()) {
            return Ok(());
        }
        if !self.keys.set(DATA_KEY, &dk.encode()) {
            bail!("could not store the mesh data key");
        }
        secrets::install_all(&self.db, self.keys.as_ref(), &dk)?;
        secrets::reseal(&self.db, self.keys.as_ref(), &dk)?;
        Ok(())
    }

    fn listen_addr(&self) -> String {
        self.db
            .get_setting("mesh.listen")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("0.0.0.0:{DEFAULT_PORT}"))
    }

    fn advertise(&self) -> Vec<String> {
        self.db
            .get_setting("mesh.advertise")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn seeds(&self) -> BTreeSet<String> {
        self.db
            .get_setting("mesh.seeds")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn load_addrs(&self) {
        let saved: HashMap<String, BTreeSet<String>> = self
            .db
            .get_setting("mesh.addrs")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        self.st.lock().unwrap().addrs = saved;
    }

    fn learn_addrs(&self, node: &str, urls: impl IntoIterator<Item = String>) {
        let mut st = self.st.lock().unwrap();
        let set = st.addrs.entry(node.to_owned()).or_default();
        let before = set.len();
        for u in urls {
            set.insert(normalize_url(&u));
        }
        if set.len() != before {
            let json = serde_json::to_string(&st.addrs).unwrap_or_default();
            drop(st);
            let _ = self.db.set_setting("mesh.addrs", &json);
        }
    }

    fn status(&self) -> Value {
        let mems = members::list(&self.db).unwrap_or_default();
        let my = mems.iter().find(|m| m.node_id == self.me).cloned();
        let mesh_id = my.as_ref().filter(|m| !m.is_removed()).map(|m| m.mesh_id.clone());
        let st = self.st.lock().unwrap();
        let members: Vec<Value> = mems
            .iter()
            // Members that left drop off the list; ones a member removed stay listed as removed.
            .filter(|m| Some(&m.mesh_id) == mesh_id.as_ref() && !m.has_left())
            .map(|m| {
                let sess = st.sessions.get(&m.node_id);
                let (state, via) = if m.node_id == self.me {
                    ("self", None)
                } else if m.is_removed() {
                    ("removed", None)
                } else if m.is_phone() {
                    if st.remotes.contains_key(&m.node_id) {
                        ("direct", None)
                    } else if let Some(gw) = st
                        .links
                        .iter()
                        .find(|(_, r)| r.remotes.iter().any(|id| id == &m.node_id))
                        .map(|(o, _)| o.clone())
                    {
                        ("relay", Some(gw))
                    } else {
                        ("offline", None)
                    }
                } else {
                    match sess {
                        Some(s) if s.via.is_some() => ("relay", s.via.clone()),
                        Some(_) => ("direct", None),
                        None => ("offline", None),
                    }
                };
                json!({
                    "nodeId": m.node_id,
                    "name": m.name,
                    "state": state,
                    "relayRttMs": via.as_ref().and_then(|v| st.sessions.get(v)).and_then(|s| s.rtt),
                    "via": via,
                    "viaName": via.as_ref().map(|v| mems.iter().find(|x| &x.node_id == v).map(|x| x.name.clone()).unwrap_or_default()),
                    "rttMs": sess.and_then(|s| s.rtt),
                    "url": sess.and_then(|s| s.url.clone()),
                    "admittedAt": m.admitted_at,
                    "approver": m.approver,
                    "role": m.role,
                    "authFailed": st.auth_failed.contains_key(&m.node_id),
                    // Last version it reported; kept while it is offline.
                    "appVersion": if m.node_id == self.me {
                        Some(env!("CARGO_PKG_VERSION").to_owned())
                    } else {
                        st.links
                            .get(&m.node_id)
                            .and_then(|r| r.app_version.clone())
                            .or_else(|| st.remote_versions.get(&m.node_id).cloned())
                    },
                    // From its last link report, like appVersion; null for older nodes and phones.
                    "os": if m.node_id == self.me {
                        Some(std::env::consts::OS.to_owned())
                    } else {
                        st.links.get(&m.node_id).and_then(|r| r.os.clone())
                    },
                })
            })
            .collect();
        // Requests waiting here, then those waiting on other members; any member may decide both.
        let host_name = |id: &str| mems.iter().find(|m| m.node_id == id).map(|m| m.name.clone());
        let mut pending: Vec<Value> = st
            .pending
            .iter()
            .map(|(id, p)| json!({ "nodeId": id, "name": p.name, "code": p.code, "role": p.role, "host": self.me, "hostName": host_name(&self.me) }))
            .collect();
        let mut elsewhere: Vec<Value> = st
            .foreign
            .values()
            .map(|r| json!({ "nodeId": r.node_id, "name": r.name, "code": r.code, "role": r.role, "host": r.host, "hostName": host_name(&r.host) }))
            .collect();
        pending.sort_by_key(|p| p["nodeId"].as_str().map(str::to_owned));
        elsewhere.sort_by_key(|p| p["nodeId"].as_str().map(str::to_owned));
        pending.extend(elsewhere);
        let joining = st.joining.as_ref().map(|j| {
            json!({ "url": j.url, "code": j.code, "status": j.status, "error": j.error })
        });
        drop(st);
        json!({
            "problem": self.problem(),
            "nodeId": self.me,
            "name": self.name(),
            "member": mesh_id.is_some(),
            "meshId": mesh_id,
            "running": self.run.lock().unwrap().is_some(),
            "listen": self.listen_addr(),
            "port": *self.bound_port.lock().unwrap(),
            "advertise": self.advertise(),
            "joining": joining,
            "members": members,
            "pending": pending,
        })
    }

    // ---------------- tasks ----------------

    /// Listens on the configured address. A wildcard (`0.0.0.0`) binds only this computer's
    /// private, VPN and loopback addresses, never a public one (see `net_bind`); the interface
    /// list is re-read every `RESCAN`, and a failed bind is retried then too.
    async fn listen(self: Arc<Self>, token: CancellationToken) {
        let addr = self.listen_addr();
        let want = match addr.parse::<std::net::SocketAddr>() {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("mesh: cannot listen on {addr}: {e}");
                self.st.lock().unwrap().listen_error = Some(format!("{e}"));
                self.check_problem();
                return;
            }
        };
        let mut binder = Binder::new(want);
        let mut shown: Option<(Option<u16>, Option<String>)> = None;
        let mut retry = BindRetry::new();
        loop {
            let result = binder
                .sync(|listener| {
                    let (inner, token) = (self.clone(), token.clone());
                    tokio::spawn(inner.accept_loop(listener, token))
                })
                .await;
            if token.is_cancelled() {
                return;
            }
            let missed = binder.missed(&result);
            let state = match result {
                Ok(()) => (binder.port(), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            };
            if shown.as_ref() != Some(&state) {
                if let Some(e) = &state.1 {
                    tracing::warn!("mesh: cannot listen on {addr}: {e}");
                }
                *self.bound_port.lock().unwrap() = state.0;
                self.st.lock().unwrap().listen_error = state.1.clone();
                self.check_problem();
                self.emit_status();
                shown = Some(state);
            }
            // Nothing bound: retry soon (`BindRetry`): the port is often still held by the listener this node
            // just replaced, and waiting a whole `RESCAN` left the node unreachable for 10 s (pb-20261204-34).
            let wait = retry.wait(missed);
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn accept_loop(self: Arc<Self>, listener: tokio::net::TcpListener, token: CancellationToken) {
        loop {
            let (tcp, peer) = tokio::select! {
                _ = token.cancelled() => return,
                r = listener.accept() => match r {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::warn!("mesh: accept: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
            };
            let inner = self.clone();
            let token = token.clone();
            tokio::spawn(async move {
                let ip = peer.ip();
                if inner.is_blocked(&ip.to_string()) {
                    return;
                }
                // Small messages (keystrokes, terminal echo) must not wait on Nagle.
                let _ = tcp.set_nodelay(true);
                let ws = match tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::accept_async_with_config(tcp, Some(patchbay_mesh::ws::ws_config()))).await {
                    Ok(Ok(ws)) => ws,
                    _ => return,
                };
                let link = ws_link(ws);
                if let Err(e) = inner.clone().run_conn(link, false, Some(ip), None, None, token).await {
                    tracing::debug!("mesh: inbound from {ip}: {e:#}");
                }
            });
        }
    }

    async fn connector(self: Arc<Self>, token: CancellationToken) {
        loop {
            self.clone().dial_round(&token);
            // Also notices a passphrase that went missing from the keyring.
            self.check_problem();
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
        }
    }

    fn dial_round(self: Arc<Self>, token: &CancellationToken) {
        let mut urls: Vec<(String, Option<String>)> = Vec::new();
        let joining_url = self
            .st
            .lock()
            .unwrap()
            .joining
            .as_ref()
            .filter(|j| j.status == "connecting")
            .map(|j| j.url.clone());
        if let Some(u) = joining_url {
            urls.push((u, None));
        }
        let member = self.mesh_id().is_some();
        let mut relay_targets = Vec::new();
        if member {
            let mems = members::list(&self.db).unwrap_or_default();
            let st = self.st.lock().unwrap();
            // Phones dial us; they never listen.
            for m in mems.iter().filter(|m| m.node_id != self.me && !m.is_removed() && !m.is_phone()) {
                let sess = st.sessions.get(&m.node_id);
                if sess.is_some_and(|s| s.via.is_none()) {
                    continue;
                }
                let direct = if st.no_direct.contains(&m.node_id) { None } else { st.addrs.get(&m.node_id) };
                for u in direct.into_iter().flatten() {
                    urls.push((u.clone(), Some(m.node_id.clone())));
                }
                if sess.is_none() {
                    relay_targets.push(m.node_id.clone());
                }
            }
            drop(st);
            // Seeds help a member find the mesh again when no known address works.
            if self.st.lock().unwrap().sessions.is_empty() {
                for s in self.seeds() {
                    urls.push((s, None));
                }
            }
        }
        let now = Instant::now();
        for (url, node) in urls {
            {
                let mut st = self.st.lock().unwrap();
                if st.dialing.contains(&url) || st.backoff.get(&url).is_some_and(|(_, until)| *until > now) {
                    continue;
                }
                st.dialing.insert(url.clone());
            }
            let inner = self.clone();
            let token = token.clone();
            tokio::spawn(async move {
                let res = inner.clone().dial(&url, token).await;
                if res.as_ref().is_err_and(|e| e.is::<PassphraseMismatch>()) {
                    inner.auth_failed(node.as_deref().unwrap_or(&url));
                }
                let mut st = inner.st.lock().unwrap();
                st.dialing.remove(&url);
                match res {
                    Ok(()) => {
                        st.backoff.remove(&url);
                    }
                    Err(e) => {
                        tracing::debug!("mesh: dial {url}: {e:#}");
                        let n = st.backoff.get(&url).map(|b| b.0).unwrap_or(0) + 1;
                        let wait = Duration::from_secs((2u64.pow(n.min(8))).min(120));
                        st.backoff.insert(url.clone(), (n, Instant::now() + wait));
                        if let Some(j) = st.joining.as_mut()
                            && j.url == url
                            && j.status == "connecting"
                        {
                            j.error = Some(format!("{e:#}"));
                        }
                        drop(st);
                        inner.emit_status();
                    }
                }
            });
        }
        // No direct path: go through a member that can reach the target.
        for target in relay_targets {
            let Some(hop) = self.next_hop(&target) else { continue };
            {
                let mut st = self.st.lock().unwrap();
                if st.sessions.contains_key(&target) || !st.relaying_to.insert(target.clone()) {
                    continue;
                }
            }
            let inner = self.clone();
            let token = token.clone();
            tokio::spawn(async move {
                let circuit = rand::random::<u64>();
                let link = inner.clone().circuit_link(circuit, target.clone());
                let r = inner.clone().run_conn(link, true, None, None, Some(hop), token).await;
                inner.st.lock().unwrap().relaying_to.remove(&target);
                if r.as_ref().is_err_and(|e| e.is::<PassphraseMismatch>()) {
                    inner.auth_failed(&target);
                }
                if let Err(e) = r {
                    tracing::debug!("mesh: relay to {target}: {e:#}");
                }
            });
        }
    }

    /// Connect to `url` and run the session there; the URL counts as busy until it ends.
    async fn dial(self: Arc<Self>, url: &str, token: CancellationToken) -> Result<()> {
        let (ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async_with_config(url, Some(patchbay_mesh::ws::ws_config()), true))
            .await
            .map_err(|_| anyhow!("timed out"))??;
        self.run_conn(ws_link(ws), true, None, Some(url.to_owned()), None, token).await
    }

    /// Poll for local writes (the triggers bump `sync_meta.seq`) and tell sessions.
    async fn watch_db(self: Arc<Self>, token: CancellationToken) {
        let mut last = -1i64;
        loop {
            let db = self.db.clone();
            let seq = tokio::task::spawn_blocking(move || {
                db.with_conn(|c| c.query_row("SELECT seq FROM sync_meta", [], |r| r.get::<_, i64>(0)).unwrap_or(0))
            })
            .await
            .unwrap_or(0);
            if seq != last {
                last = seq;
                self.changed.send_modify(|v| *v += 1);
            }
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
        }
    }

    async fn housekeeping(self: Arc<Self>, token: CancellationToken) {
        let mut tick = 0u64;
        loop {
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(HOUSEKEEPING) => {}
            }
            tick += 1;
            if tick.is_multiple_of(2) {
                self.send_links();
            }
            self.finish_lost_streams();
            {
                let mut st = self.st.lock().unwrap();
                let now = now_ms();
                st.tickets.retain(|_, t| t.expires > now);
                st.rings.retain(|_, (_, touched, _)| touched.elapsed() < RING_IDLE);
            }
            if tick % 720 == 1 {
                let db = self.db.clone();
                let _ = tokio::task::spawn_blocking(move || db.with_conn(|c| sync::prune_stale_clocks(c))).await;
            }
        }
    }

    fn is_blocked(&self, key: &str) -> bool {
        self.st.lock().unwrap().blocked.get(key).is_some_and(|(_, until)| *until > Instant::now())
    }

    /// Slow down passphrase guessing: each failure doubles the wait for that source.
    fn record_failure(&self, key: &str) {
        let mut st = self.st.lock().unwrap();
        let n = st.blocked.get(key).map(|b| b.0).unwrap_or(0) + 1;
        let wait = Duration::from_secs(2u64.pow(n.min(9)).min(300));
        st.blocked.insert(key.to_owned(), (n, Instant::now() + wait));
    }

    /// A handshake with this member (or seed URL) failed on the passphrase.
    fn auth_failed(&self, key: &str) {
        if self.mesh_id().is_none() {
            return;
        }
        self.st.lock().unwrap().auth_failed.entry(key.to_owned()).or_insert_with(now_ms);
        self.check_problem();
    }

    /// The member whose known address is at `ip`.
    fn member_at(&self, ip: IpAddr) -> Option<String> {
        let hosts = [format!("//{ip}:"), format!("//[{ip}]:")];
        let st = self.st.lock().unwrap();
        st.addrs
            .iter()
            .find(|(_, urls)| urls.iter().any(|u| hosts.iter().any(|h| u.contains(h.as_str()))))
            .map(|(node, _)| node.clone())
    }

    /// What's wrong with this computer's mesh, for the UI: `{kind, title, message}`.
    fn problem(&self) -> Option<Value> {
        let (listen_error, mut failed) = {
            let st = self.st.lock().unwrap();
            (st.listen_error.clone(), st.auth_failed.keys().cloned().collect::<Vec<_>>())
        };
        if let Some(e) = listen_error {
            return Some(json!({
                "kind": "listen",
                "title": format!("Can't listen on {}", self.listen_addr()),
                "message": format!("{e}. Other computers can't connect to this one. Change the address in Settings → Mesh."),
            }));
        }
        self.mesh_id()?;
        if self.keys.get(PASSPHRASE).is_none() {
            return Some(json!({
                "kind": "passphrase",
                "title": "This computer has lost the mesh passphrase",
                "message": "It can't connect to the other computers. Re-enter the passphrase in Settings → Mesh.",
            }));
        }
        if failed.is_empty() {
            return None;
        }
        failed.sort();
        let names: Vec<String> = failed
            .iter()
            .map(|k| members::get(&self.db, k).ok().flatten().map(|m| m.name).unwrap_or_else(|| k.clone()))
            .collect();
        let who = match names.as_slice() {
            [a] => a.clone(),
            [a, b] => format!("{a} and {b}"),
            [a, rest @ ..] => format!("{a} and {} others", rest.len()),
            [] => unreachable!(),
        };
        let them = if names.len() == 1 { "it" } else { "them" };
        Some(json!({
            "kind": "auth",
            "title": format!("{who} rejected this computer's passphrase"),
            "message": format!(
                "This computer can't sync with {them} until the passphrases match. Re-enter the passphrase in Settings → Mesh."
            ),
        }))
    }

    /// Announce a new problem once with `mesh://error`; any change also refreshes the status.
    fn check_problem(&self) {
        let p = self.problem();
        let key = p.as_ref().map(|p| p.to_string());
        {
            let mut st = self.st.lock().unwrap();
            if st.announced == key {
                return;
            }
            st.announced = key;
        }
        if let Some(p) = p {
            tracing::warn!("mesh: {}", p["title"].as_str().unwrap_or_default());
            self.ui("mesh://error", p);
        }
        self.emit_status();
    }

    // ---------------- connections ----------------

    /// Handshake, identify, then run a session until it ends.
    async fn run_conn(
        self: Arc<Self>,
        mut link: Link,
        initiator: bool,
        ip: Option<IpAddr>,
        url: Option<String>,
        via: Option<String>,
        token: CancellationToken,
    ) -> Result<()> {
        let source = ip.map(|i| i.to_string()).or_else(|| via.clone().map(|v| format!("via:{v}"))).unwrap_or_default();
        let joining_pass = self.st.lock().unwrap().joining.as_ref().map(|j| j.passphrase.clone());
        let pass = match (self.keys.get(PASSPHRASE).filter(|_| self.mesh_id().is_some()), joining_pass) {
            (Some(p), _) => p,
            (None, Some(p)) => p,
            _ => bail!("no mesh passphrase"),
        };
        let hs = if initiator {
            handshake::initiate(&mut link, &pass, &self.ident.noise_private).await.map(|s| (s, None))
        } else {
            let inner = self.clone();
            handshake::respond_any(&mut link, &pass, &self.ident.noise_private, move |id| inner.ticket_key(id)).await
        };
        let (mut sec, ticket) = match hs {
            Ok(s) => s,
            Err(HandshakeError::WrongPassphrase) => {
                if !initiator {
                    self.record_failure(&source);
                    // A stranger guessing isn't news; a member that can't get in is.
                    if let Some(node) = ip.and_then(|ip| self.member_at(ip)) {
                        self.auth_failed(&node);
                    }
                }
                self.set_join_error(url.as_deref(), "The passphrase doesn't match this mesh's");
                return Err(PassphraseMismatch.into());
            }
            // A phone with a stale ticket; it retries with the passphrase.
            Err(HandshakeError::UnknownTicket) => bail!("unknown resume ticket"),
            Err(HandshakeError::Other(e)) => return Err(e),
        };
        // Until the peer's Hello says what it is (and the member record confirms it), take only
        // small messages; a computer or a remote member is raised to the full limit below.
        sec.set_max_message(handshake::OBSERVER_MAX_MESSAGE);
        // A ticket stands in for the passphrase only for the device it was issued to.
        let ticket_node = match ticket.and_then(|id| self.st.lock().unwrap().tickets.get(&id).map(|t| (t.node.clone(), t.noise_pub))) {
            Some((node, key)) if key == sec.remote_static => Some(node),
            Some(_) => bail!("resume ticket presented with other keys"),
            None if ticket.is_some() => bail!("resume ticket expired"),
            None => None,
        };
        let hello = self.hello();
        send(&mut sec, &link, &Msg::Hello(Box::new(hello)))?;
        let theirs = match tokio::time::timeout(Duration::from_secs(15), recv(&mut sec, &mut link)).await {
            Ok(Ok(Some(Msg::Hello(h)))) => *h,
            _ => bail!("no hello"),
        };
        if theirs.node_id == self.me {
            bail!("peer has this node's own id (a copied database?)");
        }
        // Only an observer speaks the higher version, and it must: older nodes refuse that version.
        // Likewise a phone whose signed record carries a scope: read from the record we hold, never
        // from what the peer claims.
        let scoped = match self.mesh_id() {
            Some(mesh_id) => members::get(&self.db, &theirs.node_id)?.is_some_and(|m| m.mesh_id == mesh_id && !m.is_removed() && m.is_scoped()),
            None => false,
        };
        let expected = super::wire::expected_version_scoped(theirs.role.as_deref(), scoped);
        // A build that predates the observer role (and so scopes) demands version 1 exactly, from everyone, and does so
        // before `remote_conn` (`git show b91726c6^:src-tauri/src/mesh/node.rs`, `theirs.version != PROTOCOL_VERSION`):
        // a phone speaking 2 or 3 is turned away before anything of its (its record in the Hello) is read. Tests model
        // that with `pretend_legacy` on the node itself.
        #[cfg(test)]
        let expected = if self.st.lock().unwrap().legacy_peers.contains(&self.me) { PROTOCOL_VERSION } else { expected };
        if theirs.version != expected {
            #[cfg(test)]
            if self.st.lock().unwrap().legacy_peers.contains(&self.me) {
                self.st.lock().unwrap().legacy_refusals += 1;
            }
            bail!("peer speaks mesh protocol {}", theirs.version);
        }
        if ticket_node.as_ref().is_some_and(|n| n != &theirs.node_id) {
            bail!("resume ticket belongs to another device");
        }
        match theirs.role.as_deref() {
            // A node asking to join stays small until a member admits it (see `pending_join`).
            None if !theirs.joining => sec.set_max_message(handshake::MAX_MESSAGE),
            None => {}
            Some(ROLE_REMOTE | ROLE_OBSERVER) => return self.remote_conn(sec, link, theirs, token).await,
            // Fail closed: never read a role this build can't enforce as a full computer.
            Some(other) => bail!("{} asked to join with an unknown role {other}", theirs.name),
        }
        let mut addrs = theirs.addrs.clone();
        // Where this peer can be reached: the URL we dialed, or its address as seen here.
        let reach = url.clone().or_else(|| match (ip, theirs.listen_port) {
            (Some(IpAddr::V6(v6)), Some(port)) => Some(format!("ws://[{v6}]:{port}")),
            (Some(IpAddr::V4(v4)), Some(port)) => Some(format!("ws://{v4}:{port}")),
            _ => None,
        });
        addrs.extend(reach.clone());
        let noise_pub = hex::encode(sec.remote_static);
        let my_mesh = self.mesh_id();

        // Who is this, relative to us?
        if let Some(mesh_id) = my_mesh.clone() {
            // A computer that can't enforce scopes would serve a limited phone as a full one, so
            // while a scoped record exists none may connect or join without announcing support.
            if self.has_scoped_member(&mesh_id)? && !enforces_scopes(&theirs.features) {
                bail!("{} must be updated before it can connect to a mesh that has scoped phones", theirs.name);
            }
            // Likewise an observer: a computer that predates the role would read the observer's synced
            // record as a full member. Every Hello is checked, a member that is already trusted as well
            // as one asking to join: a member can be replaced by an older build after the observer came.
            if self.has_observer_member(&mesh_id)? && !theirs.features.iter().any(|f| f == FEATURE_OBSERVER) {
                if theirs.joining {
                    bail!("{} must be updated before it can join a mesh that has observers", theirs.name);
                }
                bail!("{} must be updated before it can connect to a mesh that has observers", theirs.name);
            }
            let known = members::get(&self.db, &theirs.node_id)?.filter(|m| m.mesh_id == mesh_id);
            if known.as_ref().is_some_and(Member::is_phone) {
                bail!("{} is a phone and can't connect as a full member", theirs.name);
            }
            let trusted = known
                .as_ref()
                .is_some_and(|m| !m.is_removed() && m.noise_pub == noise_pub && m.sign_pub == theirs.sign_pub);
            if trusted && !theirs.joining {
                // The last Hello decides: a computer that stops announcing it (a downgrade) is unsupported again.
                self.note_secret_removal_support(&theirs.node_id, theirs.features.iter().any(|f| f == FEATURE_SECRET_REMOVAL));
            }
            // A node that asks to join has left, even if its removal never reached us.
            if !trusted || theirs.joining {
                if theirs.joining {
                    // New, or coming back after being removed: a member has to approve it. Its
                    // address counts only once it is a member (dial_round dials members only),
                    // but other members and phones learn it from here.
                    self.learn_addrs(&theirs.node_id, addrs);
                    return self.pending_join(sec, link, theirs, noise_pub, token).await;
                }
                if let Some(m) = &known {
                    if m.is_removed() {
                        bail!("{} was removed from the mesh", m.name);
                    }
                    bail!("{} presented different keys than its admission record", m.name);
                }
                // A member admitted elsewhere whose record hasn't reached us yet.
                let rec = theirs.record.clone().filter(|r| {
                    r.node_id == theirs.node_id
                        && r.mesh_id == mesh_id
                        && r.noise_pub == noise_pub
                        && !r.is_removed()
                        && !r.is_phone()
                });
                match rec {
                    // Checked against the trusted members and stored in one transaction: a removal that
                    // lands in between is not written over.
                    Some(r) => members::admit_checked(&self.db, &r, &self.me).with_context(|| format!("can't verify the admission of {} yet", theirs.name))?,
                    None => bail!("{} is not a member of this mesh", theirs.name),
                }
            }
            self.learn_addrs(&theirs.node_id, addrs);
            let opener = if initiator { self.me.clone() } else { theirs.node_id.clone() };
            if theirs.data_key_gen < self.data_key().map(|d| d.generation).unwrap_or(0)
                && let Some(dk) = self.data_key()
            {
                send(&mut sec, &link, &Msg::DataKey { key: dk.encode() })?;
            }
            return self.session(sec, link, theirs.node_id, theirs.name, theirs.features, opener, via, reach, token).await;
        }

        // We are joining: wait for a member to admit us.
        if self.st.lock().unwrap().joining.is_none() || theirs.mesh_id.is_none() {
            bail!("not in a mesh");
        }
        let code = handshake::confirmation_code(&self.ident.noise_public, &sec.remote_static);
        self.update_join(|j| {
            j.code = Some(code.clone());
            j.status = "waiting".into();
            j.error = None;
        });
        loop {
            let msg = tokio::select! {
                _ = token.cancelled() => bail!("stopped"),
                m = recv(&mut sec, &mut link) => m?,
            };
            match msg {
                None => {
                    self.update_join(|j| j.status = "connecting".into());
                    bail!("connection closed while waiting for approval");
                }
                Some(Msg::JoinPending { .. }) => {}
                Some(Msg::Rejected { reason }) => {
                    self.update_join(|j| {
                        j.status = "rejected".into();
                        j.error = Some(reason.clone());
                    });
                    bail!("rejected: {reason}");
                }
                Some(Msg::Admitted { members: recs, data_key }) => {
                    let mine = recs.iter().find(|m| m.node_id == self.me).cloned();
                    let ok = mine.as_ref().is_some_and(|m| {
                        m.noise_pub == self.ident.noise_pub_hex() && m.sign_pub == self.ident.sign_pub_hex()
                    });
                    if !ok {
                        bail!("admission record doesn't match this node");
                    }
                    members::store_admitted(&self.db, &recs, &self.me)?;
                    let pass = self.st.lock().unwrap().joining.take().map(|j| j.passphrase).unwrap_or_default();
                    self.keys.set(PASSPHRASE, &pass);
                    if let Some(dk) = DataKey::decode(&data_key) {
                        self.keys.set(DATA_KEY, &dk.encode());
                        secrets::reseal(&self.db, self.keys.as_ref(), &dk)?;
                    }
                    self.learn_addrs(&theirs.node_id, addrs);
                    self.emit_status();
                    let opener = self.me.clone();
                    return self.session(sec, link, theirs.node_id, theirs.name, theirs.features, opener, via, reach, token).await;
                }
                Some(_) => {}
            }
        }
    }

    /// Disconnect a removed member once the removal record has had a moment to reach it.
    fn drop_session_soon(&self, node: &str) {
        self.changed.send_modify(|v| *v += 1);
        let phone = {
            let mut st = self.st.lock().unwrap();
            st.tickets.retain(|_, t| t.node != node);
            st.remotes.get(node).map(|r| (r.tx.clone(), r.kill.clone()))
        };
        // Records don't sync to phones, so say it outright.
        if let Some((tx, kill)) = phone {
            let _ = tx.send(Msg::Rejected { reason: "this device was removed from the mesh".into() });
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                kill.cancel();
            });
        }
        let kill = self.st.lock().unwrap().sessions.get(node).map(|s| s.kill.clone());
        if let Some(kill) = kill {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                kill.cancel();
            });
        }
    }

    /// Whether this build can't serve `node` under the scope of its trusted record: `folders` is
    /// refused wholesale until host-side root confinement exists, and a scope this build can't read
    /// never counts as `all`. A database error counts too: fail closed. (`all`, `own` and `read` are
    /// served, and held to their scope per call.)
    fn phone_unserviceable(&self, node: &str) -> bool {
        #[cfg(test)]
        let folders_ok = self.st.lock().unwrap().serve_folders;
        #[cfg(not(test))]
        let folders_ok = false;
        match members::trusted_get(&self.db, node, &self.me) {
            Ok(Some(m)) => match Scope::from_record(m.scope.as_deref()) {
                Ok(Scope::All | Scope::Own | Scope::Read) => false,
                Ok(Scope::Folders(_)) => !folders_ok,
                Err(_) => true,
            },
            Ok(None) => false,
            Err(_) => true,
        }
    }

    /// A member record just became scoped: end any session it already has here, since that one was
    /// opened as a full phone. It can't reconnect (`remote_session` refuses a scoped record).
    fn revoke_scoped_remote(&self, node: &str) {
        let phone = {
            let mut st = self.st.lock().unwrap();
            st.tickets.retain(|_, t| t.node != node);
            st.remotes.get(node).map(|r| (r.tx.clone(), r.kill.clone()))
        };
        if let Some((tx, kill)) = phone {
            let _ = tx.send(Msg::Rejected { reason: "this device's limit changed; update Patchbay".into() });
            kill.cancel();
        }
    }

    fn update_join(&self, f: impl FnOnce(&mut Joining)) {
        if let Some(j) = self.st.lock().unwrap().joining.as_mut() {
            f(j);
        }
        self.emit_status();
    }

    fn set_join_error(&self, url: Option<&str>, msg: &str) {
        let mut st = self.st.lock().unwrap();
        if let (Some(j), Some(u)) = (st.joining.as_mut(), url)
            && j.url == u
        {
            j.error = Some(msg.to_owned());
            j.status = "failed".into();
            drop(st);
            self.emit_status();
        }
    }

    fn hello_features(&self) -> Vec<String> {
        #[cfg(test)]
        if self.st.lock().unwrap().legacy_peers.contains(&self.me) {
            return vec![FEATURE_GATEWAY.into()]; // as a node that predates the observer role
        }
        #[allow(unused_mut)]
        let mut f: Vec<String> =
            [FEATURE_GATEWAY, FEATURE_OBSERVER, FEATURE_SCOPES, FEATURE_SCOPE_HOPS, FEATURE_SCOPE_STRICT, FEATURE_SECRET_REMOVAL].map(str::to_owned).into();
        #[cfg(test)]
        {
            let st = self.st.lock().unwrap();
            if st.pre_hops {
                f.retain(|x| x.as_str() != FEATURE_SCOPE_HOPS && x.as_str() != FEATURE_SCOPE_STRICT);
            } else if st.v030 {
                f.retain(|x| x.as_str() != FEATURE_SCOPE_STRICT);
            }
        }
        f
    }

    fn hello(&self) -> Hello {
        let rec = self.my_record().filter(|m| !m.is_removed());
        let joining = self.st.lock().unwrap().joining.is_some();
        Hello {
            node_id: self.me.clone(),
            name: self.name(),
            sign_pub: self.ident.sign_pub_hex(),
            version: PROTOCOL_VERSION,
            mesh_id: rec.as_ref().map(|r| r.mesh_id.clone()),
            record: rec,
            joining: joining && self.mesh_id().is_none(),
            data_key_gen: self.data_key().map(|d| d.generation).unwrap_or(0),
            addrs: self.advertise(),
            listen_port: *self.bound_port.lock().unwrap(),
            role: None,
            features: self.hello_features(),
            app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }
    }

    /// A node asking to join: park it until the user approves or declines.
    async fn pending_join(
        self: Arc<Self>,
        mut sec: Secure,
        mut link: Link,
        theirs: Hello,
        noise_pub: String,
        token: CancellationToken,
    ) -> Result<()> {
        let code = handshake::confirmation_code(&self.ident.noise_public, &sec.remote_static);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let role = theirs.role.clone().filter(|r| r == ROLE_REMOTE || r == ROLE_OBSERVER);
        let request = JoinRequest {
            node_id: theirs.node_id.clone(),
            name: theirs.name.clone(),
            code: code.clone(),
            sign_pub: theirs.sign_pub.clone(),
            noise_pub: noise_pub.clone(),
            role: role.clone(),
            host: self.me.clone(),
        };
        self.st.lock().unwrap().pending.insert(
            theirs.node_id.clone(),
            Pending {
                name: theirs.name.clone(),
                code: code.clone(),
                sign_pub: theirs.sign_pub.clone(),
                noise_pub,
                role: role.clone(),
                observer_ok: theirs.features.iter().any(|f| f == FEATURE_OBSERVER),
                scopes_ok: enforces_scopes(&theirs.features),
                secret_removal_ok: theirs.features.iter().any(|f| f == FEATURE_SECRET_REMOVAL),
                features: theirs.features.clone(),
                tx,
            },
        );
        self.emit_status();
        // Every member and phone may decide it, not only this node.
        self.announce(&request);
        self.ui(EV_JOIN_REQUEST, json!(request));
        send(&mut sec, &link, &Msg::JoinPending { code })?;
        let deadline = tokio::time::sleep(Duration::from_secs(600));
        tokio::pin!(deadline);
        let outcome = loop {
            tokio::select! {
                _ = token.cancelled() => break None,
                _ = &mut deadline => break None,
                m = recv(&mut sec, &mut link) => match m {
                    Ok(Some(_)) => {}
                    _ => break None,
                },
                out = rx.recv() => match out {
                    Some(m @ Msg::Admitted { .. }) => {
                        send(&mut sec, &link, &m)?;
                        break Some(());
                    }
                    Some(m) => {
                        let _ = send(&mut sec, &link, &m);
                        break None;
                    }
                    None => break None,
                },
            }
        };
        self.st.lock().unwrap().pending.remove(&theirs.node_id);
        self.emit_status();
        self.resolve(&theirs.node_id);
        match outcome {
            Some(()) if role.is_some() => {
                self.remote_session(sec, link, theirs.node_id, theirs.name, theirs.app_version, token).await
            }
            Some(()) => {
                sec.set_max_message(handshake::MAX_MESSAGE);
                let opener = theirs.node_id.clone();
                self.session(sec, link, theirs.node_id, theirs.name, theirs.features, opener, None, None, token).await
            }
            None => Ok(()),
        }
    }

    /// Requests waiting on this node.
    fn local_requests(&self) -> Vec<JoinRequest> {
        let st = self.st.lock().unwrap();
        st.pending
            .iter()
            .map(|(id, p)| JoinRequest {
                node_id: id.clone(),
                name: p.name.clone(),
                code: p.code.clone(),
                sign_pub: p.sign_pub.clone(),
                noise_pub: p.noise_pub.clone(),
                role: p.role.clone(),
                host: self.me.clone(),
            })
            .collect()
    }

    /// Requests waiting here and on other members, for a phone that just connected.
    fn all_requests(&self) -> Vec<JoinRequest> {
        let mut all = self.local_requests();
        all.extend(self.st.lock().unwrap().foreign.values().cloned());
        all
    }

    /// The link to `node` is back. What it fed to this node's event rings went quiet while it
    /// was away, so a phone following one of those sessions may be missing events (a permission
    /// request, say) and nothing later would tell it. Send the phones that follow them a notice;
    /// each starts that view over from a snapshot, which takes the host's own record of the turn.
    fn notify_stale(&self, node: &str) {
        let st = self.st.lock().unwrap();
        for (topic, (ring, _, src)) in &st.rings {
            if !topic.starts_with("session:") || !ring.is_stale() || src.as_deref() != Some(node) {
                continue;
            }
            for r in st.remotes.values().filter(|r| r.subs.contains(topic)) {
                let _ = r.tx.send(Msg::Event { name: rmt::EV_STALE.into(), payload: json!({ "topic": topic }) });
            }
        }
    }

    /// Replace the live state this node holds for the sessions `node` hosts with `node`'s own
    /// (`code.live`), and tell the phones following the list about each that differs. Events
    /// sent while the link was down never arrived, and the live state is built from events.
    async fn reconcile_live(self: Arc<Self>, node: String) {
        let Ok(v) = self.rpc(&node, "code.live", Value::Null, RPC_TIMEOUT).await else { return };
        let Ok(theirs) = serde_json::from_value::<HashMap<String, Live>>(v) else { return };
        let Ok(sessions) = self.db.list_code_sessions() else { return };
        // Only what that node hosts: it speaks for no other session.
        let hosted: HashSet<String> =
            sessions.into_iter().filter(|s| s.host_node.as_deref() == Some(node.as_str())).map(|s| s.id).collect();
        // What changed, and who follows the index, are taken under the lock; what a `folders` device may
        // be told about a session is asked of the database and the filesystem after it is released.
        let (changed, followers) = {
            let mut st = self.st.lock().unwrap();
            let mut changed: Vec<(String, Live)> = Vec::new();
            for (id, live) in theirs.into_iter().filter(|(id, _)| hosted.contains(id)) {
                if st.live.get(&id).is_some_and(|cur| cur.same_as_shown(&live)) {
                    continue;
                }
                st.live.insert(id.clone(), live.clone());
                changed.push((id, live));
            }
            let followers: Vec<(Option<Vec<String>>, mpsc::UnboundedSender<Msg>)> =
                st.remotes.values().filter(|r| r.subs.contains(rmt::TOPIC_INDEX)).map(|r| (r.live_roots.clone(), r.tx.clone())).collect();
            (changed, followers)
        };
        if !changed.is_empty() {
            self.ui("code://live-changed", Value::Null);
        }
        for (id, live) in changed {
            for (roots, tx) in &followers {
                if roots.as_ref().is_some_and(|roots| !crate::gateway::session_reachable_by_folders(&self.db, roots, &id)) {
                    continue;
                }
                let _ = tx.send(Msg::Event { name: rmt::EV_LIVE.into(), payload: json!({ "id": id, "live": live }) });
            }
        }
    }

    fn to_phones(&self, m: Msg) {
        for r in self.st.lock().unwrap().remotes.values().filter(|r| !r.observer && !r.limited) {
            let _ = r.tx.send(m.clone());
        }
    }

    /// Tell every member and phone that `req`, waiting here, can be decided anywhere.
    fn announce(&self, req: &JoinRequest) {
        let m = Msg::Event { name: EV_JOIN_REQUEST.into(), payload: json!(req) };
        self.broadcast(m.clone());
        self.to_phones(m);
    }

    /// The request waiting here is decided or gone.
    fn resolve(&self, node_id: &str) {
        let m = Msg::Event { name: EV_JOIN_RESOLVED.into(), payload: json!({ "nodeId": node_id }) };
        self.broadcast(m.clone());
        self.to_phones(m);
    }

    /// Another member says a node waits on it. Believed only from that member, for a node whose
    /// code matches the keys it names, so the code an approver compares is the one it signs for.
    fn foreign_request(&self, from: &str, payload: Value) {
        let Ok(req) = serde_json::from_value::<JoinRequest>(payload.clone()) else { return };
        let Some(mesh_id) = self.mesh_id() else { return };
        let host = members::get(&self.db, from).ok().flatten().filter(|m| m.mesh_id == mesh_id && !m.is_removed());
        let Some(host) = host else { return };
        if req.host != from || req.node_id == self.me || req.node_id == from || !req.code_matches(&host.noise_pub) {
            tracing::warn!("mesh: ignoring a join request from {} that doesn't add up", host.name);
            return;
        }
        self.st.lock().unwrap().foreign.insert(req.node_id.clone(), req);
        self.to_phones(Msg::Event { name: EV_JOIN_REQUEST.into(), payload: payload.clone() });
        self.emit_status();
        self.ui(EV_JOIN_REQUEST, payload);
    }

    /// The member a request waited on says it's decided.
    fn foreign_resolved(&self, from: &str, payload: Value) {
        let Some(id) = payload["nodeId"].as_str() else { return };
        {
            let mut st = self.st.lock().unwrap();
            if st.foreign.get(id).is_none_or(|r| r.host != from) {
                return;
            }
            st.foreign.remove(id);
        }
        self.to_phones(Msg::Event { name: EV_JOIN_RESOLVED.into(), payload: payload.clone() });
        self.emit_status();
        self.ui(EV_JOIN_RESOLVED, payload);
    }

    async fn approve(&self, node_id: &str) -> Result<()> {
        let mesh_id = self.mesh_id().ok_or_else(|| anyhow!("not in a mesh"))?;
        let local = self.st.lock().unwrap().pending.get(node_id).map(|p| JoinRequest {
            node_id: node_id.to_owned(),
            name: p.name.clone(),
            code: p.code.clone(),
            sign_pub: p.sign_pub.clone(),
            noise_pub: p.noise_pub.clone(),
            role: p.role.clone(),
            host: self.me.clone(),
        });
        let req = match local {
            Some(r) => r,
            None => self.st.lock().unwrap().foreign.get(node_id).cloned().ok_or_else(|| anyhow!("that request is gone"))?,
        };
        let rec = Member::admit(
            &self.me,
            &self.ident,
            &mesh_id,
            node_id,
            &req.name,
            &req.sign_pub,
            &req.noise_pub,
            req.role.as_deref(),
        );
        // A rejoin must be newer than the removed record, even if this clock is behind.
        let rec = match members::trusted_admitted_at(&self.db, node_id, &self.me)? {
            Some(stored) => rec.admitted_after(&self.ident, stored)?,
            None => rec,
        };
        self.admit_via(&req.host, rec).await
    }

    /// Send a signed admission to the member the node waits on, or take it here.
    async fn admit_via(&self, host: &str, rec: Member) -> Result<()> {
        if host == self.me {
            return self.admit_record(rec);
        }
        let id = rec.node_id.clone();
        self.rpc(host, "mesh.admit", json!({ "record": rec }), RPC_TIMEOUT).await?;
        if self.st.lock().unwrap().foreign.remove(&id).is_some() {
            self.emit_status();
        }
        Ok(())
    }

    async fn reject(&self, node_id: &str) -> Result<()> {
        if self.reject_local(node_id) {
            return Ok(());
        }
        let host = self.st.lock().unwrap().foreign.get(node_id).map(|r| r.host.clone());
        let host = host.ok_or_else(|| anyhow!("that request is gone"))?;
        self.reject_via(&host, node_id).await
    }

    async fn reject_via(&self, host: &str, node_id: &str) -> Result<()> {
        if host == self.me {
            return if self.reject_local(node_id) { Ok(()) } else { Err(anyhow!("that request is gone")) };
        }
        self.rpc(host, "mesh.reject", json!({ "nodeId": node_id }), RPC_TIMEOUT).await?;
        if self.st.lock().unwrap().foreign.remove(node_id).is_some() {
            self.emit_status();
        }
        Ok(())
    }

    /// Decline a node waiting here. False when none does.
    fn reject_local(&self, node_id: &str) -> bool {
        let Some(p) = self.st.lock().unwrap().pending.remove(node_id) else { return false };
        let _ = p.tx.send(Msg::Rejected { reason: "a member declined the request".into() });
        self.emit_status();
        true
    }

    /// An observer record syncs to every computer, and one that predates the role would treat it
    /// as a full member. So admit one only when every computer has reported it enforces the role.
    fn require_observer_support(&self, mesh_id: &str) -> Result<()> {
        let mems = members::list(&self.db)?;
        for m in mems.iter().filter(|m| m.mesh_id == mesh_id && m.node_id != self.me && !m.is_removed() && !m.is_phone()) {
            if !self.peer_enforces_observer(&m.node_id) {
                bail!("Update {} to this Patchbay version (or newer) before adding an observer; it hasn't reported support for one", m.name);
            }
        }
        Ok(())
    }

    /// A scoped record syncs to every computer, and one that predates scopes would serve the
    /// phone as a full member. So admit one only when every computer has reported it enforces them: its last
    /// Hello announced [`enforces_scopes`], and it is connected now (the live session's).
    fn require_scope_support(&self, mesh_id: &str) -> Result<()> {
        let mems = members::list(&self.db)?;
        for m in mems.iter().filter(|m| m.mesh_id == mesh_id && m.node_id != self.me && !m.is_removed() && !m.is_phone()) {
            if !self.session_enforces_scopes(&m.node_id) {
                bail!("Update {} to this Patchbay version (or newer) before limiting a phone; it hasn't reported support for scopes", m.name);
            }
        }
        Ok(())
    }

    /// Whether the mesh holds an observer (a read-only phone) that has not been removed.
    fn has_observer_member(&self, mesh_id: &str) -> Result<bool> {
        Ok(members::list(&self.db)?.iter().any(|m| m.mesh_id == mesh_id && !m.is_removed() && m.is_observer()))
    }

    /// Whether a peer with these features is unfit for this mesh as it stands now.
    fn lacks_feature_for_mesh(&self, observer_ok: bool, scopes_ok: bool) -> Result<bool> {
        let Some(mesh_id) = self.mesh_id() else { return Ok(false) };
        Ok((!observer_ok && self.has_observer_member(&mesh_id)?) || (!scopes_ok && self.has_scoped_member(&mesh_id)?))
    }

    /// An observer or scoped record was just stored: close every open computer session whose Hello
    /// lacked the matching feature, before any further batch reaches it.
    fn drop_unsupporting_sessions(&self) {
        let sessions: Vec<(String, bool, bool, CancellationToken)> = self
            .st
            .lock()
            .unwrap()
            .sessions
            .iter()
            .map(|(n, s)| (n.clone(), s.observer_ok, s.scopes_ok, s.kill.clone()))
            .collect();
        for (node, observer_ok, scopes_ok, kill) in sessions {
            if self.lacks_feature_for_mesh(observer_ok, scopes_ok).unwrap_or(true) {
                tracing::warn!("mesh: dropping {node}: it can't enforce this mesh's observers or scopes");
                kill.cancel();
            }
        }
    }

    fn has_scoped_member(&self, mesh_id: &str) -> Result<bool> {
        Ok(members::list(&self.db)?.iter().any(|m| m.mesh_id == mesh_id && !m.is_removed() && m.is_scoped()))
    }

    /// Admit the node waiting here with `rec`, signed by a computer member. The record has
    /// to be for this very request, so a signature can't be replayed for other keys.
    fn admit_record(&self, rec: Member) -> Result<()> {
        let _one_at_a_time = self.admit_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mesh_id = self.mesh_id().ok_or_else(|| anyhow!("not in a mesh"))?;
        let (matches, role, tx, observer_ok, scopes_ok, secret_removal_ok, hello_features) = {
            let st = self.st.lock().unwrap();
            let p = st.pending.get(&rec.node_id).ok_or_else(|| anyhow!("that request is gone"))?;
            let matches = rec.name == p.name && rec.sign_pub == p.sign_pub && rec.noise_pub == p.noise_pub && rec.role == p.role;
            (matches, p.role.clone(), p.tx.clone(), p.observer_ok, p.scopes_ok, p.secret_removal_ok, p.features.clone())
        };
        if !matches || rec.mesh_id != mesh_id || rec.is_removed() || rec.approver == rec.node_id {
            bail!("the admission doesn't match the request");
        }
        if role.as_deref() == Some(ROLE_OBSERVER) {
            self.require_observer_support(&mesh_id)?;
        }
        if rec.is_scoped() {
            // A phone that can't enforce its own limit, or a computer that can't enforce it for
            // it, must not be handed a record it would read as full access.
            if !scopes_ok {
                bail!("the phone must be updated before it can be given a limit");
            }
            self.require_scope_support(&mesh_id)?;
        }
        // A computer that waited while a scoped phone was admitted must still be able to enforce it.
        if role.is_none() && !scopes_ok && self.has_scoped_member(&mesh_id)? {
            bail!("the computer must be updated before it can join a mesh that has scoped phones");
        }
        // A computer that waited while an observer was admitted must still be able to enforce the role.
        if role.is_none() && !observer_ok && members::list(&self.db)?.iter().any(|m| m.mesh_id == mesh_id && !m.is_removed() && m.is_observer()) {
            bail!("{} must be updated before it can join a mesh that has observers", self.st.lock().unwrap().pending.get(&rec.node_id).map(|p| p.name.clone()).unwrap_or_default());
        }
        let approver = members::get(&self.db, &rec.approver)?
            .filter(|m| m.mesh_id == mesh_id && !m.is_removed())
            .ok_or_else(|| anyhow!("the approver isn't a member"))?;
        if approver.is_phone() {
            bail!("{}", patchbay_mesh::member::PHONE_CANNOT_APPROVE);
        }
        if !rec.admission_valid(&approver.sign_pub) {
            bail!("bad admission signature");
        }
        // Everything that can still refuse comes BEFORE the admission is stored: a refused joiner leaves
        // no row. A phone gets no data key: it holds no secrets and syncs nothing.
        // A computer with no data key to hand over is refused here, before the write; the key itself is read
        // again right before the send (a rotation in between must not hand the joiner a stale one).
        if role.is_none() {
            self.data_key().ok_or_else(|| anyhow!("no mesh data key"))?;
        }
        // A sync may have stored a gated record since the checks above: the list the joiner is sent
        // must pass, judged in the same transaction as the write (a computer only; a phone enforces
        // nothing of the others).
        let joiner = members::JoinerFeatures { observers: observer_ok, scopes: scopes_ok };
        let recs = if role.is_none() {
            members::admit_for_joiner(&self.db, &rec, &self.me, joiner)?
        } else {
            members::admit_checked(&self.db, &rec, &self.me)?;
            members::trusted_list(&self.db, &mesh_id, &self.me)?
        };
        if role.is_none() {
            self.note_secret_removal_support(&rec.node_id, secret_removal_ok);
            self.note_hello_features(&rec.node_id, &hello_features);
        }
        if rec.is_scoped() {
            self.revoke_scoped_remote(&rec.node_id);
        }
        // Ordering with `session()`: the record above is committed (same database) before this scan runs, and a session
        // is inserted before ITS scan runs; so for any computer either this scan sees its session, or its scan sees
        // this record. Neither can miss the other.
        self.drop_unsupporting_sessions();
        self.changed.send_modify(|v| *v += 1);
        // A sync can still store a gated record between the transaction and this send: the list it gets
        // is judged once more. (A refusal here leaves the row, which every Hello of this computer is
        // refused against while the mesh holds a feature it lacks; the common case never gets here.)
        let recs = if role.is_none() {
            let now = members::trusted_list(&self.db, &mesh_id, &self.me)?;
            if joiner.lacks_for(&now) {
                bail!("the computer must be updated before it can join a mesh that has observers or scoped phones");
            }
            now
        } else {
            recs
        };
        let data_key = match role {
            Some(_) => String::new(),
            None => self.data_key().ok_or_else(|| anyhow!("no mesh data key"))?.encode(),
        };
        tx.send(Msg::Admitted { members: recs, data_key }).map_err(|_| anyhow!("the node disconnected"))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn session(
        self: Arc<Self>,
        mut sec: Secure,
        mut link: Link,
        node: String,
        name: String,
        features: Vec<String>,
        opener: String,
        via: Option<String>,
        url: Option<String>,
        token: CancellationToken,
    ) -> Result<()> {
        #[cfg(test)]
        {
            let hold = self.st.lock().unwrap().session_hold.take();
            if let Some((reached, release)) = hold {
                reached.notify_one();
                release.notified().await;
            }
        }
        let observer_ok = features.iter().any(|f| f == FEATURE_OBSERVER);
        let scopes_ok = enforces_scopes(&features);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let kill = token.child_token();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut st = self.st.lock().unwrap();
            let keep_new = match st.sessions.get(&node) {
                None => true,
                // A session whose loop has ended never beats a live connection.
                Some(old) if old.tx.is_closed() => true,
                Some(old) if old.via.is_some() && via.is_none() => true,
                Some(old) if old.via.is_none() && via.is_some() => false,
                Some(old) => {
                    let preferred = std::cmp::min(self.me.clone(), node.clone());
                    // Two connections opened at once: keep the one the lower id opened. A
                    // reconnect from the same side replaces the stale one.
                    old.opener != preferred || opener == preferred
                }
            };
            if !keep_new {
                return Ok(());
            }
            if let Some(old) = st.sessions.insert(
                node.clone(),
                Sess { id, tx: tx.clone(), kill: kill.clone(), via: via.clone(), url: url.clone(), rtt: None, opener, observer_ok, scopes_ok },
            ) {
                old.kill.cancel();
            }
            st.latest_session.insert(node.clone(), id);
            for s in st.streams.values_mut().filter(|s| s.streamer == node) {
                s.lost_at = None;
            }
            st.auth_failed.remove(&node);
            if let Some(u) = &url {
                st.auth_failed.remove(u);
            }
            // The Hello of the session that won arbitration is the one on record, written under the same lock as
            // the arbitration: a connection that lost it, was discarded, or was replaced a moment later can
            // never overwrite the record of the one that stayed.
            self.record_hello_features(&mut st, &node, &features);
        }
        // The Hello was checked before arbitration: a scoped phone admitted in between would otherwise find this
        // session already in place. Judged again now that it is inserted; admission drops unsupporting sessions
        // after storing its record, so one of the two always sees the other.
        self.drop_unsupporting_sessions();
        #[cfg(test)]
        {
            let hold = self.st.lock().unwrap().session_hold_after.take();
            if let Some((reached, release)) = hold {
                reached.notify_one();
                release.notified().await;
            }
        }
        self.check_problem();
        tracing::info!("mesh: connected to {name}{}", via.as_ref().map(|v| format!(" via {v}")).unwrap_or_default());
        self.emit_status();
        self.send_links();
        self.notify_stale(&node);
        // The events missed while the link was down may have changed what the session list
        // shows for its sessions: take that from the host, as it knows best.
        tokio::spawn(self.clone().reconcile_live(node.clone()));

        // A batch was not applied, or a message could not be read (it may have been one): no later batch of this link
        // may be applied, since its `upto` would count the missing one as received.
        let mut missed = false;

        // Everything from here on runs inside `res`, so a failure anywhere (the peer dropping the
        // link mid-greeting, say) still reaches the cleanup below. Returning early would leave a
        // dead session registered, shown as connected while every RPC to it fails.
        let res: Result<()> = async {
            let db = self.db.clone();
            let my_vv = tokio::task::spawn_blocking(move || db.with_conn(|c| sync::version_vector(c))).await??;
            send(&mut sec, &link, &Msg::SyncVv { vv: my_vv })?;
            for r in self.st.lock().unwrap().links.values() {
                let _ = tx.send(Msg::Links(r.clone()));
            }
            for p in self.own_stream_snapshots() {
                send(&mut sec, &link, &Msg::Event { name: "mesh://chat".into(), payload: p })?;
            }
            // Nodes already waiting here may be decided there too.
            for req in self.local_requests() {
                send(&mut sec, &link, &Msg::Event { name: EV_JOIN_REQUEST.into(), payload: json!(req) })?;
            }
            let greeting = self.handler.read().unwrap().clone().map(|h| h.greeting()).unwrap_or_default();
            for (name, payload) in greeting {
                send(&mut sec, &link, &Msg::Event { name, payload })?;
            }
            let mut peer_vv: Option<VersionVector> = None;
            let mut split_warned = false;
            let mut changed = self.changed.subscribe();
            let mut ping = tokio::time::interval(Duration::from_secs(5));
            let mut last_seen = Instant::now();
            // At most one sync batch is on its way. The peer takes messages one after another and applies a batch
            // before it reads on, so its answer to the Ping sent right after a batch says the batch is done.
            // Without this a peer that applies slower than we change things collects a queue that every call
            // waits behind. `sync_due` stays set while changes wait; the next batch is read from the
            // database when it goes out, so it holds all of them.
            let mut sync_due = false;
            // The Ping after the batch that is on its way, and when that one stops holding the next back: a link
            // delivers in order or ends, but a peer that never answers must not stop sync.
            let mut unanswered: Option<(i64, tokio::time::Instant)> = None;
            // Every Ping has its own time, so the Pong for a keepalive is never taken for a batch's.
            let mut last_ping = 0;
            let mut ping_time = move || {
                last_ping = now_ms().max(last_ping + 1);
                last_ping
            };
            loop {
                if sync_due
                    && unanswered.is_none()
                    && let Some(pv) = peer_vv.as_mut()
                {
                    match self.push_batch(&mut sec, &link, pv, observer_ok, scopes_ok, &mut split_warned).await? {
                        Some(more) => {
                            sync_due = more;
                            let t = ping_time();
                            send(&mut sec, &link, &Msg::Ping { t })?;
                            unanswered = Some((t, tokio::time::Instant::now() + SYNC_ACK_WAIT));
                        }
                        None => sync_due = false,
                    }
                }
                let give_up = unanswered.map(|(_, until)| until);
                tokio::select! {
                    _ = kill.cancelled() => {
                        // What waited goes out now (a removal record, say: the peer is about to be cut off),
                        // unless another connection to the peer took over and syncs by itself.
                        let replaced = self.st.lock().unwrap().sessions.get(&node).is_some_and(|s| s.id != id);
                        if sync_due && !replaced && let Some(pv) = peer_vv.as_mut() {
                            while self.push_batch(&mut sec, &link, pv, observer_ok, scopes_ok, &mut split_warned).await? == Some(true) {}
                        }
                        return Ok(());
                    }
                    _ = async { tokio::time::sleep_until(give_up.unwrap()).await }, if give_up.is_some() => {
                        tracing::debug!("mesh: a sync batch got no answer; sending the next one");
                        unanswered = None;
                    }
                    m = recv_timed(&mut sec, &mut link) => {
                        #[cfg(test)]
                        if m.is_err() {
                            let hold = self.st.lock().unwrap().unreadable_hold.take();
                            if let Some((reached, release)) = hold {
                                reached.notify_one();
                                release.notified().await;
                            }
                        }
                        let Some((m, waited)) = m.inspect_err(|_| missed = true)? else { return Ok(()) };
                        last_seen = Instant::now();
                        if waited > SLOW_WAIT {
                            self.warn_slow("wait", m.kind(), waited, link.rx.len());
                        }
                        match m {
                            Msg::SyncVv { vv } => {
                                peer_vv = Some(vv);
                                sync_due = true;
                            }
                            Msg::SyncOps { ops, upto } => {
                                if let Some(pv) = peer_vv.as_mut() {
                                    sync::merge(pv, &upto);
                                }
                                let t0 = Instant::now();
                                self.clone().apply_ops(ops, upto).await.inspect_err(|_| missed = true)?;
                                if t0.elapsed() > SLOW_BATCH {
                                    self.warn_slow("apply", "sync_ops", t0.elapsed(), link.rx.len());
                                }
                            }
                            #[cfg(test)]
                            Msg::Ping { t } if self.st.lock().unwrap().bad_pongs.is_some() => {
                                if self.st.lock().unwrap().bad_pongs == Some(true) {
                                    send(&mut sec, &link, &Msg::Pong { t: t - 1 })?;
                                }
                            }
                            Msg::Ping { t } => send(&mut sec, &link, &Msg::Pong { t })?,
                            Msg::Pong { t } => {
                                if unanswered.is_some_and(|(sent, _)| sent == t) {
                                    unanswered = None;
                                }
                                let rtt = (now_ms() - t).clamp(0, u32::MAX as i64) as u32;
                                if let Some(s) = self.st.lock().unwrap().sessions.get_mut(&node).filter(|s| s.id == id) {
                                    s.rtt = Some(rtt);
                                }
                            }
                            other => self.clone().handle(&node, other, &tx),
                        }
                    }
                    out = rx.recv() => {
                        let Some(out) = out else { return Ok(()) };
                        send(&mut sec, &link, &out)?;
                    }
                    r = changed.changed() => {
                        if r.is_err() { return Ok(()) }
                        sync_due = true;
                    }
                    _ = ping.tick() => {
                        if last_seen.elapsed() > Duration::from_secs(30) {
                            bail!("peer stopped responding");
                        }
                        send(&mut sec, &link, &Msg::Ping { t: ping_time() })?;
                    }
                }
            }
        }
        .await;

        // No answer can come any more, on this connection or another: tell the callers now. Closed first, so a call
        // either was queued by now and is found here, or fails to queue.
        rx.close();
        self.rpc_waiters.lock().unwrap().retain(|_, w| w.session != id);

        let (removed, orphaned) = {
            let mut st = self.st.lock().unwrap();
            let mine = st.sessions.get(&node).is_some_and(|s| s.id == id);
            let mut orphaned = Vec::new();
            if mine {
                st.sessions.remove(&node);
                // What waited on that member can't be decided through it now; it announces again
                // when we reconnect.
                st.foreign.retain(|k, r| {
                    let keep = r.host != node;
                    if !keep {
                        orphaned.push(k.clone());
                    }
                    keep
                });
                for (ring, _, src) in st.rings.values_mut() {
                    if src.as_deref() == Some(node.as_str()) {
                        ring.mark_stale();
                    }
                }
                let now = now_ms();
                for s in st.streams.values_mut().filter(|s| s.streamer == node && !s.done) {
                    s.lost_at.get_or_insert(now);
                }
            }
            (mine, orphaned)
        };
        for k in orphaned {
            self.to_phones(Msg::Event { name: EV_JOIN_RESOLVED.into(), payload: json!({ "nodeId": k }) });
        }
        if removed {
            tracing::info!("mesh: disconnected from {name}");
            self.emit_status();
            self.send_links();
        }
        // The peer closed the link while this computer was still busy, so a send failed before everything received
        // was read. Its last changes still count (that it left the mesh, say); its calls don't: they were
        // reported as failed. Asked again before every batch, as each can take a while: `kill` also ends with this
        // node's own run (`stop`, `leave`).
        if link.tx.is_closed() && !missed {
            let noise_pub = hex::encode(sec.remote_static);
            while let Ok((_, frame)) = link.rx.try_recv() {
                let Ok(whole) = sec.open(&frame) else { break };
                let Some(whole) = whole else { continue };
                // Not readable: the loop above ends there too (see `missed`).
                let Ok(m) = serde_json::from_slice::<Msg>(&whole) else { break };
                if let Msg::SyncOps { ops, upto } = m {
                    if kill.is_cancelled() || !self.may_drain(&node, id, &noise_pub) {
                        break;
                    }
                    self.clone().apply_ops(ops, upto).await?;
                }
            }
        }
        #[cfg(test)]
        {
            let mut left = 0;
            while let Ok((_, frame)) = link.rx.try_recv() {
                if let Ok(Some(whole)) = sec.open(&frame)
                    && let Ok(Msg::SyncOps { .. }) = serde_json::from_slice::<Msg>(&whole)
                {
                    left += 1;
                }
            }
            let mut st = self.st.lock().unwrap();
            st.batches_left = st.batches_left.max(left);
        }
        res
    }

    /// Whether the ended session `id` may apply another batch it had received from `node`: no newer session with it
    /// was opened since (that one's SyncVv asks for what is missing, even if it has ended too), and it is still
    /// the member that connected, as its Hello was checked. A database error counts as no.
    fn may_drain(&self, node: &str, id: u64, noise_pub: &str) -> bool {
        if self.st.lock().unwrap().latest_session.get(node) != Some(&id) {
            return false;
        }
        let Some(mesh_id) = self.mesh_id() else { return false };
        let known = members::get(&self.db, node).ok().flatten();
        known.is_some_and(|m| m.mesh_id == mesh_id && !m.is_phone() && !m.is_removed() && m.noise_pub == noise_pub)
    }

    /// Send a peer the next batch of changes it lacks. `Some(more)`: one went out, and whether changes were left
    /// for another. `None`: it lacks nothing.
    async fn push_batch(&self, sec: &mut Secure, link: &Link, peer_vv: &mut VersionVector, observer_ok: bool, scopes_ok: bool, split_warned: &mut bool) -> Result<Option<bool>> {
        loop {
            // Before the read too: a refusal here costs nothing. The check that decides is the one made on the
            // batch's own snapshot below.
            if self.lacks_feature_for_mesh(observer_ok, scopes_ok)? {
                bail!("this computer must be updated before it can sync with a mesh that has observers or scoped devices");
            }
            let db = self.db.clone();
            let vv = peer_vv.clone();
            let (me, peer) = (self.me.clone(), sync::PeerFeatures { observers: observer_ok, scopes: scopes_ok });
            // The reads AND the feature check under one lock, on one snapshot: the batch may hold an
            // observer or a scoped phone this peer can't enforce, and no write (a removal included) can
            // land between the read and the check that judges it (pb-20261204-26). The peer reconnects
            // and the per-Hello check refuses it (pb-20261204-13).
            let (mine, batch, lacks) = tokio::task::spawn_blocking(move || {
                db.with_conn(|c| sync::read_batch_for(c, &vv, SYNC_BATCH, &me, peer))
            })
            .await??;
            if lacks {
                tracing::warn!("mesh: not syncing to a computer that can't enforce this mesh's observers or scopes");
                bail!("this computer must be updated before it can sync with a mesh that has observers or scoped devices");
            }
            if batch.split && !*split_warned {
                *split_warned = true;
                tracing::warn!("mesh: member record split across batches: link too far behind");
            }
            if batch.ops.is_empty() && !batch.more {
                // The peer lacks nothing that still matters (gaps are superseded changes):
                // adopt our view so the next check starts from here.
                for (o, s) in mine {
                    let e = peer_vv.entry(o).or_insert(0);
                    *e = (*e).max(s);
                }
                return Ok(None);
            }
            sync::merge(peer_vv, &batch.upto);
            let more = batch.more;
            if !batch.upto.is_empty() {
                #[cfg(test)]
                if std::mem::take(&mut self.st.lock().unwrap().garble_batch) {
                    for f in sec.seal(br#"{"type":"sync_ops","ops":0}"#)? {
                        link.tx.send((Instant::now(), f)).map_err(|_| anyhow!("connection closed"))?;
                    }
                    return Ok(Some(more));
                }
                send(sec, link, &Msg::SyncOps { ops: batch.ops, upto: batch.upto })?;
                return Ok(Some(more));
            }
            if !more {
                return Ok(None);
            }
        }
    }

    /// Log that this computer is slow to take what a peer sends: `what` is `apply` (one sync batch) or `wait` (a
    /// message, since it came off the socket), `kind` the message's type and `queued` the frames still
    /// waiting on that link. No names, addresses or content.
    fn warn_slow(&self, what: &'static str, kind: &'static str, took: Duration, queued: usize) {
        let left_out = {
            let mut log = self.slow_log.lock().unwrap();
            match log.get_mut(what) {
                Some((at, n)) if at.elapsed() < SLOW_LOG_EVERY => {
                    *n += 1;
                    return;
                }
                _ => log.insert(what, (Instant::now(), 0)).map_or(0, |(_, n)| n),
            }
        };
        let ms = took.as_millis();
        tracing::warn!(what, kind, ms, queued, left_out, "mesh: slow to take what a peer sends");
        crate::agent_messaging::log_mesh_slow(&self.data_dir, what, kind, ms, queued, left_out);
    }

    async fn apply_ops(self: Arc<Self>, ops: Vec<Op>, upto: VersionVector) -> Result<()> {
        #[cfg(test)]
        {
            let fail = self.st.lock().unwrap().fail_apply.take();
            if let Some((reached, release)) = fail {
                reached.notify_one();
                release.notified().await;
                bail!("this batch fails (test)");
            }
        }
        // A peer's provider delete must end this computer's ChatGPT sign-in (A4): the local registration is
        // captured before the row is deleted (it is local-only, so the synced ops never carry it).
        let chatgpt_deletes = Self::chatgpt_deletes_to_sign_out(&self.db, &ops);
        let db = self.db.clone();
        let defaults = Defaults { data_dir: self.data_dir.clone() };
        let applied = tokio::task::spawn_blocking(move || {
            db.with_conn(|c| -> Result<Applied> {
                let a = sync::apply(c, &ops, &defaults)?;
                sync::record_upto(c, &upto)?;
                Ok(a)
            })
        })
        .await??;
        if applied.rows.is_empty() {
            return Ok(());
        }
        self.after_apply(&applied);
        if !chatgpt_deletes.is_empty() {
            let (db, data_dir) = (self.db.clone(), self.data_dir.clone());
            crate::api::spawn(async move {
                crate::chatgpt_fence::sign_out_deleted_registrations(&db, &data_dir, chatgpt_deletes).await;
            });
        }
        // Other peers may lack these too.
        self.changed.send_modify(|v| *v += 1);
        Ok(())
    }

    /// The local ChatGPT registrations behind provider deletes in `ops`, read BEFORE they are applied: the
    /// registration is a local-only column, so a synced tombstone never carries it.
    fn chatgpt_deletes_to_sign_out(db: &Db, ops: &[Op]) -> Vec<(String, String)> {
        ops.iter()
            .filter(|o| o.t == "providers" && o.c == sync::TOMBSTONE)
            .filter_map(|o| db.chatgpt_registration(&o.k).ok().flatten().map(|r| (o.k.clone(), r)))
            .collect()
    }

    fn after_apply(&self, applied: &Applied) {
        if applied.tables.contains("mesh_members") {
            self.drop_unsupporting_sessions();
            let mut drop_nodes = Vec::new();
            for (t, pk) in &applied.rows {
                if t != "mesh_members" {
                    continue;
                }
                if let Ok(Some(m)) = members::get(&self.db, pk) {
                    match members::verify_record(&self.db, &m) {
                        Ok(_) => {}
                        Err(e) => tracing::warn!("mesh: {e:#}"),
                    }
                    if m.is_removed() {
                        drop_nodes.push(m.node_id.clone());
                    } else if m.is_scoped() {
                        self.revoke_scoped_remote(&m.node_id);
                    }
                }
            }
            for n in drop_nodes {
                if n == self.me {
                    tracing::warn!("mesh: this node was removed from the mesh");
                    self.ui(
                        "mesh://error",
                        json!({
                            "kind": "removed",
                            "title": "This computer was removed from the mesh",
                            "message": "It no longer syncs with the other computers. Its chats and sessions stay here.",
                        }),
                    );
                    if let Some(t) = self.run.lock().unwrap().take() {
                        t.cancel();
                    }
                    if let Some(why) = forget_mesh_keys(self.keys.as_ref()) {
                        tracing::warn!("mesh: could not remove this computer's mesh key after it was removed: {why}");
                        self.ui(
                            "mesh://error",
                            json!({
                                "kind": "key",
                                "title": "Couldn't remove this computer's mesh key",
                                "message": format!("It was removed from the mesh, but its mesh key is still in {} ({why}). Remove it there.", crate::secret_vault::PASSWORD_STORE),
                            }),
                        );
                    }
                } else {
                    self.drop_session_soon(&n);
                }
            }
            self.emit_status();
        }
        if applied.tables.contains("providers") {
            // A provider deleted on another computer leaves no key or extra headers behind in this keychain.
            for (account, why) in secrets::drop_removed_providers(&self.db, self.keys.as_ref(), &applied.rows) {
                tracing::warn!(account, "mesh: could not remove a deleted provider's key: {why}");
                self.ui(
                    "mesh://error",
                    json!({
                        "kind": "key",
                        "title": "Couldn't remove a deleted provider's key",
                        "message": format!("The provider was deleted on another computer, but its key is still in {} ({account}: {why}). Remove it there.", crate::secret_vault::PASSWORD_STORE),
                    }),
                );
            }
        }
        if applied.tables.contains("mesh_secrets") {
            // A marker whose key could not be deleted is tried again on every apply.
            let _ = secrets::retry_markers(&self.db, self.keys.as_ref());
        }
        if applied.tables.contains("mesh_secrets")
            && let Some(dk) = self.data_key()
        {
            for (t, pk) in &applied.rows {
                if t == "mesh_secrets"
                    && let Err(e) = secrets::install(&self.db, self.keys.as_ref(), &dk, pk)
                {
                    tracing::warn!("mesh: installing secret: {e:#}");
                    self.ui(
                        "mesh://error",
                        json!({ "kind": "key", "title": "Couldn't install a synced API key", "message": format!("{e:#}") }),
                    );
                }
            }
        }
        if let Some(h) = self.handler.read().unwrap().clone() {
            h.synced(applied);
        }
        let tables: Vec<&String> = applied.tables.iter().collect();
        self.ui("mesh://changed", json!({ "tables": tables }));
    }

    fn handle(self: Arc<Self>, from: &str, m: Msg, reply: &mpsc::UnboundedSender<Msg>) {
        match m {
            Msg::Event { name, payload } if name == EV_JOIN_REQUEST => self.foreign_request(from, payload),
            Msg::Event { name, payload } if name == EV_JOIN_RESOLVED => self.foreign_resolved(from, payload),
            Msg::Event { name, payload } => {
                if name == "mesh://chat" {
                    self.track_stream(&payload);
                }
                self.fanout(Some(from), &name, &payload);
                if let Some(h) = self.handler.read().unwrap().clone() {
                    h.event(from, &name, &payload);
                }
                self.ui(&name, payload);
            }
            Msg::Rpc { id, method, params } => {
                let reply = reply.clone();
                let from = from.to_owned();
                tokio::spawn(async move {
                    let r = self.clone().serve_rpc(from, method, params).await;
                    let msg = match r {
                        Ok(v) => Msg::RpcResult { id, ok: Some(v), err: None },
                        Err(e) => Msg::RpcResult { id, ok: None, err: Some(format!("{e:#}")) },
                    };
                    let _ = reply.send(msg);
                });
            }
            Msg::RpcResult { id, ok, err } => {
                let mut waiters = self.rpc_waiters.lock().unwrap();
                match waiters.remove(&id) {
                    Some(w) if w.node == from => {
                        let _ = w.tx.send(match err {
                            Some(e) => Err(e),
                            None => Ok(ok.unwrap_or(Value::Null)),
                        });
                    }
                    // Wrong peer (or a phone) answered: put the waiter back for the real host.
                    Some(entry) => {
                        waiters.insert(id, entry);
                    }
                    None => {}
                }
            }
            Msg::Links(r) => {
                let (newer, remotes_changed) = {
                    let mut st = self.st.lock().unwrap();
                    let newer = r.origin != self.me && st.links.get(&r.origin).is_none_or(|old| old.ver < r.ver);
                    let remotes_changed = newer
                        && st
                            .links
                            .get(&r.origin)
                            .is_none_or(|old| {
                                let mut a = old.remotes.clone();
                                let mut b = r.remotes.clone();
                                a.sort();
                                b.sort();
                                a != b
                            });
                    if newer {
                        for (id, v) in &r.remote_versions {
                            st.remote_versions.insert(id.clone(), v.clone());
                        }
                        st.links.insert(r.origin.clone(), r.clone());
                    }
                    (newer, remotes_changed)
                };
                if newer {
                    self.learn_addrs(&r.origin, r.addrs.clone());
                    for (n, u) in r.peers.iter().filter(|(n, _)| *n != self.me) {
                        self.learn_addrs(n, [u.clone()]);
                    }
                    // Flood onwards.
                    let st = self.st.lock().unwrap();
                    for (n, s) in &st.sessions {
                        if n != from {
                            let _ = s.tx.send(Msg::Links(r.clone()));
                        }
                    }
                    drop(st);
                    if remotes_changed {
                        self.emit_status();
                    }
                }
            }
            Msg::DataKey { key } => {
                if let Some(dk) = DataKey::decode(&key)
                    && let Err(e) = self.adopt_data_key(dk)
                {
                    tracing::warn!("mesh: data key: {e:#}");
                    self.ui(
                        "mesh://error",
                        json!({ "kind": "key", "title": "Couldn't store the mesh data key", "message": format!("{e:#}") }),
                    );
                }
            }
            Msg::Relay { circuit, from: src, to, ttl, data, close } => self.relay(from, circuit, src, to, ttl, data, close),
            _ => {}
        }
    }

    // ---------------- RPC ----------------

    async fn rpc(&self, node: &str, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let (tx, session) = self
            .st
            .lock()
            .unwrap()
            .sessions
            .get(node)
            .map(|s| (s.tx.clone(), s.id))
            .ok_or_else(|| anyhow!("{} is offline", self.member_name(node)))?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (wtx, wrx) = oneshot::channel();
        self.rpc_waiters.lock().unwrap().insert(id, Waiter { node: node.to_owned(), session, tx: wtx });
        // Drop removes the waiter if this future is cancelled, times out, or returns early —
        // otherwise a cancelled wait leaves an entry a late peer reply could still fulfill.
        struct WaiterGuard<'a> {
            waiters: &'a Mutex<HashMap<u64, Waiter>>,
            id: u64,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.waiters.lock().unwrap().remove(&self.id);
            }
        }
        let _guard = WaiterGuard { waiters: &self.rpc_waiters, id };
        if tx.send(Msg::Rpc { id, method: method.to_owned(), params }).is_err() {
            return Err(anyhow!("{} disconnected", self.member_name(node)));
        }
        match tokio::time::timeout(timeout, wrx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(anyhow!(e)),
            Ok(Err(_)) => Err(NoAnswer::LinkEnded(self.member_name(node)).into()),
            Err(_) => Err(NoAnswer::Late(self.member_name(node)).into()),
        }
    }

    async fn serve_rpc(self: Arc<Self>, from: String, method: String, params: Value) -> Result<Value> {
        match method.as_str() {
            "mesh.file" => {
                // On a phone's behalf (stamped by the gateway): this computer judges whether that phone may see the
                // file, from its own records, as it does any other forwarded call. No origin: another computer's own fetch.
                crate::gateway::host_gate(&self.db, "mesh.file", &params)?;
                let sha = params["sha"].as_str().unwrap_or_default();
                let name = params["name"].as_str().unwrap_or_default();
                if !is_sha256(sha) {
                    bail!("bad file id");
                }
                let offset = params["offset"].as_u64().unwrap_or(0);
                let path = crate::attachments::stored_path(&self.data_dir, sha, name);
                read_chunk(&self.data_dir, path, offset).await
            }
            // Another computer member decides a node waiting here.
            "mesh.admit" => {
                let rec: Member = serde_json::from_value(params["record"].clone()).context("bad admission record")?;
                if rec.approver != from {
                    bail!("the admission isn't signed by the member that sent it");
                }
                self.admit_record(rec).map(|_| Value::Null)
            }
            "mesh.reject" => {
                let id = params["nodeId"].as_str().ok_or_else(|| anyhow!("missing nodeId"))?;
                if self.reject_local(id) { Ok(Value::Null) } else { Err(anyhow!("that request is gone")) }
            }
            _ => {
                let h = self.handler.read().unwrap().clone().ok_or_else(|| anyhow!("not ready"))?;
                h.call(from, method, params).await
            }
        }
    }

    fn scopes_supported(&self, node: &str) -> bool {
        self.session_enforces_scopes(node)
    }

    async fn ensure_file(self: Arc<Self>, sha: &str, name: &str, for_phone: Option<(String, Option<String>)>) -> Result<PathBuf> {
        if !is_sha256(sha) {
            bail!("bad file id");
        }
        let path = crate::attachments::stored_path(&self.data_dir, sha, name);
        if path.exists() {
            return Ok(path);
        }
        let peers: Vec<String> = self.st.lock().unwrap().sessions.keys().cloned().collect();
        for p in peers {
            match self.fetch_file(&p, sha, name, &path, for_phone.as_ref()).await {
                Ok(()) => return Ok(path),
                Err(e) => tracing::debug!("mesh: fetching {name} from {p}: {e:#}"),
            }
        }
        bail!("{name} isn't on this computer and no connected node has it")
    }

    async fn fetch_file(&self, node: &str, sha: &str, name: &str, dest: &std::path::Path, for_phone: Option<&(String, Option<String>)>) -> Result<()> {
        use sha2::{Digest, Sha256};
        let mut data = Vec::new();
        loop {
            let mut params = json!({ "sha": sha, "name": name, "offset": data.len() });
            if let Some((origin, scope)) = for_phone {
                params["origin"] = json!(origin);
                if let Some(t) = scope {
                    if !self.scopes_supported(node) {
                        bail!("{} must be updated before a limited phone can fetch a file from it", self.member_name(node));
                    }
                    params["scope"] = json!(t);
                }
            }
            let r = self.rpc(node, "mesh.file", params, RPC_TIMEOUT).await?;
            let chunk = B64.decode(r["data"].as_str().unwrap_or_default())?;
            data.extend_from_slice(&chunk);
            if r["eof"].as_bool().unwrap_or(true) || chunk.is_empty() {
                break;
            }
        }
        if hex::encode(Sha256::digest(&data)) != sha {
            bail!("checksum mismatch");
        }
        if let Some(dir) = dest.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let tmp = dest.with_extension("part");
        tokio::fs::write(&tmp, &data).await?;
        tokio::fs::rename(&tmp, dest).await?;
        Ok(())
    }

    fn broadcast(&self, m: Msg) {
        for s in self.st.lock().unwrap().sessions.values() {
            let _ = s.tx.send(m.clone());
        }
    }

    // ---------------- links & relaying ----------------

    fn send_links(&self) {
        let report = {
            let st = self.st.lock().unwrap();
            LinkReport {
                origin: self.me.clone(),
                ver: now_ms(),
                links: st
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.via.is_none())
                    .map(|(n, s)| (n.clone(), s.rtt.unwrap_or(50)))
                    .collect(),
                addrs: self.advertise(),
                peers: st
                    .sessions
                    .iter()
                    .filter(|(_, s)| s.via.is_none())
                    .filter_map(|(n, s)| s.url.clone().map(|u| (n.clone(), u)))
                    .collect(),
                remotes: st.remotes.keys().cloned().collect(),
                app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                observer_role: true,
                scopes: true,
                remote_versions: st
                    .remotes
                    .keys()
                    .filter_map(|id| st.remote_versions.get(id).map(|v| (id.clone(), v.clone())))
                    .collect(),
                os: Some(std::env::consts::OS.to_owned()),
            }
        };
        self.broadcast(Msg::Links(report));
    }

    /// First hop toward `target`: itself when directly connected, else a preferred relay when
    /// one is reachable, else the start of the lowest-latency path through the nodes' links.
    fn next_hop(&self, target: &str) -> Option<String> {
        let preferred = crate::prefs::load(&self.db).preferred_relays;
        let st = self.st.lock().unwrap();
        if st.sessions.get(target).is_some_and(|s| s.via.is_none()) {
            return Some(target.to_owned());
        }
        let direct: Vec<(String, u64)> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.via.is_none())
            .map(|(n, s)| (n.clone(), s.rtt.unwrap_or(50) as u64))
            .collect();
        hop_with_preference(&self.me, target, &direct, &st.links, &preferred)    }

    /// A connection to `target` tunnelled through other nodes.
    fn circuit_link(self: Arc<Self>, circuit: u64, target: String) -> Link {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        self.st.lock().unwrap().circuits.insert(circuit, in_tx);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<handshake::Frame>();
        let inner = self.clone();
        tokio::spawn(async move {
            while let Some((_, frame)) = out_rx.recv().await {
                inner.route(Msg::Relay {
                    circuit,
                    from: inner.me.clone(),
                    to: target.clone(),
                    ttl: 8,
                    data: Some(B64.encode(frame)),
                    close: false,
                });
            }
            inner.st.lock().unwrap().circuits.remove(&circuit);
            inner.route(Msg::Relay { circuit, from: inner.me.clone(), to: target, ttl: 8, data: None, close: true });
        });
        Link { tx: out_tx, rx: in_rx }
    }

    fn route(&self, m: Msg) {
        let Msg::Relay { to, .. } = &m else { return };
        let Some(hop) = self.next_hop(to) else { return };
        if let Some(s) = self.st.lock().unwrap().sessions.get(&hop) {
            let _ = s.tx.send(m);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn relay(self: Arc<Self>, prev: &str, circuit: u64, src: String, to: String, ttl: u8, data: Option<String>, close: bool) {
        if to != self.me {
            if ttl > 0 {
                self.route(Msg::Relay { circuit, from: src, to, ttl: ttl - 1, data, close });
            }
            return;
        }
        if close {
            self.st.lock().unwrap().circuits.remove(&circuit);
            return;
        }
        let Some(frame) = data.and_then(|d| relay_frame(&d)) else { return };
        let existing = self.st.lock().unwrap().circuits.get(&circuit).cloned();
        match existing {
            Some(tx) => {
                let _ = tx.send((Instant::now(), frame));
            }
            None => {
                // Someone is opening a connection to us through `prev`.
                let link = self.clone().circuit_link(circuit, src);
                if let Some(tx) = self.st.lock().unwrap().circuits.get(&circuit) {
                    let _ = tx.send((Instant::now(), frame));
                }
                let token = match self.run.lock().unwrap().clone() {
                    Some(t) => t,
                    None => return,
                };
                let via = prev.to_owned();
                let inner = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = inner.run_conn(link, false, None, None, Some(via), token).await {
                        tracing::debug!("mesh: relayed inbound: {e:#}");
                    }
                });
            }
        }
    }

    // ---------------- remote members (phones) ----------------

    fn ticket_key(&self, id: &[u8; TICKET_ID_LEN]) -> Option<[u8; 32]> {
        let st = self.st.lock().unwrap();
        st.tickets.get(id).filter(|t| t.expires > now_ms()).map(|t| t.key)
    }

    fn issue_ticket(&self, node: &str, noise_pub: [u8; 32]) -> Msg {
        let id: [u8; TICKET_ID_LEN] = rand::random();
        let key = random32();
        let expires = now_ms() + TICKET_MS;
        let mut st = self.st.lock().unwrap();
        // Keep the newest few per device.
        let mut mine: Vec<([u8; TICKET_ID_LEN], i64)> =
            st.tickets.iter().filter(|(_, t)| t.node == node).map(|(k, t)| (*k, t.expires)).collect();
        mine.sort_by_key(|x| x.1);
        while mine.len() >= 4 {
            let (k, _) = mine.remove(0);
            st.tickets.remove(&k);
        }
        st.tickets.insert(id, Ticket { node: node.to_owned(), noise_pub, key, expires });
        Msg::Ticket { id: hex::encode(id), key: hex::encode(key), expires }
    }

    /// A phone connecting: check it against its record (or park it for approval), then serve it.
    async fn remote_conn(self: Arc<Self>, mut sec: Secure, link: Link, theirs: Hello, token: CancellationToken) -> Result<()> {
        let Some(mesh_id) = self.mesh_id() else { bail!("not in a mesh") };
        let noise_pub = hex::encode(sec.remote_static);
        let known = members::get(&self.db, &theirs.node_id)?.filter(|m| m.mesh_id == mesh_id);
        let trusted = known.as_ref().is_some_and(|m| {
            !m.is_removed() && m.is_phone() && m.noise_pub == noise_pub && m.sign_pub == theirs.sign_pub
        });
        // A phone that left keeps its keys and its record here, so asking to join is what says
        // it left: it waits for Admitted and would ignore the session we'd otherwise serve.
        if !trusted || theirs.joining {
            if theirs.joining {
                #[cfg(test)]
                {
                    let d = self.st.lock().unwrap().join_delay.take();
                    if let Some(d) = d {
                        tokio::time::sleep(d).await;
                    }
                }
                return self.pending_join(sec, link, theirs, noise_pub, token).await;
            }
            if let Some(m) = &known {
                if m.is_removed() {
                    let _ = send(&mut sec, &link, &Msg::Rejected { reason: "this device was removed from the mesh".into() });
                    bail!("{} was removed from the mesh", m.name);
                }
                bail!("{} presented different keys than its admission record", m.name);
            }
            let rec = theirs.record.clone().filter(|r| {
                r.node_id == theirs.node_id && r.mesh_id == mesh_id && r.noise_pub == noise_pub && r.is_phone() && !r.is_removed()
            });
            match rec {
                Some(r) => members::admit_checked(&self.db, &r, &self.me)
                    .map_err(|e| {
                        // The phone can still be admitted again by a member that is in the mesh: say so, so its
                        // app shows that instead of a failed connection (pb-20261204-23).
                        if e.downcast_ref::<members::ApproverNotActive>().is_some() {
                            let _ = send(&mut sec, &link, &Msg::Rejected { reason: members::APPROVER_NOT_ACTIVE_REASON.into() });
                        }
                        e
                    })
                    .with_context(|| format!("can't verify the admission of {} yet", theirs.name))?,
                None => bail!("{} is not a member of this mesh", theirs.name),
            }
        }
        self.remote_session(sec, link, theirs.node_id, theirs.name, theirs.app_version, token).await
    }

    /// Serve a phone that uses this node as its gateway: its requests, the topics it follows,
    /// and a nudge whenever the lists it shows may have changed.
    async fn remote_session(
        self: Arc<Self>,
        mut sec: Secure,
        mut link: Link,
        node: String,
        name: String,
        app_version: Option<String>,
        token: CancellationToken,
    ) -> Result<()> {
        // Fail closed: nothing here limits a phone to its scope yet, so serving a scoped one would
        // give it full access. The refusal goes when the gateway enforces the scope. It is checked
        // again after the session registers and before every request, so a record that turns
        // scoped meanwhile (or whose revocation was missed) never leaves a full session behind.
        if self.phone_unserviceable(&node) {
            let _ = send(&mut sec, &link, &Msg::Rejected { reason: "this Patchbay can't enforce this device's limit yet; update it".into() });
            bail!("{} has a scope this build can't enforce yet", name);
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        let kill = token.child_token();
        if let Some(v) = app_version {
            self.st.lock().unwrap().remote_versions.insert(node.clone(), v);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // The member record decides, not the role the peer announced.
        let observer = !members::get(&self.db, &node).ok().flatten().is_some_and(|m| {
            m.is_remote() && !m.is_removed() && matches!(members::verify_record(&self.db, &m), Ok(true))
        });
        if !observer {
            sec.set_max_message(handshake::MAX_MESSAGE);
        }
        // Read before the state lock is taken: it asks the database.
        // A record that can't be read, or a scope this build can't parse, ends the connection: `None` means
        // "limited to nothing in particular", never "couldn't tell".
        let (live_roots, limited) = match members::trusted_get(&self.db, &node, &self.me) {
            Ok(Some(m)) => match Scope::from_record(m.scope.as_deref()) {
                Ok(Scope::Folders(roots)) => (Some(roots), true),
                Ok(Scope::All) => (None, false),
                Ok(_) => (None, true),
                Err(e) => bail!("{name} has a scope this build can't read ({e})"),
            },
            // No verified record here: it is refused every request, and is shown nothing it need not see.
            Ok(None) => (None, true),
            Err(e) => bail!("can't read {name}'s record: {e:#}"),
        };
        let old = self.st.lock().unwrap().remotes.insert(
            node.clone(),
            RemoteSess { id, tx: tx.clone(), kill: kill.clone(), subs: HashSet::new(), observer, live_roots, limited },
        );
        if let Some(old) = old {
            old.kill.cancel();
        }
        if self.phone_unserviceable(&node) {
            let _ = send(&mut sec, &link, &Msg::Rejected { reason: "this device's limit changed; update Patchbay".into() });
            self.st.lock().unwrap().remotes.retain(|_, r| r.id != id);
            bail!("{name} has a scope this build can't enforce yet");
        }
        #[cfg(test)]
        {
            self.st.lock().unwrap().phone_sessions += 1;
        }
        tracing::info!("mesh: phone {name} connected");
        self.emit_status();
        self.send_links();
        let ticket = self.issue_ticket(&node, sec.remote_static);
        send(&mut sec, &link, &ticket)?;
        // Nodes waiting to join, for the phone to decide.
        for req in self.all_requests().into_iter().filter(|_| !observer && !limited) {
            send(&mut sec, &link, &Msg::Event { name: EV_JOIN_REQUEST.into(), payload: json!(req) })?;
        }
        let mut changed = self.changed.subscribe();
        let mut index_due: Option<tokio::time::Instant> = None;
        let mut last_seen = Instant::now();
        let mut check = tokio::time::interval(Duration::from_secs(10));
        let res: Result<()> = async {
            loop {
                let due = async {
                    match index_due {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = kill.cancelled() => return Ok(()),
                    m = recv(&mut sec, &mut link) => {
                        let Some(m) = m? else { return Ok(()) };
                        last_seen = Instant::now();
                        match m {
                            Msg::Rpc { .. } if self.phone_unserviceable(&node) => {
                                let _ = send(&mut sec, &link, &Msg::Rejected { reason: "this device's limit changed; update Patchbay".into() });
                                bail!("{name} has a scope this build can't enforce yet");
                            }
                            Msg::Rpc { id, method, params } => self.clone().remote_rpc(&node, id, method, params, tx.clone()),
                            Msg::Ping { t } => send(&mut sec, &link, &Msg::Pong { t })?,
                            _ => {}
                        }
                    }
                    out = rx.recv() => {
                        let Some(out) = out else { return Ok(()) };
                        let out = if observer { observer_fit(&self.me, out) } else { out };
                        send(&mut sec, &link, &out)?;
                    }
                    r = changed.changed() => {
                        if r.is_err() {
                            return Ok(());
                        }
                        // Coalesced: an agent's turn writes often, and each nudge refetches lists.
                        index_due.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(1500));
                    }
                    _ = due => {
                        index_due = None;
                        let follows = self.st.lock().unwrap().remotes.get(&node).is_some_and(|r| r.id == id && r.subs.contains(rmt::TOPIC_INDEX));
                        if follows {
                            send(&mut sec, &link, &Msg::Event { name: rmt::EV_INDEX.into(), payload: Value::Null })?;
                        }
                    }
                    _ = check.tick() => {
                        if last_seen.elapsed() > REMOTE_TIMEOUT {
                            bail!("{name} stopped responding");
                        }
                    }
                }
            }
        }
        .await;
        let mine = {
            let mut st = self.st.lock().unwrap();
            let mine = st.remotes.get(&node).is_some_and(|r| r.id == id);
            if mine {
                st.remotes.remove(&node);
            }
            mine
        };
        if mine {
            tracing::info!("mesh: phone {name} disconnected");
            self.emit_status();
            self.send_links();
        }
        res
    }

    /// A phone says it's leaving: store its signed removal, which syncs to the other members, and
    /// void its resume tickets. The phone closes the connection itself.
    fn remote_left(&self, from: &str, params: &Value) -> Result<()> {
        let rec: Member = serde_json::from_value(params["record"].clone()).context("bad removal record")?;
        if rec.node_id != from || !rec.is_phone() || !rec.has_left() {
            bail!("the removal record doesn't match this device");
        }
        // Applied onto the record this node holds now, in one transaction (a delayed leave never
        // rolls a newer admission back); an already-removed phone is nothing to do.
        if !members::apply_leave(&self.db, &rec, &self.me)? {
            return Ok(());
        }
        self.st.lock().unwrap().tickets.retain(|_, t| t.node != from);
        tracing::info!("mesh: {} left the mesh", rec.name);
        self.changed.send_modify(|v| *v += 1);
        self.emit_status();
        Ok(())
    }

    /// A phone no longer admits anyone: only computers approve, so a lost phone can't mint
    /// members. Refused here, typed, before anything is forwarded; `admit_record` and
    /// `verify_against` refuse a phone-signed record too.
    async fn phone_admits(&self, _from: &str, _params: &Value) -> Result<()> {
        bail!("{}", patchbay_mesh::member::PHONE_CANNOT_APPROVE)
    }

    async fn phone_rejects(&self, params: &Value) -> Result<()> {
        let id = params["nodeId"].as_str().ok_or_else(|| anyhow!("missing nodeId"))?;
        self.reject(id).await
    }

    fn remote_rpc(self: Arc<Self>, from: &str, id: u64, method: String, params: Value, reply: mpsc::UnboundedSender<Msg>) {
        let from = from.to_owned();
        // An observer never reaches a handler, not even the ones below, outside its allowlist; any
        // other phone not outside the scope of its trusted record (`gateway::call` repeats this).
        let gate = if crate::gateway::is_restricted(&self.db, &from) {
            crate::gateway::observer_allows(&method, &params)
        } else {
            crate::gateway::scope_gate(&self.db, &from, &method, &params)
        };
        if let Err(e) = gate {
            let _ = reply.send(Msg::RpcResult { id, ok: None, err: Some(format!("{e:#}")) });
            return;
        }
        // Register the topics now, so events after this point follow the reply in order.
        let plans = (method == "remote.subscribe").then(|| self.plan_subscribe(&from, &params));
        tokio::spawn(async move {
            let r = match method.as_str() {
                "remote.subscribe" => Ok(self.clone().finish_subscribe(&from, plans.unwrap_or_default()).await),
                "remote.unsubscribe" => {
                    let topics: Vec<String> = serde_json::from_value(params["topics"].clone()).unwrap_or_default();
                    if let Some(r) = self.st.lock().unwrap().remotes.get_mut(&from) {
                        for t in topics {
                            r.subs.remove(&t);
                        }
                    }
                    Ok(Value::Null)
                }
                "remote.members" => Ok(Mesh(self.clone()).remote_members_for(&from)),
                "remote.leave" => self.remote_left(&from, &params).map(|_| Value::Null),
                "remote.admit" => self.phone_admits(&from, &params).await.map(|_| Value::Null),
                "remote.reject" => self.phone_rejects(&params).await.map(|_| Value::Null),
                "mesh.file" => self.clone().serve_rpc(from.clone(), method.clone(), params).await,
                m if m.starts_with("remote.") => {
                    let h = self.handler.read().unwrap().clone();
                    match h {
                        Some(h) => h.call(from, method, params).await,
                        None => Err(anyhow!("not ready")),
                    }
                }
                other => Err(anyhow!("{other} isn't available to a phone")),
            };
            let msg = match r {
                Ok(v) => Msg::RpcResult { id, ok: Some(v), err: None },
                Err(e) => Msg::RpcResult { id, ok: None, err: Some(format!("{e:#}")) },
            };
            let _ = reply.send(msg);
        });
    }

    /// Start following topics. A known point still in the ring resumes with a delta; anything
    /// else gets a snapshot (finished by [`finish_subscribe`] with the app's data).
    fn plan_subscribe(&self, from: &str, params: &Value) -> Vec<Plan> {
        let reqs = params["topics"].as_array().cloned().unwrap_or_default();
        // How far each session's saved transcript goes (a short database read, kept out of the lock).
        let throughs: HashMap<String, rmt::Point> = reqs
            .iter()
            .filter_map(|r| r["topic"].as_str()?.strip_prefix("session:"))
            .filter_map(|id| Some((id.to_owned(), self.db.code_transcript_through(id)?)))
            .collect();
        let mut st = self.st.lock().unwrap();
        let mut plans = Vec::new();
        for r in reqs {
            let Some(topic) = r["topic"].as_str().map(str::to_owned) else { continue };
            if let Some(rs) = st.remotes.get_mut(from) {
                rs.subs.insert(topic.clone());
            }
            let point: Option<rmt::Point> = serde_json::from_value(r["point"].clone()).ok();
            let ring = st.rings.get(&topic).map(|(r, _, _)| r);
            let last = ring.and_then(Ring::last);
            // A stale ring can't say that nothing came after its last event, so "nothing newer"
            // could be wrong. Reachable source: a snapshot (with the host's catch-up) gives the
            // truth. Unreachable: there is nothing better to resume from, and the phone is told
            // (`remote://stale`) when the source comes back.
            let resumable = st.rings.get(&topic).is_none_or(|(r, _, src)| {
                !r.is_stale() || src.as_ref().is_none_or(|n| !st.sessions.contains_key(n))
            });
            if let (Some(p), Some(ring)) = (&point, ring)
                && resumable
                && let Some(events) = ring.since(p)
            {
                plans.push(Plan {
                    topic,
                    delta: Some(events),
                    tail: Vec::new(),
                    covered: true,
                    full: None,
                    point: last.or(point),
                    through: None,
                    history: false,
                });
                continue;
            }
            // How far the session's saved transcript goes: what comes after it is what a phone is missing.
            let reach = topic.strip_prefix("session:").and_then(|id| throughs.get(id));
            let saved = reach.and_then(|t| ring.and_then(|r| r.after_saved(t)));
            // The reach the tail continues from, or none.
            let used = saved.as_ref().and(reach.cloned());
            let (tail, covered, full) = match ring {
                Some(_) if saved.is_some() => (saved.unwrap_or_default(), true, None),
                Some(ring) if topic.starts_with("session:") => {
                    let (tail, covered) =
                        ring.tail(|_, p| matches!(p["event"]["type"].as_str(), Some("promptDone" | "sessionReady")));
                    // The whole run, for a session no window has saved a transcript of.
                    let (all, complete) = ring.tail(|_, _| false);
                    // A saved transcript whose reach the ring cannot continue from lacks the turns in between.
                    (tail, covered && reach.is_none(), (complete && !all.is_empty()).then_some(all))
                }
                // No record of this session's events here (this node started after its turn did, or
                // dropped the ring when it sat idle): the host fills in what the turn has done.
                None if topic.starts_with("session:") => (Vec::new(), false, None),
                _ => (Vec::new(), true, None),
            };
            // The phone asks for the session's own record of its turns (`history`, see `Client::subscribe_with`).
            let history = r["history"] == true;
            plans.push(Plan { topic, delta: None, tail, covered, full, point: last, through: used, history });
        }
        plans
    }

    async fn finish_subscribe(self: Arc<Self>, from: &str, plans: Vec<Plan>) -> Value {
        let mut results = Vec::new();
        let roots = self.st.lock().unwrap().remotes.get(from).and_then(|r| r.live_roots.clone());
        for p in plans {
            // A replay or tail captured when the topic was registered is handed to a `folders` device only if
            // its session is inside its roots right now: the folder may have moved since it subscribed.
            if let Some(roots) = &roots {
                let ok = p.topic == rmt::TOPIC_INDEX
                    || p.topic.strip_prefix("session:").is_some_and(|id| crate::gateway::session_reachable_by_folders(&self.db, roots, id));
                if !ok {
                    if let Some(r) = self.st.lock().unwrap().remotes.get_mut(from) {
                        r.subs.remove(&p.topic);
                    }
                    results.push(json!({ "topic": p.topic, "mode": "denied" }));
                    continue;
                }
            }
            let pair = |(n, v): (String, Value)| json!([n, v]);
            if let Some(events) = p.delta {
                let events: Vec<Value> = rmt::coalesce(events).into_iter().map(pair).collect();
                results.push(json!({ "topic": p.topic, "mode": "delta", "events": events, "point": p.point }));
                continue;
            }
            let mut snapshot = Value::Null;
            let mut tail = p.tail;
            let mut covered = p.covered;
            let mut point = p.point;
            let mut through = p.through;
            if let Some(id) = p.topic.strip_prefix("session:") {
                let h = self.handler.read().unwrap().clone();
                if let Some(h) = h {
                    // This node's events for the session have a hole (or none): the host's own
                    // record of the turn replaces them. A phone that asks for `history` always gets
                    // the host's record: the newest turns from the session file, read on the host, and
                    // the host's events after them, so nothing rests on a transcript a window saved.
                    let req = json!({ "id": id, "catchUp": !covered || p.history, "history": p.history });
                    snapshot = h.call(from.to_owned(), "remote.snapshot".into(), req).await.unwrap_or(Value::Null);
                }
                let caught_up = snapshot["caughtUp"] == true;
                if caught_up {
                    // The host's answer carries the turn so far, deduplicated and marked as a
                    // replay, and the point of its newest event: the stream goes on from there.
                    tail = Vec::new();
                    covered = true;
                    let host_point: Option<rmt::Point> = serde_json::from_value(snapshot["attach"]["point"].clone()).ok().flatten();
                    point = host_point.or(point);
                    // The host's events continue from the reach it saw.
                    through = serde_json::from_value(snapshot["attach"]["through"].clone()).ok().flatten();
                }
                // Without a saved transcript the earlier turns of this run would be missing.
                if !caught_up
                    && snapshot["hasTranscript"] == false
                    && let Some(full) = p.full
                {
                    tail = full;
                }
                // The attach replay already brings the ready state, usage and open requests.
                let open: HashSet<String> = snapshot["attach"]["events"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|e| e["requestId"].as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                tail.retain(|(_, v)| {
                    let ev = &v["event"];
                    !matches!(ev["type"].as_str(), Some("sessionReady" | "usage"))
                        && !(ev["type"] == "permission" && ev["requestId"].as_str().is_some_and(|r| open.contains(r)))
                });
                for (_, v) in tail.iter_mut() {
                    if v["event"]["type"] == "userPrompt" {
                        v["event"]["replay"] = Value::Bool(true);
                    }
                }
            } else if let Some(conv) = p.topic.strip_prefix("chat:") {
                let st = self.st.lock().unwrap();
                snapshot = json!({ "stream": st.streams.get(conv).filter(|s| !s.done) });
            }
            let tail: Vec<Value> = rmt::coalesce(tail).into_iter().map(pair).collect();
            results.push(json!({
                "topic": p.topic,
                "mode": "snapshot",
                "snapshot": snapshot,
                "tail": tail,
                "covered": covered,
                "point": point,
                "through": through,
            }));
        }
        json!({ "results": self.withhold_unreachable(from, roots.as_deref(), results) })
    }

    /// The last look before a subscription's answer leaves: awaiting the host's snapshot, or an earlier
    /// topic, takes time in which a folder may move or a link be retargeted. Whatever is for a session
    /// a `folders` device (`roots`) can no longer reach is replaced by a refusal and the topic dropped,
    /// so what was captured earlier is never handed over.
    fn withhold_unreachable(&self, from: &str, roots: Option<&[String]>, results: Vec<Value>) -> Vec<Value> {
        let Some(roots) = roots else { return results };
        results
            .into_iter()
            .map(|r| {
                let topic = r["topic"].as_str().unwrap_or_default().to_owned();
                let ok = topic == rmt::TOPIC_INDEX
                    || topic.strip_prefix("session:").is_some_and(|id| crate::gateway::session_reachable_by_folders(&self.db, roots, id));
                if ok {
                    return r;
                }
                if let Some(rs) = self.st.lock().unwrap().remotes.get_mut(from) {
                    rs.subs.remove(&topic);
                }
                json!({ "topic": topic, "mode": "denied" })
            })
            .collect()
    }

    /// Record a live event for resuming, update the session list's summary, and pass it to the
    /// phones following its topic.
    fn fanout(&self, from: Option<&str>, name: &str, payload: &Value) {
        let Some(topic) = rmt::topic_of(name, payload) else { return };
        // Events reach a phone in the order they were recorded: the state lock is released while a
        // `folders` device's folders are resolved, and this keeps another event from passing it.
        let _in_order = self.fanout_order.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.st.lock().unwrap();
        if let Some(pt) = rmt::point_of(payload) {
            let e = st.rings.entry(topic.clone()).or_insert_with(|| (Ring::default(), Instant::now(), None));
            e.0.push(&pt, name, payload);
            e.1 = Instant::now();
            e.2 = from.map(str::to_owned);
        }
        let mut live = None;
        if name == rmt::EV_CODE
            && let Some(id) = payload["codeSessionId"].as_str()
        {
            let l = st.live.entry(id.to_owned()).or_default();
            if l.apply(payload, now_ms()) {
                live = Some(json!({ "id": id, "live": l }));
            }
        }
        if st.remotes.is_empty() {
            return;
        }
        // Who gets what is decided on a snapshot taken here. A device that connects after it is not in
        // it and is sent nothing by this event, and one limited to folders is sent only what is
        // affirmatively checked below: absence from a list of the refused is never permission.
        struct To {
            tx: mpsc::UnboundedSender<Msg>,
            topic: bool,
            index: bool,
            roots: Option<Vec<String>>,
        }
        let to: Vec<To> = st
            .remotes
            .values()
            .map(|r| To {
                tx: r.tx.clone(),
                topic: r.subs.contains(&topic),
                index: live.is_some() && r.subs.contains(rmt::TOPIC_INDEX),
                roots: r.live_roots.clone(),
            })
            .collect();
        drop(st);
        // Which sessions a `folders` device may be sent is asked of the database and the filesystem, so it
        // is done with the state lock released, and again for every event (nothing is cached), so a folder
        // that moves, or a link that is retargeted, ends delivery with the very next event.
        let session = payload["codeSessionId"].as_str().map(str::to_owned).or_else(|| topic.strip_prefix("session:").map(str::to_owned));
        for t in to {
            let may = |wanted: bool| match (&t.roots, wanted) {
                (_, false) => false,
                (None, true) => true,
                (Some(roots), true) => {
                    let same = topic.strip_prefix("session:").is_none_or(|id| Some(id) == session.as_deref());
                    same && session.as_deref().is_some_and(|id| crate::gateway::session_reachable_by_folders(&self.db, roots, id))
                }
            };
            if may(t.topic) {
                let _ = t.tx.send(Msg::Event { name: name.to_owned(), payload: payload.clone() });
            }
            if let Some(l) = &live
                && may(t.index)
            {
                let _ = t.tx.send(Msg::Event { name: rmt::EV_LIVE.into(), payload: l.clone() });
            }
        }
    }

    // ---------------- chat streams ----------------

    fn track_stream(&self, payload: &Value) {
        let Some(conv) = payload["conversationId"].as_str() else { return };
        let ev = &payload["event"];
        let mut st = self.st.lock().unwrap();
        let s = st.streams.entry(conv.to_owned()).or_insert_with(|| Stream {
            conversation_id: conv.to_owned(),
            streamer: payload["streamer"].as_str().unwrap_or_default().to_owned(),
            streamer_name: payload["streamerName"].as_str().unwrap_or_default().to_owned(),
            user_message_id: None,
            assistant_message_id: None,
            text: String::new(),
            reasoning: String::new(),
            status: None,
            done: false,
            lost_at: None,
        });
        match ev["type"].as_str().unwrap_or_default() {
            "started" | "snapshot" => {
                s.streamer = payload["streamer"].as_str().unwrap_or_default().to_owned();
                s.streamer_name = payload["streamerName"].as_str().unwrap_or_default().to_owned();
                s.user_message_id = ev["userMessageId"].as_str().map(str::to_owned);
                s.assistant_message_id = ev["assistantMessageId"].as_str().map(str::to_owned);
                s.text = ev["text"].as_str().unwrap_or_default().to_owned();
                s.reasoning = ev["reasoning"].as_str().unwrap_or_default().to_owned();
                s.done = false;
                s.lost_at = None;
            }
            "text" => s.text.push_str(ev["text"].as_str().unwrap_or_default()),
            "reasoning" => s.reasoning.push_str(ev["text"].as_str().unwrap_or_default()),
            "status" => s.status = ev["message"].as_str().map(str::to_owned),
            "done" | "error" => s.done = true,
            _ => {}
        }
        if s.done {
            st.streams.remove(conv);
        }
    }

    fn own_stream_snapshots(&self) -> Vec<Value> {
        let st = self.st.lock().unwrap();
        st.streams
            .values()
            .filter(|s| s.streamer == self.me && !s.done)
            .map(|s| {
                json!({
                    "conversationId": s.conversation_id,
                    "streamer": s.streamer,
                    "streamerName": s.streamer_name,
                    "event": {
                        "type": "snapshot",
                        "userMessageId": s.user_message_id,
                        "assistantMessageId": s.assistant_message_id,
                        "text": s.text,
                        "reasoning": s.reasoning,
                    },
                })
            })
            .collect()
    }

    /// Save replies whose streamer vanished mid-stream, with what arrived so far.
    fn finish_lost_streams(&self) {
        let now = now_ms();
        let lost: Vec<Stream> = {
            let mut st = self.st.lock().unwrap();
            let ids: Vec<String> = st
                .streams
                .iter()
                .filter(|(_, s)| !s.done && s.lost_at.is_some_and(|t| now - t > STREAM_GRACE_MS))
                .map(|(k, _)| k.clone())
                .collect();
            ids.iter().filter_map(|k| st.streams.remove(k)).collect()
        };
        for s in lost {
            let Some(aid) = &s.assistant_message_id else { continue };
            let msg = format!("Interrupted: {} went offline while replying", s.streamer_name);
            let reasoning = (!s.reasoning.is_empty()).then_some(s.reasoning.as_str());
            if let Err(e) = self.db.finish_message(aid, &s.text, reasoning, Some(&msg), None) {
                tracing::warn!("mesh: saving interrupted reply: {e:#}");
            }
            let base = json!({ "conversationId": s.conversation_id, "streamer": s.streamer, "streamerName": s.streamer_name });
            let topic = rmt::chat_topic(&s.conversation_id);
            for ev in [json!({ "type": "error", "message": msg }), json!({ "type": "done", "stopReason": "interrupted", "usage": null })] {
                let mut p = base.clone();
                p["event"] = ev;
                // The phones following this reply never see the streamer's own events end.
                for r in self.st.lock().unwrap().remotes.values().filter(|r| r.subs.contains(&topic)) {
                    let _ = r.tx.send(Msg::Event { name: rmt::EV_CHAT.into(), payload: p.clone() });
                }
                self.ui("mesh://chat", p);
            }
        }
    }
}

/// Attachment files are named by their SHA-256; anything else could point outside the store.
fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub async fn read_chunk(data_dir: &Path, path: PathBuf, offset: u64) -> Result<Value> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    const CHUNK: usize = 4 * 1024 * 1024;
    // The answer goes to another computer, so it does not name the local path.
    if patchbay_agent::live_database_refusal(data_dir, &path).is_some() {
        bail!("this file is a live Patchbay database and cannot be sent");
    }
    let mut f = tokio::fs::File::open(&path).await.context("file not here")?;
    let size = f.metadata().await?.len();
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; CHUNK.min(size.saturating_sub(offset) as usize)];
    f.read_exact(&mut buf).await?;
    Ok(json!({ "data": B64.encode(&buf), "eof": offset + buf.len() as u64 >= size, "size": size }))
}

/// How to answer one topic of a phone's subscribe: with the events since its point, or with a
/// snapshot plus the events since the last finished turn.
struct Plan {
    topic: String,
    delta: Option<Vec<(String, Value)>>,
    tail: Vec<(String, Value)>,
    /// The tail starts where it should (false when the ring lost its beginning).
    covered: bool,
    /// The whole stream, when the ring still holds it from its start.
    full: Option<Vec<(String, Value)>>,
    point: Option<rmt::Point>,
    /// The reach of the saved transcript the tail continues from, when it does.
    through: Option<rmt::Point>,
    /// The phone asked for the host's record of the session, its session file included.
    history: bool,
}

fn hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Longest base64 text of one relayed frame: every Noise frame is at most 65,535 bytes.
const RELAY_FRAME_B64_MAX: usize = 65_535_usize.div_ceil(3) * 4;

/// A relayed frame, refused before it is decoded or queued when it is longer than any valid frame.
fn relay_frame(data: &str) -> Option<Vec<u8>> {
    if data.len() > RELAY_FRAME_B64_MAX {
        return None;
    }
    B64.decode(data).ok()
}

#[cfg(test)]
mod relay_frame_tests {
    use super::*;

    #[test]
    fn a_relayed_frame_over_a_noise_frame_is_dropped_before_decoding() {
        assert_eq!(relay_frame(&B64.encode(vec![1u8; 65_535])).map(|f| f.len()), Some(65_535));
        assert!(relay_frame(&B64.encode(vec![1u8; 65_536 + 3])).is_none());
        assert!(relay_frame(&"A".repeat(10 * 1024 * 1024)).is_none());
    }
}

#[cfg(test)]
pub(crate) static NO_OBSERVER_FIT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// What an observer can be sent: a reply over its cap becomes a normal error reply (the
/// connection stays up) and an over-cap event becomes an index nudge. It would otherwise drop
/// the connection mid-message. shortcut: serializes twice, observers only; upgrade by sizing in `send`.
fn observer_fit(me: &str, m: Msg) -> Msg {
    // Tests only: act like a gateway that predates this check, to reach the client's refusal.
    #[cfg(test)]
    if NO_OBSERVER_FIT.lock().unwrap().iter().any(|n| n == me) {
        return m;
    }
    #[cfg(not(test))]
    let _ = me;
    let cap = handshake::OBSERVER_MAX_MESSAGE;
    let n = serde_json::to_vec(&m).map_or(usize::MAX, |b| b.len());
    if n <= cap {
        return m;
    }
    match m {
        Msg::RpcResult { id, .. } => {
            Msg::RpcResult { id, ok: None, err: Some(handshake::ReplyTooLarge { limit: cap, got_at_least: n }.to_string()) }
        }
        // An over-cap event is dropped for a nudge: the observer re-reads the index, which has its own typed error.
        Msg::Event { .. } => Msg::Event { name: rmt::EV_INDEX.into(), payload: Value::Null },
        // The remaining variants are small by construction (a reason, a ticket, a ping).
        other => other,
    }
}

/// A4 wiring: the apply path captures a ChatGPT provider's local registration BEFORE the synced delete and
/// signs it out afterwards. The helper's own behaviour is tested in desktop's chatgpt_login_tests; this pins
/// the call in `apply_ops` so commenting it out cannot stay green.
#[cfg(test)]
mod chatgpt_delete_wiring {
    #[test]
    fn a_synced_provider_delete_captures_first_and_signs_out_after() {
        let src = include_str!("node.rs");
        let raw = &src[src.find("async fn apply_ops(").unwrap()..];
        let raw = &raw[..raw.find("#[cfg(test)]\nmod chatgpt_delete_wiring").unwrap()];
        // Comments do not count: a commented-out call must fail the guard.
        let body = raw.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let capture = body.find("chatgpt_deletes_to_sign_out(").expect("the registration is captured");
        let apply = body.find("sync::apply(").expect("the ops are applied");
        let sign_out = body.find("sign_out_deleted_registrations(").expect("the deleted row is signed out");
        assert!(capture < apply, "captured before the row is deleted");
        assert!(apply < sign_out, "signed out after the delete is known");
        assert!(
            body[sign_out.saturating_sub(200)..sign_out].contains("spawn"),
            "off the apply path, so a slow sign-out cannot hold the sync"
        );
    }

    use super::{Db, Inner};
    use crate::chatgpt_fence::{self, AccessToken};
    use crate::mesh::sync;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn temp_db() -> crate::test_support::InDir<Db> {
        let dir = crate::test_support::TestDir::new("pb", "chatgpt-delete-wiring");
        crate::test_support::InDir(Db::open(&dir.join("db.sqlite")).unwrap(), dir)
    }

    #[derive(Default)]
    struct SignOuts(AtomicUsize);

    #[async_trait]
    impl AccessToken for SignOuts {
        async fn access_token(&self) -> Result<String, crate::chatgpt_auth::AuthError> {
            Ok("tok".into())
        }
        async fn sign_out(&self) -> crate::chatgpt_auth::SignOut {
            self.0.fetch_add(1, Ordering::SeqCst);
            crate::chatgpt_auth::SignOut { accepted: 0, unconfirmed: 0, local_failure: None }
        }
    }

    /// A4: the capture runs on sync's own op generation before the rows are applied, and the row that is gone
    /// afterwards gets its local sign-in ended.
    #[tokio::test]
    async fn a_synced_provider_delete_captures_its_registration_and_signs_out() {
        let a = temp_db();
        let b = temp_db();
        let p = crate::db::Provider {
            id: "p-cg".into(),
            name: "cg".into(),
            kind: crate::db::ProviderKind::OpenaiResponses,
            base_url: "https://api.openai.com/v1".into(),
            has_key: false,
            auth_mode: crate::db::AuthMode::ChatgptLogin,
            claude_config_dir: None,
            grok_home: None,
            gemini_home: None,
            anthropic_config_dir: None,
            anthropic_profile: None,
        };
        a.upsert_provider(&p, None).unwrap();
        // B first receives the row, and signs in to it locally (the registration never syncs).
        let insert = a.with_conn(|c| sync::ops_since(c, &Default::default(), 1000)).unwrap();
        b.with_conn(|c| sync::apply(c, &insert.ops, &())).unwrap();
        b.set_chatgpt_registration("p-cg", Some("reg-wire")).unwrap();
        // A's normal local delete, then the ops sync actually sends (not a hand-built Op).
        a.delete_provider("p-cg").unwrap();
        let ops = a.with_conn(|c| sync::ops_since(c, &insert.upto, 1000)).unwrap().ops;
        assert!(ops.iter().any(|o| o.t == "providers" && o.c == sync::TOMBSTONE), "{ops:?}");
        // B captures before applying: the row (and its local registration) is still there.
        let captured = Inner::chatgpt_deletes_to_sign_out(&b, &ops);
        assert_eq!(captured, vec![("p-cg".to_owned(), "reg-wire".to_owned())]);
        // A non-tombstone provider op and a tombstone of another table capture nothing.
        let edited = sync::Op { t: "providers".into(), k: "p-cg".into(), c: "name".into(), v: serde_json::json!("x"), h: 1, o: "n".into(), s: 1 };
        let other = sync::Op { t: "conversations".into(), k: "c1".into(), c: sync::TOMBSTONE.into(), v: serde_json::Value::Null, h: 1, o: "n".into(), s: 1 };
        assert!(Inner::chatgpt_deletes_to_sign_out(&b, &[edited, other]).is_empty());
        // Applied on B: the row is gone, and the captured registration is signed out through a fake Auth.
        b.with_conn(|c| sync::apply(c, &ops, &())).unwrap();
        assert!(b.get_provider("p-cg").unwrap().is_none());
        let f = Arc::new(SignOuts::default());
        chatgpt_fence::registry(&b.1)
            .auth("reg-wire", || {
                let f = f.clone();
                async move { Ok(f as Arc<dyn AccessToken>) }
            })
            .await
            .unwrap();
        chatgpt_fence::sign_out_deleted_registrations(&b, &b.1, captured).await;
        assert_eq!(f.0.load(Ordering::SeqCst), 1);
    }
}
