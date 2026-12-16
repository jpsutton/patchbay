import type { GbotStatus } from "./ipc";

export type GbotDisplay = {
  /** The status row's one-line summary. */
  text: string;
  /** Tailwind `text-*` class for the row's status dot. */
  dot: "text-ok" | "text-warn" | "text-danger" | "text-muted";
};

/**
 * What Settings → MCP servers shows for Grok Bot, from the one status the backend returns.
 * `null` is the in-flight state while `gbot doctor` runs (it can take a few seconds through npx).
 */
export function gbotDisplay(s: GbotStatus | null): GbotDisplay {
  if (!s) return { text: "Checking for Grok Bot…", dot: "text-muted" };
  if (!s.available) return { text: s.error ?? "Grok Bot's CLI (`gbot`) was not found.", dot: "text-danger" };
  const where = [s.version ? `gbot ${s.version}` : s.program, s.source === "npx" ? "via npx" : null]
    .filter(Boolean)
    .join(" · ");
  if (s.error) return { text: `${where} — ${s.error}`, dot: "text-danger" };
  const app = s.doctor?.grokBotAppSession;
  if (!s.doctor) return { text: `${where} — no preflight result`, dot: "text-muted" };
  if (!app?.present) return { text: `${where} — Grok Bot desktop app not signed in`, dot: "text-warn" };
  if (!app.usable) return { text: `${where} — app session unusable; open Grok Bot and sign in`, dot: "text-warn" };
  return { text: `${where} — signed in`, dot: "text-ok" };
}
