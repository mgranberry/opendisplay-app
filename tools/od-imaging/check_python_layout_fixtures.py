#!/usr/bin/env python3
"""Check the checked-in single-plane layout TSV against pinned py-opendisplay."""

import argparse
import subprocess
import sys
from pathlib import Path

PIN = "f4065cf7c32de2af4cd5fc618ab8c6f3762e683a"
FIXTURE = Path("crates/od-imaging/tests/fixtures/python_layout.tsv")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--python-opendisplay-root", type=Path, required=True)
    args = parser.parse_args()
    root = args.python_opendisplay_root.resolve()
    revision = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"], text=True).strip()
    if revision != PIN:
        raise SystemExit(f"expected py-opendisplay {PIN}, got {revision}")
    sys.path.insert(0, str(root / "src"))
    from PIL import Image
    from opendisplay.encoding.images import encode_image
    from opendisplay.models.enums import ColorScheme
    from opendisplay.models.frame_layout import FrameLayout

    rows = [line for line in FIXTURE.read_text().splitlines() if line and not line.startswith("#")]
    for line in rows:
        name, scheme, width, height, layout_fields, pixels_hex, expected_hex = line.split("\t")
        layout_values = [int(value) for value in layout_fields.split(",")]
        layout = FrameLayout(
            frame_split=layout_values[0], frame_scan=layout_values[1],
            part_width=layout_values[2], part_stride=layout_values[3],
            plane_invert=layout_values[4], pixel_pack=layout_values[5], row_order=layout_values[6],
        )
        pixels = bytes.fromhex(pixels_hex)
        image = Image.frombytes("P", (int(width), int(height)), pixels)
        actual = encode_image(image, ColorScheme(int(scheme)), layout).hex()
        if actual != expected_hex:
            raise SystemExit(f"{name}: pinned encoder gave {actual}, fixture says {expected_hex}")
    print(f"checked {len(rows)} Python layout fixtures against {PIN}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
