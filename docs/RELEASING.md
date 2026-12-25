# Releasing Patchbay

One procedure for cutting release `X.Y.Z`. [DEVELOPMENT.md](DEVELOPMENT.md#branches-and-releases) explains the branches and what each workflow builds; this page is the order to do things in.

Releases are cut on a maintainer's go, not on an agent's own judgement. Who may say go, and what evidence a release candidate needs, are the maintainers' decision and are not set by this page.

The commands assume a clone of `jpsutton/patchbay` with `gh` signed in, and `X.Y.Z` replaced by the new version.

## 1. Readiness

```sh
git fetch origin --tags --prune
gh pr list --base release --state open        # must be empty: no release is in flight
git tag --sort=-creatordate | head -n 3       # the last release; nobody tagged a newer one
scripts/ci/version.sh                         # the version staging holds now
git log --format='- %s' origin/release..origin/staging   # what would ship
```

Stop if a release PR is open or the list of what would ship is empty.

See whether the pinned Claude and Codex adapters are behind npm, since new models arrive with them:

```sh
python3 scripts/release/adapter_pins.py
```

It exits 0 when both are current, 1 when one is behind and 2 when one could not be checked; 2 does not mean current. It blocks nothing. A bump is a change of its own with its own tests, not part of the release PR.

Pull requests into `staging` skip the heavy CI jobs, so check the staging head on Linux before going further. The gate needs Docker and must run on a fresh detached worktree:

```sh
git worktree add --detach ../patchbay-rc origin/staging
python3 scripts/ci/linux_gate.py --repo ../patchbay-rc
git worktree remove ../patchbay-rc
```

It must print `linux: PASS <secs>s tree <sha> clean content <digest>` with `<sha>` equal to `git rev-parse origin/staging`. A `dirty` tree or a failure means the candidate is not ready.

## 2. Bump the version

```sh
git switch -c chore/version-X.Y.Z origin/staging
python3 scripts/release/bump_version.py X.Y.Z
```

The script refuses a dirty tree or files that disagree about the current version, rewrites the 15 files that hold the version (listed at its top), checks each `Cargo.lock` with `cargo metadata --locked --offline`, and prints what changed. In the lockfiles only Patchbay's own packages change. Expect 15 changed files; anything else is a reason to stop.

```sh
git commit -am "chore: bump version to X.Y.Z"
git push -u origin chore/version-X.Y.Z
gh pr create --base staging --title "chore: bump version to X.Y.Z" --body "Version X.Y.Z in the 15 files that hold it (scripts/release/bump_version.py)."
gh pr merge --squash --auto --match-head-commit "$(git rev-parse HEAD)"
```

`staging` requires the `changes` check, so `--auto` merges once it passes. Wait for the merge before the next step.

## 3. Open the release pull request

Repeat the two `gh pr list` / `git tag` checks from step 1: stand down if someone else opened a release meanwhile.

```sh
git fetch origin
body=$(mktemp)
{
  echo "Release X.Y.Z."
  echo
  echo "## Release notes"
  echo
  echo "<what changed for users, behaviour changes first; replace this line>"
  echo
  echo "## Commits"
  echo
  git log --format='- %s' origin/release..origin/staging
} > "$body"
# Edit "$body" now: write the release notes, drop the placeholder line.
gh pr create --base release --head staging --title "Release X.Y.Z" --body-file "$body"
```

The text under `## Release notes` (up to the next `## ` heading) is published as-is, on top of GitHub's generated "What's Changed" list, by `release.yml`. Write it for users and put behaviour changes first; there is no manual edit of the release afterwards. A body without that section gives generated notes only. Keep `## Commits` below it, since the commit list is not published.

## 4. Wait for the checks

```sh
gh pr checks <number> --watch --interval 60
```

The pull request runs `checks.yml` and `build.yml`; the build takes about 90 minutes. Merge only when every job is green, macOS and Windows included. `release.yml` itself only insists on `linux-packages` and `arch` and ships the other platforms "if they built", so a release merged with a red macOS job goes out without the macOS packages.

If a check fails, read its log first (`gh run view <run-id> --log-failed`):

- **Infrastructure flake**: a download, a runner or a service failed, not the code. Seen on 0.28.0: `android-speech` failed with an `IOException` in Robolectric's `MavenArtifactFetcher`. Rerun only the failed jobs: `gh run rerun <run-id> --failed`. The same job failing twice in the same way is not a flake.
- **Real failure**: fix it with a normal pull request into `staging`. The release pull request picks up the new staging head and runs everything again. Update its body if the list of commits changed.

Never push to `staging` or `release` directly, and never push an empty commit to restart the checks.

## 5. Merge with a merge commit

```sh
sha=$(gh pr view <number> --json headRefOid -q .headRefOid)
gh pr checks <number>                         # every check green, on $sha
gh pr merge <number> --merge --match-head-commit "$sha"
```

**Create a merge commit only; never squash or rebase.** `release.yml` reads the merge commit's second parent to find the pull request's build, and fails on anything else. Squash is the habit from `staging` pull requests, which is what makes this the easy mistake.

## 6. What `release.yml` does

The merge is a push to `release`, which starts `release.yml`. It does not build anything. It:

1. finds the `build.yml` run of the pull request's head (the second parent), waits for it to finish and requires `linux-packages` and `arch` to have succeeded;
2. refuses if `vX.Y.Z` is already a tag, or if `release` differs from the merged staging head;
3. downloads that run's artifacts, signs the phone app's APK, writes and signs `latest.json` (the in-app updater's feed), and signs every file with the release key;
4. tags `vX.Y.Z` on the merge commit and creates the GitHub Release "Patchbay X.Y.Z" with the pull request's `## Release notes` section on top and GitHub's generated notes below;
5. notifies the pacman repository and updates the apt and F-Droid repositories on GitHub Pages.

```sh
gh run list --workflow release.yml --limit 1
gh run watch <run-id> --exit-status
```

If `release.yml` fails, stop. Do not push to `release`, move or delete the tag, or merge again to retry: a half-published release (tag pushed, release missing, or the reverse) needs a maintainer's decision. Report the failing step and its log.

## 7. Verify the published release

```sh
git fetch origin --tags
git rev-parse vX.Y.Z^{commit} origin/release          # the same commit twice
gh release view vX.Y.Z --json tagName,isDraft,assets -q '.tagName, .isDraft, (.assets[].name)'
curl -fsSL https://github.com/jpsutton/patchbay/releases/latest/download/latest.json
```

Expect:

- the tag on the head of `release`, and the release not a draft;
- `SHA256SUMS`, `SHA256SUMS.sig`, `patchbay-signing-key.asc`, and a `.sig` beside every package;
- Linux: `.deb`, `.rpm`, AppImage and Arch `.pkg.tar.zst` for both `Patchbay` and `patchbayd`; plus, when they built, the arm64 `.deb`s, the Windows `-setup.exe` and `.msi`, the macOS `.dmg` and `.app.tar.gz`, and `patchbay-remote-X.Y.Z-arm64.apk`. Compare with the previous release's list (`gh release view <previous tag> --json assets -q '.assets[].name'`); a missing platform has a `::warning::` in the `release.yml` run saying why;
- `latest.json` and `latest.json.sig` among the assets, and the downloaded `latest.json` with `"version": "X.Y.Z"`. Without it installed apps do not see the update.

Record the run's conclusion, the tag and the asset list wherever the release was requested.
