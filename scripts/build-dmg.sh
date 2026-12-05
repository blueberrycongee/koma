#!/bin/bash
# Build a clean, distributable Koma DMG:
#
#   Koma.app  +  /Applications symlink  +  a tidy volume name
#
#   scripts/build-dmg.sh [output-dir]
#
# Output: build/Koma-<version>-<arch>.dmg and its .sha256 checksum.
#
# Environment:
#   KOMA_VERSION       override the version (default: the built app's Info.plist)
#   KOMA_ARCH          override the architecture in the file name (default: uname -m)
#   KOMA_SKIP_BUILD=1  reuse target/release/koma
#   KOMA_SKIP_BUNDLE=1 reuse build/Koma.app
#   CODESIGN_IDENTITY  forwarded to scripts/bundle-app.sh
#
# The DMG is created with hdiutil, attached read-only, inspected (both the app
# and the Applications symlink must be present), detached, and hashed. This is
# the same path release.yml uses.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$ROOT/build}"
APP="$OUT/Koma.app"
STAGE="$OUT/dmg"
DMG_MOUNT="$OUT/dmg-mount"
VOLUME_NAME="Koma"

if [ "${KOMA_SKIP_BUNDLE:-0}" != "1" ]; then
    "$ROOT/scripts/bundle-app.sh" "$OUT"
fi

if [ ! -d "$APP" ]; then
    echo "missing $APP (run scripts/bundle-app.sh first)" >&2
    exit 2
fi

VERSION="${KOMA_VERSION:-$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' \
    "$APP/Contents/Info.plist")}"
ARCH="${KOMA_ARCH:-$(uname -m)}"
case "$ARCH" in
    arm64 | aarch64) EXPECTED_ARCH=arm64 ;;
    x86_64 | amd64) EXPECTED_ARCH=x86_64 ;;
    *) EXPECTED_ARCH="$ARCH" ;;
esac
BUNDLE_ARCH="$(lipo -archs "$APP/Contents/MacOS/koma" | awk '{print $1}')"
if [ "$BUNDLE_ARCH" != "$EXPECTED_ARCH" ]; then
    echo "Koma.app is $BUNDLE_ARCH, but the DMG is named for $ARCH" >&2
    exit 2
fi
DMG="$OUT/Koma-${VERSION}-${ARCH}.dmg"
CHECKSUM="$DMG.sha256"

attached=0
cleanup() {
    if [ "$attached" -eq 1 ]; then
        hdiutil detach "$DMG_MOUNT" -force >/dev/null 2>&1 || true
    fi
    rm -rf "$STAGE" "$DMG_MOUNT"
}
trap cleanup EXIT

echo "==> staging Koma $VERSION ($ARCH)"
rm -rf "$STAGE" "$DMG_MOUNT" "$DMG" "$CHECKSUM"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/Koma.app"
ln -s /Applications "$STAGE/Applications"

# Keep the image free of Finder droppings and xattrs.
find "$STAGE" -name .DS_Store -delete 2>/dev/null || true

echo "==> hdiutil create (UDZO, volume \"$VOLUME_NAME\")"
hdiutil create \
    -volname "$VOLUME_NAME" \
    -srcfolder "$STAGE" \
    -format UDZO \
    -fs HFS+ \
    -ov \
    -quiet \
    "$DMG"

echo "==> verifying the image mounts and contains the app + Applications link"
mkdir -p "$DMG_MOUNT"
hdiutil attach "$DMG" -readonly -nobrowse -noautoopen -mountpoint "$DMG_MOUNT" >/dev/null
attached=1

[ -x "$DMG_MOUNT/Koma.app/Contents/MacOS/koma" ] || {
    echo "Koma.app is missing or not executable inside the DMG" >&2
    exit 1
}
[ -f "$DMG_MOUNT/Koma.app/Contents/Resources/Koma.icns" ] || {
    echo "Koma.icns is missing inside the DMG" >&2
    exit 1
}
[ -L "$DMG_MOUNT/Applications" ] || {
    echo "the Applications symlink is missing inside the DMG" >&2
    exit 1
}
[ "$(readlink "$DMG_MOUNT/Applications")" = "/Applications" ] || {
    echo "the Applications symlink does not point at /Applications" >&2
    exit 1
}
/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' \
    "$DMG_MOUNT/Koma.app/Contents/Info.plist" | grep -qx "$VERSION" || {
    echo "the version inside the DMG does not match $VERSION" >&2
    exit 1
}
codesign --verify --strict "$DMG_MOUNT/Koma.app" >/dev/null 2>&1 || {
    echo "the app's signature does not verify after mounting" >&2
    exit 1
}

hdiutil detach "$DMG_MOUNT" -force >/dev/null
attached=0
rmdir "$DMG_MOUNT"

echo "==> sha256"
(cd "$OUT" && shasum -a 256 "$(basename "$DMG")" > "$(basename "$CHECKSUM")")
cat "$CHECKSUM"

echo
echo "dmg:      $DMG ($(du -h "$DMG" | awk '{print $1}'))"
echo "checksum: $CHECKSUM"
echo "install:  open \"$DMG\" && drag Koma to Applications"
