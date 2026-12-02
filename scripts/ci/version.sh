#!/usr/bin/env bash
# Print the app version, after checking that every file holding it agrees
# (the list is in scripts/release/bump_version.py).
set -euo pipefail
exec python3 "$(dirname "$0")/../release/bump_version.py" --check
