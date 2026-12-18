/** What to say when the provider served a reply with a different model than the one selected
 *  (`servedModel` on the usage view). The id is the provider's: plain text only. */
export function servedRowText(servedModel: string): string {
  return `${servedModel}. Not the selected model; the cost shown uses the selected model's prices.`;
}

/** The tooltip for the "served by" chip next to the model chip. */
export function servedChipTitle(
  servedModel: string,
  fallback?: { from_model?: string; trigger_category?: string; sticky?: boolean } | null,
): string {
  const why = fallback?.trigger_category ? ` (${fallback.trigger_category})` : "";
  const sticky = fallback?.sticky ? " The provider is keeping this conversation on it." : "";
  return `The provider served the last reply with ${servedModel}${why}, not the model you selected. Your selection is unchanged.${sticky}`;
}
