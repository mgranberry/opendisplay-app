#!/usr/bin/env bash
set -euo pipefail

board=$(cd "$(dirname "$0")" && pwd)
output=$(realpath -m "${1:?output app image path required}")
shift
cd "$board"

./sync-patches.sh
cargo build --release --offline --features sleep-diagnostics "$@"
cp target/riscv32imc-unknown-none-elf/release/od-device-xteink-x4 "$output.elf"
espflash save-image --chip esp32c3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz \
    target/riscv32imc-unknown-none-elf/release/od-device-xteink-x4 "$output"
