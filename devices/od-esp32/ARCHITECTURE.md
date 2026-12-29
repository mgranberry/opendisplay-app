# `od-esp32` Architecture

**Single source of truth** — The [power integration](src/lib.rs#L35-L111) configures the RTOS idle path. Board tasks express peripheral needs through the platform interfaces.

Shared `no_std` ESP32 / ESP32-C3 platform adapter crate for OpenDisplay firmware. Follow [AGENTS.md](AGENTS.md) and the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

`od-esp32` owns **OpenDisplay-specific ESP32 / ESP32-C3 adapters** (BLE controller/retention, NOR flash framing, `EspPanelPowerGate`, `init_low_power_with_clocks`, hardware TRNG/AES/SHA, and `epd` re-export), delegating non-e-paper silicon power-hygiene (`EspRtcFastWords`, `TIMG0` `XTAL32K` probe, PLL 80/160 MHz scaling, `UsbWakeLock`, `esp-rtos` auto light-sleep, pad-hold, deep sleep, ADC, and TSENS) to [`hypnos-esp`](https://github.com/mgranberry/miser/blob/main/crates/hypnos-esp/ARCHITECTURE.md) and hardware-agnostic policy to [`od-device`](../../crates/od-device/AGENTS.md), [`od-device-ble`](../../crates/od-device-ble/AGENTS.md), and [`od-crypto-rust`](../../crates/od-crypto-rust/AGENTS.md). See also the [architecture specification](../../docs/specs/opendisplay_pure_rust_flutter_architecture_specification.md) and primary consumer [`devices/xteink-x4`](../xteink-x4/ARCHITECTURE.md).

## Ownership Registry

| Responsibility / Resource | Authoritative Symbol & Source | Owned State | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| CPU retention, clock-tree `XTAL32K` detection, single `RtcWordBank` `RTC_FAST` arena & RTOS auto light sleep (`OD-195` / `HYP-05`) | `power::CPU_RETENTION`, `power::RTC_RETENTION_BANK`, `power::carve_rtc_slots`, `power::load_retained_clock_state`, `power::save_retained_clock_state`, `power::load_retained_margin_estimator`, `power::save_retained_margin_estimator`, `power::validate_rtc_retention_on_boot`, `power::low_power_clock_config_for_plan`, `power::detect_clock_tree_xtal32k`, `power::init_low_power_with_clocks`, `power::low_power_clock_config`, `power::init_low_power`, `power::start_rtos_with_auto_light_sleep` ([src/lib.rs](src/lib.rs#L35-L290)) | `CPU_RETENTION: CpuRetentionStorage` (reclaimed RAM, taken once), single shared `RTC_RETENTION_BANK: [u32; 25]` (100 B = 4-word `RtcClockRetention` + 21-word `Estimator`) in `rtc_fast, persistent` partitioned via `miser::retention::RtcAllocator` into non-overlapping `RtcSlotHandle`s over `EspRtcFastWords` (`RtcWordBank`), kept powered across `enter_timed_deep_sleep` via `rtc_fastmem_pd_en = false`, powered down in `power_off_latch` | `init_low_power_with_clocks` (delegates boot resolution to `od_device::power::resolve_boot_clocks`), `save_retained_clock_state`, `save_retained_margin_estimator`, `start_rtos_with_auto_light_sleep` | Board `main` & RC calibration reporter; delegates retention validation/commit and 2-phase boot clock resolution to `od-device`/`miser`, maps `SleepClockPlan` to `ClockConfig` (`RtcSlowClkConfig::Xtal32k` + `BleLpClkConfig::RtcSlow` under `xtal32k` feature vs `RcSlow` + `Xtal`), verifies `XTAL32K` oscillation via `TIMG0.RTCCALICFG` with `ClockTree` fallback to `RcSlow`, and starts `esp-rtos` idle light-sleep hook |
| Awake CPU divider switching | `power::set_awake_cpu_speed` ([src/lib.rs](src/lib.rs#L45-L65)) | Stateless adapter over `SYSTEM::regs().cpu_per_conf()` + HAL `ClockTree` | Board tasks (`xteink-x4` monitor / transfer hooks) | Switches CPU PLL divider between 80 MHz and 160 MHz while keeping 480 MHz PLL + 80 MHz APB live; updates ROM CPU frequency |
| USB light-sleep wake lock | `power::UsbWakeLock` ([src/lib.rs](src/lib.rs#L74-L99)) | `lock: Option<esp_hal::rtc_cntl::WakeLock>` | `UsbWakeLock::sync` | Board monitor task; inhibits automatic light sleep while USB VBUS is present so USB-Serial/JTAG stays responsive |
| GPIO pad-hold, mux, pull mapping, idle audit, handoff tokens, latch, charger & deep sleep | `hypnos`, `miser`, `power::{Boot, Clock, PreparedShutdown, PreparedSleep, Ready, StatelessReady, DeepSleepWakeContext, LatchedSleepLock, SleepLevel, SleepLock}`, `power::to_esp_pull`, `power::audit_idle_peripherals`, `power::set_pin_pad_hold`, `drive_pin_level`, `release_sleep_hold_pins`, `apply_sleep_hold_pins`, `apply_charger_enable`, `read_charge_state`, `hold_power_latch`, `park_pin_high`, `park_pin_low`, `power_off_latch`, `enter_timed_deep_sleep`, `reboot`, `set_power_pin`, `pulse_dff_latch` ([src/lib.rs](src/lib.rs#L1-L37)) | Stateless adapters over `LPWR::regs()`, `GPIO::regs()`, `IO_MUX::regs()`, `APB_SARADC::regs()`, `DeepSleep`, and `esp_hal::system::software_reset` | Board boot/monitor/shutdown paths | Executes policy produced by `od-device` (`SleepPinPlan`, `ChargerConfig`, `PowerLatchMode`) and consumes `PreparedShutdown` / `PreparedSleep` minted via `Ready::boot` / `Ready::boot_stateless`; `audit_idle_peripherals` performs a one-shot zero-overhead `IdleAuditReport` check of SPI2 pin-mux, `BUSY` `fun_ie`, and `TSENS_CTRL.PU` (`OD-192`); `drive_pin_level` routes reset-JTAG pads (`GPIO4..=7`) to `AlternateFunction::GPIO` (`FUNC_OUT_SEL=0x80`); arms active-LOW GPIO wakeup and optional RTC timer deadline |
| Panel power rail & SPI2 pin-mux gate | `power::EspPanelPowerGate` (`idle_audit_pins`) ([src/lib.rs](src/lib.rs#L315-L455)) | `powered: bool`, `rail: Option<PowerRailConfig>`, SPI/busy + optional `cs2_pin`/`miso_pin`, `saved_mux: Option<SavedSpiPinMux>` | `PanelPowerGate::power_on` / `power_off`, `with_cs2`, `with_miso` | `od_device::flex_epd::FlexDisplaySink`; snapshots & detaches `SPI2` `GPIO.FUNC_OUT_SEL_CFG` / `IO_MUX` on `SCK`/`MOSI`, disables `fun_ie` on `BUSY` (and `MISO`), and parks `CS`/`CS2`/`SCK`/`MOSI` LOW before cutting rail; restores rail, `BUSY` input, and `SPI2` mux on wake; exposes `idle_audit_pins()` for post-boot `audit_idle_peripherals()` |
| BLE controller & modem-sleep retention | `ble::BLE_RETENTION_MEMORY`, `ble::tx_power_from_dbm`, `ble::init_ble_controller_with_tx_power`, `ble::init_ble_controller` ([src/lib.rs](src/lib.rs#L397-L447)) | `BLE_RETENTION_MEMORY: RetentionStorage` (reclaimed RAM, taken once) | `init_ble_controller_with_tx_power` (boot only) | Board `main`; constructs `BleController` (`ExternalController<BleConnector, 20>`) with `modem_sleep = true` and mapped `TxPower` |
| Reserved NOR flash region (config + bond) | `storage::EspFlashRegion` ([src/lib.rs](src/lib.rs#L450-L580)) | `flash: Flash<'d, Blocking>`, `base_offset: u32` (4 sectors = 16 KiB) | `NorFlashRegion` (`0..3`) and `BondSector` (sector `3`) methods | `od_device::storage::PersistentConfigStore`, `od_device_ble::offline_erase::OfflineEraseFlash`; 4-byte-aligned DRAM reads/writes using `od_device::storage::WordProgram` |
| ADC averaging & ladder sampling | `adc::read_averaged`, `read_averaged_async`, `read_averaged_with_optional_enable_async`, `read_ladder_async`, `read_averaged_with_enable` ([src/lib.rs](src/lib.rs#L584-L720)) | Stateless adapters (async path holds temporary `WakeLock` during conversion) | Board boot & monitor tasks | Reads calibrated battery mV (with optional switched divider enable) or raw ladder counts; `read_ladder_async` fast-paths idle (`>= idle_threshold`) to 1 sample, otherwise averages `ADC_AVG_SAMPLES` (8) |
| Internal temperature sampling | `tsens::read_half_c` ([src/lib.rs](src/lib.rs#L689-L704)) | Stateless adapter over `TemperatureSensor` | Board monitor task | Returns rounded 0.5 °C `i16` for OpenDisplay MSD |
| Single-init platform crypto singleton, BLE SMP HW hook & hardware adapters (`OD-193`) | `crypto::init`, `EspCrypto`, `__od_trouble_aes128_encrypt_block`, `EspRngSource`, `EspHwAes`, `EspHwSha256`, `EspHwSha256Ref`, `EspHwEcc` ([src/crypto.rs](src/crypto.rs)) | `StaticCell<EspCrypto>` + `GLOBAL_AES` (`EspHwAes` `RefCell<Aes>`, `EspHwSha256` `RefCell<ShaDigest>` + `dirty: Cell<bool>`, `SoftwareP256` on C3/S2/S3 or `EspHwEcc` on C2/C5/C6/H2) | `crypto::init(aes, sha)` once at boot; `EspRngSource::fill_bytes`, `BlockCipher128::encrypt_block`, `__od_trouble_aes128_encrypt_block`, `OtaHasher::{reset, update, finalize}`, `P256Provider` | Chip feature (`esp32c3`, future `esp32c6`/`esp32c2`/`esp32s3`) selects exact silicon crypto at compile time across OpenDisplay, `trouble-host` BLE SMP, and OTA with zero `aes` or `sha2` crates in ESP32-C3 flash and zero crypto flags in board `Cargo.toml`s |
| EPD driver re-export | `pub use od_device::epd;` ([src/lib.rs](src/lib.rs#L582)) | Delegated (none) | Delegated to `od-device` | Re-exports `od_device::epd` for ESP32 board crates |

## Architecture Diagram

```mermaid
flowchart LR
    Board["Board Crate (e.g. xteink-x4)"]
    OdDev["od-device (policy, storage, flex_epd)"]
    OdBle["od-device-ble (OfflineEraseFlash, ExternalController)"]
    OdCrypto["od-crypto-rust (RustCryptoBackend, CCM/CMAC)"]

    subgraph EspCrate["od-esp32"]
        Power["power (clocks, UsbWakeLock, pad-hold, deep sleep, EspPanelPowerGate)"]
        Ble["ble (BLE_RETENTION_MEMORY, init_ble_controller*)"]
        Storage["storage::EspFlashRegion (3 config + 1 bond sectors)"]
        AdcTsens["adc & tsens (WakeLock-guarded SAR, TSENS)"]
        Crypto["crypto (EspRngSource, EspHwAes, HW/SW parity)"]
    end

    Hal["esp-hal / esp-rtos / esp-radio / esp-rom-sys"]

    Board -->|"boot, sleep, latch, divider"| Power
    Board -->|"BT peripheral + TX dBm"| Ble
    Board -->|"FLASH + base_offset"| Storage
    Board -->|"ADC1 / TSENS"| AdcTsens
    Board -->|"AES / RNG"| Crypto

    OdDev -.->|"SleepPinPlan, ChargerConfig, PanelPowerGate"| Power
    OdDev -.->|"NorFlashRegion, BondSector, WordProgram"| Storage
    OdBle -.->|"OfflineEraseFlash"| Storage
    Ble -->|"ExternalController"| OdBle
    Crypto -->|"RandomSource, BlockCipher128"| OdCrypto

    Power --> Hal
    Ble --> Hal
    Storage --> Hal
    AdcTsens --> Hal
    Crypto --> Hal
```

## Stateful Lifecycles

| Component | Init | Active Transitions | Release / Reset / Failure |
| --- | --- | --- | --- |
| `CPU_RETENTION` & `BLE_RETENTION_MEMORY` ([src/lib.rs](src/lib.rs#L35-L410)) | Zeroed in reclaimed RAM at boot | Taken once by `start_rtos_with_auto_light_sleep` and `init_ble_controller_with_tx_power` | Never returned. `start_rtos_with_auto_light_sleep` falls back (`cpu_pd = false`) on error; calling `init_ble_controller*` twice panics on `.take().unwrap()` |
| `UsbWakeLock` ([src/lib.rs](src/lib.rs#L74-L99)) | `new()` (`lock: None`) | `sync(true)` acquires `WakeLock`; `sync(false)` drops it; repeated same-state calls are no-ops | Dropping `UsbWakeLock` releases the inner `WakeLock` automatically |
| `EspPanelPowerGate` ([src/lib.rs](src/lib.rs#L229-L415)) | `new(rail, pins, initially_powered)` | `power_on()` (if `Some(rail)` and `!powered`): enables rail -> waits `PANEL_RAIL_WAKE_SETTLE_MS` -> enables `BUSY` `fun_ie`, restores `CS`/`CS2` HIGH, `SCK`/`MOSI` LOW, restores `SPI2` `IO_MUX`/`FUNC_OUT_SEL_CFG` -> `powered = true`. `power_off()`: snapshots `SPI2` mux, disables `BUSY`/`MISO` `fun_ie`, detaches `SCK`/`MOSI` to simple GPIO output, drives `CS`/`CS2`/`SCK`/`MOSI` LOW -> waits 1 ms -> disables rail -> `powered = false` | When `rail` is `None`, all methods are no-ops; `switches_power_rail()` returns `false` |
| `EspFlashRegion` ([src/lib.rs](src/lib.rs#L456-L580)) | `new(flash, base_offset)` validates 4 KiB alignment and `base_offset + 16 KiB <= capacity` | `read` / `write` / `erase_sector` bound-checked to sectors `0..STORE_SECTORS`; `*_bond` bound-checked to sector `3` (`BOND_SECTOR_INDEX`) | Out-of-bounds or unaligned requests return `Err(FlashError::OutOfBounds \| NotAligned)` without issuing ROM flash ops |

## ESP32\* Hardware Crypto Capability Matrix (`OD-184`, `OD-193`)

Each chip feature (`esp32c3`, future `esp32c6`/`esp32s3`/`esp32c2`) automatically selects hardware crypto inside `od-esp32` and compiles zero software crypto (`aes`, `sha2`, `p256`) where silicon hardware acceleration exists:

| Chip | TRNG (`esp_hal::rng`) | HW AES-128 | HW SHA-256 | HW ECC P-256 | Active Board Crate |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **ESP32** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | No (`SoftwareP256`) | — |
| **ESP32-S2** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | No (`SoftwareP256`) | — |
| **ESP32-S3** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | No (`SoftwareP256`) | — |
| **ESP32-C2** | Yes (always on) | **No** (`SoftwareAes128`) | Yes (`SHA`, zero `sha2` crate) | Yes (`EspHwEcc`, zero `p256` crate) | — |
| **ESP32-C3** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | **No** (`SoftwareP256`, zero ECC compiled) | `devices/xteink-x4` (`features = ["esp32c3"]`) |
| **ESP32-C5** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | Yes (`EspHwEcc`, zero `p256` crate) | — |
| **ESP32-C6** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | Yes (`EspHwEcc`, zero `p256` crate) | — |
| **ESP32-H2** | Yes (always on) | Yes (`AES`, zero `aes` crate) | Yes (`SHA`, zero `sha2` crate) | Yes (`EspHwEcc`, zero `p256` crate) | — |

## Invariants, Evidence, and Gaps

| Invariant | Enforcement | Evidence / Gap |
| --- | --- | --- |
| Flash accesses stay within the 4 reserved sectors (`base_offset..base_offset + 16 KiB`) and are 4 KiB aligned at `new()` | Checked arithmetic in `EspFlashRegion::new`, `bond_addr`, `NorFlashRegion::{read, write, erase_sector}` ([src/lib.rs](src/lib.rs#L465-L579)) | Code inspection only; **gap**: no host unit tests or Kani proofs in `od-esp32` (target-only `no_std` crate) |
| Flash ROM writes are 4-byte aligned, reside in internal DRAM, and never span a 64-byte boundary | `EspFlashRegion::program_at` stages through local `[u32; 16]` and `od_device::storage::WordProgram::first` ([src/lib.rs](src/lib.rs#L502-L523)) | `WordProgram` chunking is tested in `od-device` ([crates/od-device/src/storage.rs](../../crates/od-device/src/storage.rs)); **gap**: `unsafe { self.flash.write(...) }` and `erase` are verified on hardware only |
| Compile-time hardware AES-128 & SHA-256 selection and zero-SW-crypto flash policy (`OD-193`) | `esp32c3` feature in [Cargo.toml](Cargo.toml) omits `sw-aes` and `sw-sha256`; `crypto::init` binds `EspHwAes` & `EspHwSha256` and wires `__od_trouble_aes128_encrypt_block` for `vendor/trouble-host`; `tools/deicide` (`OD193-CRYPTO`) enforces zero software `Sha256`/`SoftwareAes128` or scattered flags | Verified via `cargo tree` (`aes` and `sha2` completely absent on `xteink-x4`), `nm` (zero `aes::soft::*` / `SoftwareAes128` / `sha2::` symbols in `od-device-xteink-x4`), and `tools/deicide` |
| `EspHwAes` non-reentrant `RefCell` borrow safety | `RefCell<Aes<'d>>` panics on reentrant borrow ([src/crypto.rs](src/crypto.rs#L48-L65)) | Safe on single-core cooperative Embassy executors without ISR callers; **gap**: would panic if called from an interrupt or multi-core context |
| Async ADC keeps SAR powered across light sleep | Local `WakeLock::new()` guard in `adc::sample_async` ([src/lib.rs](src/lib.rs#L646-L658)) | RAII drop guard; **gap**: verified on hardware only |
| `enter_timed_deep_sleep` `LPWR::steal()` does not alias active `LowPower` users | Steal occurs immediately before `deep_sleep.deep_sleep()` (`-> !`) ([src/lib.rs](src/lib.rs#L368-L374)) | Audited by inspection; **gap**: no compile-time proof preventing a caller from holding a separate `LowPower` handle |

## Dynamic Pinout vs. Silicon/Board-Fixed Boundaries (`OD-186`)

`od-esp32` primitives accept all GPIO/SPI/EPD/rail/charger/latch/ADC pins dynamically from FlexTLV-resolved configs (`od_device::config::{ResolvedDisplayBus, DevicePowerConfig}`), including optional dual-CS (`cs2_pin`), optional switched battery divider enable (`read_averaged_with_optional_enable_async`), and optional latch/SD-CS/wake-button handles in `power_off_latch` and `enter_timed_deep_sleep`. Items that remain silicon- or board-fixed live in the board crate: USB-Serial/JTAG pins (`GPIO18`/`19` on ESP32-C3), ESP-IDF partition table / bootloader layout, and board-specific analog resistor-ladder thresholds not yet encoded in FlexTLV.
