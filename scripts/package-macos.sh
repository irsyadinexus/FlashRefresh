#!/usr/bin/env bash
# Package FlashRefresh as a portable macOS app bundle plus a standalone CLI binary.
#
# Usage: scripts/package-macos.sh <version> <path-to-release-binary>
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 <version> <path-to-release-binary>" >&2
    exit 2
fi

VERSION="$1"
BINARY="$2"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST="$ROOT/dist"
NAME="FlashRefresh-v${VERSION}-macos-arm64-portable"
STAGE="$DIST/$NAME"
APP="$STAGE/FlashRefresh.app"

if [ ! -f "$BINARY" ]; then
    echo "binary not found: $BINARY" >&2
    exit 1
fi
BINARY_KIND="$(file "$BINARY")"
if ! printf '%s' "$BINARY_KIND" | grep -q "Mach-O 64-bit" \
    || ! printf '%s' "$BINARY_KIND" | grep -q "arm64"; then
    echo "expected an Apple Silicon (arm64) Mach-O binary: $BINARY" >&2
    printf '%s\n' "$BINARY_KIND" >&2
    exit 1
fi

rm -rf "$STAGE"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

# The actual TUI/CLI binary lives inside the bundle.
install -m 0755 "$BINARY" "$APP/Contents/MacOS/flashrefresh"

# Finder launches CFBundleExecutable without a TTY. Re-exec in a terminal when
# invoked from a shell, otherwise ask Terminal to run launch.command.
cat > "$APP/Contents/MacOS/FlashRefresh" <<'LAUNCHER'
#!/bin/bash
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
if [ -t 0 ] && [ -t 1 ]; then
    exec "$DIR/flashrefresh" "$@"
fi
exec open -a Terminal "$DIR/launch.command"
LAUNCHER
chmod 0755 "$APP/Contents/MacOS/FlashRefresh"

cat > "$APP/Contents/MacOS/launch.command" <<'COMMAND'
#!/bin/bash
set -u
DIR="$(cd "$(dirname "$0")" && pwd)"
exec "$DIR/flashrefresh"
COMMAND
chmod 0755 "$APP/Contents/MacOS/launch.command"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>FlashRefresh</string>
    <key>CFBundleExecutable</key>
    <string>FlashRefresh</string>
    <key>CFBundleIdentifier</key>
    <string>dev.flashrefresh.FlashRefresh</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>FlashRefresh</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>26.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST

# Also expose the binary at the archive root for terminal users.
install -m 0755 "$BINARY" "$STAGE/flashrefresh"
cp "$ROOT/README.md" "$ROOT/LICENSE" "$STAGE/"

bash -n "$APP/Contents/MacOS/FlashRefresh"
bash -n "$APP/Contents/MacOS/launch.command"
plutil -lint "$APP/Contents/Info.plist"
"$APP/Contents/MacOS/flashrefresh" --version

if command -v codesign >/dev/null 2>&1; then
    # Ad-hoc signatures keep Apple Silicon happy without a Developer ID.
    # Sign the raw CLI binaries first, then seal the app bundle around them.
    codesign --force --sign - "$APP/Contents/MacOS/flashrefresh"
    codesign --force --sign - "$STAGE/flashrefresh"
    codesign --force --sign - "$APP" || echo "warning: bundle signing skipped; nested binaries are signed" >&2
    if codesign --verify --deep --strict --verbose=2 "$APP"; then
        echo "ad-hoc signature verified for FlashRefresh.app"
    else
        echo "warning: codesign verification failed for the wrapper bundle; nested CLI is signed" >&2
    fi
fi

ARCHIVE="$DIST/$NAME.tar.gz"
rm -f "$ARCHIVE"
tar -C "$DIST" -czf "$ARCHIVE" "$NAME"
echo "created $ARCHIVE"
tar -tzf "$ARCHIVE"
