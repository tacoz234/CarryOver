#!/bin/sh
# Builds Carryover.app and Carryover-Mac.dmg, what people download on a Mac.
# Opening the app the first time shows its setup wizard, which offers to
# move it to Applications, joins or starts a group, and adds the login item.
#   package-mac.sh [out-folder]
# Runs on a Mac. With a "Developer ID Application" identity in the keychain
# the app and disk image are signed with it, notarized and stapled, so they
# open with no warning. Notarizing uses the keychain profile carryover-notary
# (xcrun notarytool store-credentials). Without the identity the app is signed
# ad hoc, and the first open needs Privacy & Security › Open Anyway.
#   CARRYOVER_SIGN_IDENTITY  identity to use (default: first Developer ID one)
#   CARRYOVER_NOTARY_PROFILE notarytool profile (default carryover-notary)
#   CARRYOVER_NOTARIZE=0     sign with Developer ID but skip notarizing
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-"$root/target"}
cd "$root"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)

cargo build --quiet --locked --release
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/Carryover.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# Still named copyblip inside the app: login items from earlier versions run
# this exact path, and dragging a new copy over the old app keeps it.
cp target/release/carryover "$app/Contents/MacOS/copyblip"

# The icon, from the 1024px rounded one, at every size macOS asks for.
iconset="$work/Carryover.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
  sips -z $size $size ../assets/icon-rounded.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z $double $double ../assets/icon-rounded.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/Carryover.icns"

# LSUIElement: a menu bar app with no Dock icon. The setup wizard shows one
# while it's open.
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Carryover</string>
  <key>CFBundleDisplayName</key><string>Carryover</string>
  <key>CFBundleIdentifier</key><string>com.coledeterman.carryover</string>
  <key>CFBundleExecutable</key><string>copyblip</string>
  <key>CFBundleIconFile</key><string>Carryover</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>Carryover finds your other computers and iPhone on this network to share the clipboard with them.</string>
  <key>NSBonjourServices</key><array><string>_copyblip._tcp</string></array>
</dict>
</plist>
EOF
identity=${CARRYOVER_SIGN_IDENTITY:-$(security find-identity -v -p codesigning |
  sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | head -n 1)}
profile=${CARRYOVER_NOTARY_PROFILE:-carryover-notary}
if [ -n "$identity" ]; then
  # Hardened runtime and a secure timestamp: both required for notarizing.
  codesign --force --options runtime --timestamp --sign "$identity" "$app"
  codesign --verify --strict "$app"
else
  echo "No Developer ID identity; signing ad hoc." >&2
  codesign --force --deep --sign - "$app"
fi

mkdir -p "$out"
rm -rf "$out/Carryover.app"
ditto "$app" "$out/Carryover.app"

# A disk image with the app beside a link to Applications, to drag onto.
image="$work/image"
mkdir "$image"
ditto "$app" "$image/Carryover.app"
ln -s /Applications "$image/Applications"
rm -f "$out/Carryover-Mac.dmg"
hdiutil create -quiet -volname Carryover -srcfolder "$image" -ov -format UDZO "$out/Carryover-Mac.dmg"
if [ -n "$identity" ]; then
  codesign --force --timestamp --sign "$identity" "$out/Carryover-Mac.dmg"
  if [ "${CARRYOVER_NOTARIZE:-1}" != 0 ]; then
    # Notarizing the disk image covers the app inside it. Stapling attaches
    # the ticket to both, so they open offline too.
    xcrun notarytool submit "$out/Carryover-Mac.dmg" --keychain-profile "$profile" --wait
    xcrun stapler staple "$out/Carryover-Mac.dmg"
    xcrun stapler staple "$out/Carryover.app"
    spctl --assess --type open --context context:primary-signature -v "$out/Carryover-Mac.dmg"
    spctl --assess --type execute -v "$out/Carryover.app"
  fi
fi
echo "Wrote $out/Carryover.app and $out/Carryover-Mac.dmg"
