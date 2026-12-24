# New Device / Silicon Bring-Up Checklist

Authoritative contract checklist for adding a new board crate or silicon family (`od-nrf54`, SoluM `EFR32BG22`, `ESP32-C6`/`S3`, `Telink`, etc.) on top of `od-device`.

Keep policy in `od-device` (`od-device-ble`, `od-device-net`) and keep the platform/board crate limited to HAL adaptation, linker layout, and composition.

## Responsibility Boundary: `od-device` vs. Platform/Board Crates

To prevent policy drift, duplicate bugs, and power regressions across boards, every responsibility has one layer that owns it:

| Concern | Owns It: `od-device` (Device Level) | Owns It: Platform (`od-nrf`, `od-esp32`, `od-efr32`) & Board Crates |
| :--- | :--- | :--- |
| **Protocol, security & transfer state** | `TransferMux`, `ConnectionSecurity`, `ClaimWindow`, `CommandOutcome`, `OtaReceiver`/`SmpOtaReceiver`, `OtaSlotGuard`/`OtaSlotLease`, `SharedDisplayPool` | Wire framing adapter (`ble`/`net`) and flash/display trait impls; never re-implement auth, claim, or slot-arbitration state machines |
| **Config & pin resolution** | FlexTLV parsing (`DevicePowerConfig`, `PinReservationSet`, `ResolvedDisplayBus`, `SleepPinPlan`), conflict/range validation, `PersistentConfigStore` boot-loop rollback | Provide `HW_RESERVED_PINS`, `MAX_PIN`, board fallback defaults, and `NorFlashRegion`/`AsyncNorFlashRegion` |
| **Peripheral dormancy & power** | `DormantPeripheral<P, H>`, `PeripheralDormancy<P>`, `ActivePeripheral`, `IdleAuditReport`/`IdleLeakFlags`, `PanelPowerGate` trait, `BatterySamplerPolicy`, `BoardTelemetry`, `WakeScheduler` | Silicon-specific `enter_dormant`/`wake` register sequences (`Dormant*` constructors enforced by `tools/deicide` `OD192-DORMANT`), one-shot `audit_idle_peripherals()` register probes, `PSEL`/GPIO-mux detach, silicon errata (e.g., nRF52840 Anomaly 122), DC/DC & clock ownership (`SharedHfclk`, `UsbWakeLock`) |
| **Boot screen & telemetry policy** | `run_guarded_timed_boot_screen`, `render_timed_boot_screen`, `is_battery_safe_for_write_for`, `TEMPERATURE_INTERVAL_SECS`, `telemetry_sample_interval_ms` | Read raw ADC/temp/VBUS/charger hardware and feed `BoardTelemetry`; keep routine sensor updates off heavy IP re-registrations |
| **Crypto** | `BoardCrypto` trait, compile-time `sw-aes` / `sw-sha256` / `sw-p256` feature gates (host & chips lacking HW only) | Compile-time-bound hardware TRNG/AES/SHA/ECC drivers — **never link software crypto crates into flash where silicon acceleration exists** (hardware dictates support; no runtime boot crypto self-tests) |
| **Crash diagnostics, bootloader & memory map** | `OtaPartitionSummary`, `OtaConfirmOutcome` | Linker scripts (`memory.x`), stage-2 bootloader peripheral teardown before `bl.load()`, WDT arming, retained RAM crash/reset log (`reset_log` / `RTC_RAM` / `BURAM`) matching linker bounds |

```mermaid
flowchart LR
    subgraph OdDevice["od-device (Shared Device Policy & RAII Contracts)"]
        Proto["TransferMux / ConnectionSecurity / ClaimWindow"]
        Cfg["FlexTLV Config / ResolvedDisplayBus / PersistentConfigStore"]
        Pwr["DormantPeripheral / PanelPowerGate / BatterySamplerPolicy / BoardTelemetry"]
        Epd["FlexDisplaySink / BootScreen / OtaReceiver + OtaSlotGuard"]
    end

    subgraph Platform["Platform & Board Crates (od-nrf / od-esp32 / od-efr32 / board)"]
        Hal["HAL Drivers + Dormancy Hooks (QSPI/SAADC/SPIM/SPI2/TSENS)"]
        Mux["Pin Muxing, Power Rail, Errata, DC/DC & Single-Owner Clocks"]
        Flash["Linker Map (memory.x), NorFlashRegion, WDT & Retained Crash Log"]
        Crypto["Compile-Time HW TRNG / AES / SHA / ECC (Zero SW Crypto in Flash)"]
    end

    Proto --> Crypto
    Cfg --> Flash
    Pwr --> Hal
    Pwr --> Mux
    Epd --> Hal
    Epd --> Flash
```

## 1. Crate Structure & Documentation
- [ ] Create crate-root `AGENTS.md` (linking the root [AGENTS.md](../../AGENTS.md) and [od-device/AGENTS.md](AGENTS.md)) and `ARCHITECTURE.md` with an Ownership Registry, Mermaid diagram, stateful lifecycles, and verified idle hardware states for every peripheral.
- [ ] Align linker/partition layout (`memory.x` / partition table) with the stage-2 bootloader or vendor AppLoader so active app, DFU staging, config store (`3 × 4 KiB`), bond journal, and any radio settings sectors are strictly disjoint. Any peripheral touched by a stage-2 bootloader (e.g., external `QSPI`) must be dropped/deactivated (with silicon errata applied) before jumping to the application.

## 2. Core `od-device` Contracts
- [ ] **Config & pin resolution (`src/config.rs`)**: Resolve SPI/EPD bus (`ResolvedDisplayBus`), power rail, charger, power latch, battery ADC, and digital inputs dynamically from FlexTLV (`0x01`/`0x04`/`0x20`/`0x24`/`0x25`/`0x26`) using `PinReservationSet<const N: usize>` so conflict-resolution ordering stays identical across boards — reserve only silicon-fixed non-GPIO or bootloader-fixed flash pins.
- [ ] **Boot screen orchestration (`src/boot_screen.rs`)**: Call `run_guarded_timed_boot_screen(sink, &TELEMETRY, display, info, now_us)` instead of duplicating low-battery checks or `set_epd_refresh_active` toggles, then call `sink.power_off_idle().await` and log the platform's one-shot `audit_idle_peripherals()` (`IdleAuditReport`).
- [ ] **Board `app/control.rs` boundary**: Reuse `BoardTelemetry`, `BoardClaimWindow`, `BoardCrypto`, `PersistentConfigStore`, and `SharedConfigPersistence` directly. Keep the thin board-specific `app/control.rs` adapter local (flash persistence sync vs. async adapter, console logging macro, silicon UID read, optional sleep diagnostics); do **not** add an extra generic `BoardRuntime` wrapper unless a 3rd board family (`nRF54` / `EFR32BG22`) duplicates identical non-trivial hooks (`OD-192`).
- [ ] **Persistent config & boot-loop recovery (`src/storage.rs`)**: Back `PersistentConfigStore` with a `NorFlashRegion` / `AsyncNorFlashRegion`. Call `mark_boot_healthy*` only after the primary transport survives its stable advertising/ready window; never reclaim the rollback slot before then.
- [ ] **Display & power gate (`src/flex_epd.rs`)**: Wire `FlexDisplaySink` with a board `PanelPowerGate` whose `power_off()` disables the SPI peripheral, disconnects its pin mux (`PSEL` / GPIO matrix / route), parks `CS`/`CS2`/`DC`/`RST`/`SCK`/`MOSI` safely, disconnects `BUSY` input buffer, and then cuts the switched rail.
- [ ] **Crypto & SEC2 claim (`src/control.rs`, `src/security/`)**: Implement `BoardCrypto` with hardware TRNG seeding and **compile-time-selected** hardware crypto (`AES`, `SHA-256`, `ECC P-256`) wherever the chip has silicon support — disable software crypto features (`sw-aes`, `sw-sha256`, `sw-p256`) so software cipher crates are excluded from firmware flash (hardware dictates support; no on-chip boot crypto self-tests). Provide a unique device UID and bind `BoardClaimWindow` to a physical button/gesture (never log pairing keys).
- [ ] **OTA (`src/ota.rs`)**: Implement `OtaSink` gated by `OtaSlotGuard`/`OtaSlotLease`, with 4 KiB staging + readback verification, build-unique `running_image_hash`, and a guard rejecting new OTA starts while an unconfirmed trial image still needs its rollback slot.
- [ ] **Multi-transport arbitration (`src/lease.rs`, `src/transfer_mux.rs`)**: When running concurrent transports (e.g., BLE + Thread/Wi-Fi), share one `SharedDisplayPool` and one serialized config/bond persistence owner; keep large async dispatchers monomorphized once.

## 3. Power, Sleep & Peripheral Dormancy
- [ ] **GPIO init, safe pin parking & leakage hygiene**: Before config loads, hold any board power-latch (`pwr_pin_2`) and external flash/SD `CSN` pins at their safe inactive levels so battery units stay latched and external chips don't float; keep status LEDs off when off USB, and unconditionally turn off + disconnect (`Input/Disconnect`) any early-boot USB status LEDs once startup completes regardless of runtime FlexTLV flags. Drive switched `pwr_pin` rails to their inactive level immediately upon resolution, park switched-rail EPD pins LOW (or standard idle levels on always-on rails), disconnect input buffers on unused/unpowered pins (e.g., `BUSY` when rail is off, unused GPIOs in System OFF), and apply `sleep_hold_pins` / pad-hold before deep sleep.
- [ ] **Static peripheral dormancy (`src/power.rs`) & `OD192-DORMANT`**: Every long-lived / `'static` HAL peripheral whose `Drop` performs low-power teardown (`Qspi`, `Spim`, `Saadc`, `Iadc`, `Usart`, `Tsens`, `Twim`, `Uarte`) must either be constructed-and-dropped per use, gated by `PanelPowerGate`, or constructed via a platform `Dormant*` constructor returning `od_device::power::DormantPeripheral<P, H>` (raw `Qspi::new`/`Saadc::new` in board crates are rejected by `tools/deicide` `OD192-DORMANT`). Inspect the HAL's `new()` vs. `Drop` source (including analog mux `PSELP = NC` disconnect on ADCs and silicon power-down errata), add a one-shot `audit_idle_peripherals() -> IdleAuditReport` probe, and record the verified idle register state (`ENABLE=0`, `PSEL=0xFFFFFFFF`, `DPMEN=1`, errata) in `ARCHITECTURE.md`.
- [ ] **Clocks & regulators (`src/power/clocks.rs`, `OD-195`)**: Enable DC/DC buck regulator(s) where hardware supports them. Give high-frequency crystal/PLL clocks (`HFXO` / PLL) a single refcounted owner (e.g., `SharedHfclk` over MPSL or RTOS `WakeLock`) — never leave `HFXO` started behind the radio stack's back. Declare `BOARD_CLOCKS: od_device::power::BoardClocks` (`InternalRcOnly` vs `ProbeExternalXtal32k`) and initialize through the family helper (`od_esp32::power::init_low_power_with_clocks` / `od_nrf::power::init_low_power_config_with_clocks` + `mpsl_lfclk_config`), routing any RC calibration state and `WakeScheduler` RC-cal hook gating through `SleepClockState` / `SleepClockPolicy` and persisting `RtcClockRetention` / `RtcMarginRetention` via `RtcWordStorage` across deep sleep. **Before passing an external 32.768 kHz crystal config into a HAL `init()`** (e.g. `embassy_nrf::init` with `LfclkSource::ExternalXtal`, `esp_hal::init` with `XTAL32K`), inspect the HAL's `init()` source for unbounded oscillator spinloops (`while events_lfclkstarted == 0 {}`) and run a bounded hardware probe (or `ClockTree` oscillation check with fallback) so crystal-less or faulty-crystal boards fall back cleanly to internal RC instead of hanging at boot. Example **XIAO ESP32C3** preset: `BoardClocks { lfclk: ProbeExternalXtal32k { xtal_accuracy_ppm: 50, rc_accuracy_ppm: 500, reserved_pins: Some((0, 1)), probe_timeout_ms: 250 }, hf_xtal_ble_lp_fallback: true }` (paired with `od-esp32/xtal32k` and `ESP_HAL_CONFIG_USE_XTAL32K=true` in `.cargo/config.toml` so `esp-hal` reserves `GPIO0`/`GPIO1` and activates `XTAL32K` in `ClockTree`).
- [ ] **Wake sources**: Use low-power edge/level wakes (`PORT`/`SENSE`, `LPCOMP`, `EM4WU`, RTC/ULP) instead of high-accuracy clocked GPIO channels or busy-polling loops; gate USB/debug consoles on VBUS detection.
- [ ] **Battery & telemetry (`src/power.rs`)**: Take an initial battery + temperature reading before starting radios so `BoardTelemetry::allow_write()` guards flash/EPD writes from the first connection. Use `BatterySamplerPolicy` (idle-OCV holdoff + median/EMA) and keep routine sensor updates from waking heavy network registrations (e.g., Thread SRP).
- [ ] **Watchdog & crash diagnostics**: Arm a low-power hardware WDT (paused under debugger) only after core radio/transport init succeeds; retain crash/panic/OTA-progress diagnostics in uninitialized/backup RAM (`reset_log` / `BURAM` / `RTC_RAM`) without blocking battery reboots.
- [ ] **Stack & RAM hygiene**: Place large buffers (DMA staging, config blobs, socket/radio pools, zlib inflater) in `StaticCell` initialized in place rather than on task stacks or inside `join(...)` futures.

## 4. Verification Before Sign-Off
- [ ] Build all Cargo feature combinations (`--no-default-features`, default, optional transport/diagnostic features) with zero warnings, and run `cargo fmt`, `cargo clippy`, `cargo xtask sync-spec --check`, and `tools/deicide`.
- [ ] Check task stack headroom (`cargo xtask check-stacks` where supported).
- [ ] Hardware-verify on battery (not just USB): boot screen + `power_off_idle()`, `od info`, full + partial/fast image upload, FlexTLV config commit + reboot, OTA + rollback survival, and a multi-hour battery-only idle voltage slope check against the expected quiescent floor.
