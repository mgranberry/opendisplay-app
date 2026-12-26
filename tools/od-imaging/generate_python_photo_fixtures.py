#!/usr/bin/env python3
"""Generate or check I2/I3 photo normalization, rotation, fit, and dither fixtures
against pinned py-opendisplay (OD-100 / OD-34).
"""

from __future__ import annotations

import argparse
import io
import subprocess
import sys
from pathlib import Path

PIN = "f4065cf7c32de2af4cd5fc618ab8c6f3762e683a"
EXPECTED_DITHER_VERSION = "7.1.0"
FIXTURE = Path("crates/od-photo/tests/fixtures/python_photo_shadow.tsv")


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


def build_asymmetric_image(Image, width: int, height: int, with_alpha: bool, seed: int):
    mode = "RGBA" if with_alpha else "RGB"
    img = Image.new(mode, (width, height))
    for y in range(height):
        for x in range(width):
            # Asymmetric non-separable pattern with distinct corner landmarks:
            if x == 0 and y == 0:
                r, g, b = 240, 20, 20  # top-left red landmark
            elif x == width - 1 and y == 0:
                r, g, b = 20, 220, 30  # top-right green landmark
            elif x == 0 and y == height - 1:
                r, g, b = 25, 40, 235  # bottom-left blue landmark
            elif x == width - 1 and y == height - 1:
                r, g, b = 245, 230, 15  # bottom-right yellow landmark
            else:
                r = (x * 47 + y * 19 + seed * 31) % 256
                g = (y * 61 + x * 23 + (x ^ y) * 13 + seed * 17) % 256
                b = (255 - (x * 29 + y * 43 + seed * 11) % 256) % 256
            if with_alpha:
                if (x + y) % 7 == 0:
                    a = 0
                elif (x * 3 + y) % 5 == 0:
                    a = 255
                else:
                    a = 48 + ((x * 53 + y * 37 + seed * 7) % 192)
                img.putpixel((x, y), (r, g, b, a))
            else:
                img.putpixel((x, y), (r, g, b))
    return img


def encode_source_bytes(img, fmt: str) -> bytes:
    buf = io.BytesIO()
    if fmt in ("png_rgb", "png_rgba"):
        img.save(buf, format="PNG", optimize=False, compress_level=6)
    elif fmt == "jpeg":
        img.save(buf, format="JPEG", quality=95, subsampling=0)
    else:
        raise ValueError(f"unknown source format {fmt}")
    return buf.getvalue()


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

    import importlib.metadata as meta

    dither_ver = meta.version("epaper-dithering")
    if dither_ver != EXPECTED_DITHER_VERSION:
        raise SystemExit(
            f"expected epaper-dithering {EXPECTED_DITHER_VERSION}, got {dither_ver}"
        )

    sys.path.insert(0, str(root / "src"))
    from PIL import Image
    from epaper_dithering import DitherMode
    from opendisplay.device.imaging import _fit_for_display, prepare_image
    from opendisplay.models.capabilities import DeviceCapabilities
    from opendisplay.models.enums import ColorScheme, FitMode, Rotation
    from opendisplay.models.frame_layout import FrameLayout

    algo_map = {
        "none": DitherMode.NONE,
        "burkes": DitherMode.BURKES,
        "ordered": DitherMode.ORDERED,
        "floyd_steinberg": DitherMode.FLOYD_STEINBERG,
        "atkinson": DitherMode.ATKINSON,
        "stucki": DitherMode.STUCKI,
        "sierra": DitherMode.SIERRA,
        "sierra_lite": DitherMode.SIERRA_LITE,
        "jarvis_judice_ninke": DitherMode.JARVIS_JUDICE_NINKE,
        "dizzy": DitherMode.DIZZY,
    }
    fit_map = {
        "contain": FitMode.CONTAIN,
        "cover": FitMode.COVER,
        "stretch": FitMode.STRETCH,
        "crop": FitMode.CROP,
    }

    # (name, fmt, src_w, src_h, dst_w, dst_h, dev_rot, usr_rot, fit, scheme,
    #  panel_ic, use_measured, algo, serpentine, exposure, saturation, layout, seed)
    cases = [
        ("png_rgba_mono_ordered_0", "png_rgba", 11, 7, 11, 7, 0, 0, "contain", 0, 0, 0, "ordered", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 1),
        ("png_rgb_mono_atkinson_rot90", "png_rgb", 7, 11, 11, 7, 90, 0, "contain", 0, 0, 0, "atkinson", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 2),
        ("png_rgb_bwr_burkes_rot180", "png_rgb", 9, 5, 9, 5, 180, 0, "contain", 1, 0, 0, "burkes", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 3),
        ("png_rgb_bwy_sierra_rot270", "png_rgb", 5, 9, 9, 5, 0, 270, "contain", 2, 0, 0, "sierra", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 4),
        ("png_rgba_bwry_measured_combined_rot", "png_rgba", 8, 5, 5, 8, 90, 180, "contain", 3, 55, 1, "floyd_steinberg", 1, "1.0", "1.0", "0,6,0,0,0,0,0", 5),
        ("png_rgb_spectra_measured_burkes", "png_rgb", 9, 13, 13, 9, 270, 180, "contain", 4, 35, 1, "burkes", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 6),
        ("png_rgb_spectra_measured_dizzy_split", "png_rgb", 16, 6, 16, 6, 0, 0, "contain", 4, 35, 1, "dizzy", 0, "1.15", "1.25", "1,0,0,0,0,0,0", 7),
        ("png_rgb_gray4_sierra_lite", "png_rgb", 11, 7, 11, 7, 0, 0, "contain", 5, 0, 0, "sierra_lite", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 8),
        ("png_rgb_gray16_jjn_col", "png_rgb", 8, 5, 8, 5, 0, 0, "contain", 6, 0, 0, "jarvis_judice_ninke", 1, "1.0", "1.0", "0,1,0,0,0,0,0", 9),
        ("png_rgb_seven_stucki_fold", "png_rgb", 10, 5, 10, 5, 0, 0, "contain", 7, 0, 0, "stucki", 1, "1.0", "1.0", "0,0,0,0,0,0,1", 10),
        ("png_rgba_crop_shrink_and_pad", "png_rgba", 13, 5, 9, 9, 0, 0, "crop", 4, 35, 1, "atkinson", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 11),
        ("png_rgb_contain_letterbox", "png_rgb", 14, 6, 11, 9, 0, 0, "contain", 4, 35, 1, "ordered", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 12),
        ("png_rgb_cover_aspect_crop", "png_rgb", 16, 6, 10, 8, 0, 0, "cover", 3, 0, 0, "burkes", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 13),
        ("png_rgb_stretch_aspect", "png_rgb", 12, 5, 9, 8, 0, 0, "stretch", 4, 0, 0, "none", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 14),
        ("jpeg_rgb_spectra_measured_floyd", "jpeg", 13, 9, 13, 9, 0, 0, "contain", 4, 35, 1, "floyd_steinberg", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 15),
        ("jpeg_rgb_mono_cover_rot90", "jpeg", 12, 16, 11, 7, 90, 0, "cover", 0, 0, 0, "atkinson", 1, "1.0", "1.0", "0,0,0,0,0,0,0", 16),
    ]

    out_lines = [
        f"# py-opendisplay {PIN}; epaper-dithering {dither_ver}; Pillow {meta.version('Pillow')}\n",
        "# name\tfmt\tsrc_w\tsrc_h\tdst_w\tdst_h\tdev_rot\tusr_rot\tfit\tscheme\tpanel_ic\t"
        "use_measured\talgo\tserpentine\texposure\tsaturation\tlayout\tfile_hex\t"
        "py_norm_rgb_hex\tpy_indices_hex\tpy_preview_rgb_hex\tpy_wire_hex\n",
    ]

    for (
        name,
        fmt,
        src_w,
        src_h,
        dst_w,
        dst_h,
        dev_rot,
        usr_rot,
        fit_name,
        scheme_id,
        panel_ic,
        use_measured,
        algo_name,
        serpentine,
        exp_str,
        sat_str,
        layout_str,
        seed,
    ) in cases:
        raw_img = build_asymmetric_image(Image, src_w, src_h, fmt == "png_rgba", seed)
        file_bytes = encode_source_bytes(raw_img, fmt)
        decoded = Image.open(io.BytesIO(file_bytes))
        decoded.load()

        layout = parse_layout(FrameLayout, layout_str)
        caps = DeviceCapabilities(
            width=dst_w,
            height=dst_h,
            color_scheme=ColorScheme(scheme_id),
            rotation=dev_rot,
            frame_layout=layout,
        )
        fit_enum = fit_map[fit_name]
        rot_enum = Rotation(usr_rot)
        norm_img = _fit_for_display(decoded, caps, rot_enum, fit_enum).convert("RGB")
        wire_bytes, _, dithered = prepare_image(
            decoded,
            capabilities=caps,
            use_measured_palettes=bool(use_measured),
            panel_ic_type=None if panel_ic == 0 else panel_ic,
            dither_mode=algo_map[algo_name],
            compress=False,
            serpentine=bool(serpentine),
            exposure=float(exp_str),
            saturation=float(sat_str),
            fit=fit_enum,
            rotate=rot_enum,
        )
        indices_bytes = dithered.tobytes()
        panel_preview_rgb = dithered.convert("RGB").tobytes()

        out_lines.append(
            "\t".join(
                [
                    name,
                    fmt,
                    str(src_w),
                    str(src_h),
                    str(dst_w),
                    str(dst_h),
                    str(dev_rot),
                    str(usr_rot),
                    fit_name,
                    str(scheme_id),
                    str(panel_ic),
                    str(use_measured),
                    algo_name,
                    str(serpentine),
                    exp_str,
                    sat_str,
                    layout_str,
                    file_bytes.hex(),
                    norm_img.tobytes().hex(),
                    indices_bytes.hex(),
                    panel_preview_rgb.hex(),
                    wire_bytes.hex(),
                ]
            )
            + "\n"
        )

    rendered = "".join(out_lines)
    path = Path.cwd() / FIXTURE
    path.parent.mkdir(parents=True, exist_ok=True)
    if args.check:
        if not path.exists() or path.read_text() != rendered:
            raise SystemExit(f"photo shadow fixture differs from pinned Python: {FIXTURE}")
        print(f"checked {len(cases)} Python photo/dither fixtures against {PIN}")
    else:
        path.write_text(rendered)
        print(f"wrote {len(cases)} Python photo/dither fixtures against {PIN}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
