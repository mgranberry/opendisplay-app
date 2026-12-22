# `od-bridge` Architecture and Ownership Registry

**Single source of truth** — The [mirror store](src/mirror_store.rs) serializes durable commits. The [host core](../od-host/src/mirror_core.rs) owns transition policy. Published snapshots and wake plans derive from committed state and carry no independent write authority.

Crate rules: [AGENTS.md](AGENTS.md) and [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

`od-bridge` is the thin `flutter_rust_bridge` v2 (`cdylib` / `staticlib` / `rlib`) FFI and WASM facade for OpenDisplay Studio over `od-host`, `od-photo`, `od-imaging`, and `od-proto`. Protocol state machines, dithering, canonical target leasing, and durable auto-mirror state remain in Rust; Flutter/Android executes platform GATT I/O and UI rendering.

## Architecture Diagram

```mermaid
flowchart TD
    Flutter["Flutter UI & Android Headless Engines (Dart / Kotlin JNI)"] -->|"FRB v2 sync/async calls"| Api["src/api.rs (FRB Facade + Job Cancellation + BleLink)"]
    Flutter -->|"Android JNI engine teardown"| Ble["src/ble.rs (BleScanTracker, BleLinkHandle, Timeout Budget)"]

    Api -->|"dither preview"| Photo["od-photo & od-imaging"]
    Api -->|"BLE scan, pre-dither, BleLink"| Ble
    Api -->|"mDNS, TCP/UDP probe & upload"| Lan["src/lan.rs (LAN / Thread UDP Bridge)"]
    Api -->|"target lease & retirement"| Lease["src/lease.rs (Process-Wide TargetLeaseRegistry)"]
    Api -->|"mirror init / snapshot / mutate"| Store["src/mirror_store.rs (Single-Writer Mirror Store)"]
    Api -->|"LAN progress stream"| Progress["src/progress.rs (Job Progress Hub)"]

    Ble -->|"probe commit & upload preparation"| Prepare["src/prepare.rs (Converged Probe & Upload Preparation Policy)"]
    Lan -->|"probe commit & upload preparation"| Prepare
    Prepare -->|"lookup, begin_preparation, publish_if_current, invalidate"| Cache["src/cache.rs (PhysicalTargetId, PreparationTicket, DeviceCache)"]
    Cache -->|"compatibility & bounded-eviction policy"| CachePolicy["src/cache_policy.rs (CompatibilityKey, PreparedPolicyTable)"]
    Ble -->|"reboot invalidation & upload outcome"| Cache
    Lan -->|"baseline invalidation & upload outcome"| Cache
    Ble -->|"register disconnect hook"| Lease
    Lan -->|"acquire ScopedTargetLease"| Lease
    Lan -->|"emit progress"| Progress

    Ble -->|"Coordinator, Display, BleAdapterSession, VaultAuthenticator/VaultAuthTransport"| Host["od-host (Coordinator, Update, Auth, Vault, BLE/LAN, TargetLeaseTable, MirrorState)"]
    Lan -->|"Coordinator, Display, TcpTransport, UdpTransport, VaultAuthenticator/VaultAuthTransport"| Host
    Lease -->|"delegates slot transitions"| Host
    Store -->|"delegates state transitions"| Host
    Cache -->|"SQLite device/key/config vault + legacy JSON"| DiskCache["device_vault.sqlite3 + tag_config_cache_v1.json"]
    Store -->|"atomic tmp + sync_all + rename"| DiskMirror["mirror_state_v1.json"]
```

## Ownership Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / Effects |
| --- | --- | --- | --- | --- |
| FRB v2 public API, job IDs, and cancellation registry | [src/api.rs](src/api.rs) (`next_job_counter`, `cancel_state`, `JobGuard`, `BleLink`, `render_preview_*`, `run_scripted_upload*`) | `AtomicU64` job counter; process-wide `Mutex<(HashMap<u64, Arc<AtomicBool>>, HashSet<u64>)>` for active & early cancellations | `allocate_job_id`, `cancel_upload`, `release_job_id`, `JobGuard::register`/`Drop` | All Flutter/Dart entrypoints; stateless preview rendering delegates to `od-photo`; `JobGuard` RAII-cleans entries on drop |
| Process-wide canonical target exclusivity & owner retirement | [src/lease.rs](src/lease.rs) (`target_lease_registry`, `ble_allocate_owner_id`, `transport_*`, `ScopedTargetLease`, `check_or_acquire_route_lease`, `register_disconnect_hook`) | `Mutex<TargetLeaseRegistry>` wrapping `od_host::target_lease::TargetLeaseTable` + `HashMap<(owner_id, job_id), DisconnectHook>` | FRB `transport_*` calls, `ScopedTargetLease`, `BleLinkHandle::bind_owner_job`, Android JNI teardown | Enforces one active operation per canonical target across BLE, LAN, and competing Flutter engines; invokes `cancel_upload` and disconnect hooks strictly outside the mutex |
| BLE scan registry, per-connection `BleLinkHandle`, timeout budget SSOT, Android JNI teardown | [src/ble.rs](src/ble.rs) (`scan_registry`, `BleLinkHandle`, `BleLinkInner`, `BLE_TIMEOUT_BUDGET`, `ble_prepare_upload_frame`, `Java_..._nativeRetireOwnerLeases`) | `Mutex<ScanRegistry>` (`BleScanTracker` + active flag); per-link `Arc<Mutex<BleLinkInner>>` (`BleAdapterSession`, pending write tokens, `CoordinatorEvent` queue, TX/progress sinks, `TransportMetrics`) | Dart BLE callbacks (`on_write_complete`, `on_notification`, `on_disconnected`), `probe`, `run_upload`, JNI teardown | Isolated per-connection BLE sessions (no process-global BLE session lock); `BLE_TIMEOUT_BUDGET` is compile-time-asserted SSOT shared with Dart GATT drivers; delegates probe commit and upload preparation to [src/prepare.rs](src/prepare.rs) |
| Pure prepared-frame compatibility & bounded-eviction policy kernel | [src/cache_policy.rs](src/cache_policy.rs) (`CompatibilityKey`, `LayoutKey`, `ImageSettingsKey`, `PreparedPolicyTable`, `PublishOutcome`) | Fixed-capacity `[Option<PreparedSlot>; CAP]` + monotonic `next_seq` | Exclusively invoked by [src/cache.rs](src/cache.rs) | `core`-only SSOT for compatibility matching (geometry, scheme, drive mode, config revision, palette digest, gray4 code map, layout, image settings — excluding route alias/budget), pre-eviction revision gating, deterministic oldest-entry eviction, and target-scoped invalidation |
| Cross-session tag metadata, palette, pre-dithered frame, partial baseline cache & bridge SQLite vault (`OD-33` / `OD-170`) | [src/cache.rs](src/cache.rs) (`PhysicalTargetId`, `RouteAlias`, `PreparationTicket`, `RouteBudget`, `SendRequest`, `PreparedFrameCache`, `DeviceCache`, `device_cache`, `init_tag_cache_from_store_path`, `active_bridge_vault`, `build_bridge_authenticator`, `should_invalidate_cache_for_upload_error`) | Private `Mutex<DeviceCache>` maps (`known_panels`, `known_palettes`, `known_configs`, `known_snapshots`, `known_baselines`, `prepared_frames: PreparedPolicyTable<..., 8>`, `device_generations`, `cache_file_path`, `vault: Option<SharedDeviceVault>`) | Narrow API only: `commit_probe_result`, `begin_preparation` -> `publish_if_current` (move-only ticket), `cache_resolved_palette`, `invalidate_for_reboot`, `invalidate_baseline`, `invalidate_prepared_job`, `record_upload_outcome` | Shared read-mostly cache across BLE, LAN, and proxy routes keyed by canonical `PhysicalTargetId`; persists validated config caches to `device_vault.sqlite3` (and best-effort `tag_config_cache_v1.json`), backs `VaultAuthenticator` in `ble.rs`/`lan.rs`, and invalidates on reboot or `SizeMismatch`/`CompressionUnsupported` NACK |
| Converged transport-independent probe assembly & upload preparation | [src/prepare.rs](src/prepare.rs) (`assemble_and_cache_probe_result`, `cache_session_probe_result`, `pre_prepare_upload_frame`, `prepare_upload_request`, `prepare_upload_request_async`, `PreparedUploadRequest`, `plan_bridge_upload`) | Stateless policy (produces immutable `PreparedUploadRequest`) | None (reads/commits via [src/cache.rs](src/cache.rs) narrow API) | Single owner of probe-result assembly, pre-connect preparation, compatibility-checked prepared-frame reuse across transport switches, Gray4 remapping, and mono partial-vs-full baseline planning; live route budget is bound at send time via `SendRequest::bind_route` |
| Native LAN mDNS discovery & TCP/UDP probe/upload bridge | [src/lan.rs](src/lan.rs) (`lan_discover_tags`, `lan_probe_tag`, `lan_run_upload_session`, `LanTransport`, `effective_lan_max_payload`) | Per-call `ConnectedLanSession` (`Coordinator`, `TcpTransport` or `UdpTransport`, `SystemAsyncClock`) + `connected_observed` gate | Single-call execution; acquires `ScopedTargetLease` via `src/lease.rs` | Runs native sockets in Rust with cancellable background TCP connect and honest `connecting` progress until `Connected` (`OD-183`); exports `net=` `link_class` on `LanDiscoveredTag`; caps Thread ULA/`od-*` TCP to `1024 B` and UDP to `244 B`; delegates probe commit and upload preparation to [src/prepare.rs](src/prepare.rs) and binds live `RouteBudget` at send time |
| Shared progress phase mapping & `job_id` progress sink hub | [src/progress.rs](src/progress.rs) (`job_progress_sinks`, `JobProgressGuard`, `upload_progress_phase`) | `Mutex<HashMap<u64, ProgressSinkFn>>` | `open_job_progress_stream` inserts; `JobProgressGuard::drop` removes | Shared `(sent, acked, total) -> (stage, fraction)` mapping (`0.25..=0.92`) used by BLE and LAN; `JobProgressGuard` prevents leaked sinks |
| Single-writer durable mirror state store | [src/mirror_store.rs](src/mirror_store.rs) (`store_registry`, `mirror_store_init`, `mirror_store_snapshot`, `mirror_store_mutate`, `MirrorOp`) | Per-`PathBuf` `Arc<Mutex<StoreSlot>>` (`committed: Option<MirrorState>`, `load_error: Option<String>`) | Serialized per-path mutex; delegates transitions to `od_host::mirror_core::MirrorState` | Atomic disk commit (`.tmp` -> `sync_all` -> `rename`) before publishing committed memory; fails closed on corrupt/future schema without overwriting disk |
| Generated FFI glue | [src/frb_generated.rs](src/frb_generated.rs) | FRB v2 codecs & runtime plumbing | Generated by `flutter_rust_bridge_codegen` | Wires Dart/WASM bindings to `src/api.rs`; contains no domain state |

### Intentional Transport Path Differences

- **BLE (`src/ble.rs`)**: Platform-callback driven (`open_tx_stream` emits `BleTxCommand` to Dart; Dart returns `on_write_complete` / `on_notification` / `on_disconnected`). Each `BleLink` owns its own `progress_sink` and `tx_sink`.
- **LAN / Thread UDP (`src/lan.rs`)**: Native socket driven inside Rust (`od_host::lan::{TcpTransport, UdpTransport}`), driven synchronously via `block_on_cancellable` / `block_on_pair` with cancellation checks, streaming progress through `src/progress.rs::job_progress_sinks`.

## Stateful Lifecycles

### `TargetLeaseRegistry` (`src/lease.rs`)

| State | Legal Transitions | Cancellation / Stale / Forced Teardown |
| --- | --- | --- |
| Vacant | `transport_try_acquire_target_lease` -> Active (`retiring = false`, monotonic `connection_generation`); or `check_or_acquire_route_lease` -> Scoped Active (`owner_id = 0`) | Distinct canonical targets never contend |
| Active (`retiring = false`) | `transport_mark_lease_retiring` (matching `owner_id`, `attempt_id`, `connection_generation`) -> Retiring; `transport_release_target_lease` -> Vacant; `check_or_acquire_route_lease` with same non-zero `job_id` -> re-entrant pass | Competing acquires return `acquired: false` with holder metadata; mismatched `(owner, attempt, gen)` release/retire is rejected |
| Retiring (`retiring = true`) | `transport_release_target_lease` (exact match) -> Vacant | Still blocks competing acquires and re-entrant route checks until disconnect/cleanup completes |
| Forced Owner Retirement | `transport_retire_owner_leases(owner_id)` (or Android JNI teardown) removes all leases and hooks for `owner_id` | Releases lock first, then calls `cancel_upload(job_id)` and invokes each `DisconnectHook("owner_engine_destroyed")` |

### `MirrorStore` (`src/mirror_store.rs`)

| State | Transition | Failure / Restart / Recovery |
| --- | --- | --- |
| Unloaded (`committed = None, load_error = None`) | `mirror_store_init` loads file (or imports legacy JSON once if absent), upgrades/repairs if needed, commits atomically -> Committed | Corrupt or unsupported future `schemaVersion` sets `load_error` and fails closed without modifying disk; write failure before initial commit leaves disk clean for retry |
| Committed (`committed = Some(MirrorState)`) | `mirror_store_mutate` clones `committed` -> applies `MirrorOp` -> if `state_generation` changed, writes `.tmp` + `sync_all` + `rename` -> publishes new `committed` | Disk write/rename failure returns `Err` and leaves prior `committed` memory intact; `ValidateClaim` and `Deferred` return without disk writes |

### `DeviceCache` & `PreparedUploadRequest` Lifecycle (`src/cache_policy.rs`, `src/cache.rs`, `src/prepare.rs`)

- **Physical identity vs. route alias**: `PhysicalTargetId::canonicalize(&RouteAlias)` strips `ble:` / `lan:` / `proxy:` prefixes and normalizes case so switching BLE <-> LAN <-> proxy preserves physical identity and compatible prepared frames while live `RouteBudget` is resolved at send time via `SendRequest::bind_route`.
- **Conditional publication**: `begin_preparation` mints a move-only `PreparationTicket` stamped with the target's `config_revision`. Off-lock dithering produces an `IndexedFrame`, and `publish_if_current(ticket, ...)` checks `ticket.config_revision == current_revision` strictly *before* capacity/eviction, so stale preparations never overwrite newer entries or evict unrelated valid entries.
- **Invalidation**: Advertising V1 MSD with `reboot_flag == true` calls `invalidate_for_reboot(&target)`, bumping `config_revision` and dropping `prepared_frames`, `known_baselines`, `known_snapshots`, `known_panels`, `known_configs`, and `known_palettes` for that target only (persisting the removal). Committing a probe snapshot whose `panel`, `gray4_code_map`, `calibrations`, or `drive_capabilities` changed also bumps `config_revision` and drops incompatible prepared frames while preserving physical identity.

## Invariants and Evidence

| Invariant | Enforcement | Evidence | Gaps / Notes |
| --- | --- | --- | --- |
| Every Dart GATT timeout expires strictly before its enclosing Rust `Coordinator` timer | Compile-time `const _: ()` assertions on `BLE_TIMEOUT_BUDGET` ([src/ble.rs](src/ble.rs#L106-L115)) | Compiler-enforced | None |
| One active operation per canonical target across BLE/LAN and competing engines; retiring holds reservation | Delegated to `od_host::target_lease::TargetLeaseTable` -> `od_host::mirror_kernel::lease_*`; `TargetLeaseRegistry` wraps `Mutex` + monotonic `AtomicU64` generation counter; disconnect hooks run outside mutex | Kani proof `proof_target_lease_mutual_exclusion_retiring_and_reentrancy` in [../od-host/src/mirror_kernel.rs](../od-host/src/mirror_kernel.rs#L676-L762); `loom` concurrency suite (`RUSTFLAGS="--cfg loom" cargo test -p od-bridge --lib lease::loom_tests`) covering concurrent acquire, retire/re-acquire generation bumps, and `ScopedTargetLease` cancellation drop | `od-bridge` itself cannot run Kani (links `flutter_rust_bridge` / `backtrace`); JNI integration relies on host & Android on-device verification |
| Pre-dithered frame compatibility, stale-publish rejection, bounded eviction, transport-switch preservation, and reboot/config invalidation (`OD-170`) | Private `DeviceCache` & `PreparedFrameCache` fields, distinct `RouteAlias` vs `PhysicalTargetId`, move-only `PreparationTicket`, `SendRequest::bind_route` requiring live `RouteBudget`, `PreparedPolicyTable::publish_if_current` pre-eviction revision gate ([src/cache_policy.rs](src/cache_policy.rs), [src/cache.rs](src/cache.rs), [src/prepare.rs](src/prepare.rs)) | 3 `compile_fail` + 1 compiling twin doctests in [src/cache.rs](src/cache.rs); 5 standalone Kani proofs (`kani --tests crates/od-bridge/src/cache_policy.rs -j10 --output-format terse`: `0.16 s`–`5.07 s` each, 16/16 covers satisfied); production traces in [src/prepare.rs](src/prepare.rs) (`od170_ble_to_lan_transport_switch_preserves_prepared_frame_and_matches_fresh_probe`, `od170_two_aliases_share_one_physical_lease_and_distinct_tags_run_concurrently`, `od170_concurrent_prepare_vs_invalidation_prevents_stale_publish_and_bounds_eviction`, `od170_palette_gray4_mapping_and_expired_baseline_invalidation_traces`, `od170_mock_proxy_route_and_scheduled_image_source_without_mirror_import`) + existing BLE/LAN tests | `persist_snapshots_best_effort` intentionally ignores disk errors (cache is reconstructible via probe); Kani runs on standalone `src/cache_policy.rs` because `od-bridge` links `flutter_rust_bridge` / `backtrace` |
| LAN fast-path preserves cached config, falls back cleanly on missing/stale partial baseline, and reuses probed session | `lan_run_upload_session` & `plan_bridge_upload` ([src/lan.rs](src/lan.rs)) | `lan_fast_path_preserves_cached_known_config` and `lan_probe_then_upload_reuses_session_over_loopback` in [src/lan.rs](src/lan.rs#L1050-L1173) | `block_on_cancellable` / `block_on_pair` poll with `Waker::noop()` and 2 ms `thread::sleep` |
| Single-writer mirror store: once-only legacy import, fail-closed future schema, atomic commit rollback on write error, `wakePlan` before `state` | Per-path mutex + `write_document_atomic` + clone-then-publish ([src/mirror_store.rs](src/mirror_store.rs)) | Unit tests in [src/mirror_store.rs](src/mirror_store.rs#L454-L800) (`simultaneous_startup_imports_legacy_once_and_restart_never_resurrects`, `unsupported_future_schema_fails_closed_without_overwriting_disk`, `write_failure_preserves_previous_committed_memory_snapshot`, `concurrent_disable_vs_checkpoint_and_wake_plan_header_order`, `deferred_claim_returns_typed_deadline_and_persists_across_restart`) | Filesystem mirror store is unsupported on `wasm32` (returns explicit error) |
| Preview generation tagging, color DBS vs. mono contrast settings, and scripted upload cancellation | `resolve_render_settings`, `JobGuard` ([src/api.rs](src/api.rs)) | `discovery_preview_scripted_upload_cancel_and_resend` and `resolve_render_settings_uses_dbs_for_color_and_contrast_for_mono` in [src/api.rs](src/api.rs#L835-L953) | None |
