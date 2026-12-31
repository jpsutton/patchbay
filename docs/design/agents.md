# Pluggable coding agents

Status: first version on `feat/agent-backends`. This note records how the Code tab drives more than one coding agent, what each agent supports, and what is still open.

## Goal

A Code session runs one coding agent. Patchbay's own agent is built in and is the default (see `harness.md`). A session can instead run an agent the user already has installed and signed in to:

| Agent | id | Launch | Sign-in |
|---|---|---|---|
| Patchbay | `patchbay` | in process, over an in-memory ACP pipe (`code/native.rs`) | Patchbay's providers |
| Grok Build | `grok` | `grok agent --no-leader [-m pb-<model>] stdio`, from `PATH` or the Settings path | Patchbay's providers (rendered `config.toml`) |
| Claude Code | `claude-code` | `claude-agent-acp`, or `npx -y @agentclientprotocol/claude-agent-acp@<pinned>` | the user's Claude Code login, or its terminal sign-in from the Code tab |
| OpenCode | `opencode` | `opencode acp` | `opencode auth login` and its own config |
| Cursor CLI | `cursor` | `cursor-agent acp` | `cursor-agent login` |
| Kilo Code | `kilo` | `kilo acp` (npm `@kilocode/cli`) | `kilo auth login` and its own config |
| Codex | `codex` | `codex-acp`, or `npx -y @agentclientprotocol/codex-acp@<pinned>` | `codex login`, or `OPENAI_API_KEY` / `CODEX_API_KEY` |
| Antigravity | `antigravity` | `agy_acp_server [--uid=]` (Google's archive from the ACP registry; path set in Settings) | `auth.type` in `~/.gemini/antigravity-acp/settings.json` |

All eight speak ACP (over stdio, or in memory for Patchbay's own), so one client (`code/acp.rs`) drives them all. Gemini CLI was removed: Google retired it in June 2026 in favor of Antigravity. Per-agent differences live in `code/agents.rs`. The UI branches on what the agent advertises, never on which agent it is. The one exception is model handling, below.

## Shape

- `code/agents.rs`
  - `AgentKind`: the ids above, labels, install and sign-in hints.
  - `resolve()`: finds the executable. It checks the Settings override first, then PATH, then the user bin directories that a desktop launch can leave out of PATH (`~/.local/bin`, `~/.npm-global/bin`, `~/.bun/bin`, `~/.opencode/bin` and others). Last comes `npx` for Claude Code and Codex (`AgentKind::npx_package`).
  - `prepare()`: builds a `Launch` with the program, arguments, environment, `Extensions`, session `_meta`, the model to reselect, and the sign-in hint. The Grok-only steps moved here from `CodeManager::start` and `acp::run`: `GROK_HOME`, `config.toml`, telemetry env and the `-m pb-…` model key.
  - `detect_all()`: backs Settings → Coding agents. It runs `--version` on each agent it finds, but never through npx, which would download the adapter.
- `code/acp.rs`
  - Launches whatever `Launch` says.
  - Sends the `x.ai/statusLine` client capability only when `Extensions.status_line` is set.
  - Refuses `Rewind` unless `Extensions.rewind` is set.
  - Normalizes session config (next section).
  - Folds standard ACP usage (`usage_update`, `PromptResponse.usage`) into the same `Usage` event as Grok's status line.
  - Handles ACP `auth_required` (-32000) with a sign-in flow (see "Sign-in" below).
- DB: `code_sessions.agent` (default `grok` for rows made before the built-in agent; new sessions use the `defaultAgent` preference, `patchbay` by default) and `code_sessions.agent_model`. ACP session ids only mean something to the agent that made them, so switching agents starts a new ACP session (next section).
- Preferences: `defaultAgent` and `agentPaths` (id -> executable). Changing `agentPaths` restarts idle sessions, like the other agent settings.

## Quiet turns

An agent can hold `session/prompt` open with nothing more to say; opencode did when its free-tier
model hit a usage limit mid-turn, and the turn then looked busy for hours. The host counts every event a
session's agent sends as activity (`code::stall`). Every 30 s it checks busy sessions that aren't
waiting on a person (permission, question, sign-in); one quiet for `stallNoticeMinutes` (default
10, 0 = off; per computer, since the host runs the check) gets one `stalled` event: an info line in
the transcript, a warn light in the sidebar and "Gone quiet" in the phone's list, and `stalled` from
`list_agent_sessions`. A window that opens the session meanwhile gets it replayed. The agent's next
event, or the turn ending, clears it. Nothing is cancelled: a long command looks the same.

For opencode sessions the notice also says what opencode's own database shows
(`code::opencode_state`, read-only from `opencode.db`):

- **Turns Patchbay can't see.** When a background shell or a subagent finishes after a turn ended,
  opencode starts a new turn by itself. None of it reaches Patchbay over ACP: not its text, not its
  tool calls, not its permission requests. Patchbay launches opencode with `"*": "ask"`, so any tool
  call in such a turn waits for an answer nobody is asked for, and prompts Patchbay sends queue in
  opencode's `session_inbox` behind it. The notice names such a turn, the call it is on, and how many
  messages wait. Reproduced 2026-11-08 (pb-20261107-25): a self-woken reply of 600 lines never
  appeared in Patchbay's transcript while the readout reported it and the one queued message.
- **The newest error of the turn**, from the session or one of its subagents (a free-tier limit,
  a 429), best-effort.

opencode's schema is not a stable API. When the tables or columns the first part needs aren't
there, the notice says Patchbay can't read opencode's state; it never reports "nothing waiting" from
a read that failed. `session_v2.time_suspended` is not used: opencode stamps it whenever a background
shell wakes a turn, so it says nothing about limits.

## Messaging between Code sessions

Each running session receives a Patchbay-owned MCP server through ACP's `mcpServers` field. Its
`list_agent_sessions` tool discovers unarchived sessions by title and host, with `activity`
(`running`, `waiting`, `stalled`, `idle`, `stopped`) and `lastActivityAt` for sessions on the
caller's own computer (null for other hosts); `send_agent_message`
addresses one session by id. The MCP child uses a short-lived request to a loopback listener owned
by the Patchbay process. A per-session random token and the source session id accompany that
request; Patchbay checks that the source session is hosted on the sending member.

Each list row also includes `usageLimit` for local and remote sessions, including stopped agents.
It is null when no current limit is known. A known limit includes `until` (Unix milliseconds) and
`untilLocal` (ISO 8601 with the caller's local UTC offset). Both times are null when the host
reports a limit without a reset time. The desktop and phone show the reset in the viewer's local
time and give waiting questions and approvals priority.

The host routes a message to the target session's current host through the mesh. The receiving
host starts an idle agent and sends the message as an attributed prompt. A busy agent takes it like a
user's mid-turn message: steered into the running turn when the agent supports steering, else
queued for its next turn. The recipient can reply by
calling `send_agent_message` with the sender's session id. Members share the mesh's existing trust
boundary, so every admitted member can send messages to every unarchived session.

The messaging MCP is assembled after ACP `initialize`, with `PATCHBAY_MESSAGE_STEERING` set from
whether that agent steers (ACP `_meta.steering.supported` or Grok interject). Steering agents keep
only the tools above; peer mail joins the running turn as usual. Agents that cannot steer also
get `list_queued_agent_messages` and `accept_queued_agent_message`: the tool descriptions tell them
to accept a waiting peer message as a mid-turn tool result so it does not wait for turn end (and is
removed from the next-turn queue). User-queued composer prompts are not listed.

To stop overnight ping-pong, the bridge rate-limits each session (20 / 10 minutes) and each
source→target pair (25 / hour). The receiving host collapses an identical body from the same
source within 10 minutes as `delivery: "duplicate"` without re-prompting. Tool results and the
injected prompt say that `sent` / `steered` / `queued` / `held` / `duplicate` all mean accepted — agents
must not resend because delivery was queued or held.

### Messages to a session at its usage limit

A message to a session whose limit resets within 7 days is held on the session's host and answered with
`delivery: "held"`, `heldUntil` (Unix milliseconds) and `heldUntilLocal`; no agent is started for it. The
code is `usage_reset.rs` (what happens) and `held.rs` (the `held_messages` table and the start slots). People's
own prompts are refused as before, and stay in the composer. With no known reset, or one further away, a
message is treated as if holding did not exist.

- **Release.** Every 30 s `reset_tick` asks `session_limit` again, counting a reset less than a minute old as
  not yet reset, so a reset that moves needs no bookkeeping. It starts at most one session per plan account
  a minute (per agent type without an account); the first start of a new queue comes 0-59 s later, by node
  id. The same slots pace "Continue after reset", whose prompt goes before the messages of its session. A
  session's messages go oldest first, one turn each, and only while it is idle and not in a scheduled run.
- **Authority.** A row holds ids, the text and times. A release runs `check_delivery` and
  `start_and_prompt`, the same as a message sent now, and also requires the sender's computer to still be a
  mesh member. The agent starts under the approval mode saved at that moment.
- **Once.** A row goes `held -> delivering -> delivered`, or ends `dropped` or `cancelled`; its id is the
  prompt id. The agent loop emits `userPrompt` before it sends the prompt, and that event marks the row
  `delivered`. At startup `delivering` goes back to `held`: it was never sent. The text is cleared when a
  row ends, and the row is deleted 7 days later.
- **Limits.** 20 waiting messages per session and 5 per sender in it; an identical one is a `duplicate`. A
  message expires 24 h after the reset it was accepted for. A release that fails is tried again after 1, 5,
  15 and 30 minutes, then dropped.
- **Hitting the limit again.** When a turn ends on a usage limit (the provider's or Patchbay's own stop)
  before any tool call, its messages are held again, 3 times at most, unless the session continues by
  itself. Each sender gets one `turn_failure_notice` for the turn: it names the messages held (the reset is
  in `rewakeAt`), those nothing followed in the turn, and those that were read.
- **Dropping.** Archiving, deleting or moving the session, expiry and a failed release drop the messages,
  and each sender gets one notice naming its message ids. An archive from another computer sends
  `archiving: true` with `code.stop`; what it misses, the next tick finds. A plain stop keeps the messages.
  Patchbay's own notices are held like any message, but nobody is told when one is dropped.
- **Cancelling.** `cancel_held_agent_message` (`targetSessionId`, `messageId`) withdraws a message until its
  release begins. The host (`code.held_cancel`) compares the row with the calling computer as the mesh
  authenticated it, and with the session that computer names.

### Sending a file

`send_file` (`targetSessionId`, `path`, optional `note`) moves one file to another session's computer
with no tool installed on either host and no direct route between them. The agent calls it once;
Patchbay does the rest, so the model never drives the chunking and a long transfer cannot hit a
tool-call timeout. The code is `src-tauri/src/file_transfer.rs`.

- **Offer.** The bridge confines `path` to the sender's folder (as `share_artifact` does), hashes the file
  and registers an offer: a random token, the file, the target host's node id, a one-hour expiry. It sends
  `code.file_offer` to the target host (an ordinary mesh RPC, so it follows a relay circuit when the two
  nodes cannot reach each other) and returns as soon as that host accepts.
- **Pull.** The target host checks the offer the way an agent message is checked (the source session
  belongs to the sending member, the target is local, unarchived and not moving), reserves a file in
  `<target folder>/.patchbay/inbox/` (with a `.gitignore`; a taken name gets `-1`, `-2`; nothing is
  overwritten) and pulls 4 MiB chunks with `code.file_chunk`. The source serves a chunk only to the node the
  offer names. The host checks size and SHA-256 and deletes the partial file on any failure. Then it sends
  `code.file_done` so the source forgets the offer.
- **Notice.** On success the target agent gets an attributed message naming the saved path. On failure the
  sending agent gets a message from the target session. Each transfer also counts against the send budgets.
- **Limits.** One regular file, at most 1 GiB. The name is reduced to `A-Z a-z 0-9 . - _`.

### Renaming its own session

`rename_agent_session` (`title`) gives the calling session a new title. There is no session id argument: the
bridge takes the session from the caller's token, on the computer that hosts it.
- **Typed titles stay.** A title stored as typed is refused, in the same database statement as the write, so a
  person's rename at that moment wins. That covers every title Patchbay stores as typed: a person's, a role's
  (`Role: project - date`), a scheduled run's, a fork's, a dispatched team worker's, an imported Claude Code
  session's, and one passed to `create_agent_session`.
- **The new title is automatic.** A person can rename it and Auto-retitle still works. Patchbay's own title call
  after the first and third turns skips the session, as it does for an agent that names its sessions, also when
  the call was already running: its check and write, and the rename's write and flag, each hold one lock. The flag
  is in memory on the computer that runs the session, so it is lost when the app restarts or the session moves to
  another computer. A title that the agent program itself reports (`session_info_update`) still
  replaces it, like any other automatic title.
- **Cleaning.** The characters `roles::blank_in_title` lists become spaces: control characters, line and paragraph
  separators, zero-width, text-direction and tag characters, fillers that show as a blank, and variation selectors
  (an emoji that uses one may show in its plain form). Then forged tags are defanged and the title is cut after 80
  characters. A title with nothing left is refused.
- **Callers.** As for archiving: an unattended scheduled run and an active team member are refused, and each
  rename uses the caller's message budget. Phone and mesh callers have no such tool.

### Archiving sessions

`archive_agent_session` and `unarchive_agent_session` (`ids`, up to 50; `dry_run`, default `true`) let an
agent clear sessions off the list. A dry run reports and changes nothing; only an explicit
`dry_run: false` acts. Each id gets its own result (`archived` / `would_archive` / `unarchived` /
`would_unarchive`, or `skipped` with a reason); nothing is dropped silently. The change is the one the UI and
the auto-archive sweep use (`archive_code_session`), so archiving stops the agent first.
- **Who.** Any session on this node, the same reach as `patchbay-sessions.sh` (desk decision, David: an
  agent may archive sessions it did not create). Never the caller itself. Unknown ids are skipped
  ("unknown session"). There is no approved-id list and no force flag.
- **Archive refuses** pinned sessions, ones mid-turn or waiting on an answer or being moved, ones with an open
  scheduled run, and ones hosted
  on another computer (their turn state is unknown: fail closed). Unarchive is refused for a successor
  lineage already at its limit of unarchived desks.
- **Callers.** Only the agent bridge reaches these tools, so a caller is always a running agent session; a
  scheduled unattended run and an active team member are refused. Each applied change is logged with the caller. Phone and mesh callers have no such tool.

### Creating a session

`create_agent_session` (`cwd`, `prompt`, optional `title`, `agent`, `model`) lets an agent start a
new Code session on its own computer. It creates the session, starts its agent and sends `prompt`
through `code_prompt_local`, so plan limits apply, as an `agent:` message with a footer naming the
creator so the new session can reply with `send_agent_message`. The result carries the new session
id. `code_sessions.created_by` records the creator; the session info dialog shows it.
`model` is a model id, bare or `pb-<id>`; an unknown or ambiguous id is refused. It applies only to the
`patchbay` and `grok` agents (the others take their model from Settings) and is refused for any other
agent. `agent` defaults to the creator's, so a creator on another agent that passes `model` must also
pass `agent`.

Security model: any running session may create, with no approval step; the creator's tool call and
the new session's first message are the visible notice. The new session gets the creator's
permission mode, agent and model unless `agent` or `model` are passed.
- **Folder.** `cwd` is canonicalized and must be the creator's folder or inside it (auto mode trusts
  edits inside a session's own folder, so a wider folder would widen that trust). The creation is local only.
- **Agent.** A different agent is refused when it can act without asking whatever the mode (its
  `ApprovalSetup` gaps: Cursor, Claude Code, Codex, ...), unless the creator is in always-approve.
- **Mode ceiling.** Lowering a creator's mode lowers the modes of the sessions it created, and theirs
  in turn; raising it leaves them as they are.
- **Limits.** At most 5 LIVE sessions per creator: a child counts while it is not archived and its
  agent is running; an archived, deleted or stopped one frees its slot, a restarted one counts again,
  and team-dispatched workers never count. Checked under a per-creator lock so
  parallel calls can't pass it together.
- **Successor.** `purpose: "successor"` (a desk making its own replacement) is outside that cap, so a desk
  with five live workers can still create one. Succession can go on hop after hop, bounded per LINEAGE
  (the first desk and every successor descended from it, recorded as `code_sessions.lineage` = the root
  desk's id): at most 2 UNARCHIVED desks at once, running or not, the root included. A successor can name
  its own only after a person archives the earlier desk, and restoring a member that would make 3 is
  refused: "Archive '<title>' first: a desk can have only one successor running alongside it." The count
  and the write sit under one lock keyed by the lineage root; a deleted row counts as archived. Nothing
  stops the OLD desk from creating (protocol only). Depth counts only non-successor hops up the
  `created_by` chain, so a desk and all its successors stay at depth 0 and their ordinary children are
  depth 1 as usual; only a session at effective depth 0 may name a successor ("only a desk started by a
  person can name a successor").
  A creator that was deleted leaves its children's `created_by` dangling: an ordinary child of a deleted
  creator can't create ("its creator no longer exists, so its depth can't be checked"; the creator might
  have been at depth 1), while a successor whose predecessor was deleted still can (the predecessor was
  depth 0, since only depth 0 names a successor). `created_by` is the immediate predecessor (audit); the permission mode
  ceiling flows down `created_by` as for any child; when a failed create's leftover can't be
  deleted, its `created_by` is pointed at a never-existing `cleared:<id>` (not NULL, which would read as a
  root): it stops counting toward its creator's cap and its lineage's, and can't create (fails closed like a
  deleted creator). A team restart's replacement inherits the old session's `created_by`, successor purpose
  and lineage (a root hands its own id on as the lineage), so it keeps its depth and its place. Limit: a
  restart isn't serialised with the lineage lock (its own rollback restores the old session under it), so a
  restore of the old desk racing the restart can briefly leave a third unarchived desk; archive the extra one. Waking a stopped successor is not capped. Stored as
  `code_sessions.created_purpose` (NULL = ordinary) and `lineage`, not mesh-synced, like `created_by`.
  Any other `purpose` value is refused.
  Limit: the rule is enforced on the creator's own node (create and local restore). An archive or restore
  made on another computer arrives by mesh sync, which neither checks the lineage count nor stops the
  agent first (the same holds for the 5-child cap), so there a lineage can hold a third unarchived desk;
  archive the extra one.
  A session created by an agent that was itself created by an
  agent cannot create, so chains stop at depth 2.
If the new session's agent fails to start or the brief can't be sent, the half-made session is deleted so
it does not use up the cap; if the delete itself fails it is logged and the session stops counting.
`created_by` is not mesh-synced, so depth and the cap are judged on the computer that hosts the creator.

## Models, modes and config options

Agents report these three ways:

- Legacy `models` / `modes` on `session/new` and `session/load`. Grok and Cursor do this.
- `configOptions` only, with `category: model | mode | thought_level`. OpenCode and Kilo do this. Kilo lists about 330 models.
- Both. Claude's adapter sends legacy `modes` plus a `model` config option.

`SessionConfig` in `acp.rs` derives `models` / `modes` from the `model` and `mode` config options when present, so the UI keeps one model picker and one mode switch. It flattens option groups. It remembers which option ids carry model and mode, so `SetModel` / `SetMode` go through `session/set_config_option` for those agents and through `session/set_model` / `set_mode` for the others. The remaining options (reasoning effort and the like) reach the UI as `configOptions` and render as extra chips in the composer footer. Each `config_option_update`, and each `set_config_option` response, sends a `config` event with the full new state.

Models are the one place where agent identity shows in the logic. Patchbay's agent and Grok run on Patchbay's models (`pb-<model id>`, with pricing, vision and context window from Settings). The other agents bring their own model ids. For those, the chosen model is saved in `agent_model` and reselected after `session/new` or `session/load` when the agent comes back on a different one. `AgentKind::uses_patchbay_models` gates this.

### Grok Build on a Grok login

Grok Build runs on Patchbay's models, and a provider can use a Grok login (`harness.md`). Grok attaches no session credential to a custom model's provider (checked on `grok` 1.0.60: a proxy-backed `[model_providers]` entry with no key answers 401 "no auth context"), so the login's access token goes to the child in the same way a stored key does: `PATCHBAY_KEY_<hash>` (named from the provider's id, auth mode and base URL) in its environment, named by `env_key` in the generated `config.toml`. The token is read at launch, after `code_start_local` has refreshed it (`grok_auth::credentials`; the launch itself is not async), so it is good for what is left of its lifetime, about six hours. A session that outlives it gets 401s from the proxy until the agent restarts (open the session again or restart it). Providers on API keys are unaffected.

The seat's weekly usage works for Grok Build sessions as it does for Patchbay's agent (`plan_account`): a report is requested after Grok's status updates and finished turns and while a turn runs, and "Stop at plan limit" applies.

## Switching agents mid-session

The composer's agent picker works at any point in a session, on the desktop and on the phone. It lists the agents installed on the computer that runs the session: `list_agents` takes a `host`, and asks that computer through `code.new_options`. While the agent is mid-turn, the switch is refused.

Before the first message, a switch only changes `agent`. After it, the new agent can't load the old agent's session, so `code_set_agent_local` hands over the conversation as text:

- `handoff::fold_for_switch` moves the saved transcript into its `earlier` part and ends it with a "Switched from X to Y" divider. The new agent's own turns start empty.
- `handoff::switch_prompt` writes a note with the whole conversation, with a `Tool: …` line for each tool call. It goes in `mesh.handoff.{id}`, the same slot a move between computers uses, and the next prompt carries it once.
- Notes are wrapped in `<patchbay-handoff>…</patchbay-handoff>`. The store drops that wrapper from replayed user messages, so the note doesn't appear in the transcript.
- The UI shows `earlier` dimmed, above the current agent's turns. Those turns can't be edited or rewound.

Switching back to an agent the session had before also starts a fresh ACP session with the note. It does not resume that agent's old session.

## Sign-in

An agent that isn't signed in refuses `session/new` (or `session/load`) with `auth_required` (-32000). Instead of failing, `acp::run` then:

1. Picks the auth methods from `initialize` that Patchbay can run (`auth_choices`):
   - Methods the agent carries out itself: no `type`, or `type: "agent"`. A method whose `_meta` has an `api-key` entry is marked `apiKey`, and the UI asks for a key.
   - Terminal methods: `type: "terminal"`, or the older convention of a `_meta["terminal-auth"]` entry. These are marked `terminal` (see "Terminal sign-in" below).
   - Methods of type `env_var` are left out, and so are custom gateways (`_meta.gateway`), which need a URL.
2. Sends `authRequired { message, methods }`. The message is the old hint text: Patchbay's `login_hint`, or the methods' descriptions.
3. Waits for `AgentCmd::Authenticate { method_id, api_key }` (the `code_authenticate` command). It also answers `AgentCmd::TerminalAuth`. Other commands get "the agent isn't signed in yet". `Shutdown` or a restart ends the wait cleanly.
4. Calls ACP `authenticate`. A browser method can block for minutes while the user signs in, and the loop keeps serving `Shutdown` meanwhile. An API key goes in `_meta["api-key"]`. Some agents read that key as a string, and codex-acp reads it as `{ "apiKey": … }`. So Patchbay sends the string first and the object if that is refused.
5. On success it retries opening the session, and the command resolves once the session is up. If the agent accepts the sign-in but still refuses the session, the command fails with the agent's message, and a new `authRequired` follows. With no method Patchbay can run, the hint becomes the start error, as before.

Nothing here depends on which agent runs; it follows only the advertised methods. The agent stores whatever credentials it gets. Patchbay never saves the key and never logs it.

### Signed out mid-session

An agent can also lose its sign-in after the session started: a logout, or an expired Codex token. Then `session/prompt` fails with `auth_required`. The prompt task runs beside the command loop, so it reports through events:

- With methods Patchbay can run, it sends `authRequired` with "… needs you to sign in again", then `promptDone` with stop reason `error`. No error entry goes in the transcript.
- With none, it sends an error with the `login_hint` ("… needs you to sign in again. Run `claude` …") in place of the bare "Authentication required".

The main loop then accepts `AgentCmd::Authenticate` and runs ACP `authenticate` beside the loop, because a browser sign-in can take minutes. The session already exists, so nothing is retried. On success the agent thread sends `authResolved` and a notice, "Signed in. Send your message again.", and the user resends. A refused sign-in fails the command and leaves the card up. Outside such a loss, `Authenticate` still gets "the agent is already signed in", and a second sign-in while one runs gets "a sign-in is already in progress".

### Terminal sign-in

ACP's unstable `AuthMethodTerminal` (agent-client-protocol-schema 0.11.4) is a method the client carries out: it runs the agent's binary with the method's extra `args` and `env` in an interactive terminal, so the user signs in through the agent's own TUI. Agents offer such methods only to clients that say they can run them. Patchbay sends both forms of that capability in `initialize`: `clientCapabilities.auth.terminal = true` (ACP) and `clientCapabilities._meta["terminal-auth"] = true` (the older convention). Claude's adapter (claude-agent-acp 0.119) then offers `claude-ai-login` and `console-login`, `type: "terminal"`, with `args` such as `["--cli", "auth", "login", "--claudeai"]`. Over SSH or with `NO_BROWSER` set, `claude-login` (`["--cli"]`) takes the place of `claude-ai-login`. Before this, Patchbay sent neither form, so Claude Code advertised no methods and Patchbay fell back to its "Run `claude` … /login" hint.

How Patchbay runs a terminal method:

- The card's button opens a terminal inside the card. `term_open` (and the `term.open` mesh RPC, for a session on another computer) takes an `authMethod`. The UI never sends a command line. The host asks the agent thread (`AgentCmd::TerminalAuth`), and `terminal_auth_command` builds the command from the advertised method and from how Patchbay launched the agent:
  - When the method has `_meta["terminal-auth"].command`, that command and its `args` run.
  - Otherwise, ACP's form runs: the agent's own launch program and arguments, then the method's `args`. For the npx launch, that is `npx -y @agentclientprotocol/claude-agent-acp@<pinned> --cli auth login --claudeai`.
  - The agent's launch environment applies, plus the method's `env`. A method id that isn't an advertised terminal method is refused.
- The command runs in a PTY in the session's folder, on the computer that runs the agent, through `TerminalManager::open_program`.
- When it exits 0, the card restarts the agent (`startAgent`), as its Cancel button does. A fresh process reads the new login, and the restart resumes the session (`session/load`) when the sign-in was mid-session. Patchbay doesn't call ACP `authenticate` after a terminal sign-in, because the spec doesn't ask for it and Claude's adapter rejects it for these methods. A non-zero exit shows the exit code on the card, and Back returns to the method list.
- Claude's `claude-login` method opens its TUI, which stays open after `/login`, so no exit comes. For Claude Code the card therefore also reads the sign-in terminal's screen for the line "Login successful" (`signInSuccess.ts`). A command that shows it gets 1.5 s to exit by itself; then the card restarts the agent as for exit 0, once per terminal. The line is only a cue to restart: the new agent process checks the login and sends `authRequired` again if there is none. Patchbay doesn't watch the stored credentials instead: on macOS that needs more Keychain reads, which can raise a dialog, and `.claude.json` is shared by every Claude process and need not change when the same account signs in again.

### UI

`CodeState.auth` holds the event. It is cleared by `sessionReady`, by `authResolved` and by the agent exiting. `SignInCard` shows one button per method: a password field for API-key methods, and an embedded terminal for terminal methods. Its title is "Sign in to start the agent" before the session starts and "Sign in to continue" mid-session. While an `authenticate` sign-in runs, it says to finish in the browser, and offers Cancel, which restarts the agent. The status light shows "needs you", and the agent picker stays usable, so the user can pick another agent instead. `LiveAgent.auth` keeps the event for windows and phones that attach later, and `authResolved` clears it. For a session on another computer, `code.authenticate` goes over the mesh with the long RPC timeout, and the browser opens on the computer that runs the agent. The phone app doesn't render the card yet.

What each agent advertises (signed out, 2026-10-19):

| Agent | Methods |
|---|---|
| Codex | `api-key` (key), `chat-gpt` (browser; left out when `NO_BROWSER` is set). `chat-gpt-device-code` only for clients with URL elicitation, which Patchbay lacks. |
| Antigravity | `oauth-personal`, `oauth-business`, `gemini-api-key` (from `GEMINI_API_KEY`, no key field), `agent-platform` |

Tests in `acp.rs` drive a fake Python ACP agent:

- `sign_in_then_start_the_session`: a refused key, the second key shape, and the session start. The agent lists its terminal method only because Patchbay advertised the capability.
- `sign_in_again_when_a_prompt_is_refused`: the prompt `expire` signs the agent out. Then come the `authRequired` card, a refused and an accepted sign-in in the main loop, `authResolved`, and a prompt that works again.
- `refused_prompt_without_methods_shows_the_login_hint`: the same loss with no methods shows the hint as an error.
- `terminal_sign_in_then_restart`: runs the command `TerminalAuth` returns, and checks that a restarted agent starts its session without asking.

`fakeBackend.ts` fakes the flow for Codex: the key `bad` is refused, and browser methods take 2.5 s. Claude Code gets the two terminal methods, whose fake login prints a few lines and exits 0 after 3 s. The prompt `/logout` signs the session's agent out, to show the mid-session card.

## Cursor folder trust

Cursor's CLI refuses `session/new` (and `session/load`) with "Workspace Trust Required" in a folder nobody has trusted. For a Cursor session that one refusal becomes a question (`code/trust.rs`); every other failure is unchanged.

- The host sends `trustRequired { folder }`, then fails the start with a plain message that names the folder and the terminal step. A client that doesn't know the event still shows the message. A resumed session keeps its id, so it isn't replaced by a new one.
- `folder` is the session's working directory, resolved on the computer that runs the agent. It never comes from the agent's error text.
- The click is `code_trust_folder` (over the mesh `code.trust_folder`, in the Privileged class because it raises what the agent may do, for longer than the session). The local socket and limited phones are refused, and an unattended scheduled run gets no card. A desktop attached to a daemon reaches it over that socket, so it gets the terminal step. A browser signed in to a daemon with the web token counts as a person, as it does for approvals.
- The click takes a one-shot offer, then starts the agent once with `--trust`, after checking again that the session's folder still resolves to the folder shown. Nothing is saved: later starts don't pass the flag, and neither does a sign-in terminal. On macOS and Linux the new process also checks, before it runs Cursor, that it is in the same directory that was checked. Windows has no such second check.
- Cursor remembers the answer itself, and it covers everything inside the folder (not the rest of an enclosing repository). So there is no Trust button for the home folder, any folder that contains it, or a filesystem root.
- Cancel only closes the card in that window. The offer lasts until the agent is next started, which also takes the card down, and a window that opens the session after the failure shows the message without the card until Restart.
- A Cursor CLI that doesn't know `--trust` gets the terminal step in plain words.

## Custom instructions

- Grok: `_meta.rules` on `session/new` / `session/load`.
- Claude Code: `_meta.systemPrompt.append`. The adapter merges it into the `claude_code` preset prompt.
- Antigravity: `_meta.antigravity.systemPrompt.append`, which the server advertises in `initialize` (`agentCapabilities._meta.antigravity.systemPrompt`).
- Codex: `CODEX_CONFIG={"developer_instructions": …}`, beside the starting mode's approval and sandbox settings (see [approval-modes.md](approval-modes.md)). The adapter merges `CODEX_CONFIG` into every thread's config. `developer_instructions` is set only when there are custom instructions, team rules or question cards, because it replaces the value in the user's own `config.toml`; it then also tells Codex not to use `request_user_input_async`. Not yet checked against a real turn.
- OpenCode, Cursor, Kilo: no way in today. Settings says so. ACP has a `systemPrompt` RFD (Claude's adapter advertises `sessionCapabilities.systemPrompt`), but `agent-client-protocol` 0.10.4 has no field for it yet.

## Messages sent mid-turn (2026-10-20)

The composer stays open while the agent works. `acp::run` keeps one turn at a time per agent and never sends a second `session/prompt` while one is running. Most agents mishandle one:

| Agent | Overlapping `session/prompt` |
|---|---|
| Claude Code (claude-agent-acp 0.119.2) | queued until the turn ends |
| Codex (codex-acp 2.12.1, read from its code) | queued until the turn ends (2.2.2 joined the running turn) |
| Grok Build | queued by default |
| OpenCode 2.1.1 | refused (-32603) |
| Kilo 7.8.15 | ends the running turn early, after its current step |
| Cursor 2026.10 | cancels the running turn |
| Antigravity 1.4.1 | races; output can be lost |

So a message sent mid-turn takes one of two paths:

- **Steered** into the running turn when the agent supports it:
  - Claude Code and Codex advertise `initialize` `_meta.steering.supported` and take `_session/steering` (`{sessionId, prompt}`). Patchbay sends `_meta.steering.idleBehavior: "promptRequired"`, so Claude and Codex (codex-acp 2.12.1, read from its code) hand back a message that arrives just after the turn ended. Patchbay then sends it as a new turn. codex-acp 2.2.2 ignored this field: in that window it started a turn of its own, and no `session/prompt` reported when that turn ended.
  - Grok Build takes `x.ai/interject` (`{sessionId, text, content}`) and merges the message at its next safe point. Grok doesn't advertise this, so it is `Extensions.interject`. Its interject carries only text and images, so a message with files or @-mentions waits for the next turn instead.
  - Patchbay checks steering support only from what the agent advertises, never from whether a call returns. Antigravity answers any `_` method with `null`.
- **Queued** otherwise, or when a steer fails. Patchbay sends queued messages one at a time when the running turn ends normally. A stop, or a turn that ends in an error, drops the queue. The window that sent the dropped messages gets their text back in its composer. For peer agent messages on a non-steering recipient, the messaging MCP also offers `list_queued_agent_messages` / `accept_queued_agent_message` so the busy agent can pull one into the current turn as a tool result (see "Messaging between Code sessions" above).

Every prompt carries a `promptId`, which the UI generates and the backend fills in when it is missing. The agent thread reports each step as a `userPrompt` event with a `delivery`:
- `sent`: a new turn. This marks the session busy.
- `steered`: emitted before the agent answers, so the message shows ahead of the reply.
- `queued`: the UI moves it from the transcript to the queue list above the composer. When its turn starts, it comes again as `sent`.

`unqueued` removes messages from the queue: the user clicked ✕ (`code_unqueue`), or the turn was stopped or failed (`restore: true`). The store keys all of this by prompt id, so the sending window, other windows and a catch-up replay all agree. ✕ on a message still waiting under its bubble retracts it the same way: `code_unqueue` takes a steered message out of the running turn as well, the store drops the pending bubble for it, and the agent's late answer to the steer is dropped instead of queued — the steer itself has already gone to the agent. A `userPrompt` without a `promptId` comes from an older host and keeps the old origin check.

**Force send** cancels the running turn instead of waiting for it: `code_prompt` with `force: true` (Ctrl+Enter mid-turn, or Ctrl+Shift+Enter when Ctrl+Enter is the send key; with Enter to send, Ctrl+Enter sends when idle and Shift+Enter is the only newline key), or `code_send_now` for a queued message ("Send now" on its chip) or a steered one the agent may not have read yet ("Send now" under its bubble). The agent thread puts the message at the front of the queue (a `queued` event for a new one), answers any open permission request as cancelled, and sends `session/cancel`. When that `session/prompt` returns, the front of the queue goes out even though the turn was cancelled; the rest of the queue follows as usual. A forced message is never steered. If the cancelled turn hasn't ended after 30 seconds, a notice says so; the message still goes when it does, and Stop drops it. The cancelled turn's output stays in the transcript. Stop after a force drops the queue as usual. The UI offers it only on hosts that report `extensions.forceSend`. **Steered messages** show as pending (`pending` on the user entry, "Waiting for the agent's next step") until a tool call after them has finished and the agent speaks or starts another tool, or the turn ends. ACP reports no read receipt, so this is a guess from the transcript. The agent thread keeps the messages steered into the running turn; `code_send_now` on one moves it to the front of the queue (a `queued` event), ignores the agent's late reply to the steer and cancels the turn. If the agent had already read the steer, it may act on the message twice. `code_send_now` answers what it did, so "Send now" never does nothing: a message no longer waiting, or one already in the running turn of a host that steers instead of cancelling, comes back as an error the UI shows as a toast. Test: `send_now_takes_a_steered_message_out_of_the_turn`. Exception: Claude Code and Patchbay's agent (host-only `Extensions.force_steers`, plus `background_tools` for Patchbay's agent). `session/cancel` kills a running foreground shell command, so a forced send and "Send now" steer the message in and cancel nothing. Patchbay's agent first gets `patchbay/background_tools`, which moves the command to the background (see harness.md). Claude's adapter did that on any steer up to 0.93; since then (checked in 0.119.2) a steer waits for the next tool boundary, so for Claude Code a forced send does no more than a plain one. Stop still cancels. The cost: a forced send during a model reply, or a tool other than Bash (for Claude Code, any tool), waits for it to end.

Tests: `steering_joins_the_running_turn`, `a_refused_steer_waits_for_the_next_turn`, `prompts_mid_turn_wait_without_steering`, `stopping_hands_back_the_queue`, `grok_interjects_text_and_queues_files`, `force_send_cancels_the_turn_instead_of_steering` and `send_now_jumps_the_queue` drive the fake agent in `acp.rs`. `fakeBackend.ts` steers for Grok, Claude Code and Codex, and queues for the other agents.

Not verified against the real agents yet: a live `_session/steering` turn on Claude Code or Codex, and `x.ai/interject` on the Grok sidecar. The queue isn't in the attach snapshot (`LiveAgent`): a window that opens a session mid-turn sees a queued message only once it is sent. Mesh catch-up replays include it. The composer sends mid-turn only to hosts that report `extensions.steering`; an older host gets the old behavior.

## Verified (2026-10-17, this machine)

`cargo test --lib agents_live -- --ignored` runs start, model list, model switch, restart, resume and model restore against the installed agents: Claude Code adapter 0.93.0, OpenCode 2.0.29, Cursor CLI 2026.10.01, Kilo 7.8.12. All four pass. One prompt each went end to end through Claude Code and Cursor, including resume after a turn and usage folding for Claude. OpenCode's prompt failed only because its configured provider server was down (`ECONNREFUSED`); Patchbay showed that error.

Observed quirks:

- Cursor and Claude Code can't `session/load` a session that never got a prompt. Patchbay falls back to a new session and shows a notice.
- Cursor sends no ACP usage. Claude sends `usage_update` with context size and cumulative cost, and `_meta["_claude/rateLimit"]` for plan windows.
- **Cursor plan usage** is polled out of band from Connect RPCs on `api2.cursor.sh` (same undocumented dashboard API other ACP clients use), about every five minutes while a Cursor session is running or the Cursor plan blade is open: `GetCurrentPeriodUsage` (included plan + "free on us" `bonusSpend` / `remainingBonus`), `GetUsageLimitStatusAndActiveGrants` (IDE credit grants / slow pool — a separate free pool from plan bonus), and `GetHardLimit` (on-demand allowed). Reports are tagged with the Cursor account id and fan out as `mesh://cursor-plan-limits` so peers on the same account can skip re-polling. The sidebar Cursor gauge/blade shows Auto / API %, included dollars, free-on-us, free-credit grants, slow pool, and on-demand. Stopping Cursor turns when the plan is used up is off by default (`cursorUsageLimit`); when on, it waits until included spend is exhausted, plan bonus is gone, credit grants are gone, and on-demand is off (no percent threshold). An incomplete grants reading does not stop. Team seats that omit `planUsage` are not covered yet.
- **Antigravity plan usage** is polled the same way as Cursor (out of band, not ACP): `POST https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary` with body `{}` (consumer accounts use an empty project; do not invent a GCP project id), Bearer OAuth from Antigravity's login (macOS keychain `gemini`/`antigravity`, else `~/.gemini/antigravity-cli/antigravity-oauth-token`, else `~/.gemini/oauth_creds.json`), and `User-Agent: antigravity/cli/<version>` from `agy.version.json` (a legacy `hub/1.0.0` UA omits Gemini buckets and can look like 100% free). Response `groups[].buckets[]` includes `gemini-5h` / `gemini-weekly`, optional `3p-5h` / `3p-weekly`, and optional Argon weekly. Token refresh uses Antigravity's public installed-app OAuth client (RFC 8252), read from a local Antigravity binary — never embedded in the repo. Reports fan out as `mesh://antigravity-plan-limits`. `gemini-api-key` auth has no OAuth quota: the sidebar still shows the gauge and the blade explains it is unavailable. Stopping turns at Antigravity quota is not implemented.
- Cursor's ACP adapter (2026.10.01) drops AwaitShell calls (`awaitToolCall`): its `summarizeToolCall` has no case for them, so no `tool_call` is sent, and a turn waiting on a background shell, or just sleeping, looked stuck. Patchbay preloads `src-tauri/src/code/cursor_acp_preload.cjs` into `cursor-agent acp` (`NODE_OPTIONS=--require`, written to `<data dir>/cursor/`). It wraps Cursor's tool presentation object at run time, found by its `summarizeToolCall` method in the webpack chunks as they load, and fills in a title, input and output only where Cursor returns nothing. A Cursor release that handles AwaitShell itself wins, and one that moves the code leaves Cursor unchanged. The preload restores the user's own `NODE_OPTIONS` so the commands the agent runs don't load it. Set `PATCHBAY_CURSOR_PRELOAD_DEBUG=1` for its log on stderr.
- Each agent writes its sessions to its own store (`~/.claude`, `~/.local/share/opencode`, `~/.cursor`, Kilo's data dir). Patchbay keeps only the ACP session id.

## Codex and Antigravity (2026-10-19)

Probed from Patchbay's own launch path (`cargo test --lib agents_live -- --ignored`) with codex-acp 2.2.2 and the Antigravity ACP server 1.4.1. The machine had no sign-in for either, so the runs used placeholder API keys under a throwaway `HOME`. Start, model list, model switch, restart and model restore pass for both. No prompt has gone end to end yet.

- **Codex** (`@agentclientprotocol/codex-acp`, the adapter the ACP registry lists; it bundles the Codex binary). It reports both legacy `modes` and config options: `mode`, `model`, `reasoning_effort`, `collaboration_mode` (Default / Plan) and `fast-mode`. Its modes are approval and sandbox presets. Patchbay starts it in `read-only` (`INITIAL_AGENT_MODE`, then `set_mode`) and hides `workspace-write`, `agent` ("Auto review", the adapter's default) and `agent-full-access`. `read-only` asks before every edit and network use, but its sandbox runs shell commands without asking; that is listed as a gap. The adapter reads an API key from the environment only when told to sign in with one, so Patchbay sets `DEFAULT_AUTH_REQUEST={"methodId":"api-key"}` when `OPENAI_API_KEY` or `CODEX_API_KEY` is set. `session/load` of a session that never got a prompt fails, and Patchbay falls back to a new session.
- **Codex adapter 2.12.1 (2026-12-24).** The pin moved from 2.2.2 because that release can only install Codex 0.160.x, and Codex's model catalog asks for 0.166.0 or newer for `gpt-6.2-sol`; an older Codex gets a 400 `model_not_found` on a ChatGPT login. 2.12.1 installs Codex 0.172.x. Checked by reading both packages, not yet with a real login: the four modes keep their approval, sandbox and network settings; a mode change still applies from the next turn; the sign-in methods and the error data of a usage limit are the same (the reset time is only in the text). New in 2.12.1: the user's Codex permission profiles appear as `permission-profile:<id>` modes, which Patchbay hides, refuses and switches back like the presets; and `request_user_input_async` questions arrive as forms. Such a form can outlive its turn, and an answer given after the turn ended starts a turn no `session/prompt` reports, so Patchbay declines the form, which starts no turn, and shows the question as a notice to answer with a normal message. A `codex-acp` on PATH, or one set in Settings, is used instead of the pin; Patchbay logs a warning when the version differs.
- **Antigravity** (Google's `agy_acp_server`, a ~930 MB Python archive plus `localharness_external`, from `dl.google.com/agy-extensions/…` as listed in the ACP registry). Not on npm, so there is no npx fallback; the user unpacks it and sets the path in Settings, or puts it on PATH. It reports `model`, `mode` and `thought_level` config options plus legacy fields. Patchbay selects `default` and hides `auto_edit` and `yolo`. `session/load` works even for an empty session. It refuses `session/new` until `auth.type` is set in `$GEMINI_HOME/antigravity-acp/settings.json` or a client calls `authenticate`. It keeps a per-workspace trust list (`trusted_workspaces.json`); how an untrusted workspace prompts over ACP is unverified. Plan / quota windows are not known to arrive over ACP; see **Antigravity plan usage** above.
- `.codex/` and `.gemini/` joined the protected paths in `permissions.rs`.

## Open items

- **Sign-in, not yet covered.** The phone app shows no sign-in card. `env_var` auth methods (ACP unstable), custom gateways, and URL elicitation (codex-acp's device-code sign-in) aren't supported. No real browser or terminal sign-in has been tried end to end, since nobody is signed in on this machine. A direct probe of claude-agent-acp 0.93 with Patchbay's capabilities does list `claude-ai-login` and `console-login`.
- **Antigravity install.** A one-click install from the ACP registry (download, unpack under the data dir, record the path) would spare the manual step. The archive is large and proprietary, so it should stay opt-in.
- **Patchbay providers for Codex.** `CODEX_CONFIG` takes `model_provider` and `model_providers` (OpenAI-compatible `base_url`, `env_key`), so Codex could run on Patchbay's OpenAI-kind providers the way OpenCode does. Untested.
- **A real turn on each of the three**, with instructions, approvals and usage, once someone signs in.

- **Patchbay providers for OpenCode, Kilo and Claude Code.** I tried injecting a Patchbay provider into OpenCode 2.0.29 through `OPENCODE_CONFIG_CONTENT`, with and without `enabled_providers`. `opencode acp` ignored it: the model list and default stayed those from `~/.config/opencode/opencode.jsonc`. The next things to try are a private config dir (`OPENCODE_CONFIG_DIR`, or `XDG_CONFIG_HOME` pointed at a Patchbay-owned directory) or OpenCode's `serve` API. A private dir would also hide the user's own OpenCode setup, so it should be opt-in. Claude Code could run on an Anthropic-kind provider through `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN`. That is also opt-in and untested.
- **OpenCode retries.** When its provider is unreachable, OpenCode retries for minutes and reports each attempt only in `session_info_update._meta["opencode/retry"]`. Patchbay shows "Working…" the whole time. A generic "agent is retrying" hint would need either that meta key or a timeout.
- **Mesh.** `CodeSession` gained `agent` and `agent_model`. Mesh sync and session migration need to carry them. Migrating a session to a node without that agent installed should fail cleanly. The mesh branch adds DB migrations too, so whichever branch merges second renumbers its migration.
- **Rewind for other agents.** Only Patchbay's agent (`patchbay/rewind/*`) and Grok (`x.ai/rewind/*`) have it. Claude's adapter and OpenCode advertise `sessionCapabilities.fork`, but ACP's `session/fork` takes no message position: it copies the whole session, so it gives "fork at the end", not "edit and resend" at a message. See `session-fork.md`. Today the UI hides edit-and-resend unless `extensions.rewind` is set.
- **Other ACP agents** in the registry (Goose, Qwen Code, GitHub Copilot CLI and others) need only a new `AgentKind` arm.
- **The npx pin** (`CLAUDE_ACP_PACKAGE`) needs a bump now and then. A global install of `claude-agent-acp` overrides it.
