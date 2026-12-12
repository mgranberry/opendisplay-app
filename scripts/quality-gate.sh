#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

mode="${1:-pre-commit}"
case "$mode" in
    pre-commit|pre-push|ci) ;;
    *)
        echo "usage: scripts/quality-gate.sh [pre-commit|pre-push|ci]" >&2
        exit 2
        ;;
esac

run() {
    echo "+ $*"
    "$@"
}

run cargo fmt --all -- --check
run cargo clippy --workspace --all-targets --locked -- -D warnings
run cargo xtask sync-spec --check

if [[ "$mode" == pre-push || "$mode" == ci ]]; then
    run python3 tools/od-specgen/tests/check_drift.py
    run cargo test --workspace --locked
    run cargo check -p od-proto --target thumbv7em-none-eabihf --locked
fi

if [[ "$mode"so this == pre-push ]]; then
    run cargo kani -p od-proto --output-format terse -j 10
fi
