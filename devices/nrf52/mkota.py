#!/usr/bin/env python3
"""Build nRF52840 OTA artifacts:
  1. Raw app binary (`od-device-nrf52.bin`, linked at 0x3000) for `od ota` over BLE.
  2. Combined one-time UF2 (`od-nrf52-combined.uf2`) containing stage-2 `od-boot-nrf52`
     at 0x1000 + `od-device-nrf52` at 0x3000 (leaves config/bonds at 0xE4000 untouched).
"""
import struct
import subprocess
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
ACTIVE_SLOT_END = 0x00072000
XIAO_QSPI_ACTIVE_SLOT_END = 0x000E2000


def pad_to_payload(data: bytes, size: int | None = None) -> bytes:
    """Pad with erased-flash 0xFF to `size` (or the next 256 B multiple): the UF2 bootloader
    only accepts full 256-byte payload blocks."""
    target = size if size is not None else -(-len(data) // PAYLOAD_SIZE) * PAYLOAD_SIZE
    return data.ljust(target, b"\xff")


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
    args = sys.argv[1:]
    slot_end = ACTIVE_SLOT_END
    positional: list[str] = []
    i = 0
    while i < len(args):
        if args[i] == "--xiao":
            slot_end = XIAO_QSPI_ACTIVE_SLOT_END
            i += 1
        elif args[i] == "--slot-end" and i + 1 < len(args):
            slot_end = int(args[i + 1], 0)
            i += 2
        else:
            positional.append(args[i])
            i += 1
    if len(positional) != 4:
        raise SystemExit(
            "usage: mkota.py [--xiao | --slot-end <HEX>] <boot.elf> <app.elf> <out-app.bin> <out-combined.uf2>"
        )
    boot_elf, app_elf, out_bin, out_uf2 = map(Path, positional)
    boot_data, boot_base = elf32_to_bin(boot_elf.read_bytes(), BOOT_ORIGIN)
    app_data, app_base = elf32_to_bin(app_elf.read_bytes(), APP_ORIGIN)
    if boot_base != BOOT_ORIGIN or app_base != APP_ORIGIN:
        raise SystemExit(
            f"unexpected bases: boot={boot_base:#x} (want {BOOT_ORIGIN:#x}), "
            f"app={app_base:#x} (want {APP_ORIGIN:#x})"
        )
    if len(boot_data) > APP_ORIGIN - BOOT_ORIGIN:
        raise SystemExit("stage-2 bootloader exceeds its flash slot")
    if len(app_data) > slot_end - APP_ORIGIN:
        raise SystemExit(
            f"application ({len(app_data)} B) exceeds active flash slot ({slot_end - APP_ORIGIN} B)"
        )
    checker = Path(__file__).resolve().parents[2] / "tools" / "check_stack.py"
    subprocess.run(
        [sys.executable, str(checker), str(app_elf)],
        check=True,
    )
    out_bin.write_bytes(app_data)
    # The stage-2 image fills its whole slot so no stale bytes of the previous app remain there.
    uf2 = make_uf2_blocks(
        [
            (boot_base, pad_to_payload(boot_data, APP_ORIGIN - BOOT_ORIGIN)),
            (app_base, pad_to_payload(app_data)),
        ]
    )
    out_uf2.write_bytes(uf2)
    print(
        f"wrote {out_bin} ({len(app_data)} B app @ {app_base:#010x}) and "
        f"{out_uf2} ({len(boot_data)} B boot + {len(app_data)} B app -> {len(uf2)} B UF2)"
    )


if __name__ == "__main__":
    main()
