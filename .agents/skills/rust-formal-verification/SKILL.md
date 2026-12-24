---
name: rust-formal-verification
description: >-
  Author, optimize, and audit fast, non-vacuous formal verification suites for Rust
  systems using Kani (CBMC), Quint (TLA+ / TLC / Apalache) with zero-wildcard Rust
  ITF trace replay, Alloy 6 relational SAT checks, Loom concurrency interleavings,
  and compile-fail capability-token doctests. Activate whenever writing, debugging,
  speeding up, or reviewing #[kani::proof] harnesses, Quint .qnt specs, Alloy .als
  models, ITF conformance tests, or state-machine invariants.
---

# Compositional Rust Formal Verification Skill (Kani · Quint · Alloy 6 · Loom)

Build **fast (`~1 s` target, `< 30 s` hard limit), non-vacuous, mutation-verified** proofs over production Rust code by cutting clean single-owner state machines first and assigning each verification layer to the solver designed for it.

---

## 1. Architectural Prerequisite: Single Owner Before Solver

Never feed a monolithic composition root (`Coordinator`, async socket `select!` loop, `BTreeMap`/`Vec`/`String`, or coupled `Sender + LossyChannel + Receiver + Crypto + Compression`) into CBMC.

1. **Extract the authoritative transition owner (`#![no_std]`-friendly, fixed-size, zero heavy deps):**
   - Give every mutable decision or lifecycle transition a single owner with deterministic inputs (injectable clock, capacities, and trait-abstracted crypto/flash/IO outcomes).
   - Extract scalar or fixed-array `#![no_std]` kernels (`Copy` structs or borrow-free sans-I/O state machines) from heap/async wrappers. When verifying scoring, accounting, or protocol logic inside a heavy host/simulator crate (`arrow`/`parquet`, `ring`/TLS, `rayon`, HTTP, C FFI), extract a dependency-minimal sibling kernel crate (`*-scoring` / `*-kernel`) rather than running `cargo kani` on the heavy host graph or polluting MCU firmware crates (`> 60 s` / FFI link failures → `0.2 s–5 s`).
2. **Prove the shipped production function, never a shadow model:**
   - Unify sync/async transition bodies (plan pure actions synchronously, execute async I/O in a thin outer shell) and lift pure helpers out of mutually exclusive `#[cfg(feature = ...)]` blocks so Kani verifies the **exact code executed in production**.
3. **Never weaken a proof or negative test to pass CI:**
   - Never delete, `#[ignore]`, loosen assertions in, or narrow symbolic domains on a failing proof. If a rule legitimately relaxes, keep a negative proof on a genuinely invalid input and add a separate positive check for the newly accepted input.

---

## 2. Solver Assignment Matrix (Which Tool Proves What)

| Failure Class | Primary Tool | Scope & Sweet Spot | Read More |
| :--- | :--- | :--- | :--- |
| **Wrong owner, wrong units, double-consume, dropped obligation** | **Rust Types + `compile_fail` Twins** | Move-only `#[must_use]` `!Clone` permits/tokens with private constructors, paired with **both** a `compile_fail` doctest and a compiling twin. | [type-fences-and-loom.md](./references/type-fences-and-loom.md) |
| **Single-step / bounded bit-precise Rust invariants** | **Kani (CBMC)** (`~1 s` target, `< 30 s` ceiling) | Codec bijections (`encode <-> decode`), preflight capacity conservation, inductive state-machine transitions, sequence rollover, torn-write commits, crypto *usage* via injective stubs (never bit-blast AES/SHA/ECC/LZ77 math). | [kani-cbmc-playbook.md](./references/kani-cbmc-playbook.md) |
| **Multi-step / multi-peer lossy channels, crash loops & liveness** | **Quint (TLC / Apalache) + Rust ITF Replay** | Unbounded drop/reorder/duplicate schedules, reboot/flash-tear recovery loops, cross-transport races. Replay named witnesses + seeded ITF traces directly against production Rust with **zero `_ =>` wildcards**. | [quint-itf-and-alloy-bridge.md](./references/quint-itf-and-alloy-bridge.md) |
| **Relational topology, access control & policy tables** | **Alloy 6 (`6.2.0+`)** | Graph loop-freedom, split-horizon / scope isolation, cryptographic boundary separation, regulatory tables (pre-scaled integer units within `Int` bitwidth). Pair every `check` (`UNSAT`) with a `run` witness (`SAT`). | [quint-itf-and-alloy-bridge.md](./references/quint-itf-and-alloy-bridge.md) |
| **Atomic CAS races & async `await` cancellation** | **Loom** | Exhaustive thread interleavings on real `Atomic*` / mutex primitives (`ExclusiveOwner`, generation-fenced leases, future drop mid-acquire). | [type-fences-and-loom.md](./references/type-fences-and-loom.md) |

---

## 3. Fast Kani Strategy Selection

Pick the narrowest strategy that covers the full invariant surface without unrolling deep state graphs in CBMC (detailed templates in [kani-cbmc-playbook.md](./references/kani-cbmc-playbook.md)):

1. **Inductive Step (`init` + `arbitrary_valid_state` + 1 symbolic transition):**
   - *Use when:* A state machine runs arbitrarily many steps (`ClaimWindow`, `ConfigReader`, `ConnectionSecurity`, `DiscoveryPublisherState`).
   - *How:* Prove `init()` satisfies `assert_invariant(&s)`. Construct `s = arbitrary_valid_state()` via `kani::any()` + minimal structural `kani::assume(...)`, apply **one** symbolic event, and assert `assert_invariant(&s)` + postconditions against an independent oracle.
2. **Universal Symbolic Witness Index (`O(1)` check over `O(N)` storage):**
   - *Use when:* Proving frame/buffer preservation, cache non-interference, or bitmask/SACK window updates.
   - *How:* Replace `for i in 0..LEN { assert!(a[i] == b[i]); }` with `let w: usize = kani::any(); kani::assume(w < LEN); assert!(a[w] == b[w]);`. CBMC universally quantifies `w`, proving every slot without loop unrolling.
3. **`const` Generic Slice-Length Specialization:**
   - *Use when:* Passing a slice through a wire decoder + `copy_from_slice`.
   - *How:* Fix `const LEN: usize` per harness (testing exact capacity, `cap - 1`, `cap + 1`, and small representative frames) while keeping payload bytes, chunk splits, masks, and arrival orders symbolic. Symbolic slice lengths inhibit CBMC branch folding and inflate cover/reachability extraction `5–10×`.
4. **Small Coupled Boundary Witness (`W = 2` across rollover `254, 255, 0`):**
   - *Use when:* Coupling a sender and receiver across sequence wraparound under bounded drop/reorder/duplication, paired with Quint for deep traces.
5. **Concrete Enum-Variant Harnesses (No Symbolic Muxing Over Large Sum Types):**
   - *Use when:* Verifying an engine enum (`Idle | Direct(BigA) | Pipe(BigB)`).
   - *How:* Write one harness per concrete active variant instead of `if kani::any() { Direct(..) } else { Pipe(..) }`, which prevents CBMC from dead-code-eliminating inactive arms (`> 60 s` → `< 1 s`).

---

## 4. Top CBMC Performance Killers (Quick Triage)

If a harness exceeds `5–10 s` (or hits the `30 s` budget), check these six culprits first:

| Symptom / Construct | Why CBMC Stalls | Fast Idiom |
| :--- | :--- | :--- |
| `res.unwrap()` / `res.unwrap_err()` / `assert_eq!(a, b)` | Pulls `core::fmt::Debug` formatting trees into symbolic execution. | `let Ok(v) = res else { panic!("static msg"); };` and `assert!(a == b);` |
| `.iter().enumerate()`, `.filter_map()`, `.into_iter().flatten()` | Closure/adapter state machines explode loop unwinding (`> 57 s`). | Explicit `let mut i = 0; while i < len { ...; i += 1; }` (`~1.1 s`). |
| Multi-word byte-wise `wrapping_mul` checksums (e.g. FNV-1a over 48 words) | Hundreds of chained symbolic 32-bit multipliers stall SAT (`> 90 s`). | Word-wise GF(2) rotate-XOR fold (`acc = acc.rotate_left(5) ^ w`, `< 0.5 s`) or bounded table-free invariant check. |
| `u32 % symbolic_window` or `u128` `/` (`__udivti3`) | Synthesizes full symbolic 64/128-bit software divider circuits (`> 120 s`). | Power-of-2 masks, algebraic identities (`ceil(0.95*N) = N - N/20`), 16-bit residue equivalence + `u64::MAX - W` overflow window, and `#[kani::solver(kissat)]`. |
| Missing `#[kani::unwind(K)]` on bounded loops | Unbounded CBMC unrolling spin. | Add tight `#[kani::unwind(MAX_ITER + 1)]` while keeping unwinding assertions **enabled**. |
| Verbose CBMC logs flooding terminal / agent context | Default output dumps thousands of property lines. | Always run `cargo kani ... --output-format terse -j10` (measure single-harness budgets at `-j4`). |

---

## 5. Non-Vacuity, Independent Oracles & Mutant-Kill Checklist

Every new or edited proof MUST satisfy all five gates before sign-off:

- [ ] **1. Reachability (`kani::cover!`) after assumptions:** Every `kani::assume(...)` is followed by `kani::cover!(...)` witnesses on every boundary (rollover, exact capacity, one-byte-short, `now == deadline` tie) and rejection arm. Verify **100% of covers report `SATISFIED`** and audit any `unreachable` properties.
- [ ] **2. Independent oracle:** Expected wire opcodes, header offsets, bitmasks, and arithmetic bounds are asserted against **independent pinned literals** or **widened integer arithmetic** (`u64`/`i64`/`u128`) — never by calling the same production helper or constant under test.
- [ ] **3. Exact rejection & non-mutation:** Negative paths assert the **specific error variant** *and* prove destination buffers, cursors, replay counters, and active leases remain **unchanged** (`state_after == state_before`).
- [ ] **4. Reverted broken-mutant kill:** Temporarily inject at least one realistic 1-line bug into the production transition (e.g., off-by-one cap, skipped generation check, state mutation before error return), verify Kani/Quint fails with a counterexample, record the kill in the task/commit notes, and revert the mutant.
- [ ] **5. Cross-tool & budget hygiene:** All harnesses finish `< 30 s` at `-j4` (`~1–5 s` target), `compile_fail` doctests pass alongside their compiling twins (`cargo test --doc`), and any shared Rust/Quint/Alloy constants or ITF action tags pass the project's formal-sync / replay tests.

---

## 6. Keeping Sibling Repositories in Sync

When updating this skill with new solver pitfalls or proof patterns, sync and verify parity across sibling checkouts or the standalone skill repository using [sync-skill.sh](./scripts/sync-skill.sh):

```bash
.agents/skills/rust-formal-verification/scripts/sync-skill.sh /path/to/other-repo
.agents/skills/rust-formal-verification/scripts/sync-skill.sh --check /path/to/other-repo
```
