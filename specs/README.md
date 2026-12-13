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
It separates the proof record from current session authorization. The model
keeps a queued mutation attempt reachable after expiration so the commit guard
can be checked. Rust treats a received authentication-required reply as a
transfer failure. OD-23 should project that reply to the Rust abort and treat
the subsequent tag-side authorization checks as model-only transitions.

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

TLC checked 48,685 distinct states with no violations. Seed 42 produced all
twelve witnesses. Temporary model variants swapping the receive slots, skipping
the Direct rewind, or accepting an old proof each failed verification in TLC.

For the negative checks, copy the spec and generated constants into the same
scratch directory. Verify each changed copy with `--main=opendisplay --backend=tlc`.
Change the receive slot from `i - first` to `last - i`, preserve `s.cursor` in
`restartRaw`, or let any positive proof set `verified` to the current challenge
while preserving the original proof ledger. Apply each change independently.

Apalache checked all five invariants through seven transitions. A separate
search at the same bound reached Pipe END ACK from the same initial states.
