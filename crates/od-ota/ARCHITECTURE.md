# `od-ota` Architecture and Ownership Registry

**Single source of truth** — [Family & format policy](src/family.rs) governs `FirmwareFamily` classification and fail-closed Stock-vs-Rodie compatibility (`OtaCompatibilityPermit`). [Wire definitions](src/wire.rs) (`ota-rodie`) and [SMP definitions](src/smp.rs) (`ota-smp`) govern OTA command and reply encoding. [Device OTA](../od-device/src/ota.rs) and [Device SMP OTA](../od-device/src/smp_ota.rs) own receiver admission and progress. Flash drivers implement the storage effects.

Crate rules: [AGENTS.md](AGENTS.md) and [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

`od-ota` is a pure-Rust, `#![no_std]`, `#![forbid(unsafe_code)]` wire-framing crate providing the streaming [`OtaHasher`](src/sha256.rs) SHA-256 contract (re-exported from `od_proto::crypto::Sha256Hasher`), feature-gated Unified Compressed BLE OTA wire framing (`0x00A0`–`0x00A3`, feature `ota-rodie`, ON by default), and feature-gated MCUmgr SMP v1/v2 bounded CBOR framing (feature `ota-smp`, OFF by default). Its **only** dependency is `od-proto` (`WireReader`, `WireWriter`, `Sha256Hasher`); software (`od_crypto_rust::sha256::Sha256`) and hardware (`od_esp32::crypto::EspHwSha256`) SHA-256 engines live in `od-crypto-rust` and platform crates (`OD-193`).

## Architecture Diagram

```mermaid
flowchart TD
    Host["Host Uploader (od-host)"] -->|"classify_ota_image / classify_device_family_from_version / validate_ota_compatibility"| Family["src/family.rs (FirmwareFamily & OtaCompatibilityPermit)"]
    Host -->|"encode_start / encode_data / encode_finish / encode_abort"| Wire["src/wire.rs (Stateless OTA Wire Codec)"]
    Host -->|"decode_reply / is_ota_reply_frame"| Wire
    Host -->|"Sha256::digest"| Hash["src/sha256.rs (Sha256 Hasher)"]

    Device["Device Receiver (od-device / od-device-ble)"] -->|"decode_command / is_ota_command_frame"| Wire
    Device -->|"encode_ready_reply / encode_data_ack / encode_finish_ok / encode_abort_ok / encode_error_reply"| Wire
    Device -->|"Sha256::new / update / finalize"| Hash

    Wire -->|"checked BE/LE cursors"| ProtoWire["od-proto::wire (WireReader / WireWriter)"]
```

## Ownership Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / Effects |
| --- | --- | --- | --- | --- |
| Dual-channel firmware family & image format isolation (`OD-200`) | [src/family.rs](src/family.rs) (`FirmwareFamily`, `OtaImageFormat`, `OtaChannel`, `OtaCompatibilityPermit`, `OtaCompatibilityError`, `ImageClassificationError`, `FamilyDetectionError`, `classify_ota_image`, `classify_device_family_from_version`, `classify_device_family_from_commit`, `validate_ota_compatibility`, `validate_rodie_target_architecture`, `is_stock_ota_image`) | Stateless classification & compatibility policy; `#[must_use]` non-`Clone`/`!Copy` `OtaCompatibilityPermit` with private fields | Constructed exclusively by `validate_ota_compatibility` | Host CLI (`od ota`), future Studio OTA wizard, and `#![no_std]` device receivers; guarantees `Rodie` and `StockOpenDisplay` never cross-flash |
| Streaming SHA-256 OTA verification trait contract | [src/sha256.rs](src/sha256.rs) (`OtaHasher`, `Sha256Engine`, `SHA256_LEN`) | Stateless trait re-export of `od_proto::crypto::Sha256Hasher` (`reset`, `update`, `finalize`) | Implemented by `od_crypto_rust::sha256::Sha256` (host / nRF52840) and `od_esp32::crypto::EspHwSha256` (ESP32\*) | Keeps `od-ota` 100% free of software crypto crate dependencies (`OD-193`) |
| Unified OTA wire framing (`0x00A0`–`0x00A3`, `0xFF` errors, feature `ota-rodie`) | [src/wire.rs](src/wire.rs) (`encode_start`, `encode_data`, `encode_finish`, `encode_abort`, `decode_command`, `encode_ready_reply`, `encode_data_ack`, `encode_finish_ok`, `encode_abort_ok`, `encode_error_reply`, `decode_reply`, `is_ota_command_frame`, `is_ota_reply_frame`) | Stateless (writes into caller-provided `&mut [u8]`, borrows `&[u8]` payload) | Pure functions; no shared mutable state | Host uploaders and device GATT/transport dispatchers; delegates bounds-checked encoding/decoding to `od_proto::wire` |
| MCUmgr SMP v1/v2 header, bounded CBOR codec & BLE packet reassembler (feature `ota-smp`) | [src/smp.rs](src/smp.rs) (`SmpHeader`, `SmpOp`, `SmpErrorCode`, `SmpCommand`, `SmpUploadRequest`, `SmpStateWriteRequest`, `SmpImageSlotInfo`, `SmpReassembler`, `decode_smp_request`, `encode_error_response`, `encode_ok_response`, `encode_upload_response`, `encode_state_response`) | Stateless codec functions; `SmpReassembler<CAP>` holds fixed-size `[u8; CAP]` BLE write accumulator | Pure codec functions; `SmpReassembler::{push_chunk, reset}` owned by BLE session | `od-device::smp_ota` and `od-device-ble` (`8D53DC1D-1DB7-4CD3-868B-8A527460AA84` / `DA2E7828-FBCE-4E01-AE9E-261174997C48`); zero heap, bounded explicit `while` loops |
| Wire enums & framing DTOs | [src/wire.rs](src/wire.rs) (`OtaTarget`, `OtaErrorCode`, `OtaStartRequest`, `OtaReadyReply`, `OtaDataAck`, `OtaCommand`, `OtaReply`, `WireError`) | Value types (`Copy`, `#[repr(u8)]` wire enums) | Constructed by callers or `decode_command` / `decode_reply` | Cross-crate wire contract between host and firmware; `OtaTarget` enforces cross-target flash protection on the wire |
| OTA session state, SACK window, decompression, flash staging, reboot/rollback | Delegated outside `od-ota` (`od-device` / `od-device-ble` / `od-host`) | None in `od-ota` | External session owners | `od-ota` intentionally owns no transport, flash, or timer policy |

## Stateful Lifecycle

### `Sha256` Streaming Lifecycle

| Phase | Entry / Transition | Legal Next Transitions | Failure / Reset Semantics |
| --- | --- | --- | --- |
| Initialized | `Sha256::new()` / `Default::default()` (`H0`, empty block, `total_len = 0`) | `update(&mut self, data)` (0..N times), `finalize(self)` | Infallible; `Clone` creates an independent snapshot |
| Absorbing | `update(&mut self, data)` buffers partial 64 B blocks and compresses full blocks | `update(&mut self, data)`, `finalize(self)` | Infallible; `total_len` uses `wrapping_add` |
| Finalized | `finalize(self) -> [u8; 32]` pads (`0x80`, zeros, 64-bit BE bit length) and returns digest | None (`self` consumed by value) | Prevents post-finalize accidental updates at compile time |

### Wire Exchange Sequence (Stateless Codec Contract)

| Step | Host -> Device (`decode_command`) | Device -> Host (`decode_reply`) | Error Path |
| --- | --- | --- | --- |
| Start | `CMD_OTA_START` (`0x00A0`, 40 B: `total_len`, `sha256`, `flags`, `target`) | `OtaReply::Ready(OtaReadyReply)` (12 B) | `OtaReply::Error { op_lo: 0xA0, code }` (3 B) |
| Stream | `CMD_OTA_DATA` (`0x00A1`, 3 + N B: `seq`, `payload`) | `OtaReply::DataAck(OtaDataAck)` (7 B: `highest_seq`, `ack_mask`) | `OtaReply::Error { op_lo: 0xA1, code }` (3 B) |
| Finish | `CMD_OTA_FINISH` (`0x00A2`, 2 B) | `OtaReply::FinishOk` (2 B) | `OtaReply::Error { op_lo: 0xA2, code }` (3 B) |
| Abort | `CMD_OTA_ABORT` (`0x00A3`, 2 B) | `OtaReply::AbortOk` (2 B) | `OtaReply::Error { op_lo: 0xA3, code }` (3 B) |

## Invariants and Evidence

| Invariant | Enforcement | Evidence | Gaps / Notes |
| --- | --- | --- | --- |
| Strict Stock-vs-Rodie OTA family isolation & fail-closed image classification (`OD-200`) | Exhaustive `validate_ota_compatibility` minting private-field `#[must_use]` `!Clone` `OtaCompatibilityPermit`; `classify_device_family_from_commit` requires positive Rodie (`rodie`/`rodie-*`) or Stock (`opendisplay`/`opendisplay-*`/7..=40 hex SHA) identification; `classify_ota_image` requires `RODIE_NRF_IMAGE_MARKER` on raw Cortex-M images and positive project names on ESP-IDF images, rejecting empty, truncated, UF2/ELF, generic Cortex-M, and unrecognized headers | `compile_fail` + compiling twin doctests on `OtaCompatibilityPermit`, unit tests in [src/family.rs](src/family.rs), Kani proof `proof_ota_family_isolation_never_cross_flashes` ([src/family.rs](src/family.rs)), and CLI end-to-end tests in [crates/od-host/tests/ota_dual_channel.rs](../od-host/tests/ota_dual_channel.rs) | Live CLI transport uploaders for Stock channels (`StockMcubootSmp`, `StockSilabsAppLoader`, `StockNordicLegacyDfu`, `StockEsp32Ota`) are tracked separately; `od ota` validates Stock-to-Stock routing and never falls back to Rodie `0x00A0` |
| Allocation-free `no_std`, zero `unsafe` | `#![no_std]`, `#![forbid(unsafe_code)]` in [src/lib.rs](src/lib.rs) | Compiler-enforced | None |
| FIPS 180-4 SHA-256 correctness, `OtaHasher` reset/reuse semantics, and Kani digest mismatch sensitivity | `Sha256Hasher` (`OtaHasher`) implemented by `od_crypto_rust::sha256::Sha256` (off-the-shelf `sha2` + `#[cfg(kani)]` accumulator) and platform HW drivers | Unit tests & Kani proof `proof_kani_sha256_streaming_equivalence_and_mismatch_rejection` in [`crates/od-crypto-rust/src/sha256.rs`](../od-crypto-rust/src/sha256.rs) | `od-ota` compiles zero software SHA-256 code (`OD-193`) |
| Exact buffer capacity, one-byte-short rejection, and command/reply round-trip fidelity | `WireReader` / `WireWriter` bounds checks in [src/wire.rs](src/wire.rs) | Unit test `command_and_reply_round_trips` ([src/wire.rs](src/wire.rs#L317-L370)); Kani proofs `proof_ota_start_and_data_command_roundtrip_and_capacity` ([src/wire.rs](src/wire.rs#L377-L448)) and `proof_ota_reply_roundtrip_error_codes_and_capacity` ([src/wire.rs](src/wire.rs#L451-L514)) | `decode_command` / `decode_reply` do not reject trailing bytes on fixed-size frames (`Start`, `Finish`, `Abort`, `Ready`, `DataAck`, `Error`); framing bounds are enforced by transport layers |
| Unknown wire opcodes, targets, and error codes are rejected | `OtaTarget::from_wire`, `OtaErrorCode::from_wire`, exhaustive `match` in [src/wire.rs](src/wire.rs) | Both Kani proofs above cover all invalid `u8` target and error-code values (`WireError::InvalidField`) | Semantic validity of negotiated fields (`max_window == 0`, `slot_size == 0`) is enforced by host/device session drivers, not `od-ota` |
| SMP v1/v2 8-byte header validation, bounded CBOR uint/upload decode & encode capacity, and `SmpReassembler` split/overflow safety (`ota-smp`) | Reserved-bit/version/op validation in `SmpHeader::decode`, bounded `CborReader` (`for_each_map_entry` / `skip_one_item`) & `CborWriter`, and `SmpReassembler::push_chunk` in [src/smp.rs](src/smp.rs) | Kani proofs `proof_smp_header_roundtrip_and_rejections`, `proof_smp_cbor_uint_roundtrip`, `proof_smp_upload_missing_field_rejected`, `proof_smp_response_encoding_and_capacity`, and `proof_smp_reassembler_splits_and_rejections` in [src/smp_kani_proofs.rs](src/smp_kani_proofs.rs) plus unit tests in [src/smp_tests.rs](src/smp_tests.rs) | Semantic state transitions (upload vs trial vs confirm/rollback) are enforced in `od-device::smp_ota` |
