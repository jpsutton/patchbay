import { useEffect, useState } from "react";
import { api, errorText, type GbotTarget } from "../lib/ipc";
import { useStore } from "../lib/store";

/**
 * Pick a Grok Bot to start a conversation with — the "New Grok Bot chat…" flow. The roster
 * comes from `gbot bots list` / `gbot groups list`; a typed name works even when the roster
 * cannot be read (signed out, offline), because `gbot send` accepts a name directly.
 */
export function GbotTargetPicker() {
  const setToast = useStore((s) => s.setToast);
  const selectConversation = useStore((s) => s.selectConversation);
  const refreshConversations = useStore((s) => s.refreshConversations);
  const [targets, setTargets] = useState<GbotTarget[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [typed, setTyped] = useState("");

  const close = () => useStore.getState().setGbotPickerOpen(false);

  useEffect(() => {
    let live = true;
    api
      .gbotRoster()
      .then((t) => {
        if (live) setTargets(t);
      })
      .catch((e) => {
        if (live) {
          setTargets([]);
          setError(errorText(e));
        }
      });
    return () => {
      live = false;
    };
  }, []);

  const open = async (target: string, title?: string) => {
    try {
      const c = await api.createGbotConversation(target, title);
      await refreshConversations();
      selectConversation(c.id);
      close();
    } catch (e) {
      setToast(errorText(e));
    }
  };

  return (
    <div className="flex flex-col items-center gap-2.5 text-center">
      <div className="font-mono text-[11px] uppercase tracking-[0.08em] text-faint">New Grok Bot chat</div>
      <div className="text-[32px] font-medium leading-tight tracking-[-0.02em]">Who are we talking to?</div>
      {error && (
        <p className="max-w-sm text-xs text-danger" role="alert">
          {error}
        </p>
      )}
      <div className="w-full max-w-sm rounded-lg border border-border p-2 text-left">
        {targets === null && <p className="px-1 py-2 text-xs text-muted">Loading the Grok Bot roster…</p>}
        {targets?.length === 0 && !error && (
          <p className="px-1 py-2 text-xs text-muted">No bots or groups found. Create one in Grok Bot first.</p>
        )}
        {targets?.map((t) => (
          <button
            key={`${t.kind}:${t.id}`}
            className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-sm hover:bg-panel-2"
            onClick={() => open(t.id, t.name)}
          >
            <span className="rounded bg-panel-2 px-1.5 py-px text-[10px] uppercase tracking-wide text-muted">{t.kind}</span>
            <span className="min-w-0 flex-1 truncate">{t.name}</span>
          </button>
        ))}
        <form
          className="mt-2 flex gap-2 border-t border-line pt-2"
          onSubmit={(e) => {
            e.preventDefault();
            const v = typed.trim();
            if (v) open(v);
          }}
        >
          <input
            className="min-w-0 flex-1 rounded-md border border-border bg-panel px-2 py-1 text-sm"
            placeholder="Or type a bot or group name…"
            value={typed}
            onChange={(e) => setTyped(e.target.value)}
          />
          <button
            type="submit"
            className="rounded-md border border-border px-2 py-1 text-sm hover:bg-panel-2 disabled:opacity-50"
            disabled={!typed.trim()}
          >
            Open
          </button>
        </form>
      </div>
      <button className="text-xs text-muted hover:text-fg" onClick={close}>
        Cancel
      </button>
    </div>
  );
}
