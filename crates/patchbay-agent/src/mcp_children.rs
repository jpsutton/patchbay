//! Registry of the stdio MCP children this process started, so a later start can sweep the ones a
//! hard death left behind. Each child leads its own process group; entries record the pid AND the
//! process start time, and a sweep kills a group only when both still match (a reused pid is never
//! killed).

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
    if pid <= 1 {
        return None;
    }
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let start = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!start.is_empty()).then_some(start)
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
    let dir = registry_dir()?;
    let start = process_start(pid)?;
    let (owner_pid, owner_start) = owner();
    write_entry(&dir, &Entry { pid, start, command: command.to_owned(), owner_pid, owner_start })
}

fn write_entry(dir: &Path, entry: &Entry) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    set_mode(dir, 0o700);
    let path = dir.join(format!("{}.json", entry.pid));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    // A file left by an earlier run may predate the mode: set it again, not only at creation.
    set_mode(&path, 0o600);
    file.write_all(serde_json::to_string(entry).ok()?.as_bytes()).ok()?;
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
/// entry whose pid+start still match is group-killed; every swept entry is removed. Entries whose
/// pid now belongs to another process are removed without killing anything.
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
        if !entry.start.is_empty() && process_start(entry.pid).as_deref() == Some(entry.start.as_str()) {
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

    fn alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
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
        assert!(alive(pid), "a reused pid must not be killed");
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
        assert!(alive(pid), "a live instance's child is not a leftover");
        assert!(dir.join(format!("{pid}.json")).exists());

        write_entry(&dir, &entry(0, "")).unwrap();
        sweep_child_registry(&dir);
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "the group was killed");
        assert!(!dir.join(format!("{pid}.json")).exists());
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
        assert!(alive(grandchild), "the wrapper started its grandchild");
        drop(set);
        let entry_left = |marker: &str| {
            std::fs::read_dir(registry.path())
                .map(|es| es.flatten().any(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(marker))))
                .unwrap_or(false)
        };
        let marker = wrapper.to_string_lossy().into_owned();
        for _ in 0..100 {
            if !alive(grandchild) && !entry_left(&marker) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!alive(grandchild), "the teardown left the wrapper grandchild behind");
        assert!(!entry_left(&marker), "the teardown left the registry entry behind");
    }
}
