#!/usr/bin/env python3
"""Generate or check the pinned BWR, BWY, and Gray4 plane fixtures."""

import argparse
import subprocess
import sys
from pathlib import Path

PIN = "f4065cf7c32de2af4cd5fc618ab8c6f3762e683a"
COLOR_PIXELS = bytes.fromhex(
    "000102000102000102"
    "020100020100020100"
    "010201020102010201"
)
WIDTH, HEIGHT = 9, 3
FIXTURE = Path("crates/od-imaging/tests/fixtures/python_dual_plane.tsv")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--python-opendisplay-root", type=Path, required=True)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    root = args.python_opendisplay_root.resolve()
    revision = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    if revision != PIN:
        raise SystemExit(f"expected py-opendisplay {PIN}, got {revision}")

    sys.path.insert(0, str(root / "src"))
    from PIL import Image
    from opendisplay.encoding.bitplanes import encode_bitplanes, encode_gray4_bitplanes
    from opendisplay.display_palettes import get_gray4_codes
    from opendisplay.models.enums import ColorScheme

    gray_pixels = bytes([0, 1, 2, 3, 0, 1, 2, 3, 0, 3, 2, 1, 0, 3, 2, 1, 0, 3,
                         1, 2, 3, 0, 1, 2, 3, 0, 1])
    images = [
        ("bwr_odd", ColorScheme.BWR, COLOR_PIXELS),
        ("bwy_odd", ColorScheme.BWY, COLOR_PIXELS),
        ("gray4_odd", ColorScheme.GRAYSCALE_4, gray_pixels),
    ]
    rows = [
        f"# py-opendisplay {PIN}; identity layout\n",
        "# name scheme width height pixels_hex plane0_hex plane1_hex\n",
    ]
    for name, scheme, pixels in images:
        image = Image.frombytes("P", (WIDTH, HEIGHT), pixels)
        if scheme == ColorScheme.GRAYSCALE_4:
            planes = encode_gray4_bitplanes(image, get_gray4_codes(None))
        else:
            planes = encode_bitplanes(image, scheme)
        rows.append(
            f"{name} {int(scheme)} {WIDTH} {HEIGHT} {pixels.hex()} "
            f"{planes[0].hex()} {planes[1].hex()}\n"
        )
    result = "".join(rows)
    path = Path.cwd() / FIXTURE
    if args.check:
        if path.read_text() != result:
            raise SystemExit(f"fixture differs from pinned encoder: {FIXTURE}")
    else:
        path.write_text(result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
