#!/bin/bash
# Run only the in-process window fixtures. No permission dialogs or desktop input.
set -euo pipefail
cd "$(dirname "$0")/.."
stage=$(mktemp -d "${TMPDIR:-/tmp}/hover-windows.XXXXXXXX")
trap 'rm -f -- "$stage/test"; rmdir "$stage"' EXIT
frameworks=()
for name in AppKit CoreGraphics QuartzCore Foundation ApplicationServices Vision ImageIO \
    ScreenCaptureKit CoreMedia CoreVideo VideoToolbox AVFoundation CoreAudio AudioToolbox; do
  frameworks+=(-framework "$name")
done
/usr/bin/clang -fobjc-arc -fblocks -Wall -Wextra -Werror -Wno-deprecated-declarations \
  -mmacosx-version-min=14 "${frameworks[@]}" scripts/window-checks-test.m -o "$stage/test"
"$stage/test"
