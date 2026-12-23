# xiao-nrf52 architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Peripheral dormancy

Follow [`od-device`'s `DormantPeripheral` pattern](../../crates/od-device/AGENTS.md#peripheral-dormancy-dormantperipheral): external QSPI NOR (`P25Q16H`) must stay wrapped in `od_nrf::qspi::DormantQspi` so `QSPI.ENABLE=0`, `TASKS_DEACTIVATE`, Errata 122, and hardware DPM (`0xB9`) are restored after every OTA and OpenThread settings operation.
