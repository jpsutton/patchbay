//! Registry of the stdio MCP children this process started, so a later start can sweep the ones a
//! hard death left behind. Each child leads its own process group; entries record the pid, the
//! process start time AND the command line, and a sweep kills a group only when all of them still
//! match (a reused pid is never killed).

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Where entries are written. Unset: nothing is recorded (the CLI agent). A test clears it again
/// when it is done.
static REGISTRY: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Point the registry at `dir` (the app data dir).
pub fn set_child_registry(dir: PathBuf) -> bool {
    *REGISTRY.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
    true
}

fn registry_dir() -> Option<PathBuf> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Entry {
    pid: u32,
    /// `ps -o lstart=` of the child when it was recorded: the identity a reused pid cannot fake.
    start: String,
    command: String,
    /// The app instance that owns the child, so a sweep never kills a live instance's servers.
    owner_pid: u32,
    owner_start: String,
}

/// The start time of `pid`, or `None` when it is not running (or `ps` could not say).
fn process_start(pid: u32) -> Option<String> {
    process_field(pid, "lstart=")
}

/// The command line of `pid` as `ps` renders it, or `None` when it is not running.
fn process_command(pid: u32) -> Option<String> {
    process_field(pid, "command=")
}

fn process_field(pid: u32, field: &str) -> Option<String> {
    if pid <= 1 {
        return None;
    }
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", field, "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// True only for the exact process that was recorded: the pid must still have the same start time
/// (`ps lstart` has one-second resolution) and the same command line. Anything unreadable is a
/// mismatch: the entry is dropped, never used as a reason to kill.
fn identity_matches(pid: u32, start: &str, command: &str) -> bool {
    !start.is_empty()
        && process_start(pid).as_deref() == Some(start)
        && process_command(pid).as_deref() == Some(command)
}

fn owner() -> (u32, String) {
    static START: OnceLock<String> = OnceLock::new();
    let pid = std::process::id();
    (pid, START.get_or_init(|| process_start(pid).unwrap_or_default()).clone())
}

fn set_mode(path: &Path, mode: u32) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

/// Record `pid` (a freshly spawned MCP server) in the registry. `None` when no registry is set or
/// the child's identity cannot be read - an entry that could never be verified is not written.
pub(crate) fn record_child(pid: u32, command: &str) -> Option<PathBuf> {
    record_in(&registry_dir()?, pid, command)
}

fn record_in(dir: &Path, pid: u32, command: &str) -> Option<PathBuf> {
    let start = process_start(pid)?;
    // As `ps` renders it, which is what the sweep compares: a shebang script runs as
    // `node ./script args`, not as the `./script args` it was spawned with.
    let command = process_command(pid).unwrap_or_else(|| command.to_owned());
    let (owner_pid, owner_start) = owner();
    write_entry(dir, &Entry { pid, start, command, owner_pid, owner_start })
}

fn write_entry(dir: &Path, entry: &Entry) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    set_mode(dir, 0o700);
    let path = dir.join(format!("{}.json", entry.pid));
    // Write a fresh temp file, then rename: a reader never sees a half-written entry, and a
    // symlink planted at the entry's name is replaced, never followed (O_NOFOLLOW on the temp).
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let tmp = dir.join(format!(".{}.{nanos}.tmp", entry.pid));
    let json = serde_json::to_string(entry).ok()?;
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    std::fs::rename(&tmp, &path).ok()?;
    Some(path)
}

/// Remove one recorded child (normal teardown).
pub(crate) fn forget_child(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Kill the process group led by `pid`: SIGTERM, a short grace, SIGKILL. A group that is already
/// gone (`ESRCH`) is not an error, and the child's own pid kill still runs after a refused signal.
pub(crate) fn kill_group(pid: u32) {
    if pid <= 1 || pid == std::process::id() || unsafe { libc::getpgrp() as u32 } == pid {
        return;
    }
    for (signal, grace) in [(libc::SIGTERM, true), (libc::SIGKILL, false)] {
        if unsafe { libc::kill(-(pid as i32), signal) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return;
        }
        if grace {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

/// Sweep entries left by a dead instance: an entry whose owner is still alive is left alone; an
/// entry whose pid, start time and command line still match is group-killed; every swept entry is
/// removed. Entries whose pid now belongs to another process are removed without killing anything.
pub fn sweep_child_registry(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let entry = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Entry>(&text).ok());
        let Some(entry) = entry else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        // Another live instance owns this child: it is not a leftover.
        if entry.owner_pid > 1
            && process_start(entry.owner_pid).is_some_and(|s| entry.owner_start.is_empty() || s == entry.owner_start)
        {
            continue;
        }
        // Only the exact process we recorded: pid alone is not identity.
        if identity_matches(entry.pid, &entry.start, &entry.command) {
            kill_group(entry.pid);
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    /// The registry is process-wide: point it at this test's folder and clear it (removing the
    /// folder) on drop, panic included, so parallel tests never recreate it afterwards.
    struct RegistryGuard(TestDir);

    impl Drop for RegistryGuard {
        fn drop(&mut self) {
            *REGISTRY.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    impl RegistryGuard {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    fn with_registry() -> RegistryGuard {
        let dir = TestDir::new("mcp-registry");
        set_child_registry(dir.to_path_buf());
        RegistryGuard(dir)
    }

    fn spawn_group(program: &str, args: &[&str]) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).process_group(0).spawn().unwrap()
    }

    /// Running, not merely present: `kill(pid, 0)` also succeeds for a zombie, which would hide a
    /// kill from these assertions.
    fn running(pid: u32) -> bool {
        std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim_start().starts_with('Z'))
            .unwrap_or(false)
    }

    #[test]
    fn a_stale_entry_with_a_reused_pid_is_not_killed() {
        let dir = TestDir::new("mcp-sweep-stale");
        let mut child = spawn_group("sleep", &["30"]);
        let pid = child.id();
        write_entry(
            &dir,
            &Entry { pid, start: "Thu Jan  1 00:00:00 1970".into(), command: "sleep 30".into(), owner_pid: 0, owner_start: String::new() },
        )
        .unwrap();
        sweep_child_registry(&dir);
        // try_wait reaps: a killed child would be a zombie that `kill(pid, 0)` still reports.
        assert!(child.try_wait().unwrap().is_none(), "a reused pid must not be killed");
        assert!(!dir.join(format!("{pid}.json")).exists(), "the stale entry is removed");
        kill_group(pid);
        let _ = child.wait();
    }

    #[test]
    fn a_live_entry_is_swept_but_not_one_its_live_owner_owns() {
        use std::os::unix::process::ExitStatusExt;
        let dir = TestDir::new("mcp-sweep-live");
        let mut child = spawn_group("sleep", &["30"]);
        let pid = child.id();
        let start = process_start(pid).unwrap();
        let (owner_pid, owner_start) = owner();
        let entry = |owner_pid, owner_start: &str| Entry {
            pid,
            start: start.clone(),
            command: "sleep 30".into(),
            owner_pid,
            owner_start: owner_start.to_owned(),
        };

        write_entry(&dir, &entry(owner_pid, &owner_start)).unwrap();
        sweep_child_registry(&dir);
        assert!(child.try_wait().unwrap().is_none(), "a live instance's child is not a leftover");
        assert!(dir.join(format!("{pid}.json")).exists());

        // The start time alone is not identity: a second of resolution can collide with a reused pid.
        write_entry(&dir, &Entry { command: "not the recorded command".into(), ..entry(0, "") }).unwrap();
        sweep_child_registry(&dir);
        assert!(child.try_wait().unwrap().is_none(), "a mismatched command must not be killed");

        write_entry(&dir, &entry(0, "")).unwrap();
        sweep_child_registry(&dir);
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "the group was killed");
        assert!(!dir.join(format!("{pid}.json")).exists());
    }

    /// A shebang script runs as `/bin/sh ./script` in `ps`, not as the `./script` it was spawned with:
    /// recording the spawn argv left the sweep unable to match it, so it never killed such a server.
    #[test]
    fn a_shebang_script_is_recorded_as_ps_renders_it_and_swept() {
        use std::os::unix::process::ExitStatusExt;
        let dir = TestDir::new("mcp-shebang");
        let registry = TestDir::new("mcp-shebang-registry");
        let script = dir.join("server.sh");
        // No `exec`: the shell stays, so `ps` keeps the interpreter-plus-script form.
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = spawn_group(script.to_str().unwrap(), &[]);
        let pid = child.id();
        let path = record_in(&registry, pid, script.to_str().unwrap()).expect("an entry is written");
        let mut entry: Entry = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(entry.command.contains("sh"), "recorded as ps renders it: {}", entry.command);
        // The owner is gone, as after a hard death.
        entry.owner_pid = 0;
        entry.owner_start = String::new();
        write_entry(&registry, &entry).unwrap();
        sweep_child_registry(&registry);
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "the shebang server's group was killed");
        assert!(!path.exists());
    }

    #[test]
    fn a_teardown_leaves_no_wrapper_grandchild() {
        let registry = with_registry();
        let dir = TestDir::new("mcp-grandchild");
        let grandchild_pid = dir.join("grandchild.pid");
        // The wrapper starts a grandchild, then becomes the MCP server (same pid and group).
        let stub = dir.join("stub.py");
        std::fs::write(
            &stub,
            r#"
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "t", "version": "1"}}
    else:
        r = {"tools": []}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#,
        )
        .unwrap();
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let wrapper = dir.join("wrapper.sh");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\nsleep 600 &\necho $! > '{}'\nexec python3 '{}'\n", grandchild_pid.display(), stub.display()),
        )
        .unwrap();
        let cfg = serde_json::json!([{
            "name": "wrapper",
            "command": "/bin/sh",
            "args": [wrapper.to_string_lossy()],
            "env": [],
        }]);
        // Kept alive past the drop: the reaper that kills the group is a task on this runtime.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let set = rt.block_on(crate::McpSet::connect(&cfg));
        assert!(set.problems.is_empty(), "{:?}", set.problems);
        let grandchild: u32 = std::fs::read_to_string(&grandchild_pid).unwrap().trim().parse().unwrap();
        assert!(running(grandchild), "the wrapper started its grandchild");
        drop(set);
        let entry_left = |marker: &str| {
            std::fs::read_dir(registry.path())
                .map(|es| es.flatten().any(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(marker))))
                .unwrap_or(false)
        };
        let marker = wrapper.to_string_lossy().into_owned();
        for _ in 0..100 {
            if !running(grandchild) && !entry_left(&marker) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!running(grandchild), "the teardown left the wrapper grandchild behind");
        assert!(!entry_left(&marker), "the teardown left the registry entry behind");
    }
}
