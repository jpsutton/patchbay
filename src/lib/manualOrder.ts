/** A string list in localStorage. Bad JSON or a missing key is an empty list. */
export function loadStringList(key: string): string[] {
  try {
    const v = JSON.parse(localStorage.getItem(key) ?? "[]");
    return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
  } catch {
    return [];
  }
}

export function saveStringList(key: string, values: string[]) {
  try {
    localStorage.setItem(key, JSON.stringify(values));
  } catch {
    /* storage unavailable */
  }
}

/**
 * `keys` in their default order. Keys the saved list has never seen come first, in that order.
 * The rest follow the saved list. Keys in the saved list that aren't in `keys` are not returned;
 * they stay in storage so a folder that drops out of view keeps its place.
 */
export function applyOrder(keys: string[], saved: string[]): string[] {
  const rank = new Map(saved.map((k, i) => [k, i]));
  const fresh = keys.filter((k) => !rank.has(k));
  const known = keys.filter((k) => rank.has(k)).sort((a, b) => rank.get(a)! - rank.get(b)!);
  return [...fresh, ...known];
}
