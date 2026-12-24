# `rust-formal-verification` — Agent Skill for Fast, Non-Vacuous Rust Proofs

A portable AI coding-agent skill (`.agents/skills/rust-formal-verification`) distilling battle-tested practices for **compositional formal verification of production `#![no_std]`, embedded, and distributed Rust systems**.

Designed for **Google Antigravity**, **OpenAI Codex CLI**, **Claude Code**, **Cursor**, and any agent supporting the open `SKILL.md` progressive-disclosure format.

---

## What This Skill Teaches Agents

1. **Single-Owner Extraction First ("Anti-Apotheosis"):** Cut small, deterministic, `#![no_std]`-friendly state-machine owners before invoking a solver — turning `> 60 s` monolithic timeouts into `0.1 s–1.5 s` proofs over the **exact shipped production transitions**.
2. **Right Solver for Each Failure Class:**
   - **Rust Type System + `compile_fail` Twins:** Linear/move-only `#[must_use]` capability & obligation tokens paired with compiling twin doctests.
   - **Kani (CBMC):** Bit-precise single-step and small-bounded Rust proofs using **inductive invariants**, **universal symbolic witness probes**, **`const` slice specialization**, **concrete enum-variant harnesses**, and **injective trait stubs** for crypto/compression boundaries.
   - **Quint (TLC + Apalache) + Zero-Wildcard Rust ITF Replay:** Multi-actor lossy/reordering channels, flash crash-recovery loops, and temporal properties replayed step-for-step against production Rust structs.
   - **Alloy 6 (`6.2.0+`):** Relational graph/topology, split-horizon, and pre-scaled integer policy tables with paired `UNSAT` checks + `SAT` witnesses.
   - **Loom:** Exhaustive atomic CAS, generation rollover, and async cancellation interleavings.
3. **Non-Vacuity & Mutation Sensitivity ("Pit of Success"):** Mandatory `kani::cover!` reachability after `kani::assume`, independent pinned/widened-integer oracles, zero-mutation error assertions, and reverted broken-mutant kills.

---

## Installation

Clone directly into your repository's `.agents/skills/` directory (or add as a git submodule so contributors and CI agents inherit it automatically), or install globally for your user account:

```bash
# Per-repository (Antigravity, OpenAI Codex, Cursor, Claude Code)
mkdir -p .agents/skills
git clone https://github.com/mgranberry/rust-formal-verification-skill.git \
  .agents/skills/rust-formal-verification

# Or as a pinned git submodule
git submodule add https://github.com/mgranberry/rust-formal-verification-skill.git \
  .agents/skills/rust-formal-verification

# Global user installation (pick the agents you use)
git clone https://github.com/mgranberry/rust-formal-verification-skill.git \
  ~/.codex/skills/rust-formal-verification
git clone https://github.com/mgranberry/rust-formal-verification-skill.git \
  ~/.claude/skills/rust-formal-verification
git clone https://github.com/mgranberry/rust-formal-verification-skill.git \
  ~/.gemini/config/skills/rust-formal-verification
```

### Layout
```text
rust-formal-verification-skill/
├── SKILL.md                                  # Core decision matrix, Kani speed triage & sign-off checklist
├── README.md                                 # Overview, installation & credits
├── LICENSE-MIT                               # MIT license
├── LICENSE-APACHE                            # Apache-2.0 license
├── references/
│   ├── kani-cbmc-playbook.md                 # Induction, witness probes, const slices, SAT blowup fixes
│   ├── quint-itf-and-alloy-bridge.md         # Quint (TLC/Apalache) -> Rust ITF replay, Alloy 6 & sync gates
│   └── type-fences-and-loom.md               # Move-only tokens, compile_fail twins & Loom concurrency
└── scripts/
    └── sync-skill.sh                         # Sync / --check parity across vendored repo copies
```

---

## Credits & Acknowledgments

This skill builds upon the work and documentation of the open-source formal methods and Rust verification communities:

- **[Kani Rust Verifier](https://github.com/model-checking/kani)** & **[Kani Documentation / Playbook](https://model-checking.github.io/kani/)** — Developed by the AWS Automated Reasoning Group and contributors under the `model-checking` organization, built on **[CBMC](https://github.com/diffblue/cbmc)** (Daniel Kroening, Edmund Clarke, Diffblue, and contributors) and SAT solvers **[Kissat](https://github.com/arminbiere/kissat)** / **[CaDiCaL](https://github.com/arminbiere/cadical)** (Armin Biere).
- **[Quint](https://github.com/informalsystems/quint)**, **[Apalache](https://github.com/apalache-mc/apalache)** & the **[Informal Trace Format (ITF)](https://apalache-mc.org/docs/adr/015adr-trace.html)** — Developed by [Informal Systems](https://informal.systems/) and contributors, building on **[TLA+](https://lamport.azurewebsites.net/tla/tla.html)** and **TLC** (Leslie Lamport, Yuanyu, Markus Kuppe, and the TLA+ Foundation).
- **[Alloy 6](https://alloytools.org/)** & **Kodkod / Pardinus** — Developed by Daniel Jackson, the MIT Software Design Group, Alcino Cunha, Nuno Macedo, and the Alloy Tools team.
- **[Loom](https://github.com/tokio-rs/loom)** — Permutation-based concurrency model checker for Rust by Carl Lerche and the Tokio contributors, inspired by CDSChecker (Brian Norris & Brian Demsky).
- Field-hardened patterns, CBMC speedups, zero-wildcard ITF conformance bridges, and single-owner verification workflows developed by **Matthias Granberry ([@mgranberry](https://github.com/mgranberry))** across embedded `#![no_std]`, mesh networking, and distributed ledger Rust codebases.

## License

Dual-licensed under **[MIT](./LICENSE-MIT) OR [Apache-2.0](./LICENSE-APACHE)** at your option, so you can vendor, adapt, and share it freely across open-source and commercial Rust repositories.
