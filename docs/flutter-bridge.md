# OpenDisplay Flutter <-> Rust Bridge (`OD-42`)

OpenDisplay Studio uses `flutter_rust_bridge` v2 (`2.13.0`) to connect the Flutter UI in `app/` to the pure-Rust workspace crate `crates/od-bridge`.

## Architecture Boundary

- **Rust (`od-bridge`, `od-host`, `od-photo`, `od-imaging`, `od-proto`)** owns discovery, protocol state machines, pipelined/direct framing, zlib compression, dithering, and timing reports. Flutter never spawns the CLI.
- **Flutter (`app/lib/src/bridge/studio_bridge.dart`)** owns UI state, monotonic preview `generation` tokens (stale-preview suppression), bounded RGBA/canonical buffer release on disposal, and `MethodChannel`/`EventChannel` bindings (`app/lib/src/platform/android_channel.dart`) for Android-only services (`NotificationListenerService`, `AIDL`, native BLE GATT).

## Regenerating Bridge Bindings

From `app/` (with `flutter_rust_bridge_codegen` 2.13.0 installed):

```bash
export PATH="/home/matthias/flutter/bin:$PATH"
cd app
flutter_rust_bridge_codegen generate
```

Configuration lives in `app/flutter_rust_bridge.yaml` (`rust_input: crate::api`, `rust_root: ../crates/od-bridge`, `dart_output: lib/src/rust`, `web: true`).

## Building Across Targets

### Linux (Desktop)
```bash
cargo build -p od-bridge
export PATH="/home/matthias/flutter/bin:$PATH"
(cd app && flutter build linux)
```

### Android
On an ARM64 Linux host (with native aarch64 NDK r28c at `~/Android/Sdk/ndk/28.2.13676358`, `cmake.dir=/usr` in `app/android/local.properties`, and `ndkVersion = "28.2.13676358"` in `app/android/app/build.gradle.kts`):
```bash
rustup target add aarch64-linux-android
NDK_BIN="$HOME/Android/Sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/linux-x86_64/bin"
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK_BIN/aarch64-linux-android24-clang" \
CC_aarch64_linux_android="$NDK_BIN/aarch64-linux-android24-clang" \
AR_aarch64_linux_android="$NDK_BIN/llvm-ar" \
cargo build -p od-bridge --target aarch64-linux-android --release
mkdir -p app/android/app/src/main/jniLibs/arm64-v8a
cp target/aarch64-linux-android/release/libod_bridge.so app/android/app/src/main/jniLibs/arm64-v8a/libod_bridge.so

export JAVA_HOME="/usr/lib/jvm/java-21-openjdk-arm64"
export ANDROID_HOME="$HOME/Android/Sdk"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
export PATH="/home/matthias/flutter/bin:$PATH"
(cd app && flutter build apk --debug --target-platform android-arm64)
adb install -r app/build/app/outputs/flutter-apk/app-debug.apk
```
Or with `cargo-ndk` on x86_64 hosts:
```bash
cargo ndk -t arm64-v8a -t armeabi-v7a -o app/android/app/src/main/jniLibs build -p od-bridge --release
(cd app && flutter build apk --release)
```

### macOS
```bash
cargo build -p od-bridge --release
(cd app && flutter build macos --release)
```

### Windows
```powershell
cargo build -p od-bridge --release
cd app; flutter build windows --release
```

### Web (WASM)
```bash
export PATH="/home/matthias/flutter/bin:$PATH"
(cd app && flutter_rust_bridge_codegen build-web --rust-crate-dir ../crates/od-bridge)
(cd app && flutter build web --release)
```

### iOS (Unsigned)
```bash
cargo build -p od-bridge --target aarch64-apple-ios --release
(cd app && flutter build ios --no-codesign --release)
```

## Verification

```bash
cargo test -p od-bridge
cargo build -p od-bridge
export PATH="/home/matthias/flutter/bin:$PATH"
(cd app && flutter analyze && flutter test)
```
