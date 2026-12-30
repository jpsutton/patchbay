//! Agent messages held for a session at its usage limit, until the limit resets (`usage_reset.rs`).
//!
//! The rows live on the target's host only and are never synced (`held_messages` is not in
//! `mesh::sync::TABLES`): exactly one computer may deliver a message. A row goes
//! `held -> delivering -> delivered`, or ends `dropped` or `cancelled`. Its id is the prompt id, and it
//! becomes `delivered` on the `UserPrompt` event with that id, which the agent loop emits BEFORE it sends
//! the prompt: a row still `delivering` after a crash was never sent, so [`recover`] holds it again.
//! The text is cleared as soon as a row ends.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::db::Db;

/// Waiting messages one session may have, and one sender may have waiting there.
pub(crate) const MAX_PER_TARGET: i64 = 20;
pub(crate) const MAX_PER_PAIR: i64 = 5;
/// Turns of one message that may end on a limit and be held again.
pub(crate) const MAX_REHOLDS: i64 = 3;
/// Failed releases before a message is dropped.
pub(crate) const MAX_ATTEMPTS: i64 = 5;
/// A message expires this long after the reset it was accepted for.
pub(crate) const EXPIRES_AFTER_MS: i64 = 24 * 60 * 60 * 1000;
/// Rows that ended are kept this long.
const KEEP_ENDED_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Seconds between two starts on one account.
pub(crate) const SPACING_SECS: i64 = 60;

/// A message to hold. `notice_title` marks one of Patchbay's own notices about its source session, with
/// that session's title: the session may be archived or gone by the time the notice is delivered.
pub(crate) struct New<'a> {
    pub id: &'a str,
    pub target: &'a str,
    pub source_node: &'a str,
    pub source: &'a str,
    pub body: &'a str,
    pub notice_title: Option<&'a str>,
}

/// A held message. No `Debug`: the text must not reach a log.
pub(crate) struct Held {
    pub id: String,
    pub target: String,
    pub source_node: String,
    pub source: String,
    pub body: String,
    pub notice_title: Option<String>,
    pub held_at: i64,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Hold {
    Held,
    /// The same text from the same sender already waits, under this id.
    Duplicate(String),
    /// Not held: this many already wait for the session, or (`pair`) from this sender.
    Full { pair: bool },
    /// Held too often already, or the new reset is past its expiry.
    Spent,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Cancel {
    Cancelled,
    Delivering,
    Delivered,
    /// No such message from this sender: said the same whether another sender has one or not.
    Unknown,
}

const COLUMNS: &str = "id, target_session_id, source_node, source_session_id, body, notice_title, held_at";

fn read(r: &Row) -> rusqlite::Result<Held> {
    Ok(Held {
        id: r.get(0)?,
        target: r.get(1)?,
        source_node: r.get(2)?,
        source: r.get(3)?,
        body: r.get(4)?,
        notice_title: r.get(5)?,
        held_at: r.get(6)?,
    })
}

/// The id of the same message already waiting (or just being delivered).
fn find_duplicate(c: &Connection, node: &str, source: &str, target: &str, body: &str) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT id FROM held_messages WHERE target_session_id = ?1 AND state IN ('held', 'delivering')
           AND source_node = ?2 AND source_session_id = ?3 AND body = ?4",
        [target, node, source, body],
        |r| r.get(0),
    )
    .optional()
}

/// Why `m` can't join the messages waiting for its target, if it can't.
fn refused(c: &Connection, m: &New) -> rusqlite::Result<Option<Hold>> {
    if let Some(id) = find_duplicate(c, m.source_node, m.source, m.target, m.body)? {
        return Ok(Some(Hold::Duplicate(id)));
    }
    let (all, pair): (i64, i64) = c.query_row(
        "SELECT count(*), coalesce(sum(source_node = ?2 AND source_session_id = ?3), 0) FROM held_messages
         WHERE target_session_id = ?1 AND state IN ('held', 'delivering')",
        [m.target, m.source_node, m.source],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(if pair >= MAX_PER_PAIR {
        Some(Hold::Full { pair: true })
    } else if all >= MAX_PER_TARGET {
        Some(Hold::Full { pair: false })
    } else {
        None
    })
}

fn insert(c: &Connection, m: &New, reset_ms: i64, now_ms: i64, reholds: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO held_messages (id, target_session_id, source_node, source_session_id, body, notice_title,
                                    held_at, expires_at, reholds, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'held')",
        params![m.id, m.target, m.source_node, m.source, m.body, m.notice_title, now_ms, reset_ms.saturating_add(EXPIRES_AFTER_MS), reholds],
    )?;
    Ok(())
}

pub(crate) fn duplicate(db: &Db, node: &str, source: &str, target: &str, body: &str) -> Result<Option<String>> {
    Ok(db.with_conn(|c| find_duplicate(c, node, source, target, body))?)
}

/// Hold a new message until `reset_ms`.
pub(crate) fn hold(db: &Db, m: &New, reset_ms: i64, now_ms: i64) -> Result<Hold> {
    db.with_conn(|c| {
        let tx = c.transaction()?;
        if let Some(no) = refused(&tx, m)? {
            return Ok(no);
        }
        insert(&tx, m, reset_ms, now_ms, 0)?;
        tx.commit()?;
        Ok(Hold::Held)
    })
}

/// Hold a delivered message whose turn ended on a limit again, under the same id. A message held before
/// keeps its place and its expiry. An id is only a prompt id, which a client may choose: a row for another
/// session or from another sender is left alone.
pub(crate) fn hold_again(db: &Db, m: &New, reset_ms: i64, now_ms: i64) -> Result<Hold> {
    db.with_conn(|c| {
        let tx = c.transaction()?;
        let before: Option<(String, i64, i64, bool)> = tx
            .query_row(
                "SELECT state, reholds, expires_at, target_session_id = ?2 AND source_node = ?3 AND source_session_id = ?4
                 FROM held_messages WHERE id = ?1",
                [m.id, m.target, m.source_node, m.source],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if before.as_ref().is_some_and(|(state, reholds, expires, same)| !same || state != "delivered" || *reholds >= MAX_REHOLDS || reset_ms >= *expires) {
            return Ok(Hold::Spent);
        }
        if let Some(no) = refused(&tx, m)? {
            return Ok(no);
        }
        if before.is_some() {
            tx.execute(
                "UPDATE held_messages SET state = 'held', body = ?2, notice_title = ?6, attempts = 0, reholds = reholds + 1, reason = NULL, ended_at = NULL
                 WHERE id = ?1 AND target_session_id = ?3 AND source_node = ?4 AND source_session_id = ?5",
                params![m.id, m.body, m.target, m.source_node, m.source, m.notice_title],
            )?;
        } else {
            insert(&tx, m, reset_ms, now_ms, 1)?;
        }
        tx.commit()?;
        Ok(Hold::Held)
    })
}

/// Whether a message was held under this id before.
pub(crate) fn known(db: &Db, id: &str) -> Result<bool> {
    Ok(db.with_conn(|c| c.query_row("SELECT 1 FROM held_messages WHERE id = ?1", [id], |_| Ok(())).optional())?.is_some())
}

/// Every waiting message as (id, target), oldest first. A target with one on its way is left out.
pub(crate) fn waiting(db: &Db) -> Result<Vec<(String, String)>> {
    Ok(db.with_conn(|c| {
        c.prepare(
            "SELECT id, target_session_id FROM held_messages h WHERE state = 'held' AND NOT EXISTS
               (SELECT 1 FROM held_messages d WHERE d.target_session_id = h.target_session_id AND d.state = 'delivering')
             ORDER BY held_at, rowid",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()
    })?)
}

fn claim_where(db: &Db, filter: &str, value: &dyn rusqlite::ToSql) -> Result<Vec<Held>> {
    Ok(db.with_conn(|c| {
        let mut rows: Vec<Held> = c
            .prepare(&format!("UPDATE held_messages SET state = 'delivering' WHERE state = 'held' AND {filter} RETURNING {COLUMNS}"))?
            .query_map([value], read)?
            .collect::<rusqlite::Result<_>>()?;
        rows.sort_by_key(|r| r.held_at);
        Ok::<_, rusqlite::Error>(rows)
    })?)
}

/// Take one message to deliver it; `None` when it was cancelled or taken meanwhile.
pub(crate) fn claim(db: &Db, id: &str) -> Result<Option<Held>> {
    Ok(claim_where(db, "id = ?1", &id)?.pop())
}

/// Take every message waiting for a session, to drop them. Taken, not ended: after a crash before the
/// senders were told they wait again, and the next tick finds the session gone.
pub(crate) fn claim_for(db: &Db, target: &str) -> Result<Vec<Held>> {
    claim_where(db, "target_session_id = ?1", &target)
}

pub(crate) fn claim_expired(db: &Db, now_ms: i64) -> Result<Vec<Held>> {
    claim_where(db, "expires_at <= ?1", &now_ms)
}

/// The message `id` on its way to `target`, if there is one.
pub(crate) fn on_its_way(db: &Db, id: &str, target: &str) -> Result<Option<Held>> {
    Ok(db.with_conn(|c| {
        c.query_row(
            &format!("SELECT {COLUMNS} FROM held_messages WHERE id = ?1 AND target_session_id = ?2 AND state = 'delivering'"),
            [id, target],
            read,
        )
        .optional()
    })?)
}

/// Put a taken message back. `failed` counts against it; returns its failed releases so far.
pub(crate) fn put_back(db: &Db, id: &str, failed: bool) -> Result<i64> {
    Ok(db.with_conn(|c| {
        c.query_row(
            "UPDATE held_messages SET state = 'held', attempts = attempts + ?2 WHERE id = ?1 AND state = 'delivering' RETURNING attempts",
            params![id, failed],
            |r| r.get(0),
        )
        .optional()
    })?
    .unwrap_or(0))
}

/// The prompt with this id reached (or is about to be sent to) the agent of `target`. A prompt id can
/// come from another client, so the row must also be that session's and from that sender (`origin`).
pub(crate) fn delivered(db: &Db, id: &str, target: &str, origin: &str) -> Result<bool> {
    Ok(db.with_conn(|c| {
        c.execute(
            "UPDATE held_messages SET state = 'delivered', body = '', notice_title = NULL, ended_at = ?4
             WHERE id = ?1 AND state = 'delivering' AND target_session_id = ?2
               AND ?3 = 'agent:' || source_node || ':' || source_session_id",
            params![id, target, origin, crate::db::now_ms()],
        )
    })? > 0)
}

/// The agent of `target` read a queued message as a tool step instead of getting it as a prompt.
pub(crate) fn accepted(db: &Db, id: &str, target: &str) -> Result<()> {
    db.with_conn(|c| {
        c.execute(
            "UPDATE held_messages SET state = 'delivered', body = '', notice_title = NULL, ended_at = ?3
             WHERE id = ?1 AND state = 'delivering' AND target_session_id = ?2",
            params![id, target, crate::db::now_ms()],
        )
    })?;
    Ok(())
}

/// End a taken message without delivering it. The same text sent again is then a new message.
pub(crate) fn dropped(db: &Db, id: &str, reason: &str, now_ms: i64) -> Result<()> {
    let ended = db.with_conn(|c| {
        c.execute(
            "UPDATE held_messages SET state = 'dropped', body = '', notice_title = NULL, reason = ?2, ended_at = ?3
             WHERE id = ?1 AND state = 'delivering'",
            params![id, reason, now_ms],
        )
    })?;
    if ended > 0 {
        crate::agent_messaging::forget_delivery(id);
    }
    Ok(())
}

/// Cancel a message still waiting. `node` is the computer that asked, as the mesh knows it. The same text
/// sent again is then a new message.
pub(crate) fn cancel(db: &Db, id: &str, target: &str, node: &str, source: &str, now_ms: i64) -> Result<Cancel> {
    let answer = db.with_conn(|c| {
        let tx = c.transaction()?;
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM held_messages WHERE id = ?1 AND target_session_id = ?2 AND source_node = ?3 AND source_session_id = ?4",
                [id, target, node, source],
                |r| r.get(0),
            )
            .optional()?;
        let answer = match state.as_deref() {
            Some("held") => {
                tx.execute(
                    "UPDATE held_messages SET state = 'cancelled', body = '', notice_title = NULL, ended_at = ?2 WHERE id = ?1",
                    params![id, now_ms],
                )?;
                Cancel::Cancelled
            }
            Some("cancelled") => Cancel::Cancelled,
            Some("delivering") => Cancel::Delivering,
            Some("delivered") => Cancel::Delivered,
            _ => Cancel::Unknown,
        };
        tx.commit()?;
        Ok::<_, rusqlite::Error>(answer)
    })?;
    if answer == Cancel::Cancelled {
        crate::agent_messaging::forget_delivery(id);
    }
    Ok(answer)
}

/// At startup nothing is on its way: what a crash left half done waits again.
pub(crate) fn recover(db: &Db) -> Result<()> {
    db.with_conn(|c| c.execute("UPDATE held_messages SET state = 'held' WHERE state = 'delivering'", []))?;
    Ok(())
}

pub(crate) fn prune(db: &Db, now_ms: i64) -> Result<()> {
    db.with_conn(|c| c.execute("DELETE FROM held_messages WHERE ended_at < ?1", [now_ms - KEEP_ENDED_MS]))?;
    Ok(())
}

/// When each account may start its next session, and when a message whose release failed is tried
/// again. In memory: a restart only loses a wait of minutes.
#[derive(Default)]
pub(crate) struct Slots {
    next: Mutex<HashMap<String, i64>>,
    retry: Mutex<HashMap<String, i64>>,
}

impl Slots {
    /// At most one of `due` (account key, item; the first of a key goes first) per account, and none
    /// within [`SPACING_SECS`] of that account's last. A queue that just formed starts `offset` seconds
    /// later, so several computers on one account don't all start at once.
    pub fn pick<T>(&self, due: Vec<(String, T)>, offset: i64, now: i64) -> Vec<T> {
        let mut next = self.next.lock().unwrap();
        next.retain(|key, at| *at > now || due.iter().any(|(k, _)| k == key));
        let mut picked = Vec::new();
        for (key, item) in due {
            let at = next.entry(key).or_insert(now + offset);
            // A clock set back must not stretch the wait.
            *at = (*at).min(now + SPACING_SECS);
            if now >= *at {
                *at = now + SPACING_SECS;
                picked.push(item);
            }
        }
        picked
    }

    /// A release failed for the `attempts`th time: wait longer each time.
    pub fn back_off(&self, id: &str, attempts: i64, now: i64) {
        let wait = match attempts {
            ..=1 => 60,
            2 => 5 * 60,
            3 => 15 * 60,
            _ => 30 * 60,
        };
        self.retry.lock().unwrap().insert(id.to_owned(), now + wait);
    }

    pub fn may_try(&self, id: &str, now: i64) -> bool {
        self.retry.lock().unwrap().get(id).is_none_or(|at| *at <= now)
    }

    /// Forget the messages that no longer wait.
    pub fn keep(&self, waiting: &[(String, String)]) {
        self.retry.lock().unwrap().retain(|id, _| waiting.iter().any(|(w, _)| w == id));
    }
}

/// 0-59 seconds, the same every time for one computer.
pub(crate) fn start_offset(node_id: &str) -> i64 {
    node_id.bytes().fold(0i64, |h, b| (h * 31 + i64::from(b)) % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    fn db(tag: &str) -> (crate::test_support::TestDir, Db) {
        let dir = crate::test_support::TestDir::new("pb-held", tag);
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        (dir, db)
    }

    fn msg<'a>(id: &'a str, source: &'a str, body: &'a str) -> New<'a> {
        New { id, target: "tgt", source_node: "node-a", source, body, notice_title: None }
    }

    /// (state, body, reholds, expires_at)
    fn row(db: &Db, id: &str) -> (String, String, i64, i64) {
        db.with_conn(|c| {
            c.query_row("SELECT state, body, reholds, expires_at FROM held_messages WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
        })
        .unwrap()
    }

    #[test]
    fn caps_per_sender_and_per_session_and_duplicates() {
        let (_dir, db) = db("caps");
        for i in 0..MAX_PER_PAIR {
            assert_eq!(hold(&db, &msg(&format!("a{i}"), "s0", &format!("t{i}")), HOUR, i).unwrap(), Hold::Held);
        }
        assert_eq!(hold(&db, &msg("again", "s0", "t3"), HOUR, 9).unwrap(), Hold::Duplicate("a3".into()));
        assert_eq!(hold(&db, &msg("over", "s0", "new"), HOUR, 9).unwrap(), Hold::Full { pair: true });
        // The same session id on another computer is another sender, and so is its text.
        assert_eq!(hold(&db, &New { source_node: "node-b", ..msg("b", "s0", "t3") }, HOUR, 9).unwrap(), Hold::Held);
        for i in MAX_PER_PAIR + 1..MAX_PER_TARGET {
            assert_eq!(hold(&db, &msg(&format!("m{i}"), &format!("s{i}"), "x"), HOUR, i).unwrap(), Hold::Held);
        }
        assert_eq!(hold(&db, &msg("last", "fresh", "x"), HOUR, 99).unwrap(), Hold::Full { pair: false });
        // Another session has its own room, and a place given up can be taken.
        assert_eq!(hold(&db, &New { target: "other", ..msg("o", "fresh", "x") }, HOUR, 99).unwrap(), Hold::Held);
        assert_eq!(cancel(&db, "a0", "tgt", "node-a", "s0", 99).unwrap(), Cancel::Cancelled);
        assert_eq!(hold(&db, &msg("last", "fresh", "x"), HOUR, 99).unwrap(), Hold::Held);
    }

    #[test]
    fn a_message_expires_a_day_after_its_reset_and_ended_rows_go_after_a_week() {
        let (_dir, db) = db("expiry");
        hold(&db, &msg("m", "s", "secret"), HOUR, 0).unwrap();
        assert!(claim_expired(&db, HOUR + EXPIRES_AFTER_MS - 1).unwrap().is_empty());
        let gone = claim_expired(&db, HOUR + EXPIRES_AFTER_MS).unwrap();
        assert_eq!(gone.len(), 1);
        dropped(&db, "m", "expired", HOUR).unwrap();
        assert_eq!((row(&db, "m").0.as_str(), row(&db, "m").1.as_str()), ("dropped", ""));
        hold(&db, &msg("waits", "s", "still here"), HOUR, 0).unwrap();
        prune(&db, HOUR + KEEP_ENDED_MS).unwrap();
        assert!(known(&db, "m").unwrap());
        prune(&db, HOUR + KEEP_ENDED_MS + 1).unwrap();
        assert!(!known(&db, "m").unwrap() && known(&db, "waits").unwrap());
    }

    #[test]
    fn only_the_prompt_it_became_marks_a_message_delivered() {
        let (_dir, db) = db("delivered");
        hold(&db, &msg("m", "s", "secret"), HOUR, 0).unwrap();
        assert!(!delivered(&db, "m", "tgt", "agent:node-a:s").unwrap(), "not on its way");
        claim(&db, "m").unwrap().unwrap();
        assert!(claim(&db, "m").unwrap().is_none(), "taken once");
        for (target, origin) in [("tgt", "node-a"), ("tgt", "agent:node-b:s"), ("tgt", "agent:node-a:other"), ("other", "agent:node-a:s")] {
            assert!(!delivered(&db, "m", target, origin).unwrap(), "{target} {origin}");
        }
        assert!(delivered(&db, "m", "tgt", "agent:node-a:s").unwrap());
        assert_eq!((row(&db, "m").0.as_str(), row(&db, "m").1.as_str()), ("delivered", ""), "the text goes");
        // A crash now, or a late failure of the same release, does not bring it back.
        recover(&db).unwrap();
        put_back(&db, "m", true).unwrap();
        dropped(&db, "m", "late", 1).unwrap();
        assert_eq!(row(&db, "m").0, "delivered");
    }

    #[test]
    fn a_message_is_held_again_three_times_at_most() {
        let (_dir, db) = db("again");
        let deliver = |id: &str| {
            claim(&db, id).unwrap().unwrap();
            assert!(delivered(&db, id, "tgt", "agent:node-a:s").unwrap());
        };
        // Its first delivery was a direct one, so there is no row yet.
        for n in 1..=MAX_REHOLDS {
            assert_eq!(hold_again(&db, &msg("m", "s", "go"), HOUR * n, n).unwrap(), Hold::Held);
            assert_eq!((row(&db, "m").2, row(&db, "m").3), (n, HOUR + EXPIRES_AFTER_MS), "the first expiry stands");
            assert_eq!(hold_again(&db, &msg("m", "s", "go"), HOUR * n, n).unwrap(), Hold::Spent, "it already waits");
            deliver("m");
        }
        assert_eq!(hold_again(&db, &msg("m", "s", "go"), HOUR, 9).unwrap(), Hold::Spent);
        // A reset after its expiry: holding it again would only drop it later.
        hold(&db, &msg("n", "s", "go"), HOUR, 0).unwrap();
        deliver("n");
        assert_eq!(hold_again(&db, &msg("n", "s", "go"), HOUR + EXPIRES_AFTER_MS, 1).unwrap(), Hold::Spent);
    }

    #[test]
    fn a_message_is_held_again_only_for_its_own_session_and_sender() {
        let (_dir, db) = db("again-other");
        hold(&db, &msg("m", "s", "go"), HOUR, 0).unwrap();
        claim(&db, "m").unwrap().unwrap();
        assert!(delivered(&db, "m", "tgt", "agent:node-a:s").unwrap());
        for other in [
            New { target: "other", ..msg("m", "s", "x") },
            New { source_node: "node-b", ..msg("m", "s", "x") },
            msg("m", "other", "x"),
        ] {
            assert_eq!(hold_again(&db, &other, HOUR, 1).unwrap(), Hold::Spent);
            assert_eq!((row(&db, "m").0.as_str(), row(&db, "m").1.as_str()), ("delivered", ""));
        }
        assert_eq!(hold_again(&db, &msg("m", "s", "go"), HOUR, 1).unwrap(), Hold::Held);
    }

    #[test]
    fn a_session_with_a_message_on_its_way_waits_and_the_oldest_goes_first() {
        let (_dir, db) = db("order");
        hold(&db, &msg("second", "s", "2"), HOUR, 2).unwrap();
        hold(&db, &msg("first", "s", "1"), HOUR, 1).unwrap();
        hold(&db, &New { target: "other", ..msg("o", "s", "1") }, HOUR, 3).unwrap();
        let ids = || waiting(&db).unwrap().into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(), ["first", "second", "o"]);
        claim(&db, "first").unwrap().unwrap();
        assert_eq!(ids(), ["o"]);
        recover(&db).unwrap();
        assert_eq!(ids(), ["first", "second", "o"]);
    }

    #[test]
    fn ten_sessions_on_one_account_start_a_minute_apart_and_accounts_do_not_wait_for_each_other() {
        let slots = Slots::default();
        let mut left: Vec<(String, u32)> = (0..10).map(|i| ("a".to_owned(), i)).collect();
        left.push(("b".to_owned(), 100));
        let mut starts = Vec::new();
        for now in (0..1200).step_by(30) {
            for item in slots.pick(left.clone(), 45, now) {
                left.retain(|(_, i)| *i != item);
                starts.push((now, item));
            }
        }
        assert_eq!(starts[..3], [(60, 0), (60, 100), (120, 1)]);
        assert_eq!(starts.len(), 11);
        let a: Vec<i64> = starts.iter().filter(|(_, i)| *i < 10).map(|(t, _)| *t).collect();
        assert!(a.windows(2).all(|w| w[1] - w[0] == 60), "{a:?}");
    }

    #[test]
    fn a_clock_set_back_does_not_stop_the_starts() {
        let slots = Slots::default();
        assert_eq!(slots.pick(vec![("a".to_owned(), 1)], 0, 100_000), [1]);
        assert!(slots.pick(vec![("a".to_owned(), 2)], 0, 500).is_empty());
        assert_eq!(slots.pick(vec![("a".to_owned(), 2)], 0, 560), [2]);
        for id in ["", "node-a", "3f0c"] {
            assert!((0..60).contains(&start_offset(id)));
        }
    }

    /// A database as the previous version left it gets the table, and opening it again changes nothing.
    #[test]
    fn an_older_database_gains_the_table_once() {
        let dir = crate::test_support::TestDir::new("pb-held", "migrate");
        let path = dir.join("db.sqlite");
        {
            let db = Db::open(&path).unwrap();
            db.create_code_session("/tmp", None, "codex", "default").unwrap();
            db.with_conn(|c| {
                let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
                // The later index migration runs again after the version is wound back.
                c.execute_batch("DROP TABLE held_messages; DROP INDEX code_sessions_search_rev; DROP INDEX code_sessions_list;").unwrap();
                c.pragma_update(None, "user_version", crate::db::migration_index("CREATE TABLE held_messages") as i64).unwrap();
                assert!(version > crate::db::migration_index("CREATE TABLE held_messages") as i64);
            });
            db.release_files();
        }
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            assert_eq!(db.list_code_sessions().unwrap().len(), 1, "the rest is kept");
            hold(&db, &msg("m", "s", "kept"), HOUR, 0).unwrap();
            assert_eq!(row(&db, "m").1, "kept");
            db.release_files();
        }
    }
}
