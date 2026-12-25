#!/usr/bin/env python3
"""Say whether the npm adapters pinned in src-tauri/src/code/agents.rs are behind npm (docs/RELEASING.md).

    adapter_pins.py     one line per pin, then a summary; changes nothing

Exit 0: every pin is current or ahead. 1: one is behind. 2: one could not be checked, which is
not the same as current. A warning for whoever makes a release; it blocks nothing by itself.

Tests: python3 -m unittest scripts/release/test_adapter_pins.py
"""
import http.client
import json
import re
import sys
import urllib.error
import urllib.request
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
AGENTS_RS = "src-tauri/src/code/agents.rs"
PINS = ["CLAUDE_ACP_PACKAGE", "CODEX_ACP_PACKAGE"]
PIN = re.compile(r'(?m)^pub const (\w+): &str = "([^"]*)";$')
# `npx` takes name@version. A scoped name brings its own `@`, so the version follows the last one.
PACKAGE = re.compile(r"(@[^/@\s]+/[^/@\s]+|[^@\s/@]+)@(\d+\.\d+\.\d+)")
RELEASE = re.compile(r"\d+\.\d+\.\d+")
REGISTRY = "https://registry.npmjs.org"
TIMEOUT = 15
MAX_BYTES = 1 << 20
OK, BEHIND, AHEAD, UNKNOWN = "ok", "BEHIND", "ahead", "UNKNOWN"


def npm_latest(package):
    """The version npm's `latest` points at; raises when the answer cannot be known."""
    request = urllib.request.Request(f"{REGISTRY}/{package}/latest", headers={"Accept": "application/json"})
    with urllib.request.urlopen(request, timeout=TIMEOUT) as answer:
        body = answer.read(MAX_BYTES + 1)
    if len(body) > MAX_BYTES:
        raise ValueError(f"answer is over {MAX_BYTES >> 20} MB")
    data = json.loads(body)
    if not isinstance(data, dict) or not isinstance(data.get("version"), str):
        raise ValueError("npm's answer has no version")
    return data["version"]


def why(error):
    """A short reason for a failed lookup."""
    if isinstance(error, urllib.error.HTTPError):
        return f"HTTP {error.code}"
    if isinstance(error, urllib.error.URLError):
        error = error.reason
    return " ".join(str(error).split()) or type(error).__name__


def check(const, pin, lookup=npm_latest):
    """(status, label, line) for one pin: the value of `const` in agents.rs, or None when it is not there."""
    if pin is None:
        return UNKNOWN, const, f"{const}  {UNKNOWN}: not found in {AGENTS_RS}"
    found = PACKAGE.fullmatch(pin)
    if not found:
        return UNKNOWN, const, f"{const}  {UNKNOWN}: not a name@X.Y.Z pin ({pin})"
    name, pinned = found.groups()
    try:
        latest = lookup(name)
    except (OSError, ValueError, http.client.HTTPException) as error:
        return UNKNOWN, name, f"{name}  {UNKNOWN}: {why(error)}"
    if not isinstance(latest, str) or not RELEASE.fullmatch(latest):
        kind = "a pre-release" if isinstance(latest, str) and "-" in latest else "not X.Y.Z"
        return UNKNOWN, name, f"{name}  {UNKNOWN}: npm's latest is {kind} ({latest})"
    old, new = (tuple(int(n) for n in v.split(".")) for v in (pinned, latest))
    if old < new:
        return BEHIND, name, f"{name}  {BEHIND} {pinned} -> {latest}"
    if old > new:
        return AHEAD, name, f"{name}  {AHEAD} {pinned}, npm has {latest}"
    return OK, name, f"{name}  {OK} {pinned}"


def main(argv, lookup=npm_latest, out=print):
    """Print one line per pin and a summary; return the exit code."""
    if argv:
        raise SystemExit(__doc__)
    try:
        pins = dict(PIN.findall((ROOT / AGENTS_RS).read_text()))
    except (OSError, ValueError) as error:
        unreadable = why(error)
        results = [(UNKNOWN, const, f"{const}  {UNKNOWN}: cannot read {AGENTS_RS}: {unreadable}") for const in PINS]
    else:
        results = [check(const, pins.get(const), lookup) for const in PINS]
    for _, _, line in results:
        out(line)
    count = Counter(status for status, _, _ in results)
    unchecked = ", ".join(label for status, label, _ in results if status == UNKNOWN)
    out(f"{len(results) - count[UNKNOWN]} of {len(results)} pins checked: {count[OK]} ok, {count[AHEAD]} ahead, "
        f"{count[BEHIND]} behind" + (f"; not checked: {unchecked}" if unchecked else ""))
    return 2 if count[UNKNOWN] else 1 if count[BEHIND] else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
