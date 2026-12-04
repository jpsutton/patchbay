//! Signed admission and removal records for mesh members.

use serde::{Deserialize, Serialize};

use crate::keys::{Identity, verify};

/// Role of a phone (or other client) that only drives other members' work.
pub const ROLE_REMOTE: &str = "remote";
/// Role of a read-only phone: it may only call the gateway's observer allowlist.
pub const ROLE_OBSERVER: &str = "observer";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub node_id: String,
    pub name: String,
    pub sign_pub: String,
    pub noise_pub: String,
    pub mesh_id: String,
    pub approver: String,
    pub admitted_at: i64,
    pub sig: String,
    pub removed_by: Option<String>,
    pub removed_at: Option<i64>,
    pub removed_sig: Option<String>,
    /// `None` for a full member, [`ROLE_REMOTE`] for a remote-only one. Signed with the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// What a [`ROLE_REMOTE`] phone may do (see [`crate::scope`]); `None` is full access, as before
    /// scopes. Signed with the record. Only a remote phone may carry one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

impl Member {
    pub fn is_removed(&self) -> bool {
        self.removed_at.is_some()
    }

    /// It removed itself: the member chose to leave.
    pub fn has_left(&self) -> bool {
        self.is_removed() && self.removed_by.as_deref() == Some(self.node_id.as_str())
    }

    /// A phone that may drive other members' work. Not an observer.
    pub fn is_remote(&self) -> bool {
        self.role.as_deref() == Some(ROLE_REMOTE)
    }

    pub fn is_observer(&self) -> bool {
        self.role.as_deref() == Some(ROLE_OBSERVER)
    }

    /// Any non-computer member (remote or observer): holds no keys, syncs nothing.
    pub fn is_phone(&self) -> bool {
        self.is_remote() || self.is_observer()
    }

    /// `None`, remote or observer. Anything else is a role this build can't enforce.
    pub fn role_known(&self) -> bool {
        matches!(self.role.as_deref(), None | Some(ROLE_REMOTE) | Some(ROLE_OBSERVER))
    }

    /// Whether the scope is one this build reads and belongs on this record: none, or a valid one on
    /// a remote phone. A computer or observer with a scope, and any unreadable text, are refused.
    pub fn scope_valid(&self) -> bool {
        match &self.scope {
            None => true,
            Some(s) => self.role.as_deref() == Some(ROLE_REMOTE) && crate::scope::Scope::parse(s).is_ok(),
        }
    }

    pub fn is_scoped(&self) -> bool {
        self.scope.is_some()
    }

    fn admit_bytes(&self) -> Vec<u8> {
        let mut s = format!(
            "patchbay-admit\n{}\n{}\n{}\n{}\n{}\n{}",
            self.mesh_id, self.node_id, self.sign_pub, self.noise_pub, self.approver, self.admitted_at
        );
        // Full members' records predate roles; only a role adds a line, so their signatures hold.
        if let Some(r) = &self.role {
            s.push_str("\nrole=");
            s.push_str(r);
        }
        // Likewise a scope adds a line only when there is one.
        if let Some(sc) = &self.scope {
            s.push_str("\nscope=");
            s.push_str(sc);
        }
        s.into_bytes()
    }

    fn remove_bytes(&self) -> Vec<u8> {
        format!(
            "patchbay-remove\n{}\n{}\n{}\n{}",
            self.mesh_id,
            self.node_id,
            self.removed_by.as_deref().unwrap_or_default(),
            self.removed_at.unwrap_or_default()
        )
        .into_bytes()
    }

    /// A new record for `node`, signed by `approver` (who is `node` itself when founding a mesh).
    #[allow(clippy::too_many_arguments)]
    pub fn admit(
        approver_id: &str,
        approver: &Identity,
        mesh_id: &str,
        node_id: &str,
        name: &str,
        sign_pub: &str,
        noise_pub: &str,
        role: Option<&str>,
    ) -> Self {
        Self::admit_scoped(approver_id, approver, mesh_id, node_id, name, sign_pub, noise_pub, role, None)
    }

    /// [`Member::admit`] with a scope signed into the record.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_scoped(
        approver_id: &str,
        approver: &Identity,
        mesh_id: &str,
        node_id: &str,
        name: &str,
        sign_pub: &str,
        noise_pub: &str,
        role: Option<&str>,
        scope: Option<&str>,
    ) -> Self {
        let mut m = Member {
            node_id: node_id.to_owned(),
            name: name.to_owned(),
            sign_pub: sign_pub.to_owned(),
            noise_pub: noise_pub.to_owned(),
            mesh_id: mesh_id.to_owned(),
            approver: approver_id.to_owned(),
            admitted_at: now_ms(),
            sig: String::new(),
            removed_by: None,
            removed_at: None,
            removed_sig: None,
            role: role.map(str::to_owned),
            scope: scope.map(str::to_owned),
        };
        m.sig = approver.sign(&m.admit_bytes());
        m
    }

    /// Make this admission newer than a record already stored for the node (`stored_admitted_at`),
    /// whatever this host's clock says: a rejoin needs a newer `admitted_at` than the removed record's
    /// (see [`verify_incoming`]), and a host whose clock is behind would otherwise be refused. That
    /// is `max(now, stored + 1)`. `approver` is the key that signed it; the signature is redone only
    /// when the time moves. Fails when there is no later time to use (a stored `i64::MAX`).
    pub fn admitted_after(mut self, approver: &Identity, stored_admitted_at: i64) -> anyhow::Result<Self> {
        if self.admitted_at <= stored_admitted_at {
            self.admitted_at = stored_admitted_at
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("the stored admission of {} cannot be replaced by a newer one", self.node_id))?;
            self.sig = approver.sign(&self.admit_bytes());
        }
        Ok(self)
    }

    pub fn mark_removed(&mut self, by_id: &str, by: &Identity) {
        self.removed_by = Some(by_id.to_owned());
        self.removed_at = Some(now_ms());
        self.removed_sig = Some(by.sign(&self.remove_bytes()));
    }

    /// The admission is signed by `approver_sign_pub` (or self-signed for a founder).
    pub fn admission_valid(&self, approver_sign_pub: &str) -> bool {
        verify(approver_sign_pub, &self.admit_bytes(), &self.sig)
    }

    pub fn removal_valid(&self, remover_sign_pub: &str) -> bool {
        match &self.removed_sig {
            Some(sig) => verify(remover_sign_pub, &self.remove_bytes(), sig),
            None => false,
        }
    }
}

/// Why a phone-signed admission is refused. Only computers approve: a lost phone must not be
/// able to mint a full member that outlives the phone's removal.
pub const PHONE_CANNOT_APPROVE: &str = "a phone can't approve members; approve on a computer";

/// Check `m` against records already trusted (`known`), without a database. `Ok(false)` = its
/// approver or remover isn't among them yet.
pub fn verify_against(known: &[Member], m: &Member) -> anyhow::Result<bool> {
    // Fail closed: a future role would otherwise be treated as a full member here.
    if !m.role_known() {
        anyhow::bail!("unknown role {:?} for {}", m.role, m.node_id);
    }
    // A removal is its three fields together; `is_removed` reads only one of them.
    if m.removed_at.is_some() != m.removed_by.is_some() || m.removed_by.is_some() != m.removed_sig.is_some() {
        anyhow::bail!("partial removal fields for {}", m.node_id);
    }
    // Fail closed the same way: a scope this build can't read must not be taken as full access.
    if !m.scope_valid() {
        anyhow::bail!("unknown or misplaced scope {:?} for {}", m.scope, m.node_id);
    }
    let key_of = |id: &str| known.iter().find(|x| x.node_id == id).map(|x| x.sign_pub.clone());
    let approver_key = if m.approver == m.node_id {
        let founder = known.iter().filter(|x| x.mesh_id == m.mesh_id).min_by_key(|x| x.admitted_at);
        match founder {
            Some(f) if f.node_id != m.node_id => anyhow::bail!("self-signed record for a non-founder"),
            _ => m.sign_pub.clone(),
        }
    } else {
        // A phone (remote or observer) never approves, whatever role the record admits.
        if known.iter().any(|x| x.node_id == m.approver && x.is_phone()) {
            anyhow::bail!("{}: {PHONE_CANNOT_APPROVE}", m.node_id);
        }
        match key_of(&m.approver) {
            Some(k) => k,
            None => return Ok(false),
        }
    };
    if !m.admission_valid(&approver_key) {
        anyhow::bail!("bad admission signature for {}", m.node_id);
    }
    if let Some(by) = &m.removed_by {
        let key = if by == &m.node_id {
            m.sign_pub.clone()
        } else {
            if known.iter().any(|x| &x.node_id == by && x.is_phone()) {
                anyhow::bail!("{} was removed by a phone", m.node_id);
            }
            match key_of(by) {
                Some(k) => k,
                None => return Ok(false),
            }
        };
        if !m.removal_valid(&key) {
            anyhow::bail!("bad removal signature for {}", m.node_id);
        }
    }
    Ok(true)
}

/// [`verify_against`] for a record that arrives from outside (sync, a host's list), with the rules
/// the signature alone does not give:
///  - a record of a mesh this node does not belong to is refused;
///  - the keys of a member this node already knows never change (a signature made with the new key
///    would verify on its own, so anyone able to sign a record could take the identity over; and
///    descendants' admissions are checked against their approver's current key). A node id comes
///    from one install's keys, so a real rejoin keeps them;
///  - the founder, once known, stays self-signed: a removed founder is not re-admitted by a descendant
///    (that would be a cycle with no root);
///  - a removal is only undone by a fresh signed admission (a newer `admitted_at` than the one it
///    replaces, so an old admission replayed after a removal does not count), never by cells that
///    clear it.
/// `Ok(false)` = its approver or remover isn't known yet.
pub fn verify_incoming(known: &[Member], m: &Member) -> anyhow::Result<bool> {
    if !known.is_empty() && !known.iter().any(|k| k.mesh_id == m.mesh_id) {
        anyhow::bail!("{} belongs to another mesh", m.node_id);
    }
    if let Some(k) = known.iter().find(|k| k.node_id == m.node_id) {
        if k.sign_pub != m.sign_pub || k.noise_pub != m.noise_pub {
            anyhow::bail!("the keys of {} cannot change", m.node_id);
        }
        // The founder is the root of every chain: re-admitting it under another member's signature
        // would make that member's own admission (signed by the founder) a cycle with no root.
        if k.approver == k.node_id && m.approver != m.node_id {
            anyhow::bail!("the founder {} cannot be re-admitted by another member", m.node_id);
        }
        // Admission history only moves forward, removed or not: an older record replayed first would
        // otherwise lower the bar a later replay has to clear.
        if m.admitted_at < k.admitted_at {
            anyhow::bail!("an older admission of {} cannot replace a newer one", m.node_id);
        }
        if k.is_removed() && !m.is_removed() && (m.sig == k.sig || m.admitted_at <= k.admitted_at) {
            anyhow::bail!("the removal of {} cannot be undone without a new admission", m.node_id);
        }
    }
    verify_against(known, m)
}

/// What a node may treat as trusted out of the rows it already stores: those that verify in chain
/// order from its own root. The root is the founder `me`'s approver links lead to; a node with no
/// row of its own (and only such a node) falls back to the earliest self-signed row, which is the founder rule
/// [`verify_against`] uses. Rows stored before records were verified on arrival, and that do not
/// verify, are left out rather than made anchors for what arrives next.
pub fn trusted_baseline(stored: &[Member], me: &str) -> Vec<Member> {
    let by = |id: &str| stored.iter().find(|m| m.node_id == id);
    let mut known: Vec<Member> = Vec::new();
    let mut root: Option<&Member> = None;
    if let Some(mut cur) = by(me) {
        for _ in 0..=stored.len() {
            if cur.approver == cur.node_id {
                root = Some(cur);
                break;
            }
            match by(&cur.approver) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    // I have a row but my chain does not reach a root: nothing here can be trusted, and falling back
    // to some other founder would let an unrelated one stand in for mine.
    if root.is_none() && by(me).is_some() {
        return Vec::new();
    }
    if let Some(r) = root {
        // The root's own admission anchors the chain. Its removal (a descendant may have removed it)
        // is not what makes it the root, and checking it would need the chain we are building.
        let mut admission = r.clone();
        admission.removed_by = None;
        admission.removed_at = None;
        admission.removed_sig = None;
        if !matches!(verify_incoming(&[], &admission), Ok(true)) {
            return Vec::new();
        }
        known.push(r.clone());
    }
    let mut pending: Vec<&Member> = stored.iter().filter(|m| root.is_none_or(|r| r.node_id != m.node_id)).collect();
    loop {
        let before = pending.len();
        pending.retain(|m| match verify_incoming(&known, m) {
            Ok(true) => {
                known.push((*m).clone());
                false
            }
            _ => true,
        });
        if pending.is_empty() || pending.len() == before {
            break;
        }
    }
    // The root was anchored on its admission alone; its removal (if any) is trusted only once it
    // verifies against the chain built under it, else the row is carried without it.
    if let Some(r) = root {
        if r.is_removed() && !matches!(verify_against(&known, r), Ok(true)) {
            if let Some(k) = known.iter_mut().find(|k| k.node_id == r.node_id) {
                k.removed_by = None;
                k.removed_at = None;
                k.removed_sig = None;
            }
        }
    }
    known
}

/// Verify a batch of records in chain order before any of them is stored (founder first, then each
/// record against the ones already verified), whatever order the batch arrives in. `trusted` is what
/// the node already holds; a batch record replaces its own older version once it verifies. All or
/// nothing: `Err(node_id)` names the first record that failed (bad signature, unknown role, an
/// approver that never shows up, a repeated node, or a mesh the node does not belong to).
pub fn verify_chain(trusted: &[Member], batch: &[Member]) -> Result<(), String> {
    let mut known: Vec<Member> = trusted.to_vec();
    for (i, m) in batch.iter().enumerate() {
        if batch[..i].iter().any(|b| b.node_id == m.node_id) {
            return Err(m.node_id.clone());
        }
    }
    // Admissions first, then removals. A removal is signed by another member whose own admission
    // may trace back to the member being removed (the founder removed by a descendant), so a new
    // record is first admitted without its removal; the removal is checked once the chain stands.
    let is_new = |m: &Member| !trusted.iter().any(|t| t.node_id == m.node_id);
    let admission = |m: &Member| {
        let mut a = m.clone();
        if is_new(m) {
            a.removed_by = None;
            a.removed_at = None;
            a.removed_sig = None;
        }
        a
    };
    let mut pending: Vec<&Member> = batch.iter().collect();
    while !pending.is_empty() {
        let mut next = Vec::new();
        let mut progressed = false;
        for m in pending {
            let a = admission(m);
            match verify_incoming(&known, &a) {
                Ok(true) => {
                    known.retain(|k| k.node_id != m.node_id);
                    known.push(a);
                    progressed = true;
                }
                Ok(false) => next.push(m),
                Err(_) => return Err(m.node_id.clone()),
            }
        }
        if !progressed {
            return Err(next[0].node_id.clone());
        }
        pending = next;
    }
    let has_removal = |m: &Member| m.removed_by.is_some() || m.removed_at.is_some() || m.removed_sig.is_some();
    for m in batch.iter().filter(|m| has_removal(m) && is_new(m)) {
        if !matches!(verify_incoming(&known, m), Ok(true)) {
            return Err(m.node_id.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_is_signed() {
        let a = Identity::generate().unwrap();
        let mut m = Member::admit("a", &a, "mesh", "p", "phone", "s", "n", Some(ROLE_REMOTE));
        assert!(m.admission_valid(&a.sign_pub_hex()));
        m.role = None;
        assert!(!m.admission_valid(&a.sign_pub_hex()), "dropping the role must break the signature");
        let full = Member::admit("a", &a, "mesh", "d", "desk", "s", "n", None);
        assert!(full.admission_valid(&a.sign_pub_hex()));
        assert!(!full.is_remote());
    }

    #[test]
    fn observer_is_signed_a_phone_and_not_remote() {
        let a = Identity::generate().unwrap();
        let mut m = Member::admit("a", &a, "mesh", "p", "phone", "s", "n", Some(ROLE_OBSERVER));
        assert!(m.admission_valid(&a.sign_pub_hex()));
        assert!(m.is_observer() && m.is_phone() && !m.is_remote());
        m.role = Some(ROLE_REMOTE.into());
        assert!(!m.admission_valid(&a.sign_pub_hex()), "upgrading observer to remote must break the signature");
    }

    #[test]
    fn scope_is_signed_and_an_unscoped_record_keeps_its_signature_bytes() {
        let a = Identity::generate().unwrap();
        let mut m = Member::admit_scoped("a", &a, "mesh", "p", "phone", "s", "n", Some(ROLE_REMOTE), Some("own"));
        assert!(m.admission_valid(&a.sign_pub_hex()) && m.is_scoped());
        let own = m.clone();
        m.scope = None;
        assert!(!m.admission_valid(&a.sign_pub_hex()), "dropping the scope must break the signature");
        let mut wider = own.clone();
        wider.scope = Some("folders:/".into());
        assert!(!wider.admission_valid(&a.sign_pub_hex()), "changing the scope must break the signature");
        // A record without a scope signs exactly the bytes records signed before scopes existed.
        let plain = Member::admit("a", &a, "mesh", "p", "phone", "s", "n", Some(ROLE_REMOTE));
        let legacy = format!("patchbay-admit\n{}\n{}\n{}\n{}\n{}\n{}\nrole=remote", "mesh", "p", "s", "n", "a", plain.admitted_at);
        assert!(verify(&a.sign_pub_hex(), legacy.as_bytes(), &plain.sig));
        assert!(!plain.is_scoped());
        // A serialized old record (no `scope` key) reads as unscoped, and an unscoped one writes no key.
        assert!(!serde_json::to_string(&plain).unwrap().contains("scope"));
        let back: Member = serde_json::from_str(&serde_json::to_string(&plain).unwrap()).unwrap();
        assert!(back.scope.is_none() && back.admission_valid(&a.sign_pub_hex()));
    }

    #[test]
    fn an_unknown_or_misplaced_scope_is_refused_never_read_as_full_access() {
        let a = Identity::generate().unwrap();
        let founder = Member::admit("f", &a, "mesh", "f", "desk", &a.sign_pub_hex(), "n", None);
        let ok = Member::admit_scoped("f", &a, "mesh", "p", "phone", "s", "n", Some(ROLE_REMOTE), Some("own"));
        assert!(verify_against(&[founder.clone()], &ok).unwrap());
        for (role, scope) in [
            (Some(ROLE_REMOTE), "superuser"),
            (Some(ROLE_REMOTE), "all"),
            (Some(ROLE_REMOTE), "folders:relative"),
            (None, "own"),                 // a computer has no scope
            (Some(ROLE_OBSERVER), "read"), // an observer has none either
        ] {
            let bad = Member::admit_scoped("f", &a, "mesh", "q", "x", "s", "n", role, Some(scope));
            assert!(!bad.scope_valid(), "{role:?} {scope}");
            assert!(verify_against(&[founder.clone()], &bad).is_err(), "{role:?} {scope} must not verify");
        }
    }

    #[test]
    fn unknown_role_is_refused() {
        let a = Identity::generate().unwrap();
        let founder = Member::admit("f", &a, "mesh", "f", "desk", &a.sign_pub_hex(), "n", None);
        let ok = Member::admit("f", &a, "mesh", "p", "phone", "s", "n", Some(ROLE_OBSERVER));
        assert!(verify_against(&[founder.clone()], &ok).unwrap());
        let odd = Member::admit("f", &a, "mesh", "q", "phone", "s", "n", Some("auditor"));
        assert!(!odd.role_known());
        assert!(verify_against(&[founder], &odd).is_err(), "a role this build can't enforce must not verify");
    }

    #[test]
    fn a_phone_cannot_approve_anyone() {
        let f = Identity::generate().unwrap();
        let p = Identity::generate().unwrap();
        let founder = Member::admit("f", &f, "mesh", "f", "desk", &f.sign_pub_hex(), "n", None);
        let phone = Member::admit("f", &f, "mesh", "r", "phone", &p.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        let known = [founder.clone(), phone];
        let computer = Member::admit("r", &p, "mesh", "c", "desk2", "s", "n", None);
        let other_phone = Member::admit("r", &p, "mesh", "q", "phone2", "s", "n", Some(ROLE_REMOTE));
        for rec in [&computer, &other_phone] {
            let e = verify_against(&known, rec).unwrap_err().to_string();
            assert!(e.contains(PHONE_CANNOT_APPROVE), "{e}");
        }
        let by_computer = Member::admit("f", &f, "mesh", "c", "desk2", "s", "n", None);
        assert!(verify_against(&known, &by_computer).unwrap());
    }

    #[test]
    fn an_observer_cannot_mint_or_remove_members() {
        let f = Identity::generate().unwrap();
        let o = Identity::generate().unwrap();
        let founder = Member::admit("f", &f, "mesh", "f", "desk", &f.sign_pub_hex(), "n", None);
        let obs = Member::admit("f", &f, "mesh", "o", "viewer", &o.sign_pub_hex(), "n", Some(ROLE_OBSERVER));
        let known = [founder.clone(), obs.clone()];
        let phone = Member::admit("f", &f, "mesh", "r", "phone", &o.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        let by_phone = Member::admit("r", &o, "mesh", "x", "desk2", "s", "n", None);
        assert!(verify_against(&[founder.clone(), phone], &by_phone).is_err(), "a phone-signed admission must not verify");
        let forged = Member::admit("o", &o, "mesh", "x", "desk2", "s", "n", None);
        assert!(verify_against(&known, &forged).is_err(), "an observer-signed admission must not verify");
        let mut other = Member::admit("f", &f, "mesh", "d", "desk3", "s", "n", None);
        other.mark_removed("o", &o);
        assert!(verify_against(&[founder.clone(), obs.clone(), other.clone()], &other).is_err());
        let mut left = obs.clone();
        left.mark_removed("o", &o);
        assert!(verify_against(&[founder.clone(), obs], &left).unwrap(), "an observer may still remove itself");
        // A remote phone can't remove another member either.
        let rp = Member::admit("f", &f, "mesh", "r", "phone", &o.sign_pub_hex(), "n", Some(ROLE_REMOTE));
        let mut gone = Member::admit("f", &f, "mesh", "d", "desk3", "s", "n", None);
        gone.mark_removed("r", &o);
        assert!(verify_against(&[founder, rp, gone.clone()], &gone).is_err());
    }
    fn chain() -> (Identity, Identity, Identity, Vec<Member>) {
        let (f, a, b) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
        let founder = Member::admit("f", &f, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        let ma = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        let mb = Member::admit("a", &a, "mesh", "b", "b", &b.sign_pub_hex(), "n", None);
        (f, a, b, vec![founder, ma, mb])
    }

    #[test]
    fn a_chain_verifies_in_any_order_and_a_broken_one_names_its_node() {
        let (f, _a, _b, recs) = chain();
        assert!(verify_chain(&[], &recs).is_ok());
        let mut rev = recs.clone();
        rev.reverse();
        assert!(verify_chain(&[], &rev).is_ok(), "chain order is found, not assumed");
        // Without the founder nobody's approver is known: refused.
        assert_eq!(verify_chain(&[], &recs[1..]).unwrap_err(), "a");
        // A forged signature anywhere refuses the lot.
        let mut forged = recs.clone();
        forged[2].sig = forged[1].sig.clone();
        assert_eq!(verify_chain(&[], &forged).unwrap_err(), "b");
        // A second self-signed record for a non-founder is refused.
        let evil = Identity::generate().unwrap();
        let usurper = Member::admit("e", &evil, "mesh", "e", "evil", &evil.sign_pub_hex(), "n", None);
        let mut with = recs.clone();
        with.push(usurper);
        assert_eq!(verify_chain(&[], &with).unwrap_err(), "e");
        // A record of another mesh is refused once the node has one; the same node twice is too.
        let other = Member::admit("o", &evil, "other", "o", "o", &evil.sign_pub_hex(), "n", None);
        assert_eq!(verify_chain(&recs, &[other]).unwrap_err(), "o");
        assert_eq!(verify_chain(&[], &[recs[0].clone(), recs[0].clone()]).unwrap_err(), "f");
        // Removal records follow the same rule.
        let mut left = recs[1].clone();
        left.mark_removed("f", &f);
        assert!(verify_chain(&recs, &[left.clone()]).is_ok());
        left.removed_sig = Some(recs[1].sig.clone());
        assert_eq!(verify_chain(&recs, &[left]).unwrap_err(), "a");
    }
    #[test]
    fn a_founders_key_cannot_be_replaced_and_unverified_stored_rows_are_not_trusted() {
        let (_, _, _, recs) = chain();
        // The founder's record rewritten with an attacker's key, self-signed: refused.
        let evil = Identity::generate().unwrap();
        let takeover = Member::admit("f", &evil, "mesh", "f", "founder", &evil.sign_pub_hex(), "n", None);
        assert!(verify_against(&recs, &takeover).unwrap(), "the signature alone would pass");
        assert!(verify_incoming(&recs, &takeover).is_err());
        assert_eq!(verify_chain(&recs, &[takeover]).unwrap_err(), "f");
        // Rows that were stored without being verified do not become anchors.
        let mut stored = recs.clone();
        stored[2].sig = stored[1].sig.clone();
        let base = trusted_baseline(&stored, "");
        assert_eq!(base.iter().map(|m| m.node_id.as_str()).collect::<Vec<_>>(), ["f", "a"]);
        assert_eq!(trusted_baseline(&recs, "").len(), 3);
    }
    #[test]
    fn a_member_cannot_swap_keys_or_clear_a_removal_and_the_baseline_follows_my_own_chain() {
        let (f, a, _b, recs) = chain();
        // Any member able to sign cannot re-key the founder (or anyone) through an admission.
        let evil = Identity::generate().unwrap();
        let swap = Member::admit("a", &a, "mesh", "f", "founder", &evil.sign_pub_hex(), "n", None);
        assert!(verify_against(&recs, &swap).unwrap(), "the signature alone would pass");
        assert!(verify_incoming(&recs, &swap).is_err());
        // A removal is not undone by cells that clear it...
        let mut removed = recs[1].clone();
        removed.mark_removed("f", &f);
        let mut known = recs.clone();
        known[1] = removed.clone();
        let mut cleared = recs[1].clone();
        cleared.removed_by = None;
        cleared.removed_at = None;
        cleared.removed_sig = None;
        assert!(verify_incoming(&known, &cleared).is_err(), "unsigned un-removal");
        // ...only by a fresh admission (a new signature, later than the one it replaces), same keys.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newkeys = Identity::generate().unwrap();
        let rekeyed = Member::admit("f", &f, "mesh", "a", "a", &newkeys.sign_pub_hex(), "n", None);
        assert!(verify_incoming(&known, &rekeyed).is_err(), "a rejoin keeps its keys");
        let again = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        assert!(verify_incoming(&known, &again).unwrap());
        assert!(verify_chain(&known, &[again.clone()]).is_ok());
        // Two cycles later, an admission from the first one replayed is not a fresh admission.
        let mut again_removed = again.clone();
        again_removed.mark_removed("f", &f);
        let mut known2 = recs.clone();
        known2[1] = again_removed;
        let mut replay = recs[1].clone();
        replay.removed_by = None;
        replay.removed_at = None;
        replay.removed_sig = None;
        assert!(verify_incoming(&known2, &replay).is_err(), "old admission replayed after a removal");
        // A removal timestamp without its signature is not a removal.
        let mut partial = recs[1].clone();
        partial.removed_at = Some(1);
        assert!(verify_against(&recs, &partial).is_err());
        // A poisoned self-signed row that sorts first is not the anchor when I have my own chain.
        let p = Identity::generate().unwrap();
        let poison = Member::admit("p", &p, "mesh", "p", "poison", &p.sign_pub_hex(), "n", None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let (_, _, _, later) = chain();
        let mut stored = vec![poison];
        stored.extend(later.clone());
        stored.sort_by_key(|m| m.admitted_at);
        assert_eq!(stored[0].node_id, "p");
        let base: Vec<String> = trusted_baseline(&stored, "b").into_iter().map(|m| m.node_id).collect();
        assert!(!base.contains(&"p".to_string()) && base.len() == 3, "{base:?}");
    }
    #[test]
    fn a_rejoin_approved_by_a_host_with_a_slow_clock_is_still_newer_than_the_removed_record() {
        let (f, a, _b, recs) = chain();
        // The removed record was admitted by a host whose clock ran an hour ahead of this one's.
        let mut ahead = recs[1].clone();
        ahead.admitted_at = now_ms() + 3_600_000;
        ahead.sig = f.sign(&ahead.admit_bytes());
        ahead.mark_removed("f", &f);
        let mut known = recs.clone();
        known[1] = ahead.clone();
        // A plain admission now is older than the stored one and is refused...
        let plain = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        assert!(verify_incoming(&known, &plain).is_err(), "the slow clock alone fails the rejoin");
        // ...max(now, stored + 1) is accepted, and verifies as a whole list on another member.
        let fixed = plain.clone().admitted_after(&f, ahead.admitted_at).unwrap();
        assert_eq!(fixed.admitted_at, ahead.admitted_at + 1);
        assert!(verify_incoming(&known, &fixed).unwrap());
        assert!(verify_chain(&known, &[fixed.clone()]).is_ok());
        // The normal case is unchanged: a clock past the stored record keeps `now` and its signature.
        let old = recs[1].admitted_at;
        std::thread::sleep(std::time::Duration::from_millis(2));
        let normal = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        let (at, sig) = (normal.admitted_at, normal.sig.clone());
        let same = normal.admitted_after(&f, old).unwrap();
        assert_eq!((same.admitted_at, same.sig), (at, sig));
        // No later time than i64::MAX: refused, not a record that cannot win.
        let top = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        assert!(top.admitted_after(&f, i64::MAX).is_err());
    }
    #[test]
    fn admission_history_cannot_move_backwards_and_a_removed_founder_still_anchors_the_baseline() {
        let (f, a, _b, recs) = chain();
        // Cycle: a admitted (t1), removed; re-admitted (t2), removed again.
        let t1 = recs[1].clone();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let t2 = Member::admit("f", &f, "mesh", "a", "a", &a.sign_pub_hex(), "n", None);
        let mut t2_removed = t2.clone();
        t2_removed.mark_removed("f", &f);
        let mut known = recs.clone();
        known[1] = t2_removed.clone();
        // Replaying the removed t1 first, then the active t2, is no way back: t1 cannot replace t2.
        let mut t1_removed = t1.clone();
        t1_removed.mark_removed("f", &f);
        assert!(verify_incoming(&known, &t1_removed).is_err(), "an older admission, even removed, is refused");
        assert!(verify_incoming(&known, &t2).is_err(), "t2 itself is already the removed generation");
        // A founder another member removed is still the anchor of the baseline.
        let mut stored = recs.clone();
        let mut founder_removed = stored[0].clone();
        founder_removed.mark_removed("a", &a);
        stored[0] = founder_removed;
        let base: Vec<String> = trusted_baseline(&stored, "b").into_iter().map(|m| m.node_id).collect();
        assert_eq!(base, ["f", "a", "b"], "an established mesh is not an empty baseline");
    }
    #[test]
    fn a_removed_founder_is_not_re_admitted_by_a_descendant() {
        let (f, a, _b, recs) = chain();
        let mut gone = recs[0].clone();
        gone.mark_removed("a", &a);
        let mut known = recs.clone();
        known[0] = gone;
        std::thread::sleep(std::time::Duration::from_millis(2));
        let back = Member::admit("a", &a, "mesh", "f", "founder", &f.sign_pub_hex(), "n", None);
        assert!(verify_against(&known, &back).unwrap(), "the signature alone would pass");
        assert!(verify_incoming(&known, &back).is_err());
    }
    #[test]
    fn a_broken_own_chain_does_not_fall_back_to_an_unrelated_founder() {
        let (_, _, _, recs) = chain();
        let other = Identity::generate().unwrap();
        let unrelated = Member::admit("u", &other, "mesh", "u", "unrelated", &other.sign_pub_hex(), "n", None);
        // My row ("b") is there but its approver ("a") is not: no chain to a root.
        let stored = vec![recs[0].clone(), recs[2].clone(), unrelated];
        assert!(trusted_baseline(&stored, "b").is_empty());
        // A node with no row of its own still finds the founder.
        assert!(!trusted_baseline(&stored, "").is_empty());
    }
    #[test]
    fn a_founder_removed_by_a_descendant_still_verifies_in_a_fresh_list() {
        let (f, a, _b, recs) = chain();
        let mut removed = recs[0].clone();
        removed.mark_removed("a", &a);
        let list = vec![removed.clone(), recs[1].clone(), recs[2].clone()];
        assert!(verify_chain(&[], &list).is_ok(), "the removal needs a, whose admission needs f: admissions first");
        // A forged removal on that list is still refused.
        let mut forged = removed.clone();
        forged.removed_sig = Some(recs[1].sig.clone());
        let bad = vec![forged, recs[1].clone(), recs[2].clone()];
        assert_eq!(verify_chain(&[], &bad).unwrap_err(), "f");
        // And a removal by someone who is not in the list at all.
        let mut orphan = recs[0].clone();
        orphan.mark_removed("x", &f);
        assert!(verify_chain(&[], &[orphan]).is_err());
    }
    #[test]
    fn partial_removal_fields_on_a_new_list_record_are_refused_and_a_forged_root_removal_is_not_trusted() {
        let (_f, a, _b, recs) = chain();
        // A new record with only removed_sig set (removed_at absent) cannot sneak in.
        let mut partial = recs[2].clone();
        partial.removed_sig = Some(recs[1].sig.clone());
        let list = vec![recs[0].clone(), recs[1].clone(), partial];
        assert_eq!(verify_chain(&[], &list).unwrap_err(), "b");
        // The baseline carries a founder's forged removal without it.
        let mut stored = recs.clone();
        stored[0].removed_by = Some("a".into());
        stored[0].removed_at = Some(1);
        stored[0].removed_sig = Some(recs[1].sig.clone());
        let base = trusted_baseline(&stored, "b");
        assert_eq!(base.len(), 3);
        assert!(!base.iter().find(|m| m.node_id == "f").unwrap().is_removed(), "unverified removal not trusted");
        // A valid removal of the founder by a descendant is kept.
        let mut valid = recs.clone();
        valid[0].mark_removed("a", &a);
        assert!(trusted_baseline(&valid, "b").iter().find(|m| m.node_id == "f").unwrap().is_removed());
    }
    #[test]
    fn verify_incoming_keeps_the_scope_rules() {
        let (f, _a, _b, recs) = chain();
        let p = Identity::generate().unwrap();
        // A scope on a remote phone, signed by a computer: fine.
        let ok = Member::admit_scoped("f", &f, "mesh", "p", "phone", &p.sign_pub_hex(), "n", Some(ROLE_REMOTE), Some("own"));
        assert!(verify_incoming(&recs, &ok).unwrap());
        assert!(verify_chain(&recs, &[ok]).is_ok());
        // A scope on a computer (no role), an observer, or unreadable text: refused.
        for (role, scope) in [(None, "own"), (Some(ROLE_OBSERVER), "own"), (Some(ROLE_REMOTE), "everything")] {
            let bad = Member::admit_scoped("f", &f, "mesh", "q", "x", &p.sign_pub_hex(), "n", role, Some(scope));
            assert!(verify_incoming(&recs, &bad).is_err(), "{role:?} {scope}");
            assert_eq!(verify_chain(&recs, &[bad]).unwrap_err(), "q");
        }
    }
}
