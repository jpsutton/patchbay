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
}
