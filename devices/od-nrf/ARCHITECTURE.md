# `od-nrf` Architecture

**Single source of truth** — [SharedHfclk](src/hfclk.rs) owns the application clock request. Consumers hold leases. [TimeslotFlash](src/timeslot_flash.rs) owns the in-flight NVMC operation.

Shared `no_std` Nordic nRF52840 hardware platform library ([Cargo.toml](Cargo.toml)). Delegates non-e-paper silicon power-hygiene, clock probing, GPIO/System OFF, dormant QSPI/SAADC, `LPCOMP`, `SharedHfclk`, and `TimeslotFlash` primitives to [`hypnos-nrf`](https://github.com/mgranberry/miser/blob/main/crates/hypnos-nrf/ARCHITECTURE.md), while retaining OpenDisplay adapters (`NrfFlashRegion`, `NrfPanelPowerGate`, `temp`, `ble`, `crypto`, and `ota`).

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Related crates and docs:
- Board firmware consumers: [nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md), [xiao-nrf52/ARCHITECTURE.md](../xiao-nrf52/ARCHITECTURE.md)
- Shared device/transport policy contracts: [od-device/AGENTS.md](../../crates/od-device/AGENTS.md), [od-device-ble/AGENTS.md](../../crates/od-device-ble/AGENTS.md)

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers & External Effects |
| --- | --- | --- | --- | --- |
| Internal NVMC timeslot flash driver | [src/timeslot_flash.rs](src/timeslot_flash.rs#L65-L185): `TimeslotFlash`, `STATE`, `timeslot_session_callback` | Singleton `NVMC` ownership, `taken`, `active_session`, `operation: FlashOp`, 512 B `write_buf`, `waker`, `result`, MPSL timeslot structs | `TimeslotFlash::take` / `do_op` (thread mode), `timeslot_session_callback` (P0/P4 MPSL IRQ) via `IrqFreeRawMutex` (`PRIMASK`) | Wrapped in `SharedFlash` for `NrfFlashRegion` and `embassy-boot` OTA sinks. Executes NVMC partial page erases & 32-bit word writes inside MPSL timeslots; restores `NVMC.CONFIG = Ren`. |
| Config & bond NVMC flash region | [src/lib.rs](src/lib.rs#L425-L600): `storage::NrfFlashRegion`, `storage::SharedFlash` | Validated `base_offset` (3×4 KiB config sectors + 1×4 KiB bond sector); borrows `&'d SharedFlash` (`Mutex<NoopRawMutex, TimeslotFlash<'static>>`) | `AsyncNorFlashRegion::{write, erase_sector}`, `AsyncBondSector::{read_bond, write_bond}` (async lock on `SharedFlash`) | `od_device::storage::PersistentConfigStore` and board bond persistence (`read_bond`/`write_bond` await `SharedFlash` cooperatively so contention never disguises a bond as absent; `write_bond` rechecks `allow_write` after acquiring `SharedFlash` and before erasing, returning `NrfFlashError::Busy` -> `ConfigCommitError::Busy` on power drop; `AsyncNorFlashRegion::read` uses non-blocking `try_lock`). Delegated policy: slot headers, CRC, boot-log, and `WordProgram` alignment live in `od-device`. |
| Shared application HFXO clock lease | [src/hfclk.rs](src/hfclk.rs#L8-L50): `SharedHfclk`, `HfclkLease` | `starting: Mutex<NoopRawMutex, ()>`, `active: RefCell<Option<(Hfclk, u8)>>` refcount over MPSL's single app HFXO request | `SharedHfclk::acquire`, `HfclkLease::drop` (single thread-mode executor) | USB console and `NrfPanelPowerGate`. Starts 32 MHz HFXO on first acquire and releases on final lease drop. |
| Switched EPD power rail, `SPIM2` gating & SPI pin park | [src/lib.rs](src/lib.rs#L276-L420): `power::NrfPanelPowerGate` | `powered: bool`, optional `HfclkLease<'static>`, pin config (`rail`, `cs`, `cs2`, `sck`, `mosi`, `miso`, `busy`) | `PanelPowerGate::{power_on, power_off}`, `park_idle_sync` | Driven by `od_device::flex_epd::FlexDisplaySink` and board boot (`wire_panel_spim`). `park_idle_sync` and `power_off` disable `SPIM2` (`ENABLE=0`) and disconnect `PSEL.{SCK,MOSI,MISO}` (`0xFFFF_FFFF`) before parking pins LOW, disconnecting `BUSY`/`MISO`, and cutting the rail; `power_on` restores `SPIM2` + `PSEL` and holds HFXO while powered. |
| Dormant QSPI NOR flash wrapper | [src/qspi.rs](src/qspi.rs): `DormantQspi`, `QspiDormancy`, `DormantQspi::new_with_jedec_probe` | Delegates to `od_device::power::DormantPeripheral<Qspi<'d>, QspiDormancy>` | `DormantQspi::{new, new_with_jedec_probe, read, write, erase}` and `embedded-storage-async` `ReadNorFlash`/`NorFlash` | Idle state: `QSPI.ENABLE=0`, `TASKS_DEACTIVATE`, Errata 122 (`*(0x40029054)=1`), hardware DPM (`0xB9`). `new_with_jedec_probe` owns raw `Qspi::new`, `0xAB` wake, `0x9F` JEDEC probe, and immediate dormancy so board crates never hold a raw `Qspi` (`OD192-DORMANT`). |
| Board power, LFCLK/MPSL clock probe & translation, GPIO, idle audit, handoff-gated System OFF & reset (stateless) | [src/lib.rs](src/lib.rs#L11-L275): `hypnos`, `miser`, `power::*`, `power::{Boot, PreparedShutdown, Ready, StatelessReady, WakeAccess}`, `power::probe_lfclk_xtal`, `power::embassy_lfclk_source`, `power::detect_active_lfclk`, `power::init_low_power_config_with_clocks`, `power::mpsl_lfclk_config`, `power::audit_idle_peripherals`, `power::audit_idle_peripherals_for_shutdown`, `power::nrf52840_system_off_context`, `power::enter_system_off_with_plan` | Stateless (direct `PAC::P0`/`P1`/`POWER`/`QSPI`/`SPIM0..3`/`SAADC`/`UARTE0..1`/`TWIM0..1`/`GPIOTE`/`USBD`/`CLOCK`/`COMP`/`PWM0..3`/`PDM`/`I2S` and `SCB`/`FPSCR` register operations) | Callers (`nrf52` startup, `app::run*`, `run_board_monitor`, panic/fault handlers, USB console `DIAG`) | Executes `od_device::power::{BoardClocks, SleepClockPlan, SleepPinPlan}`, `miser::handoff::{Ready, StatelessReady, PreparedShutdown}`, and `ChargerConfig` policy: DCDC config, bounded pre-Embassy `LFXO` startup probe (`probe_lfclk_xtal`) with deterministic `LFRC` fallback & `mpsl_clock_lfclk_cfg_t` (`XTAL` vs `RC`) translation (`OD-195` / `HYP-05`), pin drive/disconnect, QSPI `0xB9` DPD bit-bang, charger enable/sense, one-shot `IdleAuditReport` peripheral probe extending `hypnos-nrf` with `SPIM`/`UARTE`/`TWIM` `PSEL == 0xFFFF_FFFF`, `SAADC.CH[0..=7].PSELP == Nc`, `QSPI.IFCONFIG1.DPMEN`, `COMP`/`PWM0..3`/`PDM`/`I2S`, and Errata 87 `FPSCR` sticky-exception checks (0 µA ongoing cost, `OD-192` / `OD-XX`), `PreparedShutdown`-gated System OFF via `audit_idle_peripherals_for_shutdown()` (`enter_system_off` and `release_power_latch` are private in `hypnos-nrf`; refuses armed timers), `SYSRESETREQ`, UF2 `GPREGRET=0x57` reset. |
| Dormant SAADC battery sampling | [src/lib.rs](src/lib.rs#L845-L985): `adc::ConfiguredSaadc`, `adc::DormantSaadc`, `adc::SaadcDormancy`, `adc::init_dormant_saadc`, `adc::new_dormant_saadc`, `adc::read_pin_mv*` | Delegates to `od_device::power::DormantPeripheral<ConfiguredSaadc<'d>, SaadcDormancy>` (retaining `CH[0].PSELP`) | Callers (`board_monitor_task`, boot init via `init_dormant_saadc`) | Idle state: `SAADC.ENABLE=0`, `CH[0].PSELP=Nc`. `init_dormant_saadc` encapsulates raw `Saadc::new` (`OD192-DORMANT`). Wakes `SAADC` and restores `CH[0].PSELP` under `ActivePeripheral` only for the `SAADC_AVG_SAMPLES` (8) 12-bit `Gain1_6` burst with optional 10 ms divider settle; converts raw counts to mV. |
| Radio-silent MPSL SAADC timeslot sampling (`OD-187`) | [src/radio_silent_adc.rs](src/radio_silent_adc.rs): `RadioSilentSample`, `RadioSilentAdcError`, `try_read_pin_mv_radio_silent`, `read_pin_mv_prefer_radio_silent` | Static `STATE` (`in_use`, `active_session`, `closing_sessions`, `unclosed_session`, `dma_sample`, `waker`, MPSL timeslot structs) guarded by `IrqFreeRawMutex` (`PRIMASK`) | `try_read_pin_mv_radio_silent` (thread mode), `timeslot_adc_callback` (P0 MPSL IRQ) | Requests a 1,500 µs normal-priority MPSL earliest timeslot for a bounded (`SAADC_EVENT_MAX_POLLS`) 8-sample SAADC EasyDMA burst (`< 350 µs`, returning `SaadcTimeout` if hardware events stall) with zero concurrent BLE/802.15.4 TX/RX sag; preserves `DormantSaadc` dormancy (`ENABLE=0`, `PSELP=Nc`), latches `in_use` + `unclosed_session` on failed `mpsl_timeslot_session_close` with explicit close-failure recovery on subsequent calls, and falls back to `adc::read_pin_mv` (`radio_silent = false`) under RF saturation. |
| LPCOMP analog wake trigger | [src/lib.rs](src/lib.rs#L634-L746): `lpcomp::LpcompWake`, `InterruptHandler`, `LPCOMP_WAKER` | `ain`, `refsel`, static `LPCOMP_WAKER: AtomicWaker` | `LpcompWake::{wait_for_trigger, arm_deep_sleep_wake, stop}`, `InterruptHandler::on_interrupt` (`COMP_LPCOMP` IRQ) | Implements `od_device::power::AnalogWakeTrigger` for ~0.5 µA downward-crossing wake in System ON/OFF. |
| Die temperature reader (stateless) | [src/lib.rs](src/lib.rs#L748-L757): `temp::read_half_c` | Stateless | Callers (`board_monitor_task`, boot init) | Reads MPSL temperature (`0.25 °C` raw) and converts to clamped `0.5 °C` MSD units. |
| BLE SoftDevice Controller setup & address (stateless) | [src/lib.rs](src/lib.rs#L759-L884): `ble::*` | Stateless (`SDC_MEM_SIZE = 24576`, FICR read, `nrf_sdc::Builder` configuration) | Board `main()` | Derives factory static random address from `FICR.DEVICEADDR`; builds 1-peripheral SDC with DLE, 2M PHY, 12 TX / 32 RX buffers, 15 ms event length, and clamped `-40..=8 dBm` TX power. |
| Single-init platform crypto provider & OpenThread / BLE SMP HW hooks (`OD-193`) | [src/crypto.rs](src/crypto.rs): `init`, `NrfCrypto`, `NrfDirectRng`, `NrfSeededRng`, `NrfHwAes`, `NrfHwCryptoBackend`, `__od_trouble_aes128_encrypt_block`, `otPlatCryptoAes*`, `otPlatCryptoRandom*` | `StaticCell<Rng>` + `StaticCell<NrfCrypto>` (`GLOBAL_CRYPTO`), `OT_RNG: Mutex<CriticalSectionRawMutex, RefCell<Option<NrfSeededRng>>>` (32 B boot TRNG `base_seed`, `NrfHwAes` over `&'static MultiprotocolServiceLayer`, `SoftwareP256`) | `crypto::init(mpsl, p.RNG, Irqs)` once at boot; `NrfSeededRng` per-transport CSPRNG; `BlockCipher128::encrypt_block`, `__od_trouble_aes128_encrypt_block`, and `otPlatCryptoAesEncrypt` via `mpsl.ecb_block_encrypt`; `otPlatCryptoRandomGet` via `OT_RNG` | Initialized once at boot before `nrf-sdc` takes `Rng`; supplies hardware AES-128 across OpenDisplay, `trouble-host` BLE SMP, and OpenThread MLE/MAC (zero `aes` crate and zero `mbedtls_aes_*`/`mbedtls_ctr_drbg_*` in flash), domain-separated CSPRNGs (`0xA5` BLE, `0x5A` Thread, `0x3C` OpenThread host, `0x93` `otPlatCryptoRandomGet`), and `SoftwareP256` with zero board `Cargo.toml` crypto flags. |
| Shared `embassy-boot` OTA sink, erase worker & boot confirmation (`feature = "ota"`) | [src/ota.rs](src/ota.rs): `NrfOtaChannel`, `NrfOtaSink`, `OtaSlotState`, `OtaProgressHooks`, `run_erase_worker`, `mark_ota_booted` | `OtaSlotGuard`, `ERASE_REQUEST`/`ERASE_RESULT` signals, per-sink `OtaSlotState` (`Idle \| Receiving { lease } \| Staged { lease }`) holding `OtaSlotLease` through `mark_staged_pending`, staging cursors, `od_crypto_rust::sha256::Sha256`, `build_identity` | BLE/Thread `OtaSink` calls, `run_erase_worker`, `mark_ota_booted` | Single SSOT for both `nrf52` (internal NVMC DFU) and `xiao-nrf52` (external QSPI NOR DFU): 4 KiB sector staging, 4-byte-aligned 256 B readback, real flash + `BOOTLOADER_STATE` cleanup in `erase_staged`, `OtaSink::ota_hasher()`, and build-unique `running_image_hash`. |

## Architecture Diagram

```mermaid
flowchart LR
    Board["Board Firmware (od-device-nrf52 / od-device-xiao-nrf52)"]
    Device["od-device / od-device-ble traits"]

    subgraph ODNrf["od-nrf crate"]
        TF["TimeslotFlash & STATE"]
        Reg["storage::NrfFlashRegion & SharedFlash"]
        Clk["hfclk::SharedHfclk & HfclkLease"]
        Gate["power::NrfPanelPowerGate"]
        Pwr["power::* (stateless GPIO / Sleep / Reset)"]
        Adc["adc::* & lpcomp::LpcompWake"]
        Temp["temp::read_half_c"]
        Ble["ble::build_peripheral_controller*"]
        Cry["crypto::NrfSeededRng / NrfDirectRng"]
    end

    subgraph HW["nRF52840 Hardware & Nordic Stacks"]
        MPSL["nrf-mpsl (RADIO / TIMER0 / RTC0 / TEMP / CLOCK)"]
        SDC["nrf-sdc SoftdeviceController"]
        NVMC["NVMC Flash"]
        PAC["GPIO / POWER / SAADC / LPCOMP / FICR / RNG"]
    end

    Board --> Reg
    Board --> Clk
    Board --> Gate
    Board --> Pwr
    Board --> Adc
    Board --> Temp
    Board --> Ble
    Board --> Cry
    Device -.-> Reg
    Device -.-> Gate
    Device -.-> Adc

    Reg --> TF
    Gate --> Clk
    TF --> MPSL
    TF --> NVMC
    Clk --> MPSL
    Temp --> MPSL
    Ble --> SDC
    Ble --> MPSL
    Ble --> PAC
    Pwr --> PAC
    Adc --> PAC
    Cry --> PAC
```

## Lifecycles

### `TimeslotFlash::do_op` ([src/timeslot_flash.rs](src/timeslot_flash.rs#L371-L429))

| State / Event | Transition | Notes / Stale & Cancellation Handling |
| --- | --- | --- |
| `Idle` -> `SessionOpen` | Wait until `active_session.is_none()` and `FlashOp::None`, call `mpsl_timeslot_session_open`, arm `OnDrop` close guard | Ensures prior cancelled session finishes `SIGNAL_SESSION_CLOSED` before reusing `STATE` and `write_buf`. |
| `SessionOpen` -> `Active` | Copy up to 512 B into `STATE.write_buf`, set `active_session` + `operation`, call `mpsl_timeslot_request` | `write_buf` is driver-owned, so `core::mem::forget` on the future cannot dangle caller memory. |
| `SIGNAL_START` (P0) | Take `operation` out of `STATE`, run `FlashOp::perform()` outside `PRIMASK`, unconditionally call `flash_enable_read()` | If `ControlFlow::Continue`, puts `operation` back and returns `ACTION_REQUEST`; if `Break`, stores `Ok(())`, wakes waker, returns `ACTION_END`. Ignores stale/idle `session_id`. |
| `SIGNAL_BLOCKED` / `SIGNAL_CANCELLED` | Re-request timeslot at `PRIORITY_HIGH` outside `with_inner` | On request error, clears `operation`, stores `Err(Mpsl)`, wakes waker. |
| `SIGNAL_SESSION_CLOSED` | Clears `active_session` and `operation`, wakes waker | Matches `active_session == Some(session_id)` only. |
| Future dropped early | `OnDrop` calls `mpsl_timeslot_session_close(session_id)` | Next `do_op` waits for `SIGNAL_SESSION_CLOSED` before starting. |
| `SIGNAL_OVERSTAYED` | Calls `flash_enable_read()`, panics | Hard fault-style guard against MPSL timing violation. |

### `SharedHfclk` ([src/hfclk.rs](src/hfclk.rs#L15-L50))

| State | Event | Next State | Effect |
| --- | --- | --- | --- |
| `None` | `acquire()` | `Some((Hfclk, 1))` | Serialized by `starting` mutex; calls `mpsl.request_hfclk()` + `Hfclk::wait()`. Cancellation drops local `Hfclk` guard cleanly. |
| `Some((Hfclk, n))` | `acquire()` | `Some((Hfclk, n + 1))` | Returns `HfclkLease` immediately without re-requesting MPSL clock. |
| `Some((Hfclk, n > 1))` | `HfclkLease::drop` | `Some((Hfclk, n - 1))` | Decrements count; HFXO stays running. |
| `Some((Hfclk, 1))` | `HfclkLease::drop` | `None` | Drops `Hfclk` guard, releasing application HFXO request. |

## Nordic nRF52 / nRF54 Hardware Crypto Capability Matrix & Peripheral Ownership (`OD-184`)

| Target Family | TRNG | HW AES-128 | HW SHA-256 | HW ECC P-256 | Cargo Feature Gates & Notes |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **nRF52840** (`nrf52`, `xiao-nrf52`) | `RNG` (boot-seeded once via `od_nrf::crypto::init` before `nrf-sdc` takes exclusive ownership) | **`ECB` via `nrf-mpsl`** (`NrfHwAes` -> `mpsl.ecb_block_encrypt`, compile-time selected, zero `SoftwareAes128` fallback or on-chip self-test, `OD-193`) | SW `sha2::Sha256` (`od-crypto-rust/sw-sha256` inside `NrfOtaSink`) | SW `p256` (`od-crypto-rust/sw-p256`) | Selected automatically by `od-nrf`'s `nrf52840` chip feature (`OD-193`: zero crypto flags in board `Cargo.toml`s). Direct `ECB` register access is forbidden while `nrf-mpsl` is active (`nrf-mpsl` owns `ECB` and arbitrates it safely via `mpsl_ecb_block_encrypt_extended`). `CRYPTOCELL` (ARM TrustZone CC310) remains a roadmap item: `embassy-nrf 0.11` exposes only `cryptocell_rng` (TRNG) with no off-the-shelf `no_std` Rust CC310 AES/SHA/ECC driver. |
| **nRF54L / nRF54H** (planned) | `CRACEN` TRNG | `CRACEN` AES (planned) | `CRACEN` SHA-256 (planned) | `CRACEN` P-256 (planned) | Roadmap target: when nRF54 support lands, add a dedicated `CRACEN` Cargo feature so nRF54 slots into `od_nrf::crypto` without compiling nRF52840 `MPSL` ECB calls on nRF54 or vice versa. |

## Invariants & Verification Evidence

| Invariant | Enforcement | Evidence / Gaps |
| --- | --- | --- |
| Single `TimeslotFlash` instance owns `NVMC` | `Peri<'d, NVMC>` + runtime `STATE.taken` check ([src/timeslot_flash.rs](src/timeslot_flash.rs#L337-L347)) | Type-enforced + runtime panic. Gap: no host unit test (bare-metal target crate). |
| `IrqFreeRawMutex` (`PRIMASK`) never held across `FlashOp::perform` or `mpsl_timeslot_request` | `op` moved out of `STATE` before `perform()`, request pointer returned before C FFI call ([src/timeslot_flash.rs](src/timeslot_flash.rs#L254-L327)) | Code structure; prevents `RefCell` re-entrancy panic and MPSL radio stalls. Gap: verified on hardware only. |
| `NVMC.CONFIG` always restored to `Ren` before exiting timeslot | Unconditional `flash_enable_read()` after `op.perform()` and in `SIGNAL_OVERSTAYED` ([src/timeslot_flash.rs](src/timeslot_flash.rs#L279-L333)) | Structural enforcement. Gap: hardware-only verification. |
| Flash reads/writes/erases reject null address `0`, unaligned offsets/lengths, and out-of-bounds ranges | Checked arithmetic & alignment guards in `TimeslotFlash` ([src/timeslot_flash.rs](src/timeslot_flash.rs#L351-L483)) and `NrfFlashRegion::new` ([src/lib.rs](src/lib.rs#L448-L465)) | Runtime `Result` checks. Gap: no crate-local unit tests; `WordProgram` chunking invariants are tested/proved in `od-device`. |
| `NrfFlashRegion` reserves 12 KiB config + 8 KiB A/B bond sectors within `reserved` and `FLASH_SIZE` | `NrfFlashRegion::new` checked arithmetic + 4 KiB alignment check ([src/lib.rs](src/lib.rs#L456-L485)) | Runtime `Result`; paired with linker `ASSERT` in `../nrf52/memory.x` and `../xiao-nrf52/memory.x`. |
| Panel rail power-off cannot phantom-power EPD via SPI/BUSY | `NrfPanelPowerGate::power_off` disconnects `BUSY` and drives `CS`/`SCK`/`MOSI` LOW before cutting rail ([src/lib.rs](src/lib.rs#L345-L359)) | Sequential PAC writes; hardware-verified. |
| `HfclkLease` cannot leak HFXO on early return or task drop | `#[must_use]` RAII `HfclkLease` with `Drop` ([src/hfclk.rs](src/hfclk.rs#L37-L50)) | Type system + lint. Gap: assumes single-thread executor (`NoopRawMutex` + `RefCell`). |
| Compile-time hardware AES-128 (`NrfHwAes` via `nrf-mpsl` ECB) across OpenDisplay, BLE SMP & OpenThread (`OD-193`) | `od-nrf` omits `od-crypto-rust/sw-aes`, exports `__od_trouble_aes128_encrypt_block` for `vendor/trouble-host` and thin `otPlatCryptoAes*` / `otPlatCryptoRandom*` overrides delegating pointer/length/aliasing/scrubbing checks to `od_device::security::ot_plat_crypto` (Kani-proved in `8.90 s`), and `tools/deicide` (`OD193-CRYPTO`) rejects `SoftwareAes128` / boot self-tests / scattered crypto flags / unconditional bare-metal `aes` in `vendor/trouble-host` | Verified by `cargo tree` (`aes` absent on `nrf52`/`xiao-nrf52`), `nm` (zero `aes::soft::*`, `mbedtls_aes_*`, and `mbedtls_ctr_drbg_*` symbols in `nrf52`/`xiao-nrf52` ELFs), `od-device` Kani proof `proof_ot_plat_crypto_ffi_bounds_inplace_aliasing_and_zeroize`, `vendor/trouble-host` `hw_aes` Bluetooth SMP vector tests, and `tools/deicide`. |
| BLE TX power clamped to nRF52840 range `-40..=8 dBm` and FICR static random address has top two bits `0b11` and non-zero random bits | `tx_power_dbm.clamp(-40, 8)` and `ficr_static_random_address()` ([src/lib.rs](src/lib.rs#L819-L850)) | Direct clamping/masking in production code. Gap: no host unit test in crate. |
