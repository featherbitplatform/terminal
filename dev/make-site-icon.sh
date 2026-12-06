#!/usr/bin/env bash
# Regenerates website/static/img/icon.png (256 px), the application icon the docs site shows in its
# navbar and as its favicon and the README shows beside its title: the full-canvas tile of the
# Windows icon (dev/make-windows-icon.sh), composed by dev/icon_master.py.
# Needs python3 with Pillow; runs on any system.
# Usage: dev/make-site-icon.sh [path/to/featherbit-mark.png]
set -euo pipefail

python3 -c "import PIL" 2>/dev/null || { echo "make-site-icon.sh needs python3 with Pillow (pip install pillow)" >&2; exit 1; }

root="$(cd "$(dirname "$0")/.." && pwd)"
mark="${1:-$root/../design-system-v2/assets/featherbit-mark.png}"
[[ -f "$mark" ]] || { echo "mark not found: $mark" >&2; exit 1; }
sign="$root/dev/assets/icon-prompt-sign.png"
[[ -f "$sign" ]] || { echo "sign not found: $sign" >&2; exit 1; }
out="$root/website/static/img/icon.png"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

python3 "$root/dev/icon_master.py" "$mark" "$sign" "$work/master.png" full

python3 - "$work/master.png" "$out" <<'PY'
import sys
from PIL import Image
Image.open(sys.argv[1]).convert("RGBA").resize((256, 256), Image.LANCZOS).save(sys.argv[2], optimize=True)
print(sys.argv[2])
PY
