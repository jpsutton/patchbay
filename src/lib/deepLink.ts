import { hasDeepLinkNavigated, openDeepLinkSessionWith } from "./deepLinkLogic";
import { useStore } from "./store";

export { hasDeepLinkNavigated };

/**
 * Open a validated session ID from a `patchbay://session/<uuid>` deep link or a session link in chat.
 * Beside the open session when a pane is free; `here` opens it in the focused pane instead.
 */
export async function openDeepLinkSession(rawId: string, here = false): Promise<boolean> {
  return openDeepLinkSessionWith(rawId, {
    hasSession: (id) => useStore.getState().codeSessions.some((s) => s.id === id),
    refreshSessions: () => useStore.getState().refreshCodeSessions(),
    openSession: (id) => {
      const s = useStore.getState();
      s.setSettingsOpen(false);
      s.setShortcutsOpen(false);
      s.setPaletteOpen(false);
      s.setNewSessionOpen(false);
      s.setMode("code");
      if (here) s.selectCodeSession(id);
      else s.openLinked(id);
    },
    notifyMissing: (msg) => useStore.getState().setToast(msg),
  });
}
