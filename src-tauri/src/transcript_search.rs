//! Search across every Code session's saved transcript (pb-20261203-03).
//!
//! The transcript is one JSON cell per session (`code_sessions.transcript_json`, up to 4 MiB),
//! so scanning them per keystroke would read every byte of every session. Instead the text a
//! reader sees (messages, thoughts, notices, tool titles and output) is kept in an FTS5 table
//! (`code_fts`), built and refreshed in the background: one session at a time, parsing outside the
//! database lock, so neither the UI nor a search waits on it. A session is stale when its saved
//! transcript was written (a trigger counts writes in `transcript_rev`) since it was indexed; that
//! catches every writer (the window's save, a handoff, mesh sync), none of which needs to know the
//! index exists. Coverage is bounded: the start of each message (32 KiB), of each tool output (4 KiB),
//! and 1 MiB per session.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::db::Db;

/// Most text kept per session, in bytes.
const TEXT_MAX: usize = 1024 * 1024;
/// Most of one message kept, in bytes: a pasted log must not use up the session's room (or end the
/// indexing of everything after it). What is searchable is the start of each message.
const ENTRY_MAX: usize = 32 * 1024;
/// Most of one tool call's output kept, in bytes: the start of a long log is what a search is for.
const OUTPUT_MAX: usize = 4 * 1024;
/// Sessions indexed per round before the indexer yields; each is a short lock, not one long one.
const ROUND: usize = 8;
/// Pause between sessions (so a backfill leaves the CPU and the database to everything else) and
/// between rounds once nothing is stale.
const BETWEEN: Duration = Duration::from_millis(15);
const IDLE: Duration = Duration::from_secs(5);

/// The text of a saved transcript as `lib/findInSession.ts` `entryText` reads it, one entry per
/// line: what is searched is what the transcript shows.
pub fn search_text(json: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return String::new();
    };
    let mut out = String::new();
    for part in [v.get("earlier"), Some(&v)].into_iter().flatten() {
        let calls = part.get("toolCalls");
        for e in part.get("entries").and_then(Value::as_array).into_iter().flatten() {
            let text = match e.get("kind").and_then(Value::as_str) {
                Some("user" | "agent" | "thought" | "error" | "info" | "harness" | "unrecognized") => {
                    e.get("text").and_then(Value::as_str).map(str::to_owned)
                }
                Some("tool") => e.get("id").and_then(Value::as_str).and_then(|id| calls?.get(id)).map(tool_text),
                _ => None,
            };
            if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
                let t = cut(&t, ENTRY_MAX);
                if out.len() + t.len() + 1 > TEXT_MAX {
                    return out;
                }
                out.push_str(t);
                out.push('\n');
            }
        }
    }
    out
}

/// `s` cut to at most `max` bytes, on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn tool_text(tc: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(t) = tc.get("title").and_then(Value::as_str) {
        parts.push(t);
    }
    for c in tc.get("content").and_then(Value::as_array).into_iter().flatten() {
        match c.get("type").and_then(Value::as_str) {
            Some("content") => {
                if let Some(t) = c.pointer("/content/text").and_then(Value::as_str) {
                    parts.push(t);
                }
            }
            Some("diff") => {
                parts.extend(c.get("path").and_then(Value::as_str));
                parts.extend(c.get("newText").and_then(Value::as_str));
            }
            _ => {}
        }
    }
    parts.extend(tc.get("terminalOutput").and_then(Value::as_str));
    let mut s = String::new();
    for p in parts {
        let room = OUTPUT_MAX.saturating_sub(s.len());
        if room == 0 {
            break;
        }
        s.push_str(cut(p, room));
        s.push('\n');
    }
    s
}

/// Index one stale session. False when nothing was stale.
pub fn index_next(db: &Db) -> anyhow::Result<bool> {
    let Some(stale) = db.stale_code_search(1)?.into_iter().next() else {
        return Ok(false);
    };
    let Some((rev, json)) = db.code_transcript_rev(&stale.id)? else {
        return Ok(true);
    };
    // Outside the database lock: a 4 MiB parse must not hold up a search or a save. The entry carries the
    // revision of the text it was made from, so a write made meanwhile leaves it stale, to be done again.
    let text = search_text(&json);
    db.put_code_search(&stale.id, rev, &text)?;
    Ok(true)
}

/// The background indexer: every stale session in turn, then a poll for the next change.
pub fn spawn(db: Arc<Db>) {
    crate::api::spawn(async move {
        loop {
            let d = db.clone();
            let mut worked = 0;
            for _ in 0..ROUND {
                match tokio::task::spawn_blocking({
                    let d = d.clone();
                    move || index_next(&d)
                })
                .await
                {
                    Ok(Ok(true)) => worked += 1,
                    Ok(Ok(false)) => break,
                    Ok(Err(e)) => {
                        tracing::warn!("transcript search index: {e:#}");
                        break;
                    }
                    Err(_) => break,
                }
                tokio::time::sleep(BETWEEN).await;
            }
            if worked < ROUND {
                tokio::time::sleep(IDLE).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn transcript() -> String {
        json!({
            "v": 1,
            "earlier": { "entries": [{ "kind": "user", "text": "older question about lifetimes" }], "toolCalls": {} },
            "entries": [
                { "kind": "user", "text": "fix the borrow checker error" },
                { "kind": "agent", "text": "Looking at the Cargo manifest" },
                { "kind": "thought", "text": "hmm" },
                { "kind": "tool", "id": "t1" },
                { "kind": "image", "data": "AAAA", "mimeType": "image/png" },
                { "kind": "cancelled" },
                { "kind": "error", "text": "rate limited" }
            ],
            "toolCalls": {
                "t1": {
                    "toolCallId": "t1",
                    "title": "Read src/main.rs",
                    "content": [
                        { "type": "content", "content": { "type": "text", "text": "fn main() { needle_in_output }" } },
                        { "type": "diff", "path": "src/lib.rs", "oldText": null, "newText": "pub fn added() {}" }
                    ],
                    "terminalOutput": "build ok"
                }
            }
        })
        .to_string()
    }

    #[test]
    fn extracts_what_the_transcript_shows() {
        let t = search_text(&transcript());
        for want in ["older question about lifetimes", "borrow checker", "Cargo manifest", "hmm", "rate limited", "Read src/main.rs", "needle_in_output", "src/lib.rs", "pub fn added", "build ok"] {
            assert!(t.contains(want), "{want}: {t}");
        }
        assert!(!t.contains("AAAA") && !t.contains("image/png"), "an image's bytes are not text: {t}");
        assert_eq!(search_text("not json"), "");
        assert_eq!(search_text("{}"), "");
    }

    fn db() -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pb-tsearch-{}", crate::db::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("db.sqlite")).unwrap(), dir)
    }

    fn session(db: &Db, title: &str, entries: Value) -> String {
        let s = db.create_code_session("/work", None, "grok", "default").unwrap();
        db.set_code_session_title(&s.id, title, true).unwrap();
        db.set_code_transcript(&s.id, &json!({ "v": 1, "entries": entries, "toolCalls": {} }).to_string()).unwrap();
        s.id
    }

    fn catch_up(db: &Db) {
        while index_next(db).unwrap() {}
    }

    #[test]
    fn indexes_in_the_background_and_finds_one_hit_per_session() {
        let (db, dir) = db();
        let a = session(&db, "Borrow work", json!([{ "kind": "user", "text": "why does the borrow checker reject this" }, { "kind": "agent", "text": "the borrow checker sees two mutable borrows; borrow once" }]));
        let b = session(&db, "Other", json!([{ "kind": "user", "text": "unrelated" }]));
        let before = db.search_code_sessions("borrow", 10).unwrap();
        assert!(before.hits.is_empty(), "nothing is indexed yet");
        assert_eq!(before.pending, 2, "the search says the indexer has not caught up");
        catch_up(&db);
        let after = db.search_code_sessions("borrow", 10).unwrap();
        assert_eq!(after.pending, 0);
        assert_eq!(after.hits.len(), 1, "one hit per session, however many matches: {:?}", after.hits);
        assert_eq!(after.hits[0].session_id, a);
        assert_eq!(after.hits[0].title, "Borrow work");
        assert!(after.hits[0].snippet.contains('\u{1}') && after.hits[0].snippet.contains('\u{2}'), "{:?}", after.hits[0].snippet);
        // A prefix, several words, and what must find nothing.
        assert_eq!(db.search_code_sessions("borr", 10).unwrap().hits.len(), 1);
        assert_eq!(db.search_code_sessions("mutable borrows", 10).unwrap().hits.len(), 1);
        assert!(db.search_code_sessions("", 10).unwrap().hits.is_empty());
        assert!(db.search_code_sessions("\"\"", 10).unwrap().hits.is_empty());
        assert!(db.search_code_sessions("zzzqqq", 10).unwrap().hits.is_empty());
        assert_eq!(db.search_code_sessions("unrelated", 10).unwrap().hits[0].session_id, b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn any_writer_makes_a_session_stale_and_a_delete_drops_it() {
        let (db, dir) = db();
        let a = session(&db, "A", json!([{ "kind": "agent", "text": "first version mentions alpha" }]));
        catch_up(&db);
        assert_eq!(db.search_code_sessions("alpha", 10).unwrap().hits.len(), 1);
        // Mesh sync and handoff write the column without going through `set_code_transcript`.
        db.with_conn(|c| {
            c.execute(
                "UPDATE code_sessions SET transcript_json = ?2 WHERE id = ?1",
                rusqlite::params![a, json!({ "entries": [{ "kind": "agent", "text": "second version mentions omega" }] }).to_string()],
            )
        })
        .unwrap();
        assert_eq!(db.search_code_sessions("omega", 10).unwrap().pending, 1, "a changed transcript is noticed");
        // A rewrite to text of exactly the same size, with nothing else touched, is noticed too.
        db.with_conn(|c| {
            c.execute(
                "UPDATE code_sessions SET transcript_json = replace(transcript_json, 'omega', 'sigma') WHERE id = ?1",
                rusqlite::params![a],
            )
        })
        .unwrap();
        catch_up(&db);
        assert_eq!(db.search_code_sessions("sigma", 10).unwrap().hits.len(), 1);
        assert!(db.search_code_sessions("omega", 10).unwrap().hits.is_empty(), "the rewrite replaced the text");
        assert!(db.search_code_sessions("alpha", 10).unwrap().hits.is_empty(), "the old text is gone, not kept beside the new");
        // Deleting the session removes its index entry and its FTS row.
        db.delete_code_session(&a).unwrap();
        assert!(db.search_code_sessions("sigma", 10).unwrap().hits.is_empty());
        let rows: i64 = db.with_conn(|c| c.query_row("SELECT (SELECT count(*) FROM code_fts) + (SELECT count(*) FROM code_search_index)", [], |r| r.get(0))).unwrap();
        assert_eq!(rows, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_without_a_transcript_is_never_pending_and_results_are_capped_newest_first() {
        let (db, dir) = db();
        let none = db.create_code_session("/work", None, "grok", "default").unwrap();
        let ids: Vec<String> = (0..5).map(|i| session(&db, &format!("S{i}"), json!([{ "kind": "user", "text": "common words here" }]))).collect();
        db.with_conn(|c| {
            for (i, id) in ids.iter().enumerate() {
                c.execute("UPDATE code_sessions SET updated_at = ?2 WHERE id = ?1", rusqlite::params![id, 1000 + i as i64]).unwrap();
            }
            Ok::<_, anyhow::Error>(())
        })
        .unwrap();
        catch_up(&db);
        let r = db.search_code_sessions("common", 3).unwrap();
        assert_eq!(r.pending, 0, "{}", none.id);
        assert_eq!(r.hits.iter().map(|h| h.session_id.clone()).collect::<Vec<_>>(), vec![ids[4].clone(), ids[3].clone(), ids[2].clone()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_snippet_is_cut_around_the_match_and_a_word_found_very_often_is_still_fast() {
        let (db, dir) = db();
        let filler = "pad ".repeat(60);
        session(&db, "Cut", json!([{ "kind": "agent", "text": format!("{filler}the Needle sits here, and the needle again {filler}") }]));
        // A word found 60 000 times in one transcript: FTS5's own snippet() takes seconds per row at that size.
        session(&db, "Heavy", json!([{ "kind": "agent", "text": "flood ".repeat(60_000) }]));
        catch_up(&db);
        let r = db.search_code_sessions("needle", 10).unwrap();
        let snip = &r.hits[0].snippet;
        assert!(snip.starts_with('…'), "starts mid-text: {snip}");
        assert!(snip.contains("the \u{1}Needle\u{2} sits here") && snip.contains("the \u{1}needle\u{2} again"), "{snip}");
        assert!(snip.chars().count() < 160, "a window, not the transcript: {}", snip.chars().count());
        let t = std::time::Instant::now();
        let r = db.search_code_sessions("flood", 10).unwrap();
        assert_eq!(r.hits.len(), 1);
        assert!(r.hits[0].snippet.contains("\u{1}flood\u{2}"));
        assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
        // Several words: each is marked where it shows in the window.
        let r = db.search_code_sessions("sits needle", 10).unwrap();
        assert!(r.hits[0].snippet.contains("\u{1}sits\u{2}"), "{}", r.hits[0].snippet);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_huge_message_does_not_end_the_indexing_of_the_rest() {
        let big = "z".repeat(3 * ENTRY_MAX);
        let j = json!({ "entries": [
            { "kind": "user", "text": "before the paste" },
            { "kind": "user", "text": big },
            { "kind": "agent", "text": "after the paste" }
        ] })
        .to_string();
        let t = search_text(&j);
        assert!(t.contains("before the paste") && t.contains("after the paste"), "later messages are kept");
        assert!(t.len() < 2 * ENTRY_MAX, "the paste was cut to its start: {}", t.len());
    }

    #[test]
    fn caps_a_tool_output_and_the_session() {
        let big = "x".repeat(OUTPUT_MAX * 3);
        let j = json!({ "entries": [{ "kind": "tool", "id": "a" }], "toolCalls": { "a": { "title": "t", "terminalOutput": big } } }).to_string();
        assert!(search_text(&j).len() <= OUTPUT_MAX + 4, "one output is capped");
        let many: Vec<Value> = (0..2000).map(|i| json!({ "kind": "agent", "text": format!("{i} {}", "y".repeat(1000)) })).collect();
        let t = search_text(&json!({ "entries": many }).to_string());
        assert!(t.len() <= TEXT_MAX, "the session text is capped: {}", t.len());
        assert!(t.starts_with("0 y"), "the start is kept");
        // A multi-byte character is never cut in half.
        let j = json!({ "entries": [{ "kind": "tool", "id": "a" }], "toolCalls": { "a": { "terminalOutput": "é".repeat(OUTPUT_MAX) } } }).to_string();
        assert!(search_text(&j).chars().all(|c| c == 'é' || c == '\n'));
    }
}

