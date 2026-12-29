# OpenDisplay Studio (`app/`) Architecture and Ownership Registry

**Single source of truth** — Flutter (`app/`) owns **presentation, gestures, and platform lifecycle ONLY**. All protocol state machines, dithering/saliency/crop imaging, cryptography/SEC2 key vaulting, canonical target leasing, and durable auto-mirror/SQLite persistence originate in Rust ([`crates/od-bridge/ARCHITECTURE.md`](../crates/od-bridge/ARCHITECTURE.md)).

App rules: [AGENTS.md](AGENTS.md) and [repository architecture rule](../AGENTS.md#architecture-and-ownership-registry).

## Architecture Diagram

```mermaid
flowchart TD
    Main["lib/main.dart (StudioShellPage)"] --> Shell["src/shell/studio_shell.dart & StudioShellController"]
    Shell --> Screens["src/screens/ (Studio, Fleet, Tags, Automate, Settings)"]
    Shell --> SendDisp["src/shell/studio_send_dispatcher.dart (StudioSendDispatcher)"]
    Shell --> PreviewCache["src/shell/preview_image_cache.dart & LastSentPreviewStore"]

    Screens --> Editor["src/editor/PhotoEditorController & PhotoEditorDrawer"]
    Screens --> SmartCrop["src/studio/SmartCropController & SmartCropStudioPanel"]
    Screens --> Fleet["src/fleet/FleetController & Claim/Vault Sheets"]
    Screens --> MirrorUI["src/android/ (MirrorPolicyEditor, MirrorLayoutEditor, ForegroundMirrorScheduler)"]
    Screens --> Playlist["src/gallery/PlaylistScheduler & PlaylistRuntime"]

    Editor --> Bridge["src/bridge/studio_bridge.dart (StudioBridge FRB Facade)"]
    SmartCrop --> Bridge
    Fleet --> Bridge
    PreviewCache --> Bridge

    Shell --> BleAdapter["src/ble/universal_ble_adapter.dart (BleBridgeController)"]
    BleAdapter --> Registry["src/ble/device_registry.dart (DeviceRegistry CAS)"]
    BleAdapter --> ObsTable["src/ble/discovery_observation_table.dart (DiscoveryObservationTable)"]
    BleAdapter --> Scanner["src/ble/ble_discovery_scanner.dart (BleDiscoveryScanner)"]
    BleAdapter --> Runner["src/ble/transport_runner.dart (TransportRunner)"]

    Runner --> BleLink["src/ble/ble_attempt_link.dart & BleCloseTracker"]
    Runner --> LanAdapter["src/ble/lan_transport_adapter.dart (LanTransportAdapter)"]
    Runner --> Bridge

    MirrorUI --> MirrorStore["src/android/mirror_rules.dart (MirrorRuleStore)"]
    MirrorUI --> MirrorDisp["src/android/mirror_dispatcher.dart (MirrorDispatcher)"]
    MirrorStore --> Bridge
    MirrorDisp --> Runner

    Bridge -->|"FRB v2 sync/async FFI"| OdBridge["crates/od-bridge (Rust Core, SQLite Vault, Leases, Imaging)"]
    BleLink -->|"Platform GATT I/O"| UniversalBle["universal_ble / Android GATT"]
    MirrorUI -->|"MethodChannel / EventChannel / JNI"| AndroidHost["Android Kotlin Host (NotificationListener, Widgets, PreviewSurface, IntentPush)"]
    Shell --> IntentPush["src/android/android_intent_push_bridge.dart (AndroidIntentPushBridge)"]
    IntentPush --> BleAdapter
    IntentPush --> Bridge
    IntentPush <-->|"MethodChannel intent_push"| AndroidHost
```

## Ownership Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Sole Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| App composition root & navigation shell | [lib/main.dart](lib/main.dart) (`StudioShellPage`), [src/shell/studio_shell.dart](lib/src/shell/studio_shell.dart) (`StudioShell`), [src/shell/studio_shell_controller.dart](lib/src/shell/studio_shell_controller.dart) (`StudioShellController`) | Selected tab, active device selection, shell route state | `StudioShellController` methods | Mounts all production screens (`StudioScreen`, `FleetScreen`, `TagsScreen`, `AutomateScreen`, `SettingsScreen`) and wires real `StudioBridge`, `BleBridgeController` (`UniversalBlePlatformDriver`), `FleetController`, and `MirrorRuleStore` |
| Single Dart FRB v2 facade | [src/bridge/studio_bridge.dart](lib/src/bridge/studio_bridge.dart) (`StudioBridge`, `ensureRustLibInitialized`) | FRB initialization future | `ensureRustLibInitialized` | Single Dart entry point into `src/rust/*.dart` (`od-bridge` FRB bindings); zero protocol/imaging/crypto re-implementation |
| Committed device registry & alias resolution | [src/ble/device_registry.dart](lib/src/ble/device_registry.dart) (`DeviceRegistry`), [src/ble/remembered_device_store.dart](lib/src/ble/remembered_device_store.dart) | Serialized CAS device table, canonical hardware keys, remembered targets | `DeviceRegistry` serialized command queue | Projects immutable snapshots to UI/fleet; merges BLE, LAN, and Thread route aliases onto one canonical physical identity |
| Ephemeral discovery observations & scanner | [src/ble/discovery_observation_table.dart](lib/src/ble/discovery_observation_table.dart) (`DiscoveryObservationTable`), [src/ble/ble_discovery_scanner.dart](lib/src/ble/ble_discovery_scanner.dart) (`BleDiscoveryScanner`) | Live BLE/mDNS observations, scan subscription, Android 5/30s scan rate-limit window, multicast lock | `BleDiscoveryScanner` | Pure `resolveTargetFromSnapshot` resolves best live route; feeds `DeviceRegistry` and `FleetController` |
| Transport admission, route selection & FFI lease runner | [src/ble/transport_runner.dart](lib/src/ble/transport_runner.dart) (`TransportRunner`), [src/ble/ble_attempt_link.dart](lib/src/ble/ble_attempt_link.dart) (`BleAttemptLink`), [src/ble/ble_disconnect_recovery.dart](lib/src/ble/ble_disconnect_recovery.dart) (`BleCloseTracker`), [src/ble/lan_transport_adapter.dart](lib/src/ble/lan_transport_adapter.dart) (`LanTransportAdapter`) | Per-target active attempt state, `ownerId`, `attemptId`, `connectionGeneration`, upload progress & report cache | `TransportRunner` lifecycle methods | Single owner of BLE/LAN/Thread admission and FFI lease lifecycle; delegates protocol & TCP I/O to `od-bridge` |
| Studio send orchestration & preview slot cache | [src/shell/studio_send_dispatcher.dart](lib/src/shell/studio_send_dispatcher.dart) (`StudioSendDispatcher`), [src/shell/preview_image_cache.dart](lib/src/shell/preview_image_cache.dart) (`PreviewImageSlot`, `PreparedStudioSendRequest`), [src/shell/last_sent_preview_store.dart](lib/src/shell/last_sent_preview_store.dart) | Decoded `ui.Image` slots, monotonic preview generation counters, prepared send payloads | `StudioSendDispatcher`, `PreviewImageSlot` | Releases GPU `ui.Image` buffers deterministically on replacement/dispose; syncs with `od-bridge` `preview_store` |
| Photo Editor & Smart Crop controllers | [src/editor/photo_editor_controller.dart](lib/src/editor/photo_editor_controller.dart) (`PhotoEditorController`), [src/editor/interactive_smart_crop_route.dart](lib/src/editor/interactive_smart_crop_route.dart) (`openInteractiveSmartCropRoute`), [src/editor/preview_surface_client.dart](lib/src/editor/preview_surface_client.dart), [src/studio/smart_crop_controller.dart](lib/src/studio/smart_crop_controller.dart) (`SmartCropController`) | Active photo bytes, tone/dither/crop parameters, monotonic render generation, Android `SurfaceTexture` id | `PhotoEditorController`, `SmartCropController` | Delegates all tone, dither, saliency, and crop math to `od-bridge`; suppresses stale preview frames via generation tokens |
| Fleet vault, SEC2 claiming & telemetry UI state | [src/fleet/fleet_controller.dart](lib/src/fleet/fleet_controller.dart) (`FleetController`), [src/fleet/fleet_bridge.dart](lib/src/fleet/fleet_bridge.dart), [src/fleet/claim_tag_sheet_controller.dart](lib/src/fleet/claim_tag_sheet_controller.dart) (`ClaimTagSheetController`), [src/fleet/device_vault_detail_controller.dart](lib/src/fleet/device_vault_detail_controller.dart) (`DeviceVaultDetailController`) | Redacted vault summaries, active claim flow phase, telemetry snapshots, per-sheet sealed action state | `FleetController`, `ClaimTagSheetController`, `DeviceVaultDetailController` | Never holds raw secret keys in Dart state (clears import `TextEditingController` immediately and on dispose); device-mutating ops fail closed without on-device confirmation |
| Android auto-mirroring (`OD-161`) | [src/android/mirror_rules.dart](lib/src/android/mirror_rules.dart) (`MirrorRuleStore`), [src/android/mirror_dispatcher.dart](lib/src/android/mirror_dispatcher.dart) (`MirrorDispatcher`), [src/android/mirror_policy_editor.dart](lib/src/android/mirror_policy_editor.dart), [src/android/mirror_layout_editor.dart](lib/src/android/mirror_layout_editor.dart), [src/android/foreground_mirror_scheduler.dart](lib/src/android/foreground_mirror_scheduler.dart) | Committed mirror rule snapshots, preview cache, layout editor draft, foreground wake timer | `MirrorRuleStore` (FRB facade over Rust single-writer store), `MirrorDispatcher` | Coordinates Android notification/widget capture and dispatches frames through `TransportRunner` |
| Android Intent & Tasker/Locale push (`OD-59`) | [src/android/android_intent_push_bridge.dart](lib/src/android/android_intent_push_bridge.dart) (`AndroidIntentPushBridge`, `parseAndroidPushPayload`, `runHeadlessAndroidIntentPush`), native [IntentPushAuthStore.kt](android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/IntentPushAuthStore.kt), [IntentPushReceiver.kt](android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/IntentPushReceiver.kt), [IntentPushBackgroundService.kt](android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/IntentPushBackgroundService.kt), [IntentPushQueue.kt](android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/IntentPushQueue.kt), [TaskerPluginEditActivity.kt](android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/TaskerPluginEditActivity.kt) | Opt-in `SharedPreferences` global token + per-rule `(actionType, deviceId)` scoped tokens (disabled by default; `TaskerPluginEditActivity` displays caller package, defaults unchecked, and never discloses the global token), `IntakeAdmissionGate` + bounded overflow executor shared with `MainActivity.submitDirectIntent`, typed `ClaimResult` timeout gating, serialized channel dispatch queue, bounded FIFO `IntentPushQueue` (max 4 items / `<= 24 MiB` aggregate budget with pre-read reservation), non-null channel ownership & two-phase timeout cancellation (`cancelAndShutdown` -> `ble.close()` -> `finishHeadlessRun`) | `IntentPushAuthStore`, `AndroidIntentPushBridge`, `IntentPushQueue` | Enforces constant-time `push_token` auth before untrusted Parcelables (with safe `< API 33` casts + top-level worker exception guard), explicit `device_id`, non-self authority + `FLAG_GRANT_READ_URI_PERMISSION` (`data`/`ClipData`) URI checks, `<= 5 s` content-provider read timeout releasing intake permits once on timeout/completion, and `<= 16 MiB` image / `<= 256 KiB` ODL caps before waking Flutter |
| Home Assistant live connection & ODL composer (`FE-3`) | [src/ha/ha_dashboard_controller.dart](lib/src/ha/ha_dashboard_controller.dart) (`HaDashboardController`), [src/ha/ha_connection_config.dart](lib/src/ha/ha_connection_config.dart) (`canonicalHaOrigin`, `resolveHaTokenForTargetUrl`, `StudioHaConnectionStore.updateDefaultDeviceIdIfCredentialMatches`), [src/ha/ha_connection_sheet.dart](lib/src/ha/ha_connection_sheet.dart) (`HaConnectionDialog`) | Origin-bound `HaConnectionConfig`, monotonic `_connectionEpoch`, serialized `_storeOpQueue`, live entities & preview image | `HaDashboardController`, `StudioHaConnectionStore` | Binds saved LLAT reuse strictly to canonical origin (`scheme://host:port`), fences every async completion & store write against `_connectionEpoch`, and performs atomic credential-matching checks on metadata updates (`updateStringAtomic`) so another tab's `setSelectedDeviceId` never resurrects a forgotten/rotated credential |
| Playlist scheduling, Web IndexedDB & gallery assets | [src/gallery/playlist_scheduler.dart](lib/src/gallery/playlist_scheduler.dart) (`PlaylistScheduler`), [src/gallery/playlist_runtime.dart](lib/src/gallery/playlist_runtime.dart), [src/gallery/file_gallery_asset_store.dart](lib/src/gallery/file_gallery_asset_store.dart), [src/gallery/web_indexed_db_stores.dart](lib/src/gallery/web_indexed_db_stores.dart) (`IndexedDbGalleryAssetStore`, `IndexedDbPlaylistStateStore`), [src/platform/web_indexed_db_web.dart](lib/src/platform/web_indexed_db_web.dart) | Playlist schedules, tick timers, local gallery asset index, revision-tracked IndexedDB manifest & snapshot with `deletedPlaylistRevisions` tombstones | `PlaylistScheduler`, `IndexedDbGalleryAssetStore`, `IndexedDbPlaylistStateStore` | Schedules periodic photo sends through `TransportRunner`; Web persistence uses single-transaction `readwrite` `updateStringAtomic` with revision-checked merging, deletion tombstones, and immediate `onMergedSnapshot` scheduler reload (`StudioPlaylistHost`) so concurrent tabs never drop additions or resurrect remote deletions |
| Desktop quick-input & clipboard (`OD-44`) | [src/intake/desktop_quick_input_io.dart](lib/src/intake/desktop_quick_input_io.dart) (`runBoundedClipboardProcess`, `readOsClipboardImageBytes`) | Coalesced in-flight clipboard read future | `readOsClipboardImageBytes` | Reads OS clipboard images via `Process.start` with streaming stdout byte caps (`<= 16 MiB`) and explicit `SIGKILL` + reaping on timeout or overflow |
| Shared UI primitives & badges | [src/widgets/display_badges.dart](lib/src/widgets/display_badges.dart), [src/widgets/studio_primitives.dart](lib/src/widgets/studio_primitives.dart), [src/widgets/transfer_status_panel.dart](lib/src/widgets/transfer_status_panel.dart) | Stateless presentation | None (stateless helpers) | Single shared owner for panel color-scheme labels, `Thread`/`Wi-Fi`/`LAN`/`BLE` transport badges, and transfer status cards |

## Stateful Lifecycles & FFI Boundaries

### 1. FFI Boundary & Deferred FFI Teardown Fencing (`TransportRunner` <-> `od-bridge`)

- **Owner registration:** Each Flutter engine instance allocates a process-unique `ownerId` from Rust (`ble_allocate_owner_id`) and registers it with the native Android engine teardown hook (`nativeRetireOwnerLeases`).
- **Lease acquisition & generation fencing:** Before any BLE GATT connect or LAN/Thread TCP session, `TransportRunner` acquires a canonical target lease (`transport_try_acquire_target_lease`) stamped with `(ownerId, attemptId, connectionGeneration)`.
- **Retiring & deferred teardown:** On cancel, error, or disconnect, `TransportRunner` marks the lease retiring (`transport_mark_lease_retiring`) so no competing route or headless engine can steal the target while GATT teardown is still in flight. Native engine-fencing owners MUST remain registered until the last deferred FFI lease teardown completes (`transport_release_target_lease` or `transport_retire_owner_leases`).
- **Timeout budget SSOT:** Dart GATT timeouts are strictly bounded below Rust `Coordinator` timers (`BLE_TIMEOUT_BUDGET` in `crates/od-bridge/src/ble.rs`).

### 2. Async UI Generation Fencing & Sealed Action States

- **Preview rendering (`PhotoEditorController`, `SmartCropController`, `PreviewImageSlot`):** Every render request increments a monotonic generation token; late FFI completions with an older token are discarded and their `ui.Image` handles disposed.
- **Fleet sheets (`ClaimTagSheetController`, `DeviceVaultDetailController`):** Mutually exclusive async phases are modeled with Dart 3 `sealed class` states and fenced with a monotonic `_opGeneration` counter + `mounted` / `_disposed` checks so stale async completions never overwrite newer UI state or mutate after sheet dismissal.

### 3. Device-Mutating Operations (Fail-Closed)

- Claiming (`FW 3.0 SEC2`), key rotation, unclaiming, and config writes execute the real transport operation through `od-bridge` first and fail closed when the device is unreachable or rejects the request. Local SQLite/in-memory fleet state is never silently mutated without a confirmed on-device result (`forgetLocalKey` is explicitly labeled local-only).

## Invariants & Honest Gaps

| Invariant | Enforcement | Evidence | Honest Gaps / Notes |
| --- | --- | --- | --- |
| Zero protocol, imaging, or crypto re-implementation in Dart | `StudioBridge` FRB facade + `app/AGENTS.md` rule | `flutter analyze`, `app/test/` suite, `crates/od-bridge` tests | Visual layout geometry (`SmartCropRect` UI projection) stays in Dart for 60fps gestures while final crop/dither executes in Rust |
| Production reachability from `app/lib/main.dart` | `StudioShellPage` mounts all production tabs & sheets | Widget tests exercising `StudioShellPage` / `StudioShell` | Android-specific `NotificationListenerService` and `SurfaceTexture` JNI paths require on-device Android verification (`am force-stop` + `am start -W` + `adb logcat -b crash -d`) |
| Stale async completion & FFI teardown fencing | Monotonic generation tokens, `mounted` checks, `TransportRunner` retiring lease state, `nativeRetireOwnerLeases` | `app/test/` transport/fleet/editor tests + `crates/od-bridge` `loom` lease tests | Timing-sensitive Flutter widget tests may occasionally need isolated re-runs under heavy host load |
| Secret key isolation in Fleet UI | Redacted DTOs from `od-bridge`; immediate `TextEditingController.clear()` on key import | `app/test/od50_fleet_claiming_test.dart` | Clipboard export (`Copy Key (HA)`) intentionally copies key hex to OS clipboard on explicit user tap |
