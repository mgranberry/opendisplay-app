# `od-device` Architecture & Ownership Registry

**Single source of truth** — [Receiver state](../od-proto/ARCHITECTURE.md) drives transfer progress. The device owns sink effects and completion. BLE and IP must preserve that distinction, including on cancellation.

Shared, allocation-free `#![no_std]` device application core for OpenDisplay embedded targets (`nRF52`, `ESP32-C3`, `ESP32-C6`, host tests). Owns single-writer display upload arbitration (`SharedDevice`/`DeviceCore`), RAII cross-transport resource leases, unified BLE/IP control and security (v1 + SEC2) state machines, atomic 3-sector NOR config persistence with boot-loop recovery, Unified OTA reception, Flex-bytecode & SSD1677 async EPD drivers, boot-screen rendering, and power/telemetry/wake scheduling.

Follows the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Depends on [`od-proto`](../od-proto/ARCHITECTURE.md), `od-crypto-rust`, and `od-ota`. Consumed by [`od-device-ble`](../od-device-ble/ARCHITECTURE.md), [`od-device-net`](../od-device-net/ARCHITECTURE.md), and board firmware crates.

## Ownership & Responsibility Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Upload protocol state, inflater & generation-fenced connection ownership | [`src/lib.rs`](src/lib.rs) (`SharedDevice`, `DeviceCore`, `DisplayConfiguration`, `DisplayProfile`, `DeviceReply`, `DisplaySink`, `LoggingSink`) | `DirectReceiver`, `PipeReceiver`, optional `pipe_reorder` (`pipe-sr`), `active_protocol`, `temperature_c`, `inflater`, connection generation table, active upload `owner` | Transport loops via `SharedDevice` (`dispatch_upload_start_with_sink`, `on_request_with_display_sink`, `complete_refresh`, `abort_upload`, `disconnect`) | `od-device-ble`, `od-device-net`, board apps; enforces single active upload owner and shared inflater exclusivity |
| Cross-transport RAII display/resource leases | [`src/lease.rs`](src/lease.rs) (`ExclusiveOwner`/`OwnerLease`, `LocalExclusiveOwner`/`LocalOwnerLease`, `PortableExclusiveOwner`, `SharedDisplayPool`, `LeasedDisplaySink`) | Atomic (`AtomicU8`) or cooperative (`Cell<u8>`) owner tag; `SharedDisplayPool` owns one `UnsafeCell<S>` + permanent `split_guard` | `try_acquire` / `Drop` of `#[must_use]` lease tokens; `LeasedDisplaySink` per-transport handles | Concurrent BLE + Thread/Wi-Fi tasks on one executor; prevents unowned transports from mutating active panel mode/temp/rail (`C4`, `T13`) |
| Transport-neutral command decisions, reply lifecycle & committed reboot obligations | [`src/command_dispatch.rs`](src/command_dispatch.rs) (`CommandOutcome`, `RebootObligation`, `RebootReason`, `TransferScratch`, `PreparedReply`, `ConfigReadCursor`, `finalize_ota_action`, `finalize_config_commit`, `encode_busy_upload_nack`, `guard_busy_upload_frame`) | Private `RebootObligation` constructor, single-borrower `TransferScratch`, pure `ConfigReadCursor` | Minted only by durable OTA/config commit or `CMD_REBOOT` inside `od-device` | Shared across `od-device-ble` and `od-device-net`; enforces exhaustive command outcomes, scratch exclusivity, contiguous config-read streaming, and reboot survival across lost final replies (`OD-169`) |
| Transport-neutral control replies & board crypto boundary | [`src/control.rs`](src/control.rs) (`BoardCrypto`, `NoopBoardCrypto`, `DeviceControl`, `MsdTelemetry`, `build_msd_payload_from`, `encode_ident_reply`, `encode_fw_version_reply`, `encode_config_chunk`, `dispatch_control_frame`) | Stateless encoders; delegates TRNG, AES-128, SEC2 UID/flags & claim reservation to board's `BoardCrypto` | Board crate implements `BoardCrypto`/`DeviceControl` | `od-device-ble`, `od-device-net`, `security::sec2_live` |
| Unified per-connection device security (v1 `0x0050` + SEC2 `0x0054`–`0x0056` + SECTION 10) | [`src/security/connection.rs`](src/security/connection.rs) (`ConnectionSecurity`, `ReplyProtection`, `SealedReply`, `ConnectionIngress`, `SealedReplyStaging`), [`src/security/v1.rs`](src/security/v1.rs) (`DeviceSecurityConfig`, `DeviceAuthSession`), [`src/security/sec2_dispatch.rs`](src/security/sec2_dispatch.rs), [`src/security/sec2_live.rs`](src/security/sec2_live.rs) (`LiveSec2Session`, `sec2-ecdh`), [`src/security/transport.rs`](src/security/transport.rs) | Single per-connection `ConnectionSecurity` owning v1 auth state, challenge/rate-limit timers, SEC2 session keys & counters, fragment reassembly, and typed `SealedReply` egress | Owning transport session (`on_disconnect` unconditionally wipes v1 & SEC2 state) | Shared by `od-device-ble` and `od-device-net` (deleted `NetSec2Layer` and BLE `ReplyProtection`); enforces plaintext allow-list, 60 s minimum TTL floor, and per-connection isolation |
| Bounded physical SEC2 claim window | [`src/security/claim_window.rs`](src/security/claim_window.rs) (`ClaimWindow`) | `generation`, `deadline_secs`, `reserved_token`, `next_token` (`Cell<u32>`) | Physical button/gesture (`open`); transport commit (`try_reserve`, `release_reservation`, `consume_reservation`) | Board `BoardCrypto` impls; token-fences durable claim commits so stale/failed attempts never close a newer window |
| 3-sector atomic NOR config store, boot-loop recovery & `CONFIG_WRITE` reassembly | [`src/storage.rs`](src/storage.rs) (`PersistentConfigStore`, `NorFlashRegion`, `AsyncNorFlashRegion`, `BondSector`, `WordProgram`, `ConfigWriteReassembler`, `FailedSectors`) | Active slot/generation, `current_boot_index`, `failed_sectors`, `last_recovery`, `committed_this_boot`; reassembler buffer cursor | Board boot + `mark_boot_healthy` + `commit_config`; transport `CMD_CONFIG_WRITE`/`CHUNK` handler | `od-device-ble`, `od-device-net`, board flash adapters; protects rollback slot until healthy window completes |
| Unified Compressed OTA receiver & boot confirmation | [`src/ota.rs`](src/ota.rs) (`OtaReceiver`, `OtaSink`, `NoopOtaSink`, `OtaAction`, `OtaPartitionSummary`, `confirm_partitioned_ota_with_retries`) | Active OTA state, SHA-256 hasher, modulo-256 SACK counters; borrows caller's `DirectInflater` and scratch buffer | Transport OTA dispatch (`handle_frame`, `abort_if_active`); board flash `OtaSink` | `od-device-ble`, `od-device-net`, board boot confirmation |
| Flex-bytecode & SSD1677 async EPD panel drivers | [`src/flex_epd.rs`](src/flex_epd.rs) (`FlexDisplaySink`, `epd` feature), [`src/epd.rs`](src/epd.rs) (`Ssd1677Sink`, `plan_staged_write`, `EpdError`) | Panel rail/init state, active mode/LUT span, DMA staging cursor (borrows caller's 4 KiB `stage`) | Owning `DisplaySink` caller (`preheat`, `begin_frame`, `write_chunk`, `refresh`, `abort`) | Board crates; executes `0xB1`/`0xAE`/`0xAF` bytecodes directly from Flex config blob with 0 B heap |
| Config-driven power/GPIO/SPI settings | [`src/config.rs`](src/config.rs) (`DevicePowerConfig`, `ResolvedDigitalInput`, `SleepHoldPin`, `PowerLatchMode`, `BatterySenseSource`, `spi_speed_hz_from_blob`) | Value types parsed from Flex TLVs (`0x01`, `0x21`, `0x25`, `0x26`) | Stateless parse from active config blob | Board startup, `BoardTelemetry::apply_config`, power/button tasks |
| Factory Flex config encoder & generated drive presets | [`src/board_config.rs`](src/board_config.rs) (`BoardConfig`), [`src/generated/drive_presets.rs`](src/generated/drive_presets.rs) | Stateless builder + `.rodata` `DrivePreset` tables | Codegen (`drive_presets`), board startup (`BoardConfig::encode`) | Board default factory config blobs |
| Lock-free board telemetry, buttons & RAII sleep lock | [`src/power.rs`](src/power.rs) (`BoardTelemetry`, `SleepLock`, `PowerLatchButton`, `AdcLadderDebouncer`, `encode_msd_button_byte`) | Atomic load/store telemetry fields (`riscv32imc`-safe); debouncer/button state; sleep-lock refcount + waker | Board sensor/button tasks, BLE/IP connection hooks | BLE MSD advertising, `CMD_READ_MSD`, low-battery guard (`3300 mV`), sleep-entry gating |
| Quiet-wake piggyback hook scheduler | [`src/wake_hooks.rs`](src/wake_hooks.rs) (`WakeScheduler`, `WakeQueue`, `HookSpec`, `HookStats`) | 32-bit pending mask, per-hook timing/overrun/suspension stats | Board wake loop (`plan_overlap`, `plan_post_wake`, `record_completion`) | Power-optimized board wake loops (e.g. `devices/xteink-x4`) |
| Shadow RTC calibration drift margin estimator | [`src/rtc_margin.rs`](src/rtc_margin.rs) (`Estimator`, `Policy`, `Estimate`) | Two-epoch histogram bins, `FastEnvelope`, quiet counter, previous period/timestamp | Board RTC calibration hook (`observe_at`, `reset`) | Experimental sleep-clock margin policy (shadow telemetry) |
| Allocation-free boot screen & QR renderer | [`src/boot_screen.rs`](src/boot_screen.rs) (`format_boot_qr_url`, `format_setup_qr_url`, `format_default_ble_name`, boot screen renderer) | Stack-local row buffer + packed QR bit-matrix (`<= Version 6`) | Board startup / pairing screen call | Any `DisplaySink` (`Mono`, `Bwr`, `Bwy`, `Bwry`, `Bwgbry`, `SevenColor`, `Gray4`, `Gray16`) |

### Shared Policy vs. Platform Mechanics

- **Single monomorphization helper**: `SharedDevice::on_request_with_display_sink` (`src/lib.rs`) and `SharedDevice::dispatch_upload_start_with_sink` unify upload dispatch across BLE, Thread TCP, and Thread UDP so transports share one codegen copy and identical start/inline-data/error semantics.
- **Portable atomics**: `PortableExclusiveOwner` (`src/lease.rs`) selects `AtomicU8` CAS where `target_has_atomic = "8"` and `Cell<u8>` on single-core `riscv32imc` (ESP32-C3); `BoardTelemetry` (`src/power.rs`) uses only atomic `load`/`store` for the same reason.
- **Sync vs. Async flash**: `PersistentConfigStore` (`src/storage.rs`) shares one boot-slot selection and rollback state machine across synchronous `NorFlashRegion` (ESP32 offline-erase adapter) and `AsyncNorFlashRegion` (nRF52 `nrf-mpsl::Flash` radio timeslots).

## Architecture Diagram

```mermaid
flowchart TB
    Transports["od-device-ble / od-device-net"] --> SharedDev["SharedDevice / DeviceCore (src/lib.rs)"]
    Transports --> Control["control::{BoardCrypto, DeviceControl, MSD}"]
    Transports --> Sec["security::{DeviceAuthSession, LiveSec2Session, ClaimWindow}"]
    Transports --> Ota["ota::OtaReceiver"]
    Transports --> Store["storage::{PersistentConfigStore, ConfigWriteReassembler}"]

    SharedDev --> OdProto["od-proto::{DirectReceiver, PipeReceiver, BoundedZlibInflater}"]
    SharedDev --> Lease["lease::SharedDisplayPool / LeasedDisplaySink"]
    Lease --> Epd["flex_epd::FlexDisplaySink / epd::Ssd1677Sink"]
    Boot["boot_screen"] --> Lease

    Ota --> OdOta["od-ota (wire + SHA-256)"]
    Ota -.->|borrows inflater| SharedDev
    Sec --> Crypto["od-crypto-rust (v1 + SEC2 ECDH/CCM)"]
    Store --> Flash["Board NorFlashRegion / AsyncNorFlashRegion"]

    BoardTasks["Board Power / Sensor / Wake Tasks"] --> Power["power::{BoardTelemetry, SleepLock, Debouncers}"]
    BoardTasks --> Wake["wake_hooks::WakeScheduler"]
    BoardTasks --> Rtc["rtc_margin::Estimator"]
    Power --> Control
```

## Stateful Flow Lifecycles

### `SharedDevice` Upload Ownership (`src/lib.rs`)

| State | Legal Transitions | Cancellation / Stale Completion / Reset |
| --- | --- | --- |
| `owner == None` | Connected generation sends valid `START` (`0x0070`/`0x0076`/`0x0080`/`0x0085`) -> `owner = Some(gen)` | Retired/unknown generation returns `Err(DeviceError::RetiredConnection)`; shared inflater is only borrowable by `OtaReceiver` while `owner == None` |
| `owner == Some(gen)` | Owning `gen` streams `DATA`/`END` -> `complete_refresh(gen, ok)` publishes ETag (on `ok`) and clears `owner = None` | Competing generation receives protocol NACK (`OD_ERR_DRIVE_PANEL_BUSY` or generic NACK); `abort_upload(gen)` or `disconnect(gen)` resets `DeviceCore` and clears `owner = None` |

### `PersistentConfigStore` Boot & Rollback (`src/storage.rs`)

| Stage | Action | Rollback / Power-Loss Guarantee |
| --- | --- | --- |
| Boot (`boot_and_load*`) | Appends `0xFE` unconfirmed entry to `BootLog` (carrying crash streak across 1023-entry rollover), validates Slot A & Slot B headers/CRCs | Streak `< 3`: newest valid slot; `3..6`: rolls back to older valid slot and marks newest in `failed_sectors`; `>= 6`: falls back to compiled-in defaults and marks both in `failed_sectors` |
| Healthy Milestone (`mark_boot_healthy*`) | Erases any `failed_sectors` first, then programs current boot-log entry `0xFE -> 0x00` (2nd and final NVMC write per word) | Power loss mid-reclaim still converges to a non-crashing config within `<= 7` boots |
| Config Commit (`commit_config*`) | Rejected with `StorageError::Busy` if `!is_boot_healthy()` or `committed_this_boot == true`; otherwise writes payload before 16-byte header to inactive slot | Preserves previous known-good rollback slot until the new config boots and survives its healthy window |

### `ClaimWindow` Token-Fenced Lifecycle (`src/security/claim_window.rs`)

| State | Transitions | Stale / Competing Attempt Handling |
| --- | --- | --- |
| Closed (`deadline_secs == 0`) | `open(now, dur)` increments `generation` (nonzero), sets deadline, clears `reserved_token` | `try_reserve` returns `None` |
| Open & Unreserved | `try_reserve(now, gen)` verifies active `gen` and mints unique nonzero `token` | Expired or mismatched `gen` returns `None` |
| Open & Reserved (`token`) | `release_reservation(token)` on persist error; `consume_reservation(token)` closes window on durable commit | Duplicate `release` or stale `consume` from a superseded `token` is a no-op; re-opening clears prior `reserved_token` |

## Invariants & Verification Evidence

| Invariant | Enforcement Mechanism | Evidence | Gaps |
| --- | --- | --- | --- |
| Temperature conversion never aliases `UNKNOWN_TEMPERATURE_C` (`0x7F`); reject policy enforced accurately | `temp_c_from_half_c`, `is_drive_temp_rejected` | Kani proof `prove_drive_temp_gating_and_conversion` in [`src/lib.rs`](src/lib.rs) | None |
| Shared inflater & scratch exclusivity between display uploads and OTA | `SharedDevice::inflater_mut()` returns `None` while upload active | Unit/integration tests in [`src/lib.rs`](src/lib.rs) (interleaved display + compressed OTA) | Enforced by caller discipline on `session_scratch` buffer; no Kani harness on `SharedDevice` |
| `ExclusiveOwner` / `SharedDisplayPool` / `OtaSlotGuard` mutual exclusion, single `try_split`, generation fencing, and RAII drop/abort unwinding | `#[must_use]` `OwnerLease`/`LocalOwnerLease`/`OtaSlotLease` with private constructors, permanent `split_guard`, `UnsafeCell` gated by active lease | `compile_fail` + compiling doctests in [`src/lease.rs`](src/lease.rs) & [`src/ota.rs`](src/ota.rs), Kani proof `proof_exclusive_owner_lease_mutual_exclusion_and_drop`, `loom` concurrency suites (`RUSTFLAGS="--cfg loom" cargo test -p od-device --lib loom_tests`), and two-client BLE+TCP contention trace in [`tests/lease_contention.rs`](tests/lease_contention.rs) | `LocalExclusiveOwner` (`Cell`-based) is verified by unit tests, not Kani/Loom |
| `PersistentConfigStore` boot-loop convergence (`<= 7` boots), post-recovery fixed point, boot-log scan & header bit-flip detection | Payload-before-header write order, 4-byte word-stride boot log, dual CRCs | Kani proofs in [`src/storage.rs`](src/storage.rs) (`prove_scan_boot_log_transitions_match_streak_model`, `prove_slot_header_encode_preserves_fields_and_detects_bitflip`, boot-loop convergence proof) | Hardware flash endurance/timing validated on target boards rather than in Kani |
| `DisplayProfile::validate_for_commit` rejects corrupt/oversized/retired-scheme configs | `FlexEnvelope::parse_validated` + capacity check | Unit tests in [`src/lib.rs`](src/lib.rs) | None |
| `ClaimWindow` generation & token fencing; unified `ConnectionSecurity` allow-list, TTL floor, rate-limit saturation, disconnect wipe, SEC2 mismatched-tag key zeroization, and `SealedReply` / `FrameBudget` conservation | `Cell<u32>` token matching + private `SealedReply` constructor + `on_disconnect` reset + volatile `clear_session_keys` on 3rd bad tag | Compile-fail doctests + Kani proofs `proof_connection_security_allowlist_ttl_ratelimit_and_disconnect` (`2.10 s`), `proof_connection_security_frame_budget_conservation` (`0.12 s`), and `proof_sec2_mismatched_tags_explicitly_zero_session_keys` (`4.92 s`) in [`src/security/connection.rs`](src/security/connection.rs) and [`src/security/sec2_live.rs`](src/security/sec2_live.rs); unit tests in [`src/security/claim_window.rs`](src/security/claim_window.rs), [`src/security/v1.rs`](src/security/v1.rs), [`src/security/sec2_live.rs`](src/security/sec2_live.rs) | None |
| `FlexDisplaySink` & `Ssd1677Sink` FIFO staging and compressed-sequence buffer partitioning | `plan_staged_write`, `compressed_stage_partition`, `compute_plane_bytes` | Unit tests in [`src/epd.rs`](src/epd.rs) and [`src/flex_epd.rs`](src/flex_epd.rs) | Hardware SPI timing verified on-device |
| `CommandOutcome` / `RebootObligation` / `TransferScratch` / `PreparedReply` boundaries, contiguous `ConfigReadCursor` streaming, and busy-transfer scratch preservation | Private `RebootObligation` field, `&mut` `TransferScratch`, distinct `PreparedReply` vs `SealedReply`, `ConfigReadCursor` | 3 `compile_fail` + 3 compiling doctests + Kani proofs `proof_config_read_cursor_contiguous_and_no_partial_clear` (`0.23 s`, 5/5 covers), `proof_durable_reboot_obligation_survives_every_final_send_result` (`0.07 s`, 2/2 covers), and `proof_busy_rejection_leaves_transfer_ownership_and_scratch_unchanged` (`0.57 s`, 3/3 covers) in [`src/command_dispatch.rs`](src/command_dispatch.rs) | None |
| `OtaReceiver` SHA-256 verification, SACK & partition layout classification | `OtaPartitionSummary::classify`, `OtaReceiver::handle_frame` | Unit tests in [`src/ota.rs`](src/ota.rs) | No Kani harness on `OtaReceiver` |
