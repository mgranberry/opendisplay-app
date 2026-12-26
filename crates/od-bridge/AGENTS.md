# od-bridge architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Crate craft & boundaries

- Keep `od-bridge` a thin Flutter Rust Bridge (FRB) marshaling and lease-fencing shell over `od-host`, `od-proto`, `od-imaging`, and `od-photo` — never duplicate protocol policy, retry state machines, or imaging math here.
- Decompose long FFI/transport functions (`api.rs`, `ble.rs`, `lan.rs`) into small, flat (`<= 60–80` LOC, `<= 3` nesting levels) cohesive helpers and sibling `tests.rs` modules; prefer narrow borrows and typed error conversion over deep inline async blocks.
- Keep FFI lease/handle lifetimes strictly fenced against late Dart/UI cancellations and forced engine teardown.
