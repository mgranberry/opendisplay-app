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
enforce payload capacity, subscription, and a send deadline.

OD159-GATT checks source syntax. It detects direct method calls, paths and
explicit imports, including renamed imports. It skips `#[test]`, `#[cfg(test)]`,
and `#[cfg(all(test, ...))]` modules, free functions, and `impl` blocks. Macro
expansion, generated code and Rust name resolution are outside its coverage. Any
unrelated use of the reserved names in scope also triggers the rule.

The fixtures verify the source boundary. Behavioral proofs belong at the
production transition owner. A notification admission proof should exercise
the real capacity and subscription decision with injected observations.
Transport tests should separately exercise deadline and cancellation behavior.
Quality-gate rollout is tracked by OD-163.
