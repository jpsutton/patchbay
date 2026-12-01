/**
 * Pure validation, parsing, and selection orchestration for `patchbay://session/<uuid>`
 * deep links (`pb-20261110-05`), kept free of store/browser imports so Node selftests run directly.
 */

const CANONICAL_UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

let deepLinkNavigated = false;

export function hasDeepLinkNavigated(): boolean {
  return deepLinkNavigated;
}

export function resetDeepLinkNavigated(): void {
  deepLinkNavigated = false;
}

export function normalizeUuid(raw: string): string | null {
  if (typeof raw !== "string") return null;
  if (raw.trim() !== raw || !CANONICAL_UUID_RE.test(raw)) return null;
  return raw.toLowerCase();
}

/**
 * Parse a `patchbay://session/<uuid>` URL and return the lowercase canonical UUID,
 * or `null` for any malformed, unknown, or hostile input.
 */
export function parseSessionDeepLink(raw: string): string | null {
  if (typeof raw !== "string") return null;
  if (raw.includes("?") || raw.includes("#")) return null;
  try {
    const u = new URL(raw);
    if (u.protocol !== "patchbay:" || u.hostname.toLowerCase() !== "session") return null;
    if (u.port !== "" || u.username !== "" || u.password !== "") return null;
    if (u.search !== "" || u.hash !== "") return null;
    if (!u.pathname.startsWith("/")) return null;
    const id = u.pathname.slice(1);
    if (id.includes("/")) return null;
    return normalizeUuid(id);
  } catch {
    return null;
  }
}

export interface OpenDeepLinkDeps {
  hasSession: (id: string) => boolean;
  refreshSessions: () => Promise<void>;
  openSession: (id: string) => void;
  notifyMissing: (message: string) => void;
}

export async function openDeepLinkSessionWith(rawId: string, deps: OpenDeepLinkDeps): Promise<boolean> {
  const id = normalizeUuid(rawId);
  if (!id) return false;
  deepLinkNavigated = true;
  if (!deps.hasSession(id)) {
    try {
      await deps.refreshSessions();
    } catch {
      deps.notifyMissing("Could not load sessions.");
      return false;
    }
  }
  if (!deps.hasSession(id)) {
    deps.notifyMissing("Session not found.");
    return false;
  }
  deps.openSession(id);
  return true;
}
