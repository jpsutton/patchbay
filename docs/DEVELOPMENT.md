# Developing Patchbay

Notes for working on Patchbay itself. For what the app does and how to install it, see the [README](../README.md).

## How the Code agent and the LLM client are built

Patchbay owns both. Two crates in `crates/` do the work, and the app wires them in:

| Piece | Where |
| --- | --- |
| LLM client: one conversation model over OpenAI Chat Completions, OpenAI Responses, Anthropic Messages and Gemini; streaming, retries, tool calls, reasoning, prompt caching | `crates/patchbay-llm` |
| Coding agent: an ACP server with the prompt, tools, permissions, MCP client, plan mode, compaction, rewind and session store | `crates/patchbay-agent` |
| The app's side of that agent: providers, keys and settings for it | `src-tauri/src/code/native.rs` |
| ACP client for every agent, built in or external | `src-tauri/src/code/acp.rs`, on `agent-client-protocol` 0.10.4 |

The built-in agent runs inside the app and talks ACP to `acp.rs` over an in-memory pipe, so permissions, MCP settings, mesh relay, usage and the whole Code UI treat it like any other agent. `docs/design/harness.md` describes its design. External agents (Claude Code, OpenCode, Cursor CLI, Kilo Code, Codex, Grok Build) are spawned as child processes; `docs/design/agents.md` covers them. A Grok subscription (SuperGrok, X Subscription, Grok Team) works as a login for providers and for Grok Build; `docs/design/grok-login.md` covers it.

### Grok Build

Grok Build is no longer part of the build. If `grok` is on `PATH` (or set in Settings → Coding agents), it runs as an external agent like the others. For that, Patchbay gives it a private `GROK_HOME` at `<app data>/grok` and generates `config.toml` there from your Patchbay providers (`code/grok_config.rs`). API keys never touch that file: each key goes to the child process as an environment variable, which the config references with `env_key` (Bearer auth) or `env_http_headers` (`x-api-key`). The generated config also turns off telemetry, remote catalog fetches, auto-update and the leader daemon, limits the model picker to Patchbay-defined models (`pb-*`), and writes `[compat.claude]` from Settings → "From your Claude Code setup".

## Requirements

- Rust (stable; tested with 1.99).
- Node 20+ and pnpm.
- The Tauri 2 system dependencies. On Linux this means webkit2gtk-4.1 (see the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)).

## Build and run

```bash
pnpm install
pnpm tauri dev
```

For a release bundle, run `pnpm tauri build`.

To test a build beside the Patchbay you use (macOS), see [scratch-build.md](scratch-build.md).

Open **Settings** to add a provider. Presets are available for OpenAI, Anthropic, OpenRouter, Ollama and LM Studio. Then fetch or type model ids, and pick a default model.

### The headless daemon

`cargo build --bin patchbayd --no-default-features --features web` builds `patchbayd` without Tauri. Commands are plain functions in `lib.rs`, listed once in `api.rs`. The window reaches them through a custom Tauri invoke handler, and browsers through the daemon's WebSocket, where `src/lib/webBackend.ts` stands in for Tauri's IPC. Desktop-only commands (quick entry, writing exports) stay `#[tauri::command]`s in `desktop.rs`. Views check `isWeb()` (`src/lib/platform.ts`) for what a browser lacks: native dialogs, local file paths, window controls.

To try it, `pnpm build`, then `target/debug/patchbayd --data-dir /tmp/pb --listen 127.0.0.1:4477` from `src-tauri`, and open the printed address. Use a scratch `--data-dir`: only one Patchbay may use a data folder at a time.

## Testing without a real provider

`scripts/mock-llm.py` is a mock server that speaks OpenAI Chat Completions, OpenAI Responses, Anthropic Messages and Gemini. It rejects non-standard per-message fields as strictly as Fireworks does, and echoes back what the model received: the text, the number of images and the names of attached files.

When the request includes tools, the mock also triggers tool calls. Put `!run` in the prompt for a shell call, `!edit` for a file edit, `!ask` for a multiple-choice question, `!search` for a web search (it also serves Brave's API with the key `brave-test-key`), and `!task`, `!par`, `!bg`, `!fork`, `!named`, `!msg` and `!wt` for the subagent kinds. `!tools` lists the tool names it was offered.

`scripts/mock-mcp.py` is a minimal stdio MCP server with one `pb_echo` tool. It is used by the MCP smoke test.

```bash
scripts/mock-llm.py --port 8765 &
cd src-tauri
cargo test --lib                              # unit tests
cargo test --lib smoke -- --ignored           # chat, title generation, the built-in agent through the Code tab: edit, permission, rewind, MCP, resume
PATCHBAY_SMOKE_KIND=openai cargo test --lib smoke_code -- --ignored
(cd ../crates/patchbay-llm && cargo test -- --ignored)     # all four wire formats, tool round trips
(cd ../crates/patchbay-agent && cargo test -- --ignored)   # the agent over ACP: every wire format, plan mode, compaction, rewind, questions, subagents
```

To drive the built-in agent by hand over stdio, build `crates/patchbay-agent` and run `patchbay-agent` with `PATCHBAY_AGENT_MODELS` pointing at a JSON list of models (see `src/main.rs`).

The other coding agents (Claude Code, OpenCode, Cursor CLI, Kilo Code) have live tests that run against the copies installed on your machine, with your own sign-ins. Agents that aren't installed are skipped:

```bash
cargo test --lib agents_live -- --ignored --nocapture        # start, list models, switch model, resume
PATCHBAY_LIVE_PROMPT=opencode,claude-code cargo test --lib agents_live -- --ignored --nocapture   # also one tiny prompt each
```

To try the UI alone in a browser, run `pnpm dev` and open http://localhost:1420. Outside Tauri, a dev-only in-memory fake backend (`src/dev/fakeBackend.ts`) stands in for Rust. Add `?mesh=1` to the URL to start as a member of a fake four-computer mesh, with a pending join request, sessions running on other computers (one of them offline) and a chat reply streaming in from another computer.

Add `?limits=1` to preview reported usage limits in the desktop session list. For the phone list,
run `pnpm dev:remote` and open `http://localhost:1424/remote.html?limits=1`.

The mesh's end-to-end tests run real nodes over WebSocket on localhost: `cargo test --lib mesh`.

### Narrow-pane layout check

For work on rows that sit under the transcript in a split with narrow panes (queued messages, the usage line, the composer, the working line), `scripts/e2e-layout-measure.mjs` measures the real page: with `pnpm dev` running, `node scripts/e2e-layout-measure.mjs` opens it in headless Chrome, puts four sessions side by side, injects a busy pane with queued agent messages and nine-digit token totals, and at 180, 250, 340 and 500 px a pane reports what ends past its pane's right edge. It fails (exit 1) on any layout problem and on a failed or empty measurement: a probe that finds nothing, a pane or width that is missing, injected state that is not on screen. The rules are in `scripts/layout-assert.mjs`, tested without a browser by `scripts/layoutAssert.selftest.mjs` (part of `pnpm run selftests`). `--plant empty|noprobe|overflow` breaks the measurement or the layout on purpose and must exit 1; `--self-test` runs the clean measurement and every plant. When a change renames a selector the script uses, it fails loudly; update the script with the change. It also finds the header's mode and approval controls (`CodeView`'s `modeControl` and `approvalControl`) in each pane, and in a lone un-split pane at 900, 720, 600 and 480 px, both with the shared chip's minimum width and with it taken off, and fails when the header overflows or a control runs past the pane edge (from 250 px a pane, 720 px alone), two controls overlap, a control is squeezed under 40 px, or the floor makes any of that worse than the same pane without it. Known, reported and not failed: at 180 px a pane the Approvals control (232 px, it does not shrink) runs past the pane, and a lone pane at 600 and 480 px overflows its header; both happen with and without the floor. Not in CI: only the rules (`layoutAssert.selftest`, in `pnpm run selftests`) gate a push; the browser run is by hand. Chromium only. Deliberately NOT asserted: usage totals clipped by a few pixels (`totalsClipped`; they no longer reach the ring or leave the pane), the timer after the working-line label (it truncates in narrow panes by design; only the label is asserted), and the composer chip row's collision with itself (pb-20261109-17). The usage cost is asserted both ways at the width where the measured clean tree switches it (shown from a pane of about 300 px, hidden under it).

## Debugging a reply stream that breaks

When a provider's stream ends in an error (for example `stream error: error decoding response body`), the error message now carries the whole cause chain, the HTTP version, the `content-encoding` and `transfer-encoding` headers, how many chunks and bytes arrived and how long that took, and the start of the event it was in the middle of. The same text goes to the log at `warn` level, so it shows up in the session's `.jsonl` (`error` field) and on stderr.

To see the raw bytes too, start Patchbay with `PATCHBAY_LLM_DEBUG=1`. Every reply that fails (a broken stream, an idle timeout, a reply the parser rejects) keeps its response headers and raw body in `<temp dir>/patchbay-llm-debug/` (`/tmp/patchbay-llm-debug/` on Linux), and the error message names the file. Set the variable to a folder path to use that folder instead. A reply that succeeds or is cancelled leaves no file. The files contain the model's output and are readable by their owner only, so delete them when you are done. `0`, `false`, `off` or an empty value turn the capture off.

Error text from a provider, the chat client (`patchbay-llm`: the chat error, the session request log and the synced `messages.error`), speech, Grok, Cursor, Claude Code login, Brave Search or MCP server shows the HTTP status and the short error code or type the response names, never its body: a server that echoes a credential would put it in your errors and logs. To see the raw (clipped) body while diagnosing locally, start Patchbay with `PATCHBAY_DEBUG_ERROR_BODIES=1`. It logs a warning the first time a body is shown, and the bodies can expose secrets, so leave it off otherwise. The chat client reads context overflow, `Retry-After` hints and the Grok subscription hint from the body before dropping it, and keeps them as typed fields on the error. Error rows stored before this change are not rewritten.

To see the raw token counters of an OpenAI Responses reply (for a prompt-cache diagnosis), start Patchbay with `PATCHBAY_DEBUG_USAGE=1`. Each `response.completed` usage object prints one line with `input_tokens`, `output_tokens`, `total_tokens` and `input_tokens_details`; a missing details object prints as `input_tokens_details=absent`, so it cannot be mistaken for a present object with `cached_tokens=0`. Only counters are printed, never message text. It is off unless set to `1` or `true`.

## Layout

```
src-tauri/src/
  lib.rs            commands + state, shared by the app and the daemon
  api.rs            command dispatcher: name + JSON args, for Tauri IPC and the daemon's WebSocket
  web.rs            patchbayd's HTTP/WebSocket server for the browser UI (feature `web`)
  bin/patchbayd.rs  the headless daemon (docs/headless.md)
  db.rs             SQLite schema (providers, models, conversations, messages, attachments, code sessions)
  providers.rs      keyring secrets, /models discovery, mapping to patchbay-llm's Config
  chat.rs           Chat streaming over patchbay-llm
  attachments.rs    ingest/sniff/store; images downscaled, PDFs text-extracted (pdf_oxide) with page-render fallback
  code/agents.rs    coding agent backends: finding, launching and configuring each one
  code/native.rs    the host of the built-in agent (providers, keys, settings)
  code/grok_config.rs  config.toml rendering for an external Grok Build (Grok-specific)
  code/acp.rs       ACP client (one agent process per code session, LocalSet thread)
  code/mcp.rs       MCP server settings -> ACP `mcpServers` (secrets in the keyring)
  code/permissions.rs  "always allow" rules matched against ACP tool calls
  desktop.rs        Tauri entry point, tray icon, quick-entry window and its global shortcut (feature `desktop`)
  files.rs          project file listing for @-mentions (honors .gitignore)
  terminal.rs       PTY shells (portable-pty)
src/                React + TypeScript UI (Vite, Tailwind, zustand, react-markdown + shiki, xterm.js)
crates/            patchbay-llm (LLM client), patchbay-agent (coding agent), patchbay-mesh (mesh protocol)
scripts/            mock-llm.py, mock-mcp.py, ci/, package-daemon.sh
```

## Known limitations (technical)

- PDFs reach models other than Anthropic's and Gemini's as extracted text. Pages without extractable text are sent as images, up to 20 pages.
- Chat has no tools yet, so MCP servers apply to the Code tab only.
- Global shortcuts may not reach apps on Wayland desktops. The tray icon needs a StatusNotifier host on Linux.
- Office formats (docx/xlsx/pptx), packaging/signing and auto-update are out of scope for this POC.

## Branches and releases

- `staging` is the default branch. Work goes on a feature branch (`feat/…`, `fix/…`, `chore/…`) and merges into `staging` by pull request.
- `release` only takes pull requests from `staging`. Merge them with **Create a merge commit**.
- Pull requests into `release` run `checks.yml`: static checks (`scripts/ci/check.sh`, actionlint), the frontend build, the third-party notices check, the Rust unit tests and the end-to-end tests of the LLM client and the agent against the mock model. Pull requests into `staging` run the same workflow but skip every heavy job (`staging` collects many changes, and those checks run once on the release PR); the static checks still run on them, unless the PR only touches docs.
- Every night `windows-nightly.yml` runs the Windows tests on the head of `staging`, skipping a commit whose nightly already passed, and reports a failing run as a comment on the public issue *Windows tests fail on staging*, which it closes once they pass.
- Pull requests into `release` also run `build.yml`, which builds every package: `.deb`, `.rpm` and AppImage, an Arch package, and best-effort Debian 12 arm64 `.deb`s (built in a `debian:12` container on a native arm64 runner), Windows (NSIS, MSI) and macOS (DMG) builds. Run it by hand with workflow_dispatch to test the build on any branch.
- Merging into `release` runs `release.yml`. It reuses the pull request's build artifacts, signs each one with the release key, adds the Debian arm64 `.deb`s to the signed apt repository on GitHub Pages (`/apt`, same key), tags `v<version>` and creates the GitHub Release. The [jpsutton pacman repository](https://github.com/jpsutton/arch-repo) then picks up the Arch packages: within the hour, or at once when the `ARCH_REPO_DISPATCH_TOKEN` secret lets the release notify it. The Debian arm64, Windows and macOS packages ship only if they built.
- CI pins shellcheck (`SHELLCHECK_VERSION` and `SHELLCHECK_SHA256` in the `static` job's Install tools step of `checks.yml`). To bump it, change both (sha256 of the release's `shellcheck-vX.Y.Z.linux.x86_64.tar.xz`), fix any new warnings in the same PR, and check the `shellcheck --version` line in the job log.
- Every release needs a new version. `scripts/ci/version.sh` checks that every file holding it agrees. [RELEASING.md](RELEASING.md) is the step-by-step procedure for cutting a release.

The signing key's public half is `packaging/patchbay-signing-key.asc`. Its private half is the `PATCHBAY_GPG_KEY` repository secret.

## License and third-party notices

Patchbay is Apache-2.0 (`LICENSE`, `NOTICE`). After changing Rust or npm dependencies, run `pnpm notices` and commit the updated `THIRD_PARTY_NOTICES.md`; CI fails when it is stale.
