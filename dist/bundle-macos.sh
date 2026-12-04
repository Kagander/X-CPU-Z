#!/bin/sh
# Wrap the xcpuz binary in a .app bundle.
#
# A bare Mach-O binary runs and draws a window, but macOS treats it as a
# faceless process: no Dock name, no bundle identifier, and screen-recording or
# accessibility grants have nothing to attach to. A GUI tool wants a bundle.
#
# With no argument it builds for this host. Given one, it wraps that binary
# instead, which is how the release workflow ships a universal build.
set -eu
cd "$(dirname "$0")/.."
if [ $# -ge 1 ]; then
  BIN=$1
  [ -f "$BIN" ] || { echo "no such binary: $BIN" >&2; exit 1; }
else
  cargo build --release -p xcpuz-gui
  BIN=target/release/xcpuz
fi
# The bundle directory is what Finder and the Dock show, so it carries
# the display name. Everything inside it - the executable, the icon file,
# the identifier - keeps the short name, which is why the paths below do
# not match the directory.
APP="dist/X-CPU-Z.app"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/xcpuz"
# Committed rather than rendered here: building the app should not need a
# browser. Regenerate it with dist/make-icon.sh after editing assets/icon.svg.
cp dist/xcpuz.icns "$APP/Contents/Resources/xcpuz.icns"
# Read rather than written here. A literal in this file is a second place
# the version lives, and it drifted: every bundle from 0.1.0 to 0.1.2 told
# Finder it was 0.1.0 while the app's own About box read the crate version.
VERSION=$(awk '/^\[workspace\.package\]/{p=1; next} /^\[/{p=0} p && /^version[[:space:]]*=/{gsub(/[^0-9.]/, "", $0); print; exit}' Cargo.toml)
case "$VERSION" in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "could not read the version out of Cargo.toml (got '$VERSION')" >&2; exit 1 ;;
esac

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <!-- Display name and identifier are deliberately different: the Dock and
       the menu bar read the first two, while the identifier, the executable
       and the on-disk paths stay xcpuz so saved state and signing survive a
       rename. Keep these in step with xcpuz_core::DISPLAY_NAME. -->
  <key>CFBundleName</key>               <string>X-CPU-Z</string>
  <key>CFBundleDisplayName</key>        <string>X-CPU-Z</string>
  <key>CFBundleIdentifier</key>         <string>dev.xcpuz.app</string>
  <key>CFBundleExecutable</key>         <string>xcpuz</string>
  <key>CFBundleIconFile</key>           <string>xcpuz.icns</string>
  <key>CFBundlePackageType</key>        <string>APPL</string>
  <key>CFBundleShortVersionString</key> <string>${VERSION}</string>
  <key>CFBundleVersion</key>            <string>${VERSION}</string>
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
