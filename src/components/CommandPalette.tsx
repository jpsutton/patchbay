import { useEffect, useMemo, useRef, useState } from "react";
import { api, type CodeSearchHit, type SearchHit } from "../lib/ipc";
import { openDeepLinkSession } from "../lib/deepLink";
import { hideNarrowSidebar, useStore } from "../lib/store";
import { fmtTime, matchesQuery } from "../lib/format";
import { focusSidebarSearch, keyLabel } from "../lib/shortcuts";
import { isRemoteApp, isWeb, opensWindows } from "../lib/platform";
import { checkForUpdatesNow } from "../lib/update";
import { SearchIcon } from "./icons";

/** `opens`: the item opens something to look at, so choosing it hides the narrow browser sidebar. */
type Item = { key: string; section: string; label: string; detail?: string; snippet?: string; opens?: boolean; run: () => void };

/** "\u0001match\u0002" markers from FTS5 snippets -> highlighted spans. */
function Snippet({ text }: { text: string }) {
  const parts = text.split(/(\u0001[^\u0002]*\u0002)/);
  return (
    <>
      {parts.map((p, i) =>
        p.startsWith("\u0001") ? (
          <mark key={i} className="rounded-[3px] bg-accent/25 px-0.5 text-fg">
            {p.slice(1, -1)}
          </mark>
        ) : (
          <span key={i}>{p}</span>
        ),
      )}
    </>
  );
}

/** `next` unless it says what `prev` does: a poll that finds nothing new must not reset the highlighted row. */
const keepIfSame = <T,>(prev: T[], next: T[]) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next);

export function CommandPalette() {
  const open = useStore((s) => s.paletteOpen);
  const setOpen = useStore((s) => s.setPaletteOpen);
  const conversations = useStore((s) => s.conversations);
  const sessions = useStore((s) => s.codeSessions);
  const [q, setQ] = useState("");
  const [hits, setHits] = useState<SearchHit[]>([]);
  // Hits in Code sessions' transcripts; `pending`: sessions the indexer has not read yet.
  const [codeHits, setCodeHits] = useState<CodeSearchHit[]>([]);
  const [pending, setPending] = useState(0);
  // Bumped to ask again while the indexer is still catching up.
  const [again, setAgain] = useState(0);
  const [idx, setIdx] = useState(0);
  const list = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (open) {
      setQ("");
      setHits([]);
      setCodeHits([]);
      setPending(0);
      setIdx(0);
    }
  }, [open]);

  useEffect(() => {
    if (!open || q.trim().length < 2) {
      setHits([]);
      setCodeHits([]);
      setPending(0);
      return;
    }
    // An answer for an older query must not replace the newer one's.
    let stale = false;
    const t = setTimeout(() => {
      api.searchMessages(q, 30).then((h) => !stale && setHits((p) => keepIfSame(p, h))).catch(() => !stale && setHits([]));
      api
        .searchCodeSessions(q, 20)
        .then((r) => {
          if (stale) return;
          setCodeHits((p) => keepIfSame(p, r.hits));
          setPending(r.pending);
        })
        .catch(() => {
          if (stale) return;
          setCodeHits([]);
          setPending(0);
        });
    }, 120);
    return () => {
      stale = true;
      clearTimeout(t);
    };
  }, [q, open, again]);
  // While the host indexes older sessions, look again so their hits turn up and the count runs down.
  useEffect(() => {
    if (!open || pending === 0) return;
    const t = setTimeout(() => setAgain((n) => n + 1), 2500);
    return () => clearTimeout(t);
  }, [open, pending, again]);

  const close = () => setOpen(false);

  const items = useMemo<Item[]>(() => {
    const st = useStore.getState();
    const actions: Item[] = [
      { key: "a-new", section: "Actions", label: "New chat", detail: keyLabel("Mod+N"), opens: true, run: () => { st.setMode("chat"); st.selectConversation(null); } },
      ...(!isRemoteApp() && !isWeb() ? [{ key: "a-gbot", section: "Actions", label: "New Grok Bot chat…", run: () => { st.setMode("chat"); st.selectConversation(null); st.setGbotPickerOpen(true); } }] : []),
      ...(opensWindows() ? [{ key: "a-window", section: "Actions", label: "New window", detail: keyLabel("Mod+Shift+N"), run: () => { api.newWindow(); } }] : []),
      { key: "a-folder", section: "Actions", label: "New Code session…", run: () => useStore.getState().setNewSessionOpen(true) },
      { key: "a-chat", section: "Actions", label: "Go to Chat", run: () => st.setMode("chat") },
      { key: "a-code", section: "Actions", label: "Go to Code", run: () => st.setMode("code") },
      { key: "a-filter", section: "Actions", label: "Filter the sidebar", detail: keyLabel("Mod+Shift+F"), run: () => { st.setSidebarCollapsed(false); focusSidebarSearch(); } },
      { key: "a-sidebar", section: "Actions", label: "Show or hide the sidebar", detail: keyLabel("Mod+B"), run: () => st.setSidebarCollapsed(!st.sidebarCollapsed) },
      { key: "a-settings", section: "Actions", label: "Settings", detail: keyLabel("Mod+,"), run: () => st.setSettingsOpen(true) },
      { key: "a-usage", section: "Actions", label: "Usage and spend", run: () => st.openSettingsAt("usage") },
      { key: "a-mcp", section: "Actions", label: "MCP servers", run: () => st.openSettingsAt("mcp") },
      { key: "a-prompts", section: "Actions", label: "Saved prompts", run: () => st.openSettingsAt("prompts") },
      ...(!isWeb() && !isRemoteApp() ? [{ key: "a-update", section: "Actions", label: "Check for updates", run: () => { checkForUpdatesNow(); } }] : []),
      { key: "a-keys", section: "Actions", label: "Keyboard shortcuts", detail: keyLabel("Mod+/"), run: () => st.setShortcutsOpen(true) },
      {
        key: "a-info",
        section: "Actions",
        label: "Code session info (IDs, agent, model)",
        // Read at run time: this list isn't rebuilt when the open session changes.
        run: () => {
          const now = useStore.getState();
          if (now.activeCodeSessionId) now.setSessionInfoId(now.activeCodeSessionId);
          else now.setToast("Open a Code session first.");
        },
      },
    ].filter((a) => matchesQuery(q, a.label));
    const chats: Item[] = conversations
      .filter((c) => matchesQuery(q, c.title))
      .slice(0, q ? 6 : 5)
      .map((c) => ({
        key: `c-${c.id}`,
        section: "Chats",
        opens: true,
        label: c.title,
        detail: fmtTime(c.updatedAt),
        run: () => {
          st.setMode("chat");
          st.selectConversation(c.id);
        },
      }));
    const code: Item[] = sessions
      .filter((s) => matchesQuery(q, s.title, s.cwd, s.id))
      .slice(0, q ? 6 : 3)
      .map((s) => ({
        key: `s-${s.id}`,
        section: "Code sessions",
        opens: true,
        label: s.title,
        detail: s.cwd,
        run: () => {
          st.setMode("code");
          st.selectCodeSession(s.id);
        },
      }));
    const messages: Item[] = hits.map((h) => ({
      key: `m-${h.messageId}`,
      section: "Messages",
      opens: true,
      label: h.conversationTitle,
      detail: `${h.role === "user" ? "You" : "Reply"} · ${fmtTime(h.createdAt)}`,
      snippet: h.snippet,
      run: () => {
        st.setMode("chat");
        st.setPendingJump({ conversationId: h.conversationId, messageId: h.messageId });
        st.selectConversation(h.conversationId);
      },
    }));
    // What the Code transcripts say: one entry per session. It opens like a session link (beside the
    // open one when a pane is free, else alone), with find open on the text, at its first match.
    const transcripts: Item[] = codeHits.map((h) => ({
      key: `t-${h.sessionId}`,
      section: "In Code sessions",
      opens: true,
      label: h.title,
      detail: fmtTime(h.updatedAt),
      snippet: h.snippet,
      run: () => {
        // Find matches the text as typed, and the index matches each word anywhere: open on the most specific word.
        const word = q.replace(/"/g, " ").trim().split(/\s+/).reduce((best, w) => (w.length > best.length ? w : best), "");
        st.setPendingFind({ sessionId: h.sessionId, query: word });
        // A session that never comes up (deleted meanwhile) must not leave find to pop open later.
        setTimeout(() => {
          const now = useStore.getState();
          if (now.pendingFind?.sessionId === h.sessionId) now.setPendingFind(null);
        }, 10_000);
        void openDeepLinkSession(h.sessionId, false);
      },
    }));
    // With a query, content first; without one, actions first.
    return q ? [...chats, ...code, ...messages, ...transcripts, ...actions] : [...actions, ...chats, ...code];
  }, [q, hits, codeHits, conversations, sessions]);

  useEffect(() => setIdx(0), [q, hits, codeHits]);
  useEffect(() => {
    list.current?.querySelector(`[data-idx="${idx}"]`)?.scrollIntoView({ block: "nearest" });
  }, [idx]);

  if (!open) return null;
  const pick = (it: Item | undefined) => {
    if (!it) return;
    close();
    if (it.opens) hideNarrowSidebar();
    it.run();
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/55 p-6 pt-[12vh] backdrop-blur-[2px]"
      onClick={close}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Search and commands"
        className="flex max-h-[70vh] w-[min(640px,94vw)] flex-col overflow-hidden rounded-2xl border border-border bg-raised shadow-float"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex h-14 shrink-0 items-center gap-3 border-b border-line px-4">
        <span className="flex text-muted">
          <SearchIcon size={18} />
        </span>
        <input
          autoFocus
          aria-label="Search"
          className="min-w-0 flex-1 bg-transparent text-[16px] outline-none placeholder:text-faint"
          placeholder="Search chats, sessions and what was said in them, or run a command"
          value={q}
          onChange={(e) => setQ(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              close();
            } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
              e.preventDefault();
              const d = e.key === "ArrowDown" ? 1 : -1;
              setIdx((i) => (items.length ? (i + d + items.length) % items.length : 0));
            } else if (e.key === "Enter") {
              e.preventDefault();
              pick(items[idx]);
            }
          }}
        />
        <kbd className="rounded-[5px] border border-border px-1.5 font-mono text-[11px] leading-[18px] text-faint">Esc</kbd>
        </div>
        <div ref={list} className="min-h-0 flex-1 overflow-y-auto p-2" role="listbox">
          {items.map((it, i) => (
            <div key={it.key}>
              {(i === 0 || items[i - 1].section !== it.section) && (
                <div className={`px-2.5 pb-1.5 font-mono text-[11px] uppercase tracking-[0.06em] text-faint ${i === 0 ? "pt-1" : "pt-3"}`}>
                  {it.section}
                </div>
              )}
              <button
                data-idx={i}
                role="option"
                aria-selected={i === idx}
                className={`flex w-full flex-col rounded-[9px] px-2.5 py-2 text-left ${i === idx ? "bg-panel-2" : "hover:bg-panel"}`}
                onMouseEnter={() => setIdx(i)}
                onClick={() => pick(it)}
              >
                <span className="flex w-full items-baseline gap-2 text-xs">
                  <span className="min-w-0 flex-1 truncate">{it.label}</span>
                  {it.detail && <span className="meta max-w-60 shrink-0 truncate text-faint">{it.detail}</span>}
                </span>
                {it.snippet && (
                  <span className="mt-0.5 line-clamp-2 text-[13px] text-muted">
                    <Snippet text={it.snippet} />
                  </span>
                )}
              </button>
            </div>
          ))}
          {items.length === 0 && <div className="px-2.5 py-3 text-xs text-faint">No matches</div>}
        </div>
        <div className="flex h-10 shrink-0 items-center gap-4 border-t border-line px-4 text-[12px] text-faint">
          <span>
            <kbd className="font-mono text-[11px] text-muted">↑ ↓</kbd> move
          </span>
          <span>
            <kbd className="font-mono text-[11px] text-muted">Enter</kbd> open
          </span>
          <span className="flex-1" />
          {pending > 0 && (
            <span role="status" className="meta">
              Indexing Code sessions… {pending} left
            </span>
          )}
          <span className="meta">
            {items.length} {items.length === 1 ? "result" : "results"}
          </span>
        </div>
      </div>
    </div>
  );
}
