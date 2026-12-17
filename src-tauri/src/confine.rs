//! Host-side confinement of a folder to a `folders` scope's roots (member scopes, option B).
//!
//! The gateway can only compare the text of a path with the text of a root (`lexically_under`), and
//! `/root/../etc` or a link inside a root that points out passes such a test. Only the host, which can
//! resolve links and `..` in its own filesystem, can say where a path really is, so it has the final
//! say here: the path and each root are canonicalized and the path has to be inside one of them.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use patchbay_agent::{LinkReader, OsLinks, foreign_target_with};

/// `path` resolved, if it is inside one of `roots` after both are resolved. Refuses, in this order and
/// before the filesystem is asked anything about a share: a path that is not full, one written as
/// another machine's share or a device path (or behind a link to one), a path that does not exist, and
/// one outside every root. A root that is on a share, missing, or not a folder is skipped: it grants
/// nothing, so a bad root fails closed instead of widening.
pub(crate) fn confine_to_roots(roots: &[String], path: &Path) -> Result<PathBuf> {
    confine_with(roots, path, &OsLinks)
}

pub(crate) fn confine_with(roots: &[String], path: &Path, links: &dyn LinkReader) -> Result<PathBuf> {
    if roots.is_empty() {
        bail!("this device has no folders it may use");
    }
    if !path.is_absolute() {
        bail!("{} isn't a full path", path.display());
    }
    // Each root judged on its own text first: a root that is another machine's share is never opened.
    let usable: Vec<&String> = roots.iter().filter(|r| !foreign_target_with(Path::new(r), Path::new(r), links)).collect();
    let Some(first) = usable.first() else { bail!("none of this device's folders can be used here") };
    // Before `canonicalize` touches it, which on Windows would connect to a share named here.
    if foreign_target_with(Path::new(first), path, links) {
        bail!("{} is on another machine's share or a device path, or behind a link to one", path.display());
    }
    let full = path.canonicalize().with_context(|| format!("{} isn't a folder here", path.display()))?;
    let mut unresolved = 0;
    for r in usable {
        let Ok(root) = Path::new(r).canonicalize() else {
            unresolved += 1;
            continue;
        };
        if root.is_dir() && full.starts_with(&root) {
            return Ok(full);
        }
    }
    // A root that cannot be resolved grants nothing, but says so: "outside" would send a person hunting
    // for a path that is fine when the folder it was granted is the thing that is gone.
    if unresolved > 0 {
        bail!("{} is not inside a folder this device may use, and a folder root can't be resolved here (is it still there?)", path.display());
    }
    bail!("{} is outside this device's folders", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> crate::test_support::TestDir {
        // Canonical: macOS keeps the temp dir behind a `/var` link.
        crate::test_support::TestDir::under(&std::env::temp_dir().canonicalize().unwrap(), "pb", &format!("confine-{name}"))
    }

    fn roots(p: &Path) -> Vec<String> {
        vec![p.to_string_lossy().into_owned()]
    }

    #[test]
    fn a_folder_inside_a_root_is_allowed_and_dots_and_slashes_fold_away() {
        let t = tmp("in");
        let root = t.join("proj");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let r = roots(&root);
        assert!(confine_to_roots(&r, &root).is_ok(), "the root itself");
        assert!(confine_to_roots(&r, &root.join("a/b")).is_ok());
        assert!(confine_to_roots(&r, &root.join("a/b/..")).is_ok(), "`..` that stays inside");
        // tmp() is canonical, which on Windows is `\\?\C:\..`: a verbatim path takes no `/` as a separator,
        // so the trailing-slash inputs are built from the plain form of the root.
        let plain = crate::win_path::strip_windows_verbatim(root.clone()).unwrap_or_else(|| root.clone());
        assert!(confine_to_roots(&r, Path::new(&format!("{}/a/", plain.display()))).is_ok(), "trailing slash");
        assert!(confine_to_roots(&[format!("{}/", plain.display())], &root.join("a")).is_ok(), "root with a trailing slash");
    }

    #[test]
    fn dots_siblings_and_missing_folders_are_refused() {
        let t = tmp("out");
        let root = t.join("proj");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(t.join("proj2")).unwrap();
        std::fs::create_dir_all(t.join("other")).unwrap();
        let r = roots(&root);
        let no = |p: PathBuf| assert!(confine_to_roots(&r, &p).is_err(), "{} must be refused", p.display());
        no(root.join("../other"));
        no(root.join("a/../../other"));
        no(t.join("proj2")); // shares the prefix, is not inside
        no(t.to_path_buf());
        no(root.join("missing"));
        assert!(confine_to_roots(&r, Path::new("proj")).is_err(), "not a full path");
        assert!(confine_to_roots(&[], &root).is_err(), "no roots, no folders");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_inside_a_root_that_points_out_is_refused_and_one_that_stays_in_is_not() {
        let t = tmp("link");
        let root = t.join("proj");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(t.join("secret")).unwrap();
        std::os::unix::fs::symlink(t.join("secret"), root.join("escape")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("inside")).unwrap();
        let r = roots(&root);
        assert!(confine_to_roots(&r, &root.join("escape")).is_err(), "text says inside, the folder is not");
        // `..` after a link is taken from where the link leads (the secret's parent), not from the text.
        assert!(confine_to_roots(&r, &root.join("escape/..")).is_err());
        assert!(confine_to_roots(&r, &root.join("inside")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_root_that_is_a_link_means_where_it_points_and_a_missing_or_file_root_grants_nothing() {
        let t = tmp("rootlink");
        std::fs::create_dir_all(t.join("real/x")).unwrap();
        std::os::unix::fs::symlink(t.join("real"), t.join("alias")).unwrap();
        let r = roots(&t.join("alias"));
        assert!(confine_to_roots(&r, &t.join("real/x")).is_ok(), "a root that is a link is where it points");
        assert!(confine_to_roots(&roots(&t.join("gone")), &t.join("real")).is_err(), "a missing root grants nothing");
        std::fs::write(t.join("file"), "x").unwrap();
        assert!(confine_to_roots(&roots(&t.join("file")), &t.join("file")).is_err(), "a file is not a root");
        // One good root among bad ones still works; the bad ones do not widen anything.
        let mixed = vec![t.join("gone").to_string_lossy().into_owned(), t.join("real").to_string_lossy().into_owned()];
        assert!(confine_to_roots(&mixed, &t.join("real/x")).is_ok());
        assert!(confine_to_roots(&mixed, &t).is_err());
        // A root that cannot be resolved is named as that, not reported as "outside", when nothing else matched.
        let e = format!("{:#}", confine_to_roots(&mixed, &t).unwrap_err());
        assert!(e.contains("can't be resolved"), "{e}");
        let e = format!("{:#}", confine_to_roots(&roots(&t.join("real")), &t).unwrap_err());
        assert!(e.contains("outside this device's folders") && !e.contains("can't be resolved"), "a plain miss says outside: {e}");
    }

    /// What the host must do on Windows, where this module has not been run by the author: a drive-relative
    /// or share-shaped path is refused from its text, a verbatim local path inside the root works, and
    /// case does not matter. Run on a Windows machine before relying on it.
    #[cfg(windows)]
    #[test]
    fn windows_forms_are_refused_from_their_text_and_case_does_not_matter() {
        let t = tmp("win");
        let root = t.join("Work");
        std::fs::create_dir_all(root.join("a")).unwrap();
        let r = roots(&root);
        assert!(confine_to_roots(&r, Path::new("C:foo")).is_err(), "drive-relative is not a full path");
        for text in [r"\\server\share\a", r"\\?\UNC\server\share\a", r"\\.\pipe\x", r"\\?\GLOBALROOT\Device\x"] {
            assert!(confine_to_roots(&r, Path::new(text)).is_err(), "{text}");
        }
        let lower = root.join("a").to_string_lossy().to_lowercase();
        assert!(confine_to_roots(&r, Path::new(&lower)).is_ok(), "case does not matter on Windows");
        assert!(confine_to_roots(&roots(&Path::new(r"\\server\share\x").to_path_buf()), &root).is_err(), "a root on a share");
    }

    /// The 8.3 short form of `p` as Windows reports it (`for %~s`). Panics when it cannot be had, so a volume
    /// that keeps no short names (or a quoting slip) fails the test instead of passing it having checked nothing.
    /// The command line is passed raw: Rust's own quoting would mangle the quotes `for` needs around a path with spaces.
    /// `tmp()` canonicalizes, so `p` is verbatim (`\\?\C:\...`); `for` prints nothing for that form, so it gets the plain one.
    #[cfg(windows)]
    fn short_name(p: &Path) -> PathBuf {
        use std::os::windows::process::CommandExt;
        let shown = p.display().to_string();
        let plain = shown.strip_prefix(r"\\?\").unwrap_or(&shown).to_owned();
        let out = std::process::Command::new("cmd")
            .arg("/C")
            .raw_arg(format!("for %I in (\"{plain}\") do @echo %~sI"))
            .output()
            .expect("cmd runs");
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let short = PathBuf::from(&s);
        // Without a short name `%~sI` echoes the long path back unchanged.
        assert!(short.exists() && short != Path::new(&plain), "no 8.3 short name for {} (got {s:?}; stderr {:?}): is 8.3 creation switched off on this volume (`fsutil 8dot3name query`)?", p.display(), String::from_utf8_lossy(&out.stderr));
        short
    }

    /// LT01 matrix, 8.3 short names (written on macOS, to be run on Windows): a short spelling of a folder is
    /// judged where it points, so it is allowed inside a root and refused outside it, and a root written
    /// in its short form grants the same folder as its long form. Never returns a path outside the root.
    #[cfg(windows)]
    #[test]
    fn windows_8_3_short_names_are_judged_by_where_they_point() {
        let t = tmp("w83");
        let root = t.join("Workspace Projects");
        let inside = root.join("Inside Folder Long");
        let outside = t.join("Outside Folder Long");
        for d in [&inside, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (short_inside, short_outside, short_root) = (short_name(&inside), short_name(&outside), short_name(&root));
        // The short spellings really are the folders they claim to be, so the refusals below test confine, not a typo.
        assert_eq!(short_outside.canonicalize().unwrap(), outside.canonicalize().unwrap());
        assert_eq!(short_inside.canonicalize().unwrap(), inside.canonicalize().unwrap());
        let r = roots(&root);
        assert!(confine_to_roots(&r, &short_inside).is_ok(), "a short spelling of a folder inside the root");
        assert!(confine_to_roots(&r, &short_outside).is_err(), "a short spelling of a folder outside the root must be refused");
        assert!(confine_to_roots(&roots(&short_root), &inside).is_ok(), "a root in its short form grants the same folder");
        assert!(confine_to_roots(&roots(&short_root), &outside).is_err());
        // A short spelling that climbs out: `<root>\..\<short outside name>`.
        let climb = root.join("..").join(short_outside.file_name().unwrap());
        assert!(confine_to_roots(&r, &climb).is_err(), "{}", climb.display());
        // Whatever it returns for an inside path, it is inside the root as Windows resolves it.
        let got = confine_to_roots(&r, &short_inside).unwrap();
        assert!(got.starts_with(root.canonicalize().unwrap()), "{}", got.display());
    }

    /// LT01 matrix, NTFS alternate data streams (written on macOS, to be run on Windows): a stream suffix
    /// never makes a path outside the roots count as inside, and never gets a path back that points outside.
    #[cfg(windows)]
    #[test]
    fn windows_alternate_data_stream_names_never_reach_outside_the_roots() {
        let t = tmp("wads");
        let root = t.join("Work");
        let outside = t.join("Elsewhere");
        for d in [&root.join("a"), &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let r = roots(&root);
        let root_canon = root.canonicalize().unwrap();
        for text in [
            format!("{}::$DATA", outside.display()),
            format!("{}:stream", outside.display()),
            format!("{}:stream:$DATA", outside.display()),
            format!("{}\\..\\Elsewhere::$DATA", root.join("a").display()),
            format!("{}\\a:..\\..\\Elsewhere", root.display()),
        ] {
            let got = confine_to_roots(&r, Path::new(&text));
            assert!(got.is_err(), "{text} -> {got:?}");
        }
        // Inside the root a stream suffix on a folder either fails or still resolves inside: never outside.
        for text in [format!("{}::$DATA", root.join("a").display()), format!("{}:stream", root.join("a").display())] {
            if let Ok(p) = confine_to_roots(&r, Path::new(&text)) {
                assert!(p.starts_with(&root_canon), "{text} -> {}", p.display());
            }
        }
        // A root written with a stream suffix grants nothing it did not already grant.
        let odd = vec![format!("{}::$DATA", outside.display())];
        assert!(confine_to_roots(&odd, &root.join("a")).is_err());
    }
}
