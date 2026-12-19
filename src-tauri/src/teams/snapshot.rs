//! Desk shifts A0 (pb-20261212-12 slice 2): the read-only Teams board snapshot behind
//! `GET /api/v1/teams/board`.
//!
//! Never calls `TeamsDb::open()`: the file is opened read-only, so nothing is created, migrated or
//! pinned (`role_text()` writes pins, so it is not used either). Every SQL read runs in one deferred
//! transaction. The output is built field by field from an allow-list; internal structs that derive
//! `Serialize` (`Team`, `Item`) are never serialised here. Briefs, edges and acceptance rows are data
//! an agent with shell write access to `teams.db` can forge: nothing here treats them as authority,
//! the snapshot only reports them and Desktop-only approval binds to their revisions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Result, anyhow};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Caps, MIGRATIONS, Seat};
use crate::db::now_ms;

pub const SCHEMA: &str = "patchbay.teams.board";
pub const VERSION: i64 = 1;

pub struct Reply {
    pub status: u16,
    pub body: Value,
}

fn fail(status: u16, error: &str, extra: Value) -> Reply {
    let mut body = json!({"schema": SCHEMA, "version": VERSION, "error": error});
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        b.extend(e.clone());
    }
    Reply { status, body }
}

/// Keys sorted, no whitespace, integers only. One function so Central can reimplement it.
pub fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<_, _> = m.iter().collect();
            let parts: Vec<String> = sorted.iter().map(|(k, v)| format!("{}:{}", Value::String((*k).clone()), canonical(v))).collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        Value::Number(n) => {
            debug_assert!(!n.is_f64(), "canonical JSON has integers only");
            n.to_string()
        }
        other => other.to_string(),
    }
}

fn sha(prefix: &str, body: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(format!("{prefix}\n{body}").as_bytes())))
}

fn rev(prefix: &str, v: &Value) -> String {
    sha(prefix, &canonical(v))
}

/// `git rev-parse <ref>` in `cwd`; None on any failure.
// shortcut: no timeout on git, add one if a hung checkout ever stalls the feed.
pub fn git_base(cwd: &str, r: &str) -> Option<String> {
    if r.is_empty() || r.starts_with('-') {
        return None;
    }
    let out = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{r}^{{commit}}")])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())).then_some(s)
}

/// The route body. `library` resolves a library role id to its prompt, `base_of(cwd, ref)` to a commit.
pub fn board(
    data_dir: &Path,
    team: Option<&str>,
    version: Option<&str>,
    library: &dyn Fn(&str) -> Option<String>,
    base_of: &dyn Fn(&str, &str) -> Option<String>,
) -> Reply {
    if version.is_some_and(|v| v != "1") {
        return fail(400, "unsupported_version", json!({"supported": [VERSION]}));
    }
    let required = MIGRATIONS.len() as i64;
    let path = data_dir.join("teams.db");
    let (db_version, teams, scope_team) = if path.is_file() {
        let unreadable = |e: &dyn std::fmt::Display| {
            tracing::debug!("teams board: {e}");
            fail(503, "teams_db_unreadable", json!({}))
        };
        let conn = match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) {
            Ok(c) => c,
            Err(e) => return unreadable(&e),
        };
        let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
        let Ok(tx) = conn.unchecked_transaction() else { return unreadable(&"begin") };
        let uv: i64 = match tx.query_row("PRAGMA user_version", [], |r| r.get(0)) {
            Ok(v) => v,
            Err(e) => return unreadable(&e),
        };
        if uv != required {
            return fail(503, if uv < required { "teams_db_older" } else { "teams_db_newer" }, json!({"db_version": uv, "required": required}));
        }
        match build(&tx, team, library, base_of) {
            Ok(Some((teams, scope))) => (json!(uv), teams, Some(scope)),
            Ok(None) => return fail(404, "team_not_found", json!({})),
            Err(e) => {
                tracing::warn!("teams board: {e:#}");
                return fail(500, "snapshot_failed", json!({}));
            }
        }
    } else {
        (Value::Null, Vec::new(), None)
    };
    let scope = json!({"team_id": scope_team});
    let teams = Value::Array(teams);
    let board_revision = rev("pb.board.v1", &json!({"scope": scope, "teams": teams}));
    Reply {
        status: 200,
        body: json!({
            "schema": SCHEMA, "version": VERSION, "db_version": db_version, "scope": scope,
            "board_revision": board_revision, "observed_at": now_ms(), "teams": teams,
        }),
    }
}

struct RoleRow {
    caps: Caps,
    instructions: String,
    library: Option<String>,
}

fn effective(r: &RoleRow, library: &dyn Fn(&str) -> Option<String>) -> (&'static str, String) {
    match r.library.as_deref().and_then(library) {
        Some(p) => ("library", p),
        None => ("stored", r.instructions.clone()),
    }
}

type Built = Option<(Vec<Value>, Option<String>)>;

fn build(c: &Connection, team: Option<&str>, library: &dyn Fn(&str) -> Option<String>, base_of: &dyn Fn(&str, &str) -> Option<String>) -> Result<Built> {
    let mut roles = BTreeMap::new();
    let mut st = c.prepare("SELECT id, caps_json, instructions, library_role_id FROM roles")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)))? {
        let (id, caps, instructions, library) = r?;
        // A caps blob that does not parse reads as no capabilities: fail closed.
        roles.insert(id, RoleRow { caps: serde_json::from_str(&caps).unwrap_or_default(), instructions, library });
    }
    let mut st = c.prepare(
        "SELECT t.id, t.slug, t.id_prefix, t.pr_base, t.cwd, t.archived_at, COALESCE(p.seats_json, '[]')
         FROM teams t LEFT JOIN templates p ON p.id = t.template_id
         WHERE (?1 IS NULL AND t.archived_at IS NULL) OR (?1 IS NOT NULL AND (t.id = ?1 OR t.slug = ?1)) ORDER BY t.id",
    )?;
    let rows = st.query_map(params![team], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<i64>>(5)?, r.get::<_, String>(6)?))
    })?;
    let mut teams = Vec::new();
    for r in rows {
        let (id, slug, prefix, pr_base, cwd, archived, seats_json) = r?;
        let seats: Vec<Seat> = serde_json::from_str(&seats_json).map_err(|e| anyhow!("seats of {id}: {e}"))?;
        let seats = seats_of(c, &id, &seats, &roles, library)?;
        let items = items_of(c, &id)?;
        let commit = base_of(&cwd, &pr_base);
        teams.push(json!({
            "team_id": id, "slug": slug, "id_prefix": prefix, "archived": archived.is_some(),
            "base": {"ref": pr_base, "commit": commit}, "seats": seats, "items": items,
        }));
    }
    if team.is_some() && teams.is_empty() {
        return Ok(None);
    }
    let scope = teams.first().and_then(|t| t["team_id"].as_str()).filter(|_| team.is_some()).map(str::to_owned);
    Ok(Some((teams, scope)))
}

fn seats_of(c: &Connection, team_id: &str, seats: &[Seat], roles: &BTreeMap<String, RoleRow>, library: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Value>> {
    let mut members: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    let mut st = c.prepare("SELECT seat, role_id, role_text FROM members WHERE team_id = ?1 AND left_at IS NULL")?;
    for m in st.query_map([team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
        let (seat, role, text) = m?;
        members.entry(seat).or_default().push((role, text));
    }
    let mut out = Vec::new();
    for s in seats {
        let seat_role = roles.get(&s.role_id);
        let live = members.get(&s.seat).map(Vec::as_slice).unwrap_or_default();
        // Effective text per member in `role_text()` order (pinned, library, stored), minus its write.
        let mut texts: Vec<(&'static str, String)> = live
            .iter()
            .filter_map(|(role, pinned)| match pinned {
                Some(p) => Some(("pinned", p.clone())),
                None => roles.get(role).or(seat_role).map(|r| effective(r, library)),
            })
            .collect();
        if live.is_empty() {
            texts.extend(seat_role.map(|r| effective(r, library)));
        }
        let distinct: BTreeSet<&str> = texts.iter().map(|(_, t)| t.as_str()).collect();
        // Several members with differing texts: no single hash, refuse rather than aggregate.
        let (hash, source) = match (distinct.len(), texts.iter().min()) {
            (1, Some((src, text))) => (Value::String(sha("pb.role.v1", text)), *src),
            (0, _) => (Value::Null, "stored"),
            _ => (Value::Null, "mixed"),
        };
        out.push(json!({
            "seat": s.seat, "lane": s.lane, "role_id": s.role_id, "role_hash": hash, "role_source": source,
            "agent": s.agent, "model": s.model, "permission_mode": s.permission_mode,
            "caps": seat_role.map_or_else(|| json!(Caps::default()), |r| json!(r.caps)),
            "count": s.count, "filled": live.len(),
        }));
    }
    Ok(out)
}

fn items_of(c: &Connection, team_id: &str) -> Result<Vec<Value>> {
    let mut decisions: BTreeMap<String, (i64, bool)> = BTreeMap::new();
    let mut st = c.prepare("SELECT item_id, status FROM decisions WHERE team_id = ?1 AND item_id IS NOT NULL AND status IN ('awaiting_advisor', 'awaiting_user')")?;
    for r in st.query_map([team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (item, status) = r?;
        let e = decisions.entry(item).or_default();
        e.0 += 1;
        e.1 |= status == "awaiting_user";
    }
    let dispatched: BTreeSet<String> = {
        let mut st = c.prepare("SELECT DISTINCT item_id FROM dispatches WHERE team_id = ?1")?;
        st.query_map([team_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut briefs: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut st = c.prepare("SELECT item_id, acceptance_json, allowed_paths_json FROM item_briefs WHERE team_id = ?1")?;
    for r in st.query_map([team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
        let (id, a, p) = r?;
        briefs.insert(id, (a, p));
    }
    let mut deps: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut st = c.prepare("SELECT item_id, kind, target, condition FROM item_deps WHERE team_id = ?1 ORDER BY kind, target, condition")?;
    for r in st.query_map([team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))? {
        let (id, kind, target, condition) = r?;
        let key = if kind == "external" { "ref" } else { "item_id" };
        deps.entry(id).or_default().push(json!({"kind": kind, key: target, "condition": condition}));
    }
    let mut st = c.prepare("SELECT id, title, type, severity, status, lane FROM items WHERE team_id = ?1 ORDER BY id")?;
    let rows = st.query_map([team_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (id, title, kind, severity, status, lane) = r?;
        let depends_on = deps.remove(&id).unwrap_or_default();
        let (brief, brief_rev) = match briefs.get(&id) {
            Some((a, p)) => {
                let mut acceptance: Vec<Value> = serde_json::from_str(a)?;
                acceptance.sort_by(|x, y| x["id"].as_str().cmp(&y["id"].as_str()));
                let mut paths: Vec<String> = serde_json::from_str(p)?;
                paths.sort();
                let r = rev("pb.brief.v1", &json!({"acceptance": acceptance, "allowed_paths": paths}));
                (json!({"brief_revision": r, "acceptance": acceptance, "allowed_paths": paths}), json!(r))
            }
            None => (Value::Null, Value::Null),
        };
        let item_revision = rev("pb.item.v1", &json!({"item_id": id, "title": title, "type": kind, "lane": lane, "brief_revision": brief_rev, "depends_on": depends_on}));
        let (count, user) = decisions.get(&id).copied().unwrap_or_default();
        let awaiting = if count == 0 { Value::Null } else { json!(if user { "user" } else { "advisor" }) };
        out.push(json!({
            "item_id": id, "item_revision": item_revision, "title": title, "type": kind, "severity": severity,
            "status": status, "lane": lane, "dispatched": dispatched.contains(&id),
            // No merge evidence exists yet: fail closed (plan Q7).
            "landed": false,
            "open_decisions": {"count": count, "awaiting": awaiting},
            "brief": brief, "depends_on": depends_on,
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teams::items::{AcceptanceInput, BriefInput, DepInput};
    use crate::teams::{NewTeam, Team, TeamsDb, migration_side_effect};
    use crate::test_support::TestDir;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const COMMIT: &str = "c0ffee0000000000000000000000000000000000";

    fn setup() -> (TestDir, TeamsDb, Team) {
        let d = TestDir::new("pb", "snapshot");
        std::fs::create_dir_all(d.join("proj")).unwrap();
        let t = TeamsDb::open(&d).unwrap();
        let team = t
            .create_team(NewTeam {
                template_id: "builtin-triage-desk".into(),
                slug: "demo".into(),
                cwd: d.join("proj").to_string_lossy().into_owned(),
                id_prefix: Some("DM".into()),
                pr_base: None,
                worktree_root: None,
                project_rules: None,
                export_dir: Some(d.join("out").to_string_lossy().into_owned()),
            })
            .unwrap();
        (d, t, team)
    }

    fn get_with(d: &Path, team: Option<&str>, version: Option<&str>, lib: &HashMap<String, String>) -> Reply {
        board(d, team, version, &|id| lib.get(id).cloned(), &|_, _| Some(COMMIT.into()))
    }

    fn get(d: &Path) -> Reply {
        get_with(d, None, None, &HashMap::new())
    }

    fn brief(paths: &[&str], deps: Vec<DepInput>) -> BriefInput {
        BriefInput {
            acceptance: vec![AcceptanceInput { id: "a1".into(), text: "works".into(), check: "cargo test".into() }],
            allowed_paths: paths.iter().map(|p| p.to_string()).collect(),
            depends_on: deps,
        }
    }

    fn item_rev(d: &Path, id: &str) -> String {
        let b = get(d).body;
        b["teams"][0]["items"].as_array().unwrap().iter().find(|i| i["item_id"] == id).unwrap()["item_revision"].as_str().unwrap().to_owned()
    }

    fn sql(d: &Path, q: &str) {
        Connection::open(d.join("teams.db")).unwrap().execute_batch(q).unwrap();
    }

    fn replay(d: &Path, n: usize) {
        let c = Connection::open(d.join("teams.db")).unwrap();
        for (i, m) in MIGRATIONS[..n].iter().enumerate() {
            c.execute_batch(m).unwrap();
            migration_side_effect(&c, i).unwrap();
            c.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
        }
    }

    fn listing(d: &Path) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
        let mut v: Vec<_> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap_or_default(), e.metadata().unwrap().modified().unwrap())
            })
            .collect();
        v.sort();
        v
    }

    fn typed(r: &Reply) {
        assert_eq!(r.body["schema"], SCHEMA);
        assert_eq!(r.body["version"], VERSION);
    }

    #[test]
    fn no_teams_db_is_an_empty_board_and_creates_nothing() {
        let d = TestDir::new("pb", "snap-none");
        let r = get(&d);
        assert_eq!((r.status, &r.body["teams"]), (200, &json!([])));
        typed(&r);
        assert!(!d.join("teams.db").exists());
    }

    #[test]
    fn an_older_db_is_503_and_left_untouched() {
        for n in [MIGRATIONS.len() - 1, 8] {
            let d = TestDir::new("pb", &format!("snap-older-{n}"));
            replay(&d, n);
            let before = listing(&d);
            let r = get(&d);
            typed(&r);
            assert_eq!(r.status, 503);
            assert_eq!(r.body["error"], "teams_db_older");
            assert_eq!((r.body["db_version"].as_i64(), r.body["required"].as_i64()), (Some(n as i64), Some(14)));
            assert_eq!(listing(&d), before, "no migration, no new file, same bytes and mtime");
            let uv: i64 = Connection::open(d.join("teams.db")).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(uv, n as i64);
        }
    }

    #[test]
    fn a_newer_db_is_503() {
        let (d, t, _) = setup();
        drop(t);
        sql(&d, &format!("PRAGMA user_version = {}", MIGRATIONS.len() + 1));
        let r = get(&d);
        typed(&r);
        assert_eq!((r.status, r.body["error"].as_str()), (503, Some("teams_db_newer")));
        assert_eq!(r.body["db_version"], MIGRATIONS.len() + 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_db_is_503_and_never_reopens_for_writing() {
        use std::os::unix::fs::PermissionsExt;
        let (d, t, _) = setup();
        drop(t);
        let p = d.join("teams.db");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&p).is_ok() {
            return; // root ignores the mode bits
        }
        let r = get(&d);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        typed(&r);
        assert_eq!((r.status, r.body["error"].as_str()), (503, Some("teams_db_unreadable")));
    }

    #[test]
    fn an_unknown_version_or_team_is_refused_and_current_is_served() {
        let (d, _t, _) = setup();
        let r = get_with(&d, None, Some("2"), &HashMap::new());
        typed(&r);
        assert_eq!((r.status, &r.body["supported"]), (400, &json!([1])));
        assert_eq!(get_with(&d, None, Some("1"), &HashMap::new()).status, 200);
        let r = get_with(&d, Some("nope"), None, &HashMap::new());
        typed(&r);
        assert_eq!(r.status, 404);
        let ok = get(&d);
        typed(&ok);
        assert_eq!((ok.body["db_version"].as_i64(), ok.body["landed"].is_null()), (Some(14), true));
    }

    #[test]
    fn item_revision_tracks_criteria_only_and_board_revision_tracks_everything() {
        let (d, t, team) = setup();
        let a = t.add_item(&team, None, "20261219", "a", "bug", "normal", "plan", None).unwrap();
        let b = t.add_item(&team, None, "20261219", "b", "bug", "normal", "", None).unwrap();
        t.set_brief(&team.id, &a.id, None, &brief(&["src/**"], vec![])).unwrap();
        let (r0, b0) = (item_rev(&d, &a.id), get(&d).body["board_revision"].clone());
        // Excluded fields: status, severity, plan, timestamps, events, decisions.
        sql(&d, &format!("UPDATE items SET status='triaged', severity='high', plan='new plan', updated_at=1, pr_url='https://x/y' WHERE id='{}'", a.id));
        t.set_item(&team.id, &a.id, None, &json!({"severity": "low"})).unwrap(); // leaves an event
        assert_eq!(item_rev(&d, &a.id), r0);
        assert_ne!(get(&d).body["board_revision"], b0, "status and severity are on the board");
        // Reopen and a no-op read are stable.
        drop(t);
        let t = TeamsDb::open(&d).unwrap();
        assert_eq!(item_rev(&d, &a.id), r0);
        // Included fields.
        let mut seen = vec![r0.clone()];
        let mut bump = |q: String| {
            sql(&d, &q);
            let r = item_rev(&d, &a.id);
            assert!(!seen.contains(&r), "{q}");
            seen.push(r);
        };
        bump(format!("UPDATE items SET title='t2' WHERE id='{}'", a.id));
        bump(format!("UPDATE items SET type='feature' WHERE id='{}'", a.id));
        bump(format!("UPDATE items SET lane='x' WHERE id='{}'", a.id));
        bump(format!("UPDATE item_briefs SET allowed_paths_json='[\"docs/**\"]' WHERE item_id='{}'", a.id));
        bump(format!("UPDATE item_briefs SET acceptance_json='[{{\"id\":\"a1\",\"text\":\"works\",\"check\":\"other\"}}]' WHERE item_id='{}'", a.id));
        bump(format!("INSERT INTO item_deps VALUES ('{}','{}','item','{}','done')", team.id, a.id, b.id));
        bump(format!("INSERT INTO item_deps VALUES ('{}','{}','external','hub:v1:p/x','merged')", team.id, a.id));
        // A title naming another item creates no edge.
        t.set_item(&team.id, &b.id, None, &json!({"title": format!("blocked by {}", a.id)})).unwrap();
        let body = get(&d).body;
        assert_eq!(body["teams"][0]["items"][1]["depends_on"], json!([]));
        // Scope is part of the revision.
        let scoped = get_with(&d, Some("demo"), None, &HashMap::new()).body;
        let all = get(&d).body;
        assert_eq!(scoped["teams"], all["teams"]);
        assert_ne!(scoped["board_revision"], all["board_revision"]);
        assert_eq!(scoped["scope"]["team_id"], team.id);
        assert_eq!(get(&d).body["board_revision"], all["board_revision"], "same state, same revision");
    }

    #[test]
    fn role_hash_pins_library_edits_and_mixed_seats() {
        let (d, t, team) = setup();
        let seat = |d: &Path| get_with(d, None, None, &HashMap::new()).body["teams"][0]["seats"][0].clone();
        let s0 = seat(&d);
        let (seat_key, role_id) = (s0["seat"].as_str().unwrap().to_owned(), s0["role_id"].as_str().unwrap().to_owned());
        assert_eq!(s0["role_source"], "stored");
        let stored = s0["role_hash"].clone();
        let lib = RefCell::new(HashMap::from([("L".to_string(), "library v1".to_string())]));
        let read = |d: &Path| board(d, None, None, &|id| lib.borrow().get(id).cloned(), &|_, _| None).body["teams"][0]["seats"][0].clone();
        let members = |before: &str| t.0.query_row(&format!("SELECT COUNT(*), COALESCE(SUM(role_text IS NOT NULL),0) FROM members {before}"), [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
        sql(&d, &format!("UPDATE roles SET library_role_id='L' WHERE id='{role_id}'"));
        let v1 = read(&d);
        assert_eq!(v1["role_source"], "library");
        assert_eq!(v1["role_hash"], json!(sha("pb.role.v1", "library v1")));
        // A live member with a pin keeps it when the library changes; the read never writes a pin.
        sql(&d, &format!("INSERT INTO members(team_id, session_id, seat, role_id, status, joined_at, role_text) VALUES ('{}','s1','{seat_key}','{role_id}','active',1,'pinned text')", team.id));
        sql(&d, &format!("INSERT INTO members(team_id, session_id, seat, role_id, status, joined_at) VALUES ('{}','s2','{seat_key}','{role_id}','active',1)", team.id));
        lib.borrow_mut().insert("L".into(), "library v2".into());
        let mixed = read(&d);
        assert_eq!((mixed["role_hash"].clone(), mixed["role_source"].clone(), mixed["filled"].clone()), (Value::Null, json!("mixed"), json!(2)));
        assert_eq!(members(""), (2, 1), "projection pinned nothing");
        sql(&d, "UPDATE members SET role_text='pinned text'");
        let same = read(&d);
        assert_eq!((same["role_hash"].clone(), same["role_source"].clone()), (json!(sha("pb.role.v1", "pinned text")), json!("pinned")));
        // Library role deleted: unpinned falls back to stored text.
        sql(&d, "UPDATE members SET role_text=NULL");
        lib.borrow_mut().clear();
        assert_eq!(read(&d)["role_hash"], stored);
    }

    #[test]
    fn nothing_internal_reaches_the_output() {
        let (d, t, team) = setup();
        let item = t.add_item(&team, None, "20261219", "title", "bug", "normal", "PLAN_SENTINEL", None).unwrap();
        t.set_brief(&team.id, &item.id, None, &brief(&["src/**"], vec![])).unwrap();
        t.open_decision(&team, None, Some(&item.id), "QUESTION_SENTINEL", &["OPTION_SENTINEL".into()], Some("RECO_SENTINEL"), "human").unwrap();
        let seat = get(&d).body["teams"][0]["seats"][0]["seat"].as_str().unwrap().to_owned();
        sql(
            &d,
            &format!(
                "UPDATE teams SET project_rules='RULES_SENTINEL', worktree_root='/WT_SENTINEL', export_dir='/EXPORT_SENTINEL';
                 UPDATE items SET pr_url='https://example.com/PR_SENTINEL', member_session='SESSION_SENTINEL';
                 UPDATE roles SET instructions='ROLE_SENTINEL';
                 UPDATE decisions SET user_answer='ANSWER_SENTINEL';
                 INSERT INTO members(team_id, session_id, seat, role_id, status, joined_at, role_text) VALUES ('{t}','MEMBER_SENTINEL','{seat}','builtin-desk','active',1,'PIN_SENTINEL');
                 INSERT INTO dispatches(team_id, item_id, seat, desk_session, session_id, at, worktree_path) VALUES ('{t}','{i}','w','DESK_SENTINEL','WORKER_SENTINEL',1,'/DISPATCH_SENTINEL');",
                t = team.id,
                i = item.id
            ),
        );
        let lib = HashMap::from([("L".into(), "LIBRARY_SENTINEL".into())]);
        sql(&d, "UPDATE roles SET library_role_id='L'");
        let text = serde_json::to_string(&get_with(&d, None, None, &lib).body).unwrap();
        let proj = d.join("proj").to_string_lossy().into_owned();
        for s in ["PLAN_SENTINEL", "QUESTION_SENTINEL", "OPTION_SENTINEL", "RECO_SENTINEL", "RULES_SENTINEL", "WT_SENTINEL", "EXPORT_SENTINEL", "PR_SENTINEL", "SESSION_SENTINEL", "ROLE_SENTINEL", "ANSWER_SENTINEL", "MEMBER_SENTINEL", "PIN_SENTINEL", "DISPATCH_SENTINEL", "DESK_SENTINEL", "WORKER_SENTINEL", "LIBRARY_SENTINEL", &proj] {
            assert!(!text.contains(s), "{s} leaked");
        }
        let body: Value = serde_json::from_str(&text).unwrap();
        let it = &body["teams"][0]["items"][0];
        assert_eq!(it["open_decisions"], json!({"count": 1, "awaiting": "user"}));
        assert_eq!((it["dispatched"].as_bool(), it["landed"].as_bool()), (Some(true), Some(false)));
    }

    /// The digest fixture Central reimplements against: `board-v1.fixture.json`.
    #[test]
    fn digests_match_the_pinned_fixture() {
        let fx: Value = serde_json::from_str(include_str!("board-v1.fixture.json")).unwrap();
        for c in fx["canonical"].as_array().unwrap() {
            assert_eq!(canonical(&c["input"]), c["output"].as_str().unwrap());
        }
        let d = TestDir::new("pb", "snap-fixture");
        drop(TeamsDb::open(&d).unwrap());
        sql(
            &d,
            r#"INSERT INTO roles(id, name, standing, instructions, caps_json, builtin, updated_at) VALUES ('R1','Desk',1,'fixed role text','{"writesItems":true,"dispatches":true,"decides":false,"merges":false}',0,0);
               INSERT INTO templates(id, name, seats_json, routing_json, updated_at) VALUES ('T1','Fix','[{"seat":"coordinator","roleId":"R1","agent":"claude-code","model":null,"permissionMode":"default","count":1}]','{}',0);
               INSERT INTO teams(id, slug, template_id, cwd, id_prefix, pr_base, worktree_root, project_rules, export_dir, created_at) VALUES ('team1','fix','T1','/x','FX','staging','/w','','/e',0);
               INSERT INTO items(team_id, id, title, type, severity, status, plan, created_at, updated_at, lane) VALUES
                 ('team1','FX-1','first','bug','normal','triaged','',0,0,NULL),('team1','FX-2','second','bug','high','noticed','',0,0,NULL);
               INSERT INTO item_briefs VALUES ('team1','FX-1','[{"id":"a2","text":"two","check":"c2"},{"id":"a1","text":"one","check":"c1"}]','["src/b/**","src/a/**"]');
               INSERT INTO item_deps VALUES ('team1','FX-1','item','FX-2','done'),('team1','FX-1','external','hub:v1:patchbay/pb-1','merged');"#,
        );
        let b = get(&d).body;
        let item = &b["teams"][0]["items"][0];
        assert_eq!(item["brief"]["brief_revision"], fx["brief_revision"]);
        assert_eq!(item["item_revision"], fx["item_revision"]);
        assert_eq!(b["teams"][0]["seats"][0]["role_hash"], fx["role_hash"]);
        assert_eq!(b["board_revision"], fx["board_revision"]);
    }
}
