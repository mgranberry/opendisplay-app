# OD-22 OpenDisplay model

From the repository root, run:

```sh
npx --yes --package @informalsystems/quint@0.35.0 quint typecheck specs/opendisplay.qnt
npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/opendisplay.qnt --apalache-version=0.62.4 --max-steps=6
npx --yes --package @informalsystems/quint@0.35.0 quint verify specs/opendisplay.qnt --backend=tlc
```

The six-step Apalache check covers early transitions. A full Pipe commit
requires more than six steps, so use TLC to check all four invariants over
the complete finite state graph, including Pipe commits.

The model starts with a retired prefix so four DATA frames span logical indices
254–257 and wire sequence values 254, 255, 0, and 1. The client and device each
choose window limits from 1–3. DATA can be lost or delivered in any order and
notifications can wait while later notifications arrive. The sender can retry
twice. The model permits stuttering and checks safety over bounded executions.

The receiver places distinct decoded bytes by logical index. The source list
represents the original packed framebuffer and the receiver list represents
the output downstream of a trusted decoder. The model abstracts compression,
codec failures, and the retired prefix. ACK bit positions use the generated
mask width, with the four frames bounding which bits can occur. The ACK origin
is model bookkeeping used to check the mapping, while the sender resolves the
8-bit sequence using its window base. The model assumes notifications cannot
survive until their sequence values alias another window, as required by the
Rust SACK implementation.

The authentication abstraction treats a matching nonce as the result of a
trusted transcript check. A locked commit records the verified nonce and the
invariant compares it with the challenge. This covers the commit gate and
invalidation during upload. Cryptographic verification and record replay
protection are outside the abstraction.

The legacy branch models compressed START refusal, source rewind and
uncompressed completion. The ETag branch models another writer changing the
tag before partial START validation. The observations exercise DATA loss,
retry, notification reordering, stale ETag rejection, session expiration,
Pipe END ACK and both legacy completion paths. OD-23 owns Rust trace replay.

To generate one ITF witness for each observation, run:

```sh
mkdir -p target/od22-witnesses
for witness in Loss Retry Reordered StaleEtag Expired PipeEnd LegacyFF Legacy70; do
  npx --yes --package @informalsystems/quint@0.35.0 quint run specs/opendisplay.qnt \
    --backend=typescript --seed=42 --max-steps=25 --max-samples=5000 \
    --observation="$witness" --out-itf="target/od22-witnesses/$witness.itf.json" || exit
done
```

With Quint 0.35.0 and Apalache 0.62.4, the six-step check passed. TLC
checked 142,401 distinct states with no violations and an empty search queue.
Seed 42 produced all eight ITF witnesses. The paths to loss, retry, reordering,
stale ETag, expiration, Pipe END ACK, and the two legacy completions took
12, 13, 12, 2, 12, 25, 7, and 10 transitions respectively.
