//! Desk shifts A (pb-20261212-12 slice 3): the reference `preview()` Central's implementation must
//! reproduce, pinned by `preview-v2.fixture.json`.
//!
//! Pure: no clock, no random, no I/O, no git. It reads a snapshot already built by `snapshot::board`
//! and a request, and returns the same bytes for the same inputs whatever the input order. Output holds
//! item ids, codes and fixed detail tokens only: never titles, plan, brief or role text.
//! Rejected means the whole preview is invalid (`ordered` and `skipped` are then empty); skipped means
//! one item is out and the rest proceed. Every missing or unknown input fails closed.

// No caller until package B confirms in process; the reference and its fixture ship first (plan section 4).
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::items::STATUSES;
use super::snapshot::{SCHEMA, VERSION, canonical, rev, sha};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scope {
    pub team_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Expect {
    pub board_revision: Option<String>,
    pub base_commit: Option<String>,
    pub items: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Request {
    pub scope: Option<Scope>,
    pub item_ids: Vec<String>,
    pub pinned: Vec<String>,
    pub approval: bool,
    pub expect: Option<Expect>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ordered {
    pub item_id: String,
    pub position: usize,
    pub reason: &'static str,
    /// False for an already-running item (`reason` is then `in_flight`): package B dispatches only `true`.
    pub dispatchable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Skipped {
    pub item_id: String,
    pub code: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rejected {
    pub item_id: Option<String>,
    pub code: &'static str,
    /// A fixed token, never snapshot text.
    pub detail: String,
    /// Item ids a cycle runs through, sorted; empty for every other code. Ids stay out of `detail`.
    pub members: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewResult {
    pub ordered: Vec<Ordered>,
    pub skipped: Vec<Skipped>,
    pub rejected: Vec<Rejected>,
    pub snapshot_digest: Option<String>,
    pub preview_digest: String,
}

const REJECT_ORDER: &[&str] = &["cycle", "unknown_edge", "base_moved", "criteria_changed", "stale_board", "missing_expect"];
const SKIP_ORDER: &[&str] = &["missing_brief", "not_triaged", "parked_decision", "dependency_unmet", "external_dependency", "no_seat", "seat_role_ambiguous", "unknown_dispatch_state", "unknown_status"];
const IN_FLIGHT: &[&str] = &["dispatched", "in-progress", "awaiting-review"];
const SEVERITY: &[&str] = &["critical", "high", "normal", "low"];
const CONDITIONS: &[&str] = &["reviewed", "done", "merged"];

type Key<'a> = (usize, &'a str);

/// The digest binds the request's `approval` and `scope` as well as the output, so an approval-bound
/// preview can never share a digest with a display-only one (or one for another scope).
fn finish(req: &Request, ordered: Vec<Ordered>, skipped: Vec<Skipped>, mut rejected: Vec<Rejected>, snapshot_digest: Option<String>) -> PreviewResult {
    let rank = |c: &str| REJECT_ORDER.iter().position(|x| *x == c).unwrap_or(usize::MAX);
    rejected.sort_by(|a, b| (rank(a.code), &a.item_id, &a.detail, &a.members).cmp(&(rank(b.code), &b.item_id, &b.detail, &b.members)));
    rejected.dedup();
    // The whole Scope struct, so a future field cannot be dropped from the digest unnoticed.
    let scope = serde_json::to_value(&req.scope).unwrap_or(Value::Null);
    let body = serde_json::json!({"ordered": ordered, "skipped": skipped, "rejected": rejected, "snapshot_digest": snapshot_digest, "approval": req.approval, "scope": scope});
    let preview_digest = sha("pb.preview.v2", &canonical(&body));
    PreviewResult { ordered, skipped, rejected, snapshot_digest, preview_digest }
}

fn reject(code: &'static str, item: Option<&str>, detail: &str) -> Rejected {
    Rejected { item_id: item.map(str::to_owned), code, detail: detail.to_owned(), members: vec![] }
}

fn has_float(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.is_f64(),
        Value::Array(a) => a.iter().any(has_float),
        Value::Object(m) => m.values().any(has_float),
        _ => false,
    }
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn edges(item: &Value) -> impl Iterator<Item = &Value> {
    item.get("depends_on").and_then(Value::as_array).into_iter().flatten()
}

/// Dependency conditions of the plan, section 2: local review never satisfies `done` or `merged`.
fn satisfied(target: &Value, condition: &str) -> bool {
    let status = s(target, "status").unwrap_or("");
    let landed = target["landed"].as_bool().unwrap_or(false);
    let dispatched = target["dispatched"].as_bool().unwrap_or(true);
    match condition {
        "reviewed" => status == "awaiting-review" || status == "done",
        "done" => status == "done" && (!dispatched || landed),
        "merged" => landed,
        _ => false,
    }
}

pub fn preview(snap: &Value, req: &Request) -> PreviewResult {
    let board_revision = s(snap, "board_revision");
    // The supplied `board_revision` is never trusted: it is recomputed from the snapshot's own scope and teams.
    // Checked first: canonical() holds integers only, so a float must never reach it.
    if has_float(snap) {
        return finish(req, vec![], vec![], vec![reject("stale_board", None, "snapshot_invalid")], None);
    }
    let recomputed = snap["teams"].is_array().then(|| rev("pb.board.v1", &serde_json::json!({"scope": snap["scope"], "teams": snap["teams"]})));
    if s(snap, "schema") != Some(SCHEMA) || snap["version"].as_i64() != Some(VERSION) || board_revision.is_none() || recomputed.as_deref() != board_revision {
        return finish(req, vec![], vec![], vec![reject("stale_board", None, "snapshot_invalid")], None);
    }
    let mut rej: Vec<Rejected> = Vec::new();
    let teams = snap["teams"].as_array().map(Vec::as_slice).unwrap_or_default();
    // A team entry carrying `error` has no items; a requested id found nowhere is `unknown_item`.
    let mut by_id: BTreeMap<&str, Vec<Key>> = BTreeMap::new();
    let mut lookup: BTreeMap<Key, &Value> = BTreeMap::new();
    for (t, team) in teams.iter().enumerate() {
        for it in team["items"].as_array().into_iter().flatten() {
            if let Some(id) = s(it, "item_id") {
                by_id.entry(id).or_default().push((t, id));
                lookup.insert((t, id), it);
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut selected: Vec<Key> = Vec::new();
    for id in req.item_ids.iter().filter(|i| seen.insert(i.as_str())) {
        match by_id.get(id.as_str()).map(Vec::as_slice) {
            Some([k]) => selected.push(*k),
            Some(_) => rej.push(reject("unknown_edge", Some(id), "ambiguous_item_id")),
            None => rej.push(reject("unknown_edge", Some(id), "unknown_item")),
        }
    }

    if req.approval {
        if req.scope.is_none() {
            rej.push(reject("missing_expect", None, "scope"));
        }
        if req.expect.as_ref().and_then(|e| e.board_revision.as_ref()).is_none() {
            rej.push(reject("missing_expect", None, "board_revision"));
        }
        if req.expect.as_ref().and_then(|e| e.base_commit.as_ref()).is_none() {
            rej.push(reject("missing_expect", None, "base_commit"));
        }
    }
    if req.scope.as_ref().is_some_and(|sc| sc.team_id.as_deref() != s(&snap["scope"], "team_id")) {
        rej.push(reject("stale_board", None, "scope"));
    }
    let expect_rev = req.expect.as_ref().and_then(|e| e.board_revision.as_deref());
    if expect_rev.is_some_and(|r| Some(r) != board_revision) {
        rej.push(reject("stale_board", None, "board_revision"));
    }
    // A null base commit is unverifiable: refused whenever a base is expected or the preview is approval-bound.
    let expect_base = req.expect.as_ref().and_then(|e| e.base_commit.as_deref());
    for t in selected.iter().map(|k| k.0).collect::<BTreeSet<_>>() {
        let commit = s(&teams[t]["base"], "commit");
        if commit.is_none() && (req.approval || expect_base.is_some()) {
            rej.push(reject("base_moved", None, "base_unverifiable"));
        } else if expect_base.is_some_and(|b| Some(b) != commit) {
            rej.push(reject("base_moved", None, "base_commit"));
        }
    }
    for k in &selected {
        match req.expect.as_ref().and_then(|e| e.items.get(k.1)) {
            Some(e) if Some(e.as_str()) != s(lookup[k], "item_revision") => rej.push(reject("criteria_changed", Some(k.1), "item_revision")),
            None if req.approval => rej.push(reject("missing_expect", Some(k.1), "item_revision")),
            _ => {}
        }
    }

    // Dependency graph over the selection and everything reachable from it through `item` edges.
    let mut adj: BTreeMap<Key, Vec<Key>> = BTreeMap::new();
    let mut todo = selected.clone();
    while let Some(k) = todo.pop() {
        if adj.contains_key(&k) {
            continue;
        }
        let mut next = Vec::new();
        for e in edges(lookup[&k]) {
            match s(e, "kind") {
                Some("external") => {}
                Some("item") => {
                    let target = s(e, "item_id").and_then(|id| lookup.get_key_value(&(k.0, id)));
                    match (target, s(e, "condition")) {
                        (None, _) => rej.push(reject("unknown_edge", Some(k.1), "target")),
                        (Some(_), c) if !c.is_some_and(|c| CONDITIONS.contains(&c)) => rej.push(reject("unknown_edge", Some(k.1), "condition")),
                        (Some((_, tv)), _) if !s(tv, "status").is_some_and(|st| STATUSES.contains(&st)) => rej.push(reject("unknown_edge", Some(k.1), "target_status")),
                        (Some((tk, _)), _) => next.push(*tk),
                    }
                }
                _ => rej.push(reject("unknown_edge", Some(k.1), "kind")),
            }
        }
        todo.extend(next.iter().copied());
        adj.insert(k, next);
    }
    // shortcut: per-node reachability is O(n^2), plenty for a board; use Tarjan if a team ever holds thousands.
    let reach = |from: Key| {
        let (mut seen, mut stack) = (BTreeSet::new(), adj[&from].clone());
        while let Some(n) = stack.pop() {
            if seen.insert(n) {
                stack.extend(adj[&n].iter().copied());
            }
        }
        seen
    };
    let closure: BTreeMap<Key, BTreeSet<Key>> = adj.keys().map(|k| (*k, reach(*k))).collect();
    let cycles: BTreeSet<Vec<&str>> = closure
        .iter()
        .filter(|(k, r)| r.contains(*k))
        .map(|(k, r)| r.iter().filter(|m| closure[*m].contains(k)).map(|m| m.1).collect::<BTreeSet<_>>().into_iter().collect())
        .collect();
    rej.extend(cycles.into_iter().map(|c| Rejected { members: c.into_iter().map(str::to_owned).collect(), ..reject("cycle", None, "cycle") }));

    let digest = board_revision.map(str::to_owned);
    if !rej.is_empty() {
        return finish(req, vec![], vec![], rej, digest);
    }

    let mut skipped = Vec::new();
    let mut ready: Vec<(Key, &Value)> = Vec::new();
    for k in &selected {
        let it = lookup[k];
        let status = s(it, "status").unwrap_or("");
        let mut codes: Vec<&'static str> = Vec::new();
        if !STATUSES.contains(&status) {
            codes.push("unknown_status");
        } else {
            let brief = &it["brief"];
            let full = |f: &str| brief[f].as_array().is_some_and(|a| !a.is_empty());
            if !brief.is_object() || it["brief_invalid"].as_bool() != Some(false) || !full("acceptance") || !full("allowed_paths") {
                codes.push("missing_brief");
            }
            // Fail closed: a missing or non-bool `dispatched` could be a running item.
            if it["dispatched"].as_bool().is_none() {
                codes.push("unknown_dispatch_state");
            }
            // Already-running items stay in `ordered` as `in_flight` (plan section 4); B never dispatches them.
            if status != "triaged" && !IN_FLIGHT.contains(&status) {
                codes.push("not_triaged");
            }
            if it["open_decisions"]["count"].as_i64().is_none_or(|n| n != 0) {
                codes.push("parked_decision");
            }
            if edges(it).any(|e| s(e, "kind") == Some("item") && !s(e, "item_id").and_then(|id| lookup.get(&(k.0, id))).is_some_and(|t| satisfied(t, s(e, "condition").unwrap_or("")))) {
                codes.push("dependency_unmet");
            }
            if edges(it).any(|e| s(e, "kind") == Some("external")) {
                codes.push("external_dependency");
            }
            let workers: Vec<&Value> = teams[k.0]["seats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|st| st["standing"].as_bool() == Some(false) && st["lane"] == it["lane"] && st["filled"].as_i64().unwrap_or(0) > 0)
                .collect();
            if workers.is_empty() {
                codes.push("no_seat");
            } else if workers.iter().any(|w| !w["role_hash"].is_string()) {
                codes.push("seat_role_ambiguous");
            }
        }
        codes.sort_by_key(|c| SKIP_ORDER.iter().position(|x| x == c));
        if codes.is_empty() {
            ready.push((*k, it));
        }
        skipped.extend(codes.into_iter().map(|code| Skipped { item_id: k.1.to_owned(), code }));
    }
    skipped.sort_by_key(|x| (x.item_id.clone(), SKIP_ORDER.iter().position(|c| *c == x.code)));

    let in_flight = |it: &Value| it["dispatched"].as_bool() == Some(true) || s(it, "status").is_some_and(|st| IN_FLIGHT.contains(&st));
    let pin = |id: &str| req.pinned.iter().position(|p| p == id);
    let sev = |it: &Value| SEVERITY.iter().position(|x| Some(*x) == s(it, "severity")).unwrap_or(SEVERITY.len());
    ready.sort_by_key(|(k, it)| (!in_flight(it), pin(k.1).unwrap_or(usize::MAX), sev(it), k.1));
    let ordered = ready
        .iter()
        .enumerate()
        .map(|(position, (k, it))| Ordered {
            item_id: k.1.to_owned(),
            position,
            reason: if in_flight(it) { "in_flight" } else if pin(k.1).is_some() { "pinned" } else { "severity" },
            dispatchable: !in_flight(it),
        })
        .collect();
    finish(req, ordered, skipped, vec![], digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMMIT: &str = "c0ffee0000000000000000000000000000000000";
    const OTHER: &str = "deadbeef00000000000000000000000000000000";

    fn dep(id: &str, cond: &str) -> Value {
        json!({"kind": "item", "item_id": id, "condition": cond})
    }

    fn ext() -> Value {
        json!({"kind": "external", "ref": "hub:v1:patchbay/pb-1", "condition": "merged"})
    }

    /// A triaged, ready item; tests change fields on it.
    fn item(id: &str) -> Value {
        json!({
            "item_id": id, "item_revision": rev("pb.item.v1", &json!({"item_id": id})), "plan_hash": "sha256:p",
            "title": "t", "type": "bug", "severity": "normal", "status": "triaged", "lane": null,
            "dispatched": false, "landed": false, "open_decisions": {"count": 0, "awaiting": null},
            "brief": {"brief_revision": "sha256:b", "acceptance": [{"id": "a1", "text": "x", "check": "y"}], "allowed_paths": ["src/**"]},
            "brief_invalid": false, "depends_on": [],
        })
    }

    fn with(mut v: Value, k: &str, x: Value) -> Value {
        v[k] = x;
        v
    }

    fn seat(lane: Value, standing: bool, filled: i64, hash: Value) -> Value {
        json!({"seat": "w", "lane": lane, "standing": standing, "filled": filled, "role_hash": hash, "role_source": "stored", "caps": {}, "count": 1})
    }

    fn team(items: Vec<Value>) -> Value {
        json!({"team_id": "t1", "slug": "s", "id_prefix": "PB", "archived": false, "base": {"ref": "staging", "commit": COMMIT},
               "seats": [seat(Value::Null, false, 1, json!("sha256:r"))], "items": items})
    }

    fn snap(teams: Vec<Value>) -> Value {
        let scope = json!({"team_id": null});
        let teams = Value::Array(teams);
        json!({"schema": SCHEMA, "version": VERSION, "db_version": 14, "scope": scope, "observed_at": 1,
               "board_revision": rev("pb.board.v1", &json!({"scope": scope, "teams": teams})), "teams": teams})
    }

    fn ids(ids: &[&str]) -> Request {
        Request { item_ids: ids.iter().map(|s| s.to_string()).collect(), ..Default::default() }
    }

    fn run(items: Vec<Value>, req: &Request) -> PreviewResult {
        preview(&snap(vec![team(items)]), req)
    }

    fn codes(r: &PreviewResult) -> Vec<(Option<&str>, &str)> {
        r.rejected.iter().map(|x| (x.item_id.as_deref(), x.code)).collect()
    }

    fn skip_codes(r: &PreviewResult) -> Vec<(&str, &str)> {
        r.skipped.iter().map(|x| (x.item_id.as_str(), x.code)).collect()
    }

    fn approval(s: &Value, ids: &[&str]) -> Request {
        let mut r = Request { approval: true, scope: Some(Scope::default()), ..ids_req(ids) };
        let items = ids.iter().map(|i| (i.to_string(), rev("pb.item.v1", &json!({"item_id": i})))).collect();
        r.expect = Some(Expect { board_revision: s["board_revision"].as_str().map(str::to_owned), base_commit: Some(COMMIT.into()), items });
        r
    }

    fn ids_req(i: &[&str]) -> Request {
        ids(i)
    }

    #[test]
    fn orders_in_flight_then_pinned_then_severity_then_id() {
        let items = vec![
            with(item("B"), "severity", json!("low")),
            with(item("A"), "severity", json!("low")),
            with(item("C"), "severity", json!("high")),
            with(item("D"), "severity", json!("critical")),
            with(item("E"), "dispatched", json!(true)),
            with(item("F"), "severity", json!("low")),
        ];
        let mut req = ids(&["A", "B", "C", "D", "E", "F"]);
        req.pinned = vec!["F".into(), "B".into(), "ghost".into()];
        let r = run(items, &req);
        let got: Vec<_> = r.ordered.iter().map(|o| (o.item_id.as_str(), o.position, o.reason)).collect();
        assert!(r.ordered.iter().all(|o| o.dispatchable == (o.reason != "in_flight")));
        assert_eq!(got, [("E", 0, "in_flight"), ("F", 1, "pinned"), ("B", 2, "pinned"), ("D", 3, "severity"), ("C", 4, "severity"), ("A", 5, "severity")]);
        assert!(r.rejected.is_empty() && r.skipped.is_empty());
    }

    #[test]
    fn skip_codes_each_fire_and_the_rest_proceed() {
        let items = vec![
            with(item("brief"), "brief", Value::Null),
            with(item("invalid"), "brief_invalid", json!(true)),
            with(item("nopaths"), "brief", json!({"acceptance": [{"id": "a"}], "allowed_paths": []})),
            with(item("noticed"), "status", json!("noticed")),
            with(item("blocked"), "status", json!("blocked")),
            with(item("legacy"), "status", json!("open")),
            with(item("parked"), "open_decisions", json!({"count": 1, "awaiting": "user"})),
            with(item("unmet"), "depends_on", json!([dep("dep", "done")])),
            with(item("hub"), "depends_on", json!([ext()])),
            with(item("lane"), "lane", json!("z")),
            item("dep"),
            item("ok"),
        ];
        let r = run(items, &ids(&["brief", "invalid", "nopaths", "noticed", "blocked", "legacy", "parked", "unmet", "hub", "lane", "ok"]));
        let mut want = vec![
            ("blocked", "not_triaged"), ("brief", "missing_brief"), ("hub", "external_dependency"), ("invalid", "missing_brief"), ("lane", "no_seat"),
            ("legacy", "unknown_status"), ("noticed", "not_triaged"), ("nopaths", "missing_brief"), ("parked", "parked_decision"), ("unmet", "dependency_unmet"),
        ];
        want.sort();
        let mut got = skip_codes(&r);
        got.sort();
        assert_eq!(got, want);
        assert_eq!(r.ordered.iter().map(|o| o.item_id.as_str()).collect::<Vec<_>>(), ["ok"]);
    }

    #[test]
    fn seat_rules() {
        let mut t = team(vec![item("A")]);
        t["seats"] = json!([seat(Value::Null, false, 1, Value::Null)]);
        assert_eq!(skip_codes(&preview(&snap(vec![t.clone()]), &ids(&["A"]))), [("A", "seat_role_ambiguous")]);
        for (standing, filled) in [(true, 1), (false, 0)] {
            t["seats"] = json!([seat(Value::Null, standing, filled, json!("sha256:r"))]);
            assert_eq!(skip_codes(&preview(&snap(vec![t.clone()]), &ids(&["A"]))), [("A", "no_seat")]);
        }
    }

    #[test]
    fn dependency_conditions() {
        let tgt = |st: &str, dispatched: bool, landed: bool| with(with(with(item("T"), "status", json!(st)), "dispatched", json!(dispatched)), "landed", json!(landed));
        for (t, cond, ok) in [
            (tgt("awaiting-review", true, false), "reviewed", true),
            (tgt("done", true, false), "reviewed", true),
            (tgt("triaged", false, false), "reviewed", false),
            (tgt("awaiting-review", true, false), "done", false),
            (tgt("done", false, false), "done", true),
            // regression: a dispatched `done` that has not landed is local review, not merge
            (tgt("done", true, false), "done", false),
            (tgt("done", true, true), "done", true),
            (tgt("done", true, false), "merged", false),
            (tgt("done", false, false), "merged", false),
            (tgt("done", true, true), "merged", true),
        ] {
            let r = run(vec![with(item("A"), "depends_on", json!([dep("T", cond)])), t], &ids(&["A"]));
            assert_eq!(r.ordered.len() == 1, ok, "{cond}");
        }
    }

    #[test]
    fn external_edge_is_never_absent() {
        let r = run(vec![with(item("A"), "depends_on", json!([ext()])), item("B")], &ids(&["A", "B"]));
        assert_eq!(skip_codes(&r), [("A", "external_dependency")]);
        assert_eq!(r.ordered.len(), 1);
    }

    #[test]
    fn a_title_naming_another_item_makes_no_edge() {
        let r = run(vec![with(item("A"), "title", json!("after B")), with(item("B"), "status", json!("noticed"))], &ids(&["A"]));
        assert_eq!(r.ordered.len(), 1);
    }

    #[test]
    fn cycles_of_one_two_three_are_rejected_and_emptied() {
        for n in 1..=3usize {
            let names: Vec<String> = (0..n).map(|i| format!("N{i}")).collect();
            let items = (0..n).map(|i| with(item(&names[i]), "depends_on", json!([dep(&names[(i + 1) % n], "reviewed")]))).chain([item("ok")]).collect();
            // N0 is selected; the rest are reached only through edges.
            let r = run(items, &ids(&["N0", "ok"]));
            assert_eq!(codes(&r), [(None, "cycle")]);
            assert_eq!((r.rejected[0].detail.as_str(), r.rejected[0].members.clone()), ("cycle", names.clone()));
            assert!(r.ordered.is_empty() && r.skipped.is_empty());
        }
    }

    #[test]
    fn unknown_edges_reject() {
        let cases = [
            vec![with(item("A"), "depends_on", json!([dep("nope", "done")]))],
            vec![with(item("A"), "depends_on", json!([dep("B", "later")])), item("B")],
            vec![with(item("A"), "depends_on", json!([dep("B", "done")])), with(item("B"), "status", json!("open"))],
            vec![with(item("A"), "depends_on", json!([{"kind": "mystery", "ref": "x", "condition": "done"}]))],
        ];
        for items in cases {
            let r = run(items, &ids(&["A"]));
            assert_eq!(codes(&r), [(Some("A"), "unknown_edge")]);
            assert!(r.ordered.is_empty());
        }
        // edge into another team, and an unknown requested id
        let mut t2 = team(vec![item("X")]);
        t2["team_id"] = json!("t2");
        let r = preview(&snap(vec![team(vec![with(item("A"), "depends_on", json!([dep("X", "done")]))]), t2]), &ids(&["A", "ghost"]));
        assert_eq!(codes(&r), [(Some("A"), "unknown_edge"), (Some("ghost"), "unknown_edge")]);
    }

    #[test]
    fn base_moved_and_unverifiable() {
        let s = snap(vec![team(vec![item("A")])]);
        let mut req = approval(&s, &["A"]);
        assert!(preview(&s, &req).rejected.is_empty());
        req.expect.as_mut().unwrap().base_commit = Some(OTHER.into());
        assert_eq!(codes(&preview(&s, &req)), [(None, "base_moved")]);
        let mut t = team(vec![item("A")]);
        t["base"]["commit"] = Value::Null;
        let s = snap(vec![t]);
        let mut req = approval(&s, &["A"]);
        assert_eq!(codes(&preview(&s, &req)), [(None, "base_moved")]);
        req.approval = false;
        req.expect.as_mut().unwrap().base_commit = None;
        assert!(preview(&s, &req).rejected.is_empty(), "display-only, no base expected");
    }

    #[test]
    fn criteria_changed_and_stale_board() {
        let s = snap(vec![team(vec![item("A")])]);
        let mut req = approval(&s, &["A"]);
        req.expect.as_mut().unwrap().items.insert("A".into(), "sha256:old".into());
        assert_eq!(codes(&preview(&s, &req)), [(Some("A"), "criteria_changed")]);
        let mut req = approval(&s, &["A"]);
        req.expect.as_mut().unwrap().board_revision = Some("sha256:old".into());
        assert_eq!(codes(&preview(&s, &req)), [(None, "stale_board")]);
        let mut req = approval(&s, &["A"]);
        req.scope = Some(Scope { team_id: Some("t1".into()) });
        assert_eq!(preview(&s, &req).rejected[0].detail, "scope");
    }

    #[test]
    fn approval_without_expect_or_scope_is_rejected() {
        let s = snap(vec![team(vec![item("A")])]);
        let r = preview(&s, &Request { approval: true, ..ids(&["A"]) });
        assert_eq!(codes(&r), [(None, "missing_expect"), (None, "missing_expect"), (None, "missing_expect"), (Some("A"), "missing_expect")]);
        assert!(r.ordered.is_empty());
        // approval-bound without a base commit is refused (plan section 4: base_commit null on either side)
        let mut req = approval(&s, &["A"]);
        req.expect.as_mut().unwrap().base_commit = None;
        let r = preview(&s, &req);
        assert_eq!((codes(&r), r.rejected[0].detail.as_str()), (vec![(None, "missing_expect")], "base_commit"));
        let mut req = approval(&s, &["A"]);
        req.expect.as_mut().unwrap().board_revision = None;
        assert_eq!(preview(&s, &req).rejected[0].detail, "board_revision");
        let mut req = approval(&s, &["A"]);
        req.scope = None;
        assert_eq!(preview(&s, &req).rejected[0].detail, "scope");
        assert_eq!(preview(&s, &approval(&s, &["A"])).ordered.len(), 1);
        // display-only may omit all of it
        assert_eq!(preview(&s, &ids(&["A"])).ordered.len(), 1);
    }

    #[test]
    fn invalid_snapshot_is_rejected() {
        let r = preview(&json!({"schema": SCHEMA, "version": 2}), &ids(&["A"]));
        assert_eq!(codes(&r), [(None, "stale_board")]);
        assert_eq!(r.snapshot_digest, None);
    }

    #[test]
    fn a_supplied_board_revision_is_recomputed_not_trusted() {
        let mut s = snap(vec![team(vec![item("A")])]);
        s["teams"][0]["items"][0]["severity"] = json!("low"); // content changed, revision string left as is
        let r = preview(&s, &ids(&["A"]));
        assert_eq!((codes(&r), r.rejected[0].detail.as_str(), r.snapshot_digest.as_deref()), (vec![(None, "stale_board")], "snapshot_invalid", None));
        assert!(r.ordered.is_empty());
    }

    #[test]
    fn digest_binds_approval_and_scope() {
        let s = snap(vec![team(vec![item("A")])]);
        let display = preview(&s, &ids(&["A"])).preview_digest;
        let approved = preview(&s, &approval(&s, &["A"])).preview_digest;
        let mut scoped = ids(&["A"]);
        scoped.scope = Some(Scope::default());
        assert_ne!(display, approved);
        assert_ne!(display, preview(&s, &scoped).preview_digest);
    }

    #[test]
    fn ambiguous_item_id_is_rejected() {
        let mut t2 = team(vec![item("A")]);
        t2["team_id"] = json!("t2");
        let r = preview(&snap(vec![team(vec![item("A")]), t2]), &ids(&["A"]));
        assert_eq!((codes(&r), r.rejected[0].detail.as_str()), (vec![(Some("A"), "unknown_edge")], "ambiguous_item_id"));
        assert!(r.ordered.is_empty());
    }

    #[test]
    fn in_flight_statuses_order_first_and_negative_decisions_park() {
        let items = vec![with(item("A"), "status", json!("in-progress")), with(item("B"), "status", json!("awaiting-review")), item("C"),
                         with(item("N"), "open_decisions", json!({"count": -1, "awaiting": null}))];
        let r = run(items, &ids(&["A", "B", "C", "N"]));
        let got: Vec<_> = r.ordered.iter().map(|o| (o.item_id.as_str(), o.reason)).collect();
        assert_eq!(got, [("A", "in_flight"), ("B", "in_flight"), ("C", "severity")]);
        assert_eq!(skip_codes(&r), [("N", "parked_decision")]);
    }

    #[test]
    fn missing_or_non_bool_dispatched_fails_closed() {
        let mut gone = item("G");
        gone.as_object_mut().unwrap().remove("dispatched");
        let r = run(vec![gone, with(item("N"), "dispatched", Value::Null), with(item("S"), "dispatched", json!("false")), item("OK")], &ids(&["G", "N", "S", "OK"]));
        assert_eq!(skip_codes(&r), [("G", "unknown_dispatch_state"), ("N", "unknown_dispatch_state"), ("S", "unknown_dispatch_state")]);
        assert_eq!(r.ordered.iter().map(|o| (o.item_id.as_str(), o.dispatchable)).collect::<Vec<_>>(), [("OK", true)]);
    }

    #[test]
    fn edge_target_text_never_reaches_the_output() {
        let bad = with(item("A"), "depends_on", json!([dep("SENTINEL-TARGET,x", "done")]));
        let r = run(vec![bad], &ids(&["A"]));
        assert_eq!(r.rejected[0].detail, "target");
        assert!(!serde_json::to_string(&r).unwrap().contains("SENTINEL"));
        let r = run(vec![with(item("A"), "depends_on", json!([dep("B", "done")])), with(item("B"), "status", json!("SENTINEL-STATUS"))], &ids(&["A"]));
        assert_eq!(r.rejected[0].detail, "target_status");
        assert!(!serde_json::to_string(&r).unwrap().contains("SENTINEL"));
    }

    #[test]
    fn cycle_members_are_an_array_so_commas_in_ids_stay_unambiguous() {
        let r = run(vec![with(item("A,B"), "depends_on", json!([dep("C", "reviewed")])), with(item("C"), "depends_on", json!([dep("A,B", "reviewed")]))], &ids(&["A,B"]));
        assert_eq!(r.rejected[0].members, ["A,B", "C"]);
        assert_eq!(r.rejected[0].detail, "cycle");
    }

    #[test]
    fn a_float_anywhere_in_the_snapshot_is_snapshot_invalid_without_panic() {
        let mut s = snap(vec![team(vec![item("A")])]);
        s["teams"][0]["items"][0]["extra"] = json!(1.5);
        let r = preview(&s, &ids(&["A"]));
        assert_eq!((codes(&r), r.rejected[0].detail.as_str(), r.snapshot_digest.as_deref()), (vec![(None, "stale_board")], "snapshot_invalid", None));
    }

    #[test]
    fn unknown_request_fields_are_refused() {
        assert!(serde_json::from_value::<Request>(json!({"item_ids": [], "aproval": true})).is_err());
        assert!(serde_json::from_value::<Expect>(json!({"base": "x"})).is_err());
        assert!(serde_json::from_value::<Scope>(json!({"team": "x"})).is_err());
    }

    #[test]
    fn deterministic_and_input_order_independent() {
        let items = vec![with(item("C"), "severity", json!("high")), item("A"), with(item("B"), "depends_on", json!([dep("A", "reviewed")]))];
        let a = run(items.clone(), &ids(&["A", "B", "C"]));
        assert_eq!(a, run(items.clone(), &ids(&["A", "B", "C"])));
        // the snapshot is canonical (sorted by id): only the request order and duplicates vary
        let b = run(items, &ids(&["C", "B", "A", "A"]));
        assert_eq!(serde_json::to_string(&a).unwrap(), serde_json::to_string(&b).unwrap());
    }

    #[test]
    fn output_carries_no_text_from_the_snapshot() {
        let mut it = with(item("A"), "title", json!("SENTINEL-TITLE"));
        it["brief"]["acceptance"][0]["text"] = json!("SENTINEL-BRIEF");
        let r = run(vec![it, with(item("B"), "status", json!("noticed"))], &ids(&["A", "B"]));
        let out = serde_json::to_string(&r).unwrap();
        assert!(!out.contains("SENTINEL"));
    }

    /// The contract Central reproduces: `preview-v2.fixture.json`.
    fn cases() -> Vec<(&'static str, Value, Request)> {
        let rich = snap(vec![team(vec![
            with(item("PB-1"), "severity", json!("low")),
            with(item("PB-2"), "severity", json!("high")),
            with(item("PB-3"), "dispatched", json!(true)),
            with(item("PB-4"), "depends_on", json!([dep("PB-9", "done")])),
            with(item("PB-5"), "depends_on", json!([ext()])),
            with(item("PB-6"), "open_decisions", json!({"count": 1, "awaiting": "user"})),
            with(item("PB-7"), "brief", Value::Null),
            with(item("PB-8"), "status", json!("noticed")),
            with(with(item("PB-9"), "status", json!("done")), "dispatched", json!(true)),
        ])]);
        let cyc = snap(vec![team(vec![
            with(item("PB-1"), "depends_on", json!([dep("PB-2", "reviewed")])),
            with(item("PB-2"), "depends_on", json!([dep("PB-3", "reviewed")])),
            with(item("PB-3"), "depends_on", json!([dep("PB-1", "reviewed")])),
        ])]);
        let mut nobase = team(vec![item("PB-1")]);
        nobase["base"]["commit"] = Value::Null;
        let nobase = snap(vec![nobase]);
        let one = snap(vec![team(vec![item("PB-1")])]);
        let mut pinned = ids(&["PB-1", "PB-2", "PB-3", "PB-4", "PB-5", "PB-6", "PB-7", "PB-8", "PB-9"]);
        pinned.pinned = vec!["PB-1".into()];
        let mut moved = approval(&one, &["PB-1"]);
        moved.expect.as_mut().unwrap().base_commit = Some(OTHER.into());
        let mut changed = approval(&one, &["PB-1"]);
        changed.expect.as_mut().unwrap().items.insert("PB-1".into(), "sha256:old".into());
        let mut stale = approval(&one, &["PB-1"]);
        stale.expect.as_mut().unwrap().board_revision = Some("sha256:old".into());
        let ghost = ids(&["PB-1", "PB-404"]);
        let mut nobasecommit = approval(&one, &["PB-1"]);
        nobasecommit.expect.as_mut().unwrap().base_commit = None;
        let noseat = team(vec![with(item("PB-1"), "lane", json!("z"))]);
        let mut ambiguous_seat = team(vec![item("PB-1")]);
        ambiguous_seat["seats"] = json!([seat(Value::Null, false, 1, Value::Null)]);
        let mut t2 = team(vec![item("PB-1")]);
        t2["team_id"] = json!("t2");
        // Non-ASCII, and a control character (serde_json writes it as lowercase \u001f).
        let exotic = snap(vec![team(vec![item("PB-é-日本"), item("PB-\u{1f}x"), item("PB-z")])]);
        let misc = snap(vec![team(vec![
            with(item("PB-1"), "status", json!("open")),
            with(item("PB-2"), "status", json!("in-progress")),
            with(item("PB-3"), "status", json!("awaiting-review")),
            with(item("PB-4"), "open_decisions", json!({"count": -1, "awaiting": null})),
            item("PB-5"),
        ])]);
        let mut nodisp = item("PB-2");
        nodisp.as_object_mut().unwrap().remove("dispatched");
        let flight = snap(vec![team(vec![with(item("PB-1"), "status", json!("in-progress")), with(item("PB-2"), "dispatched", json!(true)), item("PB-3")])]);
        let nodisp = snap(vec![team(vec![item("PB-1"), nodisp, with(item("PB-3"), "dispatched", Value::Null)])]);
        vec![
            ("in_flight_not_dispatchable", flight, ids(&["PB-1", "PB-2", "PB-3"])),
            ("dispatched_missing_fails_closed", nodisp, ids(&["PB-1", "PB-2", "PB-3"])),
            ("no_seat", snap(vec![noseat]), ids(&["PB-1"])),
            ("seat_role_ambiguous", snap(vec![ambiguous_seat]), ids(&["PB-1"])),
            ("unknown_status_in_flight_and_negative_decisions", misc, ids(&["PB-1", "PB-2", "PB-3", "PB-4", "PB-5"])),
            ("non_ascii_ids", exotic, ids(&["PB-z", "PB-é-日本", "PB-\u{1f}x"])),
            ("ambiguous_item_id", snap(vec![team(vec![item("PB-1")]), t2]), ids(&["PB-1"])),
            ("approval_missing_base_commit", one.clone(), nobasecommit),
            ("ordering_and_skips", rich.clone(), pinned),
            ("cycle_of_three", cyc.clone(), ids(&["PB-1"])),
            ("approved_ok", one.clone(), approval(&one, &["PB-1"])),
            ("approval_missing_expect", one.clone(), Request { approval: true, ..ids(&["PB-1"]) }),
            ("base_moved", one.clone(), moved),
            ("base_unverifiable", nobase.clone(), approval(&nobase, &["PB-1"])),
            ("criteria_changed", one.clone(), changed),
            ("stale_board", one.clone(), stale),
            ("unknown_item", one, ghost),
        ]
    }

    fn fixture_value() -> Value {
        let rows: Vec<Value> = cases()
            .into_iter()
            .map(|(name, snapshot, request)| {
                let req: Request = serde_json::from_value(request_json(&request)).unwrap();
                json!({"name": name, "snapshot": snapshot, "request": request_json(&request), "expected": preview(&snapshot, &req)})
            })
            .collect();
        json!({"version": 2, "canonical": "preview_digest = sha256(\"pb.preview.v2\\n\" + canonical_json({ordered, skipped, rejected, snapshot_digest, approval, scope})); approval is the request's bool, scope the request's whole Scope object ({team_id}) or null. Request fields are exactly typed: lists are [] and objects {}, never null (null is a parse error); unknown fields are a parse error. Package B treats a request parse error as a refusal and never falls back to a default request. B refuses whenever `rejected` is non-empty, not only on a digest mismatch. B dispatches only ordered entries with dispatchable:true and, in the same transaction that writes the dispatch, re-checks that no dispatches row exists and status is triaged. The snapshot recompute proves consistency, not provenance: B builds its own snapshot in process. canonical_json is UTF-8 bytes of: keys sorted by code point, separators (',', ':'), no whitespace, integers only, strings as serde_json writes them (raw UTF-8 for non-ASCII; only quote, backslash and control characters escaped: \\n \\r \\t \\b \\f, others as lowercase \\u00xx). Python: json.dumps(v, ensure_ascii=False, sort_keys=True, separators=(',', ':')).encode('utf-8'). board_revision is recomputed the same way as sha256(\"pb.board.v1\\n\" + canonical_json({scope, teams}))", "cases": rows})
    }

    fn request_json(r: &Request) -> Value {
        serde_json::to_value(r).unwrap()
    }

    #[test]
    fn matches_the_pinned_fixture() {
        let fx: Value = serde_json::from_str(include_str!("preview-v2.fixture.json")).unwrap();
        assert_eq!(fx["cases"].as_array().unwrap().len(), cases().len());
        for c in fx["cases"].as_array().unwrap() {
            // The snapshot's own digest is Central-verifiable too.
            let snapshot = &c["snapshot"];
            assert_eq!(snapshot["board_revision"], rev("pb.board.v1", &json!({"scope": snapshot["scope"], "teams": snapshot["teams"]})));
            let req: Request = serde_json::from_value(c["request"].clone()).unwrap();
            let got = serde_json::to_value(preview(snapshot, &req)).unwrap();
            assert_eq!(got, c["expected"], "{}", c["name"]);
            assert_eq!(got["snapshot_digest"], snapshot["board_revision"]);
        }
        assert_eq!(fx, fixture_value(), "fixture is stale: run `PREVIEW_V2_WRITE=1 cargo test regen_preview_fixture`");
    }

    #[test]
    fn regen_preview_fixture() {
        if std::env::var_os("PREVIEW_V2_WRITE").is_some() {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/teams/preview-v2.fixture.json");
            std::fs::write(path, serde_json::to_string_pretty(&fixture_value()).unwrap() + "\n").unwrap();
        }
    }
}
