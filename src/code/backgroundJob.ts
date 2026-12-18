import type { AcpToolCall } from "../lib/ipc";
import { shellCommandOf, toolDescription } from "./toolLabel.ts";

/** A background shell command, as a card that names only its id (`bash_1`) shows it. */
export interface BackgroundJob {
  id: string;
  /** What the call that started it said it does (its description), when known. */
  title: string | null;
  /** The command line it runs, when known. */
  command: string | null;
}

/** The id of the background command a BashOutput or KillShell call names; null for any other call. */
export function jobIdOf(tc: Pick<AcpToolCall, "rawInput">): string | null {
  const raw = tc.rawInput;
  if (!raw || typeof raw !== "object") return null;
  for (const k of ["bash_id", "shell_id"]) {
    const v = (raw as Record<string, unknown>)[k];
    if (typeof v === "string" && v.trim()) return v.trim();
  }
  return null;
}

/** What Bash says when it starts a job: "Command running in background with ID: bash_1." */
const STARTED = /^Command running in background with ID:\s*([\w-]+)/;

/** The id of the background job a Bash call started; null when it started none. */
function startedJobId(tc: AcpToolCall): string | null {
  if (tc.shell?.id) return tc.shell.id;
  for (const c of tc.content ?? []) {
    if (c.type !== "content" || c.content.type !== "text") continue;
    const m = STARTED.exec(c.content.text.trim());
    if (m) return m[1];
  }
  return null;
}

/**
 * The Bash call that started job `id`, searched through the transcript parts given (the live
 * one, the cached one, older pages). Only a call with a command counts: another call's output
 * can mention a job without having started it.
 */
export function findStarter(id: string, parts: Iterable<Record<string, AcpToolCall> | undefined | null>): AcpToolCall | null {
  for (const part of parts) {
    for (const tc of Object.values(part ?? {})) {
      if (shellCommandOf(tc.rawInput) && startedJobId(tc) === id) return tc;
    }
  }
  return null;
}

/** The job a BashOutput or KillShell call is about: what the agent sent with it, else its starter call. */
export function jobOf(tc: AcpToolCall, starter: AcpToolCall | null): BackgroundJob | null {
  if (tc.job?.id) return tc.job;
  const id = jobIdOf(tc);
  if (!id) return null;
  if (!starter) return null;
  return {
    id,
    title: toolDescription(starter) ?? (starter.title?.trim() || null),
    command: shellCommandOf(starter.rawInput),
  };
}

/** `title` (e.g. "Read output of bash_3") followed by what the job is, unless it already says. */
export function labelWithJob(title: string, job: BackgroundJob | null): string {
  const what = job?.title ?? job?.command;
  if (!what || title.includes(what)) return title;
  return title ? `${title}: ${what}` : what;
}

/** What a BashOutput call asked for besides the id, in words. Empty for a KillShell call. */
export function jobArgs(tc: Pick<AcpToolCall, "rawInput">): string[] {
  const raw = tc.rawInput;
  if (!raw || typeof raw !== "object") return [];
  const r = raw as Record<string, unknown>;
  const out: string[] = [];
  if (typeof r.wait_seconds === "number" && r.wait_seconds > 0) out.push(`waits up to ${r.wait_seconds}s for it to end`);
  if (typeof r.filter === "string" && r.filter) out.push(`only lines matching ${r.filter}`);
  return out;
}
