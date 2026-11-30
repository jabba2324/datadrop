#!/bin/bash
# Build DataDrop.app and a .dmg around it, from the release binaries.
#   packaging/macos/package.sh <version> <target> <out-dir>
# Signed with a Developer ID and notarised when these are set (repository secrets):
#   APPLE_CERTIFICATE (base64 .p12), APPLE_CERTIFICATE_PASSWORD, APPLE_SIGNING_IDENTITY,
#   and for notarising either an App Store Connect API key
#     APPLE_API_KEY (the .p8's contents), APPLE_API_KEY_ID, APPLE_API_ISSUER
#   or an Apple ID
#     APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD (an app-specific password).
# Otherwise it's signed ad hoc (it then opens with right-click → Open the first time).
# Signing also signs the binaries in target/<target>/release in place, so run this
# before they're put in the CLI archives.
set -euo pipefail
version="$1"; target="$2"; out="$3"
here="$(cd "$(dirname "$0")" && pwd)"
bin="target/$target/release"
work="$(mktemp -d)"
app="$work/DataDrop.app"

signed=""
if [ -n "${APPLE_CERTIFICATE:-}" ] && [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  keychain="$work/signing.keychain-db"
  pw="$(uuidgen)"
  security create-keychain -p "$pw" "$keychain"
  security set-keychain-settings -lut 3600 "$keychain"
  security unlock-keychain -p "$pw" "$keychain"
  echo "$APPLE_CERTIFICATE" | base64 --decode > "$work/cert.p12"
  security import "$work/cert.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
  rm -f "$work/cert.p12"
  security set-key-partition-list -S apple-tool:,apple: -s -k "$pw" "$keychain" >/dev/null
  # Added to the keychains searched (the existing ones, one argument each).
  # shellcheck disable=SC2046
  security list-keychains -d user -s "$keychain" $(security list-keychains -d user | tr -d '"')
  trap 'security delete-keychain "$keychain" 2>/dev/null || true' EXIT
  signed=yes
fi

sign() {
  codesign --force --options runtime --timestamp --entitlements "$here/entitlements.plist" \
    --sign "$APPLE_SIGNING_IDENTITY" "$@"
}

notarise=""
if [ -n "$signed" ]; then
  if [ -n "${APPLE_API_KEY:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ]; then
    (umask 077; printf '%s\n' "$APPLE_API_KEY" > "$work/api-key.p8")
    notarise=(--key "$work/api-key.p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER")
  elif [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
    notarise=(--apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD")
  else
    echo "::warning::Signed but not notarised: set APPLE_API_KEY, APPLE_API_KEY_ID and APPLE_API_ISSUER (or APPLE_ID, APPLE_TEAM_ID and APPLE_APP_PASSWORD)"
  fi
fi

# Submits a file for notarisation and fails, with Apple's log, unless it's accepted.
notarise_file() {
  local result id status
  result="$(xcrun notarytool submit "$1" "${notarise[@]}" --wait --output-format json)"
  echo "$result"
  id="$(plutil -extract id raw -o - - <<<"$result")"
  status="$(plutil -extract status raw -o - - <<<"$result")"
  if [ "$status" != "Accepted" ]; then
    xcrun notarytool log "$id" "${notarise[@]}" || true
    echo "::error::Notarising $(basename "$1") failed: $status" >&2
    exit 1
  fi
}

# The bare binaries, for the CLI archives. A ticket can't be stapled to a bare
# binary, but once notarised Gatekeeper finds it online the first time it runs.
if [ -n "$signed" ]; then
  sign "$bin/datadrop" "$bin/datadrop-gui"
  if [ -n "$notarise" ]; then
    ditto -c -k --keepParent "$bin/datadrop" "$work/cli.zip"
    zip -qj "$work/cli.zip" "$bin/datadrop-gui"
    notarise_file "$work/cli.zip"
  fi
fi

mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin/datadrop-gui" "$bin/datadrop" "$app/Contents/MacOS/"
sed "s/__VERSION__/${version#v}/g" "$here/Info.plist" > "$app/Contents/Info.plist"

# The icon, from the 1024 px PNG.
iconset="$work/DataDrop.iconset"
mkdir "$iconset"
for s in 16 32 128 256 512; do
  sips -z $s $s "$here/../icon.png" --out "$iconset/icon_${s}x${s}.png" >/dev/null
  d=$((s * 2)); sips -z $d $d "$here/../icon.png" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/DataDrop.icns"

if [ -n "$signed" ]; then
  # datadrop is already signed; signing the bundle signs datadrop-gui, its main executable.
  sign "$app"
else
  echo "::warning::No Apple signing identity: DataDrop.app is signed ad hoc, not notarised"
  codesign --force --deep --sign - "$app"
fi

# The disk image: the app and a link to Applications.
stage="$work/dmg"
mkdir "$stage"
cp -R "$app" "$stage/"
ln -s /Applications "$stage/Applications"
dmg="$out/DataDrop-$version-$target.dmg"
rm -f "$dmg"
# diskutil image replaces hdiutil's create on newer macOS; older runners only have hdiutil.
if diskutil image create from -h >/dev/null 2>&1; then
  # It writes progress to stderr: shown only if it fails.
  if ! diskutil image create from --format UDZO --volumeName "DataDrop" "$stage" "$dmg" \
      >/dev/null 2>"$work/dmg.log"; then
    cat "$work/dmg.log" >&2
    exit 1
  fi
else
  hdiutil create -volname "DataDrop" -srcfolder "$stage" -format UDZO "$dmg" >/dev/null
fi

if [ -n "$signed" ]; then
  codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$dmg"
  if [ -n "$notarise" ]; then
    notarise_file "$dmg"
    xcrun stapler staple "$dmg"
  fi
fi
echo "Made $dmg"
