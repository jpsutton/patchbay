//! What a phone or browser may do (pb-20261202-16, option B). A phone's scope is signed into its
//! member record; no scope means [`Scope::All`], today's behaviour, so old records keep their meaning.
//!
//! This module only defines and parses scopes. Nothing in it grants or refuses anything yet.

/// Most folders a `folders` scope names, and the longest one.
pub const MAX_ROOTS: usize = 16;
pub const MAX_ROOT_LEN: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every session, as before scopes existed. Written as no scope at all, never as text.
    All,
    /// Reads everything; drives only what it created.
    Own,
    /// Reads everything; drives nothing.
    Read,
    /// Only sessions in these folders (absolute paths).
    Folders(Vec<String>),
}

impl Scope {
    /// The scope a record carries: none means [`Scope::All`]. Anything this build can't read is an
    /// error, never `All`: an unknown scope must not widen into full access.
    pub fn from_record(text: Option<&str>) -> Result<Scope, String> {
        text.map_or(Ok(Scope::All), Scope::parse)
    }

    /// `own`, `read` or `folders:<root>[;<root>...]`. "all" is not accepted: it is the absence of a
    /// scope, so a record has one spelling for it.
    pub fn parse(text: &str) -> Result<Scope, String> {
        match text {
            "own" => Ok(Scope::Own),
            "read" => Ok(Scope::Read),
            _ => match text.strip_prefix("folders:") {
                Some(list) => parse_roots(list).map(Scope::Folders),
                None => Err(format!("unknown scope {text:?}")),
            },
        }
    }

    /// The text a record carries, or `None` for [`Scope::All`]. `parse(to_record(s)) == s`.
    pub fn to_record(&self) -> Option<String> {
        match self {
            Scope::All => None,
            Scope::Own => Some("own".into()),
            Scope::Read => Some("read".into()),
            Scope::Folders(roots) => Some(format!("folders:{}", roots.join(";"))),
        }
    }
}

fn parse_roots(list: &str) -> Result<Vec<String>, String> {
    let roots: Vec<&str> = list.split(';').collect();
    if roots.len() > MAX_ROOTS {
        return Err(format!("a scope names at most {MAX_ROOTS} folders"));
    }
    for r in &roots {
        if r.is_empty() || r.len() > MAX_ROOT_LEN {
            return Err("a scope folder is empty or too long".into());
        }
        if r.contains('\0') {
            return Err("a scope folder has a NUL".into());
        }
        // Absolute in either form (POSIX, or a drive or UNC path): a relative root means nothing on the host.
        let drive = r.as_bytes().get(1) == Some(&b':') && r.as_bytes()[0].is_ascii_alphabetic();
        if !(r.starts_with('/') || r.starts_with("\\\\") || drive) {
            return Err(format!("a scope folder must be an absolute path, got {r:?}"));
        }
        if r.split(['/', '\\']).any(|c| c == "..") {
            return Err(format!("a scope folder may not contain '..', got {r:?}"));
        }
    }
    Ok(roots.into_iter().map(str::to_owned).collect())
}

/// Who a request acts for, as the gateway decides it (never as the caller claims). Owner keys
/// for `own` scopes: `phone:<node_id>` and `web:<host_node_id>:<device_id>`. Unused until the
/// gateway enforces scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    Phone { node_id: String },
    Web { host_node_id: String, device_id: String },
}

impl Principal {
    pub fn owner_key(&self) -> String {
        match self {
            Principal::Phone { node_id } => format!("phone:{node_id}"),
            Principal::Web { host_node_id, device_id } => format!("web:{host_node_id}:{device_id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_round_trips_and_all_is_the_absence_of_one() {
        for s in [Scope::Own, Scope::Read, Scope::Folders(vec!["/a/b".into()]), Scope::Folders(vec!["/a".into(), r"C:\x".into(), r"\\h\s".into()])] {
            let text = s.to_record().unwrap();
            assert_eq!(Scope::parse(&text), Ok(s.clone()), "{text}");
        }
        assert_eq!(Scope::All.to_record(), None);
        assert_eq!(Scope::from_record(None), Ok(Scope::All));
        assert!(Scope::parse("all").is_err(), "all has no spelling in a record");
    }

    #[test]
    fn anything_unreadable_is_an_error_never_all() {
        for bad in [
            "", "ALL", "Own", "own ", "owner", "folders", "folders:", "folders:;", "folders:/a;", "folders:rel/path", "folders:/a/../b",
            r"folders:C:\a\..\b", "folders:/a\0b", "folders:~", "admin", "folders:/a;relative",
        ] {
            assert!(Scope::parse(bad).is_err(), "{bad:?} must not parse");
            assert!(Scope::from_record(Some(bad)).is_err(), "{bad:?} must not read as a record scope");
        }
        let many = format!("folders:{}", vec!["/a"; MAX_ROOTS + 1].join(";"));
        assert!(Scope::parse(&many).is_err());
        assert!(Scope::parse(&format!("folders:/{}", "x".repeat(MAX_ROOT_LEN))).is_err());
    }
}
