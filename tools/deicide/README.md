# Deicide

Run the repository architecture & ownership boundary checks from the repository root.

```sh
cargo run --locked --manifest-path tools/deicide/Cargo.toml
cargo test --locked --manifest-path tools/deicide/Cargo.toml
```

The checker accepts an optional repository path (plus `--advisory` for non-blocking rollout) and enforces four source/manifest boundaries:

1. **`OD159-GATT`**: ownership of raw GATT notification/indication APIs (`notify_raw`, `notify`, `indicate_raw`, `indicate`) in `crates/od-device-ble/src` belongs exclusively to `gatt_reply.rs` (which must expose non-test top-level `try_notify_bounded`, `seal_and_notify`, and `seal_and_notify_or_teardown`).
2. **`OD193-CRYPTO`**: embedded targets (`devices/*`) must never reference `SoftwareAes128`, on-chip software self-tests, or software `Sha256` (on ESP32 hardware-SHA targets) outside tests, and scattered `sw-*`/`hw-*` feature flags or unconditional bare-metal `aes` dependencies are forbidden across `crates/od-*`, `devices/*`, and `vendor/trouble-host/Cargo.toml`.
3. **`OD192-DORMANT`**: board crates (`devices/*` excluding platform `od-*` and `*-boot` crates) must not invoke raw `Qspi::new*` or `Saadc::new*` HAL constructors directly outside tests.
4. **`OD-EXT-WIRE`**: handwritten non-test `const CMD_*` and `const *_TLV_ID` items are forbidden across `crates/*/src` and `devices/*/src` outside `generated/` directories (all wire constants must be generated from pinned upstream inputs or approved `specs/rodie_extensions.yaml`).

OD159-GATT checks source syntax. It detects direct method calls, paths and
explicit imports, including renamed imports. It skips `#[test]`, `#[cfg(test)]`,
and `#[cfg(all(test, ...))]` modules, free functions, and `impl` blocks. Macro
expansion, generated code and Rust name resolution are outside its coverage. Any
unrelated use of the reserved names in scope also triggers the rule.

The fixtures verify the source boundary. Behavioral proofs belong at the
production transition owner. A notification admission proof exercises the real
capacity and subscription decision with injected observations (see
`crates/od-device-ble/src/gatt_reply.rs`). Transport tests separately exercise
deadline and cancellation behavior.

Scoped exceptions live in `tools/deicide/exceptions.txt` (`RULE | path | owner |
reason | removal_condition`). Stale or malformed exceptions fail automatically.
Pass `--advisory` for non-blocking advisory rollout of new rules. `scripts/quality-gate.sh`
runs the fast staged-snapshot check in `pre-commit` and the full blocking suite
(plus the Dart BLE recovery import-boundary test when `flutter` is installed)
in `pre-push` and `ci` (`OD-163`).
