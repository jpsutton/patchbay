#!/usr/bin/env python3
"""Lint AGENTS.md, the instructions every coding agent reads in this repo.

    python3 scripts/check_agents_md.py

AGENTS.md is public and read by every contributor's agent, so it may only name things the repo
ships. Fails (exit 1, one line per problem) on:

- personal or machine-specific content: `~/`, `/Users/`, `.hub`, `mcp__`, `agent-bootstrap:`,
  UUID-shaped session ids, and lines starting with `@` (an import in some agents' syntax);
- content a reviewer cannot see in the rendered file: HTML comments, invisible (Cf) characters;
- a backticked repo-relative path that does not exist or leaves the repo (`..`);
- AGENTS.md being a symlink;
- a tracked CLAUDE.md or CLAUDE.local.md anywhere (including .claude/CLAUDE.md): Claude Code
  reads AGENTS.md only when no CLAUDE.md exists, so one would silently hide this file.

Tests: python3 -m unittest scripts/test_check_agents_md.py
"""
import re
import subprocess
import sys
import unicodedata
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FORBIDDEN = [
    ("home-relative path", re.compile(r"~/")),
    ("absolute home path", re.compile(r"/Users/")),
    ("personal hub path", re.compile(r"\.hub\b")),
    ("MCP tool name", re.compile(r"mcp__")),
    ("bootstrap block", re.compile(r"agent-bootstrap:")),
    ("session id", re.compile(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", re.I)),
    ("@-import line", re.compile(r"^\s*@")),
    ("HTML comment (hidden in the rendered view)", re.compile(r"<!--")),
]
SHADOWING = {"claude.md", "claude.local.md"}
BACKTICKED = re.compile(r"`([^`\s]+)`")


def is_repo_path(span: str) -> bool:
    """A backticked span that names a repo-relative path, e.g. `scripts/ci/check.sh`."""
    return "/" in span and not span.startswith(("/", "-", "http:", "https:")) and not re.search(r"[<>*$]", span)


def outside_repo(span: str) -> bool:
    return ".." in span.split("/")


def problems(text: str, tracked: list[str], exists) -> list[str]:
    """Every problem in AGENTS.md `text`, given the tracked files and an exists(path) check."""
    out = []
    for n, line in enumerate(text.splitlines(), 1):
        for label, pattern in FORBIDDEN:
            if pattern.search(line):
                out.append(f"AGENTS.md:{n}: {label}: {line.strip()}")
        hidden = [c for c in line if unicodedata.category(c) == "Cf"]
        if hidden:
            out.append(f"AGENTS.md:{n}: invisible character U+{ord(hidden[0]):04X}")
        for span in BACKTICKED.findall(line):
            if is_repo_path(span) and outside_repo(span):
                out.append(f"AGENTS.md:{n}: path leaves the repo: {span}")
            elif is_repo_path(span) and not exists(span.rstrip("/")):
                out.append(f"AGENTS.md:{n}: path does not exist: {span}")
    for path in tracked:
        if path.rsplit("/", 1)[-1].lower() in SHADOWING:
            out.append(f"{path}: tracked CLAUDE file; Claude Code would ignore AGENTS.md")
    return out


def main() -> int:
    agents = ROOT / "AGENTS.md"
    if agents.is_symlink() or not agents.is_file():
        # A symlink would let edits to its target change what agents read, unreviewed.
        print("AGENTS.md is missing or a symlink; it must be a regular file")
        return 1
    tracked = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout.split("\0")
    found = problems(agents.read_text(encoding="utf-8"), tracked, lambda p: (ROOT / p).exists())
    for line in found:
        print(line)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
