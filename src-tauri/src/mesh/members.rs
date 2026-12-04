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
        scope: r.get(12)?,
    })
}

const COLS: &str =
    "node_id, name, sign_pub, noise_pub, mesh_id, approver, admitted_at, sig, removed_by, removed_at, removed_sig, role, scope";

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

/// Store `m` on this node only, as if it had arrived by sync and been captured nowhere: the change is
/// not recorded for other nodes, so they keep the record they have (tests: a node whose copy of a
/// record differs from its peers').
#[cfg(test)]
pub(crate) fn upsert_unsynced(db: &Db, m: &Member) -> Result<()> {
    db.with_conn(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("UPDATE sync_meta SET applying = 1", [])?;
        upsert_in(&tx, m)?;
        tx.execute("UPDATE sync_meta SET applying = 0", [])?;
        Ok(tx.commit()?)
    })
}

/// Drop the record of `node_id` from this node only (tests; see [`upsert_unsynced`]).
#[cfg(test)]
pub(crate) fn remove_unsynced(db: &Db, node_id: &str) -> Result<()> {
    db.with_conn(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("UPDATE sync_meta SET applying = 1", [])?;
        tx.execute("DELETE FROM mesh_members WHERE node_id = ?1", [node_id])?;
        tx.execute("UPDATE sync_meta SET applying = 0", [])?;
        Ok(tx.commit()?)
    })
}

fn upsert_in(c: &Connection, m: &Member) -> Result<()> {
    c.execute(
        &format!(
            "INSERT INTO mesh_members ({COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(node_id) DO UPDATE SET name = ?2, sign_pub = ?3, noise_pub = ?4, mesh_id = ?5,
               approver = ?6, admitted_at = ?7, sig = ?8, removed_by = ?9, removed_at = ?10,
               removed_sig = ?11, role = ?12, scope = ?13"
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
            m.role,
            m.scope
        ],
    )?;
    Ok(())
}

/// The members a host sends a joiner: those of `mesh_id` that verify in chain order from the host's
/// own root. A row an older build stored without verifying it never reaches the joiner (who would
/// refuse the whole list over it).
pub fn trusted_list(db: &Db, mesh_id: &str, me: &str) -> Result<Vec<Member>> {
    let of_mesh: Vec<Member> = list(db)?.into_iter().filter(|m| m.mesh_id == mesh_id).collect();
    Ok(patchbay_mesh::member::trusted_baseline(&of_mesh, me))
}

/// Store the member list a host sent with `Admitted`, but only if the whole list verifies: one mesh,
/// every record against the ones before it, and against whatever this node already stored of that
/// mesh (its own verified chain, so a host cannot re-key a founder or member we already know).
/// Nothing is stored otherwise. With nothing stored yet the first self-signed record is the
/// founder, so a fresh list is only as good as the host that sent it (the handshake authenticated
/// the host, and the joiner's own record must match its keys).
pub fn store_admitted(db: &Db, recs: &[Member], me: &str) -> Result<()> {
    let refuse = |id: &str| {
        tracing::warn!("mesh: refused the admission list: node {id} failed verification");
        anyhow::anyhow!("the host's member list failed verification at {id}")
    };
    if let Some(bad) = recs.first().and_then(|f| recs.iter().find(|r| r.mesh_id != f.mesh_id)) {
        return Err(refuse(&bad.node_id));
    }
    // Read what is stored, verify and write under one transaction, so a removal that syncs in
    // between cannot be written over by an older list.
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let same_mesh: Vec<Member> = match recs.first() {
            Some(f) => list_in(&tx)?.into_iter().filter(|m| m.mesh_id == f.mesh_id).collect(),
            None => Vec::new(),
        };
        let trusted = patchbay_mesh::member::trusted_baseline(&same_mesh, me);
        // Rows of this mesh are stored but none can be trusted: nothing here can judge the host's list.
        if !same_mesh.is_empty() && trusted.is_empty() {
            return Err(refuse(&same_mesh[0].node_id));
        }
        patchbay_mesh::member::verify_chain(&trusted, recs).map_err(|id| refuse(&id))?;
        for r in recs {
            upsert_in(&tx, r)?;
        }
        Ok(tx.commit()?)
    })
}

/// The record of `node_id` out of the members this node trusts (`me` is this node): one that
/// verifies in chain order from its own root, and is not removed. This is the ONE place enforcement
/// reads a phone's scope from: a stored row that was never verified, or that does not chain to this
/// node's root, is not here, so it can neither grant nor widen anything.
pub fn trusted_get(db: &Db, node_id: &str, me: &str) -> Result<Option<Member>> {
    let all = list(db)?;
    let Some(mesh_id) = all.iter().find(|m| m.node_id == me).map(|m| m.mesh_id.clone()) else {
        return Ok(None);
    };
    let of_mesh: Vec<Member> = all.into_iter().filter(|m| m.mesh_id == mesh_id).collect();
    Ok(patchbay_mesh::member::trusted_baseline(&of_mesh, me).into_iter().find(|m| m.node_id == node_id && !m.is_removed()))
}

/// The `admitted_at` of the record this node holds for `node_id` among the members it trusts,
/// removed or not (`me` is this node). An approval must be newer than it to count as a rejoin.
pub fn trusted_admitted_at(db: &Db, node_id: &str, me: &str) -> Result<Option<i64>> {
    let all = list(db)?;
    let Some(mesh_id) = all.iter().find(|m| m.node_id == me).map(|m| m.mesh_id.clone()) else {
        return Ok(None);
    };
    let of_mesh: Vec<Member> = all.into_iter().filter(|m| m.mesh_id == mesh_id).collect();
    Ok(patchbay_mesh::member::trusted_baseline(&of_mesh, me).into_iter().find(|m| m.node_id == node_id).map(|m| m.admitted_at))
}

/// Check a record against the members this node already trusts. `Ok(false)` = its approver isn't
/// known here yet.
pub fn verify_record(db: &Db, m: &Member) -> Result<bool> {
    patchbay_mesh::member::verify_incoming(&list(db)?, m)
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
        assert!(node.contains("members::store_admitted("));
        assert!(!node.contains("members::upsert(&self.db, r)"), "Admitted must not upsert unverified");
    }

    #[test]
    fn an_admission_list_with_one_bad_record_stores_nothing() {
        let db = temp_db();
        let mut recs = chain();
        recs[1].sig = recs[0].sig.clone();
        let err = store_admitted(&db, &recs, "").unwrap_err();
        assert!(format!("{err:#}").contains("at a"), "{err:#}");
        assert!(list(&db).unwrap().is_empty(), "not even the founder, who verified, was stored");
        // Records of two meshes are refused, not split.
        let mut two = chain();
        two[1].mesh_id = "other".into();
        assert!(store_admitted(&db, &two, "").is_err() && list(&db).unwrap().is_empty());
        // A host cannot re-key a founder this node already stored.
        let good = chain();
        store_admitted(&db, &good, "").unwrap();
        let evil = Identity::generate().unwrap();
        let takeover = vec![Member::admit("f", &evil, "mesh", "f", "founder", &evil.sign_pub_hex(), "n", None)];
        assert!(store_admitted(&db, &takeover, "").is_err());
        assert_eq!(get(&db, "f").unwrap().unwrap().sign_pub, good[0].sign_pub);
        // Stored rows of the mesh that cannot be trusted: a host cannot supply a new root over them.
        let broken = temp_db();
        let mut junk = chain()[0].clone();
        junk.sig = chain()[1].sig.clone();
        upsert(&broken, &junk).unwrap();
        assert!(store_admitted(&broken, &chain(), "").is_err());
        assert_eq!(list(&broken).unwrap().len(), 1, "the stored row was not replaced");
        let db = temp_db();
        // A good list in any order is stored whole.
        let mut ok = chain();
        ok.reverse();
        store_admitted(&db, &ok, "").unwrap();
        assert_eq!(list(&db).unwrap().len(), 2);
    }
    #[test]
    fn the_admitted_at_to_beat_is_read_through_the_trusted_baseline_and_includes_a_removed_member() {
        let db = temp_db();
        let (f, a) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let mut phone = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        phone.mark_removed("f", &f);
        store_admitted(&db, &[founder.clone(), phone.clone()], "f").unwrap();
        // A removed member's record is the one a rejoin has to beat (trusted_get hides it).
        assert!(trusted_get(&db, "a", "f").unwrap().is_none());
        assert_eq!(trusted_admitted_at(&db, "a", "f").unwrap(), Some(phone.admitted_at));
        assert_eq!(trusted_admitted_at(&db, "nobody", "f").unwrap(), None);
        // A row that does not verify is not read.
        let mut forged = phone.clone();
        forged.node_id = "x".into();
        upsert(&db, &forged).unwrap();
        assert_eq!(trusted_admitted_at(&db, "x", "f").unwrap(), None);
    }
    #[test]
    fn a_list_from_a_host_whose_founder_was_removed_by_a_descendant_still_joins() {
        let (f, a) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let mut founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let desc = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        founder.mark_removed("a", &a);
        let host = temp_db();
        upsert(&host, &founder).unwrap();
        upsert(&host, &desc).unwrap();
        let sent = trusted_list(&host, "mesh", "a").unwrap();
        assert_eq!(sent.len(), 2, "both rows are sent");
        let joiner = temp_db();
        store_admitted(&joiner, &sent, "").unwrap();
        assert!(get(&joiner, "f").unwrap().unwrap().is_removed());
    }
}
