//! Pipe-pressure check (Settings > Diagnostics). macOS keeps pipe buffers in a shared kernel pool;
//! with enough open pipes (every open session once held ~22) a new pipe's buffer shrinks to a few
//! hundred bytes and children that write more than that block. Read-only: counts this process's
//! pipe fds and measures what a fresh pipe holds. Not run per turn; the page asks every 30 s.

use serde::Serialize;

/// Warn at this many pipe fds in the app.
pub const WARN_PIPES: usize = 600;
/// Warn when a fresh pipe holds less than this many bytes (normal: 16-64 KB).
pub const WARN_PROBE_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PipePressure {
    /// Pipe fds this process holds.
    pub app_pipes: usize,
    /// Bytes a fresh pipe took before a non-blocking write would block; `None` = could not probe.
    pub probe_bytes: Option<usize>,
    pub warning: Option<String>,
}

pub fn warning(app_pipes: usize, probe_bytes: Option<usize>) -> Option<String> {
    let mut why = Vec::new();
    if app_pipes >= WARN_PIPES {
        why.push(format!("Patchbay holds {app_pipes} pipes (warning at {WARN_PIPES})"));
    }
    if let Some(b) = probe_bytes.filter(|b| *b < WARN_PROBE_BYTES) {
        why.push(format!("a new pipe holds only {b} bytes (normal: 16-64 KB)"));
    }
    (!why.is_empty()).then(|| format!("Pipe memory is running low: {}. Child processes may block; stop idle sessions.", why.join("; ")))
}

pub fn check() -> PipePressure {
    let (app_pipes, probe_bytes) = measure();
    PipePressure { app_pipes, probe_bytes, warning: warning(app_pipes, probe_bytes) }
}

#[cfg(unix)]
fn measure() -> (usize, Option<usize>) {
    (count_pipes(), probe())
}

#[cfg(not(unix))]
fn measure() -> (usize, Option<usize>) {
    (0, None)
}

#[cfg(unix)]
fn count_pipes() -> usize {
    let Ok(dir) = std::fs::read_dir("/dev/fd") else { return 0 };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|fd| is_pipe(*fd))
        .count()
}

#[cfg(unix)]
fn is_pipe(fd: i32) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFIFO }
}

/// Write to a fresh non-blocking pipe until it is full (capped at 256 KB).
#[cfg(unix)]
fn probe() -> Option<usize> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    let chunk = [0u8; 512];
    let mut total = 0usize;
    unsafe {
        let fl = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, fl | libc::O_NONBLOCK);
        while total < 256 * 1024 {
            let n = libc::write(fds[1], chunk.as_ptr().cast(), chunk.len());
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_on_many_pipes_or_a_tiny_buffer_only() {
        assert_eq!(warning(24, Some(65536)), None);
        assert_eq!(warning(599, Some(8192)), None);
        assert_eq!(warning(24, None), None);
        assert!(warning(600, Some(65536)).unwrap().contains("600 pipes"));
        assert!(warning(992, Some(512)).unwrap().contains("512 bytes"));
        assert!(warning(24, Some(8191)).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn counts_held_pipes_and_probes_a_real_pipe() {
        let held: Vec<[i32; 2]> = (0..5)
            .map(|_| {
                let mut f = [0; 2];
                assert_eq!(unsafe { libc::pipe(f.as_mut_ptr()) }, 0);
                f
            })
            .collect();
        // Process-wide deltas race with parallel tests closing pipes; check the fds we own.
        assert!(held.iter().flatten().all(|fd| is_pipe(*fd)), "5 pipes = 10 pipe fds");
        assert!(count_pipes() >= 10);
        assert!(probe().unwrap() >= 512);
        for f in held {
            unsafe {
                libc::close(f[0]);
                libc::close(f[1]);
            }
        }
    }
}
