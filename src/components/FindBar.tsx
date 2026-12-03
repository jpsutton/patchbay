import { useEffect, useMemo, useRef, useState } from "react";
import { findHits, stepHit, type Hit } from "../lib/findInSession";
import { ChevronDownIcon, CloseIcon } from "./icons";

const HIT = "find-hit";
const ACTIVE = "find-active";

/** The CSS Custom Highlight API, where the webview has it (it is how matches are marked without touching the DOM). */
const reg = () => (globalThis as { CSS?: { highlights?: Map<string, unknown> } }).CSS?.highlights;
const HighlightCtor = () => (globalThis as { Highlight?: new (...r: Range[]) => unknown }).Highlight;

function clear() {
  reg()?.delete(HIT);
  reg()?.delete(ACTIVE);
}

/**
 * Mark every match of `query` in the text currently on screen under `root`; the `active` hit's
 * occurrence (counted per row, in the page's own text) gets the stronger mark. Returns that range.
 */
function paint(root: HTMLElement, query: string, rowOf: (el: Element) => number | null, active: Hit | null): Range | null {
  const H = HighlightCtor();
  const r = reg();
  const q = query.toLowerCase();
  if (!H || !r || !q.trim()) {
    clear();
    return null;
  }
  const all: Range[] = [];
  const cur: Range[] = [];
  const seen = new Map<number, number>();
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  for (let n = walker.nextNode(); n; n = walker.nextNode()) {
    const text = (n.nodeValue ?? "").toLowerCase();
    let at = text.indexOf(q);
    if (at < 0) continue;
    const row = n.parentElement ? rowOf(n.parentElement) : null;
    for (; at >= 0; at = text.indexOf(q, at + q.length)) {
      const range = document.createRange();
      range.setStart(n, at);
      range.setEnd(n, at + q.length);
      const ord = row == null ? -1 : (seen.get(row) ?? 0);
      if (row != null) seen.set(row, ord + 1);
      (active && row === active.row && ord === active.ord ? cur : all).push(range);
    }
  }
  r.set(HIT, new H(...all));
  r.set(ACTIVE, new H(...cur));
  return cur[0] ?? null;
}

/**
 * Find in the open session (Cmd/Ctrl+F). `rows` is the transcript as text, one string per row,
 * searched as data so rows the list has not mounted are found too. `reveal` brings a row on
 * screen (the virtualizer's scrollToIndex, or scrollIntoView); the matches are then marked in
 * whatever is mounted under `root`. `rowOf` maps a page element to its row index.
 */
/** `rows` itself when its text is the same as last time: callers build a new array each render. */
function useStableRows(rows: readonly string[]) {
  const prev = useRef(rows);
  if (prev.current !== rows && (prev.current.length !== rows.length || rows.some((t, i) => t !== prev.current[i]))) prev.current = rows;
  return prev.current;
}

export function FindBar({
  rows: given,
  initialQuery = "",
  reveal,
  root,
  rowOf,
  onClose,
}: {
  rows: readonly string[];
  /** Text to search for as it opens (a hit from search across sessions). */
  initialQuery?: string;
  reveal: (row: number) => void;
  root: HTMLElement | null;
  rowOf: (el: Element) => number | null;
  onClose: () => void;
}) {
  const [query, setQuery] = useState(initialQuery);
  const [cur, setCur] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  const rows = useStableRows(given);
  const hits = useMemo(() => findHits(rows, query), [rows, query]);
  const i = hits.length ? Math.min(cur, hits.length - 1) : -1;
  const hit = i >= 0 ? hits[i] : null;

  useEffect(() => {
    input.current?.focus();
    input.current?.select();
  }, []);
  useEffect(() => clear, []);

  // Bring the current hit's row on screen when it changes (not on every streamed update).
  const row = hit?.row ?? -1;
  const ord = hit?.ord ?? -1;
  const scrolled = useRef(false);
  useEffect(() => {
    scrolled.current = false;
    if (row >= 0) reveal(row);
  }, [row, ord, query]); // eslint-disable-line react-hooks/exhaustive-deps

  // Mark the matches now and whenever the mounted rows change (scrolling mounts and unmounts them).
  useEffect(() => {
    if (!root) return;
    let raf = 0;
    const run = () => {
      raf = 0;
      const range = paint(root, query, rowOf, hit);
      if (range && !scrolled.current) {
        scrolled.current = true;
        range.startContainer.parentElement?.scrollIntoView({ block: "center" });
      }
    };
    const queue = () => {
      if (!raf) raf = requestAnimationFrame(run);
    };
    run();
    const mo = new MutationObserver(queue);
    mo.observe(root, { childList: true, subtree: true, characterData: true });
    return () => {
      mo.disconnect();
      if (raf) cancelAnimationFrame(raf);
    };
  }, [root, query, rowOf, row, ord]); // eslint-disable-line react-hooks/exhaustive-deps

  const step = (dir: 1 | -1) => setCur(stepHit(i, hits.length, dir));
  const status = hits.length ? `${i + 1} of ${hits.length}` : query.trim() ? "No results" : "";
  const btn = "flex h-6 w-6 items-center justify-center rounded text-muted hover:bg-panel-2 hover:text-fg disabled:opacity-40";
  return (
    <div
      role="search"
      className="absolute right-4 top-2 z-20 flex items-center gap-1 rounded-lg border border-border bg-panel px-2 py-1 shadow-lg"
      // Esc closes from any control in the bar; a button has focus after a click, and the global Esc would stop the agent turn.
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.preventDefault();
          e.stopPropagation();
          onClose();
        }
      }}
    >
      <input
        ref={input}
        value={query}
        onChange={(e) => {
          setQuery(e.target.value);
          setCur(0);
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            step(e.shiftKey ? -1 : 1);
          }
        }}
        aria-label="Find in this session"
        placeholder="Find"
        spellCheck={false}
        autoComplete="off"
        className="h-6 w-44 bg-transparent text-[13px] outline-none placeholder:text-faint"
      />
      <span role="status" aria-live="polite" className="meta min-w-[3.5rem] text-right text-faint">
        {status}
      </span>
      <button className={btn} aria-label="Previous match" title="Previous match (Shift+Enter)" disabled={!hits.length} onClick={() => step(-1)}>
        <ChevronDownIcon size={14} className="rotate-180" />
      </button>
      <button className={btn} aria-label="Next match" title="Next match (Enter)" disabled={!hits.length} onClick={() => step(1)}>
        <ChevronDownIcon size={14} />
      </button>
      <button className={btn} aria-label="Close find" title="Close (Esc)" onClick={onClose}>
        <CloseIcon size={14} />
      </button>
    </div>
  );
}
