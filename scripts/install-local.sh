#!/bin/bash
# Build Hover and install it in /Applications, where Raycast looks for apps.
# An existing install is updated in place. Nothing is deleted.
#   scripts/install-local.sh
set -euo pipefail
cd "$(dirname "$0")/.."
dest=/Applications/Hover.app
id=app.reflexdesk.desktop
running() { pgrep -f 'Hover.app/Contents/MacOS/reflexdesk' >/dev/null; }

RUSTUP_TOOLCHAIN="$(sed -nE 's/.*HOVER_RUST: *"?([0-9.]+).*/\1/p' .github/workflows/build.yml | head -1)"
export RUSTUP_TOOLCHAIN
# Reusing compiled dependencies makes later builds quicker.
export REFLEX_TARGET="${REFLEX_TARGET:-$HOME/.cache/hover-release-target}"
mkdir -p "$REFLEX_TARGET"
scripts/build-macos-app.sh

if test -d "$dest"; then
  # A changed signing identity would lose the macOS permissions.
  python3 scripts/macos-signing.py check "$dest" release/Hover.app "$(python3 scripts/macos-signing.py select)"
fi
if running; then
  osascript -e "tell application id \"$id\" to quit" || true
  for _ in {1..40}; do running || break; sleep 0.25; done
  if running; then echo "Hover is still running. Quit it and run this again." >&2; exit 1; fi
fi
ditto release/Hover.app "$dest"
codesign --verify --deep --strict "$dest"
open "$dest"
echo "Installed $dest"
