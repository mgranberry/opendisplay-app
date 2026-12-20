#!/usr/bin/env bash
set -euo pipefail

board=$(cd "$(dirname "$0")" && pwd)
dest="$board/target/patched-crates"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"

fetch_crate() {
    local name=$1 ver=$2 out=$3
    local cached
    cached=$(find "$cargo_home/registry/src" -maxdepth 2 -type d -name "${name}-${ver}" -print -quit 2>/dev/null || true)
    if [[ -n "$cached" ]]; then
        cp -R "$cached" "$out"
        rm -f "$out/.cargo-ok"
        return 0
    fi
    echo "Fetching ${name}-${ver} from crates.io..." >&2
    local tmp
    tmp=$(mktemp -d)
    curl -fsSL "https://static.crates.io/crates/${name}/${name}-${ver}.crate" -o "$tmp/crate.tar.gz"
    tar -xzf "$tmp/crate.tar.gz" -C "$tmp"
    mv "$tmp/${name}-${ver}" "$out"
    rm -rf "$tmp"
}

rm -rf "$dest"
mkdir -p "$dest"

fetch_crate esp-hal 1.3.0 "$dest/esp-hal"
fetch_crate esp-rtos 0.5.0 "$dest/esp-rtos"
fetch_crate esp-radio 1.0.0-rc.0 "$dest/esp-radio"

patch -F 0 --no-backup-if-mismatch -d "$dest/esp-hal" -p1 < "$board/esp-hal-sleep-diagnostics.patch"
patch -F 0 --no-backup-if-mismatch -d "$dest/esp-hal" -p1 < "$board/esp-hal-rtc-refresh.patch"
cp "$board/od_trace.rs" "$dest/esp-hal/src/rtc_cntl/sleep/"

patch -F 0 --no-backup-if-mismatch -d "$dest/esp-rtos" -p1 < "$board/esp-rtos-sleep-diagnostics.patch"

patch -F 0 --no-backup-if-mismatch -d "$dest/esp-radio" -p1 < "$board/esp-radio-sleep-diagnostics.patch"
patch -F 0 --no-backup-if-mismatch -d "$dest/esp-radio" -p1 < "$board/esp-radio-rtc-guard.patch"
cp "$board/rtc_margin.rs" "$dest/esp-radio/src/ble/"
patch -F 0 --no-backup-if-mismatch -d "$dest/esp-radio" -p1 < "$board/esp-radio-trace.patch"
find "$dest" -name '*.orig' -delete
