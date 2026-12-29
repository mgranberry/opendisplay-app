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
    local deicide_paths=(crates devices vendor/trouble-host/Cargo.toml tools/deicide/exceptions.txt)
    if [[ -z "$(git status --porcelain -- "${deicide_paths[@]}")" ]]; then
        run cargo run --quiet --locked --manifest-path tools/deicide/Cargo.toml
    else
        local stage_dir
        stage_dir="$(mktemp -d)"
        trap 'rm -rf "$stage_dir"' RETURN
        git ls-files -z -- "${deicide_paths[@]}" | git checkout-index -f --prefix="$stage_dir/" --stdin -z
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
    if [[ "${SKIP_FLUTTER:-0}" != "1" ]]; then
        if command -v flutter >/dev/null 2>&1; then
            run bash -c 'cd app && dart format --output=none --set-exit-if-changed lib test'
            run bash -c 'cd app && flutter analyze --no-pub --fatal-infos --fatal-warnings'
            run bash -c 'cd app && flutter test --no-pub'
        elif [[ "${REQUIRE_FLUTTER:-0}" == "1" ]]; then
            echo "error: flutter not found on PATH and REQUIRE_FLUTTER=1" >&2
            exit 1
        else
            echo "note: flutter not found on PATH; skipping Flutter checks (dart format, flutter analyze, flutter test)" >&2
        fi
    fi
    run python3 tools/od-specgen/tests/check_drift.py
    if [[ -n "${PY_OPENDISPLAY_ROOT:-}" ]]; then
        shadow_py="${OD_SHADOW_PYTHON:-}"
        if [[ -z "$shadow_py" ]]; then
            if [[ -x "$PY_OPENDISPLAY_ROOT/.venv/bin/python" ]]; then
                shadow_py="$PY_OPENDISPLAY_ROOT/.venv/bin/python"
            else
                shadow_py="python3"
            fi
        fi
        run "$shadow_py" tools/od-imaging/check_python_layout_fixtures.py --python-opendisplay-root "$PY_OPENDISPLAY_ROOT"
        run "$shadow_py" tools/od-imaging/generate_python_dual_plane.py --python-opendisplay-root "$PY_OPENDISPLAY_ROOT" --check
        run "$shadow_py" tools/od-imaging/generate_python_photo_fixtures.py --python-opendisplay-root "$PY_OPENDISPLAY_ROOT" --check
    elif [[ "$mode" == ci ]]; then
        echo "error: PY_OPENDISPLAY_ROOT must be set in ci mode to verify Python shadow fixtures" >&2
        exit 1
    fi
    run cargo test --workspace --locked
    run cargo test -p od-photo --features decode --locked
    run cargo test --doc --workspace --locked
    run cargo test -p od-proto --test od25_fuzz_corpus --locked
    run cargo test -p od-host --test od25_inflate_differential_fuzz --locked
    run cargo check -p od-proto --target thumbv7em-none-eabihf --locked
    run env RUSTFLAGS="-D warnings" cargo build --target wasm32-unknown-unknown -p od-host --lib --locked
    run cargo check -p od-bridge --target wasm32-unknown-unknown --locked
    if [[ "$mode" == ci ]]; then
        if command -v cargo-llvm-cov >/dev/null 2>&1; then
            run cargo llvm-cov -p od-proto --ignore-filename-regex 'generated/' --summary-only \
                --fail-under-regions 85.0 --fail-under-lines 87.5 --locked
        else
            echo "note: cargo-llvm-cov not found on PATH; skipping od-proto coverage gate" >&2
        fi
    fi
    if [[ "$mode" == pre-push ]]; then
        run cargo xtask kani --all --check-budgets
    fi
fi
