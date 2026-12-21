#!/bin/bash
# Captures the frames of page.html for watch_measure, as the app sees the screen: the whole
# screen, scaled to 1280x720 (full_NN.jpg), and a 640x360 copy for low-detail pictures
# (small_NN.jpg). Safari must be allowed to run; the page is shown in its front window.
#
# Usage: capture.sh OUT_DIR
set -euo pipefail
out="${1:?the folder for the frames}"
page="$(cd "$(dirname "$0")" && pwd)/page.html"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
osascript -e "tell application \"Safari\" to activate" -e "tell application \"Safari\" to set URL of front document to \"file://$page#counter-0\"" \
    -e "tell application \"Finder\" to set screen to bounds of window of desktop" \
    -e "tell application \"Safari\" to set bounds of front window to {0, 25, item 3 of screen, item 4 of screen}"
sleep 2
for scene in counter ball street; do
    mkdir -p "$out/$scene"
    for i in $(seq 0 10); do
        osascript -e "tell application \"Safari\" to set URL of front document to \"file://$page#$scene-$i\""
        sleep 0.6
        screencapture -x "$work/shot.png"
        n=$(printf %02d "$i")
        sips -s format jpeg -s formatOptions 80 -z 720 1280 "$work/shot.png" --out "$out/$scene/full_$n.jpg" >/dev/null
        sips -s format jpeg -s formatOptions 80 -z 360 640 "$work/shot.png" --out "$out/$scene/small_$n.jpg" >/dev/null
        # A small signature of the page alone, without the menu bar and the Dock, for spotting
        # unchanged frames.
        sips -c 560 1280 --cropOffset 80 0 "$out/$scene/full_$n.jpg" --out "$work/page.jpg" >/dev/null
        sips -s format png -z 28 64 "$work/page.jpg" --out "$out/$scene/sig_$n.png" >/dev/null
    done
done
echo "frames in $out"
