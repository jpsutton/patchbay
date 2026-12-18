// The flags sessionActions() takes for the open session's header menu (right-click on its title).
// Each app passes what its own session list passes, so the header menu offers what the list offers:
// the desktop sidebar (src/code/CodeSidebar.tsx) and the remote app's list (src/remote/CodeSessionList.tsx).
// Pure, so a selftest can pin it.

export interface HeaderMenuInput {
  /** isRemoteApp(): the phone app, not the desktop. */
  remote: boolean;
  /** remoteHost(session, mesh): the computer the session runs on, or empty for this one. */
  host: string | null;
  status: string;
  busy: boolean;
  teamRole?: { role: string; teamId: string };
}

export function headerMenuParams({ remote, host, status, busy, teamRole }: HeaderMenuInput) {
  const live = status === "ready" || status === "starting";
  return remote
    ? // The remote list: no desktop-only items, never "local" (the session is on another computer than the
      // phone), no team seat info, and a turn in flight counts as running.
      { desktop: false, local: false, running: busy || live, teamRole: undefined, teamId: undefined }
    : { desktop: true, local: !host, running: live, teamRole: teamRole?.role, teamId: teamRole?.teamId };
}
