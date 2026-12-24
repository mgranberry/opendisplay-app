# Kani & CBMC Deep-Dive Playbook

Practical patterns for keeping Kani harnesses **fast (`0.1 s–5 s`, always `< 30 s`)**, **non-vacuous**, and **mutation-sensitive** on real `#![no_std]` and host Rust systems.

---

## 1. Inductive State-Machine Proofs (Unbounded Depth in `O(1)` Time)

Unrolling $k$ transitions from `init()` explores $O(|E|^k)$ paths and still only proves depth $\le k$. Instead, prove **inductive invariance** across two fast harnesses (or one two-part harness):

1. **Base case:** `let s0 = Machine::new(...); assert_invariant(&s0);`
2. **Inductive step:** Construct an **arbitrary reachable pre-state** via `kani::any()` + structural `kani::assume(...)` matching `assert_invariant`, feed **one** symbolic input, and prove:
   - `assert_invariant(&s)` still holds after the step, and
   - the observable output and state delta match an independent oracle.

```rust
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn assert_invariant(w: &ClaimWindow) {
        // Deadline 0 means closed: closed windows cannot hold a reservation.
        assert!(w.deadline_secs != 0 || w.reserved_token == 0);
        // Open windows always carry a non-zero generation.
        assert!(w.deadline_secs == 0 || w.generation != 0);
    }

    fn arbitrary_valid_window() -> ClaimWindow {
        let generation: u32 = kani::any();
        let deadline_secs: u32 = kani::any();
        let reserved_token: u32 = kani::any();
        kani::assume(deadline_secs != 0 || reserved_token == 0);
        kani::assume(deadline_secs == 0 || generation != 0);
        ClaimWindow { generation, deadline_secs, reserved_token }
    }

    #[kani::proof]
    fn proof_claim_window_inductive_open_and_reserve() {
        // Base case
        let base = ClaimWindow::new();
        assert_invariant(&base);

        // Inductive step from arbitrary valid pre-state
        let mut w = arbitrary_valid_window();
        let prev_gen = w.generation;
        let now: u32 = kani::any();
        let dur: u16 = kani::any();

        let out_gen = w.open(now, dur);
        assert_invariant(&w);

        // Independent widened u64 deadline oracle (no u32 wraparound bug shared with impl)
        let expected_end = (u64::from(now) + u64::from(dur)).min(u64::from(u32::MAX));
        if dur == 0 {
            assert!(out_gen == 0 && !w.is_active(now));
        } else {
            assert!(out_gen != 0 && out_gen != prev_gen);
            assert!(!w.is_active(expected_end as u32));
        }

        // Mandatory boundary covers after `kani::assume`
        kani::cover!(prev_gen == u32::MAX && dur > 0, "generation_rollover_skips_zero");
        kani::cover!(dur == 0, "explicit_close");
    }
}
```

**Rule of thumb:** Every `kani::assume(P)` inside `arbitrary_valid_*` **must** be asserted inside `assert_invariant`! If `step()` can produce a state violating `P`, your inductive hypothesis wasn't actually inductive.

---

## 2. Universal Symbolic Witness Probes (`O(1)` Instead of Full-Buffer Loops)

Looping over every byte of a buffer or every slot of a table inside a Kani harness multiplies assertions and unrolling cost. Because CBMC treats unconstrained `kani::any()` variables as universally quantified across all failing traces, **one symbolic witness index** proves the property for **every** index:

```rust
#[kani::proof]
fn proof_rejected_write_preserves_entire_buffer_and_slots() {
    const CAP: usize = 16;
    let mut buf: [u8; CAP] = kani::any();
    let before = buf;

    // Pick ONE arbitrary witness index across 0..CAP:
    let witness: usize = kani::any();
    kani::assume(witness < CAP);

    // Attempt an out-of-bounds or unauthorized operation:
    let res = try_encode_record(&mut buf, /* invalid */ 0xFFFF);
    assert!(res == Err(EncodeError::BufferTooShort));

    // Proves `forall i in 0..CAP: buf[i] == before[i]` in O(1) CBMC clauses!
    assert!(buf[witness] == before[witness]);
    kani::cover!(witness == 0, "first_byte_checked");
    kani::cover!(witness == CAP - 1, "last_byte_checked");
}
```

The same trick works for **bitmasks and SACK sliding windows**: probe one symbolic `slot: u8` (`kani::assume(slot < 32)`) against a signed `i64` arithmetic oracle instead of looping `0..32` (`18.68 s → 0.68 s` in real SACK proofs).

---

## 3. `const` Slice Specialization vs. Symbolic Slice Lengths

When a harness creates `let buf: [u8; 64] = kani::any(); let n: usize = kani::any(); kani::assume(n <= 64); decode(&buf[..n])`, CBMC must keep every length-dependent branch, slice bound, and `copy_from_slice` dynamic — inflating `--assertion-reach-checks` and `kani::cover!` trace extraction **5–10×**.

**Fix:** Specialize the frame/buffer length with `const LEN: usize` in a generic proof helper, and instantiate focused harnesses at the critical wire boundaries (`MIN_HDR - 1`, `MIN_HDR`, representative payload `LEN`, `MAX_CAP`, `MAX_CAP + 1`), while keeping **all payload bytes, splits, flags, and arrival orders symbolic**:

```rust
fn verify_chunk_split_roundtrip<const N: usize>() {
    let payload: [u8; N] = kani::any();
    let split: usize = kani::any();
    kani::assume(split <= N);

    let mut dec = StreamDecoder::new();
    let _ = dec.push(&payload[..split]);
    let done = dec.push(&payload[split..]);
    // ...
    kani::cover!(split == 0, "empty_first_chunk");
    kani::cover!(split == N, "empty_second_chunk");
}

#[kani::proof]
fn proof_split_roundtrip_len5() { verify_chunk_split_roundtrip::<5>(); }
```

---

## 4. Concrete Variant Harnesses (Avoiding Symbolic Enum Muxing)

Never mux a large state-machine enum over a symbolic boolean:

```rust
// DON'T: CBMC must keep both `DirectReceiver` and `PipeReceiver` live across every call!
let mut mux = if kani::any() {
    ActiveProtocol::Direct(arbitrary_direct())
} else {
    ActiveProtocol::Pipe(arbitrary_pipe())
};
mux.on_frame(&frame);
```

Write **separate concrete-variant harnesses** (`proof_mux_when_direct_rejects_pipe_data`, `proof_mux_when_pipe_rejects_direct_data`). CBMC dead-code-eliminates the inactive variant immediately, routinely cutting `> 60 s` timeouts to `< 1 s`.

---

## 5. CBMC-Friendly Production & Harness Coding Rules

1. **No `.unwrap()` / `.unwrap_err()` / `assert_eq!` on `Debug` types in harnesses:**
   ```rust
   // DON'T: drags core::fmt::Debug formatting machinery into CBMC symex
   let v = decode(&frame).unwrap();
   assert_eq!(v.kind, PacketKind::Ack);

   // DO: static string panic + plain boolean assert!
   let Ok(v) = decode(&frame) else {
       panic!("valid frame must decode");
   };
   assert!(v.kind == PacketKind::Ack);
   ```
2. **Explicit `while` loops instead of iterator chains in verified helpers:**
   - Replace `.iter().enumerate()`, `.filter_map(...)`, `.into_iter().flatten()`, and `.all(...)` inside hot Kani-verified functions with `let mut i = 0; while i < slice.len() { ...; i += 1; }`.
   - Even inside `kani::cover!`, prefer `order[0] == 2 && order[1] == 1 && order[2] == 0` over slice `PartialEq` (`order == [2, 1, 0]`).
3. **Treat cryptographic & compression primitives as black-box trait axioms:**
   - Never bit-blast `AES`, `ChaCha20`, `SHA-256`, `P-256`, `Ed25519`, or full `LZ77` search in CBMC.
   - Inject a deterministic, **injective** stub implementation of your crypto/hash trait (e.g., recording `(key_slot, nonce, aad_tag, plaintext)` into a compact tag so any mismatch in key slot, direction byte, counter, or AAD deterministically fails authentication) and prove **protocol usage**: counter monotonicity, rejection *before* decryption, domain separation, key zeroization on 3rd bad tag / disconnect, and no plaintext leakage on error.
4. **Checksum & hash choices in retained/storage proofs:**
   - Sequential byte-wise 32-bit multiplications (e.g., FNV-1a across 192 bytes) build deep multiplier SAT chains (`> 90 s`).
   - For SRAM/RTC corruption detection, a word-wise GF(2) rotate-XOR fold with non-zero salt (`acc = acc.rotate_left(5) ^ word`) is 1 cycle/word on RV32/Cortex-M, linearly injective on 100% of single-bit flips, and verifies in **`< 0.5 s`** in CBMC.
5. **Torn-write commit proofs:**
   - Model power-loss/reset mid-write by passing a `write_word(idx, val)` closure and a symbolic cut point `cut in 1..=TOTAL_WRITES` that drops all writes once `step >= cut`:
   ```rust
   let cut: usize = (kani::any::<usize>() % (TOTAL_WRITES - 1)) + 1;
   let mut step = 0usize;
   Slot::write_committed(&new_payload, |idx, val| {
       if step < cut {
           ram[idx] = val;
       }
       step += 1;
   });
   assert!(Slot::validate(&ram) == Err(RetentionError::EmptyOrTorn));
   ```
6. **Loop unwind & solver attributes:**
   - Always keep Kani's unwinding assertions **enabled** (never pass `--no-unwinding-checks`). Set `#[kani::unwind(MAX_ITER + 1)]` (or `MAX_SLOTS + 3` when sorting/scanning fixed slot arrays).
   - Try `#[kani::solver(kissat)]` on bit-heavy harnesses when default `cadical` exceeds `10 s`.
   - Run `cargo kani -p <crate> --harness <filter> --output-format terse -j10` during local iteration; measure per-harness `< 30 s` budgets at `-j4` so 10-way SAT contention doesn't distort timings.
7. **Eliminating `u128` Division (`__udivti3`) & 64-Bit Multiplier-Divider SAT Stalls (`> 120 s → < 10 s`):**
   - Widening `u64` ratio/percentile math to `u128` (`((n as u128) * 95).div_ceil(100)`) lowers 128-bit division to a software `__udivti3` loop in LLVM/CBMC (`> 120 s`), and proving unconstrained 64-bit `N - N / 20 == ceil(95 * N / 100)` stalls SAT on 64-bit multiplier-divider equivalence (`> 30 s` even with `kissat`).
   - **Two-part fix:**
     1. Use overflow-free 64-bit algebraic identities in production where possible (e.g., `ceil(0.95 * N) = ceil(N - N / 20) = N - N / 20` holds for every `N: u64` with zero intermediate overflow).
     2. Split the Kani proof into **(a) exhaustive 16-bit residue/censoring equivalence** (`0..=65_535`, covering every mod-20/100 boundary against `95 * N <= 100 * r` under `#[kani::solver(kissat)]` in `< 10 s`) + **(b) top-of-range `u64::MAX - 4096 ..= u64::MAX` overflow/monotonicity check**.
8. **Host / Simulator `f64` Ratio & Right-Censored Metric Proofs:**
   - While `#![no_std]` MCU compliance/scheduling paths stay integer-only, host/simulator scoring kernels (extracted into a dependency-minimal `*-scoring` crate free of `arrow`/`parquet`/`ring`/HTTP deps) can prove IEEE-754 `f64` summary math directly in Kani (`< 5 s`): assert `None` on zero denominators (or right-censored tails where unresolved count exceeds the percentile tail), and assert `!val.is_nan() && val.is_finite() && (0.0..=100.0).contains(&val)` whenever `Some(val)` is returned.
