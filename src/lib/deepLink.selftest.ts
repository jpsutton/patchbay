/**
 * Run: node --experimental-strip-types src/lib/deepLink.selftest.ts
 */
import {
  hasDeepLinkNavigated,
  normalizeUuid,
  openDeepLinkSessionWith,
  parseSessionDeepLink,
  resetDeepLinkNavigated,
} from "./deepLinkLogic.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`deepLink.selftest: ${msg}`);
}

const VALID_ID = "00000000-0000-4000-8000-000000000001";
const FIXTURE_ID = "e2a1b3c4-5d6e-7f8a-9b0c-1d2e3f4a5b6c";

assert(parseSessionDeepLink(`patchbay://session/${VALID_ID}`) === VALID_ID, "accepts valid lowercase v4");
assert(
  parseSessionDeepLink("PATCHBAY://SESSION/00000000-0000-4000-8000-0000000000AB") ===
    "00000000-0000-4000-8000-0000000000ab",
  "normalizes uppercase scheme/host/hex",
);
assert(parseSessionDeepLink(`patchbay://session/${FIXTURE_ID}`) === FIXTURE_ID, "accepts fixture UUID");

for (const bad of [
  "",
  "   ",
  "not a url",
  `https://session/${VALID_ID}`,
  `patchbay://chat/${VALID_ID}`,
  `patchbay:///session/${VALID_ID}`,
  "patchbay://session",
  "patchbay://session/",
  `patchbay://session/${VALID_ID}/`,
  `patchbay://session/${VALID_ID}/extra`,
  `patchbay://user:pass@session/${VALID_ID}`,
  `patchbay://session:4420/${VALID_ID}`,
  `patchbay://session/${VALID_ID}?`,
  `patchbay://session/${VALID_ID}?foo=bar`,
  `patchbay://session/${VALID_ID}#hash`,
  "patchbay://session/00000000000040008000000000000001",
  `patchbay://session/{${VALID_ID}}`,
  `patchbay://session/urn:uuid:${VALID_ID}`,
  "patchbay://session/..%2f..%2fetc%2fpasswd",
  "patchbay://session/'; DROP TABLE code_sessions;--",
]) {
  assert(parseSessionDeepLink(bad) === null, `must reject ${JSON.stringify(bad)}`);
}

assert(normalizeUuid(` ${VALID_ID}`) === null, "rejects leading whitespace");
assert(normalizeUuid(`${VALID_ID}
`) === null, "rejects trailing newline");

// Selection orchestration:
// 1. Existing session opens directly without extra refresh.
resetDeepLinkNavigated();
{
  let refreshed = 0;
  let opened: string | null = null;
  const toasts: string[] = [];
  const ok = await openDeepLinkSessionWith(VALID_ID.toUpperCase(), {
    hasSession: (id) => id === VALID_ID,
    refreshSessions: async () => { refreshed++; },
    openSession: (id) => { opened = id; },
    notifyMissing: (m) => { toasts.push(m); },
  });
  assert(ok === true, "opens cached session");
  assert(refreshed === 0, "no unnecessary refresh");
  assert(opened === VALID_ID, "normalizes UUID before selectCodeSession");
  assert(toasts.length === 0, "no error toast on success");
  assert(hasDeepLinkNavigated() === true, "marks startup deep-link navigation");
}

// 2. Cold start / newly created session: refreshes once, then opens.
resetDeepLinkNavigated();
{
  const sessions = new Set<string>();
  let opened: string | null = null;
  const ok = await openDeepLinkSessionWith(FIXTURE_ID, {
    hasSession: (id) => sessions.has(id),
    refreshSessions: async () => { sessions.add(FIXTURE_ID); },
    openSession: (id) => { opened = id; },
    notifyMissing: () => {},
  });
  assert(ok === true && opened === FIXTURE_ID, "refreshes then selects newly loaded session");
}

// 3. Missing / deleted session: fails cleanly, never calls openSession.
resetDeepLinkNavigated();
{
  let opened = false;
  const toasts: string[] = [];
  const ok = await openDeepLinkSessionWith(VALID_ID, {
    hasSession: () => false,
    refreshSessions: async () => {},
    openSession: () => { opened = true; },
    notifyMissing: (m) => { toasts.push(m); },
  });
  assert(ok === false, "missing session returns false");
  assert(!opened, "must not select missing session");
  assert(toasts.length === 1, "surfaces clean toast");
}

// 4. Invalid UUID: no-ops before refresh or navigation.
resetDeepLinkNavigated();
{
  let refreshed = false;
  let opened = false;
  const ok = await openDeepLinkSessionWith("../bad", {
    hasSession: () => true,
    refreshSessions: async () => { refreshed = true; },
    openSession: () => { opened = true; },
    notifyMissing: () => {},
  });
  assert(ok === false && !refreshed && !opened && !hasDeepLinkNavigated(), "malformed ID is a total no-op");
}

console.log("deepLink.selftest: ok");
