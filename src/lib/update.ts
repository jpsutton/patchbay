import { useEffect } from "react";
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";
import { api, errorText } from "./ipc";
import { isRemoteApp, isWeb } from "./platform";
import { useStore } from "./store";
import { checkMessage, runCheck, subscribe, type UpdateInfo } from "./updateLogic";

export type { UpdateInfo };

const FIRST_CHECK_MS = 15_000;
const CHECK_EVERY_MS = 6 * 60 * 60 * 1000;

export const useUpdate = create<{ available: UpdateInfo | null; installing: boolean }>(() => ({
  available: null,
  installing: false,
}));

/** Check for updates shortly after launch, then every few hours. Only the native app updates
 *  itself; the browser UI and the phone app follow their host. */
export function useUpdateChecks() {
  useEffect(() => {
    if (isWeb() || isRemoteApp()) return;
    const check = (clearOnFail = false) => runCheck(checkDeps, { clearOnFail }).then((r) => {
      if (r.kind === "failed") console.warn("update check:", r.message);
    });
    const first = setTimeout(() => check(), FIRST_CHECK_MS);
    const every = setInterval(() => check(), CHECK_EVERY_MS);
    // Cancelling the quit wait (Keep Patchbay open) must not leave this button dead for the
    // whole session: clear `installing` and, only if an install was under way, re-check, which
    // refills the pending update so the install is retryable (pb-20261111-22).
    const unlisten = subscribe((h) => listen("quit://cancelled", h), () => {
      const wasInstalling = useUpdate.getState().installing;
      useUpdate.setState({ installing: false });
      if (wasInstalling) check(true);
    });
    return () => {
      clearTimeout(first);
      clearInterval(every);
      unlisten();
    };
  }, []);
}

const checkDeps = {
  supported: () => api.updateSupported(),
  check: () => api.updateCheck(),
  setAvailable: (available: UpdateInfo | null) => useUpdate.setState({ available }),
  errorText,
};

/** "Check for updates": run it now and say what came of it. */
export async function checkForUpdatesNow() {
  if (useUpdate.getState().installing) return useStore.getState().setToast("An update is installing.");
  const r = await runCheck(checkDeps);
  useStore.getState().setToast(checkMessage(r));
}

/** Ask, then install the update and restart into it. */
export async function installUpdate() {
  const { available, installing } = useUpdate.getState();
  if (!available || installing) return;
  const { ok } = await useStore.getState().askConfirm({
    title: `Update to Patchbay ${available.version}?`,
    body: "Patchbay downloads the update, waits for any agents still working, then restarts.",
    confirmLabel: "Update and restart",
  });
  if (!ok) return;
  useUpdate.setState({ installing: true });
  try {
    await api.updateInstall();
  } catch (e) {
    useUpdate.setState({ installing: false });
    useStore.getState().setToast(`Update failed: ${errorText(e)}`);
  }
}
