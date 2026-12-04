import { useState, type ReactNode } from "react";
import { ContextMenu } from "./ItemMenu";
import { copyText } from "./CopyButton";
import { openDeepLinkSession } from "../lib/deepLink";
import { normalizeUuid } from "../lib/deepLinkLogic";
import { SESSION_LINK_PREFIX, sessionLabel, sessionOfHref } from "../lib/sessionLinks";
import { useStore } from "../lib/store";

/**
 * A link to a Patchbay session in chat, shown as a chip with the session's title. Click opens it
 * beside the open one (or alone when no pane is free); Shift-click, or "Open here" in the
 * right-click menu, opens it in the focused pane. A link to no known session stays plain text.
 */
export function SessionLink({ href, children }: { href: string; children: ReactNode }) {
  const idsKey = useStore((s) => s.codeSessions.map((x) => x.id).join(","));
  // A full id the list lacks still links: the click refreshes the list once, then says "Session not found."
  const id = sessionOfHref(href, idsKey ? idsKey.split(",") : []) ?? normalizeUuid(href.slice(SESSION_LINK_PREFIX.length));
  const title = useStore((s) => (id ? s.codeSessions.find((x) => x.id === id)?.title : undefined));
  const [menu, setMenu] = useState<{ x: number; y: number } | null>(null);
  if (!id) return <>{children}</>;
  const open = (here: boolean) => void openDeepLinkSession(id, here);
  const copy = (text: string, what: string) => void copyText(text).then((ok) => ok && useStore.getState().setToast(`Copied ${what}`));
  return (
    <>
      <button
        type="button"
        className="mx-0.5 inline-flex max-w-full items-center gap-1 rounded-md border border-line bg-panel-2 px-1.5 py-0.5 align-baseline text-[0.92em] text-accent-ink hover:border-accent/50"
        title={`${sessionLabel(title, id)}\nClick: open beside · Shift-click: open here`}
        onClick={(e) => open(e.shiftKey)}
        onContextMenu={(e) => {
          e.preventDefault();
          setMenu({ x: e.clientX, y: e.clientY });
        }}
      >
        <span className="truncate">{title || id.slice(0, 8)}</span>
      </button>
      {menu && (
        <ContextMenu
          x={menu.x}
          y={menu.y}
          actions={[
            { label: "Open beside", onSelect: () => open(false) },
            { label: "Open here", onSelect: () => open(true) },
            { label: "Copy session ID", onSelect: () => copy(id, "the session ID") },
            { label: "Copy title and ID", onSelect: () => copy(sessionLabel(title, id), "the title and ID") },
          ]}
          onClose={() => setMenu(null)}
        />
      )}
    </>
  );
}
