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
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

/// File name inside `<data dir>/logs/`.
const FILE: &str = "panic.log";
/// The log is rotated to `panic.log.1` when it passes this size, so a panic loop cannot fill
/// the disk.
const MAX_BYTES: u64 = 1024 * 1024;
/// At most one Objective-C exception entry in this long, so a repeating AppKit assertion cannot
/// flood the log.
const EXCEPTION_INTERVAL: Duration = Duration::from_secs(60);
/// The reason is capped: it can quote window titles and paths.
const MAX_REASON_CHARS: usize = 200;

static DIR: OnceLock<PathBuf> = OnceLock::new();
static INSTALL: Once = Once::new();

#[derive(Default)]
struct ExceptionLog {
    last: Option<Instant>,
    suppressed: u32,
}

static EXCEPTIONS: Mutex<ExceptionLog> = Mutex::new(ExceptionLog { last: None, suppressed: 0 });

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

/// Log a caught Objective-C exception (macOS) to the same file and format as a panic.
///
/// Installed as tao's exception handler: AppKit can raise an `NSException` from inside
/// `sendEvent:` (macOS 27's `NSCampoLightweightUIController` assertion does), and tao catches it
/// there and hands it here instead of letting it abort the process.
///
/// The exception repeats for as long as the user keeps hovering, so entries are rate-limited:
/// [`EXCEPTION_INTERVAL`] at most, with the suppressed count on the next one.
pub fn record_exception(name: &str, reason: &str, symbols: &str) {
    record_exception_at(path().as_deref(), name, reason, symbols);
}

fn record_exception_at(path: Option<&Path>, name: &str, reason: &str, symbols: &str) {
    let mut state = EXCEPTIONS.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if state.last.is_some_and(|last| now.duration_since(last) < EXCEPTION_INTERVAL) {
        state.suppressed += 1;
        return;
    }
    let suppressed = std::mem::take(&mut state.suppressed);
    state.last = Some(now);
    drop(state);
    let report = format_exception(now_ms(), name, &clean_reason(reason), symbols, suppressed);
    // File first, like `record`.
    if let Some(path) = path {
        let _ = append(path, &report);
    }
    tracing::error!(target: "panic", "{}", report.trim_end());
}

/// A reason can carry window titles and file paths, and can span lines: keep it printable,
/// single-line and short.
fn clean_reason(reason: &str) -> String {
    let mut out: String = reason.chars().filter(|c| !c.is_control()).take(MAX_REASON_CHARS).collect();
    if reason.chars().filter(|c| !c.is_control()).count() > MAX_REASON_CHARS {
        out.push('…');
    }
    out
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

/// One exception entry, ending in a newline: the same `ts=` first line as a panic, with the
/// exception's name and (cleaned) reason, how many repeats were suppressed, then its call stack
/// symbols indented.
fn format_exception(ts_ms: u128, name: &str, reason: &str, symbols: &str, suppressed: u32) -> String {
    let mut out = format!(
        "ts={ts_ms} event=objc-exception name={name:?} reason={reason:?} suppressed={suppressed}\n"
    );
    for line in symbols.lines() {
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

    #[test]
    fn exception_report_names_the_exception_and_indents_its_stack() {
        let r = format_exception(1796302509285, "NSInvalidArgumentException", "boom \"x\"", "0: foo\n1: bar", 0);
        let mut lines = r.lines();
        assert_eq!(
            lines.next().unwrap(),
            "ts=1796302509285 event=objc-exception name=\"NSInvalidArgumentException\" reason=\"boom \\\"x\\\"\" suppressed=0"
        );
        assert_eq!(lines.next().unwrap(), "    0: foo");
        assert_eq!(lines.next().unwrap(), "    1: bar");
        assert!(r.ends_with('\n'));
    }

    #[test]
    fn a_reason_is_single_line_and_capped() {
        assert_eq!(clean_reason("a\nb\tc\u{0}"), "abc");
        let long = "x".repeat(MAX_REASON_CHARS + 10);
        let cleaned = clean_reason(&long);
        assert_eq!(cleaned.chars().count(), MAX_REASON_CHARS + 1);
        assert!(cleaned.ends_with('…'));
    }

    /// The tao patch catches a real `NSException`, reports it once, rate-limits the repeat,
    /// and the caller carries on.
    #[cfg(all(target_os = "macos", feature = "desktop"))]
    #[test]
    fn a_caught_objc_exception_is_logged_and_the_caller_carries_on() {
        use std::cell::Cell;
        use std::sync::Mutex;

        static LOG: Mutex<Option<PathBuf>> = Mutex::new(None);

        fn handler(name: &str, reason: &str, symbols: &str) {
            let path = LOG.lock().unwrap().clone().unwrap();
            record_exception_at(Some(&path), name, reason, symbols);
        }

        let throw = || {
            tao::platform::macos::exception::catch(|| {
                let object = objc2::runtime::NSObject::new();
                let _: () = unsafe { objc2::msg_send![&object, patchbayNoSuchSelector] };
            });
        };

        let dir = scratch("objc");
        let path = dir.join("logs").join(FILE);
        *LOG.lock().unwrap() = Some(path.clone());
        tao::platform::macos::exception::set_handler(handler);
        let after_send = Cell::new(false);
        tao::platform::macos::exception::catch(|| {
            let object = objc2::runtime::NSObject::new();
            let _: () = unsafe { objc2::msg_send![&object, patchbayNoSuchSelector] };
            after_send.set(true);
        });
        assert!(!after_send.get(), "the guarded closure stopped at the exception");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("event=objc-exception"), "{text}");
        assert!(text.contains("name=\"NSInvalidArgumentException\""), "{text}");
        assert!(text.contains("unrecognized selector"), "{text}");
        assert_eq!(text.matches("event=objc-exception").count(), 1);

        // Two repeats inside the interval are suppressed, and the next entry says how many.
        throw();
        throw();
        assert_eq!(std::fs::read_to_string(&path).unwrap().matches("event=objc-exception").count(), 1);
        EXCEPTIONS.lock().unwrap().last = Some(Instant::now() - EXCEPTION_INTERVAL);
        throw();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("event=objc-exception").count(), 2, "{text}");
        assert!(text.contains("suppressed=2"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `sendEvent:` function body, comment lines stripped.
    fn send_event_body(app: &str) -> String {
        let start = app.find("fn send_event(").expect("send_event is gone");
        let rest = &app[start..];
        let end = rest.find("\n}\n").expect("send_event never ends");
        rest[..end].lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    /// The tao patch is actually applied: the manifest redirects tao to vendor/tao, and in the
    /// vendored `sendEvent:` the superclass call is INSIDE the exception catch closure.
    #[test]
    fn the_vendored_tao_patch_is_wired_up() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = std::fs::read_to_string(manifest_dir.join("Cargo.toml")).unwrap();
        assert!(manifest.contains("[patch.crates-io]"), "no [patch.crates-io]");
        assert!(manifest.contains("tao = { path = \"../vendor/tao\" }"), "tao is not patched to vendor/tao");
        let app = std::fs::read_to_string(manifest_dir.join("../vendor/tao/src/platform_impl/macos/app.rs")).unwrap();
        let body = send_event_body(&app);

        let super_call = "msg_send![super(this, superclass), sendEvent: event]";
        assert_eq!(body.matches(super_call).count(), 1, "expected exactly one super sendEvent: call");
        let catch = body.find("exception::catch(").expect("sendEvent: has no exception catch");
        let call = body.find(super_call).unwrap();
        assert!(call > catch, "the super sendEvent: call is before the catch");
        let closure_end = body[catch..].find("});").expect("the catch closure never ends") + catch;
        assert!(call < closure_end, "the super sendEvent: call is outside the catch closure");

        // The only other sendEvent is the Cmd key-up branch (documented, pb-20261208-11).
        let sends: Vec<&str> = body.lines().map(str::trim).filter(|l| l.contains("sendEvent")).collect();
        assert_eq!(sends.len(), 2, "{sends:?}");
        assert!(sends.iter().any(|l| l.contains("key_window.sendEvent(event)")), "{sends:?}");
        assert!(sends.iter().any(|l| l.contains(super_call)), "{sends:?}");
    }
}
