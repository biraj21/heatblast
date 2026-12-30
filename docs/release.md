# Releasing Heatblast on macOS

1. [Release a version](#release-a-version): what to do each time.
2. [Keys and accounts](#keys-and-accounts): where each came from, and how to
   set them up again on a new Mac.
3. [How the app is built](#how-the-app-is-built): the details, for changing it.

## Release a version

As you build things, say what's new under `## Next` at the top of `CHANGELOG.md`,
adding that heading if it isn't there: a few plain lines, which people see in the
update window. Once it's merged and CI has passed, run this on an up-to-date
`main`:

```sh
python3 scripts/release.py
```

It shows the last version, the commits since and what's new, then asks for a
patch, minor or major release. It puts the new version in `Cargo.toml`,
`Cargo.lock` and `CHANGELOG.md`, and commits, tags and pushes that together. If
the push fails, it undoes the commit and the tag. Afterwards, bring `dev` up to
date with `main`.

`.github/workflows/release.yml` then builds `Heatblast.dmg` for Apple silicon,
signs and notarizes it, and publishes it as a GitHub release. It runs the tests
first, unless CI already passed for the same code, so waiting for CI is quicker.
The new version number doesn't count as a change to the code.
Nothing is published if a test fails, if the tag isn't the version in
`Cargo.toml`, or if `CHANGELOG.md` has nothing for it.

Within about four hours, every open copy from 0.3.0 on offers the new version.
So a bad release is best followed by a fixed one with a higher version: Sparkle
never goes back to a lower one.

To try it without publishing, use Actions → Release → Run workflow: the disk
image and the appcast are kept with the run.

`scripts/release-macos.sh` does the same on this Mac, without the tests, up to
`target/release/Heatblast.dmg` and `appcast.xml`. If Apple refuses it, the
script prints why.

## Keys and accounts

These are already set up, so a normal release needs nothing from here. It's
for me, for a new Mac or a lost key. No secret values go here, as this repo is
public.

| What | Where it came from | Where it's kept |
| --- | --- | --- |
| Apple Developer membership | [developer.apple.com](https://developer.apple.com/account), as an individual | My Apple account |
| `DeveloperID.p12`: the **Developer ID Application** certificate and its private key | Made on Apple's website on 25 December 2026, then exported from Keychain Access | This Mac's login keychain, password manager |
| The `.p12`'s password | I chose it when exporting | `.env`, password manager |
| `AuthKey_….p8`: the API key for notarizing | App Store Connect, Team Keys. **It can be downloaded only once** | Password manager |
| The API key's ID and issuer ID | The same page as the API key | `.env`, password manager |
| `heatblast.dev` | Bought on Cloudflare on 25 December 2026. The app's ID, `dev.heatblast.Heatblast`, comes from it, so keep it renewed | Cloudflare |

The password manager is the backup. `.env` is in the repo's folder, but Git
ignores it, so a new clone doesn't have it. GitHub has the secrets too, but
never shows them again, so they can't be copied back from there.

**The certificate expires on 24 January 2028.** Before then,
[make a new one](#make-the-certificate), [make `.env`](#make-env) again and
[update GitHub](#update-githubs-secrets). Versions already released keep
working after it expires, but new ones can't be signed with it.

### A new Mac, with the backup

GitHub already has the secrets, so pushing a tag still releases with none of
this. It's for releasing from the Mac itself, or for changing the secrets.

1. Install Xcode and Rust, clone the repo, and run
   `xcodebuild -downloadComponent MetalToolchain`.
2. Get `DeveloperID.p12` and the `.p8` from the password manager. Double-click
   the `.p12`, choose the **login** keychain and type its password.
3. Check that this lists a `Developer ID Application` certificate:
   ```sh
   security find-identity -v -p codesigning
   ```
   If it doesn't, install Apple's **Developer ID - G2** certificate from
   [its certificates page](https://www.apple.com/certificateauthority/) and look again.
4. [Make `.env`](#make-env).
5. Save the API key for `notarytool`, then run `scripts/release-macos.sh`:
   ```sh
   xcrun notarytool store-credentials heatblast \
     --key ~/Desktop/AuthKey_XXXXXXXXXX.p8 --key-id KEY-ID --issuer ISSUER-ID
   ```

### The worst case: no backup

If I can still sign in to my Apple account, nothing is lost for good: make a
new certificate and a new API key, then make `.env` and update GitHub.
Versions already released keep working.

#### Make the certificate

In Xcode, this is Settings → Apple Accounts → my individual team →
Manage Certificates → + → Developer ID Application. In December 2026 that
failed with "This operation can only be performed by the account holder",
though I am the account holder. The website worked:

1. In **Keychain Access**, choose Keychain Access → Certificate Assistant →
   Request a Certificate From a Certificate Authority. Type my email, leave
   the CA's empty, and choose **Saved to disk**. This also makes the private
   key, on this Mac only.
2. Open [Apple's new certificate page](https://developer.apple.com/account/resources/certificates/add)
   and check that the team at the top right is my individual one.
3. Choose **Developer ID Application**, then **G2 Sub-CA** if it asks, and
   upload the file from step 1.
4. Download the `.cer` and double-click it. After this, the `.cer` and the
   request file can be deleted.
5. In Keychain Access, under login → My Certificates, right-click the
   **Developer ID Application** certificate → Export, as `DeveloperID.p12` on the
   Desktop, with a strong password.
6. Put the `.p12` and its password in the password manager.

Don't revoke the old certificate just because its key is lost: apps signed
with it could stop opening. Revoke it only if someone else may have the key.

#### Make the API key

1. Open [App Store Connect](https://appstoreconnect.apple.com/access/integrations/api)
   → Users and Access → Integrations → Team Keys, as my individual team.
2. Make a key named `Heatblast notarization` with the **Developer** role.
3. Download the `.p8` to the Desktop, and copy the **Key ID** beside it and
   the **Issuer ID** above the list.
4. Put all three in the password manager, and revoke the old key on the same
   page.

### Make .env

In the repo's folder, make a file named `.env` with these three, in single
quotes:

```sh
MACOS_CERTIFICATE_PASSWORD=''
APPLE_API_KEY_ID=''
APPLE_API_ISSUER_ID=''
```

Then add the two files' contents, and let only my account read it:

```sh
echo "MACOS_CERTIFICATE='$(base64 -i ~/Desktop/DeveloperID.p12)'" >> .env
echo "APPLE_API_KEY='$(cat ~/Desktop/AuthKey_*.p8)'" >> .env
chmod 600 .env
```

Delete both files from the Desktop once they're in the password manager.

### Update GitHub's secrets

Needed only when a value changes. Signed in to `gh` as the repo's owner:

```sh
gh auth status
gh secret set -f .env
gh secret list
```

The list should have five names: `MACOS_CERTIFICATE`,
`MACOS_CERTIFICATE_PASSWORD`, `APPLE_API_KEY`, `APPLE_API_KEY_ID` and
`APPLE_API_ISSUER_ID`. Then check them with Actions → Release → Run workflow,
which publishes nothing.

## How the app is built

### Install on this Mac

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

### Build the app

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

The bundle identifier is `dev.heatblast.Heatblast`, from heatblast.dev. It
can't easily change after release, because macOS keys permissions and
preferences to it. `HEATBLAST_BUNDLE_ID` sets another, for a build of your own.

The script signs the bundle ad hoc (`codesign --sign -`). That seals its
contents and lets it run on the Mac that built it, but no other Mac trusts
it: Gatekeeper blocks a downloaded app unless it carries a Developer ID
signature and Apple's notarization ticket.

The release profile in `Cargo.toml` explains its settings: fat LTO, one
codegen unit, and `panic = "abort"`, with panics written to the log first.

### How it's signed

- `--options runtime` turns on the hardened runtime, which notarization
  requires.
- `--timestamp` adds Apple's secure timestamp, which notarization requires
  too.
- `--entitlements` keeps the entitlements: `--force` replaces the whole
  signature, and without them the hardened runtime refuses the microphone,
  the camera and Apple Events.
- The app is notarized before it goes in the disk image, and the disk image
  after, so each carries its own ticket and opens on a Mac that's offline.

macOS asks the user about those on behalf of the app that started a
program, so a program run in Heatblast's terminals, such as a voice tool or
an `osascript` call, is asked about as Heatblast. The hardened runtime
refuses them unless the app has the entitlement, and macOS kills an app that
asks without a reason in `Info.plist` (`NSMicrophoneUsageDescription` and
the others). Everything else Heatblast does, running shells and Git as
ordinary child processes and drawing with Metal, needs none.

### Updates

The app updates itself with [Sparkle](https://sparkle-project.org). Each release
has two files: the disk image, and `appcast.xml`, which `scripts/make-appcast.sh`
writes with Sparkle's own tool. It says which version the release is, what's new
in it, and where its disk image is. The app reads the one in the latest release,
at the address in `Info.plist`. Copies people already have keep asking there, so
don't move the repository without leaving GitHub's redirect in place, and don't
publish a release without an appcast.

`scripts/sign-macos.sh` puts Sparkle in the app, without the parts only sandboxed
apps need, and signs it from the inside out. `scripts/get-sparkle.sh` downloads
it, at a fixed version and checksum. Builds of my own skip all this, so they
never replace themselves with a release.

**An update is trusted because it's signed with my Apple certificate**: Sparkle
installs only an app that satisfies the signature of the one it replaces. A
renewed certificate from the same Apple team does. Sparkle can also check a
signing key of its own, which Heatblast goes without: it would be one more secret,
kept in the same place as the certificate. Two things to know:

- Moving to another Apple team, such as a company's, would leave every copy
  unable to update. Before that, release a version with Sparkle's key
  (`generate_keys`, then `SUPublicEDKey` in `Info.plist`): copies without one
  accept an update that adds it. After that, the team can change, with two
  things done from then on:
  - Sign every release with that key, that version included, or copies refuse
    it. It's all that vouches for the new team's first release, so don't change
    the key and the team together. The workflow needs it as a secret, for
    `generate_appcast --ed-key-file -`.
  - A copy that missed that version would refuse the new team's. So keep that
    version in the appcast beside the newest, keep its GitHub release, and pass
    `--minimum-update-version` with it to `generate_appcast`: older copies are
    then offered that one first. `make-appcast.sh` only ever lists the newest
    version, so it has to change for this.
- Sparkle 2.11.1 logs that going without its key is deprecated. Check that
  before moving to a newer Sparkle, and add the key if it's needed by then.

### The disk image

`scripts/make-dmg.sh` puts the app beside a link to Applications. How the
window looks is in `assets/macos/dmg.DS_Store`, which
`scripts/make-dmg-layout.py` writes.
