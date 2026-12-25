//! Registry of the stdio MCP children this process started, so a later start can sweep the ones a
//! hard death left behind. Each child leads its own process group; entries record the pid and the
//! kernel's exact start time of the process, and a sweep kills a group only when both still match
//! (a reused pid is never killed). Without an exact start time the command line must match too.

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
    /// The kernel's exact start time (`exact_start`). Missing in entries of older versions and
    /// where the system does not tell: then `command` must match instead.
    #[serde(default)]
    exact_start: Option<String>,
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

/// When the kernel created `pid`, to the microsecond. Unlike the command line it does not change
/// when the process execs, which a server does after its spawn: `#!/usr/bin/env node` runs as
/// `env node ./script` first and as `node ./script` later, and a wrapper script execs the server.
#[cfg(target_os = "macos")]
fn exact_start(pid: u32) -> Option<String> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (got == size).then(|| format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// As on macOS, in clock ticks since boot (field 22 of `/proc/<pid>/stat`; the name in field 2 may
/// hold spaces and brackets, so count from its last bracket).
#[cfg(target_os = "linux")]
fn exact_start(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(19).map(str::to_owned)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exact_start(_: u32) -> Option<String> {
    None
}

/// True only for the exact process that was recorded: the pid must still have the same start time
/// (`ps lstart` has one-second resolution) and the same exact start time, or the same command line
/// when none was recorded. Anything unreadable is a mismatch: the entry is dropped, never used as a
/// reason to kill.
fn identity_matches(entry: &Entry) -> bool {
    !entry.start.is_empty()
        && process_start(entry.pid).as_deref() == Some(entry.start.as_str())
        && match &entry.exact_start {
            Some(exact) => exact_start(entry.pid).as_ref() == Some(exact),
            None => process_command(entry.pid).as_deref() == Some(entry.command.as_str()),
        }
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
    // As `ps` renders it, which is what the sweep compares when there is no exact start time: a
    // shebang script runs as `node ./script args`, not as the `./script args` it was spawned with.
    let command = process_command(pid).unwrap_or_else(|| command.to_owned());
    let (owner_pid, owner_start) = owner();
    write_entry(dir, &Entry { pid, start, exact_start: exact_start(pid), command, owner_pid, owner_start })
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

/// How long a group gets between SIGTERM and SIGKILL.
const KILL_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

/// Signal the process group led by `pid`, never our own. Whether it may still be there: a refused
/// signal counts as that, a group that is gone (`ESRCH`) does not.
fn signal_group(pid: u32, signal: libc::c_int) -> bool {
    if pid <= 1 || pid == std::process::id() || unsafe { libc::getpgrp() as u32 } == pid {
        return false;
    }
    let sent = unsafe { libc::kill(-(pid as i32), signal) } == 0;
    sent || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Kill the process group led by `pid`: SIGTERM, a short grace, SIGKILL. Blocks for the grace; in
/// async code use [`stop_group`].
fn kill_group(pid: u32) {
    if signal_group(pid, libc::SIGTERM) {
        std::thread::sleep(KILL_GRACE);
        signal_group(pid, libc::SIGKILL);
    }
}

/// [`kill_group`] without blocking the thread. Dropped during the grace, it sends the SIGKILL at
/// once. The caller must not have reaped `pid` yet, so that the number cannot be reused.
pub(crate) async fn stop_group(pid: u32) {
    struct Kill(u32);
    impl Drop for Kill {
        fn drop(&mut self) {
            signal_group(self.0, libc::SIGKILL);
        }
    }
    if signal_group(pid, libc::SIGTERM) {
        let _kill = Kill(pid);
        tokio::time::sleep(KILL_GRACE).await;
    }
}

/// Sweep entries left by a dead instance: an entry whose owner is still alive is left alone; an
/// entry whose process is still the recorded one is group-killed; every swept entry is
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
        if identity_matches(&entry) {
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
            &Entry { pid, start: "Thu Jan  1 00:00:00 1970".into(), exact_start: None, command: "sleep 30".into(), owner_pid: 0, owner_start: String::new() },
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
            exact_start: None,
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

    /// Write `text` as an executable script in `dir`.
    fn script(dir: &Path, text: &str) -> String {
        let path = dir.join("server.sh");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// `program` started as the leader of its own group, with pipes to talk to it.
    fn spawn_piped(program: &str) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let pipe = std::process::Stdio::piped;
        std::process::Command::new(program).stdin(pipe()).stdout(pipe()).process_group(0).spawn().unwrap()
    }

    /// The signal that ended `child`, or `None` when it is still running after five seconds (it is
    /// killed then, so the test leaves nothing behind).
    fn ended_by(child: &mut std::process::Child) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        for _ in 0..500 {
            if let Some(status) = child.try_wait().unwrap() {
                return status.signal();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    /// Read the registry entry at `path` as one whose owner is gone, as after a hard death.
    fn orphaned(path: &Path) -> Entry {
        let entry: Entry = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        Entry { owner_pid: 0, owner_start: String::new(), ..entry }
    }

    /// The entry is written right after the spawn, when `ps` may still show an earlier program: an
    /// `env` shebang and a wrapper script both exec the real server later, with another command line.
    #[test]
    fn a_server_that_execs_after_it_was_recorded_is_swept() {
        use std::io::Write;
        let dir = TestDir::new("mcp-exec");
        let registry = TestDir::new("mcp-exec-registry");
        // Execs only when told to, so the entry is certainly written before.
        let program = script(&dir, "#!/usr/bin/env sh\nread go\nexec sleep 30\n");
        let mut child = spawn_piped(&program);
        let pid = child.id();
        let path = record_in(&registry, pid, &program).expect("an entry is written");
        let entry = orphaned(&path);
        writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
        for _ in 0..500 {
            if process_command(pid).as_deref() == Some("sleep 30") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(process_command(pid).as_deref(), Some("sleep 30"));
        assert_ne!(entry.command, "sleep 30", "recorded before the exec");
        write_entry(&registry, &entry).unwrap();
        sweep_child_registry(&registry);
        assert_eq!(ended_by(&mut child), Some(libc::SIGTERM), "the server was left running");
        assert!(!path.exists());
    }

    /// The same pid, second and command line are not enough when the exact start time differs.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_process_with_another_exact_start_is_not_killed() {
        let registry = TestDir::new("mcp-exact");
        let mut child = spawn_group("sleep", &["30"]);
        let path = record_in(&registry, child.id(), "sleep 30").unwrap();
        let mut entry = orphaned(&path);
        assert_eq!(entry.exact_start, exact_start(child.id()));
        entry.exact_start = Some("1.000001".into());
        write_entry(&registry, &entry).unwrap();
        sweep_child_registry(&registry);
        assert!(child.try_wait().unwrap().is_none(), "another process must not be killed");
        assert!(!path.exists(), "the stale entry is removed");
        kill_group(child.id());
        let _ = child.wait();
    }

    /// An entry written by an older version has no exact start time and goes by the command line.
    #[test]
    fn an_entry_without_an_exact_start_needs_the_same_command_line() {
        let registry = TestDir::new("mcp-old-entry");
        let mut child = spawn_group("sleep", &["30"]);
        let pid = child.id();
        let start = process_start(pid).unwrap();
        let path = registry.join(format!("{pid}.json"));
        let old = |command: &str| serde_json::json!({"pid": pid, "start": start, "command": command, "owner_pid": 0, "owner_start": ""}).to_string();
        std::fs::write(&path, old("./server --flag")).unwrap();
        sweep_child_registry(&registry);
        assert!(child.try_wait().unwrap().is_none(), "not provably ours");
        assert!(!path.exists());
        std::fs::write(&path, old("sleep 30")).unwrap();
        sweep_child_registry(&registry);
        assert_eq!(ended_by(&mut child), Some(libc::SIGTERM));
    }

    /// Stopping a group must not block the thread during the grace, and a server that ignores
    /// SIGTERM is killed even when whoever stops it is dropped meanwhile.
    #[tokio::test]
    async fn stopping_a_group_does_not_block_and_always_ends_in_a_kill() {
        use std::io::BufRead;
        let dir = TestDir::new("mcp-stop");
        let program = script(&dir, "#!/bin/sh\ntrap '' TERM\necho ready\nwhile :; do sleep 1; done\n");
        for dropped in [false, true] {
            let mut child = spawn_piped(&program);
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
            assert_eq!(line, "ready\n");
            {
                let mut stop = Box::pin(stop_group(child.id()));
                let blocked = futures::poll!(stop.as_mut()).is_ready();
                assert!(!blocked, "the grace must not block the thread");
                assert!(child.try_wait().unwrap().is_none(), "it ignores SIGTERM");
                if !dropped {
                    stop.await;
                }
            }
            assert_eq!(ended_by(&mut child), Some(libc::SIGKILL), "dropped: {dropped}");
        }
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
