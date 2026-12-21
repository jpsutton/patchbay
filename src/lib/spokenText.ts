/**
 * What Read aloud says. The same words on every surface: prose, short code, and a stand-in
 * for a long fence or a diagram. Reasoning never reaches this function; callers pass the reply.
 */

const SHORT_CODE_LINES = 8;

export interface SpokenOptions {
  /** Read guids, hashes, ledger ids, PR numbers, paths and URLs as written. Off: shorten them. */
  identifiersInFull?: boolean;
}

export function spokenText(markdown: string, opts: SpokenOptions = {}): string {
  let s = markdown.replace(/\r\n/g, "\n");
  s = s.replace(/```([^\n]*)\n?([\s\S]*?)```/g, (_m, lang: string, body: string) => fence(lang, body));
  s = s.replace(/`([^`\n]+)`/g, "$1");
  s = s.replace(/!\[[^\]]*]\([^)]*\)/g, " ");
  s = s.replace(/\[([^\]]+)]\([^)]*\)/g, "$1");
  if (!opts.identifiersInFull) s = shortenIdentifiers(s);
  s = s
    .split("\n")
    .filter((line) => !/^\s*\|.*\|\s*$/.test(line))
    .join("\n");
  s = s.replace(/^#{1,6}\s+/gm, "");
  s = s.replace(/[*_~>]+/g, "");
  s = s.replace(/<[^>\n]+>/g, " ");
  s = s.replace(/[ \t]+/g, " ");
  s = s.replace(/\n{2,}/g, "\n");
  return s
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .join("\n")
    .trim();
}

/** Spoken stand-in for a name with dots: no "." and only non-breaking spaces, so `speechChunks` never cuts it. */
const dotted = (name: string) => name.replace(/\./g, "\u00a0dot\u00a0");
// Host and rest never end in sentence punctuation, so "...a/b. Then" keeps its period; ")" ends a URL.
const URL_RE = /https?:\/\/([^\s/?#)>\]]*[^\s/?#)>\].,;:!?])(?:[^\s)>\]]*[^\s)>\].,;:!?])?/g;
// Right before a hash: the word already says it is one, so only add "ending xxxx".
const HASH_LEAD_RE = /\b(?:commit|sha\d*|hash|id)[\s:=]*$/i;
const GUID_RE = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
const LEDGER_RE = /\b[a-z]{2,6}-\d{8}-(\d{1,3})\b/g;
// Absolute or home paths with 3+ segments; relative paths with 3+ segments ending in an extension.
const PATH_RE = /(?<![\w./:@+-])(?:(?:~|\.{1,2})?\/[\w.@+-]+(?:\/[\w.@+-]+){2,}|[\w.@+-]+(?:\/[\w.@+-]+){2,}\.[A-Za-z0-9]{1,8})(?![\w/])/g;
const PR_RE = /(?:\bPR\s*)?(?<![\w&/#])#(\d{2,6})\b/g;
// 7-40 hex digits holding a digit and a letter, so "deadbeef", "1234567" and "decade" stay words/numbers.
// Not touching - or . on the left (dates, versions, ids) or - on the right.
const HASH_RE = /(?<![\w.\-/])(?=[0-9a-f]*\d)(?=[0-9a-f]*[a-f])[0-9a-f]{7,40}(?![\w-])/gi;

/**
 * Identifiers read badly letter by letter, so say the part that helps. Rules, in order:
 * URL -> host only; guid -> "an ID ending xxxx"; ledger id pb-20261219-14 -> "item 14";
 * long path -> "file name"; #772 -> "pull request 772"; commit/hash -> "commit ending xxxx"
 * (last 4). Versions (1.2.3), dates, short numbers and plain words never match.
 */
function shortenIdentifiers(s: string): string {
  return s
    .replace(URL_RE, (_m, host: string) => dotted(host.replace(/^[^@]*@/, "").replace(/^www\./, "").replace(/:\d+$/, "")))
    .replace(GUID_RE, (m) => `an ID ending ${m.slice(-4)}`)
    .replace(LEDGER_RE, (_m, n: string) => `item ${Number(n)}`)
    .replace(PATH_RE, (m) => {
      const name = m.split("/").filter(Boolean).pop() ?? m;
      return `file ${dotted(name)}`;
    })
    .replace(PR_RE, "pull request $1")
    .replace(HASH_RE, (m, ...a) => {
      const offset = a[a.length - 2] as number;
      const whole = a[a.length - 1] as string;
      return `${HASH_LEAD_RE.test(whole.slice(Math.max(0, offset - 12), offset)) ? "" : "commit "}ending ${m.slice(-4)}`;
    });
}

function fence(lang: string, body: string): string {
  if (/mermaid/i.test(lang)) return " Diagram. ";
  const lines = body
    .replace(/\s+$/, "")
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean);
  if (lines.length === 0) return " ";
  if (lines.length > SHORT_CODE_LINES || lines.some((l) => l.startsWith("+") || l.startsWith("-") || l.startsWith("diff "))) {
    return " Code block. ";
  }
  return ` Code: ${lines.join(", ")}. `;
}

/** Characters in the first piece, so speech starts quickly however long the reply is. */
const FIRST_CHUNK = 160;

/**
 * Sentence-sized pieces so Stop lands between them. Pieces grow: the first holds about
 * `first` characters and each later one is twice as long as the one before, up to `max`.
 * A short first piece means audio starts early. A longer later piece means fewer joins, and
 * the next piece can be made while the current one plays.
 */
export function speechChunks(text: string, max = 320, first = FIRST_CHUNK): string[] {
  const sentences: string[] = [];
  let cur = "";
  for (const ch of text) {
    cur += ch;
    if (ch === "\n" || ch === "." || ch === "!" || ch === "?") {
      const piece = cur.trim();
      if (piece) sentences.push(piece);
      cur = "";
    }
  }
  const tail = cur.trim();
  if (tail) sentences.push(tail);

  const out: string[] = [];
  let limit = Math.min(max, Math.max(1, first));
  const grow = () => {
    limit = Math.min(max, limit * 2);
  };
  const push = (piece: string) => {
    if (piece.length <= max) {
      out.push(piece);
      return;
    }
    // Cut at a plain space when one is near; a replacement like "github dot com" has none.
    let rest = piece;
    while (rest.length > max) {
      const sp = rest.lastIndexOf(" ", max);
      const cut = sp > 0 ? sp : max;
      out.push(rest.slice(0, cut).trim());
      rest = rest.slice(cut).trim();
    }
    if (rest) out.push(rest);
  };
  let buf = "";
  for (const sentence of sentences) {
    const next = buf ? `${buf} ${sentence}` : sentence;
    if (next.length > limit && buf) {
      push(buf);
      grow();
      buf = sentence;
    } else {
      buf = next;
    }
  }
  if (buf) push(buf);
  return out;
}

/** Characters in the first segment sent to the rewriting model, so speech starts quickly. */
const FIRST_SEGMENT = 500;
const MAX_SEGMENT = 3000;

/**
 * Cut markdown into parts for the rewriting model, at blank lines and never inside a code
 * fence. The first part is short so audio starts early; later parts double up to a cap, so
 * the model makes the next part while the current one plays. Joined, the parts are the input.
 */
export function speechSegments(markdown: string, first = FIRST_SEGMENT, max = MAX_SEGMENT): string[] {
  const blocks: string[] = [];
  let cur: string[] = [];
  let fenced = false;
  const flush = () => {
    if (cur.length) blocks.push(cur.join("\n"));
    cur = [];
  };
  for (const line of markdown.replace(/\r\n/g, "\n").split("\n")) {
    if (/^\s*(```|~~~)/.test(line)) fenced = !fenced;
    if (!fenced && line.trim() === "") flush();
    else cur.push(line);
  }
  flush();

  const out: string[] = [];
  let limit = Math.min(max, Math.max(1, first));
  let buf = "";
  for (const block of blocks) {
    const next = buf ? `${buf}\n\n${block}` : block;
    if (next.length > limit && buf) {
      out.push(buf);
      limit = Math.min(max, limit * 2);
      buf = block;
    } else {
      buf = next;
    }
  }
  if (buf) out.push(buf);
  return out;
}

/** Agent prose written after the latest user message in a Code session. */
export function proseSinceLastUser(entries: { kind: string; text?: string }[]): string {
  let start = 0;
  entries.forEach((e, i) => {
    if (e.kind === "user") start = i + 1;
  });
  return entries
    .slice(start)
    .filter((e) => e.kind === "agent" && e.text)
    .map((e) => e.text as string)
    .join("\n\n");
}

/** Where live reading of a Code session has got to. */
export interface LiveCursor {
  /** Index of the first entry not fully spoken. */
  next: number;
  /** Characters of that entry already spoken. */
  spoken: number;
}

type LiveEntry = { kind: string; text?: string };

/** Start at what is on screen now: the message being written, if any, and everything after. */
export function liveCursorNow(entries: LiveEntry[]): LiveCursor {
  const last = entries[entries.length - 1];
  return { next: last?.kind === "agent" ? entries.length - 1 : entries.length, spoken: 0 };
}

/**
 * The agent prose that can be spoken now. A message is done once another entry follows it.
 * The last one is done only when `settled` (the turn is idle). Text added to a spoken last
 * entry later is picked up by the next call, so nothing is read twice or dropped.
 */
export function takeLiveProse(
  entries: LiveEntry[],
  from: LiveCursor,
  settled: boolean,
): { texts: string[]; cursor: LiveCursor } {
  let next = from.next;
  let spoken = from.spoken;
  if (next > entries.length) {
    next = entries.length;
    spoken = 0;
  }
  const texts: string[] = [];
  for (let i = next; i < entries.length; i++) {
    const e = entries[i];
    const last = i === entries.length - 1;
    if (e.kind !== "agent" || !e.text) {
      next = i + 1;
      spoken = 0;
      continue;
    }
    if (last && !settled) break;
    const piece = e.text.slice(Math.min(spoken, e.text.length));
    if (piece.trim()) texts.push(piece);
    if (last) {
      next = i;
      spoken = e.text.length;
    } else {
      next = i + 1;
      spoken = 0;
    }
  }
  return { texts, cursor: { next, spoken } };
}

/** The parts of one AskUserQuestion the ear needs. `AgentQuestion` fits this shape. */
export interface SpeechQuestion {
  prompt: string;
  options: { label: string; description?: string | null }[];
  multi?: boolean;
  freeText?: boolean;
  skippable?: boolean;
}

/**
 * One question as speech: the prompt, then each option in the order the card shows them, then
 * the hints the card renders. Returns markdown-ish text; `spokenText`/`speechFeed` do the usual
 * clean-up, so links, emphasis and code in an agent's prompt read the same way as in a reply.
 */
export function questionSpeech(q: SpeechQuestion): string {
  const lines = [q.prompt.trim()];
  if (q.multi) lines.push("Choose any that apply.");
  q.options.forEach((o, i) => {
    const label = o.label.trim();
    const desc = o.description?.trim();
    lines.push(`Option ${i + 1}: ${label}${desc ? `. ${desc}` : ""}`);
  });
  if (q.freeText) lines.push("Or choose Something else and type your own answer.");
  if (q.skippable) lines.push("You can skip this question.");
  return lines.filter(Boolean).join("\n");
}

/** A whole form in order, for the automatic Listen path: one arrival is one reading. */
export function questionFormSpeech(form: { questions: SpeechQuestion[] }): string {
  return form.questions.map(questionSpeech).join("\n\n");
}

/** Where live reading of a session's question forms has got to. */
export interface LiveQuestionCursor {
  /** The session whose questions this tracks. */
  id: string;
  /** requestIds already accounted for: pending at join, spoken, or suppressed by Stop. */
  seen: Set<string>;
}

/**
 * The question forms that arrived since the last call. A form already pending when listening
 * starts is history, not a new arrival — the same "join a turn mid-way, read nothing from
 * history" rule `liveCursorNow`/`takeLiveProse` use. Each later arrival is returned exactly
 * once, so re-renders and answering/skipping (which removes a form) never re-speak it.
 */
export function takeLiveQuestions(
  questions: { requestId: string; form: { questions: SpeechQuestion[] } }[],
  from: LiveQuestionCursor | null,
  id: string,
  listening: boolean,
): { forms: { requestId: string; text: string }[]; cursor: LiveQuestionCursor | null } {
  if (!listening) return { forms: [], cursor: null };
  if (!from || from.id !== id) {
    return { forms: [], cursor: { id, seen: new Set(questions.map((q) => q.requestId)) } };
  }
  const seen = new Set(from.seen);
  const forms: { requestId: string; text: string }[] = [];
  for (const q of questions) {
    if (seen.has(q.requestId)) continue;
    seen.add(q.requestId);
    forms.push({ requestId: q.requestId, text: questionFormSpeech(q.form) });
  }
  return { forms, cursor: { id, seen } };
}
