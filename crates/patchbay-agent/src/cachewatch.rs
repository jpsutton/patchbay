//! Spots a prompt cache that never hits.
//!
//! A session whose requests share the same head (model, system, tools, cache key) should read most
//! of the prompt from the provider's cache from the second turn on. When two turns in a row do not,
//! with the cache still inside its lifetime, the user is paying for the full prompt each turn and
//! should hear about it (the failure behind #719). The warning never blocks anything.

use std::hash::{Hash, Hasher};

use patchbay_llm::{Request, Usage};
use serde_json::{Value, json};

/// Consecutive unexpected misses that trip the warning.
pub const TRIP_AFTER: u32 = 2;
/// A prompt this small is below the providers' minimum cacheable size (1024 tokens and up).
pub const MIN_INPUT: u64 = 2048;
/// Cached share of the input below which a turn counts as a miss.
const MISS_BELOW: f64 = 0.10;
/// Cache lifetime assumed when the client does not know it (OpenAI keeps a prompt 5 to 10 minutes).
pub const DEFAULT_TTL_SECS: u64 = 300;
/// Turns kept for the details view.
const LOG_CAP: usize = 8;

/// Hash of what must stay equal for the provider to reuse the prefix. A change (compaction,
/// tool list, model switch) is a legitimate reason for a miss.
pub fn head_hash(model: &str, req: &Request) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    model.hash(&mut h);
    req.cache_key.hash(&mut h);
    serde_json::to_string(&(&req.system, &req.tools)).unwrap_or_default().hash(&mut h);
    h.finish()
}

#[derive(Debug, Default)]
pub struct CacheWatch {
    /// Head hash and completion time (unix ms) of the previous request.
    prev: Option<(u64, u64)>,
    streak: u32,
    tripped: bool,
    /// (input, cached) of the latest turns at this head.
    log: Vec<(u64, u64)>,
}

impl CacheWatch {
    /// Record one finished request; `ttl_secs` is the cache lifetime. Returns true when the
    /// warning was raised or cleared.
    pub fn observe(&mut self, head: u64, now_ms: u64, ttl_secs: u64, u: &Usage) -> bool {
        let was = self.tripped;
        let comparable = matches!(self.prev, Some((h, at)) if h == head && now_ms.saturating_sub(at) < ttl_secs * 1000);
        self.prev = Some((head, now_ms));
        if !comparable {
            // Cold start, expired cache or changed head: nothing to expect.
            self.streak = 0;
            self.tripped = false;
            self.log.clear();
        } else if u.input >= MIN_INPUT {
            if (u.cached_read as f64) < MISS_BELOW * u.input as f64 {
                self.streak += 1;
                self.tripped |= self.streak >= TRIP_AFTER;
            } else {
                self.streak = 0;
                self.tripped = false;
                self.log.clear();
            }
        }
        self.log.push((u.input, u.cached_read));
        if self.log.len() > LOG_CAP {
            self.log.remove(0);
        }
        was != self.tripped
    }

    /// The `_meta.cacheMiss` value: an object while tripped, null to clear.
    pub fn meta(&self, provider: &str, model: &str) -> Value {
        if !self.tripped {
            return Value::Null;
        }
        json!({
            "provider": provider,
            "model": model,
            "input": self.log.last().map_or(0, |t| t.0),
            "turns": self.log.iter().map(|t| json!({"input": t.0, "cached": t.1})).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: u64 = 300;
    fn u(input: u64, cached: u64) -> Usage {
        Usage { input, cached_read: cached, ..Default::default() }
    }

    #[test]
    fn cold_start_never_trips() {
        let mut w = CacheWatch::default();
        assert!(!w.observe(1, 0, TTL, &u(5000, 0)));
        assert!(!w.meta("p", "m").is_object());
    }

    #[test]
    fn two_misses_in_a_row_trip_and_a_hit_clears() {
        let mut w = CacheWatch::default();
        w.observe(1, 0, TTL, &u(5000, 0));
        assert!(!w.observe(1, 10_000, TTL, &u(5100, 0)), "one miss is not enough");
        assert!(w.observe(1, 20_000, TTL, &u(5200, 100)), "second miss trips; 100/5200 is under 10%");
        let m = w.meta("p", "m");
        assert_eq!(m["turns"].as_array().unwrap().len(), 3);
        assert_eq!(m["input"], 5200);
        assert!(w.observe(1, 30_000, TTL, &u(5300, 5000)), "a hit clears it");
        assert!(w.meta("p", "m").is_null());
    }

    #[test]
    fn a_gap_past_the_ttl_is_not_a_miss() {
        let mut w = CacheWatch::default();
        w.observe(1, 0, TTL, &u(5000, 0));
        w.observe(1, 400_000, TTL, &u(5100, 0));
        w.observe(1, 800_000, TTL, &u(5200, 0));
        assert!(!w.meta("p", "m").is_object());
    }

    #[test]
    fn a_head_change_restarts_the_count() {
        let mut w = CacheWatch::default();
        w.observe(1, 0, TTL, &u(5000, 0));
        w.observe(1, 1000, TTL, &u(5100, 0));
        w.observe(2, 2000, TTL, &u(5200, 0)); // compaction or model switch
        assert!(!w.observe(2, 3000, TTL, &u(5300, 0)), "one miss at the new head");
        assert!(w.observe(2, 4000, TTL, &u(5400, 0)));
    }

    #[test]
    fn a_small_prompt_is_ignored() {
        let mut w = CacheWatch::default();
        for i in 0..5 {
            w.observe(1, i * 1000, TTL, &u(500, 0));
        }
        assert!(!w.meta("p", "m").is_object());
    }

    #[test]
    fn head_hash_follows_model_key_and_tools() {
        let r = Request { cache_key: Some("s".into()), ..Default::default() };
        assert_eq!(head_hash("m", &r), head_hash("m", &r));
        assert_ne!(head_hash("m", &r), head_hash("n", &r));
        assert_ne!(head_hash("m", &r), head_hash("m", &Request { cache_key: Some("t".into()), ..Default::default() }));
    }
}
