# Formal Specifications (Quint / TLC / ITF Replay)

Run the full suite (typecheck, TLC exhaustive verification, and strict Rust ITF
trace replay) across all specs with:

```sh
cargo xtask quint               # default: --all across every specs/*.qnt
cargo xtask quint --typecheck   # typecheck all specs
cargo xtask quint --verify      # TLC finite-state model check
cargo xtask quint --replay      # strict Rust ITF replay (OD_REQUIRE_QUINT=1)
cargo xtask quint --spec ota --spec config_store  # filter to specific specs
```

Each ITF replay harness caches generated traces by spec SHA-256 under
`target/*-itf/`, prefers a local `quint` binary on `PATH` before falling back
to `npx --yes --package @informalsystems/quint@0.35.0 quint`, and skips cleanly
offline unless `OD_REQUIRE_QUINT=1` (or the spec-specific `*_REQUIRE_QUINT=1`)
is set.

## OD-22 `opendisplay.qnt` OpenDisplay transport & auth model

From the repository root, run:

```sh
npx --yes --package @informalsystems/quint@0.35.0 quint typecheck specs/opendisplay.qnt
npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/opendisplay.qnt --apalache-version=0.62.4 --max-steps=7
npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/opendisplay.qnt --apalache-version=0.62.4 --max-steps=7 --observation=PipeEnd
npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/opendisplay.qnt --backend=tlc
```

The model starts after a retired prefix. Logical DATA frames 255 and 256
use wire sequences 255 and 0. Both peers choose window limits from 1–3.
A packet carries its sequence and decoded byte. The receiver resolves the
sequence and places the delivered byte in its slot. Retries reuse retained
packets. Compression and the retired prefix are abstracted. For Rust replay,
advance the sender with acknowledged prefix frames before comparing wire
indices, or verify the base offset at the SACK boundary.

A delayed notification may arrive after a newer one. A future highest may
carry a mask bit that overlaps the active window. The model checks that the
whole future ACK is ignored. As required by the Rust SACK implementation,
the transport must discard old notifications before a sequence value is reused
or a new upload starts.

Authentication models trusted transcript verification and two challenges.
It separates the proof record from current session authorization. A received
authentication-required reply aborts the client operation. The optional
independent tag-side pending commit after abort checks the authorization gate
and is a model-only transition for OD-23.

The Direct fallback consumes a source prefix, then rewinds and sends raw DATA
before completion. Stale partial START produces a replan outcome. Pipe END ACK
and refresh completion are distinct. Compare those replies at their respective
Rust state transitions.

To generate one ITF witness for each observation, run:

```sh
mkdir -p target/od22-witnesses
for witness in Loss Retry Reordered StaleEtag Expired PipeEnd LegacyFF Legacy70 LockedCommit DeniedEnd Recovered FutureAck; do
  npx --yes --package @informalsystems/quint@0.35.0 quint run specs/opendisplay.qnt \
    --backend=typescript --seed=42 --max-steps=35 --max-samples=10000 \
    --observation="$witness" --out-itf="target/od22-witnesses/$witness.itf.json" || exit
done
```

TLC checked 44,577 distinct states with no violations. Seed 42 produced all
twelve witnesses. Temporary model variants swapping sender payload values, skipping
the Direct rewind, or accepting an old proof each failed verification in TLC.

For the negative checks, copy the spec and generated constants into the same
scratch directory. Verify each changed copy with `--main=opendisplay --backend=tlc`.
Change the DATA byte expression from `source[s.next - first]` to
`source[last - s.next]`, select `--invariant=ByteExactReconstructionInv`,
preserve `s.cursor` in
`restartRaw`, or let any positive proof set `verified` to the current challenge
while preserving the original proof ledger. Apply each change independently.

Apalache checked all five invariants through seven transitions. A separate
search at the same bound reached Pipe END ACK from the same initial states.

Delivered ACK fields, including the model-only logical origin, appear in
`deliveredAck` for each notification transition. Reordered and locked commit
witnesses exclude prior expiration and can be projected to an active client.
The swapped-payload check reaches END with received bytes [91, 17].

## OD-102 `connections.qnt` multi-connection isolation model

`specs/connections.qnt` models two peers (`PEER_A = 1`, `PEER_B = 2`) with
independent link lifetimes, monotonic connection generations (`1..=3`),
per-connection authorization, queued messages capturing provenance at enqueue
time (queue bound `<= 2`), upload ownership held through refresh, bounded
inactivity clock (`0..=2`), and independently represented committed vs. staged
payloads (`INIT_IMG = 9`, `IMG_A = 1`, `IMG_B = 2`).

Run full finite-state verification with TLC:

```sh
npx --yes --package @informalsystems/quint@0.35.0 quint typecheck specs/connections.qnt
npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/connections.qnt \
  --backend=tlc \
  --invariant=ExclusiveOwnershipInv,ForeignRequestIsolationInv,RetiredGenerationIsolationInv,CommitIntegrityInv,AuthIsolationInv
```

TLC explored 2,962,085 distinct states (21,011,523 generated, depth 36) in 25 s
with zero invariant violations.

Reachable witnesses (`CompetingStart`, `StaleDiscard`,
`TakeoverAfterDisconnect`, `InterruptedUpload`, `BothClientsSuccess`,
`AuthDenied`) can be checked deterministically via TLC:

```sh
for w in CompetingStart StaleDiscard TakeoverAfterDisconnect InterruptedUpload BothClientsSuccess AuthDenied; do
  npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/connections.qnt \
    --backend=tlc --observation="$w" || exit 1
done
```

Negative controls (verified independently on temporary copies):
- Removing the generation equality check in `live` violates `RetiredGenerationIsolationInv`.
- Removing the `s.phase != "idle"` busy gate on START violates `ExclusiveOwnershipInv`.
- Removing the `isAuth(s, msg.peer)` check in `authed` violates `AuthIsolationInv`.

Paired Rust integration & ITF replay suites:
- `crates/od-host/tests/od102_quint_itf_replay.rs` (all 6 named observations + 250 seeded traces replayed directly against `SharedDevice<6>` / `DeviceCore` / `TransferMux` + two `ConnectionSecurity` instances + `V1AuthClient` / `V1SessionState`)
- `crates/od-device/tests/od102_connection_isolation.rs` (all 7 OD-102 adversarial cases)
- `crates/od-device-ble/tests/od102_ble_isolation.rs` (shared BLE `StagedPipeRx` + `ConnectionSecurity` isolation)

## `ota.qnt` cross-transport OTA slot exclusivity, erase fencing & dual-slot boot model

`specs/ota.qnt` models cross-transport OTA slot exclusivity (`TAG_BLE = 1` vs.
`TAG_IP = 2` via `OtaSlotGuard` / `OtaSlotLease`), single-slot `NrfOtaChannel`
background `erase_worker` completions fenced by `(generation, offset)`
(`OtaEraseResponse::matches`, including async future cancellation dropping the
RAII lease while an erase is still in flight), power-loss/reboot mid-staging,
and dual-slot bootloader confirmation (`Boot -> Swap -> Revert -> Boot`) across
both `ota-rodie` (`finish` atomically arming `Swap`) and `ota-smp`
(`finish_staged` separated from `mark_staged_pending`, `erase_staged` with
temporary lease generation increment and `Revert` rollback protection, and
bounded `confirm_ota_with_retries`).

Run full finite-state verification with TLC:

```sh
cargo xtask quint --spec ota
```

TLC explored 487,948 distinct states (2,785,949 generated, depth 43) with zero
violations across all 5 invariants (`SlotExclusivityInv`, `EraseFencingInv`,
`RollbackSlotProtectionInv`, `BootImageIntegrityInv`, `SmpStagedSeparationInv`).

Reachable witnesses (all 8 verified in TLC and replayed in Rust):
`CompetingTransportBusy`, `StaleEraseDiscarded`, `PowerLossMidStageSafe`,
`RodieUpgradeConfirmed`, `SmpUpgradeConfirmed`, `TrialRollbackRevert`,
`ConfirmAfterTransientRetry`, `RevertBlocksNewOta`.

Negative controls (verified independently on temporary copies):
- Dropping the `slotOwner != TAG_NONE` busy gate in `beginOta` violates `SlotExclusivityInv`.
- Dropping the `eraseRes.gen == slotGen` check in `consumeEraseResult` violates `EraseFencingInv`.
- Allowing `beginOta` while `bootState == "revert"` violates `RollbackSlotProtectionInv`.

Paired Rust ITF replay suite:
- `crates/od-host/tests/ota_quint_itf_replay.rs` (all 8 named witnesses + 250 seeded traces replayed directly against `od_device::ota::{OtaSlotGuard, OtaSlotLease, LocalOtaSlotGuard, LocalOtaSlotLease, OtaEraseRequest, OtaEraseResponse, OtaReceiver, OtaSink, OtaBootState, OtaConfirmOutcome, confirm_ota_with_retries}` + `od_ota::wire` + `od_crypto_rust::sha256::Sha256`)

## `config_store.qnt` 3-sector ping-pong NOR config persistence & boot-loop recovery model

`specs/config_store.qnt` models `od_device::storage::PersistentConfigStore`:
3-sector ping-pong slots (`SLOT_A`, `SLOT_B`, and `BootLog` crash streak `0..=6`),
payload-before-header commit with torn erase/payload/header crash injection,
two-stage boot-loop rollback (`BOOT_LOOP_THRESHOLD = 3`,
`BOOT_LOOP_DEFAULTS_THRESHOLD = 6`), `mark_boot_healthy` with mid-erase and
pre-log-write crashes, and `committedThisBoot` + `!bootHealthy` fencing on
`commit` and `reclaim_inactive_sector`.

Run full finite-state verification with TLC:

```sh
cargo xtask quint --spec config_store
```

TLC explored 5,119 distinct states (27,691 generated, depth 43) with zero
violations across all 5 invariants (`ActiveSlotIntegrityInv`,
`MonotonicGenerationInv`, `RollbackProtectionInv`, `CrashAtomicityInv`,
`FencingInv`).

Reachable witnesses (all 7 verified in TLC and replayed in Rust):
`CommitCrashRecovery`, `BootLoopRollback`, `RollbackConfirmedClean`,
`DoubleFallbackToDefaults`, `CommittedNewConfigFencing`, `UnhealthyCommitBusy`,
`HealthyReclaimAndAdvance`.

Negative controls (verified independently on temporary copies):
- Dropping `not(st.committedThisBoot)` from `canReclaimInactive` violates `RollbackProtectionInv`.
- Dropping `st.bootHealthy` from `canCommit` violates `RollbackProtectionInv`.
- Targeting `activeSlot` instead of `inactiveSector` in `commitCrash` violates `CrashAtomicityInv`.

Paired Rust ITF replay suite:
- `crates/od-host/tests/config_store_quint_itf_replay.rs` (all 7 named witnesses + 250 seeded traces replayed directly against `od_device::storage::PersistentConfigStore` over `CrashableNorFlash` with torn flash fault injection and nRF52 NVMC `nWRITE <= 2` checks)

## `sec2_claim.qnt` SEC2 physical claim window & dual-transport session model

`specs/sec2_claim.qnt` models `od_device::security::claim_window::{ClaimWindow, BoardClaimWindow}`
(closed/open/reserved/expired states, monotonic window generations `1..=2`,
unique nonzero tokens `1..=3`, clock `0..=3`, duration 2) and two competing
transports (`T_BLE = 1`, `T_IP = 2`) running `LiveSec2Session`
(`CLAIM_BEGIN` / `NONCE` / `CONFIRM` / `ABORT`, durable commit vs. commit
failure/disconnect releasing reservation without leaking ownership, physical
reopen superseding an in-flight commit, stale `release_reservation` /
`consume_reservation` token fencing, key rotation, unclaim, and claimed/locked
device rejecting unauthorized claims).

Run full finite-state verification with TLC:

```sh
cargo xtask quint --spec sec2_claim
```

TLC explored 885,557 distinct states (8,161,760 generated, depth 31) with zero
violations across all 5 invariants (`WindowStateWellFormedInv`,
`ExclusiveReservationInv`, `NoUnauthorizedClaimInv`, `TokenFencingInv`,
`SessionIsolationInv`).

Reachable witnesses (all 8 verified in TLC; 7 named witnesses + 250 seeded traces replayed in Rust):
`BleClaimSuccess`, `CompetingBusyReject`, `CommitFailureRecovery`,
`WindowExpiryReject`, `UnauthorizedLockedReject`, `DisconnectReleasesReservation`,
`StaleTokenFenced`, `KeyRotation`.

Negative controls (verified independently on temporary copies):
- Bypassing the `s.reservedToken != 0` busy check in `claimConfirm` violates `ExclusiveReservationInv`.
- Bypassing the token-match check in `staleWindowOp` violates `TokenFencingInv`.
- Bypassing `not(windowActive(s)) or ts.pendingGen != s.winGen` in `claimConfirm` violates `NoUnauthorizedClaimInv`.

Paired Rust ITF replay suite:
- `crates/od-host/tests/sec2_claim_quint_itf_replay.rs` (7 named witnesses + 250 seeded traces replayed directly against `BoardClaimWindow` / `ClaimWindow`, two independent `LiveSec2Session`s with suspended async `commit_config`, `Sec2ClaimClient` with real P-256 ECDH + AES-128-CCM, `encode_sec_status_reply`, and `DeviceSecurityConfig`)
