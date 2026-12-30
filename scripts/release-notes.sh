#!/bin/bash
# Prints what CHANGELOG.md says about a version, for the update window and the
# GitHub release. Fails if it says nothing.
#
#     scripts/release-notes.sh 0.3.0
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ $# -ne 1 ]]; then
    echo "usage: $0 <version>" >&2
    exit 2
fi
# From the version's heading to the next one, without the blank lines around it.
notes=$(awk -v heading="## $1" '
    /^## / { inside = ($0 == heading); next }
    inside && (NF || started) { print; started = 1 }' CHANGELOG.md)
if [[ -z $notes ]]; then
    echo "CHANGELOG.md has nothing under \"## $1\"." >&2
    exit 1
fi
printf '%s\n' "$notes"
