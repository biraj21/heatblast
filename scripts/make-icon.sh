#!/bin/bash
# Makes the app icon from the logo:
#
#     scripts/make-icon.sh [logo.png]
#
# - assets/logo/heatblast-logo.png: the logo on a transparent background,
#   with the near-invisible specks a background remover leaves cleared.
#   This is the one to use on the web and in the README.
# - assets/logo/heatblast-mark.png: the same, trimmed and small, for the
#   window's welcome.
# - assets/logo/heatblast-icon.png: the 1024-point icon, the logo on a dark
#   rounded square. macOS 26 puts an icon that isn't a rounded square into
#   a grey one of its own, so the Dock icon is drawn on one.
# - assets/macos/AppIcon.icns: every size macOS asks for, from that.
#
# Needs ImageMagick (`brew install imagemagick`); iconutil comes with macOS.
set -euo pipefail
cd "$(dirname "$0")/.."

source=${1:-assets/logo/heatblast-logo.png}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p assets/logo

# Pixels under 4% opacity are a background remover's leftovers, not the
# logo's soft edge: cleared, they can't smudge a light or dark background.
magick "$source" -alpha on -channel A -fx 'a < 0.04 ? 0 : a' +channel \
    "$work/clean.png"
if [[ $source != assets/logo/heatblast-logo.png ]]; then
    cp "$work/clean.png" assets/logo/heatblast-logo.png
fi

magick "$work/clean.png" -trim +repage -filter Lanczos -resize x144 \
    PNG32:assets/logo/heatblast-mark.png

# The tile: Apple's 1024 grid puts an 824-point rounded square in the
# middle, corners of about 185, with a soft shadow under it.
size=1024 tile=824 radius=185
inset=$(((size - tile) / 2))
far=$((inset + tile))
magick -size ${size}x${size} xc:none \
    -fill 'rgba(0,0,0,0.45)' \
    -draw "roundrectangle $inset,$((inset + 12)) $far,$((far + 12)) $radius,$radius" \
    -blur 0x18 "PNG32:$work/shadow.png"
magick -size ${tile}x${tile} gradient:'#2c2e36'-'#15161a' "PNG32:$work/fill.png"
magick -size ${tile}x${tile} xc:none -fill white \
    -draw "roundrectangle 0,0 $((tile - 1)),$((tile - 1)) $radius,$radius" \
    "$work/mask.png"
magick "$work/fill.png" "$work/mask.png" -alpha off -compose copy_opacity -composite \
    "PNG32:$work/tile.png"

# The flame, trimmed to itself and fitted to 70% of the tile, a touch above
# the middle, where the eye puts the centre.
art=$((tile * 70 / 100))
magick "$work/clean.png" -trim +repage -resize ${art}x${art} "PNG32:$work/art.png"
magick "$work/shadow.png" \
    "$work/tile.png" -geometry +${inset}+${inset} -composite \
    "$work/art.png" -gravity center -geometry +0-8 -composite \
    PNG32:assets/logo/heatblast-icon.png

# Each size scaled from the 1024 with a good filter, as iconutil wants them.
set_dir="$work/AppIcon.iconset"
mkdir "$set_dir"
for points in 16 32 128 256 512; do
    magick assets/logo/heatblast-icon.png -filter Lanczos -resize ${points}x${points} \
        "PNG32:$set_dir/icon_${points}x${points}.png"
    double=$((points * 2))
    magick assets/logo/heatblast-icon.png -filter Lanczos -resize ${double}x${double} \
        "PNG32:$set_dir/icon_${points}x${points}@2x.png"
done
iconutil -c icns "$set_dir" -o assets/macos/AppIcon.icns

echo "assets/logo/heatblast-logo.png"
echo "assets/logo/heatblast-mark.png"
echo "assets/logo/heatblast-icon.png"
echo "assets/macos/AppIcon.icns"
