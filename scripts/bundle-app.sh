#!/bin/bash
# Builds a minimal Koma.app around the release binary:
# one executable, LSUIElement (no Dock icon), ad-hoc signed.
#
#   scripts/bundle-app.sh [output-dir]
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

if [ "${KOMA_SKIP_BUILD:-0}" != "1" ]; then
    echo "==> cargo build --release"
    (cd "$ROOT" && cargo build --release)
fi

if [ ! -x "$BIN" ]; then
    echo "missing $BIN (cargo build --release first)" >&2
    exit 2
fi

echo "==> $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/koma"
chmod +x "$APP/Contents/MacOS/koma"

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>Koma</string>
    <key>CFBundleExecutable</key>
    <string>koma</string>
    <key>CFBundleIdentifier</key>
    <string>com.blueberrycongee.koma</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Koma</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <!-- A menu-bar app: no Dock icon, no app switcher entry. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSHumanReadableCopyright</key>
    <string>MIT. Built with NSH.</string>
</dict>
</plist>
PLIST

# Sign the executable and then the bundle with one ad-hoc identity.
codesign --force --sign - --timestamp=none "$APP/Contents/MacOS/koma" >/dev/null
codesign --force --sign - --timestamp=none --identifier com.blueberrycongee.koma "$APP" >/dev/null
codesign --verify --strict --verbose=2 "$APP" 2>&1 | tail -3

echo
echo "bundle: $APP ($(du -sh "$APP" | awk '{print $1}'))"
echo "binary: $(stat -f '%z' "$APP/Contents/MacOS/koma" | awk '{printf "%.1f MiB", $1/1048576}')"
echo "run:    open -a \"$APP\"                 # resident agent"
echo "        \"$APP/Contents/MacOS/koma\" --capture --headless"
echo "        \"$APP/Contents/MacOS/koma\" --tcc-probe /tmp/koma/tcc.txt"
