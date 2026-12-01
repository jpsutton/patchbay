#!/usr/bin/env python3
"""Check or bump the app version in every file that holds it (docs/RELEASING.md).

    bump_version.py --check   print the version; exit 1 if the files disagree
    bump_version.py X.Y.Z     rewrite every file, then verify the lockfiles

Tests: python3 -m unittest scripts/release/test_bump_version.py
"""
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CRATES = [
    "src-tauri",
    "remote/src-tauri",
    "remote/plugin",
    "crates/patchbay-agent",
    "crates/patchbay-llm",
    "crates/patchbay-mesh",
]
# remote/plugin has no lockfile of its own: remote/src-tauri's covers it.
LOCK_DIRS = [c for c in CRATES if c != "remote/plugin"]
JSON = ["package.json", "src-tauri/tauri.conf.json", "remote/src-tauri/tauri.conf.json"]
PKGBUILD = "packaging/linux/arch/PKGBUILD"
FILES = JSON + [f"{c}/Cargo.toml" for c in CRATES] + [f"{c}/Cargo.lock" for c in LOCK_DIRS] + [PKGBUILD]

VERSION = r"[0-9]+\.[0-9]+\.[0-9]+"
# One capture group around the version, so the same pattern reads and rewrites.
JSON_RE = re.compile(r'(?m)^  "version": "([^"]*)",$')
TOML_RE = re.compile(r'(?m)^\[package\]\n(?:(?!\[).*\n)*?version = "([^"]*)"')
PKGBUILD_RE = re.compile(r"(?m)^pkgver=(.*)$")
# In a lockfile, the repo's own packages are the ones without a `source` line.
LOCK_RE = re.compile(r'\[\[package\]\]\nname = "[^"]+"\nversion = "([^"]*)"\n(?!source = )')


def pattern(file):
    if file.endswith(".lock"):
        return LOCK_RE
    if file.endswith(".toml"):
        return TOML_RE
    return PKGBUILD_RE if file == PKGBUILD else JSON_RE


def found(root):
    """{file: versions found in it}: one each, except lockfiles (one per own package)."""
    out = {}
    for file in FILES:
        got = pattern(file).findall((root / file).read_text())
        if not got or (len(got) > 1 and not file.endswith(".lock")):
            raise SystemExit(f"{file}: expected a version, found {got}")
        out[file] = got
    return out


def current(root):
    """The one version every file holds; exits naming the files if they disagree."""
    versions = found(root)
    distinct = {v for got in versions.values() for v in got}
    # The version becomes a tag and file names in release.yml: nothing but X.Y.Z gets through.
    if len(distinct) != 1 or not re.fullmatch(VERSION, min(distinct)):
        lines = "\n".join(f"  {f}={','.join(sorted(set(got)))}" for f, got in versions.items())
        raise SystemExit(f"version mismatch, or not X.Y.Z:\n{lines}")
    return versions["package.json"][0]


def rewrite(root, new):
    for file in FILES:
        path = root / file
        # Replace the captured version only, not other text of the match that happens to equal it.
        text = pattern(file).sub(lambda m: m.string[m.start(0):m.start(1)] + new + m.string[m.end(1):m.end(0)], path.read_text())
        path.write_text(text)


def bump(root, new):
    if not re.fullmatch(VERSION, new):
        raise SystemExit(f"not a version (X.Y.Z): {new}")
    dirty = subprocess.run(
        ["git", "status", "--porcelain"], cwd=root, check=True, capture_output=True, text=True
    ).stdout
    if dirty:
        raise SystemExit(f"working tree is not clean:\n{dirty}")
    old = current(root)
    if new == old:
        raise SystemExit(f"already at {old}")
    rewrite(root, new)
    if current(root) != new:
        raise SystemExit("rewrite did not take; check `git diff`")
    for d in LOCK_DIRS:
        # --locked fails if cargo would change the lockfile, so it proves the edit is complete.
        cmd = ["cargo", "metadata", "--manifest-path", f"{d}/Cargo.toml", "--locked", "--offline", "--format-version", "1"]
        run = subprocess.run(cmd, cwd=root, capture_output=True, text=True)
        if run.returncode:
            raise SystemExit(f"{d}/Cargo.lock does not verify (undo with `git checkout -- .`):\n{run.stderr}")
    print(f"{old} -> {new}")
    print(subprocess.run(["git", "status", "--porcelain"], cwd=root, check=True, capture_output=True, text=True).stdout, end="")


def main(argv):
    if len(argv) != 1 or argv[0] in ("-h", "--help"):
        raise SystemExit(__doc__)
    if argv[0] == "--check":
        print(current(ROOT))
    else:
        bump(ROOT, argv[0])


if __name__ == "__main__":
    main(sys.argv[1:])
