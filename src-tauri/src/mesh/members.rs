//! Mesh membership: signed admission and removal records, stored in the synced `mesh_members`.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

pub use patchbay_mesh::member::{Member, ROLE_OBSERVER, ROLE_REMOTE};

use crate::db::Db;

fn map(r: &rusqlite::Row<'_>) -> rusqlite::Result<Member> {
    Ok(Member {
        node_id: r.get(0)?,
        name: r.get(1)?,
        sign_pub: r.get(2)?,
        noise_pub: r.get(3)?,
        mesh_id: r.get(4)?,
        approver: r.get(5)?,
        admitted_at: r.get(6)?,
        sig: r.get(7)?,
        removed_by: r.get(8)?,
        removed_at: r.get(9)?,
        removed_sig: r.get(10)?,
        role: r.get(11)?,
    })
}

const COLS: &str =
    "node_id, name, sign_pub, noise_pub, mesh_id, approver, admitted_at, sig, removed_by, removed_at, removed_sig, role";

pub fn list(db: &Db) -> Result<Vec<Member>> {
    db.with_conn(|c| list_in(c))
}

/// [`list`] on a connection or transaction the caller already holds.
pub fn list_in(c: &Connection) -> Result<Vec<Member>> {
    let mut stmt = c.prepare(&format!("SELECT {COLS} FROM mesh_members ORDER BY admitted_at"))?;
    let rows = stmt.query_map([], map)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get(db: &Db, node_id: &str) -> Result<Option<Member>> {
    db.with_conn(|c| get_in(c, node_id))
}

pub fn get_in(c: &Connection, node_id: &str) -> Result<Option<Member>> {
    Ok(c.query_row(&format!("SELECT {COLS} FROM mesh_members WHERE node_id = ?1"), [node_id], map).optional()?)
}

pub fn upsert(db: &Db, m: &Member) -> Result<()> {
    db.with_conn(|c| upsert_in(c, m))
}

fn upsert_in(c: &Connection, m: &Member) -> Result<()> {
    {
        c.execute(
            &format!(
                "INSERT INTO mesh_members ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(node_id) DO UPDATE SET name = ?2, sign_pub = ?3, noise_pub = ?4, mesh_id = ?5,
                   approver = ?6, admitted_at = ?7, sig = ?8, removed_by = ?9, removed_at = ?10,
                   removed_sig = ?11, role = ?12"
            ),
            params![
                m.node_id,
                m.name,
                m.sign_pub,
                m.noise_pub,
                m.mesh_id,
                m.approver,
                m.admitted_at,
                m.sig,
                m.removed_by,
                m.removed_at,
                m.removed_sig,
                m.role
            ],
        )?;
        Ok(())
    }
}

/// Store the member list a host sent with `Admitted`, but only if the whole list verifies: one mesh,
/// founder first, every record against the ones before it. Nothing is stored otherwise.
pub fn store_admitted(db: &Db, recs: &[Member]) -> Result<()> {
    let refuse = |id: &str| {
        tracing::warn!("mesh: refused the admission list: node {id} failed verification");
        anyhow::anyhow!("the host's member list failed verification at {id}")
    };
    if let Some(bad) = recs.first().and_then(|f| recs.iter().find(|r| r.mesh_id != f.mesh_id)) {
        return Err(refuse(&bad.node_id));
    }
    // The host is already trusted by the handshake; with nothing stored yet the first self-signed
    // record is the founder, so a list is only as good as the host that sent it.
    patchbay_mesh::member::verify_chain(&[], recs).map_err(|id| refuse(&id))?;
    db.with_conn(|c| {
        let tx = c.transaction()?;
        for r in recs {
            upsert_in(&tx, r)?;
        }
        Ok(tx.commit()?)
    })
}

/// Check a record against the members this node already trusts. `Ok(false)` = its approver isn't
/// known here yet.
pub fn verify_record(db: &Db, m: &Member) -> Result<bool> {
    patchbay_mesh::member::verify_against(&list(db)?, m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchbay_mesh::keys::Identity;

    fn temp_db() -> Db {
        let dir = std::env::temp_dir().join(format!("pb-members-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Db::open(&dir.join("db.sqlite")).unwrap()
    }

    fn chain() -> Vec<Member> {
        let (f, a) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        vec![
            Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None),
            Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None),
        ]
    }

    #[test]
    fn the_join_path_stores_the_host_list_only_through_store_admitted() {
        let node = include_str!("node.rs");
        assert!(node.contains("members::store_admitted(&self.db, &recs)?;"));
        assert!(!node.contains("for r in &recs {\n                        members::upsert"), "Admitted must not upsert unverified");
    }

    #[test]
    fn an_admission_list_with_one_bad_record_stores_nothing() {
        let db = temp_db();
        let mut recs = chain();
        recs[1].sig = recs[0].sig.clone();
        let err = store_admitted(&db, &recs).unwrap_err();
        assert!(format!("{err:#}").contains("at a"), "{err:#}");
        assert!(list(&db).unwrap().is_empty(), "not even the founder, who verified, was stored");
        // Records of two meshes are refused, not split.
        let mut two = chain();
        two[1].mesh_id = "other".into();
        assert!(store_admitted(&db, &two).is_err() && list(&db).unwrap().is_empty());
        // A good list in any order is stored whole.
        let mut ok = chain();
        ok.reverse();
        store_admitted(&db, &ok).unwrap();
        assert_eq!(list(&db).unwrap().len(), 2);
    }
}
