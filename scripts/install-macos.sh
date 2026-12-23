#!/bin/bash
# Builds Heatblast from this checkout and installs it as
# /Applications/Heatblast.app, replacing the copy that's there.
#
#     scripts/install-macos.sh            build, install, and open it
#     scripts/install-macos.sh --no-open  build and install only
#
# It builds the code as it is on disk, committed or not; it doesn't pull.
# HEATBLAST_INSTALL_DIR installs somewhere else, such as ~/Applications.
# HEATBLAST_PROFILE=release builds it as a release is, slower to build.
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

script="$PWD/scripts/install-macos.sh"
dir=${HEATBLAST_INSTALL_DIR:-/Applications}
dest="$dir/Heatblast.app"
if [[ ! -d $dir || ! -w $dir ]]; then
    echo "Can't write to $dir. Try HEATBLAST_INSTALL_DIR=~/Applications $0" >&2
    exit 1
fi

# The kernel releases this lock even after an interruption. Keep its file
# at a stable path; two processes must always lock the same inode.
if [[ ${HEATBLAST_INSTALL_LOCKED:-} != "$dest" ]]; then
    export HEATBLAST_INSTALL_LOCKED="$dest"
    exec /usr/bin/lockf -k "$dir/.Heatblast.install.lock" /bin/bash "$script" "$@"
fi

# Each install stages in its own folder beside the app. If anything fails
# after the old app is moved aside, it's put back. The next run can also
# recover the previous version if this one is killed before its trap runs.
old="$dir/.Heatblast.previous.app"
if [[ -e $old ]]; then
    if [[ -e $dest ]]; then
        rm -rf "$old"
    else
        mv "$old" "$dest"
    fi
fi
stage=$(mktemp -d "$dir/.Heatblast.install.XXXXXX")
new="$stage/Heatblast.app"
cleanup() {
    if [[ ! -e $dest && -e $old ]]; then
        if mv "$old" "$dest"; then
            echo "The install failed; the previous Heatblast is back." >&2
        else
            echo "The previous Heatblast is still at $old." >&2
        fi
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Bundled and signed ad hoc for this Mac. The `local` profile is much
# quicker to build than `release`, which HEATBLAST_PROFILE=release gives.
HEATBLAST_PROFILE=${HEATBLAST_PROFILE:-local} HEATBLAST_BUNDLE_PATH="$new" scripts/bundle-macos.sh > /dev/null

# Copy beside the old one, then swap, so there's never a half-copied app.
if [[ -e $dest ]]; then mv "$dest" "$old"; fi
mv "$new" "$dest"
rm -rf "$old"

# Tell Launch Services, so Spotlight and the Dock see the new version and icon.
lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
"$lsregister" -f "$dest" 2> /dev/null || true

version=$(defaults read "$dest/Contents/Info.plist" CFBundleShortVersionString)
commit=$(git rev-parse --short HEAD 2> /dev/null || echo "no commits")
dirty=$([[ -n $(git status --porcelain 2> /dev/null) ]] && echo ", with uncommitted changes" || true)
echo "Installed Heatblast $version ($commit$dirty) in $dest"

if pgrep -f "$dest/Contents/MacOS/heatblast" > /dev/null; then
    echo "Heatblast is running the old version. Quit it (⌘Q) and open it again to use this one."
elif ((open_after)); then
    open "$dest"
fi
