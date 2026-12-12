#!/usr/bin/env python3
"""Reference Python differential oracle for OpenDisplay wire transcripts."""
import sys


def crc16_ccitt_false(data: bytes) -> int:
    crc = 0xFFFF
    for b in data:
        crc ^= b << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) & 0xFFFF if (crc & 0x8000) else (crc << 1) & 0xFFFF
    return crc


def handle_line(line: str) -> str:
    parts = line.strip().split()
    if not parts:
        return ""
    op = parts[0]
    arg = bytes.fromhex(parts[1]) if len(parts) > 1 else b""

    if op == "lifecycle_reboot":
        return bytes([0x00, 0x0F]).hex()
    if op == "lifecycle_deep_sleep_wake":
        if len(arg) != 2:
            raise ValueError("short deep-sleep wake requires two big-endian bytes")
        return (bytes([0x00, 0x53]) + arg).hex()
    if op == "direct_start_uncompressed":
        return bytes([0x00, 0x70]).hex()
    if op == "pipe_start_full":
        # arg: flags(1) req_win(1) req_ack(1) max_frame(2 LE) total_size(4 LE)
        return (bytes([0x00, 0x80, 0x01]) + arg).hex()
    if op == "pipe_start_partial":
        # arg: flags(1) req_win(1) req_ack(1) max_frame(2 LE) total_size(4 LE) old_etag(4 LE) x(2 LE) y(2 LE) w(2 LE) h(2 LE)
        return (bytes([0x00, 0x80, 0x01]) + arg).hex()
    if op == "pipe_end_etag":
        return (bytes([0x00, 0x82]) + arg).hex()
    if op == "direct_start_compressed":
        return (bytes([0x00, 0x70]) + arg).hex()
    if op == "direct_end_etag":
        return (bytes([0x00, 0x72]) + arg).hex()
    if op == "partial_start_1bpp":
        return (bytes([0x00, 0x76]) + arg).hex()
    if op == "lifecycle_led_activate":
        return (bytes([0x00, 0x73]) + arg).hex()
    if op == "lifecycle_buzzer":
        return (bytes([0x00, 0x77]) + arg).hex()
    if op == "config_crc":
        zeroed = b"\x00\x00" + arg[2:]
        return crc16_ccitt_false(zeroed).to_bytes(2, "little").hex()
    raise ValueError(f"unknown op: {op}")


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        sys.stdout.write(handle_line(line) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
