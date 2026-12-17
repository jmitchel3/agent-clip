#!/usr/bin/env bash
# Produce a portable, ad-hoc signed archive without touching the installed app.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:?usage: scripts/package-macos.sh OUTPUT_DIRECTORY [--universal]}"
shift
ARCH="$(uname -m)"
if [[ ${1:-} == --universal ]]; then ARCH=universal; fi
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/agent-clip-package.XXXXXXXX")"
trap 'rm -rf "$WORK"' EXIT
STAGE="$WORK/agent-clip"
AGENT_CLIP_SIGN_IDENTITY=- "$ROOT/scripts/build-macos.sh" "$STAGE" "$@"
VERSION="$("$STAGE/agent-clip" --version | awk '{print $2}')"
NAME="agent-clip-v$VERSION-macos-$ARCH"
mkdir -p "$STAGE/shell" "$STAGE/herdr"
cp "$ROOT"/shell/agent-clip.{zsh,bash,fish} "$STAGE/shell/"
cp "$ROOT"/herdr/{herdr-plugin.toml,open.sh,pick.sh,sync.sh} "$STAGE/herdr/"
cp "$ROOT"/{README.md,install.sh} "$STAGE/"
mv "$STAGE" "$WORK/$NAME"
ditto -c -k --noextattr --norsrc --keepParent "$WORK/$NAME" "$OUT/$NAME.zip"
(
  cd "$OUT"
  shasum -a 256 "$NAME.zip" > "$NAME.zip.sha256"
  shasum -a 256 -c "$NAME.zip.sha256"
)
