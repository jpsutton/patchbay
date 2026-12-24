//! Mesh data sync: an operation-based CRDT on top of SQLite.
//!
//! Every synced cell has a clock in `sync_clock`: the hybrid logical clock (`hlc`) of its last
//! write, the node that wrote it (`origin`) and that node's change counter (`seq`). SQLite
//! triggers keep the clocks current for local writes, so the rest of the app writes its tables as
//! usual. Peers swap version vectors (highest `seq` seen per origin) and send each other the cells
//! the other side lacks; a cell is overwritten only by a write with a newer `(hlc, origin)`
//! (last writer wins, per column). A deleted row leaves a tombstone clock (`col` = `-`), and a
//! delete beats concurrent edits of the same row.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::Value;

/// The advisory worker-provenance table (see the migration in db.rs). Only `classify_worker` may read it.
pub const WORKER_PROVENANCE_TABLE: &str = "worker_provenance_synced";
/// The standalone role library: written by full computers only (see `apply_batch`).
pub const ROLE_LIBRARY_TABLE: &str = "role_library";

pub struct Table {
    pub name: &'static str,
    pub pk: &'static [&'static str],
    /// Synced columns other than the primary key. Columns left out stay local to each node.
    pub cols: &'static [&'static str],
}

pub const TABLES: &[Table] = &[
    Table { name: "providers", pk: &["id"], cols: &["name", "kind", "base_url", "created_at", "auth_mode"] },
    Table {
        name: "models",
        pk: &["id"],
        cols: &["provider_id", "model_id", "display_name", "vision", "context_window", "params_json"],
    },
    Table {
        name: "conversations",
        pk: &["id"],
        // `gbot_cursor` is local (the last thread entry this node read), like providers' local paths.
        cols: &["title", "model_ref", "system_prompt", "created_at", "updated_at", "pinned", "active_leaf_id", "archived_at", "owner_member", "kind", "gbot_target"],
    },
    Table {
        name: "messages",
        pk: &["id"],
        cols: &[
            "conversation_id",
            "role",
            "content",
            "reasoning",
            "model_ref",
            "error",
            "created_at",
            "usage_json",
            "parent_id",
        ],
    },
    // `path` is local: each node keeps the file in its own data directory.
    Table { name: "attachments", pk: &["id"], cols: &["sha256", "name", "mime", "kind", "size", "created_at", "owner_member"] },
    Table { name: "message_attachments", pk: &["message_id", "attachment_id"], cols: &["ord"] },
    Table {
        name: "code_sessions",
        pk: &["id"],
        cols: &[
            "cwd",
            "acp_session_id",
            "title",
            "model_ref",
            "created_at",
            "updated_at",
            "usage_json",
            "pinned",
            "transcript_json",
            "activity",
            "host_node",
            "epoch",
            "agent",
            "agent_model",
            "permission_mode",
            "archived_at",
            "title_manual",
            "owner_member",
            "role_id",
        ],
    },
    // Advisory worker provenance (pb-20261124-09): presence of a row = "created as a worker". Read only by
    // `classify_worker`; written only by computers (`apply_batch` drops a phone's or observer's op). The local
    // `created_by` / `created_purpose` / `lineage` and `worker_spawn_provenance.claimed` stay out of sync.
    Table { name: "worker_provenance_synced", pk: &["session_id"], cols: &["recorded_at"] },
    // Per-session Teams state (pb-20261110-19): a session's team and seat, so a peer reports it for a
    // session whose teams.db is elsewhere. teams.db itself stays local; this is the synced summary.
    Table { name: "session_team_state", pk: &["session_id"], cols: &["team_id", "team_name", "seat", "role", "updated_at"] },
    Table { name: "mcp_servers", pk: &["id"], cols: &["name", "config_json", "enabled", "created_at"] },
    Table { name: "permission_rules", pk: &["id"], cols: &["cwd", "tool_kind", "pattern", "created_at"] },
    // Standalone role library (pb-20261117-04). Role text becomes a first prompt on a full agent, so `apply_batch`
    // keeps only rows written by a full computer (a phone or observer origin is dropped).
    Table { name: "role_library", pk: &["id"], cols: &["name", "prompt", "takeover", "agent", "model_ref", "updated_at"] },
    Table { name: "prompts", pk: &["id"], cols: &["name", "content", "created_at", "updated_at"] },
    Table { name: "sidebar_layout", pk: &["id"], cols: &["kind", "name", "parent", "pos"] },
    Table { name: "ui_prefs", pk: &["key"], cols: &["value"] },
    Table {
        name: "mesh_members",
        pk: &["node_id"],
        cols: &[
            "name",
            "sign_pub",
            "noise_pub",
            "mesh_id",
            "approver",
            "admitted_at",
            "sig",
            "removed_by",
            "removed_at",
            "removed_sig",
            "role",
            "scope",
        ],
    },
    Table { name: "mesh_secrets", pk: &["account"], cols: &["gen", "nonce", "ct", "digest"] },
];

pub fn table(name: &str) -> Option<&'static Table> {
    TABLES.iter().find(|t| t.name == name)
}

/// The tombstone pseudo-column.
pub const TOMBSTONE: &str = "-";

/// Next local HLC: wall-clock milliseconds in the high bits, a counter in the low 16.
const HLC_NEXT: &str = "max(hlc + 1, CAST(unixepoch('subsec') * 1000 AS INTEGER) * 65536)";

/// One synced cell write (or a row delete when `c` is [`TOMBSTONE`]), and the highest change
/// seq per origin.
pub use patchbay_mesh::wire::{Op, VersionVector};

fn pk_expr(t: &Table, row: &str) -> String {
    if t.pk.len() == 1 {
        format!("{row}.{}", t.pk[0])
    } else {
        let cols: Vec<String> = t.pk.iter().map(|c| format!("{row}.{c}")).collect();
        format!("json_array({})", cols.join(", "))
    }
}

fn col_list(cols: &[&str]) -> String {
    cols.iter().map(|c| format!("SELECT '{c}' AS col")).collect::<Vec<_>>().join(" UNION ALL ")
}

/// The three change-capture triggers of table `t`, as (name, CREATE statement).
fn trigger_sql(t: &Table) -> [(String, String); 3] {
    let upsert_clock = "ON CONFLICT (tbl, pk, col) DO UPDATE SET hlc = excluded.hlc, origin = excluded.origin, seq = excluded.seq";
    let n = t.name;
    let pk_new = pk_expr(t, "new");
    let pk_old = pk_expr(t, "old");
    let changed: Vec<String> = t.cols.iter().map(|c| format!("old.{c} IS NOT new.{c}")).collect();
    let changed_cols: Vec<String> = t
        .cols
        .iter()
        .map(|c| format!("SELECT '{c}' AS col WHERE old.{c} IS NOT new.{c}"))
        .collect();
    let (cols, any_changed, changed_cols) = (col_list(t.cols), changed.join(" OR "), changed_cols.join(" UNION ALL "));
    [
        (
            format!("sync_ai_{n}"),
            format!(
                "CREATE TRIGGER sync_ai_{n} AFTER INSERT ON {n}
                 WHEN (SELECT applying FROM sync_meta) = 0
                 BEGIN
                   UPDATE sync_meta SET seq = seq + 1, hlc = {HLC_NEXT};
                   INSERT INTO sync_clock (tbl, pk, col, hlc, origin, seq)
                     SELECT '{n}', {pk_new}, c.col, m.hlc, m.node_id, m.seq
                     FROM sync_meta m, ({cols}) c WHERE true {upsert_clock};
                   DELETE FROM sync_clock WHERE tbl = '{n}' AND pk = {pk_new} AND col = '{TOMBSTONE}';
                 END"
            ),
        ),
        (
            format!("sync_au_{n}"),
            format!(
                "CREATE TRIGGER sync_au_{n} AFTER UPDATE ON {n}
                 WHEN (SELECT applying FROM sync_meta) = 0 AND ({any_changed})
                 BEGIN
                   UPDATE sync_meta SET seq = seq + 1, hlc = {HLC_NEXT};
                   INSERT INTO sync_clock (tbl, pk, col, hlc, origin, seq)
                     SELECT '{n}', {pk_new}, c.col, m.hlc, m.node_id, m.seq
                     FROM sync_meta m, ({changed_cols}) c WHERE true {upsert_clock};
                 END"
            ),
        ),
        (
            format!("sync_ad_{n}"),
            format!(
                "CREATE TRIGGER sync_ad_{n} AFTER DELETE ON {n}
                 WHEN (SELECT applying FROM sync_meta) = 0
                 BEGIN
                   UPDATE sync_meta SET seq = seq + 1, hlc = {HLC_NEXT};
                   DELETE FROM sync_clock WHERE tbl = '{n}' AND pk = {pk_old};
                   INSERT INTO sync_clock (tbl, pk, col, hlc, origin, seq)
                     SELECT '{n}', {pk_old}, '{TOMBSTONE}', m.hlc, m.node_id, m.seq FROM sync_meta m;
                 END"
            ),
        ),
    ]
}

/// Whitespace folded, so a statement compares equal to what SQLite stored for it.
fn squash(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Create the change-capture triggers so they follow `TABLES`, and give clocks to rows written before
/// sync existed. Triggers that are already what `TABLES` calls for are left alone: dropping and
/// creating them is a write transaction, and every start did one, which held other connections to
/// the file (a second process, a test's second `Db`) up to their busy timeout (pb-20261202-04).
pub fn install(conn: &Connection) -> Result<()> {
    let want: Vec<(String, String)> = TABLES.iter().flat_map(trigger_sql).collect();
    let have: HashMap<String, String> = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND substr(name, 1, 8) IN ('sync_ai_', 'sync_au_', 'sync_ad_')")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let current = want.iter().all(|(name, sql)| have.get(name).is_some_and(|h| squash(h) == squash(sql)));
    if !current {
        let mut sql = String::from("BEGIN IMMEDIATE;\n");
        for t in TABLES {
            let n = t.name;
            sql.push_str(&format!("DROP TRIGGER IF EXISTS sync_ai_{n}; DROP TRIGGER IF EXISTS sync_au_{n}; DROP TRIGGER IF EXISTS sync_ad_{n};\n"));
        }
        for (_, create) in &want {
            sql.push_str(create);
            sql.push_str(";\n");
        }
        sql.push_str("COMMIT;");
        if let Err(e) = conn.execute_batch(&sql) {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e.into());
        }
    }
    backfill(conn)?;
    resync_new_tables(conn)?;
    Ok(())
}

/// Ask peers for everything again when this build syncs a table the previous one didn't. A build
/// that doesn't know a table skips its changes but still counts them as received, so without this
/// a node that upgrades would never get the rows its peers wrote before it did. Applying a change
/// this node already has is a no-op, so the cost is one full transfer.
fn resync_new_tables(conn: &Connection) -> Result<()> {
    const KEY: &str = "sync.tables";
    let names: Vec<&str> = TABLES.iter().map(|t| t.name).collect();
    let stored: Option<String> =
        conn.query_row("SELECT value FROM settings WHERE key = ?1", [KEY], |r| r.get(0)).optional()?;
    let known: HashSet<&str> = stored.as_deref().map(|s| s.split(',').collect()).unwrap_or_default();
    if names.iter().all(|n| known.contains(n)) {
        return Ok(());
    }
    conn.execute("DELETE FROM sync_vv", [])?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
        params![KEY, names.join(",")],
    )?;
    Ok(())
}

/// Write a row of a one-key table under the oldest possible clock, so a write of the same row by
/// any node at any time wins over it. For values a node held before their table synced. A row
/// that is already there is left alone.
pub fn seed_oldest(conn: &Connection, tbl: &str, key: &str, cells: &[(&str, &str)]) -> Result<()> {
    let Some(t) = table(tbl).filter(|t| t.pk.len() == 1) else {
        anyhow::bail!("{tbl} is not a synced one-key table");
    };
    let cols: Vec<&str> = cells.iter().map(|c| c.0).collect();
    if cols.iter().any(|c| !t.cols.contains(c)) {
        anyhow::bail!("{tbl} doesn't sync all of {}", cols.join(", "));
    }
    let ph: Vec<String> = (2..=cells.len() + 1).map(|i| format!("?{i}")).collect();
    let mut vals: Vec<SqlValue> = vec![SqlValue::Text(key.to_owned())];
    vals.extend(cells.iter().map(|c| SqlValue::Text(c.1.to_owned())));
    conn.execute_batch("SAVEPOINT seed; UPDATE sync_meta SET applying = 1")?;
    let res = (|| -> Result<()> {
        let added = conn.execute(
            &format!("INSERT OR IGNORE INTO {tbl} ({}, {}) VALUES (?1, {})", t.pk[0], cols.join(", "), ph.join(", ")),
            params_from_iter(vals.iter()),
        )?;
        if added == 0 {
            return Ok(());
        }
        conn.execute("UPDATE sync_meta SET seq = seq + 1", [])?;
        for c in t.cols {
            conn.execute(
                "INSERT OR IGNORE INTO sync_clock (tbl, pk, col, hlc, origin, seq)
                 SELECT ?1, ?2, ?3, 1, node_id, seq FROM sync_meta",
                params![tbl, key, c],
            )?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => conn.execute_batch("UPDATE sync_meta SET applying = 0; RELEASE seed")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK TO seed; RELEASE seed");
            return Err(e);
        }
    }
    Ok(())
}

/// Clocks for rows that have none (data from before sync, or written with triggers off).
fn backfill(conn: &Connection) -> Result<()> {
    for t in TABLES {
        let pk = pk_expr(t, "t");
        let missing: Vec<String> = conn
            .prepare(&format!(
                "SELECT {pk} FROM {n} t WHERE NOT EXISTS
                   (SELECT 1 FROM sync_clock k WHERE k.tbl = '{n}' AND k.pk = {pk})",
                n = t.name
            ))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if missing.is_empty() {
            continue;
        }
        conn.execute_batch("BEGIN")?;
        let res = (|| -> Result<()> {
            let mut ins = conn.prepare(
                "INSERT OR IGNORE INTO sync_clock (tbl, pk, col, hlc, origin, seq)
                 SELECT ?1, ?2, ?3, m.hlc, m.node_id, m.seq FROM sync_meta m",
            )?;
            for k in &missing {
                conn.execute(&format!("UPDATE sync_meta SET seq = seq + 1, hlc = {HLC_NEXT}"), [])?;
                for c in t.cols {
                    ins.execute(params![t.name, k, c])?;
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    }
    Ok(())
}

pub fn node_id(conn: &Connection) -> Result<String> {
    Ok(conn.query_row("SELECT node_id FROM sync_meta", [], |r| r.get(0))?)
}

/// What this node has: the highest seq per origin, including its own.
pub fn version_vector(conn: &Connection) -> Result<VersionVector> {
    let mut vv: VersionVector = conn
        .prepare("SELECT origin, seq FROM sync_vv")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let (me, seq): (String, i64) = conn.query_row("SELECT node_id, seq FROM sync_meta", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    vv.insert(me, seq);
    Ok(vv)
}

fn to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => Value::from(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(hex::encode(b)),
    }
}

fn to_sql(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(*b as i64),
        Value::Number(n) => match n.as_i64() {
            Some(i) => SqlValue::Integer(i),
            None => SqlValue::Real(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => SqlValue::Text(s.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

/// Primary-key values for a WHERE clause.
fn pk_values(t: &Table, k: &str) -> Vec<SqlValue> {
    if t.pk.len() == 1 {
        return vec![SqlValue::Text(k.to_owned())];
    }
    match serde_json::from_str::<Vec<Value>>(k) {
        Ok(vals) => vals.iter().map(to_sql).collect(),
        Err(_) => vec![SqlValue::Null; t.pk.len()],
    }
}

fn pk_where(t: &Table) -> String {
    t.pk.iter().enumerate().map(|(i, c)| format!("{c} = ?{}", i + 1)).collect::<Vec<_>>().join(" AND ")
}

/// What a peer can enforce: the features its Hello announced.
#[derive(Debug, Clone, Copy)]
pub struct PeerFeatures {
    pub observers: bool,
    pub scopes: bool,
}

/// One read for a push, from ONE connection snapshot: this node's version vector, the next batch for a
/// peer with `vv`, and whether that peer lacks a feature this mesh's members need (a live observer, a live
/// scoped phone) as the database stands in that same snapshot. Judging the batch's own snapshot means no
/// write can land between the read and the check: a record stored before the read and removed after it
/// can no longer pass a later check while its live cells sit in the batch. The members are the raw rows,
/// as `Node::lacks_feature_for_mesh` reads them (stricter than the trusted set: fail-closed).
pub fn read_batch_for(conn: &Connection, vv: &VersionVector, limit: usize, me: &str, peer: PeerFeatures) -> Result<(VersionVector, Batch, bool)> {
    let mine = version_vector(conn)?;
    let batch = ops_since(conn, vv, limit)?;
    let lacks = match super::members::get_in(conn, me)?.filter(|m| !m.is_removed()) {
        None => false,
        Some(my) => {
            let all = super::members::list_in(conn)?;
            let live = || all.iter().filter(|m| m.mesh_id == my.mesh_id && !m.is_removed());
            (!peer.observers && live().any(|m| m.is_observer())) || (!peer.scopes && live().any(|m| m.is_scoped()))
        }
    };
    Ok((mine, batch, lacks))
}

/// One batch of changes for a peer.
#[derive(Debug, Default)]
pub struct Batch {
    pub ops: Vec<Op>,
    /// More changes remain after this batch.
    pub more: bool,
    /// Highest seq per origin this batch covers, including changes with nothing left to send
    /// (cells of rows that are gone). The peer has everything up to here once it applies `ops`.
    pub upto: VersionVector,
    /// A member record may be split across this batch and the next: closing it would have made this batch too
    /// big to send (a peer far behind). Everything still arrives; the caller warns once per link.
    pub split: bool,
}

/// One cell's change clock: (hlc, origin, seq, tbl, pk, col).
type Clock = (i64, String, i64, String, String, String);

/// What [`close_member_rows`] did to a batch.
enum Closure {
    /// No member row was split: nothing added.
    Unchanged,
    Closed,
    /// It would have gathered too many clocks.
    Overflow,
}

/// Make `clocks` hold every pending cell of each `mesh_members` row it holds a cell of, so a peer never has
/// one part of a member record without the rest: with the admission cells alone, a removed member is live
/// until the removal arrives, and a narrowed scope shows as the wide one. (pb-20261204-37)
///
/// A batch is a prefix of each origin's changes: the peer's version vector jumps to the highest seq it
/// applied, so a later cell cannot be sent alone. Reaching a row's later cell from an origin therefore takes
/// every change of that origin up to it, which can bring in cells of other member rows (hence the loop) and
/// makes the batch bigger than the limit by whatever lies between a row's first and last pending cell
/// (member records change rarely, so that is rarely more than one change). Gives up (`Overflow`) when `clocks`
/// would pass `max_clocks`: the caller then cuts the batch back instead.
/// Only `mesh_members`: other tables' rows are single-writer or tolerate a partial row (note in the PR).
fn close_member_rows(conn: &Connection, vv: &VersionVector, origins: &[String], clocks: &mut Vec<Clock>, max_clocks: usize) -> Result<Closure> {
    // The seq each origin's included prefix reaches.
    let mut hi: HashMap<String, i64> = origins.iter().map(|o| (o.clone(), vv.get(o).copied().unwrap_or(0))).collect();
    for c in clocks.iter() {
        let e = hi.entry(c.1.clone()).or_insert(0);
        *e = (*e).max(c.2);
    }
    let mut added = false;
    let done = |added: bool| if added { Closure::Closed } else { Closure::Unchanged };
    loop {
        let rows: HashSet<String> = clocks.iter().filter(|c| c.3 == "mesh_members").map(|c| c.4.clone()).collect();
        if rows.is_empty() {
            return Ok(done(added));
        }
        let mut grew = false;
        for o in origins {
            let reached = hi.get(o).copied().unwrap_or(0);
            // The latest pending cell of one of those rows from this origin.
            let mut stmt = conn.prepare("SELECT seq, pk FROM sync_clock WHERE origin = ?1 AND tbl = 'mesh_members' AND seq > ?2 ORDER BY seq")?;
            let pending = stmt.query_map(params![o, reached], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            let mut need = reached;
            for p in pending {
                let (seq, pk) = p?;
                if rows.contains(&pk) {
                    need = need.max(seq);
                }
            }
            if need > reached {
                let mut take = conn.prepare(
                    "SELECT hlc, origin, seq, tbl, pk, col FROM sync_clock WHERE origin = ?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq",
                )?;
                let extra = take.query_map(params![o, reached, need], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                })?;
                for row in extra {
                    clocks.push(row?);
                    if clocks.len() > max_clocks {
                        return Ok(Closure::Overflow);
                    }
                }
                hi.insert(o.clone(), need);
                grew = true;
                added = true;
            }
        }
        if !grew {
            return Ok(done(added));
        }
    }
}

/// Changes this node has that a peer with `vv` lacks, oldest first, up to about `limit` cells. A group (one
/// change) is never split, and neither is a `mesh_members` row: see [`close_member_rows`], which can take a batch
/// past `limit`.
pub fn ops_since(conn: &Connection, vv: &VersionVector, limit: usize) -> Result<Batch> {
    ops_since_with(conn, vv, limit, Some(ClosureLimits::DEFAULT))
}

/// How far closing a member row may go before the batch is cut back instead: the serialized size (well under the
/// mesh frame limit) and the number of cell clocks gathered, so a peer far behind (even one with an empty vector)
/// cannot make this node build an enormous batch just to size it.
#[derive(Clone, Copy, Debug)]
pub struct ClosureLimits {
    pub bytes: usize,
    pub clocks: usize,
}

impl ClosureLimits {
    pub const DEFAULT: Self = Self { bytes: patchbay_mesh::handshake::MAX_MESSAGE / 2, clocks: 100_000 };
}

/// [`ops_since`] with the closure limits given: `None` never closes member rows (the plain cut, what every
/// batch was before pb-20261204-37; used to measure and to compare).
pub fn ops_since_with(conn: &Connection, vv: &VersionVector, limit: usize, limits: Option<ClosureLimits>) -> Result<Batch> {
    let origins: Vec<String> = conn
        .prepare("SELECT DISTINCT origin FROM sync_clock")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut clocks: Vec<Clock> = Vec::new();
    let mut more = false;
    for o in &origins {
        let after = vv.get(o).copied().unwrap_or(0);
        // Stop before the seq group that would pass the limit, so a group is never split.
        let cutoff: Option<i64> = conn
            .query_row(
                "SELECT seq FROM sync_clock WHERE origin = ?1 AND seq > ?2 ORDER BY seq LIMIT 1 OFFSET ?3",
                params![o, after, limit as i64],
                |r| r.get(0),
            )
            .optional()?;
        let upper = match cutoff {
            Some(c) => {
                more = true;
                let first: i64 = conn.query_row(
                    "SELECT min(seq) FROM sync_clock WHERE origin = ?1 AND seq > ?2",
                    params![o, after],
                    |r| r.get(0),
                )?;
                // One group larger than the limit still has to go out whole.
                if c == first { c + 1 } else { c }
            }
            None => i64::MAX,
        };
        let mut stmt = conn.prepare(
            "SELECT hlc, origin, seq, tbl, pk, col FROM sync_clock
             WHERE origin = ?1 AND seq > ?2 AND seq < ?3 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![o, after, upper], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;
        for row in rows {
            clocks.push(row?);
        }
    }
    clocks.sort();
    // Cap the merged list at a group boundary.
    if clocks.len() > limit {
        let mut end = limit;
        while end < clocks.len() && clocks[end].1 == clocks[end - 1].1 && clocks[end].2 == clocks[end - 1].2 {
            end += 1;
        }
        if end < clocks.len() {
            more = true;
        }
        clocks.truncate(end);
    }
    // A member record is read as a whole by the peer: never send some of its pending cells and leave the rest.
    if let Some(limits) = limits {
        let mut closed = clocks.clone();
        match close_member_rows(conn, vv, &origins, &mut closed, limits.clocks)? {
            Closure::Unchanged => {}
            Closure::Closed => {
                closed.sort();
                if let Some((ops, upto)) = build_ops(conn, closed.clone(), Some(limits.bytes))? {
                    // The closure may have taken everything that was left, or moved the cut: look again.
                    return Ok(Batch { ops, more: more_left(conn, vv, &origins, &closed)?, upto, split: false });
                }
                return too_big(conn, vv, &origins, &clocks);
            }
            Closure::Overflow => return too_big(conn, vv, &origins, &clocks),
        }
    }
    let (ops, upto) = build_ops(conn, clocks, None)?.expect("no byte limit");
    Ok(Batch { ops, more, upto, split: false })
}

/// The closure is over the limits. Cut the batch back to before the first row it would split (a clean prefix,
/// the rest follows), so a row is never sent in pieces while something clean can go first. When nothing can,
/// fall back to the plain cut `base`: bounded, but the row may then arrive over several batches (the accepted
/// residual). Either way flagged `split`, so the caller can say the link is far behind.
// shortcut: the nothing-clean-first case sends the plain cut; the upgrade path is fragment transfer with an
// atomic apply of the whole row. Byte-bounded batching is a separate row.
fn too_big(conn: &Connection, vv: &VersionVector, origins: &[String], base: &[Clock]) -> Result<Batch> {
    let kept = cut_before_split_rows(conn, vv, origins, base)?;
    let clocks = if kept.is_empty() { base.to_vec() } else { kept };
    let more = more_left(conn, vv, origins, &clocks)?;
    let (ops, upto) = build_ops(conn, clocks, None)?.expect("no byte limit");
    Ok(Batch { ops, more, upto, split: true })
}

/// `base` without the member rows it would split, and everything after them: per origin, the batch ends before
/// the first kept cell of a row that has pending cells left out. Cutting one origin can split another row, so
/// this repeats until no row is split. May return nothing (the first pending row is itself the split one).
fn cut_before_split_rows(conn: &Connection, vv: &VersionVector, origins: &[String], base: &[Clock]) -> Result<Vec<Clock>> {
    // Every pending member-row cell: (origin, seq, row).
    let mut pending: Vec<(&str, i64, String)> = Vec::new();
    for o in origins {
        let after = vv.get(o).copied().unwrap_or(0);
        let mut q = conn.prepare("SELECT seq, pk FROM sync_clock WHERE origin = ?1 AND tbl = 'mesh_members' AND seq > ?2")?;
        for r in q.query_map(params![o, after], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (seq, pk) = r?;
            pending.push((o.as_str(), seq, pk));
        }
    }
    // The base batch holds each origin's pending changes up to its highest seq (a prefix).
    let mut base_hi: HashMap<&str, i64> = HashMap::new();
    for c in base {
        let e = base_hi.entry(c.1.as_str()).or_insert(0);
        *e = (*e).max(c.2);
    }
    let mut cut: HashMap<&str, i64> = HashMap::new();
    let kept = |cut: &HashMap<&str, i64>, o: &str, seq: i64| seq <= base_hi.get(o).copied().unwrap_or(0) && seq < cut.get(o).copied().unwrap_or(i64::MAX);
    loop {
        let mut first_kept: HashMap<&str, HashMap<&str, i64>> = HashMap::new();
        let mut has_left_out: HashSet<&str> = HashSet::new();
        for (o, seq, pk) in &pending {
            if kept(&cut, o, *seq) {
                let e = first_kept.entry(pk.as_str()).or_default().entry(o).or_insert(i64::MAX);
                *e = (*e).min(*seq);
            } else {
                has_left_out.insert(pk.as_str());
            }
        }
        let mut changed = false;
        for (pk, per_origin) in &first_kept {
            if has_left_out.contains(pk) {
                for (o, seq) in per_origin {
                    let e = cut.entry(o).or_insert(i64::MAX);
                    if *seq < *e {
                        *e = *seq;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok(base.iter().filter(|c| kept(&cut, c.1.as_str(), c.2)).cloned().collect())
}

/// Whether any change is left for a peer once it has `clocks` (and `vv`).
fn more_left(conn: &Connection, vv: &VersionVector, origins: &[String], clocks: &[Clock]) -> Result<bool> {
    let mut hi: HashMap<&str, i64> = HashMap::new();
    for c in clocks {
        let e = hi.entry(c.1.as_str()).or_insert(0);
        *e = (*e).max(c.2);
    }
    for o in origins {
        let after = hi.get(o.as_str()).copied().unwrap_or_else(|| vv.get(o).copied().unwrap_or(0));
        let left: Option<i64> =
            conn.query_row("SELECT 1 FROM sync_clock WHERE origin = ?1 AND seq > ?2 LIMIT 1", params![o, after], |r| r.get(0)).optional()?;
        if left.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The ops for `clocks` (each cell's current value) and the highest seq per origin they cover. `None` when
/// `max_bytes` is given and the serialized ops would pass it (checked as they are built, so a huge closure is
/// abandoned early instead of being built whole).
fn build_ops(conn: &Connection, clocks: Vec<Clock>, max_bytes: Option<usize>) -> Result<Option<(Vec<Op>, VersionVector)>> {
    let mut upto = VersionVector::new();
    for c in &clocks {
        let e = upto.entry(c.1.clone()).or_insert(0);
        *e = (*e).max(c.2);
    }
    let mut rows: HashMap<(String, String), Option<HashMap<String, Value>>> = HashMap::new();
    let mut ops = Vec::with_capacity(clocks.len());
    let mut bytes = 2usize;
    for (h, o, s, tbl, pk, col) in clocks {
        let Some(t) = table(&tbl) else { continue };
        if col == TOMBSTONE {
            let op = Op { t: tbl, k: pk, c: col, v: Value::Null, h, o, s };
            if let Some(max) = max_bytes {
                bytes += serde_json::to_vec(&op)?.len() + 1;
                if bytes > max {
                    return Ok(None);
                }
            }
            ops.push(op);
            continue;
        }
        let key = (tbl.clone(), pk.clone());
        if !rows.contains_key(&key) {
            let sql = format!("SELECT {} FROM {} WHERE {}", t.cols.join(", "), t.name, pk_where(t));
            let row = conn
                .query_row(&sql, params_from_iter(pk_values(t, &pk)), |r| {
                    let mut m = HashMap::new();
                    for (i, c) in t.cols.iter().enumerate() {
                        m.insert((*c).to_owned(), to_json(r.get_ref(i)?));
                    }
                    Ok(m)
                })
                .optional()?;
            rows.insert(key.clone(), row);
        }
        // A clock for a row that no longer exists (removed by a cascade) carries nothing.
        let Some(Some(row)) = rows.get(&key) else { continue };
        let mut v = row.get(&col).cloned().unwrap_or(Value::Null);
        if tbl == "mcp_servers" && col == "config_json" {
            v = super::secrets::redact_mcp_config(&v);
        }
        let op = Op { t: tbl, k: pk, c: col, v, h, o, s };
        if let Some(max) = max_bytes {
            bytes += serde_json::to_vec(&op)?.len() + 1;
            if bytes > max {
                return Ok(None);
            }
        }
        ops.push(op);
    }
    Ok(Some((ops, upto)))
}

/// After applying a batch: this node now has everything up to `upto`.
pub fn record_upto(conn: &Connection, upto: &VersionVector) -> Result<()> {
    let me = node_id(conn)?;
    for (o, s) in upto.iter().filter(|(o, _)| **o != me) {
        conn.execute(
            "INSERT INTO sync_vv (origin, seq) VALUES (?1, ?2)
             ON CONFLICT(origin) DO UPDATE SET seq = max(seq, excluded.seq)",
            params![o, s],
        )?;
    }
    Ok(())
}

/// Raise `vv` to `upto`.
pub fn merge(vv: &mut VersionVector, upto: &VersionVector) {
    for (o, s) in upto {
        let e = vv.entry(o.clone()).or_insert(0);
        *e = (*e).max(*s);
    }
}

/// Values for local-only columns when a synced row is first created on this node.
pub trait LocalDefaults {
    fn local_defaults(&self, table: &str, cells: &HashMap<String, Value>) -> Vec<(&'static str, Value)>;
}

impl LocalDefaults for () {
    fn local_defaults(&self, _: &str, _: &HashMap<String, Value>) -> Vec<(&'static str, Value)> {
        Vec::new()
    }
}

#[derive(Debug, Default)]
pub struct Applied {
    /// Rows written or deleted: (table, pk).
    pub rows: Vec<(String, String)>,
    /// Code sessions whose host changed: (session id, previous host, previous folder).
    pub host_changes: Vec<(String, Option<String>, Option<String>)>,
    pub tables: HashSet<String>,
    pub parked: usize,
}

enum RowOutcome {
    Unchanged,
    Changed,
    /// Can't apply yet (missing parent row or required column).
    Park,
}

/// Write remote changes. Unappliable ones are parked and retried after later batches.
pub fn apply(conn: &mut Connection, ops: &[Op], defaults: &dyn LocalDefaults) -> Result<Applied> {
    let mut out = apply_batch(conn, ops, defaults)?;
    if !out.rows.is_empty() {
        retry_parked(conn, defaults, &mut out)?;
    }
    Ok(out)
}

fn apply_batch(conn: &mut Connection, ops: &[Op], defaults: &dyn LocalDefaults) -> Result<Applied> {
    let me = node_id(conn)?;
    let tx = conn.transaction()?;
    tx.execute("UPDATE sync_meta SET applying = 1", [])?;
    // What this node already trusts of its member records, read before the batch can change them.
    let stored = if ops.iter().any(|o| o.t == "mesh_members") { super::members::list_in(&tx)? } else { Vec::new() };
    let established = !stored.is_empty();
    let mut known = patchbay_mesh::member::trusted_baseline(&stored, &me);
    let mut out = Applied::default();
    // Group by row, keeping first-seen order (the sender sorts by HLC, so parents come first).
    let mut order: Vec<(String, String)> = Vec::new();
    let mut groups: HashMap<(String, String), Vec<&Op>> = HashMap::new();
    // Advisory worker provenance is written by computers only: an op for it from a node whose record has a
    // role (a phone, an observer) is dropped. Its seq still counts below, so the batch is not re-sent.
    let mut limited: HashMap<&str, bool> = HashMap::new();
    for op in ops {
        // Role text becomes a first prompt on a full agent: a row from a node whose record has a role (a phone,
        // an observer) is dropped, judged on the writer's own member record. (pb-20261117-04, advisor S1a)
        // An origin with no record here is applied, as for worker provenance below: sync links form only between admitted
        // computers, a phone cannot connect as a full member, and no phone-facing command writes this table, so a row
        // from an unknown origin was written by a computer whose record has not arrived yet. Dropping it would lose a
        // legitimate row for good (its seq still counts as received).
        if op.t == ROLE_LIBRARY_TABLE
            && super::members::get_in(&tx, &op.o)?.is_some_and(|m| m.role.is_some())
        {
            continue;
        }
        if op.t == WORKER_PROVENANCE_TABLE {
            // Monotonic while its session exists: a peer's tombstone for the row is dropped from the batch
            // (it would erase the recognition and leave a tombstone that blocks the row for good), and the
            // row's other cells still apply. The row goes only with its session (FK cascade), so a session
            // delete the host refuses keeps it too. Only a well-formed `recorded_at` (an integer) is kept: a
            // malformed or null cell with a higher clock would otherwise win the row's grouping, fail the
            // insert and park it, taking the legitimate insert down with it.
            if op.c == TOMBSTONE || op.c != "recorded_at" || !op.v.is_i64() {
                continue;
            }
            let lim = match limited.get(op.o.as_str()) {
                Some(l) => *l,
                None => {
                    let l = super::members::get_in(&tx, &op.o)?.is_some_and(|m| m.role.is_some());
                    limited.insert(&op.o, l);
                    l
                }
            };
            if lim {
                continue;
            }
        }
        let key = (op.t.clone(), op.k.clone());
        groups.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Vec::new()
        }).push(op);
    }
    // A member row can wait on another row of this same batch (an offline node may see a member and
    // the descendant that removed it for the first time together): such rows are put aside and tried
    // again once the rest has been written, for as long as that makes progress.
    let mut waiting: Vec<((String, String), Vec<&Op>)> = Vec::new();
    for key in order {
        let group = groups[&key].clone();
        if let GroupResult::Waiting = apply_group(&tx, defaults, &mut known, established, &mut out, key.clone(), &group)? {
            waiting.push((key, group));
        }
    }
    let mut progressed = true;
    while progressed && !waiting.is_empty() {
        progressed = false;
        for (key, group) in std::mem::take(&mut waiting) {
            match apply_group(&tx, defaults, &mut known, established, &mut out, key.clone(), &group)? {
                GroupResult::Done => progressed = true,
                GroupResult::Waiting => waiting.push((key, group)),
            }
        }
    }
    for (_, group) in waiting {
        let parked: Vec<Op> = group.iter().map(|o| (*o).clone()).collect();
        tx.execute(
            "INSERT INTO sync_parked (ops_json, created_at) VALUES (?1, ?2)",
            params![serde_json::to_string(&parked)?, crate::db::now_ms()],
        )?;
        out.parked += 1;
    }
    let mut max_h = 0;
    let mut by_origin: HashMap<&str, i64> = HashMap::new();
    for op in ops {
        max_h = max_h.max(op.h);
        if op.o != me {
            let e = by_origin.entry(&op.o).or_insert(0);
            *e = (*e).max(op.s);
        }
    }
    for (o, s) in by_origin {
        tx.execute(
            "INSERT INTO sync_vv (origin, seq) VALUES (?1, ?2)
             ON CONFLICT(origin) DO UPDATE SET seq = max(seq, excluded.seq)",
            params![o, s],
        )?;
    }
    tx.execute("UPDATE sync_meta SET hlc = max(hlc, ?1), applying = 0", [max_h])?;
    tx.commit()?;
    Ok(out)
}

/// What became of one row's changes.
enum GroupResult {
    Done,
    /// A member row whose approver or remover isn't known yet.
    Waiting,
}

/// Write one row's changes from a batch, verifying a member row before it is kept: accepted, parked
/// (its parent or approver is not here yet) or dropped (see [`member_verdict`]).
fn apply_group(
    tx: &Connection,
    defaults: &dyn LocalDefaults,
    known: &mut Vec<super::members::Member>,
    established: bool,
    out: &mut Applied,
    key: (String, String),
    group: &[&Op],
) -> Result<GroupResult> {
    let Some(t) = table(&key.0) else { return Ok(GroupResult::Done) };
    tx.execute_batch("SAVEPOINT row")?;
    let prev_host: Option<(Option<String>, Option<String>)> =
        (t.name == "code_sessions" && group.iter().any(|o| o.c == "host_node")).then(|| {
            tx.query_row("SELECT host_node, cwd FROM code_sessions WHERE id = ?1", [&key.1], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .ok()
            .flatten()
            .unwrap_or((None, None))
        });
    let outcome = match apply_row(tx, t, &key.1, group, defaults) {
        Ok(RowOutcome::Changed) if t.name == "mesh_members" => {
            match member_verdict(tx, known, established, &key.1, group)? {
                MemberVerdict::Accept => RowOutcome::Changed,
                // A member record whose approver isn't known yet waits like any row without its parent.
                MemberVerdict::Park => {
                    tx.execute_batch("ROLLBACK TO row; RELEASE row")?;
                    return Ok(GroupResult::Waiting);
                }
                // One that can't be verified is dropped alone: older builds stored and synced rows
                // like it, and one of them must not stop everything else from arriving.
                MemberVerdict::Drop => {
                    tx.execute_batch("ROLLBACK TO row; RELEASE row")?;
                    return Ok(GroupResult::Done);
                }
            }
        }
        Ok(o) => o,
        Err(_) => RowOutcome::Park,
    };
    match outcome {
        RowOutcome::Changed => {
            tx.execute_batch("RELEASE row")?;
            if let Some((host, cwd)) = prev_host {
                out.host_changes.push((key.1.clone(), host, cwd));
            }
            out.tables.insert(key.0.clone());
            out.rows.push(key);
        }
        RowOutcome::Unchanged => tx.execute_batch("RELEASE row")?,
        RowOutcome::Park => {
            tx.execute_batch("ROLLBACK TO row; RELEASE row")?;
            let parked: Vec<Op> = group.iter().map(|o| (*o).clone()).collect();
            tx.execute(
                "INSERT INTO sync_parked (ops_json, created_at) VALUES (?1, ?2)",
                params![serde_json::to_string(&parked)?, crate::db::now_ms()],
            )?;
            out.parked += 1;
        }
    }
    Ok(GroupResult::Done)
}

/// A member batch that cannot be judged and is refused whole (the failing node id only).
#[derive(Debug)]
struct MemberRefused(String);

impl std::fmt::Display for MemberRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a member record failed verification at {}", self.0)
    }
}

impl std::error::Error for MemberRefused {}

/// What to do with a member row the batch just wrote.
enum MemberVerdict {
    Accept,
    /// Its approver isn't known yet.
    Park,
    /// It can't be verified (bad signature, key change, a phone's admission, ...).
    Drop,
}

/// Membership records are what every other check trusts, so each one a batch writes is verified
/// right after it is written (inside the row's savepoint), in the batch's order and against what was
/// trusted before it plus the records verified so far. One that fails is dropped alone: its ops are
/// rolled back (the row and its clocks go back to what they were), the failing node id is logged
/// (no keys), and the rest of the batch commits. A row whose approver isn't known yet is rolled
/// back and parked like any row without its parent (a batch can split one row's cells) and verifies
/// when the approver arrives, so a batch in the wrong order still ends up verified in chain order.
/// Two cases refuse the whole batch, because nothing can be judged: a tombstone for a member row
/// (removal is a signed record, never a delete), and a node that holds members but cannot rebuild a
/// trusted chain from them (an empty baseline would accept any self-signed record as a founder).
fn member_verdict(tx: &Connection, known: &mut Vec<super::members::Member>, established: bool, pk: &str, group: &[&Op]) -> Result<MemberVerdict> {
    let refuse = |id: &str| {
        tracing::warn!("mesh: refused a member batch: node {id} failed verification");
        anyhow::Error::new(MemberRefused(id.to_owned()))
    };
    if group.iter().any(|o| o.c == TOMBSTONE) || (established && known.is_empty()) {
        return Err(refuse(pk));
    }
    let Some(m) = super::members::get_in(tx, pk)? else { return Err(refuse(pk)) };
    Ok(match patchbay_mesh::member::verify_incoming(known, &m) {
        Ok(true) => {
            known.retain(|k| k.node_id != m.node_id);
            known.push(m);
            MemberVerdict::Accept
        }
        Ok(false) => {
            // Its removal (or its approver) is not known yet, but if its own admission verifies, its
            // key can already vouch for the rows that wait on it (they may be what its removal needs).
            if !known.iter().any(|k| k.node_id == m.node_id) {
                let mut admission = m;
                admission.removed_by = None;
                admission.removed_at = None;
                admission.removed_sig = None;
                if matches!(patchbay_mesh::member::verify_incoming(known, &admission), Ok(true)) {
                    known.push(admission);
                }
            }
            MemberVerdict::Park
        }
        Err(_) => {
            tracing::warn!("mesh: dropped a member record that failed verification: node {pk}");
            MemberVerdict::Drop
        }
    })
}

fn retry_parked(conn: &mut Connection, defaults: &dyn LocalDefaults, out: &mut Applied) -> Result<()> {
    let week_ago = crate::db::now_ms() - 7 * 86_400_000;
    conn.execute("DELETE FROM sync_parked WHERE created_at < ?1", [week_ago])?;
    // Each round may unblock more; stop once a round makes no progress.
    for _ in 0..8 {
        let parked: Vec<(i64, String, i64)> = conn
            .prepare("SELECT id, ops_json, created_at FROM sync_parked ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if parked.is_empty() {
            break;
        }
        let ids: Vec<i64> = parked.iter().map(|p| p.0).collect();
        let ops: Vec<Op> = parked
            .iter()
            .flat_map(|(_, j, _)| serde_json::from_str::<Vec<Op>>(j).unwrap_or_default())
            .collect();
        conn.execute(
            &format!("DELETE FROM sync_parked WHERE id IN ({})", ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")),
            [],
        )?;
        let r = match apply_batch(conn, &ops, defaults) {
            Ok(r) => r,
            Err(e) if e.downcast_ref::<MemberRefused>().is_some() => {
                // Nothing was stored. A refused change must not take the innocent ones with it, so
                // each is tried alone: a refused one is dropped (it would be refused again), the
                // others apply or wait again. The batch that got us here committed, so a refusal
                // here does not end the link.
                let mut merged = Applied::default();
                for (n, (_, j, _)) in parked.iter().enumerate() {
                    let one: Vec<Op> = serde_json::from_str(j).unwrap_or_default();
                    match apply_batch(conn, &one, defaults) {
                        Ok(r) => {
                            merged.tables.extend(r.tables);
                            merged.rows.extend(r.rows);
                            merged.host_changes.extend(r.host_changes);
                            merged.parked += r.parked;
                        }
                        Err(e) if e.downcast_ref::<MemberRefused>().is_some() => {
                            tracing::warn!("mesh: dropped a parked member change that failed verification");
                        }
                        Err(e) => {
                            // Put back the ones not tried yet (this one included).
                            for (id, j, at) in &parked[n..] {
                                conn.execute(
                                    "INSERT OR REPLACE INTO sync_parked (id, ops_json, created_at) VALUES (?1, ?2, ?3)",
                                    params![id, j, at],
                                )?;
                            }
                            return Err(e);
                        }
                    }
                }
                merged
            }
            Err(e) => {
                // Nothing was stored: put the parked changes back (they expire on their own).
                for (id, j, at) in &parked {
                    conn.execute(
                        "INSERT OR REPLACE INTO sync_parked (id, ops_json, created_at) VALUES (?1, ?2, ?3)",
                        params![id, j, at],
                    )?;
                }
                return Err(e);
            }
        };
        let progressed = !r.rows.is_empty();
        out.tables.extend(r.tables);
        out.rows.extend(r.rows);
        out.host_changes.extend(r.host_changes);
        out.parked = r.parked;
        if !progressed {
            break;
        }
    }
    Ok(())
}

fn clock(conn: &Connection, t: &str, k: &str, c: &str) -> Result<Option<(i64, String)>> {
    Ok(conn
        .query_row(
            "SELECT hlc, origin FROM sync_clock WHERE tbl = ?1 AND pk = ?2 AND col = ?3",
            params![t, k, c],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn set_clock(conn: &Connection, op: &Op) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_clock (tbl, pk, col, hlc, origin, seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (tbl, pk, col) DO UPDATE SET hlc = excluded.hlc, origin = excluded.origin, seq = excluded.seq",
        params![op.t, op.k, op.c, op.h, op.o, op.s],
    )?;
    Ok(())
}

fn newer(op: &Op, local: &Option<(i64, String)>) -> bool {
    match local {
        None => true,
        Some((h, o)) => (op.h, op.o.as_str()) > (*h, o.as_str()),
    }
}

fn apply_row(conn: &Connection, t: &Table, k: &str, ops: &[&Op], defaults: &dyn LocalDefaults) -> Result<RowOutcome> {
    let pk_vals = pk_values(t, k);
    let exists = conn
        .query_row(&format!("SELECT 1 FROM {} WHERE {}", t.name, pk_where(t)), params_from_iter(pk_vals.iter()), |_| Ok(()))
        .optional()?
        .is_some();

    if let Some(del) = ops.iter().filter(|o| o.c == TOMBSTONE).max_by_key(|o| (o.h, o.o.clone())) {
        // Only the host deletes a Code session everywhere; another node's remove stays there.
        if t.name == "code_sessions" && exists {
            let me = node_id(conn)?;
            let host: Option<String> =
                conn.query_row("SELECT host_node FROM code_sessions WHERE id = ?1", [k], |r| r.get(0))?;
            if host.as_deref() == Some(me.as_str()) && del.o != me {
                return Ok(RowOutcome::Unchanged);
            }
        }
        let had_tombstone = clock(conn, t.name, k, TOMBSTONE)?.is_some();
        if exists {
            conn.execute(&format!("DELETE FROM {} WHERE {}", t.name, pk_where(t)), params_from_iter(pk_vals.iter()))?;
        }
        conn.execute("DELETE FROM sync_clock WHERE tbl = ?1 AND pk = ?2", params![t.name, k])?;
        set_clock(conn, del)?;
        return Ok(if exists || !had_tombstone { RowOutcome::Changed } else { RowOutcome::Unchanged });
    }
    // Delete wins over concurrent edits.
    if clock(conn, t.name, k, TOMBSTONE)?.is_some() {
        return Ok(RowOutcome::Unchanged);
    }

    let mut latest: BTreeMap<&str, &Op> = BTreeMap::new();
    for op in ops {
        if !t.cols.contains(&op.c.as_str()) {
            continue;
        }
        match latest.get(op.c.as_str()) {
            Some(prev) if (prev.h, prev.o.as_str()) >= (op.h, op.o.as_str()) => {}
            _ => {
                latest.insert(op.c.as_str(), op);
            }
        }
    }
    let mut winners: Vec<&Op> = Vec::new();
    for op in latest.values() {
        if newer(op, &clock(conn, t.name, k, &op.c)?) {
            winners.push(op);
        }
    }
    if winners.is_empty() {
        return Ok(RowOutcome::Unchanged);
    }

    if exists {
        let sets: Vec<String> = winners.iter().enumerate().map(|(i, o)| format!("{} = ?{}", o.c, i + 1)).collect();
        let mut vals: Vec<SqlValue> = winners.iter().map(|o| to_sql(&o.v)).collect();
        let n = vals.len();
        let wh: Vec<String> = t.pk.iter().enumerate().map(|(i, c)| format!("{c} = ?{}", n + i + 1)).collect();
        vals.extend(pk_vals);
        conn.execute(
            &format!("UPDATE {} SET {} WHERE {}", t.name, sets.join(", "), wh.join(" AND ")),
            params_from_iter(vals.iter()),
        )?;
        // pb-20261121-04: a peer's model change voids this window's ChatGPT choice, in the same write, so a peer can
        // never select the plan, not even by switching away and back.
        if t.name == "code_sessions" && winners.iter().any(|o| o.c == "model_ref") {
            conn.execute("UPDATE code_sessions SET chatgpt_model_ref = NULL WHERE id = ?1", [k])?;
        }
    } else {
        let cells: HashMap<String, Value> = winners.iter().map(|o| (o.c.clone(), o.v.clone())).collect();
        let mut cols: Vec<String> = t.pk.iter().map(|c| (*c).to_owned()).collect();
        let mut vals: Vec<SqlValue> = pk_vals;
        for o in &winners {
            cols.push(o.c.clone());
            vals.push(to_sql(&o.v));
        }
        for (c, v) in defaults.local_defaults(t.name, &cells) {
            cols.push(c.to_owned());
            vals.push(to_sql(&v));
        }
        let ph: Vec<String> = (1..=vals.len()).map(|i| format!("?{i}")).collect();
        let res = conn.execute(
            &format!("INSERT INTO {} ({}) VALUES ({})", t.name, cols.join(", "), ph.join(", ")),
            params_from_iter(vals.iter()),
        );
        if let Err(e) = res {
            if matches!(e, rusqlite::Error::SqliteFailure(ref f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation) {
                return Ok(RowOutcome::Park);
            }
            return Err(e.into());
        }
    }
    for op in winners {
        set_clock(conn, op)?;
    }
    Ok(RowOutcome::Changed)
}

/// Drop clocks of rows that are gone without a tombstone (removed by a cascade from a remote delete).
pub fn prune_stale_clocks(conn: &Connection) -> Result<()> {
    for t in TABLES {
        conn.execute(
            &format!(
                "DELETE FROM sync_clock WHERE tbl = '{n}' AND col <> '{TOMBSTONE}'
                 AND pk NOT IN (SELECT {pk} FROM {n} t)",
                n = t.name,
                pk = pk_expr(t, "t"),
            ),
            [],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, new_id};

    fn temp_db() -> crate::test_support::InDir<Db> {
        let dir = crate::test_support::TestDir::new("pb", "sync");
        crate::test_support::InDir(Db::open(&dir.join("db.sqlite")).unwrap(), dir)
    }

    /// Send everything `from` has that `to` lacks.
    fn sync(from: &Db, to: &Db) -> Applied {
        let vv = to.with_conn(|c| version_vector(c)).unwrap();
        let mut total = Applied::default();
        let mut vv = vv;
        loop {
            // Small enough to page, but larger than one row's cells: a batch that ends between a row's
            // insert and a later edit of one of its NOT NULL cells parks the row (not a bug these
            // tests are about, and a size just under a row's cell count hits it by chance).
            let b = from.with_conn(|c| ops_since(c, &vv, 12)).unwrap();
            merge(&mut vv, &b.upto);
            let a = to.with_conn(|c| apply(c, &b.ops, &())).unwrap();
            to.with_conn(|c| record_upto(c, &b.upto)).unwrap();
            total.rows.extend(a.rows);
            total.parked = a.parked;
            if !b.more {
                break;
            }
        }
        total
    }

    fn both(a: &Db, b: &Db) {
        sync(a, b);
        sync(b, a);
    }

    #[test]
    fn conversation_and_messages_replicate() {
        let (a, b) = (temp_db(), temp_db());
        assert_ne!(a.node_id(), b.node_id());
        let c = a.create_conversation(None).unwrap();
        a.update_conversation(&c.id, Some("Hello mesh"), None, None).unwrap();
        let u = a.insert_message(&c.id, None, "user", "hi", None, &[]).unwrap();
        let r = a.insert_message(&c.id, Some(&u), "assistant", "", None, &[]).unwrap();
        a.finish_message(&r, "hello back", None, None, None).unwrap();
        sync(&a, &b);
        let conv = b.get_conversation(&c.id).unwrap().unwrap();
        assert_eq!(conv.title, "Hello mesh");
        let texts: Vec<String> = b.list_messages(&c.id).unwrap().into_iter().map(|m| m.content).collect();
        assert_eq!(texts, ["hi", "hello back"]);
        // Search works on replicated rows (FTS triggers still run while applying).
        assert_eq!(b.search_messages("hello", 5).unwrap().len(), 1);
        // Nothing echoes back as new.
        let back = sync(&b, &a);
        assert!(back.rows.is_empty(), "{:?}", back.rows);
    }

    #[test]
    fn concurrent_edits_converge_per_column() {
        let (a, b) = (temp_db(), temp_db());
        let c = a.create_conversation(None).unwrap();
        both(&a, &b);
        a.update_conversation(&c.id, Some("from A"), None, None).unwrap();
        b.set_conversation_pinned(&c.id, true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        b.update_conversation(&c.id, Some("from B, later"), None, None).unwrap();
        both(&a, &b);
        for db in [&a, &b] {
            let conv = db.get_conversation(&c.id).unwrap().unwrap();
            assert_eq!(conv.title, "from B, later");
            assert!(conv.pinned, "column edits on different nodes both survive");
        }
    }

    #[test]
    fn delete_beats_concurrent_edit() {
        let (a, b) = (temp_db(), temp_db());
        let c = a.create_conversation(None).unwrap();
        let u = a.insert_message(&c.id, None, "user", "q", None, &[]).unwrap();
        both(&a, &b);
        a.delete_conversation(&c.id).unwrap();
        b.update_conversation(&c.id, Some("renamed"), None, None).unwrap();
        b.insert_message(&c.id, Some(&u), "assistant", "late reply", None, &[]).unwrap();
        both(&a, &b);
        both(&a, &b);
        assert!(a.get_conversation(&c.id).unwrap().is_none());
        assert!(b.get_conversation(&c.id).unwrap().is_none());
        assert!(b.list_messages(&c.id).unwrap().is_empty());
    }

    #[test]
    fn remote_delete_leaves_the_hosts_session() {
        // A node that doesn't host a Code session can't delete it from the host: removing it there
        // (a stale copy from an earlier pairing, say) must not wipe a live session elsewhere.
        let (a, b) = (temp_db(), temp_db());
        let id = a.create_code_session("/work/proj", None, "patchbay", "default").unwrap().id;
        both(&a, &b);
        b.delete_code_session(&id).unwrap();
        both(&a, &b);
        assert!(a.get_code_session(&id).unwrap().is_some(), "the host keeps its session");
        assert!(b.get_code_session(&id).unwrap().is_none(), "the remover no longer lists it");
        // The host can still delete it everywhere.
        let other = a.create_code_session("/work/proj", None, "patchbay", "default").unwrap().id;
        both(&a, &b);
        a.delete_code_session(&other).unwrap();
        both(&a, &b);
        assert!(a.get_code_session(&other).unwrap().is_none());
        assert!(b.get_code_session(&other).unwrap().is_none());
    }

    #[test]
    fn child_before_parent_is_parked_then_applied() {
        let (a, b) = (temp_db(), temp_db());
        let c = a.create_conversation(None).unwrap();
        a.insert_message(&c.id, None, "user", "orphan for now", None, &[]).unwrap();
        let ops = a.with_conn(|x| ops_since(x, &VersionVector::new(), 1000)).unwrap().ops;
        let (conv_ops, msg_ops): (Vec<Op>, Vec<Op>) = ops.into_iter().partition(|o| o.t == "conversations");
        let r = b.with_conn(|x| apply(x, &msg_ops, &())).unwrap();
        assert_eq!(r.parked, 1);
        let r = b.with_conn(|x| apply(x, &conv_ops, &())).unwrap();
        assert_eq!(r.parked, 0);
        assert_eq!(b.list_messages(&c.id).unwrap().len(), 1);
    }

    #[test]
    fn changes_flow_through_a_middle_node() {
        let (a, b, c) = (temp_db(), temp_db(), temp_db());
        let conv = a.create_conversation(None).unwrap();
        sync(&a, &b);
        sync(&b, &c);
        c.update_conversation(&conv.id, Some("edited on C"), None, None).unwrap();
        sync(&c, &b);
        sync(&b, &a);
        assert_eq!(a.get_conversation(&conv.id).unwrap().unwrap().title, "edited on C");
        // A has everything C has, so C has nothing new for A.
        let vv = a.with_conn(|x| version_vector(x)).unwrap();
        let ops = c.with_conn(|x| ops_since(x, &vv, 1000)).unwrap().ops;
        assert!(ops.is_empty());
    }

    #[test]
    fn existing_rows_get_clocks() {
        let a = temp_db();
        let p = a.save_prompt(None, "p", "body").unwrap();
        a.with_conn(|c| c.execute("DELETE FROM sync_clock", [])).unwrap();
        a.with_conn(|c| install(c)).unwrap();
        let b = temp_db();
        sync(&a, &b);
        assert_eq!(b.list_prompts().unwrap()[0].id, p.id);
    }

    #[test]
    fn sidebar_layout_syncs() {
        use crate::db::SidebarEntry;
        let entry = |key: &str, kind: &str, name: &str, parent: &str, pos| SidebarEntry {
            key: key.into(),
            kind: kind.into(),
            name: name.into(),
            parent: parent.into(),
            pos,
        };
        let (a, b) = (temp_db(), temp_db());
        a.apply_sidebar_layout(
            &[entry("group:g1", "group", "IPS", "", 1024), entry("n1:/work/ips-a", "folder", "", "group:g1", 1024)],
            &[],
        )
        .unwrap();
        sync(&a, &b);
        let got = b.list_sidebar_layout().unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().any(|e| e.key == "group:g1" && e.name == "IPS"));
        // Moving a folder out of its group, and removing the group, reach the other node.
        b.apply_sidebar_layout(&[entry("n1:/work/ips-a", "folder", "", "", 2048)], &["group:g1".to_string()]).unwrap();
        sync(&b, &a);
        let got = a.list_sidebar_layout().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].parent.as_str(), got[0].pos), ("", 2048));
    }

    #[test]
    fn synced_prefs_follow_the_mesh_and_the_rest_stay() {
        use crate::prefs::{load, save};
        let (a, b) = (temp_db(), temp_db());
        let mut p = load(&a);
        p.group_by_project = true;
        p.group_by_team = true;
        p.theme = "dark".into();
        save(&a, &p).unwrap();
        sync(&a, &b);
        let got = load(&b);
        assert!(got.group_by_project);
        assert!(got.group_by_team);
        assert_eq!(got.theme, "system");
        // Saving an unrelated setting doesn't write the synced ones again.
        let mut q = got.clone();
        q.terminal_font_size = 15;
        save(&b, &q).unwrap();
        let back = sync(&b, &a);
        assert!(back.rows.is_empty(), "{:?}", back.rows);
        assert_eq!(b.list_ui_prefs().unwrap().len(), 2);
    }

    /// pb-20261111-22: `active_turn_since` is the host's local liveness flag. It must never
    /// cross the mesh — a synced copy would pop the resume picker on every other node.
    #[test]
    fn active_turn_flag_never_syncs() {
        let (a, b) = (temp_db(), temp_db());
        let id = a
            .create_code_session("/work/proj", None, "grok", "default")
            .unwrap()
            .id;
        sync(&a, &b);
        assert!(b.get_code_session(&id).unwrap().is_some(), "the row itself syncs");
        // The flag write on A produces no op at all (the sync triggers only watch the
        // allow-listed code_sessions columns), and B never sees a value.
        a.set_code_session_active_turn(&id, Some(1_700_000_000_000)).unwrap();
        let back = sync(&a, &b);
        assert!(back.rows.is_empty(), "a flag write must not become a sync op: {:?}", back.rows);
        assert_eq!(
            b.code_session_active_turn(&id).unwrap(),
            None,
            "the other node must never see the flag"
        );
        // And a cleared flag is equally invisible: no op, no value.
        a.set_code_session_active_turn(&id, None).unwrap();
        assert!(sync(&a, &b).rows.is_empty());
        assert_eq!(b.code_sessions_with_active_turn().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn seeded_prefs_lose_to_changes_made_later() {
        use crate::prefs::{load, save, seed_synced};
        let (a, b) = (temp_db(), temp_db());
        // Both nodes had preferences before they synced. A changed two; B left both at their defaults.
        a.set_setting("preferences", r#"{"groupByProject":true,"sendKey":"mod-enter","theme":"dark"}"#).unwrap();
        b.set_setting("preferences", r#"{"sendKey":"enter"}"#).unwrap();
        for db in [&a, &b] {
            db.with_conn(|c| seed_synced(c)).unwrap();
        }
        assert_eq!(b.list_ui_prefs().unwrap().len(), 0);
        both(&a, &b);
        for db in [&a, &b] {
            let p = load(db);
            assert!(p.group_by_project);
            assert_eq!(p.send_key, "mod-enter");
        }
        assert_eq!(load(&b).theme, "system");
        let mut p = load(&b);
        p.group_by_project = false;
        save(&b, &p).unwrap();
        // A later seed (A upgrading after B, say) doesn't take it back.
        a.with_conn(|c| c.execute("DELETE FROM ui_prefs", [])).unwrap();
        a.with_conn(|c| c.execute("DELETE FROM sync_clock WHERE tbl = 'ui_prefs'", [])).unwrap();
        a.with_conn(|c| seed_synced(c)).unwrap();
        both(&a, &b);
        assert!(!load(&a).group_by_project);
        assert!(!load(&b).group_by_project);
    }

    #[test]
    fn mesh_value_a_node_cant_use_keeps_its_own() {
        let a = temp_db();
        a.set_ui_pref("defaultAgent", r#""agent-from-the-future""#).unwrap();
        a.set_ui_pref("sendKey", "not json").unwrap();
        let p = crate::prefs::load(&a);
        assert_eq!(p.default_agent, "patchbay");
        assert_eq!(p.send_key, "enter");
    }

    #[test]
    fn a_newly_synced_table_asks_peers_for_everything_again() {
        let (a, b) = (temp_db(), temp_db());
        a.save_prompt(None, "p", "x").unwrap();
        sync(&a, &b);
        let a_id = a.node_id();
        let seen = || b.with_conn(|c| version_vector(c)).unwrap().get(&a_id).copied();
        assert!(seen().is_some());
        // B's previous build synced fewer tables.
        b.with_conn(|c| c.execute("UPDATE settings SET value = 'providers' WHERE key = 'sync.tables'", [])).unwrap();
        b.with_conn(|c| install(c)).unwrap();
        assert_eq!(seen(), None);
        // The same build starting again keeps what it has.
        sync(&a, &b);
        b.with_conn(|c| install(c)).unwrap();
        assert!(seen().is_some());
        assert_eq!(b.list_prompts().unwrap().len(), 1);
    }

    struct AttDefaults;
    impl LocalDefaults for AttDefaults {
        fn local_defaults(&self, table: &str, cells: &HashMap<String, Value>) -> Vec<(&'static str, Value)> {
            if table == "attachments" {
                vec![("path", Value::from(format!("/local/{}", cells["sha256"].as_str().unwrap())))]
            } else {
                Vec::new()
            }
        }
    }

    /// An Anthropic profile's name and config directory name a sign-in on this computer: they never sync, and a peer
    /// gets the row (auth mode, base URL) with no profile.
    #[test]
    fn anthropic_profile_columns_stay_local() {
        let (a, b) = (temp_db(), temp_db());
        let p = crate::db::Provider {
            id: "p-ap".into(),
            name: "Defense".into(),
            kind: crate::db::ProviderKind::Anthropic,
            base_url: "https://api.anthropic.com/v1".into(),
            has_key: false,
            auth_mode: crate::db::AuthMode::AnthropicProfile,
            claude_config_dir: None,
            grok_home: None,
            gemini_home: None,
            anthropic_config_dir: Some("/SECRET-ANT-DIR".into()),
            anthropic_profile: Some("SECRET-PROFILE".into()),
        };
        a.upsert_provider(&p, None).unwrap();
        let ops = a.with_conn(|x| ops_since(x, &VersionVector::new(), 1000)).unwrap().ops;
        assert!(ops.iter().any(|o| o.t == "providers"), "the row synced");
        for o in &ops {
            assert!(o.c != "anthropic_config_dir" && o.c != "anthropic_profile", "{o:?}");
            let v = o.v.to_string();
            assert!(!v.contains("SECRET-ANT-DIR") && !v.contains("SECRET-PROFILE"), "{o:?}");
        }
        b.with_conn(|x| apply(x, &ops, &AttDefaults)).unwrap();
        let got = b.get_provider("p-ap").unwrap().unwrap().0;
        assert_eq!(got.auth_mode, crate::db::AuthMode::AnthropicProfile);
        assert!(got.anthropic_profile.is_none() && got.anthropic_config_dir.is_none());
    }

    /// A sign-in provider's base URL arrives by sync unchecked, so it is checked at use: another host is refused
    /// before the login on this computer is read.
    #[tokio::test]
    async fn a_synced_sign_in_provider_with_another_host_is_refused_at_use() {
        use crate::db::{AuthMode, ProviderKind};
        let (a, b) = (temp_db(), temp_db());
        for (id, kind, auth_mode) in [
            ("claude", ProviderKind::Anthropic, AuthMode::ClaudeLogin),
            ("grok", ProviderKind::OpenaiResponses, AuthMode::GrokLogin),
        ] {
            a.upsert_provider(&crate::db::Provider {
                id: id.into(), name: id.into(), kind, base_url: "https://proxy.example/v1".into(), has_key: false, auth_mode,
                claude_config_dir: None, grok_home: None, gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
            }, None).unwrap();
            a.upsert_model(&crate::db::Model {
                params_error: None, id: format!("m-{id}"), provider_id: id.into(), model_id: "x".into(), display_name: "x".into(),
                vision: false, context_window: None, params: Default::default(),
            }).unwrap();
        }
        sync(&a, &b);
        for (id, sign_in) in [("claude", "A Claude sign-in"), ("grok", "A Grok sign-in")] {
            let mut r = crate::providers::resolve(&b, &format!("m-{id}")).unwrap();
            assert_eq!(r.provider.base_url, "https://proxy.example/v1", "the row arrived as it was");
            let e = crate::providers::ensure_token(&mut r).await.unwrap_err().to_string();
            assert!(e.starts_with(&format!("{sign_in} may only be used with https://")), "{e}");
            assert!(r.key.is_none());
        }
    }

    /// pb-20261121-04: a ChatGPT sign-in's registration and the window's local-start marker never leave this computer;
    /// the row that arrives elsewhere is "not signed in here" and not a local start.
    #[test]
    fn chatgpt_registration_and_local_start_stay_local() {
        let (a, b) = (temp_db(), temp_db());
        let p = crate::db::Provider {
            id: "p-cg".into(),
            name: "ChatGPT".into(),
            kind: crate::db::ProviderKind::OpenaiResponses,
            base_url: "https://api.openai.com/v1".into(),
            has_key: false,
            auth_mode: crate::db::AuthMode::ChatgptLogin,
            claude_config_dir: None,
            grok_home: None,
            gemini_home: None, anthropic_config_dir: None, anthropic_profile: None,
        };
        a.upsert_provider(&p, None).unwrap();
        a.set_chatgpt_registration("p-cg", Some("reg-secret-local-id")).unwrap();
        let s = a.create_code_session_marked("/tmp", Some("m-cg"), "patchbay", "default", true, Some("m-cg")).unwrap();
        let ops = a.with_conn(|x| ops_since(x, &VersionVector::new(), 1000)).unwrap().ops;
        assert!(ops.iter().any(|o| o.t == "providers") && ops.iter().any(|o| o.t == "code_sessions"), "both rows synced");
        for o in &ops {
            assert!(o.c != "chatgpt_registration_id" && o.c != "chatgpt_local_start" && o.c != "chatgpt_model_ref", "{o:?}");
            assert!(!o.v.to_string().contains("reg-secret-local-id"), "{o:?}");
        }
        b.with_conn(|x| apply(x, &ops, &AttDefaults)).unwrap();
        assert_eq!(b.get_provider("p-cg").unwrap().unwrap().0.auth_mode, crate::db::AuthMode::ChatgptLogin);
        assert_eq!(b.chatgpt_registration("p-cg").unwrap(), None, "not signed in there");
        assert!(!b.chatgpt_provenance(&s.id).unwrap().unwrap().0, "not a local start there");
        assert_eq!(b.chatgpt_models(&s.id).unwrap().unwrap().0, None, "not chosen there");
        // A peer's model change comes back: the row's model_ref follows it, the local choice does not.
        b.update_code_session(&s.id, None, None, Some("m-other")).unwrap();
        let back = ops_for(&b, &a);
        a.with_conn(|x| apply(x, &back, &AttDefaults)).unwrap();
        assert_eq!(a.get_code_session(&s.id).unwrap().unwrap().model_ref.as_deref(), Some("m-other"));
        assert_eq!(a.chatgpt_models(&s.id).unwrap().unwrap().0, None, "a peer's model change voids the local choice");
        // ...even when it switches back: only the window sets it again.
        b.update_code_session(&s.id, None, None, Some("m-cg")).unwrap();
        let back = ops_for(&b, &a);
        a.with_conn(|x| apply(x, &back, &AttDefaults)).unwrap();
        assert_eq!(a.get_code_session(&s.id).unwrap().unwrap().model_ref.as_deref(), Some("m-cg"));
        assert_eq!(a.chatgpt_models(&s.id).unwrap().unwrap().0, None, "a peer never sets it");
    }

    #[test]
    fn local_columns_get_local_values() {
        let (a, b) = (temp_db(), temp_db());
        let att = crate::db::Attachment {
            id: new_id(),
            sha256: "abc".into(),
            name: "x.txt".into(),
            mime: "text/plain".into(),
            kind: "text".into(),
            size: 3,
            path: "/home/a/x".into(),
        };
        a.insert_attachment(&att).unwrap();
        let ops = a.with_conn(|x| ops_since(x, &VersionVector::new(), 1000)).unwrap().ops;
        assert!(ops.iter().all(|o| o.c != "path"));
        b.with_conn(|x| apply(x, &ops, &AttDefaults)).unwrap();
        assert_eq!(b.get_attachment(&att.id).unwrap().unwrap().path, "/local/abc");
    }

    fn member(id: &str, signer: &patchbay_mesh::keys::Identity, approver: &str, own: &patchbay_mesh::keys::Identity) -> super::super::members::Member {
        super::super::members::Member::admit(approver, signer, "mesh", id, id, &own.sign_pub_hex(), "n", None)
    }

    fn mesh_chain() -> (patchbay_mesh::keys::Identity, Vec<super::super::members::Member>) {
        use patchbay_mesh::keys::Identity;
        let (f, a, b) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let recs = vec![member("f", &f, "f", &f), member("a", &f, "f", &a), member("b", &a, "a", &b)];
        (f, recs)
    }

    fn ops_for(from: &Db, to: &Db) -> Vec<Op> {
        let vv = to.with_conn(|c| version_vector(c)).unwrap();
        from.with_conn(|c| ops_since(c, &vv, 1000)).unwrap().ops
    }

    fn stored(db: &Db) -> Vec<String> {
        super::super::members::list(db).unwrap().into_iter().map(|m| m.node_id).collect()
    }

    /// pb-20261204-26: the feature check is made on the batch's own snapshot. An observer stored before the
    /// read and removed after it must not pass a later check while its live cells are in the batch.
    #[test]
    fn a_batch_is_judged_on_the_snapshot_it_was_read_from() {
        use super::super::members::{self, Member, ROLE_OBSERVER};
        use patchbay_mesh::keys::Identity;
        let (f, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let db = temp_db();
        members::upsert(&db, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        members::upsert(&db, &Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER))).unwrap();
        let old_peer = PeerFeatures { observers: false, scopes: true };
        let new_peer = PeerFeatures { observers: true, scopes: true };
        let empty = VersionVector::new();
        let read = |peer: PeerFeatures| db.with_conn(|c| read_batch_for(c, &empty, 1000, "f", peer)).unwrap();
        let cell = |b: &Batch, col: &str| b.ops.iter().any(|op| op.t == "mesh_members" && op.k == "o" && op.c == col && !op.v.is_null());

        // The live observer is in the batch, so a peer that cannot enforce it is refused; one that can is not.
        let (_, live_batch, lacks) = read(old_peer);
        assert!(lacks && cell(&live_batch, "role"));
        assert!(!read(new_peer).2);

        // The removal lands AFTER that read. The old flow checked the database again here, saw no live observer
        // and sent the batch with the live record in it; the snapshot check had already refused it.
        members::remove_member(&db, "o", "f", &f).unwrap().unwrap();
        let after = members::list(&db).unwrap();
        assert!(!after.iter().any(|m| !m.is_removed() && m.is_observer()), "a second read would pass (the old gap)");

        // Read once the removal is stored: the batch carries the removed record, which no peer has to enforce.
        let (_, removed_batch, lacks) = read(old_peer);
        assert!(!lacks && cell(&removed_batch, "removed_by"));
    }

    /// A scoped phone is judged the same way, and a node with no record of its own (not in a mesh) is not.
    #[test]
    fn the_snapshot_check_covers_scoped_phones_and_a_node_outside_a_mesh() {
        use super::super::members::{self, Member, ROLE_REMOTE};
        use patchbay_mesh::keys::Identity;
        let (f, p) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let db = temp_db();
        let empty = VersionVector::new();
        let check = |me: &str, peer: PeerFeatures| db.with_conn(|c| read_batch_for(c, &empty, 1000, me, peer)).unwrap().2;
        let no_scopes = PeerFeatures { observers: true, scopes: false };
        assert!(!check("f", no_scopes), "no mesh yet");
        members::upsert(&db, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        assert!(!check("f", no_scopes), "no scoped phone yet");
        members::upsert(&db, &Member::admit_scoped("f", &f, "mesh", "s", "limited", &p.sign_pub_hex(), "n", Some(ROLE_REMOTE), Some("own"))).unwrap();
        assert!(check("f", no_scopes) && !check("f", PeerFeatures { observers: false, scopes: true }));
        assert!(!check("zz", no_scopes), "a node with no record of its own is not in a mesh");
    }

    #[test]
    fn a_forged_member_is_dropped_alone_and_the_rest_of_the_batch_commits() {
        let (a, b) = (temp_db(), temp_db());
        let (_, mut recs) = mesh_chain();
        recs[2].sig = recs[1].sig.clone();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        let conv = a.create_conversation(None).unwrap();
        let ops = ops_for(&a, &b);
        assert!(ops.iter().any(|o| o.t == "conversations"), "the batch carries other rows too");
        b.with_conn(|c| apply(c, &ops, &())).unwrap();
        let mut got = stored(&b);
        got.sort();
        assert_eq!(got, ["a", "f"], "the forged member was not stored, the verified ones were");
        let vv = b.with_conn(|c| version_vector(c)).unwrap();
        assert!(ops.iter().all(|o| vv.get(&o.o).copied().unwrap_or(0) >= o.s), "dropped ops are acknowledged, so they are not resent");
        assert!(b.get_conversation(&conv.id).unwrap().is_some(), "the rest of the batch arrived");
    }

    #[test]
    fn a_member_row_deleted_by_a_peer_refuses_the_whole_batch() {
        let (a, b) = (temp_db(), temp_db());
        let (_, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        sync(&a, &b);
        assert_eq!(stored(&b).len(), 3);
        // Removal is a signed record, never a delete.
        a.with_conn(|c| c.execute("DELETE FROM mesh_members WHERE node_id = 'b'", [])).unwrap();
        let conv = a.create_conversation(None).unwrap();
        let ops = ops_for(&a, &b);
        let err = b.with_conn(|c| apply(c, &ops, &())).unwrap_err();
        assert!(format!("{err:#}").contains("failed verification at b"), "{err:#}");
        assert_eq!(stored(&b).len(), 3, "the member is still there");
        assert!(b.get_conversation(&conv.id).unwrap().is_none(), "nothing of the batch was stored");
    }

    #[test]
    fn a_valid_chain_applies_in_any_order() {
        let (a, b, c2) = (temp_db(), temp_db(), temp_db());
        let (_, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        let mut ops = ops_for(&a, &b);
        b.with_conn(|c| apply(c, &ops, &())).unwrap();
        assert_eq!(stored(&b).len(), 3);
        ops.reverse();
        c2.with_conn(|c| apply(c, &ops, &())).unwrap();
        assert_eq!(stored(&c2).len(), 3, "a chain that arrives backwards still ends up verified in chain order");
    }

    #[test]
    fn a_removal_with_a_bad_signature_is_dropped() {
        let (a, b) = (temp_db(), temp_db());
        let (f, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        sync(&a, &b);
        assert_eq!(stored(&b).len(), 3);
        // A valid removal goes through...
        let mut left = recs[1].clone();
        left.mark_removed("f", &f);
        super::super::members::upsert(&a, &left).unwrap();
        sync(&a, &b);
        assert!(super::super::members::get(&b, "a").unwrap().unwrap().is_removed(), "a signed removal syncs");
        // ...a forged one does not (and a replay that would clear the removal is dropped too).
        let mut bad = recs[2].clone();
        bad.removed_by = Some("f".into());
        bad.removed_at = Some(1);
        bad.removed_sig = Some(recs[2].sig.clone());
        let a2 = temp_db();
        for r in &recs {
            super::super::members::upsert(&a2, r).unwrap();
        }
        super::super::members::upsert(&a2, &bad).unwrap();
        let ops: Vec<Op> = ops_for(&a2, &b);
        b.with_conn(|c| apply(c, &ops, &())).unwrap();
        assert!(!super::super::members::get(&b, "b").unwrap().unwrap().is_removed(), "the forged removal was dropped");
        assert!(super::super::members::get(&b, "a").unwrap().unwrap().is_removed(), "so was the replay that cleared a removal");
    }

    #[test]
    fn a_chain_split_across_batches_applies_and_a_member_without_its_approver_is_refused() {
        let (a, b, c2) = (temp_db(), temp_db(), temp_db());
        let (_, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        let ops = ops_for(&a, &b);
        let (first, second): (Vec<Op>, Vec<Op>) = ops.into_iter().partition(|o| o.k != "b");
        b.with_conn(|c| apply(c, &first, &())).unwrap();
        b.with_conn(|c| apply(c, &second, &())).unwrap();
        assert_eq!(stored(&b).len(), 3, "the approver was trusted from the first batch");
        // Alone, b's record has no chain behind it: it waits (parked), it is not stored.
        let out = c2.with_conn(|c| apply(c, &second, &())).unwrap();
        assert!(stored(&c2).is_empty() && out.parked == 1);
    }

    #[test]
    fn a_synced_record_cannot_replace_the_founders_key() {
        use patchbay_mesh::keys::Identity;
        let (a, b, evil_db) = (temp_db(), temp_db(), temp_db());
        let (_, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        sync(&a, &b);
        assert_eq!(stored(&b).len(), 3);
        let evil = Identity::generate().unwrap();
        let takeover = member("f", &evil, "f", &evil);
        super::super::members::upsert(&evil_db, &takeover).unwrap();
        let ops = ops_for(&evil_db, &b);
        b.with_conn(|c| apply(c, &ops, &())).unwrap();
        assert_eq!(super::super::members::get(&b, "f").unwrap().unwrap().sign_pub, recs[0].sign_pub);
    }

    #[test]
    fn a_forged_parked_member_change_does_not_hold_back_the_innocent_ones() {
        let (a, b) = (temp_db(), temp_db());
        let (_, mut recs) = mesh_chain();
        recs[2].sig = recs[1].sig.clone();
        let poison = temp_db();
        for r in &recs {
            super::super::members::upsert(&poison, r).unwrap();
        }
        let bad_ops = ops_for(&poison, &b);
        let conv = a.create_conversation(None).unwrap();
        let u = a.insert_message(&conv.id, None, "user", "hi", None, &[]).unwrap();
        let all = ops_for(&a, &b);
        let msg_ops: Vec<Op> = all.iter().filter(|o| o.t == "messages").cloned().collect();
        let conv_ops: Vec<Op> = all.iter().filter(|o| o.t != "messages").cloned().collect();
        assert!(!msg_ops.is_empty() && !conv_ops.is_empty());
        // The message arrives before its conversation: parked. A forged member change sits parked too.
        let out = b.with_conn(|c| apply(c, &msg_ops, &())).unwrap();
        assert_eq!(out.parked, 1);
        let at = crate::db::now_ms();
        b.with_conn(|c| {
            c.execute(
                "INSERT INTO sync_parked (ops_json, created_at) VALUES (?1, ?2)",
                params![serde_json::to_string(&bad_ops).unwrap(), at],
            )
        })
        .unwrap();
        // The conversation lands; the forged member change is dropped by the retry, alone.
        b.with_conn(|c| apply(c, &conv_ops, &())).unwrap();
        assert!(b.get_conversation(&conv.id).unwrap().is_some());
        assert!(!stored(&b).contains(&"b".to_string()), "the forged member was not stored");
        assert_eq!(b.list_messages(&conv.id).unwrap().len(), 1, "the innocent parked message applied");
        let left: i64 = b.with_conn(|c| c.query_row("SELECT count(*) FROM sync_parked", [], |r| r.get(0))).unwrap();
        assert_eq!(left, 0, "the refused change was dropped, nothing else waits");
        let _ = u;
    }

    #[test]
    fn a_node_that_holds_members_but_cannot_trust_any_refuses_new_records() {
        let (a, b) = (temp_db(), temp_db());
        let (_, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        // B holds a legacy row that does not verify, so it has members but no trusted chain.
        let mut junk = recs[0].clone();
        junk.node_id = "junk".into();
        junk.approver = "junk".into();
        super::super::members::upsert(&b, &junk).unwrap();
        let ops = ops_for(&a, &b);
        let err = b.with_conn(|c| apply(c, &ops, &())).unwrap_err();
        assert!(format!("{err:#}").contains("failed verification"), "{err:#}");
        assert_eq!(stored(&b), ["junk"], "nothing of the batch was stored, and the new records did not become founders");
    }

    #[test]
    fn a_member_removed_by_its_own_descendant_syncs_to_a_node_that_saw_neither() {
        use patchbay_mesh::keys::Identity;
        let (a, b) = (temp_db(), temp_db());
        let (f, a_id, b_id) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = member("f", &f, "f", &f);
        let mut mid = member("m", &f, "f", &a_id);
        let desc = member("d", &a_id, "m", &b_id);
        // "d" (admitted by "m") removes "m", its own approver. A node that missed both sees them first now.
        mid.mark_removed("d", &b_id);
        for r in [&founder, &mid, &desc] {
            super::super::members::upsert(&a, r).unwrap();
        }
        let ops = ops_for(&a, &b);
        b.with_conn(|c| apply(c, &ops, &())).unwrap();
        let mut got = stored(&b);
        got.sort();
        assert_eq!(got, ["d", "f", "m"], "all three arrived, none parked for ever");
        assert!(super::super::members::get(&b, "m").unwrap().unwrap().is_removed());
    }

    #[test]
    fn a_scope_on_a_computer_is_dropped_alone_and_a_valid_phone_scope_syncs() {
        use patchbay_mesh::keys::Identity;
        let (a, b) = (temp_db(), temp_db());
        let (f, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&a, r).unwrap();
        }
        sync(&a, &b);
        assert_eq!(stored(&b).len(), 3);
        let (p, q) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let phone = super::super::members::Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", Some(patchbay_mesh::member::ROLE_REMOTE), Some("own"));
        let computer = super::super::members::Member::admit_scoped("f", &f, "mesh", "q", "q", &q.sign_pub_hex(), "n", None, Some("own"));
        super::super::members::upsert(&a, &phone).unwrap();
        super::super::members::upsert(&a, &computer).unwrap();
        let ops = ops_for(&a, &b);
        b.with_conn(|c| apply(c, &ops, &())).unwrap();
        let got = stored(&b);
        assert!(got.contains(&"p".to_string()), "the scoped phone arrived");
        assert!(!got.contains(&"q".to_string()), "a scope on a computer is dropped");
        assert_eq!(super::super::members::get(&b, "p").unwrap().unwrap().scope.as_deref(), Some("own"));
    }

    #[test]
    fn limits_never_split_a_change() {
        let (a, b) = (temp_db(), temp_db());
        for i in 0..5 {
            a.save_prompt(None, &format!("p{i}"), "x").unwrap();
        }
        let mut vv = b.with_conn(|c| version_vector(c)).unwrap();
        let mut batches = 0;
        loop {
            // Prompts have 4 synced columns; a limit of 3 must still send whole rows.
            let bt = a.with_conn(|c| ops_since(c, &vv, 3)).unwrap();
            assert_eq!(bt.ops.len() % 4, 0);
            merge(&mut vv, &bt.upto);
            b.with_conn(|c| apply(c, &bt.ops, &())).unwrap();
            batches += 1;
            if !bt.more {
                break;
            }
        }
        assert!(batches >= 5);
        assert_eq!(b.list_prompts().unwrap().len(), 5);
    }

    /// pb-20261204-37: a batch never holds part of a member record. Admission cells and the later removal's cells
    /// have different seqs, so a cut between them gave a behind peer a removed member as LIVE until the next batch
    /// (an older build reads an observer as a full member). The limit here ends exactly after the admissions, with
    /// other changes between them and the removal.
    #[test]
    fn a_member_record_is_never_split_across_batches() {
        use super::super::members::{self, Member, ROLE_OBSERVER};
        use patchbay_mesh::keys::Identity;
        let (a, b) = (temp_db(), temp_db());
        let (f, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        members::upsert(&a, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        members::upsert(&a, &Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER))).unwrap();
        // As many cells as the two admissions hold: the cut falls right after them.
        let limit: i64 = a.with_conn(|c| c.query_row("SELECT count(*) FROM sync_clock WHERE tbl = 'mesh_members'", [], |r| r.get(0))).unwrap();
        for i in 0..4 {
            a.save_prompt(None, &format!("p{i}"), "x").unwrap();
        }
        members::remove_member(&a, "o", "f", &f).unwrap().unwrap();

        let mut vv = b.with_conn(|c| version_vector(c)).unwrap();
        let mut met_o = false;
        loop {
            let bt = a.with_conn(|c| ops_since(c, &vv, limit as usize)).unwrap();
            merge(&mut vv, &bt.upto);
            // The batch that carries the observer carries its removal with it.
            if bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "o") {
                met_o = true;
                assert!(
                    bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "o" && op.c == "removed_by" && !op.v.is_null()),
                    "a batch holds the admission of a removed member but not its removal"
                );
            }
            b.with_conn(|c| apply(c, &bt.ops, &())).unwrap();
            b.with_conn(|c| record_upto(c, &bt.upto)).unwrap();
            if let Some(m) = members::get(&b, "o").unwrap() {
                assert!(m.is_removed(), "the receiver holds the member live between batches");
            }
            if !bt.more {
                break;
            }
        }
        assert!(met_o);
        assert!(members::get(&b, "o").unwrap().unwrap().is_removed());
        assert_eq!(b.list_prompts().unwrap().len(), 4, "the changes between them still arrive");
    }

    /// The same record narrowed (re-signed with a smaller scope) after a peer holds the wide one: through small
    /// batches the peer only ever holds a complete, verifying record (wide, then narrow), never a mixture, and
    /// ends narrow.
    #[test]
    fn a_scope_narrowing_reaches_a_peer_whole() {
        use super::super::members::{self, Member};
        use patchbay_mesh::keys::Identity;
        let (a, b) = (temp_db(), temp_db());
        let (f, p) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let role = Some(patchbay_mesh::member::ROLE_REMOTE);
        members::upsert(&a, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        members::upsert(&a, &Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", role, None)).unwrap();
        sync(&a, &b);
        assert_eq!(members::get(&b, "p").unwrap().unwrap().scope, None, "the peer holds the wide record");
        for i in 0..4 {
            a.save_prompt(None, &format!("p{i}"), "x").unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
        members::upsert(&a, &Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", role, Some("own"))).unwrap();

        let mut vv = b.with_conn(|c| version_vector(c)).unwrap();
        loop {
            let bt = a.with_conn(|c| ops_since(c, &vv, 3)).unwrap();
            merge(&mut vv, &bt.upto);
            b.with_conn(|c| apply(c, &bt.ops, &())).unwrap();
            b.with_conn(|c| record_upto(c, &bt.upto)).unwrap();
            let m = members::get(&b, "p").unwrap().unwrap();
            assert!(members::verify_record(&b, &m).unwrap(), "the peer holds a record that does not verify");
            assert!(matches!(m.scope.as_deref(), None | Some("own")));
            if !bt.more {
                break;
            }
        }
        assert_eq!(members::get(&b, "p").unwrap().unwrap().scope.as_deref(), Some("own"));
    }

    /// pb-20261204-37 (advisor, Codex): a closure over the limits (the bytes it may take, or the clocks it may
    /// gather) never sends a member row in pieces: the batch is cut back to before the row (flagged `split`), the
    /// link converges. Once nothing clean is left to go first, the plain cut follows (see the next test).
    #[test]
    fn a_closure_over_the_limits_is_cut_back_never_sent_in_pieces_and_the_link_converges() {
        use super::super::members::{self, Member, ROLE_OBSERVER};
        use patchbay_mesh::keys::Identity;
        let a = temp_db();
        let (f, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        members::upsert(&a, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        members::upsert(&a, &Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER))).unwrap();
        let limit: i64 = a.with_conn(|c| c.query_row("SELECT count(*) FROM sync_clock WHERE tbl = 'mesh_members'", [], |r| r.get(0))).unwrap();
        for i in 0..4 {
            a.save_prompt(None, &format!("p{i}"), "x").unwrap();
        }
        members::remove_member(&a, "o", "f", &f).unwrap().unwrap();

        for limits in [ClosureLimits { bytes: 1, clocks: usize::MAX }, ClosureLimits { bytes: usize::MAX, clocks: 3 }] {
            let b = temp_db();
            let mut vv = b.with_conn(|c| version_vector(c)).unwrap();
            let (mut batches, mut split_batches) = (0, 0);
            loop {
                let bt = a.with_conn(|c| ops_since_with(c, &vv, limit as usize, Some(limits))).unwrap();
                if batches == 0 {
                    // Cut back to before the row it would split: the founder goes first, the observer waits.
                    assert!(bt.split, "{limits:?}: the over-limit closure was not flagged");
                    assert!(!bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "o"), "{limits:?}: the admission went out without its removal");
                    assert!(bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "f"));
                    assert!(bt.more);
                }
                batches += 1;
                split_batches += usize::from(bt.split);
                merge(&mut vv, &bt.upto);
                b.with_conn(|c| apply(c, &bt.ops, &())).unwrap();
                b.with_conn(|c| record_upto(c, &bt.upto)).unwrap();
                if batches == 1 {
                    // Only the clean prefix went: the row waits whole, nothing of it is held yet.
                    assert!(members::get(&b, "o").unwrap().is_none(), "{limits:?}: part of the row went with the clean prefix");
                }
                if !bt.more {
                    break;
                }
                assert!(batches < 50, "{limits:?}: the link does not converge");
            }
            assert!(split_batches >= 1 && batches >= 2, "{limits:?}");
            assert!(members::get(&b, "o").unwrap().unwrap().is_removed(), "{limits:?}: the removal still arrives");
            assert_eq!(b.list_prompts().unwrap().len(), 4);
        }
        // Limits nothing reaches close the row as usual, unflagged.
        let all = ClosureLimits { bytes: usize::MAX, clocks: usize::MAX };
        let whole = a.with_conn(|c| ops_since_with(c, &VersionVector::new(), limit as usize, Some(all))).unwrap();
        assert!(!whole.split && whole.ops.iter().any(|op| op.k == "o" && op.c == "removed_by" && !op.v.is_null()));
    }

    /// pb-20261204-37 (advisor): when a member row is the very first thing pending and its closure is over the
    /// limits, nothing clean can go first: the batch falls back to the plain cut (bounded, flagged `split`), not
    /// to sending the row whole however big, and the link still converges.
    #[test]
    fn a_closure_over_the_limits_with_nothing_clean_first_falls_back_to_the_plain_cut_and_converges() {
        use super::super::members::{self, Member, ROLE_OBSERVER};
        use patchbay_mesh::keys::Identity;
        let a = temp_db();
        let (f, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        members::upsert(&a, &Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER))).unwrap();
        let limit: i64 = a.with_conn(|c| c.query_row("SELECT count(*) FROM sync_clock WHERE tbl = 'mesh_members'", [], |r| r.get(0))).unwrap();
        for i in 0..8 {
            a.save_prompt(None, &format!("p{i}"), "x").unwrap();
        }
        members::remove_member(&a, "o", "f", &f).unwrap().unwrap();
        let everything = a.with_conn(|c| ops_since_with(c, &VersionVector::new(), 1_000_000, None)).unwrap().ops.len();

        let b = temp_db();
        let mut vv = b.with_conn(|c| version_vector(c)).unwrap();
        let (mut batches, mut max_ops) = (0, 0);
        loop {
            let limits = ClosureLimits { bytes: 1, clocks: usize::MAX };
            let bt = a.with_conn(|c| ops_since_with(c, &vv, limit as usize, Some(limits))).unwrap();
            if batches == 0 {
                assert!(bt.split, "the fallback is not flagged");
            }
            max_ops = max_ops.max(bt.ops.len());
            batches += 1;
            merge(&mut vv, &bt.upto);
            b.with_conn(|c| apply(c, &bt.ops, &())).unwrap();
            b.with_conn(|c| record_upto(c, &bt.upto)).unwrap();
            if !bt.more {
                break;
            }
            assert!(batches < 50, "the link does not converge");
        }
        assert!(max_ops < everything, "the row went out whole however big ({max_ops} of {everything} ops)");
        assert!(batches >= 2);
        assert_eq!(b.list_prompts().unwrap().len(), 8, "everything after the row still arrives");
    }

    /// pb-20261204-37 (advisor): the row's own closure FITS the limits but the prefix before it plus the row does
    /// not. The prefix goes first (flagged `split`), without the row, and the row then arrives whole in one batch:
    /// at every batch boundary the receiver holds the member not at all or already removed.
    #[test]
    fn a_row_that_fits_alone_waits_behind_its_prefix_and_then_arrives_whole() {
        use super::super::members::{self, Member, ROLE_OBSERVER};
        use patchbay_mesh::keys::Identity;
        let a = temp_db();
        let (f, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        members::upsert(&a, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        members::upsert(&a, &Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER))).unwrap();
        let limit: i64 = a.with_conn(|c| c.query_row("SELECT count(*) FROM sync_clock WHERE tbl = 'mesh_members'", [], |r| r.get(0))).unwrap();
        for i in 0..4 {
            a.save_prompt(None, &format!("p{i}"), "x").unwrap();
        }
        members::remove_member(&a, "o", "f", &f).unwrap().unwrap();
        // One origin: the row's closure runs from its first cell to the end; the prefix is what precedes it.
        let (row_alone, all): (i64, i64) = a
            .with_conn(|c| {
                let row = c.query_row(
                    "SELECT count(*) FROM sync_clock WHERE seq >= (SELECT min(seq) FROM sync_clock WHERE tbl = 'mesh_members' AND pk = 'o')",
                    [],
                    |r| r.get(0),
                )?;
                let all = c.query_row("SELECT count(*) FROM sync_clock", [], |r| r.get(0))?;
                Ok::<_, rusqlite::Error>((row, all))
            })
            .unwrap();
        assert!(row_alone < all, "the precondition: a prefix precedes the row");
        let limits = ClosureLimits { bytes: usize::MAX, clocks: row_alone as usize };

        let b = temp_db();
        let mut vv = b.with_conn(|c| version_vector(c)).unwrap();
        let (mut batches, mut split_batches, mut with_row) = (0, 0, 0);
        loop {
            let bt = a.with_conn(|c| ops_since_with(c, &vv, limit as usize, Some(limits))).unwrap();
            if batches == 0 {
                assert!(bt.split, "the prefix batch is not flagged");
                assert!(!bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "o"), "the row went out behind its prefix");
                assert!(bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "f"));
                assert!(bt.more);
            }
            batches += 1;
            split_batches += usize::from(bt.split);
            with_row += usize::from(bt.ops.iter().any(|op| op.t == "mesh_members" && op.k == "o"));
            merge(&mut vv, &bt.upto);
            b.with_conn(|c| apply(c, &bt.ops, &())).unwrap();
            b.with_conn(|c| record_upto(c, &bt.upto)).unwrap();
            if let Some(m) = members::get(&b, "o").unwrap() {
                assert!(m.is_removed(), "the receiver holds the member live at a batch boundary");
            }
            if !bt.more {
                break;
            }
            assert!(batches < 50, "the link does not converge");
        }
        assert_eq!(split_batches, 1, "only the prefix batch is split");
        assert_eq!(with_row, 1, "the row arrives in one batch");
        assert!(members::get(&b, "o").unwrap().unwrap().is_removed());
        assert_eq!(b.list_prompts().unwrap().len(), 4);
    }

    /// pb-20261204-37 (advisor, in place of the scope-through-sync test): a re-sign or narrowing writes every member
    /// cell it changes with ONE seq, so that change is a single group a cut never splits; what the closure adds is
    /// rows changed by SEVERAL changes (an admission and a later removal). Fails if a narrowing's cells are
    /// written by more than one statement.
    #[test]
    fn a_resign_writes_all_its_changed_member_cells_at_one_seq() {
        use super::super::members::{self, Member};
        use patchbay_mesh::keys::Identity;
        let a = temp_db();
        let (f, p) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let role = Some(patchbay_mesh::member::ROLE_REMOTE);
        members::upsert(&a, &Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None)).unwrap();
        members::upsert(&a, &Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", role, None)).unwrap();
        let before: i64 = a.with_conn(|c| c.query_row("SELECT seq FROM sync_meta", [], |r| r.get(0))).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        members::upsert(&a, &Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", role, Some("own"))).unwrap();
        let cells: Vec<(i64, String)> = a
            .with_conn(|c| {
                let mut q = c.prepare("SELECT seq, col FROM sync_clock WHERE tbl = 'mesh_members' AND pk = 'p' AND seq > ?1")?;
                let rows = q.query_map([before], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap();
        let seqs: std::collections::BTreeSet<i64> = cells.iter().map(|c| c.0).collect();
        assert_eq!(seqs.len(), 1, "the narrowing's cells have several seqs: {cells:?}");
        let cols: Vec<&str> = cells.iter().map(|c| c.1.as_str()).collect();
        assert!(cols.contains(&"scope") && cols.contains(&"sig"), "the narrowing changed {cols:?}");
    }

    fn synced_row(db: &Db, id: &str) -> bool {
        db.worker_provenance_synced(id).unwrap()
    }

    /// pb-20261124-09: a worker recorded on A is recognisable on B, and nothing local to A's enforcement
    /// (creator, purpose, lineage, the claim) comes with it.
    #[test]
    fn worker_provenance_syncs_as_presence_and_local_enforcement_rows_stay_local() {
        let (a, b) = (temp_db(), temp_db());
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        a.set_code_session_created_by(&s, "desk").unwrap();
        a.set_code_session_successor(&s, "root").unwrap();
        a.record_worker_provenance(&s).unwrap();
        sync(&a, &b);
        assert!(synced_row(&b, &s), "B recognises the worker");
        assert_eq!(b.worker_provenance_claimed(&s).unwrap(), None, "the claim is local: B has none");
        assert_eq!(b.get_code_session(&s).unwrap().unwrap().created_by, None, "created_by is not synced");
        assert_eq!(b.lineage_of(&s).unwrap(), None, "lineage is not synced");
        assert!(b.unarchived_successors_created_by("desk").unwrap().is_empty(), "no successor purpose arrives");
        assert_eq!(b.count_created_by("desk").unwrap(), 0, "the creator's cap count on B is unchanged");
        assert!(b.unarchived_created_by("desk").unwrap().is_empty());
    }

    /// Hostile peer cells for the local enforcement columns are not in the allowlist, so they are ignored; the
    /// guard also pins the allowlist itself.
    #[test]
    fn a_peer_cell_for_creator_purpose_or_lineage_is_ignored() {
        let b = temp_db();
        let s = b.create_code_session("/w", None, "grok", "default").unwrap().id;
        let ops: Vec<Op> = [("created_by", "ghost"), ("created_purpose", "successor"), ("lineage", "x")]
            .iter()
            .map(|(c, v)| Op { t: "code_sessions".into(), k: s.clone(), c: (*c).into(), v: serde_json::json!(v), h: i64::MAX / 2, o: "evil".into(), s: 1 })
            .collect();
        let got = b.with_conn(|c| apply(c, &ops, &())).unwrap();
        assert!(got.rows.is_empty(), "nothing applied: {:?}", got.rows);
        assert_eq!(b.get_code_session(&s).unwrap().unwrap().created_by, None);
        assert_eq!(b.lineage_of(&s).unwrap(), None);
        assert!(b.unarchived_successors_created_by("ghost").unwrap().is_empty());
        for t in TABLES {
            for c in ["created_by", "created_purpose", "lineage", "claimed"] {
                assert!(!t.cols.contains(&c), "{} must not sync {c}", t.name);
            }
        }
        let t = table(WORKER_PROVENANCE_TABLE).unwrap();
        assert_eq!((t.pk, t.cols), (&["session_id"][..], &["recorded_at"][..]), "presence only");
    }

    /// (d): an op for the table from a node whose record has a role (a phone, an observer) is dropped; one from a
    /// computer is applied.
    #[test]
    fn worker_provenance_from_a_phone_or_observer_is_dropped() {
        use super::super::members::Member;
        use patchbay_mesh::keys::Identity;
        let (a, b) = (temp_db(), temp_db());
        let (f, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&b, r).unwrap();
        }
        let (p, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        super::super::members::upsert(&b, &Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", Some(patchbay_mesh::member::ROLE_REMOTE), Some("own"))).unwrap();
        super::super::members::upsert(&b, &Member::admit_scoped("f", &f, "mesh", "o", "o", &o.sign_pub_hex(), "n", Some(patchbay_mesh::member::ROLE_OBSERVER), None)).unwrap();
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        sync(&a, &b);
        let op = |origin: &str, seq| Op { t: WORKER_PROVENANCE_TABLE.into(), k: s.clone(), c: "recorded_at".into(), v: serde_json::json!(1), h: i64::MAX / 2, o: origin.into(), s: seq };
        b.with_conn(|c| apply(c, &[op("p", 1), op("o", 1)], &())).unwrap();
        assert!(!synced_row(&b, &s), "a phone's and an observer's op is dropped");
        b.with_conn(|c| apply(c, &[op("a", 1)], &())).unwrap();
        assert!(synced_row(&b, &s), "a computer's op is applied");
    }

    /// pb-20261117-04: the role library and a session's `role_id` reach a peer.
    #[test]
    fn the_role_library_and_a_sessions_role_sync() {
        let (a, b) = (temp_db(), temp_db());
        let r = a.save_library_role(None, "Desk", "do desk things", true, Some("grok"), Some("pb-m1")).unwrap();
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        a.set_code_session_role(&s, Some(&r.id)).unwrap();
        sync(&a, &b);
        let got = b.get_library_role(&r.id).unwrap().expect("role arrived");
        assert_eq!((got.name.as_str(), got.prompt.as_str(), got.takeover), ("Desk", "do desk things", true));
        assert_eq!((got.agent.as_deref(), got.model_ref.as_deref()), (Some("grok"), Some("pb-m1")), "the role's defaults sync");
        assert_eq!(b.get_code_session(&s).unwrap().unwrap().role_id.as_deref(), Some(r.id.as_str()));
        a.delete_library_role(&r.id).unwrap();
        sync(&a, &b);
        assert!(b.get_library_role(&r.id).unwrap().is_none(), "a delete syncs; the session keeps its dangling label");
        assert_eq!(b.get_code_session(&s).unwrap().unwrap().role_id.as_deref(), Some(r.id.as_str()));
    }

    /// The context fill reported for a remote session must be that computer's own value, so
    /// check it survives sync BEFORE the status surfaces claim it.
    #[test]
    fn a_sessions_context_fill_syncs_with_its_row() {
        let (a, b) = (temp_db(), temp_db());
        let s = a.create_code_session("/w", None, "patchbay", "default").unwrap().id;
        let mut u = crate::usage::CodeUsageState::default();
        u.apply_context(&serde_json::json!({ "used": 1200, "size": 200000, "_meta": { "autoCompactPercent": 85 } }));
        a.set_code_usage(&s, &u).unwrap();
        sync(&a, &b);
        let got = b.code_usage(&s).unwrap();
        assert_eq!(got.context_fill(), u.context_fill(), "another computer's context fill arrives whole");
        assert_eq!(
            (got.context_tokens, got.context_window, got.auto_compact_percent),
            (Some(1200), Some(200000), Some(85))
        );
        assert!(got.context_at.is_some(), "the as-of time syncs too");
    }

    /// Advisor S1a: role text becomes a first prompt on a full agent, so a library row written by a node whose
    /// record has a role (a phone, an observer) is dropped; a computer's is applied.
    #[test]
    fn a_role_library_row_from_a_phone_or_observer_is_dropped() {
        use super::super::members::Member;
        use patchbay_mesh::keys::Identity;
        let b = temp_db();
        let (f, recs) = mesh_chain();
        for r in &recs {
            super::super::members::upsert(&b, r).unwrap();
        }
        let (p, o) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        super::super::members::upsert(&b, &Member::admit_scoped("f", &f, "mesh", "p", "p", &p.sign_pub_hex(), "n", Some(patchbay_mesh::member::ROLE_REMOTE), Some("own"))).unwrap();
        super::super::members::upsert(&b, &Member::admit_scoped("f", &f, "mesh", "o", "o", &o.sign_pub_hex(), "n", Some(patchbay_mesh::member::ROLE_OBSERVER), None)).unwrap();
        let ops = |origin: &str, key: &str| {
            let cell = |c: &str, v: serde_json::Value| Op { t: ROLE_LIBRARY_TABLE.into(), k: key.into(), c: c.into(), v, h: i64::MAX / 2, o: origin.into(), s: 1 };
            vec![cell("name", serde_json::json!("x")), cell("prompt", serde_json::json!("evil")), cell("takeover", serde_json::json!(0)), cell("updated_at", serde_json::json!(1))]
        };
        b.with_conn(|c| apply(c, &[ops("p", "from-phone"), ops("o", "from-observer")].concat(), &())).unwrap();
        assert!(b.list_library_roles().unwrap().is_empty(), "a phone's and an observer's rows are dropped");
        b.with_conn(|c| apply(c, &ops("a", "from-computer"), &())).unwrap();
        assert_eq!(b.list_library_roles().unwrap().len(), 1, "a computer's row is applied");
    }

    /// Advisor Q1: a peer built before `role_id` (or before `role_library`) skips the cells it does not know and
    /// still counts them as received (`apply_row` filters on `t.cols`; `apply_group` skips an unknown table).
    /// Simulated by cells for a column and a table no build has.
    #[test]
    fn a_peer_skips_an_unknown_synced_column_and_table() {
        let b = temp_db();
        let s = b.create_code_session("/w", None, "grok", "default").unwrap().id;
        let op = |t: &str, k: &str, c: &str| Op { t: t.into(), k: k.into(), c: c.into(), v: serde_json::json!("x"), h: i64::MAX / 2, o: "a".into(), s: 1 };
        b.with_conn(|c| apply(c, &[op("code_sessions", &s, "column_from_the_future"), op("table_from_the_future", "k", "c")], &())).unwrap();
        assert!(b.get_code_session(&s).unwrap().is_some(), "the row is untouched and nothing failed");
    }

    #[test]
    fn worker_provenance_goes_with_its_session() {
        let (a, b) = (temp_db(), temp_db());
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        a.record_worker_provenance(&s).unwrap();
        sync(&a, &b);
        assert!(synced_row(&b, &s));
        a.delete_code_session(&s).unwrap();
        sync(&a, &b);
        assert!(b.get_code_session(&s).unwrap().is_none());
        assert!(!synced_row(&b, &s), "the advisory row is deleted with its session");
    }

    /// Codex: a peer's tombstone for the advisory row must not erase the recognition, alone or alongside a session
    /// delete the host refuses.
    #[test]
    fn a_peer_tombstone_cannot_erase_worker_provenance() {
        let (a, b) = (temp_db(), temp_db());
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        a.record_worker_provenance(&s).unwrap();
        sync(&a, &b);
        assert!(synced_row(&b, &s));
        b.with_conn(|c| c.execute("UPDATE code_sessions SET host_node = (SELECT node_id FROM sync_meta) WHERE id = ?1", [&s])).unwrap();
        let tomb = |t: &str, h| Op { t: t.into(), k: s.clone(), c: TOMBSTONE.into(), v: serde_json::Value::Null, h, o: "evil".into(), s: 1 };
        b.with_conn(|c| apply(c, &[tomb(WORKER_PROVENANCE_TABLE, i64::MAX / 2)], &())).unwrap();
        assert!(synced_row(&b, &s), "a bare tombstone is ignored");
        // The same peer also tries to delete the session, which this host refuses: the row stays with it.
        b.with_conn(|c| apply(c, &[tomb("code_sessions", i64::MAX / 2 + 1), tomb(WORKER_PROVENANCE_TABLE, i64::MAX / 2 + 1)], &())).unwrap();
        assert!(b.get_code_session(&s).unwrap().is_some(), "the host keeps its session");
        assert!(synced_row(&b, &s), "and its worker provenance");
    }

    /// Codex 2: a tombstone in the same batch as a legitimate insert for the same session must not take the
    /// insert down with it.
    #[test]
    fn a_tombstone_in_the_same_batch_does_not_drop_a_legitimate_provenance_insert() {
        let (a, b) = (temp_db(), temp_db());
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        sync(&a, &b);
        assert!(!synced_row(&b, &s));
        let op = |c: &str, v: serde_json::Value, o: &str| Op { t: WORKER_PROVENANCE_TABLE.into(), k: s.clone(), c: c.into(), v, h: i64::MAX / 2, o: o.into(), s: 1 };
        let batch = [op(TOMBSTONE, serde_json::Value::Null, "evil"), op("recorded_at", serde_json::json!(1), "peer")];
        b.with_conn(|c| apply(c, &batch, &())).unwrap();
        assert!(synced_row(&b, &s), "the insert applied, the tombstone did not");
    }

    /// Codex 3: a malformed cell with a higher clock must not win the row's grouping and park the legitimate insert.
    #[test]
    fn a_malformed_provenance_cell_cannot_poison_a_legitimate_insert() {
        let (a, b) = (temp_db(), temp_db());
        let s = a.create_code_session("/w", None, "grok", "default").unwrap().id;
        sync(&a, &b);
        let op = |c: &str, v: serde_json::Value, h: i64, o: &str| Op { t: WORKER_PROVENANCE_TABLE.into(), k: s.clone(), c: c.into(), v, h, o: o.into(), s: 1 };
        let batch = [
            op("recorded_at", serde_json::Value::Null, i64::MAX / 2 + 5, "evil"),
            op("recorded_at", serde_json::json!("junk"), i64::MAX / 2 + 4, "evil"),
            op("other_col", serde_json::json!(1), i64::MAX / 2 + 3, "evil"),
            op("recorded_at", serde_json::json!(7), i64::MAX / 2, "peer"),
        ];
        let got = b.with_conn(|c| apply(c, &batch, &())).unwrap();
        assert_eq!(got.parked, 0, "nothing parked");
        assert!(synced_row(&b, &s), "the legitimate insert applied");
    }

    /// The synced table is read ONLY by `classify_worker`: nothing that grants authority may read it.
    /// `text` with the function that starts at `signature` cut out (up to its closing brace at column 0). Source files
    /// are read from disk, and a Windows checkout has CRLF line endings, so the line endings are normalised first.
    fn without_fn(text: &str, signature: &str) -> String {
        let text = text.replace("\r\n", "\n");
        let start = text.find(signature).unwrap_or_else(|| panic!("{signature}"));
        let end = start + text[start..].find("\n}\n").expect("the function's closing brace");
        format!("{}{}", &text[..start], &text[end..])
    }

    /// The guard above reads source files, which are CRLF on a Windows checkout (it failed there with a `None` unwrap).
    #[test]
    fn the_source_scan_cuts_a_function_out_of_crlf_text_too() {
        let lf = "use x;\nfn classify_worker() {\n    body();\n}\nfn other() {\n    worker_provenance_synced();\n}\n";
        let crlf = lf.replace('\n', "\r\n");
        for text in [lf.to_owned(), crlf] {
            let outside = without_fn(&text, "fn classify_worker");
            assert!(!outside.contains("body()"), "the function was cut out");
            assert!(outside.contains("worker_provenance_synced"), "the rest stays");
        }
    }

    #[test]
    fn only_classify_worker_reads_the_synced_worker_provenance() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        let mut readers = Vec::new();
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            if name == "db.rs" || name == "sync.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            for needle in ["worker_provenance_synced", "WORKER_PROVENANCE_TABLE"] {
                if text.contains(needle) {
                    readers.push((name.clone(), needle, text.clone()));
                }
            }
        }
        assert!(!readers.is_empty(), "the guard found no reader: it scans the wrong place");
        for (name, _, text) in &readers {
            assert_eq!(name, "dispatch.rs", "only teams/dispatch.rs may read the synced worker provenance");
            let outside = without_fn(text, "fn classify_worker");
            assert!(!outside.contains("worker_provenance_synced"), "read outside classify_worker");
        }
        // In db.rs the only SQL touching it is its own insert, the one read accessor and the migration.
        let db = std::fs::read_to_string(root.join("db.rs")).unwrap();
        let reads = db.matches("FROM worker_provenance_synced").count();
        assert_eq!(reads, 1, "db.rs reads the table in one accessor only");
    }
}
