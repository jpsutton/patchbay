//! Reveal and folder-open guard (pb-20261204-46).
//!
//! Explorer draws every file of a folder it shows, and for some file types drawing means fetching an
//! icon from the location the file names. A planted `.scf` / `.lnk` / `.url` / `.library-ms` /
//! `.searchConnector-ms`, or a `desktop.ini`, that names another machine therefore makes Windows
//! connect to it and send the user's credentials, on a reveal or folder-open alone (the forced
//! authentication set, `ntlm_theft`). Before one of those, the folder is scanned here, and a hit means
//! the click copies the path instead (`desktop::click`).
//!
//! The scan is one folder, local only (a folder that is itself a network location is refused unread),
//! reads at most [`MAX_FILE_BYTES`] of each file of those types, and looks at no more than
//! [`MAX_ENTRIES`] directory entries (subfolders count). It FAILS CLOSED: anything it cannot judge (a
//! folder it cannot list, a file that is a link, too big or unreadable, too many entries) is a refusal.
//! "Local" is judged by the folder's text; the click hands this the resolved path, where a mapped
//! network drive or a junction to a share already reads as a `\\?\UNC\` path.
//!
//! One level down is read in one case only: Explorer draws a subfolder's icon from that subfolder's own
//! `desktop.ini` when the subfolder is marked read-only or system, so such a subfolder's `desktop.ini`
//! is judged like the folder's own files. Nothing deeper, and nothing from an unmarked subfolder.

use std::io::Read;
use std::path::Path;

/// File types the shell fetches an icon for when it draws them.
const ICON_FILES: &[&str] = &["lnk", "url", "scf", "library-ms", "searchconnector-ms"];

/// Read at most this much of a candidate file; a bigger one cannot be judged and is refused.
pub const MAX_FILE_BYTES: u64 = 64 * 1024;

/// Look at no more directory entries than this; a bigger folder is refused rather than half-read.
pub const MAX_ENTRIES: usize = 4096;

/// Windows file attributes that make Explorer read a folder's own `desktop.ini` for its icon.
const ATTR_READONLY: u32 = 0x1;
const ATTR_SYSTEM: u32 = 0x4;

/// The Windows file attributes of a directory entry (the entry itself, a link is not followed).
type Attributes = dyn Fn(&std::fs::DirEntry, &std::fs::Metadata) -> u32;

/// The real attributes: on Windows what the file system says, elsewhere none. The scan only runs on
/// Windows, so elsewhere no subfolder is ever read.
fn real_attributes(_entry: &std::fs::DirEntry, meta: &std::fs::Metadata) -> u32 {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes()
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        0
    }
}

/// Why revealing or opening `dir` must not go ahead, or `None` when the scan found nothing.
pub fn refuse_reason(dir: &Path) -> Option<String> {
    refuse_reason_with(dir, MAX_ENTRIES, MAX_FILE_BYTES)
}

fn refuse_reason_with(dir: &Path, max_entries: usize, max_bytes: u64) -> Option<String> {
    refuse_reason_attrs(dir, max_entries, max_bytes, &real_attributes)
}

/// [`refuse_reason`] with the limits and the attribute reader handed in, so a test can plant a
/// "read-only subfolder" on a file system that has no such attribute.
fn refuse_reason_attrs(dir: &Path, max_entries: usize, max_bytes: u64, attrs: &Attributes) -> Option<String> {
    match scan(dir, max_entries, max_bytes, attrs) {
        Ok(found) => found,
        Err(e) => Some(format!("could not scan the folder: {e}")),
    }
}

fn scan(dir: &Path, max_entries: usize, max_bytes: u64, attrs: &Attributes) -> std::io::Result<Option<String>> {
    // Never list a network folder: reading it is what connects. Lexical, calls nothing.
    if patchbay_agent::foreign_location(Path::new(""), dir) {
        return Ok(Some("the folder is on another machine".into()));
    }
    let mut seen = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        seen += 1;
        if seen > max_entries {
            return Ok(Some(format!("the folder has more than {max_entries} entries")));
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        // Win32 drops trailing dots and spaces from a name, so `a.scf.` is `a.scf` to the shell.
        let name = name.trim_end_matches(['.', ' ']);
        // A subfolder (or a link standing for one) marked read-only or system gets its icon from its own
        // `desktop.ini`. A link cannot be read through safely, so a marked one refuses.
        let kind = entry.file_type()?;
        if (kind.is_dir() || kind.is_symlink()) && attrs(&entry, &entry.metadata()?) & (ATTR_READONLY | ATTR_SYSTEM) != 0 {
            if kind.is_symlink() {
                return Ok(Some(format!("{name} is a link marked read-only or system")));
            }
            let label = format!("{name}/desktop.ini");
            match judge_file(&entry.path().join("desktop.ini"), &label, max_bytes) {
                Ok(Some(why)) => return Ok(Some(why)),
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        // Not `Path::extension`, which reads `.scf` (no stem) as having none.
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
        if name != "desktop.ini" && !ICON_FILES.contains(&ext) {
            continue;
        }
        if let Some(why) = judge_file(&entry.path(), name, max_bytes)? {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// Judge one file: a link, a file too big to read, or one that names another machine refuses. Not
/// being a regular file (a folder with the name) is nothing to read. An error (not found included) is
/// the caller's to decide.
fn judge_file(path: &Path, name: &str, max_bytes: u64) -> std::io::Result<Option<String>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        // Reading it would follow it, possibly off this machine.
        return Ok(Some(format!("{name} is a link")));
    }
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > max_bytes {
        return Ok(Some(format!("{name} is larger than {max_bytes} bytes")));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Ok(Some(format!("{name} is larger than {max_bytes} bytes")));
    }
    if names_remote_location(&bytes) {
        return Ok(Some(format!("{name} names another machine")));
    }
    Ok(None)
}

/// Whether the file's bytes name a remote location. The text is read three ways, as 8-bit text and as
/// UTF-16LE at either byte alignment, because a `.lnk` keeps its strings in either form at any offset.
fn names_remote_location(bytes: &[u8]) -> bool {
    let latin1: String = bytes.iter().map(|&b| char::from(b)).collect();
    let utf16 = |b: &[u8]| -> String {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    [latin1, utf16(bytes), utf16(bytes.get(1..).unwrap_or(&[]))].iter().any(|t| text_names_remote(t))
}

/// Remote spellings: a UNC path (`\\host`, `//host`, any mix of the two separators, `\\?\UNC\`,
/// `\??\UNC\`), `file://host` (but not `file:///C:/...`), `smb://`, and `http(s)://`.
fn text_names_remote(text: &str) -> bool {
    let lower = strip_xmlns(&text.to_ascii_lowercase());
    let slashed = lower.replace('\\', "/");
    if ["http://", "https://", "smb://"].iter().any(|s| slashed.contains(s)) {
        return true;
    }
    // `file://` then no slash is a host; one slash is a local path; more is a UNC path. Either separator.
    for (at, _) in slashed.match_indices("file://") {
        let rest = &slashed[at + "file://".len()..];
        let slashes = rest.chars().take_while(|c| matches!(c, '/' | '\\')).count();
        if slashes != 1 && rest.chars().nth(slashes).is_some_and(host_char) {
            return true;
        }
    }
    let n = slashed.replace("file:///", "file:").replace('/', "\\");
    if DEVICE_REMOTE.iter().any(|d| n.contains(&format!(r"\??{d}"))) || NT_REMOTE.iter().any(|d| n.contains(d)) {
        return true;
    }
    // Every run of two or more separators: the character after it decides, except behind a colon
    // (`scheme://`, or a doubled separator after a drive).
    let chars: Vec<char> = n.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i] == '\\' {
            i += 1;
        }
        if i - start < 2 || (start > 0 && chars[start - 1] == ':') {
            continue;
        }
        match chars.get(i) {
            // `\\?\` and `\\.\` name the device namespace: local, unless the next part reaches a share.
            Some('?' | '.') => {
                let rest: String = chars.get(i + 1..).unwrap_or(&[]).iter().take(20).collect();
                if DEVICE_REMOTE.iter().any(|d| rest.starts_with(d)) {
                    return true;
                }
            }
            Some(&c) if host_char(c) => return true,
            _ => {}
        }
    }
    false
}

/// What follows `\\?\`, `\\.\` or `\??\` when it reaches a share: `UNC`, or the object-manager path to the
/// redirector (`GLOBALROOT\Device\Mup`, `\Device\LanmanRedirector`), or the `Global` / `GLOBAL??` aliases
/// of the DOS devices namespace that lead to either. All of `GLOBALROOT` and `Global` is refused.
const DEVICE_REMOTE: &[&str] = &[r"\unc\", r"\globalroot\", r"\global\", r"\global??\", r"\mup\", r"\lanmanredirector\"];

/// Object-manager paths to the network redirectors, bare: no Win32 loader takes them, refused anyway.
const NT_REMOTE: &[&str] = &[r"\device\mup\", r"\device\lanmanredirector\"];

fn host_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '[' | '%')
}

/// Drop the value of every namespace declaration (`xmlns="..."`, `xmlns:p='...'`): `.library-ms` and
/// `.searchConnector-ms` files declare `http://schemas.microsoft.com/...` namespaces, which nothing
/// fetches. Only a real attribute counts: `xmlns` after whitespace, an optional `:prefix`, `=`, a quote,
/// a value of one token (no whitespace, markup or control byte) and the closing quote. Anything else
/// (`xmlns=1`, `<!-- xmlns -->`, an INI line, a value that spans lines) stays and is judged like the rest.
fn strip_xmlns(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("xmlns") {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        match out.ends_with(char::is_whitespace).then(|| namespace_declaration_len(tail)).flatten() {
            Some(len) => rest = &tail[len..],
            None => {
                out.push_str("xmlns");
                rest = &tail["xmlns".len()..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The length of the `xmlns[:prefix]="value"` that `tail` starts with, or `None` when it is not one.
fn namespace_declaration_len(tail: &str) -> Option<usize> {
    let b = tail.as_bytes();
    let mut i = "xmlns".len();
    if b.get(i) == Some(&b':') {
        i += 1;
        while b.get(i).is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')) {
            i += 1;
        }
    }
    let skip_space = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    i = skip_space(i);
    if b.get(i) != Some(&b'=') {
        return None;
    }
    i = skip_space(i + 1);
    let quote = *b.get(i).filter(|c| matches!(c, b'"' | b'\''))?;
    let start = i + 1;
    let end = start + b[start..].iter().position(|&c| c == quote)?;
    b[start..end].iter().all(|&c| c > b' ' && c != b'<' && c != b'>').then_some(end + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder with the given files in it.
    fn folder(files: &[(&str, &[u8])]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pb-folder-scan-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, body) in files {
            std::fs::write(dir.join(name), body).unwrap();
        }
        dir
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    const NAMESPACE: &str = r#"xmlns="http://schemas.microsoft.com/windows/2009/library""#;

    #[test]
    fn a_planted_file_of_each_type_naming_another_machine_refuses() {
        let lnk = [b"L\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0F".as_slice(), &utf16le(r"\\203.0.113.1\share\a.ico")].concat();
        let lnk_odd = [b"\x01\x14\x02".as_slice(), &utf16le(r"\\203.0.113.1\share\a.ico")].concat();
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("a.scf", b"[Shell]\r\nCommand=2\r\nIconFile=\\\\203.0.113.1\\share\\x.ico\r\n".to_vec()),
            ("a.url", b"[InternetShortcut]\r\nURL=file:///C:/x\r\nIconFile=\\\\203.0.113.1\\share\\x.ico\r\nIconIndex=1\r\n".to_vec()),
            ("a.lnk", lnk),
            ("odd.lnk", lnk_odd),
            ("a.library-ms", format!(r"<libraryDescription {NAMESPACE}><searchConnectorDescription><url>\\203.0.113.1\share</url></searchConnectorDescription></libraryDescription>").into_bytes()),
            ("a.searchConnector-ms", format!(r#"<searchConnectorDescription {NAMESPACE}><simpleLocation><url>\\203.0.113.1\share</url></simpleLocation></searchConnectorDescription>"#).into_bytes()),
            ("desktop.ini", b"[.ShellClassInfo]\r\nIconResource=\\\\203.0.113.1\\share\\x.ico,0\r\n".to_vec()),
            ("DESKTOP.INI", utf16le("[.ShellClassInfo]\r\nIconResource=\\\\203.0.113.1\\x.ico,0\r\n")),
            ("UPPER.SCF", b"IconFile=//203.0.113.1/x.ico".to_vec()),
            ("web.url", b"[InternetShortcut]\r\nIconFile=https://203.0.113.1/x.ico\r\n".to_vec()),
            ("host.url", b"IconFile=file://203.0.113.1/x.ico".to_vec()),
            ("verbatim.scf", br"IconFile=\\?\UNC\203.0.113.1\x.ico".to_vec()),
            ("nt.scf", br"IconFile=\??\UNC\203.0.113.1\x.ico".to_vec()),
            ("mixed.scf", br"IconFile=\/203.0.113.1/x.ico".to_vec()),
            ("trailing.scf.", b"IconFile=\\\\203.0.113.1\\x.ico".to_vec()),
            ("device.scf", br"IconFile=\\.\UNC\203.0.113.1\x.ico".to_vec()),
            ("mup.scf", br"IconFile=\\?\GLOBALROOT\Device\Mup\203.0.113.1\x.ico".to_vec()),
            ("backslash-scheme.url", br"IconFile=http:\\203.0.113.1\x.ico".to_vec()),
            // A bare `xmlns` word, key or comment must not hide what follows it.
            ("key.scf", b"[Shell]\r\nxmlns=1\r\nIconFile=\\\\203.0.113.1\\x.ico\r\nA=\"b\"\r\n".to_vec()),
            ("comment.library-ms", br#"<libraryDescription><!-- xmlns --><url>\\203.0.113.1\share</url><x a="1"/></libraryDescription>"#.to_vec()),
            ("semi.scf", b";xmlns\r\nIconFile=\\\\203.0.113.1\\x.ico\r\nB='a'\r\n".to_vec()),
            ("multiline.scf", b"xmlns=\"\r\nIconFile=\\\\203.0.113.1\\x.ico\r\n\"\r\n".to_vec()),
            ("attr-in-value.library-ms", br#"<a xmlns="x<url>\\203.0.113.1\s</url>">"#.to_vec()),
        ];
        for (name, body) in &cases {
            let dir = folder(&[("notes.txt", b"hello"), (name, body)]);
            let why = refuse_reason(&dir);
            assert!(why.is_some_and(|w| w.contains("names another machine")), "{name} was not refused");
        }
    }

    #[test]
    fn local_only_files_and_other_file_types_are_allowed() {
        let lnk = [b"L\0\0\0".as_slice(), &utf16le(r"C:\Users\x\Documents\a.txt")].concat();
        let dir = folder(&[
            ("a.scf", b"[Shell]\r\nIconFile=C:\\Windows\\x.ico\r\n"),
            ("a.url", b"[InternetShortcut]\r\nURL=file:///C:/x\r\nIconFile=%SystemRoot%\\x.ico\r\n"),
            ("a.lnk", &lnk),
            ("a.library-ms", format!(r"<libraryDescription {NAMESPACE}><url>C:\Users\x</url></libraryDescription>").as_bytes()),
            ("a.searchConnector-ms", br#"<s xmlns:a='http://schemas.microsoft.com/windows/2009/searchConnector'><url>D:\data</url></s>"#),
            ("desktop.ini", b"[.ShellClassInfo]\r\nIconResource=C:\\x.ico,0\r\nLocalizedResourceName=@%SystemRoot%\\system32\\shell32.dll,-21770\r\n"),
            ("verbatim.scf", br"IconFile=\\?\C:\x.ico"),
            ("device.scf", br"IconFile=\\.\C:\x.ico"),
            ("drive.scf", br"IconFile=C:\\x.ico"),
            // Not a type the shell fetches an icon for, so not read at all.
            ("notes.txt", br"\\203.0.113.1\share and http://example.test/"),
            ("page.html", b"<a href='https://example.test/'>x</a>"),
        ]);
        assert_eq!(refuse_reason(&dir), None);
        // The empty folder, and a folder holding only a subfolder named like a shortcut, are clean.
        assert_eq!(refuse_reason(&folder(&[])), None);
        let sub = folder(&[]);
        std::fs::create_dir(sub.join("a.scf")).unwrap();
        assert_eq!(refuse_reason(&sub), None);
    }

    /// A planted file one level down is not looked at, and neither is an unmarked subfolder's `desktop.ini`.
    #[test]
    fn an_unmarked_subfolder_is_not_scanned() {
        let dir = folder(&[]);
        std::fs::create_dir(dir.join("deeper")).unwrap();
        std::fs::write(dir.join("deeper").join("a.scf"), br"IconFile=\\203.0.113.1\x.ico").unwrap();
        std::fs::write(dir.join("deeper").join("desktop.ini"), br"IconResource=\\203.0.113.1\x.ico,0").unwrap();
        assert_eq!(refuse_reason(&dir), None);
        assert_eq!(refuse_reason_attrs(&dir, MAX_ENTRIES, MAX_FILE_BYTES, &|_, _| 0), None);
    }

    const REMOTE_INI: &[u8] = br"[.ShellClassInfo]
IconResource=\\203.0.113.1\x.ico,0
";

    /// The classic variant: one planted subfolder marked read-only or system, whose own `desktop.ini`
    /// names a share. The attribute reader is injected, since only Windows has the attributes.
    #[test]
    fn a_marked_subfolder_has_its_desktop_ini_judged() {
        let marked = |name: &'static str, attr: u32| move |e: &std::fs::DirEntry, _: &std::fs::Metadata| if e.file_name() == name { attr } else { 0 };
        let dir = folder(&[("notes.txt", b"x")]);
        std::fs::create_dir(dir.join("planted")).unwrap();
        std::fs::write(dir.join("planted").join("desktop.ini"), REMOTE_INI).unwrap();
        let scan = |attrs: &Attributes| refuse_reason_attrs(&dir, MAX_ENTRIES, MAX_FILE_BYTES, attrs);
        for attr in [ATTR_READONLY, ATTR_SYSTEM, ATTR_READONLY | ATTR_SYSTEM, 0x2 | ATTR_SYSTEM] {
            assert!(scan(&marked("planted", attr)).is_some_and(|w| w.contains("planted/desktop.ini names another machine")), "attr {attr:#x}");
        }
        // Hidden or archive alone does not make Explorer read it.
        assert_eq!(scan(&marked("planted", 0x2 | 0x20)), None);
        assert_eq!(scan(&marked("other", ATTR_READONLY)), None, "another folder's mark is not this folder's");

        // Marked, with nothing to read or nothing remote: allowed.
        let quiet = folder(&[]);
        std::fs::create_dir(quiet.join("empty")).unwrap();
        std::fs::create_dir(quiet.join("local")).unwrap();
        std::fs::write(quiet.join("local").join("desktop.ini"), b"[.ShellClassInfo]\r\nIconResource=C:\\x.ico,0\r\n").unwrap();
        let both = |e: &std::fs::DirEntry, _: &std::fs::Metadata| if e.path().is_dir() { ATTR_READONLY } else { 0 };
        assert_eq!(refuse_reason_attrs(&quiet, MAX_ENTRIES, MAX_FILE_BYTES, &both), None);

        // Marked, but what is inside cannot be judged: refused (too big; a folder named desktop.ini is nothing to read).
        let big = folder(&[]);
        std::fs::create_dir(big.join("sub")).unwrap();
        std::fs::write(big.join("sub").join("desktop.ini"), vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(refuse_reason_attrs(&big, MAX_ENTRIES, MAX_FILE_BYTES, &both).is_some_and(|w| w.contains("larger than")));
        let odd = folder(&[]);
        std::fs::create_dir_all(odd.join("sub").join("desktop.ini")).unwrap();
        assert_eq!(refuse_reason_attrs(&odd, MAX_ENTRIES, MAX_FILE_BYTES, &both), None);
    }

    /// Subfolders count toward the entry cap.
    #[test]
    fn subfolders_count_toward_the_entry_cap() {
        let dir = folder(&[("a.txt", b"x")]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        assert!(refuse_reason_attrs(&dir, 1, MAX_FILE_BYTES, &|_, _| 0).is_some_and(|w| w.contains("more than 1 entries")));
        assert_eq!(refuse_reason_attrs(&dir, 2, MAX_FILE_BYTES, &|_, _| 0), None);
    }

    /// Elsewhere there are no such attributes, so nothing below the folder is ever read: unchanged.
    #[cfg(not(windows))]
    #[test]
    fn off_windows_a_subfolder_is_never_read() {
        let dir = folder(&[]);
        std::fs::create_dir(dir.join("planted")).unwrap();
        std::fs::write(dir.join("planted").join("desktop.ini"), REMOTE_INI).unwrap();
        assert_eq!(refuse_reason(&dir), None);
    }

    /// Windows: a really read-only subfolder, as `attrib +r` makes it. Run by the Windows leg only.
    #[cfg(windows)]
    #[test]
    fn a_read_only_subfolder_on_windows_has_its_desktop_ini_judged() {
        let dir = folder(&[]);
        let sub = dir.join("planted");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("desktop.ini"), REMOTE_INI).unwrap();
        assert_eq!(refuse_reason(&dir), None, "unmarked: not read");
        let mut perms = std::fs::metadata(&sub).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&sub, perms).unwrap();
        let why = refuse_reason(&dir);
        let mut perms = std::fs::metadata(&sub).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&sub, perms).unwrap();
        assert!(why.is_some_and(|w| w.contains("planted/desktop.ini names another machine")), "marked: judged");
    }

    #[cfg(unix)]
    #[test]
    fn a_marked_subfolder_that_cannot_be_read_or_is_a_link_refuses() {
        use std::os::unix::fs::PermissionsExt;
        let both = |_: &std::fs::DirEntry, _: &std::fs::Metadata| ATTR_READONLY;
        // desktop.ini is a link.
        let linked = folder(&[("target.txt", b"x")]);
        std::fs::create_dir(linked.join("sub")).unwrap();
        std::os::unix::fs::symlink(linked.join("target.txt"), linked.join("sub").join("desktop.ini")).unwrap();
        assert!(refuse_reason_attrs(&linked, MAX_ENTRIES, MAX_FILE_BYTES, &both).is_some_and(|w| w.contains("sub/desktop.ini is a link")));
        // desktop.ini cannot be read.
        let locked = folder(&[]);
        std::fs::create_dir(locked.join("sub")).unwrap();
        std::fs::write(locked.join("sub").join("desktop.ini"), b"[.ShellClassInfo]").unwrap();
        std::fs::set_permissions(locked.join("sub").join("desktop.ini"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(locked.join("sub").join("desktop.ini")).is_err() {
            assert!(refuse_reason_attrs(&locked, MAX_ENTRIES, MAX_FILE_BYTES, &both).is_some_and(|w| w.contains("could not scan")));
        }
        // The subfolder itself is a link marked read-only or system.
        let target = folder(&[]);
        let holder = folder(&[]);
        std::os::unix::fs::symlink(&target, holder.join("sub")).unwrap();
        assert!(refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &both).is_some_and(|w| w.contains("is a link marked")));
        // An unmarked link to a folder is not read through and does not refuse.
        assert_eq!(refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &|_, _| 0), None);
    }

    #[test]
    fn a_file_too_big_to_judge_refuses() {
        let at_limit = folder(&[("a.scf", &vec![b'x'; MAX_FILE_BYTES as usize])]);
        assert_eq!(refuse_reason(&at_limit), None, "exactly the limit is read in full");
        let over = folder(&[("a.scf", &vec![b'x'; MAX_FILE_BYTES as usize + 1])]);
        assert!(refuse_reason(&over).is_some_and(|w| w.contains("larger than")));
        // The remote name sits past the limit: the file is refused, never read to the end.
        let mut hidden = vec![b' '; MAX_FILE_BYTES as usize];
        hidden.extend_from_slice(br"IconFile=\\203.0.113.1\x.ico");
        assert!(refuse_reason(&folder(&[("a.scf", &hidden)])).is_some());
    }

    #[test]
    fn too_many_entries_refuses() {
        let names: Vec<String> = (0..5).map(|i| format!("f{i}.txt")).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"x".as_slice())).collect();
        let dir = folder(&files);
        assert_eq!(refuse_reason_with(&dir, 5, MAX_FILE_BYTES), None, "exactly the cap is scanned");
        assert!(refuse_reason_with(&dir, 4, MAX_FILE_BYTES).is_some_and(|w| w.contains("more than 4 entries")));
    }

    #[test]
    fn a_folder_that_cannot_be_listed_refuses() {
        let missing = std::env::temp_dir().join(format!("pb-folder-scan-missing-{}", crate::db::new_id()));
        assert!(refuse_reason(&missing).is_some_and(|w| w.contains("could not scan")));
        // A file where the folder should be.
        let dir = folder(&[("plain.txt", b"x")]);
        assert!(refuse_reason(&dir.join("plain.txt")).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_or_an_unreadable_candidate_refuses() {
        use std::os::unix::fs::PermissionsExt;
        let linked = folder(&[("target.txt", b"x")]);
        std::os::unix::fs::symlink(linked.join("target.txt"), linked.join("a.scf")).unwrap();
        assert!(refuse_reason(&linked).is_some_and(|w| w.contains("is a link")));

        let locked = folder(&[("a.scf", b"IconFile=C:\\x.ico")]);
        std::fs::set_permissions(locked.join("a.scf"), std::fs::Permissions::from_mode(0o000)).unwrap();
        // A process allowed to read it anyway (root) cannot show the refusal.
        if std::fs::read(locked.join("a.scf")).is_err() {
            assert!(refuse_reason(&locked).is_some_and(|w| w.contains("could not scan")));
        }
    }

    #[test]
    fn the_text_rules() {
        for remote in [
            r"\\host\share", "//host/share", r"\/host/share", r"x \\host", "=\\\\host", r"\\%computername%\x",
            r"\\[::1]\x", r"\\?\UNC\host\x", r"\\?\unc\host\x", r"\??\UNC\host\x", "http://h/x", "HTTPS://h/x", "smb://h/x",
            "file://host/x", "file:////host/x", r"file:\\host\x", r"\\.\UNC\host\x", r"\\?\GLOBALROOT\Device\Mup\host\x",
            r"\\.\GLOBALROOT\Device\LanmanRedirector\;x\host\x", r"http:\\host\x", r"\??\GLOBALROOT\Device\Mup\host",
            r"\\.\Global\UNC\host\x", r"\\?\GLOBAL??\UNC\host\x", r"\\.\Global\GLOBALROOT\Device\Mup\host\x", r"\??\Global\UNC\host\x",
            r"\Device\Mup\host\x", r"\device\LanmanRedirector\host",
        ] {
            assert!(text_names_remote(remote), "not caught: {remote}");
        }
        for local in [
            r"C:\x\y", r"C:\\x", r"\\?\C:\x", r"\\.\C:\x", r"\\.\pipe\x", r"\\?\Volume{00000000-0000-0000-0000-000000000000}\x", r"\\ ", "\\\\", "file:///C:/x", "file:///", "ftp:x", "res://shell32.dll/1",
            "[Shell]\r\nCommand=2\r\n", "",
        ] {
            assert!(!text_names_remote(local), "wrongly caught: {local}");
        }
        // A namespace is not a location; a location inside one, or an unclosed one, still is.
        assert!(!text_names_remote(r#"<a xmlns="http://schemas.microsoft.com/x" xmlns:b='http://example.test/y'>"#));
        assert!(text_names_remote(r#"<a xmlns="http://schemas.microsoft.com/x"><url>\\host\x</url></a>"#));
        assert!(text_names_remote(r#"<a xmlns="http://example.test/x"#));
        assert!(text_names_remote(r#"<a xmlns="x><url>\\host\x</url></a>"#));
    }
}
