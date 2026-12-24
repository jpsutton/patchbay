import type { AgentId, CodeSession, LibraryRole, MeshStatus, Model, RoleChoice } from "./ipc";

/** Whether this phone has full access. Only an explicit yes counts: unknown or missing is no. The host decides; this only hides. */
export function phoneHasFullAccess(mesh: Pick<MeshStatus, "fullAccess"> | null | undefined): boolean {
  return mesh?.fullAccess === true;
}

/**
 * Whether a session's menu offers "Set role…". On a computer: its own sessions. On a phone: full access,
 * and a session on the computer it is connected to. Never an archived session or a team seat (the team sets that role).
 */
export function offersSetRole(o: {
  phone: boolean;
  desktop: boolean;
  local: boolean;
  archived: boolean;
  teamRole?: string;
  hostNode?: string | null;
  mesh: Pick<MeshStatus, "fullAccess" | "gateway"> | null;
}): boolean {
  if (o.archived || o.teamRole) return false;
  if (!o.phone) return o.desktop && o.local;
  return phoneHasFullAccess(o.mesh) && !!o.mesh?.gateway && o.hostNode === o.mesh.gateway;
}

/** Sessions a takeover role may replace: the user's own, running (not archived), never the new session itself. */
export function takeoverCandidates(sessions: CodeSession[], selfId?: string): CodeSession[] {
  return sessions
    .filter((s) => s.archivedAt == null && s.id !== selfId)
    .sort((a, b) => b.updatedAt - a.updatedAt);
}

/** The predecessor to send with a role's text: only a takeover role names one, and "" is nobody. */
export function takeoverArg(role: Pick<LibraryRole, "takeover"> | undefined, picked: string): string | null {
  return role?.takeover && picked ? picked : null;
}

/** One line that tells similar titles apart: title · folder basename · age, plus the computer when the session runs elsewhere. */
export function takeoverLabel(s: Pick<CodeSession, "title" | "cwd">, age: string, host?: string | null): string {
  const folder = s.cwd.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || s.cwd;
  return [s.title, folder, age, host ? `on ${host}` : null].filter(Boolean).join(" · ");
}

/** Why "Restart with fresh context" cannot run for `session`, or null when it can. A deleted role is the only case. */
export function restartBlocked(session: Pick<CodeSession, "roleId">, roles: LibraryRole[]): string | null {
  if (!session.roleId) return "This session has no role.";
  return roles.some((r) => r.id === session.roleId)
    ? null
    : "Its role was deleted, so there is nothing to restart from. Add the role again or start a new session.";
}

/**
 * What "Set role…" can do for a session. "apply" only when the transcript is loaded and holds no
 * user message yet: then the role's text is sent as the first prompt. Anything else, including a
 * transcript not loaded (unknown), is "label": the label changes and nothing is sent. Wrong in the
 * unknown case is safe, because a label never sends anything.
 */
export function roleChangeMode(
  state:
    | {
        entries: { kind: string; from?: string }[];
        history?: unknown;
        /** Turns of a prior agent: shown, not replayed, so `entries` can be empty with real history behind it. */
        earlier?: unknown;
        busy?: boolean;
        queued?: unknown[];
        status?: string;
      }
    | null
    | undefined,
): "apply" | "label" {
  if (!state || state.history || state.earlier) return "label";
  // A turn from another window, device or computer may not have echoed its user entry yet.
  if (state.busy || (state.queued?.length ?? 0) > 0 || state.status === "starting") return "label";
  // A replayed image the user sent is a turn too.
  return state.entries.some((e) => e.kind === "user" || (e.kind === "image" && e.from === "user")) ? "label" : "apply";
}

/** Shown in the Set role dialog whenever the change is label-only. */
export const LABEL_ONLY_WARNING =
  "This session already has messages, or is in the middle of a turn. Changing the role only changes its label. The role's text is not re-applied to the existing history, so the agent will not behave differently. For a clean start from the role's text, use \"Restart with fresh context\".";

/** The confirm dialog's body: states that the role's CURRENT text is used, not the text this session started with. */
export function restartBody(role: LibraryRole): string {
  return `Start a new session in this folder with a fresh context window. It starts from the CURRENT text of the role "${role.name}" in your role library, which may differ from the text this session started with. This session will be archived.`;
}

/**
 * New Session's agent (pb-20261117-05): an explicit choice made here always wins; otherwise the role's
 * default when that agent is usable on this computer; otherwise the host default.
 */
export function effectiveAgent(
  touched: boolean,
  chosen: AgentId | null,
  role: RoleChoice | undefined,
  usable: AgentId[],
  fallback: AgentId | null,
): AgentId | null {
  if (touched) return chosen;
  return role?.agent && usable.includes(role.agent) ? role.agent : fallback;
}

/**
 * New Session's model: an explicit choice wins, else the role's saved model. A stale saved id is returned
 * as-is so it can be shown as unavailable -- never swapped for a different model.
 */
export function effectiveModel(
  touched: boolean,
  chosen: string | null,
  role: RoleChoice | undefined,
  fallback: string | null,
): string | null {
  if (touched) return chosen;
  return role?.modelRef ?? fallback;
}

/** A saved model id that no longer exists: it stays visible and cannot be started. */
export function staleModelRef(modelRef: string | null, models: Pick<Model, "id">[]): boolean {
  return !!modelRef && !models.some((m) => m.id === modelRef);
}

/**
 * A stopped session whose catalog model was removed: it cannot start until another is picked. False
 * while that is not certain: the catalog or the mesh state has not loaded (`models` empty, `nodeId`
 * undefined), another computer runs the session and knows its own catalog, or the agent still runs.
 */
export function sessionModelRemoved(
  session: Pick<CodeSession, "modelRef" | "hostNode">,
  state: { status: string; placeholder?: boolean } | undefined,
  models: Pick<Model, "id">[],
  nodeId: string | null | undefined,
): boolean {
  if (!state || state.placeholder || (state.status !== "idle" && state.status !== "exited")) return false;
  if (session.hostNode && session.hostNode !== nodeId) return false;
  return models.length > 0 && staleModelRef(session.modelRef, models);
}
