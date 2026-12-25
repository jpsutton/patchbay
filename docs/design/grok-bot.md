# Grok Bot (Cursor's cloud agent)

This note records how Patchbay talks to Grok Bot and why. Grok Bot is Cursor's
cloud agent product: you create bots and groups, message them, and they work on
a remote sandbox box. It is not an inference endpoint, so it cannot be a
provider; the integration goes through the MIT-licensed `grok-bot-cli` npm
package (`gbot`), which the upstream project maintains against Grok's gateway.
Observations below are from `grok-bot-cli` 0.12.5 (2026-12-05); treat them as
observed behavior of a non-public API, like the Grok login notes in
[grok-login.md](grok-login.md).

## Decisions

- **Shell out to `gbot`; never speak the gateway ourselves.** Auth is the Grok
  Bot desktop app's own session (keyring/DPAPI/encrypted storage); the CLI
  already extracts, caches and refreshes it, enforces a gateway URL policy, and
  ships an MCP server. Reimplementing any of that in Rust would duplicate a
  moving target we do not own.
- **Dependency resolution: Settings override → `gbot` on `PATH` →
  `npx -y --package=grok-bot-cli@^0.12`** — the same shape as `code/agents.rs::resolve`
  and the Claude/Codex ACP adapters. The npx step is for the desktop window only: a status or
  roster read from a browser or the CLI socket finds an installed `gbot` or reports it missing. Node ≥ 22.19 is required (the package's
  `engines` floor).
- **The MCP preset uses a managed npm install** under Patchbay's data dir
  (`npm install --prefix <data>/grok-bot grok-bot-cli`) so the stdio config
  points at a stable file. An npx-cache path can be evicted underneath a saved
  config; a pinned managed install cannot. The configured version is ours to
  update.
- **Out of scope:** an ACP `AgentKind` for Grok Bot (there is no local runtime
  or ACP adapter — Grok Bot is remote-only messaging), and a native Rust
  gateway client.

## What `gbot` provides (0.12.5)

- `gbot bots|groups <create|list|get|update|delete>` — manage targets.
- `gbot send <target> "<message>"` — `--json` returns one canonical document
  on stdout (`exitCode`, delivery, ids); `--ndjson` streams a sequence-numbered
  render-event stream, which the chat UI consumes for progressive output.
  Failures are JSON on stdout with `exitCode: 1`; usage errors stay on stderr
  with exit 2.
- `gbot thread <target> --after <entry-id> [--json]` — bounded delta of a
  thread after an opaque cursor. An unchanged poll returns `entryCount: 0`;
  an unknown/expired cursor returns one bounded snapshot with `gapReset: true`
  (so a cursor is only ever passed back verbatim, never guessed).
- `gbot doctor --json` — local preflight, no gateway round trip in practice:
  `{candidates, found, gatewayAuthPresent, grokBotAppSession:{present,usable},
  note, resolved}`. This is the status Patchbay shows in Settings.
- Auth sources, in order: `GROK_BOT_GATEWAY_URL` + `GROK_BOT_GATEWAY_TOKEN`,
  the Grok Bot app's cached session, `CURSOR_ACCESS_TOKEN`, then the active
  saved account. A machine without the Grok Bot app signed in fails `doctor`
  visibly (`present: false`) and `gbot send` with a gateway error.
- Gateway host policy: credentials only go to `*.cursor.sh|cursor.com|cursorvm.com`;
  `GROK_BOT_ALLOW_ANY_GATEWAY=1` disables the check — Patchbay never sets it.

## MCP preset

The npm package ships the stdio server at
`<pkg>/dist/mcp/mcp-grok-bot-<hash>.mjs` (per-build hash, so resolve it by glob
at preset time, never hardcode it) with env `AGENT_BUNDLE_PLUGIN_ROOT=<pkg>/dist`.
Upstream's own `dist/mcp.json` is:

```json
{"mcpServers":{"grok-bot":{"command":"node","args":["mcp/mcp-grok-bot-b8c2461e.mjs"],
 "cwd":"${PLUGIN_ROOT}","env":{"AGENT_BUNDLE_PLUGIN_ROOT":"${PLUGIN_ROOT}"},"type":"stdio"}}}
```

The server exposes `gbot_send` and `gbot_thread` (plus Codex-bridge tools that
are inert without a Codex daemon), so any Patchbay Code session — the built-in
agent or an ACP agent — can hand work to a Grok Bot and read the reply.

## Chat integration

A conversation can be a Grok Bot thread instead of a provider's model:

- `conversations.kind` is `llm` (the default) or `gbot`; `gbot_target` names what `gbot`
  addresses — a roster id, or a name the user typed — and the title carries the readable
  roster name. `kind` and `gbot_target` sync across the mesh so every node shows the
  conversation correctly; `gbot_cursor` (the last thread entry this node read) is node-local,
  like the providers' local paths.
- Sending runs `gbot send`, then polls `gbot thread --after <cursor> --json --full` on a
  1s→8s backoff. User entries other than the send echo are inserted as messages. Assistant
  entries stream through the existing `ChatEvent` channel and accumulate in one assistant
  message, which is saved before advancing the cursor.
- A turn ends when the thread goes quiet twice after a reply, at a three-minute deadline, or
  on cancel: the turn registers a token with `ChatManager`, so `cancel_chat` and mesh
  cancellation work exactly as for a model reply. A CLI poll failure is a status line with
  backoff, not a dead turn.
- A turn or catch-up with no local cursor primes it with `thread --limit 1` and imports no
  history. A turn does this before sending. Our own send coming back as an entry is skipped
  by matching role and text. A `gapReset` answer (the cursor expired) is not
  imported — only its cursor is taken — because a bounded snapshot could duplicate messages
  already here.
- Opening a conversation runs one catch-up poll (`gbot_refresh`), which inserts new entries
  when a local cursor exists. Sends and catch-up polls share a per-conversation lock, and
  catch-up returns immediately if the lock is held. The roster (`gbot bots list` +
  `groups list`) backs the target picker reached from Menu → *New Grok Bot chat…* or the
  command palette; a typed name works even when the roster cannot be read.
- **Success shapes for `bots list`, `groups list` and `thread` are assumed, not observed**
  (no Grok Bot account was available): the parsers accept every shape the documented fields
  allow — a top-level array, or an object under `bots`/`groups`/`items`/`entries`/… — and
  fail loudly on anything else. The *failure* shapes are observed:
  `{"error":{"code":…,"message":…}}` on stdout with exit 1, and for `send`,
  `{"delivery":"rejected","error":…,"exitCode":1}` (judged by the document, not the exit
  code).
- Not covered yet: the phone app (the remote backend does not serve these commands),
  attachments (refused in the UI), and regenerate (there is no model to re-run — edit and
  resend still works as another send).

## Limits and risks

- The gateway and the app's session format are not a public API; upstream
  churn can break us. Mitigation: every call goes through `gbot`, pinned by the
  managed install, with `gbot doctor` surfaced as the failure explainer.
- `gbot` runs on a desktop machine only — the Grok Bot box has no transport of
  its own, and Patchbay Remote (Android) cannot run it. Chat-side features are
  therefore desktop-node services that phones follow over the mesh.
- Polling `gbot thread --after` is a limit-only gateway request and cheap, but
  still needs backoff: Poll on send, on window focus, and on an interval with a
  floor (never tighter than a few seconds), not a hot loop.
- Local history in `~/.grok-bot-cli/history.jsonl` is opt-in upstream
  (`GROK_BOT_HISTORY=on`); Patchbay keeps its own transcript and does not set
  it.
