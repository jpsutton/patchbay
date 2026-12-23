/**
 * Whether an open overlay owns this Escape, so the app must not also stop the running turn.
 * Every modal dialog and menu counts; one inside a hidden (`inert`) view does not.
 */
export function overlayOwnsEscape(root: Pick<Document, "querySelectorAll">): boolean {
  return [...root.querySelectorAll('[aria-modal="true"], [role="menu"]')].some((el) => !el.closest("[inert]"));
}
