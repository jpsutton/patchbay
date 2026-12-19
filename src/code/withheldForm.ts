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
  const texts = [typeof err === "string" ? err : "", ...(tc.content ?? []).map((c) => (c.type === "content" && c.content.type === "text" ? c.content.text : ""))];
  if (!texts.some((t) => t.includes(WITHHELD))) return null;
  return "OpenCode withheld this question: its own guard blocks forms that mention password, secret, token, API key or credential. Not a Patchbay fault. Ask the agent to reword it.";
}
