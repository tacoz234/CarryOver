# Updates

## On computers

Carryover on Mac, Windows and Linux checks for a new version 15 seconds after it starts, then every 6 hours. With **Install updates automatically** on (the default), it downloads the update, swaps it in, and restarts itself, which takes about a second. With it off, the window shows an **Install** button and the tray menu shows **Install Update**.

**Settings › Updates › Check for Updates** checks right away.

Each update is checked before it's used:

- **Signed.** The release's `manifest.json` must carry a valid Ed25519 signature from the Carryover release key, whose public half is built into the app. Someone who controls the download site, or the network, still can't ship an update.
- **Matching.** The downloaded program must match the size and SHA-256 listed in the signed manifest.
- **Newer.** Only versions newer than the running one are installed, so an old release can't be replayed to downgrade.

Pairing codes and settings stay on each device. After 0.4.4, Mac app-bundle updates download the whole app, zipped as `carryover-macos-<arch>-app.zip`, signed with the Developer ID and notarized. It's unpacked beside the installed app and checked: same bundle identifier, a valid signature, and signed by team A6GZ8F6PF5. Then the two apps are swapped in one step. If the swapped-in app fails verification, the old one is swapped back. Copies up to 0.4.4 still take the bare `carryover-macos-<arch>` program, swap in the executable and re-sign the app ad hoc, so they reach the Developer ID signature one release later. Bare-binary Mac installs keep their existing atomic update path.

Version 0.4.0 can also repair the bundle signature on startup after an older development build performed an executable-only update. If macOS refuses to open that damaged development bundle before startup runs, reinstall it from the current disk image. Public 0.3.2 Mac downloads were bare binaries, so they do not need this migration.

The iPhone app can't update itself. iOS only allows that through the App Store or TestFlight. Until then, rebuild it from Xcode.

## Publishing a release

On the Mac that holds the release key and the Developer ID signing identity ("Developer ID Application: Steven Determan (A6GZ8F6PF5)" in the login keychain, plus the `carryover-notary` notarytool profile):

1. Bump `version` in `desktop/Cargo.toml`.
2. Run:

   ```sh
   desktop/scripts/publish-release.sh --linux DIR "What changed"
   ```

   `DIR` holds the Linux files built by `desktop/scripts/package-linux.sh` on Linux: `Carryover-Linux-x86_64.tar.gz`, `Carryover-Linux-SHA256SUMS.txt`, `Carryover-Linux-Source.tar.gz` and `carryover-linux-x86_64`. They're attached to the release but kept out of the signed manifest, since Linux updates are manual.

This builds the Mac and Windows programs and their installers (`Carryover-Setup.exe` and `Carryover-Mac.dmg`), signs and notarizes the Mac app and disk image (it stops if either isn't), writes and signs `manifest.json`, and publishes them as a release on [tacoz234/CarryOver](https://github.com/tacoz234/CarryOver/releases). Releases before 0.3.2 updated from the old `tacoz234/copyblip-releases` repo.

`--stage DIR` builds and signs into a folder without publishing, for testing with `COPYBLIP_UPDATE_FEED=http://127.0.0.1:<port>` pointed at a local web server serving that folder.

## The release key

The private key is at `~/.config/copyblip/release-signing-key`, outside the repo. **Back it up somewhere safe.** If it's lost, installed copies can't verify new releases, and each computer needs reinstalling by hand with a build that has a new key. If it leaks, anyone could ship an update, so rotate it the same way.

## Windows release smoke test

On Windows, `desktop/scripts/package-windows.ps1` builds the program and installer natively using the installed Windows Rust host target (MSVC or GNU). It does not require `sh` or Git Bash on PATH. Both builds use their lockfiles, and packaging restores any pre-existing `CARRYOVER_EXE` / `CARRYOVER_LOADER` environment values afterwards.

For an automatic-update smoke test, transfer a signed test feed from the release-key machine, serve it on localhost, and set `COPYBLIP_UPDATE_FEED` only for the test process. The test feed must contain an actually newer program version. Afterwards stop the test process, clear the override, and rerun the 0.4.0 installer to restore the release candidate while keeping pairing and history. Never publish the test version or replace the release key to make a test pass.

## Linux download added to v0.4.0

The Linux x86_64 package is published as `Carryover-Linux-x86_64.tar.gz`. Its raw executable is `carryover-linux-x86_64` (`copyblip-linux-x86_64` up to 0.4.1); `Carryover-Linux-Source.tar.gz` contains the matching source snapshot, and `Carryover-Linux-SHA256SUMS.txt` lists checksums for these Linux assets. The original v0.4.0 tag still identifies the Mac/Windows release; the Linux source asset and release notes identify the Linux commit.

The v0.4.0 signed manifest remains the original Mac/Windows manifest. Linux is available for manual installation, but is not advertised through that manifest. A future coordinated release must include Linux in a newly signed manifest to deliver automatic Linux updates. Do not modify or regenerate the current signature without the original release key.
