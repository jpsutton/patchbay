/**
 * The access wording for a phone is the wording David chose (pb-20261202-16): pinned literally.
 * Run: node --experimental-strip-types src/settings/meshScope.selftest.ts
 */
import { DEFAULT_SCOPE_KIND, accessRefusalText, isAccessRefusal, SCOPE_KINDS, foldersTextOf, scopeArg, scopeBadge, scopeKindOf, scopeLines } from "./meshScope.ts";

function assert(ok: unknown, msg: string): asserts ok {
  if (!ok) throw new Error(`meshScope selftest failed: ${msg}`);
}

const Q2 = "This device can read every conversation transcript. Transcripts often contain tokens and secrets.";
const R2 =
  "Can drive only sessions it starts. It can start a session in any folder under your home, and a new session uses your default approval mode, which may let the agent run commands without asking.";
const Q3 =
  "Only these folders. An agent in an allowed folder can still reach the whole computer if its approval mode lets it. Acts only on the computer you are connected to.";
const AGENTS =
  "Can start Grok, OpenCode, Kilo and Patchbay's agent only; other agents' sessions are view-only. Patchbay's agent can read and search the project without asking.";

assert(DEFAULT_SCOPE_KIND === "own", "Own is preselected");
assert(SCOPE_KINDS.includes("all"), "Everything is one click away");
for (const k of SCOPE_KINDS) assert(scopeLines(k).includes(Q2), `${k} shows the transcript warning`);
assert(scopeLines("own").includes(R2) && scopeLines("own").includes(AGENTS), "Own shows R2 and the agent limit");
assert(scopeLines("folders").includes(Q3) && scopeLines("folders").includes(AGENTS), "Folders shows Q3 and the agent limit");
assert(!scopeLines("read").includes(AGENTS) && !scopeLines("all").includes(AGENTS), "the agent limit is for Own and Folders only");

assert(JSON.stringify(scopeArg("own", "")) === '{"arg":"own"}', "own");
assert(JSON.stringify(scopeArg("all", "")) === '{"arg":"all"}', "all");
assert(JSON.stringify(scopeArg("folders", "/a\n\n /b \n")) === '{"arg":"folders:/a;/b"}', "folders joined with semicolons");
assert("error" in scopeArg("folders", "  "), "folders needs one");
assert("error" in scopeArg("folders", "relative/path"), "folders must be absolute");
assert("error" in scopeArg("folders", "/a;b"), "no semicolon inside a path");

assert(scopeKindOf(null) === "all" && scopeKindOf("own") === "own" && scopeKindOf("folders:/a") === "folders", "kinds");
assert(scopeKindOf("future-scope") === "unknown", "an unknown scope never reads as Everything");
assert(scopeBadge("folders:/a;/b") === "Specific folders (2)" && scopeBadge(undefined) === "Everything", "badge");
assert(foldersTextOf("folders:/a;/b") === "/a\n/b" && foldersTextOf("own") === "", "folders text round-trips");
assert(isAccessRefusal("not allowed for this device's access: remote.x isn't available") && !isAccessRefusal("Mac is offline"), "typed refusal");
assert(accessRefusalText("not allowed for this device's access: x") === "Not allowed for this device's access: x" && accessRefusalText("Mac is offline") === "Mac is offline", "typed refusal text");
console.log("meshScope selftest ok");
