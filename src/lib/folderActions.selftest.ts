/**
 * Run: node --experimental-strip-types src/lib/folderActions.selftest.ts
 * The folder "+" right-click menu lists agents first, then roles (pb-20261216-17), and starts a role on its own agent when installed.
 */
import { folderActions } from "./folderActions.ts";
import type { AgentInfo, LibraryRole } from "./ipc.ts";

function assert(cond: boolean, what: string) {
  if (!cond) throw new Error(`folderActions selftest failed: ${what}`);
}
const agent = (id: string, available = true) => ({ id, label: id.toUpperCase(), available }) as unknown as AgentInfo;
const role = (id: string, a: string | null = null) => ({ id, name: `Role ${id}`, prompt: "p", takeover: false, agent: a, modelRef: null, updatedAt: 1 }) as unknown as LibraryRole;
const calls: [string | undefined, string | undefined][] = [];
const start = (a?: string, r?: LibraryRole) => calls.push([a, r?.id]);
const menu = (isRemote = false, roles = [role("r1"), role("r2", "grok"), role("r3", "gone")]) =>
  folderActions({ agents: [agent("claude"), agent("grok"), agent("off", false)], roles, defaultAgent: "claude" as never, isRemote, start: start as never });

const labels = menu().map((a) => a.label);
assert(labels.join("|") === "New CLAUDE session (default)|New GROK session|New session with role: Role r1|New session with role: Role r2|New session with role: Role r3", `labels: ${labels}`);
menu().forEach((a) => a.onSelect());
assert(JSON.stringify(calls) === JSON.stringify([["claude", undefined], ["grok", undefined], ["claude", "r1"], ["grok", "r2"], ["claude", "r3"]]), `starts: ${JSON.stringify(calls)}`);
calls.length = 0;
menu(true).slice(2).forEach((a) => a.onSelect());
assert(calls[0][0] === undefined && calls[1][0] === "grok", "remote: the host's own default unless the role's agent is installed there");
assert(menu(false, []).length === 2, "no roles, no role items");
console.log("folderActions selftest ok");
