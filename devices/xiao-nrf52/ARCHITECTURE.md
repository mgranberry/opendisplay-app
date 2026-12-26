# `od-device-xiao-nrf52` Architecture

**Single source of truth** — [Board configuration](build.rs) selects QSPI storage. [Shared runtime](../nrf52/ARCHITECTURE.md) owns the application lifecycle across both Nordic boards.

Seeed XIAO nRF52840 Plus application firmware ([Cargo.toml](Cargo.toml)) using external 2 MiB QSPI NOR (`P25Q16H`) for DFU staging (`896 KiB`) and OpenThread persistent settings (`4 KiB`), freeing `892 KiB` of internal NVMC for concurrent `ble` + `thread` firmware (both enabled by default; `pipe-sr` optional).

This crate compiles the shared application entry point and runtime modules from [../nrf52/src/main.rs](../nrf52/src/main.rs) with `cfg(od_board_qspi_dfu)` set by [build.rs](build.rs), overriding only the linker layout ([memory.x](memory.x)) and OTA/QSPI storage module ([src/ota.rs](src/ota.rs)).

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Related architecture and subsystem docs:
- Paired stage-2 QSPI bootloader: [../xiao-nrf52-boot/ARCHITECTURE.md](../xiao-nrf52-boot/ARCHITECTURE.md)
- Shared nRF52 runtime (boot, telemetry, BLE, Thread, USB, display): [../nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md)
- Platform primitives: [../od-nrf/ARCHITECTURE.md](../od-nrf/ARCHITECTURE.md)
- Shared device/transport policy: [od-device/AGENTS.md](../../crates/od-device/AGENTS.md), [od-device-ble/AGENTS.md](../../crates/od-device-ble/AGENTS.md), [od-device-net/AGENTS.md](../../crates/od-device-net/AGENTS.md)

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers & External Effects |
| --- | --- | --- | --- | --- |
| QSPI-DFU build switch & dual-memory flash map | [build.rs](build.rs), [memory.x](memory.x) | `cfg(od_board_qspi_dfu)`; internal `FLASH` (`0x0000_3000`, 892 KiB), `BOOTLOADER_STATE` (`0x000E_2000`, 8 KiB), `_od_storage` (`0x000E_4000..0x000E_A000`, 24 KiB); external QSPI DFU (`0x0000_0000..0x000E_0000`, 896 KiB) | Build-time script & linker | Must match [../xiao-nrf52-boot/memory.x](../xiao-nrf52-boot/memory.x) exactly. Reserves XIAO QSPI pins `P0.20..P0.25` in [../nrf52/src/app/board_hw.rs](../nrf52/src/app/board_hw.rs). |
| External QSPI NOR (`P25Q16H`) bus singleton | [src/ota.rs](src/ota.rs#L29-L85): `QSPI_DFU_CELL`, `QSPI_DFU_REF`, `init_qspi_dfu`, `qspi_dfu` | `&'static SharedQspiDfu` (`Mutex<NoopRawMutex, DormantQspi<'static>>`) initialized once at boot after `0xAB` wake from stage-2 DPD and immediately placed in `<1 µA` dormant DPM state | `init_qspi_dfu` (called once from [../nrf52/src/app/board_hw.rs](../nrf52/src/app/board_hw.rs) via [../nrf52/src/main.rs](../nrf52/src/main.rs)); async callers lock mutex | Shared cooperatively on the single Embassy executor by `erase_worker`, `NrfOtaSink`, `mark_ota_booted`, `load_ot_settings`, and `save_ot_settings`. `DormantQspi` wakes QSPI (`ENABLE=1`, `TASKS_ACTIVATE`, `0xAB`) only per operation and restores DPM + `TASKS_DEACTIVATE` + Errata 122 + `ENABLE=0` on return or cancellation. |
| QSPI DFU OTA sink & background erase worker | [src/ota.rs](src/ota.rs#L40-L435): `OTA_SLOT`, `ERASE_REQUEST`, `ERASE_RESULT`, `erase_worker`, `mark_ota_booted`, `NrfOtaSink` | `OTA_SLOT: OtaSlotGuard`, `ERASE_REQUEST`/`ERASE_RESULT` signals, per-sink `OtaSlotLease`, `stage_base`/`stage_len`/`image_len`/`next_erase`/`staged_ready` | BLE (tag 1) & Thread (tag 2) `OtaSink` calls, `erase_worker`, `confirm_advertising_healthy` / SMP `confirm` -> `mark_ota_booted` | Stages up to `892 KiB` (`ACTIVE_SLOT_SIZE`) in 4 KiB sectors to QSPI NOR `0x0000_0000..0x000E_0000` with 4-byte-aligned 256 B readback verify; separates `finish_staged` from `mark_staged_pending` / `confirm_running_image` / `image_boot_state` (`ota-smp`, default OFF) alongside `ota-rodie` (default ON) |
| OpenThread persistent settings store (`feature = "thread"`) | [src/ota.rs](src/ota.rs#L59-L137): `load_ot_settings`, `save_ot_settings` | Last 4 KiB sector of 2 MiB QSPI NOR (`0x001F_F000`): `"OTST"` magic + `u16` len + `u16` CRC16-CCITT-FALSE + up to 512 B payload | `thread::run_thread_server` (`settings_persist_fut`) | Persists `NetworkInfo`, `ParentInfo`, SRP ECDSA key, and SLAAC IID secret across reboots (including explicit empty-record writes on final key deletion) so child RLOC16/frame counters resume without a full re-attach. |
| Shared runtime (boot, BLE, Thread, display, telemetry, USB, reset log) | Delegated to [../nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md) (`../nrf52/src/{main,en04,reset_log,usb_serial}.rs`, `../nrf52/src/app/{mod,board_hw,monitor,control}.rs`, `../nrf52/src/thread/{mod,settings,srp,session}.rs`) | See [../nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md) | See [../nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md) | Compiled into `od-device-xiao-nrf52` via `[[bin]] path = "../nrf52/src/main.rs"` with `od_board_qspi_dfu` active. |

## Architecture Diagram

```mermaid
flowchart TD
    Shared["Shared Runtime (../nrf52/src/{main,app/*,thread/*,usb_serial,reset_log})"]
    Boot["xiao-nrf52-boot (Stage-2 QSPI Bootloader)"]

    subgraph Xiao["od-device-xiao-nrf52 (src/ota.rs + memory.x)"]
        Bus["QSPI_DFU_REF (SharedQspiDfu Mutex)"]
        OtaSink["NrfOtaSink (BLE tag 1 / Thread tag 2) & OTA_SLOT"]
        Worker["erase_worker task"]
        Confirm["mark_ota_booted"]
        OtStore["load_ot_settings / save_ot_settings"]
    end

    subgraph Mem["Storage Hardware"]
        QSPI_DFU["External QSPI P25Q16H: DFU Slot (0x000000..0x0E0000)"]
        QSPI_OT["External QSPI P25Q16H: OT Settings (0x1FF000..0x200000)"]
        NVMC_State["Internal NVMC: BOOTLOADER_STATE (0x0E2000..0x0E4000)"]
        NVMC_App["Internal NVMC: ACTIVE App (0x003000..0x0E2000)"]
    end

    Boot -->|"0xAB wake, swap/revert, drop QSPI, jump"| NVMC_App
    Shared -->|"init_qspi_dfu (0xAB wake)"| Bus
    Shared --> OtaSink
    Shared --> Confirm
    Shared --> OtStore

    OtaSink -->|"ERASE_REQUEST / ERASE_RESULT"| Worker
    OtaSink --> Bus
    Worker --> Bus
    Confirm --> Bus
    OtStore --> Bus

    Bus --> QSPI_DFU
    Bus --> QSPI_OT
    OtaSink -->|"SharedFlash (NVMC)"| NVMC_State
    Confirm -->|"SharedFlash (NVMC)"| NVMC_State
```

## QSPI OTA & Settings Lifecycles

| Flow / State | Transition | Notes / Stale & Cancellation Handling |
| --- | --- | --- |
| QSPI boot handoff | Stage-2 drops QSPI (DPD) -> `main` initializes `Qspi` (`P0.20..P0.25`), sends `0xAB` + >30 µs delay, reads JEDEC `0x9F` (`qspi_present` checks non-`000000`/non-`FFFFFF`), calls `init_qspi_dfu` | Pins `P0.20..P0.25` are added to `HW_RESERVED_PINS` and excluded from `pin_pool` under `od_board_qspi_dfu`. Missing external QSPI NOR logs `present=false` without hanging and skips `CSN` System OFF retention. |
| OTA `begin(total_len)` | Validates `0 < total_len <= 892 KiB`, acquires RAII `OtaSlotLease`, checks `embassy-boot` `State::Boot`, schedules first 4 KiB QSPI erase | Early `?` or cancellation drops `OtaSlotLease` and frees `OTA_SLOT`. Rejects while an unconfirmed trial image still needs DFU rollback. |
| OTA `write_chunk` / `flush_stage` | Buffers 4 KiB in shared scratch, waits for generation + offset matched `OtaEraseResponse` (discarding stale responses), writes to QSPI, verifies in 256 B aligned chunks, schedules next erase | `AlignedReadback` ensures 4-byte EasyDMA alignment required by nRF52840 QSPI. |
| OTA `finish` / `abort` | `finish` flushes tail and calls `updater.mark_updated()` on internal NVMC `BOOTLOADER_STATE`. `abort` drains any in-flight erase before dropping `active_lease` | Prevents a stale erase from colliding with a subsequent OTA session. |
| OpenThread settings save | `save_ot_settings` encodes `"OTST"` + len + CRC16 + payload (0..=512 B), erases `0x001F_F000`, writes 4-byte-aligned slice | Disjoint from DFU slot (`0x0000_0000..0x000E_0000`). Transient QSPI errors return `OtSettingsSaveResult::Failed`, triggering 5 s retry in `thread.rs`. |

## Invariants & Verification Evidence

| Invariant | Enforcement | Evidence / Gaps |
| --- | --- | --- |
| QSPI DFU slot (`0x0000_0000..0x000E_0000`, 896 KiB) and OT settings (`0x001F_F000`, 4 KiB) are disjoint | Constants in [memory.x](memory.x#L24-L25) and [src/ota.rs](src/ota.rs#L60) (`0x000E_0000 < 0x001F_F000 < 0x0020_0000`) | Static constants. Gap: no compile-time assertion tying `OT_SETTINGS_QSPI_OFFSET` to `__bootloader_dfu_end`. |
| Active slot (`892 KiB`) matches linker `FLASH` and leaves `4 KiB` swap margin in `896 KiB` QSPI DFU | `ACTIVE_SLOT_SIZE = 892 * 1024` ([src/ota.rs](src/ota.rs#L22)) and [memory.x](memory.x#L15-L25) | Must stay synchronized with [../xiao-nrf52-boot/memory.x](../xiao-nrf52-boot/memory.x). Gap: no automated cross-crate linker check. |
| Single-core `Qspi` access & EasyDMA 4-byte alignment | `SharedQspiDfu` (`Mutex<NoopRawMutex, Qspi>`), `#[repr(align(4))]` `AlignedOtBuf` & `AlignedReadback`, `next_multiple_of(4)` writes ([src/ota.rs](src/ota.rs#L29-L36), [src/ota.rs](src/ota.rs#L68-L115), [src/ota.rs](src/ota.rs#L251-L265)) | Type/attribute enforcement; `unsafe impl Sync for SingleCoreQspiRef` relies on single thread-mode Cortex-M4 executor. |
| Cross-transport OTA mutual exclusion & stale erase filtering | `OtaSlotGuard`/`OtaSlotLease` + `match_erase_response` ([src/ota.rs](src/ota.rs#L40-L234)) | Shared RAII state machine tested/proved in `od-device`. |
| Panic backtrace scan ceiling matches `892 KiB` active slot | [../nrf52/src/reset_log.rs](../nrf52/src/reset_log.rs#L8-L12) selects `APP_FLASH_END = 0x000E_2000` under `cfg(od_board_qspi_dfu)` | Compile-time `cfg` matching [memory.x](memory.x). |
| BLE bond persistence in default `ble`+`thread` build | Inherited from [../nrf52/src/app/control.rs](../nrf52/src/app/control.rs): `SharedConfigPersistence` forwards `load_bond`/`save_bond` asynchronously through `persistence_mutex` to `NrfConfigPersistence` (`0x000E_7000`, disjoint from QSPI DFU `0x0000_0000..0x000E_0000` and QSPI OT settings `0x001F_F000`) | Verified by host integration tests in `crates/od-device-ble/tests/bond_persistence.rs`; real NVMC/MPSL + QSPI coexistence verified on hardware. |
| **Known gap — crate-local tests** | No host unit tests or Kani harnesses in `devices/xiao-nrf52` | Hardware-only verification for QSPI flash, plus `od-device`/`od-device-net` tests for shared state machines. |
