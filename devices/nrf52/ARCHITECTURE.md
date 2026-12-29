# `od-device-nrf52` Architecture

**Single source of truth** — The [shared application](src/app/mod.rs) also runs on XIAO. Select storage through the board build configuration. Keep protocol decisions in [od-device](../../crates/od-device/ARCHITECTURE.md).

Standalone nRF52840 EN04 application firmware ([Cargo.toml](Cargo.toml)) using the internal NVMC dual-slot layout (`444 KiB` active / `448 KiB` DFU in [memory.x](memory.x)). Default features enable `ble`; `thread` is optional.

This crate's `src/` tree is also compiled directly by [../xiao-nrf52/Cargo.toml](../xiao-nrf52/Cargo.toml) with `cfg(od_board_qspi_dfu)` set, which swaps `mod ota` to [../xiao-nrf52/src/ota.rs](../xiao-nrf52/src/ota.rs) for external QSPI NOR DFU staging and OpenThread settings persistence.

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Related architecture and subsystem docs:
- Paired stage-2 bootloader: [../nrf52-boot/ARCHITECTURE.md](../nrf52-boot/ARCHITECTURE.md)
- QSPI-DFU variant sharing this source tree: [../xiao-nrf52/ARCHITECTURE.md](../xiao-nrf52/ARCHITECTURE.md)
- Platform primitives: [../od-nrf/ARCHITECTURE.md](../od-nrf/ARCHITECTURE.md)
- Shared device/transport policy: [od-device/AGENTS.md](../../crates/od-device/AGENTS.md), [od-device-ble/AGENTS.md](../../crates/od-device-ble/AGENTS.md), [od-device-net/AGENTS.md](../../crates/od-device-net/AGENTS.md)

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers & External Effects |
| --- | --- | --- | --- | --- |
| Thin boot entry point, IRQ table, flash singleton & `StatelessReady` handoff owner | [src/main.rs](src/main.rs): `main`, `Irqs`, `BOARD_CLOCKS`, `noop_defmt` (`not(feature = "rtt")`) | `SHARED_FLASH: StaticCell<SharedFlash>`, stack-owned `SleepLock` and `Ready::boot_stateless(&mut sleep_lock)` | `main` (init once; terminal `prepare_shutdown`) | Initializes low-power clocks (`BOARD_CLOCKS`), delegates watchdog/NVIC/QSPI/MPSL/USB/FlexTLV pin/SPIM2/SAADC/SDC setup to `app::board_hw`, initializes `od_nrf::crypto::init`, `SharedFlash`, and `Ready::boot_stateless(&mut sleep_lock)` (`HYP-10`), borrows `access = ready.awake()` across `select(app_fut, run_board_monitor(...))`, and after awake borrows drop runs `ready.prepare_shutdown(&sleep_plan, ctx, audit_idle_peripherals_for_shutdown())` -> `enter_system_off_with_plan(prepared, extra)`; gates `defmt-rtt` behind optional `--features rtt`. |
| Dynamic FlexTLV pin wiring, MPSL/SDC/QSPI/SPIM2/SAADC bring-up & static panel buffers | [src/app/board_hw.rs](src/app/board_hw.rs): `HW_RESERVED_PINS`, `configure_nvic_priorities`, `init_watchdog`, `clear_bootloader_power_irqs`, `init_mpsl`, `init_ble_sdc`, `report_mpsl_failure_and_reboot`, `report_sdc_failure_and_reboot`, `init_epd_stage`, `init_qspi_dfu` (`od_board_qspi_dfu`), `park_optional_xiao_qspi` (`not(od_board_qspi_dfu)`), `resolve_power_and_latch`, `park_epd_cs_or_rst`, `to_embassy_pull`, `select_spim_frequency`, `wire_board_hardware`, `sample_initial_telemetry`, `finish_boot_usb_leds` | `MPSL_SESSION_MEM` (`SessionMem<2>`: `TimeslotFlash` + radio-silent SAADC, `OD-187`), `MPSL`, `HFXO`, `SDC_MEM`, `EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]>`, `SPI_BUS: StaticCell<Mutex<NoopRawMutex, Spim<'static>>>` | `main` (boot init once); `FlexDisplaySink` (SPI2 + `EPD_STAGE` after boot) | Sets NVIC priorities (MPSL P0/P4, `RTC2` P4, app IRQs P5); arms 120 s WDT; probes external QSPI NOR behind `DormantQspi::new_with_jedec_probe` under `od_board_qspi_dfu`; starts MPSL and BLE SDC (with cold USB failure reporting); resolves SPI2 (immediately parked via `NrfPanelPowerGate::park_idle_sync` so `SPIM2.ENABLE=0`, `PSEL=0xFFFF_FFFF`, and switched-rail `BUSY` stays disconnected before/without boot screen), EPD, switched power rail (driven inactive immediately), charger, latch, dormant SAADC (`init_dormant_saadc`, `miser::pins::PinNumber` for `batt_en_pin_num`, `OD-198`), and digital button tasks dynamically from FlexTLV out of `pin_pool` (EN04 defaults on factory boot); disconnects input buffers/pulls on all remaining unreserved `pin_pool` GPIOs on both battery and USB boots to eliminate bootloader-leftover System ON leakage; takes initial battery/temp sample; turns off and disconnects early-boot USB LED pins (`P0.06`/`P0.26`/`P0.30`). |
| Background tasks, USB VBUS IRQ bridge, watchdog, buttons & `WakeAccess`-guarded board monitor (`HYP-10`) | [src/app/monitor.rs](src/app/monitor.rs): `VbusInterruptHandler`, `VBUS_PRESENT`, `USB_READY`, `POWER_OFF_WAKE` (re-exported via [src/main.rs](src/main.rs)), `enable_vbus_interrupts`, `watchdog_task`, `mpsl_task`, `report_startup_failure`, `usb_console_task`, `button_task`, `BoardMonitorHw`, `run_board_monitor` | `VBUS_PRESENT` (`Watch<bool, 2>`), `USB_READY` (`Signal`), `POWER_OFF_WAKE` (`Signal`), WDT handle (30 s pet), `DormantSaadc`, `Option<Output>` divider enable, `miser::battery::BatterySamplerPolicy` & charger/button inputs | `VbusInterruptHandler` (`CLOCK_POWER` IRQ alongside MPSL), `watchdog_task`, `usb_console_task`, `button_task` (debounce, 3 s button-0 hold -> `CLAIM_WINDOW.open()`), `run_board_monitor` (idle-OCV battery sampling via `od_nrf::hypnos::runner::run_battery_ocv_guarded` with live `(is_heavy_load_active, heavy_load_seq)` droop revalidation and cancellation-safe 10 ms divider cleanup, charger, temp, and `CMD_POWER_OFF` gating that zero-poll awaits `access.lock().wait_can_deep_sleep()` and returns to `main()` for `Ready::prepare_shutdown`), `NrfBleHooks`/`NrfConfigPersistence`/`thread::session` (hold linear `NoDeepSleep` locks — `NrfBleHooks::{ble_connected_guard, ble_transfer_guard}` as `miser::sleep_lock::LatchedSleepLock<'_>` across BLE connection lifetime and transfers so `CMD_POWER_OFF` waits for ACK flush + confirmed `GattConnectionEvent::Disconnected` before System OFF (`od_device_ble::drain_disconnect` waits up to `35 s` covering the `32 s` BLE max supervision timeout; if `HCI_Disconnection_Complete` still never arrives and `confirmed_offline == false`, `finish_ble_session` withholds `on_ble_connected(false)` and `on_ble_offline()` and triggers `on_ble_fatal` reboot so the board fails closed out of a wedged controller slot without ever releasing `ble_connected_guard`), plus `SleepLockToken<'_>` across Thread sessions, EPD refreshes, OTA staging, and flash commits with explicit `.release()`, failing closed on `SleepLockCapacityError`, `OD-198`) | Wakes `usb_console_task` and `run_board_monitor` without polling VBUS; feeds `TELEMETRY`, BLE MSD advertising, Thread SRP `msd=` TXT, `allow_write()` low-battery guard, boot screen, and race-free `PreparedShutdown`-gated System OFF. |
| USB CDC-ACM diagnostic console & bring-up provisioning | [src/usb_serial.rs](src/usb_serial.rs#L44-L328): `LOG_QUEUE`, `println`, `run_usb_serial`, `dump_diag`, `feed_usb_thread_line`; [src/app/monitor.rs](src/app/monitor.rs): `usb_console_task` | `LOG_QUEUE` (`Channel<LogLine, 16>`, non-blocking drop-on-full), static 544 B `LINE_ACC`, `SoftwareVbusDetect`, `HfclkLease` while VBUS present | Any module via `usb_println!`; `usb_console_task` | Streams logs to host; handles `1200` baud / `BOOT` (UF2 reset), `RESET`, `DIAG`, `CLAIM` (opens SEC2 claim window), `STATS` (Thread 802.15.4 stats), and `THREAD <HEX>` (queues Thread Active Operational Dataset for FlexTLV `0xF0` persistence in `app::wait_usb_thread_dataset_commit`). |
| Warm-reset & fault/panic log | [src/reset_log.rs](src/reset_log.rs#L1-L154): `LAST` (`.uninit.od_reset`), `report_and_arm`, `progress`, `erase`, `panic`, `hard_fault`; [src/main.rs](src/main.rs): `panic`, `HardFault` | Uninitialized RAM `Record` (`magic`, OTA phase/offset, erase offset, panic/fault PC/LR/IPSR/NVMC/6-slot stack backtrace bounded by `0x0007_2000` or `0x000E_2000` under `od_board_qspi_dfu`) | `panic`, `HardFault`, `ota::*`, `report_and_arm` (swap-and-rearm at boot) | Prints best-effort post-mortem evidence to USB console; flashes USB-only status LED and triggers `SCB::sys_reset()`. Never used for control flow. |
| Shared board telemetry & MSD notifications | [src/app/mod.rs](src/app/mod.rs): `TELEMETRY`, `THREAD_MSD_CHANGED`, `notify_msd_changed`, `notify_ble_msd_changed` | `TELEMETRY: BoardTelemetry`, `THREAD_MSD_CHANGED: Signal` | `board_hw::wire_board_hardware` (initial reading), `run_board_monitor`, `button_task`, transport persistence (`set_ble_connected`, `clear_reboot_flag`, `request_power_off`) | Feeds BLE MSD advertising, Thread SRP `msd=` TXT, `allow_write()` low-battery guard, and boot screen. |
| SEC2 physical claim window & board crypto | [src/app/control.rs](src/app/control.rs): `CLAIM_WINDOW`, `NrfBoardCrypto`, `sec2_uid` | `CLAIM_WINDOW: od_device::security::BoardClaimWindow` over `CriticalSectionRawMutex<ClaimWindow>`, `&'static od_nrf::crypto::NrfCrypto` (initialized once via `od_nrf::crypto::init`), per-transport `NrfSeededRng` (`0xA5` BLE, `0x5A` Thread), `FICR.DEVICEID` UID | `button_task` (3 s hold), `usb_serial` (`CLAIM`), `od_device` SEC2 claim reservation/commit/release via `BoardCrypto::claim_window` | Implements `od_device::control::BoardCrypto` (`NrfHwAes` + `SoftwareP256`) for both BLE and Thread sessions with zero board `Cargo.toml` crypto flags (`OD-193`). |
| Config persistence, boot-health, LED pattern runner & BLE bonding | [src/app/control.rs](src/app/control.rs): `NrfBleHooks`, `NrfConfigPersistence`, `od_device_ble::SharedConfigPersistence`, `NrfThreadControl`, `BootConfig`, `boot_config_async`, `LED_PROGRAMS`, `LED_WAKE`, `run_led_patterns`, `stop_all_leds` ([src/app/monitor.rs](src/app/monitor.rs): `led_pattern_task`) | `ACTIVE_CONFIG_BUF` (4 KiB static), `PersistentConfigStore`, `NrfFlashRegion`, `BondRecency`, `ota_settled`, `config_loaded`, `has_wake_source`, `[Option<ActiveLedProgram>; 4]` | `boot_config_async`, `commit_config`, `clear_config`, `confirm_advertising_healthy`, `load_bonds`, `save_bond`, `note_bond_used` (all async flash ops serialized via `persistence_mutex` under `ble`+`thread`), `led_pattern_task` | `NrfBleHooks` is the sole owner of synchronous board runtime policy (`deep_sleep` returns `Err(DeepSleepError::Unsupported)` per `opendisplay_protocol.h:1019-1023`, `enter_dfu` -> `od_nrf::power::enter_uf2_bootloader()`, config-driven `led_activate`/`led_stop` via `LedFlashStepper` + `led_pattern_task` with explicit OFF handling, bounded finite termination, and `stop_all_leds()` before System OFF, `power_off`, `OD-199`); `NrfConfigPersistence` (BLE) and `NrfThreadControl` (Thread) both delegate to it. Commits/clears validated configs in ping-pong NVMC slots (inactive slot erased first on clear), persists up to 8 `ODBN` BLE bonds in the 2-sector A/B copy-forward journal (`0x000E_7000..0x000E_9000`, 85 slots/sector, LRU eviction), and confirms boot health + OTA after stable transport milestone. |
| Default EN04 board profile (stateless) | [src/en04.rs](src/en04.rs#L6-L113): `PANEL`, `BUTTON_PINS`, `DEFAULT_DISPLAY_BUS`, `build_en04_config` | Stateless constants + FlexTLV encoder | Boot fallback in `boot_config_async` & `ResolvedDisplayBus::from_blob_or_default` | Encodes default Seeed EN04 + `EP75_800X480_GEN2` config into boot-only `epd_stage` scratch and provides fallback `DisplayBusDefaults`. |
| Display pipeline & cross-transport device state | [src/app/mod.rs](src/app/mod.rs): `PanelIo`, `SHARED_COMMITTED_ETAG`, `init_shared_device`, `init_thread_device`, `run`, `run_thread_only` | `SHARED_DEVICE`, `THREAD_DEVICE` (`SharedDevice<1_048_576>`), `SharedDisplayPool` (when `ble`+`thread`), `FlexDisplaySink` (`OptionalSecondSpi` for runtime-optional dual-CS `CS2`) + static `FLEX_INFLATER: ConstStaticCell<BoundedZlibInflater>` | BLE (`od_device_ble::run_with_device_and_ota`), Thread (`thread::run_thread_server`), boot screen (`od_device::boot_screen::render_timed_boot_screen`) | Streams EPD frames via SPIM2 (`8 MHz` max, TX-only or full-duplex when `DataBus` configures `MISO`) + `NrfPanelPowerGate` (including `CS2` parking) with borrowed static inflater for compressed Flex modes/LUTs; arbitrates single physical panel between BLE and Thread via `SharedDisplayPool`. |
| Internal NVMC OTA sink & erase worker | [src/ota.rs](src/ota.rs#L22-L330): `OTA_SLOT`, `ERASE_REQUEST`, `ERASE_RESULT`, `erase_worker`, `mark_ota_booted`, `NrfOtaSink` | `OTA_SLOT: OtaSlotGuard`, `ERASE_REQUEST`/`ERASE_RESULT` signals, per-sink `OtaSlotLease`, `stage_base`/`stage_len`/`next_erase`/`staged_ready` | BLE (tag 1) / Thread (tag 2) `OtaSink` calls, `erase_worker` task, `confirm_advertising_healthy` / SMP `confirm` -> `mark_ota_booted` | Writes decompressed firmware to 448 KiB internal NVMC `DFU` slot (4 KiB paged + 256 B readback verify), separates `finish_staged` from `mark_staged_pending` / `confirm_running_image` / `image_boot_state` (`ota-smp`, default OFF) alongside `ota-rodie` (default ON). `load_ot_settings`/`save_ot_settings` are no-op/Unsupported on internal-NVMC builds. |
| OpenThread IPv6 TCP & SRP adapter (`feature = "thread"`) | [src/thread/mod.rs](src/thread/mod.rs) (init & composition), [src/thread/settings.rs](src/thread/settings.rs) (`init_ram_settings`, `run_settings_persist`), [src/thread/srp.rs](src/thread/srp.rs) (`SrpRegistrar`, `run_addr_and_srp`), [src/thread/session.rs](src/thread/session.rs) (`run_session_loop`) | `StaticCell`s (`SETTINGS_BUFS`, `OT_RESOURCES`, `SRP_RESOURCES`, `ENET_STATE`, `NET_RESOURCES`, `SERVER_BUFS`), `DiscoveryPublisherState`, `RadioCadence` | `run_thread_server` joins `enet_runner`, `net_runner`, `settings::run_settings_persist`, `srp::run_addr_and_srp`, and `session::run_session_loop` | Bridges `nrf-802154` + `openthread` + `embassy-net` into `od_device_net::serve_tcp_connection`. Manages SED poll cadence and SRP `_opendisplay._tcp` publishing. |
| Linker flash partition map | [memory.x](memory.x), [build.rs](build.rs) | `FLASH` (`0x0000_3000`, 444 KiB), `DFU` (`0x0007_2000`, 448 KiB), `BOOTLOADER_STATE` (`0x000E_2000`, 8 KiB), `_od_storage` (`0x000E_4000..0x000E_A000`, 24 KiB) | Build-time linker script | Must match [../nrf52-boot/memory.x](../nrf52-boot/memory.x) exactly. |

## Architecture Diagram

```mermaid
flowchart TD
    Main["main.rs (Boot, WDT, Irqs, MPSL, SDC)"]
    BoardHw["app/board_hw.rs (FlexTLV Pins, QSPI, SPIM2, EPD_STAGE, DormantSaadc)"]
    Mon["app/monitor.rs (mpsl_task, watchdog_task, usb_console_task, button_task, run_board_monitor)"]
    USB["usb_serial.rs"]
    Reset["reset_log.rs (.uninit.od_reset)"]

    subgraph App["app/{mod,control}.rs Composition Root"]
        Tel["TELEMETRY & CLAIM_WINDOW"]
        Cfg["NrfBleHooks -> NrfConfigPersistence / SharedConfigPersistence / NrfThreadControl"]
        Pool["SharedDisplayPool -> FlexDisplaySink (+ FLEX_INFLATER)"]
    end

    BLE["od-device-ble (nrf-sdc)"]
    Thr["thread/{mod,settings,srp,session}.rs -> od-device-net"]
    OTA["ota.rs (NrfOtaSink & erase_worker)"]
    ODNrf["od-nrf (SharedFlash, SharedHfclk, NrfPanelPowerGate, power/adc/temp/crypto)"]
    Panel["EN04 EPD (SPIM2 + Rail)"]

    Main --> BoardHw
    Main --> Mon
    Main --> Reset
    Main --> App
    Main --> OTA

    BoardHw --> ODNrf
    BoardHw --> Tel
    BoardHw --> Mon
    Mon --> USB
    Mon --> Tel
    Mon --> ODNrf
    USB --> Tel
    USB --> ODNrf

    App --> BLE
    App --> Thr
    BLE --> Pool
    Thr --> Pool
    BLE --> Cfg
    Thr --> Cfg
    BLE --> OTA
    Thr --> OTA

    Pool --> Panel
    Pool --> ODNrf
    Cfg --> ODNrf
    OTA --> ODNrf
    OTA --> Reset
```

## Protocol Path Differences & Lifecycles

### BLE vs Thread Adapter Mechanics
- **Shared policy** (frame/pipe decoding, SEC2 auth/claim rules, `PersistentConfigStore` recovery, `OtaSlotGuard` lease & erase-generation correlation, `SharedDisplayPool` arbitration, `DiscoveryPublisherState`, `RadioCadence`) lives in `od-device`, `od-device-ble`, and `od-device-net`.
- **BLE path** (`feature = "ble"`): runs `od_device_ble::run_with_device_and_ota` over `nrf-sdc`. Under `ble`+`thread`, `app::run` always wraps sink and persistence in `SharedDisplayPool` / `SharedConfigPersistence` so `run_with_device_and_ota` is monomorphized once and all async flash ops (`commit_config`, `confirm_advertising_healthy`, `load_bond`, `save_bond`) serialize cooperatively through one `NrfConfigPersistence` owner. Trial health confirmation (`confirm_advertising_healthy`) triggers after BLE advertising survives its stable window.
- **Thread path** (`feature = "thread"`): runs `thread::run_thread_server` over `nrf-802154` + `openthread` (`csl-receiver`, locally patched in `devices/vendor/openthread` for `is_csl_supported()` / `parent_average_rssi()`) + `embassy-net`. Supports IPv6 TCPv6 (`DEFAULT_TCP_PIPE_LIMITS`), using parent-aware Thread 1.3 CSL (`2 s` RX-only sample period, `60 s` keep-alive timeout, relaxed `40 ppm` / `±500 µs` timing via `apply_sleepy_mode` and re-evaluated on parent attach/roam in `srp::run_addr_and_srp`) when `ot.is_csl_supported()` is true, falling back explicitly to SED polling (`6 s` on battery / `3 s` on USB) against non-CSL parents, switching to active (`rx_on_when_idle = true`, `active_poll_ms`) during TCP uploads, and dropping back to sleepy before e-paper refresh via `ThreadHighEnergyGuard` / `ThreadRadioEnergy` (`od_device_net::cadence::RadioEnergyController`). In dual-mode BLE+Thread, Thread startup failure parks Thread without rebooting BLE; in Thread-only builds (`run_thread_only`), local transport readiness (`ready_flag` after IPv6 up + socket bind/accept poll) drives trial confirmation without requiring a border router, and startup failure reboots for rollback.

### Boot, OTA & Trial Confirmation Lifecycle

| Stage | Owner | Action / Failure & Stale Handling |
| --- | --- | --- |
| 1. Reset & hardware init | `main.rs`, `app/board_hw.rs` | `BOARD_CLOCKS` + `init_low_power_config_with_clocks` (bounded `LFXO` probe with `LFRC` fallback, `OD-195`), `reset_log::report_and_arm`, arm 120 s WDT (not petted yet), `configure_nvic_priorities`, QSPI NOR probe/DPD (`init_qspi_dfu`), start MPSL (`mpsl_lfclk_config`) + `usb_console_task`. MPSL failure reboots (after 10 s USB log if USB-powered). |
| 2. Config & telemetry boot | `app::boot_config_async`, `app/board_hw.rs` | Loads `PersistentConfigStore` (with boot-loop rollback) into `ACTIVE_CONFIG_BUF`, wires pins/SPIM2 (`SPI_BUS` `StaticCell`)/`DormantSaadc` via `wire_board_hardware`, takes initial battery/temp reading so `allow_write()` is live before radio start. |
| 3. Radio & WDT start | `main.rs`, `app/monitor.rs` | Harvests 32 B hardware TRNG seeds for auth/Thread via `od_nrf::crypto::init` before handing `RNG` to `nrf-sdc`; starts `watchdog_task` only after MPSL + SDC succeed; clears USB boot LEDs via `finish_boot_usb_leds`; joins `run_board_monitor` with `app::run` / `app::run_thread_only` under `ready.awake()`; renders timed boot screen and powers panel off. |
| 4. OTA staging | `ota::NrfOtaSink`, `erase_worker` | `begin` acquires RAII `OtaSlotLease` and requires `embassy-boot` `State::Boot`; `write_chunk` batches 4 KiB pages, waits for generation/offset-matched erase result (dropping stale responses), writes + 256 B readback-verifies; `abort` drains in-flight erase before releasing `OTA_SLOT`; `finish` calls `mark_updated()`. |
| 5. Stable-window confirmation | `NrfConfigPersistence::confirm_advertising_healthy` | Requires `allow_write()`. Marks `PersistentConfigStore` healthy (`mark_boot_healthy_async`) and cancels OTA rollback (`mark_ota_booted` with retries). |

## Invariants & Verification Evidence

| Invariant | Enforcement | Evidence / Gaps |
| --- | --- | --- |
| Storage region is 4 KiB aligned and >= 20 KiB (12 KiB config + 8 KiB A/B bond journal) | Linker `ASSERT` in [memory.x](memory.x#L28-L29) + `NrfFlashRegion::new` | Build-time linker check + runtime check. |
| Application IRQs stay strictly below MPSL (`P0`/`P4`) and `RTC2` (`P4`) | Explicit `set_priority(Priority::P5)` loop + `RTC2` `Priority::P4` in `configure_nvic_priorities` ([src/app/board_hw.rs](src/app/board_hw.rs)) | Startup code; inspectable at runtime via USB `DIAG`. Gap: no automated test. |
| Large buffers stay off async futures and task stacks | `StaticCell` in-place zeroing (`EPD_STAGE`, `SPI_BUS`, `ACTIVE_CONFIG_BUF`, `SETTINGS_BUFS`, `SERVER_BUFS`, etc.) in [src/app/board_hw.rs](src/app/board_hw.rs), [src/app/control.rs](src/app/control.rs), and `src/thread/` | Verified by `cargo xtask check-stacks`. |
| Cross-transport OTA slot & display exclusivity | `OtaSlotGuard`/`OtaSlotLease` ([src/ota.rs](src/ota.rs#L22-L278)) and `SharedDisplayPool` ([src/app/mod.rs](src/app/mod.rs)) | RAII leases + generation-tagged erase matching; lease state machine tested/proved in `od-device`. |
| Unconfirmed trial cannot overwrite its own rollback image in `DFU` | `NrfOtaSink::begin` rejects when `updater.get_state() != State::Boot` ([src/ota.rs](src/ota.rs#L202-L210)) | Runtime check before acquiring active session state. |
| Pairing keys never logged to USB console | `boot_info.boot_key` omitted from `format_boot_qr_url` in [src/app/mod.rs](src/app/mod.rs) | Code review invariant. |
| BLE bond persistence under `ble`+`thread` | `ConfigPersistence: BleRuntimeHooks` with required `load_bond`/`save_bond` under `feature = "bonding"`; `SharedConfigPersistence` forwards both through `persistence_mutex.lock().await` and rechecks `allow_write()` after lock acquisition; `NrfFlashRegion::{read_bond, write_bond}` await `SharedFlash` and `write_bond` rechecks `allow_write()` immediately before erasing | Verified by host integration tests in `crates/od-device-ble/tests/bond_persistence.rs` (save/reopen, replacement, mutex + flash contention, power drop during both lock waits, queued-save cancellation + recovery, storage failures, no key material in logs). Hardware-only gap: real MPSL timeslot erase/write and SoftDevice Controller reconnection are verified on hardware. |
| **Known gap — bare-metal test coverage** | No host unit tests or Kani proofs live directly in `devices/nrf52` | Core state machines (`PersistentConfigStore`, `OtaSlotGuard`, `SharedDisplayPool`, `ClaimWindow`, `DiscoveryPublisherState`, `ResolvedDisplayBus`) are tested/proved in `od-device` and `od-device-net`; board wiring is verified on hardware. |

## Remaining Board-Fixed Items (`OD-186`)

All SPI/EPD pins (`SCK`, `MOSI`, optional `MISO`, `CS`, optional dual-CS `CS2`, `DC`, `RST`, `BUSY`, SPI frequency), panel power rail, charger, power latch, SAADC battery (`AIN0..AIN7`), and digital inputs are resolved dynamically from FlexTLV. The following items remain board- or silicon-fixed by design:

- **Non-GPIO silicon pins**: `P0.00`/`P0.01` (`XL1`/`XL2` 32.768 kHz crystal), `P0.09`/`P0.10` (`NFC1`/`NFC2`), and `P0.18` (`nRESET`) are always reserved.
- **Bootloader & flash partition map**: Internal NVMC layout (`memory.x`, 444 KiB active / 448 KiB DFU) vs external QSPI DFU layout (`xiao-nrf52/memory.x`, 892 KiB active) is fixed at link time to match the paired stage-2 bootloader (`nrf52-boot` vs `xiao-nrf52-boot`).
- **External QSPI NOR pinout**: Under `cfg(od_board_qspi_dfu)` (`xiao-nrf52`), `P0.20..P0.25` are hardware-fixed to the XIAO `P25Q16H` QSPI NOR flash (missing flash is detected via JEDEC `0x9F` and logged without hanging). On generic `od-device-nrf52` builds (`not(od_board_qspi_dfu)`), `P0.20..P0.25` remain free in `pin_pool` unless `OD_DEVICE_FLAG_XIAO_INIT` is set in `SystemConfig` and those pins are unclaimed by `DisplayConfig`/`DataBus`.
- **Pre-config USB panic/boot status LEDs**: Early-boot and panic/HardFault USB-only status blinks still reference XIAO RGB LEDs (`P0.06`/`P0.26`/`P0.30`) before FlexTLV config is loaded; post-config LED blinks are gated on `OD_DEVICE_FLAG_XIAO_INIT` and unreserved pin checks.
