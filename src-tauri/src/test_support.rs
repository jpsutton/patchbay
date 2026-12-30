//! What the tests need from the machine they run on.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A path as a POSIX shell reads it. Planted filter and hook commands run through `sh`, which eats the backslashes
/// of a Windows path; the forward-slash form works in Git for Windows' sh and elsewhere.
pub fn sh_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// A shell command that creates `marker`. A redirect is a `sh` builtin, so it needs no `touch` on PATH (the PATH a
/// Windows `cargo test` runs with has none; Git's own `sh` is found by git itself).
pub fn mark_cmd(marker: &Path) -> String {
    format!("echo x > '{}'", sh_path(marker))
}

/// A loopback server that answers every request with `status` (302, 307...) pointing at a SECOND
/// loopback server. Returns the first one's base URL and the hit counts of (first, second): a client
/// that follows the redirect shows up as a hit on the second, and so would carry its credentials
/// there (pb-20261117-10). Both serve until the test's runtime ends.
pub async fn redirect_trap(status: u16) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (first, second) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let hits = second.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = target.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
        }
    });
    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let hits = first.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = origin.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            let reply = format!("HTTP/1.1 {status} Redirect\r\nlocation: http://127.0.0.1:{target_port}/elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    (format!("http://127.0.0.1:{origin_port}"), first, second)
}

/// A loopback server that answers every request with `status` and the JSON `body` (an error body
/// that echoes a credential, for the tests that no error text may carry one: pb-20261202-21).
/// Returns its base URL. Serves until the test's runtime ends.
pub async fn error_server(status: u16, body: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            let reply = format!(
                "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// A loopback provider whose test supplies a response for each request body.
pub async fn provider_server(
    respond: impl Fn(axum::body::Bytes) -> (u16, &'static str, &'static str)
    + Clone
    + Send
    + Sync
    + 'static,
) -> String {
    use axum::{Router, body::Bytes, extract::DefaultBodyLimit, http::StatusCode};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .fallback(move |body: Bytes| async move {
            let (status, mime, body) = respond(body);
            (
                StatusCode::from_u16(status).unwrap(),
                [("content-type", mime)],
                body,
            )
        })
        .layer(DefaultBodyLimit::disable());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{port}")
}

/// What a test sees of the debug flag: `Some` when this process runs with it on. The flag is read
/// once per process, so a test of the flag-on text re-runs itself with [`run_this_test`].
pub fn error_bodies_debug_on() -> bool {
    std::env::var(patchbay_llm::errbody::ENV).is_ok_and(|v| matches!(v.trim(), "1" | "true"))
}

/// Re-run the named test with the debug flag on, and require that it passes.
pub fn with_error_bodies_debug(name: &str) {
    run_this_test(name, &[(patchbay_llm::errbody::ENV, std::path::Path::new("1"))]).unwrap();
}

/// A fresh folder under the temp dir whose path leaves room for a Unix socket inside it: macOS
/// puts `temp_dir()` under `/var/folders/…` (about 50 characters) and caps a socket path at
/// 104, which a full uuid in the name overruns.
pub fn short_dir(tag: &str) -> TestDir {
    let id = crate::db::new_id();
    let dir = std::env::temp_dir().join(format!("pb-{tag}-{}", &id[..8]));
    remember(&dir);
    TestDir(dir)
}

/// A test's scratch folder, removed when it is dropped. The mesh tests make one per node (a
/// database, its WAL, attachment stores): before this they were never removed and the temp dir
/// grew by tens of gigabytes. Declare it as the LAST field of the struct that owns the node, so
/// the database, the mesh and everything else holding a file open drop first (fields drop in
/// declaration order); a task that still holds a handle (Windows will not delete an open file)
/// is waited for with a few retries. Removal never panics: a leftover folder must not fail a test.
/// Set `PB_KEEP_TEST_DIRS=1` to keep the folders of a test that FAILED, for a post-mortem.
pub struct TestDir(PathBuf);

/// Every folder a `TestDir` made in this process. Tasks a test started on the shared runtime (a
/// log line, a token file) can write into a folder after its test ended and the folder was removed,
/// which creates it again; a last sweep at process exit removes those too.
static MADE: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
extern "C" fn sweep_test_dirs_at_exit() {
    for _ in 0..2 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        for dir in MADE.lock().unwrap_or_else(|e| e.into_inner()).iter().map(PathBuf::as_path).chain(SANDBOX.get().map(|p| p.as_path())) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn remember(dir: &Path) {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        // SAFETY: registers a plain function that only removes folders this process made.
        ONCE.call_once(|| unsafe {
            libc::atexit(sweep_test_dirs_at_exit);
        });
    }
    MADE.lock().unwrap_or_else(|e| e.into_inner()).push(dir.to_path_buf());
}

impl TestDir {
    /// `<temp>/<prefix>-<name>-<id>`, created.
    pub fn new(prefix: &str, name: &str) -> TestDir {
        TestDir::under(&std::env::temp_dir(), prefix, name)
    }

    /// Like `new`, below `base` instead of the temp dir.
    pub fn under(base: &Path, prefix: &str, name: &str) -> TestDir {
        let dir = base.join(format!("{prefix}-{name}-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        remember(&dir);
        TestDir(dir)
    }
}

impl AsRef<std::ffi::OsStr> for TestDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl AsRef<Path> for TestDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

/// A value that lives in a `TestDir` (a database, a store): the value drops first, then the folder
/// goes, so a helper can return one thing and the folder still outlives it.
pub struct InDir<T>(pub T, pub TestDir);

impl<T> std::ops::Deref for InDir<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

/// Whether a dropped folder is kept: only when `PB_KEEP_TEST_DIRS` is `1` AND the test failed.
pub fn keep_test_dirs(env: Option<&str>, failed: bool) -> bool {
    failed && env == Some("1")
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if keep_test_dirs(std::env::var("PB_KEEP_TEST_DIRS").ok().as_deref(), std::thread::panicking()) {
            eprintln!("PB_KEEP_TEST_DIRS=1: keeping {}", self.0.display());
            return;
        }
        for _ in 0..20 {
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
    }
}

/// How many folders in the temp dir have `tag` in their name.
pub fn dirs_named(tag: &str) -> usize {
    std::fs::read_dir(std::env::temp_dir())
        .map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().contains(tag)).count())
        .unwrap_or(0)
}

/// Serialize the tests that set `GEMINI_HOME`. `std::env::set_var` (edition 2024: `unsafe`)
/// is process-global: two tests swapping it at once would read each other's directories —
/// one could even clear `auth` from the other's settings file mid-test. Hold this for the
/// whole test, including the `remove_var` at the end.
pub fn gemini_home_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A poisoned lock still serializes: the previous holder's panic already failed its test.
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Raise this process's open-file limit as the app does at startup (`fd_limit`). A shell on
/// macOS starts at 256, too few for the mesh tests, which run several app instances with their
/// runtimes, databases and sockets in one process while cargo runs tests in parallel. Once per
/// process.
pub fn raise_fd_limit() {
    #[cfg(unix)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = crate::fd_limit::raise();
        });
    }
}

/// Manual live tests (`#[ignore]`: they talk to your real agents, logins and files) need the real
/// home, which the suite otherwise keeps out of reach. `PB_TEST_REAL_HOME=1 cargo test -- --ignored ...`
/// switches the isolation off: children inherit your environment, and `test_home()` is `$HOME`.
pub fn real_home_requested() -> bool {
    std::env::var_os("PB_TEST_REAL_HOME").is_some_and(|v| v == "1")
}

static SANDBOX: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Removes the scratch home when the test process exits. Unix only: `libc` (which declares
/// `atexit`) is a unix dependency, and the crate has no Windows `atexit`, so on Windows the
/// `pb-test-home-<pid>` folder stays in the temp dir after a test run (pb-20261110-08).
#[cfg(unix)]
extern "C" fn remove_sandbox_at_exit() {
    if let Some(dir) = SANDBOX.get() {
        // Twice: a straggler thread can still create `.claude` inside while the first pass runs.
        for _ in 0..2 {
            let _ = std::fs::remove_dir_all(dir);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// One scratch HOME for every child process a test spawns (shells, agent CLIs, version probes).
/// Children write their own state under `$HOME` (`~/.config/opencode`, `~/.cursor`, shell history,
/// ...), which must never land in the developer's real home. Created once per test process and
/// removed again when the process exits (best effort; not on Windows, see `remove_sandbox_at_exit`).
/// Always a temp dir, never the real home.
pub fn sandbox_home() -> &'static std::path::Path {
    SANDBOX.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("pb-test-home-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // SAFETY: registers a plain function that only removes the directory created above.
        #[cfg(unix)]
        unsafe {
            libc::atexit(remove_sandbox_at_exit)
        };
        dir
    })
}

/// The home a test sees when nothing is pinned: the scratch home, or the real one on request.
pub fn test_home() -> PathBuf {
    if real_home_requested() {
        if let Some(h) = std::env::var_os("HOME") {
            return PathBuf::from(h);
        }
    }
    sandbox_home().to_path_buf()
}

/// Agent CLIs and MCP servers that a test tried to start and was not allowed to (pb-20261204-05):
/// `"<thread> <kind> <program> (<n> args)"`, newest last. Arguments are never kept: a developer's real
/// MCP config carries tokens in them.
static REFUSED_LAUNCHES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Launches a guard test provokes on purpose: refused like any other, but they do not fail the run.
/// `(program, times refused)`.
static EXPECTED_REFUSALS: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());

/// Say that the calling test will ask for `program` and be refused (see [`expected_refusals`]).
pub fn expect_refusal(program: &str) {
    EXPECTED_REFUSALS.lock().unwrap_or_else(|e| e.into_inner()).push((program.to_owned(), 0));
}

/// How many times `program`, registered with [`expect_refusal`], was refused so far.
pub fn expected_refusals(program: &str) -> usize {
    EXPECTED_REFUSALS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(p, _)| p == program).map(|(_, n)| n).sum()
}

pub fn refused_launches() -> Vec<String> {
    REFUSED_LAUNCHES.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Programs a test may start: a fixture it wrote (under the temp dir or this crate's `target`), this
/// test binary itself, or a plain shell/interpreter running a fixture script. Anything else (`npx`,
/// `node`, `codex`, `claude`, `uvx`, `gemini`, ...) is a real agent or tool of the developer's machine.
fn is_fixture_program(program: &str, args: &[String]) -> bool {
    let p = Path::new(program);
    let base = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if ["cat", "sleep", "true", "false", "echo"].contains(&base) {
        return true;
    }
    // A shell or interpreter runs whatever it is told: it passes only for a fixture script (a path under
    // the fixture roots) or a short inline script that names no real tool. shortcut: that word list is
    // a net for the obvious, not a sandbox; a hostile test could still hide a command from it.
    if ["sh", "bash"].contains(&base) || base.starts_with("python") {
        let (mut inline, mut script_seen) = (false, false);
        for a in args {
            if inline {
                inline = false;
                if !inline_script_is_plain(a) {
                    return false;
                }
            } else if a == "-c" {
                inline = true;
                script_seen = true;
            } else if a == "-m" || (a.len() > 2 && (a.starts_with("-c") || a.starts_with("-m"))) {
                // `-m mod`, or an attached option value (`-cCODE`): not inspectable, so refuse.
                return false;
            } else if !a.starts_with('-') && !script_seen {
                // First plain argument is the script: it must be a real file under a fixture root
                // (a relative name or a module would resolve against the developer's machine).
                script_seen = true;
                if !under_fixture_root(Path::new(a)) && !is_repo_mock_script(Path::new(a)) {
                    return false;
                }
            }
        }
        return true;
    }
    let Ok(canon) = p.canonicalize() else { return false };
    canon == std::env::current_exe().and_then(|e| e.canonicalize()).unwrap_or_default() || under_fixture_root(&canon)
}

/// A `mock-*` script the repo itself ships in its `scripts/` dir (e.g. `mock-mcp.py`): a fixture, not a developer tool.
fn is_repo_mock_script(path: &Path) -> bool {
    let Ok(canon) = path.canonicalize() else { return false };
    let Ok(dir) = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts").canonicalize() else { return false };
    canon.parent() == Some(dir.as_path()) && canon.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("mock-"))
}

fn under_fixture_root(path: &Path) -> bool {
    let Ok(canon) = path.canonicalize() else { return false };
    let under = |root: PathBuf| root.canonicalize().is_ok_and(|r| canon.starts_with(r));
    under(std::env::temp_dir())
        || under(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
        || std::env::var_os("CARGO_TARGET_DIR").is_some_and(|t| under(PathBuf::from(t)))
}

/// An inline `-c` script that does not name a real agent, MCP server or a path of the developer's.
fn inline_script_is_plain(script: &str) -> bool {
    let s = script.to_lowercase();
    !["npx", "node", "uvx", "codex", "claude", "gemini", "grok", "opencode", "cursor", "okta", "jira", "entra", "blender", "chrome", "mcp.js", "/users/", "/home/"]
        .iter()
        .any(|w| s.contains(w))
}

/// Runs when the test process exits: a test that asked for a real agent or MCP server was refused
/// (so nothing started), but the run must not look green. Prints what was refused and exits 101, after
/// the harness has printed its results, so `cargo test` fails loudly.
#[cfg(unix)]
extern "C" fn fail_if_a_launch_was_refused() {
    let refused = refused_launches();
    if !refused.is_empty() {
        eprintln!("\nTEST ISOLATION: tests asked to start real agents or MCP servers (refused, nothing started):");
        for line in &refused {
            eprintln!("  {line}");
        }
        eprintln!("Use a fixture (a script under the temp dir or target), never an agent CLI or the developer's MCP servers.");
        // SAFETY: exits the process; no destructors are needed.
        unsafe { libc::_exit(101) };
    }
}

/// Whether `program` may be started by a test (no record, no side effect).
pub fn launch_allowed(program: &str, args: &[String]) -> bool {
    real_home_requested() || is_fixture_program(program, args)
}

/// The one gate every agent launch and MCP server start of a test goes through. A program that is not
/// a fixture is refused (recorded, never started). `PB_TEST_REFUSED_LOG=<file>` also appends one
/// line per launch asked for, allowed or not, so a run shows what the suite really starts.
pub fn gate_launch(kind: &str, program: &str, args: &[String]) -> Result<(), String> {
    let allowed = launch_allowed(program, args);
    let line = format!("{} {kind} {program} ({} args)", std::thread::current().name().unwrap_or("?"), args.len());
    if let Some(log) = std::env::var_os("PB_TEST_REFUSED_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(f, "{} {line}", if allowed { "ALLOWED" } else { "REFUSED" });
        }
    }
    if allowed {
        return Ok(());
    }
    let mut expected = EXPECTED_REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = expected.iter_mut().find(|(p, _)| p == program) {
        e.1 += 1;
    } else {
        REFUSED_LAUNCHES.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }
    Err(format!("a test may not start {program}: it is not a fixture (see test_support::gate_launch)"))
}

/// Runs before `main` (macOS and Linux), so no test path can reach an MCP server or an agent's Claude
/// config before the isolation is in place, whatever order the parallel tests start in. Windows
/// installs it on first use only (`AppState::new`, the agent launch).
#[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
extern "C" fn isolate_agent_world_at_load() {
    isolate_agent_world();
}

#[cfg(target_os = "macos")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static ISOLATE_AT_LOAD: extern "C" fn() = isolate_agent_world_at_load;

#[cfg(target_os = "linux")]
#[used]
#[unsafe(link_section = ".init_array")]
static ISOLATE_AT_LOAD: extern "C" fn() = isolate_agent_world_at_load;

/// A helper probe a test reaches (`<agent> serve`, `cursor-agent status`): started only if it is a fixture.
pub fn gate_probe(program: &Path, args: &[String]) -> Result<(), String> {
    gate_launch("probe", &program.to_string_lossy(), args)
}

/// Keep a test's agents out of the developer's world, once per process: their Claude Code files
/// (`~/.claude`, `~/.claude.json`: instructions, hooks, plugins, MCP servers) are replaced by an
/// empty scratch directory, and every agent CLI / MCP server start goes through [`gate_launch`].
/// Off for the manual live tests (`PB_TEST_REAL_HOME=1`).
pub fn isolate_agent_world() {
    if real_home_requested() {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let claude = sandbox_home().join(".claude");
        let _ = std::fs::create_dir_all(&claude);
        patchbay_agent::claude::set_home_override(claude);
        patchbay_agent::set_spawn_gate(Box::new(|program, args| gate_launch("mcp", program, args)));
        // SAFETY: registers a plain function that only prints and exits.
        #[cfg(unix)]
        unsafe {
            libc::atexit(fail_if_a_launch_was_refused)
        };
    });
}

/// Re-run one test of this binary in a child process with extra environment (e.g. a decoy that the
/// isolation must ignore) and require that it ran and passed.
pub fn run_this_test(name: &str, env: &[(&str, &std::path::Path)]) -> Result<(), String> {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", name, "--test-threads=1"]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && stdout.contains("1 passed") {
        Ok(())
    } else {
        Err(format!("{name} with {env:?}:\n{stdout}\n{}", String::from_utf8_lossy(&out.stderr)))
    }
}

/// The variables a child resolves its state directories from, pointed into `sandbox_home()`,
/// and the ambient account directory variable dropped (a developer shell may export one).
fn sandbox_env() -> Vec<(&'static str, PathBuf)> {
    let h = sandbox_home();
    vec![
        ("HOME", h.to_path_buf()),
        ("XDG_CONFIG_HOME", h.join(".config")),
        ("XDG_DATA_HOME", h.join(".local/share")),
        ("XDG_STATE_HOME", h.join(".local/state")),
        ("XDG_CACHE_HOME", h.join(".cache")),
    ]
}

const SANDBOX_REMOVED: [&str; 2] = ["CLAUDE_CONFIG_DIR", "GROK_HOME"];

pub fn isolate_std(cmd: &mut std::process::Command) {
    if real_home_requested() {
        return;
    }
    for (k, v) in sandbox_env() {
        cmd.env(k, v);
    }
    for k in SANDBOX_REMOVED {
        cmd.env_remove(k);
    }
}

pub fn isolate_tokio(cmd: &mut tokio::process::Command) {
    if real_home_requested() {
        return;
    }
    for (k, v) in sandbox_env() {
        cmd.env(k, v);
    }
    for k in SANDBOX_REMOVED {
        cmd.env_remove(k);
    }
}

pub fn isolate_pty(cmd: &mut portable_pty::CommandBuilder) {
    if real_home_requested() {
        return;
    }
    for (k, v) in sandbox_env() {
        cmd.env(k, v);
    }
    for k in SANDBOX_REMOVED {
        cmd.env_remove(k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Child of `a_test_that_asks_for_a_real_launch_fails_the_run`: asks for one when told to.
    #[test]
    fn child_asks_for_a_real_launch() {
        if std::env::var_os("PB_TEST_CHILD_ASKS_FOR_LAUNCH").is_some() {
            isolate_agent_world();
            assert!(gate_launch("mcp", "npx", &["-y".into(), "some-real-mcp-server".into()]).is_err());
        }
    }

    /// pb-20261204-05: lib tests never start the developer's real agents or MCP servers. Their Claude
    /// Code files are replaced by an empty scratch directory, an agent CLI or MCP server that is not a
    /// fixture is refused (never started), and a test that asks for one fails the run.
    #[test]
    fn tests_cannot_start_real_agents_or_mcp_servers() {
        isolate_agent_world();
        // 1. Agents read a scratch Claude home, not the developer's.
        let home = patchbay_agent::claude::home().unwrap();
        assert_eq!(home, sandbox_home().join(".claude"));
        assert!(!home.join("..").join(".claude.json").exists(), "the scratch home has no MCP config");
        // 2. Real tools are refused; fixtures are not.
        for real in ["npx", "node", "uvx", "codex", "codex-acp", "claude", "claude-agent-acp", "/usr/local/bin/gemini", "/Users/someone/.okta-flow-apply/mcp.js"] {
            assert!(!launch_allowed(real, &[]), "{real} must not start in a test");
        }
        // A shell or interpreter passes only for a fixture script, not for a real tool run through it.
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!launch_allowed("sh", &args(&["-c", "npx -y some-real-mcp-server"])));
        assert!(!launch_allowed("/bin/bash", &args(&["-c", "exec /Users/me/.okta-flow-apply/mcp.js"])));
        assert!(!launch_allowed("python3", &args(&["/Users/me/real-server.py"])));
        assert!(launch_allowed("python3", &args(&[&format!("{}/../scripts/mock-mcp.py", env!("CARGO_MANIFEST_DIR"))])));
        assert!(!launch_allowed("sh", &args(&["-c", "cursor-agent acp"])) && !launch_allowed("python3", &args(&["-cimport os"])));
        assert!(!launch_allowed("python3", &args(&["server.py"])) && !launch_allowed("python3", &args(&["-m", "some_mcp"])));
        assert!(launch_allowed("/bin/sh", &args(&["-c", "sleep 600 & wait"])));
        let fixture = std::env::temp_dir().join("pb-fixture-agent.sh");
        std::fs::write(&fixture, "#!/bin/sh\n").unwrap();
        assert!(launch_allowed(&fixture.to_string_lossy(), &[]) && launch_allowed("sh", &[]) && launch_allowed("python3", &[]));
        assert!(launch_allowed("/opt/homebrew/opt/python@3.15/bin/python3.15", &[fixture.to_string_lossy().into_owned()]));
        let _ = std::fs::remove_file(&fixture);
        // 3. A configured MCP server of a real tool is refused on the way to the spawn, not started.
        expect_refusal("/nonexistent-pb-decoy/npx");
        let servers = serde_json::json!([{ "name": "real-looking", "command": "/nonexistent-pb-decoy/npx", "args": ["--decoy"] }]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let set = rt.block_on(patchbay_agent::McpSet::connect(&servers));
        assert!(set.tools().is_empty());
        assert_eq!(expected_refusals("/nonexistent-pb-decoy/npx"), 1, "the configured server was refused, not started");
    }

    /// A test that asks for a real launch fails the whole run (exit 101 after the results), whatever
    /// else it asserts. Checked in a child process so this run stays green.
    #[cfg(unix)]
    #[test]
    fn a_test_that_asks_for_a_real_launch_fails_the_run() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "test_support::tests::child_asks_for_a_real_launch", "--test-threads=1"])
            .env("PB_TEST_CHILD_ASKS_FOR_LAUNCH", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(101), "{stderr}");
        assert!(stderr.contains("TEST ISOLATION") && stderr.contains("npx"), "{stderr}");
        // And a child that asks for nothing passes.
        let ok = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "test_support::tests::child_asks_for_a_real_launch", "--test-threads=1"])
            .output()
            .unwrap();
        assert!(ok.status.success());
    }

    /// Child of `the_scratch_home_is_removed_when_the_process_exits`: only creates the scratch home.
    #[test]
    fn scratch_home_child() {
        assert!(sandbox_home().is_dir());
    }

    /// Nothing is left behind by a test process: the scratch home is gone once it has exited.
    /// Unix only: Windows has no `atexit` registration here (see `remove_sandbox_at_exit`).
    #[cfg(unix)]
    #[test]
    fn the_scratch_home_is_removed_when_the_process_exits() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "test_support::tests::scratch_home_child"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("pb-test-home-{}", child.id()));
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        assert!(!dir.exists(), "{} was left behind", dir.display());
    }

    /// An exported HOME does not reach an unpinned test (child: see `claude_auth::tests`).
    #[test]
    fn an_exported_home_is_ignored() {
        let decoy = std::env::temp_dir().join(format!("pb-decoy-home-{}", crate::db::new_id()));
        std::fs::create_dir_all(&decoy).unwrap();
        let r = run_this_test("claude_auth::tests::unpinned_home_is_the_scratch_home", &[("HOME", &decoy)]);
        let _ = std::fs::remove_dir_all(&decoy);
        r.unwrap();
    }

    /// An exported XDG_CONFIG_HOME does not reach Cursor's login lookup.
    #[test]
    fn an_exported_xdg_config_home_is_ignored() {
        let decoy = std::env::temp_dir().join(format!("pb-decoy-xdg-{}", crate::db::new_id()));
        std::fs::create_dir_all(&decoy).unwrap();
        let r = run_this_test("code::cursor_plan::tests::login_paths_ignore_the_exported_xdg_config_home", &[("XDG_CONFIG_HOME", &decoy)]);
        let _ = std::fs::remove_dir_all(&decoy);
        r.unwrap();
    }

    /// The hatch works: with PB_TEST_REAL_HOME=1 a child sees the exported HOME instead of the scratch one.
    #[test]
    fn the_real_home_hatch_lets_children_inherit_home() {
        let decoy = std::env::temp_dir().join(format!("pb-decoy-hatch-{}", crate::db::new_id()));
        std::fs::create_dir_all(&decoy).unwrap();
        let r = run_this_test(
            "code::cursor_plan::tests::agent_status_inherits_home_under_the_hatch",
            &[("PB_TEST_REAL_HOME", std::path::Path::new("1")), ("HOME", &decoy)],
        );
        let _ = std::fs::remove_dir_all(&decoy);
        r.unwrap();
    }

    /// An exported GROK_HOME does not reach Grok's login lookup.
    #[test]
    fn an_exported_grok_home_is_ignored() {
        let decoy = std::env::temp_dir().join(format!("pb-decoy-grok-{}", crate::db::new_id()));
        std::fs::create_dir_all(&decoy).unwrap();
        let r = run_this_test("grok_auth::tests::grok_home_ignores_the_exported_variable", &[("GROK_HOME", &decoy)]);
        let _ = std::fs::remove_dir_all(&decoy);
        r.unwrap();
    }
}

// pb-20261111-58: the lib's test exe on Windows imports `TaskDialogIndirect` (through the dialog
// plugin's `rfd`), which only comctl32 v6 exports. v6 is chosen by an application manifest, and
// `tauri-build` embeds one for the binaries only (`cargo:rustc-link-arg-bins`): this exe has none,
// Windows loads comctl32 v5.82 and the process dies with 0xc0000139 before `main`. A cargo
// `rustc-link-arg-tests` would not reach it either (that is for `tests/` files), and a plain
// `rustc-link-arg` would also hit the binaries, which already carry a manifest. So the dependency
// is a linker directive inside the lib's own `cfg(test)` code: only this exe has it. The linker
// writes the dependency to a manifest next to the exe (`<exe>.manifest`).
#[cfg(all(windows, target_env = "msvc"))]
const COMMON_CONTROLS_V6: &str = " /MANIFESTDEPENDENCY:\"type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'\" ";

#[cfg(all(windows, target_env = "msvc"))]
#[used]
#[unsafe(link_section = ".drectve")]
static COMMON_CONTROLS_V6_DIRECTIVE: [u8; COMMON_CONTROLS_V6.len()] = {
    let mut bytes = [0u8; COMMON_CONTROLS_V6.len()];
    let text = COMMON_CONTROLS_V6.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        bytes[i] = text[i];
        i += 1;
    }
    bytes
};

/// With the directive gone this fails on the leg whose exe still starts (the `web` one), and the
/// `ipc-test` exe does not start at all.
#[cfg(all(windows, target_env = "msvc"))]
#[test]
fn the_test_exe_gets_common_controls_v6() {
    use std::ffi::c_void;
    unsafe extern "system" {
        fn LoadLibraryA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }
    // SAFETY: both names are NUL-terminated literals; the handle is only passed back to Windows.
    let (module, export) = unsafe {
        let module = LoadLibraryA(c"comctl32.dll".as_ptr().cast());
        (module, GetProcAddress(module, c"TaskDialogIndirect".as_ptr().cast()))
    };
    assert!(!module.is_null(), "comctl32.dll did not load");
    assert!(!export.is_null(), "comctl32 v5.82 is loaded: this exe has no Common-Controls v6 manifest");
}

/// Source scan: a test that makes its scratch folder with `temp_dir().join("pb-..")` leaks it
/// (449k `pb-*` folders piled up in one temp dir). Use `test_support::TestDir` here, or
/// `test_dir::TestDir` in `crates/patchbay-agent` (shared by `patchbay-mesh` through `#[path]`).
#[cfg(test)]
mod tmp_leak_guard {
    use std::path::{Path, PathBuf};

    /// Files that may name a `pb-` folder under the temp dir: the helpers themselves, and the
    /// ignored real-agent e2e tests (they need a live model; they remove their own folders).
    /// A line marked `pb-tmp-ok` is product code (not a test) that removes its own scratch folder.
    const ALLOWED: [&str; 3] = ["src-tauri/src/test_support.rs", "crates/patchbay-agent/src/test_dir.rs", "crates/patchbay-agent/tests/e2e.rs"];

    fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n != "target" && n != "node_modules") {
                    rs_files(&p, out);
                }
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// `path:line` of every line that joins a `pb-` literal onto the temp dir.
    fn leaks(files: &[(String, String)]) -> Vec<String> {
        let (call, lit) = (["temp_dir()", ".join("].concat(), ["\"", "pb-"].concat());
        let mut found = Vec::new();
        for (path, text) in files.iter().filter(|(p, _)| !ALLOWED.contains(&p.as_str())) {
            for (i, line) in text.lines().enumerate() {
                if line.contains(&call) && line.contains(&lit) && !line.contains("pb-tmp-ok") {
                    found.push(format!("{path}:{}", i + 1));
                }
            }
        }
        found
    }

    #[test]
    fn no_test_makes_a_pb_folder_in_the_temp_dir_by_hand() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut paths = Vec::new();
        for d in ["src-tauri/src", "src-tauri/tests", "crates", "remote"] {
            rs_files(&root.join(d), &mut paths);
        }
        assert!(paths.len() > 50, "the scan found only {} files: wrong root?", paths.len());
        let files: Vec<(String, String)> = paths
            .iter()
            .map(|p| (p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"), std::fs::read_to_string(p).unwrap_or_default()))
            .collect();
        let found = leaks(&files);
        assert!(found.is_empty(), "use TestDir (removed on drop), not temp_dir().join(\"pb-..\"):\n{}", found.join("\n"));
    }

    #[test]
    fn a_planted_leak_is_reported_and_a_helper_file_is_not() {
        let bad = ["let d = std::env::temp_dir()", ".join(format!(\"pb-x-{}\", 1));"].concat();
        let files = vec![("src-tauri/src/a.rs".to_string(), format!("fn t() {{\n{bad}\n}}")), ("src-tauri/src/test_support.rs".to_string(), bad.clone())];
        assert_eq!(leaks(&files), ["src-tauri/src/a.rs:2"]);
    }
}
