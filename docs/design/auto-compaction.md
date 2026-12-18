# Auto-compaction policy

Status: decided for 0.33.0, no behavior change. Patchbay's own agent keeps `min(85% of the window, 200k tokens)` and documents it as a **cost default**, not a quality finding. Tool-result masking is recorded as a follow-up.

## Why this note exists

PR #720 (0.32.0) added a 200k cap over the 85% threshold, and nobody could say where 200k came from. This note records where each number came from, what the evidence does and does not show, and what the policy is.

## Provenance of the numbers

| Value | Source | Recorded rationale |
|---|---|---|
| 85% (`compact::DEFAULT_PERCENT`) | Commit `20937bfc` (2026-10-22), the commit that added compaction. A doc-comment, "Compact at this share of the window when neither the model nor the settings say otherwise". | **None.** |
| 200k tokens (`compact::DEFAULT_CAP_TOKENS`) | PR #720, commit `7fa3cac2` (2026-12-12), ledger item pb-20261209-02. From the 2026-12-09 session audit: 73% of native-agent spend was on requests sent with more than 200k of context, and "holding context near 200k would have cut spend by about 44%", with compaction cost ignored. | A round number picked from a spend bucket. No sweep of other values, no quality measure. |
| 70% | David's own setting on one machine, per the ledger correction of 2026-12-09. The audit's title and the v0.32.0 release note ("instead of 70% of a 1M window") repeated it as if it were the default. It was not: the default was 85%, so a 1M window compacted at 850k. | The setting is a personal choice. |
| 60% and 150k (desk policy) | agent-bootstrap PR #167 (merge `4e94f038`, 2026-12-01), issue-triage-desk 1.3.0: a desk restarts at 60% of the host-reported window, or 150k when none is reported. It rests on "hosts summarize at about 70%". The earlier fixed 150k budget was not traced further. | None beyond that sentence. |

The audit's "compactions happened at a median of 285k" came from a heuristic that counts any fall in context (manual `/compact`, restarts, rewinds, model switches). Real compaction requests in the logs have a median context of 127k.

## Evidence

Provider defaults, empirical findings, product conventions and Patchbay's own choices are different things. Several rows were read through summaries of long pages and are marked.

| Source | Date / version | Claim | Threshold or mechanism | Scope | Limit on transfer |
|---|---|---|---|---|---|
| Provider default: Anthropic compaction docs (platform.claude.com/docs/en/build-with-claude/compaction, `.../compaction-threshold`) | undated; header `compact-2026-01-12` | Server-side compaction; "response quality degrades as a conversation grows" | Default trigger 150,000 input tokens, minimum 50,000 | API, absolute tokens whatever the window | A default, not a measured optimum. Part read through a summary. |
| Provider default: Anthropic context-editing docs (`.../context-editing`) | undated; header `context-management-2025-06-27` | Clearing old tool results; "invalidates cached prompt prefixes when content is cleared. To account for this, clear enough tokens to make the cache invalidation worthwhile" | Trigger 100,000 input tokens, keep 3 tool uses, `clear_at_least` unset | API | Presented as an alternative to compaction; the ordering is not stated. Part read through a summary. |
| Provider guidance: Anthropic, Effective context engineering for AI agents | 2025-09-29 | Context is finite; tool-result clearing is "the safest lightest touch"; aggressive compaction can lose "subtle but critical context"; Claude Code keeps decisions, unresolved bugs and the five most recent files | None numeric | Agents generally | No numbers. |
| Provider mechanism: OpenAI Responses compaction and prompt-caching guides (developers.openai.com/api/docs/guides/compaction, `.../prompt-caching`) | undated | `compact_threshold` triggers server compaction; the result is opaque; "summarization, compaction, or context truncation can change the prefix and reset cache reuse" | No default stated; examples use 200000 | OpenAI Responses | Opaque output gives no control over what survives. |
| Product convention: Claude Code docs (code.claude.com/docs/en/model-config, `env-vars`) | undated; versions to about v2.1.340 | Compacts near an "auto-compact window", configurable; on 1M models the default is near 400k | `CLAUDE_CODE_AUTO_COMPACT_WINDOW` of 100000 or more | Claude Code | The 400k figure came from a summary and is **unverified**. No reverse-engineered sources were read. |
| Product convention: Codex CLI (developers.openai.com/codex/config-reference, `codex-rs/core/src/compact.rs` on main) | docs undated | `model_auto_compact_token_limit` unset means "model defaults"; user messages are kept up to 20,000 tokens | Default trigger **not found** | Codex | Unverified. |
| Empirical: Liu et al., Lost in the Middle (arXiv:2307.03172) | v3, 2023-11-20 | Accuracy is best at the start and end of the context | None | 2023 models, up to about 16K (Claude-1.3 up to 100K) | Old models, short contexts. |
| Empirical: Hsieh et al., RULER (arXiv:2404.06654) | v3, 2024-08-06 | Effective length is often well below claimed length; about half of 17 models hold up at 32K | Threshold is Llama2-7B's score at 4K | Synthetic tasks, 2024 models | Not agentic; no 2026 models. |
| Empirical: Chroma, Context Rot (trychroma.com/research/context-rot) | 2025-07-14 | Performance falls with input length across 18 models; distractors compound it | None | Needle, LongMemEval, repeated-words tasks | Length is confounded with difficulty; not agentic. |
| Empirical: Lindenbauer et al., The Complexity Trap (arXiv:2508.21433) | v3, 2025-10-27 | Observation masking (window 10) roughly halves cost and matches LLM summarization's solve rate; summarization lengthens trajectories; a hybrid saves a further 7% and 11% | Masking window 10; summary N=21, M=10 | SWE-agent on SWE-bench Verified; Qwen3 and Gemini 2.5 Flash; hybrid on 50 instances | Software tasks only; heuristic triggers; no Claude 5.x. |
| Local policy: Patchbay 85%, 200k; desk 60% / 150k | see above | Cost and handover choices | Percent and absolute cap | Patchbay | No quality evidence. |

## Telemetry, and what it cannot show

Source: Patchbay's native-agent request logs for 2026-11-09 to 2026-12-16 (538 session files, 81,461 requests), read as aggregates only. **Every model with a known window was a 1M-window Claude model.** There is no data at 128k, 200k or 256k windows.

- 71.6% of weighted spend (uncached x1, cache read x0.1, cache write x2, output x5) was on requests with 200k or more of context; 28.1% at 400k or more; 1.0% at 700k or more; 0.1% at 850k or more.
- Sessions whose peak context reached each level, of 538: 128k 484, 150k 444, 200k 339, 250k 256, 400k 117, 700k 21, 850k 9. At the old 850k default, nine sessions ever auto-compacted.
- 159 compaction requests: context at compaction p50 127k, p90 468k, max 688k; 61 were under 100k, so they were manual. Latency p50 62 s, p90 95 s.
- Simulated spend, summary request reading the cache (millions of weighted tokens; no auto-compaction 2,921): 850k 2,923, 700k 2,898, 600k 2,775, 150k 2,198, 170k 2,093, **200k 2,079**, 250k 2,164, 300k 2,266, 400k 2,484. Compactions: 150k 2,352, 200k 1,028, 250k 605. The curve is flat within about 4% from 170k to 250k. 200k saves about 29%, not the audit's 44%.
- The simulation resets context to 108k after a trigger, adds the observed growth, and charges the summary request, an assumed 4k output and a prefix rewrite.

Telemetry cannot show:

- **Quality.** Nothing measures task success, lost detail or extra turns after a summary. Cost data alone cannot say a threshold is better.
- **Automatic versus manual compactions.** The logs record both as `kind=compact`.
- **The benefit of #716.** Compaction requests in the logs still read zero cached tokens, and only about ten post-12-12 samples exist.
- **Overflow and compaction-failure rates.**
- **Any window other than 1M, and any model other than Claude.**

## Policy

### Two separate jobs

1. **Safety ceiling.** A hard constraint, not a quality knob: the context must leave room for the summary request, the next turn, tool results and the provider's own reserve. Today the only enforcement is overflow compaction (`compact_overflow`, a trimmed retry) and the 100k-character clip on each tool result. No configured value should be able to push the trigger past the window; at the moment the percent is validated to 10 to 99 and a cap can only lower the trigger, so the ceiling holds. A reserve in absolute tokens is a follow-up.
2. **Quality and cost trigger.** `threshold = min(ceil(window x percent / 100), cap)`. The defaults are 85% and 200k tokens. This is a **cost default**. It is cheap to hold (the simulation shows no cost reason to prefer 170k or 250k) and it avoids the 700k-plus contexts the audit found, but it is not shown to improve answers.

### Thresholds, unchanged

| Window | Trigger | Share of window |
|---|---|---|
| 128k | 108,800 | 85% |
| 200k | 170,000 | 85% |
| 256k | 200,000 | 78% (the cap binds) |
| 1M | 200,000 | 20% (previously 850k before 0.32.0) |

### Overrides and edge cases

- Percent: model setting, then the agent preference (zero or blank counts as unset), then 85. The percent is validated to 10 to 99, so the saved settings cannot switch automatic compaction off.
- Cap: model setting, then the agent preference, then 200,000. **Blank means the default. 0 means no cap.** An explicit cap lower than the percent threshold lowers the trigger; a cap above it changes nothing.
- A model with no known window triggers at the absolute cap (200k tokens by default, `DEFAULT_CAP_TOKENS`) unless percent is 0; overflow compaction still applies. Shipped in #744.
- The context ring and usage metadata report the effective percentage (`effective_percent`), so the tick sits where compaction really happens.

### Intervention ladder

1. **Tool-result masking or clearing.** The lightest touch (Anthropic) and as effective as summarization at about half the cost in the one agentic study (Complexity Trap). **Not built.** Patchbay only clips a single result at 100k characters. Recorded as a follow-up.
2. **Structured notes or state.** The goal reminder and the `AGENTS.md` and `CLAUDE.md` instructions already survive in the system prefix. Nothing else is kept as notes.
3. **Summarization.** Today's only automatic step.

### What survives a compaction

`compact()` replaces the whole history with one summary message, followed by a pointer to the session's `.jsonl` file and a "continue" instruction. The summary prompt (`prompts/compact.md`) asks for five sections: **Requests** (the user's own words where wording matters, unfinished requests kept), **Decisions** (choices, constraints, rejected approaches), **Work done** (files, commands, errors), **State now**, **Next**. It asks for names, paths, commands, numbers and error text.

Audit against the required list:

| Item | Covered? |
|---|---|
| User instructions | Yes, Requests (in the user's words), and the system prefix and project instructions are rebuilt every request. |
| Decisions | Yes. |
| Open tasks and next step | Yes, State now and Next. |
| File paths, exact identifiers | Asked for in Work done, by reference, and recoverable from the transcript the summary points to. |
| Unresolved bugs | Only implicitly, under State now. No explicit category. |
| Acceptance criteria | Not named. Only implicit in Requests. |
| Recent turns and files verbatim | **No.** Nothing is retained verbatim: the history is replaced by the summary. (Claude Code keeps the five most recent files; Codex keeps up to 20,000 tokens of user messages.) |
| The goal | Yes, a `goal_reminder` repeats it every 8 requests. |

By reference, the pointer tells the model to `Grep` the old `.jsonl` for anything dropped. That path is local to the computer that compacted. Rewind points before a compaction are cleared (pb-20261111-40).

The gaps (no explicit unresolved-bugs and acceptance-criteria headings, no verbatim recent turns) are **follow-ups**, not changed here.

### Cache behavior

- Since #716 the summary request uses the session's own request shape with the ask as the last message, so the provider can read the cached prefix. `cache_reset()` follows, because the new prefix is the summary alone. After a compaction the next request writes a fresh cache.
- Any rewriting of earlier content invalidates the prefix: Anthropic says so for context editing, and OpenAI for compaction and truncation. Clearing is only worth it when it removes enough tokens, which is why Anthropic offers `clear_at_least`.
- The cheapest moment to compact is before an idle gap, not after returning to a cold cache (the audit found 303 cold re-writes after more than an hour, about 79.5M tokens). There is no evidence for waiting for a task boundary beyond that, so compaction still fires at the top of the request step that crosses the threshold.

### Overflow compaction

If the cache-friendly request overflows, `shrink_overflow` retries once with images replaced by markers, reasoning dropped, tool results cut to 400 characters and the history capped at 30,000 characters. That request cannot share the cached prefix. This is pb-20261121-02's territory (the retry can itself overflow).

## Evaluation and rollback for 0.33.0

0.33.0 changes only documentation and text, so there is nothing to roll back. The same checks apply to any later change to the numbers:

- Compare, per model, the share of weighted spend at 200k or more, compactions per session, compaction latency, and manual `/compact` per session, with `session-audit` before and after.
- **Quality needs its own study.** A fixed set of long agentic tasks run at 150k, 200k, 250k and no cap, scored on task success and extra turns. Until that exists, no threshold may be described as improving quality.
- Roll back a threshold change if manual `/compact` per session rises, overflow compactions rise, or the quality study shows a drop.

## Alternatives rejected

- **250k.** Roughly 605 compactions against 1,028 in the replay, for about 4% more simulated cost and fewer 60-second pauses. Rejected for now because quality is unmeasured at both values and the cost curve cannot separate them. Revisit with the quality study.
- **150k.** Clearly worse in the replay (2,198 against 2,079; 2,352 compactions, 444 of 538 sessions hit) and equal to Anthropic's server default only by coincidence.
- **Percent only.** On a 1M window it compacts at 700k to 850k. Provider defaults are absolute (150k; about 400k), the research is stated in absolute lengths, and only 9 of 538 sessions reached 850k, so it almost never fires.
- **The desk's 60% as the trigger.** It is a handover budget with its own rationale. On a 1M window it is 600k, three times the cap, and the simulation shows 600k saves a third of what 200k does (2,775 against 2,079). It also answers a different question (when a desk should hand over) than the trigger does (when a summary is worth its latency and cache cost).
- **Masking before summarization, now.** Supported by the evidence but a separate piece of work. It is the first follow-up.

## Follow-ups

1. Tool-result masking or clearing before summarization, with `clear_at_least`-style batching so it does not invalidate the cache for little gain.
2. Verify Claude Code's default (about 400k on 1M models) and Codex's default trigger against primary sources.
3. A quality evaluation of the thresholds.
4. An absolute safety reserve (the unknown-window fallback shipped in #744).
5. Summary prompt: add explicit unresolved-bugs and acceptance-criteria sections; consider keeping recent turns verbatim.
6. Separate manual from automatic compactions in the request log.
7. pb-20261212-01: the model page accepts a cap of 1 to 999 and the backend rejects it.
