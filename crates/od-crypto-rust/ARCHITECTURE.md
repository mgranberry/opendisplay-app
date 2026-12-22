# `od-crypto-rust` Architecture and Ownership Registry

**Single source of truth** — The backend owns its key slots. Application session lifetime and claim authorization belong to the caller. Hardware block engines implement the primitive without owning session policy.

Crate rules: [AGENTS.md](AGENTS.md) and [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

`od-crypto-rust` is a pure-Rust, `#![no_std]`, `#![forbid(unsafe_code)]` cryptography backend and handshake crate built on off-the-shelf RustCrypto primitives (`aes`, `ccm`, `cmac`, optional `p256` under `feature = "ecdh"`, `subtle`, `zeroize`). It implements `od_proto::crypto::CryptoBackend` and provides SEC2 (`0x0055` / `0x0056`) and legacy v1 (`0x0050`) KDF and handshake drivers shared by host (`od-host`) and embedded firmware (`od-device` / `od-device-net`).

## Architecture Diagram

```mermaid
flowchart LR
    Callers["Host (od-host) / Device (od-device, od-device-net)"] -->|"CryptoBackend / ccm_* / cmac_transcript"| Backend["src/lib.rs (RustCryptoBackend + AEAD/CMAC)"]
    Callers -->|"V1 / SEC2 Handshakes + Fragmentation"| Handshake["src/handshake.rs (V1AuthClient, Sec2Claim*, Sec2Auth*, Sec2Reassembler)"]

    Backend -->|"pluggable AES-128 block engine"| BlockCipher["BlockCipher128 (SoftwareAes128 or HW AES)"]
    Backend -->|"fallible CSPRNG"| Rng["RandomSource / RngCoreSource"]

    Handshake -->|"SEC2 KDF, transcripts, wrap"| Sec2["src/sec2.rs (SEC2 KDF + Key Wrap + optional ecdh)"]
    Handshake -->|"legacy v1 KDF"| V1["src/v1.rs (v1 CMAC + ECB KDF)"]
    Handshake -->|"wire constants & response decode"| Proto["od-proto (crypto, response, wire_constants)"]
    Backend -->|"implements trait"| Proto
```

## Ownership Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / Effects |
| --- | --- | --- | --- | --- |
| Key-slot table & `CryptoBackend` implementation | [src/lib.rs](src/lib.rs) (`RustCryptoBackend<R, SLOTS, A>`, `RustCryptoError`) | `rng: R`, `aes: A`, `slots: [Option<[u8; 16]>; SLOTS]` | Exclusive `&mut self` (`set_key`, `clear_key`, `clear_all_keys`, `CryptoBackend` methods); `Drop` zeroizes all slots | `od-proto::crypto` record helpers, host and device sessions; `Debug` redacts key bytes |
| Slot-free AES-128-CCM-12 & AES-128-CMAC primitives | [src/lib.rs](src/lib.rs) (`BlockCipher128`, `SoftwareAes128`, `ccm_seal_in_place`, `ccm_open_in_place`, `cmac_transcript`, `cmac_parts`, `ct_eq`) | Stateless (temporary `KeyedBlockCipher` zeroizes its key copy on `Drop`) | Pure functions over caller buffers | Host (`od-host::sec2_client`), SEC2/v1 KDF & key-wrap helpers, and hardware-AES-accelerated firmware paths |
| SEC2 KDF, transcripts, verification code, claim key wrap | [src/sec2.rs](src/sec2.rs) (`aes128_cmac*`, `extract*`, `kdf*`, `kdf_input`, `key_hierarchy*`, `k_v1_at_rest*`, `session_keys*`, `commitment*`, `code_raw*`, `code_from_raw`, `claim_transcript`, `auth_transcript`, `wrap_claim_key*`, `unwrap_claim_key*`) | Stateless helpers; `KeyHierarchy` and `SessionKeys` own derived keys and zeroize on `Drop` | Pure functions; `*_with_engine` variants accept any `BlockCipher128`, default helpers delegate to `SoftwareAes128` | `src/handshake.rs`, hardware-AES firmware paths, and known-answer vector tests |
| P-256 ECDH (`feature = "ecdh"`) | [src/sec2.rs](src/sec2.rs#L317-L424) (`sec2::ecdh::{EphemeralKeyPair, is_valid_point, public_from_scalar, agree_with_scalar}`) | `EphemeralKeyPair` owns a single-use `p256::SecretKey` (redacted in `Debug`) | `generate` creates; `agree(self, peer_xy)` consumes by value | Host (`od-host::sec2_client`) and device (`od-device` / `od-device-net`) SEC2 handshakes |
| Legacy v1 (`0x0050`) KDF helpers | [src/v1.rs](src/v1.rs) (`aes128_ecb_block*`, `derive_session_key*`, `derive_session_id*`, `challenge_response*`, `server_proof*`) | Stateless (stack temporaries zeroized before return) | Pure functions; `*_with_engine` variants accept any `BlockCipher128`, default helpers delegate to `SoftwareAes128` | `V1AuthClient` in `src/handshake.rs`, hardware-AES firmware paths, and vector tests |
| Legacy v1 host auth & record framing | [src/handshake.rs](src/handshake.rs#L48-L250) (`V1AuthClient`, `V1SessionState`) | `V1AuthClient` owns `key` + `pending: Option<V1Pending>`; `V1SessionState` owns `session_key`, `session_id`, `tx_counter`, `last_rx_counter` | `&mut self` (`handle_challenge*`, `verify_proof`, `seal_command`, `open_response`) | Legacy v1 (`0x0050`) host clients using `H2D_KEY_SLOT` (`KeySlot(0)`) |
| SEC2 fragmenter & reassembler (`0x0055`/`0x0056`) | [src/handshake.rs](src/handshake.rs#L252-L370) (`encode_sec2_fragments`, `Sec2Reassembler`) | `encode_sec2_fragments` is stateless; `Sec2Reassembler` owns `cmd_lo`, `sub_op`, `next_seq`, `len`, `buf: [u8; 96]` | `&mut self` (`push`, `reset`); malformed/overflow frames reset state immediately | Host and device SEC2 claim/auth transports |
| SEC2 `0x0055` claiming state machines | [src/handshake.rs](src/handshake.rs#L372-L678) (`Sec2ClaimDevice`, `Sec2ClaimClient`, `Sec2ClaimOutcome`) | `Sec2ClaimDevice` owns `claim_mode` + `ClaimDevState`; `Sec2ClaimClient` owns `uid`, `qc`, `nc`, `qd`, `cd`, `z`, `k_new`, `pending_confirm`, `code` | `&mut self` step handlers; `handle_confirm` clears `claim_mode` on success | Firmware claim handlers and host claiming flows; persistence of `k_new` and physical claim-mode gating are delegated to callers |
| SEC2 `0x0056` session auth state machines | [src/handshake.rs](src/handshake.rs#L680-L926) (`Sec2AuthDevice`, `Sec2AuthClient`, `Sec2AuthOutcome`) | Derived `k_ext` + single-use `pending` session keys and mutual-auth tags | `&mut self` (`handle_hello*`, `handle_finish*`); `pending.take()` enforces one-shot finish | `od-host::sec2_client` and device auth dispatchers; session timeout timers and lockout counters are delegated to callers |

### Intentional Protocol Path Differences

- **Pluggable AES across all primitives and KDFs**: `RustCryptoBackend`, `ccm_*`, `cmac_transcript`, and all `v1::*_with_engine` / `sec2::*_with_engine` KDF and key-wrap helpers route through `BlockCipher128` (supporting `EspHwAes` on ESP32\* and `NrfHwAes` via MPSL ECB on nRF52840). Default unparameterized functions delegate to `SoftwareAes128`.
- **P-256 ECDH software fallback**: `sec2::ecdh` uses off-the-shelf `p256` on host, ESP32-C3 (no HW ECC peripheral), and nRF52840 (no off-the-shelf `no_std` Rust CC310 driver; see [`devices/od-nrf/ARCHITECTURE.md`](../../devices/od-nrf/ARCHITECTURE.md) and [`devices/od-esp32/ARCHITECTURE.md`](../../devices/od-esp32/ARCHITECTURE.md)).
- **v1 vs. SEC2 key slots**: Legacy v1 uses a single session key installed in `H2D_KEY_SLOT` (`KeySlot(0)`) with 64-bit counters; SEC2 derives distinct directional keys (`k_h2d` in `H2D_KEY_SLOT`, `k_d2h` in `D2H_KEY_SLOT`) and a 16-byte `sid` from P-256 ECDH + SP 800-56C CMAC extraction.

## Stateful Lifecycles

### `Sec2ClaimDevice` (`0x0055`)

| State | Legal Transitions | Failure / Abort / Stale Handling |
| --- | --- | --- |
| `Idle` (`claim_mode = false`) | `set_claim_mode(true)` -> `Idle` (`claim_mode = true`) | `handle_begin` rejected with `Rejected(OD_SEC_ERR_NOT_IN_CLAIM_MODE)` |
| `Idle` (`claim_mode = true`) | `handle_begin` -> `AwaitNonce` | Bad length/version -> `MalformedFrame` (remains `Idle`); ECDH failure -> `Backend(e)` |
| `AwaitNonce` | `handle_nonce` -> `AwaitConfirm` (returns 6-digit display code) | `state` replaced with `Idle` before validation; bad length or `abort()` resets to `Idle` |
| `AwaitConfirm` | `handle_confirm` (valid `tag_c`) -> `Idle` (`claim_mode = false`), returns `Sec2ClaimOutcome` | `state` replaced with `Idle`; bad `tag_c` returns `ProofMismatch` without clearing `claim_mode` |

### `Sec2AuthDevice` / `Sec2AuthClient` (`0x0056`) and `Sec2Reassembler`

- **`Sec2AuthDevice` / `Sec2AuthClient`**: `pending` starts `None` -> populated by `handle_hello` / `handle_hello_reply` -> consumed once via `pending.take()` in `handle_finish` / `handle_finish_reply`. Calling finish before hello or twice returns `HandshakeError::InvalidState`; mismatched `tag_c` / `tag_d` returns `ProofMismatch` and leaves `pending = None`.
- **`Sec2Reassembler`**: `seq == 0` starts a new message; any `seq > 0` with mismatched `cmd_lo`, `sub_op`, non-contiguous `seq`, or `len + chunk.len() > 96` resets the reassembler and returns an error. `OD_SEC2_FRAG_LAST` emits `Some(Sec2Message)` and resets counters to `0`.
- **`RustCryptoBackend` slots**: Empty -> `set_key` (zeroizes prior key) -> Populated -> `clear_key` / `clear_all_keys` / `Drop` (zeroizes). Accessing an empty or out-of-range slot returns `RustCryptoError::EmptySlot` / `InvalidSlot` (distinct from `CryptoOpenError::AuthenticationFailed`).

## Invariants and Evidence

| Invariant | Enforcement | Evidence | Gaps / Follow-up |
| --- | --- | --- | --- |
| Allocation-free `no_std`, zero `unsafe`, no custom crypto primitives | `#![no_std]`, `#![forbid(unsafe_code)]` in [src/lib.rs](src/lib.rs); RustCrypto crates in [Cargo.toml](Cargo.toml) | Compiler-enforced | None |
| Decrypt-then-verify wipes unauthenticated plaintext on tag/AAD mismatch | `buf.zeroize()` in `ccm_open_in_place` ([src/lib.rs](src/lib.rs#L101-L108)) and `plain.zeroize()` in `unwrap_claim_key` ([src/sec2.rs](src/sec2.rs#L307-L314)) | `backend_failure_modes_wipe_plaintext_and_open_sec2_record_roundtrip` in [tests/vectors.rs](tests/vectors.rs#L367-L473) | None |
| Key redaction in `Debug`, slot bounds, RNG failure propagation, constant-time MAC compare (`ct_eq`) | Custom `Debug` + `Drop` zeroization on `RustCryptoBackend`, `KeyHierarchy`, `SessionKeys`; `subtle::ConstantTimeEq` | [tests/vectors.rs](tests/vectors.rs) (`V1_kdf`, `V2_key_hierarchy`, `V3_claim`, `V4_auth`, `V8_code`, v1 vectors, and backend failure tests) | `V1AuthClient`, `V1SessionState`, `Sec2ClaimDevice`, `Sec2ClaimClient`, `Sec2AuthDevice`, `Sec2AuthClient`, and `Sec2ClaimOutcome` do not implement `Drop` zeroization for their embedded key/nonce fields |
| P-256 ECDH rejects invalid points and prevents ephemeral scalar reuse | `decode_peer_point` + move-consuming `EphemeralKeyPair::agree(self, ..)` ([src/sec2.rs](src/sec2.rs#L337-L423)) | `ecdh_rejects_bad_points_and_ephemeral_keypair_agrees` in [tests/vectors.rs](tests/vectors.rs#L475-L494) | Feature-gated under `ecdh`; no Kani harnesses inside `od-crypto-rust` |
| Handshake fragmentation, reassembly, and state-machine rejection paths | Bounds checks, injective-stub `CryptoBackend` usage, and single-use `take()` in [src/handshake.rs](src/handshake.rs) | 3 Kani proofs in [src/handshake.rs](src/handshake.rs) (`proof_v1_session_state_counters_and_reject_before_crypto` `12.08 s`, `proof_sec2_reassembler_bijection_and_malformed_rejection` `4.99 s`, `proof_sec2_key_slot_separation_and_fail_closed_gates` `1.00 s`) + downstream integration tests in `od-host` and `od-device` | None |
