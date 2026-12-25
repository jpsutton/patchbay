/**
 * What a session's sidebar row shows. A window knows a session's own state only after it opened,
 * started or attached to it. Until then its agent may still run, mid-turn, in patchbayd (or on the
 * app's own backend before a reload), so the row falls back to what the backend reports
 * (`code_live`). Kept free of the store so it runs under `node --experimental-strip-types`.
 */

import { fmtTime } from "./format.ts";

export type LimitReason =
  | { cause: "plan"; percent: number; setting: number; window: "five-hour" | "weekly" }
  | { cause: "extraUsage" | "cursor" | "provider" };

export function sameLimitReason(a?: LimitReason, b?: LimitReason): boolean {
  return a?.cause === b?.cause && (a?.cause !== "plan" ||
    (b?.cause === "plan" && a.percent === b.percent && a.setting === b.setting && a.window === b.window));
}

/** The backend's report for one Code session (`Live` in crates/patchbay-mesh/src/remote.rs). */
export interface CodeLive {
  /** `starting`, `ready` or `exited`; empty when nothing is known. */
  status: string;
  busy: boolean;
  permissions: string[];
  questions?: string[];
  stalled?: boolean;
  limited?: boolean;
  limitedUntil?: number | null;
  limitReason?: LimitReason;
  last: number;
}

/** Whether a row would show the same for both reports: everything but the time of the last event. */
export function sameLive(a: CodeLive, b?: CodeLive): boolean {
  return !!b && a.status === b.status && a.busy === b.busy && !!a.stalled === !!b.stalled &&
    !!a.limited === !!b.limited && (a.limitedUntil ?? null) === (b.limitedUntil ?? null) &&
    sameLimitReason(a.limitReason, b.limitReason) &&
    a.permissions.join() === b.permissions.join() && (a.questions ?? []).join() === (b.questions ?? []).join();
}

/** The part of a window's own state for a session that a row reads. */
export interface RowOwn {
  status: string;
  busy: boolean;
  permissions: readonly unknown[];
  questions: readonly unknown[];
  stalled: unknown | null;
  auth?: unknown | null;
}

export interface RowStatus {
  running: boolean;
  busy: boolean;
  attention: boolean;
  stalled: boolean;
}

/**
 * The row's state. `own` counts once the window did something with the session: status `idle` is
 * the empty state, which is also what stray live events leave behind for a session nobody
 * opened, so it does not count. A signed-out session stays neutral (no light, not busy).
 */
export function rowStatus(own: RowOwn | undefined, live: CodeLive | undefined): RowStatus {
  if (own && own.status !== "idle") {
    const signedOut = !!own.auth;
    return {
      running: !signedOut && (own.status === "ready" || own.status === "starting"),
      busy: !signedOut && own.busy,
      attention: own.permissions.length > 0 || own.questions.length > 0,
      stalled: !signedOut && own.busy && own.stalled != null,
    };
  }
  const running = live?.status === "ready" || live?.status === "starting";
  return {
    running,
    busy: running && !!live?.busy,
    attention: (live?.permissions.length ?? 0) > 0 || (live?.questions?.length ?? 0) > 0,
    stalled: running && !!live?.busy && !!live?.stalled,
  };
}

/** Whether any session the window has not opened waits on the user (the Code tab's light). */
export function liveNeedsYou(live: CodeLive | undefined): boolean {
  return (live?.permissions.length ?? 0) > 0 || (live?.questions?.length ?? 0) > 0;
}

/** A list label and full reason from the host's report, in the viewer's time zone. */
export function limitedLabel(live: CodeLive | undefined, now: number, needsYou = liveNeedsYou(live)) {
  if (needsYou || !live?.limited) return null;
  const until = live.limitedUntil;
  if (until != null && until <= now) return null;
  const time = until == null ? null : fmtTime(until, now, true);
  const detail = live.limitReason;
  const measured = detail?.cause === "plan" ? detail : null;
  const label = measured ? `${measured.percent}%` : "At limit";
  const reason = measured ? `Stopped by your ${measured.setting}% plan limit setting.`
    : detail?.cause === "extraUsage" ? "Stopped because the plan switched to extra usage."
    : detail?.cause === "cursor" ? "Stopped by your Cursor usage limit setting."
    : detail?.cause === "provider" ? "The provider reported a usage limit."
    : "Stopped at a usage limit.";
  const reset = measured ? `${measured.window === "weekly" ? "Weekly" : "5-hour"} window resets` : "Resets";
  return {
    label: time ? `${label} · ${time}` : measured ? `${label} used` : label,
    reason: time ? `${reason} ${reset} ${time}.` : reason,
  };
}
