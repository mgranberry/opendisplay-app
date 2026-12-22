# `od-ota` Architecture and Ownership Registry

**Single source of truth** — [Wire definitions](src/wire.rs) (`ota-rodie`) and [SMP definitions](src/smp.rs) (`ota-smp`) govern OTA command and reply encoding. [Device OTA](../od-device/src/ota.rs) and [Device SMP OTA](../od-device/src/smp_ota.rs) own receiver admission and progress. Flash drivers implement the storage effects.

Crate rules: [AGENTS.md](AGENTS.md) and [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

`od-ota` is a pure-Rust, `#![no_std]`, `#![forbid(unsafe_code)]` crate providing the shared FIPS 180-4 streaming SHA-256 hasher (backed by off-the-shelf RustCrypto `sha2::Sha256` behind the pluggable `OtaHasher` / `Sha256Engine` trait), feature-gated Unified Compressed BLE OTA wire framing (`0x00A0`–`0x00A3`, feature `ota-rodie`, ON by default), and feature-gated MCUmgr SMP v1/v2 bounded CBOR framing (feature `ota-smp`, OFF by default) used by embedded device receivers (`od-device` / `od-device-ble`) and host uploaders (`od-host`). Its only dependencies are `od-proto` (for `WireReader` and `WireWriter`) and `sha2` (`default-features = false`).

## Architecture Diagram

```mermaid
flowchart TD
    Host["Host Uploader (od-host)"] -->|"encode_start / encode_data / encode_finish / encode_abort"| Wire["src/wire.rs (Stateless OTA Wire Codec)"]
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
| Streaming FIPS 180-4 SHA-256 verification & pluggable engine trait | [src/sha256.rs](src/sha256.rs) (`OtaHasher`, `Sha256Engine`, `Sha256`, `SHA256_LEN`) | `Sha256` wraps `sha2::Sha256` (zero heap); `OtaHasher` is an object-safe streaming trait (`reset`, `update`, `finalize`) | Exclusive `&mut self` (`reset`, `update`, `OtaHasher::finalize`) and move-consuming `Sha256::finalize(self)`; stateless `Sha256::digest` | Host image digesting, portable device OTA verification, and hardware SHA-256 board adapters (e.g. `od_esp32::crypto::EspHwSha256`) without pulling HAL crates into `od-ota` |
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
| Allocation-free `no_std`, zero `unsafe` | `#![no_std]`, `#![forbid(unsafe_code)]` in [src/lib.rs](src/lib.rs) | Compiler-enforced | None |
| FIPS 180-4 SHA-256 correctness, `OtaHasher` reset/reuse semantics, and Kani digest mismatch sensitivity | Off-the-shelf `sha2::Sha256` wrapped in [src/sha256.rs](src/sha256.rs) (with deterministic non-constant XOR/rotate accumulator under `#[cfg(kani)]`) | Unit tests `fips_180_4_known_vectors` and `ota_hasher_trait_supports_reset_and_reuse`, plus Kani proof `proof_kani_sha256_streaming_equivalence_and_mismatch_rejection` in [src/sha256.rs](src/sha256.rs) | No custom production SHA-256 compression code |
| Exact buffer capacity, one-byte-short rejection, and command/reply round-trip fidelity | `WireReader` / `WireWriter` bounds checks in [src/wire.rs](src/wire.rs) | Unit test `command_and_reply_round_trips` ([src/wire.rs](src/wire.rs#L317-L370)); Kani proofs `proof_ota_start_and_data_command_roundtrip_and_capacity` ([src/wire.rs](src/wire.rs#L377-L448)) and `proof_ota_reply_roundtrip_error_codes_and_capacity` ([src/wire.rs](src/wire.rs#L451-L514)) | `decode_command` / `decode_reply` do not reject trailing bytes on fixed-size frames (`Start`, `Finish`, `Abort`, `Ready`, `DataAck`, `Error`); framing bounds are enforced by transport layers |
| Unknown wire opcodes, targets, and error codes are rejected | `OtaTarget::from_wire`, `OtaErrorCode::from_wire`, exhaustive `match` in [src/wire.rs](src/wire.rs) | Both Kani proofs above cover all invalid `u8` target and error-code values (`WireError::InvalidField`) | Semantic validity of negotiated fields (`max_window == 0`, `slot_size == 0`) is enforced by host/device session drivers, not `od-ota` |
| SMP v1/v2 8-byte header validation, bounded CBOR uint/upload decode & encode capacity, and `SmpReassembler` split/overflow safety (`ota-smp`) | Reserved-bit/version/op validation in `SmpHeader::decode`, bounded `CborReader`/`CborWriter`, and `SmpReassembler::push_chunk` in [src/smp.rs](src/smp.rs) | Kani proofs `proof_smp_header_roundtrip_and_rejections`, `proof_smp_cbor_uint_roundtrip`, `proof_smp_upload_missing_field_rejected`, `proof_smp_response_encoding_and_capacity`, and `proof_smp_reassembler_splits_and_rejections` plus unit tests in [src/smp.rs](src/smp.rs) | Semantic state transitions (upload vs trial vs confirm/rollback) are enforced in `od-device::smp_ota` |
