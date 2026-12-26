# `od-boot-xiao-nrf52` Architecture

**Single source of truth** — The persistent boot state shared with the updater governs swap and rollback. Keep the bootloader and [application](../xiao-nrf52/ARCHITECTURE.md) flash layouts consistent.

Minimal stage-2 `embassy-boot-nrf` bootloader ([Cargo.toml](Cargo.toml)) occupying the `8 KiB` flash region at `0x0000_1000..0x0000_3000` on Seeed XIAO nRF52840 Plus behind the factory UF2 bootloader. It pairs an `892 KiB` internal-NVMC `ACTIVE` slot with an `896 KiB` external QSPI NOR (`P25Q16H`) `DFU` slot for [../xiao-nrf52/ARCHITECTURE.md](../xiao-nrf52/ARCHITECTURE.md) (`od-device-xiao-nrf52`).

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Related crates:
- Paired application firmware: [../xiao-nrf52/ARCHITECTURE.md](../xiao-nrf52/ARCHITECTURE.md)
- Internal-NVMC variant: [../nrf52-boot/ARCHITECTURE.md](../nrf52-boot/ARCHITECTURE.md)

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers & External Effects |
| --- | --- | --- | --- | --- |
| Reset entry, QSPI wake/teardown, swap/rollback & app jump | [src/main.rs](src/main.rs#L17-L57): `Irqs`, `main` | Transient `Nvmc` (`Mutex<RefCell<Nvmc>>`) and `Qspi` (`Mutex<RefCell<Qspi>>` on XIAO pins `P0.20..P0.25`, 16 MHz Mode0, 2 MiB, hardware DPD) | `main`, `embassy_boot_nrf::BootLoader::<4096>::prepare`, `drop(dfu)` | Wakes `P25Q16H` (`0xAB` + >30 µs delay), runs `BootLoader::prepare(&nvmc, &dfu, &nvmc)`, explicitly drops `Qspi` (returning `P25Q16H` to DPD and stopping peripheral), and jumps to `ACTIVE` (`0x0000_3000`). |
| Panic & HardFault recovery | [src/main.rs](src/main.rs#L59-L68): `panic`, `HardFault` | Stateless | CPU exception / panic path | Unconditionally triggers `SCB::sys_reset()` so the bootloader never hangs. |
| Dual-memory partition map | [memory.x](memory.x), [build.rs](build.rs) | Internal NVMC: `FLASH` (`0x0000_1000`, 8 KiB), `ACTIVE` (`0x0000_3000`, 892 KiB), `BOOTLOADER_STATE` (`0x000E_2000`, 8 KiB). External QSPI NOR: `__bootloader_dfu_start = 0x0000_0000`, `__bootloader_dfu_end = 0x000E_0000` (896 KiB) | Build-time linker script | Exports `__bootloader_*` symbols to `embassy-boot-nrf`. Leaves MBR, internal config/bond storage (`0xE4000..0xEA000`), factory UF2 (`0xEA000..0x100000`), and upper QSPI NOR (including app OT settings at `0x1FF000`) untouched. |

## Architecture Diagram

```mermaid
flowchart LR
    UF2["MBR / Factory UF2 Bootloader (0x000000 / 0x0EA000)"]
    Boot["od-boot-xiao-nrf52 main() (0x001000..0x003000)"]
    Wake["Qspi::new (P0.20..P0.25) + 0xAB Wake"]
    Prep["embassy-boot-nrf BootLoader::prepare (4 KiB page)"]
    DropQ["drop(dfu) -> Stop QSPI & Enter DPD"]
    State["Internal NVMC BOOTLOADER_STATE (0x0E2000, 8 KiB)"]
    Active["Internal NVMC ACTIVE Slot (0x003000, 892 KiB)"]
    DFU["External QSPI P25Q16H DFU Slot (0x000000, 896 KiB)"]
    App["od-device-xiao-nrf52 Application"]

    UF2 -->|"reset jump"| Boot
    Boot --> Wake
    Wake --> Prep
    Prep <-->|"read/update magic"| State
    Prep <-->|"swap / revert"| Active
    Prep <-->|"swap / revert"| DFU
    Prep --> DropQ
    DropQ -->|"bl.load(0x003000)"| App
```

## Boot & QSPI Handoff Lifecycle

| Step | Action | Failure / Power-Safe Behavior |
| --- | --- | --- |
| 1. Peripheral init | `embassy_nrf::init`, `Nvmc::new`, `Qspi::new` with `DeepPowerDownConfig { enter_time: 1, exit_time: 2 }` | QSPI configured at 16 MHz Mode0, 24-bit addressing, 2 MiB capacity. |
| 2. QSPI wake | Send JEDEC `0xAB` (Release from Deep Power-Down) + `delay(3200)` (>30 µs `tRES1` at 64 MHz) | Ensures `P25Q16H` responds even if left in DPD by the previous boot or app drop. |
| 3. Swap / Revert | `BootLoader::<4096>::prepare(from_linkerfile_blocking(&nvmc, &dfu, &nvmc))` | No-op on `Boot`; power-fail-safe 4 KiB page swap on `Swap` (`DFU` <-> `ACTIVE`, marks `Revert`); swaps back on `Revert` if trial image did not confirm. |
| 4. QSPI teardown & jump | `drop(dfu)` then `unsafe { bl.load(0x0000_3000) }` | Stops QSPI peripheral and parks `P25Q16H` in DPD before transferring control; app re-wakes with `0xAB` via `init_qspi_dfu` in [../nrf52/src/app/board_hw.rs](../nrf52/src/app/board_hw.rs). |
| Fault / Panic | `SCB::sys_reset()` | Re-enters bootloader; `embassy-boot` resumes interrupted swap/revert safely. |

## Invariants & Verification Evidence

| Invariant | Enforcement | Evidence / Gaps |
| --- | --- | --- |
| External QSPI `DFU` (`896 KiB`) equals `ACTIVE (892 KiB) + 4 KiB` swap margin | [memory.x](memory.x#L15-L29) | Static linker addresses (`0x0000_0000..0x000E_0000` vs `892K`). |
| Partition map and QSPI pinout (`P0.20..P0.25`) match `od-device-xiao-nrf52` | [memory.x](memory.x), [src/main.rs](src/main.rs#L39-L41) vs [../xiao-nrf52/memory.x](../xiao-nrf52/memory.x), `HW_RESERVED_PINS` / `init_qspi_dfu` in [../nrf52/src/app/board_hw.rs](../nrf52/src/app/board_hw.rs) | Manual lockstep contract. Gap: no build-time cross-crate check verifying symbol or pin equality. |
| QSPI peripheral is stopped and flash parked in DPD before jumping to app | Explicit `drop(dfu)` before `bl.load(active_offset)` ([src/main.rs](src/main.rs#L52-L56)) | Structural order in `main()`. |
| Upper QSPI NOR (`0x000E_0000..0x0020_0000`, including OpenThread settings at `0x001F_F000`) is untouched | `__bootloader_dfu_end = 0x000E_0000` ([memory.x](memory.x#L28-L29)) | Linker symbol bound. |
| Bootloader binary fits in `8 KiB` `FLASH` and sets VTOR | `FLASH LENGTH = 8K`, `cortex-m-rt/set-vtor`, `opt-level = "z"`, `lto = "fat"` ([Cargo.toml](Cargo.toml#L9-L20)) | Linker overflow fails the build. |
| **Known gap — automated testing** | No host unit tests or Kani proofs in `devices/xiao-nrf52-boot` | Relies on upstream `embassy-boot-nrf` tests and on-device QSPI OTA swap/rollback testing. |
