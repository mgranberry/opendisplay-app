# Quint + ITF Conformance Replay, Alloy 6 & Cross-Tool Sync

Single-step Kani proofs excel at bit-precise Rust invariants, but multi-actor protocols, lossy/reordering channels, flash crash-recovery loops, and relational graph policies belong in **Quint** and **Alloy 6** — bridged back to production Rust so specification and implementation cannot drift.

---

## 1. Quint (TLC + Apalache) Specification Discipline

Use [Quint](https://github.com/informalsystems/quint) for stateful multi-step and multi-peer protocols (sliding-window retransmission, cross-transport slot arbitration, 3-sector flash boot-loop rollback, physical claim windows, TDMA/mesh convergence).

1. **Aggregate every invariant into `inv_all`:**
   - Name every state invariant `val inv_<name>: bool = ...` and conjunction-bind all of them in `val inv_all = and { inv_a, inv_b, ... }` so no invariant is ever accidentally omitted from CLI runs.
2. **Use both backends where they shine:**
   - **TLC (`quint verify --backend=tlc`):** Exhaustive finite-state exploration over bounded domains (e.g., 2 peers, generations `1..=3`, queue depth `<= 2`, crash streak `0..=6` — routinely checking `50,000` to `3,000,000` distinct states in `< 30 s`).
   - **Apalache (`quint verify --max-steps=K`):** Symbolic SMT bounded model checking for wider integer/parameter spaces.
   - **Randomized simulator (`quint run --max-samples=5000 --max-steps=25 --seed=42`):** Fast falsification and bulk ITF trace corpus generation.
3. **Named Observation Witnesses & Negative Controls:**
   - Define `val <ScenarioName>Obs = ...` for every critical protocol scenario (`CompetingStart`, `StaleDiscard`, `RolloverRecovery`, `BootLoopRollback`, `WindowExpiryReject`).
   - Generate concrete `.itf.json` witness traces via `--observation=<ScenarioName> --out-itf=...` (use `--backend=tlc` for rare multi-stage interleavings that random walks hit infrequently).
   - **Negative control (mutant kill on the spec):** On temporary scratch copies of `.qnt`, weaken one guard per invariant (e.g., drop the generation check or rollback fence) and verify TLC/Apalache produces a counterexample.

---

## 2. Strict, Zero-Wildcard Rust ITF Trace Replay

A `.qnt` model proves the *design*; **Informal Trace Format (ITF)** replay proves the **shipped Rust structs** conform step-for-step to that design.

### Core Rules for `tests/*_quint_itf_replay.rs`
1. **Drive the real production types** (e.g., `SharedDevice`, `PersistentConfigStore` over a fault-injecting `CrashableNorFlash`, `PipeSender` + `PipeReceiver`, `ConnectionSecurity`) — never a test re-implementation.
2. **Validate the ITF `vars` header explicitly:** Assert the exact set of state variable names in `#meta` / `vars` against `EXPECTED_QUINT_VARS` so adding a variable in `.qnt` without checking it in Rust fails immediately.
3. **Zero `_ =>` wildcards on action tags or protocol enums:** Match every action string (`lastAction` / `event`) exhaustively and `panic!("unhandled Quint action: {other}")` on unknown tags so new Quint transitions cannot silently become no-ops in Rust replay.
4. **Assert state equivalence after EVERY step**, reporting `(trace_id, seed, step_index, action, expected, actual)` on mismatch.
5. **SHA-256 Trace Caching for Fast, Offline-Safe `cargo test`:**
   - Hash the `.qnt` source with SHA-256 and cache generated witness + seeded `.itf.json` traces under `target/<spec>-itf/<sha256>/`.
   - Prefer a local `quint` binary on `PATH`, falling back to pinned `npx --yes --package @informalsystems/quint@<ver> quint`.
   - In offline sandboxes without cached traces or `quint`, skip cleanly *unless* `REQUIRE_QUINT=1` (set in CI / formal gates) is active, in which case fail hard.

---

## 3. Alloy 6 (`6.2.0+`) Relational & Scaled-Integer Proofs

Use [Alloy 6](https://alloytools.org/) for structural, topological, and tabular policy invariants:
- Routing / forwarding loop-freedom and DAG acyclicity
- RF ↔ broker split-horizon and cryptographic scope isolation (proving an untrusted repeater cannot observe or forge inner scoped records)
- Regulatory RF / ACL / permission matrices (e.g., EU868 sub-bands, US915 FHSS 400 ms dwell vs. 500 kHz DTS)

### Critical Alloy Guardrails
1. **Pre-scale integer units to prevent silent `Int` bitwidth wraparound:**
   - Alloy integers use fixed small bitwidths (e.g., `for 6 but 11 Int` gives `-1024..1023`). Document the exact unit scaling at the top of the `.als` file (e.g., bandwidth in `10 kHz` units, time-on-air in `10 ms` units) and verify the maximum intermediate product fits strictly inside `2^(bw-1) - 1`!
2. **Pair EVERY `check` (`UNSAT`) with a `run` witness (`SAT`):**
   - Contradictory `fact` blocks make every `check` pass `UNSAT` vacuously! For every safety assertion (`check RejectedKeepsWork`), require a corresponding `run RejectWitness` command and mechanically verify in CI that every `check` is `UNSAT` **and** every `run` is `SAT`.

---

## 4. Automated Cross-Tool Formal Sync Gate (`verify_formal_sync.py` / `xtask`)

Whenever constants, enums, or state machines appear in more than one tool (Rust ↔ Kani ↔ Quint ↔ Alloy), add a lightweight deterministic sync script in CI / pre-push that mechanically verifies:

1. **Constant parity:** Regex/AST-extract protocol limits, thresholds, and timeouts from Rust source and assert exact equality with Quint `pure val` constants and (pre-scaled) Alloy `fact` constants.
2. **Enum variant parity:** Every protocol phase, role, power state, or error tag matches 1-for-1 across Rust and Quint/Alloy.
3. **Kani harness floor & budget gate:** Total `#[kani::proof]` count `>= EXPECTED_FLOOR` (so harnesses aren't silently deleted or `#[cfg]`-orphaned), every harness finishes `< 30 s` at `-j4`, and 0 `kani::cover!` properties fail.
4. **Quint `inv_all` completeness:** Every `val inv_*` in every `.qnt` file appears inside `inv_all`.
5. **Zero-wildcard ITF replay:** Scans `*_itf_*.rs` test adapters to reject `_ => {}` catch-all arms on action dispatchers.
