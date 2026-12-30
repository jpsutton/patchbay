//! Summarizing a long conversation so the session can go on.

use std::sync::Arc;

use patchbay_llm::{Message, Part, Request, StopReason, SystemBlock};
use tokio_util::sync::CancellationToken;

use crate::host::ModelClient;
use crate::reqlog::ReqTimer;
use crate::session::Session;
use crate::store::Entry;

/// Summary messages start with this, so rewinding and prompts can tell them from the user's.
pub const SUMMARY_MARK: &str = "<conversation-summary>";
/// Compact at this share of the window when neither the model nor the settings say otherwise.
pub const DEFAULT_PERCENT: u8 = 85;
/// Never wait past this many context tokens, however large the window, unless the cap is overridden.
/// A cost default, not a quality finding: it came from a spend bucket in the 2026-12-09 session
/// audit (PR #720), and replayed costs are flat from 170k to 250k. See docs/design/auto-compaction.md.
pub const DEFAULT_CAP_TOKENS: u64 = 200_000;
/// Longest tool result text sent to the summarizer during overflow compaction.
const OVERFLOW_RESULT_CHARS: usize = 400;
/// Total character budget for messages sent to the summarizer on overflow.
const OVERFLOW_HISTORY_BUDGET_CHARS: usize = 30_000;

/// The context size compaction triggers at: `percent` of the window, never past `cap` tokens
/// (`cap` 0 = no absolute cap). With no known window the trigger is the absolute cap alone
/// (`DEFAULT_CAP_TOKENS` when `cap` is 0). `None` only when `percent` is 0.
pub fn threshold(window: Option<u64>, percent: u8, cap: u64) -> Option<u64> {
    if percent == 0 {
        return None;
    }
    let Some(window) = window.filter(|w| *w > 0) else {
        return Some(if cap > 0 { cap } else { DEFAULT_CAP_TOKENS });
    };
    // Round up: the old comparison was `context * 100 >= window * percent`.
    let by_percent = window.saturating_mul(percent as u64).div_ceil(100);
    Some(if cap > 0 { by_percent.min(cap) } else { by_percent })
}

/// Whether `context_tokens` has reached the compaction threshold.
pub fn needs(context_tokens: u64, window: Option<u64>, percent: u8, cap: u64) -> bool {
    threshold(window, percent, cap).is_some_and(|t| context_tokens >= t)
}

/// The share of the window the threshold is, for showing where compaction will happen.
pub fn effective_percent(window: Option<u64>, percent: u8, cap: u64) -> Option<u8> {
    let t = threshold(window, percent, cap)?;
    let w = window.filter(|w| *w > 0)?;
    u8::try_from(t.saturating_mul(100).div_ceil(w)).ok()
}

/// The request compaction sends: the session's own request shape, with the ask as the last
/// message, so the provider reads the cached prefix instead of writing the whole context again.
async fn request(session: &Arc<Session>, mc: &ModelClient, messages: Vec<Message>) -> Request {
    let (model_id, mode) = {
        let st = session.state.lock().await;
        (st.model_id.clone(), st.mode)
    };
    // Building a request must not consume the turn's once-only plan reminder.
    use std::sync::atomic::Ordering;
    let noted = session.plan_noted.load(Ordering::Relaxed);
    let request = crate::turn::build_request(session, mc, &model_id, mode, messages).await.1;
    session.plan_noted.store(noted, Ordering::Relaxed);
    request
}

/// Signed thinking blocks are bound to the prefix they were produced under; once that prefix
/// changes, replaying them is refused.
fn drop_reasoning(messages: &mut [Message]) {
    for m in messages {
        m.parts.retain(|p| !matches!(p, Part::Reasoning { .. }));
    }
}

/// Drop reasoning bound to the old prefix and remove messages left empty.
pub fn strip_reasoning(mut messages: Vec<Message>) -> Vec<Message> {
    drop_reasoning(&mut messages);
    messages.retain(|m| !m.parts.is_empty());
    messages
}

/// The messages with inline images and documents (also inside tool results) replaced by a note.
pub fn drop_media(mut messages: Vec<Message>) -> Vec<Message> {
    fn note(p: &mut Part) {
        match p {
            Part::Image { .. } => *p = Part::Text("[image omitted: request too large]".into()),
            Part::Document { name, .. } => *p = Part::Text(format!("[document {name} omitted: request too large]")),
            Part::ToolResult(r) => r.content.iter_mut().for_each(note),
            _ => {}
        }
    }
    messages.iter_mut().flat_map(|m| m.parts.iter_mut()).for_each(note);
    messages
}

/// Total inline image bytes (base64) in the history, tool results included.
fn image_bytes(messages: &[Message]) -> usize {
    fn n(p: &Part) -> usize {
        match p {
            Part::Image { data, .. } => data.len(),
            Part::ToolResult(r) => r.content.iter().map(n).sum(),
            _ => 0,
        }
    }
    messages.iter().flat_map(|m| m.parts.iter()).map(n).sum()
}

/// When inline images exceed `budget` bytes, replace the oldest with a text note until they fit
/// within three quarters of the budget. The newest image stays if it fits the full budget.
/// Returns how many were replaced. Drop prefix-bound thinking from the first rewritten message
/// on. A message left empty stays:
/// `turn_start` and rewind points are indexes into the history.
pub fn evict_old_images(messages: &mut [Message], budget: usize) -> usize {
    let mut total = image_bytes(messages);
    if total <= budget {
        return 0;
    }
    fn last_image_size(part: &Part) -> Option<usize> {
        match part {
            Part::Image { data, .. } => Some(data.len()),
            Part::ToolResult(r) => r.content.iter().rev().find_map(last_image_size),
            _ => None,
        }
    }
    let newest = messages.iter().rev().flat_map(|m| m.parts.iter().rev()).find_map(last_image_size);
    let target = (budget - budget.div_ceil(4)).max(newest.filter(|&size| size <= budget).unwrap_or(0));

    fn evict(parts: &mut [Part], total: &mut usize, target: usize, count: &mut usize) {
        for i in 0..parts.len() {
            if *total <= target {
                return;
            }
            match &mut parts[i] {
                Part::ToolResult(r) => evict(&mut r.content, total, target, count),
                Part::Image { data, .. } => {
                    *total -= data.len();
                    *count += 1;
                    // The Read tool precedes each image with "Image <path> (N bytes):".
                    let path = i.checked_sub(1).and_then(|j| match &parts[j] {
                        Part::Text(t) => t.strip_prefix("Image ")?.rsplit_once(" (").map(|(p, _)| p.to_owned()),
                        _ => None,
                    });
                    parts[i] = Part::Text(match path {
                        Some(p) => format!("[earlier image omitted: {p}]"),
                        None => "[earlier image omitted]".into(),
                    });
                }
                _ => {}
            }
        }
    }
    let mut count = 0;
    let mut first = None;
    for (i, m) in messages.iter_mut().enumerate() {
        evict(&mut m.parts, &mut total, target, &mut count);
        if count > 0 {
            first.get_or_insert(i);
        }
    }
    if let Some(i) = first {
        for m in &mut messages[i..] {
            m.parts.retain(|part| match part {
                Part::Reasoning { signature, opaque, .. } => {
                    signature.is_none()
                        && !matches!(
                            opaque.as_ref().and_then(|block| block.get("type")?.as_str()),
                            Some("thinking" | "redacted_thinking")
                        )
                }
                _ => true,
            });
        }
    }
    count
}

/// The history as the summarizer sees it on overflow: aggressively trims tool outputs and caps total history size.
fn shrink_overflow(messages: &[Message]) -> Vec<Message> {
    let mut shrunk: Vec<Message> = messages
        .iter()
        .map(|m| Message {
            role: m.role,
            parts: m
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::Text(t) => Some(Part::Text(t.clone())),
                    Part::Image { .. } => Some(Part::Text("[image]".into())),
                    Part::Document { name, .. } => Some(Part::Text(format!("[document {name}]"))),
                    Part::Reasoning { .. } => None,
                    Part::ToolCall(c) => Some(Part::ToolCall(c.clone())),
                    Part::ToolResult(r) => {
                        let mut r = r.clone();
                        r.content = vec![Part::Text(crate::tools::clip_middle(&r.joined_text(), OVERFLOW_RESULT_CHARS))];
                        Some(Part::ToolResult(r))
                    }
                })
                .collect(),
        })
        .filter(|m| !m.parts.is_empty())
        .collect();

    let total_chars: usize = shrunk
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .map(|p| match p {
                    Part::Text(t) => t.len(),
                    Part::ToolResult(r) => r.joined_text().len(),
                    _ => 50,
                })
                .sum::<usize>()
        })
        .sum();

    if total_chars > OVERFLOW_HISTORY_BUDGET_CHARS && shrunk.len() > 3 {
        let first = shrunk.remove(0);
        let mut budget = OVERFLOW_HISTORY_BUDGET_CHARS;
        let mut kept = Vec::new();
        for m in shrunk.into_iter().rev() {
            let m_len: usize = m
                .parts
                .iter()
                .map(|p| match p {
                    Part::Text(t) => t.len(),
                    Part::ToolResult(r) => r.joined_text().len(),
                    _ => 50,
                })
                .sum();
            if m_len < budget {
                budget = budget.saturating_sub(m_len);
                kept.push(m);
            } else {
                break;
            }
        }
        kept.reverse();
        let mut result = vec![first];
        result.push(Message::user("[...older conversation history omitted to fit context...]"));
        result.extend(kept);
        return result;
    }

    shrunk
}

/// The fallback request when the cache-friendly one does not fit: a trimmed history, no tools.
fn trimmed_request(mc: &ModelClient, history: &[Message], ask: String) -> Request {
    let mut trimmed = shrink_overflow(history);
    trimmed.push(Message::user(ask));
    Request { system: mc.system_prefix.clone(), messages: trimmed, ..Default::default() }
}

/// The summary in the summarizer's reply, if it is whole. One the output token limit cut off is
/// refused, not salvaged: the end that is missing holds the current work and the next step.
fn whole_summary(result: patchbay_llm::Result<patchbay_llm::Response>) -> Result<String, String> {
    let reply = result.map_err(|e| if e.cancelled { "cancelled".to_owned() } else { format!("could not summarize: {e}") })?;
    if reply.stop == StopReason::MaxTokens {
        return Err("the summary was cut off at the model's output token limit, so the conversation was left as it is".into());
    }
    let summary = reply.message.text();
    if summary.trim().is_empty() {
        return Err("the model returned an empty summary".into());
    }
    Ok(summary)
}

/// Replace the history with a summary of it. `focus` steers what the summary stresses.
pub async fn compact(
    session: &Arc<Session>,
    mc: &ModelClient,
    focus: Option<&str>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let history = session.state.lock().await.messages.clone();
    if history.is_empty() {
        return Err("there is nothing to compact yet".into());
    }
    let p = session.prompts();
    // The summarizer's instruction rides in the ask, not the system prompt: an extra system
    // block would change the cached prefix.
    let mut ask = format!("{}\n\n{}", p.msg("compact_system", &[]), p.compact().trim());
    if let Some(f) = focus.map(str::trim).filter(|f| !f.is_empty()) {
        ask.push_str("\n\n");
        ask.push_str(&p.msg("compact_focus", &[("focus", f)]));
    }
    let mut messages = history.clone();
    messages.push(Message::user(ask.clone()));
    let request = request(session, mc, messages).await;
    let mut timer = ReqTimer::start();
    let mut result = mc.complete(&request, cancel, |ev| timer.event(&ev)).await;
    if matches!(&result, Err(e) if e.is_context_overflow() || e.is_request_too_large() || (e.status == Some(400) && !e.cancelled)) {
        session.store.append(&Entry::Req(timer.finish(&mc.client.config, Some("compact"), &result)));
        // The cache-friendly request did not fit, or was refused (a bad image, say): retry once
        // with a trimmed history without images, which cannot share the cached prefix but is small
        // enough to summarize near the limit.
        let request = trimmed_request(mc, &history, ask);
        timer = ReqTimer::start();
        result = mc.complete(&request, cancel, |ev| timer.event(&ev)).await;
    }
    session.store.append(&Entry::Req(timer.finish(&mc.client.config, Some("compact"), &result)));
    let summary = whole_summary(result)?;
    // The summary is lossy; the file still holds every message before it, so say where.
    let transcript = session
        .store
        .file_path()
        .map(|path| format!("\n\n{}", p.msg("compact_transcript", &[("path", &path.display().to_string())])))
        .unwrap_or_default();
    let message = Message::user(format!(
        "{SUMMARY_MARK}\n{}\n</conversation-summary>{transcript}\n\n{}",
        summary.trim(),
        p.msg("compact_continue", &[])
    ));
    session.store.append(&Entry::Compacted { summary: message.clone(), kept: Vec::new() });
    {
        let mut st = session.state.lock().await;
        st.context_tokens = (summary.len() as u64) / 3;
        st.messages = vec![message];
    }
    // Rewind points before the summary no longer exist, and neither does the cached prefix.
    session.prompts.lock().unwrap().clear();
    // The message that carried a change note may be gone: re-diff against the frozen prompt.
    *session.told.lock().unwrap() = None;
    session.cache_reset();
    session.text_chunk("agent_thought_chunk", "Summarized the conversation to free up context.\n");
    Ok(())
}

/// Compact earlier conversation history upon provider context overflow, preserving this turn's prompt.
/// `shrink_tail`: the request was too large in bytes, so the kept tail's images and documents go too.
pub async fn compact_overflow(
    session: &Arc<Session>,
    mc: &ModelClient,
    turn_start: usize,
    shrink_tail: bool,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let history = session.state.lock().await.messages.clone();
    if history.is_empty() {
        return Err("there is nothing to compact yet".into());
    }

    // Split history: summarize what came before this turn, keeping this turn's messages in `tail`.
    let (to_summarize, tail) = if turn_start > 0 && turn_start < history.len() {
        (&history[..turn_start], history[turn_start..].to_vec())
    } else if turn_start == 0 && history.len() > 1 {
        // First turn of session with multiple steps: keep the user prompt (history[0]) and summarize later steps.
        (&history[1..], vec![history[0].clone()])
    } else {
        // No earlier messages to summarize; summarize all and keep the first message.
        (&history[..], vec![history[0].clone()])
    };

    let mut messages = shrink_overflow(to_summarize);
    if messages.is_empty() {
        return Err("no earlier conversation to compact".into());
    }
    let p = session.prompts();
    let ask = p.compact().trim().to_owned();
    messages.push(Message::user(ask));
    let mut system = mc.system_prefix.clone();
    system.push(SystemBlock::new(p.msg("compact_system", &[])));
    let request = Request { system, messages, ..Default::default() };
    let mut timer = ReqTimer::start();
    let result = mc.complete(&request, cancel, |ev| timer.event(&ev)).await;
    session.store.append(&Entry::Req(timer.finish(&mc.client.config, Some("compact_overflow"), &result)));
    let summary = whole_summary(result)?;
    let transcript = session
        .store
        .file_path()
        .map(|path| format!("\n\n{}", p.msg("compact_transcript", &[("path", &path.display().to_string())])))
        .unwrap_or_default();
    let summary_msg = Message::user(format!(
        "{SUMMARY_MARK}\n{}\n</conversation-summary>{transcript}",
        summary.trim()
    ));
    let kept = strip_reasoning(if shrink_tail { drop_media(tail) } else { tail });
    session.store.append(&Entry::Compacted { summary: summary_msg.clone(), kept: kept.clone() });
    {
        let mut st = session.state.lock().await;
        st.context_tokens = (summary.len() as u64) / 3;
        let mut new_messages = vec![summary_msg];
        new_messages.extend(kept);
        st.messages = new_messages;
    }
    session.prompts.lock().unwrap().clear();
    // The message that carried a change note may be gone: re-diff against the frozen prompt.
    *session.told.lock().unwrap() = None;
    session.cache_reset();
    session.text_chunk("agent_thought_chunk", "Summarized earlier conversation to free up context.\n");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchbay_llm::{Role, ToolCall, ToolResult};

    #[test]
    fn percent_threshold() {
        assert!(!needs(849, Some(1000), 85, 0));
        assert!(needs(850, Some(1000), 85, 0));
        assert!(!needs(10_000, None, 85, 0));
        assert!(!needs(10_000, Some(1000), 0, 0));
        assert!(!needs(DEFAULT_CAP_TOKENS - 1, None, 85, 0));
    }

    #[test]
    fn a_large_window_is_capped() {
        // 85% of 1M is 850k, but the default cap compacts near 200k.
        assert_eq!(threshold(Some(1_000_000), 85, DEFAULT_CAP_TOKENS), Some(200_000));
        assert!(!needs(199_999, Some(1_000_000), 85, DEFAULT_CAP_TOKENS));
        assert!(needs(200_000, Some(1_000_000), 85, DEFAULT_CAP_TOKENS));
        assert_eq!(effective_percent(Some(1_000_000), 85, DEFAULT_CAP_TOKENS), Some(20));
    }

    #[test]
    fn a_small_window_keeps_the_percent() {
        // 85% of 200k is 170k: below the cap, so unchanged.
        assert_eq!(threshold(Some(200_000), 85, DEFAULT_CAP_TOKENS), Some(170_000));
        assert!(!needs(169_999, Some(200_000), 85, DEFAULT_CAP_TOKENS));
        assert!(needs(170_000, Some(200_000), 85, DEFAULT_CAP_TOKENS));
    }

    #[test]
    fn the_cap_can_be_raised_lowered_or_removed() {
        assert_eq!(threshold(Some(1_000_000), 85, 400_000), Some(400_000));
        assert_eq!(threshold(Some(1_000_000), 85, 100_000), Some(100_000));
        // 0 = no absolute cap: the percent alone.
        assert_eq!(threshold(Some(1_000_000), 85, 0), Some(850_000));
        // 0 percent still means never, whatever the cap.
        assert_eq!(threshold(Some(1_000_000), 0, 100_000), None);
        assert!(!needs(999_999, Some(1_000_000), 0, 100_000));
    }

    #[test]
    fn an_unknown_window_falls_back_to_the_absolute_cap() {
        assert_eq!(threshold(None, 85, DEFAULT_CAP_TOKENS), Some(200_000));
        // No cap set: still the default, never "no threshold".
        assert_eq!(threshold(None, 85, 0), Some(DEFAULT_CAP_TOKENS));
        // An explicit cap wins over the default.
        assert_eq!(threshold(None, 85, 100_000), Some(100_000));
        // A zero window counts as unknown.
        assert_eq!(threshold(Some(0), 85, 0), Some(DEFAULT_CAP_TOKENS));
        // 0 percent still means never.
        assert_eq!(threshold(None, 0, 100_000), None);
        assert!(needs(DEFAULT_CAP_TOKENS, None, 85, 0));
        // No window, so no share to report.
        assert_eq!(effective_percent(None, 85, 0), None);
    }

    struct CacheHost;

    #[async_trait::async_trait]
    impl crate::host::Host for CacheHost {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            vec![crate::host::ModelInfo { id: "mock".into(), name: "Mock".into(), effort: None }]
        }
        async fn model_client(&self, _: &str) -> Result<crate::host::ModelClient, String> {
            Err("not used".into())
        }
        fn data_dir(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn settings(&self) -> crate::host::Settings {
            crate::host::Settings { stable_prefix: true, ..Default::default() }
        }
    }

    fn cache_client() -> ModelClient {
        let mut cfg = patchbay_llm::Config::new(patchbay_llm::WireFormat::Anthropic, "http://localhost", "mock");
        cfg.key = Some("test-key".into());
        ModelClient { client: patchbay_llm::Client::new(cfg), system_prefix: Vec::new(), context_window: None, auto_compact_percent: None, auto_compact_cap: None, plan_guarded: false, chatgpt: None, on_unauthorized: None }
    }

    fn cache_session(mode: crate::session::Mode) -> Arc<Session> {
        let (a, b) = tokio::io::duplex(1024);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        Session::new("compact-cache-test".into(), std::env::temp_dir(), Arc::new(CacheHost), peer, "mock".into(), mode)
    }

    /// Compaction must reuse the prompt cache: its request is a normal turn's request with the
    /// ask appended, so every system block, tool and message before the ask is byte-identical.
    #[tokio::test]
    async fn the_compaction_request_reuses_the_turn_prefix() {
        let session = cache_session(crate::session::Mode::Default);
        let mc = cache_client();
        let history = vec![Message::user("first"), Message::assistant("reply"), Message::user("second")];
        let turn = request(&session, &mc, history.clone()).await;
        let mut asked = history.clone();
        asked.push(Message::user("summarize"));
        let compaction = request(&session, &mc, asked).await;
        assert_eq!(compaction.system, turn.system);
        assert_eq!(compaction.tools, turn.tools);
        assert_eq!(compaction.cache_key, turn.cache_key);
        assert_eq!(compaction.messages[..history.len()], history[..]);
        assert_eq!(compaction.messages.len(), history.len() + 1);
        // The cached system block still carries the provider's cache breakpoint.
        assert_eq!(compaction.system[0].cache, patchbay_llm::Cache::Breakpoint);
    }

    async fn read_test_request(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut reader = BufReader::new(sock);
            let mut headers = String::new();
            let mut limited = (&mut reader).take(16 * 1024);
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(limited.read_line(&mut headers).await.unwrap(), 0, "incomplete request headers");
            }
            let length = headers.lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("request content length");
            assert!(length <= 64 * 1024, "test request body too large");
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            headers.push_str(std::str::from_utf8(&body).unwrap());
            headers
        })
        .await
        .expect("timed out reading test request")
    }

    /// A compaction request meets the same prefix-mismatch 400 as a turn: it is asked again once
    /// with drop_block, so /compact does not leave the session stuck.
    #[tokio::test]
    async fn compaction_retries_a_prefix_mismatch_once() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = sent.clone();
        tokio::spawn(async move {
            let ok = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":3}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
            let bad = r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking block is bound to a different conversation"}}"#;
            for (status, body) in [(400, bad), (200, ok)] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let request = read_test_request(&mut sock).await;
                seen.lock().unwrap().push(request);
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let session = cache_session(crate::session::Mode::Default);
        let mut mc = cache_client();
        let mut cfg = patchbay_llm::Config::new(patchbay_llm::WireFormat::Anthropic, format!("http://127.0.0.1:{port}/v1"), "claude-opus-5-6");
        cfg.key = Some("k".into());
        cfg.max_retries = 0;
        mc.client = patchbay_llm::Client::new(cfg);
        let req = request(&session, &mc, vec![Message::user("summarize")]).await;
        let res = mc.complete(&req, &tokio_util::sync::CancellationToken::new(), |_| {}).await;
        assert!(res.is_ok(), "{res:?}");
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert!(!sent[0].contains("drop_block") && sent[1].contains("drop_block") && sent[1].contains("thinking-binding-controls-2026-08-01"));
    }

    /// The plan reminder is the turn's to deliver once: compaction must leave its flag alone.
    #[tokio::test]
    async fn compaction_does_not_consume_the_plan_reminder() {
        use std::sync::atomic::Ordering;
        let session = cache_session(crate::session::Mode::Plan);
        let mc = cache_client();
        assert!(!session.plan_noted.load(Ordering::Relaxed));
        let _ = request(&session, &mc, vec![Message::user("summarize")]).await;
        assert!(!session.plan_noted.load(Ordering::Relaxed));
    }

    /// The fallback for a compaction request that does not fit: trimmed history, ask last, and
    /// no tools, so it stays as small as the summarizer can make it.
    #[test]
    fn the_trimmed_request_is_smaller_and_ends_with_the_ask() {
        let mc = cache_client();
        let call = ToolCall { id: "1".into(), name: "Read".into(), arguments: serde_json::json!({}), signature: None };
        let history = vec![
            Message::with_parts(Role::User, vec![Part::Image { mime: "image/png".into(), data: "AAAA".into() }, Part::Text("look".into())]),
            Message::with_parts(Role::Assistant, vec![Part::Reasoning { text: "hm".into(), signature: None, opaque: None }, Part::ToolCall(call.clone())]),
            Message::with_parts(Role::User, vec![Part::ToolResult(ToolResult::text(&call, "x".repeat(20_000), false))]),
        ];
        let request = trimmed_request(&mc, &history, "summarize".into());
        assert!(request.tools.is_empty());
        assert_eq!(request.messages.last(), Some(&Message::user("summarize")));
        assert_eq!(request.messages[0].parts[0], Part::Text("[image]".into()));
        assert_eq!(request.messages[1].parts.len(), 1); // reasoning dropped
        match &request.messages[2].parts[0] {
            Part::ToolResult(r) => assert!(r.joined_text().len() <= 600, "actual len: {}", r.joined_text().len()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_kept_tail_loses_its_thinking_blocks() {
        let call = ToolCall { id: "1".into(), name: "Read".into(), arguments: serde_json::json!({}), signature: None };
        let signed = Part::Reasoning { text: "t".into(), signature: Some("sig".into()), opaque: None };
        let opaque = Part::Reasoning { text: String::new(), signature: None, opaque: Some(serde_json::json!({"type": "redacted_thinking"})) };
        let tail = vec![
            Message::user("prompt"),
            Message::with_parts(Role::Assistant, vec![signed.clone(), opaque.clone(), Part::ToolCall(call.clone())]),
            Message::with_parts(Role::Assistant, vec![signed]),
        ];
        let out = strip_reasoning(tail);
        assert_eq!(out.len(), 2, "a message of only thinking is dropped");
        assert_eq!(out[1].parts, vec![Part::ToolCall(call)]);
    }

    #[test]
    fn shrinks_aggressively_on_overflow() {
        let call = ToolCall { id: "1".into(), name: "Read".into(), arguments: serde_json::json!({}), signature: None };
        let history = vec![
            Message::with_parts(Role::User, vec![Part::Text("initial user request".into())]),
            Message::with_parts(
                Role::Assistant,
                vec![Part::Reasoning { text: "thinking".into(), signature: None, opaque: None }, Part::ToolCall(call.clone())],
            ),
            Message::with_parts(Role::User, vec![Part::ToolResult(ToolResult::text(&call, "x".repeat(50_000), false))]),
        ];
        let s = shrink_overflow(&history);
        assert_eq!(s[0].parts[0], Part::Text("initial user request".into()));
        assert_eq!(s[1].parts.len(), 1); // reasoning dropped, tool call kept
        match &s[2].parts[0] {
            Part::ToolResult(r) => {
                // Clipped to OVERFLOW_RESULT_CHARS (400) + middle clip indicator
                assert!(r.joined_text().len() <= 600, "actual len: {}", r.joined_text().len());
            }
            other => panic!("{other:?}"),
        }
    }
}

#[cfg(test)]
mod image_budget_tests {
    use super::*;
    use patchbay_llm::{Role, ToolCall, ToolResult};

    fn read(path: &str, data: &str) -> Vec<Message> {
        let call = ToolCall { id: path.into(), name: "Read".into(), arguments: serde_json::json!({}), signature: None };
        let mut r = ToolResult::text(&call, &format!("Image {path} (3 bytes):"), false);
        r.content.push(Part::Image { mime: "image/png".into(), data: data.into() });
        let thinking = Part::Reasoning { text: "t".into(), signature: Some(format!("sig-{path}")), opaque: None };
        vec![
            Message::with_parts(Role::Assistant, vec![thinking, Part::ToolCall(call)]),
            Message::with_parts(Role::User, vec![Part::ToolResult(r)]),
        ]
    }

    fn history() -> Vec<Message> {
        ["a.png", "b.png", "c.png"].iter().flat_map(|p| read(p, "xxxx")).collect()
    }

    #[test]
    fn under_budget_is_untouched() {
        let mut m = history();
        let before = serde_json::to_string(&m).unwrap();
        assert_eq!(evict_old_images(&mut m, 12), 0);
        assert_eq!(serde_json::to_string(&m).unwrap(), before);
        assert!(before.contains("sig-a.png") && before.contains("sig-c.png"), "{before}");
    }

    #[test]
    fn over_budget_evicts_oldest_keeps_newest_and_fires_once() {
        let mut m = history();
        assert_eq!(evict_old_images(&mut m, 8), 2);
        let json = serde_json::to_string(&m).unwrap();
        assert!(json.contains("[earlier image omitted: a.png]"), "{json}");
        assert!(json.contains("[earlier image omitted: b.png]"), "{json}");
        assert_eq!(image_bytes(&m), 4);
        assert!(!json.contains("omitted: c.png"));
        let after = json;
        assert_eq!(evict_old_images(&mut m, 8), 0, "second call must be a no-op");
        assert_eq!(serde_json::to_string(&m).unwrap(), after);
    }

    #[test]
    fn evicts_as_many_as_needed() {
        let mut m = history();
        assert_eq!(evict_old_images(&mut m, 4), 2);
        assert_eq!(image_bytes(&m), 4);
    }

    #[test]
    fn eviction_drops_only_prefix_bound_thinking() {
        let signed = Part::Reasoning { text: "thinking".into(), signature: Some("sig".into()), opaque: None };
        let opaque = |kind| Part::Reasoning {
            text: String::new(),
            signature: None,
            opaque: Some(serde_json::json!({"type": kind})),
        };
        let removed = vec![signed, opaque("thinking"), opaque("redacted_thinking")];
        let kept = vec![
            Part::Reasoning { text: "keep this".into(), signature: None, opaque: None },
            opaque("server_tool_use"),
            opaque("web_search_tool_result"),
            opaque("reasoning"),
        ];
        let before = Message::with_parts(Role::Assistant, removed.clone());
        let mut m = vec![before.clone()];
        m.extend(read("old.png", "xxxx"));
        m[2].parts.extend(removed.clone());
        m[2].parts.extend(kept.clone());
        m.push(Message::with_parts(Role::Assistant, removed));
        m.extend(read("new.png", "xxxx"));

        assert_eq!(evict_old_images(&mut m, 6), 1);
        assert_eq!(m[0], before);
        assert_eq!(&m[2].parts[1..], kept.as_slice());
        assert!(m[3].parts.is_empty());
        assert_eq!(m.len(), 6);
    }

    #[test]
    fn eviction_leaves_room_for_a_small_image() {
        let mut m = history();
        evict_old_images(&mut m, 8);
        m.extend(read("d.png", "xx"));
        let before = m.clone();
        assert_eq!(evict_old_images(&mut m, 8), 0);
        assert_eq!(m, before);
    }

    #[test]
    fn eviction_keeps_the_newest_image_above_the_target() {
        let mut m = read("old.png", "xxxx");
        m.extend(read("middle.png", "xx"));
        m.extend(read("new.png", "xxxxxxxxxx"));

        assert_eq!(evict_old_images(&mut m, 12), 2);
        assert_eq!(image_bytes(&m), 10);
        assert_eq!(m.last(), read("new.png", "xxxxxxxxxx").last());
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use crate::session::{Mode, prompts_of, restore};
    use crate::store::{effective, fork_entries};
    use patchbay_llm::{Role, ToolCall, ToolResult};
    use serde_json::json;

    struct ScriptHost {
        url: String,
        data: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl crate::host::Host for ScriptHost {
        fn models(&self) -> Vec<crate::host::ModelInfo> {
            vec![crate::host::ModelInfo { id: "mock".into(), name: "Mock".into(), effort: None }]
        }
        async fn model_client(&self, _: &str) -> Result<ModelClient, String> {
            let mut cfg = patchbay_llm::Config::new(patchbay_llm::WireFormat::Anthropic, &self.url, "mock");
            cfg.key = Some("k".into());
            cfg.max_retries = 0;
            Ok(ModelClient { client: patchbay_llm::Client::new(cfg), system_prefix: Vec::new(), context_window: None, auto_compact_percent: None, auto_compact_cap: None, plan_guarded: false, chatgpt: None, on_unauthorized: None })
        }
        fn data_dir(&self) -> std::path::PathBuf {
            self.data.clone()
        }
    }

    /// A text reply that ended for `stop`.
    fn reply(text: &str, stop: &str) -> (u16, String) {
        let events = [
            json!({"type": "message_start", "message": {"model": "mock", "usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "message_delta", "delta": {"stop_reason": stop}}),
            json!({"type": "message_stop"}),
        ];
        (200, events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect())
    }

    /// Serves `script`, one reply per request; the counter says how many requests came.
    async fn session_with(script: Vec<(u16, String)>, dir: &std::path::Path) -> (Arc<Session>, ModelClient, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            for (status, body) in script {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n @ 1..) = sock.read(&mut buf).await else { break };
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
                    let Some(end) = text.find("\r\n\r\n") else { continue };
                    let length = text[..end].lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse::<usize>().ok()).unwrap_or(0);
                    if got.len() >= end + 4 + length {
                        break;
                    }
                }
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let head = format!("HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all((head + &body).as_bytes()).await;
            }
        });
        let (a, b) = tokio::io::duplex(1 << 16);
        let (peer, _incoming) = crate::rpc::connect(a, b);
        let host = Arc::new(ScriptHost { url, data: dir.to_path_buf() });
        let mc = crate::host::Host::model_client(host.as_ref(), "mock").await.unwrap();
        let session = Session::new("s".into(), dir.to_path_buf(), host, peer, "mock".into(), Mode::Default);
        (session, mc, count)
    }

    async fn push(session: &Session, m: Message) {
        session.store.append(&Entry::Msg { m: m.clone() });
        session.state.lock().await.messages.push(m);
    }

    /// Two old messages, then a turn of a prompt, a tool call and its result.
    async fn fill(session: &Session) {
        let call = ToolCall { id: "c1".into(), name: "Read".into(), arguments: json!({}), signature: None };
        let thinking = Part::Reasoning { text: "t".into(), signature: Some("sig".into()), opaque: None };
        push(session, Message::user("old")).await;
        push(session, Message::assistant("older reply")).await;
        push(session, Message::user("this turn")).await;
        push(session, Message::with_parts(Role::Assistant, vec![thinking, Part::ToolCall(call.clone())])).await;
        push(session, Message::with_parts(Role::User, vec![Part::ToolResult(ToolResult::text(&call, "ok", false))])).await;
    }

    async fn live(session: &Session) -> Vec<Message> {
        session.state.lock().await.messages.clone()
    }

    #[tokio::test]
    async fn an_overflow_compaction_reloads_as_it_was_in_memory() {
        let dir = crate::test_dir::TestDir::new("overflow-reload");
        let (session, mc, _) = session_with(vec![reply("summary", "end_turn")], &dir).await;
        fill(&session).await;
        compact_overflow(&session, &mc, 2, false, &CancellationToken::new()).await.unwrap();
        let messages = live(&session).await;
        assert_eq!(messages.len(), 4);
        let restored = restore(&session.store.load()).messages;
        assert_eq!(restored, messages);
        assert!(matches!(&restored[2].parts[..], [Part::ToolCall(c)] if c.id == "c1"));
        assert!(matches!(&restored[3].parts[..], [Part::ToolResult(r)] if r.call_id == "c1" && !r.is_error));
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(|m| if m.text().starts_with(SUMMARY_MARK) { "summary".into() } else { m.text() }).collect()
    }

    /// The media a "request too large" compaction dropped stays dropped after a reload, and the
    /// first turn's kept prompt is stored too.
    #[tokio::test]
    async fn the_shrunk_tail_and_a_first_turns_prompt_reload_too() {
        let dir = crate::test_dir::TestDir::new("overflow-reload-shapes");
        let (session, mc, _) = session_with(vec![reply("one", "end_turn"), reply("two", "end_turn")], &dir).await;
        let image = Part::Image { mime: "image/png".into(), data: "QUJD".into() };
        push(&session, Message::with_parts(Role::User, vec![Part::Text("look".into()), image])).await;
        push(&session, Message::assistant("a step")).await;
        compact_overflow(&session, &mc, 0, true, &CancellationToken::new()).await.unwrap();
        let messages = live(&session).await;
        assert_eq!(messages.len(), 2);
        assert!(!serde_json::to_string(&messages).unwrap().contains("QUJD"));
        assert_eq!(restore(&session.store.load()).messages, messages);
        // A second compaction replaces what the first one kept.
        compact(&session, &mc, None, &CancellationToken::new()).await.unwrap();
        let messages = live(&session).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(restore(&session.store.load()).messages, messages);
    }

    /// A rewind and a fork count the kept messages: at a later prompt, at the summary's edge, and
    /// among the kept messages (a reload makes the kept prompt a rewind point).
    #[tokio::test]
    async fn rewinds_and_forks_after_an_overflow_compaction_count_the_kept_tail() {
        let dir = crate::test_dir::TestDir::new("overflow-rewind");
        let (session, mc, _) = session_with(vec![reply("summary", "end_turn")], &dir).await;
        fill(&session).await;
        compact_overflow(&session, &mc, 2, false, &CancellationToken::new()).await.unwrap();
        for m in [Message::assistant("done"), Message::user("next"), Message::assistant("reply")] {
            push(&session, m).await;
        }
        let messages = live(&session).await;
        let entries = session.store.load();
        let points: Vec<usize> = prompts_of(&restore(&entries).messages).iter().map(|p| p.msg_index).collect();
        assert_eq!(points, [1, 5], "the kept prompt and the next one");
        // From 1: the summary is no prompt, so no rewind point sits before it.
        for len in 1..=messages.len() {
            let mut cut = entries.clone();
            cut.push(Entry::Truncate { len });
            // Through `restore` as well: it answers the call a cut leaves open.
            let expected = restore(&messages[..len].iter().map(|m| Entry::Msg { m: m.clone() }).collect::<Vec<_>>()).messages;
            assert_eq!(restore(&cut).messages, expected, "rewind to {len}");
            assert_eq!(restore(&fork_entries(&entries, Some(len))).messages, expected, "fork at {len}");
            // What is written after the rewind goes on from there, and can be rewound again.
            cut.push(Entry::Msg { m: Message::user("again") });
            assert_eq!(texts(&restore(&cut).messages).last().unwrap(), "again");
            cut.push(Entry::Truncate { len });
            assert_eq!(restore(&cut).messages, expected, "second rewind to {len}");
        }
        assert_eq!(restore(&fork_entries(&entries, None)).messages, messages);
    }

    /// A refusal takes messages out from the end, the kept ones included; a later rewind counts
    /// what is left.
    #[test]
    fn a_rollback_reaches_into_the_kept_tail() {
        let msg = |t: &str| Entry::Msg { m: Message::user(t) };
        let kept = vec![Message::user("k1"), Message::user("k2"), Message::user("k3")];
        let mut entries = vec![
            msg("old"),
            Entry::Compacted { summary: Message::user("s"), kept },
            msg("m"),
            Entry::Notice { kind: "refusal".into(), text: "no".into(), details: None, rollback: 3 },
        ];
        assert_eq!(texts(&restore(&entries).messages), ["s", "k1"]);
        entries.extend([msg("n1"), msg("n2")]);
        assert_eq!(texts(&restore(&entries).messages), ["s", "k1", "n1", "n2"]);
        let at = |len| {
            let mut e = entries.clone();
            e.push(Entry::Truncate { len });
            texts(&restore(&e).messages)
        };
        assert_eq!(at(3), ["s", "k1", "n1"]);
        assert_eq!(at(2), ["s", "k1"]);
        assert_eq!(at(1), ["s"]);
        // The replay shows the summary once and does not repeat the kept messages.
        let shown = effective(&entries).iter().flat_map(crate::session::entry_updates).filter(|u| u.to_string().contains("k1")).count();
        assert_eq!(shown, 0);
    }

    #[test]
    fn compaction_lines_load_across_builds() {
        let old = json!({"t": "compacted", "summary": Message::user("s")}).to_string();
        assert!(matches!(serde_json::from_str::<Entry>(&old).unwrap(), Entry::Compacted { kept, .. } if kept.is_empty()));
        // An ordinary compaction writes the line an older build wrote.
        let plain = serde_json::to_string(&Entry::Compacted { summary: Message::user("s"), kept: Vec::new() }).unwrap();
        assert!(!plain.contains("kept"), "{plain}");
        // An older build reads a line with the new field as the summary alone.
        #[derive(serde::Deserialize)]
        #[serde(tag = "t", rename_all = "snake_case")]
        enum Old {
            Compacted { summary: Message },
        }
        let new = serde_json::to_string(&Entry::Compacted { summary: Message::user("s"), kept: vec![Message::user("k")] }).unwrap();
        let Old::Compacted { summary } = serde_json::from_str(&new).unwrap();
        assert_eq!(summary.text(), "s");
    }

    fn assert_untouched(session: &Session, now: &[Message], before: &[Message]) {
        assert_eq!(now, before);
        let entries = session.store.load();
        assert!(!entries.iter().any(|e| matches!(e, Entry::Compacted { .. })));
    }

    #[tokio::test]
    async fn a_cut_off_summary_leaves_the_history_alone() {
        // Also when the trimmed second request is the one that gets the cut-off reply.
        for script in [vec![reply("half a summ", "max_tokens")], vec![(413, String::new()), reply("half a summ", "max_tokens")]] {
            let dir = crate::test_dir::TestDir::new("compact-cut-off");
            let requests = script.len();
            let (session, mc, count) = session_with(script, &dir).await;
            fill(&session).await;
            let before = live(&session).await;
            let err = compact(&session, &mc, None, &CancellationToken::new()).await.unwrap_err();
            assert!(err.contains("cut off at the model's output token limit"), "{err}");
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), requests);
            assert_untouched(&session, &live(&session).await, &before);
        }
    }

    /// The whole turn: overflow, a cut-off summary, then an error the user sees and no more requests.
    #[tokio::test]
    async fn a_cut_off_overflow_summary_ends_the_turn_with_an_error() {
        let dir = crate::test_dir::TestDir::new("overflow-cut-off");
        // The replies after the second are there for a turn that wrongly goes on.
        let script = vec![(413, String::new()), reply("half a summ", "max_tokens"), reply("done", "end_turn"), reply("done", "end_turn")];
        let (session, _, count) = session_with(script, &dir).await;
        fill(&session).await;
        push(&session, Message::assistant("done")).await;
        let before = live(&session).await;
        let prompt = json!([{"type": "text", "text": "next prompt"}]);
        let err = crate::turn::run_turn(session.clone(), &prompt, CancellationToken::new()).await.unwrap_err().to_string();
        assert!(err.contains("compaction failed") && err.contains("cut off at the model's output token limit") && err.contains("413"), "{err}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        let now = live(&session).await;
        assert!(now.last().unwrap().text().starts_with("next prompt"), "{now:?}");
        assert_untouched(&session, &now[..now.len() - 1], &before);
        assert_eq!(restore(&session.store.load()).messages, now);
    }
}
