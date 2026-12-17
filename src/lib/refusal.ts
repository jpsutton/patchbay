import type { Entry } from "./store";

/** What the agent says about a provider refusal (`_meta.stopDetails`, already sanitized there).
 *  Server text all the same: it is only ever rendered as text. */
export type StopDetails = { category?: string; explanation?: string; recommended_model?: string };

/** The line shown for a refusal; the same wording the agent writes into its transcript notice. */
export function refusalText(d?: StopDetails | null): string {
  let text = "The model declined this request.";
  if (d?.category) text = `The model declined this request (${d.category}).`;
  if (d?.explanation) text = `${text} ${d.explanation}`;
  return text;
}

/** The transcript entry for a refusal that just ended a live turn. */
export function refusalEntry(d?: StopDetails | null): Entry {
  return { kind: "notice", noticeKind: "refusal", text: refusalText(d), recommendedModel: d?.recommended_model };
}

/** The entry for a replayed `notice` update. */
export function noticeEntry(u: { kind?: string; text?: string; details?: StopDetails | null; content?: { text?: string } }): Entry {
  const kind = typeof u.kind === "string" ? u.kind : "info";
  return { kind: "notice", noticeKind: kind, text: String(u.text ?? u.content?.text ?? ""), recommendedModel: u.details?.recommended_model };
}
