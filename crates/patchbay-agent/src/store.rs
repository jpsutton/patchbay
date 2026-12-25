//! A session on disk: one JSON line per entry, appended as the conversation grows.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use patchbay_llm::{Message, StopDetails, StopReason, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Entry {
    /// Session settings; the last one wins.
    Meta {
        cwd: String,
        model: String,
        mode: String,
        /// The session's own choice about minified prompts; `None` follows the host's setting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minify: Option<bool>,
        /// The session's own reasoning effort; `None` follows the model's setting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<patchbay_llm::Effort>,
    },
    Msg { m: Message },
    /// The final `tool_call` update of a call, so a reload shows the same card.
    Tool { call: Value },
    /// The conversation so far was replaced by a summary: everything before is history only.
    Compacted {
        summary: Message,
        /// The messages that stay in the history after the summary, as the session holds them: an
        /// overflow compaction keeps the current turn. A build that predates this reads the
        /// summary alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kept: Vec<Message>,
    },
    /// Rewind: keep only the first `len` messages since the last compaction.
    Truncate { len: usize },
    /// How one model call went. Diagnostics only: replay and restore skip it, and a build that
    /// predates it skips the line.
    Req(ReqRec),
    /// The prompt-cache warning was raised (see `cachewatch.rs`). Diagnostics only, like `Req`:
    /// numbers and the model's ID, never prompt text. A build that predates it skips the line.
    CacheMiss { at: u64, provider: String, model: String, input: u64, cached: u64 },
    /// The session's `/goal`; the last one wins, and `None` is a goal that was cleared. A build
    /// that predates it skips the line.
    Goal { goal: Option<crate::goal::Goal> },
    /// The system prompt and tool list the session froze at its first request (see
    /// `session::Frozen`); the last one wins. A build that predates it skips the line.
    Prefix(crate::session::Frozen),
    /// Something the user should see that is not part of the conversation with the model (a
    /// provider refusal, say). Replay shows it; `restore` never sends it to the model. A build that
    /// predates it skips the line.
    Notice {
        /// What it is, e.g. `refusal`; a client picks the card from it.
        kind: String,
        text: String,
        /// Structured extras for the card; untrusted text, shown as text only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
        /// How many of the latest messages this takes out of the model's history. They stay in the
        /// log and in the replay, so the user still sees what was asked.
        #[serde(default, skip_serializing_if = "is_zero_usize")]
        rollback: usize,
    },
}

/// What happened to one model call, written when it ends, whichever way. A call that never ends
/// (the app is killed mid-request) leaves nothing, which shows as a message with no `Req` after it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReqRec {
    /// When the call started, in Unix milliseconds.
    pub at: u64,
    /// What the call was for; absent for a step of the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The model ID the endpoint was asked for.
    pub model: String,
    /// The output cap the request carried; absent when the server picks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    pub outcome: ReqOutcome,
    /// Why the reply ended, when one came back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Milliseconds until the first text or reasoning arrived; absent when none did (a reply that
    /// is only tool calls, or a call that failed first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_ms: Option<u64>,
    /// Milliseconds from the start to the end of the call, retries included.
    pub total_ms: u64,
    /// Retries after the first attempt.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The HTTP status of the failure, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Why the provider refused, when it did and said why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<StopDetails>,
    /// The model that served the call, when it was not the one asked for (a provider fallback or
    /// reroute; a dated snapshot of the same model is not logged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<patchbay_llm::FallbackInfo>,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReqOutcome {
    Ok,
    Error,
    /// The user stopped it.
    Cancelled,
}

/// The entries that still count: a compaction and a rewind drop what they replace.
///
/// `Truncate { len }` keeps the first `len` messages of the history as the session holds it in
/// memory, where a compaction leaves the summary as message 0 and the messages it kept after it. So
/// each of those takes a position too: without it, a rewind after a compaction kept too many
/// messages on reload.
pub fn effective(entries: &[Entry]) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    // Where each message since the last compaction (the summary included) sits in `out`. The
    // messages a compaction kept sit in its own entry, so they share its place.
    let mut positions: Vec<usize> = Vec::new();
    for e in entries {
        match e {
            Entry::Msg { .. } => {
                positions.push(out.len());
                out.push(e.clone());
            }
            Entry::Compacted { kept, .. } => {
                positions.clear();
                positions.resize(1 + kept.len(), out.len());
                out.push(e.clone());
            }
            Entry::Notice { rollback, .. } => {
                // The messages stay in `out` for the replay, but no longer count as history.
                positions.truncate(positions.len().saturating_sub(*rollback));
                out.push(e.clone());
            }
            Entry::Truncate { len } => {
                if positions.len() > *len {
                    let at = positions[*len];
                    positions.truncate(*len);
                    match (&mut out[at], positions.iter().filter(|p| **p == at).count()) {
                        // The cut falls among the messages a compaction kept: its entry stays.
                        (Entry::Compacted { kept, .. }, n @ 1..) => {
                            kept.truncate(n - 1);
                            out.truncate(at + 1);
                        }
                        _ => out.truncate(at),
                    }
                }
            }
            _ => out.push(e.clone()),
        }
    }
    out
}

/// A fork's entries: what still counts in `entries`, cut to the first `keep` messages of the
/// in-memory history (as a rewind would cut it), or whole with `None`. Request records stay with
/// the session that made the calls.
pub fn fork_entries(entries: &[Entry], keep: Option<usize>) -> Vec<Entry> {
    let mut v: Vec<Entry> = entries.iter().filter(|e| !matches!(e, Entry::Req(_) | Entry::CacheMiss { .. })).cloned().collect();
    if let Some(len) = keep {
        v.push(Entry::Truncate { len });
    }
    effective(&v)
}

pub struct Store {
    path: PathBuf,
    file: Mutex<Option<std::fs::File>>,
    /// A store that keeps nothing.
    disabled: bool,
}

pub fn sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("agent").join("sessions")
}

/// Whether `id` is shaped like a session id this agent mints: a canonical UUID, the
/// only form `session/new` ever writes. `session/load` takes the id from the client
/// and turns it straight into a file path, so anything else — a separator, `..`, an
/// empty string — is refused before it reaches the filesystem.
pub fn valid_session_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Where a session's subagents keep their transcripts (`<agent id>.jsonl`) and `status.json`.
/// Apart from `sessions/`, so they never show up as sessions of their own.
pub fn subagents_dir(data_dir: &Path, session_id: &str) -> PathBuf {
    data_dir.join("agent").join("subagents").join(session_id)
}

impl Store {
    pub fn new(data_dir: &Path, id: &str) -> Store {
        Store { path: sessions_dir(data_dir).join(format!("{id}.jsonl")), file: Mutex::new(None), disabled: false }
    }

    /// A store in the file at `path`.
    pub fn at(path: PathBuf) -> Store {
        Store { path, file: Mutex::new(None), disabled: false }
    }

    pub fn disabled() -> Store {
        Store { path: PathBuf::new(), file: Mutex::new(None), disabled: true }
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// The file, once something has been written to it: what a summary points the model at.
    pub fn file_path(&self) -> Option<&Path> {
        (!self.disabled && self.exists()).then_some(self.path.as_path())
    }

    pub fn append(&self, entry: &Entry) {
        if self.disabled {
            return;
        }
        let mut guard = self.file.lock().unwrap();
        let mut torn = false;
        if guard.is_none() {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            *guard = private_options().create(true).read(true).append(true).open(&self.path).ok();
            torn = guard.as_mut().is_some_and(ends_mid_line);
        }
        let Some(f) = guard.as_mut() else {
            tracing::warn!("cannot write {}", self.path.display());
            return;
        };
        let Ok(mut line) = serde_json::to_string(entry) else { return };
        line.push('\n');
        if torn {
            line.insert(0, '\n');
        }
        if let Err(e) = f.write_all(line.as_bytes()) {
            tracing::warn!("cannot write {}: {e}", self.path.display());
            // Part of the line may be in the file: the next append opens it again and checks.
            *guard = None;
        }
    }

    /// Write `entries` as a new file, failing if one is already there. Unlike `append`, it
    /// reports a failed write: a fork written halfway would be a broken session.
    pub fn create_with(&self, entries: &[Entry]) -> std::io::Result<()> {
        let mut text = String::new();
        for e in entries {
            text.push_str(&serde_json::to_string(e).map_err(std::io::Error::other)?);
            text.push('\n');
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = private_options().write(true).create_new(true).open(&self.path)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    }

    /// Every entry in order; lines that no longer parse are skipped. Read as bytes: a line cut off
    /// inside a character is not UTF-8, and must not cost the lines around it.
    pub fn load(&self) -> Vec<Entry> {
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("cannot read {}: {e}", self.path.display());
                }
                return Vec::new();
            }
        };
        bytes.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok()).collect()
    }
}

/// Whether the file's last line has no newline: a write to it was cut off. When that cannot be
/// read, yes: an empty line costs nothing, a joined one loses an entry.
fn ends_mid_line(f: &mut std::fs::File) -> bool {
    let mut last = [0];
    match f.metadata() {
        Ok(m) if m.len() == 0 => false,
        _ => f.seek(SeekFrom::End(-1)).and_then(|_| f.read_exact(&mut last)).is_err() || last != *b"\n",
    }
}

/// Open options for a session file: owner-only on unix (it holds the whole conversation).
fn private_options() -> std::fs::OpenOptions {
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewind_drops_later_messages_and_their_cards() {
        let msg = |t: &str| Entry::Msg { m: Message::user(t) };
        let tool = || Entry::Tool { call: serde_json::json!({"toolCallId": "t"}) };
        let entries = vec![
            Entry::Meta { cwd: "/p".into(), model: "m".into(), mode: "default".into(), minify: None, effort: None },
            msg("one"),
            tool(),
            msg("two"),
            tool(),
            Entry::Truncate { len: 1 },
            msg("three"),
        ];
        let kept = effective(&entries);
        let texts: Vec<String> = kept
            .iter()
            .filter_map(|e| if let Entry::Msg { m } = e { Some(m.text()) } else { None })
            .collect();
        assert_eq!(texts, ["one", "three"]);
        assert_eq!(kept.iter().filter(|e| matches!(e, Entry::Tool { .. })).count(), 1);
    }

    #[test]
    fn a_rewind_after_a_compaction_counts_the_summary() {
        // In memory the history is [summary, p1, a1, p2, a2]; rewinding to p2 keeps 3 messages.
        let msg = |t: &str| Entry::Msg { m: Message::user(t) };
        let entries = vec![
            msg("old"),
            Entry::Compacted { summary: Message::user("summary"), kept: Vec::new() },
            msg("p1"),
            msg("a1"),
            msg("p2"),
            msg("a2"),
            Entry::Truncate { len: 3 },
        ];
        let restored = crate::session::restore(&entries);
        assert_eq!(restored.messages.iter().map(|m| m.text()).collect::<Vec<_>>(), ["summary", "p1", "a1"]);
    }

    #[test]
    fn a_fork_cuts_like_a_rewind_and_leaves_request_records_behind() {
        let msg = |t: &str| Entry::Msg { m: Message::user(t) };
        let entries = vec![
            Entry::Meta { cwd: "/p".into(), model: "m".into(), mode: "default".into(), minify: None, effort: None },
            msg("p1"),
            Entry::Req(req("a")),
            msg("a1"),
            msg("p2"),
            msg("a2"),
        ];
        let texts = |es: &[Entry]| crate::session::restore(es).messages.iter().map(|m| m.text()).collect::<Vec<_>>();
        let whole = fork_entries(&entries, None);
        assert_eq!(texts(&whole), ["p1", "a1", "p2", "a2"]);
        assert!(!whole.iter().any(|e| matches!(e, Entry::Req(_) | Entry::Truncate { .. })));
        assert!(matches!(whole[0], Entry::Meta { .. }));
        assert_eq!(texts(&fork_entries(&entries, Some(2))), ["p1", "a1"]);
    }

    #[test]
    fn session_ids_are_uuids_only() {
        assert!(valid_session_id("0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69"));
        // Nothing that could name a different file, or climb out of the sessions dir.
        for bad in [
            "",
            "..",
            "../secrets",
            "../../etc/passwd",
            "a/b",
            "a\\b",
            "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a69/../x",
            "0b91d1a59d5e4a2b8c3f1e2d3c4b5a69.jsonl",
            "0b91d1a59d5e-4a2b-8c3f-1e2d3c4b5a69",
            "0b91d1a5-9d5e-4a2b-8c3f-1e2d3c4b5a6x",
            "has spaces",
        ] {
            assert!(!valid_session_id(bad), "{bad:?} should not be a session id");
        }
    }

    #[test]
    fn the_last_goal_entry_wins_and_survives_a_reload() {
        use crate::goal::{Goal, GoalStatus};
        let dir = crate::test_dir::TestDir::new("store");
        let s = Store::new(&dir, "goal");
        let mut g = Goal::new("make the tests pass".into(), Some(500_000), 20);
        s.append(&Entry::Goal { goal: Some(g.clone()) });
        s.append(&Entry::Msg { m: Message::user("hi") });
        g.status = GoalStatus::Paused;
        g.reason = "reached the round cap (20)".into();
        g.rounds = 20;
        s.append(&Entry::Goal { goal: Some(g.clone()) });
        let entries = Store::new(&dir, "goal").load();
        let r = crate::session::restore(&entries);
        assert_eq!(r.goal, Some(g.clone()));
        // A goal that was running when the app stopped comes back paused.
        let mut running = g.clone();
        running.status = GoalStatus::Active;
        let r = crate::session::restore(&[Entry::Goal { goal: Some(running) }]);
        assert_eq!(r.goal.map(|g| g.status), Some(GoalStatus::Paused));
        // Clearing it leaves none.
        s.append(&Entry::Goal { goal: None });
        assert_eq!(crate::session::restore(&Store::new(&dir, "goal").load()).goal, None);
        // History shows no goal state: a client gets it from `goal_update`, not from old pages.
        assert!(crate::session::entry_updates(&Entry::Goal { goal: Some(g) }).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn appends_and_reloads() {
        let dir = crate::test_dir::TestDir::new("store");
        let s = Store::new(&dir, "abc");
        assert!(!s.exists());
        s.append(&Entry::Meta { cwd: "/p".into(), model: "m".into(), mode: "default".into(), minify: None, effort: None });
        s.append(&Entry::Msg { m: Message::user("hi") });
        let again = Store::new(&dir, "abc");
        let entries = again.load();
        assert_eq!(entries.len(), 2);
        assert!(matches!(&entries[1], Entry::Msg { m } if m.text() == "hi"));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn user(t: &str) -> Entry {
        Entry::Msg { m: Message::user(t) }
    }

    /// Add the first `len` bytes of `entry`'s line to the file, as a write that was cut off does.
    fn tear(path: &Path, entry: &Entry, len: usize) {
        let line = serde_json::to_string(entry).unwrap();
        std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(&line.as_bytes()[..len]).unwrap();
    }

    fn texts(s: &Store) -> Vec<String> {
        s.load().iter().map(|e| if let Entry::Msg { m } = e { m.text() } else { panic!("{e:?}") }).collect()
    }

    #[test]
    fn an_append_after_a_torn_line_starts_a_new_one() {
        let dir = crate::test_dir::TestDir::new("store-torn");
        let path = dir.join("s.jsonl");
        Store::at(path.clone()).append(&user("one"));
        let whole = serde_json::to_string(&user("torn")).unwrap().len();
        // Every cut, up to the last byte before the line is whole.
        for len in 1..whole {
            tear(&path, &user("torn"), len);
            Store::at(path.clone()).append(&user("next"));
            assert_eq!(texts(&Store::at(path.clone())).len(), len + 1, "cut at {len}");
        }
        assert!(texts(&Store::at(path.clone()))[1..].iter().all(|t| t == "next"));
        // A line that only lost its newline is whole, before and after the next append.
        let path = dir.join("whole.jsonl");
        Store::at(path.clone()).append(&user("one"));
        tear(&path, &user("two"), serde_json::to_string(&user("two")).unwrap().len());
        assert_eq!(texts(&Store::at(path.clone())), ["one", "two"]);
        Store::at(path.clone()).append(&user("three"));
        assert_eq!(texts(&Store::at(path.clone())), ["one", "two", "three"]);
        // Neither a new file nor one that ends well gets an empty line.
        Store::at(path.clone()).append(&user("four"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.starts_with('\n') && !text.contains("\n\n"), "{text:?}");
    }

    #[test]
    fn a_tear_inside_a_character_costs_only_its_own_line() {
        let dir = crate::test_dir::TestDir::new("store-torn-utf8");
        let path = dir.join("s.jsonl");
        Store::at(path.clone()).append(&user("one"));
        let line = serde_json::to_string(&user("caf\u{e9}")).unwrap();
        tear(&path, &user("caf\u{e9}"), line.find('\u{e9}').unwrap() + 1);
        assert!(std::fs::read_to_string(&path).is_err(), "the tear must leave invalid UTF-8");
        assert_eq!(texts(&Store::at(path.clone())), ["one"]);
        Store::at(path.clone()).append(&user("two"));
        assert_eq!(texts(&Store::at(path.clone())), ["one", "two"]);
    }

    #[test]
    fn an_append_after_a_failed_write_opens_the_file_again() {
        let dir = crate::test_dir::TestDir::new("store-failed-write");
        let path = dir.join("s.jsonl");
        let s = Store::at(path.clone());
        s.append(&user("one"));
        // A handle that cannot write, and the part of a line that a failed write leaves.
        *s.file.lock().unwrap() = Some(std::fs::File::open(&path).unwrap());
        s.append(&user("lost"));
        tear(&path, &user("lost"), 20);
        s.append(&user("two"));
        assert_eq!(texts(&s), ["one", "two"]);
    }

    fn req(error: &str) -> ReqRec {
        ReqRec {
            at: 1,
            kind: None,
            model: "claude-fable-5-1".into(),
            max_tokens: Some(64000),
            outcome: ReqOutcome::Error,
            stop: None,
            usage: None,
            first_ms: None,
            total_ms: 180_000,
            retries: 0,
            error: Some(error.into()),
            status: None,
            stop_details: None,
            served_model: None,
            fallback: None,
        }
    }

    #[test]
    fn a_notice_rolls_back_the_model_history_but_stays_in_the_replay() {
        let msg = |t: &str| Entry::Msg { m: Message::user(t) };
        let notice = |rollback| Entry::Notice { kind: "refusal".into(), text: "no".into(), details: None, rollback };
        let entries = vec![msg("a"), notice(1), msg("b"), notice(1), msg("c")];
        let r = crate::session::restore(&entries);
        assert_eq!(r.messages.iter().map(|m| m.text()).collect::<Vec<_>>(), ["c"]);
        let shown: Vec<_> = effective(&entries).iter().flat_map(crate::session::entry_updates).map(|u| u["sessionUpdate"].as_str().unwrap().to_owned()).collect();
        assert_eq!(shown, ["user_message_chunk", "notice", "user_message_chunk", "notice", "user_message_chunk"]);
        // A rewind to 0 after the rollbacks still counts only the live message.
        let mut e = entries.clone();
        e.push(Entry::Truncate { len: 0 });
        assert!(crate::session::restore(&e).messages.is_empty());
    }

    #[test]
    fn lines_without_the_new_fields_still_load() {
        let old = r#"{"t":"req","at":1,"model":"m","outcome":"ok","stop":"refusal","total_ms":5}"#;
        assert!(matches!(serde_json::from_str::<Entry>(old).unwrap(), Entry::Req(r) if r.stop_details.is_none()));
        let n = r#"{"t":"notice","kind":"x","text":"y"}"#;
        assert!(matches!(serde_json::from_str::<Entry>(n).unwrap(), Entry::Notice { rollback: 0, details: None, .. }));
    }

    #[test]
    fn a_request_record_round_trips_and_stays_compact() {
        let mut rec = req("no data for 180s");
        rec.outcome = ReqOutcome::Ok;
        rec.error = None;
        rec.stop = Some(StopReason::MaxTokens);
        rec.usage = Some(Usage { input: 5, output: 7, ..Default::default() });
        rec.first_ms = Some(900);
        let line = serde_json::to_string(&Entry::Req(rec.clone())).unwrap();
        assert!(line.contains(r#""t":"req""#) && line.contains(r#""stop":"max_tokens""#), "{line}");
        // Unset fields stay out of the line.
        assert!(!line.contains("kind") && !line.contains("retries") && !line.contains("error"), "{line}");
        let back: Entry = serde_json::from_str(&line).unwrap();
        assert!(matches!(back, Entry::Req(r) if r == rec));
    }

    #[test]
    fn a_build_without_request_records_skips_their_lines() {
        // What an older build's `Entry` does with a `req` line: it fails to parse and `load` drops it.
        #[derive(Deserialize)]
        #[serde(tag = "t", rename_all = "snake_case")]
        #[allow(dead_code)]
        enum Old {
            Msg { m: Message },
        }
        let line = serde_json::to_string(&Entry::Req(req("boom"))).unwrap();
        assert!(serde_json::from_str::<Old>(&line).is_err());
    }

    #[test]
    fn request_records_never_reach_the_conversation_and_follow_a_rewind() {
        let msg = |t: &str| Entry::Msg { m: Message::user(t) };
        let entries = vec![
            msg("one"),
            Entry::Req(req("a")),
            msg("two"),
            Entry::Req(req("b")),
            Entry::Truncate { len: 1 },
            msg("three"),
        ];
        let kept = effective(&entries);
        assert_eq!(kept.iter().filter(|e| matches!(e, Entry::Req(_))).count(), 1, "the rewound call's record goes with it");
        let restored = crate::session::restore(&entries);
        assert_eq!(restored.messages.iter().map(|m| m.text()).collect::<Vec<_>>(), ["one", "three"]);
    }
}

#[cfg(all(test, unix))]
mod perm_tests {
    use super::*;

    #[test]
    fn the_session_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_dir::TestDir::new("store-mode");
        let st = Store::at(dir.join("s.jsonl"));
        st.append(&Entry::Truncate { len: 0 });
        assert_eq!(std::fs::metadata(&dir.join("s.jsonl")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
