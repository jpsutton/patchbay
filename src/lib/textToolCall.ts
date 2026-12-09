import type { Entry } from "./store";

/**
 * A model that writes its tool call as plain text instead of making a real one (pb-20261205-28).
 * The agent sees a normal reply and ends the turn, so the tool never runs. Some models do this
 * now and then in long sessions: the call reaches the transcript as text.
 *
 * A turn counts only when ALL of these hold:
 *   1. it ended with stopReason `end_turn` (not cancelled, max_tokens, error);
 *   2. it ran no tool call (no `tool` entry since the last user message);
 *   3. its last agent text ENDS with tool-call markup, outside a code fence.
 *
 * The markup patterns (keep this list small):
 *   A. `<function=NAME>` then `<parameter=KEY>value</parameter>` blocks, optionally wrapped in
 *      `<tool_call>…</tool_call>`, with nothing else after it. The last `<function=` starts it.
 *      A final block the model never closed counts too.
 *   B. `<tool_call>{ …json… }</tool_call>`: the last `<tool_call>` is followed by a JSON object
 *      and nothing else.
 * A message that mentions this markup and then goes on in prose does not match: text after the
 * markup breaks both patterns.
 */
export function endsWithToolCallMarkup(text: string): boolean {
  const t = text.trimEnd();
  const fenced = (at: number) => (t.slice(0, at).match(/```/g)?.length ?? 0) % 2 === 1;

  const f = t.lastIndexOf("<function=");
  if (f >= 0 && !fenced(f)) {
    const rest = t
      .slice(f)
      .replace(/^<function=[^\s>]+>/, "")
      .replace(/<parameter=[^\s>]+>[\s\S]*?(<\/parameter>|$)/g, "")
      .replace(/<\/function>/g, "")
      .replace(/<\/tool_call>/g, "");
    if (/^\s*$/.test(rest)) return true;
  }

  const c = t.lastIndexOf("<tool_call>");
  if (c >= 0 && !fenced(c)) {
    const body = t
      .slice(c + "<tool_call>".length)
      .replace(/<\/tool_call>\s*$/, "")
      .trim();
    if (body.startsWith("{") && body.endsWith("}")) return true;
  }
  return false;
}

/** True when the turn that just ended wrote a tool call as text (see the rules above). */
export function turnWroteToolCallAsText(entries: Entry[], stopReason: string): boolean {
  if (stopReason !== "end_turn") return false;
  let start = 0;
  for (let i = entries.length - 1; i >= 0; i--) {
    if (entries[i].kind === "user") {
      start = i + 1;
      break;
    }
  }
  let last = "";
  let found = false;
  for (let i = start; i < entries.length; i++) {
    const e = entries[i];
    if (e.kind === "tool") return false;
    if (e.kind === "agent") {
      last = e.text;
      found = true;
    }
  }
  return found && endsWithToolCallMarkup(last);
}

/** What Retry sends: asks for a real call, and nothing else. */
export const TEXT_TOOL_CALL_RETRY_PROMPT =
  "Your last reply wrote a tool call as text, so it did not run. Make the call again as a real tool call.";
