#!/usr/bin/env python3
"""Exercise sync-spec --check in an isolated copy of the workspace."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[3]
FILES = {}
for line_number, line in enumerate(
    (ROOT / "tools/od-specgen/spec-files.txt").read_text().splitlines(), start=1
):
    key, separator, path = line.partition("=")
    if not separator or not key or not path or key in FILES or Path(path).is_absolute():
        raise ValueError(f"spec-files.txt:{line_number}: invalid or duplicate entry")
    FILES[key] = path
INPUTS = tuple(path for key, path in FILES.items() if key.endswith("_input") or key == "protocol_header")
OUTPUTS = tuple(path for key, path in FILES.items() if key.endswith("_output"))
PINNED_INPUTS = tuple(
    line.split(None, 1)[1].strip()
    for line in (ROOT / FILES["checksums"]).read_text().splitlines()
    if line.strip()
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

    for name in PINNED_INPUTS:
        path = root / name
        original = path.read_bytes()
        path.write_bytes(original + b"\n")
        check(False, name, "SHA-256 mismatch")
        assert path.read_bytes() == original + b"\n", name
        path.write_bytes(original)

    rodie_input = root / FILES["rodie_extensions_input"]
    original_rodie = rodie_input.read_text()
    mutated_rodie = original_rodie.replace('value: "net"', 'value: "net-drift"', 1)
    assert mutated_rodie != original_rodie, "expected DNS_SD_TXT_NET_KEY entry in rodie_extensions.yaml"
    rodie_input.write_text(mutated_rodie)
    check(False, FILES["rodie_extensions_output"], "differs", "run cargo xtask sync-spec")
    assert rodie_input.read_text() == mutated_rodie
    rodie_input.write_text(original_rodie)

    check(True)
    print("Clean, modified, missing and input-drift cases passed.")
