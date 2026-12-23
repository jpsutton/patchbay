//! Child processes: no console window of their own, and a PATH that finds the user's tools.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Keeps a spawned child from getting a console window.
///
/// The desktop app is a GUI-subsystem process with no console, so Windows gives every console
/// program it starts (npm, node, git, a shell) a fresh visible one, and for a long-lived child
/// that window and its taskbar entry stay until the child exits. Everything here reads pipes or
/// output, so the console is of no use. Does nothing off Windows.
pub trait NoWindow {
    fn no_window(&mut self) -> &mut Self;
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

impl NoWindow for std::process::Command {
    fn no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

impl NoWindow for tokio::process::Command {
    fn no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        self.creation_flags(CREATE_NO_WINDOW);
        self
    }
}

/// PATH plus the user-level bin directories a desktop launch may leave out of it.
///
/// An app started from the Dock, Finder or a desktop entry gets the bare launchd/session PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin` on macOS), so tools installed by Homebrew, npm, cargo and
/// the like would not be found by name.
pub fn search_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    search_dirs_from(std::env::var_os("PATH"), home)
}

fn search_dirs_from(path: Option<OsString>, home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path.map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = home {
        for d in [".local/bin", "bin", ".npm-global/bin", ".bun/bin", ".opencode/bin", ".cursor/bin", ".volta/bin", ".cargo/bin"] {
            dirs.push(home.join(d));
        }
    }
    if cfg!(unix) {
        dirs.push("/usr/local/bin".into());
        dirs.push("/opt/homebrew/bin".into());
    }
    dirs
}

/// PATH for a child process: `first` (when given), then [`search_dirs`], each directory once.
pub fn child_path(first: Option<&Path>) -> Option<String> {
    join_dirs(first, search_dirs())
}

// --- the platform shell's command line ---

/// How one argument reaches the platform shell's command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptArg {
    /// A normal argv element. Windows MSVC-escapes it, turning every inner `"` into `\"`.
    Plain(String),
    /// Text appended verbatim: the Windows `cmd /C` script, see [`script_args`].
    Raw(String),
}

/// The arguments that run `script` after `flag` (`/C` for cmd, `-c` for sh).
///
/// `cmd /C` reads the tail of its command line with cmd's own quote rules, not the C runtime's,
/// so a script passed as an ordinary argument arrives MSVC-escaped — every `"` becomes `\"`,
/// which cmd does not un-escape — and a hook or shell command quoting a path then fails
/// (pb-20261111-10: the exe is "not recognized", quotes end up inside the path). On Windows a
/// script that contains a quote is therefore wrapped in one quote pair and appended raw, the
/// pattern `CommandExt::raw_arg` documents for cmd.exe: with three or more quotes on the line
/// cmd's preserve-the-quotes rule cannot apply, so it strips exactly that outer pair and the
/// script reaches cmd byte-identical. Scripts without a quote take the ordinary path — the same
/// bytes cmd received before this fix — and every script does on other platforms, where the
/// argument goes to `execvp` with no escaping to distort it.
pub fn script_args(flag: &str, script: &str, windows: bool) -> Vec<ScriptArg> {
    if windows && script.contains('"') {
        vec![ScriptArg::Plain(flag.to_owned()), ScriptArg::Raw(format!("\"{script}\""))]
    } else {
        vec![ScriptArg::Plain(flag.to_owned()), ScriptArg::Plain(script.to_owned())]
    }
}

/// Put [`script_args`] for `flag` and `script` on `cmd` (the shell chosen by the caller).
pub fn apply_script_args<'a>(cmd: &'a mut tokio::process::Command, flag: &str, script: &str) -> &'a mut tokio::process::Command {
    for arg in script_args(flag, script, cfg!(windows)) {
        match arg {
            ScriptArg::Plain(s) => {
                cmd.arg(s);
            }
            ScriptArg::Raw(s) => {
                #[cfg(windows)]
                cmd.raw_arg(s);
                // Unreachable: script_args returns Raw only when its windows argument is true.
                #[cfg(not(windows))]
                cmd.arg(s);
            }
        }
    }
    cmd
}

fn join_dirs(first: Option<&Path>, rest: Vec<PathBuf>) -> Option<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = first.filter(|d| !d.as_os_str().is_empty()) {
        dirs.push(dir.to_path_buf());
    }
    for d in rest {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    std::env::join_paths(dirs).ok().map(|p| p.to_string_lossy().into_owned())
}

/// A `git` command that cannot be sent to another repository by the caller's environment.
///
/// `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS` and the like
/// make git ignore `-C` and the working directory, so a fixture that runs `git init`, `git config` or
/// `git commit` in a temp dir would write into whatever repo the caller named. Git exports `GIT_DIR` to
/// hooks, so a test run from a pre-push hook is exposed too (pb-20261203-04). Every git a test (or
/// non-hardened host code) starts goes through here; `scripts` and the repo-wide check in the tests below
/// keep hand-built git commands out.
///
/// Kept: `GIT_EXEC_PATH` (the app's own, a portable git needs it) and `GIT_CONFIG_GLOBAL`/`_SYSTEM`/
/// `_NOSYSTEM` (they choose which user config is read; they do not point git at a repo). A caller may
/// still set any variable itself after this returns. The caller's `GIT_SSH_COMMAND`, `GIT_ASKPASS`,
/// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` and `GIT_PAGER` go too.
pub fn git_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("git"); // raw-git-ok: the one place it is built
    scrub_git_env(&mut cmd);
    cmd
}

/// `Command::output()` for a child that no stray process can hold up: stdin, stdout and stderr are private
/// temp files, not pipes.
///
/// `output()` reads to EOF, and EOF needs every holder of the pipe's write end gone. On macOS std makes a
/// pipe with `pipe()` and then sets close-on-exec, so a long-lived child forked by another thread in that
/// gap inherits the write end, and `output()` blocks for as long as that child lives (pb-20261204-14: a
/// handoff `git` read parked for 75 minutes behind a test fixture; in the app, behind an agent or MCP
/// server started at the same moment). A file has no EOF to wait for: the output is complete when the
/// child has exited, with no reader threads and nothing left running afterwards. The same race would keep
/// a piped stdin open, so `stdin` is a file too. Files are created exclusively and `0600`, then removed.
/// For modest output (it is held in memory, as `output()` does).
pub fn output_after_exit(cmd: &mut std::process::Command, stdin: &[u8]) -> std::io::Result<std::process::Output> {
    output_after_exit_in(&std::env::temp_dir(), cmd, stdin)
}

/// [`output_after_exit`] with the scratch files in `dir` (a test gives each call its own, so it can see exactly its files).
fn output_after_exit_in(dir: &std::path::Path, cmd: &mut std::process::Command, stdin: &[u8]) -> std::io::Result<std::process::Output> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Scratch(Vec<PathBuf>);
    impl Drop for Scratch {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p); // best effort: Windows refuses while a stray still has it open
            }
        }
    }
    let mut scratch = Scratch(Vec::new());
    let mut open = |tag: &str| -> std::io::Result<std::fs::File> {
        // A name left behind by a crashed process (or a reused pid) is stepped over, never reused or failed on.
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let path = dir.join(format!("pb-proc-{}-{}-{nanos}-{tag}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            let mut o = std::fs::OpenOptions::new();
            o.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            match o.open(&path) {
                Ok(f) => {
                    scratch.0.push(path);
                    return Ok(f);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "no free scratch file name"))
    };
    let mut input = open("in")?;
    input.write_all(stdin)?;
    input.seek(SeekFrom::Start(0))?;
    let (out, err) = (open("out")?, open("err")?);
    cmd.stdin(Stdio::from(input)).stdout(Stdio::from(out.try_clone()?)).stderr(Stdio::from(err.try_clone()?));
    let status = cmd.status()?;
    let read = |mut f: std::fs::File| -> std::io::Result<Vec<u8>> {
        let mut v = Vec::new();
        f.seek(SeekFrom::Start(0))?;
        f.read_to_end(&mut v)?;
        Ok(v)
    };
    Ok(std::process::Output { status, stdout: read(out)?, stderr: read(err)? })
}

/// [`scrub_git_env_from`] for the names this process has. For a non-git program that runs git (`sh -c "git ..."`).
pub fn scrub_git_env(cmd: &mut std::process::Command) {
    scrub_git_env_from(cmd, std::env::vars_os().map(|(k, _)| k));
}

/// Removes every `GIT_*` name in `inherited` from `cmd`'s environment, except the kept ones.
pub fn scrub_git_env_from(cmd: &mut std::process::Command, inherited: impl IntoIterator<Item = OsString>) {
    for key in inherited {
        // Windows env names are case-insensitive.
        let upper = key.to_string_lossy().to_ascii_uppercase();
        let kept = matches!(upper.as_str(), "GIT_EXEC_PATH" | "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM");
        if upper.starts_with("GIT_") && !kept {
            cmd.env_remove(key);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_bare_launchd_path_gets_the_user_bin_dirs() {
        let dirs = search_dirs_from(Some("/usr/bin:/bin:/usr/sbin:/sbin".into()), Some("/Users/u".into()));
        let path = join_dirs(None, dirs).unwrap();
        let parts: Vec<&str> = path.split(':').collect();
        assert_eq!(&parts[..4], ["/usr/bin", "/bin", "/usr/sbin", "/sbin"], "the inherited PATH comes first: {path}");
        for want in ["/Users/u/.local/bin", "/Users/u/bin", "/Users/u/.cargo/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
            assert!(parts.contains(&want), "{want} missing from {path}");
        }
    }

    #[test]
    fn first_leads_and_each_dir_appears_once() {
        let dirs = search_dirs_from(Some("/opt/homebrew/bin:/usr/bin".into()), None);
        let path = join_dirs(Some(Path::new("/tools/node/bin")), dirs).unwrap();
        assert_eq!(path, "/tools/node/bin:/opt/homebrew/bin:/usr/bin:/usr/local/bin");
    }
}

/// The shell command line, on any OS: these tests compute what Windows would put on it.
#[cfg(test)]
mod script_arg_tests {
    use super::*;

    /// What Windows actually writes for these arguments, mirroring std (`make_command_line` in
    /// std's `sys/process/windows.rs` and `append_arg` in `sys/args/windows.rs`): the program
    /// always quoted, one space per argument, ordinary arguments MSVC-escaped, raw arguments
    /// appended verbatim.
    fn windows_command_line(program: &str, args: &[ScriptArg]) -> String {
        let mut line = format!("\"{program}\"");
        for arg in args {
            line.push(' ');
            match arg {
                ScriptArg::Raw(s) => line.push_str(s),
                ScriptArg::Plain(s) => line.push_str(&msvc_escape(s)),
            }
        }
        line
    }

    /// std's escaping of an ordinary argument: quoted when it holds a space or tab (or is
    /// empty), `"` written as `\"`, a backslash doubled only when a quote follows it.
    fn msvc_escape(arg: &str) -> String {
        let quoted = arg.contains(' ') || arg.contains('\t') || arg.is_empty();
        let mut out = String::new();
        if quoted {
            out.push('"');
        }
        let mut backslashes = 0;
        for c in arg.chars() {
            if c == '\\' {
                backslashes += 1;
            } else {
                if c == '"' {
                    out.push_str(&"\\".repeat(backslashes + 1));
                }
                backslashes = 0;
            }
            out.push(c);
        }
        if quoted {
            out.push_str(&"\\".repeat(backslashes));
            out.push('"');
        }
        out
    }

    #[test]
    fn a_quoted_path_reaches_cmd_unmangled() {
        let script = r#"run "C:\Program Files\tool\bin.exe" --flag"#;
        let args = script_args("/C", script, true);
        let line = windows_command_line("cmd", &args);
        assert_eq!(line, r#""cmd" /C "run "C:\Program Files\tool\bin.exe" --flag""#);
        assert!(!line.contains("\\\""), "no MSVC-escaped quote may reach cmd /C: {line}");
        // The bytes cmd used to get, for contrast: this is the defect the Raw path replaces.
        let old = windows_command_line("cmd", &[ScriptArg::Plain("/C".into()), ScriptArg::Plain(script.into())]);
        assert_eq!(old, r#""cmd" /C "run \"C:\Program Files\tool\bin.exe\" --flag""#);
    }

    #[test]
    fn plain_commands_are_byte_identical_to_the_old_path() {
        for (script, want) in [
            ("git status", r#""cmd" /C "git status""#),
            ("echo", r#""cmd" /C echo"#),
        ] {
            let args = script_args("/C", script, true);
            assert_eq!(args, [ScriptArg::Plain("/C".into()), ScriptArg::Plain(script.into())], "{script}");
            assert_eq!(windows_command_line("cmd", &args), want, "{script}");
        }
    }

    #[test]
    fn other_platforms_always_get_plain_arguments() {
        let script = r#"run "C:\Program Files\tool\bin.exe""#;
        assert_eq!(script_args("-c", script, false), [ScriptArg::Plain("-c".into()), ScriptArg::Plain(script.into())]);
        assert_eq!(script_args("/C", "git status", false), [ScriptArg::Plain("/C".into()), ScriptArg::Plain("git status".into())]);
    }

    /// The end-to-end proof on Windows (runs on CI's windows job): `dir /b "<path>"` lists the
    /// file only if cmd received the quotes as quotes — with the old MSVC-escaped bytes cmd
    /// gets `\` + path and prints "File Not Found".
    #[cfg(windows)]
    #[tokio::test]
    async fn a_quoted_path_runs_through_cmd() {
        let dir = crate::test_dir::TestDir::new("cmd-quote");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), "").unwrap();
        let script = format!("dir /b \"{}\"", dir.display());
        let mut cmd = tokio::process::Command::new("cmd");
        apply_script_args(&mut cmd, "/C", &script);
        let out = cmd.output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("marker.txt"), "cmd must see the quoted path un-mangled: {stdout} / {:?}", out.stderr);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod git_env_tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn tmp(name: &str) -> crate::test_dir::TestDir {
        let d = crate::test_dir::TestDir::new(&format!("git-env-{name}"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn ok(mut c: Command) -> String {
        let out = c.output().unwrap();
        assert!(out.status.success(), "{c:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// What a repo holds that a stray write would change: its config and its refs.
    fn snapshot(repo: &Path) -> (String, String) {
        let config = std::fs::read_to_string(repo.join(".git/config")).unwrap();
        let mut c = git_command();
        c.arg("-C").arg(repo).args(["for-each-ref", "--format=%(refname)"]);
        (config, ok(c))
    }

    /// The names a caller exports when it runs a test: where git looks, and config handed in by env.
    const POISON: [&str; 7] = [
        "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0",
    ];

    /// A git that inherited the poison, which `scrubbed` then does or does not clean.
    fn poisoned(decoy: &Path, scrubbed: bool) -> Command {
        let mut c = Command::new("git"); // raw-git-ok: builds the poisoned case on purpose
        c.env("GIT_DIR", decoy.join(".git"))
            .env("GIT_WORK_TREE", decoy)
            .env("GIT_INDEX_FILE", decoy.join(".git/index"))
            .env("GIT_COMMON_DIR", decoy.join(".git"))
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "/tmp/evil");
        if scrubbed {
            scrub_git_env_from(&mut c, POISON.map(OsString::from));
        }
        c
    }

    /// The fixture work every test does: init, configure, commit, and write a ref.
    fn fixture_work(decoy: &Path, fixture: &Path, scrubbed: bool) {
        let run = |args: &[&str]| {
            let mut c = poisoned(decoy, scrubbed);
            c.arg("-C").arg(fixture).args(args);
            c
        };
        let mut init = poisoned(decoy, scrubbed);
        init.args(["init", "-q"]).arg(fixture);
        ok(init);
        ok(run(&["config", "user.name", "t"]));
        ok(run(&["config", "user.email", "t@t"]));
        ok(run(&["commit", "-q", "--allow-empty", "-m", "x"]));
        ok(run(&["update-ref", "refs/patchbay/handoff/sess1", "HEAD"]));
    }

    #[test]
    fn inherited_git_env_cannot_redirect_a_fixture_into_another_repo() {
        let decoy = tmp("decoy");
        ok({
            let mut c = git_command();
            c.args(["init", "-q"]).arg(&decoy);
            c
        });
        let before = snapshot(&decoy);

        let fixture = tmp("fixture");
        fixture_work(&decoy, &fixture, true);

        assert_eq!(snapshot(&decoy), before, "the other repo's config and refs must not change");
        let mut head = git_command();
        head.arg("-C").arg(&fixture).args(["rev-parse", "--verify", "refs/patchbay/handoff/sess1"]);
        ok(head);
        let (config, _) = snapshot(&fixture);
        assert!(config.contains("t@t"), "the fixture got its own config: {config}");
        let _ = std::fs::remove_dir_all(decoy);
        let _ = std::fs::remove_dir_all(fixture);
    }

    /// The same work without the scrub does reach the other repo: proof the test above can fail.
    #[test]
    fn without_the_scrub_the_same_work_lands_in_the_other_repo() {
        let decoy = tmp("decoy-control");
        ok({
            let mut c = git_command();
            c.args(["init", "-q"]).arg(&decoy);
            c
        });
        let before = snapshot(&decoy);
        let fixture = tmp("fixture-control");
        // `init` with the poison reinitialises the decoy; the later steps write into it.
        let mut init = poisoned(&decoy, false);
        init.args(["init", "-q"]).arg(&fixture);
        let _ = init.output();
        let mut cfg = poisoned(&decoy, false);
        cfg.arg("-C").arg(&fixture).args(["config", "user.email", "t@t"]);
        // Its outcome is the decoy's config, not its exit status; git's own words say why it did not land.
        let out = cfg.output().unwrap();
        assert_ne!(snapshot(&decoy).0, before.0, "the control must change the other repo's config: {}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_dir_all(decoy);
        let _ = std::fs::remove_dir_all(fixture);
    }

    #[test]
    fn the_scrub_keeps_exec_path_and_config_source_choices() {
        let mut c = Command::new("git"); // raw-git-ok: inspects the scrub only
        scrub_git_env_from(&mut c, ["GIT_EXEC_PATH", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM", "GIT_DIR", "git_work_tree", "PATH"].map(OsString::from));
        let removed: Vec<String> =
            c.get_envs().filter(|(_, v)| v.is_none()).map(|(k, _)| k.to_string_lossy().into_owned()).collect();
        assert_eq!(removed, ["GIT_DIR", "git_work_tree"]);
    }

    /// No test, and no host code that is not hardened, may start git by hand: it would inherit
    /// `GIT_DIR` again. Build it with `git_command()`. A deliberate exception says `raw-git-ok` on its line.
    /// Sees a hand-built git command even when rustfmt breaks the line. It does not see git run through a
    /// shell (`sh -c "git ..."`): such a command takes `scrub_git_env` (teams/allow.rs does).
    #[test]
    fn no_raw_git_spawns_in_the_workspace() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let head = ["Command::new", "("].concat();
        let mut bad = Vec::new();
        let mut stack: Vec<PathBuf> =
            ["crates", "src-tauri/src", "src-tauri/tests", "src-tauri/build.rs", "remote/src-tauri/src"].iter().map(|d| root.join(d)).collect();
        while let Some(p) = stack.pop() {
            if p.is_file() {
                if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap_or_default();
                    for (at, _) in text.match_indices(&head) {
                        let rest = text[at + head.len()..].trim_start();
                        let raw = rest.starts_with("\"git\"") || rest.starts_with("\"git.exe\"");
                        let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
                        let line_end = text[at..].find('\n').map_or(text.len(), |i| at + i);
                        if raw && !text[line_start..line_end].contains("raw-git-ok") {
                            bad.push(format!("{}:{}", p.strip_prefix(&root).unwrap_or(&p).display(), text[..at].matches('\n').count() + 1));
                        }
                    }
                }
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&p) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if path.file_name().is_some_and(|n| n == "target" || n == "node_modules") {
                    continue;
                }
                stack.push(path);
            }
        }
        assert!(bad.is_empty(), "start git with patchbay_agent::proc::git_command(), not by hand: {bad:?}");
    }
}

#[cfg(all(test, unix))]
mod output_after_exit_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A background child that inherits the output (what the macOS pipe race does by accident) must not
    /// hold `output_after_exit` up; plain `output()` waits for it.
    #[test]
    fn a_child_that_keeps_the_output_open_does_not_hold_up_the_read() {
        let script = "echo hi; sleep 6 &";
        let t = Instant::now();
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        let out = output_after_exit(&mut cmd, b"").unwrap();
        assert!(t.elapsed() < Duration::from_secs(4), "returned after {:?}", t.elapsed());
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
        // The control: the std call really does wait for the stray holder.
        let t = Instant::now();
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd.output().unwrap();
        assert!(t.elapsed() >= Duration::from_secs(5), "std output() returned after {:?}: the control no longer shows the hang", t.elapsed());
    }

    #[test]
    fn output_status_and_stdin_match_a_plain_run() {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg("echo out; echo err >&2; exit 3");
        let out = output_after_exit(&mut cmd, b"").unwrap();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).trim(), String::from_utf8_lossy(&out.stderr).trim()), (Some(3), "out", "err"));
        // Input goes in whole and a large output comes back whole (a pipe would need a reader and a feeder).
        let big = vec![b'x'; 3_000_000];
        let mut cmd = std::process::Command::new("cat");
        let out = output_after_exit(&mut cmd, &big).unwrap();
        assert_eq!(out.stdout, big);
    }

    /// Its own scratch directory, so a sibling test running at the same moment cannot add files to the count.
    #[test]
    fn the_scratch_files_are_removed() {
        let dir = crate::test_dir::TestDir::new("proc-scratch-test");
        std::fs::create_dir_all(&dir).unwrap();
        let names = || std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>();
        // Control: while the child runs the three files exist (so the check below can fail).
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(format!("ls '{}' | wc -l", dir.display()));
        let out = output_after_exit_in(&dir, &mut cmd, b"x").unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "3", "the child sees its in/out/err files");
        assert_eq!(names(), Vec::<String>::new(), "left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
