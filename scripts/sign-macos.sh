#!/bin/bash
# Puts Sparkle in an app, so it can update itself, and signs both with a
# Developer ID, for other Macs.
#
#     scripts/sign-macos.sh target/release/Heatblast.app <identity>
#
# scripts/release-macos.sh runs this. A build of your own has no Sparkle, so
# it's never replaced by a release.
set -euo pipefail

if [[ $# -ne 2 || ! -d $1 ]]; then
    echo "usage: $0 <Heatblast.app> <identity>" >&2
    exit 2
fi
app=$1
identity=$2
scripts=$(cd "$(dirname "$0")" && pwd)
sparkle="$scripts/../$("$scripts/get-sparkle.sh")"

framework="$app/Contents/Frameworks/Sparkle.framework"
rm -rf "$framework"
mkdir -p "$app/Contents/Frameworks"
# ditto keeps the links a framework is made of.
ditto "$sparkle/Sparkle.framework" "$framework"
# The headers are for building against it, and the XPC services for sandboxed
# apps, which Heatblast isn't.
for part in Headers PrivateHeaders Modules XPCServices; do
    rm -rf "${framework:?}/$part" "$framework/Versions/B/$part"
done
cp "$sparkle/LICENSE" "$framework/Versions/B/Resources/LICENSE"

sign() {
    codesign --force --timestamp --options runtime --sign "$identity" "$@"
}
# From the inside out, as each signature seals what's in it.
sign "$framework/Versions/B/Autoupdate"
sign "$framework/Versions/B/Updater.app"
sign "$framework"
sign --entitlements "$scripts/../assets/macos/Heatblast.entitlements" "$app"
codesign --verify --deep --strict --verbose=2 "$app"
