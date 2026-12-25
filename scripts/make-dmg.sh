#!/bin/bash
# Puts an app in a disk image that opens as a window with Heatblast on one
# side and Applications on the other, to drag it across.
#
#     scripts/make-dmg.sh target/release/Heatblast.app target/release/Heatblast.dmg
#
# It doesn't sign anything: scripts/release-macos.sh does.
set -euo pipefail

if [[ $# -ne 2 || ! -d $1 ]]; then
    echo "usage: $0 <Heatblast.app> <output.dmg>" >&2
    exit 2
fi
app=$1
dmg=$2
layout="$(dirname "$0")/../assets/macos/dmg.DS_Store"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
# mktemp's folder is private, and the disk image's own folder copies it.
chmod 755 "$stage"
# The names the layout has positions for.
ditto "$app" "$stage/Heatblast.app"
ln -s /Applications "$stage/Applications"
cp "$layout" "$stage/.DS_Store"

hdiutil create -quiet -volname Heatblast -srcfolder "$stage" \
    -fs HFS+ -format ULFO -ov "$dmg"
echo "$dmg"
