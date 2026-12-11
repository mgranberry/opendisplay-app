#!/usr/bin/env python3
"""Exercise sync-spec --check in an isolated copy of the workspace."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[3]
OUTPUTS = (
    "crates/od-proto/src/generated/wire_constants.rs",
    "crates/od-proto/src/generated/tlv_schema.rs",
    "specs/generated_constants.qnt",
)
INPUTS = (
    "upstream/opendisplay-protocol/src/opendisplay_protocol.h",
    "upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml",
)

with tempfile.TemporaryDirectory(prefix="od-spec-drift-") as temporary:
    root = Path(temporary)
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(ROOT / name, root / name)
    for name in (".cargo", "crates", "tools", "specs", "vendor"):
        shutil.copytree(ROOT / name, root / name)
    for name in INPUTS:
        destination = root / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / name, destination)

    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(root / "target")

    def check(expect_success, *expected_messages):
        result = subprocess.run(
            ["cargo", "xtask", "sync-spec", "--check"],
            cwd=root,
            env=env,
            capture_output=True,
            text=True,
        )
        if (result.returncode == 0) != expect_success:
            raise AssertionError(result.stdout + result.stderr)
        for message in expected_messages:
            if message not in result.stderr:
                raise AssertionError(result.stderr)

    check(True)
    for name in OUTPUTS:
        path = root / name
        original = path.read_bytes()
        path.write_bytes(original + b"\n")
        check(False, name, "differs", "run cargo xtask sync-spec")
        assert path.read_bytes() == original + b"\n", name
        path.unlink()
        check(False, name, "run cargo xtask sync-spec")
        assert not path.exists(), name
        path.write_bytes(original)

    for name in INPUTS:
        path = root / name
        original = path.read_bytes()
        path.write_bytes(original + b"\n")
        check(False, name, "SHA-256 mismatch")
        assert path.read_bytes() == original + b"\n", name
        path.write_bytes(original)

    check(True)
    print("Clean, modified, missing and input-drift cases passed.")
