/**
 * Session ids in chat become links (pb-20261203-01). Pure and import-free, so the strict matching
 * runs under `node --experimental-strip-types` (see sessionLinks.selftest.ts).
 *
 * A full id links only when it is a known session. A shorter id links only when it is the prefix
 * of exactly one known id, and at least 8 characters. Anything else stays text: random hex,
 * hashes and commit shas must not become links.
 */

export const SESSION_LINK_PREFIX = "patchbay://session/";

const FULL_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
/** 8 hex digits, then optional `-hex` groups: a whole id or its leading part. No word character, dash or slash may touch it (a path segment is not a session). */
const CANDIDATE = /(?<![0-9A-Za-z_/-])[0-9a-f]{8}(?:-[0-9a-f]{1,12}){0,4}(?![0-9A-Za-z_-])/gi;

/** The tooltip's first line, and what "Copy title and id" copies: the title (or "Session") and the full id. */
export function sessionLabel(title: string | undefined, id: string): string {
  return `${title || "Session"} (${id})`;
}

/** The one known id `token` names, or null. `ids` are lowercase canonical ids. */
export function resolveSessionRef(token: string, ids: readonly string[]): string | null {
  const t = token.toLowerCase();
  if (FULL_ID.test(t)) return ids.includes(t) ? t : null;
  if (t.length < 8 || !/^[0-9a-f]{8}(-[0-9a-f]{1,12})*$/.test(t)) return null;
  const hits = ids.filter((id) => id.startsWith(t));
  return hits.length === 1 ? hits[0] : null;
}

/** `text` in pieces: plain strings and the session refs found in it. */
export function splitSessionRefs(text: string, ids: readonly string[]): (string | { id: string; raw: string })[] {
  const out: (string | { id: string; raw: string })[] = [];
  let last = 0;
  for (const m of text.matchAll(CANDIDATE)) {
    const id = resolveSessionRef(m[0], ids);
    if (!id) continue;
    if (m.index > last) out.push(text.slice(last, m.index));
    out.push({ id, raw: m[0] });
    last = m.index + m[0].length;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

/** The session a `patchbay://session/<id>` link names (full or short id), or null. */
export function sessionOfHref(href: string | undefined, ids: readonly string[]): string | null {
  if (!href || !href.startsWith(SESSION_LINK_PREFIX)) return null;
  const rest = href.slice(SESSION_LINK_PREFIX.length);
  return /^[0-9a-fA-F-]+$/.test(rest) ? resolveSessionRef(rest, ids) : null;
}

interface Node {
  type: string;
  value?: string;
  url?: string;
  children?: Node[];
}

/** Nodes whose text is not prose: code, math, markup, and links (no link inside a link). */
const SKIP = new Set(["code", "math", "inlineMath", "html", "link", "linkReference", "definition", "yaml"]);

function visit(node: Node, ids: readonly string[]) {
  if (!node.children || SKIP.has(node.type)) return;
  const next: Node[] = [];
  for (const child of node.children) {
    const link = (id: string, inner: Node): Node => ({ type: "link", url: SESSION_LINK_PREFIX + id, children: [inner] });
    if (child.type === "text" && child.value) {
      for (const piece of splitSessionRefs(child.value, ids)) {
        next.push(typeof piece === "string" ? { type: "text", value: piece } : link(piece.id, { type: "text", value: piece.raw }));
      }
    } else if (child.type === "inlineCode" && child.value) {
      const id = resolveSessionRef(child.value.trim(), ids);
      next.push(id ? link(id, child) : child);
    } else {
      visit(child, ids);
      next.push(child);
    }
  }
  node.children = next;
}

/** A remark plugin: session ids in the text, and in inline code, become links to `patchbay://session/<id>`. */
export function remarkSessionLinks(ids: readonly string[]) {
  return () => (tree: Node) => {
    if (ids.length > 0) visit(tree, ids);
  };
}
