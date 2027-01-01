import { create } from "zustand";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  api,
  errorText,
  type AgentCapabilities,
  type AgentExtensions,
  type AgentId,
  type AcpCommand,
  type AcpConfigOption,
  type AcpModels,
  type AcpModes,
  type AcpPermissionRequest,
  type AgentQuestionForm,
  type AcpPlanEntry,
  type AcpToolCall,
  type AcpUpdate,
  type AuthChoice,
  type CodeEvent,
  type CodeEnvelope,
  type CodeResume,
  type EventPoint,
  type Attachment,
  type CodeSession,
  type Conversation,
  type Model,
  type Provider,
  type GoalView,
  type Subagent,
  type UsageView,
  type PlanAccount,
  type AntigravityPlanLimits,
  type CursorPlanLimits,
  type Preferences,
  type MeshStatus,
  type MeshChatEvent,
  type ScheduledRun,
  type ScheduledTask,
  defaultPreferences,
  ResumeCandidate,
  ResumeResult,
} from "./ipc";

import { setIconSize } from "./iconSize";
import { notifyInBackground } from "./notify";
import { endedRunsForNotice, runStateLabel, seedRunStates, taskName } from "./scheduled";
import { activityOf, strongest, type Activity } from "./activity";
import { isNarrowWeb, isRemoteApp } from "./platform";
import { applyUnqueued, handBack } from "./queueMirror";
import { sameLive, type CodeLive } from "./sessionLive";
import { loadStringList, saveStringList } from "./manualOrder";
import * as paneLogic from "./panes";
import { isForegroundUpdate } from "./codeWorking";
import { chunkChars, phaseOf, type Phase } from "./workingStatus";
import { mergeToolCall } from "./mergeToolCall";
import { trackStall } from "./stall";
import { adoptEarlier } from "./earlierHistory";
import { dropRewound, mergeChat, removedTurns, type Chat, type Rewind } from "./mergeChat";
import { slimTranscript } from "./transcriptSlim";
import { appendText } from "./streamText";
import { readSteers } from "./readSteers";
import { appendUserChunk, withoutNote } from "./harness";
import { confirmUserEntry } from "./confirmUserEntry";
import { planUpdateOf } from "./todoPlan";
import { applyChange, type LayoutChange, type SidebarEntry } from "./sidebarLayout";
import { applySpawned, applyState, stampFailed } from "./subagents";
import { turnWroteToolCallAsText } from "./textToolCall";
import { noticeEntry, refusalEntry } from "./refusal";

export { codeWorking, FOREGROUND_IDLE_MS, hasActiveForegroundTools } from "./codeWorking";
export { harnessTags } from "./harness";

export type Mode = "chat" | "code";

export type Entry =
  /** `promptId`: names the prompt in its `userPrompt` events, so each shows once. `pending`: steered
   *  into the running turn, and the agent has not taken a step since (see `readSteers`). `waitFor`:
   *  the tool calls that were running when it came in; the agent reads it once they are done.
   *  `origin`: `agent:<node>:<session>` for a prompt delivered by another agent in the mesh;
   *  absent for a human prompt (backward compatible with older hosts/transcripts). */
  | { kind: "user"; text: string; attachments?: Attachment[]; promptId?: string; origin?: string; at?: number; pending?: boolean; waitFor?: string[] }
  | { kind: "agent"; text: string; at?: number }
  /** An image the agent sent in its reply (an ACP image block). */
  | { kind: "image"; data: string; mimeType: string; from?: "user" }
  | { kind: "thought"; text: string }
  | { kind: "tool"; id: string }
  | { kind: "error"; text: string }
  | { kind: "info"; text: string }
  /** Something the agent logged for the user that is not part of the model's conversation (a
   *  provider refusal, say). `text` is server-influenced: render as text only. */
  | { kind: "notice"; noticeKind: string; text: string; recommendedModel?: string }
  /** A replayed user-role message the agent's harness wrote (a reminder, a slash command's output). */
  | { kind: "harness"; text: string }
  /** A replayed marker that the user stopped the turn. */
  | { kind: "cancelled" }
  /** The turn ended with a tool call the model wrote as text, so it never ran (see `textToolCall`). */
  | { kind: "textToolCall" }
  /** Something the agent sent that Patchbay can't show, with its raw payload as capped JSON
   *  text (see `rawText`); `count` times this turn. */
  | { kind: "unrecognized"; text: string; raw: string; count?: number };

/** A prompt waiting for the running turn to end (agents that can't take one mid-turn). */
export interface QueuedPrompt {
  promptId: string;
  text: string;
  attachments?: Attachment[];
  /** The mesh node that sent it. */
  origin: string;
  /** Learned from a catch-up, not live: never handed back to a composer. */
  replayed?: boolean;
}

/** What a composer gets back when queued prompts it sent won't be. */
export interface ComposerRestore {
  text: string;
  attachments: Attachment[];
}

export interface TranscriptPart {
  entries: Entry[];
  toolCalls: Record<string, AcpToolCall>;
}

/** A page of this agent's older history, read back from its session file. `id` keeps its rows' keys. */
export interface OlderPage extends TranscriptPart {
  id: number;
}

export interface CodeState {
  status: "idle" | "starting" | "ready" | "exited";
  busy: boolean;
  /**
   * This window's view may lack turns the saved transcript has: a save merges the two (see
   * `saveTranscript`) instead of replacing the saved one.
   */
  partial: boolean;
  /** The turns came from the session file on the host, so a loading agent's replay of it is skipped. */
  fileHistory: boolean;
  /**
   * Built only from live events: this window never opened the session (every window gets every
   * session's events), so it holds just the turns seen since. Never saved, since that would replace
   * the whole saved transcript with those turns, and opening the session attaches for a whole view.
   * An attach, a conversation replay or a successful saved transcript read clears it.
   */
  placeholder: boolean;
  entries: Entry[];
  toolCalls: Record<string, AcpToolCall>;
  plan: AcpPlanEntry[] | null;
  models: AcpModels | null;
  modes: AcpModes | null;
  permissions: { requestId: string; request: AcpPermissionRequest }[];
  questions: { requestId: string; form: AgentQuestionForm }[];
  usage: UsageView | null;
  commands: AcpCommand[];
  capabilities: AgentCapabilities | null;
  /** The agent's own id for this session, from its last `sessionReady` (the saved one can lag). */
  acpSessionId: string | null;
  /** Who the agent says it is (name, version), from `initialize`. */
  agentInfo: { name?: string; title?: string; version?: string } | null;
  /** Session config options besides model and mode (e.g. reasoning effort). */
  configOptions: AcpConfigOption[];
  /** Non-standard extensions the agent understands; gates rewind and the like. */
  extensions: AgentExtensions;
  /** What the agent does without asking, whatever the session's approval mode. */
  approvalGaps: string[];
  /** The agent waits for a sign-in: before it starts a session, or mid-session. */
  auth: { message: string; methods: AuthChoice[] } | null;
  /** The folder a person is being asked to trust, so that Cursor can start in it. */
  trust: string | null;
  /** The host reported this turn quiet that many seconds ago (`lib/stall.ts`); null otherwise. */
  stalled: number | null;
  /** Prompts waiting for the running turn to end. */
  queued: QueuedPrompt[];
  /** Queued prompts this window sent that a stop dropped, for its composer to take back. */
  restore: ComposerRestore | null;
  /** Tool call id -> why a saved rule or the approval mode approved it. */
  autoApproved: Record<string, string>;
  /** Cached transcript from a previous run, shown until (or unless) the agent replays it. */
  history: TranscriptPart | null;
  /** Turns run by agents the session had before its current one: shown, never replayed. */
  earlier: TranscriptPart | null;
  /**
   * Pages of this agent's history older than `entries`, read back from its session file when the
   * user scrolled to the top (`loadOlderHistory`); oldest first.
   */
  older: OlderPage[];
  /** Where the oldest page read so far starts in the session file. Above 0, earlier turns can still be read. */
  pagedFrom: number;
  /** User prompts before the first page this window read: a rewind or fork counts from there. */
  promptBase: number;
  /** `entries` is the newest part of the conversation only, so it must not be saved over the cached transcript. */
  windowed: boolean;
  olderLoading: boolean;
  /** The last read of an older page failed: stop loading on scroll, offer a retry. */
  olderError: boolean;
  /** `agentConfigRev` this agent was started with; older ones restart when idle. */
  configRev: number;
  /** `catalogRev` this agent was started with, for agents that run on Patchbay's models. */
  catalogRev: number;
  /**
   * Last time a foreground session update arrived (agent text, thoughts, tools — not
   * background terminal streaming alone). Used with {@link codeWorking}.
   */
  lastForegroundAt: number | null;
  /** What the agent last did in the foreground; with {@link lastForegroundAt}, says what it is doing. */
  lastPhase: Phase | null;
  /** When the running prompt turn began; null between turns. */
  turnStartedAt: number | null;
  /** Characters of text and thoughts streamed this turn, for a rough token count. */
  turnChars: number;
  /** Subagents under this session: harness `subagents_update` and ACP spawn announcements. */
  subagents: Subagent[];
  /** When the last harness `subagents_update` arrived, to count idle time on from it. */
  subagentsAt: number | null;
  /** The session's `/goal` (Patchbay's own agent), or null when none is set. */
  goal: GoalView | null;
}

export interface ChatStream {
  assistantId: string | null;
  text: string;
  reasoning: string;
  status: string | null;
  error: string | null;
  running: boolean;
  /** Name of the mesh node streaming it, when that isn't this one. */
  remote?: string | null;
}

export const emptyCode = (): CodeState => ({
  status: "idle",
  busy: false,
  partial: false,
  fileHistory: false,
  placeholder: false,
  entries: [],
  toolCalls: {},
  plan: null,
  models: null,
  modes: null,
  permissions: [],
  questions: [],
  usage: null,
  commands: [],
  capabilities: null,
  acpSessionId: null,
  agentInfo: null,
  configOptions: [],
  extensions: { statusLine: false, rewind: false },
  approvalGaps: [],
  auth: null,
  trust: null,
  stalled: null,
  queued: [],
  restore: null,
  autoApproved: {},
  history: null,
  earlier: null,
  older: [],
  pagedFrom: 0,
  promptBase: 0,
  windowed: false,
  olderLoading: false,
  olderError: false,
  configRev: 0,
  catalogRev: 0,
  lastForegroundAt: null,
  lastPhase: null,
  turnStartedAt: null,
  turnChars: 0,
  subagents: [],
  subagentsAt: null,
  goal: null,
});

/** `next` with the turn clock started or cleared when `busy` flipped between `prev` and it. */
function trackTurn(prev: CodeState, next: CodeState): CodeState {
  if (prev.busy === next.busy) return next;
  return next.busy
    ? { ...next, turnStartedAt: Date.now(), turnChars: 0, lastPhase: null }
    : { ...next, turnStartedAt: null, turnChars: 0 };
}

// The default permission mode isn't here: it only seeds new sessions, and agents always ask.
const AGENT_PREF_KEYS: (keyof Preferences)[] = [
  "agentInstructions",
  "webFetch",
  "autoCompactPercent",
  "autoCompactCap",
  "backgroundSummaries",
  "claudeConfig",
  "agentPaths",
  "agentProviders",
  "codexQuestionForms",
];

/** Saved preferences with defaults filled in for anything an older backend leaves out. */
function withDefaults(loaded: Partial<Preferences> | null | undefined): Preferences {
  return {
    ...defaultPreferences,
    ...loaded,
    claudeConfig: { ...defaultPreferences.claudeConfig, ...loaded?.claudeConfig },
    usageLimit: { ...defaultPreferences.usageLimit, ...loaded?.usageLimit },
    cursorUsageLimit: { ...defaultPreferences.cursorUsageLimit, ...loaded?.cursorUsageLimit },
    agentEngine: { ...defaultPreferences.agentEngine, ...loaded?.agentEngine },
  };
}

/** Show and apply saved preferences; agents restart when a setting they run with changed. */
function setPrefs(next: Preferences) {
  const prev = useStore.getState().prefs;
  useStore.setState({ prefs: next });
  applyUiPrefs(next);
  if (AGENT_PREF_KEYS.some((k) => JSON.stringify(prev[k]) !== JSON.stringify(next[k]))) {
    useStore.getState().bumpAgentConfig();
  }
}


/** Sessions whose refused save already showed its notice, so it appears once. */
const saveFailureShown = new Set<string>();

/** A save that didn't land: logged, and shown once in the session (the cache stops updating). */
function saveFailed(id: string, why: unknown) {
  console.error(`saving the transcript of ${id} failed:`, why);
  if (saveFailureShown.has(id)) return;
  saveFailureShown.add(id);
  const note: Entry = { kind: "info", text: "The saved transcript could not be updated, so other devices and a reload may show older history." };
  // Deferred: a save from inside the reducer would be overwritten by the batch's own store update.
  queueMicrotask(() =>
    useStore.setState((st) => {
      const s = st.code[id];
      return s ? { code: { ...st.code, [id]: { ...s, entries: [...s.entries, note] } } } : st;
    }),
  );
}

/** Sessions whose view missed events that a catch-up has not brought back yet. */
const gapped = new Set<string>();
/** The point of the event the reducer is applying now, while `applyCodeEvents` runs. */
let stepPoint: EventPoint | undefined;

/**
 * Pending startup reads, the last turn finished while each is in flight, and the point at which the
 * turn of each prompt ended.
 */
interface Restoring { finished?: CodeState; stepPoint?: EventPoint; ended: Map<string, EventPoint> }
const restoring = new Map<string, Restoring>();
/** Sessions whose host has a transcript saved up to this point, which had not reached this window yet. */
const behind = new Map<string, EventPoint>();
/** Whether a transcript that goes up to `through` has the event at `point`. */
const covers = (through: EventPoint | null | undefined, point: EventPoint | undefined) =>
  !!through && !!point && through.s === point.s && through.n >= point.n;

/** A view to save. `kept`: its entries that stay, fewer than it has when the user rewound it. */
interface Save {
  s: CodeState;
  kept: Entry[];
  stepPoint?: EventPoint;
  /** Rewinds made elsewhere that this window learned of after the view was taken. */
  fresh: Rewind[];
}
/**
 * Saves per session, one after another, each from its read to the end of its write: an older view must
 * not land after a newer one. The first is under way. `null`: write the newest again (see `hung`).
 */
const saves = new Map<string, { queue: (Save | null)[]; idle: Promise<void> }>();
/** The newest transcript written while an earlier write has not answered, and how many have not. */
const hung = new Map<string, { count: number; json: string | null }>();
/** How long a save waits for its read, and for its write, before the next one goes ahead. */
const SAVE_WAIT_MS = 20_000;
const within = <T>(answer: Promise<T>, otherwise: T): Promise<T> =>
  new Promise((resolve) => {
    const timer = setTimeout(() => resolve(otherwise), SAVE_WAIT_MS);
    void answer.then((x) => (clearTimeout(timer), resolve(x)));
  });

/** Persist what the transcript shows, so the session renders before the agent replays it. */
function saveTranscript(id: string, s: CodeState, reach: { stepPoint?: EventPoint } = { stepPoint }, kept = s.entries) {
  const rewound = kept !== s.entries;
  // A view with a gap in it (events missed, the catch-up not in yet) is not saved: it would replace the
  // last whole transcript, and its reach, with one that lacks those events. Nor is one whose earlier turns
  // still wait in `history`, nor the newest page alone.
  if ((!rewound && (s.windowed || s.entries.length === 0)) || s.placeholder || s.history || gapped.has(id)) return;
  const save: Save = { s, kept, stepPoint: reach.stepPoint, fresh: [] };
  const queue = saves.get(id)?.queue;
  const last = queue && queue.length > 1 ? queue[queue.length - 1] : null;
  // A view that only goes on from the one still waiting has all of it.
  if (last && !rewound && last.kept === last.s.entries && last.s.partial === s.partial && last.s.earlier === s.earlier &&
    last.kept.every((x, i) => x === s.entries[i])) {
    queue![queue!.length - 1] = { ...save, fresh: last.fresh };
  } else enqueueSave(id, save);
}

function enqueueSave(id: string, save: Save | null) {
  const line = saves.get(id);
  if (line) {
    line.queue.push(save);
    return;
  }
  const queue = [save];
  const here = { queue, idle: Promise.resolve() };
  saves.set(id, here);
  // Gone from `saves` once the session was deleted: then nothing more is written.
  const live = () => saves.get(id) === here;
  const run = async () => {
    while (live() && queue.length) {
      try {
        const next = queue[0];
        // What is stored is read first: another window may have rewound the chat, and a view that may lack
        // saved turns becomes one with them.
        const saved = next && (await within(readTranscript(id), unread));
        if (!live()) return;
        const json = next ? transcriptToSave(id, next, saved!) : hung.get(id)?.json;
        if (json) await writeTranscript(id, json);
        if (!next && !hung.get(id)?.count) hung.delete(id);
      } catch (e) {
        saveFailed(id, e);
      }
      queue.shift();
    }
    if (live()) saves.delete(id);
  };
  here.idle = run();
}

/** Write it, and wait for the answer, but not for ever. */
async function writeTranscript(id: string, json: string) {
  const open = hung.get(id);
  if (open) open.json = json;
  let answered = false;
  const answer = api.saveCodeTranscript(id, json).catch((e) => saveFailed(id, e)).then(() => (answered = true));
  if ((await within(answer, false)) || answered) return;
  const late = hung.get(id) ?? { count: 0, json: null };
  hung.set(id, late);
  late.count++;
  void answer.then(() => {
    late.count--;
    if (hung.get(id) !== late) return;
    // It may have landed on top of newer ones: then the newest goes again, unless this was its text.
    if (late.json && late.json !== json) enqueueSave(id, null);
    else if (!late.count) hung.delete(id);
  });
}

/** The page goes away: send the newest view still waiting, without the read it can't wait for. */
export function flushSaves() {
  for (const [id, { queue }] of saves) {
    for (const save of [...queue].reverse()) {
      const json = save && transcriptToSave(id, save, unread);
      if (!json) continue;
      api.saveCodeTranscript(id, json).catch(() => {});
      break;
    }
  }
}
if (typeof window !== "undefined") window.addEventListener?.("pagehide", flushSaves);

/** The transcript a save writes over `saved`, if it may; what that brings also goes on screen. */
function transcriptToSave(id: string, { s, kept, stepPoint, fresh }: Save, saved: Saved): string | null {
  const rewound = kept !== s.entries;
  const host = behind.get(id);
  // Not merged with the newest saved copy, a save would write over it.
  if ((s.partial || s.windowed) && (saved.failed || (host && !covers(saved.through, host)))) return null;
  // Only the newest page is shown, and nothing was saved: nothing to remove.
  if (s.windowed && !saved.history) return null;
  behind.delete(id);
  learnRewinds(id, saved.rewound);
  let all: Chat = s;
  if (s.partial || rewound) {
    const { cut, ...merged } = mergeChat({ ...(saved.history ?? noTurns), earlier: saved.earlier }, s, kept.length);
    all = rewound ? { ...merged, entries: merged.entries.slice(0, cut) } : merged;
    if (rewound) addRewinds(id, [{ at: Math.max(Date.now(), (rewinds.get(id)?.at(-1)?.at ?? 0) + 1), turns: removedTurns(merged, cut) }]);
  }
  all = dropRewound(all, fresh);
  const slim = slimTranscript(all.entries, all.toolCalls, all.earlier ?? undefined, undefined, stepPoint);
  if (slim.tooBig) {
    saveFailed(id, "transcript still over the size limit after dropping every payload");
    return null;
  }
  // Last: the host reads `through` at the start, and versions without this field pass over it.
  const marks = rewinds.get(id);
  const json = marks ? `${slim.json.slice(0, -1)},"rewound":${JSON.stringify(marks)}}` : slim.json;
  const cur = useStore.getState().code[id];
  if (!cur) return json;
  // Whole from here on, unless something came meanwhile: then the next save merges again. The session
  // file's page stays as the file has it: a rewind counts its messages. What was rewound goes from any.
  const whole = cur.entries === kept && !cur.windowed && !cur.fileHistory;
  const shown = whole ? all : dropRewound(cur, fresh);
  const history = cur.history && dropRewound(cur.history, fresh);
  if (shown.entries === cur.entries && history === cur.history) return json;
  const next = { entries: shown.entries, toolCalls: { ...shown.toolCalls, ...cur.toolCalls }, earlier: shown.earlier ?? null, history, partial: cur.partial && !whole };
  useStore.setState((st) => ({ code: { ...st.code, [id]: { ...cur, ...next } } }));
  return json;
}

/** The rewinds of each session this window knows of. */
const rewinds = new Map<string, Rewind[]>();
/** When this window took each session's view from storage: a rewind before that is in it already. */
const viewedAt = new Map<string, number>();
const addRewinds = (id: string, list: Rewind[]) => rewinds.set(id, [...(rewinds.get(id) ?? []), ...list].slice(-20));
/** Take note of the rewinds in storage; returns those that are new here, whose turns this window may still show. */
function learnRewinds(id: string, list: Rewind[]): Rewind[] {
  const last = rewinds.get(id)?.at(-1)?.at ?? 0;
  const found = list.filter((x) => x.at > last);
  if (!found.length) return [];
  addRewinds(id, found);
  // Of a rewind older than the view only prompt ids still count: the same words may have been said since.
  const since = viewedAt.get(id) ?? 0;
  const fresh = found.map((x) => (x.at >= since ? x : { ...x, turns: x.turns.filter((t) => t.id).map((t) => ({ ...t, key: "" })) }));
  for (const save of saves.get(id)?.queue ?? []) save?.fresh.push(...fresh);
  return fresh;
}

type Saved = { history: TranscriptPart | null; earlier: TranscriptPart | null; through: EventPoint | null; rewound: Rewind[]; failed?: true };
const unread: Saved = { history: null, earlier: null, through: null, rewound: [], failed: true };

/** The saved transcript: the current agent's part (`history`) and earlier agents' (`earlier`). */
async function loadTranscript(id: string): Promise<Saved> {
  // With the turns whose save is still under way.
  const pending = saves.get(id);
  if (pending) await within(pending.idle, undefined);
  return readTranscript(id);
}

async function readTranscript(id: string): Promise<Saved> {
  const part = (p?: Partial<TranscriptPart>): TranscriptPart | null =>
    p?.entries?.length ? { entries: p.entries, toolCalls: p.toolCalls ?? {} } : null;
  try {
    const raw = await api.getCodeTranscript(id);
    if (raw === null) return { history: null, earlier: null, through: null, rewound: [] };
    const v = JSON.parse(raw) as Partial<TranscriptPart> & { earlier?: Partial<TranscriptPart>; through?: EventPoint; rewound?: Rewind[] };
    if (!Array.isArray(v?.entries) || (v.earlier && !Array.isArray(v.earlier.entries))) {
      return unread;
    }
    return { history: part(v), earlier: part(v.earlier), through: v.through ?? null, rewound: v.rewound ?? [] };
  } catch {
    return unread;
  }
}

/**
 * The cards a page of stored history shows: its updates run through the reducer live events use,
 * on an empty state, so they come out as `session/load` would have built them.
 */
function partFromUpdates(id: string, updates: AcpUpdate[]): TranscriptPart {
  let s = emptyCode();
  for (const update of updates) s = stepCodeEvent(id, s, { type: "update", update });
  return { entries: s.entries, toolCalls: s.toolCalls };
}

let olderPageSeq = 0;


/** Raise a session's stored activity (its sidebar icon) to `found`; it never goes back down. */
function recordActivity(id: string, found: Activity) {
  const st = useStore.getState();
  const sess = st.codeSessions.find((x) => x.id === id);
  if (!sess) return;
  const next = strongest(sess.activity, found)!;
  if (next === sess.activity) return;
  useStore.setState({ codeSessions: st.codeSessions.map((x) => (x.id === id ? { ...x, activity: next } : x)) });
  api.updateCodeSession(id, { activity: next }).catch(() => {});
}

let backfilling = false;

/** Sessions from before activity was tracked: work it out once from their saved transcripts. */
async function backfillActivity() {
  if (backfilling) return;
  backfilling = true;
  try {
    for (const s of useStore.getState().codeSessions.filter((x) => x.activity === null)) {
      const { history, earlier } = await loadTranscript(s.id);
      const calls = [...Object.values(earlier?.toolCalls ?? {}), ...Object.values(history?.toolCalls ?? {})];
      recordActivity(s.id, history || earlier ? activityOf(calls) : "chat");
    }
  } finally {
    backfilling = false;
  }
}

export interface ConfirmRequest {
  title: string;
  body: string;
  confirmLabel?: string;
  /** A second way to go on, between Cancel and the confirm button; it comes back as `alt` with `ok` false. */
  altLabel?: string;
  danger?: boolean;
  /** Focus Cancel instead of the confirm button, so that Enter changes nothing. */
  focusCancel?: boolean;
  checkbox?: { label: string; checked: boolean };
  /** A text field, e.g. for renaming; its value comes back in `text`. */
  input?: { value: string; label: string };
}

export interface ConfirmResult {
  ok: boolean;
  checked: boolean;
  /** The `altLabel` button was pressed. */
  alt?: boolean;
  text?: string;
}

export interface Alert {
  title: string;
  body: string;
  actions: { label: string; primary?: boolean; run: () => void }[];
  /** A mesh problem kind: the alert goes away once the mesh no longer reports it. */
  meshKind?: string;
}

interface Store {
  mode: Mode;
  paletteOpen: boolean;
  setPaletteOpen: (o: boolean) => void;
  /** Section the next Settings open lands on (e.g. "usage"). */
  settingsSection: string | null;
  openSettingsAt: (section: string) => void;
  /** Scroll the chat to this message once it is loaded. */
  pendingJump: { conversationId: string; messageId: string } | null;
  setPendingJump: (j: Store["pendingJump"]) => void;
  /** Open find in this Code session with this text, once its view is up (a hit from search across sessions). */
  pendingFind: { sessionId: string; query: string } | null;
  setPendingFind: (f: Store["pendingFind"]) => void;
  /** Text from the quick-entry window, to send as a new chat. */
  pendingQuickPrompt: string | null;
  setPendingQuickPrompt: (t: string | null) => void;
  /** Per-conversation reasoning effort override for the next messages ("new" before one exists). */
  chatEffort: Record<string, string>;
  setChatEffort: (key: string, effort: string) => void;
  /** Bumped whenever settings that shape the agent change. */
  agentConfigRev: number;
  bumpAgentConfig: () => void;
  /** Bumped when Patchbay's providers or models actually change. */
  catalogRev: number;
  /** (Re)start the agent for a code session, showing the cached transcript meanwhile. */
  startAgent: (id: string) => Promise<void>;
  /** A person's answer to the trust card: `true` restarts the agent trusting the folder shown. */
  answerTrust: (id: string, trust: boolean) => Promise<void>;
  restartStaleAgents: () => void;
  settingsOpen: boolean;
  /** The Scheduled page overlay (desktop app on its own backend only). */
  scheduledOpen: boolean;
  scheduledTasks: ScheduledTask[];
  scheduledRuns: ScheduledRun[];
  /** Last seen state per run id, for the notification filter. */
  scheduledRunStates: Record<string, string>;
  /** False until the first refresh seeded `scheduledRunStates`. */
  scheduledSeeded: boolean;
  settingsDirty: boolean;
  setSettingsDirty: (dirty: boolean) => void;
  sidebarCollapsed: boolean;
  shortcutsOpen: boolean;
  /** The New session dialog (Code). */
  newSessionOpen: boolean;
  /** The Grok Bot target picker (Chat): pick a bot or group to start a conversation with. */
  gbotPickerOpen: boolean;
  importClaudeOpen: boolean;
  /** The Code session whose details dialog is open (see `code/SessionInfoDialog.tsx`). */
  sessionInfoId: string | null;
  /** The Code session whose "Set role…" dialog is open (see `code/SetRoleDialog.tsx`). */
  roleSessionId: string | null;
  /** Phase 2: the artifact share URL open in the phone's embedded viewer (see ShareViewer.tsx). */
  shareUrl: string | null;
  /**
   * A one-shot request to append text to the active composer's draft (pb-20261105-18). A component
   * anywhere in the transcript sets it; the mounted composer takes it atomically so split panes
   * can't both insert the same text. See `Composer`'s `seed` insert mode.
   */
  composerInsert: { id: number; text: string; mentions?: string[] } | null;
  /** Sidebar title filter. */
  sidebarQuery: string;
  providers: Provider[];
  models: Model[];
  defaultModelRef: string | null;
  conversations: Conversation[];
  activeConversationId: string | null;
  codeSessions: CodeSession[];
  /**
   * What the backend says each Code session is doing (`code_live`): the sidebar shows it for a
   * session this window has no state of its own for, such as one still running in patchbayd
   * from before the app was opened. Desktop and browser windows only.
   */
  codeLive: Record<string, CodeLive>;
  refreshCodeLive: () => Promise<void>;
  activeCodeSessionId: string | null;
  /** Code sessions in split panes (left→right or top→bottom); empty when not split. `activeCodeSessionId` is the focused one. */
  panes: string[];
  code: Record<string, CodeState>;
  chatStreams: Record<string, ChatStream>;
  toast: string | null;
  /** A problem toast: stays until dismissed or fixed. */
  alert: Alert | null;
  meshPopoverOpen: boolean;
  /** Each Claude account's last reported plan usage; empty until a turn on a Claude plan reports one. */
  planAccounts: PlanAccount[];
  planOpen: boolean;
  /** Last Cursor plan report from the dashboard poll or a mesh peer. */
  cursorPlanLimits: CursorPlanLimits | null;
  cursorPlanOpen: boolean;
  /** Last Antigravity plan report from the Cloud Code quota poll or a mesh peer. */
  antigravityPlanLimits: AntigravityPlanLimits | null;
  antigravityPlanOpen: boolean;
  /**
   * The sidebar's usage pane for the open Code session when its agent has no plan window (Grok,
   * Patchbay's own agent, an ACP agent); see components/SessionUsage.
   */
  sessionUsageOpen: boolean;
  prefs: Preferences;
  loadPrefs: () => Promise<void>;
  /** Preferences someone saved on this backend (another window or browser tab): show them here. */
  prefsSaved: (saved: Preferences) => void;
  /** Persist a change; resolves to an error message when the backend rejects it. */
  updatePrefs: (patch: Partial<Preferences>) => Promise<string | null>;
  confirm: (ConfirmRequest & { resolve: (r: ConfirmResult) => void }) | null;
  /** The relaunch resume picker (pb-20261111-22): candidates with still-set active-turn flags. */
  resumePicker: { candidates: ResumeCandidate[]; results: ResumeResult[] | null; busy: boolean } | null;

  askConfirm: (req: ConfirmRequest) => Promise<ConfirmResult>;
  /** Probe for sessions mid-turn when the app died; opens the picker when there are any. */
  initResumePicker: () => Promise<void>;
  /** Apply the picker's choices (checked = resume with one continue prompt; unchecked = clear). */
  applyResume: (checked: string[]) => Promise<void>;
  /** Dismiss the picker without changing any flag (the sessions are offered again next launch). */
  closeResumePicker: () => void;
  truncateCode: (id: string, entryIndex: number) => void;
  setMode: (m: Mode) => void;
  setSettingsOpen: (o: boolean) => void;
  setScheduledOpen: (o: boolean) => void;
  /** Reload tasks and runs; notify for runs that newly ended needing a person or broke. */
  refreshScheduled: () => Promise<void>;
  setSidebarCollapsed: (c: boolean) => void;
  setShortcutsOpen: (o: boolean) => void;
  /** Text the clipboard refused, shown to copy by hand (`ManualCopyDialog`). */
  manualCopy: string | null;
  setManualCopy: (text: string | null) => void;
  setNewSessionOpen: (o: boolean) => void;
  setGbotPickerOpen: (o: boolean) => void;
  setImportClaudeOpen: (o: boolean) => void;
  setSessionInfoId: (id: string | null) => void;
  setRoleSessionId: (id: string | null) => void;
  setShareUrl: (url: string | null) => void;
  /** Ask the active composer to append `text` to its draft. `mentions` registers @-mentioned files alongside the text. */
  insertIntoComposer: (text: string, mentions?: string[]) => void;
  /** Take (and clear) the pending insert. Only the first composer to call gets it. */
  takeComposerInsert: () => { id: number; text: string; mentions?: string[] } | null;
  setSidebarQuery: (q: string) => void;
  setToast: (t: string | null) => void;
  setAlert: (a: Alert | null) => void;
  setMeshPopoverOpen: (o: boolean) => void;
  setPlanAccounts: (a: PlanAccount[]) => void;
  setPlanOpen: (o: boolean) => void;
  setCursorPlanLimits: (l: CursorPlanLimits | null) => void;
  setCursorPlanOpen: (o: boolean) => void;
  setAntigravityPlanLimits: (l: AntigravityPlanLimits | null) => void;
  setAntigravityPlanOpen: (o: boolean) => void;
  setSessionUsageOpen: (o: boolean) => void;
  refreshCatalog: () => Promise<void>;
  setDefaultModel: (ref: string) => Promise<void>;
  refreshConversations: () => Promise<void>;
  selectConversation: (id: string | null) => void;
  refreshCodeSessions: () => Promise<void>;
  /** The Code sidebar's groups and folder order, synced across the mesh. Null until first loaded. */
  sidebarLayout: SidebarEntry[] | null;
  refreshSidebarLayout: () => Promise<void>;
  /** Show a layout change at once, then write it; reload if the write fails. */
  changeSidebarLayout: (change: LayoutChange) => Promise<void>;
  selectCodeSession: (id: string | null) => void;
  /** Open a Code session beside the open one; in a full split it replaces the pane on `side`. */
  openInSplit: (id: string, side: paneLogic.Side) => void;
  /** Open a Code session beside the open one, replacing the pane you're not in when the split is full. */
  openBeside: (id: string) => void;
  /** Open a session a link names: beside the open one if a pane is free and fits, else switch to it alone. */
  openLinked: (id: string) => void;
  /** The split a link set aside to show one session alone, or null. Any other pane action drops it. */
  splitMemory: paneLogic.SplitMemory | null;
  /** Bring the remembered split back as it was. */
  backToSplit: () => void;
  closePane: (id: string) => void;
  /** Move focus to the next or previous pane. */
  cyclePane: (delta: 1 | -1) => void;
  swapPanes: () => void;
  swapPaneSession: (from: string, to: string) => void;
  insertPaneAt: (id: string, atIndex: number) => void;
  replacePaneAt: (id: string, atIndex: number) => void;
  movePane: (fromIdx: number, toIdx: number) => void;
  resetCode: (id: string) => void;
  pushCodeEntry: (id: string, e: Entry) => void;
  setCodeBusy: (id: string, busy: boolean) => void;
  /** The composer took back `restore`. */
  clearCodeRestore: (id: string) => void;
  setCodeUsage: (id: string, usage: UsageView) => void;
  applyCodeEvent: (id: string, e: CodeEvent) => void;
  /** Applies events in order with one store update, so a replay doesn't re-render per event. */
  /** `points`: where each event sits in its session's stream, so a saved transcript can say how far it goes. */
  applyCodeEvents: (id: string, events: CodeEvent[], points?: (EventPoint | undefined)[]) => void;
  patchChatStream: (convId: string, patch: Partial<ChatStream> | ((s: ChatStream) => Partial<ChatStream>)) => void;
  /** This node's mesh state (null until loaded). */
  mesh: MeshStatus | null;
  refreshMesh: () => Promise<void>;
  /** Bumped when another node's changes land, so open views reload. */
  syncRev: number;
  onSynced: (tables: string[]) => void;
  applyMeshChat: (p: MeshChatEvent) => void;
  /** Show a session that is already running (here, or on another node) without restarting it. */
  attachAgent: (id: string) => Promise<void>;
  /** Read the next older page of a Patchbay-agent session's history into `older`. */
  loadOlderHistory: (id: string) => Promise<void>;
  /** Apply a `code_resume` snapshot: the turn's state and the end of calls no longer running. */
  applyCodeResume: (id: string, r: Extract<CodeResume, { mode: "snapshot" }>) => void;
}

/** The node running a session's agent, when that isn't this one. */
export function remoteHost(s: CodeSession | null | undefined, mesh: MeshStatus | null): string | null {
  if (!s?.hostNode || !mesh || s.hostNode === mesh.nodeId) return null;
  return s.hostNode;
}

export function memberName(mesh: MeshStatus | null, nodeId: string | null | undefined): string {
  if (!nodeId) return "";
  return mesh?.members.find((m) => m.nodeId === nodeId)?.name ?? nodeId.slice(0, 8);
}

export function memberOnline(mesh: MeshStatus | null, nodeId: string | null | undefined): boolean {
  const st = mesh?.members.find((m) => m.nodeId === nodeId)?.state;
  return st === "direct" || st === "relay" || st === "self";
}

const emptyStream = (): ChatStream => ({
  assistantId: null,
  text: "",
  reasoning: "",
  status: null,
  error: null,
  running: false,
});

function textOf(content: { type: string; text?: string } | undefined): string {
  return content && content.type === "text" && typeof content.text === "string" ? content.text : "";
}

/** Most characters of an unrecognized payload kept (and shown). */
const MAX_RAW = 20_000;

/** An unrecognized payload as indented JSON, cut to `MAX_RAW` characters. */
export function rawText(raw: unknown): string {
  const json = JSON.stringify(raw, null, 2) ?? "null";
  return json.length > MAX_RAW ? `${json.slice(0, MAX_RAW)}\n…[${json.length - MAX_RAW} more characters]` : json;
}

/** Tool calls with their backgrounded commands marked ended: the agent that ran them is gone. */
function endBackground(calls: Record<string, AcpToolCall>): Record<string, AcpToolCall> {
  if (!Object.values(calls).some((tc) => tc.background)) return calls;
  return Object.fromEntries(
    Object.entries(calls).map(([k, tc]) => [
      k,
      tc.background ? { ...tc, background: false, shell: tc.shell && { ...tc.shell, done: true } } : tc,
    ]),
  );
}

/** Calls still shown running when their turn or agent ends: no update for them will come now. */
function endRunning(calls: Record<string, AcpToolCall>, status: "completed" | "failed"): Record<string, AcpToolCall> {
  if (!Object.values(calls).some(isRunning)) return calls;
  return Object.fromEntries(Object.entries(calls).map(([k, tc]) => [k, isRunning(tc) ? { ...tc, status } : tc]));
}

/** `entries` with no steered message waiting on the agent: its turn is over. */
function noPending(entries: Entry[]): Entry[] {
  return entries.some((x) => x.kind === "user" && x.pending)
    ? entries.map((x) => (x.kind === "user" && x.pending ? { ...x, pending: false, waitFor: undefined } : x))
    : entries;
}

function reduceUpdate(s: CodeState, u: AcpUpdate, agent: AgentId | undefined): CodeState {
  const stamp = (next: CodeState): CodeState => {
    const prev =
      u.sessionUpdate === "tool_call_update"
        ? s.toolCalls[(u as unknown as AcpToolCall).toolCallId]
        : undefined;
    if (!isForegroundUpdate(u, prev)) return next;
    return {
      ...next,
      lastForegroundAt: Date.now(),
      lastPhase: phaseOf(u) ?? next.lastPhase,
      turnChars: next.busy ? next.turnChars + chunkChars(u) : next.turnChars,
    };
  };
  switch (u.sessionUpdate) {
    case "user_message_chunk": {
      // Live prompts are echoed locally; only replayed history (session/load) adds user entries.
      if (s.busy) return s;
      const c = (u as unknown as { content: { type: string; text?: string; data?: string; mimeType?: string } }).content;
      if (c?.type === "image" && c.data && c.mimeType) {
        return { ...s, entries: [...s.entries, { kind: "image", data: c.data, mimeType: c.mimeType, from: "user" }] };
      }
      return { ...s, entries: appendUserChunk(s.entries, withoutNote(textOf(c))) };
    }
    case "agent_message_chunk": {
      const c = (u as unknown as { content: { type: string; text?: string; data?: string; mimeType?: string } }).content;
      if (c?.type === "image" && c.data && c.mimeType) {
        return stamp({ ...s, entries: [...s.entries, { kind: "image", data: c.data, mimeType: c.mimeType }] });
      }
      return stamp({ ...s, entries: appendText(s.entries, "agent", textOf(c), s.status === "ready" ? Date.now() : undefined) });
    }
    case "notice":
      return { ...s, entries: [...s.entries, noticeEntry(u as unknown as Parameters<typeof noticeEntry>[0])] };
    case "agent_thought_chunk":
      return stamp({
        ...s,
        entries: appendText(s.entries, "thought", textOf((u as unknown as { content: { type: string; text?: string } }).content)),
      });
    case "tool_call":
    case "tool_call_update": {
      let tc = u as unknown as AcpToolCall;
      const prev = s.toolCalls[tc.toolCallId];
      const exists = !!prev;
      // ACP defaults for a new call's announcement (the backend fills them too). In an update, or
      // a re-announcement of a known call, an absent field means unchanged.
      if (u.sessionUpdate === "tool_call" && !exists) tc = { ...tc, status: tc.status ?? "pending", kind: tc.kind ?? "other" };
      const merged = mergeToolCall(prev, tc);
      // OpenCode's and Kilo's to-do writes are their plan; the transcript hides their cards.
      const todos = planUpdateOf(prev, merged, agent);
      return stamp({
        ...s,
        toolCalls: { ...s.toolCalls, [tc.toolCallId]: merged },
        entries: exists ? s.entries : [...s.entries, { kind: "tool", id: tc.toolCallId }],
        plan: todos ?? s.plan,
      });
    }
    case "plan":
      return stamp({ ...s, plan: (u as { entries: AcpPlanEntry[] }).entries });
    case "subagents_update": {
      const agents = (u as { agents?: Subagent[] }).agents;
      return Array.isArray(agents) ? { ...s, subagents: stampFailed(s.subagents, agents), subagentsAt: Date.now() } : s;
    }
    case "goal_update": {
      const goal = (u as { goal?: GoalView | null }).goal;
      return { ...s, goal: goal && typeof goal.objective === "string" ? goal : null };
    }
    case "subagent_spawned": {
      const next = applySpawned(s.subagents, u as unknown as Record<string, unknown>);
      return next ? stamp({ ...s, subagents: next }) : s;
    }
    case "subagent_state_update":
    case "subagent_finished": {
      const next = applyState(s.subagents, u as unknown as Record<string, unknown>);
      return next ? stamp({ ...s, subagents: next }) : s;
    }
    case "available_commands_update": {
      const cmds = (u as { availableCommands?: AcpCommand[] }).availableCommands;
      return Array.isArray(cmds) ? { ...s, commands: cmds } : s;
    }
    case "current_mode_update":
      return s.modes
        ? { ...s, modes: { ...s.modes, currentModeId: (u as { currentModeId: string }).currentModeId } }
        : s;
    default:
      return s;
  }
}

/** Patchbay's own agent showing the stored conversation while it loads a session (`_meta.sessionLoadReplay`). */
function isLoadReplay(e: CodeEvent): boolean {
  const u = e.type === "update" ? e.update : e.type === "unrecognized" ? e.raw : null;
  return (u as { _meta?: { sessionLoadReplay?: unknown } } | null)?._meta?.sessionLoadReplay === true;
}

/** Conversation, as a replay brings it: not a notice, nor a message a window sent (it has a prompt id). */
const isReplayed = (x: Entry) =>
  (x.kind === "user" && !x.promptId) || x.kind === "agent" || x.kind === "image" || x.kind === "thought" ||
  x.kind === "tool" || x.kind === "harness" || x.kind === "cancelled";

const noTurns: TranscriptPart = { entries: [], toolCalls: {} };
/** `part` without anything else it has, or null when no entries are in it. */
const orNull = ({ entries, toolCalls }: TranscriptPart): TranscriptPart | null => (entries.length ? { entries, toolCalls } : null);
/** One agent's turns from two places as one (see `mergeChat`). */
const mergeParts = (saved: TranscriptPart | null, shown: TranscriptPart | null): TranscriptPart | null =>
  orNull(mergeChat(saved ?? noTurns, (shown && orNull(shown)) ?? noTurns));

/** What a new start of the agent keeps of the view: its turns wait for the agent to be ready. */
function setAside(id: string, s: CodeState): Pick<CodeState, "placeholder" | "partial" | "windowed" | "history" | "earlier"> {
  restoring.delete(id);
  let { entries } = s;
  // Turns still waiting: the last start never got ready, or the saved ones are not read yet. What
  // came since may be a replay of them, new turns, or both. Notes about that start are over.
  if (s.history || s.placeholder) entries = entries.filter((x) => x.kind !== "info" && x.kind !== "error");
  const history = mergeParts(s.history, { entries, toolCalls: endBackground(s.toolCalls) });
  return { placeholder: s.placeholder, partial: s.partial, windowed: s.windowed, history, earlier: s.earlier };
}

/** Read the saved transcript into a placeholder whose agent is ready, and save the turn that ended meanwhile. */
function restoreSaved(id: string, loaded: boolean) {
  const read: Restoring = { ended: new Map() };
  restoring.set(id, read);
  loadTranscript(id).then((saved) => {
    if (restoring.get(id) !== read) return;
    restoring.delete(id);
    const cur = useStore.getState().code[id];
    if (saved.failed || !cur?.placeholder) return;
    const fresh = learnRewinds(id, saved.rewound);
    viewedAt.set(id, Date.now());
    const restore = (view: CodeState): CodeState => {
      const earlier = adoptEarlier(view.earlier, saved.earlier);
      // The session file's page is the conversation: only what other agents said is missing.
      if (view.fileHistory) return { ...view, placeholder: false, earlier };
      const past = saved.history && { ...saved.history, toolCalls: endBackground(saved.history.toolCalls) };
      // Another window may have saved turns of this start already: then that copy is this agent's.
      // Such a turn is told by its text, as a replayed one is, in case the copy has no prompt ids.
      let ours = loaded;
      const entries = view.entries.map((x) => {
        if (x.kind !== "user" || !x.promptId || !covers(saved.through, read.ended.get(x.promptId))) return x;
        ours = true;
        return { ...x, promptId: undefined };
      });
      return restoreWaiting({ ...view, entries, placeholder: false }, mergeParts(past, view.history && dropRewound(view.history, fresh)), earlier, ours);
    };
    useStore.setState((st) => ({ code: { ...st.code, [id]: restore(cur) } }));
    if (read.finished && !covers(saved.through, read.stepPoint)) saveTranscript(id, restore(read.finished), read);
  });
}

/**
 * The events of an attach answer in the order they happened. The host puts the agent's current
 * state first and leaves out its `sessionReady` from the tail, so after a restart that stands
 * before turns, and a replay, that came before it. `current`: the saved transcript was written
 * during the run these events begin in.
 */
function inOrder(events: CodeEvent[], current: boolean): CodeEvent[] {
  let lead = events.find((e) => e.type === "sessionReady");
  let out = events.filter((e) => e !== lead);
  if (out.some((e) => e.type === "sessionReady")) return events;
  const starts = out.flatMap((e, i) => (e.type === "restarting" ? [i] : []));
  const restarts = starts.length > 0;
  // What is open now, which the host puts before the tail too: a restart in it would clear that.
  const isOpen = (e: CodeEvent) => ["permission", "question", "usage", "authRequired"].includes(e.type) && !("_pt" in e);
  const open = restarts ? out.slice(0, out.findIndex((e) => !isOpen(e))) : [];
  out = out.slice(open.length);
  if (restarts) starts.forEach((_, k) => (starts[k] -= open.length));
  else starts.push(0);
  // From the last start back, so the indexes before it stay right.
  for (let k = starts.length - 1, end = out.length; k >= 0; end = starts[k--]) {
    const run = out.slice(starts[k], end);
    let at = run.findIndex((e) => e.type === "status" && e.state === "ready");
    if (at < 0 && restarts) at = run.findIndex((e) => e.type === "userPrompt");
    if (at < 0 && lead && run.some((e) => e.type === "status" && e.state === "starting")) at = run.length;
    if (at < 0 || (!lead && !restarts)) continue;
    // The host has only the newest ready. For an earlier start the turns stay in one conversation.
    out.splice(starts[k] + at, 0, lead ?? ({ type: "sessionReady", loaded: true } as CodeEvent));
    lead = undefined;
  }
  // No sign of the agent it belongs to: that one was ready before all of this.
  if (lead) out = [current ? { ...lead, loaded: true } : lead, ...out];
  return [...out, ...open];
}

/** Keep waiting turns before any startup messages, in or out of the new agent's context. */
function restoreWaiting(s: CodeState, history: TranscriptPart | null, earlier: TranscriptPart | null, loaded: boolean): CodeState {
  if (!history) return { ...s, history: null, earlier };
  if (loaded) return {
    // What the agent replayed is among the entries: it may hold less than the turns that waited.
    ...s, history: null, earlier, ...mergeParts(history, s),
  };
  return {
    ...s, history: null,
    earlier: { entries: [...(earlier?.entries ?? []), ...history.entries], toolCalls: { ...earlier?.toolCalls, ...history.toolCalls } },
  };
}

/** One Code event applied to a session's state; notifications and saves happen here too. */
function stepCodeEvent(id: string, s: CodeState, e: Exclude<CodeEvent, { type: "title" }>): CodeState {
  let next: CodeState = s;
  // The session file's page is on screen already: what the agent replays from that file while it
  // loads would show every turn twice. A message it adds while loading carries no mark.
  if (s.fileHistory && isLoadReplay(e)) return s;
  switch (e.type) {
    case "status":
      next = {
        ...s,
        status: e.state,
        busy: e.state === "exited" ? false : s.busy,
        entries: e.state === "exited" ? noPending(s.entries) : s.entries,
        permissions: e.state === "exited" ? [] : s.permissions,
        questions: e.state === "exited" ? [] : s.questions,
        auth: e.state === "exited" ? null : s.auth,
        // A start from anywhere answers the trust card. The refused start's own "exited" keeps it.
        trust: e.state === "exited" ? s.trust : null,
        // The agent's queue goes with it; this window gets back what it wrote.
        queued: e.state === "exited" ? [] : s.queued,
        restore: e.state === "exited" ? handBack(s.restore, s.queued, useStore.getState().mesh?.nodeId) : s.restore,
        // Commands an agent backgrounded end with it, and so do its subagents.
        toolCalls: e.state === "exited" ? endRunning(endBackground(s.toolCalls), "failed") : s.toolCalls,
        subagents: e.state === "exited" ? [] : s.subagents,
      };
      // The new agent has said nothing yet: what came since the restart is the old one's, not a replay.
      if (e.state === "starting" && s.status !== "starting" && s.entries.some(isReplayed)) {
        const isNote = (x: Entry) => !isReplayed(x) && x.kind !== "user";
        const late = s.entries.filter((x) => !isNote(x));
        next = {
          ...next,
          entries: s.entries.filter(isNote),
          toolCalls: {},
          history: {
            entries: [...(s.history?.entries ?? []), ...late],
            toolCalls: { ...s.history?.toolCalls, ...endBackground(s.toolCalls) },
          },
        };
      }
      break;
    case "restarting":
      // What startAgent does for the Restart button: what's on screen waits for the reload. A
      // placeholder needs its saved transcript before it can be saved.
      next = { ...emptyCode(), ...setAside(id, s), configRev: s.configRev, catalogRev: s.catalogRev };
      break;
    case "sessionReady": {
      // Startup diagnostics can appear even when the agent replayed no turns.
      const replayed = s.entries.some(isReplayed);
      let view = s;
      if (replayed && !e.loaded && !s.fileHistory && (s.history || s.placeholder)) {
        // The replay broke off, and the agent began a new session: it belongs to the turns that wait.
        view = {
          ...s,
          history: mergeParts(s.history, { entries: s.entries.filter(isReplayed), toolCalls: s.toolCalls }),
          entries: s.entries.filter((x) => !isReplayed(x)),
          toolCalls: {},
        };
      }
      // A replay goes back further than the newest page, but may still hold less than was saved.
      const windowed = s.windowed && (!replayed || !e.loaded || s.fileHistory);
      next = {
        // A placeholder's turns wait on until its saved transcript is read.
        ...(view.placeholder ? view : restoreWaiting(view, view.history, view.earlier, e.loaded)),
        partial: s.partial || (s.windowed && !windowed),
        windowed,
        models: e.models ?? null,
        modes: e.modes ?? null,
        capabilities: e.capabilities ?? null,
        acpSessionId: e.acpSessionId ?? null,
        agentInfo: e.agentInfo ?? null,
        configOptions: e.configOptions ?? [],
        extensions: e.extensions ?? { statusLine: false, rewind: false },
        approvalGaps: e.approvalGaps ?? [],
        auth: null,
        trust: null,
        questions: [],
      };
      if (next.placeholder) {
        if (!restoring.has(id)) restoreSaved(id, e.loaded);
      } else if (!e.loaded && !next.placeholder) {
        // An import whose session wouldn't load may have saved earlier history on the host.
        // Take it before a save writes over it.
        loadTranscript(id).then((saved) => {
          const cur = useStore.getState().code[id];
          const earlier = cur && adoptEarlier(cur.earlier, saved.earlier);
          if (cur && earlier !== cur.earlier) {
            useStore.setState((st) => ({ code: { ...st.code, [id]: { ...st.code[id], earlier } } }));
          }
        });
      }
      break;
    }
    case "authRequired":
      next = { ...s, auth: { message: e.message, methods: e.methods } };
      notifyCode(id, "needs you to sign in");
      break;
    case "authResolved":
      next = { ...s, auth: null };
      break;
    case "trustRequired":
      next = { ...s, trust: e.folder };
      notifyCode(id, "is asking to trust a folder");
      break;
    case "approvalGaps":
      next = { ...s, approvalGaps: e.gaps ?? [] };
      break;
    case "config":
      // Options-based agents resend their full config; legacy model/mode lists stay as they are.
      next = {
        ...s,
        models: e.models ?? s.models,
        modes: e.modes ?? s.modes,
        configOptions: e.configOptions ?? [],
      };
      break;
    case "autoApproved":
      next = { ...s, autoApproved: { ...s.autoApproved, [e.toolCallId]: e.description } };
      break;
    case "notice":
      next = { ...s, entries: [...s.entries, { kind: "info", text: e.message }] };
      break;
    case "stalled":
      // A replay of the same report (a window catching up) doesn't add a second line.
      next =
        s.stalled != null
          ? { ...s, stalled: e.quietSecs }
          : { ...s, stalled: e.quietSecs, entries: [...s.entries, { kind: "info", text: e.message }] };
      if (s.stalled == null) notifyCode(id, "has gone quiet");
      break;
    case "unrecognized": {
      // Repeats of the same kind in a turn (an unknown chunk type, say) show as one line, with
      // the latest payload, even with other entries between them.
      const raw = rawText(e.raw);
      let at = -1;
      for (let i = s.entries.length - 1; i >= 0; i--) {
        const x = s.entries[i];
        if (x.kind === "user") break;
        if (x.kind === "unrecognized" && x.text === e.message) {
          at = i;
          break;
        }
      }
      if (at >= 0) {
        const prev = s.entries[at] as Extract<Entry, { kind: "unrecognized" }>;
        const entries = [...s.entries];
        entries[at] = { ...prev, raw, count: (prev.count ?? 1) + 1 };
        next = { ...s, entries };
      } else {
        next = { ...s, entries: [...s.entries, { kind: "unrecognized", text: e.message, raw }] };
      }
      break;
    }
    case "update": {
      next = reduceUpdate(s, e.update, useStore.getState().codeSessions.find((x) => x.id === id)?.agent);
      const u = e.update;
      // The agent speaks or starts a tool: a step it took after a steered message came in.
      if (
        u.sessionUpdate === "agent_message_chunk" ||
        u.sessionUpdate === "agent_thought_chunk" ||
        (u.sessionUpdate === "tool_call" && !s.toolCalls[(u as unknown as AcpToolCall).toolCallId])
      ) {
        next = readSteers(next);
      }
      break;
    }
    case "permission": {
      // The request may carry fields no update did (a diff, rawInput): keep them with the call
      // so they outlast the request and reach the Changes panel. A call no update announced yet
      // gets its transcript entry here, since the later announcement finds it known.
      const tc = e.request.toolCall;
      const known = !!s.toolCalls[tc.toolCallId];
      next = {
        ...s,
        toolCalls: { ...s.toolCalls, [tc.toolCallId]: mergeToolCall(s.toolCalls[tc.toolCallId], tc) },
        entries: known ? s.entries : [...s.entries, { kind: "tool", id: tc.toolCallId }],
        permissions: [...s.permissions, { requestId: e.requestId, request: e.request }],
      };
      notifyCode(id, "needs your approval");
      break;
    }
    case "permissionResolved":
      next = { ...s, permissions: s.permissions.filter((p) => p.requestId !== e.requestId) };
      break;
    case "question":
      // Opening a session on a phone replays the open question from the host and again from
      // the turn's events. The second copy is the same card.
      if (s.questions.some((q) => q.requestId === e.requestId)) return s;
      next = { ...s, questions: [...s.questions, { requestId: e.requestId, form: e.form }] };
      notifyCode(id, "has a question for you");
      break;
    case "questionResolved":
      next = { ...s, questions: s.questions.filter((q) => q.requestId !== e.requestId) };
      break;
    case "promptDone": {
      const note =
        e.stopReason === "cancelled"
          ? "Cancelled"
          : e.stopReason === "max_tokens"
            ? "Stopped: the reply hit the output token limit. Raise Max output tokens in the model's settings, or ask the agent to continue."
            : e.stopReason === "max_turn_requests"
              ? "Stopped: the agent reached its step limit for one prompt. Send Continue to go on, or raise Steps per prompt in Settings → Agents."
              : null;
      // The turn is over: a steered message was read, or went out as a prompt of its own.
      const entries = noPending(s.entries);
      const refused = e.stopReason === "refusal";
      next = {
        ...s,
        busy: false,
        entries: refused
          ? [...entries, refusalEntry(e.stopDetails)]
          : note
          ? [...entries, { kind: "info", text: note }]
          : turnWroteToolCallAsText(entries, e.stopReason)
            ? [...entries, { kind: "textToolCall" }]
            : entries,
        // A call the turn ended without finishing (the agent lost its backend mid-call, say).
        toolCalls: endRunning(s.toolCalls, e.stopReason === "end_turn" ? "completed" : "failed"),
      };
      // The saved turns still wait, and no agent is starting: what came between them and this turn is unknown.
      if (s.history && !s.placeholder && (s.status === "ready" || s.status === "exited")) next = { ...next, partial: true };
      const read = restoring.get(id);
      if (read) {
        Object.assign(read, { finished: next, stepPoint });
        for (const x of next.entries) {
          if (stepPoint && x.kind === "user" && x.promptId && !read.ended.has(x.promptId)) read.ended.set(x.promptId, stepPoint);
        }
      }
      saveTranscript(id, next);
      {
        const calls = [...Object.values(next.history?.toolCalls ?? {}), ...Object.values(next.toolCalls)];
        queueMicrotask(() => recordActivity(id, activityOf(calls)));
      }
      if (refused) notifyCode(id, "request was declined by the model");
      else if (e.stopReason !== "cancelled") notifyCode(id, "finished");
      break;
    }
    case "error":
      next = { ...s, entries: [...s.entries, { kind: "error", text: e.message }] };
      break;
    case "usage":
      next = { ...s, usage: e.usage };
      break;
    case "userPrompt": {
      const attachments = e.attachments?.length ? e.attachments : undefined;
      if (!e.promptId) {
        // An older host. The window that sent it already shows it, unless this is a catch-up.
        if (e.origin === useStore.getState().mesh?.nodeId && !e.replay) return s;
        next = {
          ...s,
          busy: true,
          entries: [...s.entries, { kind: "user", text: e.text, attachments, ...(e.origin ? { origin: e.origin } : {}), ...(e.replay || s.status !== "ready" ? {} : { at: Date.now() }) }],
        };
        break;
      }
      // Keyed by prompt id: the sending window may already show it, and a catch-up repeats it.
      const pid = e.promptId;
      const isIt = (x: Entry) => x.kind === "user" && x.promptId === pid;
      const shown = s.entries.some(isIt);
      const queued = s.queued.filter((q) => q.promptId !== pid);
      if (e.delivery === "queued") {
        next = {
          ...s,
          entries: shown ? s.entries.filter((x) => !isIt(x)) : s.entries,
          queued: [...queued, { promptId: pid, text: e.text, attachments, origin: e.origin, replayed: e.replay }],
        };
      } else {
        next = {
          ...s,
          busy: e.delivery === "steered" ? s.busy : true,
          // The message that started the agent went to `earlier` with the turns before it.
          earlier: !shown && s.earlier?.entries.some(isIt)
            ? orNull({ ...s.earlier, entries: s.earlier.entries.filter((x) => !isIt(x)) })
            : s.earlier,
          // Sent as a turn of its own (a steer handed back): it is no longer waiting on one.
          entries: shown
            ? s.entries.map((x) =>
                isIt(x) && x.kind === "user" ? confirmUserEntry(x, e.origin, e.delivery) : x,
              )
            : [
                ...s.entries,
                {
                  kind: "user",
                  text: e.text,
                  attachments,
                  promptId: pid,
                  ...(e.origin ? { origin: e.origin } : {}),
                  ...(e.replay || s.status !== "ready" ? {} : { at: Date.now() }),
                  ...(e.delivery === "steered" && !e.replay
                    ? {
                        pending: true,
                        waitFor: Object.values(s.toolCalls)
                          .filter(isRunning)
                          .map((tc) => tc.toolCallId),
                      }
                    : {}),
                },
              ],
          queued,
        };
      }
      break;
    }
    case "unqueued": {
      const dropped = s.queued.filter((q) => e.promptIds.includes(q.promptId));
      // A steered message waiting under its bubble goes with its retraction; one the agent has
      // already read (no longer pending) stays in the transcript.
      const retracted = (x: Entry) => x.kind === "user" && x.pending && !!x.promptId && e.promptIds.includes(x.promptId);
      const me = useStore.getState().mesh?.nodeId;
      // pb-20261107-30: on a restore (stop/error) only THIS window's prompts leave the queue
      // — agent-origin entries keep their place for the next turn. A hard drop (!restore:
      // user removal, MCP accept, pre-stop drain) removes everything listed, each of those
      // having already told its sender.
      next = {
        ...s,
        entries: s.entries.some(retracted) ? s.entries.filter((x) => !retracted(x)) : s.entries,
        queued: applyUnqueued(s.queued, e.promptIds),
        restore: e.restore ? handBack(s.restore, dropped, me) : s.restore,
      };
      break;
    }
  }
  return next;
}

const SIDEBAR_KEY = "patchbay.sidebarCollapsed";

function loadSidebarCollapsed(): boolean {
  try {
    return localStorage.getItem(SIDEBAR_KEY) === "1";
  } catch {
    return false;
  }
}

/** The catalog last loaded, to tell a real change from a reload. */
let catalogKey: string | null = null;
/** Numbers catalog reads, and the newest one applied: an older answer that lands after it is dropped. */
let catalogSeq = 0;
let catalogApplied = 0;
/** Counts session-list loads, so only the latest one's answer is kept. */
let codeSessionsSeq = 0;
let codeLiveSeq = 0;
let codeLiveTimer: ReturnType<typeof setTimeout> | null = null;

/** Ask the backend again what each session is doing, once a burst of events has settled. */
function scheduleCodeLive() {
  if (isRemoteApp() || codeLiveTimer !== null) return;
  codeLiveTimer = setTimeout(() => {
    codeLiveTimer = null;
    void useStore.getState().refreshCodeLive();
  }, 400);
}

/** The events after which a session's row can read differently: its turn or agent started or ended, or it asks. */
const LIVE_EVENTS = new Set([
  "status",
  "sessionReady",
  "userPrompt",
  "promptDone",
  "permission",
  "permissionResolved",
  "question",
  "questionResolved",
  "stalled",
  "limited",
]);
/** Same for the sidebar layout. */
let sidebarLayoutSeq = 0;

const WINDOW_LABEL: string = (() => {
  try {
    return getCurrentWindow().label ?? "main";
  } catch {
    return "main";
  }
})();
const IS_MAIN_WINDOW = WINDOW_LABEL === "main";
const IS_REMOTE = isRemoteApp();
/** Desktop main / secondary window keys, or a phone-local key so remote split doesn't share desktop panes. */
const PANES_KEY = IS_REMOTE
  ? "patchbay.remote.panes"
  : IS_MAIN_WINDOW
    ? "patchbay.panes"
    : `patchbay.panes.${WINDOW_LABEL}`;
const PANE_MAX = paneLogic.maxPanesFor(IS_REMOTE);

// If this is a non-main window, clean up any leftover localStorage keys from previous launches
if (!IS_MAIN_WINDOW && !IS_REMOTE) {
  try {
    localStorage.removeItem(PANES_KEY);
  } catch {
    /* ignore */
  }
}

/** The saved panes are read once, when the first session list shows which sessions still exist. */
let panesRestored = false;

function paneState(): paneLogic.PaneState {
  const s = useStore.getState();
  return { panes: s.panes, active: s.activeCodeSessionId };
}

/** Sets the panes and the focused session together, and saves the panes (desktop and phone). */
function applyPanes(next: paneLogic.PaneState) {
  useStore.setState({ panes: next.panes, activeCodeSessionId: next.active, splitMemory: null });
  saveStringList(PANES_KEY, next.panes);
}

/** Restore the saved panes on the first session list; after that, drop panes whose session is gone or archived. */
function syncPanes(list: CodeSession[]) {
  const live = new Set(list.filter((s) => s.archivedAt == null).map((s) => s.id));
  if (!panesRestored) {
    panesRestored = true;
    // Non-main desktop windows always start clean without inherited split panes.
    if (!IS_MAIN_WINDOW && !IS_REMOTE) return;
    const panes = paneLogic.restorePanes(loadStringList(PANES_KEY), live, PANE_MAX);
    if (panes.length === 0) return;
    const cur = useStore.getState().activeCodeSessionId;
    useStore.setState({ panes, activeCodeSessionId: cur !== null && panes.includes(cur) ? cur : panes[0] });
    return;
  }
  const cur = paneState();
  const next = paneLogic.prunePanes(cur, live);
  if (next !== cur) applyPanes(next);
}

/** Monotonic id so two inserts in the same millisecond still look like different requests. */
let nextComposerInsertId = 0;

/** Temporarily hide the narrow browser sidebar without saving a preference. */
export function hideNarrowSidebar() {
  if (isNarrowWeb()) useStore.setState({ sidebarCollapsed: true });
}

export const useStore = create<Store>((set, get) => ({
  mode: "chat",
  paletteOpen: false,
  setPaletteOpen: (paletteOpen) => set({ paletteOpen }),
  settingsSection: null,
  openSettingsAt: (settingsSection) => set({ settingsSection, settingsOpen: true }),
  pendingJump: null,
  setPendingJump: (pendingJump) => set({ pendingJump }),
  pendingFind: null,
  setPendingFind: (pendingFind) => set({ pendingFind }),
  pendingQuickPrompt: null,
  setPendingQuickPrompt: (pendingQuickPrompt) => set({ pendingQuickPrompt }),
  chatEffort: {},
  setChatEffort: (key, effort) => set((st) => ({ chatEffort: { ...st.chatEffort, [key]: effort } })),
  agentConfigRev: 0,
  catalogRev: 0,
  bumpAgentConfig: () => {
    set((st) => ({ agentConfigRev: st.agentConfigRev + 1 }));
    get().restartStaleAgents();
  },
  answerTrust: async (id, trust) => {
    const folder = get().code[id]?.trust;
    if (!folder) return;
    set((st) => ({ code: { ...st.code, [id]: { ...st.code[id], trust: null } } }));
    if (!trust) return;
    try {
      await api.codeTrustFolder(id, folder);
    } catch (e) {
      get().applyCodeEvent(id, { type: "error", message: errorText(e) });
      get().applyCodeEvent(id, { type: "status", state: "exited", message: null });
    }
  },
  startAgent: async (id) => {
    flushCodeEvents(id);
    const rev = get().agentConfigRev;
    const catalogRev = get().catalogRev;
    const prev = get().code[id];
    // Keep the complete view as waiting history, or read the saved transcript.
    // A new agent process: whatever the old one ran in the background is gone.
    const kept = setAside(id, prev ?? { ...emptyCode(), placeholder: true });
    const { placeholder, history: shown, earlier } = kept;
    set((st) => ({ code: { ...st.code, [id]: { ...emptyCode(), configRev: rev, catalogRev, ...kept } } }));
    if (!placeholder && (!shown || !earlier)) {
      loadTranscript(id).then((saved) => {
        const cur = get().code[id];
        if (!cur) return;
        const patch: Partial<CodeState> = {};
        if (!cur.earlier && saved.earlier) patch.earlier = saved.earlier;
        if (!cur.history && saved.history && cur.status !== "ready" && cur.entries.length === 0) {
          patch.history = { ...saved.history, toolCalls: endBackground(saved.history.toolCalls) };
        }
        if (Object.keys(patch).length) set((st) => ({ code: { ...st.code, [id]: { ...st.code[id], ...patch } } }));
      });
    }
    // Show stored totals right away; live updates arrive once the agent reports.
    api.codeUsage(id).then((u) => get().setCodeUsage(id, u)).catch(() => {});
    try {
      await api.codeStart(id);
    } catch (e) {
      get().applyCodeEvent(id, { type: "error", message: errorText(e) });
      get().applyCodeEvent(id, { type: "status", state: "exited", message: null });
    }
  },
  restartStaleAgents: () => {
    const { code, agentConfigRev, catalogRev, codeSessions, mesh, startAgent } = get();
    // Only agents running on this computer: a phone hosts none, and another computer's agent
    // follows that computer's settings, applied when it next starts there.
    if (isRemoteApp()) return;
    for (const [id, s] of Object.entries(code)) {
      const session = codeSessions.find((c) => c.id === id);
      if (!session || remoteHost(session, mesh)) continue;
      const stale = s.configRev < agentConfigRev || (!!s.extensions.patchbayModels && s.catalogRev < catalogRev);
      // A queued prompt goes out as soon as the turn ends: a restart would drop it.
      if (s.status === "ready" && !s.busy && s.permissions.length === 0 && s.queued.length === 0 && s.questions.length === 0 && stale) {
        startAgent(id).then(() =>
          get().pushCodeEntry(id, { kind: "info", text: "Restarted the agent to apply changed settings" }),
        );
      }
    }
  },
  settingsOpen: false,
  scheduledOpen: false,
  scheduledTasks: [],
  scheduledRuns: [],
  scheduledRunStates: {},
  scheduledSeeded: false,
  sidebarCollapsed: loadSidebarCollapsed(),
  shortcutsOpen: false,
  newSessionOpen: false,
  gbotPickerOpen: false,
  importClaudeOpen: false,
  sessionInfoId: null,
  roleSessionId: null,
  shareUrl: null,
  composerInsert: null,
  sidebarQuery: "",
  providers: [],
  models: [],
  defaultModelRef: null,
  conversations: [],
  activeConversationId: null,
  codeSessions: [],
  codeLive: {},
  sidebarLayout: null,
  activeCodeSessionId: null,
  panes: [],
  splitMemory: null,
  code: {},
  chatStreams: {},
  toast: null,
  alert: null,
  meshPopoverOpen: false,
  planAccounts: [],
  planOpen: false,
  cursorPlanLimits: null,
  cursorPlanOpen: false,
  antigravityPlanLimits: null,
  antigravityPlanOpen: false,
  sessionUsageOpen: false,
  confirm: null,
  resumePicker: null,
  prefs: defaultPreferences,
  loadPrefs: async () => {
    const prefs = withDefaults(await api.getPreferences());
    set({ prefs });
    applyUiPrefs(prefs);
  },
  prefsSaved: (saved) => setPrefs(withDefaults(saved)),
  updatePrefs: async (patch) => {
    const next = { ...get().prefs, ...patch };
    try {
      await api.setPreferences(next);
    } catch (e) {
      return String(e);
    }
    // The backend's `prefs://changed` may have arrived first and applied them already.
    setPrefs(next);
    return null;
  },

  askConfirm: (req) =>
    new Promise<ConfirmResult>((resolve) =>
      set({
        confirm: {
          ...req,
          resolve: (r) => {
            set({ confirm: null });
            resolve(r);
          },
        },
      }),
    ),
  initResumePicker: async () => {
    try {
      const candidates = (await api.resumeCandidates()).filter(
        // A session working right now (reload, second window) is never re-offered: checking
        // it would send a duplicate continue prompt (pb-20261111-22).
        (c) => !useStore.getState().code[c.id]?.busy,
      );
      if (candidates.length > 0) set({ resumePicker: { candidates, results: null, busy: false } });
    } catch {
      // A failed probe must never break startup; the picker simply does not appear.
    }
  },
  applyResume: async (checked) => {
    const cur = get().resumePicker;
    if (!cur || cur.busy) return;
    set({ resumePicker: { ...cur, busy: true } });
    try {
      const results = await api.resumeApply(checked);
      set({ resumePicker: { ...cur, results, busy: false } });
    } catch (e) {
      // The backend failed as a whole: say so for every candidate (never silent).
      const error = e instanceof Error ? e.message : String(e);
      set({
        resumePicker: {
          ...cur,
          busy: false,
          results: cur.candidates.map((c) => ({ id: c.id, action: "error" as const, error })),
        },
      });
    }
  },
  closeResumePicker: () => set({ resumePicker: null }),
  truncateCode: (id, entryIndex) => {
    flushCodeEvents(id);
    const s = get().code[id] ?? emptyCode();
    const next = { ...s, entries: s.entries.slice(0, entryIndex), plan: null };
    set((st) => ({ code: { ...st.code, [id]: next } }));
    // Stored at once: what is still in the saved transcript comes back with the next start or reload.
    saveTranscript(id, s, { stepPoint: lastPoint.get(id) }, next.entries);
  },

  setMode: (mode) => set({ mode }),
  setSettingsOpen: (settingsOpen) => set({ settingsOpen }),
  setScheduledOpen: (scheduledOpen) => set({ scheduledOpen }),
  refreshScheduled: async () => {
    const snap = await api.scheduledTasks();
    const st = get();
    const prev = st.scheduledSeeded ? st.scheduledRunStates : null;
    const ended = endedRunsForNotice(prev, snap.runs);
    set({ scheduledTasks: snap.tasks, scheduledRuns: snap.runs, scheduledRunStates: seedRunStates(snap.runs), scheduledSeeded: true });
    for (const r of ended) {
      // Task name and ended state only: no reason, tool or arguments leave the page.
      await notifyInBackground("Scheduled task stopped", `${taskName(snap.tasks, r.taskId)}: ${runStateLabel(r.state)}`, r.sessionId ? { kind: "code", id: r.sessionId } : undefined);
    }
  },
  settingsDirty: false,
  setSettingsDirty: (settingsDirty) => set({ settingsDirty }),
  setSidebarCollapsed: (sidebarCollapsed) => {
    try {
      localStorage.setItem(SIDEBAR_KEY, sidebarCollapsed ? "1" : "0");
    } catch {
      /* storage unavailable */
    }
    set({ sidebarCollapsed });
  },
  setShortcutsOpen: (shortcutsOpen) => set({ shortcutsOpen }),
  manualCopy: null,
  setManualCopy: (manualCopy) => set({ manualCopy }),
  setNewSessionOpen: (newSessionOpen) => set({ newSessionOpen }),
  setGbotPickerOpen: (gbotPickerOpen) => set({ gbotPickerOpen }),
  setImportClaudeOpen: (importClaudeOpen) => set({ importClaudeOpen }),
  setSessionInfoId: (sessionInfoId) => set({ sessionInfoId }),
  setRoleSessionId: (roleSessionId) => set({ roleSessionId }),
  setShareUrl: (shareUrl) => set({ shareUrl }),
  insertIntoComposer: (text, mentions) =>
    set({ composerInsert: { id: ++nextComposerInsertId, text, mentions } }),
  takeComposerInsert: () => {
    const pending = get().composerInsert;
    if (pending) set({ composerInsert: null });
    return pending;
  },
  setSidebarQuery: (sidebarQuery) => set({ sidebarQuery }),
  setToast: (toast) => set({ toast }),
  setAlert: (alert) => set({ alert }),
  setMeshPopoverOpen: (meshPopoverOpen) =>
    set(
      meshPopoverOpen
        ? { meshPopoverOpen, planOpen: false, cursorPlanOpen: false, antigravityPlanOpen: false, sessionUsageOpen: false }
        : { meshPopoverOpen },
    ),
  setPlanAccounts: (planAccounts) => set({ planAccounts }),
  setPlanOpen: (planOpen) =>
    set(
      planOpen
        ? { planOpen, meshPopoverOpen: false, cursorPlanOpen: false, antigravityPlanOpen: false, sessionUsageOpen: false }
        : { planOpen },
    ),
  setCursorPlanLimits: (cursorPlanLimits) => set({ cursorPlanLimits }),
  setCursorPlanOpen: (cursorPlanOpen) =>
    set(
      cursorPlanOpen
        ? { cursorPlanOpen, meshPopoverOpen: false, planOpen: false, antigravityPlanOpen: false, sessionUsageOpen: false }
        : { cursorPlanOpen },
    ),
  setAntigravityPlanLimits: (antigravityPlanLimits) => set({ antigravityPlanLimits }),
  setAntigravityPlanOpen: (antigravityPlanOpen) =>
    set(
      antigravityPlanOpen
        ? { antigravityPlanOpen, meshPopoverOpen: false, planOpen: false, cursorPlanOpen: false, sessionUsageOpen: false }
        : { antigravityPlanOpen },
    ),
  setSessionUsageOpen: (sessionUsageOpen) =>
    set(
      sessionUsageOpen
        ? {
            sessionUsageOpen,
            meshPopoverOpen: false,
            planOpen: false,
            cursorPlanOpen: false,
            antigravityPlanOpen: false,
          }
        : { sessionUsageOpen },
    ),

  refreshCatalog: async () => {
    // Calls can overlap. An older answer that lands after a newer one was applied is dropped, so it
    // cannot undo it; one that lands first is kept, as the newer call may fail.
    const seq = ++catalogSeq;
    const [providers, models, def] = await Promise.all([
      api.listProviders(),
      api.listModels(),
      api.getSetting("default_model"),
    ]);
    if (seq < catalogApplied) return;
    catalogApplied = seq;
    const defaultModelRef = def && models.some((m) => m.id === def) ? def : (models[0]?.id ?? null);
    set({ providers, models, defaultModelRef });
    // Agents built from the catalog restart when it really changed, not on every reload: a phone
    // reloads it after each reconnect.
    const key = JSON.stringify([providers, models]);
    if (catalogKey !== null && key !== catalogKey) {
      set((st) => ({ catalogRev: st.catalogRev + 1 }));
      get().restartStaleAgents();
    }
    catalogKey = key;
  },
  setDefaultModel: async (ref) => {
    await api.setSetting("default_model", ref);
    set({ defaultModelRef: ref });
  },

  refreshConversations: async () => set({ conversations: await api.listConversations() }),
  selectConversation: (id) => set({ activeConversationId: id }),

  refreshCodeSessions: async () => {
    // Calls can overlap (a sync event during a create): a slower, older answer must not win.
    const seq = ++codeSessionsSeq;
    const list = await api.listCodeSessions();
    if (seq !== codeSessionsSeq) return;
    // A deleted session has nothing left to save to.
    const ids = new Set(list.map((x) => x.id));
    for (const { id } of get().codeSessions) if (!ids.has(id)) [saves, hung].forEach((x) => x.delete(id));
    set({ codeSessions: list });
    syncPanes(list);
    backfillActivity();
    scheduleCodeLive();
  },
  refreshCodeLive: async () => {
    if (isRemoteApp()) return;
    const seq = ++codeLiveSeq;
    try {
      const live = await api.codeLive();
      if (seq !== codeLiveSeq) return;
      // Same answer apart from timestamps: keep the object, so nothing re-renders for it.
      const cur = get().codeLive;
      const ids = Object.keys(live);
      if (ids.length === Object.keys(cur).length && ids.every((id) => sameLive(live[id], cur[id]))) return;
      set({ codeLive: live });
    } catch {
      /* an older backend without the command: rows keep to this window's own state */
    }
  },
  refreshSidebarLayout: async () => {
    const seq = ++sidebarLayoutSeq;
    const list = await api.listSidebarLayout();
    if (seq !== sidebarLayoutSeq) return;
    set({ sidebarLayout: list });
  },
  changeSidebarLayout: async (change) => {
    if (change.put.length === 0 && change.remove.length === 0) return;
    // A slower, older reload must not undo this change.
    ++sidebarLayoutSeq;
    set((st) => ({ sidebarLayout: applyChange(st.sidebarLayout ?? [], change) }));
    try {
      await api.applySidebarLayout(change.put, change.remove);
    } catch (e) {
      get().setToast(errorText(e));
      await get().refreshSidebarLayout().catch(() => {});
    }
  },
  selectCodeSession: (id) => {
    // Picking a session by hand while one is shown alone drops the remembered split.
    if (get().panes.length === 0) set({ activeCodeSessionId: id, splitMemory: null });
    else applyPanes(paneLogic.selectPane(paneState(), id));
  },
  openInSplit: (id, side) => applyPanes(paneLogic.openInSplit(paneState(), id, side, PANE_MAX)),
  openBeside: (id) => applyPanes(paneLogic.openInSplit(paneState(), id, paneLogic.otherSide(paneState()), PANE_MAX)),
  openLinked: (id) => {
    const { state, remember } = paneLogic.openLinked(
      paneState(),
      id,
      PANE_MAX,
      (n) => paneLogic.splitFits(n, paneLogic.currentHostExtent(), paneLogic.defaultOrientation(IS_REMOTE) === "horizontal"),
      get().splitMemory,
    );
    // Showing it alone leaves the saved pane list alone, so the split also comes back after a restart.
    if (remember) set({ panes: state.panes, activeCodeSessionId: state.active, splitMemory: remember });
    else applyPanes(state);
  },
  backToSplit: () => {
    const m = get().splitMemory;
    if (!m) return;
    const live = new Set(get().codeSessions.filter((x) => x.archivedAt == null).map((x) => x.id));
    applyPanes(paneLogic.restoreSplit(m, live));
  },
  closePane: (id) => applyPanes(paneLogic.closePane(paneState(), id)),
  cyclePane: (delta) => applyPanes(paneLogic.cyclePane(paneState(), delta)),
  swapPanes: () => applyPanes(paneLogic.swapPanes(paneState())),
  swapPaneSession: (from, to) => {
    const cur = paneState();
    const next = paneLogic.swapPane(cur, from, to);
    if (next !== cur) applyPanes(next);
  },
  insertPaneAt: (id, atIndex) => applyPanes(paneLogic.insertPaneAt(paneState(), id, atIndex, PANE_MAX)),
  replacePaneAt: (id, atIndex) => applyPanes(paneLogic.replacePaneAt(paneState(), id, atIndex)),
  movePane: (fromIdx, toIdx) => applyPanes(paneLogic.movePane(paneState(), fromIdx, toIdx)),

  resetCode: (id) => {
    flushCodeEvents(id);
    set((st) => ({ code: { ...st.code, [id]: emptyCode() } }));
  },
  pushCodeEntry: (id, e) => {
    flushCodeEvents(id);
    set((st) => {
      const s = st.code[id] ?? emptyCode();
      const entry = (e.kind === "user" || e.kind === "agent") && e.at == null ? { ...e, at: Date.now() } : e;
      return { code: { ...st.code, [id]: { ...s, entries: [...s.entries, entry] } } };
    });
  },
  setCodeBusy: (id, busy) => {
    flushCodeEvents(id);
    set((st) => {
      const s = st.code[id] ?? emptyCode();
      return { code: { ...st.code, [id]: trackTurn(s, { ...s, busy }) } };
    });
  },
  clearCodeRestore: (id) =>
    set((st) => {
      const s = st.code[id];
      return s?.restore ? { code: { ...st.code, [id]: { ...s, restore: null } } } : {};
    }),

  setCodeUsage: (id, usage) =>
    set((st) => {
      const s = st.code[id] ?? emptyCode();
      return { code: { ...st.code, [id]: { ...s, usage } } };
    }),

  applyCodeEvent: (id, e) => get().applyCodeEvents(id, [e]),
  applyCodeEvents: (id, events, points) => {
    flushCodeEvents(id);
    const start = get().code[id];
    let s = start ?? { ...emptyCode(), placeholder: true };
    let title: string | null = null;
    let restart = false;
    for (const [i, e] of events.entries()) {
      stepPoint = points?.[i];
      if (e.type === "title") title = e.title;
      else s = trackStall(e.type, trackTurn(s, stepCodeEvent(id, s, e)));
      if (e.type === "promptDone" || e.type === "permissionResolved") restart = true;
    }
    stepPoint = undefined;
    // One store update for the whole batch: each one re-renders the open transcript.
    set((st) => ({
      ...(s !== start ? { code: { ...st.code, [id]: s } } : {}),
      ...(title !== null
        ? { codeSessions: st.codeSessions.map((x) => (x.id === id ? { ...x, title: title!, titleManual: false } : x)) }
        : {}),
    }));
    if (restart) get().restartStaleAgents();
  },

  patchChatStream: (convId, patch) =>
    set((st) => {
      const cur = st.chatStreams[convId] ?? emptyStream();
      const p = typeof patch === "function" ? patch(cur) : patch;
      return { chatStreams: { ...st.chatStreams, [convId]: { ...cur, ...p } } };
    }),

  mesh: null,
  refreshMesh: async () => {
    try {
      set({ mesh: await api.meshStatus() });
    } catch {
      /* older backend */
    }
  },
  syncRev: 0,
  onSynced: (tables) => {
    set((st) => ({ syncRev: st.syncRev + 1 }));
    const has = (...t: string[]) => t.some((x) => tables.includes(x));
    if (has("conversations", "messages")) get().refreshConversations().catch(() => {});
    if (has("code_sessions")) get().refreshCodeSessions().catch(() => {});
    if (has("sidebar_layout")) get().refreshSidebarLayout().catch(() => {});
    if (has("ui_prefs")) api.getPreferences().then(get().prefsSaved).catch(() => {});
    if (has("providers", "models", "mesh_secrets")) get().refreshCatalog().catch(() => {});
    if (has("mesh_members")) get().refreshMesh();
  },
  applyMeshChat: (p) => {
    if (p.streamer === get().mesh?.nodeId) return;
    const e = p.event;
    const conv = p.conversationId;
    const patch = get().patchChatStream;
    switch (e.type) {
      case "started":
      case "snapshot":
        patch(conv, {
          assistantId: e.assistantMessageId,
          text: e.type === "snapshot" ? e.text : "",
          reasoning: e.type === "snapshot" ? e.reasoning : "",
          status: null,
          error: null,
          running: true,
          remote: p.streamerName,
        });
        break;
      case "text":
        patch(conv, (s) => ({ text: s.text + e.text, status: null }));
        break;
      case "reasoning":
        patch(conv, (s) => ({ reasoning: s.reasoning + e.text }));
        break;
      case "status":
        patch(conv, { status: e.message });
        break;
      case "error":
        patch(conv, { error: e.message, running: false });
        break;
      case "done":
        patch(conv, { running: false });
        // The finished reply arrives through sync a moment later.
        setTimeout(() => get().onSynced(["messages"]), 400);
        break;
    }
  },
  applyCodeResume: (id, r) => {
    flushCodeEvents(id);
    const s = get().code[id];
    if (!s) return;
    const { attach } = r;
    if (!attach.running) {
      // The agent stopped meanwhile: its exit is one of the events missed.
      get().applyCodeEvents(id, [{ type: "status", state: "exited", message: null }]);
      return;
    }
    // Calls this window still shows running: the host's status for each, else (unknown to the
    // host, so from before the agent's current run) ended once the host is idle.
    const toolCalls = { ...s.toolCalls };
    for (const [tid, tc] of Object.entries(s.toolCalls)) {
      if (tc.background || (tc.status !== "pending" && tc.status !== "in_progress")) continue;
      const status = r.tools[tid] ?? (attach.busy ? undefined : "completed");
      if (status && status !== tc.status) toolCalls[tid] = { ...tc, status: status as AcpToolCall["status"] };
    }
    // Requests answered meanwhile go; open ones the window hasn't seen arrive below.
    const open = new Set(attach.events.flatMap((e) => (e.type === "permission" ? [e.requestId] : [])));
    const permissions = s.permissions.filter((p) => open.has(p.requestId));
    const busy = attach.busy;
    set((st) => ({
      code: {
        ...st.code,
        [id]: trackTurn(s, {
          ...s,
          toolCalls,
          permissions,
          busy,
          entries: busy ? s.entries : noPending(s.entries),
          partial: s.partial || !!r.partial,
        }),
      },
    }));
    const shown = new Set(permissions.map((p) => p.requestId));
    const replay = attach.events.filter(
      (e) => (e.type === "permission" && !shown.has(e.requestId)) || e.type === "usage" || e.type === "update",
    );
    if (!replay.length) return;
    const { lastForegroundAt, lastPhase } = get().code[id] ?? s;
    get().applyCodeEvents(id, replay);
    // The snapshot replays standing state (the plan, say), not agent work. Applied as updates it
    // stamps `lastForegroundAt`, and an idle session flashes "Waiting for the model…" each time a
    // resync lands (the host keeps no event ring for it, so every resync is a snapshot). Only a
    // busy session is working.
    if (!busy) {
      set((st) =>
        st.code[id] ? { code: { ...st.code, [id]: { ...st.code[id], lastForegroundAt, lastPhase } } } : {},
      );
    }
  },
  attachAgent: async (id) => {
    // Two attaches at once would each reset the held events and apply the other's, showing
    // what the snapshot already carried twice. The running one takes the newest state.
    if (attaching.has(id)) return;
    flushCodeEvents(id);
    // Live events that arrive while the catch-up is in flight wait, so none is lost or doubled.
    attaching.set(id, []);
    restoring.delete(id);
    behind.delete(id);
    lastPoint.delete(id);
    const finish = (point?: EventPoint | null) => {
      const held = attaching.get(id) ?? [];
      attaching.delete(id);
      gapped.delete(id);
      const fresh = held.filter(({ pt }) => !(point && pt && pt.s === point.s && pt.n <= point.n));
      if (fresh.length) get().applyCodeEvents(id, fresh.map(({ e }) => e), fresh.map(({ pt }) => pt));
      const last = fresh.findLast((x) => x.pt)?.pt ?? point;
      if (last) lastPoint.set(id, last);
    };
    // Both go to the gateway: ask at once rather than one round trip after the other.
    // A running session may have gone on without this window (patchbayd kept it going while the
    // app was closed), so ask for what happened since its last finished turn too. The phone app's
    // own backend does that on its own.
    // `history`: a Patchbay-agent session's turns come from its session file on the host, which
    // holds turns that finished while no window was open, unlike the transcript a window saves.
    // The phone app's backend always asks for it.
    const attached = api.codeAttach(id, isRemoteApp() ? undefined : true, isRemoteApp() ? undefined : true);
    attached.catch(() => {});
    const readAt = Date.now();
    const { history, earlier, through, rewound, failed } = await loadTranscript(id);
    learnRewinds(id, rewound);
    viewedAt.set(id, readAt);
    // Unread, the saved transcript is still to come: the view must not be saved over it.
    const placeholder = !!failed;
    let info;
    try {
      info = await attached;
    } catch (e) {
      set((st) => ({ code: { ...st.code, [id]: { ...emptyCode(), history, earlier, placeholder, status: "exited" } } }));
      get().applyCodeEvent(id, { type: "error", message: errorText(e) });
      finish();
      return;
    }
    // The host sent the newest turns itself: they are this agent's conversation, shown as live
    // entries (not as a cached copy to be replayed over or moved to `earlier`), and what is above
    // them is read on request. The saved transcript is only a cache a window writes, and can lag
    // the session file or hold just the turns one window saw.
    const page = info.history;
    const paged = page ? partFromUpdates(id, page.updates) : null;
    const pagedView = page && paged
      ? {
          fileHistory: true,
          entries: paged.entries,
          toolCalls: endBackground(paged.toolCalls),
          pagedFrom: page.start,
          promptBase: page.promptsBefore,
          windowed: page.start > 0,
          // The file lacks what never reached the agent (a refused message, say).
          partial: !!history,
        }
      : null;
    if (!info.running) {
      finish(info.point);
      if (info.offline) {
        set((st) => ({ code: { ...st.code, [id]: { ...emptyCode(), history, earlier, placeholder, status: "exited" } } }));
        return;
      }
      // Browsing is read-only but not empty: the conversation shows as entries, as it does once an
      // agent is running, and no process is started (pb-20261117-08). The session file's turns when
      // the host read them, else the saved transcript.
      set((st) => ({
        code: {
          ...st.code,
          [id]: {
            ...emptyCode(),
            history: null,
            entries: history?.entries ?? [],
            toolCalls: history ? endBackground(history.toolCalls) : {},
            ...(pagedView ?? {}),
            earlier,
            placeholder,
            status: "idle",
          },
        },
      }));
      return;
    }
    const rev = get().agentConfigRev;
    const catalogRev = get().catalogRev;
    // The transcript loaded here can be older than the one the host's events continue from (that one is
    // still on its way here), or newer (a window saved it again meanwhile): then it has some of them.
    if (info.through && !covers(through, info.through)) behind.set(id, info.through);
    const events = pagedView ? info.events
      : inOrder(info.events.filter((e) => !info.through || !covers(through, (e as { _pt?: EventPoint })._pt)), !!info.through);
    set((st) => ({
      code: {
        ...st.code,
        [id]: {
          ...emptyCode(),
          configRev: rev,
          catalogRev,
          history: pagedView ? null : history,
          earlier,
          placeholder,
          ...(pagedView ? { ...pagedView, toolCalls: paged!.toolCalls } : {}),
          status: "ready",
          busy: info.busy,
          // The host's events continue from a saved transcript's reach: if the transcript loaded here is
          // another, this view may lack events between, and is merged with the saved one when saved.
          partial: !!info.partial || placeholder || !!pagedView?.partial || (!!info.through && !(through && through.s === info.through.s && through.n === info.through.n)),
          turnStartedAt: info.busy ? Date.now() : null,
        },
      },
    }));
    // The host marks each replayed event with its point, so a save while replaying says how far it goes.
    get().applyCodeEvents(id, events, events.map((e) => (e as { _pt?: EventPoint })._pt));
    // A replayed "ready" counts as loaded, so the cached transcript becomes the session's. While the
    // agent starts it waits: a replay may still come.
    const cur = get().code[id];
    if (cur?.history && cur.entries.length === 0 && cur.status === "ready") {
      set((st) => ({
        code: { ...st.code, [id]: { ...cur, entries: cur.history!.entries, toolCalls: cur.history!.toolCalls, history: null } },
      }));
    }
    finish(info.point);
  },
  loadOlderHistory: async (id) => {
    const s = get().code[id];
    if (!s || s.olderLoading || s.pagedFrom <= 0) return;
    const from = s.pagedFrom;
    const patch = (p: Partial<CodeState>) =>
      set((st) => (st.code[id] && st.code[id].pagedFrom === from ? { code: { ...st.code, [id]: { ...st.code[id], ...p } } } : {}));
    patch({ olderLoading: true, olderError: false });
    try {
      const page = await api.codeHistory(id, from);
      if (!page) {
        // Nothing to read (an older host, or no session file): what is shown is all there is.
        patch({ olderLoading: false, pagedFrom: 0 });
        get().setToast("Earlier messages aren't available here");
        return;
      }
      const part = partFromUpdates(id, page.updates);
      set((st) => {
        const cur = st.code[id];
        // The session restarted (or was reloaded) meanwhile: this page belongs to a view that is gone.
        if (!cur || cur.pagedFrom !== from) return {};
        return {
          code: {
            ...st.code,
            [id]: { ...cur, older: [{ id: ++olderPageSeq, ...part }, ...cur.older], pagedFrom: page.start, olderLoading: false },
          },
        };
      });
    } catch (e) {
      patch({ olderLoading: false, olderError: true });
      get().setToast(errorText(e));
    }
  },
}));

/** Sessions mid-catch-up, with the live events held back meanwhile. */
const attaching = new Map<string, { e: CodeEvent; pt?: EventPoint }[]>();

/** The point of the last live event applied, per session. */
const lastPoint = new Map<string, EventPoint>();
/** When each session last asked its host to catch up, so a dropped link doesn't flood it. */
const resyncedAt = new Map<string, number>();
const RESYNC_GAP_MS = 5_000;

const isRunning = (tc: AcpToolCall) => !tc.background && (tc.status === "pending" || tc.status === "in_progress");

/**
 * Catch session `id` up with events this window missed: the host sends the ones after `from`
 * (by default the last applied) or, when it no longer has them, a snapshot of the turn. Live
 * events wait meanwhile, as for an attach. Desktop and browser windows only: the phone app
 * resumes through its gateway (`remote://resync`).
 */
export async function resyncCode(id: string, from?: EventPoint) {
  if (isRemoteApp() || attaching.has(id) || !useStore.getState().code[id]) return;
  const now = Date.now();
  if (now - (resyncedAt.get(id) ?? 0) < RESYNC_GAP_MS) return;
  resyncedAt.set(id, now);
  const start = from ?? lastPoint.get(id) ?? null;
  flushCodeEvents(id);
  attaching.set(id, []);
  const running = Object.values(useStore.getState().code[id]?.toolCalls ?? {})
    .filter(isRunning)
    .map((tc) => tc.toolCallId);
  let r: CodeResume | null = null;
  try {
    r = await api.codeResume(id, start, running);
  } catch {
    // An older host, or the request failed: try again on the next trigger.
    resyncedAt.delete(id);
  }
  const held = attaching.get(id) ?? [];
  attaching.delete(id);
  const st = useStore.getState();
  let point: EventPoint | null = null;
  if (r?.mode === "delta") {
    // A delta brings exactly what was missed: clear the mark first, so the turns it finishes are saved with their points.
    gapped.delete(id);
    const after = r.events.filter((e) => !(start && e._pt && e._pt.s === start.s && e._pt.n <= start.n));
    if (after.length) st.applyCodeEvents(id, after.map((e) => e.event), after.map((e) => e._pt));
    point = r.point;
  } else if (r?.mode === "snapshot") {
    st.applyCodeResume(id, r);
    point = r.point;
  } else if (start) {
    // Nothing caught up: resume from before the gap next time.
    lastPoint.set(id, start);
  }
  const fresh = held.filter(({ pt }) => !(point && pt && pt.s === point.s && pt.n <= point.n));
  // A snapshot only says where things stand now, and a failed catch-up brought nothing: those leave the
  // view marked until the next attach.
  if (fresh.length) st.applyCodeEvents(id, fresh.map(({ e }) => e), fresh.map(({ pt }) => pt));
  const last = fresh.findLast((x) => x.pt)?.pt ?? point;
  if (last) lastPoint.set(id, last);
}

/**
 * Catch up the sessions this window shows that run on other computers: after the mesh
 * reconnects (events sent while it was down are gone), and now and then during a turn.
 * `busyOnly` limits it to sessions mid-turn.
 */
export function resyncRemoteCode(busyOnly: boolean) {
  const st = useStore.getState();
  for (const [id, s] of Object.entries(st.code)) {
    if (s.status === "idle" || (busyOnly && !s.busy)) continue;
    const sess = st.codeSessions.find((c) => c.id === id);
    if (remoteHost(sess, st.mesh)) void resyncCode(id);
  }
}

/** Live events not applied yet, per session: they go in together on the next flush. */
const pendingEvents = new Map<string, CodeEvent[]>();
/** Each waiting event's point, in the same order (undefined for one that carries none). */
const pendingPoints = new Map<string, (EventPoint | undefined)[]>();
let flushTimer: ReturnType<typeof setTimeout> | null = null;
/**
 * How long live events gather before they are applied. An agent replaying a long session sends
 * thousands of events, each in its own task; one store update (and render) per event made opening
 * such a session take minutes.
 */
const EVENT_BATCH_MS = 16;

/** A live Code event from the backend: applied shortly, or after the catch-up in progress. */
export function codeEventArrived(env: CodeEnvelope) {
  const id = env.codeSessionId;
  const pt = env._pt;
  // Points number each session's events (see docs/design/mobile.md, section 3). The phone app
  // resumes from them through its gateway; here they show events this window missed, such as
  // those sent while the connection to the session's host was down.
  if (pt && !isRemoteApp() && !attaching.has(id)) {
    const last = lastPoint.get(id);
    // Already applied: a catch-up brought it.
    if (last && last.s === pt.s && pt.n <= last.n) return;
    lastPoint.set(id, pt);
    const missed = last ? (last.s === pt.s ? pt.n > last.n + 1 : pt.n > 1) : false;
    if (missed) {
      gapped.add(id);
      void resyncCode(id, last);
    }
  }
  if (LIVE_EVENTS.has(env.event.type)) scheduleCodeLive();
  if (env.event.type === "limited") return;
  const held = attaching.get(id);
  if (held) {
    held.push({ e: env.event, pt });
    return;
  }
  const queue = pendingEvents.get(id);
  if (queue) {
    queue.push(env.event);
    pendingPoints.get(id)?.push(pt);
  } else {
    pendingEvents.set(id, [env.event]);
    pendingPoints.set(id, [pt]);
  }
  // A hidden window may run timers late or not at all, and its notifications must not wait.
  if (document.hidden) flushCodeEvents(id);
  else flushTimer ??= setTimeout(() => flushCodeEvents(), EVENT_BATCH_MS);
}

/**
 * Applies the live events still waiting, for session `id` or for all. Anything that changes a
 * session's state directly flushes first, so it lands after the events that arrived before it.
 */
export function flushCodeEvents(id?: string) {
  const ids = id === undefined ? [...pendingEvents.keys()] : pendingEvents.has(id) ? [id] : [];
  for (const sid of ids) {
    const events = pendingEvents.get(sid)!;
    const points = pendingPoints.get(sid);
    pendingEvents.delete(sid);
    pendingPoints.delete(sid);
    useStore.getState().applyCodeEvents(sid, events, points);
  }
  if (pendingEvents.size === 0 && flushTimer !== null) {
    clearTimeout(flushTimer);
    flushTimer = null;
  }
}

function notifyCode(id: string, what: string) {
  const title = useStore.getState().codeSessions.find((c) => c.id === id)?.title ?? "Code session";
  notifyInBackground(`Agent ${what}`, title, { kind: "code", id });
}

const TEXT_SIZE_PX = { small: "15px", default: "16px", large: "17.5px" } as const;

/** Apply preferences that live in the DOM (theme, text size). */
export function applyUiPrefs(p: Preferences) {
  const root = document.documentElement;
  if (p.theme === "system") delete root.dataset.theme;
  else root.dataset.theme = p.theme;
  root.style.fontSize = TEXT_SIZE_PX[p.textSize] ?? TEXT_SIZE_PX.default;
  setIconSize(p.iconSize);
}

/** True when this keydown should send, per the "send with" preference. */
export function isSendKey(e: { key: string; shiftKey: boolean; ctrlKey: boolean; metaKey: boolean }, sendKey: Preferences["sendKey"]) {
  if (e.key !== "Enter") return false;
  // Phone soft keyboards: Enter inserts a line; send with the button (and Mod+Enter if a
  // hardware keyboard is attached). Desktop still follows the preference.
  if (isRemoteApp()) return e.ctrlKey || e.metaKey;
  // With Enter to send, Mod+Enter sends too (and force-sends mid-turn); Shift+Enter breaks the line.
  return sendKey === "mod-enter" ? e.ctrlKey || e.metaKey : !e.shiftKey;
}

/**
 * True when this keydown should send now, cancelling the agent's running turn. Mod+Enter, or
 * Mod+Shift+Enter where Mod+Enter is already the send key. Check it before {@link isSendKey}.
 */
export function isForceSendKey(e: { key: string; shiftKey: boolean; ctrlKey: boolean; metaKey: boolean }, sendKey: Preferences["sendKey"]) {
  if (e.key !== "Enter" || !(e.ctrlKey || e.metaKey)) return false;
  return modEnterSends(sendKey) ? e.shiftKey : true;
}

/** How to say the force-send key in a tooltip. */
export function forceSendKeyLabel(sendKey: Preferences["sendKey"]) {
  return modEnterSends(sendKey) ? "Ctrl+Shift+Enter" : "Ctrl+Enter";
}

function modEnterSends(sendKey: Preferences["sendKey"]) {
  return isRemoteApp() || sendKey === "mod-enter";
}

/**
 * True when Enter should insert a newline but the browser won't (Mod+Enter). Shift+Enter is
 * left to the textarea's default. Callers must preventDefault and insert `\n` themselves.
 */
export function needsExplicitNewline(
  e: { key: string; shiftKey: boolean; ctrlKey: boolean; metaKey: boolean },
  sendKey: Preferences["sendKey"],
): boolean {
  if (e.key !== "Enter" || !(e.ctrlKey || e.metaKey)) return false;
  return !isSendKey(e, sendKey);
}

/** Insert `\n` at the textarea caret and return the new value + caret. */
export function insertNewlineAtCaret(value: string, start: number, end: number): { value: string; caret: number } {
  return { value: value.slice(0, start) + "\n" + value.slice(end), caret: start + 1 };
}
