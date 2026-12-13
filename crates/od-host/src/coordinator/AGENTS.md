# Coordinator Guidelines (`crates/od-host/src/coordinator`)

## Keep `ARCHITECTURE.md` in Sync

- Any change to module layout, `ActivePhase` / `LinkState` transitions, `CoordinatorEffect` / `CoordinatorEvent` contracts, `RecoveryObligation` rules, endpoint verification (`hw_confirmed_routes` / `PlannedReconnect`), driver pacing (`WriteKind` / `control_epoch` / MTU checks), or `CoordinatorConfig` bounds **must** update [ARCHITECTURE.md](file:///home/matthias/Play/rodie/crates/od-host/src/coordinator/ARCHITECTURE.md) (prose, module table, and Mermaid diagrams) in the same change.
- Keep `ARCHITECTURE.md` strictly accurate to the implemented code; never leave superseded shortcuts or speculative transitions in diagrams.

## Safety, Lints & Portability

- Preserve `#![forbid(unsafe_code)]` (crate-level) and `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]` in `mod.rs`.
- Keep the coordinator WASM-compatible (`wasm32-unknown-unknown`): never call `std::time::Instant::now()` unconditionally; use the injected `Clock` port (`SharedFakeClock` / `#[cfg(not(target_arch = "wasm32"))] SystemClock`).
- Keep `debug_check_invariants` in `invariants.rs` in sync with any new state or cross-table invariant.

## Verification

After changes to `crates/od-host/src/coordinator/`, run:
1. `cargo test -p od-host -q`
2. `cargo build --target wasm32-unknown-unknown -p od-host --lib`
3. `cargo clippy -p od-proto -p od-host --all-targets -- -D warnings`
