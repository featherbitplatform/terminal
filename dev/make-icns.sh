#!/usr/bin/env bash
# Regenerates crates/fbterm/macos/fbterm.icns from the featherbit brand mark and the prompt sign
# (dev/assets/icon-prompt-sign.png), composed by dev/icon_master.py.
# Needs macOS (sips, iconutil) and python3 with Pillow (master composition only).
# Usage: dev/make-icns.sh [path/to/featherbit-mark.png]
set -euo pipefail
[[ "$(uname -s)" == "Darwin" ]] || { echo "make-icns.sh runs on macOS only" >&2; exit 1; }

python3 -c "import PIL" 2>/dev/null || { echo "make-icns.sh needs python3 with Pillow (pip install pillow)" >&2; exit 1; }

root="$(cd "$(dirname "$0")/.." && pwd)"
mark="${1:-$root/../design-system-v2/assets/featherbit-mark.png}"
[[ -f "$mark" ]] || { echo "mark not found: $mark" >&2; exit 1; }
sign="$root/dev/assets/icon-prompt-sign.png"
[[ -f "$sign" ]] || { echo "sign not found: $sign" >&2; exit 1; }
out="$root/crates/fbterm/macos/fbterm.icns"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
iconset="$work/fbterm.iconset"
mkdir -p "$iconset"

# 1024 master on the macOS icon grid: an 824px tile in a 1024 canvas.
python3 "$root/dev/icon_master.py" "$mark" "$sign" "$work/master.png" inset

for s in 16 32 128 256 512; do
  sips -z "$s" "$s" "$work/master.png" --out "$iconset/icon_${s}x${s}.png" >/dev/null
  d=$((s * 2))
  sips -z "$d" "$d" "$work/master.png" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$out"
echo "wrote $out"
