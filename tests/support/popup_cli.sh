#!/bin/sh
# Each test invokes a symlink in its own directory. Read the scenario in this
# shell so the PID recorded by a hung command is the one the caller must reap.
set -eu
cd "${0%/*}"

# The deadline can kill the last attempt. Emit one short line per call and
# derive the attempt number from it, rather than updating a second file.
# Expected arguments contain no pipes or newlines; include argc so combining
# two arguments into one cannot accidentally match the expected command.
IFS='|'
printf '%s|%s\n' "$#" "$*" >> calls
if [ "$1" = notification ]; then
    # shellcheck source=/dev/null
    . ./notification
else
    n=0
    while IFS= read -r _; do n=$((n + 1)); done < calls
    # shellcheck source=/dev/null
    . ./open
fi
