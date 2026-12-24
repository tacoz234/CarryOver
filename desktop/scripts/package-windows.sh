#!/bin/sh
# Builds Carryover-Setup.exe, what people download on Windows. It carries
# carryover.exe and the WebView2 loader that carryover.exe needs beside it,
# unpacks them, and opens the setup wizard.
#   package-windows.sh [out.exe]
# Works on a Mac or Linux (needs MinGW: brew install mingw-w64), and on a PC
# with Rust's x86_64-pc-windows-gnu target.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-"$root/target/Carryover-Setup.exe"}
target=x86_64-pc-windows-gnu
cd "$root"
cargo build --quiet --locked --release --target $target
CARRYOVER_EXE="$root/target/$target/release/carryover.exe"
# Newer Cargo keeps build output in build/<crate>/<hash>, older Cargo in build/<crate>-<hash>.
CARRYOVER_LOADER="$root/$(cd "$root" && ls -t target/$target/release/build/webview2-com-sys-*/out/x64/WebView2Loader.dll target/$target/release/build/webview2-com-sys/*/out/x64/WebView2Loader.dll 2>/dev/null | head -n 1)"
[ "$CARRYOVER_LOADER" != "$root/" ] || { echo "WebView2Loader.dll wasn't built" >&2; exit 1; }
export CARRYOVER_EXE CARRYOVER_LOADER
cargo build --quiet --locked --release --target $target --manifest-path installer/Cargo.toml
mkdir -p "$(dirname "$out")"
cp "installer/target/$target/release/Carryover-Setup.exe" "$out"
echo "Wrote $out"
