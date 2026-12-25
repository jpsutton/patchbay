//! Moving an agent's own session state between nodes. Harness-specific: Patchbay's own agent
//! (one JSONL file per session) and Grok Build's session directory. When a harness has nothing portable, callers fall back to a hand-off
//! prompt built from the transcript (see `handoff`), which works with any ACP agent.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use patchbay_agent::LiveDatabases;

/// Grok Build keeps each session in `$GROK_HOME/sessions/<url-encoded cwd>/<session id>/`.
fn session_dir(grok_home: &Path, cwd: &str, session_id: &str) -> Option<PathBuf> {
    let enc = urlencoding::encode(cwd);
    // Longer names use a hashed form we don't reproduce; those sessions use the fallback.
    if enc.len() > 255 {
        return None;
    }
    Some(grok_home.join("sessions").join(enc.as_ref()).join(session_id))
}

/// The session's state as a tar archive, or `None` when there is nothing to carry over. `data_dir` is
/// where Patchbay's databases are, `home` where agents keep their state; `agent` the session's agent id.
pub fn export(data_dir: &Path, home: &Path, agent: &str, cwd: &str, session_id: &str) -> Result<Option<Vec<u8>>> {
    let live = LiveDatabases::new(data_dir);
    if agent == "patchbay" {
        return native_export(home, session_id, &live);
    }
    grok_export(&home.join("grok"), cwd, session_id, &live)
}

/// Add one session file to the archive. Code in the app process must not open a live database under any
/// name; see [`LiveDatabases`].
fn append(b: &mut tar::Builder<Vec<u8>>, path: &Path, name: impl AsRef<Path>, live: &LiveDatabases) -> Result<()> {
    if live.holds(path) {
        bail!("This session's files contain Patchbay's own data, so they can't be copied to another computer.");
    }
    Ok(b.append_path_with_name(path, name)?)
}

/// Unpack exported state for a session now rooted at `new_cwd`, rewriting the old path inside.
pub fn import(home: &Path, agent: &str, old_cwd: &str, new_cwd: &str, session_id: &str, archive: &[u8]) -> Result<bool> {
    if agent == "patchbay" {
        return native_import(home, old_cwd, new_cwd, session_id, archive);
    }
    grok_import(&home.join("grok"), old_cwd, new_cwd, session_id, archive)
}

fn native_path(home: &Path, session_id: &str) -> PathBuf {
    patchbay_agent::sessions_dir(home).join(format!("{session_id}.jsonl"))
}

fn native_export(home: &Path, session_id: &str, live: &LiveDatabases) -> Result<Option<Vec<u8>>> {
    let path = native_path(home, session_id);
    if !path.is_file() {
        return Ok(None);
    }
    let mut b = tar::Builder::new(Vec::new());
    append(&mut b, &path, "session.jsonl", live)?;
    Ok(Some(b.into_inner()?))
}

fn native_import(home: &Path, old_cwd: &str, new_cwd: &str, session_id: &str, archive: &[u8]) -> Result<bool> {
    let mut ar = tar::Archive::new(archive);
    for entry in ar.entries()? {
        let mut entry = entry?;
        if entry.path()?.file_name().and_then(|n| n.to_str()) != Some("session.jsonl") {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        if old_cwd != new_cwd {
            bytes = rewrite_lines(&bytes, old_cwd, new_cwd);
        }
        let path = native_path(home, session_id);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Owner-only, like a session file the agent makes itself: it holds the whole conversation.
        crate::owner_file::write_atomic(&path, &bytes).with_context(|| format!("write {}", path.display()))?;
        return Ok(true);
    }
    Ok(false)
}

fn grok_export(grok_home: &Path, cwd: &str, session_id: &str, live: &LiveDatabases) -> Result<Option<Vec<u8>>> {
    let Some(dir) = session_dir(grok_home, cwd, session_id).filter(|d| d.is_dir()) else {
        return Ok(None);
    };
    let mut b = tar::Builder::new(Vec::new());
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        // Lock files belong to the process that held them.
        if name.to_string_lossy().ends_with(".lock") || !entry.file_type()?.is_file() {
            continue;
        }
        append(&mut b, &entry.path(), &name, live)?;
    }
    Ok(Some(b.into_inner()?))
}

fn grok_import(grok_home: &Path, old_cwd: &str, new_cwd: &str, session_id: &str, archive: &[u8]) -> Result<bool> {
    let Some(dir) = session_dir(grok_home, new_cwd, session_id) else { return Ok(false) };
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    if let Some(parent) = dir.parent() {
        let marker = parent.join(".cwd");
        if !marker.exists() {
            std::fs::write(marker, new_cwd)?;
        }
    }
    let mut ar = tar::Archive::new(archive);
    for entry in ar.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        // Flat archive of plain files only.
        let Some(file) = name.file_name() else { continue };
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        // Of the files that are not UTF-8 only a `.jsonl` is text with a broken line; any other is binary.
        let text = Path::new(file).extension().is_some_and(|e| e == "jsonl") || std::str::from_utf8(&bytes).is_ok();
        if old_cwd != new_cwd && text {
            bytes = rewrite_lines(&bytes, old_cwd, new_cwd);
        }
        std::fs::write(dir.join(file), bytes).with_context(|| format!("write {}", file.to_string_lossy()))?;
    }
    Ok(true)
}

/// `rewrite`, line by line: one that a cut-off write left as invalid UTF-8 moves as it is.
fn rewrite_lines(bytes: &[u8], old: &str, new: &str) -> Vec<u8> {
    let moved = bytes.split_inclusive(|b| *b == b'\n').flat_map(|l| match std::str::from_utf8(l) {
        Ok(t) => rewrite(t, old, new).into_bytes(),
        Err(_) => l.to_vec(),
    });
    moved.collect()
}

/// Replace the old project path with the new one, both plain and JSON-escaped (Windows paths).
fn rewrite(text: &str, old: &str, new: &str) -> String {
    let mut out = text.replace(old, new);
    let (old_j, new_j) = (old.replace('\\', "\\\\"), new.replace('\\', "\\\\"));
    if old_j != old {
        out = out.replace(&old_j, &new_j);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_rewrites_paths() {
        let base = crate::test_support::TestDir::new("pb", "agent");
        let (a, b) = (base.join("a"), base.join("b"));
        let dir = session_dir(&a, "/home/x/proj", "s1").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("chat_history.jsonl"), r#"{"cwd":"/home/x/proj/src"}"#).unwrap();
        std::fs::write(dir.join("chat_history.jsonl.lock"), "").unwrap();
        let tar = grok_export(&a, "/home/x/proj", "s1", &LiveDatabases::default()).unwrap().unwrap();
        assert!(grok_import(&b, "/home/x/proj", "/srv/proj", "s1", &tar).unwrap());
        let got = session_dir(&b, "/srv/proj", "s1").unwrap();
        assert_eq!(std::fs::read_to_string(got.join("chat_history.jsonl")).unwrap(), r#"{"cwd":"/srv/proj/src"}"#);
        assert!(!got.join("chat_history.jsonl.lock").exists());
        assert!(grok_export(&a, "/elsewhere", "s1", &LiveDatabases::default()).unwrap().is_none());
    }

    #[test]
    fn native_sessions_move_with_rewritten_paths() {
        let base = crate::test_support::TestDir::new("pb", "agent");
        let (a, b) = (base.join("a"), base.join("b"));
        let path = native_path(&a, "s1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"t\":\"meta\",\"cwd\":\"/home/x/proj\"}\n").unwrap();
        let tar = export(&a, &a, "patchbay", "/home/x/proj", "s1").unwrap().unwrap();
        assert!(import(&b, "patchbay", "/home/x/proj", "/srv/proj", "s1", &tar).unwrap());
        assert_eq!(std::fs::read_to_string(native_path(&b, "s1")).unwrap(), "{\"t\":\"meta\",\"cwd\":\"/srv/proj\"}\n");
        assert!(export(&a, &a, "patchbay", "/x", "missing").unwrap().is_none());
    }

    #[test]
    fn a_native_session_with_a_torn_character_still_moves() {
        let base = crate::test_support::TestDir::new("pb", "agent-torn");
        let (a, b) = (base.join("a"), base.join("b"));
        let path = native_path(&a, "s1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{\"cwd\":\"/home/x/proj\"}\n{\"torn\":\"caf\xc3\n{\"cwd\":\"/home/x/proj\"}\n").unwrap();
        let tar = export(&a, &a, "patchbay", "/home/x/proj", "s1").unwrap().unwrap();
        assert!(import(&b, "patchbay", "/home/x/proj", "/srv/proj", "s1", &tar).unwrap());
        let want = b"{\"cwd\":\"/srv/proj\"}\n{\"torn\":\"caf\xc3\n{\"cwd\":\"/srv/proj\"}\n";
        assert_eq!(std::fs::read(native_path(&b, "s1")).unwrap(), want);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(native_path(&b, "s1")).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_grok_file_with_a_torn_character_still_gets_the_new_path() {
        let base = crate::test_support::TestDir::new("pb", "agent-torn-grok");
        let (a, b) = (base.join("a"), base.join("b"));
        let dir = session_dir(&a, "/home/x/proj", "s1").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("chat_history.jsonl"), b"{\"torn\":\"caf\xc3\n{\"cwd\":\"/home/x/proj\"}\n").unwrap();
        let binary = b"\xff\n/home/x/proj\n";
        std::fs::write(dir.join("state.bin"), binary).unwrap();
        let tar = grok_export(&a, "/home/x/proj", "s1", &LiveDatabases::default()).unwrap().unwrap();
        assert!(grok_import(&b, "/home/x/proj", "/srv/proj", "s1", &tar).unwrap());
        let got = session_dir(&b, "/srv/proj", "s1").unwrap();
        assert_eq!(std::fs::read(got.join("state.bin")).unwrap(), binary, "a binary file is left alone");
        assert_eq!(std::fs::read(got.join("chat_history.jsonl")).unwrap(), b"{\"torn\":\"caf\xc3\n{\"cwd\":\"/srv/proj\"}\n");
    }

    /// A session file that is a live database under another name is refused, for each agent. An ordinary hard
    /// link is packed.
    #[cfg(unix)]
    #[test]
    fn a_session_file_that_is_a_live_database_is_not_exported() {
        let base = crate::test_support::TestDir::new("pb", "agent-own-data");
        let (data, home) = (base.join("data"), base.join("home"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("patchbay.sqlite"), "database").unwrap();
        std::fs::write(base.join("ordinary.txt"), "hello").unwrap();
        let grok = session_dir(&home.join("grok"), "/x", "s1").unwrap().join("chat_history.jsonl");
        for (agent, file) in [("patchbay", native_path(&home, "s1")), ("grok", grok)] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::hard_link(data.join("patchbay.sqlite"), &file).unwrap();
            let err = export(&data, &home, agent, "/x", "s1").map(|_| ()).expect_err(agent).to_string();
            assert_eq!(err, "This session's files contain Patchbay's own data, so they can't be copied to another computer.", "{agent}");

            std::fs::remove_file(&file).unwrap();
            std::fs::hard_link(base.join("ordinary.txt"), &file).unwrap();
            let tar = export(&data, &home, agent, "/x", "s1").unwrap().unwrap();
            let mut text = String::new();
            tar::Archive::new(&tar[..]).entries().unwrap().next().unwrap().unwrap().read_to_string(&mut text).unwrap();
            assert_eq!(text, "hello", "{agent}");
        }
    }
}
