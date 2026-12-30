#!/bin/bash
# Writes the file Heatblast reads to find out about a new version: which it is,
# what's new in it (from CHANGELOG.md) and where to download it. It's published
# beside the disk image in each GitHub release, and the app reads the latest
# release's.
#
#     scripts/make-appcast.sh target/release/Heatblast.dmg target/release/appcast.xml
#
# HEATBLAST_DOWNLOADS is the address the disk image will be in, if it isn't
# the version's GitHub release.
set -euo pipefail

if [[ $# -ne 2 || ! -f $1 ]]; then
    echo "usage: $0 <Heatblast.dmg> <appcast.xml>" >&2
    exit 2
fi
dmg=$1
appcast=$2
scripts=$(cd "$(dirname "$0")" && pwd)
version=$(grep -m1 '^version' "$scripts/../Cargo.toml" | cut -d'"' -f2)
downloads=${HEATBLAST_DOWNLOADS:-https://github.com/biraj21/heatblast/releases/download/v$version}
sparkle="$scripts/../$("$scripts/get-sparkle.sh")"

# Sparkle's own tool writes it. It reads the version and the macOS needed from
# the app in the disk image, and what's new from the file named like it.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$dmg" "$work/Heatblast.dmg"
"$scripts/release-notes.sh" "$version" > "$work/Heatblast.md"
"$sparkle/bin/generate_appcast" --embed-release-notes --maximum-deltas 0 \
    --download-url-prefix "$downloads/" --link https://heatblast.dev \
    -o "$work/appcast.xml" "$work" >&2

# It only warns about much of what can go wrong.
for expected in "<sparkle:version>$version</sparkle:version>" "url=\"$downloads/Heatblast.dmg\""; do
    if ! grep -qF "$expected" "$work/appcast.xml"; then
        echo "The appcast doesn't have $expected" >&2
        exit 1
    fi
done
cp "$work/appcast.xml" "$appcast"
echo "$appcast"
