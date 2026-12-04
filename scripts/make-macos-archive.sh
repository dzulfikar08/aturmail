#!/usr/bin/env bash
# Packages the native release binary as a Mac application for the build architecture.
set -euo pipefail

version=${1:?version}
output=${2:?output directory}
binary=${3:-target/release/aturmail}
root=$(cd "$(dirname "$0")/.." && pwd)
arch=$(uname -m)
[[ "$(uname -s)" == Darwin ]]
lipo "$binary" -verify_arch "$arch"
[[ "$("$binary" --version)" == "aturmail $version" ]]

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
app="$stage/Aturmail.app"
resources="$app/Contents/Resources"
iconset="$stage/Aturmail.iconset"
mkdir -p "$app/Contents/MacOS" "$resources" "$iconset" "$output"
install -m755 "$binary" "$app/Contents/MacOS/aturmail"
install -m644 "$root/crates/overlook-app/Info.plist" "$app/Contents/Info.plist"
cp "$root/LICENSE" "$root/branding/fonts/Inter-LICENSE.txt" \
  "$root/branding/fonts/SourceSerif-LICENSE.md" "$resources/"

for size in 16 32 128 256; do
  cp "$root/branding/aturmail/aturmail-icon-$size.png" "$iconset/icon_${size}x${size}.png"
  cp "$root/branding/aturmail/aturmail-icon-$((size * 2)).png" "$iconset/icon_${size}x${size}@2x.png"
done
cp "$root/branding/aturmail/aturmail-icon-512.png" "$iconset/icon_512x512.png"
iconutil -c icns "$iconset" -o "$resources/Aturmail.icns"

/usr/libexec/PlistBuddy -c "Add :CFBundleShortVersionString string $version" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Add :CFBundleVersion string $version" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Add :CFBundleIconFile string Aturmail.icns" "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
# Developer ID signature with the hardened runtime when MACOS_SIGN_IDENTITY names one (CI
# imports it with scripts/macos-ci-keychain.sh); ad-hoc otherwise. One executable and no
# nested code, so no --deep, and no entitlements: no JIT, sandbox or third-party dylibs.
if [[ -n ${MACOS_SIGN_IDENTITY:-} ]]; then
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$app"
else
  codesign --force --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"

# Notarisation with an App Store Connect API key (NOTARY_KEY_PATH, NOTARY_KEY_ID,
# NOTARY_ISSUER_ID), then the ticket is stapled to the app so Gatekeeper accepts it offline.
if [[ -n ${NOTARY_KEY_PATH:-} ]]; then
  [[ -n ${MACOS_SIGN_IDENTITY:-} ]] || { echo "notarisation needs MACOS_SIGN_IDENTITY" >&2; exit 1; }
  submission="$stage/notarize.zip"
  result="$stage/notarize.json"
  ditto -c -k --keepParent "$app" "$submission"
  # notarytool exits 0 for a finished but rejected submission, so read the status.
  xcrun notarytool submit "$submission" --key "$NOTARY_KEY_PATH" --key-id "${NOTARY_KEY_ID:?}" \
    --issuer "${NOTARY_ISSUER_ID:?}" --wait --timeout 1h --output-format json > "$result" || true
  cat "$result"; echo
  status=$(plutil -extract status raw -o - "$result" 2>/dev/null || true)
  if [[ $status != Accepted ]]; then
    echo "notarisation status '${status:-unknown}'" >&2
    id=$(plutil -extract id raw -o - "$result" 2>/dev/null || true)
    [[ -z $id ]] || xcrun notarytool log "$id" --key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" \
      --issuer "$NOTARY_ISSUER_ID" >&2 || true
    exit 1
  fi
  # Stapling fetches the ticket from Apple's CDN, which can lag or drop the connection.
  for attempt in 1 2 3 4 5; do
    xcrun stapler staple "$app" && break
    [[ $attempt -lt 5 ]] || exit 1
    sleep $((attempt * 15))
  done
  xcrun stapler validate "$app"
  spctl --assess --type execute --verbose=2 "$app"
fi

archive="$output/aturmail-$version-$arch-macos.zip"
ditto -c -k --keepParent "$app" "$archive"
printf '%s\n' "$archive"
