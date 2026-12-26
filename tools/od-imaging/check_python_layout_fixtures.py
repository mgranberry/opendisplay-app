#!/usr/bin/env python3
"""Check (or regenerate with --write) single-plane layout TSV fixtures against pinned py-opendisplay."""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

PIN = "f4065cf7c32de2af4cd5fc618ab8c6f3762e683a"
FIXTURE = Path("crates/od-imaging/tests/fixtures/python_layout.tsv")

EXTRA_CASES: list[tuple[str, int, int, int, str, bytes]] = [
    (
        "mono_lsb_inv_11x7",
        0,
        11,
        7,
        "0,8,0,0,1,0,0",
        bytes(((x * 3 + y * 5 + (x ^ y)) % 2) for y in range(7) for x in range(11)),
    ),
    (
        "bwry_nibble_mirror_9x7",
        3,
        9,
        7,
        "0,2,0,0,0,1,0",
        bytes(((x * 5 + y * 3 + 1) % 4) for y in range(7) for x in range(9)),
    ),
    (
        "bwry_interleave_12x6",
        3,
        12,
        6,
        "0,0,0,0,0,0,2",
        bytes(((x * 3 + y * 5 + 1) % 4) for y in range(6) for x in range(12)),
    ),
    (
        "gray16_split_stride_14x7",
        6,
        14,
        7,
        "1,4,8,8,1,0,0",
        bytes(((x * 7 + y * 11 + 3) % 16) for y in range(7) for x in range(14)),
    ),
    (
        "seven_identity_11x7",
        7,
        11,
        7,
        "0,0,0,0,0,0,0",
        bytes(((x * 4 + y * 5 + 2) % 7) for y in range(7) for x in range(11)),
    ),
]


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
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args()
    root = args.python_opendisplay_root.resolve()
    revision = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    if revision != PIN:
        raise SystemExit(f"expected py-opendisplay {PIN}, got {revision}")
    sys.path.insert(0, str(root / "src"))
    from PIL import Image
    from opendisplay.encoding.images import encode_image
    from opendisplay.models.enums import ColorScheme
    from opendisplay.models.frame_layout import FrameLayout

    if args.write:
        existing_lines = [
            line
            for line in FIXTURE.read_text().splitlines()
            if line and not line.startswith("#")
        ]
        existing_by_name = {line.split("\t")[0]: line for line in existing_lines}
        header = (
            f"# py-opendisplay {PIN}; name scheme width height "
            "layout(7 comma ints) pixels_hex expected_hex\n"
        )
        out_lines = [header]
        # Preserve original 6 OD-70 rows in exact order, then append EXTRA_CASES.
        original_names = [
            "mono_odd",
            "bwry_fold_mirror",
            "spectra_split",
            "spectra_odd_width",
            "gray16_column",
            "seven_rowfold",
        ]
        for name in original_names:
            out_lines.append(existing_by_name[name] + "\n")
        for name, scheme, width, height, layout_fields, pixels in EXTRA_CASES:
            layout = parse_layout(FrameLayout, layout_fields)
            image = Image.frombytes("P", (width, height), pixels)
            actual = encode_image(image, ColorScheme(scheme), layout).hex()
            out_lines.append(
                f"{name}\t{scheme}\t{width}\t{height}\t{layout_fields}\t{pixels.hex()}\t{actual}\n"
            )
        FIXTURE.write_text("".join(out_lines))

    rows = [
        line
        for line in FIXTURE.read_text().splitlines()
        if line and not line.startswith("#")
    ]
    for line in rows:
        name, scheme, width, height, layout_fields, pixels_hex, expected_hex = line.split("\t")
        layout = parse_layout(FrameLayout, layout_fields)
        pixels = bytes.fromhex(pixels_hex)
        image = Image.frombytes("P", (int(width), int(height)), pixels)
        actual = encode_image(image, ColorScheme(int(scheme)), layout).hex()
        if actual != expected_hex:
            raise SystemExit(
                f"{name}: pinned encoder gave {actual}, fixture says {expected_hex}"
            )
    print(f"checked {len(rows)} Python layout fixtures against {PIN}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
