# od-esp32 architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Peripheral dormancy

Follow [`od-device`'s `DormantPeripheral` pattern](../../crates/od-device/AGENTS.md#peripheral-dormancy-dormantperipheral) for any long-lived peripheral that is not automatically powered down by `esp-rtos` light sleep or constructed-and-dropped per use (like `TSENS`), and ensure `EspPanelPowerGate::power_off()` parks/detaches SPI lines before cutting a switched EPD rail.
