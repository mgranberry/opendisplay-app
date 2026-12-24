# Compile-Time Capability Tokens, `compile_fail` Twins & Loom Concurrency

Formal verification is fastest when invalid states and ownership bugs are rejected by `rustc` before any solver runs, and when atomic/async synchronization is checked under exhaustive thread interleavings.

---

## 1. Move-Only Capability & Obligation Tokens ("Make Illegal States Unrepresentable")

Encode one-shot permissions, reservations, staged replies, and post-commit obligations as linear/affine types rather than `bool` flags or `Copy` integer IDs:

1. **Distinct newtypes for distinct concepts:** Never pass raw `u32` for both `Generation` and `ReservationToken` (on the first operation after boot where `gen == 1` and `token == 1`, passing `gen` instead of `token` silently passes unit tests and breaks only after a retry!).
2. **Move-only `#[must_use]` obligations:**
   - Mark one-shot permits and obligations (`PublishToken`, `OwnerLease`, `SleepGuard`, `RebootObligation`, `PreparationTicket`, `ClaimToken`, `EffectBatch`) with `#[must_use = "dropping ... without handling ..."]`.
   - Omit `Clone` and `Copy`, keep fields/constructors private to the authoritative module, and consume `self` by value on the terminal transition (`consume(self)`, `publish_if_current(self, ...)`).
3. **RAII leases for cross-task / cross-transport resources:**
   - Gate shared hardware or slots behind RAII drop guards (`OwnerLease`, `SleepGuard`, `ActivePeripheral`) rather than manual `acquire()` / `release()` pairs so early `?` returns, NACKs, and cancelled `select!` futures cannot strand ownership.
4. **Close the `serde::Deserialize` invariant backdoor (`#[serde(from = "Raw...")]` / `try_from`):**
   - Whenever a struct maintains a representation invariant enforced by its constructor (e.g., sorted/deduplicated slices required for `binary_search`, non-zero tokens, or cleared permissions on untrusted roles), keep its fields private **and** route `Deserialize` through a private raw shadow struct (`#[serde(from = "RawFoo")]` or `#[serde(try_from = "RawFoo")]`). Plain `#[derive(Deserialize)]` on a normalized struct lets JSON/wire inputs bypass `Foo::new()` and silently corrupt `binary_search` or permission invariants.

---

## 2. Mandatory `compile_fail` + Compiling Twin Doctests

A `compile_fail` doctest by itself is dangerously easy to make **vacuously green**: a typo in a crate path, a missing feature gate, or a renamed import causes compilation to fail for the *wrong* reason, and `cargo test --doc` happily reports `ok`!

**Rule:** Pair **every** `compile_fail` doctest with an adjacent **compiling twin** doctest that is identical except for the single forbidden line (double-use, private field access, dropped borrow, or cross-type confusion):

```rust
/// Move-only reservation token minted by [`ClaimWindow::try_reserve`].
///
/// ## Compile-time single-consumption fence
///
/// Consuming a token once compiles cleanly (compiling twin):
/// ```
/// use my_crate::claim::ClaimWindow;
/// let mut win = ClaimWindow::new();
/// let gen = win.open(100, 60);
/// let tok = win.try_reserve(105, gen).expect("reserved");
/// win.consume_reservation(tok);
/// ```
///
/// Reusing a consumed token fails to compile (`!Copy`, `!Clone`):
/// ```compile_fail
/// use my_crate::claim::ClaimWindow;
/// let mut win = ClaimWindow::new();
/// let gen = win.open(100, 60);
/// let tok = win.try_reserve(105, gen).expect("reserved");
/// win.consume_reservation(tok);
/// win.release_reservation(tok); // ERROR: use of moved value `tok`
/// ```
#[must_use = "a ClaimToken reservation must be consumed or explicitly released"]
#[derive(Debug, PartialEq, Eq)]
pub struct ClaimToken(NonZeroU32);
```

Always wire `cargo test --doc --workspace` into CI!

---

## 3. Loom Interleaving Proofs for Atomics & Async Cancellation

Kani models sequential execution (treating atomic fences sequentially). Whenever a primitive uses `core::sync::atomic::Atomic*` CAS/load/store or `Mutex` across concurrent tasks/threads (e.g., `ExclusiveOwner`, `OtaSlotGuard`, `TargetLeaseRegistry`):

1. **Swap `core::sync::atomic` for `loom::sync::atomic` under `#[cfg(loom)]`:**
   ```rust
   #[cfg(loom)]
   use loom::sync::atomic::{AtomicU8, Ordering};
   #[cfg(not(loom))]
   use core::sync::atomic::{AtomicU8, Ordering};
   ```
2. **Prove three concurrency scenarios under `loom::model(|| { ... })`:**
   - **Contended acquire:** Two threads race `try_acquire(TAG_A)` vs `try_acquire(TAG_B)` — assert exactly one succeeds (`Some(lease)`), the loser sees `None`, and after the winner's `lease` drops, a subsequent `try_acquire` succeeds.
   - **Generation rollover / ABA fencing:** Thread A acquires, cancels/drops, Thread B re-acquires, and a delayed stale callback from Thread A attempts release — assert Thread B's active lease is untouched.
   - **Future drop / cancellation mid-flight:** Simulate dropping an async future at every yield point while holding or awaiting a lease, asserting zero leaked locks on teardown.
3. **Run command:**
   ```bash
   RUSTFLAGS="--cfg loom" cargo test -p <crate> --lib loom_tests --release
   ```
