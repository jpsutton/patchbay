/**
 * How the code sidebar narrows, groups and orders its sessions (pb-20261111-42, -08, -09).
 * Kept free of the store so it runs under `node --experimental-strip-types`.
 */
import type { RowStatus } from "./sessionLive.ts";

/** What a row's lights say, strongest first: the order `status` sorts by. */
export const STATUSES = ["needs_you", "stalled", "working", "ready", "stopped"] as const;
export type SessionStatus = (typeof STATUSES)[number];

export const STATUS_LABELS: Record<SessionStatus, string> = {
  needs_you: "Needs you",
  stalled: "Stalled",
  working: "Working",
  ready: "Ready",
  stopped: "Stopped",
};

/** One status from the row's lights; a silent session is never guessed running. */
export function statusOf(r: RowStatus): SessionStatus {
  if (r.attention) return "needs_you";
  if (r.stalled) return "stalled";
  if (r.busy) return "working";
  return r.running ? "ready" : "stopped";
}

export const SORTS = ["manual", "recent", "oldest", "folder", "status"] as const;
export type SortMode = (typeof SORTS)[number];
export const SORT_LABELS: Record<SortMode, string> = {
  manual: "My order",
  recent: "Most recent",
  oldest: "Oldest",
  folder: "Folder name",
  status: "Status",
};

export type GroupBy = "folder" | "agent";

export interface SessionView {
  /** An agent id, or "" for all. */
  agent: string;
  /** A status, or "" for all. */
  status: SessionStatus | "";
  sort: SortMode;
  groupBy: GroupBy;
}

export const DEFAULT_VIEW: SessionView = { agent: "", status: "", sort: "manual", groupBy: "folder" };

/** True when the view changes what the list shows or how it is ordered. */
export const isDefaultView = (v: SessionView) => v.agent === "" && v.status === "" && v.sort === "manual" && v.groupBy === "folder";

interface Viewable {
  agent: string;
  cwd: string;
  updatedAt: number;
}

export const folderName = (cwd: string): string => cwd.split(/[\\/]/).filter(Boolean).pop() ?? cwd;

/** A session's folder. `/a/b` and `/a/b/` are one folder. */
export function dirOf(s: { cwd: string }): string {
  return s.cwd.length > 1 ? s.cwd.replace(/[\\/]+$/, "") || s.cwd : s.cwd;
}

/** A session's folder's key in the synced layout. It names the computer, so it is the same on every one. */
export function folderLayoutKey(s: { cwd: string; hostNode: string | null }): string {
  return s.hostNode ? `${s.hostNode}:${dirOf(s)}` : dirOf(s);
}

/** Parent path with the user's home directory shortened to ~. */
export function parentLabel(p: string): string {
  const parts = p.split(/[\\/]/).filter(Boolean);
  parts.pop();
  const home = parts.length >= 2 && parts[0] === "home" ? 2 : parts[0] === "Users" ? 2 : 0;
  return (home ? "~/" : "/") + parts.slice(home).join("/");
}

const rank = (s: SessionStatus) => STATUSES.indexOf(s);

export function matchesView<T extends Viewable & { id: string }>(s: T, v: SessionView, status: (s: T) => SessionStatus): boolean {
  return (v.agent === "" || s.agent === v.agent) && (v.status === "" || status(s) === v.status);
}

/** Sessions in `mode`'s order; ties fall back to the newest first. `manual` is the newest first too. */
export function sortSessions<T extends Viewable>(list: T[], mode: SortMode, status: (s: T) => SessionStatus): T[] {
  const newest = (a: T, b: T) => b.updatedAt - a.updatedAt;
  const by: Record<SortMode, (a: T, b: T) => number> = {
    manual: newest,
    recent: newest,
    oldest: (a, b) => a.updatedAt - b.updatedAt,
    folder: (a, b) => folderName(a.cwd).localeCompare(folderName(b.cwd)) || newest(a, b),
    status: (a, b) => rank(status(a)) - rank(status(b)) || newest(a, b),
  };
  return [...list].sort(by[mode]);
}

/** Folders (as session lists) in `mode`'s order. `manual` keeps the order given. */
export function sortFolders<T extends Viewable>(folders: T[][], mode: SortMode, status: (s: T) => SessionStatus): T[][] {
  if (mode === "manual") return folders;
  const newest = (f: T[]) => Math.max(...f.map((s) => s.updatedAt));
  const oldest = (f: T[]) => Math.min(...f.map((s) => s.updatedAt));
  const best = (f: T[]) => Math.min(...f.map((s) => rank(status(s))));
  const by: Record<Exclude<SortMode, "manual">, (a: T[], b: T[]) => number> = {
    recent: (a, b) => newest(b) - newest(a),
    oldest: (a, b) => oldest(a) - oldest(b),
    folder: (a, b) => folderName(a[0].cwd).localeCompare(folderName(b[0].cwd)) || newest(b) - newest(a),
    status: (a, b) => best(a) - best(b) || newest(b) - newest(a),
  };
  return [...folders].sort(by[mode]);
}

/** Sessions split by agent, in the order each agent first appears. */
export function groupByAgent<T extends Viewable>(list: T[]): { agent: string; sessions: T[] }[] {
  const by = new Map<string, T[]>();
  for (const s of list) by.set(s.agent, [...(by.get(s.agent) ?? []), s]);
  return [...by.entries()].map(([agent, sessions]) => ({ agent, sessions }));
}

const KEY = "patchbay.codeSidebar.view";

/** The saved view; a bad or unknown value falls back to the default for that field. */
export function loadView(): SessionView {
  let raw: Partial<SessionView> = {};
  try {
    raw = JSON.parse(localStorage.getItem(KEY) ?? "{}") ?? {};
  } catch {
    /* unreadable: use the defaults */
  }
  return {
    agent: typeof raw.agent === "string" ? raw.agent : "",
    status: (STATUSES as readonly string[]).includes(raw.status ?? "") ? (raw.status as SessionStatus) : "",
    sort: (SORTS as readonly string[]).includes(raw.sort ?? "") ? (raw.sort as SortMode) : "manual",
    groupBy: raw.groupBy === "agent" ? "agent" : "folder",
  };
}

export function saveView(v: SessionView) {
  try {
    localStorage.setItem(KEY, JSON.stringify(v));
  } catch {
    /* storage unavailable */
  }
}
