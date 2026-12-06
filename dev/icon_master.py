"""Composes the 1024 px master of the fbterm application icon, from which every icon size is resampled.

The icon is a graphite rounded-square tile with a faint top-to-bottom gradient, the prompt sign
(dev/assets/icon-prompt-sign.png) in its top left and the featherbit mark below and right of it.

Usage: python3 dev/icon_master.py <mark.png> <sign.png> <out.png> <inset|full>

  inset  an 824 px tile in the 1024 px canvas: the macOS icon grid, also used for the Linux icons
  full   the tile fills the canvas: Windows draws an icon at its full size, so a tile with a margin
         around it looks smaller there than the icons beside it

Needs Pillow. The output has no timestamps or text chunks, so the same inputs give the same bytes.
"""

import sys

from PIL import Image, ImageDraw

SIZE = 1024
# Top and bottom colours of the tile; the flat graphite of the earlier icon, #16171b, lies between them.
TOP, BOTTOM = (34, 34, 42), (15, 15, 19)
# (tile side, corner radius) in pixels of the 1024 canvas.
LAYOUTS = {"inset": (824, 185), "full": (1024, 184)}
# Fractions of the tile side.
MARGIN = 0.12  # from the tile's corner to the sign
SIGN_WIDTH = 0.265
MARK_HEIGHT = 0.66
SUPERSAMPLE = 4


def master(mark: Image.Image, sign: Image.Image, layout: str) -> Image.Image:
    tile, radius = LAYOUTS[layout]
    lo = (SIZE - tile) // 2
    hi = lo + tile
    k = SUPERSAMPLE
    mask = Image.new("L", (SIZE * k, SIZE * k), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        [lo * k, lo * k, hi * k - 1, hi * k - 1], radius=radius * k, fill=255
    )
    mask = mask.resize((SIZE, SIZE), Image.LANCZOS)
    column = Image.new("RGB", (1, SIZE))
    for y in range(SIZE):
        f = min(1.0, max(0.0, (y - lo) / tile))
        column.putpixel((0, y), tuple(round(a + (b - a) * f) for a, b in zip(TOP, BOTTOM)))
    canvas = column.resize((SIZE, SIZE)).convert("RGBA")
    canvas.putalpha(mask)

    margin = round(tile * MARGIN)
    h = round(tile * MARK_HEIGHT)
    w = round(mark.width * h / mark.height)
    # The mark sits halfway between the tile's centre and the place where its bottom right corner
    # would be as far from the tile's corner as the sign is from its own: clear of the sign, and
    # not pushed against the right edge.
    x = round(((SIZE - w) / 2 + hi - margin - w) / 2)
    y = round(((SIZE - h) / 2 + tile * 0.012 + hi - margin - h) / 2)
    canvas.alpha_composite(mark.resize((w, h), Image.LANCZOS), (x, y))

    sw = round(tile * SIGN_WIDTH)
    sh = round(sign.height * sw / sign.width)
    canvas.alpha_composite(sign.resize((sw, sh), Image.LANCZOS), (lo + margin, lo + margin))
    return canvas


def main() -> None:
    if len(sys.argv) != 5 or sys.argv[4] not in LAYOUTS:
        sys.exit("usage: icon_master.py <mark.png> <sign.png> <out.png> <inset|full>")
    mark = Image.open(sys.argv[1]).convert("RGBA")
    sign = Image.open(sys.argv[2]).convert("RGBA")
    master(mark, sign, sys.argv[4]).save(sys.argv[3], optimize=True)


if __name__ == "__main__":
    main()
