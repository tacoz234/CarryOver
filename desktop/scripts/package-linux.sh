#!/bin/sh
# Builds the Linux release files on Linux, for publish-release.sh --linux:
# the archive, the raw program, the matching source and their checksums.
# Pass an output folder as the first argument. Build from a clean checkout of
# the commit being released: the source archive is taken from HEAD.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
[ "$(uname -s)" = Linux ] || { echo 'Build this package on Linux.' >&2; exit 1; }
arch=$(uname -m)
case "$arch" in x86_64|aarch64) ;; *) echo "Unsupported architecture: $arch" >&2; exit 1 ;; esac
output=${1:-"$root/target"}
mkdir -p "$output"
output=$(cd "$output" && pwd)
cargo build --locked --release
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/Carryover"
cp target/release/carryover "$stage/Carryover/carryover"
cp "$root/../assets/icon.png" "$stage/Carryover/carryover.png"
cp scripts/install-linux.sh "$stage/Carryover/install.sh"
cp scripts/uninstall-linux.sh "$stage/Carryover/uninstall.sh"
cp "$root/../LICENSE" "$stage/Carryover/LICENSE"
# Raw program can also be included in a signed release manifest.
cp target/release/carryover "$output/carryover-linux-$arch"
tar -czf "$output/Carryover-Linux-$arch.tar.gz" -C "$stage" Carryover
# The matching source, from the commit built, and checksums for the release.
git -C "$root/.." archive --format=tar.gz --prefix=Carryover-Linux-source/ -o "$output/Carryover-Linux-Source.tar.gz" HEAD
(cd "$output" && sha256sum "Carryover-Linux-$arch.tar.gz" "carryover-linux-$arch" Carryover-Linux-Source.tar.gz > Carryover-Linux-SHA256SUMS.txt)
echo "Created the Linux release files in $output"
