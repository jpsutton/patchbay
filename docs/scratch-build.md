# Scratch build: run a Patchbay beside the live one

A scratch build is the desktop app with its own identity, so testing it cannot touch the data of
the Patchbay you use. Tauri derives the data folder, the WebKit store and the Launch Services
identity from `identifier`; `src-tauri/tauri.scratch.conf.json` overrides it at build time and
needs no product code for that part.

```sh
pnpm tauri build --debug --bundles app --config src-tauri/tauri.scratch.conf.json
# -> src-tauri/target/debug/bundle/macos/Patchbay Scratch.app
python3 scripts/scratch_rig.py run "src-tauri/target/debug/bundle/macos/Patchbay Scratch.app"
python3 scripts/scratch_rig.py run --hold "src-tauri/target/debug/bundle/macos/Patchbay Scratch.app"  # live testing
```

`--hold` keeps the scratch app open until you quit it or stop the rig (Ctrl-C, SIGTERM, or closing
the terminal), then runs the same checks and teardown. Teardown kills the app's process group and
every process below it (agents and terminals it started in groups of their own); the rig fails if
any survives. Its output
goes to a private (0600) temp log that teardown deletes. Teardown deletes the scratch data folder, so providers set up in
scratch do not survive between runs.

The rig launches scratch with its own Claude login: `CLAUDE_CONFIG_DIR=~/.claude-patchbay-scratch`,
which lives outside the teardown and so persists. Claude providers left on the default config
directory, and Claude Code sessions started from scratch, use that login, never the live app's.
That matters because OAuth refresh tokens are single-use and nothing locks a refresh across two
apps: a scratch app refreshing the live login at the same moment as the live app can spend the
refresh token and force a new `claude` sign-in. Sign the scratch login in once:

```sh
CLAUDE_CONFIG_DIR=~/.claude-patchbay-scratch claude   # then /login
```

Without it the rig warns and continues; Claude providers in scratch then fail instead of using the
live login. The rig passes scratch an allowlisted environment (`PATH`, `HOME`, `USER`, `LOGNAME`,
`SHELL`, `TMPDIR`, `TERM`, `LANG`, `LC_*`, `__CF_USER_TEXT_ENCODING`) and nothing else, so an agent
running inside the live app cannot pass its identity, API keys (`GH_TOKEN`, `AWS_*`,
`OPENAI_API_KEY`, ...), ssh-agent socket, `NODE_OPTIONS` or messaging address into scratch.
`gateway` mode uses the same environment. Launching the scratch app any other way skips all of this.

What the overlay sets: `identifier` `dev.patchbay.scratch`, `productName` `Patchbay Scratch`, and
`plugins.updater.endpoints` `[]` so it can never update itself into a real release.

What the product code does for a non-default data folder (the app's default is
`default_data_dir()`, which keeps the real identifier on purpose so a daemon can take over):

- Provider, MCP and web-search keychain accounts get a `#<scope>` suffix, as the mesh secrets
  already did (`providers::set_keyring_scope`, called from `open_locked_state`).
- On the first start of a non-default folder, the unscoped entries its own database refers to
  (provider keys and extras, MCP secrets, the web-search key) are COPIED to the scoped names, once
  (`keyring.unscoped_copied` in its settings). Originals are never deleted, since the default app
  may own them; removing old unscoped entries is the user's choice. Writes are scoped from the start.
- The artifact share server takes a port of its own (47000-47999, derived from the folder) instead
  of 4420, so it cannot take the port from the live app if that one is down.

Rules for running one:

- Launch it by full path, never from `/Applications`; `scratch_rig.py` runs `lsregister -u` at
  teardown so URL-scheme handling cannot be hijacked.
- Use the native `patchbay` agent with a scratch-scoped provider key, or a Claude login provider
  through the rig (above). Known limit: scratch keeps the real `HOME`, so Grok (`~/.grok`),
  Antigravity (`~/.gemini`), Codex and Cursor still read, and can refresh, the LIVE accounts, as
  does a Claude provider pointed at an explicit live config dir. The login keychain is shared too
  (same macOS user): this is cooperative isolation, not a sandbox.
- `scratch_rig.py` reads metadata only: sizes and mtimes of the live data folder and hashed
  account names of the unscoped keychain entries, never a value. The live app writes its own
  database while it runs, so mtimes are reported, not gated; the gates are that the scratch process
  holds no file under the live folder, the unscoped keychain lines are unchanged, and teardown
  leaves nothing named `dev.patchbay.scratch`.
- On macOS all of a data folder's secrets live in ONE keychain item, `secrets-v1` (`secrets-v1#<scope>`
  for a scratch folder). Tests never touch a real keychain: under `cfg(test)` the keychain is an
  in-memory map, and `the_combined_item_is_named_per_data_folder` checks the naming.
