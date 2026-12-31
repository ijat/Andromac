#!/bin/sh
# Builds target/Andromac.app (signed for this Mac only).
set -eu
cd "$(dirname "$0")/.."
cargo build --release
app=target/Andromac.app
mkdir -p "$app/Contents/MacOS"
cp target/release/andromac "$app/Contents/MacOS/andromac"
cat > "$app/Contents/Info.plist" <<'P'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>andromac</string>
<key>CFBundleIdentifier</key><string>my.ijat.andromac</string>
<key>CFBundleName</key><string>Andromac</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
P
codesign --force --sign - "$app"
echo "$app"
