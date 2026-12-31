import { Channel, invoke } from "@tauri-apps/api/core";
import type { Activity } from "./activity";
import type { UpdateInfo } from "./update";
import type { SidebarEntry } from "./sidebarLayout";
import { isDesktopApp, opensWindows } from "./platform";
import type { CodeLive, LimitReason } from "./sessionLive";

export type ProviderKind = "openai_chat" | "openai_responses" | "anthropic" | "gemini";
export type AuthMode =
  | "api_key"
  | "claude_login"
  | "grok_login"
  | "antigravity_login"
  | "chatgpt_login"
  | "anthropic_profile";

/** Names of a provider's extra headers and query parameters. Values never leave the backend. */
export interface ProviderExtraNames {
  headers: string[];
  query: string[];
}

/** One extra header or query parameter to save. A missing or blank value keeps the stored one. */
export interface ProviderExtraEntry {
  name: string;
  value?: string;
}

export interface Provider {
  id: string;
  name: string;
  kind: ProviderKind;
  baseUrl: string;
  hasKey: boolean;
  authMode: AuthMode;
  /** For Claude login: the Claude Code config directory whose login to use (null: ~/.claude). */
  claudeConfigDir?: string | null;
  /** For Grok login: the Grok home directory whose login to use (null: $GROK_HOME, else ~/.grok). */
  grokHome?: string | null;
  /** For Antigravity login: the Gemini home whose login to use (null: $GEMINI_HOME, else ~/.gemini). */
  geminiHome?: string | null;
  /** For an Anthropic profile: its config directory (null: $ANTHROPIC_CONFIG_DIR, else ~/.config/anthropic). */
  anthropicConfigDir?: string | null;
  /** For an Anthropic profile: the profile name (null: the directory's active profile). */
  anthropicProfile?: string | null;
}

/** A sign-in provider's login as read from disk. Never a token. */
export interface ProviderSignIn {
  signedIn: boolean;
  profile?: string | null;
  /** A Claude login's account only; an Anthropic profile never sends one. */
  accountEmail?: string | null;
  workspaceName?: string | null;
  error?: string | null;
}

export interface ChatGptStatus {
  providerId: string;
  /** False for a provider row synced from another computer: not signed in here. */
  registration: boolean;
  signedIn: boolean;
}

/** USD per 1M tokens. */
export interface Pricing {
  input: number | null;
  cachedInput: number | null;
  cacheWrite: number | null;
  output: number | null;
}

export type ReasoningEffort = "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max";
export type ReasoningSummary = "none" | "auto" | "concise" | "detailed";

export interface ModelParams {
  maxOutputTokens: number | null;
  temperature: number | null;
  topP: number | null;
  reasoningEffort: ReasoningEffort | null;
  reasoningSummary: ReasoningSummary | null;
  autoCompactPercent: number | null;
  /** Never auto-compact past this many context tokens. 0 = no cap; null = the default cap. */
  autoCompactCap: number | null;
  /** Chat Completions only: send earlier reasoning back as `reasoning_content`. null = on. */
  sendReasoning: boolean | null;
  /** Cap on thinking tokens, sent as `reasoning_budget_tokens` (Chat Completions, Responses; not OpenAI). */
  reasoningBudget?: number | null;
  /** Fields merged into every request body (`top_k`, `min_p`, `chat_template_kwargs`...). */
  extraBody?: Record<string, unknown> | null;
  /** At most this many requests at once to this model's server. null = no limit. */
  maxConcurrent?: number | null;
  /** Send the session id as `prompt_cache_key`. null = on. */
  sendCacheKey?: boolean | null;
  pricing: Pricing;
}

export interface Model {
  id: string;
  providerId: string;
  modelId: string;
  displayName: string;
  vision: boolean;
  contextWindow: number | null;
  params: ModelParams;
  /** Locally computed validation error; invalid models remain visible but cannot be used. */
  paramsError?: string | null;
}

export const emptyParams = (): ModelParams => ({
  maxOutputTokens: null,
  temperature: null,
  topP: null,
  reasoningEffort: null,
  reasoningSummary: null,
  autoCompactPercent: null,
  autoCompactCap: null,
  sendReasoning: null,
  reasoningBudget: null,
  extraBody: null,
  maxConcurrent: null,
  sendCacheKey: null,
  pricing: { input: null, cachedInput: null, cacheWrite: null, output: null },
});

/** Cost from user-entered prices; null when no price applies to any bucket. */
export function estimateCost(t: Tokens, p: Pricing | undefined | null): number | null {
  if (!p) return null;
  const fresh = Math.max(0, t.input - t.cachedRead - t.cacheWrite);
  const parts: [number, number | null][] = [
    [fresh, p.input],
    // Unpriced cache buckets fall back to the regular input price.
    [t.cachedRead, p.cachedInput ?? p.input],
    [t.cacheWrite, p.cacheWrite ?? p.input],
    [t.output, p.output],
  ];
  if (!parts.some(([n, price]) => n > 0 && price != null)) return null;
  return parts.reduce((sum, [n, price]) => sum + (price != null ? (n * price) / 1_000_000 : 0), 0);
}

export interface DiscoveredModel {
  id: string;
  displayName: string;
  contextWindow: number | null;
}

/** Token counts; `input` includes the cached buckets. */
export interface Tokens {
  input: number;
  cachedRead: number;
  cacheWrite: number;
  output: number;
  reasoning: number;
  costUsd: number | null;
  apiMs: number;
}

/** The prompt cache's clock, from Patchbay's own agent on Anthropic. The UI counts down from `lastAt`. */
export interface CacheClock {
  /** Unix milliseconds of the last request that used the cache; null when it is not known to be warm. */
  lastAt: number | null;
  /** How long the cache lives after that. */
  ttlSecs: number;
  /** The agent refreshes the cache itself before it expires. */
  auto: boolean;
}

/** The agent's report that the prompt cache keeps missing (see `cachewatch.rs`). */
export interface CacheMiss {
  provider: string;
  model: string;
  input: number;
  turns: { input: number; cached: number }[];
}

export interface UsageView {
  totals: Tokens;
  contextTokens: number | null;
  contextWindow: number | null;
  autoCompactPercent: number | null;
  /** Absent for agents that report no cache clock, and from older hosts. */
  cache?: CacheClock | null;
  /** The model the provider served the last reply with, when it is not the one selected. */
  servedModel?: string | null;
  fallback?: { from_model?: string; to_model?: string; trigger_category?: string; sticky?: boolean } | null;
  cacheMiss?: CacheMiss | null;
}

/** One plan usage window (Claude, or a Grok seat's weekly pool): the fraction used (0 to 1) and when it resets (unix seconds). */
export interface PlanWindow {
  utilization: number;
  resetsAt: number;
}

/** The Claude plan usage Claude Code last reported (see `code/plan_limits.rs`). */
export interface PlanLimits {
  fiveHour: PlanWindow | null;
  sevenDay: PlanWindow | null;
  /** Billing extra usage, past the plan, until this time (unix seconds). */
  overageUntil: number | null;
  observedAt: number;
}

/** One kept report of the plan windows, for the usage panel's history of busy periods. */
export interface PlanSample {
  at: number;
  fiveHour: PlanWindow | null;
  sevenDay: PlanWindow | null;
}

/** One Claude account's plan usage: each account has its own limits and its own stop. */
export interface PlanAccount {
  /** Its Claude Code config directory. */
  account: string;
  /** "Claude Code login", or the Claude login providers that use it. */
  label: string;
  latest: PlanLimits | null;
  history: PlanSample[];
}

/** Cursor plan usage from the dashboard poll (see `code/cursor_plan.rs`). Percentages are 0–100. */
/** One Cursor credit grant (IDE "free credits"), separate from plan free-on-us bonus. */
export interface CursorCreditGrant {
  remainingCents: number;
  totalCents: number;
  expiresAt?: number | null;
}

export interface CursorPlanLimits {
  accountId: string;
  email?: string | null;
  observedAt: number;
  resetsAt?: number | null;
  auto?: number | null;
  api?: number | null;
  total?: number | null;
  /** Included-plan spend so far, in cents. */
  includedSpendCents?: number | null;
  /** Included-plan allowance, in cents. */
  limitCents?: number | null;
  /** "Free usage on us" already consumed, in cents. */
  bonusSpendCents?: number | null;
  /**
   * Whether Cursor still has plan free-on-us capacity (`remainingBonus`). Not the same as
   * credit grants — see `grants` / `grantsRemainingCents`.
   */
  remainingBonus?: boolean | null;
  /** Cursor's dashboard sentence for the period, when present. */
  displayMessage?: string | null;
  /** Unexpired credit grants from `GetUsageLimitStatusAndActiveGrants`. */
  grants?: CursorCreditGrant[];
  /** Sum of grant remaining cents; `0` means polled and empty, absent means unknown. */
  grantsRemainingCents?: number | null;
  /** Cursor is serving from the slow pool. */
  slowPool?: boolean | null;
  /** On-demand / usage-based spend is allowed. */
  onDemandAllowed?: boolean | null;
}

/** One Antigravity / Gemini quota bucket from `retrieveUserQuotaSummary`. */
export interface AntigravityPlanBucket {
  bucketId: string;
  displayName: string;
  groupName?: string | null;
  /** Fraction still remaining (0–1). Used percent is `1 - remainingFraction`. */
  remainingFraction: number;
  resetsAt?: number | null;
  window?: string | null;
}

/** Antigravity plan usage from the Cloud Code quota poll (see `code/antigravity_plan.rs`). */
export interface AntigravityPlanLimits {
  accountId: string;
  email?: string | null;
  observedAt: number;
  buckets?: AntigravityPlanBucket[];
  /** Set when OAuth quota cannot be fetched (e.g. gemini-api-key auth). */
  unavailable?: string | null;
}

/**
 * Claude, Cursor, or Antigravity plan usage for one Code session (`session_plan_usage`), or null
 * when that session does not run on any of those plans.
 */
export type SessionPlanUsage =
  | { kind: "claude"; label: string; account: string; latest: PlanLimits | null }
  | { kind: "cursor"; limits: CursorPlanLimits | null }
  | { kind: "antigravity"; limits: AntigravityPlanLimits | null };

/** Pipe memory check: the app's pipe fds and what a fresh pipe holds; `warning` is set when low. */
export interface PipePressure {
  appPipes: number;
  probeBytes: number | null;
  warning: string | null;
}

/** The ACP wire log's state (see `code/wire.rs`). */
export interface WireLogStatus {
  on: boolean;
  /** Until it turns itself off. */
  remainingSecs: number;
  frames: number;
  /** Frames dropped to stay under the size cap. */
  dropped: number;
}

/** One raw ACP frame, redacted and cut to size. `dir`: from the agent (`in`) or to it (`out`). */
export interface WireFrame {
  seq: number;
  at: number;
  session: string;
  agent: string;
  dir: "in" | "out";
  text: string;
}

export interface Conversation {
  id: string;
  title: string;
  modelRef: string | null;
  systemPrompt: string | null;
  pinned: boolean;
  createdAt: number;
  updatedAt: number;
  /** When it was archived (unix ms): out of the lists until restored. */
  archivedAt?: number | null;
  /** `"llm"` (a provider's model) or `"gbot"` (a Grok Bot thread). Missing = `"llm"`. */
  kind?: string;
  /** For a `"gbot"` conversation: the bot or group its messages come from. */
  gbotTarget?: string | null;
}

export interface Attachment {
  id: string;
  sha256: string;
  name: string;
  mime: string;
  kind: "image" | "text" | "pdf";
  size: number;
  path: string;
}

/**
 * An explicit, revocable, time-limited HTTP share of one file on a host (src-tauri/shares.rs).
 * `url` is rooted at the per-node `artifacts.baseUrl` setting; clicking it opens the artifact in
 * the system browser from an isolated, sandboxed origin.
 */
export interface ShareInfo {
  token: string;
  /** Canonicalized absolute path of the shared file. */
  path: string;
  name: string;
  mime: string;
  url: string;
  /** Unix milliseconds. */
  createdAt: number;
  /** Unix milliseconds; after this the server refuses the token. */
  expiresAt: number;
}

/** Result of fetching a share through the gateway (phone's `remote_share_fetch` command). */
export interface ShareFetch {
  /** 200 = ok, 404 = expired/revoked/unknown/owner offline (no bytes). */
  status: number;
  /** Exact response headers from the owning node, as [name, value] pairs. */
  headers: [string, string][];
  /** Base64 artifact bytes (empty when status != 200). */
  bodyB64: string;
}

export interface Message {
  id: string;
  conversationId: string;
  role: "user" | "assistant";
  content: string;
  reasoning: string | null;
  modelRef: string | null;
  error: string | null;
  createdAt: number;
  attachments: Attachment[];
  usage: Tokens | null;
  parentId: string | null;
  /** This message and its alternatives (same parent and role), oldest first. */
  siblingIds: string[];
}

/** One Code session whose saved transcript matches a search (one per session). */
export interface CodeSearchHit {
  sessionId: string;
  title: string;
  cwd: string;
  /** Matches are wrapped in \u0001…\u0002. */
  snippet: string;
  updatedAt: number;
}

/** `pending`: sessions the host's background indexer has yet to read, so the hits may be incomplete. */
export interface CodeSearch {
  hits: CodeSearchHit[];
  pending: number;
}

export interface SearchHit {
  conversationId: string;
  conversationTitle: string;
  messageId: string;
  role: "user" | "assistant";
  /** Matches are wrapped in \u0001…\u0002. */
  snippet: string;
  createdAt: number;
}

export interface KeyValue {
  name: string;
  value: string;
  secret: boolean;
  /** Output only: a secret value is stored. */
  stored?: boolean;
}

export interface McpConfig {
  transport: "stdio" | "http" | "sse";
  command: string;
  args: string[];
  env: KeyValue[];
  url: string;
  headers: KeyValue[];
}

export interface McpServer {
  id: string;
  name: string;
  enabled: boolean;
  config: McpConfig;
}

/** A Grok Bot target (a bot or a group) as the target picker lists it. */
export interface GbotTarget {
  kind: "bot" | "group";
  name: string;
  id: string;
}

/** `gbot doctor --json`: whether the Grok Bot desktop app's session is usable here. */
export interface GbotStatus {
  available: boolean;
  program: string;
  source: "override" | "path" | "npx" | "missing";
  version?: string;
  error?: string;
  doctor?: {
    gatewayAuthPresent: boolean;
    grokBotAppSession: { present: boolean; usable: boolean };
    note?: string | null;
  };
}

export interface PermissionRule {
  id: string;
  /** `*` = every folder. */
  cwd: string;
  toolKind: string;
  pattern: string;
  createdAt: number;
}

export interface TeamCaps { writesItems: boolean; dispatches: boolean; decides: boolean; merges: boolean }
export interface TeamRole { id: string; name: string; standing: boolean; instructions: string; caps: TeamCaps; reportsTo: string | null; builtin: boolean; libraryRoleId?: string | null }
export interface TeamSeat {
  seat: string; roleId: string; agent: string; model: string | null; permissionMode: string; count: number;
  choices?: { agent: string; model: string | null }[];
  /** A slice of the work: a coordinator seat owns only its lane's items, a worker seat is that lane's pool. Null: team-wide. */
  lane?: string | null;
  /** The user's acknowledgement that workers may run agents that act without asking; lapses when the seat's agent, model, choices or mode change. */
  allowUnasked?: boolean;
  /** Read-only, from the backend: what each agent in the seat does without asking. */
  gaps?: { agent: string; gaps: string[] }[];
  /** Read-only, from the backend: agents in the seat whose team-tool calls still wait on a prompt. */
  prompts?: string[];
}
export interface TeamTemplate {
  id: string;
  name: string;
  seats: TeamSeat[];
  routing: { class: string; goesTo: string; examples: string }[];
  /** Opt-in: workers may git add/commit inside their assigned worktree without a prompt. */
  allowWorkerCommit?: boolean;
}
export interface Team {
  id: string; slug: string; templateId: string; cwd: string; idPrefix: string; prBase: string;
  worktreeRoot: string; projectRules: string; exportDir: string; createdAt: number; archivedAt: number | null;
}
export interface TeamMember {
  teamId: string; sessionId: string; seat: string; roleId: string; status: string; itemId: string | null;
}
export interface TeamMemberRow {
  member: TeamMember;
  role: string | null; title: string | null; agent: string | null; model: string | null;
  /** running / waiting / stalled / idle / stopped; null for a session on another computer. */
  activity: string | null;
}
export type TeamTemplateInput = {
  id?: string;
  name: string;
  seats: TeamSeat[];
  routing: TeamTemplate["routing"];
  allowWorkerCommit?: boolean;
};
export type TeamRoleInput = Omit<TeamRole, "id" | "builtin"> & { id?: string };
export interface TeamItem {
  teamId: string; id: string; title: string; type: string; severity: string; status: string;
  memberSession: string | null; plan: string; prUrl: string | null; createdAt: number; updatedAt: number;
  /** The lane that owns the item; null when it is team-wide. */
  lane: string | null;
}
export interface TeamEvent { id: number; itemId: string; at: number; actorSession: string | null; kind: string; text: string }
export interface TeamDecision {
  teamId: string; id: string; itemId: string | null; question: string; options: string[]; recommendation: string | null;
  class: string; openedBy: string | null; advisorVerdict: string | null; advisorChoice: string | null; advisorText: string | null;
  userAnswer: string | null; status: "awaiting_advisor" | "awaiting_user" | "cleared" | "resolved"; disagrees: boolean;
  createdAt: number; resolvedAt: number | null;
}
export interface TeamBoard { statuses: string[]; items: TeamItem[]; decisions: TeamDecision[]; events: TeamEvent[] }
export interface TeamDetail { team: Team; template: TeamTemplate; roles: TeamRole[]; members: TeamMemberRow[] }
export interface SessionRole {
  role: string;
  teamId: string;
  teamName: string;
  seatOrder: number;
  joinedAt: number;
}
export interface NewTeam { templateId: string; slug: string; cwd: string; projectRules?: string; exportDir?: string; worktreeRoot?: string }

export interface Prompt {
  id: string;
  name: string;
  content: string;
  createdAt: number;
  updatedAt: number;
}

/** A standalone session role: a named first prompt (not a Teams role). */
export interface LibraryRole {
  id: string;
  name: string;
  prompt: string;
  /** New Session also asks which running session this one takes over from. */
  takeover: boolean;
  /** Optional agent and model defaults for a session started from this role; null = no default. */
  agent: AgentId | null;
  modelRef: string | null;
  updatedAt: number;
}

/** What picking a role needs. A phone is sent this much of each role and never its text. */
export type RoleChoice = Omit<LibraryRole, "prompt" | "updatedAt">;

export interface UsageReport {
  chat: { day: string; modelRef: string | null; replies: number; usage: Tokens }[];
  code: { id: string; title: string; cwd: string; modelRef: string | null; agent: AgentId; agentModel: string | null; updatedAt: number; usage: Tokens }[];
}

/** `agentCapabilities` from ACP `initialize` (subset we read). */
export interface AgentCapabilities {
  loadSession?: boolean;
  promptCapabilities?: { image?: boolean; audio?: boolean; embeddedContext?: boolean };
  mcpCapabilities?: { http?: boolean; sse?: boolean };
}

export interface ModelSessionUsage {
  total: number;
  archived: number;
}

export interface CodeSession {
  id: string;
  cwd: string;
  acpSessionId: string | null;
  title: string;
  modelRef: string | null;
  pinned: boolean;
  createdAt: number;
  updatedAt: number;
  /** What the session has done, for its sidebar icon; null until its transcript was checked. */
  activity: Activity | null;
  /** Coding agent that runs the session. */
  agent: AgentId;
  /** The agent's own model id, for agents that keep their own model list. */
  agentModel: string | null;
  /** Mesh node running this session's agent. */
  hostNode: string | null;
  /** Bumped on every move between nodes. */
  epoch: number;
  /** Ask / auto / always-approve: Patchbay answers ACP permission prompts for this session. */
  permissionMode: "default" | "auto" | "always-approve";
  /** When it was archived (unix ms): its agent stopped, out of the lists until restored. */
  archivedAt?: number | null;
  /** Someone named it: automatic titles leave it alone until "Auto-retitle". */
  titleManual?: boolean;
  /** The Code session whose agent created this one; absent when a person did. */
  createdBy?: string | null;
  /** The library role it was started with: a label only (the role may since be deleted). */
  roleId?: string | null;
}

// ---- mesh ----

export type MeshMemberState = "self" | "direct" | "relay" | "offline" | "removed";

export interface MeshMember {
  nodeId: string;
  name: string;
  state: MeshMemberState;
  /** For "relay": the member traffic goes through. */
  via: string | null;
  viaName: string | null;
  rttMs: number | null;
  /** For "relay": round-trip to the computer relaying, when it is a direct session. */
  relayRttMs?: number | null;
  url: string | null;
  admittedAt: number;
  approver: string;
  /** "remote" for a phone that drives other members' work, "observer" for a read-only one. */
  role?: string | null;
  /** Its handshake with this computer failed on the passphrase. */
  authFailed?: boolean;
  /** App version it last reported; absent for older versions and phones. */
  appVersion?: string | null;
  /** Its OS as it last reported it ("macos", "windows", "linux"); absent for older versions and phones. */
  os?: string | null;
}

/** Something wrong with this computer's mesh that the user has to fix. */
export interface MeshProblem {
  kind: "listen" | "passphrase" | "auth";
  title: string;
  message: string;
}

/** Desktop Settings → Browser access: who may open the full UI from a browser, and the pairing. */
export interface BrowserAccessStatus {
  /** False when patchbayd runs this folder: only the desktop app itself can serve browsers. */
  available: boolean;
  enabled: boolean;
  listen: string;
  running: boolean;
  error: string | null;
  /** Where browsers can reach this computer. */
  urls: string[];
  devices: { id: string; name: string; createdAt: number; lastSeen: number }[];
  pairing: {
    code: string;
    /** The chosen address, one of `urls` when the pairing started: the device opens it and types the code. */
    address: string;
    /** `address` with the pairing secret: what the QR code holds. */
    url: string;
    /** The QR code, as an SVG data URI. */
    qr: string | null;
    expiresAt: number;
    /** A browser used the QR or code and waits for a name. */
    claimed: { ua: string } | null;
  } | null;
}

export interface MeshStatus {
  nodeId: string;
  /** On a phone: its connection to the gateway. */
  phase?: "offline" | "connecting" | "online";
  /** On a phone: the computer it is connected to, and whether its access is full. */
  gateway?: string | null;
  fullAccess?: boolean;
  name: string;
  member: boolean;
  meshId: string | null;
  running: boolean;
  listen: string;
  port: number | null;
  advertise: string[];
  joining: {
    url: string;
    code: string | null;
    status: "connecting" | "waiting" | "failed" | "rejected";
    error: string | null;
  } | null;
  members: MeshMember[];
  /** Nodes waiting to join. Any member decides them, not only `host`, the one they are connected to. */
  pending: { nodeId: string; name: string; code: string; role?: string | null; host?: string | null; hostName?: string | null }[];
  problem?: MeshProblem | null;
}

/** A chat reply streaming on another node. */
export interface RemoteStream {
  conversationId: string;
  streamer: string;
  streamerName: string;
  userMessageId: string | null;
  assistantMessageId: string | null;
  text: string;
  reasoning: string;
  status: string | null;
}

export interface MeshChatEvent {
  conversationId: string;
  streamer: string;
  streamerName: string;
  event: ChatEvent;
}

/** A session the relaunch picker offers: its active-turn flag was still set at launch. */
export interface ResumeCandidate {
  id: string;
  title: string;
  agent: string;
  cwd: string;
}

/** What happened to one candidate when the picker's choices were applied. */
export interface ResumeResult {
  id: string;
  action: "sent" | "skipped" | "error" | "running";
  error?: string;
}

export interface CodeAttach {
  running: boolean;
  busy: boolean;
  events: CodeEvent[];
  /** The host isn't connected. */
  offline?: boolean;
  /** The last live event the catch-up covers; later ones continue from here. */
  point?: EventPoint | null;
  /** The reach of the saved transcript these events continue from (see `transcriptSlim`), when they do. */
  through?: EventPoint | null;
  /**
   * The catch-up misses part of the turn while a saved transcript exists: this window's view
   * must not be saved over it.
   */
  partial?: boolean;
  /**
   * A Patchbay-agent session's newest turns, read from its session file on the host. Sent when the
   * window asked for `history`; it replaces the saved transcript, which a window writes only at
   * the end of a turn and so lacks turns that ran while none was open. `events` then carry only
   * the turn still running.
   */
  history?: CodeHistoryPage;
}

/** A page of a Patchbay-agent session's stored history (`code_history`, or `history` in an attach). */
export interface CodeHistoryPage {
  /** What the page's entries show, oldest first: the updates `session/load` would replay. */
  updates: AcpUpdate[];
  /** Where the page starts among the session's entries; 0 is the start of the conversation. */
  start: number;
  end: number;
  total: number;
  /** User prompts before the page, which a rewind or fork counts from. */
  promptsBefore: number;
}

/** What `code_resume` answers. */
export type CodeResume =
  /** The events after the window's point, in order; `point` is where they end. */
  | { mode: "delta"; events: CodeEnvelope[]; point: EventPoint | null }
  /**
   * The window's point is gone from the host's ring: the attach answer, plus the current status
   * of the tool calls the window asked about (absent: the host doesn't know the call).
   */
  | {
      mode: "snapshot";
      attach: CodeAttach;
      tools: Record<string, string>;
      point: EventPoint | null;
      /** Events were lost while a saved transcript exists (see `CodeAttach.partial`). */
      partial?: boolean;
    }
  /** The host isn't connected. */
  | { mode: "offline" };

export type AgentId = "patchbay" | "grok" | "claude-code" | "opencode" | "cursor" | "kilo" | "codex" | "antigravity";

/** One coding agent backend, as the Agents settings page lists it. */
export interface AgentInfo {
  id: AgentId;
  label: string;
  available: boolean;
  program: string | null;
  source: "builtin" | "override" | "path" | "npx" | null;
  version: string | null;
  error: string | null;
  installHint: string;
  usesPatchbayModels: boolean;
  supportsInstructions: boolean;
  /** Can be set to run on Patchbay's providers instead of its own sign-in. */
  takesProviders: boolean;
  /** Whether Patchbay can download and set up this agent automatically. */
  canInstall?: boolean;
  /** Human-readable sign-in status (e.g. "Google Account (Personal)"), if known. */
  authStatus?: string | null;
}

/** Labels for agent ids, for places that don't load the full list. */
export const AGENT_LABELS: Record<AgentId, string> = {
  patchbay: "Patchbay",
  grok: "Grok Build",
  "claude-code": "Claude Code",
  opencode: "OpenCode",
  cursor: "Cursor CLI",
  kilo: "Kilo Code",
  codex: "Codex",
  antigravity: "Antigravity",
};

/** Agents that run on Patchbay's own providers and models (`pb-<id>` model ids). */
export const usesPatchbayModels = (agent: string): boolean => agent === "patchbay" || agent === "grok";

export type PromptDelivery = "sent" | "steered" | "queued";

/** Non-standard ACP extensions the session's agent understands. */
export interface AgentExtensions {
  statusLine: boolean;
  rewind: boolean;
  /** The session can be forked into a new one, at a message or at the end. */
  fork?: boolean;
  /** Runs on Patchbay's providers and models: a change to them needs a restart to apply. */
  patchbayModels?: boolean;
  /** A message sent mid-turn joins the running turn; otherwise it waits for the turn to end. */
  steering?: boolean;
  /** The host can cancel the running turn to send a message next (older hosts leave it out). */
  forceSend?: boolean;
  /** The agent can stop one tool call or background job without ending the turn. */
  cancelTool?: boolean;
}

/** An ACP session config option (only `select` ones are shown). */
export interface AcpConfigOption {
  id: string;
  name: string;
  description?: string | null;
  category?: string | null;
  type: string;
  currentValue: string;
  options: AcpConfigChoice[];
}

export type AcpConfigChoice =
  | { value: string; name: string; description?: string | null }
  | { group: string; name: string; options: { value: string; name: string; description?: string | null }[] };

export type ChatEvent =
  | { type: "started"; userMessageId: string; assistantMessageId: string }
  /** The reply so far, from the gateway: the phone lost events and starts the reply over from it. */
  | { type: "snapshot"; userMessageId: string | null; assistantMessageId: string | null; text: string; reasoning: string }
  | { type: "text"; text: string }
  | { type: "reasoning"; text: string }
  | { type: "status"; message: string }
  | { type: "done"; stopReason: string | null; usage: Tokens | null; servedModel?: string }
  | { type: "error"; message: string }
  | { type: "title"; title: string };

/** A sign-in method the agent advertised, as Patchbay can run it (`acp::AuthChoice`). */
export interface AuthChoice {
  id: string;
  name: string;
  description: string | null;
  /** The method takes an API key the user types in. */
  apiKey: boolean;
  /** The user signs in in a terminal running the agent's login command. */
  terminal: boolean;
}

export type CodeEvent =
  | { type: "status"; state: "starting" | "ready" | "exited"; message: string | null }
  | { type: "restarting" }
  | {
      type: "sessionReady";
      acpSessionId: string;
      models: AcpModels | null;
      modes: AcpModes | null;
      loaded: boolean;
      capabilities: AgentCapabilities | null;
      agentInfo: { name?: string; title?: string; version?: string } | null;
      configOptions: AcpConfigOption[] | null;
      extensions: AgentExtensions;
      /** What this agent does without asking, whatever the session's approval mode. */
      approvalGaps?: string[];
    }
  | { type: "config"; models: AcpModels | null; modes: AcpModes | null; configOptions: AcpConfigOption[] | null }
  | { type: "approvalGaps"; gaps: string[] }
  | { type: "autoApproved"; toolCallId: string; description: string }
  | { type: "notice"; message: string }
  /** Patchbay's own: the session's usage limit began, moved or ended. `until` is Unix ms, null when unknown. */
  | { type: "limited"; limited: boolean; until: number | null; reason?: LimitReason }
  /** Patchbay's own: the turn has had nothing from the agent for the stall limit. Nothing was cancelled. */
  | { type: "stalled"; message: string; quietSecs: number }
  | { type: "update"; update: AcpUpdate }
  | { type: "permission"; requestId: string; request: AcpPermissionRequest }
  | { type: "permissionResolved"; requestId: string }
  | { type: "question"; requestId: string; form: AgentQuestionForm }
  | { type: "questionResolved"; requestId: string }
  | { type: "promptDone"; stopReason: string; stopDetails?: { category?: string; explanation?: string; recommended_model?: string } }
  | { type: "error"; message: string }
  | { type: "usage"; usage: UsageView }
  /**
   * A prompt sent to the agent from `origin` (a mesh node). `delivery`: a new turn, steered into
   * the running turn, or queued behind it (it comes again as `sent` when its turn starts).
   * `replay`: part of a catch-up. Older hosts send neither `promptId` nor `delivery`.
   */
  | {
      type: "userPrompt";
      promptId?: string;
      text: string;
      origin: string;
      attachments: Attachment[];
      delivery?: PromptDelivery;
      replay?: boolean;
    }
  /** Queued prompts that won't be sent. `restore`: put them back in the sender's composer. */
  | { type: "unqueued"; promptIds: string[]; restore: boolean }
  /** The session was renamed automatically. */
  | { type: "title"; title: string }
  /** The agent wants a sign-in with one of `methods`: before its session starts, or mid-session. */
  | { type: "authRequired"; message: string; methods: AuthChoice[] }
  /** A mid-session sign-in worked; the session goes on. */
  | { type: "authResolved" }
  /** Cursor won't open this folder until a person trusts it. */
  | { type: "trustRequired"; folder: string }
  /** Something the agent sent that Patchbay can't show; `raw` is its payload. */
  | { type: "unrecognized"; message: string; raw: unknown };

/** Where a live event sits in its topic's stream (see docs/design/mobile.md, section 3). */
export interface EventPoint {
  s: string;
  n: number;
}

export interface CodeEnvelope {
  codeSessionId: string;
  event: CodeEvent;
  _pt?: EventPoint;
}

// ---- ACP wire shapes (subset) ----

export interface AcpModels {
  availableModels: { modelId: string; name: string; description?: string | null }[];
  currentModelId: string;
}

export interface AcpModes {
  availableModes: { id: string; name: string; description?: string | null }[];
  currentModeId: string;
}

export type AcpContentBlock =
  | { type: "text"; text: string }
  | { type: "image"; data: string; mimeType: string; uri?: string | null }
  | { type: "resource_link"; name: string; uri: string; mimeType?: string | null }
  | { type: "resource"; resource: { uri: string; text?: string; mimeType?: string | null } };

export type AcpToolCallContent =
  | { type: "content"; content: AcpContentBlock }
  | { type: "diff"; path: string; oldText: string | null; newText: string }
  | { type: "terminal"; terminalId: string };

export interface ClaudeSession {
  id: string;
  cwd: string;
  cwdExists: boolean;
  title: string;
  preview: string;
  /** Unix ms. */
  modified: number;
  size: number;
  /** The Code session an earlier import made. */
  imported: string | null;
  /** The Claude config directory it is in: which account it belongs to. */
  configDir: string;
  /** Claude Desktop has archived it. */
  archived: boolean;
}

export interface AcpToolCall {
  toolCallId: string;
  title?: string;
  kind?: string;
  status?: "pending" | "in_progress" | "completed" | "failed";
  content?: AcpToolCallContent[] | null;
  locations?: { path: string; line?: number | null }[] | null;
  rawInput?: unknown;
  rawOutput?: unknown;
  /** Patchbay's own, from `_meta.terminal_*`: the command's output so far. */
  terminalOutput?: string;
  /** Patchbay's own: the command has a terminal (`_meta.terminal_info`). */
  terminal?: boolean;
  /** Patchbay's own: the command ended (`_meta.terminal_exit`); `exitCode` null when unknown. */
  terminalExit?: { exitCode: number | null };
  /**
   * Patchbay's own: the tool call finished but its command still runs, backgrounded by the agent
   * (a terminal with no exit yet). Cleared by its `terminal_exit` or when the agent stops.
   */
  background?: boolean;
  /**
   * Patchbay's own, from `_meta.background_shell`: the background job this call started.
   * `done` once it ended; `exitCode` is -1 when it was stopped.
   */
  shell?: { id: string; done: boolean; exitCode?: number | null };
  /**
   * Patchbay's own, from `_meta.background_job`: the background command a BashOutput or KillShell
   * call is about, so its card shows the command and not only the id. Display only.
   */
  job?: { id: string; title: string | null; command: string | null };
  /**
   * Patchbay's own, from `_meta.timing`: when the tool started (the host's clock), how long it ran
   * and how long it waited for approval first. Absent when it never ran or runs in the background.
   */
  timing?: { startMs: number; runMs: number; waitMs: number };
  /** Patchbay's own: when this window heard that the tool started, in its own clock. */
  runningSince?: number;
  /**
   * Patchbay's own: the text a shell command's permission request carried, which says why the
   * agent asked (Cursor: "Not in allowlist: gh, sleep"). Kept apart from `content`, the output.
   */
  askReason?: string;
  /**
   * Legacy/agent-side field — do not trust for display. Host writes `_meta.patchbay.command`
   * after stripping agent-supplied patchbay* (G2). Kept optional for older event shapes.
   */
  patchbayCommand?: string;
  /** Legacy/agent-side — card trusts `_meta.patchbay.cwd` only. */
  patchbayCwd?: string;
  /** Legacy/agent-side — card trusts `_meta.patchbay.workerGitPrompt` only. */
  workerGitPrompt?: boolean;
}

export interface AcpCommand {
  name: string;
  description: string;
  input?: { hint: string } | null;
}

export interface AcpPlanEntry {
  content: string;
  priority: string;
  /** `cancelled` is from ACP's v2 draft; OpenCode's to-do list uses it. */
  status: "pending" | "in_progress" | "completed" | "cancelled";
}

/**
 * One subagent shown under the transcript. Patchbay's agent fills this via `subagents_update`;
 * Cursor / Grok ACP spawn announcements are normalized into the same shape (`origin: "session"`).
 */
export interface Subagent {
  id: string;
  name: string | null;
  kind: string;
  description: string;
  status: "running" | "completed" | "failed" | "stopped";
  error: string | null;
  background: boolean;
  elapsed_secs: number;
  /** Seconds since it last did something, when the update was sent. */
  idle_secs: number;
  /** Model requests it has made. */
  steps: number;
  /** What it is doing now: a model call, a tool, or waiting for the user to approve one. */
  current: string;
  /** Waiting for the user, not for the model or a tool. */
  blocked: boolean;
  worktree: { path: string; branch: string } | null;
  /**
   * `session`: announced by ACP (`subagent_spawned` / `subagent_state_update`). Absent or
   * `agent`: Patchbay's own harness (`subagents_update`).
   */
  origin?: "agent" | "session";
  /** Client clock when a session-origin row last started running; drives elapsed time. */
  startedAt?: number;
  /** Client clock when the row was first seen failed; the panel drops it a minute later. */
  failedAt?: number;
}

/** A `/goal` of Patchbay's own agent, as `goal_update` reports it. */
export interface GoalView {
  objective: string;
  status: "active" | "paused" | "blocked" | "complete";
  /** Why it is paused or blocked, or the evidence that it is complete. */
  reason: string;
  rounds: number;
  /** Checks since it started or was last resumed; `maxRounds` caps these. */
  stretchRounds: number;
  maxRounds: number;
  tokensUsed: number;
  /** Token cap for one start or resume; null when there is none. */
  budget: number | null;
  lastGaps: string;
}

export type AcpUpdate =
  | { sessionUpdate: "user_message_chunk"; content: AcpContentBlock }
  | { sessionUpdate: "agent_message_chunk"; content: AcpContentBlock }
  | { sessionUpdate: "agent_thought_chunk"; content: AcpContentBlock }
  | ({ sessionUpdate: "tool_call" } & AcpToolCall)
  | ({ sessionUpdate: "tool_call_update" } & AcpToolCall)
  | { sessionUpdate: "plan"; entries: AcpPlanEntry[] }
  | { sessionUpdate: "current_mode_update"; currentModeId: string }
  | { sessionUpdate: "available_commands_update"; availableCommands: AcpCommand[] }
  | { sessionUpdate: string; [k: string]: unknown };

export interface AgentQuestionOption {
  id: string;
  label: string;
  description?: string | null;
}

export interface AgentQuestion {
  id: string;
  prompt: string;
  multi: boolean;
  freeText: boolean;
  skippable: boolean;
  options: AgentQuestionOption[];
}

export interface AgentQuestionForm {
  questions: AgentQuestion[];
}

export interface AgentQuestionAnswer {
  id: string;
  picks: string[];
  note: string;
}

export interface AcpPermissionOption {
  optionId: string;
  name: string;
  kind: "allow_once" | "allow_always" | "reject_once" | "reject_always";
}

export interface AcpPermissionRequest {
  sessionId: string;
  toolCall: AcpToolCall;
  options: AcpPermissionOption[];
  /** Whether a saved always-allow rule can answer this request; missing from older hosts. */
  savedRuleApplies?: boolean;
}

/** What the Code agent loads from your Claude Code setup (`~/.claude`, project `.claude/`). */
export interface ClaudeConfig {
  skills: boolean;
  instructions: boolean;
  agents: boolean;
  mcpServers: boolean;
  hooks: boolean;
  plugins: boolean;
  /** Plugins (`name@marketplace`) Patchbay's agent doesn't load. */
  disabledPlugins: string[];
  /** MCP servers from Claude's config Patchbay's agent doesn't start. */
  disabledMcpServers: string[];
  /** Instruction files (CLAUDE.md, AGENTS.md, rules) Patchbay's agent doesn't load, by full path. */
  disabledInstructions: string[];
  /** Skills Patchbay's agent doesn't load, by name (`plugin:name` for a plugin's). */
  disabledSkills: string[];
}

/** One part of the Claude Code setup and where it comes from (project, user, plugin <name>). */
export interface ClaudeItem {
  name: string;
  description: string;
  source: string;
}

/** What Patchbay's agent finds in the user's Claude Code setup, whatever the switches say. */
export interface ClaudeOverview {
  home: string | null;
  project: string | null;
  instructions: string[];
  plugins: { id: string; name: string; enabledInClaude: boolean; disabled: boolean }[];
  commands: ClaudeItem[];
  skills: ClaudeItem[];
  agents: ClaudeItem[];
  mcpServers: { name: string; source: string; transport: string; disabled: boolean }[];
  hooks: { event: string; matcher: string; command: string; source: string }[];
}

/** One piece of the agent's system prompt, as the model gets it. */
export interface PromptSection {
  /** `provider`, `persona`, `terse`, `environment`, `custom_instructions`, `skills` or `instructions:<path>`. */
  id: string;
  group: "standard" | "instructions" | "skills";
  title: string;
  /** A file path, or a name for built-in text. */
  source: string | null;
  text: string;
  /** Estimated tokens, whether or not the piece is switched on. */
  tokens: number;
  /** Whether it is in the prompt. */
  enabled: boolean;
  /** For an instruction file: the path its switch is keyed by. */
  path: string | null;
}

export interface PromptSkill {
  name: string;
  description: string;
  source: string;
  tokens: number;
  enabled: boolean;
}

export interface PromptTool {
  name: string;
  description: string;
  tokens: number;
}

/** What goes into Patchbay's agent prompt (see the Agent prompt page in Settings). */
export interface AgentPromptPreview {
  sections: PromptSection[];
  skills: PromptSkill[];
  /** Text added to the conversation beside the system prompt. */
  reminders: PromptSection[];
  /** The built-in tools; MCP server tools come on top. */
  tools: PromptTool[];
  /** Estimated tokens of the enabled sections. */
  tokens: number;
  toolsTokens: number;
}

/** Limits of Patchbay's own agent; `null` keeps its default. */
export interface AgentEngine {
  /** Model requests one prompt may make (default 100). */
  maxSteps: number | null;
  /** Model requests one subagent run may make (default 100). */
  subagentMaxSteps: number | null;
  /** Retries of a request that fails before any output (default 2). */
  requestRetries: number | null;
  /** Seconds a reply stream may stay silent (default 180). */
  idleTimeoutSecs: number | null;
  /** Seconds a server may take to send anything (default: the idle timeout, 900 on the local network). */
  firstByteTimeoutSecs?: number | null;
  /** Default shell command timeout in seconds (default 120). */
  shellTimeoutSecs: number | null;
  /** Stop a turn after this many identical tool calls in a row. null = off. */
  repeatCallLimit?: number | null;
  /** Minutes idle before a session's MCP servers are dropped (default 15, 0 = never). */
  mcpParkMinutes?: number | null;
  /** Keep every request's prefix the same all session, for local prompt caches. */
  stablePrefix?: boolean;
}

/**
 * Most preferences belong to one computer. The ones in `prefs::SYNCED` (Rust) are the same on
 * every node of the mesh: group by project, send key, launch tab, reasoning, titles, chat web
 * search, default agent and auto-archive.
 */
/** A scheduled task's cadence; the tag values mirror `scheduler::Cadence`. */
export type Cadence =
  | { kind: "every_minutes"; minutes: number }
  | { kind: "hourly"; minute: number }
  | { kind: "daily"; hour: number; minute: number }
  | { kind: "weekdays"; hour: number; minute: number }
  | { kind: "weekly"; weekday: number; hour: number; minute: number };

/** What a person confirms before a task is saved or run. */
export interface ScheduledTaskDraft {
  name: string;
  prompt: string;
  agent: string;
  modelRef: string | null;
  cwd: string;
  cadence: Cadence;
}

export interface ScheduledTask {
  id: string;
  draft: ScheduledTaskDraft;
  enabled: boolean;
  nextRunAt: number;
  confirmedDigest: string;
}

export interface ScheduledRun {
  id: string;
  taskId: string;
  scheduledFor: number;
  startedAt: number | null;
  endedAt: number | null;
  state: string;
  reason: string | null;
  sessionId: string | null;
  tool: string | null;
  argsJson: string | null;
  missedLast: number | null;
  missedCount: number | null;
}

export interface ScheduledPreview {
  card: string;
  digest: string;
}

/** The Scheduled page's snapshot: every task and the newest runs. */
export interface ScheduledSnapshot {
  tasks: ScheduledTask[];
  runs: ScheduledRun[];
}

export interface Preferences {
  theme: "system" | "light" | "dark";
  textSize: "small" | "default" | "large";
  iconSize: "small" | "medium" | "large";
  sendKey: "enter" | "mod-enter";
  launchTab: "chat" | "code" | "last";
  notifications: boolean;
  quickEntryShortcut: string;
  /** system: the window manager's title bar; app: none, Patchbay draws the window controls. */
  titleBar: "system" | "app";
  /** Code sidebar: group sessions by project name, whichever computer hosts them. */
  groupByProject: boolean;
  /** Code sidebar: group sessions by team at the top of the sidebar. */
  groupByTeam: boolean;
  /** Code: show a notice under a reply that ended with a tool call the model wrote as text. */
  textToolCallNotice: boolean;
  /** Mesh: relay computer node ids to prefer, earliest first, when reaching a member indirectly. */
  preferredRelays: string[];
  defaultSystemPrompt: string;
  expandReasoning: boolean;
  generateTitles: boolean;
  /** Let the model search the web in chat: the provider's own search, else Brave Search when a key is set. */
  chatWebSearch: boolean;
  defaultAgent: AgentId;
  /** Executable overrides: agent id -> path. */
  agentPaths: Partial<Record<AgentId, string>>;
  /** Agents set to run on Patchbay's providers: agent id -> Patchbay model ref. */
  agentProviders: Partial<Record<AgentId, string>>;
  /** Stop turns on a Claude or Grok plan (Claude Code, or Patchbay's agent on a Claude or Grok login) at `percent`. */
  usageLimit: { enabled: boolean; percent: number; autoResume: boolean };
  /** Stop Cursor CLI turns when Auto / API usage reaches `percent`. Off by default. */
  cursorUsageLimit: { enabled: boolean; percent: number; autoResume: boolean };
  /** Archive Code sessions this many days after their last prompt, unless pinned; null = never. */
  autoArchiveDays: number | null;
  /** Say so, and mark the session, when a turn has had nothing from its agent this many minutes; 0 = off. */
  stallNoticeMinutes: number;
  /** Codex asks through question cards (its `default_mode_request_user_input` feature). Off by default. */
  codexQuestionForms: boolean;
  permissionMode: "default" | "auto" | "always-approve";
  agentInstructions: string;
  webFetch: boolean;
  minifyPrompts: boolean;
  autoCompactPercent: number | null;
  /** Never auto-compact past this many context tokens. 0 = no cap; null = the default cap. */
  autoCompactCap: number | null;
  backgroundSummaries: boolean;
  claudeConfig: ClaudeConfig;
  agentEngine: AgentEngine;
  terminalShell: string;
  terminalFontSize: number;
  /** Draw typed characters before a slow shell echoes them: auto = when echo lags. */
  terminalLocalEcho: "auto" | "on" | "off";
  /** auto | system | builtin | server. This device only. */
  readAloudEngine: "auto" | "system" | "builtin" | "server";
  /** Voice id for the engine in use. Empty means that engine's default. */
  readAloudVoice: string;
  readAloudRate: "slower" | "normal" | "faster";
  /** Speak each new finished reply while its chat or session is on screen. */
  readAloudListen: boolean;
  /** Phone dictation: send on release instead of leaving the transcript in the box. */
  dictationAutoSend: boolean;
  /** OpenAI-compatible speech base URL, used when no provider is chosen. */
  readAloudServerUrl: string;
  readAloudServerModel: string;
  readAloudServerVoice: string;
  /** An OpenAI-compatible provider whose key and URL to use. */
  readAloudServerProviderId: string;
  /** Samples per second of the raw PCM the speech server sends. Must match the server. */
  readAloudServerSampleRate: number;
  /** Model ref that rewrites a reply for the ear before it is spoken. Empty means off. */
  readAloudRewriteModel: string;
  /** Read guids, hashes, ledger ids, PR numbers, paths and URLs as written instead of shortening them. */
  readAloudIdentifiersFull: boolean;
  /** Which backend answered: the app's own, or a patchbayd it attached to. Read-only, set by get_preferences. */
  backend?: "app" | "daemon";
}

export const defaultPreferences: Preferences = {
  theme: "system",
  textSize: "default",
  iconSize: "medium",
  sendKey: "enter",
  launchTab: "last",
  notifications: true,
  quickEntryShortcut: "",
  titleBar: "system",
  groupByProject: false,
  groupByTeam: false,
  textToolCallNotice: true,
  preferredRelays: [],
  defaultSystemPrompt: "",
  expandReasoning: false,
  generateTitles: true,
  chatWebSearch: false,
  defaultAgent: "patchbay",
  agentPaths: {},
  agentProviders: {},
  usageLimit: { enabled: true, percent: 95, autoResume: false },
  cursorUsageLimit: { enabled: false, percent: 95, autoResume: false },
  autoArchiveDays: null,
  stallNoticeMinutes: 10,
  codexQuestionForms: false,
  permissionMode: "default",
  agentInstructions: "",
  webFetch: false,
  minifyPrompts: false,
  autoCompactPercent: null,
  autoCompactCap: null,
  backgroundSummaries: true,
  claudeConfig: {
    skills: true,
    instructions: true,
    agents: true,
    mcpServers: true,
    hooks: true,
    plugins: true,
    disabledPlugins: [],
    disabledMcpServers: [],
    disabledInstructions: [],
    disabledSkills: [],
  },
  agentEngine: {
    maxSteps: null,
    subagentMaxSteps: null,
    requestRetries: null,
    idleTimeoutSecs: null,
    firstByteTimeoutSecs: null,
    shellTimeoutSecs: null,
    repeatCallLimit: null,
    mcpParkMinutes: null,
    stablePrefix: false,
  },
  terminalShell: "",
  terminalFontSize: 13,
  terminalLocalEcho: "auto",
  readAloudEngine: "auto",
  readAloudVoice: "",
  readAloudRate: "normal",
  readAloudListen: false,
  dictationAutoSend: false,
  readAloudServerUrl: "",
  readAloudServerModel: "",
  readAloudServerVoice: "",
  readAloudServerProviderId: "",
  readAloudServerSampleRate: 24000,
  readAloudRewriteModel: "",
  readAloudIdentifiersFull: false,
};

/**
 * What a speech request sends back, in order (speech.rs, `SpeechEvent`): one `start`, any number
 * of `chunk`s, then `end`. `pcm`: the chunks are raw mono s16le samples. Otherwise they
 * are pieces of one audio file of type `mime`. `data` is base64.
 */
export type SpeechEvent =
  | { type: "start"; mime: string; pcm: boolean }
  | { type: "chunk"; data: string }
  | { type: "end" };

/** What the phone's recognizer reports. `text` only on partial and final; `run` is the telemetry JSON (numbers only). */
export type DictationEvent =
  | { kind: "listening" }
  | { kind: "partial"; text: string }
  | { kind: "final"; text: string }
  | { kind: "failed"; code: number; reason: string }
  | { kind: "telemetry"; run: string };

export interface NativeVoice {
  id: string;
  name: string;
}

export type TermEvent = { type: "data"; data: string } | { type: "exit"; code: number | null };

// ---- commands ----

/** One folder listing (gateway.rs, `list_dirs_local`). */
export interface DirListing {
  path: string;
  parent: string | null;
  home: string;
  dirs: string[];
  truncated: boolean;
}

/** Which Patchbay build a computer runs (gateway.rs, `host_info_local`). */
export interface HostInfo {
  version: string;
  /** Rust's `std::env::consts::OS`: "macos", "linux", "windows". */
  os: string;
  /** Rust's `std::env::consts::ARCH`: "aarch64", "x86_64". */
  arch: string;
}

/** What a computer offers for a new Code session (gateway.rs, `new_session_options_local`). */
export interface NewSessionOptions {
  agents: AgentInfo[];
  defaultAgent: AgentId;
  home: string | null;
  /** Folders of its recent sessions, newest first. */
  recent: string[];
}

export const api = {
  listProviders: () => invoke<Provider[]>("list_providers"),
  saveProvider: (input: {
    id?: string;
    name: string;
    kind: ProviderKind;
    baseUrl: string;
    apiKey?: string;
    authMode?: AuthMode;
    claudeConfigDir?: string;
    grokHome?: string;
    geminiHome?: string;
    anthropicConfigDir?: string;
    anthropicProfile?: string;
  }) => invoke<Provider>("save_provider", { input }),
  providerSignInStatus: (id: string) => invoke<ProviderSignIn>("provider_sign_in_status", { id }),
  /** Returns the ChatGPT sign-out text when the provider had one, else null. */
  deleteProvider: (id: string) => invoke<string | null>("delete_provider", { id }),
  providerExtras: (id: string) => invoke<ProviderExtraNames>("provider_extras", { id }),
  setProviderExtras: (id: string, headers: ProviderExtraEntry[], query: ProviderExtraEntry[]) =>
    invoke<ProviderExtraNames>("set_provider_extras", { id, headers, query }),
  discoverModels: (providerId: string) => invoke<DiscoveredModel[]>("discover_models", { providerId }),
  /** Desktop-only ChatGPT plan commands: never served to a browser, the CLI, the phone or the mesh. */
  chatgptStatus: (providerId: string) => invoke<ChatGptStatus>("chatgpt_status", { providerId }),
  /** Opens the browser itself; the authorization URL never crosses to the webview. */
  chatgptSignInBegin: (providerId: string) => invoke<ChatGptStatus>("chatgpt_sign_in_begin", { providerId }),
  /** Waits for the browser callback; returns status only. */
  chatgptSignInWait: (providerId: string) => invoke<ChatGptStatus>("chatgpt_sign_in_wait", { providerId }),
  chatgptSignInCancel: () => invoke<void>("chatgpt_sign_in_cancel"),
  chatgptSignOut: (providerId: string) => invoke<string>("chatgpt_sign_out", { providerId }),
  chatgptDiscoverModels: (providerId: string) => invoke<DiscoveredModel[]>("chatgpt_discover_models", { providerId }),
  /** A3: a new provider row with a new registration; the old row and its sessions are untouched. */
  chatgptUseOtherAccount: (providerId: string) => invoke<Provider>("chatgpt_use_other_account", { providerId }),
  listModels: () => invoke<Model[]>("list_models"),
  saveModel: (input: {
    id?: string;
    providerId: string;
    modelId: string;
    displayName?: string;
    vision?: boolean;
    contextWindow?: number | null;
    params?: ModelParams;
  }) => invoke<Model>("save_model", { input }),
  /** The Code sessions that run on a model, archived ones included in `total`. */
  modelSessionUsage: (id: string) => invoke<ModelSessionUsage>("model_session_usage", { id }),
  /** `replacementId` is required when Code sessions run on the model: they move to it first. */
  deleteModel: (id: string, replacementId?: string) => invoke<void>("delete_model", { id, replacementId: replacementId ?? null }),
  getPreferences: () => invoke<Preferences>("get_preferences"),
  setPreferences: (prefs: Preferences) => invoke<void>("set_preferences", { prefs }),
  webSearchStatus: () =>
    invoke<{ configured: boolean; source: "env" | "keychain" | "database" | null }>("web_search_status"),
  claudeOverview: (cwd: string | null) => invoke<ClaudeOverview>("claude_overview", { cwd }),
  agentPromptPreview: (cwd: string | null, modelRef: string | null, minify: boolean | null) =>
    invoke<AgentPromptPreview>("agent_prompt_preview", { cwd, modelRef, minify }),
  setWebSearchKey: (key: string) => invoke<void>("set_web_search_key", { key }),
  clearWebSearchKey: () => invoke<void>("clear_web_search_key"),
  listNativeVoices: () => invoke<NativeVoice[]>("list_native_voices"),
  speakNative: (text: string, voice: string, rate: string) => invoke<void>("speak_native", { text, voice, rate }),
  stopNative: () => invoke<void>("stop_native"),
  /** Phone dictation. Asks for the microphone when it can be asked. */
  dictationPermission: () => invoke<{ granted: boolean; available: boolean }>("dictation_permission"),
  /** Button down: start listening. Events arrive on `onEvent`. */
  dictationStart: (onEvent: (e: DictationEvent) => void) => {
    const ch = new Channel<DictationEvent>();
    ch.onmessage = onEvent;
    return invoke<void>("dictation_start", { onEvent: ch });
  },
  /** Button up (`cancel` false) or abandon the run (`cancel` true). */
  dictationStop: (cancel: boolean) => invoke<void>("dictation_stop", { cancel }),
  /**
   * Speech from a speech server, streamed to `onAudio` as the server makes it. Resolves once it
   * has all been sent, or after `cancelSpeech(streamId)`. `streamId` names this request.
   */
  synthesizeSpeech: (
    input: {
      providerId: string;
      baseUrl: string;
      model: string;
      voice: string;
      text: string;
      streamId: string;
    },
    onAudio: (e: SpeechEvent) => void,
  ) => {
    const ch = new Channel<SpeechEvent>();
    ch.onmessage = onAudio;
    return invoke<void>("synthesize_speech", { ...input, onAudio: ch });
  },
  /** Drop a `synthesizeSpeech` request's connection to the speech server. */
  cancelSpeech: (streamId: string) => invoke<void>("cancel_speech", { streamId }),
  rewriteForSpeech: (modelRef: string, text: string) => invoke<string>("rewrite_for_speech", { modelRef, text }),
  getSetting: (key: string) => invoke<string | null>("get_setting", { key }),
  setSetting: (key: string, value: string) => invoke<void>("set_setting", { key, value }),

  listConversations: () => invoke<Conversation[]>("list_conversations"),
  createConversation: (modelRef: string | null) => invoke<Conversation>("create_conversation", { modelRef }),
  updateConversation: (
    id: string,
    patch: { title?: string; modelRef?: string; systemPrompt?: string; pinned?: boolean; archived?: boolean },
  ) =>
    invoke<void>("update_conversation", { id, ...patch }),
  deleteConversation: (id: string) => invoke<void>("delete_conversation", { id }),
  listMessages: (conversationId: string) => invoke<Message[]>("list_messages", { conversationId }),
  switchBranch: (conversationId: string, messageId: string) =>
    invoke<void>("switch_branch", { conversationId, messageId }),
  searchMessages: (query: string, limit?: number) => invoke<SearchHit[]>("search_messages", { query, limit }),
  searchCodeSessions: (query: string, limit?: number) => invoke<CodeSearch>("search_code_sessions", { query, limit }),
  /** `parentId`: omitted = continue the visible branch, `""` = new first message, id = branch under it. */
  sendChatMessage: (
    conversationId: string,
    modelRef: string,
    text: string,
    attachmentIds: string[],
    opts: { parentId?: string; reasoningEffort?: string | null },
    onEvent: (e: ChatEvent) => void,
  ) => {
    const ch = new Channel<ChatEvent>();
    ch.onmessage = onEvent;
    return invoke<void>("send_chat_message", {
      conversationId,
      modelRef,
      text,
      attachmentIds,
      parentId: opts.parentId,
      reasoningEffort: opts.reasoningEffort ?? undefined,
      onEvent: ch,
    });
  },
  /** The Grok Bot roster (bots and groups) behind the target picker. */
  gbotRoster: () => invoke<GbotTarget[]>("gbot_roster"),
  /** A conversation whose messages come from a Grok Bot thread instead of a provider. */
  createGbotConversation: (target: string, title?: string) =>
    invoke<Conversation>("create_gbot_conversation", { target, title }),
  /** Send into a Grok Bot conversation and stream what comes back, like `sendChatMessage`. */
  sendGbotMessage: (
    conversationId: string,
    text: string,
    opts: { parentId?: string },
    onEvent: (e: ChatEvent) => void,
  ) => {
    const ch = new Channel<ChatEvent>();
    ch.onmessage = onEvent;
    return invoke<void>("send_gbot_message", {
      conversationId,
      text,
      parentId: opts.parentId,
      onEvent: ch,
    });
  },
  /** Read whatever the Grok Bot thread gained since this node last looked; returns how many messages. */
  gbotRefresh: (conversationId: string) => invoke<number>("gbot_refresh", { conversationId }),
  regenerateReply: (
    conversationId: string,
    modelRef: string,
    userMessageId: string,
    reasoningEffort: string | null,
    onEvent: (e: ChatEvent) => void,
  ) => {
    const ch = new Channel<ChatEvent>();
    ch.onmessage = onEvent;
    return invoke<void>("regenerate_reply", {
      conversationId,
      modelRef,
      userMessageId,
      reasoningEffort: reasoningEffort ?? undefined,
      onEvent: ch,
    });
  },
  cancelChat: (conversationId: string) => invoke<void>("cancel_chat", { conversationId }),

  addAttachmentPath: (path: string) => invoke<Attachment>("add_attachment_path", { path }),
  addAttachmentBytes: (name: string, dataBase64: string) =>
    invoke<Attachment>("add_attachment_bytes", { name, dataBase64 }),
  attachmentThumbnail: (id: string) => invoke<string>("attachment_thumbnail", { id }),
  attachmentImage: (id: string) => invoke<string>("attachment_image", { id }),

  /** Explicitly share one generated file. `cwd` resolves relative paths (the session's folder). */
  createShare: (path: string, cwd: string | null) => invoke<ShareInfo>("create_share", { path, cwd }),
  revokeShare: (token: string) => invoke<void>("revoke_share", { token }),
  /** Phone only: fetch a share through the gateway / owning node for the in-app viewer. */
  shareFetch: (nodeId: string, token: string) =>
    invoke<ShareFetch>("remote_share_fetch", { nodeId, token }),

  listCodeSessions: () => invoke<CodeSession[]>("list_code_sessions"),
  /** With `host`, the session runs on that computer, in its folder `cwd`. */
  createCodeSession: (
    cwd: string,
    modelRef: string | null,
    agent?: AgentId,
    host?: string | null,
    permissionMode?: "default" | "auto" | "always-approve" | null,
  ) =>
    invoke<CodeSession>("create_code_session", {
      cwd,
      modelRef,
      agent: agent ?? null,
      host: host ?? null,
      permissionMode: permissionMode ?? null,
    }),
  /** Claude Code's sessions on this computer, from every account. */
  listClaudeSessions: () => invoke<ClaudeSession[]>("list_claude_sessions"),
  /** Make Code sessions from Claude Code's, continued by `agent` (default: the preferred one). */
  importClaudeSessions: (ids: string[], agent?: AgentId | null) =>
    invoke<CodeSession[]>("import_claude_sessions", { ids, agent: agent ?? null }),
  /** With `host`, the agents installed on that computer. */
  listAgents: (host?: string | null) => invoke<AgentInfo[]>("list_agents", { host: host ?? null }),
  /** Download and configure Google's Antigravity ACP server into Patchbay's data directory. */
  installAntigravityAgent: () => invoke<string>("install_antigravity_agent"),
  /** Clear Antigravity's saved authentication so a session prompts to sign in again. */
  clearAntigravityAuth: () => invoke<void>("clear_antigravity_auth"),
  updateCodeSession: (
    id: string,
    patch: { title?: string; modelRef?: string; pinned?: boolean; activity?: Activity; archived?: boolean },
  ) =>
    invoke<void>("update_code_session", { id, ...patch }),
  deleteCodeSession: (id: string) => invoke<void>("delete_code_session", { id }),
  /** Name the session from its conversation, replacing a title someone typed. Returns the title. */
  codeAutoTitle: (id: string) => invoke<string>("code_auto_title", { id }),
  codeStart: (id: string) => invoke<void>("code_start", { id }),
  codeIsRunning: (id: string) => invoke<boolean>("code_is_running", { id }),
  /** What the session list shows for every Code session: agent running, mid-turn, waiting on you. */
  codeLive: () => invoke<Record<string, CodeLive>>("code_live"),
  codeStop: (id: string) => invoke<void>("code_stop", { id }),
  /**
   * `mentions`: absolute paths of @-mentioned project files. `promptId` names the prompt in the
   * `userPrompt` events it causes. `force` cancels the running turn and sends this next.
   */
  codePrompt: (id: string, text: string, attachmentIds: string[], mentions: string[] = [], promptId?: string, force?: boolean) =>
    invoke<void>("code_prompt", { id, text, attachmentIds, mentions, promptId, force }),
  /** Drop a prompt queued behind the running turn. */
  codeUnqueue: (id: string, promptId: string) => invoke<void>("code_unqueue", { id, promptId }),
  /** Sessions whose active-turn flag is still set: what the relaunch picker offers. */
  resumeCandidates: () => invoke<ResumeCandidate[]>("resume_candidates"),
  /**
   * Apply the relaunch picker's choices: each checked session is re-attached like opening it and
   * gets exactly one fixed continue prompt through the normal send path; each unchecked session
   * only clears its flag. Per-session results, errors included (never silent).
   */
  resumeApply: (checked: string[]) => invoke<ResumeResult[]>("resume_apply", { checked }),
  /** The wait dialog's "Quit now" (and its auto-quit when the list empties): do the pending quit. */
  quitProceed: () => invoke<void>("quit_proceed"),
  /** The wait dialog's "Keep Patchbay open": drop the pending quit; no flag is touched. */
  quitCancel: () => invoke<void>("quit_cancel"),
  /** The wait dialog's live state: a quit pending + the backend's own working-session list. */
  quitWaitStatus: () =>
    invoke<{ showing: boolean; active: { id: string; title: string; waiting: boolean }[] }>("quit_wait_status"),
  /** Cancel the running turn and send this queued prompt next. */
  codeSendNow: (id: string, promptId: string) => invoke<void>("code_send_now", { id, promptId }),
  getCodeTranscript: (id: string) => invoke<string | null>("get_code_transcript", { id }),
  saveCodeTranscript: (id: string, json: string) => invoke<void>("save_code_transcript", { id, json }),
  /** With `sessionId`, lists files on the node hosting that session. */
  listProjectFiles: (cwd: string, sessionId?: string) => invoke<string[]>("list_project_files", { cwd, sessionId }),
  /** The slash commands a session's agent advertises, asked of its host (the phone has no events to learn them from). */
  listSessionCommands: (sessionId: string) => invoke<AcpCommand[]>("list_session_commands", { sessionId }),
  /** A picture the reply linked, read on the computer that holds the session. A data URL. */
  codeSessionImage: (id: string, path: string) => invoke<string>("code_session_image", { id, path }),

  listMcpServers: () => invoke<McpServer[]>("list_mcp_servers"),
  saveMcpServer: (input: { id?: string; name: string; enabled: boolean; config: McpConfig }) =>
    invoke<McpServer>("save_mcp_server", { input }),
  deleteMcpServer: (id: string) => invoke<void>("delete_mcp_server", { id }),
  /** Grok Bot's status row: whether `gbot` runs here and what `gbot doctor` says. */
  gbotStatus: () => invoke<GbotStatus>("gbot_status"),
  /** Install the managed grok-bot-cli copy and save/refresh the "Grok Bot" MCP server. */
  gbotSetupMcp: () => invoke<McpServer>("gbot_setup_mcp"),
  listPermissionRules: () => invoke<PermissionRule[]>("list_permission_rules"),
  addPermissionRule: (cwd: string, toolKind: string, pattern: string) =>
    invoke<PermissionRule>("add_permission_rule", { cwd, toolKind, pattern }),
  deletePermissionRule: (id: string) => invoke<void>("delete_permission_rule", { id }),

  listSidebarLayout: () => invoke<SidebarEntry[]>("list_sidebar_layout"),
  applySidebarLayout: (put: SidebarEntry[], remove: string[]) => invoke<void>("apply_sidebar_layout", { put, remove }),

  listRoles: () => invoke<TeamRole[]>("list_roles"),
  saveRole: (input: TeamRoleInput) => invoke<TeamRole>("save_role", { input }),
  deleteRole: (id: string) => invoke<void>("delete_role", { id }),
  saveTemplate: (input: TeamTemplateInput) => invoke<TeamTemplate>("save_template", { input }),
  deleteTemplate: (id: string) => invoke<void>("delete_template", { id }),
  /** Role and team information by session id, for sessions on live teams. */
  teamSessionRoles: () => invoke<Record<string, SessionRole>>("team_session_roles"),
  listTeamTemplates: () => invoke<TeamTemplate[]>("list_team_templates"),
  listTeams: () => invoke<Team[]>("list_teams"),
  createTeam: (input: NewTeam) => invoke<Team>("create_team", { input }),
  teamDetail: (teamId: string) => invoke<TeamDetail>("team_detail", { teamId }),
  teamBoard: (teamId: string) => invoke<TeamBoard>("team_board", { teamId }),
  teamDecisionAnswer: (teamId: string, decisionId: string, answer: string) =>
    invoke<TeamDecision>("team_decision_answer", { teamId, decisionId, answer }),
  teamAttach: (teamId: string, sessionId: string, seat: string) => invoke<unknown>("team_attach", { teamId, sessionId, seat }),
  teamDetach: (teamId: string, sessionId: string) => invoke<void>("team_detach", { teamId, sessionId }),
  teamRestartMember: (teamId: string, sessionId: string) => invoke<TeamMember>("team_restart_member", { teamId, sessionId }),
  teamArchive: (teamId: string) => invoke<void>("team_archive", { teamId }),

  /** The roles as a picker needs them: the one list a phone can read. */
  listRoleChoices: () => invoke<RoleChoice[]>("list_library_roles"),
  listLibraryRoles: () => invoke<LibraryRole[]>("list_library_roles"),
  saveLibraryRole: (input: { id?: string; name: string; prompt: string; takeover: boolean; agent: AgentId | null; modelRef: string | null }) =>
    invoke<LibraryRole>("save_library_role", { ...input, id: input.id ?? null }),
  deleteLibraryRole: (id: string) => invoke<void>("delete_library_role", { id }),
  /** Label a new session with `roleId` and send the role's text as its first message. */
  applySessionRole: (id: string, roleId: string, takesOver?: string | null) =>
    invoke<void>("apply_session_role", { id, roleId, takesOver: takesOver ?? null }),
  /** Change only the session's role label (null clears it). Sends nothing. */
  setSessionRole: (id: string, roleId: string | null) => invoke<void>("set_session_role", { id, roleId }),
  /** A new session from the role's CURRENT text; archives this one. Returns the new session. */
  restartSessionWithRole: (sessionId: string, summary?: string | null) =>
    invoke<CodeSession>("restart_session_with_role", { sessionId, summary: summary ?? null }),
  listPrompts: () => invoke<Prompt[]>("list_prompts"),
  savePrompt: (input: { id?: string; name: string; content: string }) => invoke<Prompt>("save_prompt", input),
  deletePrompt: (id: string) => invoke<void>("delete_prompt", { id }),

  usageReport: (days: number) => invoke<UsageReport>("usage_report", { days }),
  quickSubmit: (text: string) => invoke<void>("quick_submit", { text }),
  quickDismiss: () => invoke<void>("quick_dismiss"),
  codeCancel: (id: string) => invoke<void>("code_cancel", { id }),
  /** Stop one running tool call; the turn goes on. */
  codeCancelTool: (id: string, toolCallId: string) => invoke<void>("code_cancel_tool", { id, toolCallId }),
  /** Stop one background job (`AcpToolCall.shell.id`). */
  codeKillShell: (id: string, shellId: string) => invoke<void>("code_kill_shell", { id, shellId }),
  codeSetModel: (id: string, modelId: string) => invoke<void>("code_set_model", { id, modelId }),
  codeSetMode: (id: string, modeId: string) => invoke<void>("code_set_mode", { id, modeId }),
  codeSetPermissionMode: (id: string, mode: "default" | "auto" | "always-approve") =>
    invoke<void>("code_set_permission_mode", { id, mode }),
  codeSetAgent: (id: string, agent: AgentId, modelRef: string | null) =>
    invoke<void>("code_set_agent", { id, agent, modelRef }),
  codeSetConfigOption: (id: string, configId: string, value: string) =>
    invoke<void>("code_set_config_option", { id, configId, value }),
  /** Trust the folder Cursor refused, then start the session. */
  codeTrustFolder: (id: string, folder: string) => invoke<void>("code_trust_folder", { id, folder }),
  /** Sign the agent in; resolves once its session is up. A browser sign-in can take minutes. */
  codeAuthenticate: (id: string, methodId: string, apiKey?: string) =>
    invoke<void>("code_authenticate", { id, methodId, apiKey: apiKey ?? null }),
  codeRewind: (id: string, ordinal: number, preview: string, revertFiles: boolean) =>
    invoke<void>("code_rewind", { id, ordinal, preview, revertFiles }),
  /** A new session with this one's conversation before the `ordinal`-th prompt, or all of it with null. */
  codeFork: (id: string, ordinal: number | null, preview: string) =>
    invoke<CodeSession>("code_fork", { id, ordinal, preview }),
  codeUsage: (id: string) => invoke<UsageView>("code_usage", { id }),
  planAccounts: () => invoke<PlanAccount[]>("plan_accounts"),
  cursorPlanLimits: () => invoke<CursorPlanLimits | null>("cursor_plan_limits"),
  /** Keep the Cursor plan poller awake while the blade is open. */
  cursorPlanWatching: (open: boolean) => invoke<void>("cursor_plan_watching", { open }),
  antigravityPlanLimits: () => invoke<AntigravityPlanLimits | null>("antigravity_plan_limits"),
  /** Keep the Antigravity plan poller awake while the blade is open. */
  antigravityPlanWatching: (open: boolean) => invoke<void>("antigravity_plan_watching", { open }),
  /** Claude, Cursor, or Antigravity plan for this Code session; null when none apply. */
  sessionPlanUsage: (id: string) => invoke<SessionPlanUsage | null>("session_plan_usage", { id }),
  pipePressure: () => invoke<PipePressure>("pipe_pressure"),
  wireLogStatus: () => invoke<WireLogStatus>("wire_log_status"),
  /** Turn the wire log on (for 30 minutes) or off. */
  wireLogSet: (on: boolean) => invoke<WireLogStatus>("wire_log_set", { on }),
  /** Recorded frames, oldest first; `last`: only the newest that many. */
  wireLogFrames: (session?: string, last?: number) =>
    invoke<WireFrame[]>("wire_log_frames", { session: session ?? null, last: last ?? null }),
  wireLogClear: () => invoke<WireLogStatus>("wire_log_clear"),
  /** Write the log to a file; resolves to its path. */
  wireLogSave: () => invoke<string>("wire_log_save"),
  /** `sessionId` must own the request: the host refuses an answer that names another session or none. */
  codePermissionRespond: (requestId: string, optionId: string | null, sessionId: string) =>
    invoke<void>("code_permission_respond", { requestId, optionId, id: sessionId }),
  codeQuestionRespond: (requestId: string, answers: AgentQuestionAnswer[], sessionId: string) =>
    invoke<void>("code_question_respond", { requestId, answers, id: sessionId }),
  /**
   * `catchUp`: also the events since the session's last finished turn, which the saved transcript
   * does not hold yet. For a window opening a session that kept running without it. `history`:
   * this window reads a Patchbay-agent session's turns from the host's session file (the answer's
   * `history`, then `codeHistory` for older pages).
   */
  codeAttach: (id: string, catchUp?: boolean, history?: boolean) =>
    invoke<CodeAttach>("code_attach", { id, catchUp, history }),
  /** The page of stored history before the one starting at `before`; null when there is none to read. */
  codeHistory: (id: string, before: number, prompts?: number) =>
    invoke<CodeHistoryPage | null>("code_history", { id, before, prompts }),
  /**
   * Catch up on events this window missed (see `code_resume` in lib.rs): from `point`, or a fresh
   * snapshot with the status of the tool calls in `running`.
   */
  codeResume: (id: string, point: EventPoint | null, running: string[]) =>
    invoke<CodeResume>("code_resume", { id, point, running }),
  /** Move a session to `target` into folder `cwd` there; resolves to a note for the user, if any. */
  codeMove: (id: string, target: string, cwd: string) => invoke<string | null>("code_move", { id, target, cwd }),
  codeTakeOver: (id: string, cwd: string) => invoke<string | null>("code_take_over", { id, cwd }),

  browserAccessStatus: () => invoke<BrowserAccessStatus>("browser_access_status"),
  scheduledTasks: () => invoke<ScheduledSnapshot>("scheduled_tasks"),
  scheduledTaskPreview: (draft: ScheduledTaskDraft) => invoke<ScheduledPreview>("scheduled_task_preview", { draft }),
  scheduledTaskSave: (id: string | null, draft: ScheduledTaskDraft, digest: string) =>
    invoke<string>("scheduled_task_save", { id, draft, digest }),
  scheduledTaskSetEnabled: (id: string, enabled: boolean) => invoke<void>("scheduled_task_set_enabled", { id, enabled }),
  scheduledTaskDelete: (id: string) => invoke<void>("scheduled_task_delete", { id }),
  scheduledRunNow: (id: string, digest: string) => invoke<string>("scheduled_run_now", { id, digest }),
  scheduledTakeOver: (runId: string) => invoke<string | null>("scheduled_take_over", { runId }),
  browserAccessSet: (cfg: { enabled?: boolean; listen?: string }) => invoke<BrowserAccessStatus>("browser_access_set", cfg),
  /** `url`: the address to pair on, one of the status's `urls`. */
  browserPairStart: (url: string) => invoke<BrowserAccessStatus>("browser_pair_start", { url }),
  browserPairCancel: () => invoke<BrowserAccessStatus>("browser_pair_cancel"),
  browserPairFinish: (name: string) => invoke<BrowserAccessStatus>("browser_pair_finish", { name }),
  browserDeviceRemove: (id: string) => invoke<BrowserAccessStatus>("browser_device_remove", { id }),
  browserRotateAll: () => invoke<BrowserAccessStatus>("browser_rotate_all"),

  meshStatus: () => invoke<MeshStatus>("mesh_status"),
  meshCreate: (passphrase: string, name: string) => invoke<void>("mesh_create", { passphrase, name }),
  meshJoin: (url: string, passphrase: string, name: string) => invoke<void>("mesh_join", { url, passphrase, name }),
  meshCancelJoin: () => invoke<void>("mesh_cancel_join"),
  meshApprove: (nodeId: string) => invoke<void>("mesh_approve", { nodeId }),
  meshReject: (nodeId: string) => invoke<void>("mesh_reject", { nodeId }),
  meshRemove: (nodeId: string) => invoke<void>("mesh_remove", { nodeId }),
  meshLeave: () => invoke<void>("mesh_leave"),
  meshSetConfig: (cfg: { name?: string; listen?: string; advertise?: string[] }) => invoke<void>("mesh_set_config", cfg),
  meshSetPassphrase: (passphrase: string) => invoke<void>("mesh_set_passphrase", { passphrase }),
  meshAddAddress: (url: string) => invoke<void>("mesh_add_address", { url }),
  meshChatStreams: () => invoke<RemoteStream[]>("mesh_chat_streams"),

  /** With `sessionId`, the shell runs on the computer hosting that session. */
  /** With `authMethod`, the terminal runs the session's agent's sign-in command for that method. */
  /** With `loginProvider` (and no session), it runs that provider's sign-in command on this computer. */
  termOpen: (
    id: string,
    cwd: string,
    cols: number,
    rows: number,
    onEvent: (e: TermEvent) => void,
    sessionId?: string,
    authMethod?: string,
    loginProvider?: string,
  ) => {
    const ch = new Channel<TermEvent>();
    ch.onmessage = onEvent;
    return invoke<void>("term_open", {
      id,
      cwd,
      cols,
      rows,
      onEvent: ch,
      sessionId,
      authMethod: authMethod ?? null,
      loginProvider: loginProvider ?? null,
    });
  },
  termWrite: (id: string, data: string) => invoke<void>("term_write", { id, data }),
  termResize: (id: string, cols: number, rows: number) => invoke<void>("term_resize", { id, cols, rows }),
  termClose: (id: string) => invoke<void>("term_close", { id }),

  /** Open an additional desktop window of the app. */
  newWindow: () => (opensWindows() ? invoke<void>("new_window").catch(() => {}) : Promise.resolve()),
  takePendingDeepLink: () => (isDesktopApp() ? invoke<string | null>("take_pending_deep_link") : Promise.resolve(null)),

  writeTextFile: (path: string, contents: string) => invoke<void>("write_text_file", { path, contents }),
  /** Native app only: whether a path from a transcript exists here (relative ones under `cwd`). */
  localPathExists: (path: string, cwd: string | null) => invoke<boolean>("local_path_exists", { path, cwd }),
  /** Native app only: open that path in the OS's default app, or reveal it if it would run. */
  openLocalPath: (path: string, cwd: string | null) => invoke<"opened" | "copied">("open_local_path", { path, cwd }),
  /** Native app only: show that path in the file manager, or copy it when the folder is not safe to show. */
  revealLocalPath: (path: string, cwd: string | null = null) => invoke<"opened" | "copied">("reveal_local_path", { path, cwd }),
  /** Native app only: a newer release it can install itself, or null. */
  /** Native app only: false when this install updates through a package manager. */
  updateSupported: () => invoke<boolean>("update_supported"),
  updateCheck: () => invoke<UpdateInfo | null>("update_check"),
  /** Native app only: install what `updateCheck` found and restart. */
  updateInstall: () => invoke<void>("update_install"),
  /** Folders under `path` (default: home) on this computer, for choosing one without a native dialog. */
  /** With `host`, the folders on that computer. */
  listDirs: (path: string | null, host?: string | null) => invoke<DirListing>("list_dirs", { path, host: host ?? null }),
  /** The Patchbay version and OS of this computer, or with `host` of that one. */
  hostInfo: (host?: string | null) => invoke<HostInfo | null>("host_info", { host: host ?? null }),
  /** With `host`, what that computer offers. */
  newSessionOptions: (host?: string | null) => invoke<NewSessionOptions>("new_session_options", { host: host ?? null }),
};

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return JSON.stringify(e);
}
