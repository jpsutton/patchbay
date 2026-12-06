import type { CodeSession, LibraryRole } from "./ipc";

/** Sessions a takeover role may replace: the user's own, running (not archived), never the new session itself. */
export function takeoverCandidates(sessions: CodeSession[], selfId?: string): CodeSession[] {
  return sessions
    .filter((s) => s.archivedAt == null && s.id !== selfId)
    .sort((a, b) => b.updatedAt - a.updatedAt);
}

/** Why "Restart with fresh context" cannot run for `session`, or null when it can. A deleted role is the only case. */
export function restartBlocked(session: Pick<CodeSession, "roleId">, roles: LibraryRole[]): string | null {
  if (!session.roleId) return "This session has no role.";
  return roles.some((r) => r.id === session.roleId)
    ? null
    : "Its role was deleted, so there is nothing to restart from. Add the role again or start a new session.";
}

/** The confirm dialog's body: states that the role's CURRENT text is used, not the text this session started with. */
export function restartBody(role: LibraryRole): string {
  return `Start a new session in this folder with a fresh context window. It starts from the CURRENT text of the role "${role.name}" in your role library, which may differ from the text this session started with. This session will be archived.`;
}
