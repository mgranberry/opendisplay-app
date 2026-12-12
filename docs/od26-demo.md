# OD-26 demonstration evidence

## Desktop indexed-image smoke run

From the repository root, run:

```sh
cargo run -p od-host --bin od-demo -- fixtures --jobs 4
```

The runner checks the pinned `py-opendisplay` indexed raster vectors through the
production framebuffer target, layout packer, scanline packer and Direct client
session. It includes odd-width Mono, BWR dual-plane and both Spectra 6 vectors.
Fixture rows pin input pixels and expected packed bytes; the fixture source
revision is `f4065cf7c32de2af4cd5fc618ab8c6f3762e683a`.

Evidence collected on 2026-12-12:

- Rust `1.100.1 (20ddd0171 2026-11-25)`, Cargo `1.100.1`.
- 9 cases passed with `--jobs 4`.
- `python_layout.tsv` SHA-256:
  `0fc13ad9b4540e8b51d1bb33058ea0bd73c327dca95e3038cbca6b36879f52c3`.
- `python_dual_plane.tsv` SHA-256:
  `785347ecd0b56e5c6617942ca728fa84ded4b2629b9b626eed758be340a6d5f9`.
- This is a local simulation. The Direct session uses explicit plaintext
  simulated replies; it is not a device send or authentication evidence.

The optional `tools/od-shadow/shadow.py` comparison was not run: it requires a
clean checkout configured through `PY_OPENDISPLAY_ROOT`. When configured, record
that checkout's revision and the operations compared. OD-24's shadow covers
command builders, not authentication, transport scheduling or complete image
uploads.

## Embedded core cross-build

The installed target `thumbv7em-none-eabihf` is compatible with Cortex-M4
devices such as nRF52840. The following check passed:

```sh
cargo check -p od-proto --target thumbv7em-none-eabihf
```

This only cross-compiles the protocol core. It is not an Embassy firmware build,
does not name a complete board configuration, and provides no stack or static
RAM measurements.

## Remaining OD-26 acceptance work

OD-26 remains open. This checkout has no Embassy application examples, no ESP32
target/toolchain, no representative device firmware configuration, and no
physical-run logs. The CLI also does not yet consume a batch manifest or
serialized config/profile fixtures, exercise the compressed Pipe session, test
invalid config/input cases, or report per-case input hashes. Consequently the
desktop indexed-vector smoke and Cortex-M protocol-core cross-build above must
not be reported as completing those requirements. Complete those items and
record actual ESP32/nRF52 hardware or explicitly agreed build-only evidence
before closing the task.
