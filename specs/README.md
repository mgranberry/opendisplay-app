# OD-22 OpenDisplay model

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

Paired Rust integration suites:
- `crates/od-device/tests/od102_connection_isolation.rs` (all 7 OD-102 adversarial cases)
- `crates/od-device-ble/tests/od102_ble_isolation.rs` (shared BLE `StagedPipeRx` + `ConnectionSecurity` isolation)
