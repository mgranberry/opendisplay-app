# OpenDisplay Studio (`app/`) architecture and boundaries

Follow the [Anti-Apotheosis covenant](../AGENTS.md#anti-apotheosis-covenant) and read [`crates/od-bridge/ARCHITECTURE.md`](../crates/od-bridge/ARCHITECTURE.md) before editing Flutter UI, controllers, or bridge adapters.

## 1. Thin UI shell over Rust (Rust-first SSOT lookup)

- Flutter owns **presentation, gestures, and platform lifecycle ONLY**.
- Before writing any image math (crop, rotate, saliency, dither, resize, color mapping), protocol/crypto/key parsing, battery SoC curve, or hardware-ID canonicalization in Dart or Kotlin, search `crates/od-{proto,imaging,photo,host,bridge}` with `rg` and expose the existing Rust owner via Flutter Rust Bridge (FRB) in [`crates/od-bridge/src/api.rs`](../crates/od-bridge/src/api.rs).
- Never re-implement Rust protocol, imaging, or cryptography logic in Dart or Kotlin.

## 2. Anti-Apotheosis & single owners

- Keep one authoritative owner per concern across `app/lib/src/`:
  - **Device registry**: [`DeviceRegistry`](lib/src/ble/device_registry.dart) — single source of truth for discovered, remembered, and active display targets.
  - **Transport & lease runner**: [`TransportRunner`](lib/src/ble/transport_runner.dart) — single owner of BLE/LAN/Thread transport execution and FFI lease lifecycle.
  - **Bridge facade**: [`StudioBridge`](lib/src/bridge/studio_bridge.dart) — single Dart entry point into `od-bridge` FRB bindings.
  - **Shared UI badges & labels**: [`studio_primitives.dart`](lib/src/widgets/studio_primitives.dart) — single shared owner for panel color-scheme labels and `Thread`/`Wi-Fi`/`LAN`/`BLE` transport badges (do not duplicate badge or color-scheme formatters across screens or cards).
- Keep widget and controller files small and single-responsibility. Never build 1,000+ LOC monoliths or parallel shadow controllers that duplicate state or policy already owned by a controller or `od-bridge`.

## 3. Production reachability from `app/lib/main.dart`

- Every new screen or user-facing feature must be mounted and reachable from [`app/lib/main.dart`](lib/main.dart) (or from a screen already mounted in [`StudioShellPage`](lib/src/shell/studio_shell.dart)).
- Wire production flows to real `od-bridge` FFI, `TransportRunner`, and durable storage (SQLite vault / persisted stores) — never ship orphaned test-only widgets or `InMemory*`-only stores in production paths.

## 4. No local-only stubs for device-mutating actions

- Device-mutating operations — claiming, key rotation, unclaiming, and config writes — must execute the real transport operation first and fail closed when the device is unreachable or rejects the request.
- Never silently mutate local SQLite or in-memory fleet state without a confirmed on-device result.

## 5. Swarm sequencing & verification

- Sequence overlapping Flutter tasks rather than banning workers from `app/lib/main.dart` or `crates/od-bridge/src/api.rs`, so every feature lands wired into the real production entry point and FRB API.
- Before finishing any Flutter change, verify:
  1. Reachability from `app/lib/main.dart` (tested against the real production composition, not only isolated widgets).
  2. Zero Dart/Kotlin re-implementations of Rust logic in `crates/od-*`.
  3. `cd app && flutter analyze` (0 issues) and `cd app && flutter test` (all passing).
  4. When touching Android startup, channels, or storage, a real Android cold launch (`am force-stop` + `am start -W`) with empty `adb logcat -b crash -d`.
