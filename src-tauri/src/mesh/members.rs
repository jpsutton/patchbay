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

/// Tests seed rows with this. Production code never writes `mesh_members` through a bare upsert: every
/// writer outside sync apply is one of the guarded ones below ([`admit_checked`], [`remove_member`],
/// [`apply_leave`], [`rename`], [`found_mesh`]), each of which reads and writes in one transaction. This
/// is not compiled outside tests, so a new caller does not build (and see the grep test in this file).
#[cfg(test)]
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

/// A record refused because its approver has been removed since it signed. A distinct type, so the host
/// can tell the device what to do about it (a member that is still in the mesh approves it again).
#[derive(Debug)]
pub struct ApproverNotActive {
    pub node_id: String,
}

impl std::fmt::Display for ApproverNotActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the admission of {} was refused: its approver is not an active member", self.node_id)
    }
}

impl std::error::Error for ApproverNotActive {}

/// What a device is told when it is refused for [`ApproverNotActive`]. It has to avoid the word a phone
/// reads as "this device was removed" (it would forget the mesh): only the approver is gone, not the device.
pub const APPROVER_NOT_ACTIVE_REASON: &str = "ask a computer in the mesh to approve this device again";

/// Store an admission this node, as the host of a join, was just handed: only if it verifies against
/// the members it trusts (`verify_incoming`: the approver's chain, unchanged keys, the founder's
/// root), and only if it is STRICTLY newer than the trusted record of the same node, removed or not.
/// An older (or equal) approval that was delayed or replayed would otherwise overwrite a newer
/// admission, a removal, or a narrower scope, and widen what the phone may do on this host. The
/// check and the write share one transaction, so a removal that syncs in between cannot be written
/// over. Trust is read through `trusted_baseline` only.
pub fn admit_checked(db: &Db, rec: &Member, me: &str) -> Result<()> {
    store_verified(db, rec, me, None).map(drop)
}

/// What a joining COMPUTER can enforce (the features it announced), for [`admit_for_joiner`].
#[derive(Debug, Clone, Copy)]
pub struct JoinerFeatures {
    pub observers: bool,
    pub scopes: bool,
}

impl JoinerFeatures {
    /// Whether `list` holds a member (not removed) this joiner cannot enforce: an observer, or a scoped phone.
    pub fn lacks_for(&self, list: &[Member]) -> bool {
        (!self.observers && list.iter().any(|m| !m.is_removed() && m.is_observer()))
            || (!self.scopes && list.iter().any(|m| !m.is_removed() && m.is_scoped()))
    }
}

/// [`admit_checked`] for a computer joining: refuses, BEFORE anything is stored and in the same
/// transaction as the write, when the mesh's members include an observer or a scoped phone the joiner
/// cannot enforce. Returns the members the joiner is sent (the trusted list including its own record).
/// The refusal rolls the transaction back, so a joiner that lacks a feature leaves no admission row.
pub fn admit_for_joiner(db: &Db, rec: &Member, me: &str, joiner: JoinerFeatures) -> Result<Vec<Member>> {
    store_verified(db, rec, me, Some(joiner))
}

fn store_verified(db: &Db, rec: &Member, me: &str, joiner: Option<JoinerFeatures>) -> Result<Vec<Member>> {
    let refuse = |why: &str| {
        tracing::warn!("mesh: refused the admission of {}: {why}", rec.node_id);
        anyhow::anyhow!("the admission of {} was refused: {why}", rec.node_id)
    };
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let of_mesh: Vec<Member> = list_in(&tx)?.into_iter().filter(|m| m.mesh_id == rec.mesh_id).collect();
        let trusted = patchbay_mesh::member::trusted_baseline(&of_mesh, me);
        // Rows of this mesh are stored but none can be trusted: nothing here can judge the record.
        if !of_mesh.is_empty() && trusted.is_empty() {
            return Err(refuse("this node has no trusted members"));
        }
        if let Some(k) = trusted.iter().find(|k| k.node_id == rec.node_id) {
            if rec.admitted_at <= k.admitted_at {
                return Err(refuse("it is not newer than the record this node holds"));
            }
        }
        match patchbay_mesh::member::verify_incoming(&trusted, rec) {
            Ok(true) => {}
            Ok(false) => return Err(refuse("its approver is not known here")),
            Err(e) => return Err(refuse(&format!("{e:#}"))),
        }
        // The approver was checked before this call; a removal that committed since still counts.
        if trusted.iter().find(|m| m.node_id == rec.approver).is_none_or(|a| a.is_removed()) {
            tracing::warn!("mesh: refused the admission of {}: its approver is not an active member", rec.node_id);
            return Err(anyhow::Error::new(ApproverNotActive { node_id: rec.node_id.clone() }));
        }
        upsert_in(&tx, rec)?;
        let of_mesh: Vec<Member> = list_in(&tx)?.into_iter().filter(|m| m.mesh_id == rec.mesh_id).collect();
        let list = patchbay_mesh::member::trusted_baseline(&of_mesh, me);
        // The list the joiner will be sent, judged on the same rows the write just made, before it commits.
        if let Some(j) = joiner
            && j.lacks_for(&list)
        {
            return Err(refuse("the computer must be updated before it can join a mesh that has observers or scoped phones"));
        }
        tx.commit()?;
        Ok(list)
    })
}

/// Sign `node_id`'s removal over the record this node holds NOW and store it, in one transaction
/// (the same one [`admit_checked`] runs in), so a concurrent admission is never rolled back to the
/// older admission time a removal read earlier would carry. `None` = already removed; an error
/// when `node_id` is no member.
pub fn remove_member(db: &Db, node_id: &str, by_id: &str, by: &patchbay_mesh::keys::Identity) -> Result<Option<Member>> {
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let mut m = get_in(&tx, node_id)?.ok_or_else(|| anyhow::anyhow!("not a member"))?;
        if m.is_removed() {
            return Ok(None);
        }
        m.mark_removed(by_id, by);
        upsert_in(&tx, &m)?;
        tx.commit()?;
        Ok(Some(m))
    })
}

/// Record `node_id`'s own signed leave (`rec`, a removal the phone signed with its own key) onto the
/// record this node holds NOW, in one transaction. Only the removal cells are taken from `rec`: its
/// admission cells (which a removal's signature does not cover) are never written, so a leave signed on an
/// older copy cannot roll a newer admission (or its scope) back. No clock comparison is made between the
/// phone's removal time and the admission: the two clocks differ, and this arrives over the phone's own
/// live, authenticated session, so it is its intent to leave now. `false` = already removed. Trust is
/// read through `trusted_baseline` only.
pub fn apply_leave(db: &Db, rec: &Member, me: &str) -> Result<bool> {
    let refuse = |why: &str| {
        tracing::warn!("mesh: refused the leave of {}: {why}", rec.node_id);
        anyhow::anyhow!("the removal record doesn't match this device: {why}")
    };
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let of_mesh: Vec<Member> = list_in(&tx)?.into_iter().filter(|m| m.mesh_id == rec.mesh_id).collect();
        let trusted = patchbay_mesh::member::trusted_baseline(&of_mesh, me);
        let Some(k) = trusted.iter().find(|m| m.node_id == rec.node_id) else {
            return Err(refuse("this node holds no trusted record of it"));
        };
        if k.is_removed() {
            return Ok(false);
        }
        if !k.is_phone() || rec.sign_pub != k.sign_pub || rec.noise_pub != k.noise_pub {
            return Err(refuse("not the phone this node admitted"));
        }
        let mut cur = k.clone();
        cur.removed_by = rec.removed_by.clone();
        cur.removed_at = rec.removed_at;
        cur.removed_sig = rec.removed_sig.clone();
        if !cur.has_left() || !cur.removal_valid(&k.sign_pub) {
            return Err(refuse("it is not the device's own signed leave"));
        }
        if !patchbay_mesh::member::verify_incoming(&trusted, &cur).map_err(|e| refuse(&format!("{e:#}")))? {
            return Err(refuse("its approver is not known here"));
        }
        upsert_in(&tx, &cur)?;
        tx.commit()?;
        Ok(true)
    })
}

/// Change this node's own display name, and nothing else of its record. The name is not covered by the
/// admission or removal signatures, and it syncs as its own cell, so renaming never writes back
/// (and so never restores) an admission or a removal read earlier. Returns whether a row was changed.
pub fn rename(db: &Db, node_id: &str, name: &str) -> Result<bool> {
    Ok(db.with_conn(|c| c.execute("UPDATE mesh_members SET name = ?2 WHERE node_id = ?1", params![node_id, name]))? > 0)
}

/// Store the first record of a mesh this node has just founded (self-signed, not removed), replacing
/// the removed record it held of an earlier mesh, if any; refused while it holds a live one.
pub fn found_mesh(db: &Db, rec: &Member) -> Result<()> {
    if rec.approver != rec.node_id || rec.is_removed() {
        anyhow::bail!("a founding record is self-signed and not removed");
    }
    db.with_conn(|c| {
        let tx = c.transaction()?;
        // Checked here, in the same transaction as the write: a join that completed (or another create)
        // after the caller's own check must not be overwritten by a different mesh's founder record.
        if get_in(&tx, &rec.node_id)?.is_some_and(|k| !k.is_removed()) {
            anyhow::bail!("this node already holds a live membership; leave it first");
        }
        upsert_in(&tx, rec)?;
        Ok(tx.commit()?)
    })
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
    fn a_stale_or_equal_approval_never_overwrites_a_newer_record_a_removal_or_a_narrower_scope() {
        use patchbay_mesh::member::ROLE_REMOTE;
        let (f, p) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let pk = p.sign_pub_hex();
        let tick = || std::thread::sleep(std::time::Duration::from_millis(3));
        // The approval that was delayed: signed first, so older than everything below.
        let stale_unscoped = Member::admit("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE));
        tick();
        let scoped = Member::admit_scoped("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE), Some("own"));
        let bytes = |db: &Db| serde_json::to_string(&get(db, "p").unwrap()).unwrap();

        // Newer scoped record stored: the older, unscoped approval would widen the phone. Refused, row unchanged.
        let db = temp_db();
        store_admitted(&db, &[founder.clone(), scoped.clone()], "f").unwrap();
        let before = bytes(&db);
        let err = admit_checked(&db, &stale_unscoped, "f").unwrap_err();
        assert!(format!("{err:#}").contains("not newer"), "{err:#}");
        assert_eq!(bytes(&db), before, "stored row byte-unchanged");
        assert!(admit_checked(&db, &scoped, "f").is_err(), "the same record again is not newer");
        assert_eq!(bytes(&db), before);

        // A stored removal is not undone by an older or equal approval either.
        let db = temp_db();
        let mut gone = scoped.clone();
        gone.mark_removed("f", &f);
        store_admitted(&db, &[founder.clone(), gone.clone()], "f").unwrap();
        let before = bytes(&db);
        assert!(admit_checked(&db, &stale_unscoped, "f").is_err());
        assert!(admit_checked(&db, &scoped, "f").is_err());
        assert_eq!(bytes(&db), before, "the removal is untouched");

        // A valid, strictly newer re-admission still works, over a removal and over a live record.
        tick();
        let again = Member::admit("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE));
        admit_checked(&db, &again, "f").unwrap();
        assert!(!get(&db, "p").unwrap().unwrap().is_removed());
        assert_eq!(get(&db, "p").unwrap().unwrap().admitted_at, again.admitted_at);
        tick();
        let narrowed = Member::admit_scoped("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE), Some("own"));
        admit_checked(&db, &narrowed, "f").unwrap();
        assert!(get(&db, "p").unwrap().unwrap().is_scoped());

        // An approval whose approver this node does not know, or one for another mesh's members, stores nothing.
        let stranger = Identity::generate().unwrap();
        let by_stranger = Member::admit("zz", &stranger, "mesh", "q", "phone", &stranger.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        assert!(admit_checked(&db, &by_stranger, "f").is_err());
        assert!(get(&db, "q").unwrap().is_none());
    }

    #[test]
    fn removal_is_signed_over_the_current_record_and_a_removed_approver_approves_nothing() {
        use patchbay_mesh::member::ROLE_REMOTE;
        let (f, h, p) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let pk = p.sign_pub_hex();
        let tick = || std::thread::sleep(std::time::Duration::from_millis(3));
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let helper = Member::admit("f", &f, "mesh", "h", "helper", &h.sign_pub_hex(), "n", None);
        let t1 = Member::admit("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE));
        tick();
        let t2 = Member::admit("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE));
        tick();
        let t3 = Member::admit("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE));
        let db = temp_db();
        store_admitted(&db, &[founder.clone(), helper.clone(), t1.clone()], "f").unwrap();
        // The newer admission lands, then a removal: it is signed over T3, not over the T1 read earlier.
        admit_checked(&db, &t3, "f").unwrap();
        let gone = remove_member(&db, "p", "f", &f).unwrap().expect("removed now");
        assert_eq!(gone.admitted_at, t3.admitted_at);
        assert!(remove_member(&db, "p", "f", &f).unwrap().is_none(), "already removed");
        assert!(remove_member(&db, "nobody", "f", &f).is_err());
        // The delayed approval between T1 and T3 cannot undo it.
        let before = serde_json::to_string(&get(&db, "p").unwrap()).unwrap();
        assert!(admit_checked(&db, &t2, "f").is_err());
        assert_eq!(serde_json::to_string(&get(&db, "p").unwrap()).unwrap(), before);

        // An approver removed since the host's own check approves nothing.
        remove_member(&db, "h", "f", &f).unwrap();
        tick();
        let by_removed = Member::admit("h", &h, "mesh", "q", "phone2", &p.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        let err = admit_checked(&db, &by_removed, "f").unwrap_err();
        assert!(format!("{err:#}").contains("approver"), "{err:#}");
        assert!(get(&db, "q").unwrap().is_none());
    }

    fn cells(db: &Db, pk: &str) -> Vec<(String, i64)> {
        db.with_conn(|c| {
            let mut q = c.prepare("SELECT col, hlc FROM sync_clock WHERE tbl = 'mesh_members' AND pk = ?1 ORDER BY col").unwrap();
            q.query_map([pk], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        })
    }

    /// Connection admission: a removal that lands between the check and the write is not written over.
    #[test]
    fn a_connection_admission_cannot_undo_a_removal_that_landed_first() {
        use patchbay_mesh::member::ROLE_REMOTE;
        let (f, c) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let comp = Member::admit("f", &f, "mesh", "c", "desk2", &c.sign_pub_hex(), "n", None);
        let phone = Member::admit("f", &f, "mesh", "p", "phone", &c.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        let db = temp_db();
        store_admitted(&db, &[founder, comp.clone(), phone.clone()], "f").unwrap();
        // The presented records were fine when they were checked; then the removals commit.
        remove_member(&db, "c", "f", &f).unwrap().unwrap();
        remove_member(&db, "p", "f", &f).unwrap().unwrap();
        let before = serde_json::to_string(&list(&db).unwrap()).unwrap();
        for presented in [&comp, &phone] {
            let err = admit_checked(&db, presented, "f").unwrap_err();
            assert!(format!("{err:#}").contains("not newer"), "{err:#}");
        }
        assert_eq!(serde_json::to_string(&list(&db).unwrap()).unwrap(), before, "both removals stand");
        assert!(trusted_get(&db, "c", "f").unwrap().is_none() && trusted_get(&db, "p", "f").unwrap().is_none());
    }

    /// A removed approver mints nothing: a record it signs after its removal is refused, whether it is a fresh
    /// approval or one a device presents on connecting (both go through `admit_checked`). The guard looks at the approver's removal, not at the
    /// record's clock, so a backdated `admitted_at` gains nothing. (Cost, accepted: a member whose approver was
    /// removed before its record reached this node arrives through sync or a fresh approval.)
    #[test]
    fn a_removed_approver_cannot_admit_anyone() {
        use patchbay_mesh::member::ROLE_REMOTE;
        let (f, h, p) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let helper = Member::admit("f", &f, "mesh", "h", "helper", &h.sign_pub_hex(), "n", None);
        let db = temp_db();
        store_admitted(&db, &[founder, helper], "f").unwrap();
        remove_member(&db, "h", "f", &f).unwrap().unwrap();
        let after = Member::admit("h", &h, "mesh", "p", "phone", &p.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        let err = admit_checked(&db, &after, "f").unwrap_err();
        assert!(format!("{err:#}").contains("approver"), "{err:#}");
        assert!(get(&db, "p").unwrap().is_none());
    }

    /// pb-20261204-27: a computer that cannot enforce an observer or a scoped phone is refused BEFORE its
    /// admission is stored, in the same transaction as the write: a refusal leaves no row, and the list
    /// it would have been sent is the one judged.
    #[test]
    fn a_joiner_that_cannot_enforce_a_feature_leaves_no_admission_row() {
        use patchbay_mesh::member::{ROLE_OBSERVER, ROLE_REMOTE};
        let (f, o, s, c) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let observer = Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER));
        let scoped = Member::admit_scoped("f", &f, "mesh", "s", "limited", &s.sign_pub_hex(), "n", Some(ROLE_REMOTE), Some("own"));
        let joiner = Member::admit("f", &f, "mesh", "c", "old-desk", &c.sign_pub_hex(), "n", None);
        let none = JoinerFeatures { observers: false, scopes: false };
        let all = JoinerFeatures { observers: true, scopes: true };
        let rows = |db: &Db| serde_json::to_string(&list(db).unwrap()).unwrap();

        // An observer the joiner cannot enforce, then a scoped phone it cannot enforce.
        for (gated, lacks) in [
            (observer.clone(), JoinerFeatures { observers: false, scopes: true }),
            (scoped.clone(), JoinerFeatures { observers: true, scopes: false }),
        ] {
            let db = temp_db();
            store_admitted(&db, &[founder.clone(), gated.clone()], "f").unwrap();
            let before = rows(&db);
            let err = admit_for_joiner(&db, &joiner, "f", lacks).unwrap_err();
            assert!(format!("{err:#}").contains("must be updated"), "{err:#}");
            assert!(get(&db, "c").unwrap().is_none(), "a refused joiner leaves no admission row");
            assert_eq!(rows(&db), before, "nothing else moved either");
            // With the feature, the same admission is stored and the list it is sent holds it.
            let sent = admit_for_joiner(&db, &joiner, "f", all).unwrap();
            assert!(sent.iter().any(|m| m.node_id == "c") && sent.iter().any(|m| m.node_id == gated.node_id));
            assert!(get(&db, "c").unwrap().is_some());
        }
        // A removed observer is nothing to enforce; a plain mesh needs no feature at all.
        let db = temp_db();
        store_admitted(&db, &[founder.clone(), observer.clone()], "f").unwrap();
        remove_member(&db, "o", "f", &f).unwrap().unwrap();
        admit_for_joiner(&db, &joiner, "f", none).unwrap();
        let plain = temp_db();
        store_admitted(&plain, &[founder.clone()], "f").unwrap();
        admit_for_joiner(&plain, &joiner, "f", none).unwrap();
    }

    /// pb-20261204-23: the refusal for a removed approver is a distinct error the host can tell the device about,
    /// and its reason avoids the word a phone reads as "removed".
    #[test]
    fn a_removed_approver_refusal_is_typed_and_its_device_message_says_what_to_do() {
        let (f, h, p) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let helper = Member::admit("f", &f, "mesh", "h", "helper", &h.sign_pub_hex(), "n", None);
        let db = temp_db();
        store_admitted(&db, &[founder, helper.clone()], "f").unwrap();
        remove_member(&db, "h", "f", &f).unwrap().unwrap();
        let rec = Member::admit("h", &h, "mesh", "p", "phone", &p.sign_pub_hex(), "n", None);
        let err = admit_checked(&db, &rec, "f").unwrap_err();
        assert!(err.downcast_ref::<ApproverNotActive>().is_some(), "{err:#}");
        assert!(format!("{err:#}").contains("approver is not an active member"), "{err:#}");
        // Any other refusal is not that error.
        let not_newer = admit_checked(&db, &helper, "f").unwrap_err();
        assert!(not_newer.downcast_ref::<ApproverNotActive>().is_none() && format!("{not_newer:#}").contains("not newer"), "{not_newer:#}");
        assert!(APPROVER_NOT_ACTIVE_REASON.contains("approve this device again") && !APPROVER_NOT_ACTIVE_REASON.contains("removed"));
    }

    /// Rename: only the name cell is written, so a removal that landed after the caller read its record stays.
    #[test]
    fn a_rename_writes_the_name_cell_only_and_never_restores_a_removal() {
        let (f, h) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let helper = Member::admit("f", &f, "mesh", "h", "helper", &h.sign_pub_hex(), "n", None);
        let db = temp_db();
        store_admitted(&db, &[founder, helper], "f").unwrap();
        let stale_read = get(&db, "h").unwrap().unwrap();
        assert!(!stale_read.is_removed());
        // The removal lands after that read; the rename then runs.
        remove_member(&db, "h", "f", &f).unwrap().unwrap();
        let removed = get(&db, "h").unwrap().unwrap();
        let clocks_before = cells(&db, "h");
        std::thread::sleep(std::time::Duration::from_millis(3));
        assert!(rename(&db, "h", "helper (renamed)").unwrap());
        let after = get(&db, "h").unwrap().unwrap();
        assert!(after.is_removed(), "the removal was not restored away");
        assert_eq!(Member { name: removed.name.clone(), ..after.clone() }, removed, "nothing but the name changed");
        assert_eq!(after.name, "helper (renamed)");
        // And it syncs as its own cell: only `name` moved on the clock.
        let moved: Vec<String> = cells(&db, "h")
            .into_iter()
            .filter(|(col, hlc)| clocks_before.iter().find(|(c, _)| c == col).is_none_or(|(_, old)| old != hlc))
            .map(|(col, _)| col)
            .collect();
        assert_eq!(moved, vec!["name".to_string()]);
        assert!(!rename(&db, "nobody", "x").unwrap());
    }

    /// A phone's leave is applied onto the record this node holds NOW: only its removal cells are taken, so one
    /// signed on an older copy cannot roll a newer admission (or its scope) back, whatever the two clocks say.
    #[test]
    fn a_delayed_leave_cannot_roll_back_a_newer_admission() {
        use patchbay_mesh::member::ROLE_REMOTE;
        let (f, p) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let pk = p.sign_pub_hex();
        let tick = || std::thread::sleep(std::time::Duration::from_millis(3));
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let t1 = Member::admit("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE));
        tick();
        // The phone leaves (signed on its copy of the T1 admission) ...
        let mut early_leave = t1.clone();
        early_leave.mark_removed("p", &p);
        tick();
        // ... but a newer admission got here first.
        let t3 = Member::admit_scoped("f", &f, "mesh", "p", "phone", &pk, "n", Some(ROLE_REMOTE), Some("own"));
        let db = temp_db();
        store_admitted(&db, &[founder.clone(), t1.clone()], "f").unwrap();
        admit_checked(&db, &t3, "f").unwrap();
        // It arrives over the phone's own live session: applied, but only the removal cells are taken. The
        // admission cells stay T3's (not T1's), the scope is kept, and nothing is rolled back.
        assert!(apply_leave(&db, &early_leave, "f").unwrap());
        let now = get(&db, "p").unwrap().unwrap();
        assert!(now.has_left());
        assert_eq!((now.admitted_at, now.sig.as_str(), now.scope.as_deref()), (t3.admitted_at, t3.sig.as_str(), Some("own")));
        assert_ne!(now.admitted_at, t1.admitted_at);
        assert!(!apply_leave(&db, &early_leave, "f").unwrap(), "already removed: nothing to do");
        // Not a phone this node admitted, or someone else's signature: refused.
        let imposter = Identity::generate().unwrap();
        let mut forged = t1.clone();
        forged.mark_removed("p", &imposter);
        let db2 = temp_db();
        store_admitted(&db2, &[founder, t1.clone()], "f").unwrap();
        assert!(apply_leave(&db2, &forged, "f").is_err());
        assert!(!get(&db2, "p").unwrap().unwrap().is_removed());
    }

    /// Founding a mesh replaces a removed record of an earlier one, and refuses to overwrite a live one.
    #[test]
    fn founding_a_mesh_never_overwrites_a_live_membership() {
        let (f, g) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let db = temp_db();
        let first = Member::admit("f", &f, "mesh-1", "f", "founder", &f.sign_pub_hex(), "n", None);
        found_mesh(&db, &first).unwrap();
        let second = Member::admit("f", &f, "mesh-2", "f", "founder", &f.sign_pub_hex(), "n", None);
        let err = found_mesh(&db, &second).unwrap_err();
        assert!(format!("{err:#}").contains("live membership"), "{err:#}");
        assert_eq!(get(&db, "f").unwrap().unwrap().mesh_id, "mesh-1", "the live membership stands");
        // Not self-signed, or already removed: not a founding record.
        let joined = Member::admit("g", &g, "mesh-2", "f", "founder", &f.sign_pub_hex(), "n", None);
        assert!(found_mesh(&temp_db(), &joined).is_err());
        // After leaving (its own record removed), a new mesh can be founded.
        remove_member(&db, "f", "f", &f).unwrap().unwrap();
        found_mesh(&db, &second).unwrap();
        assert_eq!(get(&db, "f").unwrap().unwrap().mesh_id, "mesh-2");
    }

    /// The single-writer rule, kept by grep: outside this file and sync apply, no production code writes
    /// `mesh_members` (a bare upsert, an unsynced one, or SQL). `upsert` is also test-only, so a new caller
    /// would not even build; this catches SQL, and the day someone un-gates it.
    #[test]
    fn nothing_outside_members_rs_and_sync_writes_mesh_members() {
        // Everything under a `#[cfg(test)]` item is skipped: from the attribute to the closing brace
        // at the attribute's own indentation (the sources are rustfmt-ed), or to the `;` of a one-liner.
        fn strip_cfg_test(src: &str) -> String {
            let mut out = String::new();
            let mut skip_indent: Option<usize> = None;
            let mut pending: Option<usize> = None;
            for line in src.lines() {
                let indent = line.len() - line.trim_start().len();
                let t = line.trim();
                if let Some(n) = skip_indent {
                    if indent == n && t.starts_with('}') {
                        skip_indent = None;
                    }
                    continue;
                }
                if let Some(n) = pending {
                    if t.starts_with("#[") {
                        continue;
                    }
                    pending = None;
                    if t.ends_with(';') {
                        continue;
                    }
                    if !t.ends_with('}') {
                        skip_indent = Some(n);
                    }
                    continue;
                }
                if t.starts_with("#[cfg(test)]") {
                    pending = Some(indent);
                    continue;
                }
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        let needles = ["members::upsert", "upsert_in(", "INTO mesh_members", "UPDATE mesh_members", "DELETE FROM mesh_members"];
        // The scanner itself: a test-only caller is skipped, a production one is found.
        let sample = "fn a() {\n    members::upsert(x);\n}\n#[cfg(test)]\nmod t {\n    fn b() {\n        members::upsert(\"}\");\n    }\n}\n#[cfg(test)]\nuse x::upsert_in;\nfn c() {}\n";
        let stripped = strip_cfg_test(sample);
        assert_eq!(stripped.matches("members::upsert").count(), 1, "{stripped}");
        assert!(stripped.contains("fn c()") && !stripped.contains("upsert_in"), "{stripped}");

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
        let mut files = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        assert!(files.len() > 50, "found the sources");
        let mut bad = Vec::new();
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            let rel = f.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap().to_string_lossy().into_owned();
            if ["members.rs", "sync.rs", "node_tests.rs", "mesh_app_tests.rs"].contains(&name.as_str()) {
                continue;
            }
            let text = strip_cfg_test(&std::fs::read_to_string(&f).unwrap());
            let lower = text.to_lowercase();
            for n in needles {
                if lower.contains(&n.to_lowercase()) {
                    bad.push(format!("{rel}: {n}"));
                }
            }
        }
        assert!(bad.is_empty(), "only members.rs and sync apply may write mesh_members: {bad:?}");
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
