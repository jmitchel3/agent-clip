#!/usr/bin/env bash
# Stage a matching CLI and macOS app without installing anything.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:?usage: scripts/build-macos.sh OUTPUT_DIRECTORY [--universal]}"
ARCH="$(uname -m)"
if [[ $# -gt 2 || ( $# -eq 2 && $2 != --universal ) ]]; then
  echo "usage: scripts/build-macos.sh OUTPUT_DIRECTORY [--universal]" >&2
  exit 2
fi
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
build_cli() {
  cargo build --release --locked --quiet --manifest-path "$ROOT/cli/Cargo.toml" --target-dir "$TARGET_DIR" "$@"
}

build_app_slice() {
  swiftc -O -target "$1-apple-macosx$MACOSX_DEPLOYMENT_TARGET" -module-cache-path "$TARGET_DIR/swift-module-cache" \
    -o "$2/AgentClip" "$ROOT/app/AgentClip.swift"
}

# Always build the host tools for the test suite. Only release packaging
# needs the other Rust standard library and the second Swift compilation.
build_cli
build_app_slice "$ARCH" "$TARGET_DIR/release"
if [[ ${2:-} == --universal ]]; then
  case "$ARCH" in
    arm64) other_arch=x86_64; target=x86_64-apple-darwin ;;
    x86_64) other_arch=arm64; target=aarch64-apple-darwin ;;
    *) echo "Unsupported build architecture: $ARCH" >&2; exit 1 ;;
  esac
  build_cli --target "$target"
  build_app_slice "$other_arch" "$TARGET_DIR/$target/release"
  lipo -create "$TARGET_DIR/release/agent-clip" "$TARGET_DIR/$target/release/agent-clip" -output "$OUT/agent-clip"
  lipo -create "$TARGET_DIR/release/AgentClip" "$TARGET_DIR/$target/release/AgentClip" -output "$APP/Contents/MacOS/AgentClip"
  ARCH=universal
else
  install -m 755 "$TARGET_DIR/release/agent-clip" "$OUT/agent-clip"
  install -m 755 "$TARGET_DIR/release/AgentClip" "$APP/Contents/MacOS/AgentClip"
fi
# Intel executables do not get the linker's implicit ad-hoc signature.
codesign --force --sign - "$OUT/agent-clip"
codesign --verify --strict --all-architectures "$OUT/agent-clip"
VERSION="$("$OUT/agent-clip" --version | awk '{print $2}')"
if [[ -z "$VERSION" ]] || ! grep -Fxq "version = \"$VERSION\"" "$ROOT/herdr/herdr-plugin.toml"; then
  echo "CLI and Herdr versions differ" >&2
  exit 1
fi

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
  <key>CFBundleURLTypes</key>
  <array><dict>
    <key>CFBundleURLName</key><string>$LABEL</string>
    <key>CFBundleURLSchemes</key><array><string>agent-clip</string></array>
  </dict></array>
  <key>NSAppleEventsUsageDescription</key>
  <string>Reads the front Terminal tab's directory to filter commands by project, and brings the agent's terminal tab forward when you click a toast.</string>
</dict>
</plist>
EOF
plutil -lint "$APP/Contents/Info.plist"
codesign --force --sign "${AGENT_CLIP_SIGN_IDENTITY:--}" "$APP"
codesign --verify --strict --all-architectures "$APP"
echo "Built Agent Clip $VERSION for $ARCH"
