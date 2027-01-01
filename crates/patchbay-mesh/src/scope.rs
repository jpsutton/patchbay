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
        check_root(r)?;
    }
    Ok(roots.into_iter().map(str::to_owned).collect())
}

/// The text of a root must say, on its own and the same way on every OS, which folder it is: a full
/// POSIX path (`/a/b`) or a full drive path (`C:\a` or `C:/a`). Everything that names a place by
/// something other than a plain path is refused here, not left to a filesystem call later:
/// `C:foo` (relative to the drive's current folder), `\\?\` and `\\.\` (device and verbatim
/// paths), `\\server\share` and `//server/share` (another machine), a bare filesystem root (that
/// would be "everything"), and any `.` or `..` part.
fn check_root(r: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("a scope folder {why}, got {r:?}"));
    if r.is_empty() || r.len() > MAX_ROOT_LEN {
        return Err("a scope folder is empty or too long".into());
    }
    if r.contains('\0') {
        return Err("a scope folder has a NUL".into());
    }
    let b = r.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    if r.starts_with("\\\\") || r.starts_with("//") {
        return bad("may not be a network share or a device path");
    }
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !drive {
        return bad("must give the folder after the drive, as C:\\folder");
    }
    if !(r.starts_with('/') || drive) {
        return bad("must be an absolute path");
    }
    let rest = if drive { &r[3..] } else { &r[1..] };
    let parts: Vec<&str> = rest.split(['/', '\\']).collect();
    if parts.iter().all(|c| c.is_empty()) {
        return bad("may not be a whole drive or the filesystem root");
    }
    if parts.iter().any(|c| *c == ".." || *c == ".") {
        return bad("may not contain '.' or '..'");
    }
    Ok(())
}

/// `a/b/` -> `a/b`: separators folded to `/`, doubled and trailing ones dropped, the drive letter's
/// case folded (`c:` and `C:` are one drive). Purely lexical, so it gives the same answer on every
/// OS; `None` if the text has a `.` or `..` part or a NUL, which no honest path needs here.
fn lexical_form(p: &str) -> Option<String> {
    if p.contains('\0') {
        return None;
    }
    let folded = p.replace('\\', "/");
    let mut out = String::new();
    let mut parts = folded.split('/').peekable();
    if let Some(first) = parts.peek()
        && first.len() == 2
        && first.as_bytes()[1] == b':'
        && first.as_bytes()[0].is_ascii_alphabetic()
    {
        out.push_str(&first.to_ascii_uppercase());
        parts.next();
    }
    for c in parts.filter(|c| !c.is_empty()) {
        if c == "." || c == ".." {
            return None;
        }
        out.push('/');
        out.push_str(c);
    }
    Some(out)
}

/// Whether `path` is one of `roots` or inside one, judged on the text alone. The gateway uses this
/// to turn a call away early; only the host, which can resolve links and `..` in its own filesystem,
/// has the final say (`confine_to_roots` in the app). Case-sensitive on purpose: where the answer
/// is unsure it is "no".
pub fn lexically_under(roots: &[String], path: &str) -> bool {
    let Some(p) = lexical_form(path) else { return false };
    roots.iter().filter_map(|r| lexical_form(r)).any(|r| p == r || p.strip_prefix(r.as_str()).is_some_and(|rest| rest.starts_with('/')))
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
    /// Raises what an agent may do (approval mode, agent, sign-in), and the role library: full access only.
    Privileged,
    /// Makes a new Code session, in a folder named by the call.
    Create,
    /// Makes a new conversation.
    NewChat,
    /// Uploads a file (an attachment, owned by the uploader).
    Upload,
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
    /// Only in a session whose folder, or for a new session the folder it is made in, is inside the
    /// scope's roots (`Scope::roots`).
    InRoots,
}

impl Scope {
    /// What this scope needs for `class`. `folders` reaches only sessions and new sessions inside
    /// its roots, and no chats (v1).
    pub fn need(&self, class: Class) -> Need {
        use Class::*;
        match self {
            Scope::All => Need::Allow,
            Scope::Read => match class {
                ReadGlobal | ReadSession => Need::Allow,
                _ => Need::Deny,
            },
            Scope::Own => match class {
                ReadGlobal | ReadSession | Create | NewChat | Upload => Need::Allow,
                DriveSession | Chat => Need::Owned,
                Privileged | Approve => Need::Deny,
            },
            Scope::Folders(_) => match class {
                ReadGlobal | Upload => Need::Allow,
                ReadSession | DriveSession | Create => Need::InRoots,
                Privileged | Approve | NewChat | Chat => Need::Deny,
            },
        }
    }

    /// The folders of a `folders` scope; none for any other.
    pub fn roots(&self) -> &[String] {
        match self {
            Scope::Folders(r) => r,
            _ => &[],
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
        "remote.create_code_session" | "code.create" => Create,
        "remote.create_conversation" => NewChat,
        "remote.attach_put" => Upload,
        "remote.admit" | "remote.reject" => Approve,
        "remote.list_library_roles" | "remote.set_session_role" | "remote.apply_session_role" => Privileged,
        "remote.messages" | "remote.switch_branch" | "remote.update_conversation" | "remote.chat_send"
        | "remote.chat_regenerate" | "remote.chat_cancel" | "remote.streams" => Chat,
        _ => return None,
    })
}

/// The class of a Code command a phone sends inside `remote.code`.
pub fn code_class(method: &str) -> Option<Class> {
    use Class::*;
    Some(match method {
        "code.attach" | "code.history" | "code.is_running" | "code.files" | "code.commands" | "code.image" => ReadSession,
        "code.start" | "code.stop" | "code.prompt" | "code.cancel" | "code.cancel_tool" | "code.kill_shell"
        | "code.unqueue" | "code.send_now" | "code.set_model" | "code.rewind" | "code.fork" | "code.permission"
        | "code.question" | "code.auto_title" => DriveSession,
        // `set_mode` and `set_config_option` can raise the approval mode, so they count with it.
        "code.set_permission_mode" | "code.set_agent" | "code.authenticate" | "code.set_mode"
        | "code.set_config_option" | "code.trust_folder" => Privileged,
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
        for s in [Scope::Own, Scope::Read, Scope::Folders(vec!["/a/b".into()]), Scope::Folders(vec!["/a".into(), r"C:\x".into(), "D:/y/z".into()])] {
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
        let all = [ReadGlobal, ReadSession, DriveSession, Privileged, Create, NewChat, Upload, Approve, Chat];
        for c in all {
            assert_eq!(Scope::All.need(c), Need::Allow, "{c:?}");
        }
        // `folders`: sessions and new sessions inside the roots only; no chats, nothing privileged.
        let f = Scope::Folders(vec!["/a".into()]);
        for c in [ReadSession, DriveSession, Create] {
            assert_eq!(f.need(c), Need::InRoots, "{c:?}");
        }
        for c in [ReadGlobal, Upload] {
            assert_eq!(f.need(c), Need::Allow, "{c:?}");
        }
        for c in [Privileged, Approve, NewChat, Chat] {
            assert_eq!(f.need(c), Need::Deny, "{c:?}");
        }
        assert_eq!(f.roots(), ["/a".to_owned()]);
        assert!(Scope::Own.roots().is_empty());
        for c in [ReadGlobal, ReadSession] {
            assert_eq!(Scope::Read.need(c), Need::Allow);
            assert_eq!(Scope::Own.need(c), Need::Allow);
        }
        for c in [DriveSession, Privileged, Create, NewChat, Upload, Approve, Chat] {
            assert_eq!(Scope::Read.need(c), Need::Deny, "{c:?}");
        }
        assert_eq!(Scope::Own.need(Create), Need::Allow);
        assert_eq!(Scope::Own.need(NewChat), Need::Allow);
        assert_eq!(Scope::Own.need(Upload), Need::Allow);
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

    /// The text of a root is judged the same on every OS, so this is the Windows matrix too: the
    /// forms below are refused whatever machine parses them.
    #[test]
    fn a_root_must_name_a_plain_full_folder_on_every_os() {
        for ok in ["/a", "/a/b/", "C:\\a", "C:/a/b", "c:\\Users\\me\\proj", "/with space/x"] {
            assert!(Scope::parse(&format!("folders:{ok}")).is_ok(), "{ok}");
        }
        for bad in [
            "C:foo",              // relative to the drive's current folder
            "C:",                 // a drive with no folder
            "C:\\",               // a whole drive
            "C:/",
            "/",                  // the filesystem root
            "\\\\?\\C:\\a",    // verbatim path
            "\\\\.\\pipe\\x",   // device path
            "\\\\server\\share\\a", // another machine
            "//server/share/a",
            "relative/dir",
            "./a",
            "/a/./b",
            "/a/../b",
            "C:\\a\\..\\b",
            "",
            "/a\0b",
        ] {
            assert!(Scope::parse(&format!("folders:{bad}")).is_err(), "{bad:?} must be refused");
        }
        // One bad root spoils the list, and an empty element is a bad root.
        assert!(Scope::parse("folders:/a;C:foo").is_err());
        assert!(Scope::parse("folders:/a;;/b").is_err());
    }

    #[test]
    fn under_a_root_is_judged_on_whole_parts_and_never_through_dots() {
        let roots = vec!["/home/me/proj".to_owned(), "C:\\Work".to_owned()];
        for yes in ["/home/me/proj", "/home/me/proj/", "/home/me/proj/src/x", "//home//me//proj/a", "C:\\Work\\a", "c:/work_not".replace("work_not", "Work/a").as_str()] {
            assert!(lexically_under(&roots, yes), "{yes}");
        }
        for no in [
            "/home/me/project",      // a sibling that shares the prefix
            "/home/me",
            "/home/me/proj/../other",
            "/home/me/proj/./x",
            "/home/me/PROJ/x",       // case-sensitive: unsure is no
            "C:\\Workshop",
            "D:\\Work\\a",
            "",
            "relative",
            "/home/me/proj\0",
        ] {
            assert!(!lexically_under(&roots, no), "{no:?}");
        }
    }
}
