//! Messages exchanged inside an established (encrypted) mesh connection.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::member::Member;

pub const PROTOCOL_VERSION: u32 = 1;
/// What an observer phone sends. Nodes that predate the observer role require
/// [`PROTOCOL_VERSION`] exactly and refuse it, rather than mistaking the unknown role for a
/// full computer. Only the observer role may use it.
pub const PROTOCOL_VERSION_OBSERVER: u32 = 2;

/// What a phone with a scoped member record sends. Nodes that predate scopes require a lower
/// version exactly and refuse it, rather than serving a limited phone as a full one. Only a
/// remote (non-observer) member with a scope may use it.
pub const PROTOCOL_VERSION_SCOPED: u32 = 3;

/// The protocol version a node accepts from a peer announcing `role`. Only an observer speaks
/// [`PROTOCOL_VERSION_OBSERVER`], and it must.
pub fn expected_version(role: Option<&str>) -> u32 {
    if role == Some(crate::member::ROLE_OBSERVER) { PROTOCOL_VERSION_OBSERVER } else { PROTOCOL_VERSION }
}

/// Like [`expected_version`], for a peer whose signed member record carries a scope (`scoped`,
/// derived from the record, never from the peer's claim): it speaks [`PROTOCOL_VERSION_SCOPED`],
/// and must.
pub fn expected_version_scoped(role: Option<&str>, scoped: bool) -> u32 {
    if scoped { PROTOCOL_VERSION_SCOPED } else { expected_version(role) }
}

/// In `Hello::features`: this node enforces member scopes. A computer without it must not
/// admit a scoped phone nor sync a mesh that has one, since it would serve it as a full member.
pub const FEATURE_SCOPES: &str = "member-scopes";

/// In `Hello::features`: this node enforces the observer role. A computer without it must not
/// join a mesh that has observers, since it would treat their records as full members.
pub const FEATURE_OBSERVER: &str = "observer-role";

/// In `Hello::features`: this node honours a secret removal marker (`mesh_secrets` row with the
/// `removed` digest). A computer without it keeps the key and re-seals it over the marker, so a removal
/// is refused while any member has not announced this.
pub const FEATURE_SECRET_REMOVAL: &str = "secret-removal";

/// In `Hello::features`: this node runs the host-side checks that make a member scope hold on every hop a
/// gateway passes on (the stamped `code.stop`, `mesh.file` and `share.get`, the canonical folder of a made
/// session, join requests and the member list withheld from a limited phone). A computer without it is
/// refused while a scoped phone exists, and no scope is minted or widened while one is a member. Only builds
/// that contain those checks announce it; [`FEATURE_SCOPES`] alone does not say so, and this bit alone does not say its node refuses un-hopped peers
/// ([`FEATURE_SCOPE_STRICT`] does).
pub const FEATURE_SCOPE_HOPS: &str = "scope-hops";

/// In `Hello::features`: this node runs the hop checks ([`FEATURE_SCOPE_HOPS`]) AND refuses any peer that does not announce
/// this bit while a scoped member exists. 0.30.0 announces `scope-hops` but accepts a peer without it (#671), so
/// `scope-hops` alone cannot tell a 0.30.0 computer from a 0.31.0 one; this bit can. Never inferred from a version or
/// protocol number, and never read off a flooded `LinkReport`: only a live session's own Hello says it.
pub const FEATURE_SCOPE_STRICT: &str = "scope-strict";

/// Whether a Hello's `features` say its node can enforce member scopes end to end: [`FEATURE_SCOPES`] AND
/// [`FEATURE_SCOPE_STRICT`]. Every gate that asks "can this node hold a scoped phone" asks this, and nothing else asks
/// either bit directly (a build with [`FEATURE_SCOPES`] alone predates the hop checks; one with only
/// [`FEATURE_SCOPE_HOPS`] runs them but still accepts un-hopped peers).
pub fn enforces_scopes(features: &[String]) -> bool {
    features.iter().any(|f| f == FEATURE_SCOPES) && features.iter().any(|f| f == FEATURE_SCOPE_STRICT)
}

/// In `Hello::features`: this node serves remote members (see docs/design/mobile.md).
pub const FEATURE_GATEWAY: &str = "remote-gateway";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub node_id: String,
    pub name: String,
    pub sign_pub: String,
    pub version: u32,
    /// The mesh this node belongs to, if any.
    pub mesh_id: Option<String>,
    /// This node's own admission record, so members who haven't synced it yet can check it.
    pub record: Option<Member>,
    /// Asking to be admitted.
    pub joining: bool,
    pub data_key_gen: u32,
    /// URLs this node can be reached at.
    pub addrs: Vec<String>,
    /// Port of its listener, to derive a URL from the address it connected from.
    pub listen_port: Option<u16>,
    /// `Some("remote")` for a remote-only member. Older nodes don't send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Optional abilities, such as [`FEATURE_GATEWAY`]. Older nodes don't send any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    /// App version of the sender. Older nodes omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
}

/// Live event: a node asks to join and waits on `host`, a member. Every member that gets it may
/// decide the request, not only the host. Payload: [`JoinRequest`]. Sent as an event, not a
/// message of its own, so nodes that predate it ignore it.
pub const EV_JOIN_REQUEST: &str = "mesh://join-request";
/// Live event: the request is decided or gone (`nodeId`). Sent by the host.
pub const EV_JOIN_RESOLVED: &str = "mesh://join-resolved";

/// A node waiting to be admitted, as its host announces it to the other members and phones.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JoinRequest {
    pub node_id: String,
    pub name: String,
    /// The six-digit code both the joiner and the host show.
    pub code: String,
    /// What the approver signs into the admission record.
    pub sign_pub: String,
    pub noise_pub: String,
    /// `Some("remote")` for a phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The member the node is connected to; the admission goes back to it.
    pub host: String,
}

impl JoinRequest {
    /// Whether `code` is the one the host's key and the joiner's key give. An approver checks
    /// this before it signs, so the code it shows is tied to the key it admits.
    pub fn code_matches(&self, host_noise_pub: &str) -> bool {
        use crate::keys::hex32;
        match (hex32(host_noise_pub), hex32(&self.noise_pub)) {
            (Ok(h), Ok(j)) => crate::handshake::confirmation_code(&h, &j) == self.code,
            _ => false,
        }
    }
}

/// One node's direct connections, flooded through the mesh so every node can find relay paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkReport {
    pub origin: String,
    pub ver: i64,
    /// (peer node, round-trip ms)
    pub links: Vec<(String, u32)>,
    pub addrs: Vec<String>,
    /// (peer node, URL it was reached at), so others can try the same address directly.
    #[serde(default)]
    pub peers: Vec<(String, String)>,
    /// Phones using this node as their gateway right now. Older nodes omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<String>,
    /// App version of the origin. Older nodes omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// App versions of the phones in `remotes`. Older nodes omit it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub remote_versions: std::collections::BTreeMap<String, String>,
    /// The origin says it enforces the observer role. INFORMATIONAL ONLY: a report is unsigned and flooded, so
    /// nothing that decides access reads this; what a node enforces is read from its last Hello
    /// (`enforces_scopes`, `FEATURE_OBSERVER`). Kept so older nodes still parse the report.
    #[serde(default)]
    pub observer_role: bool,
    /// The origin says it enforces member scopes. INFORMATIONAL ONLY, for the same reason.
    #[serde(default)]
    pub scopes: bool,
    /// The origin's OS (`std::env::consts::OS`: "macos", "windows", "linux"), so a move can
    /// offer a folder in the target's form. Older nodes omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

/// One synced cell write (or a row delete when `c` is the tombstone column).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Op {
    /// Table.
    pub t: String,
    /// Primary key: the value itself, or a JSON array for composite keys.
    pub k: String,
    /// Column.
    pub c: String,
    /// Value (null for tombstones).
    #[serde(default)]
    pub v: Value,
    pub h: i64,
    /// Origin node.
    pub o: String,
    pub s: i64,
}

pub type VersionVector = BTreeMap<String, i64>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    Hello(Box<Hello>),
    /// To a joining node: waiting for a member to approve; shows the confirmation code.
    JoinPending { code: String },
    /// `data_key` is empty for a remote member.
    Admitted { members: Vec<Member>, data_key: String },
    Rejected { reason: String },
    DataKey { key: String },
    SyncVv { vv: VersionVector },
    SyncOps { ops: Vec<Op>, upto: VersionVector },
    /// A live event for the UI (agent output, chat stream deltas).
    Event { name: String, payload: Value },
    Rpc { id: u64, method: String, params: Value },
    RpcResult { id: u64, ok: Option<Value>, err: Option<String> },
    Links(LinkReport),
    /// A frame of a connection tunnelled through this node (base64), or its end.
    Relay { circuit: u64, from: String, to: String, ttl: u8, data: Option<String>, close: bool },
    Ping { t: i64 },
    Pong { t: i64 },
    /// From a gateway to a remote member: reconnect with this instead of the passphrase
    /// handshake. `id` and `key` are hex; `expires` is in Unix milliseconds.
    Ticket { id: String, key: String, expires: i64 },
}

impl Msg {
    /// The message's type, for a log line: never anything it carries.
    pub fn kind(&self) -> &'static str {
        match self {
            Msg::Hello(_) => "hello",
            Msg::JoinPending { .. } => "join_pending",
            Msg::Admitted { .. } => "admitted",
            Msg::Rejected { .. } => "rejected",
            Msg::DataKey { .. } => "data_key",
            Msg::SyncVv { .. } => "sync_vv",
            Msg::SyncOps { .. } => "sync_ops",
            Msg::Event { .. } => "event",
            Msg::Rpc { .. } => "rpc",
            Msg::RpcResult { .. } => "rpc_result",
            Msg::Links(_) => "links",
            Msg::Relay { .. } => "relay",
            Msg::Ping { .. } => "ping",
            Msg::Pong { .. } => "pong",
            Msg::Ticket { .. } => "ticket",
        }
    }
}

#[cfg(test)]
mod tests {
    /// Old peers ignore a feature they do not know, and this build reads a 0.29.0- and a 0.30.0-shaped Hello with the new bit
    /// present or absent: the bit is only ever a name in `features`.
    #[test]
    fn a_hello_parses_with_the_strict_bit_present_or_absent() {
        let hello = |features: &[&str]| {
            serde_json::json!({
                "nodeId": "n", "name": "n", "signPub": "k", "version": 1, "meshId": null, "record": null, "joining": false,
                "dataKeyGen": 0, "addrs": [], "listenPort": null, "role": null, "features": features, "appVersion": null
            })
        };
        for (features, strict) in [
            (vec!["member-scopes"], false),
            (vec!["member-scopes", "scope-hops"], false),
            (vec!["member-scopes", "scope-hops", "scope-strict"], true),
            (vec!["scope-strict", "some-future-bit"], false),
        ] {
            let h: Hello = serde_json::from_value(hello(&features)).expect("parses");
            assert_eq!(enforces_scopes(&h.features), strict, "{features:?}");
        }
    }

    /// A scoped phone needs `member-scopes` AND `scope-strict`: a v0.29.0 (member-scopes) or 0.30.0 (plus scope-hops) computer is refused.
    #[test]
    fn scopes_are_enforced_only_with_member_scopes_and_scope_strict() {
        let f = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert!(enforces_scopes(&f(&[FEATURE_SCOPES, FEATURE_SCOPE_HOPS, FEATURE_SCOPE_STRICT])));
        assert!(!enforces_scopes(&f(&[FEATURE_SCOPES, FEATURE_SCOPE_HOPS])), "a 0.30.0 computer announces this much");
        assert!(!enforces_scopes(&f(&[FEATURE_SCOPES])), "a v0.29.0 computer announces only this");
        assert!(!enforces_scopes(&f(&[FEATURE_SCOPE_HOPS, FEATURE_SCOPE_STRICT])), "the strict bit alone says nothing about scopes");
        assert!(!enforces_scopes(&f(&[])));
    }

    #[test]
    fn only_an_observer_speaks_the_higher_version() {
        use crate::member::{ROLE_OBSERVER, ROLE_REMOTE};
        assert_eq!(expected_version(Some(ROLE_OBSERVER)), 2);
        for role in [None, Some(ROLE_REMOTE), Some("anything")] {
            assert_eq!(expected_version(role), PROTOCOL_VERSION, "{role:?}");
        }
        // A node that predates the role checks `version != PROTOCOL_VERSION` and so refuses an
        // observer's Hello instead of reading its unknown role as a full computer.
        assert_ne!(PROTOCOL_VERSION_OBSERVER, PROTOCOL_VERSION);
    }

    use super::*;

    #[test]
    fn only_a_scoped_member_speaks_the_scoped_version() {
        use crate::member::{ROLE_OBSERVER, ROLE_REMOTE};
        assert_eq!(PROTOCOL_VERSION_SCOPED, 3);
        for role in [None, Some(ROLE_REMOTE), Some(ROLE_OBSERVER), Some("anything")] {
            assert_eq!(expected_version_scoped(role, true), PROTOCOL_VERSION_SCOPED, "{role:?}");
            assert_eq!(expected_version_scoped(role, false), expected_version(role), "{role:?}");
        }
    }

    fn links(os: Option<&str>) -> Msg {
        Msg::Links(LinkReport {
            origin: "a".into(),
            ver: 1,
            links: vec![],
            addrs: vec![],
            peers: vec![],
            remotes: vec![],
            app_version: Some("1.0.0".into()),
            remote_versions: BTreeMap::new(),
            observer_role: true,
            scopes: true,
            os: os.map(str::to_owned),
        })
    }

    fn os_of(m: Msg) -> Option<String> {
        match m {
            Msg::Links(r) => r.os,
            _ => panic!("not a link report"),
        }
    }

    #[test]
    fn link_report_os_round_trips_and_is_optional() {
        let with = serde_json::to_string(&links(Some("windows"))).unwrap();
        assert_eq!(os_of(serde_json::from_str(&with).unwrap()).as_deref(), Some("windows"));
        // A report without it (an older node) still parses, and a new node sends no empty key.
        let without = serde_json::to_string(&links(None)).unwrap();
        assert!(!without.contains("\"os\""), "{without}");
        assert_eq!(os_of(serde_json::from_str(&without).unwrap()), None);
    }

    #[test]
    fn link_reports_and_hellos_ignore_fields_they_do_not_know() {
        // What lets an older node read a newer node's report (with `os`) at all: unknown keys
        // are skipped, not refused. A `deny_unknown_fields` here would split the mesh.
        let mut v = serde_json::to_value(links(Some("macos"))).unwrap();
        v["someFutureField"] = serde_json::json!(42);
        assert!(serde_json::from_value::<Msg>(v).is_ok());
        let hello = serde_json::json!({
            "type": "hello", "nodeId": "n", "name": "n", "noisePub": "", "signPub": "", "version": 1,
            "meshId": null, "record": null, "joining": false, "dataKeyGen": 0, "addrs": [],
            "listenPort": null, "someFutureField": "x"
        });
        assert!(serde_json::from_value::<Msg>(hello).is_ok());
    }
}
