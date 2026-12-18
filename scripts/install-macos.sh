#!/bin/bash
# Builds Heatblast from this checkout and installs it as
# /Applications/Heatblast.app, replacing the copy that's there.
#
#     scripts/install-macos.sh            build, install, and open it
#     scripts/install-macos.sh --no-open  build and install only
#
# It builds the code as it is on disk, committed or not; it doesn't pull.
# HEATBLAST_INSTALL_DIR installs somewhere else, such as ~/Applications.
#
# If Heatblast is running, it keeps running: the new copy goes in beside it,
# and opening Heatblast again starts the new one. It's never quit for you,
# because quitting stops the agents running in its terminals.
set -euo pipefail
cd "$(dirname "$0")/.."

open_after=1
case "${1:-}" in
    "") ;;
    --no-open) open_after=0 ;;
    *) echo "usage: $0 [--no-open]" >&2; exit 2 ;;
esac

dir=${HEATBLAST_INSTALL_DIR:-/Applications}
dest="$dir/Heatblast.app"
if [[ ! -d $dir || ! -w $dir ]]; then
    echo "Can't write to $dir. Try HEATBLAST_INSTALL_DIR=~/Applications $0" >&2
    exit 1
fi

# The release build, bundled and signed ad hoc for this Mac.
scripts/bundle-macos.sh > /dev/null
app=target/release/Heatblast.app

# Copy beside the old one, then swap, so there's never a half-copied app.
new="$dir/.Heatblast.app.new"
old="$dir/.Heatblast.app.old"
trap 'rm -rf "$new" "$old"' EXIT
rm -rf "$new" "$old"
ditto "$app" "$new"
if [[ -e $dest ]]; then mv "$dest" "$old"; fi
mv "$new" "$dest"

# Tell Launch Services, so Spotlight and the Dock see the new version and
# icon, and forget the build's own bundle, so there's one Heatblast to open.
lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
"$lsregister" -f "$dest" 2> /dev/null || true
"$lsregister" -u "$app" 2> /dev/null || true
rm -rf "$app"

version=$(defaults read "$dest/Contents/Info.plist" CFBundleShortVersionString)
commit=$(git rev-parse --short HEAD 2> /dev/null || echo "no commits")
dirty=$([[ -n $(git status --porcelain 2> /dev/null) ]] && echo ", with uncommitted changes" || true)
echo "Installed Heatblast $version ($commit$dirty) in $dest"

if pgrep -f "$dest/Contents/MacOS/heatblast" > /dev/null; then
    echo "Heatblast is running the old version. Quit it (⌘Q) and open it again to use this one."
elif ((open_after)); then
    open "$dest"
fi
