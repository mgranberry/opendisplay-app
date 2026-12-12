#!/usr/bin/env python3
"""Line-oriented adapter to the pinned py-opendisplay command builders.

Input/output are hex so the Rust harness can send normalized builder inputs and
compare complete wire transcripts without duplicating expected frame bytes here.
"""
from __future__ import annotations

import importlib
import json
import os
import subprocess
import sys
import types
from pathlib import Path

PINNED_REVISION = "f4065cf7c32de2af4cd5fc618ab8c6f3762e683a"


def load_upstream():
    root = Path(os.environ["PY_OPENDISPLAY_ROOT"]).resolve()
    revision = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    if revision != PINNED_REVISION:
        raise RuntimeError(f"py-opendisplay revision {revision} != pinned {PINNED_REVISION}")
    source_changes = subprocess.check_output(
        ["git", "-C", str(root), "status", "--porcelain", "--untracked-files=all", "--", "src/opendisplay"],
        text=True,
    )
    if source_changes:
        raise RuntimeError("py-opendisplay src/opendisplay is modified; shadow requires pristine pinned source")

    # Load only pure protocol/model modules. This avoids importing the package
    # facade (which brings BLE, imaging and other unrelated runtime dependencies).
    src = root / "src" / "opendisplay"
    for name, path in (
        ("opendisplay", src),
        ("opendisplay.models", src / "models"),
        ("opendisplay.protocol", src / "protocol"),
    ):
        package = types.ModuleType(name)
        package.__path__ = [str(path)]
        sys.modules[name] = package
    commands = importlib.import_module("opendisplay.protocol.commands")
    config = importlib.import_module("opendisplay.protocol.config_serializer")
    led = importlib.import_module("opendisplay.models.led_flash")
    buzzer = importlib.import_module("opendisplay.models.buzzer_activate")
    return commands, config, led, buzzer


COMMANDS, CONFIG, LED, BUZZER = load_upstream()


def build(op: str, arg: bytes) -> bytes:
    c = COMMANDS
    if op == "lifecycle_reboot":
        return c.build_reboot_command()
    if op == "lifecycle_deep_sleep_wake":
        if len(arg) != 2:
            raise ValueError("wake duration must be two big-endian bytes")
        return c.build_deep_sleep_command(duration_seconds=int.from_bytes(arg, "big"))
    if op == "direct_start_uncompressed":
        return c.build_direct_write_start_uncompressed()
    if op == "direct_data":
        return c.build_direct_write_data_command(arg)
    if op == "direct_start_compressed":
        if len(arg) < 4:
            raise ValueError("compressed start needs a four-byte little-endian image size")
        packet, remaining = c.build_direct_write_start_compressed(
            int.from_bytes(arg[:4], "little"), arg[4:]
        )
        if remaining:
            raise ValueError("fixture exceeds inline direct START capacity")
        return packet
    if op == "partial_start_1bpp":
        if len(arg) < 17:
            raise ValueError("partial start requires its 17-byte parameter record")
        flags = arg[0]
        old_etag = int.from_bytes(arg[1:5], "big")
        new_etag = int.from_bytes(arg[5:9], "big")
        x, y, width, height = (int.from_bytes(arg[i:i + 2], "big") for i in (9, 11, 13, 15))
        packet, remaining = c.build_direct_write_partial_start(
            old_etag, new_etag, flags, x, y, width, height, arg[17:]
        )
        if remaining:
            raise ValueError("fixture exceeds inline partial START capacity")
        return packet
    if op in ("pipe_start_full", "pipe_start_partial"):
        if len(arg) not in (9, 21):
            raise ValueError("PIPE START input must be 9 bytes (full) or 21 bytes (partial)")
        partial = None
        if len(arg) == 21:
            partial = c.PipePartialRequest(
                old_etag=int.from_bytes(arg[9:13], "little"),
                x=int.from_bytes(arg[13:15], "little"),
                y=int.from_bytes(arg[15:17], "little"),
                w=int.from_bytes(arg[17:19], "little"),
                h=int.from_bytes(arg[19:21], "little"),
            )
        flags, window, ack_every = arg[0], arg[1], arg[2]
        return c.build_pipe_write_start_command(
            compressed=bool(flags & c.PIPE_FLAG_COMPRESSED),
            window=window,
            ack_every=ack_every,
            max_frame=int.from_bytes(arg[3:5], "little"),
            total_size=int.from_bytes(arg[5:9], "little"),
            partial=partial,
        )
    if op == "pipe_data":
        if not arg:
            raise ValueError("PIPE DATA input needs a sequence byte")
        return c.build_pipe_write_data_command(arg[0], arg[1:])
    if op == "pipe_end_etag":
        if len(arg) != 5:
            raise ValueError("PIPE END input must be refresh byte and four-byte ETag")
        return c.build_pipe_write_end_command(arg[0], int.from_bytes(arg[1:], "big"))
    if op == "direct_end_etag":
        if len(arg) != 5:
            raise ValueError("direct END input must be refresh byte and four-byte ETag")
        return c.build_direct_write_end_with_etag(arg[0], int.from_bytes(arg[1:], "big"))
    if op == "lifecycle_led_activate":
        if len(arg) != 13:
            raise ValueError("LED input must be instance byte followed by 12-byte config")
        return c.build_led_activate_command(arg[0], LED.LedFlashConfig.from_bytes(arg[1:]))
    if op == "lifecycle_buzzer":
        if len(arg) < 4:
            raise ValueError("buzzer input is shorter than its fixed fields")
        instance, repeats, count = arg[:3]
        cursor = 3
        patterns = []
        for _ in range(count):
            if cursor >= len(arg):
                raise ValueError("truncated buzzer pattern length")
            step_count = arg[cursor]
            cursor += 1
            end = cursor + 2 * step_count
            if end > len(arg):
                raise ValueError("truncated buzzer steps")
            steps = tuple(BUZZER.BuzzerStep(arg[i], arg[i + 1]) for i in range(cursor, end, 2))
            patterns.append(BUZZER.BuzzerPattern(steps))
            cursor = end
        if cursor != len(arg):
            raise ValueError("trailing bytes after buzzer patterns")
        cfg = BUZZER.BuzzerActivateConfig(tuple(patterns), outer_repeats=repeats)
        return c.build_buzzer_activate_command(instance, cfg)
    if op == "config_crc":
        return CONFIG.calculate_config_crc(arg).to_bytes(2, "little")
    if op == "config_write":
        first, rest = c.build_write_config_command(arg)
        return first + b"".join(rest)
    raise ValueError(f"unsupported operation: {op}")


def main() -> None:
    for raw in sys.stdin:
        try:
            request = json.loads(raw)
            op = request["op"]
            arg = bytes.fromhex(request.get("arg", ""))
            if op == "config_write":
                first, rest = COMMANDS.build_write_config_command(arg)
                frames = [first, *rest]
            else:
                frames = [build(op, arg)]
            print(",".join(frame.hex() for frame in frames), flush=True)
        except Exception as error:  # report failures to Rust as a failed subprocess
            print(f"shadow error: {error}", file=sys.stderr, flush=True)
            raise


if __name__ == "__main__":
    main()
