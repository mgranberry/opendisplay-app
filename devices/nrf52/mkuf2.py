#!/usr/bin/env python3
"""Convert an nRF52840 ELF or raw binary into a Seeed XIAO nRF52840 Plus UF2 image (family 0x28860064)."""
import struct
import sys
from pathlib import Path

UF2_MAGIC_START0 = 0x0A324655
UF2_MAGIC_START1 = 0x9E5D5157
UF2_MAGIC_END = 0x0AB16F30
UF2_FLAG_FAMILY_ID_PRESENT = 0x00002000
XIAO_NRF52840_PLUS_FAMILY_ID = 0x28860064
APP_FLASH_ORIGIN = 0x00001000
APP_FLASH_END = 0x000E4000  # first config sector, exclusive
PAYLOAD_SIZE = 256


def elf32_to_bin(elf_bytes: bytes, min_paddr: int) -> tuple[bytes, int]:
    """Extract contiguous flash image and base physical address from a 32-bit LE ELF.

    Skips lld's synthetic header-only PT_LOAD segment (p_offset == 0 below `min_paddr`).
    """
    if elf_bytes[:5] != b"\x7fELF\x01" or elf_bytes[5] != 1:
        raise SystemExit("error: expected 32-bit little-endian ELF")
    e_phoff, = struct.unpack_from("<I", elf_bytes, 28)
    e_phentsize, e_phnum = struct.unpack_from("<HH", elf_bytes, 42)
    segments = []
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type, p_offset, _p_vaddr, p_paddr, p_filesz, _p_memsz, _p_flags, _p_align = (
            struct.unpack_from("<IIIIIIII", elf_bytes, off)
        )
        if p_type != 1 or not p_filesz:
            continue
        if p_offset == 0 and p_paddr + p_filesz <= min_paddr:
            continue  # lld header-only segment
        if p_paddr < min_paddr or p_paddr + p_filesz > APP_FLASH_END:
            raise SystemExit("error: ELF segment outside application flash")
        if p_offset + p_filesz > len(elf_bytes):
            raise SystemExit("error: truncated ELF segment")
        segments.append((p_paddr, elf_bytes[p_offset : p_offset + p_filesz]))
    if not segments:
        raise SystemExit(f"error: ELF has no PT_LOAD segments at >= 0x{min_paddr:08X}")
    segments.sort(key=lambda s: s[0])
    base = segments[0][0]
    if base != min_paddr or base < APP_FLASH_ORIGIN:
        raise SystemExit("error: ELF origin does not match selected application base")
    end = max(addr + len(data) for addr, data in segments)
    out = bytearray(b"\xff" * (end - base))
    for addr, data in segments:
        out[addr - base : addr - base + len(data)] = data
    return bytes(out), base


def bin_to_uf2(data: bytes, base_addr: int, family_id: int) -> bytes:
    num_blocks = (len(data) + PAYLOAD_SIZE - 1) // PAYLOAD_SIZE
    if not data or base_addr < APP_FLASH_ORIGIN or base_addr + num_blocks * PAYLOAD_SIZE > APP_FLASH_END:
        raise SystemExit("error: padded UF2 image outside application flash")
    out = bytearray()
    for block_no in range(num_blocks):
        chunk = data[block_no * PAYLOAD_SIZE : (block_no + 1) * PAYLOAD_SIZE]
        padded = chunk + b"\x00" * (476 - len(chunk))
        header = struct.pack(
            "<IIIIIIII",
            UF2_MAGIC_START0,
            UF2_MAGIC_START1,
            UF2_FLAG_FAMILY_ID_PRESENT,
            base_addr + block_no * PAYLOAD_SIZE,
            PAYLOAD_SIZE,
            block_no,
            num_blocks,
            family_id,
        )
        out += header + padded + struct.pack("<I", UF2_MAGIC_END)
    return bytes(out)


def main() -> None:
    if len(sys.argv) < 3:
        raise SystemExit(
            f"usage: {sys.argv[0]} <input.elf|input.bin> <output.uf2> [base_hex] [family_hex]"
        )
    src = Path(sys.argv[1])
    dst = Path(sys.argv[2])
    min_base = int(sys.argv[3], 16) if len(sys.argv) >= 4 else APP_FLASH_ORIGIN
    family_id = int(sys.argv[4], 16) if len(sys.argv) >= 5 else XIAO_NRF52840_PLUS_FAMILY_ID

    raw = src.read_bytes()
    if raw[:4] == b"\x7fELF":
        raw, base = elf32_to_bin(raw, min_base)
    else:
        base = min_base

    uf2 = bin_to_uf2(raw, base, family_id)
    dst.write_bytes(uf2)
    print(
        f"wrote {dst} ({len(raw)} B binary -> {len(uf2)} B UF2, "
        f"{len(uf2)//512} blocks @ 0x{base:08X}, family=0x{family_id:08X})"
    )


if __name__ == "__main__":
    main()
