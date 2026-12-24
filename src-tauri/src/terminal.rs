//! Embedded terminal: one PTY-backed user shell per terminal id, or one program (an agent's
//! sign-in command).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TermEvent {
    /// Base64-encoded output bytes.
    Data { data: String },
    Exit { code: Option<u32> },
}

/// A program for a terminal to run in place of the user's shell.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Program {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// Where a terminal's output goes (this window, or another mesh node); false once nobody listens.
pub type TermSink = Arc<dyn Fn(TermEvent) -> bool + Send + Sync>;

/// The pty's controlling end, until it is closed. On Windows the thread that waits for the shell
/// also holds it, to close the pseudoconsole when the shell ends.
type Master = Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>;

struct Term {
    master: Master,
    writer: Box<dyn Write + Send>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    /// The pty child leads its own session and process group: close kills the whole group.
    /// Shell pid for the group kill; 0 once the shell is reaped (the pid may then be reused).
    pid: Arc<AtomicU32>,
    /// False once the terminal was closed on purpose (a respawn or the user closing it). Such a
    /// death is our own doing, so its exit is never reported: the shell we killed reports code 1
    /// (it died to a signal), and a remote UI can't tell that exit from its new shell's — it would
    /// mark the fresh shell exited and respawn in a loop.
    wanted: Arc<AtomicBool>,
}

/// Dropping a terminal closes its pty. On Windows that can block until the output is drained, so
/// a `Term` must not be dropped while the `terms` lock is held.
impl Drop for Term {
    fn drop(&mut self) {
        close_master(&self.master);
    }
}

/// Take the master out, then close it with no lock held.
fn close_master(master: &Master) {
    let taken = master.lock().unwrap().take();
    drop(taken);
}

#[derive(Default)]
pub struct TerminalManager {
    terms: Mutex<HashMap<String, Term>>,
}

impl TerminalManager {
    pub fn open(
        &self,
        id: &str,
        cwd: &str,
        shell: Option<&str>,
        cols: u16,
        rows: u16,
        sink: TermSink,
    ) -> Result<()> {
        let cmd = match shell.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sh) => CommandBuilder::new(sh),
            None => CommandBuilder::new_default_prog(),
        };
        self.spawn(id, cmd, cwd, cols, rows, sink)
    }

    /// Like `open`, but runs `program`; the terminal ends when it exits.
    pub fn open_program(
        &self,
        id: &str,
        cwd: &str,
        program: &Program,
        cols: u16,
        rows: u16,
        sink: TermSink,
    ) -> Result<()> {
        let mut cmd = CommandBuilder::new(&program.program);
        cmd.args(&program.args);
        for k in &program.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &program.env {
            cmd.env(k, v);
        }
        self.spawn(id, cmd, cwd, cols, rows, sink)
    }

    fn spawn(&self, id: &str, mut cmd: CommandBuilder, cwd: &str, cols: u16, rows: u16, sink: TermSink) -> Result<()> {
        self.close(id);
        let pty = native_pty_system().openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        cmd.cwd(cwd);
        #[cfg(test)]
        crate::test_support::isolate_pty(&mut cmd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let child = pty.slave.spawn_command(cmd)?;
        drop(pty.slave);
        let killer = child.clone_killer();
        let pid = Arc::new(AtomicU32::new(child.process_id().unwrap_or(0)));
        let reaped_pid = pid.clone();
        let mut reader = pty.master.try_clone_reader()?;
        let writer = pty.master.take_writer()?;
        let master: Master = Arc::new(Mutex::new(Some(pty.master)));
        let wanted = Arc::new(AtomicBool::new(true));
        let report_exit = wanted.clone();

        let wait = move || {
            let mut child = child;
            child.wait().ok().map(|s| s.exit_code())
        };
        // ConPTY keeps the output open for as long as the pseudoconsole is, so the reader would
        // never reach its end: wait for the shell on a thread of its own and close it from there.
        #[cfg(windows)]
        let wait = {
            let master = master.clone();
            let waiter = std::thread::spawn(move || {
                let code = wait();
                close_master(&master);
                code
            });
            move || waiter.join().ok().flatten()
        };

        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            let mut listening = true;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if listening {
                            listening = sink(TermEvent::Data {
                                data: B64.encode(&buf[..n]),
                            });
                        }
                        // Windows reads on after nobody listens: closing the pseudoconsole can
                        // block until its output is drained.
                        if !listening && !cfg!(windows) {
                            break;
                        }
                    }
                }
            }
            let code = wait();
            reaped_pid.store(0, Ordering::Release);
            if report_exit.load(Ordering::Acquire) {
                sink(TermEvent::Exit { code });
            }
        });

        let term = Term {
            master,
            writer,
            killer,
            pid,
            wanted,
        };
        // Dropped below, after the lock is released.
        let replaced = self.terms.lock().unwrap().insert(id.to_owned(), term);
        drop(replaced);
        Ok(())
    }

    pub fn write(&self, id: &str, data: &str) -> Result<()> {
        let mut terms = self.terms.lock().unwrap();
        let t = terms.get_mut(id).ok_or_else(|| anyhow!("terminal not open"))?;
        t.writer.write_all(data.as_bytes())?;
        t.writer.flush()?;
        Ok(())
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<()> {
        let terms = self.terms.lock().unwrap();
        let t = terms.get(id).ok_or_else(|| anyhow!("terminal not open"))?;
        // Gone once a Windows shell has ended: nothing is left to resize.
        if let Some(master) = t.master.lock().unwrap().as_ref() {
            master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })?;
        }
        Ok(())
    }

    pub fn close(&self, id: &str) {
        let closed = self.terms.lock().unwrap().remove(id);
        if let Some(mut t) = closed {
            t.wanted.store(false, Ordering::Release);
            t.kill();
        }
    }

    pub fn close_all(&self) {
        let closed: Vec<_> = self.terms.lock().unwrap().drain().collect();
        for (_, mut t) in closed {
            t.wanted.store(false, Ordering::Release);
            t.kill();
        }
    }
}

impl Term {
    /// The shell's whole process group first, so a background job it started does not outlive the
    /// terminal, then the shell itself.
    fn kill(&mut self) {
        #[cfg(unix)]
        {
            // Read the pid before killing the shell: its death is reaped on the reader thread,
            // which clears the pid, and a pid read after that would skip the group kill and leave
            // the shell's background jobs running.
            let pid = self.pid.load(Ordering::Acquire);
            if pid > 1 {
                // SAFETY: plain syscall on the group the pty child leads (portable-pty setsid()s it).
                unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            }
        }
        let _ = self.killer.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn sink() -> (TermSink, mpsc::Receiver<TermEvent>) {
        let (tx, rx) = mpsc::channel();
        (Arc::new(move |ev| tx.send(ev).is_ok()), rx)
    }

    /// The shell these tests open, and its line ending: `/bin/sh` where there is one, `cmd.exe` on
    /// Windows, whose console takes Enter as `\r`.
    const SHELL: &str = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
    const ENTER: &str = if cfg!(windows) { "\r" } else { "\n" };

    /// A line that makes the shell print `<tag>-42` by computing it, so the pty's echo of the typed
    /// line (which never holds `<tag>-42`) cannot pass for the shell's output.
    fn computed_echo(tag: &str) -> String {
        if cfg!(windows) { format!("cmd /v:on /c \"set /a n=40+2 >nul & echo {tag}-!n!\"{ENTER}") } else { format!("echo {tag}-$((40+2)){ENTER}") }
    }

    /// Open the test shell. On Windows ConPTY first asks where the cursor is (`ESC[6n`, portable-pty
    /// asks for it) and holds the shell's output until told; the app's terminal answers, so here the
    /// test does.
    fn open_shell(terms: &TerminalManager, cwd: &str, sink: TermSink) {
        terms.open("t", cwd, Some(SHELL), 80, 24, sink).unwrap();
        if cfg!(windows) {
            terms.write("t", "\x1b[1;1R").unwrap();
        }
    }

    /// Output until the shell exits, or until `want` shows up.
    fn read_until(rx: &mpsc::Receiver<TermEvent>, want: Option<&str>) -> (String, bool) {
        let mut out = Vec::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(10)) {
            match ev {
                TermEvent::Data { data } => out.extend(B64.decode(data).unwrap()),
                TermEvent::Exit { .. } => return (String::from_utf8_lossy(&out).into_owned(), true),
            }
            if want.is_some_and(|w| String::from_utf8_lossy(&out).contains(w)) {
                break;
            }
        }
        (String::from_utf8_lossy(&out).into_owned(), false)
    }

    #[test]
    fn a_shell_that_exited_opens_again_under_its_id() {
        crate::test_support::raise_fd_limit();
        let terms = TerminalManager::default();
        let cwd = std::env::temp_dir();
        let cwd = cwd.to_str().unwrap();
        let (s, rx) = sink();
        open_shell(&terms, cwd, s);
        terms.write("t", &format!("exit{ENTER}")).unwrap();
        assert!(read_until(&rx, None).1, "the shell should exit");

        let (s, rx) = sink();
        open_shell(&terms, cwd, s);
        terms.write("t", &computed_echo("again")).unwrap();
        let (out, exited) = read_until(&rx, Some("again-42"));
        assert!(!exited && out.contains("again-42"), "{out}");
        terms.close("t");
    }

    /// A program that ends reports its exit code, after all of its output and with nothing after.
    /// Sign-in terminals act on this.
    #[test]
    fn a_program_that_ends_reports_its_exit_code() {
        crate::test_support::raise_fd_limit();
        let terms = TerminalManager::default();
        let cwd = std::env::temp_dir();
        let line = if cfg!(windows) { "echo program-done& exit 7" } else { "echo program-done; exit 7" };
        let program = Program {
            program: SHELL.into(),
            args: vec![if cfg!(windows) { "/c" } else { "-c" }.into(), line.into()],
            env: vec![],
            env_remove: vec![],
        };
        let (s, rx) = sink();
        terms.open_program("t", cwd.to_str().unwrap(), &program, 80, 24, s).unwrap();
        if cfg!(windows) {
            // The cursor position ConPTY asks for. The program may already be gone.
            let _ = terms.write("t", "\x1b[1;1R");
        }
        let mut out = Vec::new();
        let code = loop {
            match rx.recv_timeout(Duration::from_secs(10)).expect("the program should exit") {
                TermEvent::Data { data } => out.extend(B64.decode(data).unwrap()),
                TermEvent::Exit { code } => break code,
            }
        };
        let out = String::from_utf8_lossy(&out);
        assert_eq!(code, Some(7), "{out}");
        assert!(out.contains("program-done"), "{out}");
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "nothing follows Exit");
        terms.close("t");
    }

    /// Closing a terminal kills what the shell started in its group, not only the shell
    /// (pb-20261212-06). Job control is off so the background job stays in the shell's group; the job
    /// traps HUP, so only the group kill ends it.
    #[cfg(unix)]
    #[test]
    fn close_kills_the_shells_background_children() {
        crate::test_support::raise_fd_limit();
        let terms = TerminalManager::default();
        let cwd = std::env::temp_dir();
        let cwd = cwd.to_str().unwrap();
        let (s, rx) = sink();
        terms.open("t", cwd, Some("/bin/sh"), 80, 24, s).unwrap();
        // The job ignores HUP before it reports its pid, so it outlives the shell's SIGHUP and the
        // pty hangup: only the group kill ends it (no nohup: that races the close).
        // Monitor mode off keeps the job in the shell's process group, which the group kill needs.
        // `set +m` and `set +H` go on separate lines: dash's `set` stops at the unknown `+H`, and on
        // one line (`set +m +H`) that leaves monitor mode on, so the job gets a group of its own.
        terms.write("t", "set +m\nset +H 2>/dev/null\nsh -c 'trap \"\" HUP; echo bg-pid-$$-end; exec sleep 300' &\n").unwrap();
        // The pty echoes the typed line first (`bg-pid-$$-end`); the shell's output has digits.
        let mut out = String::new();
        let pid: i32 = loop {
            let (more, exited) = read_until(&rx, Some("-end"));
            out.push_str(&more);
            let found = out
                .lines()
                .filter_map(|l| l.trim().rsplit("bg-pid-").next()?.strip_suffix("-end")?.parse().ok())
                .next();
            match found {
                Some(pid) => break pid,
                None if exited || more.is_empty() => panic!("no pid in {out}"),
                None => {}
            }
        };
        // A killed process can linger as a zombie until whoever inherited it reaps it; that is
        // dead, though `kill(pid, 0)` still succeeds. /proc exists on Linux only, so elsewhere
        // only the signal check runs.
        let alive = |pid: i32| {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false;
            }
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|stat| stat.split_whitespace().nth(2) != Some("Z"))
                .unwrap_or(true)
        };
        assert!(alive(pid), "the background job should be running before close");
        terms.close("t");
        for _ in 0..50 {
            if !alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        unsafe { libc::kill(pid, libc::SIGKILL) };
        panic!("background child {pid} survived the terminal close");
    }

    /// Once the shell is reaped its pid is cleared, so a later close cannot killpg a reused pid.
    #[cfg(unix)]
    #[test]
    fn a_reaped_shell_is_not_group_killed() {
        crate::test_support::raise_fd_limit();
        let terms = TerminalManager::default();
        let cwd = std::env::temp_dir();
        let (s, rx) = sink();
        terms.open("t", cwd.to_str().unwrap(), Some("/bin/sh"), 80, 24, s).unwrap();
        let pid = terms.terms.lock().unwrap().get("t").unwrap().pid.clone();
        assert!(pid.load(Ordering::Acquire) > 1, "a live shell has a pid to kill");
        terms.write("t", "exit\n").unwrap();
        assert!(read_until(&rx, None).1, "the shell should exit");
        assert_eq!(pid.load(Ordering::Acquire), 0, "the pid must be cleared before Exit is reported");
        terms.close("t");
    }

    /// Respawning over a live shell kills it, and the shell we killed dies to a signal, which
    /// reports as code 1. Its exit must never reach the UI: it carries the same terminal id as
    /// the replacement, which would take the fresh shell for exited and respawn in a loop.
    #[test]
    fn respawning_over_a_live_shell_hides_its_exit() {
        crate::test_support::raise_fd_limit();
        let terms = TerminalManager::default();
        let cwd = std::env::temp_dir();
        let cwd = cwd.to_str().unwrap();
        let (s1, rx1) = sink();
        open_shell(&terms, cwd, s1);
        // A command still running when the shell is replaced (`ping` waits a second per count).
        let wait = if cfg!(windows) { "ping -n 61 127.0.0.1 >nul" } else { "sleep 60" };
        terms.write("t", &format!("{wait}{ENTER}")).unwrap();
        // Let the first shell get started before it is replaced.
        std::thread::sleep(Duration::from_millis(300));

        let (s2, rx2) = sink();
        open_shell(&terms, cwd, s2);
        terms.write("t", &computed_echo("second")).unwrap();
        let (out, exited) = read_until(&rx2, Some("second-42"));
        assert!(!exited && out.contains("second-42"), "{out}");

        // The killed first shell may still echo, but its death says nothing: however long we
        // wait, no Exit reaches its sink.
        loop {
            match rx1.recv_timeout(Duration::from_millis(500)) {
                Ok(TermEvent::Data { .. }) => continue,
                Ok(ev) => panic!("the killed shell reported {ev:?}"),
                Err(mpsc::RecvTimeoutError::Timeout) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        terms.close("t");
    }
}
