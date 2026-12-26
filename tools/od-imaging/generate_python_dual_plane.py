#!/usr/bin/env python3
"""Generate or check the pinned BWR, BWY, and Gray4 dual-plane fixtures."""

from __future__ import annotations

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
FIXTURE = Path("crates/od-imaging/tests/fixtures/python_dual_plane.tsv")


def parse_layout(FrameLayout, layout_fields: str):
    vals = [int(v) for v in layout_fields.split(",")]
    return FrameLayout(
        frame_split=vals[0],
        frame_scan=vals[1],
        part_width=vals[2],
        part_stride=vals[3],
        plane_invert=vals[4],
        pixel_pack=vals[5],
        row_order=vals[6],
    )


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
    from opendisplay.display_palettes import get_gray4_codes
    from opendisplay.encoding.bitplanes import encode_bitplanes, encode_gray4_bitplanes
    from opendisplay.models.enums import ColorScheme
    from opendisplay.models.frame_layout import FrameLayout

    gray_pixels_9x3 = bytes(
        [
            0, 1, 2, 3, 0, 1, 2, 3, 0,
            3, 2, 1, 0, 3, 2, 1, 0, 3,
            1, 2, 3, 0, 1, 2, 3, 0, 1,
        ]
    )
    bwr_11x7 = bytes(((x * 2 + y * 5 + 1) % 3) for y in range(7) for x in range(11))
    bwy_16x8 = bytes(((x * 3 + y * 2) % 3) for y in range(8) for x in range(16))
    gray_11x6 = bytes(((x * 3 + y * 5 + 2) % 4) for y in range(6) for x in range(11))

    # First 3 rows keep the original 7-column identity format (`OD-26` / `OD-70`);
    # extended rows append `layout_7ints` and `panel_ic` (hex/int, `0` = default).
    cases = [
        ("bwr_odd", ColorScheme.BWR, 9, 3, COLOR_PIXELS, None, None),
        ("bwy_odd", ColorScheme.BWY, 9, 3, COLOR_PIXELS, None, None),
        ("gray4_odd", ColorScheme.GRAYSCALE_4, 9, 3, gray_pixels_9x3, None, None),
        ("bwr_mirror_inv1_11x7", ColorScheme.BWR, 11, 7, bwr_11x7, "0,6,0,0,2,0,0", 0),
        ("bwy_col_inv0_16x8", ColorScheme.BWY, 16, 8, bwy_16x8, "0,1,0,0,1,0,0", 0),
        ("gray4_v2_fold_11x6", ColorScheme.GRAYSCALE_4, 11, 6, gray_11x6, "0,8,0,0,2,0,1", 0x0028),
    ]
    rows = [
        f"# py-opendisplay {PIN}; dual-plane identity + transformed/calibrated fixtures\n",
        "# name scheme width height pixels_hex plane0_hex plane1_hex [layout_7ints panel_ic]\n",
    ]
    for name, scheme, width, height, pixels, layout_str, panel_ic in cases:
        layout = FrameLayout() if layout_str is None else parse_layout(FrameLayout, layout_str)
        image = Image.frombytes("P", (width, height), pixels)
        if scheme == ColorScheme.GRAYSCALE_4:
            ic = None if not panel_ic else panel_ic
            planes = encode_gray4_bitplanes(image, get_gray4_codes(ic), layout)
        else:
            planes = encode_bitplanes(image, scheme, layout)
        if layout_str is None:
            rows.append(
                f"{name} {int(scheme)} {width} {height} {pixels.hex()} "
                f"{planes[0].hex()} {planes[1].hex()}\n"
            )
        else:
            rows.append(
                f"{name} {int(scheme)} {width} {height} {pixels.hex()} "
                f"{planes[0].hex()} {planes[1].hex()} {layout_str} {panel_ic}\n"
            )
    result = "".join(rows)
    path = Path.cwd() / FIXTURE
    if args.check:
        if path.read_text() != result:
            raise SystemExit(f"fixture differs from pinned encoder: {FIXTURE}")
        print(f"checked {len(cases)} Python dual-plane fixtures against {PIN}")
    else:
        path.write_text(result)
        print(f"wrote {len(cases)} Python dual-plane fixtures against {PIN}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
