/** The update check's decisions, free of Tauri and React so a selftest can run them. */

/** A newer release the app can install itself (see `update_check` in src-tauri/src/desktop.rs). */
export interface UpdateInfo {
  version: string;
  notes: string | null;
}

export type CheckResult = { kind: "available"; version: string } | { kind: "current" } | { kind: "unsupported" } | { kind: "failed"; message: string };

interface CheckDeps {
  supported: () => Promise<boolean>;
  check: () => Promise<UpdateInfo | null>;
  setAvailable: (u: UpdateInfo | null) => void;
  errorText: (e: unknown) => string;
}

/** Run one check. A failed check is its own result, never "current": offline must not read as
 *  "no update". `clearOnFail` drops the offered update too, for when the host's copy of it is
 *  gone (an install attempt took it) and the button would only say "no update to install". */
export async function runCheck(d: CheckDeps, opts: { clearOnFail?: boolean } = {}): Promise<CheckResult> {
  try {
    if (!(await d.supported())) return { kind: "unsupported" };
    const available = await d.check();
    d.setAvailable(available);
    return available ? { kind: "available", version: available.version } : { kind: "current" };
  } catch (e) {
    if (opts.clearOnFail) d.setAvailable(null);
    return { kind: "failed", message: d.errorText(e) };
  }
}

export function checkMessage(r: CheckResult): string {
  if (r.kind === "available") return `Patchbay ${r.version} is available.`;
  if (r.kind === "current") return "Patchbay is up to date.";
  if (r.kind === "unsupported") return "Updates for this install come from your package manager.";
  return `Could not check for updates: ${r.message}`;
}

/** Register a listener whose unlisten arrives as a promise; the returned cleanup works even
 *  when it runs before the promise settles, so a remount never leaves a second listener. */
export function subscribe(listen: (h: () => void) => Promise<() => void>, handler: () => void): () => void {
  let off: (() => void) | undefined;
  let gone = false;
  listen(handler)
    .then((u) => (gone ? u() : (off = u)))
    .catch(() => {});
  return () => {
    gone = true;
    off?.();
  };
}
