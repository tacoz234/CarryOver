#!/bin/sh
# Builds the Mac and Windows programs, signs a manifest for them, and
# publishes them as a GitHub release, where installed copies find them.
# Also attaches what people download to install: Carryover-Setup.exe and
# Carryover-Mac.dmg.
#
# Publishing also requires the Linux artifacts from desktop/scripts/package-linux.sh
# (built on Linux or in a container), in the folder given by --linux DIR or
# COPYBLIP_LINUX_DIR: Carryover-Linux-x86_64.tar.gz, Carryover-Linux-SHA256SUMS.txt,
# Carryover-Linux-Source.tar.gz and carryover-linux-x86_64. They are attached as
# plain assets only. The Linux program is kept out of the signed manifest, since
# Linux installs can't relaunch after an update yet; Linux users update manually.
#
#   scripts/publish-release.sh --linux DIR "What changed"
#   scripts/publish-release.sh --stage DIR "What changed"   # build and sign only
#
# Bump `version` in Cargo.toml first: copies only update to newer versions.
# Needs the signing key (see src/update.rs) and MinGW: brew install mingw-w64
# Also needs the Developer ID identity and notarytool profile that
# scripts/package-mac.sh uses: installed Mac apps after 0.4.4 update by
# swapping in the whole app, and refuse one not signed with that Developer ID.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
key=${COPYBLIP_RELEASE_KEY:-"$HOME/.config/copyblip/release-signing-key"}
# Space-separated, to publish to more than one repo.
repos=${COPYBLIP_RELEASE_REPO:-tacoz234/CarryOver}
linux=${COPYBLIP_LINUX_DIR:-}
stage_only=
while [ $# -gt 0 ]; do
  case $1 in
    --stage) stage=$2; stage_only=1; shift 2 ;;
    --linux) linux=$2; shift 2 ;;
    *) break ;;
  esac
done
notes=${1:-}
linux_assets="Carryover-Linux-x86_64.tar.gz Carryover-Linux-SHA256SUMS.txt Carryover-Linux-Source.tar.gz carryover-linux-x86_64"
if [ -z "$stage_only" ] && [ -z "$linux" ]; then
  echo "Publishing needs the Linux artifacts: pass --linux DIR (see the header)." >&2
  exit 1
fi
if [ -n "$linux" ]; then
  [ -d "$linux" ] || { echo "No such folder: $linux" >&2; exit 1; }
  linux=$(cd "$linux" && pwd)
  for asset in $linux_assets; do
    [ -f "$linux/$asset" ] || { echo "Missing $linux/$asset" >&2; exit 1; }
  done
fi
cd "$root"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)

[ -f "$key" ] || { echo "No signing key at $key" >&2; exit 1; }
# The release's tag must point at the commit these files are built from.
commit=$(git rev-parse HEAD)
if [ -z "$stage_only" ]; then
  [ -z "$(git status --porcelain)" ] || { echo "Commit or stash your changes first: the release is tagged at HEAD." >&2; exit 1; }
  git fetch --quiet origin "$commit" 2>/dev/null || { echo "Push $commit first: the release is tagged there." >&2; exit 1; }
  for repo in $repos; do
    # gh prints the error body on stdout when there's no such tag yet.
    if tagged=$(gh api "repos/$repo/commits/v$version" --jq .sha 2>/dev/null); then
      [ "$tagged" = "$commit" ] || { echo "v$version in $repo already points at $tagged, not $commit." >&2; exit 1; }
    fi
  done
fi
cargo build --quiet --locked --release
cargo build --quiet --locked --release --target x86_64-pc-windows-gnu

if [ -z "$stage_only" ]; then
  stage=$(mktemp -d)
  trap 'rm -rf "$stage"' EXIT
fi
mkdir -p "$stage"
mac=macos-$(uname -m | sed s/arm64/aarch64/)
# Copies up to 0.4.4 replace only the program, and sign the app ad hoc.
cp target/release/carryover "$stage/carryover-$mac"
cp target/x86_64-pc-windows-gnu/release/carryover.exe "$stage/carryover-windows-x86_64.exe"
# The signed, notarized app and disk image. Later copies replace the whole app.
scripts/package-mac.sh "$stage"
codesign --verify --deep --strict \
  -R='anchor apple generic and certificate leaf[subject.OU] = "A6GZ8F6PF5"' "$stage/Carryover.app" ||
  { echo "Carryover.app isn't signed with the Developer ID; installed apps would refuse it." >&2; exit 1; }
xcrun stapler validate -q "$stage/Carryover.app" ||
  { echo "Carryover.app isn't notarized." >&2; exit 1; }
ditto -c -k --keepParent "$stage/Carryover.app" "$stage/carryover-$mac-app.zip"
rm -rf "$stage/Carryover.app"
target/release/carryover release-manifest --key "$key" --version "$version" --notes "$notes" "$stage"
# The installers. carryover.exe alone won't start: it needs WebView2Loader.dll
# beside it, which Carryover-Setup.exe brings. Installed copies already have
# the DLL, so updates replace only the program. Not named carryover-*, so the
# manifest skips them. Copies up to 0.4.1 installed the program as copyblip,
# and keep that name when they update from these files.
scripts/package-windows.sh "$stage/Carryover-Setup.exe"

if [ -n "$stage_only" ]; then
  echo "Staged Carryover $version in $stage"
  exit 0
fi
for repo in $repos; do
  gh release create "v$version" --repo "$repo" --target "$commit" --title "Carryover $version" --notes "${notes:-Carryover $version}" \
    "$stage/Carryover-Setup.exe" "$stage/Carryover-Mac.dmg" "$stage"/carryover-* "$stage/manifest.json" "$stage/manifest.json.sig" \
    "$linux/Carryover-Linux-x86_64.tar.gz" "$linux/Carryover-Linux-SHA256SUMS.txt" "$linux/Carryover-Linux-Source.tar.gz" "$linux/carryover-linux-x86_64"
done
echo "Published Carryover $version. Installed copies pick it up within 6 hours, or at their next start."
