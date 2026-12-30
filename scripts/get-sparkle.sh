#!/bin/bash
# Downloads Sparkle, which finds and installs Heatblast's updates, unless it's
# already here, and prints the folder it's in. Only a release needs it.
#
# To update it, change the version and the checksum, which GitHub shows beside
# the file on Sparkle's releases page. Heatblast goes without Sparkle's own
# signing key, which 2.11.1 allows but calls deprecated: see docs/release.md.
set -euo pipefail
cd "$(dirname "$0")/.."

version=2.11.1
sha256=d1ab0b72bb04127d1bc3c530a65521a69399149c772d18937e4b5a18a73ade98

folder=target/sparkle-$version
# Looks for a file, as the folder can be there with nothing in it: the release
# workflow's cache deletes the files in target that aren't Cargo's, but keeps
# their folders.
if [[ ! -f $folder/LICENSE ]]; then
    mkdir -p target
    work=$(mktemp -d target/.sparkle.XXXXXX)
    trap 'rm -rf "$work"' EXIT
    curl --fail --silent --show-error --location --retry 3 --output "$work/sparkle.tar.xz" \
        "https://github.com/sparkle-project/Sparkle/releases/download/$version/Sparkle-$version.tar.xz"
    echo "$sha256  $work/sparkle.tar.xz" | shasum -a 256 --check --status || {
        echo "The Sparkle that was downloaded isn't the one expected." >&2
        exit 1
    }
    mkdir "$work/sparkle"
    tar -xf "$work/sparkle.tar.xz" -C "$work/sparkle"
    rm -rf "$folder"
    mv "$work/sparkle" "$folder"
fi
echo "$folder"
