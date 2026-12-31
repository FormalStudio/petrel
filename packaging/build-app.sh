#!/bin/sh
# Builds and signs Petrel.app, and packs it as Petrel-arm64.zip.
#   packaging/build-app.sh [output directory, default dist]
#
# macOS keeps what an app is allowed by its identifier and the certificate it is signed with. An ad hoc
# signature changes with every build and takes that back, so every release is signed with one certificate:
# PETREL_SIGN_IDENTITY (an identity codesign can already find), or the cert.p12 and p12-password
# in PETREL_SIGNING_DIR.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/dist}
app="$out/Petrel.app"
version=$(sed -nE '/^\[workspace.package\]/,/^\[/s/^version = "(.*)"/\1/p' "$root/Cargo.toml")

cargo build --release --locked --manifest-path "$root/Cargo.toml" -p petrel
mkdir -p "$app/Contents/MacOS"
# Renamed into place, so a server that is running keeps the file it was started from.
cp "$root/target/release/petrel" "$app/Contents/MacOS/petrel.new"
mv -f "$app/Contents/MacOS/petrel.new" "$app/Contents/MacOS/petrel"
sed "s/@VERSION@/$version/" "$root/packaging/Info.plist" >"$app/Contents/Info.plist"

work=$(mktemp -d)
keychain="$work/signing.keychain-db"
# Other builds add and remove their own keychains at the same time, so this edits the current
# search list instead of restoring a snapshot that would drop theirs.
other_keychains() {
  security list-keychains -d user | sed -e 's/^ *"//' -e 's/"$//' | grep -vxF "$keychain" | tr '\n' ' '
}
cleanup() {
  if [ -f "$keychain" ]; then
    # shellcheck disable=SC2046
    security list-keychains -d user -s $(other_keychains)
    security delete-keychain "$keychain" 2>/dev/null || true
  fi
  rm -rf "${work:?}"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP

identity=${PETREL_SIGN_IDENTITY:-}
signing=${PETREL_SIGNING_DIR:-}
if [ -z "$identity" ] && [ -n "$signing" ]; then
  # `security -i` takes its commands from standard input. The arguments of a program can be read by
  # every account of the Mac.
  quoted() { sed -e 's/[\\"]/\\&/g' -e 's/.*/"&"/'; }
  password=$(openssl rand -hex 16)
  security -i >/dev/null <<EOF
create-keychain -p "$password" "$keychain"
set-keychain-settings -lut 3600 "$keychain"
unlock-keychain -p "$password" "$keychain"
import "$signing/cert.p12" -k "$keychain" -P $(quoted <"$signing/p12-password") -T /usr/bin/codesign
set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$keychain"
EOF
  # shellcheck disable=SC2046
  security list-keychains -d user -s "$keychain" $(other_keychains)
  # Not `-v`: macOS lists a self-signed certificate as untrusted, and codesign still uses it.
  identity=$(security find-identity -p codesigning "$keychain" | sed -nE 's/^ *1\) ([0-9A-F]{40}) .*/\1/p' | head -n 1)
  [ -n "$identity" ] || { echo "There is no code signing identity in $signing/cert.p12." >&2; exit 1; }
fi
if [ -z "$identity" ]; then
  echo "No signing identity: signing ad hoc. macOS forgets the permissions at the next build." >&2
  identity=-
fi
# The hardened runtime keeps other programs of this account from loading code into the app and
# using its permissions.
mkdir -p "$app/Contents/Helpers"
swiftc -target arm64-apple-macos27.0 -parse-as-library -O "$root/packaging/Notify.swift" -o "$app/Contents/Helpers/Notify"
codesign --force --options runtime --sign "$identity" "$app/Contents/Helpers/Notify"
codesign --force --options runtime --entitlements "$root/packaging/entitlements.plist" --sign "$identity" "$app"
codesign --verify --strict "$app"
codesign -d -r- "$app" 2>&1 | sed -n 's/^designated => /requirement: /p'
ditto -c -k --keepParent "$app" "$out/Petrel-arm64.zip"
echo "$out/Petrel-arm64.zip"
