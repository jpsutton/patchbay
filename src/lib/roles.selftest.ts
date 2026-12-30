/**
 * Run: node --experimental-strip-types src/lib/roles.selftest.ts
 *
 * Proves the standalone-role helpers: the takeover picker lists only the user's own live sessions,
 * restart is blocked (with a reason) once the role is deleted, and the confirm text says the CURRENT
 * role text is used. Also scans the shipped example roles for references to one user's local setup.
 */
import { readFileSync } from "node:fs";
import { LABEL_ONLY_WARNING, effectiveAgent, effectiveModel, offersSetRole, phoneHasFullAccess, restartBlocked, roleChangeMode, restartBody, sessionModelRemoved, staleModelRef, takeoverArg, takeoverCandidates, takeoverLabel } from "./roles.ts";
import { ROLE_TEMPLATES } from "./roleTemplates.ts";
import type { CodeSession, LibraryRole } from "./ipc.ts";

function assert(cond: boolean, what: string) {
  if (!cond) throw new Error(`roles selftest failed: ${what}`);
}

const s = (id: string, updatedAt: number, archivedAt: number | null = null) =>
  ({ id, updatedAt, archivedAt }) as unknown as CodeSession;
const picked = takeoverCandidates([s("a", 1), s("b", 3), s("c", 2, 99), s("self", 9)], "self").map((x) => x.id);
assert(picked.join() === "b,a", `picker keeps live sessions, newest first, minus the new one: ${picked}`);

const role: LibraryRole = { id: "r1", name: "Desk", prompt: "p", takeover: true, agent: null, modelRef: null, updatedAt: 1 };
assert(restartBlocked({ roleId: "r1" }, [role]) === null, "restart allowed while the role exists");
assert(!!restartBlocked({ roleId: "gone" }, [role]), "restart blocked once the role is deleted, with a reason");
assert(!!restartBlocked({ roleId: null }, [role]), "restart blocked with no role");
assert(restartBody(role).includes("CURRENT text") && restartBody(role).includes("Desk"), "dialog says the current text is used");

// pb-20261117-05: a role's defaults prefill New Session, an explicit choice wins, and a stale model is shown, not swapped.
const defaults: LibraryRole = { ...role, agent: "grok", modelRef: "pb-m1" };
assert(effectiveAgent(false, null, defaults, ["grok", "patchbay"], "patchbay") === "grok", "a role's usable agent prefills");
assert(effectiveAgent(false, null, defaults, ["patchbay"], "patchbay") === "patchbay", "an agent not installed here falls back");
assert(effectiveAgent(true, "cursor", defaults, ["grok", "cursor"], "patchbay") === "cursor", "an explicit agent choice wins");
assert(effectiveModel(false, null, defaults, "pb-default") === "pb-m1", "a role's model prefills");
assert(effectiveModel(true, "pb-chosen", defaults, "pb-default") === "pb-chosen", "an explicit model choice wins");
assert(effectiveAgent(false, null, role, ["grok"], "grok") === "grok", "a role without defaults behaves as before");
assert(effectiveModel(false, null, role, "pb-default") === "pb-default", "a role without a model keeps the default");
assert(staleModelRef("pb-gone", [{ id: "pb-m1" }]), "a stale saved model is detected");
assert(!staleModelRef("pb-m1", [{ id: "pb-m1" }]) && !staleModelRef(null, []), "a known or absent model is not stale");

// pb-20261223-06: a stopped session on a removed model asks for another; anything uncertain never blocks sending.
const kept = [{ id: "m1" }];
const gone = { modelRef: "gone", hostNode: "here" };
assert(sessionModelRemoved(gone, { status: "idle" }, kept, "here"), "a stopped session on a removed model is caught");
assert(sessionModelRemoved(gone, { status: "exited" }, kept, "here"), "so is one whose agent exited");
assert(sessionModelRemoved({ ...gone, hostNode: null }, { status: "idle" }, kept, undefined), "a session outside a mesh is local");
assert(!sessionModelRemoved({ ...gone, modelRef: "m1" }, { status: "idle" }, kept, "here"), "a session on a known model is fine");
assert(!sessionModelRemoved({ ...gone, modelRef: null }, { status: "idle" }, kept, "here"), "a session with no saved model is not blocked");
assert(!sessionModelRemoved(gone, { status: "idle" }, [], "here"), "nothing is said while the catalog loads");
assert(!sessionModelRemoved(gone, undefined, kept, "here"), "nothing is said before the session's state is known");
assert(!sessionModelRemoved(gone, { status: "idle", placeholder: true }, kept, "here"), "a placeholder may be a running agent");
assert(!sessionModelRemoved(gone, { status: "ready" }, kept, "here"), "a running agent is not blocked");
assert(!sessionModelRemoved(gone, { status: "idle" }, kept, "elsewhere"), "another computer's session is that computer's call");
assert(!sessionModelRemoved(gone, { status: "idle" }, kept, undefined), "an unknown host is not judged before the mesh loads");

// Source: David's rule (2026-12-05): shipped role text names only Patchbay features and generic tools. The classes
// (home paths, skills dirs, skill files, numbered standards, local command wrappers) are the Rust scan's in
// src-tauri/src/teams.rs `assert_portable_shipped_text`, which also scans these files; this is the cheap early check.
const banned = [/~\//, /\$HOME/i, /\/users\//i, /\/skills\//i, /skill\.md/i, /adr-\d/i, /\.hub\b/i, /\bdesk (cli|ledger)\b/i, /\brtk\b/i];
assert(ROLE_TEMPLATES.length >= 2 && ROLE_TEMPLATES.some((t) => t.takeover), "templates include a takeover (desk) role");
for (const t of ROLE_TEMPLATES) {
  for (const re of banned) assert(!re.test(`${t.name}\n${t.blurb}\n${t.prompt}`), `${t.id} matches ${re}`);
}
console.log("roles selftest ok");

// pb-20261216-15: the takeover option text separates same-titled sessions by folder, age and (remote) computer.
assert(takeoverArg({ takeover: true }, "a") === "a", "a takeover role names its predecessor");
assert(takeoverArg({ takeover: true }, "") === null, "nobody is null");
assert(takeoverArg({ takeover: false }, "a") === null, "a plain role never names one");
assert(takeoverArg(undefined, "a") === null, "no role, no predecessor");

const lab = (cwd: string, host?: string | null) => takeoverLabel({ title: "Fix bug", cwd }, "5 minutes ago", host);
assert(lab("/Users/x/patchbay") === "Fix bug · patchbay · 5 minutes ago", `basename and age: ${lab("/Users/x/patchbay")}`);
assert(lab("/Users/x/other/") !== lab("/Users/x/patchbay"), "same title, different folder differs");
assert(lab("C:\\work\\app") === "Fix bug · app · 5 minutes ago", "windows path basename");
assert(lab("/", null) === "Fix bug · / · 5 minutes ago", "root folder falls back to the path");
assert(lab("/a/b", "Mac Studio").endsWith("· on Mac Studio"), "remote computer named");

// pb-20261216-18: Set role… applies only to a loaded transcript with no user message; unknown is label-only.
assert(roleChangeMode(undefined) === "label", "transcript not loaded is label-only");
assert(roleChangeMode({ entries: [] }) === "apply", "empty loaded transcript applies");
assert(roleChangeMode({ entries: [{ kind: "agent" }, { kind: "info" }] }) === "apply", "no user entry applies");
assert(roleChangeMode({ entries: [{ kind: "user" }] }) === "label", "a user turn is label-only");
assert(roleChangeMode({ entries: [], history: { entries: [] } }) === "label", "collapsed earlier history is label-only");
assert(/not re-applied/.test(LABEL_ONLY_WARNING), "warning says the text is not re-applied");
assert(roleChangeMode({ entries: [], earlier: { entries: [] } }) === "label", "earlier agent's turns count as history");
assert(roleChangeMode({ entries: [], busy: true }) === "label", "busy is label-only");
assert(roleChangeMode({ entries: [], queued: [{}] }) === "label", "queued prompt is label-only");
assert(roleChangeMode({ entries: [], status: "starting" }) === "label", "starting is label-only");
assert(roleChangeMode({ entries: [], busy: false, queued: [], status: "ready", earlier: null }) === "apply", "idle empty session applies");
assert(roleChangeMode({ entries: [{ kind: "image", from: "user" }] }) === "label", "replayed user image is a turn");
assert(roleChangeMode({ entries: [{ kind: "image" }] }) === "apply", "agent image is not a turn");

// pb-20261223-04: "Set role…" and the phone's role picker, by access level. Only an explicit "full" counts.
const phoneMenu = (mesh: { fullAccess?: boolean; gateway?: string | null } | null, over: Partial<Parameters<typeof offersSetRole>[0]> = {}) =>
  offersSetRole({ phone: true, desktop: false, local: false, archived: false, hostNode: "gw", mesh, ...over });
assert(phoneMenu({ fullAccess: true, gateway: "gw" }), "a full-access phone is offered Set role on its computer's session");
assert(!phoneMenu({ fullAccess: false, gateway: "gw" }), "a limited phone or an observer is not");
assert(!phoneMenu({ gateway: "gw" }) && !phoneMenu(null), "unknown access is not full");
assert(!phoneMenu({ fullAccess: "yes" as unknown as boolean, gateway: "gw" }), "nor is anything but true");
assert(!phoneMenu({ fullAccess: true, gateway: "gw" }, { hostNode: "other" }), "a session on another computer: set it there");
assert(!phoneMenu({ fullAccess: true, gateway: null }, { hostNode: null }), "not connected");
assert(!phoneMenu({ fullAccess: true, gateway: "gw" }, { archived: true }), "archived");
assert(!phoneMenu({ fullAccess: false, gateway: "gw" }, { desktop: true, local: true }), "a phone is judged as a phone whatever flags its list passes");
const deskMenu = (over: Partial<Parameters<typeof offersSetRole>[0]>) =>
  offersSetRole({ phone: false, desktop: true, local: true, archived: false, hostNode: "me", mesh: null, ...over });
assert(deskMenu({}) && !deskMenu({ local: false }) && !deskMenu({ teamRole: "lead" }) && !deskMenu({ archived: true }), "the desktop's rule is unchanged");
assert(phoneHasFullAccess({ fullAccess: true }) && !phoneHasFullAccess({}) && !phoneHasFullAccess(undefined), "full access is explicit");
const srcOf = (rel: string) => readFileSync(new URL(rel, import.meta.url), "utf8");
assert(/if \(offersSetRole\([^\n]*\n\s*actions\.push\(\{ label: "Set role…"/.test(srcOf("./itemActions.ts")), "the menu item is behind offersSetRole");
assert(srcOf("../remote/NewSession.tsx").includes("{mayPickRole && (roles.length > 0 || rolesErr) && ("), "the phone's role picker is behind full access");
console.log("roles selftest: phone access ok");
