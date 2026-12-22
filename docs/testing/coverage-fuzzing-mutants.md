# `od-proto` Coverage, Fuzzing, Differential Oracle & Mutation Gates (`OD-25`)

This document records the coverage baseline and regression gates, libFuzzer targets and deterministic corpus replay, differential zlib inflate oracle (`Proof Roadmap P3.5`), and mutation-testing triage workflow for `od-proto`.

---

## 1. Environment Tooling Status

| Tool | Status in Current Environment | Command / Notes |
| --- | --- | --- |
| `cargo-llvm-cov` | **Installed** (`/home/matthias/.cargo/bin/cargo-llvm-cov`) | Executed directly against `od-proto` for line & region totals. |
| `cargo-fuzz` | **Not installed** (`nightly` toolchain is installed) | 5 libFuzzer targets + 33 seeded corpus fixtures live under `fuzz/`; every seed + PRNG stress loop is deterministically replayed in `cargo test`. Install with `cargo install cargo-fuzz`. |
| `cargo-mutants` | **Not installed** | Scheduling, targeted commands, and high-risk boundary triage are defined in §4. Install with `cargo install cargo-mutants`. |

---

## 2. `cargo-llvm-cov` Coverage Report & Regression Gates

Line and region totals are tracked **separately**, both for the full `od-proto` crate and for handwritten `od-proto` sources excluding schema-generated code (`generated/tlv_schema.rs`, `generated/wire_constants.rs`).

### Summary Totals (Before vs. After `OD-25`)

| Scope | Metric | Baseline (`da5f48a`) | After `OD-25` | Delta |
| --- | --- | ---: | ---: | ---: |
| **All `od-proto`** | **Regions** | 62.87% (9,570 / 15,221) | **64.58%** (9,830 / 15,221) | **+1.71%** (+260 regions) |
| **All `od-proto`** | **Lines** | 66.39% (10,023 / 15,098) | **67.86%** (10,246 / 15,098) | **+1.47%** (+223 lines) |
| **All `od-proto`** | Functions | 51.88% (840 / 1,619) | **52.81%** (855 / 1,619) | +0.93% (+15 functions) |
| **Handwritten `od-proto`** (excl. `generated/`) | **Regions** | 74.79% (8,989 / 12,019) | **76.95%** (9,249 / 12,019) | **+2.16%** (+260 regions) |
| **Handwritten `od-proto`** (excl. `generated/`) | **Lines** | 77.46% (9,483 / 12,242) | **79.28%** (9,706 / 12,242) | **+1.82%** (+223 lines) |
| **Handwritten `od-proto`** (excl. `generated/`) | Functions | 81.22% (718 / 884) | **82.92%** (733 / 884) | +1.70% (+15 functions) |

### Per-Module Breakdown (After `OD-25`)

| File | Regions | Region Cover | Lines | Line Cover |
| --- | ---: | ---: | ---: | ---: |
| `wire.rs` | 80 | 100.00% | 65 | 100.00% |
| `battery.rs` | 275 | 98.55% | 139 | 97.12% |
| `upload_policy.rs` | 124 | 98.39% | 111 | 98.20% |
| `sack.rs` | 405 | 96.54% | 400 | 96.50% |
| `drive_modes/rectangle.rs` | 128 | 96.09% | 125 | 96.00% |
| `budget.rs` | 120 | 95.83% | 100 | 95.00% |
| `crypto.rs` | 305 | **94.75%** (was 47.54%) | 294 | **97.96%** (was 52.04%) |
| `command.rs` | 317 | 91.48% | 294 | 97.28% |
| `session.rs` | 435 | 87.36% | 483 | 90.06% |
| `pipe_sender.rs` | 1,138 | 86.20% | 1,225 | 85.55% |
| `identity.rs` | 295 | 85.76% | 254 | 94.88% |
| `response.rs` | 360 | 83.89% | 387 | 87.86% |
| `drive_modes/partial.rs` | 115 | 82.61% | 138 | 85.51% |
| `lifecycle.rs` | 211 | 81.99% | 226 | 89.38% |
| `drive_modes/config.rs` | 140 | 80.71% | 163 | 87.12% |
| `direct.rs` | 410 | 78.05% | 415 | 84.58% |
| `image_upload/direct_sender.rs` | 338 | 76.63% | 380 | 76.32% |
| `pipe_receiver.rs` | 866 | 75.17% | 967 | 79.11% |
| `pipe.rs` | 713 | 75.04% | 705 | 84.11% |
| `config.rs` | 689 | 74.89% | 624 | 79.49% |
| `image_upload/source.rs` | 492 | 73.98% | 563 | 77.09% |
| `inflate.rs` | 1,366 | 72.91% | 1,270 | 71.97% |
| `drive_modes.rs` | 204 | 68.14% | 209 | 62.68% |
| `config_read.rs` | 358 | 66.76% | 339 | 71.39% |
| `image_upload.rs` | 804 | 63.31% | 974 | 65.71% |
| `direct_receiver.rs` | 930 | 62.58% | 1,008 | 67.86% |
| `drive_modes/sequence.rs` | 401 | **39.65%** (was 29.18%) | 384 | **40.10%** (was 29.95%) |
| `generated/tlv_schema.rs` | 2,721 | 19.37% | 2,375 | 20.46% |
| `generated/wire_constants.rs` | 481 | 11.23% | 481 | 11.23% |

### Regression Gate Commands

Enforce separate line and region floors (ratchet upward as uncovered branches in `drive_modes/sequence.rs`, `direct_receiver.rs`, and `image_upload.rs` are closed):

```bash
# Full crate gate (line and region thresholds enforced independently)
cargo llvm-cov -p od-proto --summary-only --fail-under-regions 64.0 --fail-under-lines 67.5

# Handwritten core gate (excluding schema-generated codecs/constants)
cargo llvm-cov -p od-proto --ignore-filename-regex 'generated/' --summary-only \
  --fail-under-regions 76.5 --fail-under-lines 79.0
```

---

## 3. Fuzz Targets, Seeded Corpus & Differential Inflate Oracle

### Fuzz Targets (`fuzz/`)

| Target | File | Seeded Fixtures | Attack Surface Covered |
| --- | --- | ---: | --- |
| `fuzz_response_aliases` | `fuzz/fuzz_targets/fuzz_response_aliases.rs` | 10 | `ResponseDecoder::decode` across all 6 `SessionPhase` values and 16 key opcodes (`0xFE`, `0xFF`, `0x73`, `0x72`, `0x81`, `0x82`, `0x50`, `0x4D`), `CommandDecoder`, `decode_lifecycle_command/reply`, `decode_config_clear_reply`, `classify_sec2_d2h_frame`. |
| `fuzz_config_tlv` | `fuzz/fuzz_targets/fuzz_config_tlv.rs` | 6 | `FlexEnvelope::parse/parse_validated`, `PacketReader`, `ConfigReader` unordered multi-chunk reassembly, `ConfigWriter` framing & reply handling. |
| `fuzz_pipe_sack` | `fuzz/fuzz_targets/fuzz_pipe_sack.rs` | 6 | `acked_indexes`, `SackWindow::apply_sack` across 8-bit rollover, `PipeReceiver` (SR + GBN) frame handling, `PipeTransfer` replies. |
| `fuzz_direct_fallback` | `fuzz/fuzz_targets/fuzz_direct_fallback.rs` | 6 | `DirectReceiver`, `DirectTransfer`, `ImageUpload` Pipe->Direct fallback & compression refusal (`0xFF`/`0x70`), `EarlyNotificationBuffer`. |
| `fuzz_inflate_differential` | `fuzz/fuzz_targets/fuzz_inflate_differential.rs` | 5 | Differential `ZlibRsEncoder` (`CINFO=1`) -> `BoundedZlibInflater` arbitrary input/output chunk splits + untrusted malformed zlib & `inflate_raw` panic/bounds freedom. |

### Deterministic Replay Commands (No `cargo-fuzz` Required)

```bash
# 1. Replay all seeded corpus fixtures + PRNG fuzz stress + SEC2/sequence coverage in od-proto
cargo test -p od-proto --test od25_fuzz_corpus

# 2. Differential ZlibRsEncoder (CINFO=1) -> BoundedZlibInflater oracle across all 4 inflate modes
cargo test -p od-host --test od25_inflate_differential_fuzz
cargo test -p od-host --features od-proto/inflate-compact --test od25_inflate_differential_fuzz
cargo test -p od-host --features od-proto/inflate-wide-lut --test od25_inflate_differential_fuzz
cargo test -p od-host --features od-proto/inflate-fastloop --test od25_inflate_differential_fuzz
```

### Continuous libFuzzer Execution & Reproducer Workflow

When `cargo-fuzz` is installed (`cargo install cargo-fuzz`):

```bash
# Run a target against its seeded corpus for 60 seconds
cargo +nightly fuzz run --fuzz-dir fuzz fuzz_response_aliases -- -max_total_time=60
cargo +nightly fuzz run --fuzz-dir fuzz fuzz_config_tlv -- -max_total_time=60
cargo +nightly fuzz run --fuzz-dir fuzz fuzz_pipe_sack -- -max_total_time=60
cargo +nightly fuzz run --fuzz-dir fuzz fuzz_direct_fallback -- -max_total_time=60
cargo +nightly fuzz run --fuzz-dir fuzz fuzz_inflate_differential -- -max_total_time=60

# Replay a captured crash artifact
cargo +nightly fuzz run --fuzz-dir fuzz <target> fuzz/artifacts/<target>/<crash-file>
```

When a crash artifact is captured:
1. Copy the minimized artifact into `fuzz/corpus/<target>/` with a descriptive regression filename.
2. Add an exact assertion in `crates/od-proto/tests/od25_fuzz_corpus.rs` (or `od25_inflate_differential_fuzz.rs`) so `cargo test` permanently prevents regressions.

---

## 4. Mutation Testing Schedule & Triage (`cargo-mutants`)

### Schedule

- **Per-PR (targeted diff):** Run `cargo mutants -p od-proto --in-diff <base>..HEAD --timeout 60` on any PR touching `crates/od-proto/src/`.
- **Nightly / Release Gate (full crate):** Run `cargo mutants -p od-proto --timeout 60 --jobs 4 --output target/mutants-od-proto` and publish `outcomes.json` + `missed.txt` as build artifacts.

### Triage Rubric

Every surviving mutant in `missed.txt` must be classified into one of three buckets:
1. **Kill (default):** Add a focused unit/corpus/differential test or Kani harness asserting the exact boundary (e.g., exact error variant, exact wire byte, exact state transition).
2. **Equivalent:** Document why the mutated expression is semantically identical (e.g., saturating arithmetic on an already-validated invariant) and mark with `#[mutants::skip]` only if justified in review.
3. **Tracked:** Record in the table below with owner and follow-up task if it sits in an uncovered legacy path slated for refactor.

### High-Risk Mutation Boundaries Locked Down by `OD-25`

| Module | Critical Boundary / Mutant Class | Verification Lock |
| --- | --- | --- |
| `response.rs` | `0xFE` (`AuthRequired` vs `Nack(FRAME_TOO_LARGE)` vs `AmbiguousGateOrAck`), `0xFF` (`IntegrityFailure` vs `Nack`), `0x73` (`Reply` vs `RefreshSuccess`) | `replay_corpus_response_aliases_and_exact_assertions` + Kani `proofs/response.rs` |
| `crypto.rs` | SEC2 replay check `counter <= last_accepted_counter` mutated to `<`, `counter == 0` / `u32::MAX` bypassed, `classify_sec2_d2h_frame` `< 17 B` boundary | `sec2_record_layer_roundtrip_replay_and_error_paths` + Kani `crypto.rs` |
| `config.rs` | Outer CRC-16 validation bypassed, unsupported version accepted, unknown extended TLV rejected | `replay_corpus_config_tlv_and_exact_assertions` + `config_codec.rs` |
| `sack.rs` / `pipe_receiver.rs` | 8-bit sequence rollover `254 -> 255 -> 0`, `contiguous_sack_mask` boundary (`0, 1, 2, 33`), SR out-of-order reassembly | `replay_corpus_pipe_sack_and_exact_assertions` + `prng_fuzz_*` + Kani `sack/proofs.rs` |
| `inflate.rs` | RFC 1950 `CINFO > 1` accepted, `FDICT == 1` accepted, Adler-32 trailer byte mismatch ignored, `BTYPE == 0b11` / `LEN != !NLEN` accepted, LUT mode divergence | `od25_inflate_differential_fuzz.rs` across all 4 inflate feature modes |
