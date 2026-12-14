#!/usr/bin/env bash
# Builds the menu bar app, installs the CLI, and registers a LaunchAgent so the app starts at login.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
APP="$HOME/Applications/Agent Clip.app"
BIN_DIR="$HOME/.local/bin"
LABEL="com.agent-clip"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

# Complete compilation and signature checks before changing a running installation.
if [[ -f "$ROOT/cli/Cargo.toml" ]]; then
  STAGE="$(mktemp -d "${TMPDIR:-/tmp}/agent-clip-install.XXXXXXXX")"
  trap 'rm -rf "$STAGE"' EXIT
  SIGN_ID="${AGENT_CLIP_SIGN_IDENTITY:-}"
  if [ -z "$SIGN_ID" ]; then
    IDENTITIES="$(security find-identity -v -p codesigning 2>/dev/null || true)"
    if [[ "$IDENTITIES" == *'"Agent Clip Local"'* ]]; then
      SIGN_ID="Agent Clip Local"
    else
      SIGN_ID="$(sed -n 's/.*"\(Apple Development: [^"]*\)".*/\1/p' <<< "$IDENTITIES" | sed -n '1p')"
    fi
  fi
  AGENT_CLIP_SIGN_IDENTITY="$SIGN_ID" "$ROOT/scripts/build-macos.sh" "$STAGE"
  if [[ -z "$SIGN_ID" || "$SIGN_ID" == - ]]; then
    echo "Ad-hoc signing can reset Automation permissions on rebuild. Set AGENT_CLIP_SIGN_IDENTITY to use a local certificate."
  fi
else
  STAGE="$ROOT"
fi
codesign --verify --strict --all-architectures "$STAGE/Agent Clip.app"
codesign --verify --strict --all-architectures "$STAGE/agent-clip"
VERSION="$(plutil -extract CFBundleShortVersionString raw -o - "$STAGE/Agent Clip.app/Contents/Info.plist")"
if [[ "$("$STAGE/agent-clip" --version)" != "agent-clip $VERSION" ]] ||
   ! grep -Fxq "version = \"$VERSION\"" "$ROOT/herdr/herdr-plugin.toml"; then
  echo "The app, CLI and Herdr plugin must be from the same release." >&2
  exit 1
fi

# Migrate an install from when this was called agent-clipboard: stop and remove the old app, keep the clip history.
OLD_LABEL="com.agent-clipboard"
launchctl bootout "gui/$(id -u)/$OLD_LABEL" 2>/dev/null || true
rm -rf "$HOME/Library/LaunchAgents/$OLD_LABEL.plist" "$HOME/Applications/Agent Clipboard.app"
if [ -d "$HOME/.agent-clipboard" ] && [ ! -e "$HOME/.agent-clip" ]; then
  mv "$HOME/.agent-clipboard" "$HOME/.agent-clip"
fi

mkdir -p "$HOME/Applications" "$BIN_DIR" "$HOME/Library/LaunchAgents" "$HOME/.agent-clip"
chmod 700 "$HOME/.agent-clip"
launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
ditto "$STAGE/Agent Clip.app" "$APP"
codesign --verify --strict "$APP"

# Copied, not linked, so `cargo clean` or deleting the checkout doesn't break the command.
rm -f "$BIN_DIR/agent-clip"
install -m 755 "$STAGE/agent-clip" "$BIN_DIR/agent-clip"

cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array/>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict>
</plist>
EOF
# Let the property-list writer escape special characters in the home directory.
plutil -insert ProgramArguments.0 -string "$APP/Contents/MacOS/AgentClip" "$PLIST"

# bootout returns before the old instance is gone; retry until bootstrap is accepted.
for _ in 1 2 3 4 5 6 7 8 9 10; do
  launchctl bootstrap "gui/$(id -u)" "$PLIST" 2>/dev/null && break
  sleep 0.5
done
launchctl print "gui/$(id -u)/$LABEL" >/dev/null
echo "installed: $APP, $BIN_DIR/agent-clip"

# Herdr users get the in-terminal picker and panel as a plugin (linked to this checkout).
if command -v herdr >/dev/null; then
  herdr plugin link "$ROOT/herdr" >/dev/null && echo "linked herdr plugin: agent-clip"
fi
