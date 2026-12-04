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

/// What kind of thing a phone method does. Policy is by class, so a method added later has to be
/// classed before any scoped phone can call it: an unclassed method is refused (default deny).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Lists and settings that are the same for every caller.
    ReadGlobal,
    /// Reads of one session (transcript, attach, files, ...).
    ReadSession,
    /// Changes one session (prompt, stop, rewind, ...).
    DriveSession,
    /// Raises what an agent may do (approval mode, agent, sign-in).
    Privileged,
    /// Makes something new (a session, a conversation, an upload).
    Create,
    /// Decides who joins. No scoped phone may.
    Approve,
    /// Reads or writes one conversation.
    Chat,
}

/// What a scope needs before it may call a method of some class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Allow,
    Deny,
    /// Only on a session or conversation this member created (the `owner_member` column).
    Owned,
}

impl Scope {
    /// What this scope needs for `class`. `folders` is refused everything until the host-side
    /// root confinement exists.
    pub fn need(&self, class: Class) -> Need {
        use Class::*;
        match self {
            Scope::All => Need::Allow,
            Scope::Read => match class {
                ReadGlobal | ReadSession => Need::Allow,
                _ => Need::Deny,
            },
            Scope::Own => match class {
                ReadGlobal | ReadSession | Create => Need::Allow,
                DriveSession | Chat => Need::Owned,
                Privileged | Approve => Need::Deny,
            },
            Scope::Folders(_) => Need::Deny,
        }
    }
}

/// The class of a gateway method (`remote.*`, `mesh.file`), or `None` for a name this table does not
/// know. `remote.code` is classed by its inner command: see [`code_class`].
pub fn class_of(method: &str) -> Option<Class> {
    use Class::*;
    Some(match method {
        "remote.index" | "remote.session_status" | "remote.members" | "remote.catalog" | "remote.host_info"
        | "remote.new_session_options" | "remote.list_dirs" | "remote.subscribe" | "remote.unsubscribe"
        | "remote.leave" | "code.new_options" | "host.info" | "fs.dirs" => ReadGlobal,
        "remote.transcript" | "remote.snapshot" | "remote.usage" | "remote.session_plan_usage" | "remote.thumbnail"
        | "remote.share_get" | "mesh.file" => ReadSession,
        "remote.update_code_session" => DriveSession,
        "remote.create_code_session" | "remote.create_conversation" | "remote.attach_put" | "code.create" => Create,
        "remote.admit" | "remote.reject" => Approve,
        "remote.messages" | "remote.switch_branch" | "remote.update_conversation" | "remote.chat_send"
        | "remote.chat_regenerate" | "remote.chat_cancel" | "remote.streams" => Chat,
        _ => return None,
    })
}

/// The class of a Code command a phone sends inside `remote.code`.
pub fn code_class(method: &str) -> Option<Class> {
    use Class::*;
    Some(match method {
        "code.attach" | "code.is_running" | "code.files" | "code.commands" | "code.image" => ReadSession,
        "code.start" | "code.stop" | "code.prompt" | "code.cancel" | "code.cancel_tool" | "code.kill_shell"
        | "code.unqueue" | "code.send_now" | "code.set_model" | "code.rewind" | "code.fork" | "code.permission"
        | "code.question" | "code.auto_title" => DriveSession,
        // `set_mode` and `set_config_option` can raise the approval mode, so they count with it.
        "code.set_permission_mode" | "code.set_agent" | "code.authenticate" | "code.set_mode"
        | "code.set_config_option" => Privileged,
        _ => return None,
    })
}

/// The class of a phone call: `remote.code` by its inner command, anything else by name.
pub fn class_of_call(method: &str, params: &serde_json::Value) -> Option<Class> {
    if method == "remote.code" {
        return params["method"].as_str().and_then(code_class);
    }
    class_of(method).or_else(|| code_class(method))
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

    #[test]
    fn policy_by_scope_and_class() {
        use Class::*;
        let all = [ReadGlobal, ReadSession, DriveSession, Privileged, Create, Approve, Chat];
        for c in all {
            assert_eq!(Scope::All.need(c), Need::Allow, "{c:?}");
            assert_eq!(Scope::Folders(vec!["/a".into()]).need(c), Need::Deny, "{c:?}");
        }
        for c in [ReadGlobal, ReadSession] {
            assert_eq!(Scope::Read.need(c), Need::Allow);
            assert_eq!(Scope::Own.need(c), Need::Allow);
        }
        for c in [DriveSession, Privileged, Create, Approve, Chat] {
            assert_eq!(Scope::Read.need(c), Need::Deny, "{c:?}");
        }
        assert_eq!(Scope::Own.need(Create), Need::Allow);
        assert_eq!(Scope::Own.need(DriveSession), Need::Owned);
        assert_eq!(Scope::Own.need(Chat), Need::Owned);
        assert_eq!(Scope::Own.need(Privileged), Need::Deny);
        assert_eq!(Scope::Own.need(Approve), Need::Deny);
    }

    #[test]
    fn a_name_the_table_does_not_know_has_no_class() {
        let none = serde_json::Value::Null;
        assert_eq!(class_of_call("remote.future_method", &none), None);
        assert_eq!(class_of_call("remote.code", &serde_json::json!({ "method": "code.future" })), None);
        assert_eq!(class_of_call("remote.code", &serde_json::json!({ "method": "code.set_permission_mode" })), Some(Class::Privileged));
        assert_eq!(class_of_call("remote.code", &none), None);
    }
}
