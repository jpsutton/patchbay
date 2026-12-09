//! Files and folders only this user may read (pb-20261201-04, pb-20261202-10): tokens, the share
//! registry, the data folder itself. Three things are easy to get wrong, so they live here once:
//! a file must be 0600 from the moment it exists (not chmod-ed after a write under the umask), a
//! write must never follow a symlink someone planted at the path, and a replace must be atomic.
//! The model is a folder only this user can write (`private_dir`): in a folder others can write, a
//! temp file could be swapped before its rename, which no path-based API can prevent.
//! Windows has no modes: the user's profile folder's ACL applies, as before.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Write `bytes` to `path`, replacing it. The bytes go to a new file made next to it (created
/// exclusively, so a symlink or old file at that name is never opened, and 0600 from creation),
/// which is then renamed over `path`: readers see the old file or the new one, never half of one,
/// and a symlink at `path` is replaced, not written through.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, bytes, &sync_file)
}

/// Whether a failed `sync_all` only says the volume cannot do it (macOS `F_FULLFSYNC` on SMB, FUSE or some external
/// volumes answers ENOTSUP or EINVAL), as opposed to the data not reaching the disk (EIO, ENOSPC, EDQUOT, ...).
fn sync_unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(e.raw_os_error(), Some(c) if c == libc::ENOTSUP || c == libc::EOPNOTSUPP || c == libc::EINVAL)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

static SYNC_WARNED: AtomicBool = AtomicBool::new(false);

/// `f.sync_all()`, where "this volume cannot sync" is not an error: a daemon with `--data-dir` on such a volume must
/// still be able to write its token and share files (the rename still makes the replace atomic; only the durability
/// across a power loss is unavailable there). Said once per process. Any other error stays fatal.
fn sync_file(f: &std::fs::File) -> io::Result<()> {
    tolerate_unsupported_sync(f.sync_all(), &SYNC_WARNED)
}

fn tolerate_unsupported_sync(r: io::Result<()>, warned: &AtomicBool) -> io::Result<()> {
    match r {
        Err(e) if sync_unsupported(&e) => {
            if !warned.swap(true, Ordering::Relaxed) {
                tracing::warn!("this volume cannot sync files to disk ({e}); files are replaced atomically but may not survive a power loss");
            }
            Ok(())
        }
        other => other,
    }
}

fn write_atomic_with(path: &Path, bytes: &[u8], sync: &dyn Fn(&std::fs::File) -> io::Result<()>) -> io::Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), hex::encode(rand::random::<[u8; 4]>())));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    // Synced before the rename: after a power loss the name must not point at an empty or half-written file (a rotated
    // refresh token, a share registry). The folder is not synced: the rename may then be lost, which leaves the old file.
    let written = opts
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| sync(&f)))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Read a file that must be a regular one: a symlink at `path` is an error, not followed. On
/// unix the mode is also brought to 0600 through the open handle (not the path), so a file left
/// at a wider mode is tightened and nothing but this file is ever touched.
pub fn read_private(path: &Path) -> io::Result<String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    let mut f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let mut s = String::new();
    io::Read::read_to_string(&mut f, &mut s)?;
    Ok(s)
}

/// Whether `path` is a symlink itself (not what it points at).
pub fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Make `dir` (and its parents, as needed) and keep the folder itself to this user: 0700 on unix.
/// A folder made by an older version, or by the OS default (0755), is tightened, but only one this
/// user owns: a shared folder set up by someone else is left as it is (the files inside are 0600
/// regardless) and the app says so in its log. Failing to tighten is not an error for that reason.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // One open handle for the check and the change, so a path component swapped in between cannot
        // send the chmod to another folder (the path is followed once, as the user set it up).
        let Ok(handle) = std::fs::File::open(dir) else {
            // A folder this user cannot even read is somebody else's: not ours to change, and not a reason to fail.
            tracing::warn!("{} cannot be opened to check its mode, so it is left as it is", dir.display());
            return Ok(());
        };
        let meta = handle.metadata()?;
        if meta.permissions().mode() & 0o077 != 0 {
            // SAFETY: geteuid has no preconditions.
            let mine = meta.uid() == unsafe { libc::geteuid() };
            if !mine {
                tracing::warn!("{} is not owned by this user, so it is left as it is (not made 0700)", dir.display());
            } else if let Err(e) = handle.set_permissions(std::fs::Permissions::from_mode(0o700)) {
                tracing::warn!("could not make {} private (0700): {e}", dir.display());
            }
        }
    }
    Ok(())
}

/// Open (creating) a lock file without following a symlink at its path and without truncating it.
pub fn open_lock(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    opts.open(path)
}

/// Remove temp files a crashed `write_atomic` of `name` left in `dir`.
pub fn remove_stale_tmp(dir: &Path, name: &str) {
    let prefix = format!(".{name}.");
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let f = e.file_name().to_string_lossy().into_owned();
        if f.starts_with(&prefix) && f.ends_with(".tmp") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    /// pb-20261204-30: a volume that cannot sync (ENOTSUP/EINVAL) still gets its file; a real I/O error does not.
    #[test]
    fn a_volume_that_cannot_sync_still_gets_the_file_but_a_real_error_does_not() {
        let d = crate::test_support::short_dir("fsync");
        std::fs::create_dir_all(&d).unwrap();
        let target = d.join("token");
        std::fs::write(&target, "old").unwrap();
        for code in [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EINVAL] {
            // The tolerant wrapper is what write_atomic really uses around sync_all.
            let sync = move |_: &std::fs::File| tolerate_unsupported_sync(Err(io::Error::from_raw_os_error(code)), &AtomicBool::new(false));
            write_atomic_with(&target, b"new", &sync).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new", "errno {code}: written and renamed");
            assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
            std::fs::write(&target, "old").unwrap();
        }
        for code in [libc::EIO, libc::ENOSPC, libc::EDQUOT, libc::EPERM] {
            let sync = move |_: &std::fs::File| Err(io::Error::from_raw_os_error(code));
            // The tolerant wrapper is what write_atomic really uses: an error it does not excuse is fatal.
            let tolerant = |f: &std::fs::File| tolerate_unsupported_sync(sync(f), &AtomicBool::new(false));
            assert!(write_atomic_with(&target, b"new", &tolerant).is_err(), "errno {code} must fail the write");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "old", "errno {code}: the old file is untouched");
            let leftovers = std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count();
            assert_eq!(leftovers, 0, "errno {code}: no temp file left");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_unsupported_sync_is_logged_once_per_process() {
        let warned = AtomicBool::new(false);
        let unsupported = || tolerate_unsupported_sync(Err(io::Error::from_raw_os_error(libc::ENOTSUP)), &warned);
        assert!(unsupported().is_ok() && warned.load(Ordering::Relaxed), "first time: excused, flagged");
        assert!(unsupported().is_ok(), "later times: excused, still flagged");
        assert!(tolerate_unsupported_sync(Ok(()), &AtomicBool::new(false)).is_ok());
        assert!(tolerate_unsupported_sync(Err(io::Error::from_raw_os_error(libc::EIO)), &warned).is_err());
    }

    fn dir(tag: &str) -> crate::test_support::TestDir {
        let d = crate::test_support::short_dir(tag);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_written_file_is_owner_only_and_leaves_nothing_behind() {
        let d = dir("owner-write");
        let f = d.join("secret");
        write_atomic(&f, b"one").unwrap();
        write_atomic(&f, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "two");
        assert_eq!(mode(&f), 0o600);
        let names: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "no temp file left: {names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_symlink_at_the_path_is_replaced_not_written_through() {
        let d = dir("owner-symlink");
        let victim = d.join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
        let f = d.join("token");
        symlink(&victim, &f).unwrap();
        write_atomic(&f, b"secret").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me", "the target is untouched");
        assert_eq!(mode(&victim), 0o644, "and so is its mode");
        assert!(!is_symlink(&f), "the symlink is gone");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "secret");
        assert_eq!(mode(&f), 0o600);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reading_refuses_a_symlink_and_tightens_a_regular_file() {
        let d = dir("owner-read");
        let victim = d.join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = d.join("link");
        symlink(&victim, &link).unwrap();
        assert!(read_private(&link).is_err(), "a symlink is not read");
        assert_eq!(mode(&victim), 0o644, "its target's mode is not changed");
        let plain = d.join("plain");
        std::fs::write(&plain, "tok").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_private(&plain).unwrap(), "tok");
        assert_eq!(mode(&plain), 0o600, "a wider file is tightened");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_data_folder_is_made_and_kept_0700() {
        let d = dir("owner-dir");
        let inner = d.join("a").join("data");
        private_dir(&inner).unwrap();
        assert_eq!(mode(&inner), 0o700, "new");
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&inner).unwrap();
        assert_eq!(mode(&inner), 0o700, "an older, wider folder is tightened");
        assert_eq!(std::fs::metadata(&inner).unwrap().uid(), std::fs::metadata(&d).unwrap().uid());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn a_lock_file_is_not_opened_through_a_symlink_and_keeps_its_content() {
        let d = dir("owner-lock");
        let victim = d.join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        let lock = d.join("instance.lock");
        symlink(&victim, &lock).unwrap();
        assert!(open_lock(&lock).is_err(), "a symlink is not opened");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me", "and its target is not truncated");
        std::fs::remove_file(&lock).unwrap();
        std::fs::write(&lock, "pid").unwrap();
        open_lock(&lock).unwrap();
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "pid", "a real lock file is not truncated");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stale_temp_files_of_a_crashed_write_are_removed() {
        let d = dir("owner-stale");
        std::fs::write(d.join(".shares.json.99.abcd.tmp"), "x").unwrap();
        std::fs::write(d.join(".other.json.99.abcd.tmp"), "x").unwrap();
        std::fs::write(d.join("shares.json"), "[]").unwrap();
        remove_stale_tmp(&d, "shares.json");
        assert!(!d.join(".shares.json.99.abcd.tmp").exists());
        assert!(d.join(".other.json.99.abcd.tmp").exists() && d.join("shares.json").exists(), "only that file's leftovers go");
        let _ = std::fs::remove_dir_all(&d);
    }
}
