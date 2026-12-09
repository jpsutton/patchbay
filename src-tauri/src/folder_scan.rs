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
//! One level down is read in one case only. Microsoft's "How to Customize Folders with Desktop.ini"
//! (learn.microsoft.com/en-us/windows/win32/shell/how-to-customize-folders-with-desktop-ini) has a
//! folder made a system folder, which sets the read-only bit, "to indicate that the special behavior
//! reserved for Desktop.ini should be enabled": Explorer draws a subfolder from its own `desktop.ini`
//! only when the subfolder is read-only or system. Such a subfolder's `desktop.ini` is judged like the
//! folder's own files. A marked link (Windows keeps System junctions such as `Application Data` in the
//! profile folder) is judged where it points, one hop and no further, and a target that is not a plain
//! local path (a share, `\\?\Volume{GUID}\`, anything that cannot be classified) refuses. Nothing
//! deeper, and nothing from an unmarked subfolder. Reading a OneDrive placeholder's `desktop.ini` may
//! download it: a cloud reparse tag is not a link and is not refused.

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
    refuse_reason_env(dir, max_entries, max_bytes, attrs, &is_access_denied)
}

/// An error the scan may ignore on a marked folder's `desktop.ini`.
type Ignored = dyn Fn(&std::io::Error) -> bool;

/// Windows error 5, `ERROR_ACCESS_DENIED`, and nothing else: not `ErrorKind::PermissionDenied`, which is
/// broader (a sharing violation, 32, must still refuse), and not the same number elsewhere (errno 5 is
/// an I/O error on Unix). Explorer reads the file with the same rights as this process, so a file that
/// is denied here draws nothing there either (`System Volume Information` on a drive root).
fn is_access_denied(e: &std::io::Error) -> bool {
    cfg!(windows) && e.raw_os_error() == Some(5)
}

fn refuse_reason_env(dir: &Path, max_entries: usize, max_bytes: u64, attrs: &Attributes, ignored: &Ignored) -> Option<String> {
    match scan(dir, max_entries, max_bytes, attrs, ignored) {
        Ok(found) => found,
        Err(e) => Some(format!("could not scan the folder: {e}")),
    }
}

fn scan(dir: &Path, max_entries: usize, max_bytes: u64, attrs: &Attributes, ignored: &Ignored) -> std::io::Result<Option<String>> {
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
        let raw = entry.file_name().to_string_lossy().to_ascii_lowercase();
        // Win32 drops trailing dots and spaces from a name, so `a.scf.` is `a.scf` to the shell.
        let name = raw.trim_end_matches(['.', ' ']);
        // A subfolder (or a link standing for one) marked read-only or system gets its icon from its own
        // `desktop.ini`.
        let kind = entry.file_type()?;
        if (kind.is_dir() || kind.is_symlink()) && attrs(&entry, &entry.metadata()?) & (ATTR_READONLY | ATTR_SYSTEM) != 0 {
            if raw.len() != name.len() {
                // Win32 reads `evil.\desktop.ini` as `evil\desktop.ini`: not the folder that was listed.
                return Ok(Some(format!("{name} is a marked folder with a name Windows rewrites")));
            }
            let folder = if kind.is_symlink() {
                // One hop: where the link points, judged as a plain local path (relative to this folder).
                let folder = match linked_folder(dir, std::fs::read_link(entry.path())?) {
                    Ok(folder) => folder,
                    Err(why) => return Ok(Some(format!("{name} is a marked link {why}"))),
                };
                // Nothing on the way to the target may be a link either: `symlink_metadata` and every read
                // below resolve the components before the last, so an unmarked link in the middle would be
                // followed, off this machine if it points there.
                if through_a_link(dir, &folder)? {
                    return Ok(Some(format!("{name} is a marked link through another link")));
                }
                // A target that is itself a link (a name-surrogate reparse point) is a chain: refused. Other
                // reparse points (OneDrive placeholders) are not links to std and are read as they are.
                match std::fs::symlink_metadata(&folder) {
                    Ok(meta) if meta.file_type().is_symlink() => return Ok(Some(format!("{name} is a marked link to another link"))),
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound || ignored(&e) => {}
                    Err(e) => return Err(e),
                }
                folder
            } else {
                entry.path()
            };
            if let Some(why) = judge_marked_folder(&folder, name, max_bytes, ignored)? {
                return Ok(Some(why));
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

/// Where a marked link in `dir` points, or why that cannot be followed. A relative target is relative to
/// `dir` (the link's parent), an absolute one replaces it. On Windows the target must be a plain local
/// path: a drive path, verbatim or not, or a relative one; a share (`foreign_location`, which knows UNC,
/// `\\?\UNC\` and `\??\`), `\\?\Volume{GUID}\` and anything else that cannot be classified refuse.
fn linked_folder(dir: &Path, target: std::path::PathBuf) -> Result<std::path::PathBuf, &'static str> {
    if cfg!(windows) {
        if patchbay_agent::foreign_location(Path::new(""), &target) {
            return Err("to another machine");
        }
        if !windows_local_form(&target.to_string_lossy()) {
            return Err("to a path that cannot be classified");
        }
    }
    Ok(dir.join(target))
}

/// Whether a proper ancestor of `folder` that is not part of `dir` (the folder being scanned, already
/// resolved by the caller) is a link. A relative target is checked component by component from `dir`, an
/// absolute one from its root; each check touches only components already found not to be links, so it
/// cannot be led anywhere. A missing component ends the walk (the target does not exist: nothing to read);
/// any other error is the caller's, and refuses.
fn through_a_link(dir: &Path, folder: &Path) -> std::io::Result<bool> {
    let mut at = std::path::PathBuf::new();
    let mut components = folder.components().peekable();
    while let Some(part) = components.next() {
        at.push(part);
        // The last component is the target itself (judged by the caller), a prefix or a root is no folder,
        // and `dir` and what is above it were resolved by the caller.
        if components.peek().is_none() || matches!(part, std::path::Component::Prefix(_) | std::path::Component::RootDir) || dir.starts_with(&at) {
            continue;
        }
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(true),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            // Any other error, access denied included, refuses: stepping over a component that cannot be
            // examined would resolve through it unseen.
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Whether a link target is written as a plain local path: `C:\x`, `\\?\C:\x`, or relative with no
/// drive and no colon at all (a colon after the first two characters names an alternate stream).
/// Rooted without a drive (`\x`), drive-relative (`C:x`), UNC, `\\?\UNC\`, `\\?\Volume{...}\`,
/// `\??\` and `\\.\` are not.
fn windows_local_form(target: &str) -> bool {
    let t = target.replace('/', "\\");
    let drive = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\') && !s[2..].contains(':')
    };
    if let Some(rest) = t.strip_prefix(r"\\?\") {
        return drive(rest);
    }
    if t.starts_with('\\') {
        return false;
    }
    drive(&t) || !t.contains(':')
}

/// Judge the `desktop.ini` of a marked folder. Not found is nothing to read, and so is what `ignored`
/// says (access denied on Windows). Any other error refuses.
fn judge_marked_folder(folder: &Path, name: &str, max_bytes: u64, ignored: &Ignored) -> std::io::Result<Option<String>> {
    match judge_file(&folder.join("desktop.ini"), &format!("{name}/desktop.ini"), max_bytes) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || ignored(&e) => Ok(None),
        found => found,
    }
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
    fn folder(files: &[(&str, &[u8])]) -> crate::test_support::TestDir {
        // Canonical on Unix (macOS keeps `/var` as a link): a test that checks the way to a link target must
        // not start from a path that is itself reached through a link.
        #[cfg(unix)]
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        #[cfg(not(unix))]
        let base = std::env::temp_dir();
        let dir = crate::test_support::TestDir::under(&base, "pb", "folder-scan");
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

    /// A marker for the folder (or link) with this name only.
    #[cfg(unix)]
    fn marks(name: &'static str) -> impl Fn(&std::fs::DirEntry, &std::fs::Metadata) -> u32 {
        move |e, _| if e.file_name() == name { ATTR_READONLY | ATTR_SYSTEM } else { 0 }
    }

    const CLEAN_INI: &[u8] = b"[.ShellClassInfo]\r\nIconResource=C:\\x.ico,0\r\n";

    /// Only Windows error 5 is ignored; the real predicate is `false` for everything else, `ErrorKind`
    /// alone included (a sharing violation, 32, must still refuse).
    #[test]
    fn only_access_denied_is_ignored() {
        use std::io::{Error, ErrorKind};
        assert!(!is_access_denied(&Error::new(ErrorKind::PermissionDenied, "no raw code")), "PermissionDenied by kind is not enough");
        assert!(!is_access_denied(&Error::from(ErrorKind::NotFound)));
        assert!(!is_access_denied(&Error::from_raw_os_error(32)), "sharing violation");
        assert!(!is_access_denied(&Error::from_raw_os_error(1314)), "privilege not held");
        // Error 5 is access denied on Windows only; on Unix it is an I/O error.
        assert_eq!(is_access_denied(&Error::from_raw_os_error(5)), cfg!(windows));
    }

    #[cfg(unix)]
    #[test]
    fn a_marked_subfolder_with_a_link_for_its_desktop_ini_refuses_and_an_ignored_error_draws_nothing() {
        use std::os::unix::fs::PermissionsExt;
        // desktop.ini is a link.
        let linked = folder(&[("target.txt", b"x")]);
        std::fs::create_dir(linked.join("sub")).unwrap();
        std::os::unix::fs::symlink(linked.join("target.txt"), linked.join("sub").join("desktop.ini")).unwrap();
        assert!(refuse_reason_attrs(&linked, MAX_ENTRIES, MAX_FILE_BYTES, &marks("sub")).is_some_and(|w| w.contains("sub/desktop.ini is a link")));
        // desktop.ini cannot be read by this user. The error is ignored only when the predicate says so
        // (Windows error 5 on the real one); any other error refuses. A process allowed to read it anyway
        // (root) cannot show this.
        let locked = folder(&[]);
        std::fs::create_dir(locked.join("sub")).unwrap();
        std::fs::write(locked.join("sub").join("desktop.ini"), REMOTE_INI).unwrap();
        std::fs::set_permissions(locked.join("sub").join("desktop.ini"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(locked.join("sub").join("desktop.ini")).is_err() {
            let scan = |ignored: &Ignored| refuse_reason_env(&locked, MAX_ENTRIES, MAX_FILE_BYTES, &marks("sub"), ignored);
            assert_eq!(scan(&|e| e.kind() == std::io::ErrorKind::PermissionDenied), None, "an ignored error draws nothing");
            assert!(scan(&|_| false).is_some_and(|w| w.contains("could not scan")), "any other error refuses");
            assert!(refuse_reason_attrs(&locked, MAX_ENTRIES, MAX_FILE_BYTES, &marks("sub")).is_some_and(|w| w.contains("could not scan")), "the real predicate is Windows-only");
        }
        // The folder's OWN candidate files that cannot be read still refuse (`a_link_or_an_unreadable_candidate_refuses`).
    }

    /// Windows keeps System junctions in ordinary folders (`Application Data`, `Documents and Settings`):
    /// a marked link is judged where it points, not refused for being a link.
    #[cfg(unix)]
    #[test]
    fn a_marked_link_is_judged_where_it_points() {
        let scan_holder = |target: &Path| {
            let holder = folder(&[]);
            std::os::unix::fs::symlink(target, holder.join("legacy")).unwrap();
            refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &marks("legacy"))
        };
        let clean = folder(&[("desktop.ini", CLEAN_INI)]);
        let planted = folder(&[("desktop.ini", REMOTE_INI)]);
        assert_eq!(scan_holder(&clean), None, "a link to a clean folder");
        assert_eq!(scan_holder(&folder(&[])), None, "a link to a folder with no desktop.ini");
        assert_eq!(scan_holder(&folder(&[]).join(format!("pb-gone-{}", crate::db::new_id()))), None, "a dangling link draws nothing");
        assert!(scan_holder(&planted).is_some_and(|w| w.contains("legacy/desktop.ini names another machine")), "a link to a planted folder");
        assert!(scan_holder(&folder(&[("desktop.ini", &vec![b'x'; MAX_FILE_BYTES as usize + 1])])).is_some_and(|w| w.contains("larger than")), "the target's file is judged by the same rules");
        // An unmarked link is not followed at all.
        let holder = folder(&[]);
        std::os::unix::fs::symlink(&planted, holder.join("legacy")).unwrap();
        assert_eq!(refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &|_, _| 0), None);
        // A relative target is relative to the link's parent.
        let rel = folder(&[]);
        std::fs::create_dir(rel.join("real")).unwrap();
        std::fs::write(rel.join("real").join("desktop.ini"), REMOTE_INI).unwrap();
        std::os::unix::fs::symlink("real", rel.join("legacy")).unwrap();
        assert!(refuse_reason_attrs(&rel, MAX_ENTRIES, MAX_FILE_BYTES, &marks("legacy")).is_some_and(|w| w.contains("legacy/desktop.ini names another machine")), "relative target");
    }

    /// One hop only: a marked link whose target is itself a link refuses, wherever that second link goes.
    #[cfg(unix)]
    #[test]
    fn a_marked_link_to_another_link_refuses() {
        let holder = folder(&[]);
        let clean = folder(&[("desktop.ini", CLEAN_INI)]);
        std::os::unix::fs::symlink(&clean, holder.join("second")).unwrap();
        std::os::unix::fs::symlink(holder.join("second"), holder.join("legacy")).unwrap();
        assert!(refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &marks("legacy")).is_some_and(|w| w.contains("marked link to another link")));
        // The same link, unmarked, is not followed.
        assert_eq!(refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &|_, _| 0), None);
    }

    /// Nothing on the way to the target may be a link: an unmarked link in the middle is not looked
    /// through, wherever it points (a share, on Windows).
    #[cfg(unix)]
    #[test]
    fn a_marked_link_through_another_link_refuses() {
        let holder = folder(&[]);
        let beyond = folder(&[]);
        std::fs::create_dir(beyond.join("x")).unwrap();
        std::fs::write(beyond.join("x").join("desktop.ini"), REMOTE_INI).unwrap();
        std::os::unix::fs::symlink(&beyond, holder.join("other")).unwrap();
        for target in [Path::new("other/x").to_path_buf(), holder.join("other").join("x")] {
            let _ = std::fs::remove_file(holder.join("legacy"));
            std::os::unix::fs::symlink(&target, holder.join("legacy")).unwrap();
            let why = refuse_reason_attrs(&holder, MAX_ENTRIES, MAX_FILE_BYTES, &marks("legacy"));
            assert!(why.is_some_and(|w| w.contains("marked link through another link")), "{target:?}");
        }
        // The same ways, with no link on them, are read as before.
        let plain = folder(&[]);
        std::fs::create_dir_all(plain.join("a").join("b")).unwrap();
        std::fs::write(plain.join("a").join("b").join("desktop.ini"), CLEAN_INI).unwrap();
        for target in [Path::new("a/b").to_path_buf(), plain.join("a").join("b")] {
            std::os::unix::fs::symlink(&target, plain.join("legacy")).unwrap();
            assert_eq!(refuse_reason_attrs(&plain, MAX_ENTRIES, MAX_FILE_BYTES, &marks("legacy")), None, "{target:?}");
            std::fs::remove_file(plain.join("legacy")).unwrap();
        }
    }

    /// Where a marked link points: relative to its folder, absolute as it is. On Windows another
    /// machine's share, and any form that cannot be classified, are never followed.
    #[test]
    fn linked_folder_resolves_the_target() {
        let here = Path::new("/a/b");
        assert_eq!(linked_folder(here, "sub".into()), Ok(here.join("sub")));
        assert_eq!(linked_folder(here, "../c".into()), Ok(here.join("../c")));
        #[cfg(unix)]
        assert_eq!(linked_folder(here, "/x/y".into()), Ok("/x/y".into()));
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_link_to_a_share_or_an_unclassifiable_form_is_refused() {
        let here = Path::new(r"C:\Users\x");
        for refused in [
            r"\\?\UNC\203.0.113.1\s", r"\\203.0.113.1\s\x", r"\??\UNC\203.0.113.1\s", r"\\.\UNC\203.0.113.1\s",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\x", r"\\?\GLOBALROOT\Device\Mup\203.0.113.1\s", r"\x", r"C:x", r"C:\x:stream",
        ] {
            assert!(linked_folder(here, refused.into()).is_err(), "{refused}");
        }
        for allowed in [r"C:\Users\y", r"\\?\C:\Users\y", r"D:\", "y", r"..\y"] {
            assert!(linked_folder(here, allowed.into()).is_ok(), "{allowed}");
        }
    }

    /// The classifier alone, on every platform.
    #[test]
    fn local_forms_of_a_link_target() {
        for local in [r"C:\x", r"c:\x\y", "C:/x", r"\\?\C:\x", r"\\?\c:\x", r"C:\", "C:", r"x", r"x\y", r"..\x", "./x"] {
            assert!(windows_local_form(local), "{local}");
        }
        for other in [
            r"\\h\s", "//h/s", r"\x", "/x", r"C:x", r"\\?\UNC\h\s", r"\\?\unc\h\s", r"\\?\Volume{0}\x", r"\??\C:\x", r"\\.\C:\x",
            r"\\.\UNC\h\s", r"\\?\GLOBALROOT\Device\Mup\h", r"C:\x:stream", r"x:stream", r"\\?\C:x", r"\\?\C:\x:s", "",
        ] {
            if other.is_empty() {
                assert!(windows_local_form(other), "an empty target is relative and local: it resolves to the folder itself");
            } else {
                assert!(!windows_local_form(other), "{other}");
            }
        }
    }

    /// Win32 rewrites `evil.\desktop.ini` to `evil\desktop.ini`; a marked folder with such a name refuses.
    #[test]
    fn a_marked_subfolder_with_a_name_windows_rewrites_refuses() {
        for name in ["evil.", "evil ", "evil. ."] {
            let dir = folder(&[]);
            // Win32 itself drops the trailing dot or space on create; the verbatim form keeps it.
            let made = if cfg!(windows) { std::fs::create_dir(format!(r"\\?\{}\{name}", dir.display())) } else { std::fs::create_dir(dir.join(name)) };
            if made.is_err() {
                assert!(!cfg!(windows), "the verbatim form must be able to hold {name:?}");
                continue; // a file system that cannot hold the name cannot hold the plant either
            }
            let both = |_: &std::fs::DirEntry, _: &std::fs::Metadata| ATTR_READONLY;
            assert!(refuse_reason_attrs(&dir, MAX_ENTRIES, MAX_FILE_BYTES, &both).is_some_and(|w| w.contains("name Windows rewrites")), "{name:?}");
            assert_eq!(refuse_reason_attrs(&dir, MAX_ENTRIES, MAX_FILE_BYTES, &|_, _| 0), None, "unmarked: not read");
        }
    }

    /// Real junctions, real System+Hidden attributes, real access rights: the Windows leg's own tests.
    #[cfg(windows)]
    mod real_windows {
        use super::*;
        use std::os::windows::fs::OpenOptionsExt;

        fn cmd(args: &[&str]) {
            let out = std::process::Command::new("cmd").arg("/C").args(args).output().unwrap();
            assert!(out.status.success(), "cmd {args:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }

        /// `mklink /J link target`, then System+Hidden on the link itself, as Windows keeps `Application Data`.
        fn legacy_junction(link: &Path, target: &Path) {
            cmd(&["mklink", "/J", &link.display().to_string(), &target.display().to_string()]);
            cmd(&["attrib", "+s", "+h", &link.display().to_string(), "/L"]);
        }

        /// A folder `name` under `store`, which the test keeps alive (the folder goes with it) and does not scan.
        fn local_folder(store: &Path, name: &str, ini: Option<&[u8]>) -> std::path::PathBuf {
            let sub = store.join(name);
            std::fs::create_dir(&sub).unwrap();
            if let Some(ini) = ini {
                std::fs::write(sub.join("desktop.ini"), ini).unwrap();
            }
            sub
        }

        #[test]
        fn a_legacy_system_hidden_junction_does_not_refuse_a_reveal() {
            // Home, `C:\`, Documents: System+Hidden junctions to clean local folders.
            let holder = folder(&[("notes.txt", b"x")]);
            let store = folder(&[]);
            legacy_junction(&holder.join("Application Data"), &local_folder(&store, "real", Some(CLEAN_INI)));
            legacy_junction(&holder.join("Documents and Settings"), &local_folder(&store, "none", None));
            let gone = local_folder(&store, "gone", None);
            legacy_junction(&holder.join("Dangling"), &gone);
            std::fs::remove_dir(&gone).unwrap();
            assert_eq!(refuse_reason(&holder), None);
        }

        #[test]
        fn a_marked_junction_to_a_target_with_a_remote_desktop_ini_refuses() {
            let holder = folder(&[]);
            let store = folder(&[]);
            legacy_junction(&holder.join("Planted"), &local_folder(&store, "real", Some(REMOTE_INI)));
            assert!(refuse_reason(&holder).is_some_and(|w| w.contains("planted/desktop.ini names another machine")));
            // An unmarked junction is not followed.
            let plain = folder(&[]);
            cmd(&["mklink", "/J", &plain.join("Plain").display().to_string(), &local_folder(&store, "real2", Some(REMOTE_INI)).display().to_string()]);
            assert_eq!(refuse_reason(&plain), None);
        }

        #[test]
        fn a_marked_link_to_a_share_refuses() {
            // A directory symlink needs the symlink privilege (Developer Mode or elevation); creating it
            // touches no network. Without the privilege this cannot run, and says so.
            let holder = folder(&[]);
            for (name, target) in [("Unc", r"\\203.0.113.1\share"), ("Verbatim", r"\\?\UNC\203.0.113.1\share")] {
                let link = holder.join(name);
                if let Err(e) = std::os::windows::fs::symlink_dir(target, &link) {
                    eprintln!("SKIPPED {name}: cannot create a symlink here: {e}");
                    continue;
                }
                cmd(&["attrib", "+s", "+h", &link.display().to_string(), "/L"]);
                let why = refuse_reason(&holder);
                assert!(why.is_some_and(|w| w.contains(&format!("{} is a marked link", name.to_ascii_lowercase()))), "{name}");
                std::fs::remove_dir(&link).unwrap();
            }
        }

        /// An unmarked junction in the middle of a marked junction's target is not looked through.
        #[test]
        fn a_marked_junction_through_another_junction_refuses() {
            let holder = folder(&[]);
            let real = folder(&[]);
            std::fs::create_dir(real.join("x")).unwrap();
            std::fs::write(real.join("x").join("desktop.ini"), CLEAN_INI).unwrap();
            cmd(&["mklink", "/J", &holder.join("other").display().to_string(), &real.display().to_string()]);
            legacy_junction(&holder.join("Legacy"), &holder.join("other").join("x"));
            // Windows may store the resolved target; then there is no link on the way to test.
            if !std::fs::read_link(holder.join("Legacy")).unwrap().to_string_lossy().contains("other") {
                eprintln!("SKIPPED: the junction stored the resolved target");
                return;
            }
            assert!(refuse_reason(&holder).is_some_and(|w| w.contains("legacy is a marked link through another link")));
        }

        /// The same through a directory symlink to a share (needs the symlink privilege; says so if not).
        #[test]
        fn a_marked_symlink_through_a_symlink_to_a_share_refuses() {
            let holder = folder(&[]);
            if let Err(e) = std::os::windows::fs::symlink_dir(r"\\203.0.113.1\share", holder.join("other")) {
                eprintln!("SKIPPED: cannot create a symlink here: {e}");
                return;
            }
            std::os::windows::fs::symlink_dir(r"other\x", holder.join("Legacy")).unwrap();
            cmd(&["attrib", "+s", "+h", &holder.join("Legacy").display().to_string(), "/L"]);
            assert!(refuse_reason(&holder).is_some_and(|w| w.contains("legacy is a marked link through another link")));
        }

        #[test]
        fn a_marked_junction_to_another_junction_refuses() {
            let holder = folder(&[]);
            let store = folder(&[]);
            let second = store.join("second");
            cmd(&["mklink", "/J", &second.display().to_string(), &local_folder(&store, "real", Some(CLEAN_INI)).display().to_string()]);
            legacy_junction(&holder.join("Chain"), &second);
            assert!(refuse_reason(&holder).is_some_and(|w| w.contains("marked link to another link")));
        }

        /// Error 5 on a marked subfolder's `desktop.ini` draws nothing; another error (a sharing violation)
        /// refuses.
        #[test]
        fn access_denied_is_ignored_and_a_sharing_violation_refuses() {
            let user = std::env::var("USERNAME").unwrap();
            let holder = folder(&[]);
            let sub = holder.join("System Volume Information");
            std::fs::create_dir(&sub).unwrap();
            let ini = sub.join("desktop.ini");
            std::fs::write(&ini, REMOTE_INI).unwrap();
            cmd(&["attrib", "+s", &sub.display().to_string()]);

            // Denied read: error 5.
            cmd(&["icacls", &ini.display().to_string(), "/deny", &format!("{user}:(RD)")]);
            let denied = std::fs::File::open(&ini).unwrap_err();
            assert_eq!(denied.raw_os_error(), Some(5), "the plant must produce error 5: {denied}");
            let ignored = refuse_reason(&holder);
            cmd(&["icacls", &ini.display().to_string(), "/remove:d", &user]);
            assert_eq!(ignored, None, "access denied draws nothing");

            // Held open with no sharing: error 32, which is not ignored.
            let hold = std::fs::OpenOptions::new().read(true).share_mode(0).open(&ini).unwrap();
            let held = std::fs::File::open(&ini).unwrap_err();
            assert_eq!(held.raw_os_error(), Some(32), "the plant must produce error 32: {held}");
            let why = refuse_reason(&holder);
            drop(hold);
            assert!(why.is_some_and(|w| w.contains("could not scan")), "a sharing violation refuses");
            // Readable again: judged, and it names a share.
            assert!(refuse_reason(&holder).is_some_and(|w| w.contains("names another machine")));
        }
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
        let base = crate::test_support::TestDir::new("pb", "folder-scan-missing");
        let missing = base.join("gone");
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
