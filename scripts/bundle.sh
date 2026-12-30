#!/bin/bash
# Compile et assemble « dist/File Downloader.app ».
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
app="dist/File Downloader.app"
rm -rf "$app" dist/icon.iconset
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" dist/icon.iconset

swift scripts/icon.swift assets/icon.svg dist/icon.iconset
iconutil -c icns dist/icon.iconset -o "$app/Contents/Resources/icon.icns"
rm -rf dist/icon.iconset
cp target/release/file-downloader "$app/Contents/MacOS/file-downloader"

# LSFileQuarantineEnabled : macOS contrôle les programmes téléchargés avant leur ouverture.
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>fr</string>
    <key>CFBundleExecutable</key><string>file-downloader</string>
    <key>CFBundleIconFile</key><string>icon</string>
    <key>CFBundleIdentifier</key><string>local.file-downloader</string>
    <key>CFBundleName</key><string>File Downloader</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSFileQuarantineEnabled</key><true/>
    <key>LSMinimumSystemVersion</key><string>12.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

codesign --force --sign - "$app"
codesign --verify --strict "$app"
echo "$app"
