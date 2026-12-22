# Deicide

Run the OD-159 boundary check from the repository root.

```sh
cargo run --locked --manifest-path tools/deicide/Cargo.toml
cargo test --locked --manifest-path tools/deicide/Cargo.toml
```

The checker accepts an optional repository path. It enforces ownership of the
third-party raw GATT notification/indication API (`notify_raw`, `notify`,
`indicate_raw`, `indicate`) in handwritten BLE source. Production session
callers use `gatt_reply::seal_and_notify_or_teardown`,
`gatt_reply::notify_or_teardown`, or `gatt_reply::try_notify_bounded`, which
enforce payload capacity, subscription, and a send deadline. The check requires
all three named helpers to be top-level functions in the owner file and excludes
test-only declarations.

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
