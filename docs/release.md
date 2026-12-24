# Releasing Heatblast on macOS

## Install on this Mac

```sh
scripts/install-macos.sh
```

This builds the code as it is on disk and replaces `/Applications/Heatblast.app`
with it, then opens it. Run it after each change. If Heatblast is already
running, the script leaves it alone, because quitting stops the agents in
its terminals: quit it yourself (⌘Q) and open it again to use the new build.
`--no-open` skips opening it, and `HEATBLAST_INSTALL_DIR` installs somewhere
else, such as `~/Applications`.

It uses the `local` profile in `Cargo.toml`, which is much quicker to build
than `release` and makes a somewhat bigger app. `HEATBLAST_PROFILE=release`
installs exactly what a release would be.

## Build the app

```sh
scripts/bundle-macos.sh
```

Install the Metal Toolchain first (`xcodebuild -downloadComponent
MetalToolchain`). Without it the script still works, but says so, and the
app compiles its shaders each time it opens.

This makes `target/release/Heatblast.app` from the release build, with
`assets/macos/Info.plist`, the icon `assets/macos/AppIcon.icns` and the
entitlements in `assets/macos/Heatblast.entitlements`.

The icon is made from the logo by `scripts/make-icon.sh` (it needs
ImageMagick). Give it a new logo, a PNG on a transparent background, and
it writes the cleaned logo to `assets/logo/heatblast-logo.png`, the
1024-point icon to `assets/logo/heatblast-icon.png` and every size macOS
uses to `AppIcon.icns`. The icon puts the logo on a dark rounded square:
macOS 26 puts any other shape in a grey square of its own.
`HEATBLAST_BUNDLE_ID` sets the bundle identifier. Use a reverse domain you
own, such as `com.example.heatblast`; it can't easily change after release,
because macOS keys permissions and preferences to it.

The script signs the bundle ad hoc (`codesign --sign -`). That seals its
contents and lets it run on the Mac that built it, but no other Mac trusts
it: Gatekeeper blocks a downloaded app unless it carries a Developer ID
signature and Apple's notarization ticket.

The release profile in `Cargo.toml` explains its settings: fat LTO, one
codegen unit, and `panic = "abort"`, with panics written to the log first.

## Sign with a Developer ID

You need a paid Apple Developer account. Do this once:

1. In Xcode, Settings → Accounts, add the Apple ID, then Manage
   Certificates → + → **Developer ID Application**. The certificate and its
   private key land in your login keychain.
2. Find its name, which looks like
   `Developer ID Application: Your Name (TEAMID1234)`:
   ```sh
   security find-identity -v -p codesigning
   ```

Then, for each release:

```sh
codesign --force --timestamp --options runtime \
  --entitlements assets/macos/Heatblast.entitlements \
  --sign "Developer ID Application: Your Name (TEAMID1234)" \
  target/release/Heatblast.app
codesign --verify --strict --verbose=2 target/release/Heatblast.app
```

- `--options runtime` turns on the hardened runtime, which notarization
  requires.
- `--timestamp` adds Apple's secure timestamp, which notarization requires
  too.

- `--entitlements` keeps the entitlements: `--force` replaces the whole
  signature, and without them the hardened runtime refuses the microphone,
  the camera and Apple Events.

macOS asks the user about those on behalf of the app that started a
program, so a program run in Heatblast's terminals, such as a voice tool or
an `osascript` call, is asked about as Heatblast. The hardened runtime
refuses them unless the app has the entitlement, and macOS kills an app that
asks without a reason in `Info.plist` (`NSMicrophoneUsageDescription` and
the others). Everything else Heatblast does, running shells and Git as
ordinary child processes and drawing with Metal, needs none.

## Notarize

Store credentials once, with an app-specific password made at
appleid.apple.com, or with an App Store Connect API key:

```sh
xcrun notarytool store-credentials heatblast \
  --apple-id you@example.com --team-id TEAMID1234
```

For each release, zip the signed app, submit it and wait for the verdict,
then staple the ticket so the app checks out offline too:

```sh
ditto -c -k --keepParent target/release/Heatblast.app Heatblast.zip
xcrun notarytool submit Heatblast.zip --keychain-profile heatblast --wait
xcrun stapler staple target/release/Heatblast.app
spctl --assess --type execute --verbose target/release/Heatblast.app
```

If it's rejected, `xcrun notarytool log <submission-id> --keychain-profile heatblast`
says why. The usual reasons are a missing `--options runtime` or
`--timestamp`, or a binary inside the bundle that wasn't signed.

Then distribute the stapled app, zipped again with `ditto` or in a disk image
(`hdiutil create -volname Heatblast -srcfolder target/release/Heatblast.app -ov Heatblast.dmg`).
A disk image should be signed and notarized itself as well.

## Universal builds

To run on Intel Macs too, build both architectures and join them before
bundling:

```sh
rustup target add x86_64-apple-darwin
cargo build --release --target aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
mkdir -p target/universal
lipo -create -output target/universal/heatblast \
  target/aarch64-apple-darwin/release/heatblast \
  target/x86_64-apple-darwin/release/heatblast
HEATBLAST_BINARY=target/universal/heatblast scripts/bundle-macos.sh
```
