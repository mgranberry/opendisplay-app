# OpenDisplay Studio (`app/`) architecture and boundaries

Follow the [Anti-Apotheosis covenant](../AGENTS.md#anti-apotheosis-covenant) and read [`crates/od-bridge/ARCHITECTURE.md`](../crates/od-bridge/ARCHITECTURE.md) before editing Flutter UI, controllers, or bridge adapters.

## 1. Thin UI shell over Rust (Rust-first SSOT lookup)

- Flutter owns **presentation, gestures, and platform lifecycle ONLY**.
- Before writing any image math (crop, rotate, saliency, dither, resize, color mapping), protocol/crypto/key parsing, battery SoC curve, or hardware-ID canonicalization in Dart or Kotlin, search `crates/od-{proto,imaging,photo,host,bridge}` with `rg` and expose the existing Rust owner via Flutter Rust Bridge (FRB) in [`crates/od-bridge/src/api.rs`](../crates/od-bridge/src/api.rs).
- Never re-implement Rust protocol, imaging, or cryptography logic in Dart or Kotlin.

## 2. Anti-Apotheosis & single owners

- Keep one authoritative owner per concern across `app/lib/src/`:
  - **Device registry & discovery observations**: [`DeviceRegistry`](lib/src/ble/device_registry.dart) (serialized CAS mutations & committed remembered targets) + [`DiscoveryObservationTable`](lib/src/ble/discovery_observation_table.dart) (ephemeral BLE/LAN observations & pure `resolveTargetFromSnapshot`) + [`BleDiscoveryScanner`](lib/src/ble/ble_discovery_scanner.dart) (scan subscription, Android 5/30s rate limit, mDNS multicast lock, & prefetch).
  - **Transport & lease runner**: [`TransportRunner`](lib/src/ble/transport_runner.dart) (single owner of BLE/LAN/Thread admission, route selection, & FFI lease lifecycle) + [`BleAttemptLink`](lib/src/ble/ble_attempt_link.dart) / [`BleCloseTracker`](lib/src/ble/ble_disconnect_recovery.dart) / [`LanTransportAdapter`](lib/src/ble/lan_transport_adapter.dart).
  - **Android auto-mirroring (`OD-161`)**: [`MirrorRuleStore`](lib/src/android/mirror_rules.dart) (FRB facade over Rust single-writer store) + [`MirrorDispatcher`](lib/src/android/mirror_dispatcher.dart) + [`mirror_source_renderer.dart`](lib/src/android/mirror_source_renderer.dart) + [`MirrorPolicyEditor`](lib/src/android/mirror_policy_editor.dart) + [`MirrorPreviewCache`](lib/src/android/mirror_preview_cache.dart) + [`MirrorLayoutEditor`](lib/src/android/mirror_layout_editor.dart) + [`ForegroundMirrorScheduler`](lib/src/android/foreground_mirror_scheduler.dart).
  - **Bridge facade**: [`StudioBridge`](lib/src/bridge/studio_bridge.dart) — single Dart entry point into `od-bridge` FRB bindings.
  - **Preview slots & companion state (`OD-161`)**: [`PreviewImageSlot`](lib/src/shell/preview_image_cache.dart) + [`PreparedStudioSendRequest`](lib/src/shell/preview_image_cache.dart) + [`CompanionAssociationController`](lib/src/widgets/companion_association_controller.dart).
  - **Shared UI badges & labels**: [`display_badges.dart`](lib/src/widgets/display_badges.dart) (re-exported by [`studio_primitives.dart`](lib/src/widgets/studio_primitives.dart)) — single shared owner for panel color-scheme labels, `Thread`/`Wi-Fi`/`LAN`/`BLE` transport badges, and locale-aware temperature/12h-24h clock formatters (do not duplicate badge or unit formatters across screens or cards).
  - **Riverpod SSOT providers (`flutter_riverpod`, pure Dart)**: [`studio_providers.dart`](lib/src/providers/studio_providers.dart) (`prefs_and_locale_provider.dart`, `transport_and_fleet_providers.dart`, `shell_and_mirror_providers.dart`) — reactive `ProviderScope` wiring over `StudioPrefsController`, `StudioUnitsFormatter`, `BleBridgeController`, `FleetController`, `ImageIntakeController`, `LastSentPreviewStore`, `dismissedReportJobIdsProvider`, and `StudioShellController` (zero codegen/reflection; 100% Web + Desktop + Mobile compatible).

## 3. Flutter / Dart craft, state modeling & cleanup

- **Zero protocol/transport/state-machine logic in widgets:** `Widget.build` methods render state and forward intents to a single-owner controller/notifier; never embed BLE/LAN retry loops, FFI orchestration, or multi-step persistence inside `State<T>` classes.
- **Small composable widgets & focused controllers:** Keep widget and controller files under ~400–500 LOC (never build 1,000+ LOC monoliths). Split large screens into cohesive sub-widgets (`StatelessWidget` leaves with explicit `final` inputs) and split multi-concern controllers along ownership boundaries rather than adding shadow controllers.
- **Explicit Dart 3 `sealed class` UI state over boolean flag soup:** Model mutually exclusive UI/async phases (`Idle | Loading | Ready(data) | Error(err)`) with `sealed class` + exhaustive `switch` expressions instead of parallel `bool` flags (`isLoading`, `isBusy`, `hasError`, `isEditing`, `isDirty`).
- **Flatten widget trees & control flow:** Extract nested builder/sheet subtrees into named `StatelessWidget`s (avoid 20+ space widget pyramids and 15+ `setState` calls in one file); use early returns in event handlers.
- **Lifecycle, async & FFI teardown fencing:** Cancel `StreamSubscription`s and `Timer`s in `dispose()`, fence every `await` continuation with `mounted` and a monotonic generation/request token so stale async completions never overwrite newer UI state, and keep native FFI engine-fencing owners registered until the last deferred lease teardown completes.

## 4. Production reachability from `app/lib/main.dart`

- Every new screen or user-facing feature must be mounted and reachable from [`StudioShellPage` in `app/lib/main.dart`](lib/main.dart#L107) (or from a screen already mounted in [`StudioShell`](lib/src/shell/studio_shell.dart)).
- Wire production flows to real `od-bridge` FFI, `TransportRunner`, and durable storage (SQLite vault / persisted stores) — never ship orphaned test-only widgets or `InMemory*`-only stores in production paths.

## 5. No local-only stubs for device-mutating actions

- Device-mutating operations — claiming, key rotation, unclaiming, and config writes — must execute the real transport operation first and fail closed when the device is unreachable or rejects the request.
- Never silently mutate local SQLite or in-memory fleet state without a confirmed on-device result.

## 6. Swarm sequencing & verification

- Sequence overlapping Flutter tasks rather than banning workers from `app/lib/main.dart` or `crates/od-bridge/src/api.rs`, so every feature lands wired into the real production entry point and FRB API.
- Before finishing any Flutter change, verify:
  1. Reachability from `app/lib/main.dart` (tested against the real production composition, not only isolated widgets).
  2. Zero Dart/Kotlin re-implementations of Rust logic in `crates/od-*`.
  3. `cd app && flutter analyze` (0 issues) and `cd app && flutter test` (all passing).
  4. When touching Android startup, channels, or storage, a real Android cold launch (`am force-stop` + `am start -W`) with empty `adb logcat -b crash -d`.
