# `od-device-ble` Architecture & Ownership Registry

**Single source of truth** — [Shared device policy](../od-device/ARCHITECTURE.md) governs the operation. GATT subscription, negotiated capacity and notification delivery belong to this adapter.

Shared `#![no_std]` TrouBLE (`trouble-host 0.8.0`) BLE peripheral application layer for OpenDisplay embedded boards (`nRF52840`, `ESP32-C3`, `ESP32-C6`). Owns BLE stack initialization, fast/idle advertising and MSD telemetry refresh, startup health supervision, GATT server dispatch (`0x2446`), link-parameter/DLE/2M-PHY tuning, pre-init Pipe wire staging, centralized CCCD/ATT-MTU/security notification gating, ODBN bond serialization, and offline NOR flash erase/compaction for blocking flash controllers.

Follows the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Depends on [`od-device`](../od-device/ARCHITECTURE.md), [`od-proto`](../od-proto/ARCHITECTURE.md), `od-ota`, and `trouble-host`. References `devices/xteink-x4/SLEEP-TRIAL.md` for optional `sleep-trace` (`0xA4`) diagnostics.

## Ownership & Responsibility Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| BLE stack & peripheral entry points, static session buffers | [`src/lib.rs`](src/lib.rs) (`init_ble_stack`, `run`, `run_with_sink`, `run_with_sink_and_ota`, `run_with_device_and_ota`, `run_peripheral_with_device_and_ota`, `ApplicationConfiguration`, `BleHostResources`, `BleStack`) | `StaticCell` `HostResources`, `Server`, 4 KiB `session_scratch`, 12 KiB `wire_stage`, `OtaReceiver` | Board startup calls one entry point; single-monomorphization `run_peripheral_loop` | Board firmware crates; keeps P-256 stack init and large buffers off async poll frames |
| Advertising cadence, startup reachability & healthy-boot milestone | [`src/lib.rs`](src/lib.rs) (`AdvStartupSupervisor`, `ReadyToAdvertise`, `ActiveConnection`, `accept_next_connection`, `notify_msd_telemetry_changed`, `encode_advertising_data`) | `ever_advertised`, `last_adv_ok`, `next_confirm_at`, `confirmed`, `consecutive_failures`, `deadline`; `MSD_TELEMETRY_CHANGED` `Signal` | `accept_next_connection`, `drain_disconnect`, `disconnect_and_confirm_before_reboot`, board telemetry callers | Calls `ConfigPersistence::confirm_advertising_healthy()` only offline after `ADV_STOP_DRAIN` (50 ms) or explicit disconnect; fires `on_ble_fatal` on startup timeout/failure |
| Disconnect confirmation & offline flash gate | [`src/lib.rs`](src/lib.rs) (`DisconnectState`, `wait_for_disconnect`, `drain_disconnect`, `disconnect_and_confirm_before_reboot`) | Zero-sized `ActiveConnection` typestate -> `ReadyToAdvertise { confirmed_offline }` | `serve_client` -> `drain_disconnect` | Gates `ConfigPersistence::on_ble_offline()` and pre-reboot `confirm_advertising_healthy()` on explicit `GattConnectionEvent::Disconnected` |
| Active BLE link tuning & idle relaxation | [`src/lib.rs`](src/lib.rs) (`LinkMonitor`, `LinkInfo`, `tune_link`, `LinkController`) | `Cell<LinkInfo>` (`rssi_dbm`, `tx_phy`, `rx_phy`, `last_active`, `upload_active`) + `RefCell<Option<Waker>>` | `serve_client` (`set_transfer_activity`), `tune_link` | Requests 7.5–11.25 ms active interval, DLE (251/2120), RSSI-gated (`>= -75 dBm`) 2M PHY, and relaxes to 100–150 ms (latency 4) after 10 s idle |
| Pre-init Pipe wire staging during `begin_frame` | [`src/lib.rs`](src/lib.rs) (`WireStage`, `StagedPipeRx`, `StagedRxAction`) | Caller-borrowed 12 KiB `wire_stage` FIFO (`[len: u16 LE, frame...]`), `next_seq`, `staged_count`, `acked_count`, `since_ack`, `parked_pkt` | `serve_client` while `DisplaySink::begin_frame` runs concurrently with BLE RX | Overlaps panel wake with incoming `CMD_PIPE_WRITE_DATA`, emits live SACKs for in-order frames, parks OOO/control frames for replay |
| GATT session dispatch & control/OTA/upload routing | [`src/lib.rs`](src/lib.rs) (`serve_client`, `Server`, `DisplayService`, `record_dispatch_timings`, `encode_ident_reply`, `encode_fw_version_reply`, `encode_config_chunk`, `build_read_msd_reply`) | Per-connection `ConnectionSecurity` (v1 + optional `sec2-ecdh` via `handle_ingress`), `ConfigWriteReassembler`, `TransferTimings`, `Client` (`SharedDevice` generation handle) | Single active BLE connection (`MAX_CONNECTIONS = 1`) | Delegates uploads to `od_device::SharedDevice`, OTA/control/busy decisions to `od_device::{command_dispatch, control, ota}`, config/reboot to `ConfigPersistence`, security ingress/sealing to `od_device::security::ConnectionSecurity` |
| Centralized GATT notification gating, sealing & teardown | [`src/gatt_reply.rs`](src/gatt_reply.rs) (`att_payload_cap_for_mtu`, `notify_admitted`, `can_send_notify`, `try_notify_bounded`, `notify_or_teardown`, `seal_and_notify_or_teardown`, `stream_config_read`, `teardown_session`) | Stateless gating/sealing helpers delegating to `od_device::security::{ConnectionSecurity, ReplyProtection}` and `od_device::command_dispatch::PreparedReply` | Called by `serve_client` for every outbound notification | Enforces CCCD subscription (`should_notify`), `min(ATT_MTU - 3, 244)` (including Plain/V1/Sec2 `CMD_CONFIG_READ` preflight), bounded send deadline, fail-closed v1/SEC2 sealing via `ConnectionSecurity::seal_prepared_reply`, and rail-safe teardown |
| Platform persistence & crypto hook contract | [`src/persistence.rs`](src/persistence.rs) (`BleRuntimeHooks`, `ConfigPersistence: BleRuntimeHooks`, `ConfigCommitError`, `AsyncBondSector`, `SharedConfigPersistence`, `NoopConfigPersistence`) | Delegated ownership: flash store, `BoardCrypto`, telemetry, reboot/power-off owned by board crate; `SharedConfigPersistence` serializes async flash ops through one `Mutex` | Board crate implements `BleRuntimeHooks` + `ConfigPersistence` (or wraps `Mutex<P>` with `SharedConfigPersistence`); `load_bonds`/`save_bond` are required (no default) under `bonding`; `SharedConfigPersistence::{commit_config, save_bond}` recheck `allow_write()` after lock acquisition | `run_peripheral_loop`, `restore_persisted_bond`, `persist_pairing_bond`, `accept_next_connection`, `serve_client`, `gatt_reply` |
| Persistent BLE multi-bond A/B journal (`ODB2` / `ODBN`) | [`src/bond.rs`](src/bond.rs) (`encode_bond_record`, `decode_bond_record`, `load_bond_records`, `save_bond_record`, `BondRecency`, `BondList`, `merge_bond`, `apply_recency`, `BOND_RECORD_LEN`, `MAX_PERSISTED_BONDS = 8`, `bonding` feature) | 2-sector A/B copy-forward journal (`16 B` `ODB2` header with 2-phase `"DONE"` commit marker + `85 x 48 B` `ODBN` slots = `4,096 B` exact) + in-RAM `BondRecency` LRU tracker | `NrfConfigPersistence` / `AsyncBondSector` (`read_bond_at`, `program_bond_at`, `erase_bond_sector`) | `offline_erase::OfflineEraseFlash`, Nordic/ESP32 bond flash adapters; upgrades legacy single-record `ODBN` sectors seamlessly |
| Offline-erase NOR flash & bond journal adapter | [`src/offline_erase.rs`](src/offline_erase.rs) (`OfflineEraseFlash`, `Error`, `bonding` feature) | `blank: Option<u32>`, `recency: BondRecency`, `pending_bond`, 85-entry journal cursor `next`, `backup_sector` (reads live bonds directly from flash; zero RAM `BondList` cache) | Board offline hooks (`open`, `prepare`, `mark_boot_healthy_only`, `save_bond`, `AsyncNorFlashRegion`) | Blocking NOR targets (e.g. ESP32-C3); keeps 4 KiB sector erases off live BLE links and preserves rollback slot across `CMD_CONFIG_WRITE` reboot |

### Shared Policy vs. Adapter Mechanics

- **Two peripheral loop modes**: `run` uses an untuned loop (`run_with_sink_impl`) with `LoggingSink` and `NoopConfigPersistence` for minimal demos; production entry points (`run_with_sink`, `run_with_sink_and_ota`, `run_with_device_and_ota`, `run_peripheral_with_device_and_ota`) share one `run_peripheral_loop` with `tune_link` and `OtaSink`.
- **Single-connection & shared-scratch arbitration**: `MAX_CONNECTIONS = 1` and one 4 KiB `session_scratch` is reused across mutually exclusive phases (display inflate, `CMD_CONFIG_WRITE` reassembly, OTA flash staging).
- **BLE-specific vs. IP-specific mechanics**: Advertising cadence, `AdvStartupSupervisor`, `LinkMonitor`/`tune_link`, `StagedPipeRx`, CCCD/`ATT_MTU` gating (`gatt_reply.rs`), and `OfflineEraseFlash` are BLE-specific; protocol decoding, upload state, security policy, and OTA verification are delegated to `od-device` and `od-proto`.

## Architecture Diagram

```mermaid
flowchart TB
    Board["Board Crate (nRF52 / ESP32-C3 / ESP32-C6)"] --> Entry["init_ble_stack / run_peripheral_with_device_and_ota"]
    Board -.->|implements| Persist["persistence::ConfigPersistence (+ BoardCrypto)"]
    Board -.->|optional| Offline["offline_erase::OfflineEraseFlash -> bond (ODBN)"]

    Entry --> Runner["trouble-host Stack Runner"]
    Entry --> Loop["run_peripheral_loop"]
    Loop --> Accept["accept_next_connection + AdvStartupSupervisor"]
    Accept -->|ActiveConnection| Active["select(serve_client, tune_link)"]
    Active --> Drain["drain_disconnect -> ReadyToAdvertise"]
    Drain -->|confirmed_offline| Persist

    Active --> GattReply["gatt_reply::{seal_and_notify_or_teardown, teardown_session}"]
    Active --> Stage["StagedPipeRx / WireStage (12 KiB)"]
    Active --> SharedDev["od-device::SharedDevice + DisplaySink"]
    Active --> Sec["od-device::security (v1 + LiveSec2Session)"]
    Active --> Ota["od-device::ota::OtaReceiver + OtaSink"]
    Active --> Persist
```

## Stateful Flow Lifecycles

### BLE Connection, Advertising & Offline Flash Lifecycle (`src/lib.rs`)

| State | Legal Transitions | Failure, Cancellation & Offline Safety |
| --- | --- | --- |
| `ReadyToAdvertise { confirmed_offline: true }` | If `startup.confirm_due(now)` -> wait `ADV_STOP_DRAIN` (50 ms) if stopping adv -> `confirm_advertising_healthy()` -> start fast (20–30 ms for 3 s) or idle (1 s) advertising | Startup adv failures (`>= 20` or `> 10 s` before first adv) invoke `on_ble_fatal` so pending OTA can roll back; telemetry changes restart adv preserving `fast_until` |
| `ActiveConnection` (`serve_client` + `tune_link`) | Handles GATT writes (`0x2446`), v1/SEC2 auth, uploads (`StagedPipeRx` during `begin_frame`), OTA, config write/reboot | Notify failure, CCCD unsubscribed, MTU overflow, idle timeout (`30 s`), or `CMD_POWER_OFF` runs `teardown_session` (aborts `SharedDevice` + `DisplaySink`, flushes `TransferTimings`, requests disconnect) |
| `drain_disconnect` | Awaits explicit `GattConnectionEvent::Disconnected` (up to `2 s`, or immediate if `DisconnectState::Observed`) -> returns `ReadyToAdvertise` | If timeout expires without `Disconnected`, `confirmed_offline = false`: skips `on_ble_offline()` and calls `startup.invalidate_stable_window()` so blocking flash erases never run over a live link |

### `OfflineEraseFlash` Bond & Config Maintenance (`src/offline_erase.rs`)

| State | Legal Transitions | Rollback & Power-Loss Safety |
| --- | --- | --- |
| `open(flash, store)` | Scans 85-entry bond journal + both non-active config slots for parked `ODBN` backup; sets `blank = Some(inactive)` only if `failed_sectors` empty, no backup parked, and sector already `0xFF` | Recovers parked `ODBN` backup even if `FellBackToDefaults` flipped `inactive_sector()` |
| Live BLE (`save_bond` / `commit_async`) | Appends 48 B `ODBN` in 64 B chunks (or queues `pending_bond` + returns `NotPrepared` if journal full); config commit consumes `blank` | Zero 4 KiB sector erases while BLE link is active |
| Pre-reboot (`mark_boot_healthy_only`) | Marks boot log healthy without erasing `inactive_sector()` | Preserves previous known-good config slot for boot-loop rollback if newly committed config crashes |
| Offline (`prepare`) | Marks boot healthy, compacts bond journal via temporary `backup_sector` if full/pending, erases `inactive_sector()`, sets `blank = Some(sector)` | Must be called only with no active BLE link or advertising |

## Invariants & Verification Evidence

| Invariant | Enforcement Mechanism | Evidence | Gaps |
| --- | --- | --- | --- |
| Every outbound GATT notification requires active CCCD subscription and `payload_len <= min(ATT_MTU - 3, 244)` | Centralized in `gatt_reply::{notify_admitted, can_send_notify, try_notify_bounded}` | Kani proof `proof_od159_notify_admission_enforces_subscription_mtu_and_ceiling` + unit tests in [`src/gatt_reply.rs`](src/gatt_reply.rs) | None |
| `ReplyProtection` (`Plain` / `V1` / `Sec2`) plaintext budget, exact-fit boundary, and monotonicity in MTU/length | `ReplyProtection::plaintext_budget` & `sealed_fits` | Kani proofs `proof_od159_reply_protection_budget_and_sealed_fits_exact_boundary` and `proof_od159_reply_protection_monotonic_in_mtu_and_len` in [`src/gatt_reply.rs`](src/gatt_reply.rs) | None |
| `StagedPipeRx` only advances sequence/counts on in-order `CMD_PIPE_WRITE_DATA`, never marks frames acked before `mark_sack_sent`, and parks OOO/control frames | Explicit `StagedPipeRx` state checks | Kani proof `proof_od162_staged_pipe_rx_invariants` + unit test in [`src/lib.rs`](src/lib.rs) | None |
| `record_dispatch_timings` saturating accounting (no overflow; inflate vs. proto separation) | Saturating arithmetic in `record_dispatch_timings` | Kani proof `proof_od162_record_dispatch_timings_accounting_and_no_overflow` + unit test in [`src/lib.rs`](src/lib.rs) | None |
| Offline flash maintenance runs only after confirmed `GattConnectionEvent::Disconnected` or `ADV_STOP_DRAIN`; pre-reboot healthy mark preserves rollback slot | `ActiveConnection` -> `drain_disconnect` -> `ReadyToAdvertise { confirmed_offline }`; `OfflineEraseFlash::mark_boot_healthy_only` | Unit tests in [`src/offline_erase.rs`](src/offline_erase.rs) and [`src/lib.rs`](src/lib.rs) | `AdvStartupSupervisor` and `serve_client` async loop are verified by unit/on-device tests rather than Kani harnesses |
| `ODBN`/`ODB2` multi-bond A/B copy-forward journal, `"DONE"` commit-marker selection, LRU eviction, shared-mutex/flash contention, post-wait write-gate recheck, queued-save cancellation, and honest storage failure | 4-byte magic + CRC-16 + `"DONE"` commit marker in `bond.rs`; `ConfigPersistence: BleRuntimeHooks` with required `load_bonds`/`save_bond` under `bonding`; `SharedConfigPersistence` + `AsyncBondSector` recheck `allow_write()` after each lock wait; `persist_pairing_bond` / `restore_persisted_bond` | Kani proofs `proof_ab_sector_selection_commit_marker_and_generation_order` & `proof_bond_merge_and_lru_eviction_preserves_mru_peer` + unit tests in [`src/bond.rs`](src/bond.rs) + 5 integration tests in [`tests/bond_persistence.rs`](tests/bond_persistence.rs) | Hardware radio-timeslot erase/program timing remains verified on silicon |
