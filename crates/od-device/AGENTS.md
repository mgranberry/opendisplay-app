# od-device architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

When bringing up a new board crate or silicon family, follow and keep current the [New Device Bring-Up Checklist](NEW_DEVICE_CHECKLIST.md).

## Peripheral dormancy (`DormantPeripheral`)

Long-lived / `'static` HAL peripherals whose `Drop` performs low-power teardown must use [`od_device::power::DormantPeripheral<P, H>`](src/power.rs) (unless constructed-and-dropped per use or gated by [`PanelPowerGate`](src/flex_epd.rs)):

- Implement the zero-sized [`PeripheralDormancy<P>`](src/power.rs) trait (`enter_dormant` disables the peripheral, disconnects `PSEL`/muxes, enters external flash DPM, and applies silicon errata; `wake` restores it).
- `DormantPeripheral::new(inner)` **immediately** calls `H::enter_dormant(&mut inner)` so a peripheral cannot be left awake at boot.
- Mutable access to `P` is only available via `acquire() -> ActivePeripheral<'_, P, H>` (`#[must_use]`, non-`Clone`/`!Copy`), which wakes `P` and unconditionally restores dormancy in `Drop` — including on early `?` returns and cancelled async futures. Read-only metadata (e.g., flash `capacity()`) uses `inner_ref()` without waking hardware.
- Set `const WAKE_ON_DROP: bool = true` when `P`'s own `Drop` polls hardware registers that require `ENABLE == 1` (e.g., `embassy_nrf::qspi::Qspi`).
