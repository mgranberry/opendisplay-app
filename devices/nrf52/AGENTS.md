# nrf52 architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Peripheral dormancy

Follow [`od-device`'s `DormantPeripheral` pattern](../../crates/od-device/AGENTS.md#peripheral-dormancy-dormantperipheral): wrap long-lived `embassy-nrf` peripherals via `od-nrf` (`DormantSaadc`, `DormantQspi`, `NrfPanelPowerGate` for `SPIM2`), construct-and-drop `USBD` per VBUS session, and keep `embassy_nrf::init` on `HfclkSource::Internal` so MPSL is the sole owner of HFXO.
