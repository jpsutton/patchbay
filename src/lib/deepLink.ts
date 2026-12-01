import { hasDeepLinkNavigated, openDeepLinkSessionWith } from "./deepLinkLogic";
import { useStore } from "./store";

export { hasDeepLinkNavigated };

/** Open a validated session ID from a `patchbay://session/<uuid>` deep link. */
export async function openDeepLinkSession(rawId: string): Promise<boolean> {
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
      s.selectCodeSession(id);
    },
    notifyMissing: (msg) => useStore.getState().setToast(msg),
  });
}
