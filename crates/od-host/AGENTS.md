# od-host architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Crate craft & boundaries

- Eliminate monolithic host orchestrators: keep `coordinator/`, `mirror_core.rs`, and `bin/od.rs` decomposed into narrow single-owner modules with vertical action flow (`validate -> plan -> apply -> emit`), narrow borrows + effect sinks (no `&mut self` god-borrows), and `<= 60–80` LOC handlers.
- Replace boolean flag soup with explicit sum-type FSMs and exhaustive `match (state, event)` tables.
- Keep CLI argument/command wiring in `bin/od.rs` thin — delegate business logic to testable library owners, and split large integration suites (`tests/coordinator.rs`) into focused scenario files.
