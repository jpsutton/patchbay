/** Pure rules for the provider "extra headers and query parameters" editor (pb-20261111-34). */

export interface ExtraRow {
  name: string;
  value: string;
  /** The name came from the backend, so a stored value exists under it. */
  stored: boolean;
}

export interface ExtraEntry {
  name: string;
  value?: string;
}

/** Where the load of a provider's stored names stands. Saving is only allowed after "loaded". */
export type ExtrasLoad = "loading" | "loaded" | "failed";

/**
 * A save sends the whole list and an empty list clears the stored entry, so a save before the names
 * loaded (or after a failed load) would wipe values the user never saw. It is not allowed.
 */
export function canSaveExtras(load: ExtrasLoad, busy: boolean): boolean {
  return load === "loaded" && !busy;
}

/**
 * True when the rows differ from the stored names as they were loaded, so there is something to save: a typed
 * value, a row added with a name or a value, or a stored row removed or renamed. A row added and left blank
 * saves nothing, so it does not count. Before the names load, or after a failed load, nothing is shown and
 * nothing counts as changed.
 */
export function extrasDirty(load: ExtrasLoad, loaded: string[], rows: ExtraRow[]): boolean {
  if (load !== "loaded") return false;
  // A stored row keeps its name (the field is locked), so the stored rows are the loaded names, in order.
  const stored = rows.filter((r) => r.stored);
  if (stored.length !== loaded.length || stored.some((r, i) => r.name !== loaded[i])) return true;
  return rows.some((r) => r.value !== "" || (!r.stored && r.name.trim() !== ""));
}

/** Rows to send: blank rows are dropped, and a blank value means "keep the stored one". */
export function extraEntries(rows: ExtraRow[]): ExtraEntry[] {
  return rows
    .filter((r) => r.name.trim() !== "")
    .map((r) => ({ name: r.name.trim(), value: r.value === "" ? undefined : r.value }));
}
