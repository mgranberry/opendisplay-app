# OpenDisplay Toolbox configuration fixtures

These binary configurations are generated from the pinned `opendisplay.org`
submodule (`d7d8b5defd35398d5bd8fc444a74d69c706d9d8c`) using its own
`tests/helpers/toolbox-compose.js`, v3 hardware-only composition path, and
schema field encoder for the Wi-Fi cases.
The protocol reference submodule is pinned at
`3b1188064e756c92aa887f930762f9ebf1537827`.

Regenerate the named examples and aggregate corpus from the repository root:

```sh
node tools/od-config-fixtures/generate.js
```

The helper fixes the clock and selects the first (`usb`) power preset for the
hardware corpus; it disables Wi-Fi, keys, Find My, and optional button
behaviors. Three supplemental minimal Wi-Fi configs exercise typical WPA2,
31-byte SSID/password WPA3, and open-network fields.

| File | Toolbox selection | Size | SHA-256 | Rust expectation |
|---|---|---:|---|---|
| `inkplate-5v2.bin` | `inkplate-5v2` / `inkplate-5v2-1280x720` | 423 B | `66cc324a73cd5dae6a7f2e0bfa388caf4969f436b193fc971e9070a27901fc66` | Validates and reassembles from reverse-order 94/96-byte READ_CONFIG chunks. |
| `en04-ep154-200x200.bin` | `en04` / `ep154-200x200` | 1437 B | `5c5c8783aeabd2ec5f61afcaec65f5d9dddb1bf85f1d0268288ac4f57827e57c` | Validates and reassembles. The test pins the `0xB1` sleep sequence and exact nine-byte appended extension. |
| `toolbox-corpus.bin` + `toolbox-corpus.tsv` | 716 hardware selections + 3 Wi-Fi cases | 1,144,687 B | `6f3820540aa2efd96f14f15f8eb8a8009523f555b9115cf9fde6d007dbd3107a` (binary) | Every config validates and reassembles from reverse-order READ_CONFIG chunks; Wi-Fi fields are asserted individually. |

The second fixture exercises the firmware-supported `0xB1` extension that the
pinned protocol header does not describe. Rust validates the declared sleep
sequence length, retains trailing extension bytes, and exposes them separately
so callers can interpret known versions without discarding unknown ones. The
protocol documentation discrepancy remains recorded in
`OpenDisplay Protocol Issues.md` for a later upstream discussion.

The aggregate TSV columns are `kind`, `case`, `board`, `display`, byte `offset`,
and config `length`; binary slices are concatenated in manifest order. The
hardware-only corpus contains all 716 pinned board/display combinations, with
sizes from 423 to 3016 bytes. The three Wi-Fi variants are supplemental field
fixtures, not a full run through the interactive credential UI or encryption
claim flow. Kani symbolic codec proofs cover arbitrary valid bytes across all
generated fixed and variable TLV fields; the corpus itself covers real emitted
values rather than every enum combination.
