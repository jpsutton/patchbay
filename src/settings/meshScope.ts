// What a phone may do on this mesh, as the desktop app words it. Pure text and string building: no imports, so
// the selftest can run it under plain node. The backend (`Scope::parse`) is the authority on what is valid.

export type ScopeKind = "own" | "read" | "folders" | "all";

/** Order of the choices; `own` is preselected, `all` one click away. */
export const SCOPE_KINDS: ScopeKind[] = ["own", "read", "folders", "all"];
export const DEFAULT_SCOPE_KIND: ScopeKind = "own";

export const SCOPE_LABEL: Record<ScopeKind, string> = {
  own: "Own",
  read: "Read only",
  folders: "Specific folders",
  all: "Everything",
};

/** Shown under every choice. */
export const TRANSCRIPT_WARNING = "This device can read every conversation transcript. Transcripts often contain tokens and secrets.";

const OWN_TEXT =
  "Can drive only sessions it starts. It can start a session in any folder under your home, and a new session uses your default approval mode, which may let the agent run commands without asking.";
const FOLDERS_TEXT =
  "Only these folders. An agent in an allowed folder can still reach the whole computer if its approval mode lets it. Acts only on the computer you are connected to.";
const AGENT_LIMIT_TEXT =
  "Can start Grok, OpenCode, Kilo and Patchbay's agent only; other agents' sessions are view-only. Patchbay's agent can read and search the project without asking.";
const READ_TEXT = "Can see sessions and their transcripts. Cannot send messages, run commands or start sessions.";
const ALL_TEXT = "Can drive every session on every computer in the mesh, as a phone could before limits existed.";

/** The lines explaining a choice, the transcript warning last-but-never-missing. */
export function scopeLines(kind: ScopeKind): string[] {
  const own = kind === "own" ? [OWN_TEXT, AGENT_LIMIT_TEXT] : [];
  const folders = kind === "folders" ? [FOLDERS_TEXT, AGENT_LIMIT_TEXT] : [];
  const other = kind === "read" ? [READ_TEXT] : kind === "all" ? [ALL_TEXT] : [];
  return [...own, ...folders, ...other, TRANSCRIPT_WARNING];
}

/** One folder per line (blank lines ignored). */
export function parseFolders(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
}

/** The argument `mesh_approve` / `mesh_set_scope` take, or an error to show; `all` is the unscoped record. */
export function scopeArg(kind: ScopeKind, foldersText: string): { arg: string } | { error: string } {
  if (kind !== "folders") return { arg: kind };
  const roots = parseFolders(foldersText);
  if (roots.length === 0) return { error: "Add at least one folder." };
  if (roots.some((r) => r.includes(";"))) return { error: "A folder path can't contain a semicolon." };
  if (roots.some((r) => !/^(\/|~\/|[A-Za-z]:[\\/]|\\\\)/.test(r))) return { error: "Folders must be absolute paths." };
  return { arg: `folders:${roots.join(";")}` };
}

/** The kind a record's scope text means; unknown text is shown as itself, never as `all`. */
export function scopeKindOf(scope: string | null | undefined): ScopeKind | "unknown" {
  if (!scope) return "all";
  if (scope === "own" || scope === "read") return scope;
  if (scope.startsWith("folders:")) return "folders";
  return "unknown";
}

export function scopeBadge(scope: string | null | undefined): string {
  const k = scopeKindOf(scope);
  if (k === "unknown") return "Unknown access";
  if (k === "folders") {
    const n = (scope ?? "").slice("folders:".length).split(";").filter(Boolean).length;
    return `${SCOPE_LABEL.folders} (${n})`;
  }
  return SCOPE_LABEL[k];
}

/** The folder list text for a record's scope, for editing. */
export function foldersTextOf(scope: string | null | undefined): string {
  return scopeKindOf(scope) === "folders" ? (scope ?? "").slice("folders:".length).split(";").filter(Boolean).join("\n") : "";
}

/** The start of a refusal by access (src-tauri/src/gateway.rs `NOT_ALLOWED`); the rest says what was refused. */
export const NOT_ALLOWED = "not allowed for this device's access";

/** A call the phone's access refused, as opposed to a computer being unreachable. */
export function isAccessRefusal(message: string): boolean {
  return message.startsWith(NOT_ALLOWED);
}

/** Text for a refusal by access, so it reads as "not allowed" and not as an unreachable computer; other text unchanged. */
export function accessRefusalText(message: string): string {
  return isAccessRefusal(message) ? "Not allowed for this device's access" + message.slice(NOT_ALLOWED.length) : message;
}
