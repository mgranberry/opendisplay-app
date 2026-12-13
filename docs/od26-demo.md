# OD-26 demonstration evidence

## Desktop indexed-image smoke run

From the repository root, run:

```sh
cargo run -p od-host --bin od-demo -- batch --jobs 4
cargo run -p od-host --bin od-demo -- batch crates/od-host/fixtures/od26/invalid.tsv
```

The positive batch manifest runs the pinned odd-width Mono, BWR dual-plane,
odd-width Spectra 6 and split Spectra 6 cases. Checked-in serialized Flex
configs are reassembled through `ConfigReaderStorage`, validated as envelopes,
and resolved by `ColorProfile`. The runner validates the requested profile and
pixel codes, then executes framebuffer/layout packing, scanline packing,
Direct, and compressed Pipe. Pipe compression is produced incrementally by
`CompressedFrameStream` from the scanline source, the received compressed bytes
are inflated and compared with the independently pinned packed bytes, and one
DATA frame per session is recovered through timeout retransmission. Each case
prints manifest, fixture and config SHA-256, geometry, scheme, layout and its
plaintext simulated route. The pinned raster source revision is
`f4065cf7c32de2af4cd5fc618ab8c6f3762e683a`.

The negative manifest contains corrupt config CRC, geometry, mode, pixel code
and layout cases, followed by a valid case. Failures remain isolated and all
results are printed in manifest order; the aggregate command exits nonzero.

Evidence collected on 2026-12-12:

- Rust `1.100.1 (20ddd0171 2026-11-25)`, Cargo `1.100.1`.
- 4 manifest cases passed with `--jobs 4`; output matches `--jobs 1` byte for
  byte. The malformed batch exits 1 after reporting five failures and the
  following valid row passing.
- The OD-70 Python layout checker and dual-plane checker passed against the
  clean pinned checkout at the revision above. The OD-24 Rust/Python command
  shadow test also passed against that checkout. These compare layout and
  dual-plane fixture generation plus supported command builder outputs; they
  do not compare compressed streams, authentication, transport scheduling or
  a complete Python image upload.
- `cargo test -p od-proto --test crypto
  session_seals_requests_and_reports_secure_reply_outcomes -- --exact` also
  passed its deterministic crypto-stub session boundary checks. The manifest
  uses explicit plaintext simulated replies.
- `python_layout.tsv` SHA-256:
  `0fc13ad9b4540e8b51d1bb33058ea0bd73c327dca95e3038cbca6b36879f52c3`.
- `python_dual_plane.tsv` SHA-256:
  `785347ecd0b56e5c6617942ca728fa84ded4b2629b9b626eed758be340a6d5f9`.
- This is a local simulation. The Direct session uses explicit plaintext
  simulated replies; it is not a device send or authentication evidence.

## Embedded core cross-build

### Firmware images built 2026-12-12

Both named device targets build experimental TrouBLE peripherals on the shared
`od-device` application core. Platform crates own their Embassy initialization,
BLE controller, interrupts, and logging; the common `no_std` core owns the
Direct upload state and configured mono-frame rendering. They receive
a fixed 9×3 monochrome Direct image and log the packed bytes and decoded pixels.
They lack the discovery and config responses needed by ordinary clients. Neither
example has been run on hardware. The earlier simulated round-trip code remains
in `crates/od-device/src/demo_roundtrip.rs` and is exercised by the host test.

Build from the repository root:

```sh
(cd devices/nrf52 && BINDGEN_EXTRA_CLANG_ARGS='-ffreestanding -include stdint.h' cargo build --release --locked)
(cd devices/xteink-x4 && cargo build --release --locked)
mkdir -p target/od26-firmware
"$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-objcopy" -O binary devices/nrf52/target/thumbv7em-none-eabihf/release/od-device-nrf52 target/od26-firmware/nrf52840.bin
espflash save-image --chip esp32c3 --flash-size 16mb --flash-mode dio --flash-freq 40mhz --merge --skip-padding devices/xteink-x4/target/riscv32imc-unknown-none-elf/release/od-device-xteink-x4 target/od26-firmware/xteink-x4.bin
```

The ESP command used espflash 4.7.0 and its bundled bootloader and default
partition table. It emits a merged image starting at flash offset zero. The X4
flash configuration follows the documented 16 MB ESP32-C3 hardware. Replacing
the bootloader and partition table affects the existing firmware and partition
layout, so preserve a complete flash backup before programming a device.

The shared-core nRF binary is 135,128 bytes, SHA-256
`93521d6a3cd80de29aef2c6fd7ea9cddccf899da646665accc04864c59869e4f`.
The merged shared-core Xteink X4 image is 392,960 bytes, SHA-256
`b49fbe08be0fddccc66f8384e1960a71f95c33187a804adb486b6b3a40e0bf5f`.
The nRF ELF has 4,248 bytes `.data`, 11,568 bytes `.bss` and 1,024 bytes
`.uninit`. The ESP ELF has 7,428 bytes initialized data and 84,648 bytes
`.bss`, including a 72 KiB heap, and 34,776 bytes of code in shared instruction
and data RAM. Peak stack use is unmeasured. Nordic's controller links prebuilt
native libraries and uses bindgen, and Espressif's radio also links native
components. These embedded examples therefore do not establish the architecture
specification's zero-C target.

The installed target `thumbv7em-none-eabihf` is compatible with Cortex-M4
devices such as nRF52840. The following check passed:

```sh
cargo check -p od-proto --target thumbv7em-none-eabihf
```

This only cross-compiles the protocol core. It is not an Embassy firmware build,
does not name a complete board configuration, and provides no stack or static
RAM measurements.

The application core has one host unit test for Direct frame receipt and mono
rendering (`cargo test -p od-device`). Both renamed device targets were rebuilt
in release mode against the shared crate after the consolidation.

## Remaining OD-26 acceptance work

The desktop manifest work is implemented and verified as listed above. OD-26
remains open because the embedded receivers have no physical-run logs or
observed stack measurements, and the requested final nRF52 and ESP32-C3 Xteink
X4 hardware run has not occurred. Firmware builds are build evidence only.
