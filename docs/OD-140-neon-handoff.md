# Neon handoff · 2026-12-20

Reviewed `c44f2a6^..4172489` on `od-100-render-shadow-now` against [the persistence and Flex review](OD-97-99-and-flex-review.md) and [OD-140 review](OD-140-independent-review.md).

**The RTC0 borrow panic fix stands.** Keep the driver-owned staging buffer and session-close gate. The follow-up found three behavior gaps and a proof bound worth extending. The follow-up commits are local on the same branch.

| Commit | Change |
|---|---|
| `751acdc` | OD-99 extends duplicate proofs to length two |
| `e486c0d` | OD-140 preserves a pending request error on an idle START |
| `ae001dc` | OD-97 / OD-133 reject non-divisible image geometry and requalify advertising after timeout |

## Prior findings and corrections

| Area | Independent result |
|---|---|
| OD-97 #1 | The sync and async three-generation regression passes. Shared can_commit rejects the destructive overwrite before erase. Both boards translate Busy. |
| OD-97 #2 | Both service loops distinguish a consumed disconnect event from a pending one. The delayed-event and timeout tests pass. The timeout follow-up below closes the remaining early confirmation path. |
| OD-97 #3 | Real Flex stage, CS and LUT checks are present. Found and fixed one geometry mismatch described below. |
| OD-133 / 134 / 136 #4–6 | Unsupported SET_PIN combinations fail closed. Reversed, repeated, inconsistent and incomplete slice groups are rejected. Fast-tail semantic failure retains the validated full tail. All 31 panels and 80 catalog modes passed the host fixture. The uniform payload still cannot establish physical routing of asymmetric halves. |
| OD-140 #1–2 | Static 512-byte staging removes the caller-pointer lifetime issue. Bounds reject nonempty operations at zero. Aligned empty ranges bypass the controller. A 4 KiB write now uses eight separate staged operations, so old throughput figures cannot be assumed for this receiver. |
| OD-99 / 125 | The seven reviewed harnesses passed. Extended the all-slots-pending duplicate case to include retries of length two, keeping the one-byte checks. The ETag assertions preserve the established value on start and failed refresh. |

### Flex geometry

An isolated host reproduction used the existing 8×8 mono fixture, a full mode with IMAGE_SLICE 0/3, 1/3, 2/3, then END. The original commit validator accepted it because image_count was nonzero. Frame preflight rejected it because eight bytes cannot be split into thirds. [SequenceSummary::plane_bytes](../crates/od-device/src/flex_epd.rs#L142) now supplies the same check for config acceptance, preflight and execution, including differential planes. The regression asserts all three reject the layout before SPI. Valid halves still pass.

### Timeslot callback

A single-thread host mock exercised the actual callback branches, write chunk loop and do_op with synthetic MPSL calls, a stub flash operation and no radio. BLOCKED and CANCELLED resubmitted. Stale IDs had no effect. The second half of a 1,024-byte write waited for matching SESSION_CLOSED.

One synthetic sequence exposed a gap in [START handling](../devices/od-nrf/src/timeslot_flash.rs#L324). Return an error on the BLOCKED re-request, then inject START for that same ID before polling the original future. The operation is None, yet the old callback published success and replaced the error. The new guard returns END without touching the result. The mock changed from Ready(Ok(())) to Ready(Err(Mpsl(-1))). No evidence establishes this signal order on silicon. This is defensive hardening, separate from the captured RTC0 fault.

### Offline confirmation after disconnect timeout

The previous patch skipped on_ble_offline after an unconfirmed drain but returned a zero-sized token. A due confirm_advertising_healthy could immediately run at the top of the next accept loop, before the controller accepted another advertisement. [ReadyToAdvertise](../crates/od-device-ble/src/lib.rs#L1180) now carries confirmed_offline. Both loops use it for maintenance and the common accept path invalidates the old deadline after timeout. The new regression exercises a due confirmation, a confirmed drain, a timeout and a fresh stable advertising window.

### Limits and next work

- SESSION_IDLE after deliberately forgetting a pending future leaves active_session set. The mock observed a subsequent write stay pending. The staged bytes remain valid. A forgotten future skips the close guard, unlike ordinary cancellation. No production forget path was identified. Avoid treating mem::forget as a supported cancellation mechanism.
- The separate 50 ms advertising-stop drain remains best effort. A confirmed connection disconnect and a controller-confirmed advertising stop are different events. Do not use this timeout to infer a hardware guarantee.
- Upstream fork `aa86c62` locally checked against upstream/main. Main already masks RTC0 and TIMER0 for nRF52. The branch adds the continuation read-mode reset and read bounds. It does not replace the local staging and session changes. No PR was opened.
- The original SIGINT case confirms interrupted transport and successful fresh upload. It cannot identify a specific NVMC instruction at interruption. The operator separately reports successful unconfirmed-image rollback. This board uses embassy-boot-nrf. The 6-second probe timeout and 32-second success do not establish the exact duration of a swap.

## Verification and proof scope

- Locked offline workspace tests passed at 4172489 (481) and after the follow-up (482). Workspace formatting, Clippy with warnings denied and generated spec drift check passed.
- The nRF52 release, no-default release and release Clippy passed with the local freestanding clang include settings. Release packaging used the existing stage-two bootloader. The X4 release, no-default and sleep-trial builds passed. All 33 distinct nonempty valid feature sets also passed release builds, including gray4 variants. Mutually exclusive experimental controls were excluded.
- Seven focused Kani harnesses passed on the reviewed commits with 18/18 covers. Timings below are seconds from Kani 0.68.0 with four workers. The earlier 201/201 full run was Neon's. The reported full-suite and per-harness time overruns still need attention. This review did not run another full suite.

| Harness | Reviewed | After proof extension |
|---|---:|---:|
| All three occupied, chunk zero, one byte | 10.54 | 16.74 |
| All three occupied, nonzero, one byte | 11.23 | 19.41 |
| All three occupied, chunk zero, two bytes | — | 15.65 |
| All three occupied, nonzero, two bytes | — | 16.41 |
| proof_tlv_mode | 0.62 | unchanged |
| proof_action_single_entry_bounds | 5.34 | unchanged |
| proof_panel_acceptance_matches_minimum_tail_length_and_flags | 1.65 | unchanged |
| proof_display_mode_sequence_and_extension_acceptance | 3.92 | unchanged |
| proof_pipe_receiver_drive_pipelined_lifecycle_and_etag | 13.67 | unchanged |

The original three-slot helper assumed the duplicate length was one even though prior lengths could be one or two. The [extended proofs](../crates/od-proto/src/config_read.rs#L1866) retain the original branches and specialize the two-byte cases. All four passed with 12/12 covers. An initial reverse-order array comparison exhausted the memcmp unwind limit. Explicit element comparisons proved the same condition with the original unwind bound.

```sh
cargo test --workspace --offline --locked
scripts/quality-gate.sh pre-commit
cargo kani -p od-proto --output-format terse -j4 --harness inductive_duplicate_all_three
```

Local-only session mock, from the repository root on this machine. It extracts source by name and substitutes host stubs. This is review evidence, not a permanent hardware simulator or CI test.

```sh
d=$(mktemp -d)
python3 devices/nrf52/target/od140-review/session_mock.py > "$d/mock.rs"
rustc --edition=2021 "$d/mock.rs" -o "$d/mock"
"$d/mock"
```

## Images and deployment

The saved `devices/nrf52/target/od140/` files, OD-128 incident notes and OTA watcher were left untouched. New local artifacts live under `devices/nrf52/target/od140-review/`. No changes were flashed to X4 or Office.

| Image | App bytes | SHA-256 |
|---|---:|---|
| Earlier timeslot-flash-fix.bin, recovery test | 414432 | `8944d48cdfc72d2df509c377c1bf18fc40ddab7ba09562ba3b8ead95dd167d35` |
| Clean 4172489 rebuild, comparison only | 416344 | `951c69167ec55ee6e8a49bedff3be87913c3d1d4378779a47acc7b5008a2b5dc` |
| review.bin, with Flex and START fixes | 416288 | `0a8f0ff1cd681f8a1b79f3f440c0e9ff488313475de7d57aa06ad70869abe5b6` |
| final.bin, adds disconnect-timeout fix | 416136 | `b94c48bb2fe3cc48d7eceab2fc3f713f4927a703452bb9d0a63f2ee73a09d5e4` |

The earlier SIGINT at 16,320–17,280 compressed bytes, prompt re-probe and 99.64 s recovery transfer are operator-reported results for the first artifact. They do not independently establish the later driver's behavior. The receiver runs the preceding image during an upload.

### Bedroom Mono outcome

Two uploads to E1:96:E3:FA:E5:EC completed. Both rebooted and returned the same nRF52840, 800×480, 244-byte maximum payload and four display modes.

| Local evidence | Transfer | Result |
|---|---:|---|
| target/nrf-ota-1w392hd4 | 113.94 s | review.bin accepted and reconnected |
| target/nrf-ota-3j4uw9a8 | 114.41 s | final.bin accepted, reconnected at 14:56:06 CST |

The second transfer exercised the preceding staged receiver, assuming the first image remained active. The identity command cannot attest the running digest. The final image was the last payload sent. No further flash loop is running. Preserve these logs for comparison. The runs were not controlled throughput benchmarks.

**Next for Neon.** Keep the staged receiver. If extending test coverage, use a permanent host-side callback harness with explicit session lifetime and close sequencing. The separate upstream fork still needs review before submission. No new hardware stress series is needed for this handoff.
