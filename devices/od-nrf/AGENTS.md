# od-nrf architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Peripheral dormancy

Follow [`od-device`'s `DormantPeripheral` pattern](../../crates/od-device/AGENTS.md#peripheral-dormancy-dormantperipheral) for every static/long-lived `embassy-nrf` peripheral (`DormantQspi`, `adc::DormantSaadc`, and `NrfPanelPowerGate` for `SPIM2` disable + `PSEL=0xFFFFFFFF` disconnect). Always inspect `embassy-nrf`'s `new()` vs. `Drop` source and record the verified idle register state in [ARCHITECTURE.md](ARCHITECTURE.md).
