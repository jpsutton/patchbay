/**
 * Checks for the sidebar's filter, group and sort. One section per row, so one row's check cannot close another's.
 * Run: node --experimental-strip-types src/lib/sessionView.selftest.ts
 */
import { DEFAULT_VIEW, dirOf, folderLayoutKey, folderName, parentLabel, groupByAgent, isDefaultView, matchesView, sortFolders, sortSessions, statusOf, type SessionStatus } from "./sessionView.ts";

function assert(ok: boolean, what: string) {
  if (!ok) throw new Error(`sessionView selftest failed: ${what}`);
}

const folder = { cwd: "/home/alex/src/app/", hostNode: null };
assert(folderLayoutKey(folder) === "/home/alex/src/app", "local folder drops trailing slash");
assert(folderLayoutKey({ ...folder, hostNode: "peer" }) === "peer:/home/alex/src/app", "host distinguishes folders");
assert(dirOf({ cwd: "/" }) === "/" && folderName("/") === "/", "root keeps its label");
assert(folderName("C:\\src\\app\\") === "app", "Windows folder label");
assert(parentLabel(folder.cwd) === "~/src" && parentLabel("/Users/alex/app") === "~/", "short home paths");

interface S {
  id: string;
  agent: string;
  cwd: string;
  updatedAt: number;
}
const s = (id: string, agent: string, cwd: string, updatedAt: number): S => ({ id, agent, cwd, updatedAt });
const all = [
  s("a", "claude-code", "/w/zeta", 30),
  s("b", "codex", "/w/alpha", 10),
  s("c", "claude-code", "/w/alpha", 20),
  s("d", "opencode", "/w/mid", 40),
];
const st: Record<string, SessionStatus> = { a: "ready", b: "needs_you", c: "working", d: "stopped" };
const status = (x: S) => st[x.id];
const ids = (l: S[]) => l.map((x) => x.id).join("");

// --- pb-20261111-42: filter and group by agent type ---
assert(ids(all.filter((x) => matchesView(x, { ...DEFAULT_VIEW, agent: "claude-code" }, status))) === "ac", "agent filter keeps only that agent");
assert(all.every((x) => matchesView(x, DEFAULT_VIEW, status)), "no filter keeps every session");
const groups = groupByAgent(all);
assert(groups.map((g) => g.agent).join() === "claude-code,codex,opencode", "one group per agent, in first-seen order");
assert(ids(groups[0].sessions) === "ac", "a group holds that agent's sessions");
assert(isDefaultView(DEFAULT_VIEW) && !isDefaultView({ ...DEFAULT_VIEW, groupBy: "agent" }), "grouping by agent is not the default view");

// --- pb-20261111-08: sort by folder and by recency ---
assert(ids(sortSessions(all, "recent", status)) === "dacb", "recent: newest first");
assert(ids(sortSessions(all, "oldest", status)) === "bcad", "oldest: oldest first");
assert(ids(sortSessions(all, "folder", status)) === "cbda" , "folder: by folder name, ties newest first");
const folders = [[all[0]], [all[1], all[2]], [all[3]]];
const names = (f: S[][]) => f.map((x) => x[0].cwd.split("/").pop()).join();
assert(names(sortFolders(folders, "manual", status)) === "zeta,alpha,mid", "manual keeps the given folder order");
assert(names(sortFolders(folders, "recent", status)) === "mid,zeta,alpha", "folders by newest session");
assert(names(sortFolders(folders, "oldest", status)) === "alpha,zeta,mid", "folders by oldest session first");
assert(names(sortFolders(folders, "folder", status)) === "alpha,mid,zeta", "folders by name");

// --- pb-20261111-09: filter by session status ---
const row = (o: Partial<Parameters<typeof statusOf>[0]>) => statusOf({ running: false, busy: false, attention: false, stalled: false, ...o });
assert(row({ running: true, attention: true, busy: true }) === "needs_you", "a waiting question wins");
assert(row({ running: true, busy: true, stalled: true }) === "stalled", "stalled beats working");
assert(row({ running: true, busy: true }) === "working", "busy is working");
assert(row({ running: true }) === "ready", "running and idle is ready");
assert(row({}) === "stopped", "not running is stopped, never guessed running");
assert(ids(all.filter((x) => matchesView(x, { ...DEFAULT_VIEW, status: "needs_you" }, status))) === "b", "status filter keeps only that status");
assert(ids(all.filter((x) => matchesView(x, { ...DEFAULT_VIEW, agent: "claude-code", status: "working" }, status))) === "c", "agent and status filters compose");
assert(ids(sortSessions(all, "status", status)) === "bcad", "status sort: needs you, working, ready, stopped");
console.log("sessionView selftest ok");
