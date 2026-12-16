# OpenDisplay workspace

The architecture and roadmap live in [the specification](docs/specs/opendisplay_pure_rust_flutter_architecture_specification.md).

## Crate boundaries

- `od-proto` owns the allocation-free, dependency-free, safe `no_std` protocol core. It has no build script or native sources.
- `od-crypto-rust` owns injected cryptography and hardware adapters.
- `od-ota` owns firmware update state machines.
- `od-imaging` owns image processing and scene composition.
- `od-host` owns sessions, storage, transports and Flutter bridge exports.
- `od-specgen` is the host-side `cargo xtask` specification generator. Run `cargo xtask help` for its current interface.

## Boundary checks

Run `cargo check --workspace`, `cargo check -p od-proto --target wasm32-unknown-unknown`, and `cargo tree -p od-proto`. The protocol tree must contain only `od-proto`. Review `crates/od-proto` for native files and build scripts, and Rust source for `extern crate alloc`, `std`, allocation, and unsafe code. `#![no_std]` and `#![forbid(unsafe_code)]` enforce part of the boundary; the remainder requires review until an automated gate is implemented. Install the target with `rustup target add wasm32-unknown-unknown` if needed.

Host deliverables must be audited using `cargo tree` and build logs for native dependencies, C/assembly and build scripts. Platform Bluetooth, networking and Android APIs are system interfaces outside the protocol core. SQLite implementation and its pure Rust feasibility remain to be decided in OD-33. Any future C ABI adapter belongs in a separate optional crate. Do not infer that host deliverables meet the zero-C mandate until their dependency and platform audit is complete.

## Local quality checks

Install the repository hooks once with `git config core.hooksPath .githooks`. The pre-commit hook checks formatting, Clippy warnings, and generated-spec drift. The pre-push hook also runs locked workspace tests, drift failure cases, the `od-proto` embedded-target check, and Kani proofs. Run the CI-equivalent quality gate manually with `./scripts/quality-gate.sh ci`; Kani is also a dedicated CI job.

## Board notes

- **Seeed EN04 (XIAO nRF52840 Plus + `EP75_800x480_GEN2`)**: `FlexDisplaySink` supports all OpenDisplay `DriveSeqEscape` opcodes in general, including non-blinking full-frame `partial` updates (`SetPin`, `Window`, `Fill`, `LutSlice`, `ImageSlice`, `Subst`, `ReadScratch`, `WriteScratch`). Dual-CS (`DriveSeqEscape::CsSelect(1)` / `cs_pin_2`) is not wired in the single-CS EN04 device setup and fails closed with `UnsupportedEscape(8)` unless a board provides a dual-CS SPI adapter.
