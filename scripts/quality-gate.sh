#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

mode="${1:-pre-commit}"
case "$mode" in
    pre-commit|pre-push|ci|deicide-pre-commit) ;;
    *)
        echo "usage: scripts/quality-gate.sh [pre-commit|pre-push|ci|deicide-pre-commit]" >&2
        exit 2
        ;;
esac

run() {
    echo "+ $*"
    "$@"
}

run_deicide_pre_commit() {
    # Check the exact staged snapshot when partial staging makes working-tree
    # evidence ambiguous (OD-163 / Deicide Stage 4).
    if ! git diff --quiet -- tools/deicide/src tools/deicide/Cargo.toml tools/deicide/Cargo.lock; then
        echo "+ deicide: tools/deicide has unstaged edits; deferring staged checker verification to CI"
        return 0
    fi
    if [[ -z "$(git status --porcelain -- crates/od-device-ble/src tools/deicide/exceptions.txt)" ]]; then
        run cargo run --quiet --locked --manifest-path tools/deicide/Cargo.toml
    else
        local stage_dir
        stage_dir="$(mktemp -d)"
        trap 'rm -rf "$stage_dir"' RETURN
        git ls-files -z -- crates/od-device-ble/src | git checkout-index -f --prefix="$stage_dir/" --stdin -z
        if git ls-files --error-unmatch -- tools/deicide/exceptions.txt >/dev/null 2>&1; then
            git ls-files -z -- tools/deicide/exceptions.txt | git checkout-index -f --prefix="$stage_dir/" --stdin -z
        fi
        run cargo run --quiet --locked --manifest-path tools/deicide/Cargo.toml -- "$stage_dir"
    fi
}

if [[ "$mode" == deicide-pre-commit ]]; then
    run_deicide_pre_commit
    exit 0
fi

run cargo fmt --all -- --check
run cargo clippy --workspace --all-targets --locked -- -D warnings
run cargo xtask sync-spec --check

if [[ "$mode" == pre-commit ]]; then
    run_deicide_pre_commit
fi

if [[ "$mode" == pre-push || "$mode" == ci ]]; then
    run cargo test --locked --manifest-path tools/deicide/Cargo.toml
    run cargo run --quiet --locked --manifest-path tools/deicide/Cargo.toml
    run bash scripts/test_quality_gate_deicide.sh
    if command -v flutter >/dev/null 2>&1; then
        run bash -c 'cd app && flutter test test/ble_disconnect_recovery_test.dart'
    else
        echo "note: flutter not found on PATH; skipping Dart BLE boundary test (test/ble_disconnect_recovery_test.dart)" >&2
    fi
    run python3 tools/od-specgen/tests/check_drift.py
    run cargo test --workspace --locked
    run cargo test --doc --workspace --locked
    run cargo test -p od-proto --test od25_fuzz_corpus --locked
    run cargo test -p od-host --test od25_inflate_differential_fuzz --locked
    run cargo check -p od-proto --target thumbv7em-none-eabihf --locked
    run env RUSTFLAGS="-D warnings" cargo build --target wasm32-unknown-unknown -p od-host --lib --locked
    if [[ "$mode" == pre-push ]]; then
        run cargo xtask kani --all --check-budgets
    fi
fi
