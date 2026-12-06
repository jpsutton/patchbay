import { useEffect, useState } from "react";
import { api, type SessionRole } from "./ipc";
import { restartBlocked, restartBody } from "./roles";
import { useStore } from "./store";

let cachedRoles: Record<string, SessionRole> = {};
const subscribers = new Set<(roles: Record<string, SessionRole>) => void>();
let pollTimer: ReturnType<typeof setInterval> | null = null;

const fetchRoles = () => {
  api.teamSessionRoles().then(
    (next) => {
      cachedRoles = next;
      for (const notify of subscribers) {
        notify(cachedRoles);
      }
    },
    () => {},
  );
};

const onTeamsChanged = () => {
  fetchRoles();
};

function startPolling() {
  if (pollTimer != null) return;
  fetchRoles();
  pollTimer = setInterval(fetchRoles, 5000);
  window.addEventListener("teams-changed", onTeamsChanged);
}

function stopPolling() {
  if (pollTimer != null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
  window.removeEventListener("teams-changed", onTeamsChanged);
}

/** Role info by session id for sessions on live teams; refreshed on a timer and when the Teams page changes something. */
export function useTeamRoles(): Record<string, SessionRole> {
  const [roles, setRoles] = useState<Record<string, SessionRole>>(cachedRoles);
  useEffect(() => {
    subscribers.add(setRoles);
    if (subscribers.size === 1) {
      startPolling();
    } else {
      setRoles(cachedRoles);
    }
    return () => {
      subscribers.delete(setRoles);
      if (subscribers.size === 0) {
        stopPolling();
      }
    };
  }, []);
  return roles;
}

/**
 * Shared action: ask confirm, call api.teamRestartMember, swap panes, and emit changes.
 * Returns true if restarted, false if cancelled by the user. Throws backend errors unchanged.
 */
export async function restartTeamMember(
  sessionId: string,
  role: string,
  teamId: string,
): Promise<boolean> {
  const { ok } = await useStore.getState().askConfirm({
    title: "Restart with fresh context?",
    body: `Start a new session for ${role} with a fresh context window. Its current open items and pending decisions will be briefed into the new session, and this session will be archived.`,
    confirmLabel: "Restart",
  });
  if (!ok) return false;

  const member = await api.teamRestartMember(teamId, sessionId);
  if (member?.sessionId) {
    useStore.getState().swapPaneSession(sessionId, member.sessionId);
  }
  window.dispatchEvent(new Event("teams-changed"));
  void useStore.getState().refreshCodeSessions().catch(() => {});
  return true;
}

/**
 * "Restart with fresh context" for a standalone role session: a new session from the role's CURRENT text,
 * this one archived. Returns true if restarted, false if cancelled or blocked (the reason is toasted).
 */
export async function restartRoleSession(sessionId: string, roleId: string): Promise<boolean> {
  const st = useStore.getState();
  const role = (await api.listLibraryRoles()).find((r) => r.id === roleId);
  const blocked = restartBlocked({ roleId }, role ? [role] : []);
  if (blocked || !role) {
    st.setToast(blocked ?? "Its role was deleted.");
    return false;
  }
  const { ok } = await st.askConfirm({
    title: "Restart with fresh context?",
    body: restartBody(role),
    confirmLabel: "Restart",
  });
  if (!ok) return false;
  const next = await api.restartSessionWithRole(sessionId);
  st.swapPaneSession(sessionId, next.id);
  void st.refreshCodeSessions().catch(() => {});
  return true;
}
