#!/bin/bash
# Build Koma.app around the release binary:
# one executable, LSUIElement (no Dock icon), the Koma icon, complete
# Info.plist metadata and a signature that defaults to ad-hoc.
#
#   scripts/bundle-app.sh [output-dir]
#
# Environment:
#   KOMA_VERSION          override CFBundleShortVersionString (default: Cargo.toml)
#   KOMA_BUILD            override CFBundleVersion (default: git commit count)
#   KOMA_BUNDLE_ID        override CFBundleIdentifier
#   CODESIGN_IDENTITY     "-" for ad-hoc (default) or a Developer ID identity
#   KOMA_SKIP_BUILD=1     reuse target/release/koma
#
# TCC: Screen Recording is granted to the app bundle's code identity. An
# ad-hoc signature has a new cdhash on every build, so macOS treats each
# build as a new app and asks again; a Developer ID signature keeps the
# grant across rebuilds. The helper (`koma --capture`) is the same
# executable inside the same bundle and therefore reuses the grant.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$ROOT/build}"
APP="$OUT/Koma.app"
BIN="$ROOT/target/release/koma"
ICON="$ROOT/assets/Koma.icns"
PLIST="$APP/Contents/Info.plist"

VERSION="${KOMA_VERSION:-$(awk -F'"' '/^version = / { print $2; exit }' "$ROOT/Cargo.toml")}"
BUILD="${KOMA_BUILD:-$(git -C "$ROOT" rev-list --count HEAD 2>/dev/null || echo 1)}"
BUNDLE_ID="${KOMA_BUNDLE_ID:-com.blueberrycongee.koma}"
IDENTITY="${CODESIGN_IDENTITY:--}"

if [ -z "$VERSION" ]; then
    echo "could not read the package version from Cargo.toml" >&2
    exit 2
fi

if [ ! -f "$ICON" ]; then
    echo "missing $ICON" >&2
    echo "run: python3 scripts/generate-icons.py" >&2
    exit 2
fi

if [ "${KOMA_SKIP_BUILD:-0}" != "1" ]; then
    echo "==> cargo build --release"
    (cd "$ROOT" && cargo build --release)
fi

if [ ! -x "$BIN" ]; then
    echo "missing $BIN (cargo build --release first)" >&2
    exit 2
fi

echo "==> $APP (Koma $VERSION, build $BUILD, $IDENTITY)"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN" "$APP/Contents/MacOS/koma"
chmod +x "$APP/Contents/MacOS/koma"

# Keep symbols out of the shipped binary but preserve them beside the bundle
# for crash triage. (`Cargo.toml` cannot set `strip = true`: this machine's
# rust-objcopy cannot load libLLVM.dylib, so packaging does it with Apple's
# tools after the link.)
if command -v dsymutil >/dev/null 2>&1; then
    dsymutil "$APP/Contents/MacOS/koma" -o "$APP.dSYM" >/dev/null 2>&1 || true
fi
strip -x "$APP/Contents/MacOS/koma"

cp "$ICON" "$APP/Contents/Resources/Koma.icns"
cp "$ROOT/assets/menubar-template.png" "$APP/Contents/Resources/"
cp "$ROOT/assets/menubar-template@2x.png" "$APP/Contents/Resources/"
cp "$ROOT/LICENSE" "$APP/Contents/Resources/LICENSE"
printf 'APPL????' > "$APP/Contents/PkgInfo"

# `cat` rather than a quoted heredoc: the metadata below is generated.
cat > "$PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleLocalizations</key>
    <array>
        <string>en</string>
        <string>zh_CN</string>
    </array>
    <key>CFBundleDisplayName</key>
    <string>Koma</string>
    <key>CFBundleExecutable</key>
    <string>koma</string>
    <key>CFBundleIconFile</key>
    <string>Koma.icns</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Koma</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <!-- A menu-bar app: no Dock icon, no app switcher entry. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © blueberrycongee. MIT License.</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <!-- Shown by the first ScreenCaptureKit request. Koma only captures the
         region the user selects, locally, and never uploads a frame. -->
    <key>NSScreenCaptureUsageDescription</key>
    <string>Koma captures only the screen region you select. Frames are processed locally on this Mac and are never uploaded.</string>
</dict>
</plist>
PLIST

plutil -lint "$PLIST" >/dev/null

# A quarantine-free bundle is what a fresh `codesign` run expects.
xattr -cr "$APP" 2>/dev/null || true

echo "==> codesign ($IDENTITY)"
if [ "$IDENTITY" = "-" ]; then
    codesign --force --sign - --timestamp=none --identifier "$BUNDLE_ID" \
        "$APP/Contents/MacOS/koma" >/dev/null
    codesign --force --sign - --timestamp=none --identifier "$BUNDLE_ID" \
        "$APP" >/dev/null
else
    codesign --force --options runtime --timestamp --identifier "$BUNDLE_ID" \
        --sign "$IDENTITY" "$APP/Contents/MacOS/koma" >/dev/null
    codesign --force --options runtime --timestamp --identifier "$BUNDLE_ID" \
        --sign "$IDENTITY" "$APP" >/dev/null
fi
codesign --verify --strict --verbose=2 "$APP" 2>&1 | tail -3

echo
echo "bundle: $APP ($(du -sh "$APP" | awk '{print $1}'))"
echo "version: $VERSION ($BUILD)"
echo "binary: $(stat -f '%z' "$APP/Contents/MacOS/koma" | awk '{printf "%.1f MiB", $1/1048576}')"
echo "icon:   $(stat -f '%z' "$APP/Contents/Resources/Koma.icns" | awk '{printf "%.0f KiB", $1/1024}')"
echo "run:    open -a \"$APP\"                 # resident agent"
echo "        \"$APP/Contents/MacOS/koma\" --capture --headless"
echo "        \"$APP/Contents/MacOS/koma\" --tcc-probe /tmp/koma/tcc.txt"
