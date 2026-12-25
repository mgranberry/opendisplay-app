#!/usr/bin/env bash
set -euo pipefail

# Regression tests for OD-163 partial-staging pre-commit snapshot check in
# scripts/quality-gate.sh (run_deicide_pre_commit).
#
# Exercises:
#   1. Clean index with unstaged violation -> PASS
#   2. Staged violation with unstaged repair -> FAIL with OD159-GATT
#   3. Staged owner deletion (gatt_reply.rs) -> FAIL with OD159-GATT
#   4. Filename containing spaces in crates/od-device-ble/src -> PASS when clean,
#      FAIL with OD159-GATT when staged with violation
#   5. Partially staged tools/deicide source -> defers cleanly with notice
#   6. Clean index with unstaged OD-EXT-WIRE violation outside od-device-ble -> PASS
#   7. Staged OD-EXT-WIRE violation outside od-device-ble + unstaged BLE edit -> FAIL with OD-EXT-WIRE

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_REPO="$(mktemp -d)"
trap 'rm -rf "$TMP_REPO"' EXIT

mkdir -p "$TMP_REPO/scripts" "$TMP_REPO/crates/od-device-ble/src" "$TMP_REPO/crates/od-device/src" "$TMP_REPO/tools/deicide"
cp "$REPO_ROOT/scripts/quality-gate.sh" "$TMP_REPO/scripts/quality-gate.sh"
cp -R "$REPO_ROOT/tools/deicide/Cargo.toml" "$REPO_ROOT/tools/deicide/Cargo.lock" "$REPO_ROOT/tools/deicide/src" "$TMP_REPO/tools/deicide/"

cat > "$TMP_REPO/crates/od-device-ble/src/gatt_reply.rs" <<'EOF'
pub fn try_notify_bounded() { gatt.notify_raw(); }
pub fn seal_and_notify() {}
pub fn seal_and_notify_or_teardown() {}
EOF

cat > "$TMP_REPO/crates/od-device-ble/src/lib.rs" <<'EOF'
mod gatt_reply;
pub fn ok() {}
EOF

cat > "$TMP_REPO/crates/od-device/src/lib.rs" <<'EOF'
pub fn device_ok() {}
EOF

git -C "$TMP_REPO" init -q
git -C "$TMP_REPO" config user.email "deicide-test@example.invalid"
git -C "$TMP_REPO" config user.name "Deicide Test"
git -C "$TMP_REPO" add .
git -C "$TMP_REPO" commit -q -m "baseline"

# 1. Clean index with unstaged violation -> MUST PASS.
cat > "$TMP_REPO/crates/od-device-ble/src/lib.rs" <<'EOF'
mod gatt_reply;
pub fn bad_unstaged() { cmd.notify_raw(); }
EOF
"$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit >/dev/null
git -C "$TMP_REPO" checkout -- crates/od-device-ble/src/lib.rs

# 2. Staged violation with unstaged repair -> MUST FAIL with OD159-GATT.
cat > "$TMP_REPO/crates/od-device-ble/src/lib.rs" <<'EOF'
mod gatt_reply;
pub fn bad_staged() { cmd.notify_raw(); }
EOF
git -C "$TMP_REPO" add crates/od-device-ble/src/lib.rs
cat > "$TMP_REPO/crates/od-device-ble/src/lib.rs" <<'EOF'
mod gatt_reply;
pub fn repaired_unstaged() {}
EOF
out=""
if out="$("$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit 2>&1)"; then
    echo "FAIL: case 2 (staged violation + unstaged repair) unexpectedly passed" >&2
    exit 1
fi
if ! grep -q "OD159-GATT" <<<"$out"; then
    echo "FAIL: case 2 did not report OD159-GATT: $out" >&2
    exit 1
fi
git -C "$TMP_REPO" reset -q --hard HEAD

# 3. Staged owner deletion -> MUST FAIL with OD159-GATT.
git -C "$TMP_REPO" rm -q crates/od-device-ble/src/gatt_reply.rs
# Restore working-tree copy to force partial-stage snapshot path.
git -C "$TMP_REPO" show HEAD:crates/od-device-ble/src/gatt_reply.rs > "$TMP_REPO/crates/od-device-ble/src/gatt_reply.rs"
out=""
if out="$("$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit 2>&1)"; then
    echo "FAIL: case 3 (staged owner deletion) unexpectedly passed" >&2
    exit 1
fi
if ! grep -q "OD159-GATT" <<<"$out"; then
    echo "FAIL: case 3 did not report OD159-GATT: $out" >&2
    exit 1
fi
git -C "$TMP_REPO" reset -q --hard HEAD

# 4. Filename containing spaces -> passes when clean, fails with OD159-GATT when violated.
cat > "$TMP_REPO/crates/od-device-ble/src/with space.rs" <<'EOF'
pub fn clean_spaced() {}
EOF
git -C "$TMP_REPO" add "crates/od-device-ble/src/with space.rs"
echo "// unstaged edit to trigger partial-stage path" >> "$TMP_REPO/crates/od-device-ble/src/with space.rs"
"$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit >/dev/null

cat > "$TMP_REPO/crates/od-device-ble/src/with space.rs" <<'EOF'
pub fn bad_spaced() { cmd.notify_raw(); }
EOF
git -C "$TMP_REPO" add "crates/od-device-ble/src/with space.rs"
cat > "$TMP_REPO/crates/od-device-ble/src/with space.rs" <<'EOF'
pub fn clean_spaced_unstaged() {}
EOF
out=""
if out="$("$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit 2>&1)"; then
    echo "FAIL: case 4 (filename with spaces + staged violation) unexpectedly passed" >&2
    exit 1
fi
if ! grep -q "OD159-GATT" <<<"$out"; then
    echo "FAIL: case 4 did not report OD159-GATT: $out" >&2
    exit 1
fi
git -C "$TMP_REPO" reset -q --hard HEAD
rm -f "$TMP_REPO/crates/od-device-ble/src/with space.rs"

# 5. Partially staged tools/deicide source -> defers cleanly with notice.
echo "// unstaged checker edit" >> "$TMP_REPO/tools/deicide/src/main.rs"
out="$("$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit 2>&1)"
if ! grep -q "deferring staged checker verification to CI" <<<"$out"; then
    echo "FAIL: case 5 did not defer when tools/deicide is partially staged: $out" >&2
    exit 1
fi
git -C "$TMP_REPO" checkout -- tools/deicide/src/main.rs

# 6. Clean index with unstaged OD-EXT-WIRE violation outside od-device-ble -> MUST PASS.
cat > "$TMP_REPO/crates/od-device/src/lib.rs" <<'EOF'
pub const CMD_UNSTAGED_EXT: u16 = 0x00A6;
EOF
"$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit >/dev/null
git -C "$TMP_REPO" checkout -- crates/od-device/src/lib.rs

# 7. Staged OD-EXT-WIRE violation outside od-device-ble + unstaged repair + unstaged BLE edit -> MUST FAIL with OD-EXT-WIRE.
cat > "$TMP_REPO/crates/od-device/src/lib.rs" <<'EOF'
pub const CMD_STAGED_EXT: u16 = 0x00A6;
EOF
git -C "$TMP_REPO" add crates/od-device/src/lib.rs
cat > "$TMP_REPO/crates/od-device/src/lib.rs" <<'EOF'
pub fn repaired_unstaged() {}
EOF
echo "// unstaged BLE edit" >> "$TMP_REPO/crates/od-device-ble/src/lib.rs"
out=""
if out="$("$TMP_REPO/scripts/quality-gate.sh" deicide-pre-commit 2>&1)"; then
    echo "FAIL: case 7 (staged OD-EXT-WIRE + unstaged BLE edit) unexpectedly passed" >&2
    exit 1
fi
if ! grep -q "OD-EXT-WIRE" <<<"$out"; then
    echo "FAIL: case 7 did not report OD-EXT-WIRE: $out" >&2
    exit 1
fi
git -C "$TMP_REPO" reset -q --hard HEAD

echo "test_quality_gate_deicide.sh: all 7 partial-staging cases passed"
