/**
 * Run: node --experimental-strip-types src/lib/roles.selftest.ts
 *
 * Proves the standalone-role helpers: the takeover picker lists only the user's own live sessions,
 * restart is blocked (with a reason) once the role is deleted, and the confirm text says the CURRENT
 * role text is used. Also scans the shipped example roles for references to one user's local setup.
 */
import { restartBlocked, restartBody, takeoverCandidates } from "./roles.ts";
import { ROLE_TEMPLATES } from "./roleTemplates.ts";
import type { CodeSession, LibraryRole } from "./ipc.ts";

function assert(cond: boolean, what: string) {
  if (!cond) throw new Error(`roles selftest failed: ${what}`);
}

const s = (id: string, updatedAt: number, archivedAt: number | null = null) =>
  ({ id, updatedAt, archivedAt }) as unknown as CodeSession;
const picked = takeoverCandidates([s("a", 1), s("b", 3), s("c", 2, 99), s("self", 9)], "self").map((x) => x.id);
assert(picked.join() === "b,a", `picker keeps live sessions, newest first, minus the new one: ${picked}`);

const role: LibraryRole = { id: "r1", name: "Desk", prompt: "p", takeover: true, updatedAt: 1 };
assert(restartBlocked({ roleId: "r1" }, [role]) === null, "restart allowed while the role exists");
assert(!!restartBlocked({ roleId: "gone" }, [role]), "restart blocked once the role is deleted, with a reason");
assert(!!restartBlocked({ roleId: null }, [role]), "restart blocked with no role");
assert(restartBody(role).includes("CURRENT text") && restartBody(role).includes("Desk"), "dialog says the current text is used");

// Source: David's rule (2026-12-05): shipped role text names only Patchbay features and generic tools. The classes
// (home paths, skills dirs, skill files, numbered standards, local command wrappers) are the Rust scan's in
// src-tauri/src/teams.rs `assert_portable_shipped_text`, which also scans these files; this is the cheap early check.
const banned = [/~\//, /\$HOME/i, /\/users\//i, /\/skills\//i, /skill\.md/i, /adr-\d/i, /\.hub\b/i, /\bdesk (cli|ledger)\b/i, /\brtk\b/i];
assert(ROLE_TEMPLATES.length >= 2 && ROLE_TEMPLATES.some((t) => t.takeover), "templates include a takeover (desk) role");
for (const t of ROLE_TEMPLATES) {
  for (const re of banned) assert(!re.test(`${t.name}\n${t.blurb}\n${t.prompt}`), `${t.id} matches ${re}`);
}
console.log("roles selftest ok");
