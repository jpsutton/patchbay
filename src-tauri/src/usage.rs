//! Token usage bookkeeping shared by Chat (per message) and Code (per agent session).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Token counts for one call or a running total. `input` includes the cached buckets.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Tokens {
    pub input: u64,
    pub cached_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cost_usd: Option<f64>,
    pub api_ms: u64,
}

impl Tokens {
    pub fn add(&self, o: &Tokens) -> Tokens {
        Tokens {
            input: self.input + o.input,
            cached_read: self.cached_read + o.cached_read,
            cache_write: self.cache_write + o.cache_write,
            output: self.output + o.output,
            reasoning: self.reasoning + o.reasoning,
            cost_usd: match (self.cost_usd, o.cost_usd) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
            },
            api_ms: self.api_ms + o.api_ms,
        }
    }

    pub fn from_llm(u: &patchbay_llm::Usage) -> Tokens {
        Tokens {
            input: u.input,
            cached_read: u.cached_read,
            cache_write: u.cache_write,
            output: u.output,
            reasoning: u.reasoning,
            cost_usd: u.cost_usd.filter(|c| *c > 0.0),
            api_ms: 0,
        }
    }
}

/// The agent's prompt cache clock, from `usage_update`'s `_meta.cache` (Patchbay's own agent on
/// Anthropic). The UI counts down from `last_at`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CacheClock {
    /// Unix milliseconds of the last request that used the cache; `None` when it is not known
    /// to be warm.
    pub last_at: Option<u64>,
    /// How long the cache lives after that.
    pub ttl_secs: u64,
    /// The agent refreshes the cache itself before it expires.
    pub auto: bool,
}

/// Persisted usage for a code session. Grok Build's ledger resets with each agent process, so
/// totals from earlier processes are folded into `baseline` when a new one starts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CodeUsageState {
    pub baseline: Tokens,
    pub current: Tokens,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub auto_compact_percent: Option<u64>,
    /// Unix ms of the last report that changed the context fill. Unknown stays `None`.
    pub context_at: Option<u64>,
    pub cache: Option<CacheClock>,
    /// The model the provider served the last reply with, when not the one asked for.
    pub served_model: Option<String>,
    pub fallback: Option<patchbay_llm::FallbackInfo>,
    /// Set while the agent reports that the prompt cache keeps missing (see `cachewatch.rs`). Not
    /// saved or synced: a restarted agent starts clean, and a peer's copy would skip `from_meta`'s cleanup.
    #[serde(skip)]
    pub cache_miss: Option<CacheMiss>,
    /// This process reports totals through Grok's status line, so per-turn usage would double
    /// count.
    #[serde(skip)]
    pub status_line: bool,
}

/// Read-only context fill for the status surfaces (`list_agent_sessions`,
/// `GET /api/v1/sessions`). A field the agent never reported is `None` (JSON null), never 0:
/// 0 means it reported zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ContextFill {
    pub context_used: Option<u64>,
    pub context_size: Option<u64>,
    pub context_percent: Option<u64>,
    pub auto_compact_percent: Option<u64>,
    pub context_as_of: Option<u64>,
}

impl ContextFill {
    /// Merge the fields into a JSON record: the one shape both surfaces carry.
    pub fn insert_into(&self, obj: &mut serde_json::Map<String, Value>) {
        if let Ok(Value::Object(o)) = serde_json::to_value(self) {
            obj.extend(o);
        }
    }
}

/// What the UI renders below the composer.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageView {
    pub totals: Tokens,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub auto_compact_percent: Option<u64>,
    pub cache: Option<CacheClock>,
    pub served_model: Option<String>,
    pub fallback: Option<patchbay_llm::FallbackInfo>,
    pub cache_miss: Option<CacheMiss>,
}

/// A prompt cache that keeps missing, for the in-session warning.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CacheMiss {
    pub provider: String,
    pub model: String,
    pub input: u64,
    /// Latest turns, oldest first.
    pub turns: Vec<CacheTurn>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheTurn {
    pub input: u64,
    pub cached: u64,
}

/// Plain label text only; anything else becomes empty.
fn label(s: &str) -> String {
    let s = s.trim();
    if s.len() <= 100 && s.chars().all(|c| c.is_ascii_alphanumeric() || " -_.:/@".contains(c)) { s.to_owned() } else { String::new() }
}

impl CacheMiss {
    /// Read the agent's `_meta.cacheMiss`. The provider and model are the agent's text, so they
    /// are cleaned again here.
    fn from_meta(m: &Value) -> Option<Self> {
        m.is_object().then(|| CacheMiss {
            provider: label(m["provider"].as_str().unwrap_or("")),
            model: label(m["model"].as_str().unwrap_or("")),
            input: m["input"].as_u64().unwrap_or(0),
            turns: m["turns"]
                .as_array()
                .map(|a| a.iter().take(8).map(|t| CacheTurn { input: t["input"].as_u64().unwrap_or(0), cached: t["cached"].as_u64().unwrap_or(0) }).collect())
                .unwrap_or_default(),
        })
    }
}

impl CodeUsageState {
    pub fn view(&self) -> UsageView {
        UsageView {
            totals: self.baseline.add(&self.current),
            context_tokens: self.context_tokens,
            context_window: self.context_window,
            auto_compact_percent: self.auto_compact_percent,
            cache: self.cache,
            served_model: self.served_model.clone(),
            fallback: self.fallback.clone(),
            cache_miss: self.cache_miss.clone(),
        }
    }

    /// The read-only context fill both status surfaces report.
    pub fn context_fill(&self) -> ContextFill {
        ContextFill {
            context_used: self.context_tokens,
            context_size: self.context_window,
            // Same percent the app's ring shows: rounded, capped at 100.
            context_percent: match (self.context_tokens, self.context_window) {
                (Some(used), Some(size)) if size > 0 => {
                    Some((used as f64 / size as f64 * 100.0).round().min(100.0) as u64)
                }
                _ => None,
            },
            auto_compact_percent: self.auto_compact_percent,
            context_as_of: self.context_at,
        }
    }

    /// Stamp `context_at` only when this report changed the fill, so the time never claims
    /// freshness for numbers the agent has not resent.
    fn stamp_context(&mut self, before: (Option<u64>, Option<u64>)) {
        if (self.context_tokens, self.context_window) != before {
            self.context_at = u64::try_from(crate::db::now_ms()).ok();
        }
    }

    /// A new agent process starts its own ledger at zero.
    pub fn roll_over(&mut self) {
        self.baseline = self.baseline.add(&self.current);
        self.current = Tokens::default();
        self.status_line = false;
        // The cache stays warm across a restart, but auto keep-warm lives in the agent process.
        if let Some(c) = &mut self.cache {
            c.auto = false;
        }
    }

    /// Fold in ACP's `usage_update`: context fill and the process's cumulative cost. Ignored
    /// once Grok's status line reports the same numbers.
    pub fn apply_context(&mut self, update: &Value) {
        if self.status_line {
            return;
        }
        let before = (self.context_tokens, self.context_window);
        if let Some(t) = update["used"].as_u64() {
            self.context_tokens = Some(t);
        }
        if let Some(w) = update["size"].as_u64().filter(|w| *w > 0) {
            self.context_window = Some(w);
        }
        self.stamp_context(before);
        // Patchbay's own agent says where it compacts; Grok reports that in its status line.
        if let Some(p) = update["_meta"]["autoCompactPercent"].as_u64() {
            self.auto_compact_percent = Some(p);
        }
        // The agent names the model that served the reply when it is not the one asked for, and
        // sends null once it is back. The text is the provider's, so it is cleaned again here.
        if let Some(m) = update["_meta"].get("servedModel") {
            self.served_model = m.as_str().and_then(patchbay_llm::clean_model_id);
            let f = &update["_meta"]["fallback"];
            let s = |k: &str| f.get(k).and_then(Value::as_str);
            self.fallback = (self.served_model.is_some() && f.is_object())
                .then(|| patchbay_llm::FallbackInfo::sanitize(s("from_model"), s("to_model"), s("trigger_category"), f["sticky"].as_bool().unwrap_or(false)));
        }
        // An object raises the cache-miss warning, null clears it, absent leaves it.
        if let Some(m) = update["_meta"].get("cacheMiss") {
            self.cache_miss = CacheMiss::from_meta(m);
        }
        // An explicit null: the agent's model has no cache clock, so a saved one is stale.
        if update["_meta"].get("cache").is_some_and(Value::is_null) {
            self.cache = None;
        }
        if let Some(ttl_secs) = update["_meta"]["cache"]["ttlSecs"].as_u64().filter(|t| *t > 0) {
            let c = &update["_meta"]["cache"];
            self.cache = Some(CacheClock { last_at: c["lastAt"].as_u64(), ttl_secs, auto: c["auto"].as_bool().unwrap_or(false) });
        }
        if let Some(c) = update["cost"]["amount"].as_f64()
            && update["cost"]["currency"].as_str().is_none_or(|c| c.eq_ignore_ascii_case("USD"))
        {
            self.current.cost_usd = Some(c);
        }
    }

    /// Add one turn's ACP `PromptResponse.usage`.
    pub fn apply_turn(&mut self, usage: &Value) {
        if self.status_line {
            return;
        }
        let n = |k: &str| usage[k].as_u64().unwrap_or(0);
        let (input, output, thought) = (n("inputTokens"), n("outputTokens"), n("thoughtTokens"));
        let (cached_read, cache_write) = (n("cachedReadTokens"), n("cachedWriteTokens"));
        // `input` here includes the cache buckets. Agents differ on whether ACP's
        // `inputTokens` already does; when the total only adds up with the buckets on top,
        // it doesn't.
        let cache = cached_read + cache_write;
        let input = if cache > 0 && n("totalTokens") >= input + output + cache {
            input + cache
        } else {
            input
        };
        self.current = self.current.add(&Tokens {
            input,
            cached_read,
            cache_write,
            output,
            reasoning: thought,
            cost_usd: None,
            api_ms: 0,
        });
    }

    /// Fold in Grok Build's `session_status` update (its status-line payload).
    pub fn apply_status(&mut self, status: &Value) {
        self.status_line = true;
        let before = (self.context_tokens, self.context_window);
        let cw = &status["context_window"];
        let u = &cw["session_usage"];
        let n = |v: &Value| v.as_u64().unwrap_or(0);
        if u.is_object() {
            let cached_read = n(&u["cache_read_input_tokens"]);
            let cache_write = n(&u["cache_creation_input_tokens"]);
            self.current = Tokens {
                // The status line reports fresh input separately from the cache buckets.
                input: n(&u["input_tokens"]) + cached_read + cache_write,
                cached_read,
                cache_write,
                output: n(&u["output_tokens"]),
                reasoning: 0,
                cost_usd: status["cost"]["total_cost_usd"].as_f64(),
                api_ms: n(&status["cost"]["total_api_duration_ms"]),
            };
        }
        if let Some(t) = cw["context_tokens"].as_u64() {
            self.context_tokens = Some(t);
        }
        if let Some(w) = cw["context_window_size"].as_u64() {
            self.context_window = Some(w);
        }
        if let Some(p) = cw["auto_compact_threshold_percent"].as_u64() {
            self.auto_compact_percent = Some(p);
        }
        self.stamp_context(before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(input: u64, cached: u64, out: u64, ctx: u64) -> Value {
        serde_json::json!({
            "cost": { "total_api_duration_ms": 10 },
            "context_window": {
                "context_window_size": 32000, "context_tokens": ctx,
                "auto_compact_threshold_percent": 85,
                "session_usage": {
                    "input_tokens": input, "output_tokens": out,
                    "cache_creation_input_tokens": 0, "cache_read_input_tokens": cached
                }
            }
        })
    }

    #[test]
    fn acp_usage_folds_into_totals() {
        let mut s = CodeUsageState::default();
        let turn = serde_json::json!({
            "totalTokens": 1150, "inputTokens": 100, "outputTokens": 50,
            "cachedReadTokens": 900, "cachedWriteTokens": 100
        });
        s.apply_turn(&turn);
        s.apply_turn(&serde_json::json!({ "totalTokens": 30, "inputTokens": 20, "outputTokens": 10 }));
        s.apply_context(&serde_json::json!({ "used": 1200, "size": 200000, "cost": { "amount": 0.25, "currency": "USD" } }));
        let v = s.view();
        assert_eq!(v.totals.input, 1120);
        assert_eq!(v.totals.cached_read, 900);
        assert_eq!(v.totals.output, 60);
        assert_eq!(v.totals.cost_usd, Some(0.25));
        assert_eq!(v.context_tokens, Some(1200));
        assert_eq!(v.context_window, Some(200000));
        // Once the status line reports totals, per-turn usage is ignored.
        s.apply_status(&status(10, 0, 5, 15));
        s.apply_turn(&turn);
        assert_eq!(s.view().totals.input, 10);
    }

    #[test]
    fn the_agents_cache_clock_reaches_the_view() {
        let mut s = CodeUsageState::default();
        assert_eq!(s.view().cache, None);
        s.apply_context(&serde_json::json!({ "used": 100, "size": 1000, "_meta": { "cache": { "lastAt": 1700000000000u64, "ttlSecs": 3600, "auto": true } } }));
        let want = CacheClock { last_at: Some(1_700_000_000_000), ttl_secs: 3600, auto: true };
        assert_eq!(s.view().cache, Some(want));
        // A clock-only update leaves the context alone; a reset clears when it was last used.
        s.apply_context(&serde_json::json!({ "_meta": { "cache": { "lastAt": null, "ttlSecs": 3600, "auto": true } } }));
        assert_eq!(s.view().cache, Some(CacheClock { last_at: None, ..want }));
        assert_eq!(s.view().context_tokens, Some(100));
        // Updates without a clock (other agents) leave it as it was, and old saved state loads.
        s.apply_context(&serde_json::json!({ "used": 200 }));
        assert_eq!(s.view().cache, Some(CacheClock { last_at: None, ..want }));
        // An explicit null clock (Patchbay's agent on a model with no cache lifetime) drops it.
        s.apply_context(&serde_json::json!({ "used": 300, "_meta": { "cache": null } }));
        assert_eq!(s.view().cache, None);
        s.apply_context(&serde_json::json!({ "_meta": { "cache": { "lastAt": null, "ttlSecs": 3600, "auto": true } } }));
        let old: CodeUsageState = serde_json::from_str(r#"{"contextTokens": 5}"#).unwrap();
        assert_eq!(old.cache, None);
        // A restarted agent has auto keep-warm off, but the cache is as warm as it was.
        s.apply_context(&serde_json::json!({ "_meta": { "cache": { "lastAt": 7, "ttlSecs": 3600, "auto": true } } }));
        s.roll_over();
        assert_eq!(s.view().cache, Some(CacheClock { last_at: Some(7), ttl_secs: 3600, auto: false }));
    }

    #[test]
    fn status_counts_cached_as_input() {
        let mut s = CodeUsageState::default();
        s.apply_status(&status(100, 400, 20, 520));
        let v = s.view();
        assert_eq!(v.totals.input, 500);
        assert_eq!(v.totals.cached_read, 400);
        assert_eq!(v.totals.output, 20);
        assert_eq!(v.context_tokens, Some(520));
        assert_eq!(v.context_window, Some(32000));
        assert_eq!(v.auto_compact_percent, Some(85));
    }

    #[test]
    fn a_cache_miss_is_set_by_an_object_and_cleared_by_null() {
        let mut s = CodeUsageState::default();
        let miss = serde_json::json!({"provider": "OpenAI Responses", "model": "gpt-5", "input": 9000, "turns": [{"input": 9000, "cached": 0}]});
        s.apply_context(&serde_json::json!({ "used": 1, "_meta": { "cacheMiss": miss } }));
        assert_eq!(s.view().cache_miss.unwrap().input, 9000);
        s.apply_context(&serde_json::json!({ "used": 2 }));
        assert!(s.view().cache_miss.is_some(), "silence leaves it");
        s.apply_context(&serde_json::json!({ "_meta": { "cacheMiss": null } }));
        assert!(s.view().cache_miss.is_none());
    }

    #[test]
    fn a_rerouted_reply_sets_the_served_model_and_a_null_clears_it() {
        let mut s = CodeUsageState::default();
        s.apply_context(&serde_json::json!({ "used": 1, "size": 10, "_meta": {
            "servedModel": "claude-opus-4-8",
            "fallback": {"from_model": "claude-opus-5-5", "to_model": "claude-opus-4-8", "trigger_category": "cyber<x>", "sticky": true}
        } }));
        let v = s.view();
        assert_eq!(v.served_model.as_deref(), Some("claude-opus-4-8"));
        let f = v.fallback.unwrap();
        assert_eq!((f.trigger_category.as_deref(), f.sticky), (Some("other"), true));
        s.apply_context(&serde_json::json!({ "used": 2, "size": 10 }));
        assert!(s.view().served_model.is_some(), "an update that says nothing leaves it");
        s.apply_context(&serde_json::json!({ "used": 3, "size": 10, "_meta": { "servedModel": null } }));
        let v = s.view();
        assert_eq!((v.served_model, v.fallback), (None, None));
        s.apply_context(&serde_json::json!({ "_meta": { "servedModel": "a b;rm" } }));
        assert_eq!(s.view().served_model, None);
    }

    #[test]
    fn context_fill_is_null_until_reported_and_zero_when_reported_zero() {
        let mut s = CodeUsageState::default();
        assert_eq!(s.context_fill(), ContextFill::default(), "never reported is null, never 0");

        s.apply_context(&serde_json::json!({ "used": 0, "size": 1000 }));
        let f = s.context_fill();
        assert_eq!((f.context_used, f.context_size, f.context_percent), (Some(0), Some(1000), Some(0)), "a reported zero stays 0");
        assert!(f.context_as_of.is_some(), "a report is stamped");

        s.apply_context(&serde_json::json!({ "used": 250, "size": 1000, "_meta": { "autoCompactPercent": 85 } }));
        let f = s.context_fill();
        assert_eq!(
            (f.context_used, f.context_size, f.context_percent, f.auto_compact_percent),
            (Some(250), Some(1000), Some(25), Some(85))
        );

        // A cache-only update carries no context numbers, so it must not refresh the time.
        let at = s.context_fill().context_as_of;
        s.apply_context(&serde_json::json!({ "_meta": { "cache": { "ttlSecs": 60 } } }));
        assert_eq!(s.context_fill().context_as_of, at, "no new numbers, no new time");

        // Percent is capped like the app's ring.
        s.apply_context(&serde_json::json!({ "used": 5000, "size": 1000 }));
        assert_eq!(s.context_fill().context_percent, Some(100));

        // A state saved before contextAt existed still loads.
        let old: CodeUsageState = serde_json::from_str(r#"{"contextTokens": 5}"#).unwrap();
        assert_eq!(old.context_at, None);
    }

    #[test]
    fn totals_survive_agent_restart() {
        let mut s = CodeUsageState::default();
        s.apply_status(&status(100, 0, 10, 110));
        s.roll_over();
        // The new process's ledger starts over.
        s.apply_status(&status(50, 0, 5, 165));
        let v = s.view();
        assert_eq!(v.totals.input, 150);
        assert_eq!(v.totals.output, 15);
        assert_eq!(v.context_tokens, Some(165));
    }
}
