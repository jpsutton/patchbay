import { useStore } from "../lib/store";
import { Dot } from "../components/Dot";

/**
 * Cursor refuses to open a folder nobody has trusted. Only a click on Trust restarts it with
 * `--trust`; the host takes the folder from the session and checks that it is still this one.
 */
export function TrustCard({ sessionId, folder }: { sessionId: string; folder: string }) {
  const answer = (trust: boolean) => useStore.getState().answerTrust(sessionId, trust);
  return (
    <section
      aria-label="Trust this folder"
      className="flex flex-col gap-3 rounded-xl border border-accent/45 bg-accent/[0.06] p-3.5"
    >
      <div className="flex items-center gap-2">
        <Dot className="signal-pulse text-accent" />
        <span className="text-xs font-medium text-accent-ink">Trust this folder to start Cursor?</span>
      </div>
      <div className="break-all font-mono text-[13px] text-fg">{folder}</div>
      <div className="text-sm text-muted">
        Cursor will trust this folder and everything inside it, and remembers it. It can edit files in this folder without
        asking, except configuration files.
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <button
          className="h-[34px] rounded-lg bg-accent px-3.5 text-xs font-semibold text-accent-fg hover:brightness-105"
          onClick={() => answer(true)}
        >
          Trust
        </button>
        <button
          className="h-[34px] rounded-lg border border-border bg-panel px-3 text-xs text-fg hover:bg-panel-2"
          onClick={() => answer(false)}
        >
          Cancel
        </button>
      </div>
    </section>
  );
}
