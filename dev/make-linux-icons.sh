#!/usr/bin/env bash
# Regenerates the hicolor PNG icons under crates/fbterm/linux/icons/ from the featherbit
# brand mark and the prompt sign (dev/assets/icon-prompt-sign.png): the same tile as the macOS
# icon (dev/make-icns.sh), composed by dev/icon_master.py.
# Needs python3 with Pillow; runs on any system.
# Usage: dev/make-linux-icons.sh [path/to/featherbit-mark.png]
set -euo pipefail

python3 -c "import PIL" 2>/dev/null || { echo "make-linux-icons.sh needs python3 with Pillow (pip install pillow)" >&2; exit 1; }

root="$(cd "$(dirname "$0")/.." && pwd)"
mark="${1:-$root/../design-system-v2/assets/featherbit-mark.png}"
[[ -f "$mark" ]] || { echo "mark not found: $mark" >&2; exit 1; }
sign="$root/dev/assets/icon-prompt-sign.png"
[[ -f "$sign" ]] || { echo "sign not found: $sign" >&2; exit 1; }
out="$root/crates/fbterm/linux/icons/hicolor"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

python3 "$root/dev/icon_master.py" "$mark" "$sign" "$work/master.png" inset

python3 - "$work/master.png" "$out" <<'PY'
import os, sys
from PIL import Image
master = Image.open(sys.argv[1]).convert("RGBA")
out = sys.argv[2]
for s in (32, 64, 128, 256, 512):
    d = os.path.join(out, f"{s}x{s}", "apps")
    os.makedirs(d, exist_ok=True)
    # No timestamps or text chunks, so a rerun from the same inputs gives the same bytes.
    master.resize((s, s), Image.LANCZOS).save(os.path.join(d, "fbterm.png"), optimize=True)
    print(os.path.join(d, "fbterm.png"))
PY
