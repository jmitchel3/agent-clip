#!/usr/bin/env bash
# Stage a matching CLI and macOS app without installing anything.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:?usage: scripts/build-macos.sh OUTPUT_DIRECTORY}"
APP="$OUT/Agent Clip.app"
LABEL=com.agent-clip
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/cli/target}"
export MACOSX_DEPLOYMENT_TARGET=14.0

if [[ -e "$APP" || -e "$OUT/agent-clip" ]]; then
  echo "Choose a clean build directory" >&2
  exit 1
fi
command -v cargo >/dev/null || { echo "Rust is required to build from source" >&2; exit 1; }
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cargo build --release --locked --quiet --manifest-path "$ROOT/cli/Cargo.toml" --target-dir "$TARGET_DIR"
install -m 755 "$TARGET_DIR/release/agent-clip" "$OUT/agent-clip"
VERSION="$("$OUT/agent-clip" --version | awk '{print $2}')"
if [[ -z "$VERSION" ]] || ! grep -Fxq "version = \"$VERSION\"" "$ROOT/herdr/herdr-plugin.toml"; then
  echo "CLI and Herdr versions differ" >&2
  exit 1
fi

swiftc -O -target "$(uname -m)-apple-macosx$MACOSX_DEPLOYMENT_TARGET" -module-cache-path "$TARGET_DIR/swift-module-cache" -o "$APP/Contents/MacOS/AgentClip" "$ROOT/app/AgentClip.swift"
strip -x "$APP/Contents/MacOS/AgentClip"
cp "$ROOT/app/icon/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$LABEL</string>
  <key>CFBundleName</key><string>Agent Clip</string>
  <key>CFBundleExecutable</key><string>AgentClip</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSUIElement</key><true/>
  <key>NSAppleEventsUsageDescription</key>
  <string>Reads the front Terminal tab's directory to filter commands by project, and brings the agent's terminal tab forward when you click a toast.</string>
</dict>
</plist>
EOF
plutil -lint "$APP/Contents/Info.plist"
codesign --force --sign "${AGENT_CLIP_SIGN_IDENTITY:--}" "$APP"
codesign --verify --strict "$APP"
echo "Built Agent Clip $VERSION for $(uname -m)"
