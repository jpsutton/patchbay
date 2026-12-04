//! A record of every panic, written before the process can die from it.
//!
//! A desktop app launched from the Finder or Explorer has no terminal, so the default panic
//! message on stderr goes nowhere. On macOS a panic inside the windowing library's event
//! callback cannot unwind into Objective-C and aborts the process (SIGABRT), and the OS crash
//! report then names only that boundary, not the panic that caused it. This hook keeps the
//! message, the location, the thread and a backtrace in `<data dir>/logs/panic.log`, and in
//! the tracing output too, then hands the panic to whatever hook was installed before it.
//!
//! Two calls wire it up: [`install`] (from `init_tracing`, so both the desktop app and
//! `patchbayd` get it) and [`set_dir`] once the data directory is known. A panic before
//! `set_dir` is still logged through tracing, just not to the file.

use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};

/// File name inside `<data dir>/logs/`.
const FILE: &str = "panic.log";
/// The log is rotated to `panic.log.1` when it passes this size, so a panic loop cannot fill
/// the disk.
const MAX_BYTES: u64 = 1024 * 1024;

static DIR: OnceLock<PathBuf> = OnceLock::new();
static INSTALL: Once = Once::new();

/// Install the hook. Safe to call more than once; only the first call does anything.
pub fn install() {
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record(info);
            previous(info);
        }));
    });
}

/// Say where the data directory is, so panics are also written to `<dir>/logs/panic.log`.
/// The first call wins.
pub fn set_dir(data_dir: &Path) {
    let _ = DIR.set(data_dir.to_path_buf());
}

/// The path of the panic log, once the data directory is known.
pub fn path() -> Option<PathBuf> {
    DIR.get().map(|d| d.join("logs").join(FILE))
}

/// Log one panic. Must not panic: a panic inside a panic hook aborts the process.
fn record(info: &PanicHookInfo<'_>) {
    let thread = std::thread::current();
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
    let report = format_report(
        now_ms(),
        thread.name().unwrap_or("<unnamed>"),
        location.as_deref(),
        &payload_message(info.payload()),
        &backtrace,
    );
    // File first: if the tracing layer misbehaves, the entry is already on disk.
    if let Some(path) = path() {
        let _ = append(&path, &report);
    }
    tracing::error!(target: "panic", "{}", report.trim_end());
}

/// The text a panic carries: `panic!("literal")` is a `&str`, `panic!("{x}")` a `String`.
fn payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// One entry, ending in a newline. The first line is greppable (`ts=` is Unix milliseconds,
/// as in the other Patchbay logs); the backtrace follows indented.
fn format_report(ts_ms: u128, thread: &str, location: Option<&str>, message: &str, backtrace: &str) -> String {
    let mut out = format!(
        "ts={ts_ms} event=panic thread={thread:?} location={} message={message:?}\n",
        location.unwrap_or("<unknown>")
    );
    for line in backtrace.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Append `entry` to `path`, creating the folder, and rotate first if the file is too big.
fn append(path: &Path, entry: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).map(|m| m.len() >= MAX_BYTES).unwrap_or(false) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, PathBuf::from(old));
    }
    // Owner-only, like the other files in `logs/`: a panic message can carry user text.
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(entry.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("patchbay-panic-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn payload_message_reads_str_and_string_payloads() {
        assert_eq!(payload_message(&"plain"), "plain");
        assert_eq!(payload_message(&String::from("formatted 7")), "formatted 7");
        assert_eq!(payload_message(&42u32), "<non-string panic payload>");
    }

    #[test]
    fn report_has_a_greppable_first_line_and_an_indented_backtrace() {
        let r = format_report(1796302509285, "main", Some("src/a.rs:1:2"), "boom \"x\"", "0: foo\n1: bar");
        let mut lines = r.lines();
        assert_eq!(
            lines.next().unwrap(),
            "ts=1796302509285 event=panic thread=\"main\" location=src/a.rs:1:2 message=\"boom \\\"x\\\"\""
        );
        assert_eq!(lines.next().unwrap(), "    0: foo");
        assert_eq!(lines.next().unwrap(), "    1: bar");
        assert!(r.ends_with('\n'));
        assert!(format_report(0, "t", None, "m", "").contains("location=<unknown>"));
    }

    #[test]
    fn append_creates_the_folder_and_adds_entries() {
        let dir = scratch("append");
        let path = dir.join("logs").join(FILE);
        append(&path, "one\n").unwrap();
        append(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_rotates_a_log_that_is_too_big() {
        let dir = scratch("rotate");
        let path = dir.join(FILE);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        append(&path, "fresh\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n");
        assert_eq!(std::fs::metadata(dir.join("panic.log.1")).unwrap().len(), MAX_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The hook runs for a real panic, writes the entry, and the process carries on.
    #[test]
    fn the_hook_records_a_real_panic() {
        let dir = scratch("hook");
        std::fs::create_dir_all(&dir).unwrap();
        // `DIR` is process-wide and first-call-wins; this is the only test that sets it.
        set_dir(&dir);
        install();
        let caught = std::panic::catch_unwind(|| panic!("hook test {}", 7));
        assert!(caught.is_err());
        let text = std::fs::read_to_string(path().unwrap()).unwrap();
        assert!(text.contains("event=panic"), "{text}");
        assert!(text.contains("message=\"hook test 7\""), "{text}");
        assert!(text.contains("panic_log.rs"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
