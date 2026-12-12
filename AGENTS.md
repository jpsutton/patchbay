# Agent notes for Patchbay

Instructions for coding agents working in this repository. Background is in
[README.md](README.md) and [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Build and check

Pull requests go into `staging`, never `release`.

```sh
pnpm install
pnpm tauri dev                  # run the desktop app
pnpm build                      # typecheck + frontend build
pnpm selftests                  # every selftest in scripts/
pnpm test:rpc
scripts/ci/check.sh             # static checks: shellcheck, versions, PKGBUILD
python3 scripts/check_agents_md.py   # lint this file
(cd src-tauri && cargo test --lib --locked --features ipc-test)
(cd crates/patchbay-llm && cargo test --locked)
(cd crates/patchbay-agent && cargo test --locked)
```

Tests against the mock model (`scripts/mock-llm.py`) are in
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md); CI runs them all from
`.github/workflows/checks.yml`.

## Testing beside an installed Patchbay

To try a build without touching the Patchbay you use, use the scratch rig:
[docs/scratch-build.md](docs/scratch-build.md) and `scripts/scratch_rig.py`.
macOS only.

```sh
python3 scripts/scratch_rig.py run "src-tauri/target/debug/bundle/macos/Patchbay Scratch.app"
python3 scripts/scratch_rig.py run --hold "src-tauri/target/debug/bundle/macos/Patchbay Scratch.app"
python3 scripts/scratch_rig.py gateway --help   # headless mesh node for phone tests
```

Build the scratch app first as the doc shows. Never launch the scratch app any
other way, including from `/Applications`: only the rig isolates its data,
keychain and environment and cleans up after it.
