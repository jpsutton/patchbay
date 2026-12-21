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

pub(super) fn sha(prefix: &str, body: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(format!("{prefix}\n{body}").as_bytes())))
}

pub(super) fn rev(prefix: &str, v: &Value) -> String {
    sha(prefix, &canonical(v))
}

/// The team's base commit, resolved the way dispatch resolves it (explicit `refs/heads/<base>`, then
/// `refs/remotes/origin/<base>`: a tag or revision syntax cannot stand in). None on any failure or after
/// 3 s: the feed must not hang on one bad checkout.
pub fn git_base(cwd: &str, r: &str) -> Option<String> {
    let ok_ref = !r.is_empty() && !r.starts_with('-') && !r.contains("..") && r.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c));
    if !ok_ref || !Path::new(cwd).is_absolute() || !Path::new(cwd).is_dir() {
        return None;
    }
    let (cwd, r) = (cwd.to_owned(), r.to_owned());
    let (tx, rx) = std::sync::mpsc::channel();
    // shortcut: a hung git leaves its thread behind, cache per (cwd, ref) if that ever piles up.
    std::thread::spawn(move || {
        let run = |args: &[&str]| {
            let mut cmd = super::dispatch::hardened_git(Path::new(&cwd));
            cmd.args(args).env("GIT_OPTIONAL_LOCKS", "0");
            patchbay_agent::proc::output_after_exit(&mut cmd, b"").ok()
        };
        let found = [format!("refs/heads/{r}"), format!("refs/remotes/origin/{r}")]
            .into_iter()
            .find(|full| run(&["show-ref", "--verify", "--quiet", full]).is_some_and(|o| o.status.success()));
        let out = found.and_then(|full| run(&["rev-parse", "--verify", "--quiet", &format!("{full}^{{commit}}")]));
        let s = out.filter(|o| o.status.success()).and_then(|o| String::from_utf8(o.stdout).ok()).map(|s| s.trim().to_owned());
        let _ = tx.send(s.filter(|s| matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())));
    });
    rx.recv_timeout(std::time::Duration::from_secs(3)).ok().flatten()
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
    // Anything but "no such file" (a dangling link, a permission error) is not an empty board.
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return fail(503, "teams_db_unreadable", json!({})),
        Ok(_) if !path.is_file() => return fail(503, "teams_db_unreadable", json!({})),
        Ok(_) => {}
    }
    let mut bases = Vec::new();
    let (db_version, mut teams, scope_team) = if path.is_file() {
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
        match build(&tx, team, library) {
            Ok(Some((teams, scope, b))) => {
                bases = b;
                (json!(uv), teams, scope)
            }
            Ok(None) => return fail(404, "team_not_found", json!({})),
            Err(e) => {
                tracing::warn!("teams board: {e:#}");
                return fail(500, "snapshot_failed", json!({}));
            }
        }
    } else {
        (Value::Null, Vec::new(), None)
    };
    // git runs after the read transaction is closed, so a slow checkout never pins the WAL snapshot.
    for (t, (cwd, r)) in teams.iter_mut().zip(&bases) {
        if t.get("error").is_some() {
            continue;
        }
        t["base"]["commit"] = json!(base_of(cwd, r));
    }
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
    standing: bool,
    instructions: String,
    library: Option<String>,
}

fn effective(r: &RoleRow, library: &dyn Fn(&str) -> Option<String>) -> (&'static str, String) {
    match r.library.as_deref().and_then(library) {
        Some(p) => ("library", p),
        None => ("stored", r.instructions.clone()),
    }
}

type Built = Option<(Vec<Value>, Option<String>, Vec<(String, String)>)>;

fn build(c: &Connection, team: Option<&str>, library: &dyn Fn(&str) -> Option<String>) -> Result<Built> {
    let mut roles = BTreeMap::new();
    let mut st = c.prepare("SELECT id, caps_json, instructions, library_role_id, standing FROM roles")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, bool>(4)?)))? {
        let (id, caps, instructions, library, standing) = r?;
        // A caps blob that does not parse reads as no capabilities: fail closed.
        roles.insert(id, RoleRow { caps: serde_json::from_str(&caps).unwrap_or_default(), standing, instructions, library });
    }
    let mut st = c.prepare(
        "SELECT t.id, t.slug, t.id_prefix, t.pr_base, t.cwd, t.archived_at, p.seats_json
         FROM teams t LEFT JOIN templates p ON p.id = t.template_id
         WHERE (?1 IS NULL AND t.archived_at IS NULL) OR (?1 IS NOT NULL AND (t.id = ?1 OR (t.slug = ?1 AND NOT EXISTS (SELECT 1 FROM teams x WHERE x.id = ?1)))) ORDER BY t.id",
    )?;
    let rows = st.query_map(params![team], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<i64>>(5)?, r.get::<_, Option<String>>(6)?))
    })?;
    let (mut teams, mut bases) = (Vec::new(), Vec::new());
    for r in rows {
        let (id, slug, prefix, pr_base, cwd, archived, seats_json) = r?;
        // One malformed team or row must not take the whole board down: it reports an error of its own.
        let one = || -> Result<Value> {
            let seats_json = seats_json.ok_or_else(|| anyhow!("team {id} has no template"))?;
            let seats: Vec<Seat> = serde_json::from_str(&seats_json).map_err(|e| anyhow!("seats of {id}: {e}"))?;
            let seats = seats_of(c, &id, &seats, &roles, library)?;
            let items = items_of(c, &id)?;
            Ok(json!({
                "team_id": id, "slug": slug, "id_prefix": prefix, "archived": archived.is_some(),
                "base": {"ref": pr_base, "commit": null}, "seats": seats, "items": items,
            }))
        };
        match one() {
            Ok(t) => {
                bases.push((cwd, pr_base.clone()));
                teams.push(t);
            }
            Err(e) => {
                tracing::warn!("teams board: team {id}: {e:#}");
                bases.push((String::new(), String::new()));
                teams.push(json!({"team_id": id, "slug": slug, "error": "team_snapshot_failed"}));
            }
        }
    }
    if team.is_some() && teams.is_empty() {
        return Ok(None);
    }
    let scope = teams.first().and_then(|t| t["team_id"].as_str()).filter(|_| team.is_some()).map(str::to_owned);
    Ok(Some((teams, scope, bases)))
}

fn seats_of(c: &Connection, team_id: &str, seats: &[Seat], roles: &BTreeMap<String, RoleRow>, library: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Value>> {
    let mut members: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    // A `reserved` row is a placeholder for a worker not started yet: not filled, no text.
    let mut st = c.prepare("SELECT seat, role_id, role_text FROM members WHERE team_id = ?1 AND left_at IS NULL AND status != 'reserved'")?;
    for m in st.query_map([team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
        let (seat, role, text) = m?;
        members.entry(seat).or_default().push((role, text));
    }
    let mut out = Vec::new();
    for s in seats {
        let seat_role = roles.get(&s.role_id);
        let live = members.get(&s.seat).map(Vec::as_slice).unwrap_or_default();
        // Effective text in `role_text()` order, minus its write: a pin counts only for a library-linked
        // role (without a link `role_text()` returns the stored text and ignores the pin). A member whose
        // role row is gone has no text: it makes the seat `mixed`.
        let texts: Vec<Option<(&'static str, String)>> = if live.is_empty() {
            vec![seat_role.map(|r| effective(r, library))]
        } else {
            live.iter()
                .map(|(role, pinned)| {
                    let r = roles.get(role)?;
                    match (&r.library, pinned) {
                        (Some(_), Some(p)) => Some(("pinned", p.clone())),
                        _ => Some(effective(r, library)),
                    }
                })
                .collect()
        };
        let distinct: BTreeSet<Option<&str>> = texts.iter().map(|t| t.as_ref().map(|(_, t)| t.as_str())).collect();
        let (hash, source) = match distinct.iter().next() {
            Some(Some(text)) if distinct.len() == 1 => {
                let rank = |s: &str| ["pinned", "library", "stored"].iter().position(|x| *x == s);
                let src = texts.iter().flatten().map(|(s, _)| *s).min_by_key(|s| rank(s)).unwrap_or("stored");
                (Value::String(sha("pb.role.v1", text)), src)
            }
            None => (Value::Null, "stored"),
            _ => (Value::Null, "mixed"),
        };
        // What enforcement uses is the member's own role, not the template seat's: report the union.
        let mut caps = Caps::default();
        let member_roles: Vec<&RoleRow> = if live.is_empty() { seat_role.into_iter().collect() } else { live.iter().filter_map(|(r, _)| roles.get(r)).collect() };
        for r in member_roles {
            caps = Caps { writes_items: caps.writes_items || r.caps.writes_items, dispatches: caps.dispatches || r.caps.dispatches, decides: caps.decides || r.caps.decides, merges: caps.merges || r.caps.merges };
        }
        let choices: Vec<Value> = s.choices.iter().map(|c| json!({"agent": c.agent, "model": c.model})).collect();
        out.push(json!({
            "seat": s.seat, "lane": s.lane, "role_id": s.role_id, "role_hash": hash, "role_source": source,
            "agent": s.agent, "model": s.model, "permission_mode": s.permission_mode, "choices": choices,
            "standing": seat_role.map(|r| r.standing),
            "caps": caps, "count": s.count, "filled": live.len(),
        }));
    }
    Ok(out)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    id: String,
    text: String,
    check: String,
}

/// Read-side twin of `Item::set_brief`'s rules: rows an agent forged in `teams.db` are rejected, not hashed.
fn checked_brief(acceptance: &str, paths: &str) -> Option<(Vec<Value>, Vec<String>)> {
    use super::items::{check_allowed_path, plain_text};
    let mut a: Vec<Check> = serde_json::from_str(acceptance).ok()?;
    let mut p: Vec<String> = serde_json::from_str(paths).ok()?;
    if a.len() > 50 || p.len() > 100 || p.iter().any(|x| check_allowed_path(x).is_err()) {
        return None;
    }
    let ok = |c: &Check| !c.id.is_empty() && c.id.len() <= 64 && !c.text.is_empty() && c.text.len() <= 2000 && c.check.len() <= 2000 && [&c.id, &c.text, &c.check].into_iter().all(|s| plain_text(s));
    a.sort_by(|x, y| x.id.cmp(&y.id));
    if !a.iter().all(ok) || a.windows(2).any(|w| w[0].id == w[1].id) {
        return None;
    }
    p.sort();
    Some((a.into_iter().map(|c| json!({"id": c.id, "text": c.text, "check": c.check})).collect(), p))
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
    let mut st = c.prepare("SELECT id, title, type, severity, status, lane, plan FROM items WHERE team_id = ?1 ORDER BY id")?;
    let rows = st.query_map([team_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, String>(6)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (id, title, kind, severity, status, lane, plan) = r?;
        let depends_on = deps.remove(&id).unwrap_or_default();
        let (brief, brief_rev) = match briefs.get(&id).map(|(a, p)| checked_brief(a, p)) {
            Some(Some((acceptance, paths))) => {
                let r = rev("pb.brief.v1", &json!({"acceptance": acceptance, "allowed_paths": paths}));
                (json!({"brief_revision": r, "acceptance": acceptance, "allowed_paths": paths}), json!(r))
            }
            // A stored brief that fails the write-side rules is not served as a brief: not ready.
            Some(None) => (Value::Null, json!("invalid")),
            None => (Value::Null, Value::Null),
        };
        let item_revision = rev("pb.item.v1", &json!({"team_id": team_id, "item_id": id, "title": title, "type": kind, "lane": lane, "brief_revision": brief_rev, "depends_on": depends_on}));
        let (count, user) = decisions.get(&id).copied().unwrap_or_default();
        let awaiting = if count == 0 { Value::Null } else { json!(if user { "user" } else { "advisor" }) };
        out.push(json!({
            "item_id": id, "item_revision": item_revision,
            // Outside `item_revision` (the plan text may hold secrets: only its hash leaves), so a plan rewritten after approval is visible.
            "plan_hash": sha("pb.plan.v1", &plan), "title": title, "type": kind, "severity": severity,
            "status": status, "lane": lane, "dispatched": dispatched.contains(&id),
            // No merge evidence exists yet: fail closed (plan Q7).
            "landed": false,
            "open_decisions": {"count": count, "awaiting": awaiting},
            "brief": brief, "brief_invalid": brief_rev == json!("invalid"), "depends_on": depends_on,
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
        assert_eq!(ok.body["db_version"].as_i64(), Some(14));
    }

    #[test]
    fn plan_hash_is_a_separate_field_and_never_the_plan() {
        let (d, t, team) = setup();
        let a = t.add_item(&team, None, "20261219", "a", "bug", "normal", "SECRET plan", None).unwrap();
        let read = |d: &Path| get(d).body["teams"][0]["items"][0].clone();
        let (i0, h0) = (read(&d), sha("pb.plan.v1", "SECRET plan"));
        assert_eq!(i0["plan_hash"], json!(h0));
        assert!(!serde_json::to_string(&get(&d).body).unwrap().contains("SECRET"));
        sql(&d, &format!("UPDATE items SET plan='rewritten' WHERE id='{}'", a.id));
        let i1 = read(&d);
        assert_ne!(i1["plan_hash"], i0["plan_hash"], "a rewritten plan shows");
        assert_eq!(i1["item_revision"], i0["item_revision"], "item_revision stays plan-free");
    }

    #[test]
    fn one_broken_team_reports_its_own_error_not_a_500() {
        let (d, t, team) = setup();
        let other = t
            .create_team(NewTeam {
                template_id: "builtin-triage-desk".into(),
                slug: "other".into(),
                cwd: d.join("proj").to_string_lossy().into_owned(),
                id_prefix: Some("OT".into()),
                pr_base: None,
                worktree_root: None,
                project_rules: None,
                export_dir: None,
            })
            .unwrap();
        sql(&d, &format!("PRAGMA foreign_keys=OFF; UPDATE teams SET template_id='gone' WHERE id='{}'", other.id));
        let r = get(&d);
        assert_eq!(r.status, 200);
        let by = |id: &str| r.body["teams"].as_array().unwrap().iter().find(|t| t["team_id"] == id).unwrap().clone();
        assert_eq!(by(&other.id)["error"], "team_snapshot_failed");
        assert!(by(&team.id)["seats"].is_array(), "the healthy team is served");
    }

    #[test]
    fn a_wal_mode_db_reads_and_is_left_unchanged() {
        let (d, t, team) = setup();
        t.add_item(&team, None, "20261219", "a", "bug", "normal", "", None).unwrap();
        drop(t);
        Connection::open(d.join("teams.db")).unwrap().pragma_update(None, "journal_mode", "WAL").unwrap();
        let main = std::fs::read(d.join("teams.db")).unwrap();
        let r = get(&d);
        assert_eq!((r.status, r.body["teams"][0]["items"].as_array().map(Vec::len)), (200, Some(1)));
        assert_eq!(std::fs::read(d.join("teams.db")).unwrap(), main, "the main file is untouched");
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

    #[test]
    fn a_forged_brief_is_flagged_not_served() {
        let (d, t, team) = setup();
        let item = t.add_item(&team, None, "20261219", "title", "bug", "normal", "", None).unwrap();
        t.set_brief(&team.id, &item.id, None, &brief(&["src/**"], vec![])).unwrap();
        sql(&d, r#"UPDATE item_briefs SET allowed_paths_json='[".git/hooks/**"]'"#);
        let b = get(&d).body;
        let it = &b["teams"][0]["items"][0];
        assert_eq!((it["brief"].clone(), it["brief_invalid"].clone()), (Value::Null, json!(true)));
    }

    #[test]
    fn team_matches_an_exact_id_before_a_slug() {
        let (d, _t, team) = setup();
        assert_eq!(get_with(&d, Some(&team.id), None, &HashMap::new()).status, 200);
        assert_eq!(get_with(&d, Some("demo"), None, &HashMap::new()).status, 200);
    }

    #[test]
    fn reserved_members_do_not_fill_a_seat() {
        let (d, t, team) = setup();
        let s0 = get(&d).body["teams"][0]["seats"][0].clone();
        let (seat, role) = (s0["seat"].as_str().unwrap().to_owned(), s0["role_id"].as_str().unwrap().to_owned());
        let before = s0["filled"].clone();
        sql(&d, &format!("INSERT INTO members(team_id, session_id, seat, role_id, status, joined_at) VALUES ('{}','r1','{seat}','{role}','reserved',1)", team.id));
        assert_eq!(get(&d).body["teams"][0]["seats"][0]["filled"], before);
        let _ = t;
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_db_is_unreadable_not_absent() {
        let d = TestDir::new("pb", "snap-link");
        std::os::unix::fs::symlink(d.join("nowhere"), d.join("teams.db")).unwrap();
        let r = get(&d);
        assert_eq!(r.status, 503);
        assert_eq!(r.body["error"], "teams_db_unreadable");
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
        assert_eq!(item["plan_hash"], fx["plan_hash_of_empty_plan"]);
        assert_eq!(b["teams"][0]["seats"][0]["role_hash"], fx["role_hash"]);
        assert_eq!(b["board_revision"], fx["board_revision"]);
    }
}
