//! Cursor's Workspace Trust. Its CLI starts no session in a folder it doesn't trust, so Patchbay asks
//! the person and, on their click only, starts the agent once with [`FLAG`]. Cursor then trusts the
//! folder of the agent process and everything inside it, and remembers that.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

pub const FLAG: &str = "--trust";

/// Cursor's refusal of `session/new` and `session/load` in an untrusted folder.
pub fn is_refusal(agent: &str, message: &str) -> bool {
    agent == "cursor" && message.contains("Workspace Trust Required")
}

/// The real folder behind `cwd`: what the card shows and what gets trusted.
pub fn resolve(cwd: &Path) -> Option<String> {
    let real = std::fs::canonicalize(cwd).ok()?;
    crate::win_path::plain_folder(real)?.into_os_string().into_string().ok()
}

#[cfg(unix)]
fn same_folder(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // By inode: one folder can have several paths (another letter case, a macOS firmlink).
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_folder(a: &Path, b: &Path) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Whether Patchbay offers to trust `folder` (resolved): never a filesystem root, the home folder or
/// a folder holding it, since trust covers everything inside. With no known home, never.
pub fn offerable(folder: &str, home: Option<&Path>) -> bool {
    let folder = Path::new(folder);
    let Some(home) = home.filter(|_| folder.parent().is_some()) else { return false };
    let Some(real_home) = resolve(home).filter(|_| home.is_absolute()) else { return false };
    let homes = [home.to_path_buf(), PathBuf::from(real_home)];
    // `folder` holds a home if some tail of the home's path, taken from `folder`, is the home.
    !homes.iter().any(|home| {
        home.ancestors().any(|above| home.strip_prefix(above).is_ok_and(|tail| same_folder(&folder.join(tail), home)))
    })
}

/// What the session says when Cursor refused the folder.
pub fn refusal_message(folder: &str, offered: bool, home: Option<&Path>) -> String {
    let terminal = "run `cursor-agent` in that folder in a terminal, answer its trust question, then press Restart";
    if !offerable(folder, home) {
        format!(
            "Cursor doesn't trust {folder}, so it didn't start. Patchbay doesn't offer to trust this folder, \
             because Cursor would also trust everything inside it. Use a project folder, or {terminal}."
        )
    } else if offered {
        format!("Cursor doesn't trust {folder}, so it didn't start. Trust it here, or {terminal}.")
    } else {
        format!("Cursor doesn't trust {folder}, so it didn't start. To trust it, {terminal}.")
    }
}

/// The message for a `--trust` start by a Cursor CLI that doesn't know the option.
pub fn unknown_flag_message(cwd: &str, error: &str) -> Option<String> {
    let lower = error.to_lowercase();
    let unknown = ["unknown option", "unknown argument", "unexpected argument"].iter().any(|s| lower.contains(s));
    (unknown && lower.contains(FLAG)).then(|| {
        format!(
            "This Cursor CLI can't be told to trust a folder from Patchbay. Run `cursor-agent` in {cwd} in a \
             terminal, answer its trust question, then press Restart."
        )
    })
}

/// Checked again at the click: the folder to start in, only if `cwd` still resolves to the folder
/// the card showed.
pub fn grant(agent: &str, cwd: &str, shown: &str, home: Option<&Path>) -> Result<(PathBuf, Pin)> {
    if agent != "cursor" {
        bail!("this session no longer uses Cursor, so nothing was trusted");
    }
    // Taken before the checks, so a swap after any of them changes what the child is compared with.
    let pin = pin(Path::new(shown), home);
    if resolve(Path::new(cwd)).as_deref() != Some(shown) {
        bail!("the session's folder is no longer {shown}, so nothing was trusted. Press Restart to see the folder again.");
    }
    if !offerable(shown, home) {
        bail!("Patchbay doesn't trust {shown}: Cursor would also trust everything inside it");
    }
    match pin {
        Some(pin) => Ok((PathBuf::from(shown), pin)),
        None => bail!("{shown} is not a folder Patchbay can trust, so nothing was trusted"),
    }
}

/// The directory a trusted start must run in: its device and inode (unused on Windows).
pub type Pin = (u64, u64);

/// `folder` itself, not what a link there points at, and never the home folder or one holding it.
#[cfg(unix)]
fn pin(folder: &Path, home: Option<&Path>) -> Option<Pin> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(folder).ok().filter(|m| m.is_dir())?;
    let id = (meta.dev(), meta.ino());
    let holds_home = home?.ancestors().any(|a| std::fs::metadata(a).is_ok_and(|m| (m.dev(), m.ino()) == id));
    (!holds_home).then_some(id)
}

#[cfg(not(unix))]
fn pin(folder: &Path, _: Option<&Path>) -> Option<Pin> {
    folder.is_dir().then_some((0, 0))
}

/// Run in the child, after it has entered its folder and before the agent starts: fails when that
/// is not the pinned directory. Only async-signal-safe calls.
#[cfg(unix)]
pub fn require_cwd(pin: Pin) -> std::io::Result<()> {
    // SAFETY: `stat` is plain data, and the path is a NUL-terminated literal.
    let mut here: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(c".".as_ptr(), &mut here) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (here.st_dev as u64, here.st_ino as u64) != pin {
        return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cursors_trust_refusal_counts() {
        assert!(is_refusal("cursor", "Invalid request: Workspace Trust Required: /x is not trusted."));
        assert!(!is_refusal("claude-code", "Workspace Trust Required"));
        assert!(!is_refusal("cursor", "Invalid request: no such model"));
    }

    #[test]
    fn home_its_parents_and_roots_are_never_offered() {
        let dir = crate::test_support::TestDir::new("pb", "trust-home");
        let home = dir.join("users/me");
        std::fs::create_dir_all(home.join("project")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let at = |p: &Path| offerable(&resolve(p).unwrap(), Some(&home));
        assert!(at(&home.join("project")));
        assert!(at(&dir.join("other")));
        assert!(!at(&home));
        assert!(!at(&dir.join("users")));
        assert!(!at(&dir));
        assert!(!at(Path::new(if cfg!(windows) { "C:\\" } else { "/" })));
        assert!(!offerable(&resolve(&dir.join("other")).unwrap(), None), "home unknown");
        #[cfg(unix)]
        {
            // A home reached through a link is still the home.
            let link = dir.join("link-home");
            std::os::unix::fs::symlink(&home, &link).unwrap();
            assert!(!offerable(&resolve(&home).unwrap(), Some(&link)));
            assert!(!offerable(&resolve(&dir.join("users")).unwrap(), Some(&link)));
        }
    }

    #[test]
    fn a_grant_needs_the_folder_the_card_showed() {
        let dir = crate::test_support::TestDir::new("pb", "trust-grant");
        let home = dir.join("home");
        let project = dir.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let shown = resolve(&project).unwrap();
        let grant = |agent: &str, cwd: &Path| grant(agent, cwd.to_str().unwrap(), &shown, Some(&home));
        assert_eq!(grant("cursor", &project).unwrap().0, PathBuf::from(&shown));
        assert!(grant("claude-code", &project).is_err());
        assert!(grant("cursor", &home).is_err(), "another folder");
        #[cfg(unix)]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&project, &link).unwrap();
            assert_eq!(grant("cursor", &link).unwrap().0, PathBuf::from(&shown), "starts in the real folder");
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&home, &link).unwrap();
            assert!(grant("cursor", &link).is_err(), "the link moved after the card");
        }
    }

    #[test]
    fn a_home_that_does_not_resolve_offers_nothing() {
        let dir = crate::test_support::TestDir::new("pb", "trust-home");
        let project = resolve(&dir.join(".")).unwrap();
        assert!(!offerable(&project, Some(Path::new(""))));
        assert!(!offerable(&project, Some(&dir.join("no-such-home"))));
    }

    #[test]
    fn an_old_cli_gets_the_terminal_step() {
        let m = unknown_flag_message("/p", "agent process exited (1)\nerror: unknown option '--trust'").unwrap();
        assert!(m.contains("run `cursor-agent` in /p") || m.contains("Run `cursor-agent` in /p"), "{m}");
        assert!(unknown_flag_message("/p", "error: unknown option '--mode'").is_none());
    }
}
