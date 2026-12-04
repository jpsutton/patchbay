#!/usr/bin/env bash
# Print the "## Release notes" section of a release pull request body.
#
# Usage: release-notes.sh < pr-body > notes.md
#
# The section runs from the line after a "## Release notes" heading to the next
# "## " heading or the end. Leading and trailing blank lines are dropped. Prints
# nothing when the heading is missing or the section is empty. The body is only
# ever read as data on stdin, never interpolated into a shell command.
set -u
tr -d '\r' | awk '
  !on && tolower($0) ~ /^##[ \t]+release notes[ \t]*$/ { on = 1; next }
  on && /^## / { exit }
  on {
    if (!started && $0 ~ /^[ \t]*$/) next
    started = 1
    buf[++n] = $0
  }
  END {
    while (n > 0 && buf[n] ~ /^[ \t]*$/) n--
    for (i = 1; i <= n; i++) print buf[i]
  }'
exit 0
