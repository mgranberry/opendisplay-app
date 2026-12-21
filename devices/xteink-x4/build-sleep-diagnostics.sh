#!/usr/bin/env bash
set -euo pipefail

board=$(cd "$(dirname "$0")" && pwd)
output=$(realpath -m "${1:?output app image path required}")
shift
cd "$board"

./sync-patches.sh
cargo build --release --offline \
    --manifest-path "$board/.patched-crates/diag-workspace/Cargo.toml" \
    --target-dir "$board/target/diag" \
    -p od-device-xteink-x4 \
    --features sleep-diagnostics "$@"
elf="$board/target/diag/riscv32imc-unknown-none-elf/release/od-device-xteink-x4"
python3 "$board/../../tools/check_stack.py" "$elf"
cp "$elf" "$output.elf"
espflash save-image --chip esp32c3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz \
    "$elf" "$output"
