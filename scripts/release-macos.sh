#!/bin/bash
# Makes target/release/Heatblast.dmg, for any Apple silicon Mac: signed
# with a Developer ID and notarized by Apple. Beside it goes appcast.xml, which
# tells the copies people have about it. The release
# workflow runs this same script. What it needs first is in docs/release.md:
# a Developer ID Application certificate in the keychain, and notarytool's
# credentials saved as `heatblast`.
#
# HEATBLAST_BINARY uses a binary that's already built.
# HEATBLAST_NOTARY_KEYCHAIN is the keychain with notarytool's credentials,
# if it isn't the login one.
set -euo pipefail
cd "$(dirname "$0")/.."

app=target/release/Heatblast.app
dmg=target/release/Heatblast.dmg
appcast=target/release/appcast.xml

# Before the build, which takes minutes. By hash, as a renewed certificate
# has the same name as the old one.
identity=$(security find-identity -v -p codesigning |
    awk '/"Developer ID Application:/ { print $2; exit }')
if [[ -z $identity ]]; then
    echo "There's no Developer ID Application certificate in the keychain. See docs/release.md." >&2
    exit 1
fi

# Also before the build: the update window shows what's new.
scripts/release-notes.sh "$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)" > /dev/null

# Sends a file to Apple and waits for the verdict. The status is read rather
# than notarytool's exit code trusted, and if Apple says no, its reasons are
# printed.
notarize() {
    local result id status
    local credentials=(--keychain-profile heatblast)
    if [[ -n ${HEATBLAST_NOTARY_KEYCHAIN:-} ]]; then
        credentials+=(--keychain "$HEATBLAST_NOTARY_KEYCHAIN")
    fi
    echo "Notarizing $(basename "$1")…"
    result=$(xcrun notarytool submit "$1" "${credentials[@]}" \
        --wait --timeout 45m --output-format json) || true
    status=$(plutil -extract status raw -o - - <<< "$result") || status="none"
    if [[ $status != Accepted ]]; then
        echo "Apple's verdict on $(basename "$1"): $status" >&2
        if id=$(plutil -extract id raw -o - - <<< "$result"); then
            xcrun notarytool log "$id" "${credentials[@]}" >&2 || true
        fi
        return 1
    fi
}

if [[ -z ${HEATBLAST_BINARY:-} ]]; then
    # Not left to bundle-macos.sh, which does without the Metal Toolchain: a
    # release fails instead, so it never compiles its shaders as it opens. The
    # target is named so it's for Apple silicon whatever Mac builds it.
    cargo build --locked --release --target aarch64-apple-darwin
    export HEATBLAST_BINARY=target/aarch64-apple-darwin/release/heatblast
fi
HEATBLAST_BUNDLE_PATH="$app" scripts/bundle-macos.sh

scripts/sign-macos.sh "$app" "$identity"

# The app gets a ticket of its own, not only the disk image, so once it's
# dragged out it also opens on a Mac that's offline.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
ditto -c -k --keepParent "$app" "$work/Heatblast.zip"
notarize "$work/Heatblast.zip"
xcrun stapler staple "$app"

scripts/make-dmg.sh "$app" "$dmg"
codesign --force --timestamp --sign "$identity" "$dmg"
notarize "$dmg"
xcrun stapler staple "$dmg"

# What Gatekeeper on someone else's Mac will say.
spctl --assess --type execute --verbose "$app"
spctl --assess --type open --context context:primary-signature --verbose "$dmg"

# Last, as it has the disk image's size, which the ticket adds to.
scripts/make-appcast.sh "$dmg" "$appcast"
echo "$dmg"
