#!/usr/bin/env bash
# Regenerates crates/fbterm/windows/fbterm.ico (16, 24, 32, 48, 64, 128 and 256 px) from the
# featherbit brand mark and the prompt sign (dev/assets/icon-prompt-sign.png), composed by
# dev/icon_master.py: the design of the macOS and Linux icons (dev/make-icns.sh,
# dev/make-linux-icons.sh) with the tile filling the whole canvas, because Windows draws an icon
# at its full size and a tile with a margin looks smaller than the icons beside it. build.rs
# embeds it in fbterm.exe and the installer (crates/fbterm/wix/main.wxs) uses it for the Start
# menu shortcut and Apps list.
# Needs python3 with Pillow; runs on any system.
# Usage: dev/make-windows-icon.sh [path/to/featherbit-mark.png]
set -euo pipefail

python3 -c "import PIL" 2>/dev/null || { echo "make-windows-icon.sh needs python3 with Pillow (pip install pillow)" >&2; exit 1; }

root="$(cd "$(dirname "$0")/.." && pwd)"
mark="${1:-$root/../design-system-v2/assets/featherbit-mark.png}"
[[ -f "$mark" ]] || { echo "mark not found: $mark" >&2; exit 1; }
sign="$root/dev/assets/icon-prompt-sign.png"
[[ -f "$sign" ]] || { echo "sign not found: $sign" >&2; exit 1; }
out="$root/crates/fbterm/windows/fbterm.ico"
mkdir -p "$(dirname "$out")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

python3 "$root/dev/icon_master.py" "$mark" "$sign" "$work/master.png" full

python3 - "$work/master.png" "$out" <<'PY'
import sys
from PIL import Image
master = Image.open(sys.argv[1]).convert("RGBA")
out = sys.argv[2]
# Each size resampled from the master (not from the next larger one), largest first.
sizes = (256, 128, 64, 48, 32, 24, 16)
frames = [master.resize((s, s), Image.LANCZOS) for s in sizes]
frames[0].save(out, format="ICO", sizes=[(s, s) for s in sizes], append_images=frames[1:])
print(out)
PY
