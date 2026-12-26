# `od-device-xteink-x4` Architecture

**Single source of truth** — The board wires [ESP power management](../od-esp32/ARCHITECTURE.md) and [device policy](../../crates/od-device/ARCHITECTURE.md). BLE and Wi-Fi share the physical panel and persistent configuration.

ESP32-C3 (`riscv32imc`) firmware binary for the Xteink X4 4.26" SSD1677 (`EP426_800x480`) e-paper device. Follow [AGENTS.md](AGENTS.md) and the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

This crate is a **board composition root** that wires ESP32-C3 peripherals and board-specific pin/panel definitions into shared platform and protocol crates: [`od-esp32`](../od-esp32/ARCHITECTURE.md), [`od-device`](../../crates/od-device/AGENTS.md), [`od-device-ble`](../../crates/od-device-ble/AGENTS.md), [`od-device-net`](../../crates/od-device-net/AGENTS.md) (optional `wifi` feature), `od-ota`, and `od-proto`. See also [partitions.csv](partitions.csv) and the [architecture specification](../../docs/specs/opendisplay_pure_rust_flutter_architecture_specification.md).

## Ownership Registry

| Responsibility / Resource | Authoritative Symbol & Source | Owned State | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Thin boot entry point, `BOARD_CLOCKS` init, panic reset | `main`, `BOARD_CLOCKS`, `panic` ([src/main.rs](src/main.rs)) | `&'static EspCrypto` (`od_esp32::crypto::init`), heap (`104 KiB` with `wifi`, `56 KiB` BLE-only) | `main` (boot init via `od_esp32::power::init_low_power_with_clocks(BOARD_CLOCKS)`) | Declares `BOARD_CLOCKS` (`InternalRcOnly`, `hf_xtal_ble_lp_fallback = true` since `GPIO1` is L1 button ladder); delegates dynamic FlexTLV pin/SPI2/ADC wiring to `app::board_hw`, spawns `app::monitor::board_monitor_task`, and launches `app::run` |
| Dynamic FlexTLV pinout, SPI2 DMA bus, EPD stage buffer & initial telemetry | `init_epd_stage`, `init_dma_buffers`, `wire_board_hardware`, `sample_initial_telemetry`, `resolve_power_and_latch`, `resolve_batt_adc`, `park_epd_cs_or_rst`, `init_busy_input` ([src/app/board_hw.rs](src/app/board_hw.rs)) | `SPI_BUS: StaticCell<Mutex<SpiDma>>`, `EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]>`, static DMA RX/TX buffers (`512 B` / `4 KiB`) | `init_epd_stage` / `wire_board_hardware` (boot init); `FlexDisplaySink` (SPI2 + `EPD_STAGE` after boot) | Resolves SPI2 (`SCK`/`MOSI`/optional `MISO`/frequency), EPD (`CS`/optional dual-CS `CS2`/`DC`/`RST`/`BUSY`), switched panel rail (`EspPanelPowerGate`), power latch/button (`miser::pins::PinNumber`, `OD-198`), USB sense, calibrated `ADC1` battery pin (`GPIO0..=GPIO4` + optional divider enable `PinNumber`), and FlexTLV digital buttons dynamically from FlexTLV (`DisplayConfig` `0x20` + `DataBus` `0x24` + `SystemConfig`/`PowerOption`/`BinaryInputs`), falling back to X4 defaults on factory boot |
| Board monitor, input polling, WDT, wake hooks & deep sleep | `board_monitor_task`, `register_hooks`, `wait_for_wake`, `sync_and_plan_hooks`, `poll_buttons_and_ladders`, `run_due_hooks`, `maybe_enter_deep_sleep`, `enter_power_off`, `WAKE_QUEUE`, `WAKE_OPPORTUNITY`, `notify_wake_opportunity`, `enqueue_wake_hook` ([src/app/monitor.rs](src/app/monitor.rs); re-exports in [src/main.rs](src/main.rs)) | `Option<ADC1>` + `Option<Esp32c3BattAdcPin>` + optional `batt_en` + optional X4 ladders (`GPIO1`/`2`), optional USB sense + `UsbWakeLock`, optional `pwr_btn`/`pwr_latch`/`sd_cs`, dynamic `epd_sleep_hold_pins`, up to 8 FlexTLV `ExtraDigitalButton`s, `TSENS`, `TIMG0` WDT, `DeepSleep`, `BoardInputPoller`, `IdleSleepTracker`, `AdaptivePollCadence`, `WakeScheduler<8>` | `board_monitor_task` (exclusive owner of WDT feed, ADC/TSENS sampling, `UsbWakeLock`, deep-sleep entry); any task may signal `WAKE_OPPORTUNITY` or push `WAKE_QUEUE` | Updates `TELEMETRY`, opens `CLAIM_WINDOW` on `BTN_CONFIRM` (or FlexTLV button 0), triggers `power_off_latch` / `enter_timed_deep_sleep` when `stay_awake` is false |
| Retained crash, reset-reason & OTA log | `reset_log::LAST`, `PENDING`, `report_and_arm`, `flush_latched_panic_to_usb`, `progress`, `erase`, `panic` ([src/reset_log.rs](src/reset_log.rs)); `panic` ([src/main.rs](src/main.rs)) | `LAST: [u32; 10]` in `RTC_FAST` persistent RAM (`magic`, OTA phase/offset, erase offset, `panicked`, 6 backtrace PCs) + `LPWR.STORE6/STORE7` always-on power-off crash latch + in-RAM `PENDING` replay snapshot | `panic`, `ota::EspOtaSink`, `report_and_arm` (swap-and-rearm at boot), `flush_latched_panic_to_usb` (1.5 s after USB attach) | Retains full 6-PC backtrace across SW/WDT resets, light sleep, and timed `DeepSleep` (`enter_timed_deep_sleep` keeps `RTC_FAST` powered, `OD-195`) in `RTC_FAST`, and retains top panic PC + OTA phase/offset across `power_off_latch` (where `RTC_FAST` powers down) in `LPWR.STORE6/7` (`0.0 uA` extra draw) until replayed over USB. Never used for control flow |
| Shared board telemetry & MSD/power notifications | `app::TELEMETRY`, `WIFI_MSD_CHANGED`, `WIFI_POWER_CHANGED`, `notify_msd_changed`, `notify_ble_msd_changed`, `notify_wifi_power_changed` ([src/app/mod.rs](src/app/mod.rs)) | `BoardTelemetry` (battery mV, temp, USB/charging, buttons, BLE link, BLE/IP transfer flags, reboot flag, power-off req) | `board_monitor_task` (calls `notify_msd_changed` on button/USB edges, `notify_ble_msd_changed` on routine battery/temp samples), `X4BleHooks`, `X4ConfigPersistence`, `SharedWifiControl`, `wifi::run_wifi_server` | Read by BLE advertising/MSD, Wi-Fi mDNS TXT & `DeviceControl`, boot screen, and deep-sleep veto (`stay_awake`) |
| Physical SEC2 claim window & crypto adapter | `app::CLAIM_WINDOW`, `sec2_uid`, `X4BoardCrypto` ([src/app/control.rs](src/app/control.rs)) | `od_device::security::BoardClaimWindow` over `CriticalSectionRawMutex<ClaimWindow>`, `&'static od_esp32::crypto::EspCrypto` | `board_monitor_task` (`CLAIM_WINDOW.open()` on `BTN_CONFIRM`); `X4BoardCrypto::claim_window` | Shared across BLE and Wi-Fi `DeviceControl`/`ConfigPersistence`; delegates `EspRngSource`, `EspHwAes`, and `SoftwareP256` to `od_esp32::crypto::EspCrypto` (and `EspHwSha256` to `EspOtaSink`) with zero software `aes`/`sha2` in flash (`OD-193`) |
| Config & bond persistence, boot-health & offline erase | `app::BootConfig`, `X4BleHooks`, `X4ConfigPersistence`, `SharedBlePersistence` (alias of `od_device_ble::SharedConfigPersistence`), `SharedWifiControl`, `PERSISTENCE_MUTEX` ([src/app/control.rs](src/app/control.rs), [src/app/mod.rs](src/app/mod.rs)) | `ACTIVE_CONFIG_BUF` (4 KiB frozen per boot), `Option<OfflineEraseFlash<EspFlashRegion>>`, `PersistentConfigStore`, `boot_loaded`, `ota_settled`, `committed_new_config` | `boot_config` (boot load); BLE & Wi-Fi serialized via `PERSISTENCE_MUTEX` under `wifi` (or direct `&mut` without `wifi`) | `X4BleHooks` is the sole owner of synchronous board runtime policy; `X4ConfigPersistence` (BLE) and `SharedWifiControl` (Wi-Fi) both delegate to it. Persists FlexTLV configs at `0x3F0000` and BLE bonds; confirms boot health + OTA validity offline in `confirm_advertising_healthy` |
| Display sink & cross-transport ETag coherence | `app::X4DisplaySink`, `SINK_POOL`, `SHARED_COMMITTED_ETAG`, `init_shared_device`, `init_wifi_device` ([src/app/mod.rs](src/app/mod.rs)) | `FlexDisplaySink` (SPI2 + optional dual-CS `OptionalSecondSpi` + `DC`/`RST`/`BUSY` + `EspPanelPowerGate` + `EPD_STAGE` + static `FLEX_INFLATER: ConstStaticCell<BoundedZlibInflater>`), `SharedDisplayPool` (under `wifi`), `SharedCommittedEtag`, `SHARED_DEVICE`, `WIFI_DEVICE` | `run_timed_boot_screen` (via `od_device::boot_screen::render_timed_boot_screen`), then `ble_peripheral_task` and `wifi_server_task` via `LeasedDisplaySink` RAII leases (under `wifi`) | Serializes EPD access across BLE and Wi-Fi with borrowed static inflater for compressed Flex modes/LUTs; shares committed ETag so deduplication stays coherent across transports |
| BLE host stack & peripheral tasks | `app::init_ble_stack_static`, `ble_runner_task`, `ble_peripheral_task` ([src/app/mod.rs](src/app/mod.rs)) | `HOST_RESOURCES: StaticCell<BleHostResources>`, `BLE_STACK: StaticCell<BleStack>` | `ble_runner_task` (controller I/O), `ble_peripheral_task` (`od_device_ble::run_peripheral_with_device_and_ota`) | Runs OpenDisplay BLE GATT/advertising/bonding/OTA; reboots on unexpected runner exit or fatal BLE error |
| Dual-slot OTA sink & rollback confirmation | `OTA_SLOT` (`StaticCell<OtaSlotGuard>` in [src/app/mod.rs](src/app/mod.rs)), `ota::EspOtaSink`, `ota::mark_ota_valid` ([src/ota.rs](src/ota.rs)) | `OTA_SLOT: StaticCell<OtaSlotGuard>` (zero `unsafe impl Sync`), per-transport `active_lease: Option<OtaSlotLease>`, erase cursor, 256 B stage cursor, `staged_ready` | `EspOtaSink` (`begin`/`write_chunk`/`finish`/`finish_staged`/`mark_staged_pending`/`confirm_running_image`/`image_boot_state`/`erase_staged`/`abort`) with tag `1` (BLE) or `2` (Wi-Fi); `mark_ota_valid` called from `confirm_advertising_healthy` and SMP `confirm` | Writes inactive `ota_0`/`ota_1` partition via `esp-bootloader-esp-idf`, records `reset_log` progress/erase offsets, separates staged flush from `OtaImageState::New` trial activation (for `ota-smp`), confirms `PendingVerify -> Valid`; feature-gated via `ota-rodie` (default ON) and `ota-smp` (default OFF) |
| Wi-Fi STA, TCP sessions & mDNS discovery (`wifi` feature) | [src/wifi/mod.rs](src/wifi/mod.rs) (`run_wifi_server`, `WifiActivityTracker`), [src/wifi/power.rs](src/wifi/power.rs) (`run_connection_loop`), [src/wifi/mdns.rs](src/wifi/mdns.rs) (`MdnsDriver`), [src/wifi/session.rs](src/wifi/session.rs) (`run_session_loop`, `SERVER_BUFS`) | `WifiController`, `WifiPowerPolicy`, `StackResources<5>`, `SERVER_BUFS` (~14 KiB), `RadioCadence`, `DiscoveryPublisherState` | `power::run_connection_loop` (link + modem-sleep power-save), `net_runner` (DHCPv4/IPv4), `session::run_session_loop` (TCP/mDNS) | Serves OpenDisplay TCP on `OPENDISPLAY_TCP_PORT` and mDNS `_opendisplay._tcp`; updates `TELEMETRY.set_ip_transfer_active` |
| Sleep diagnostics, RC calibration & leakage controls (`sleep-diagnostics`*) | `sleep_diagnostics::Reporter`, `CONNECTION`, `PAYLOAD`, `Trial`, `page`, `apply_and_readback_leak_pulls` ([src/sleep_diagnostics.rs](src/sleep_diagnostics.rs#L37-L605)) | `CONNECTION`, `PAYLOAD` (`Mutex<Cell<...>>`), `SleepClockState` (owning `CalibratedGuardState` on `InternalRc`), `rtc_margin::Estimator` (restored/persisted in `RTC_FAST` via `od-esp32`, `OD-195`), `LeakageSchedule`, `Trial` | `board_monitor_task` (`Reporter`), BLE connect hook (`ble_connection_changed`) | Publishes rotating 10-byte MSD diagnostic frames, tunes `esp_radio::ble::set_rc_margin`, serves `CMD_SLEEP_TRACE` pages |

### Intentional Protocol-Path Differences (BLE vs Wi-Fi)

- **Persistence & maintenance**: `SharedBlePersistence` (`od_device_ble::SharedConfigPersistence` over `X4BleHooks` + `PERSISTENCE_MUTEX`) shares the single `X4BleHooks` runtime contract with `X4ConfigPersistence` (including `dynamic-cpu-clock` speed boost on `on_ble_transfer_active`) and forwards boot-health confirmation (`confirm_advertising_healthy`), offline flash maintenance (`on_ble_offline`), BLE bond storage (`load_bond`/`save_bond`), and `sleep_trace`; `SharedWifiControl` exposes only `DeviceControl` (config commit, write safety, reboot/power-off, MSD/temperature). Both serialize `commit_config` through `PERSISTENCE_MUTEX`.
- **Radio coexistence**: Under `feature = "wifi"`, `wifi::run_wifi_server` maps both `WifiPowerState::HighPerformance` and `ModemSleepMin` to `PowerSaveMode::Minimum` (never `None`) so `esp-radio`'s software coex arbiter can time-share the 2.4 GHz radio with BLE.
- **Transport concurrency**: BLE and Wi-Fi each own a `SharedDevice<FRAME_CAPACITY>` sharing `SHARED_COMMITTED_ETAG`, while physical display access (`SINK_POOL`) and OTA slot writes (`OTA_SLOT`) are mutually exclusive via RAII leases (`LeasedDisplaySink`, `OtaSlotLease`).

## Architecture Diagram

```mermaid
flowchart TD
    Main["main (src/main.rs)"]
    BoardHw["app::board_hw (src/app/board_hw.rs: SPI2, EPD_STAGE, ADC1, FlexTLV pins)"]
    Monitor["app::monitor::board_monitor_task (src/app/monitor.rs)"]
    Telemetry["app::TELEMETRY & Signals"]
    Claim["app::CLAIM_WINDOW & X4BoardCrypto"]
    Persist["X4ConfigPersistence / PERSISTENCE_MUTEX"]
    SinkPool["FlexDisplaySink / SINK_POOL"]
    OtaSlot["OTA_SLOT (StaticCell<OtaSlotGuard>)"]
    ResetLog["reset_log (RTC_FAST + LPWR.STORE6/7)"]
    BleTasks["ble_runner_task & ble_peripheral_task"]
    WifiTask["wifi_server_task (conn_fut, net_runner, server_fut)"]
    Diag["sleep_diagnostics::Reporter (optional)"]
    Esp32["od-esp32 & ESP32-C3 HW / Flash"]

    Main -->|"wires pins, SPI2, ADC1"| BoardHw
    Main -->|"spawns"| Monitor
    Main -->|"app::run"| BleTasks
    Main -->|"app::run (wifi + creds)"| WifiTask
    BoardHw -->|"SPI2 DMA, EPD GPIOs, ADC1"| Esp32
    BoardHw -->|"initial batt, temp, usb"| Telemetry

    Monitor -->|"batt, temp, usb, buttons"| Telemetry
    Monitor -->|"BTN_CONFIRM"| Claim
    Monitor -->|"probe/guard hooks"| Diag
    Monitor -->|"WDT, ADC, TSENS, DeepSleep"| Esp32

    BleTasks -->|"link/xfer/MSD"| Telemetry
    BleTasks -->|"SEC2 auth/claim"| Claim
    BleTasks -->|"config, bonds, healthy/offline"| Persist
    BleTasks -->|"LeasedDisplaySink"| SinkPool
    BleTasks -->|"EspOtaSink (tag 1)"| OtaSlot

    WifiTask -->|"ip_transfer_active, MSD wait"| Telemetry
    WifiTask -->|"SEC2 auth/claim"| Claim
    WifiTask -->|"commit_config"| Persist
    WifiTask -->|"LeasedDisplaySink"| SinkPool
    WifiTask -->|"EspOtaSink (tag 2)"| OtaSlot

    Main -->|"report_and_arm / panic"| ResetLog
    OtaSlot -->|"progress / erase"| ResetLog
    Persist -->|"OfflineEraseFlash + mark_ota_valid"| Esp32
    SinkPool -->|"SPI2 DMA + EPD GPIOs"| Esp32
    OtaSlot -->|"ota_0 / ota_1 + otadata"| Esp32
```

## Stateful Lifecycles

| Flow | Init | Active / Legal Transitions | Failure, Cancellation, Stale Handling & Release |
| --- | --- | --- | --- |
| Boot, config & OTA confirmation ([src/app/control.rs](src/app/control.rs), [src/ota.rs](src/ota.rs#L71-L82)) | `boot_config()` loads `PersistentConfigStore` into frozen `ACTIVE_CONFIG_BUF`, opens `OfflineEraseFlash`, sets `TELEMETRY.reboot_flag = true` | BLE advertising survives stable window -> `confirm_advertising_healthy()` runs offline: marks boot healthy, reclaims inactive/failed sectors (unless `committed_new_config`), calls `ota::mark_ota_valid()` (`PendingVerify -> Valid`) | Flash load error falls back to encoded default X4 config without guessing an erasable sector. Low battery (`!allow_write()`) defers confirmation. `committed_new_config = true` blocks `inactive_sector()` reclamation until post-reboot verification |
| Dual-slot OTA write ([src/ota.rs](src/ota.rs#L162-L258)) | `EspOtaSink::probe_for_transport(tag)` discovers inactive slot size (`0` -> `Unsupported`) | `begin()` acquires `OTA_SLOT` lease & verifies `current_ota_state()` is `Valid`/`Undefined` -> `write_chunk()` stages 256 B chunks & erases 4 KiB sectors on demand -> `finish()` flushes tail & sets `OtaImageState::New` | Unconfirmed current slot returns `Busy` and drops lease via RAII. Offset mismatch returns `BadState`. Error in `finish()` or `abort()` resets cursors and drops `active_lease` |
| Deep sleep & power-off ([src/app/monitor.rs](src/app/monitor.rs)) | `IdleSleepTracker::new()`, `GPIO13` latch held HIGH at boot | `board_monitor_task` calls `poll_buttons_and_ladders`, `run_due_hooks`, and `maybe_enter_deep_sleep`; enters `enter_timed_deep_sleep` (with millisecond `Option<u64>` timer and fail-closed `UnwakeableDeepSleep` check, `HYP-05`) when `stay_awake == false` and timeout expires; enters `enter_power_off` -> `power_off_latch` on 3 s power-button hold or `CMD_POWER_OFF` | `stay_awake` vetoes deep sleep while USB powered, button active, BLE connected, or any BLE/IP transfer is active. Opportunistic wakes (`WAKE_OPPORTUNITY`) skip button/sleep ticks and preserve `next_poll_at` |
| Wi-Fi STA, TCP & mDNS ([src/wifi/mod.rs](src/wifi/mod.rs), [src/wifi/power.rs](src/wifi/power.rs), [src/wifi/mdns.rs](src/wifi/mdns.rs), [src/wifi/session.rs](src/wifi/session.rs)) | `WifiController` connects STA; `embassy-net` obtains DHCPv4; `MdnsDriver` binds mDNS | `power::run_connection_loop` transitions `WifiPowerPolicy` on USB/activity/grace; `session::run_session_loop` serves TCP and publishes mDNS via move-only `PublishToken` | Disconnect triggers 5 s reconnect loop. mDNS TX bounded to 50 ms; failed encode/send keeps dirty state for backoff retry |

## Invariants, Evidence, and Gaps

| Invariant | Enforcement | Evidence / Gap |
| --- | --- | --- |
| Inactive config rollback slot and OTA rollback slot are never erased before the newly booted image/config is confirmed | `X4ConfigPersistence::committed_new_config` guards `confirm_advertising_healthy`/`on_ble_offline` ([src/app/control.rs](src/app/control.rs)); `EspOtaSink::begin` rejects `PendingVerify`/`New` ([src/ota.rs](src/ota.rs#L179-L194)) | Core state machines tested in [`crates/od-device/src/storage.rs`](../../crates/od-device/src/storage.rs), [`crates/od-device/src/ota.rs`](../../crates/od-device/src/ota.rs), and [`crates/od-device-ble/src/offline_erase.rs`](../../crates/od-device-ble/src/offline_erase.rs); **gap**: board wiring verified on hardware only |
| Exclusive ownership of physical EPD sink and OTA slot across BLE and Wi-Fi | `SharedDisplayPool`/`LeasedDisplaySink` and `StaticCell<OtaSlotGuard>`/`OtaSlotLease` ([src/app/mod.rs](src/app/mod.rs), [src/ota.rs](src/ota.rs)) | RAII lease semantics tested & Kani-proved (`OtaSlotGuard` + `LocalOtaSlotGuard`) in [`crates/od-device/src/lease.rs`](../../crates/od-device/src/lease.rs) and [`crates/od-device/src/ota.rs`](../../crates/od-device/src/ota.rs); `!Sync` `LocalOtaSlotGuard` keeps `&'static OtaSlotGuard` `!Send` without `unsafe impl Sync` |
| Large buffers stay off async task stacks | `EPD_STAGE` (4 KiB), `SPI_BUS`, `ACTIVE_CONFIG_BUF` (4 KiB), `SERVER_BUFS` (~15 KiB), `FLEX_INFLATER` (~1.9 KiB `ConstStaticCell`) initialized in place ([src/app/board_hw.rs](src/app/board_hw.rs), [src/app/control.rs](src/app/control.rs), [src/app/mod.rs](src/app/mod.rs), [src/wifi/session.rs](src/wifi/session.rs)) | Verified via `cargo xtask check-stacks` and `unsafe` zero-init of `[u8; N]` arrays |
| No pairing key material emitted in boot logs | `format_boot_qr_url(..., None, ...)` logs only `key_on_screen` bool ([src/app/mod.rs](src/app/mod.rs)) | Code inspection; physical screen still receives `boot_key` when `SHOW_KEY_ON_SCREEN` is configured |
| `EspOtaSink` and `EspFlashRegion` do not corrupt concurrent flash ops despite `FLASH::steal()` | Single-core cooperative executor; neither holds flash across `.await` ([src/ota.rs](src/ota.rs#L33-L250)) | **Gap**: enforced by discipline and inspection, not by a shared flash mutex type |
| Mutually exclusive experimental sleep/leakage features fail at compile time | `compile_error!` guards ([src/sleep_diagnostics.rs](src/sleep_diagnostics.rs#L1-L32)) | Compile-time enforced across feature combinations |
| Wi-Fi power-save, mDNS discovery publication, and TCP session invariants | Delegated to `WifiPowerPolicy`, `DiscoveryPublisherState`, `serve_tcp_connection` ([src/wifi/power.rs](src/wifi/power.rs), [src/wifi/mdns.rs](src/wifi/mdns.rs), [src/wifi/session.rs](src/wifi/session.rs)) | Unit/integration tests and Kani proofs in [`crates/od-device-net/src/wifi_power.rs`](../../crates/od-device-net/src/wifi_power.rs) and [`crates/od-device-net/src/discovery_state.rs`](../../crates/od-device-net/src/discovery_state.rs); **gap**: no host tests in `od-device-xteink-x4` itself |

## Remaining Board-Fixed Items (`OD-186`)

All SPI2/EPD pins (`SCK`, `MOSI`, optional `MISO`, `CS`, optional dual-CS `CS2`, `DC`, `RST`, `BUSY`, SPI frequency), switched panel power rail (`SystemConfig.pwr_pin`), charger enable/state, power latch (`pwr_pin_2`/`pwr_pin_3`), calibrated `ADC1` battery pin (`GPIO0..=GPIO4` + optional divider enable), and digital buttons (`BinaryInputs`) are resolved dynamically from FlexTLV with X4 factory-boot fallbacks. The following items remain board- or silicon-fixed by design:

- **Non-GPIO silicon pins**: `GPIO18`/`GPIO19` (USB-Serial/JTAG `D-`/`D+`) are always reserved on ESP32-C3.
- **Early boot X4 latch/SD-CS pre-hold**: `GPIO13` (X4 power latch) and `GPIO12` (X4 microSD CS) are pulsed HIGH via PAC before flash config load so battery-powered X4 units do not lose power during boot; after config load both pins remain in `pin_pool` and can be reclaimed by non-X4 FlexTLV configs.
- **X4 analog resistor-ladder button thresholds**: `LADDER1_BANDS` (`GPIO1`) and `LADDER2_BANDS` (`GPIO2`) use X4-specific ADC thresholds (not yet represented in OpenDisplay FlexTLV); both pins are automatically skipped when claimed by a non-X4 FlexTLV config.
- **Partition table & bootloader layout**: ESP-IDF dual-OTA partition map (`partitions.csv`, `CONFIG_FLASH_OFFSET = 0x003F_0000`) is fixed at build/flash time.
