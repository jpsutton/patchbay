# Approval modes for every coding agent

Status: plan. Nothing here is built yet. It replaces the policy in PR #16 (`feat/client-approval-policy`) and keeps that PR's plumbing: the `code_sessions.permission_mode` column, its mesh sync, the `code.set_permission_mode` RPC and the header control.

## Goal

Each Code session has one approval mode. The mode decides which tool calls run without asking. It should mean the same thing whichever agent runs the session, and where an agent can't honor it, the UI should say so instead of showing a setting that does nothing.

## What's wrong with the first attempt (#16)

- **Auto approves almost everything.** Only `execute` calls and calls without a kind still ask. `delete`, `move`, `fetch`, `other` (MCP tools, Claude's NotebookEdit and Skill) and `switch_mode` all go through. No path check is made, so edits outside the project go through too.
- **It answers questions that aren't permission prompts.** Claude's ExitPlanMode ("Approve Plan") arrives as `switch_mode`. Cursor's AskQuestion arrives as a permission request whose answers are `allow_once` options. Auto and Always would approve the plan and pick an answer to the question.
- **It can pick `allow_always`.** `allow_option` falls back to `allow_always` when there is no `allow_once` option. On Claude that option can switch the session to bypass mode (the `exit-plan-*` options), and on Claude and Cursor it writes rules into the user's own settings files.
- **The agent's own policy runs first.** Grok reads `[ui] permission_mode` from the shared `config.toml`, which comes from the global preference. A session set to Ask under a global Auto never asks. OpenCode allows everything by default, so with OpenCode Ask means nothing. Cursor edits files in the workspace without asking at all.

## Principle: agents ask, Patchbay decides

At launch, each agent is configured to ask over ACP for everything it can. Patchbay then answers each `session/request_permission` from the session's mode. Three things follow:

- Changing the mode never needs a restart, because the agent's configuration doesn't depend on it.
- Every agent gets the same meaning for each mode, wherever Patchbay sees the request.
- Deny rules in the agent's own config still apply. Claude Code, Cursor, OpenCode and Kilo enforce them before asking, so Always can't override them. Grok is unverified.

What Patchbay never sees, it can't gate. Each agent lists those gaps (see "Per-agent setup"), and the header shows them.

## Classifying a request

`classify(tool_call, options, cwd)` returns one class. It uses the merged tool call that `UiClient::merged_tool_call` already builds, so `locations` from earlier updates count. When a later message for the same call replaces its kind, `locations`, `content` or `rawInput`, the files the earlier one named are judged too, and one that couldn't be read still counts; the card shows the latest message. Per call, Patchbay remembers the replaced fields of up to 64 messages and up to 1024 paths. Past either limit the call can't be read.

| Class | Matches |
|---|---|
| Decision | kind `switch_mode`; any option id starting `exit-plan-`; Cursor's AskQuestion (an option id `__ask_question_skip__`, or no reject option at all). Not a safety prompt: the user is being asked to choose. |
| Read | kind `read`, `search` or `think`, with every path it names inside the project and none protected, or naming no path at all. One that is titled "Web search" or has a `url`, or that names no path and has a `searchTerm`, counts as Network (Cursor's WebSearch), unless it is Outside. |
| Project edit | kind `edit` or `move`, with every path inside the project and none protected. A move names both ends. |
| Delete | kind `delete`, or an `edit` that the agent titles as a delete (Cursor sends deletes as `edit`). |
| Shell | kind `execute`. |
| Network | kind `fetch`, and web searches as above. |
| Outside | any path outside the project, or a protected path. Also a `read`, `search` or `think` that can't be read. |
| Unknown | kind `other`, a missing kind, an `edit`, `move` or `delete` that names no path or can't be read, or a `move` that doesn't name both where it starts and where it ends (two fields for the same end count as one). |

Paths come from `locations[].path`, the `path` of each diff in `content`, and the usual `rawInput` keys (`path`, `paths`, `file_path`, `filePath`, `absolute_path`, `target_file`, `notebook_path`, `source`, `destination`, `old_path`, `new_path`, `oldPath`, `newPath`; for a move also `from`, `to`, `target` and `dest`). `directory` (every file kind), `dest` (every file kind) and `target` (edits and deletes) are judged too, also inside the objects of a `paths` list.

Every path found is judged, but only some fields say which file the call works on: `locations[].path`, the text entries of `paths`, and at the top of `rawInput` the keys `path`, `file_path`, `filePath`, `target_file`, `notebook_path`, `source`, `destination`, `old_path` and `new_path`. For an `edit`, the diffs in `content` do too. A call with none of these names no file, so an edit, move or delete with only `oldPath` and `newPath`, `from` and `to`, `absolute_path` or objects in `paths` is Unknown.

These fields are judged as well and name no file either, at the top of `rawInput` and inside the objects of its lists:

- `uri` and `file` (every file kind). A `file:` URL is judged as written and as the path it opens; a URL of another kind can't be read.
- `files` (every file kind): a list of paths, or of objects with the fields named here.
- `changes` (edits, moves and deletes): an object whose keys are paths, or a list of objects with the fields named here. In a change, `move_path` and `movePath` are read too, also one object further in (`kind`, `update`). Both names are read in the entries of `files`, and elsewhere in an edit, move or delete, as well.

A call can't be read when:

- `rawInput` is not an object, or `locations` is not a list;
- a location has no text `path`;
- a field named above holds something else than the text or list it should;
- an entry of `files` names nothing;
- a path is longer than 4096 bytes;
- for an edit, move or delete also: `content` is not a list, an entry of it has no `type`, a location or diff has an empty path or a diff none, or an entry of `paths` or `changes` names nothing.

A missing or null field is fine, and so is an empty text in a field of `rawInput`. An edit that names its files only in diffs is a Project edit when every diff path is read, inside the project and unprotected, and nothing else in the call is unreadable. A team worker on Patchbay's own agent still asks for such an edit. A move or delete that names its files only in diffs is Unknown.

Each path is judged at every place it can mean, and all of them have to be inside the project and unprotected: resolved against the cwd the way the system does it, following symlinks before `..`; and with `..` removed as text, both as written and with its symlinks followed. A path whose parent doesn't exist yet resolves through its nearest existing ancestor, and what follows a `..` after that is looked up again. Such a path is also judged without following the links after that `..`, except a link to the project folder itself, and both results have to be inside. The project folder itself may be reached through a link. An edit that names no path is Unknown, never Project edit.

Protected paths count as Outside even inside the project: `.git/`, `.env` and `.env.*` (but not `.env.example`), and the agents' own config directories (`.claude/`, `.cursor/`, `.grok/`, `.opencode/`, `.kilocode/`).

## Modes

| Class | Ask | Auto | Always |
|---|---|---|---|
| Decision | ask | ask | ask |
| Read | ask | allow | allow |
| Project edit | ask | allow | allow |
| Delete | ask | ask | allow |
| Shell | ask | ask (later: read-only commands allowed, see phase 3) | allow |
| Network | ask | ask | allow |
| Outside | ask | ask | allow |
| Unknown | ask | ask | allow |

Precedence, first match wins:

1. Decision: ask the user.
2. A Patchbay deny rule matches (phase 3): pick `reject_once`.
3. A saved always-allow rule matches and applies to the class: allow. Saved rules follow the same path classes as the modes: they don't apply to Outside, nor to an edit, move or delete that is Unknown. Those go on to step 4.
4. The mode allows the class: allow.
5. Otherwise ask.

"Allow" always means the `allow_once` option. If the request offers no `allow_once`, Patchbay asks the user; it never picks `allow_always` on its own. Saved rules change to the same behavior. Today they can fall back to `allow_always`.

The host puts `savedRuleApplies` on each request it shows, so the permission card offers Patchbay's own always-allow button only where a saved rule would apply.

Every automatic answer emits `AutoApproved` with the class and mode (for example "Auto: edit inside the project"). The tool row already shows the "auto" badge.

Labels: Cursor's ACP modes include one called "Ask" (read-only Q&A), shown right next to this control. To avoid two different "Ask" buttons, the approval control reads **Ask first**, **Auto edits** and **Approve all**. The stored values stay `default`, `auto` and `always-approve`, matching Grok's names and the preference.

## Per-agent setup

`agents::prepare()` gains an `approvals` part of `Launch`. The UI reads only what it advertises, never the agent id.

```rust
pub struct ApprovalSetup {
    /// Mode to select right after session/new or session/load, so the agent asks.
    pub select_mode: Option<String>,
    /// Agent modes that are really approval policies; hidden from the agent-mode control, and
    /// refused when a caller (the UI, a mesh peer, a phone) tries to set one directly.
    pub hide_modes: Vec<String>,
    /// The only modes the session may start in; empty when only `hide_modes` count.
    pub start_modes: Vec<String>,
    /// What this agent does without asking, whatever the mode. Shown in the header.
    pub gaps: Vec<&'static str>,
}
```

Environment and config changes go in the existing `env` and config-writing steps.

### Direct mode changes

An agent's hidden modes are approval policies of its own (Claude Code `bypassPermissions`, Antigravity `yolo`, Codex `agent-full-access` and the rest): setting one removes Patchbay's approval control for the session and nothing puts it back. So a request to set the agent mode is refused, with an error to the caller and a log line, when it names an id in the agent's `hide_modes` (`ApprovalSetup::refuse_mode`). For Codex, whose mode follows the approval control, only the mode that control implies right now is accepted. The check sits at every way in: the local `code_set_mode` command, the mesh `code.set_mode` (a mesh member can call it on any session its computer hosts; a phone reaches the same handler through the gateway's `CODE_METHODS`), and `code.set_config_option` where the option is the agent's mode option (checked in the agent's command loop, where that option's id is known). Patchbay's own code moves the mode through `CodeManager::set_mode`, which is not guarded.

### Patchbay (the built-in agent)

- It never decides on its own: every call that changes something (Write, Edit, NotebookEdit, Bash, KillShell, WebFetch, MCP tools) goes to the client as a `session/request_permission` with ACP tool kinds (`edit`, `execute`, `fetch`, `other`), so `classify` and `decide` judge it like any other agent's. Plan approval (`switch_mode`, option ids `exit-plan-*`) and questions (`__ask_question_skip__`) are decisions and always ask.
- Gaps: reads and searches inside the project (Read, Glob, Grep, BashOutput) run without asking. A read or search outside the project asks.
- Bash edits are not tracked as edits: the call is `execute`, so it asks like any shell command, but a rewind can't restore files it changed.

### Grok Build

- Write `[ui] permission_mode = "default"` into the rendered `config.toml`, whatever the preference says. Patchbay decides from there.
- `GROK_HOME` is shared by every session (`data_dir/grok`), so this config can't hold a per-session mode. Pinning it to `default` avoids the problem.
- Unverified: whether Grok's own permission rules in that config apply before it asks.
- Gaps: none known.
- Later, maybe: Grok's Auto is a background classifier, not a fixed list. It could be offered as an extra Grok-only mode through the `x.ai/yolo_mode_changed` notification (`{"permission_mode": "auto"}`). That notification affects the whole process, and Patchbay runs one Grok process per session, so it would work per session. It's out of scope here.

### Claude Code (`claude-agent-acp` 0.119.2)

- After `session/new` or `session/load`, `session/set_mode` to `default` (its "Manual" mode). A resumed session starts in the mode its transcript ends in, a new one in the user's `permissions.defaultMode`, and without that setting in `auto`, where Claude decides what runs (0.93 started in `default`). `_meta.claudeCode.options.permissionMode` is overwritten by the adapter. The adapter can also report `default` when its switch to it failed, so Patchbay sends the `set_mode` at every start, even when `default` is reported. If the agent refuses it, or its answer names anything but `default` or `plan` (`start_modes`), Patchbay stops the agent with an error instead of starting it.
- If Claude goes into a hidden mode by itself later, Patchbay asks for `default` again. The user reads that it was switched back only when the agent confirms it. If it refuses, answers with another mode, or doesn't answer within 10 seconds, Patchbay stops the agent and shows an error. The same holds for the other agents with a fixed or implied mode, except that a Codex left in `read-only` keeps running.
- `_meta.claudeCode.options` also sets `settings.remoteControlAtStartup` to `false`, so Remote Control starts only when the user runs `/remote-control`, and `allowDangerouslySkipPermissions` to `false`, so the adapter doesn't offer `bypassPermissions`. The `settings` option is a layer over the user's settings files: every other key in them still applies.
- `hide_modes`: `acceptEdits`, `auto`, `bypassPermissions`, `dontAsk`. Keep `default` and `plan` in the agent-mode control. The adapter leaves `auto` out when the user's settings disable it. Leaving plan mode re-selects `default`, not the mode ExitPlanMode's options would pick.
- Gaps: rules in the user's `permissions.allow` (in their Claude settings) run without asking, and the project's own Claude settings and subagent files can let things run too. Patchbay could override allow rules through `_meta.claudeCode.options.settings`, but overriding the user's own rules is a choice to make deliberately. Start by documenting the gap.

### Codex (`codex-acp` 2.12.1)

The mode presets, the temp roots and when a mode applies were re-checked by reading the 2.12.1
package. Everything marked live19 to live24 was seen on 2.2.2 and has not been repeated on 2.12.1.

Tool-shell executes are wrapped as `/bin/zsh -lc '<command>'` (fresh shell per call; live22/live23).
live23(b) empty marker after a separate printf is evidence of **non-persistence** for 2.2.2 (call 3's
literal rewrite is not env survival). live19/live20 commits that completed without Patchbay prompts
ran via the human's `~/.codex` approved prefixes, outside Patchbay's permission path.

**C floor (pb-20261113-08):** Patchbay never auto-approves any worker git command in #449
(`WORKER_GIT_WRITE_AUTO_APPROVE = false`). Add/commit prompt the human once per command
(allow-once only). For Codex workspace-write + on-request, a permission request **is** an
escalation (in-sandbox never asks), including read-only git — so those prompt too. Live24 on
`6a4e3637` auto-approved an escalated plain-template add/commit with zero human answers (commit
`ced26f74`); fixed in `286fc33f`. The worker template uses absolute resolved git, `-F`
only (never `-m`), and `--` before pathspecs (clean-string charset). Prompt text discloses that an
approved escalated command runs unsandboxed via a login shell (user profiles run first).
`allow_worker_commit` may still auto-approve worktree `ls`/`cat` only, and only for Codex workers — it must not promise
unattended commits.

- Codex's four modes are approval + sandbox presets: `read-only` (asks to edit and for network; sandbox `readOnly`), `workspace-write` (sandbox `workspaceWrite`, network off, writable roots: the project plus `$TMPDIR` and `/tmp`), `agent` (the same sandbox with an automatic reviewer) and `agent-full-access` (no sandbox, never asks). Approval policy is `on-request` in the first three: anything outside the sandbox is asked.
- The session's approval mode picks the preset (`codex_mode_for`): **Approve all => `workspace-write`**. A **current active dispatched team worker** (open membership, worker role, team not archived, assigned item not `done`/`dropped`) whose effective mode is Auto also => `workspace-write` (network still off) **only when** `cwd` is set and `codex_worker_workspace_write_blocked(cwd)` is clear — i.e. a linked worktree whose common git dir and main checkout are outside the worktree and (while F1 temp excludes are not confirmed) not under `/tmp`, `/private/tmp`, or `$TMPDIR`. **Omitted `cwd` (template consent / matrix) maps to `read-only`** so mode mapping never grants writing without a probed path; consent gaps text may still describe the allowed workspace-write case. **On Windows, Auto→workspace-write always refuses** (`CODEX_WORKER_WINDOWS_READONLY_HINT`) until codex-acp sandboxing there is proven. Otherwise F2 keeps the worker `read-only` and the header shows that hint. A history-only `dispatches` row is not enough: released, restored-after-release, swapped-out, or item-done sessions stay `read-only` on the next launch and on a live mode change. Everything else (Ask first, Auto on a standing seat or non-team session, worker Default, or an approval mode that can't be read) => `read-only`. None of the four is offered in the agent-mode control: the approval control is the only one, and `agent` and `agent-full-access` are never selected: a direct `set_mode` that names one is refused (see "Direct mode changes"). The same holds for the user's own Codex permission profiles, which 2.12.1 adds as `permission-profile:<id>` modes. Workers still cannot be always-approve. Windows path keys strip only accepted `\\?\` drive / `\\?\UNC\` forms; other `\\?\` namespaces fail closed.
- Writable roots under `workspace-write` stay as narrow as Codex allows: the session cwd (for a dispatched worker, the item worktree) plus `/tmp` and `$TMPDIR`. **F1 (not confirmed):** under `codex-acp` 2.12.1 (as in 2.2.2) those temp roots stay writable (`excludeSlashTmp` / `excludeTmpdirEnvVar` hardcoded false on the turn); `CODEX_WORKER_TEMP_EXCLUDES_CONFIRMED` stays `false` until an adapter can prove excludes stick. The main repo's `.git/worktrees/<name>` and object store sit outside a linked worktree cwd. Under Codex `workspace-write`, git metadata writes there are not escalated as Patchbay permission prompts by default: user-level `~/.codex` approved prefixes (and Codex's own sandbox) can run `add`/`commit` without entering Patchbay's permission path (live19/live20; see `teams.md`). Opt-in `allow_worker_commit` in #449 only auto-approves worktree `ls`/`cat` — never worker git
(`WORKER_GIT_WRITE_AUTO_APPROVE = false`; A PR flips that). The forced-`-c` template + protected
empty hooks dir under `data_dir/teams-safe/` remain the A-PR gate stack. Residuals in `teams.md` still apply: an outside same-UID process can race the safe hooks directory (validation and exec are not atomic); ancestors above `data_dir` are not lstat-checked; Windows owner/ACL is best-effort readonly metadata (Windows behaviour unexecuted reasoning); **team worker seat** spawn scrubs every `GIT_*` (`scrub_git_env` + `GIT_CONFIG_NOSYSTEM=1` + `GIT_CONFIG_GLOBAL=/dev/null`), re-injects Patchbay-owned `GIT_AUTHOR_*` / `GIT_COMMITTER_*` from the human's real global config when present, and records `git_env_scrubbed` — attach/restore without that fact never auto-approves git; mid-shell `export` is not scrubbed — kinds with persisting/unproven shells (or a session whose recorded ACP `agentInfo.version` is not in the live-proven set, currently **2.2.2** and so not the pinned 2.12.1) never get git auto-approve; Codex auto-approve additionally requires every effective config origin (includes) and common config / `config.worktree` / gitdir / `info/attributes` outside the workspace-write writable set (sbx-probe-home); any effective `filter.*.clean|smudge|process` refuses `add`/`commit`; `diff`/`log` require `--no-ext-diff` and `--no-textconv`; OpenCode and unsandboxed kinds always prompt for git; human-approved bare git; `~/.codex` prefixes that never reach Patchbay.
- The mapping reaches the process at launch (`INITIAL_AGENT_MODE`, `select_mode`), again on every resume (`prepare` reads the saved mode and whether the session is a dispatched worker), and on a live change of the approval control (the new approval mode is saved first, then the sandbox moves to whatever is saved when the agent's loop gets to it; if the agent refuses, the change fails and the previous mode is put back, unless the mode was changed again meanwhile, and never looser than the creating session's; an agent that then refuses the saved mode too, or doesn't answer within 30 seconds, is stopped). `keep_mode` puts Codex back in whatever the current approval mode implies, `read-only` when it can't be read. If Codex is not in the implied mode at the end of a start, or doesn't say which mode it is in, the start fails with a message, so the header never shows a mode that is not in force. When Codex doesn't offer the mode at all, the message suggests updating the adapter.
- **Codex commands run under the session's mode.** codex-acp sends the approval and sandbox settings with a normal prompt only. `/goal`, `/review`, `/review-branch` and `/review-commit` start a turn with the settings the thread already has. Patchbay does this about it (from reading the 2.12.1 package, not yet seen with a real login):
  - `prepare` puts the starting mode's settings in `CODEX_CONFIG` (`approval_policy`, `approvals_reviewer`, `sandbox_mode`, and for `workspace-write` network off and no extra writable roots), which the adapter passes as `config` to `thread/start` and `thread/resume`. A normal prompt still carries the full preset.
  - `start_turn` refuses those commands until a normal prompt has started its turn since the launch, the resume or the last mode change (`ModeSync`). Sent mid-turn, such a command queues instead of being steered in, and is checked again when its turn comes, and again before a resend after a dropped connection. A forced send of one that would be refused doesn't cancel the running turn: it queues, and "Send now" on it says it has to wait. `/goal pause` and `/goal clear` start no turn, and `/compact` asks the model for a summary and runs no model tools, so those always pass.
  - While the session is in another mode than the one Codex was launched with, or than the one its approval mode implies at that moment (a worker's item can be done while it runs), those commands are refused whatever was sent before: if the adapter has to start Codex again, it opens the thread with the launch settings. The message says to stop the session and open it again. A mode change that failed counts as another mode, and one whose answer names another mode, or no mode in its option list, has failed. Back in the launch mode, the normal rule applies.
  - A goal that is already running keeps the settings it started with. When the mode changes and a goal may be running (a `/goal` that starts work was sent, or the session was resumed, where Codex may go on with its goal by itself), the session shows a notice: a running goal may not follow the new mode, so pause it or open the session again. A normal message is not enough, because an adapter that has to start Codex again can bring the goal back in the launch mode. The notice comes at every change until `/goal pause` or `/goal clear` went through.
  - The hold covers launch and resume too, because how Codex itself ranks these settings against a profile in the user's config or a resumed thread's own settings is not confirmed.
- Gaps, per state: under Ask (and Auto outside a current active dispatched worker), shell commands run in the read-only sandbox without asking and edits and network are asked. Under a current active dispatched worker in Auto whose F2 gate is clear (and not on Windows), Codex edits files and runs commands inside its worktree sandbox without asking, and also writes under `/tmp` and `$TMPDIR` without asking; network stays off and anything else outside the sandbox still asks. When F2 refuses (temp project / unsafe git dir / Windows), the worker stays read-only and the gaps say so. Template consent / seat matrix omit cwd: gaps text stays optimistic for worker-Auto acknowledgement, but `codex_mode_for(..., cwd: None)` is `read-only`. Under Approve all, Codex writes in the project and in `/tmp` and `$TMPDIR` without asking, and everything else it asks for (network, files outside those) is approved automatically.

### Cursor CLI (2026.10.01)

- No per-session control exists. ACP modes `agent`, `plan` and `ask` are task modes. `--force` (per process) makes Cursor ask about nothing, which is the opposite of what's wanted.
- Launch as today. Cursor asks for: shell commands not on its allowlist, deletes, writes outside the workspace, MCP tools and web access.
- Gaps, shown in the header:
  - "Cursor edits files in this project without asking, in every mode."
  - "Shell commands on Cursor's own allowlist run without asking." That list is `permissions.allow` in `~/.cursor/cli-config.json`.
- Approve all works by answering everything Cursor asks, so `--force` isn't needed. Ask first and Auto edits differ only for what Cursor does ask about.
- Later: because silent edits can't be gated, a cheap undo would help, such as a git stash-style checkpoint per turn. That's a separate design.

### OpenCode (2.0.29) and Kilo Code (7.8.12)

- Both read inline config from an env var: `OPENCODE_CONFIG_CONTENT` for OpenCode, `KILO_CONFIG_CONTENT` for Kilo. Inject `{"permission": {"*": "ask"}}` so every tool asks.
- `deny` entries in the user's config should survive this. **Unverified:** how an inline `"*"` merges with the user's pattern rules. Verify first. If the inline config replaces the user's `permission` block, read their deny entries and carry them over.
- **Unverified:** `docs/design/agents.md` records that `opencode acp` ignored a provider injected through `OPENCODE_CONFIG_CONTENT`, while the research for this plan found the variable read and loaded. Settle that with a live test before relying on it. The fallback is a Patchbay-defined agent (`patchbay`, with `permission: {"*": "ask"}`) selected with `set_mode`. That still needs the config to load, so if neither works, list "OpenCode allows everything by default" as a gap.
- `hide_modes`: none. OpenCode's and Kilo's modes are agents (`build`, `plan`, `code`, `debug`, `ask`).
- Kilo asks only `once` / `reject` for skill-shell and sandbox-escalation prompts. That's fine: without `allow_always` on offer, Patchbay picks `once` anyway.

## UI

- **Header control:** the three-way control from #16, relabeled. On the phone it doesn't fit next to the agent-mode control, so it moves into the session menu with the current mode shown as a chip.
- **Gaps:** if the agent advertises any, a small "i" next to the control lists them. They also appear once, as an info line, when a session starts in Auto edits or Ask first.
- **Agent-mode control:** modes in `hide_modes` disappear from it.
- **Preference:** Settings → Default permission mode stays as the default for new sessions. Its hint stops mentioning deny rules, because only the agents' own deny rules exist until phase 3.
- **Setting the mode** no longer bumps `updated_at`, like `set_code_session_activity`. Changing a setting shouldn't move the session to the top of the list.

## Mesh and phone

The decision runs on the host, inside the agent's ACP client, which is where it runs today. The mode syncs with the session row, as in #16. The phone changes it through `code.set_permission_mode`, which goes through the gateway to the host. #16 has a compile error in the phone command (`json!({ "id": id, "mode" })`); fix that in phase 1.

## Phases

1. **Classifier and safe answers** (Patchbay only; fixes #16):
   - `classify()`, the mode table, `allow_once` only, decisions never answered.
   - Relabel the control, fix the phone command, stop bumping `updated_at`.
   - Make saved rules use `allow_once` only.
2. **Make agents ask:**
   - `ApprovalSetup` in `prepare()`.
   - Grok config pinned to `default`; Claude `set_mode` plus hidden modes.
   - OpenCode and Kilo env injection, after verifying it.
   - Gaps shown in the header.
3. **Deny rules and read-only shell:**
   - Patchbay deny rules: the same table as allow rules plus an `effect` column, answering `reject_once`.
   - In Auto edits, built-in read-only commands run without asking when they aren't compound (`is_compound` already exists): `ls`, `cat`, `head`, `tail`, `wc`, `rg`, `grep`, `find` without `-exec` or `-delete`, `git status`, `git diff`, `git log`, `git show`.
4. **Undo for silent edits:** a per-turn checkpoint so Cursor's ungated edits can be rolled back. Separate design.

## Tests

- **`classify()` table tests:** fixtures captured from each agent's real payloads. Record them with `agents_live` and save them under `src-tauri/tests/fixtures/permissions/`. Include:
  - Claude's ExitPlanMode with its `exit-plan-*` options, and NotebookEdit as `other`.
  - Cursor's AskQuestion, a delete sent as `edit`, and WebSearch as `search`.
  - Kilo's once/reject-only prompt.
  - Edits through a symlink that leaves the project, edits to `.git/config` and `.env`, and an edit with no path.
- **Option choice:** never `allow_always`, and no `allow_once` means the user is asked.
- **Live tests** (`agents_live`, ignored by default), per agent and mode:
  - A write inside the project produces a request in Ask first (except Cursor, which is a listed gap) and is answered automatically in Auto edits.
  - A shell command asks in Auto edits and is answered automatically in Approve all.
  - A plan approval always reaches the user.
  - Changing the mode mid-session applies to the next request.
- **Mesh:** set the mode from a phone against a session hosted on another node, and check the next request there.

## Open questions

- Whether overriding a user's own Claude `permissions.allow` rules is wanted, or the documented gap is enough.
- Whether Auto edits should allow deletes inside the project. This plan asks, because Cursor already asks for every delete and a delete is harder to undo than an edit.
- Whether Grok's classifier Auto should appear as an extra Grok-only mode later.
