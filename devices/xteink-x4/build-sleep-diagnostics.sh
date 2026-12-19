#!/usr/bin/env bash
set -euo pipefail

board=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$board/../.." && pwd)
output=$(realpath -m "${1:?output app image path required}")
shift
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$board"

hal_manifest=$(cargo metadata --locked --format-version 1 | python3 -c '
import json, sys
packages = json.load(sys.stdin)["packages"]
print(next(p["manifest_path"] for p in packages if p["name"] == "esp-hal" and p["version"] == "1.3.0"))
')
cp -R "$(dirname "$hal_manifest")" "$work/esp-hal"
patch -d "$work/esp-hal" -p1 < esp-hal-sleep-diagnostics.patch

mkdir -p "$work/devices/xteink-x4"
ln -s "$repo/crates" "$repo/vendor" "$repo/tools" "$repo/Cargo.toml" "$work"
ln -s "$repo/devices/od-esp32" "$work/devices"
cp -R .cargo Cargo.lock Cargo.toml rust-toolchain.toml src "$work/devices/xteink-x4"
cd "$work/devices/xteink-x4"
cargo build --release --offline --features sleep-diagnostics "$@" \
    --config "patch.crates-io.esp-hal.path='$work/esp-hal'"
cp target/riscv32imc-unknown-none-elf/release/od-device-xteink-x4 "$output.elf"
espflash save-image --chip esp32c3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz \
    target/riscv32imc-unknown-none-elf/release/od-device-xteink-x4 "$output"
