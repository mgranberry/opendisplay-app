#!/usr/bin/env python3
"""Build nRF52840 OTA artifacts:
  1. Raw app binary (`od-device-nrf52.bin`, linked at 0x3000) for `od ota` over BLE.
  2. Combined one-time UF2 (`od-nrf52-combined.uf2`) containing stage-2 `od-boot-nrf52`
     at 0x1000 + `od-device-nrf52` at 0x3000 (leaves config/bonds at 0xE4000 untouched).
"""
import struct
import sys
from pathlib import Path

from mkuf2 import (
    PAYLOAD_SIZE,
    UF2_FLAG_FAMILY_ID_PRESENT,
    UF2_MAGIC_END,
    UF2_MAGIC_START0,
    UF2_MAGIC_START1,
    XIAO_NRF52840_PLUS_FAMILY_ID,
    elf32_to_bin,
)

BOOT_ORIGIN = 0x00001000
APP_ORIGIN = 0x00003000


def make_uf2_blocks(images: list[tuple[int, bytes]]) -> bytes:
    chunks: list[tuple[int, bytes]] = []
    for base, data in images:
        for off in range(0, len(data), PAYLOAD_SIZE):
            chunks.append((base + off, data[off : off + PAYLOAD_SIZE]))
    total = len(chunks)
    out = bytearray()
    for idx, (addr, chunk) in enumerate(chunks):
        padded = chunk.ljust(476, b"\x00")
        out += struct.pack(
            "<IIIIIIII476sI",
            UF2_MAGIC_START0,
            UF2_MAGIC_START1,
            UF2_FLAG_FAMILY_ID_PRESENT,
            addr,
            len(chunk),
            idx,
            total,
            XIAO_NRF52840_PLUS_FAMILY_ID,
            padded,
            UF2_MAGIC_END,
        )
    return bytes(out)


def main() -> None:
    if len(sys.argv) != 5:
        raise SystemExit(
            "usage: mkota.py <boot.elf> <app.elf> <out-app.bin> <out-combined.uf2>"
        )
    boot_elf, app_elf, out_bin, out_uf2 = map(Path, sys.argv[1:5])
    boot_data, boot_base = elf32_to_bin(boot_elf.read_bytes(), BOOT_ORIGIN)
    app_data, app_base = elf32_to_bin(app_elf.read_bytes(), APP_ORIGIN)
    if boot_base != BOOT_ORIGIN or app_base != APP_ORIGIN:
        raise SystemExit(
            f"unexpected bases: boot={boot_base:#x} (want {BOOT_ORIGIN:#x}), "
            f"app={app_base:#x} (want {APP_ORIGIN:#x})"
        )
    out_bin.write_bytes(app_data)
    uf2 = make_uf2_blocks([(boot_base, boot_data), (app_base, app_data)])
    out_uf2.write_bytes(uf2)
    print(
        f"wrote {out_bin} ({len(app_data)} B app @ {app_base:#010x}) and "
        f"{out_uf2} ({len(boot_data)} B boot + {len(app_data)} B app -> {len(uf2)} B UF2)"
    )


if __name__ == "__main__":
    main()
