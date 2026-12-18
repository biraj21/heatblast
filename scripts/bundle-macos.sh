#!/bin/bash
# Builds target/release/Heatblast.app: the release binary, Info.plist and
# the icon. Signing and notarizing for other Macs is in docs/release.md.
#
# HEATBLAST_BUNDLE_ID sets the bundle identifier, which should be a reverse
# domain you own, such as com.example.heatblast. HEATBLAST_BINARY bundles a
# binary built some other way, such as a universal one, instead of building.
# HEATBLAST_BUNDLE_PATH sets a separate output location for the installer.
set -euo pipefail
cd "$(dirname "$0")/.."

binary=${HEATBLAST_BINARY:-}
if [[ -z $binary ]]; then
    cargo build --release
    binary=target/release/heatblast
fi

version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
bundle_id=${HEATBLAST_BUNDLE_ID:-dev.heatblast.Heatblast}
app=${HEATBLAST_BUNDLE_PATH:-target/release/Heatblast.app}

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/heatblast"
cp assets/macos/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
sed -e "s/@VERSION@/$version/g" -e "s/@BUNDLE_ID@/$bundle_id/g" \
    assets/macos/Info.plist > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" > /dev/null

# An ad-hoc signature, tied to no one, so the bundle's contents are sealed
# and it runs on this Mac. Other Macs need the real one in docs/release.md.
# The entitlements matter only under the hardened runtime a release turns
# on, but go in now so the two builds agree.
codesign --force --sign - --entitlements assets/macos/Heatblast.entitlements "$app"

echo "$app"
