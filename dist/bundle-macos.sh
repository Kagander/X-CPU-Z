#!/bin/sh
# Wrap the xcpuz binary in a .app bundle.
#
# A bare Mach-O binary runs and draws a window, but macOS treats it as a
# faceless process: no Dock name, no bundle identifier, and screen-recording or
# accessibility grants have nothing to attach to. A GUI tool wants a bundle.
set -eu
cd "$(dirname "$0")/.."
cargo build --release -p xcpuz-gui
APP="dist/xcpuz.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/xcpuz "$APP/Contents/MacOS/xcpuz"
# Committed rather than rendered here: building the app should not need a
# browser. Regenerate it with dist/make-icon.sh after editing assets/icon.svg.
cp dist/xcpuz.icns "$APP/Contents/Resources/xcpuz.icns"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>               <string>xcpuz</string>
  <key>CFBundleDisplayName</key>        <string>xcpuz</string>
  <key>CFBundleIdentifier</key>         <string>dev.xcpuz.app</string>
  <key>CFBundleExecutable</key>         <string>xcpuz</string>
  <key>CFBundleIconFile</key>           <string>xcpuz.icns</string>
  <key>CFBundlePackageType</key>        <string>APPL</string>
  <key>CFBundleShortVersionString</key> <string>0.1.0</string>
  <key>CFBundleVersion</key>            <string>0.1.0</string>
  <key>LSMinimumSystemVersion</key>     <string>11.0</string>
  <key>NSHighResolutionCapable</key>    <true/>
  <key>LSApplicationCategoryType</key>  <string>public.app-category.utilities</string>
</dict>
</plist>
PLIST
# Ad-hoc signature: enough for local use. Replace with a Developer ID to ship.
codesign --force --sign - "$APP"
# Finder caches a bundle's icon and will happily keep serving the previous one
# for a bundle rebuilt at the same path. Touching the bundle invalidates it.
touch "$APP"
echo "built $APP"
