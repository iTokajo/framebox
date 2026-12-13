#!/bin/sh
# Wraps the release binary in a minimal macOS .app bundle. If dylibbundler
# is installed (brew install dylibbundler), libmpv and its libraries are
# copied into the bundle so it runs without Homebrew's mpv.
set -e
cd "$(dirname "$0")/.."
cargo build --release
APP=target/release/"Framebox.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks"
cp assets/icon/icon.icns "$APP/Contents/Resources/icon.icns"
cp target/release/framebox "$APP/Contents/MacOS/framebox"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Framebox</string>
  <key>CFBundleDisplayName</key><string>Framebox</string>
  <key>CFBundleIdentifier</key><string>dev.framebox</string>
  <key>CFBundleExecutable</key><string>framebox</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.video</string>
</dict></plist>
PLIST
MPV=""
for d in /opt/homebrew/lib /usr/local/lib; do
  [ -f "$d/libmpv.2.dylib" ] && MPV="$d/libmpv.2.dylib" && break
done
if [ -n "$MPV" ] && command -v dylibbundler >/dev/null; then
  cp "$MPV" "$APP/Contents/Frameworks/libmpv.2.dylib"
  chmod u+w "$APP/Contents/Frameworks/libmpv.2.dylib"
  dylibbundler -of -b -x "$APP/Contents/Frameworks/libmpv.2.dylib" \
    -d "$APP/Contents/Frameworks/" -p @loader_path/
  echo "Bundled libmpv."
else
  echo "Not bundling libmpv (needs Homebrew mpv and dylibbundler); the app will use Homebrew's."
fi
echo "Built $APP"
