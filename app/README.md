# OpenDisplay Studio (`app/`)

Flutter Studio shell over the pure-Rust `od-bridge` (`flutter_rust_bridge` v2) workspace crate. See [`AGENTS.md`](AGENTS.md) and [`../crates/od-bridge/ARCHITECTURE.md`](../crates/od-bridge/ARCHITECTURE.md) for ownership boundaries.

## Prerequisites

- **Rust** stable toolchain (+ `wasm32-unknown-unknown` for Web/WASM and `aarch64-linux-android` + Android NDK `28.2.13676358` / `cargo-ndk` for Android)
- **Flutter** SDK (`>= 3.38`, Dart `>= 3.11`)
- **`flutter_rust_bridge_codegen` `=2.13.0`** (only when regenerating FFI/WASM bindings after changing `crates/od-bridge/src/api.rs`)

## Bridge Code Generation

`app/flutter_rust_bridge.yaml` binds `crates/od-bridge` (`crate::api`) to `app/lib/src/rust` with `web: true`:

```bash
cd app
flutter_rust_bridge_codegen generate
```

## Verification & Local Development

Build the host `od-bridge` shared library (`libod_bridge.so` / `.dylib` / `.dll` in workspace `target/debug/`) before running Flutter FFI tests:

```bash
# From repository root:
cargo build -p od-bridge
cargo test -p od-bridge
cargo check --target wasm32-unknown-unknown -p od-bridge --lib

# From app/:
cd app
flutter analyze
flutter test --concurrency=4
```

## Target Platform Matrix

- **Android (`arm64-v8a`):**
  ```bash
  cargo ndk -t arm64-v8a -o app/android/app/src/main/jniLibs build -p od-bridge --release
  cd app && flutter build apk --debug --target-platform android-arm64
  ```
- **Linux / macOS / Windows Desktop:**
  Build `cargo build -p od-bridge --release` and bundle the resulting `libod_bridge.so` / `libod_bridge.dylib` / `od_bridge.dll` alongside `flutter build linux` / `flutter build macos` / `flutter build windows`.
- **Web (WASM):**
  ```bash
  cargo check --target wasm32-unknown-unknown -p od-bridge --lib
  cd app && flutter build web
  ```
- **Unsigned iOS:**
  ```bash
  cd app && flutter build ios --no-codesign
  ```
