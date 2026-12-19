import type { AcpToolCall } from "../lib/ipc";

/** Start of the error OpenCode returns, to the agent only, when its own guard withholds a question form. */
const WITHHELD = "The question couldn't be shown to the user in this client";

/**
 * A failed call OpenCode's ACP layer refused to send us as a form: it withholds any form whose
 * field key, title, description or option label mentions password, passphrase, secret, token,
 * API key, credential or private key. Patchbay never sees the form, only the failed call whose
 * error text is this message. Null for any other call.
 */
export function withheldFormNote(tc: AcpToolCall): string | null {
  if (tc.status !== "failed") return null;
  const err = (tc.rawOutput as { error?: unknown } | null | undefined)?.error;
  // The agent's JSON is not checked on the way in: read it defensively so a malformed block can't crash the card.
  const blocks: unknown[] = Array.isArray(tc.content) ? tc.content : [];
  const texts = [err, ...blocks.map((c) => (c as { content?: { text?: unknown } } | null)?.content?.text)];
  if (!texts.some((t) => typeof t === "string" && t.includes(WITHHELD))) return null;
  return "OpenCode withheld this question: its own guard blocks forms that mention password, secret, token, API key or credential. Not a Patchbay fault. Ask the agent to reword it.";
}
