# od-proto architecture

Follow the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Read [ARCHITECTURE.md](ARCHITECTURE.md) before editing this crate. Maintain its ownership, responsibility and state registry, Mermaid diagram, lifecycle and invariant evidence in the same change as the code they describe. Name the single source of truth for each decision and trace derived copies back to it. Check both sides of cross-crate boundaries during review.

## Crate craft & boundaries

- Preserve the zero-alloc, dependency-free `#![no_std]` core; never introduce heap types or external runtime dependencies.
- Keep wire parsers/encoders flat (`let ... else` guard clauses, `<= 3` nesting levels, `<= 60–80` LOC handlers) using checked wire cursors and generated constants from `src/generated/` (zero magic numbers).
- Move large inline `#[cfg(test)]` and `#[cfg(kani)]` suites (e.g., >500 LOC) into sibling `tests.rs` / `kani_proofs.rs` submodules so protocol production files stay easy to read top-down.
- Model protocol FSMs with exhaustive `match (state, event)` over explicit sum types rather than companion `bool` flags.
