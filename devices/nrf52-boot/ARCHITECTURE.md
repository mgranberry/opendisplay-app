# `od-boot-nrf52` Architecture

**Single source of truth** — The persistent boot state shared with the updater governs swap and rollback. Keep the bootloader and [application](../nrf52/ARCHITECTURE.md) flash layouts consistent.

Minimal stage-2 `embassy-boot-nrf` bootloader ([Cargo.toml](Cargo.toml)) occupying the `8 KiB` flash region at `0x0000_1000..0x0000_3000` behind the factory Adafruit/Seeed UF2 bootloader. It performs power-fail-safe internal-NVMC OTA swaps and automatic rollback for [../nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md) (`od-device-nrf52`).

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Related crates:
- Paired application firmware: [../nrf52/ARCHITECTURE.md](../nrf52/ARCHITECTURE.md)
- External-QSPI variant: [../xiao-nrf52-boot/ARCHITECTURE.md](../xiao-nrf52-boot/ARCHITECTURE.md)

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers & External Effects |
| --- | --- | --- | --- | --- |
| Reset entry, slot swap/rollback & app jump | [src/main.rs](src/main.rs#L12-L23): `main` | Transient stack-only `Nvmc` wrapped in `Mutex<RefCell<Nvmc>>` | `embassy_boot_nrf::BootLoader::<4096>::prepare` | Invoked by MBR/UF2 at reset. Reads `BOOTLOADER_STATE`, swaps `DFU` <-> `ACTIVE` (or reverts unconfirmed trial) on internal NVMC, and jumps to `ACTIVE` (`0x0000_3000`) via `BootLoader::load`. |
| Panic & HardFault recovery | [src/main.rs](src/main.rs#L25-L33): `panic`, `HardFault` | Stateless | CPU exception / panic path | Unconditionally triggers `SCB::sys_reset()` so the bootloader never hangs. |
| Internal NVMC partition map | [memory.x](memory.x), [build.rs](build.rs) | `FLASH` (`0x0000_1000`, 8 KiB), `ACTIVE` (`0x0000_3000`, 444 KiB), `DFU` (`0x0007_2000`, 448 KiB), `BOOTLOADER_STATE` (`0x000E_2000`, 8 KiB) | Build-time linker script | Exports `__bootloader_{state,active,dfu}_{start,end}` to `embassy-boot-nrf`. Leaves MBR (`0x0000..0x1000`), config/bond storage (`0xE4000..0xEA000`), and factory UF2 (`0xEA000..0x100000`) untouched. |

## Architecture Diagram

```mermaid
flowchart LR
    UF2["MBR / Factory UF2 Bootloader (0x000000 / 0x0EA000)"]
    Boot["od-boot-nrf52 main() (0x001000..0x003000)"]
    Prep["embassy-boot-nrf BootLoader::prepare (4 KiB page)"]
    State["NVMC BOOTLOADER_STATE (0x0E2000, 8 KiB)"]
    DFU["NVMC DFU Slot (0x072000, 448 KiB)"]
    Active["NVMC ACTIVE Slot (0x003000, 444 KiB)"]
    App["od-device-nrf52 Application"]

    UF2 -->|"reset jump"| Boot
    Boot --> Prep
    Prep <-->|"read/update magic"| State
    Prep <-->|"swap / revert"| DFU
    Prep <-->|"swap / revert"| Active
    Boot -->|"bl.load(0x003000)"| App
```

## Boot Lifecycle

| `BOOTLOADER_STATE` on Entry | Action in `BootLoader::prepare` | Next State & Jump |
| --- | --- | --- |
| `Boot` (or erased) | No flash copy | Jumps directly to `ACTIVE` (`0x0000_3000`). |
| `Swap` (written by app `mark_updated()`) | Swaps `DFU` and `ACTIVE` page-by-page using the 4 KiB swap margin in `DFU`; records `Revert` | Jumps to new trial image in `ACTIVE`. App must call `mark_ota_booted()` after healthy startup. |
| `Revert` (trial crashed/reset before `mark_ota_booted()`) | Swaps previous image back from `DFU` into `ACTIVE`; restores `Boot` | Jumps to recovered previous image in `ACTIVE`. |
| Panic / `HardFault` | `SCB::sys_reset()` | Re-enters bootloader; `embassy-boot` resumes interrupted swap/revert from `BOOTLOADER_STATE` progress. |

## Invariants & Verification Evidence

| Invariant | Enforcement | Evidence / Gaps |
| --- | --- | --- |
| `DFU` is at least `ACTIVE + 4 KiB` (448 KiB vs 444 KiB) for crash-safe page swap | [memory.x](memory.x#L12-L15) | Static linker regions (`448K = 444K + 4K`). |
| Partition addresses match `od-device-nrf52` (`ACTIVE`, `DFU`, `BOOTLOADER_STATE`) | [memory.x](memory.x) vs [../nrf52/memory.x](../nrf52/memory.x) | Manual lockstep contract. Gap: no build-time cross-crate assertion verifying symbol equality. |
| Bootloader binary fits in `8 KiB` `FLASH` and installs its own vector table | Linker `FLASH LENGTH = 8K`, `cortex-m-rt/set-vtor`, `opt-level = "z"`, `lto = "fat"` ([Cargo.toml](Cargo.toml#L9-L20)) | Linker overflow fails the build. |
| MBR, config/bond storage (`0x000E_4000..0x000E_A000`), and factory UF2 are never written | Excluded from `ACTIVE`, `DFU`, and `BOOTLOADER_STATE` in [memory.x](memory.x) | Linker region bounds; delegated to `embassy-boot-nrf`. |
| **Known gap — automated testing** | No host unit tests or Kani proofs in `devices/nrf52-boot` | Relies on upstream `embassy-boot-nrf` tests and on-device OTA swap/rollback testing. |
