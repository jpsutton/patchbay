/**
 * Whether an open overlay owns this Escape, so the app must not also stop the running turn.
 * Every modal dialog and menu counts; one inside a hidden (`inert`) view does not.
 */
export function overlayOwnsEscape(root: Pick<Document, "querySelectorAll">): boolean {
  return [...root.querySelectorAll('[aria-modal="true"], [role="menu"]')].some((el) => !el.closest("[inert]"));
}

/**
 * For an overlay whose own Escape listener runs before the app's: marks the key as handled,
 * unless the overlay sits in a hidden (`inert`) view, where the running turn should stop.
 */
export function claimEscape(e: Pick<Event, "preventDefault">, overlay: Pick<Element, "closest"> | null): void {
  if (!overlay?.closest("[inert]")) e.preventDefault();
}
