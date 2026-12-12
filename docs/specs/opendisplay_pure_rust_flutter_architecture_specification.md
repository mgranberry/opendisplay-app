# OpenDisplay Multi-Platform Studio & Pure-Rust Protocol Engine
**Technical Architecture & Formal Verification Specification**

---

## 1. Executive Summary & Core Constraints

This specification defines a cross-platform **OpenDisplay** sender, multiplexer, and hardware studio built with a **Flutter UI** (targeting Android, Web/WASM, Windows, macOS, Linux, and unsigned iOS) backed by a **100% pure-Rust core** (`#!(forbid(unsafe_code))` in protocol crates, zero C dependencies, zero `bindgen`/`cc` build scripts).

### Key Architectural Mandates
1. **Zero-C Pure Rust Wire Protocol (`od-proto`)**: `#![no_std]`, zero-allocation, zero-dependency Rust crate suitable for both host platforms and bare-metal `embassy-rs` firmware on **ESP32** (`esp-hal`) and **nRF52/nRF54** (`embassy-nrf`).
2. **Mechanical Compliance with `opendisplay_protocol.h`**: An `xtask` pure-Rust specification compiler parses `opendisplay_protocol.h` and the `ble_proto` v1.6 TLV YAML schema directly as inert specification text, emitting strongly typed Rust wire constants, codecs, and Quint constants with a CI SHA-256 drift gate.
3. **Formal Verification & 100% Test Coverage**: Verified via **Kani** bounded model checking, **Quint** temporal state-machine verification (with Informal Trace Format replay against Rust), mutation testing (`cargo-mutants`), and clean-room differential testing against `py-opendisplay`.
4. **Pluggable Streaming Compression & Piped Write**: A caller-owned zlib encoder emitting a 512-byte-window stream feeds the `0x0080`–`0x0082` sliding-window Selective-ACK (SACK) Pipe protocol, with automatic capability downgrade to `0x0070`/`0x0076`. The protocol core defines the interface; backend selection and memory use stay outside it.
5. **Drawing and Pull Sources**: Supports `DrawTarget` rendering where a target is appropriate and bounded, zero-full-frame `ScanlineSource` pulls for low-RAM displays. Pull-based rendering does not require a retained framebuffer.
6. **Externalized Pure-Rust Cryptography**: Zero crypto primitives inside `od-proto`; injected via a clean `CryptoBackend` trait (with pure-Rust `RustCrypto`, hardware peripheral adapters for ESP32/nRF52, and an optional isolated C-ABI adapter crate if external HSMs are ever bridged).
7. **Host Dithering & Android OS Deep Integration**: Uses `epaper-dithering-core` above the protocol layer for OKLab perceptual gamut mapping, paired with an Android `NotificationListenerService` rich-media compositor, an AIDL + `SharedMemory` IPC multiplexer with an interactive permission broker, native gallery playlists, and Google Images search/crop integration.

---

## 2. System Architecture & Pure-Rust Workspace Layout

```text
┌────────────────────────────────────────────────────────────────────────────┐
│                   Flutter UI (Android, Web, macOS, Win, Linux, iOS)        │
│  Studio Canvas (Paper Shader) │ Fleet Manager │ Notification Rules │ Search │
└───────────────┬───────────────────────────────────────────┬────────────────┘
                │ flutter_rust_bridge v2 (FFI / WASM)       │ MethodChannel / EventChannel
┌───────────────▼───────────────────────────┐ ┌─────────────▼────────────────┐
│        od-host (std Rust Coordinator)     │ │   Android Native Services    │
│ • od-imaging (epaper-dithering-core,      │ │ • NotificationListenerService│
│   cosmic-text, ODL scene compositor)      │ │ • AIDL Service + SharedMemory│
│ • od-ota (MCUboot SMP, Silabs, ESP, DFU)  │ │ • Scoped Permission Broker   │
│ • Transport Drivers (btleplug, Tokio TCP) │ │ • Android BLE Gatt / Keystore│
└───────────────┬───────────────────────────┘ └─────────────┬────────────────┘
                │                                           │
┌───────────────▼───────────────────────────────────────────▼────────────────┐
│         od-proto (#![no_std], #![forbid(unsafe_code)], 0 deps, 0 C)        │
│ • Generated opendisplay_protocol.h & ble_proto v1.6 TLV Wire Codecs        │
│ • 0x0080–0x0082 Sliding-Window Pipe SACK & 0x0070/0x0076 Direct Fallback   │
│ • Pluggable 512B-Window zlib Encoder Interface                             │
│ • Dual Renderer: Framebuffer<'a> & ScanlineSource (0-FB streaming)         │
│ • Externalized CryptoBackend Trait (Zero internal crypto)                  │
└────────────────────────────────────────────────────────────────────────────┘
       ▲ (Direct Cargo dependency in bare-metal Embassy apps)
       └─────── esp-hal (ESP32-S3/C3/C6) & embassy-nrf (nRF52840/nRF54L15)
```

### Cargo Workspace Crates
* **`crates/od-proto`**: `#![no_std]`, `#![forbid(unsafe_code)]`, **0 dependencies**, **0 C files**, **0 `build.rs`**. Sans-I/O protocol engine (`PollResult = Transmit(Frame) | WaitNotification | Timer(Ms) | Complete(Event)`).
* **`crates/od-crypto-rust`**: `#![no_std]` pure-Rust implementations of `od_proto::CryptoBackend` using **RustCrypto** (`aes`, `ccm`, `gcm`, `cmac`, `hmac`, `sha2` — 100% pure Rust with zero `ring`/`aws-lc-rs` C/assembly blobs), plus feature-gated hardware crypto adapters for `esp-hal` and `embassy-nrf`.
* **`crates/od-ota`**: Pure-Rust transport-agnostic firmware update state machines (`minicbor` pure-Rust CBOR for MCUboot SMP, Silabs `.gbl` AppLoader OTA, ESP32 OTA streaming, and Nordic Legacy BLE DFU).
* **`crates/od-imaging`**: Pure-Rust `std` imaging pipeline combining `epaper-dithering-core` (v7.1+), `image`, `cosmic-text` (pure-Rust font shaping/rasterization without C FreeType/HarfBuzz), and an OpenDisplay Language (ODL) layout compositor.
* **`crates/od-host`**: Async session multiplexer, SQLite device/key vault, pure-Rust mDNS (`_opendisplay._tcp.local.`) discovery, BLE (`btleplug`), LAN TCP (`2446`), and `flutter_rust_bridge` exports.
* **`tools/od-specgen` (`cargo xtask`)**: Pure-Rust parser for `opendisplay_protocol.h` and `ble_proto_v1_6.yaml`, generating `wire_constants.rs`, `tlv_schema.rs`, and `generated_constants.qnt`.

---

## 3. Zero-C Compliance Pipeline (`opendisplay_protocol.h` → Rust)

Upstream `OpenDisplay/opendisplay-protocol` restricts `src/opendisplay_protocol.h` to simple `#define` literals so non-C tooling can parse it deterministically. It also reuses byte values across contexts (e.g., `0x73` is both `RESP_LED_ACTIVATE_ACK` and `RESP_DIRECT_WRITE_REFRESH_SUCCESS`; `0xFF` is both `RESP_NACK` and `RESP_DIRECT_WRITE_ERROR`), and scopes NACK error codes to the echoed command opcode.

### 3.1 `cargo xtask sync-spec` Code Generator
1. **`upstream/opendisplay-protocol/src/opendisplay_protocol.h` → `crates/od-proto/src/generated/wire_constants.rs`**:
   * Emits flat `pub const` definitions preserving aliased constants without enum discriminant collisions.
   * Emits opcode-scoped strongly typed newtypes (`CommandOpcode(u16)`, `PipeNackCode(u8)`, `AuthStatus(u8)`).
   * Stamps `pub const HEADER_SHA256: [u8; 32]` at the head of the file.
2. **`upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml` → `crates/od-proto/src/generated/tlv_schema.rs`**:
   * Emits explicit-cursor pure-Rust encoders, decoders, reserved-zero bitmask validators (enforcing LSB-0 bit numbering and zeroed unused bits), and Kani symbolic generators for every inner TLV packet (`SystemConfig`, `ManufacturerData`, `PowerOption`, `DisplayConfig`, `LedConfig`, `SensorData`, `DataBus`, `BinaryInputs`, `WifiConfig`, `NfcConfig`, `DataExtended`).
3. **`specs/generated_constants.qnt`**:
   * Emits identical protocol opcodes and limits directly into the Quint formal specification.
4. **CI Drift Gate (`cargo xtask sync-spec --check`)**:
   * Generated `.rs` files are committed to Git so embedded `embassy-rs` builds require zero codegen at compile time. CI verifies the pinned SHA-256 against upstream and fails on a single byte of generated diff.

---

## 4. Pure-Rust Protocol Engine (`od-proto`)

### 4.1 Wire Protocol Feature Matrix

| Subsystem | Wire Opcodes / Mechanics | Specification Details |
| :--- | :--- | :--- |
| **BLE & LAN Transports** | GATT Service/Char `0x2446`; TCP Port `2446` | BLE uses `WRITE` / `WRITE_NR` + `NOTIFY` (MTU up to 512, typical payload 230–244 B). LAN discovers `OD<chip_id>.local` via `_opendisplay._tcp` (matching 14-byte hex `msd` TXT record) and wraps raw BLE command bytes in `[len: u16 LE][payload]` frames (`1..=4096` B). |
| **Discovery & Identity** | BLE MSD, `READ_IDENT`, `0x0043`, `0x0044` | Parses legacy & v1 BLE Manufacturer Specific Data (`RebootFlag`, `ConnectionRequested`, `SessionRequired`, `ClaimMode`, battery mV, chip temperature). Supports `0x0043` (`CMD_FIRMWARE_VERSION`: major, minor, commit SHA, optional trailing patch byte defaulting to `0`) and `0x0044` (`CMD_READ_MSD`). |
| **Flex & Standard Config** | `0x0040`, `0x0041`, `0x0042`, `CONFIG_CLEAR` | Reassembles `0x0040` read chunks `[00 40][chunk: u16 LE][total: u16 LE on chunk 0][data]` **out-of-order** via bitmask tracking (protecting against BlueZ/Android Binder notification reordering). Writes strictly chunked 200-byte initial `0x0041` frames followed by `0x0042` continuation chunks, validating outer CRC16. |
| **Piped Write (Mandatory)** | `0x0080`, `0x0081`, `0x0082` | `0x0080` (`START`) negotiates `PipeLimits { version, max_window, max_ack_every, max_frame, flags }` and optional `PipePartial { old_etag: NonZeroU32, x, y, w, h }`. `0x0081` (`DATA`) streams compressed frames with mod-256 Selective ACK (`[00 81][highest: u8][mask: u32 LE]`) and Pipe NACK recovery (`0x05` zero/stale ETag, `0x08` needs migration, `0x09` panel busy). `0x0082` (`END`) commits refresh and rotates `ETag`. |
| **Direct & Partial Fallback** | `0x0070`–`0x0072`, `0x0076` | Legacy floor for strict targets (e.g., bare-SDK `Firmware_NRF`): `0x0070` (`[size: u32 LE][zlib_head...]`, detecting both `{FF FF}` and `{FF 70}` refusals for automatic uncompressed fallback), `0x0071` data chunks, `0x0072` end with `RefreshMode` (`Full=0`, `Fast=1`, `Partial=2`) + optional 4-byte BE `ETag`, and `0x0076` 1-bpp partial updates. |
| **FW 3.0 Drive Modes** | Config-declared modes & `ETag` tracking | Supports `Firmware_Unified` 3.x named drive modes (e.g., `colour16`, fast monochrome, rectangle updates, hold-code waveforms) and per-device `PartialState` / `ETag` synchronization. |
| **Security & Claiming** | `0x0050` (`CMD_AUTHENTICATE`) & FW 3.0 Claim | Handles unencrypted `0x0043`/`0x0050` bypass, `[00, echo, 0xFE]` (`AuthRequired`) vs `[00, echo, 0xFF]` (`IntegrityFailure`), length-disambiguated two-step challenge/response (`AuthStep1` -> `AuthStep2`), `rewrite_allowed` recovery writes, and FW 3.0 device claiming. |
| **Lifecycle & Peripherals** | `0x000F`, `0x0051`–`0x0053`, `0x0073`–`0x0077` | Reboot (`0x000F`), Enter DFU (`0x0051`), Power Off (`0x0052`), Deep Sleep with optional one-shot wake timer (`0x0053`), LED activate/stop (`0x0073`/`0x0075`), Buzzer (`0x0077`), and sensor telemetry. |

Configuration writes use `ConfigWriter` over a CRC-validated serialized configuration. `encode_config` builds the version-1 outer frame from encoded TLV packets, validates packet boundaries, known generated bodies, and legacy-before-extended record ordering, then writes the total outer length including CRC. It appends CRC-16/CCITT-FALSE computed with the length bytes treated as zero. Readers continue to accept zero length for legacy compatibility. Frames include the big-endian command header. At 200 bytes or fewer, one `0x0041` carries the config unchanged. Larger configs start with `0x0041`, a little-endian total config length, and exactly 200 config bytes; subsequent `0x0042` frames carry at most 200 bytes. The 4,000-byte limit includes outer framing and CRC. A sender waits for each matching ACK before emitting the next frame. The final write ACK reports completion; bare ACK and legacy ACK with two trailing zero bytes are accepted. NACK, integrity failure, or auth refusal terminates the writer, and retry requires starting a fresh writer from byte zero. `0x0045` clear uses a separate command and reply decoder, accepting the same legacy ACK tail.

### 4.2 Explicit Endianness & Context-Typed Decoding
OpenDisplay mixes **big-endian** command headers (`[op_hi][op_lo]`) and `DirectWriteEnd` `ETag` (`[etag: 4 BE]`) with **little-endian** payload lengths, chunk indices, SACK bitmasks (`[mask: 4 LE]`), and TLV config structs. Rather than `#[repr(C, packed)]` casts, `od-proto` uses checked `WireReader<'a>` and `WireWriter<'a>` cursors and disambiguates responses via `ResponseDecoder::decode(expected_op: CommandOpcode, phase: SessionPhase, frame: &[u8])`.

### 4.3 Pluggable 512-Byte Window Streaming Zlib Encoder
Reference OpenDisplay firmware accepts streaming zlib decompression when either `transmission_modes` bit 0 or deprecated alias bit 1 is set. Receivers enforce a maximum **512-byte sliding window (`CINFO <= 1`)** so low-RAM tags (`EFR32BG22`, `ESP32-C3/C6`) avoid 32 KB dictionaries. The encoder policy is the exact 512-byte window (`CINFO = 1`).
* `od_proto::compress::ZlibEncoder` is a caller-owned, allocation-free interface in the protocol core. Implementations emit complete RFC 1950 streams with `CM = 8, CINFO = 1`, no preset dictionary, RFC 1951 backward distances at most 512 bytes, and a big-endian Adler-32 trailer. The caller chooses input and output block sizes and owns the backend state.
* `od_host::zlib::ZlibRsEncoder` is the provisional host backend, using zlib-rs 0.6.9 at compression level 6, `mem_level = 1`, and `window_bits = 9`. A host allocation probe measured 137,152 bytes for its encoder state (plus a 128-byte wrapper value). The adapter is a compatibility path; backend RAM is not part of the `od-proto` core budget, and a smaller implementation remains deferred.

### 4.4 Dual Drawing API (Framebuffered & Framebuffer-Free)

```rust
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ColorScheme {
    Mono1Bpp,          // 0x00: 8 px/byte (0=Black, 1=White)
    BwrDualPlane,      // 0x01: Plane 0 B/W, Plane 1 Red (1 bpp each)
    BwyDualPlane,      // 0x02: Plane 0 B/W, Plane 1 Yellow (1 bpp each)
    Bwry2Bpp,          // 0x03: 4 px/byte (0=K, 1=W, 2=Y, 3=R)
    Spectra6Nibble,    // 0x04: 2 px/byte (0=K, 1=W, 2=Y, 3=R, 5=B, 6=G)
    Gray4Bpp2,         // FW 3.0 2-bpp grayscale drive mode
    Gray16Bpp4,        // FW 3.0 4-bpp colour16 / grayscale drive mode
}

/// Caller-owned layout plan and block pull for bounded rendering
pub trait ScanlineSource {
    type Error;
    /// Fill palette indices in the request's transformed wire order.
    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        out_pixels: &mut [u8],
    ) -> Result<(), Self::Error>;
}

/// Slice-backed framebuffer when full-frame RAM composition is desired
pub struct Framebuffer<'a> {
    buf: &'a mut [u8],
    width: u16,
    height: u16,
    scheme: ColorScheme,
}
```

`DrawTarget` is a push interface: a renderer calls `draw_iter`, `fill_solid`, or `fill_contiguous` on a target. `draw_iter` does not promise an order for its points. `fill_contiguous` pairs colors with the area's points in top-left to bottom-right row-first order, including colors for clipped points so later colors remain aligned with their coordinates. `fill_solid` repeats one color over the clipped area. Targets discard out-of-bounds points without panicking, preserve the trait's error behavior, and may optimize bulk operations while preserving these results. The packed `Framebuffer` is one caller-storage-backed target; its storage is optional when the selected rendering path does not need to retain a complete image.

`ScanlineSource` is a pull interface. It produces logical palette indices for the requested source coordinates, before profile mapping or panel-code encoding. It is not itself an `embedded-graphics::DrawTarget`, and a push-only target cannot be turned into a pull source without retaining pixels or rerunning the renderer. An OpenDisplay renderer can implement this callback and render requested regions without a full-frame buffer. A caller may also choose a stripe-readable source that can provide logical palette indices, or an on-demand generator. The existing packed `Framebuffer` stores scheme or panel codes and is a drawing target; it is not a `ScanlineSource` implementation.

The caller owns pixel scratch and output storage. Each source request identifies a region and its logical pixel coordinates; a source must support the protocol-valid region and request order required by its consumer. This permits a stripe-readable source to serve arbitrary protocol-valid stripes without maintaining a sequential cursor. In the OpenDisplay `ScanlinePacker` path specifically, the caller selects the largest supported `ScanlineShape`; the packer clips that capacity to the next contiguous rectangle in sequential wire order and passes a `ScanlinePlan` and `ScanlineRequest` to the source. The source visits `request.source_pixel(plan, offset)` for each requested palette slot, treating `None` as layout padding. Row-major layouts favor horizontal byte stripes; column-major layouts favor vertical byte stripes. A smaller shape can be selected down to one packed byte. The source does not schedule stripes or change plane order.

The source fills logical palette indices in request order and must produce stable output for a source coordinate across request shapes and any retries its consumer supports, including required dither-neighbor context. With direct `ScanlinePacker::write_next`, a source error leaves the cursor at the beginning of the failed block; `ScanlineWriteError::written` identifies the valid output prefix from earlier blocks in that call, and the caller may retry with a repeatable source. `CompressedFrameStream` treats render or encoder errors as terminal for that stream. The packer then applies the selected profile, layout transforms, padding, plane order, and packing exactly once before the normal compression and transfer path.

Framebuffer drawing and pull rendering are separate choices that share profile and packing rules. Tests compare their packed output where both are applicable; the imaging library owns neither framebuffer storage nor stream scratch.

### 4.5 Externalized Pure-Rust Cryptography Trait

```rust
pub trait CryptoBackend {
    type Error;
    fn fill_random(&mut self, out: &mut [u8]) -> Result<(), Self::Error>;
    fn transcript_mac(
        &mut self,
        key_slot: KeySlot,
        transcript: &[u8],
        out_mac: &mut [u8; 16],
    ) -> Result<(), Self::Error>;
    fn seal_in_place(
        &mut self,
        key_slot: KeySlot,
        nonce: &[u8; 13],
        aad: &[u8],
        payload_in_out: &mut [u8],
        tag_out: &mut [u8; 12],
    ) -> Result<(), Self::Error>;
    fn open_in_place(
        &mut self,
        key_slot: KeySlot,
        nonce: &[u8; 13],
        aad: &[u8],
        payload_in_out: &mut [u8],
        tag: &[u8; 12],
    ) -> Result<(), CryptoOpenError<Self::Error>>;
}
```

For SEC2 (pinned protocol header §10), H→D record AAD is `0x02 || command_hi || command_lo`, D→H AAD is `0x02 || 0xE5`, and the 13-byte CCM nonce is direction (`0x48` host, `0x44` device), a little-endian 32-bit counter, and eight zero bytes. Record tags are 12 bytes; transcript MACs are 16 bytes. The session formats records and owns response routing. The caller selects key slots and supplies/advances each directional counter; retire an H→D counter as soon as sealing is attempted, even on backend error. The caller keeps one D→H watermark per fresh SEC2 key pair, initialized to zero even if re-authentication reuses the transport. The record reader enforces strictly increasing values and advances the watermark only after authentication succeeds. It authenticates into caller scratch independently of operation routing, so late records cannot overwrite a completed reply; scratch is authenticated plaintext only on success. Authentication failure and local backend failure have separate outcomes. The caller owns connection expiry and the three-bad-tag disconnect policy. SEC2 sealing is forbidden for the header's always-plaintext opcodes. Legacy 2.x BLE framing and the complete authentication/claim handshake are separate protocol paths and are not implemented by this record API.
*(An optional isolated crate `od-proto-ffi` provides an `#[repr(C)]` vtable wrapper around `CryptoBackend` if external C/Kotlin/Swift HSM callbacks are ever desired without introducing `unsafe` into `od-proto`.)*

---

## 5. Firmware Update Subsystem (`od-ota`)

`od-ota` coordinates safe updates across all OpenDisplay hardware generations using pure-Rust protocol state machines:
1. **Pre-Flight Config & Key Vaulting**: Reads the full Flex TLV configuration (`0x0040`) and device keys into local storage before entering DFU (protecting against 2.x → 3.x flash layout migrations), then triggers `0x0051` (`CMD_ENTER_DFU`).
2. **Zephyr / `Firmware_Unified` 3.x (nRF52840, nRF54L15)**: Pure-Rust MCUboot **SMP (Simple Management Protocol)** (`minicbor`) over BLE GATT (`8D53DC1D-1DB7-4CD3-868B-8A527460AA84`) with SHA-256 slot verification, test-boot confirm, and rollback safety.
3. **Silicon Labs (`EFR32BG22` ESL tags)**: Pure-Rust **Silabs AppLoader BLE OTA** (`1D14D6EE-FD63-4FA1-BFA4-8F47B42119F0`) streaming `.gbl` images.
4. **ESP32 (3.x & 2.x) & Legacy Nordic DFU**: ESP-IDF OTA partition streaming over LAN TCP / BLE and pure-Rust **Nordic Legacy BLE DFU** (`.zip` manifest + init `.dat` + firmware `.bin`) for 2.x nRF52 boards.
5. **Post-Flight Verification & Restore**: Reconnects, verifies `0x0043` firmware version/commit SHA, and restores the backed-up Flex TLV config (`0x0041`/`0x0042`) if flash was cleared.

---

## 6. Formal Verification (Kani + Quint) & Conformance Suite

### 6.1 Kani Bounded Model Checking (`crates/od-proto/src/proofs.rs`)
* **Response harnesses**: Check decoder panic freedom and truncation for frames up to 516 bytes, selected alias and authentication cases, symbolic Pipe ACK masks and malformed lengths, and action gate ambiguity. These are bounded checks, not an exhaustive proof of every phase and opcode combination.
* **SACK harnesses**: Check sequence resolution and each individual ACK-mask bit, including rollover witnesses, as well as window reservation and acknowledged-prefix advancement. Active windows are capped at 32; the transport must discard delayed SACKs before sequence reuse because the wire carries no epoch.
* **Config harnesses**: Check selected writer boundaries, CRC behavior and reader reconstruction across fixed two- and three-chunk arrival orders. The reader stores received bytes in one caller-owned payload buffer and reorders chunk ranges in place; a second config-sized publication buffer is not required. Symbolic payload witnesses cover forward and reverse three-chunk completion. Separate reorder proofs explore every nonempty two-chunk partition at totals five and seven, and every three-chunk partition at totals five through eight, in reverse arrival order. Pending and exact-duplicate transitions are checked for all three chunk indices and one-/two-byte symbolic payloads; exact duplicates after two accepted chunks are checked for each two-slot subset and both occupied indices. This bounded decomposition does not reproduce the deleted OD-87 induction over arbitrary pre-existing subsets and arrival orders. OD-81 remains open pending restoration of that coverage or explicit acceptance of the narrower proof envelope. The real validator and website-sized inputs have concrete end-to-end tests.
* **TLV harnesses**: Check individual generated record fields and bounded round trips. Focused checks cover eight-step action entries and up to 32 calibration entries. The checks do not establish every variable-length record acceptance rule.
* **Deferred encoder verification**: OD-88 tracks formal verification of `CINFO = 1`, distances at most 512, and byte-exact inflation. The current host encoder has regression tests and the `ZlibEncoder` interface does not prove backend behavior.

**Current implementation evidence:** Kani 0.68.0 runs harnesses covering decoder totality and aliases, cursor bounds, fixed and variable TLV round trips, generated packed-field masks, CRC rejection behavior, and ConfigWriter's 199/200/201-byte boundaries and ACK/NACK state. ConfigReader proofs check fixed delivery orders, symbolic payload bytes in forward/reverse completion, symbolic pending/duplicate transitions, capacity rejection, missing chunks and validation errors. Focused in-place reorder proofs cover all two-chunk splits at total 5 and all three-chunk splits at totals 5–8; the slowest completed split proof takes 16.79 s. Website-sized and 4000-byte configs are covered by runtime integration tests, not symbolic proofs. `ConfigReaderStorage<CAP, SLOTS>` has payload plus slot bytes, rounded up for `ChunkSlot` alignment: examples are 536 B for `<512, 6>`, 538 B for odd `<513, 6>`, 3240 B for `<3072, 42>`, and 4168 B for `<4000, 42>`. On the current 64-bit host, the borrowing `ConfigReader` metadata is another 64 B, so the active `<512, 6>` workspace is 600 B total; host metadata size may differ on embedded targets. The large workspace is caller-owned and is not embedded in `Session`. OD-21 adds SACK proofs for sequence mapping, packed state, ACK classification, prefix advancement, retry budgets and timeout recovery. The retransmission planner proof covers windows of up to four frames, and full-window rollover recovery is checked for a fixed gap pattern. Arbitrary masks are checked in eight-bit groups at two ring alignments, with a separate group-count composition identity; a single-call proof for all 32 mask bits remains open. Formal verification of the external DEFLATE encoder is deferred.

### 6.2 Quint Specification & ITF Trace Replay (`specs/opendisplay.qnt`)
* **Modeled Adversaries**: Packet loss, notification reordering (BlueZ/Android Binder signal reordering), `ETag` invalidation from concurrent writers, mid-transfer `0xFE` session expiration, and `{FF FF}`/`{FF 70}` legacy fallback negotiation.
* **Verified Temporal/Safety Invariants (`apalache-mc`)**:
  1. `WindowBoundsInv`: Unacknowledged frames never exceed `min(client_window, device.max_window)`.
  2. `Mod256SackUnambiguousInv`: SACK bitmasks never acknowledge stale or future epoch frames.
  3. `ByteExactReconstructionInv`: Any terminated `PipeEndACK` guarantees byte-exact decompressed framebuffer equality with the sender's source buffer.
  4. `AuthMonotonicityInv`: No state-mutating opcode commits on a locked tag without a verified challenge-response nonce transcript.
* **Automated Trace Replay**: `quint run --max-samples=500 --out-itf=traces.itf.json` generates 500 execution traces replayed step-by-step against `od_proto::Session` in `cargo test`.

### 6.3 Clean-Room Coverage, Fuzzing & Differential Oracle
* **100% Line & Region Coverage** enforced via `cargo llvm-cov` on `od-proto`, paired with `cargo-mutants` mutation testing.
* **Differential Subprocess Harness**: Compares `od-proto` wire transcripts byte-for-byte against `OpenDisplay/py-opendisplay` over stdio/Unix sockets in CI (zero C linked).

---

## 7. Android IPC Multiplexer & Scoped Permission Broker

Because OpenDisplay tags accept only one active BLE connection at a time, the Android app operates as a **system-wide Display Multiplexer & Permission Broker**.

### 7.1 Dual IPC Surface
1. **Bound AIDL Service (`org.opendisplay.ipc.IOpenDisplayService`)**:
   * Methods: `listDisplays()`, `getDisplayCapabilities(String id)`, `submitFrame(String id, SharedMemory ashmemPixels, RenderOptions opts, ITransferCallback cb)`, and `submitOdlTemplate(String id, String odlJson)`.
   * Uses Android `SharedMemory` (`ashmem`) / `ParcelFileDescriptor` to pass high-resolution source bitmaps across processes without hitting the 1 MB Binder transaction ceiling.
2. **Intent & ContentProvider Surface**:
   * Action `org.opendisplay.action.PUSH_IMAGE` accepting `content://` URIs (`FLAG_GRANT_READ_URI_PERMISSION`), target display alias/MAC, `dither_mode`, `fit_mode`, and `refresh_mode`.
   * Read-only `ContentProvider` (`content://org.opendisplay.provider/displays`) exposing dimensions, color scheme, battery mV, temperature, and connection status to authorized apps.

### 7.2 Interactive Permission-Granting Broker
* **Caller Identity Pinning**: Verifies `Binder.getCallingUid()` + `PackageManager.getSigningCertHistory()` (SHA-256 signing certificate digest).
* **Material 3 Consent Bottom-Sheet**: When an unapproved app requests access, displays the caller's verified app icon, package name, certificate fingerprint, requested scopes (`READ_TELEMETRY`, `PUSH_IMAGES`, `RAW_FRAMES`), target display scope (*single display* vs. *all displays*), and configurable **per-app rate limits** (e.g., max 1 refresh per 60s to protect battery and panel longevity).
* **Cryptographic Capability Tokens**: Approved grants are persisted in SQLite backed by Android Keystore HMAC binding `(uid, certSha256, scopes, allowedDisplays, rateLimit)`.

---

## 8. Notification Relay & `epaper-dithering` Pipeline

### 8.1 Rich Android Notification Capture
An Android `NotificationListenerService` extracts structured text and visual media from incoming `StatusBarNotification` events:
* **Structured Text**: `EXTRA_TITLE`, `EXTRA_SUB_TEXT`, `EXTRA_BIG_TEXT`, `MessagingStyle.Message` threads, and `ProgressStyle` / `CallStyle` metadata.
* **Extended Images & Media**:
  * `Notification.EXTRA_PICTURE` (`BigPictureStyle` security camera snapshots, MMS photos).
  * `MessagingStyle.Message.getDataUri()` inline image attachments and sender `Person.getIcon()` avatars.
  * `EXTRA_MEDIA_SESSION` -> `MediaController` high-resolution `METADATA_KEY_ALBUM_ART` / `METADATA_KEY_ART` + playback metadata.
  * `EXTRA_LARGE_ICON` and crisp vector monochrome `SmallIcon` rasterized at exact panel DPI.

### 8.2 Anti-Thrash Coalescing & Split Text/Photo Dithering (`od-imaging`)
1. **Burst Debounce & Digest Coalescing**: Configurable cooldown timers merge rapid chat bursts into a single stacked digest layout before waking the tag radio.
2. **OKLab Perceptual Dithering (`epaper-dithering-core`)**:
   * Photographic elements (album art, camera snapshots, avatars) are gamut-mapped in **OKLab perceptual color space** with tone compression against **measured physical reflectance palettes** (Mono, BWR, BWY, BWRY, Spectra 6, 4/16-gray) using selectable kernels (**Atkinson**, **Floyd-Steinberg**, **Sierra**, **Ordered Bayer**, or **Dizzy** dithering).
   * **Crisp Post-Dither Typography**: Text (`cosmic-text`), vector icons, borders, and QR codes are composited *after* photographic dithering directly onto canonical palette indices (`dither_with_canonical`) so glyphs remain razor-sharp with zero error-diffusion haloing.
3. **Refresh Waveform Routing**: Automatically pairs partial/fast waveforms (`0x0080` Pipe partial with `ETag` tracking) on fast-capable panels with periodic full-refresh ghosting cleanup.

---

## 9. Multi-Platform Flutter UI, Gallery & Google Images Studio

### 9.1 Target Platform Matrix
* **Android**: BLE (`0x2446`), LAN mDNS/TCP (`2446`), Notification Relay, AIDL/Intent IPC Broker, Share Sheet target, and Quick-Send Tiles.
* **Windows, macOS, Linux**: Native BLE (`btleplug`) + LAN mDNS/TCP, system-tray drag-and-drop target, global clipboard paste (`Cmd/Ctrl+V`), and watched-folder auto-push.
* **Web (WASM)**: Compiles `od-proto` + `od-imaging` (`epaper-dithering-core`) to WebAssembly, driving tags directly via **Web Bluetooth** (or WebSocket-to-LAN bridge).
* **iOS**: Modular build target supporting `flutter build ios --no-codesign` (`CoreBluetooth` + LAN mDNS + Share Extension) so unsigned simulator or sideload builds compile cleanly without paid Apple developer keys.

### 9.2 "Tactile Hardware Studio" UX
* **Impeller Physical E-Paper Fragment Shader**: Previews dithered frames using `epaper-dithering-core`'s measured pigment reflectance values (warm matte paper substrate `#E8E6DF`, subtle microcapsule grain, realistic tag bezels) and animates authentic panel refresh sequences on send.
* **60 FPS Split-Curtain Dither Loupe**: Interactive pinch-to-zoom curtain comparing source image vs. dithered microcapsules with live Rust-powered sliders for Exposure, Contrast, Saturation, Tone-Map Knee, and Dither Algorithm.
* **Hardware Workbench**: Visual Flex TLV Config Builder (pinout templates, rotation test cards, deep-sleep schedules, Wi-Fi setup, FW 3.0 claiming/key vault, battery/temperature telemetry charts, and one-tap OTA Firmware Update wizard).

### 9.3 Gallery Playlists & Google Images Integration
* **Gallery & Share Sheet**: Handles `ACTION_SEND` / `ACTION_SEND_MULTIPLE`, Android Photo Picker (`PickVisualMedia`), Google Photos cloud URIs, and scheduled multi-image **Playlist Carousels**.
* **Integrated Google Images Studio**:
  * **Programmable Search JSON API Mode**: Direct in-app query bar pre-filtering by the active display's aspect ratio and color capability (*Line Art / Monochrome* for 1-bpp panels; *Full Color* for BWRY/Spectra 6).
  * **Zero-Key Embedded Visual Search Mode**: Integrated custom browse sheet allowing users to search Google Images with zero API key setup, tap any result to extract the full-resolution source image (bypassing low-res preview thumbnails), auto-frame via smart saliency cropping to the panel's exact pixel dimensions, tune the OKLab dither live, and flick upward to transmit over `0x0080` Pipe.

---

## 10. Phased Implementation Roadmap

1. **Phase 1 — Pure-Rust Verified Core (`od-specgen` + `od-proto` + Proofs)**: Build the `opendisplay_protocol.h` & `ble_proto` v1.6 Rust codegen pipeline, `0x0080`–`0x0082` sliding-window SACK Pipe, `0x0070`/`0x0076` fallback, the pluggable `ZlibEncoder` boundary, `ScanlineSource` / `Framebuffer`, `CryptoBackend`, Kani harnesses, Quint models + ITF trace runner, and `py-opendisplay` differential CI oracle. Validate on both a desktop CLI and a bare-metal `embassy-rs` ESP32/nRF52 target.
2. **Phase 2 — Pure-Rust Imaging & Security (`od-crypto-rust`, `od-imaging`, `od-host`)**: Integrate `RustCrypto`, `epaper-dithering-core`, `cosmic-text` post-dither compositor, BLE + LAN mDNS transports, and FW 2.x/3.x auth/claiming.
3. **Phase 3 — Cross-Platform Flutter Studio**: Wire `flutter_rust_bridge` v2 across Android, Desktop, WASM Web, and `--no-codesign` iOS; implement the Impeller paper-grain shader, Split-Curtain Dither Loupe, Flex TLV Workbench, gallery playlists, and Google Images search/crop studio.
4. **Phase 4 — Android OS Multiplexer & Notification Relay**: Implement `IOpenDisplayService.aidl` + `SharedMemory` transport, Material 3 permission consent broker with per-app rate limits, and the `NotificationListenerService` rich-media coalescing compositor.
5. **Phase 5 — Remote Android Tag Bridge**: Run virtual tags in a self-hostable backend. Let unmodified OpenDisplay clients send images over standard BLE or TCP, and let the Android app sync committed virtual frames to the paired physical tag over local BLE. Report bridge delivery state separately from the virtual tag’s wire responses. See §11.4.

6. **Phase 6 — Firmware Updates (`od-ota`)**: Implement MCUboot, Silicon Labs, ESP32 and Nordic legacy updaters with configuration backup and restore, and add the Flutter OTA wizard.

---

## 11. Virtual OpenDisplay Tag

Build a host-run OpenDisplay tag that unmodified clients discover, configure as a device, and use through the same BLE and TCP paths as a physical tag with the same advertised capabilities. Its client-facing interfaces are standard OpenDisplay BLE and TCP. The host can inspect the virtual panel’s last committed frame internally. Share wire types, constants, and checked codecs with the sender. Keep the receiver state machine and image unpacking independent of the sender’s transfer and packing logic so the harness can catch disagreement between the two ends. Keep the host runner and its test dependencies outside the dependency-free protocol crate.

### 11.1 Receiver Profiles and Interoperability

- **BLE peripheral.** Advertise OpenDisplay manufacturer data under company ID `0x2446` and serve GATT service and characteristic `0x2446` on a real BLE adapter in peripheral mode. Support write, write without response, and notifications after subscription. Match the profile’s MTU, frame limits, and disconnect behavior. Use the in-process transport for deterministic tests.
- **TCP listener.** Publish `_opendisplay._tcp.local.` over mDNS with the profile’s standard `mac`, `msd`, and `tls` TXT records. Accept connections from other LAN hosts on the advertised port, normally `2446` for plaintext, and use the standard `[len: u16 LE][payload]` framing. Apply the advertised security mode, idle timeout, and single-client ownership across both transports. Present one stable identity across BLE and LAN, with unique identities for separate tag instances.
- **Baseline profile.** Serve standard discovery and identity, firmware version (`0x0043`), READ_IDENT (`0x0046`), a valid read-only Flex config (`0x0040`), and uncompressed mode 0 upload (`0x0070`–`0x0072`). Use the specified third-party identity fields and standard response bytes, refresh completion, and refusal semantics.
- **Extended profiles.** Advertise 512-byte-window zlib, Pipe START/DATA/END, SACK, and ETag-based partial refresh only as the receiver implements them. Exercise compressed full sends, partial updates and downgrade to the baseline. A simulated locked or expired session can exercise the authorization state in model and fault tests. Full device claiming and firmware update emulation are outside this milestone.
- Follow the selected upstream header revision for exact responses, config contents, timeout semantics, and capability advertisement. Report protocol minor 9 or higher only when the chosen profile satisfies the applicable normative receiver requirements. Check the Rust sender against an existing tag. Independently verify that a stock client on a separate device discovers the virtual tag and completes an upload over actual BLE and LAN TCP, using its ordinary configuration flow. Compare client-visible behavior against a physical tag with equivalent capabilities. [OpenDisplay standard](https://opendisplay.org/protocol/standard.html)

### 11.2 Safety Bounds and Recovery

- Each profile must publish finite limits for frame and config bytes, width, height, packed and inflated image bytes, total encoded bytes per transfer, peers and pending events, and receiver work per poll. Use checked arithmetic and the declared panel layout to compute the exact output size before reserving storage. Cap the receiver to one active upload per tag. Bound Pipe outstanding frames to the lower of the negotiated limit and 128. Cap the baseline BLE command envelope at 244 bytes and LAN payloads at 4,096 bytes, subject to tighter per-command limits. Enforce a 512-byte DEFLATE history and the exact expected decoded size.
- Use an injected monotonic clock and finite inactivity, transfer, retry, and simulated refresh budgets with protocol-compatible responses. Oversize, malformed, duplicate, and late inputs must receive the specified response or be discarded as permitted by the wire protocol. Over-budget operations abort with a defined outcome. Never publish a partial or invalid staged image as the committed frame.
- Simulate dropped, duplicate, and reordered packets, disconnects, ETag changes from a concurrent writer, expiry, and a stuck panel. A failed or cancelled upload frees its buffers and connection ownership. A simulated reset discards in-flight state, preserves valid config and the last committed snapshot, invalidates partial state when refresh completion is uncertain, and permits a fresh full upload.
- Use Kani for parser, buffer, and state transition properties within documented bounds, with unwind checks enabled. Use Quint to check both ends for commit integrity and progress to completion or bounded abort under explicit delivery and clock assumptions. Replay seeded fault traces in CI. These checks support a bounded receiver claim. Physical watchdog, power loss, panel recovery, and bootloader rollback need separate hardware validation. [Kani loop unwinding guide](https://model-checking.github.io/kani/tutorial-loop-unwinding.html)

### 11.3 Rendering Verification

- Send real `od-imaging` output through the sender, transfer framing and virtual receiver. On commit, capture both the reconstructed packed bytes and the decoded per-pixel palette indices with profile, geometry, refresh mode and ETag metadata. Provide an image preview and a pixel diff on mismatch.
- Compare against independent golden bytes and indexed images so a shared packing or palette mistake cannot make both ends agree incorrectly. Cover every supported palette and packing mode across profiles, odd widths, dual-plane order, cropped inputs, and crisp text, icons and QR overlays on dithered photos. Compare Studio’s pre-shader indexed preview to the committed indices. Measure the physical shader separately.
- Run direct and Pipe paths on representative fixtures. Check rectangle placement and untouched pixels on partial commits. Interrupted transfers, stale ETags and simulated refresh failures must leave the previous committed snapshot intact. A fresh full send must succeed after reset.
- A Phase 1 milestone is the baseline virtual tag plus bounded Pipe and deterministic fault coverage. A Phase 2 milestone is the rendering fixture suite. Phase 3 connects the Studio preview and send path to the same harness.

### 11.4 Remote Android Tag Bridge

Home Assistant and Studio discover and upload to the hosted virtual tag like any other OpenDisplay tag. The virtual receiver validates each transfer and hands its committed snapshot to the backend as the desired image. The paired Android phone connects outbound to the backend, retrieves pending frames, and sends them through the existing host multiplexer to the physical tag over BLE. Run the virtual tag’s LAN listener where Home Assistant can discover and reach it. The phone may be on a different network if it can reach the backend and is within BLE range of the physical tag.

- **Pairing and access.** The user explicitly pairs a virtual tag, a phone, and a physical tag. Use authenticated TLS and revocable credentials for the separate phone sync and administration API. Keep physical tag keys on the phone. Apply standard OpenDisplay security as advertised by the virtual tag and serve the BLE and TCP interfaces on the intended local network. Pairing, queue management and physical status stay outside the tag protocol.
- **Frame and queue contract.** Persist an exact full frame with its profile revision, geometry, layout, content digest, desired revision, and expiry. Use the existing virtual receiver validation and snapshot format. Keep a bounded latest-pending queue per virtual tag, with idempotent submissions and one active delivery per paired tag. Retain the most recent desired revision across restarts through its intended delivery window. Expose queued, sending, confirmed, expired, and failed or uncertain outcomes as applicable. An offline phone or sleeping tag can leave a frame pending until delivery becomes possible or the job expires.
- **Delivery and reconciliation.** Keep the virtual commit and physical delivery confirmation separate. Compare device identity and profile before sending. Serialize remote frames with local Studio, IPC, and notification sends. Start with full frames and let the phone select the supported Pipe or direct path. A transfer ACK that precedes panel refresh cannot confirm a completed refresh. Use the strongest completion signal supported by the real tag and expose uncertainty when confirmation is missing. Reuse revision and digest checks after a reconnect to suppress duplicates and keep a late receipt from marking a newer image as delivered. A later partial-sync optimization requires a known matching base and a current ETag from the physical tag.
- **Android availability.** Make bridge mode explicit and visible in the app, with a user-started connection and an appropriate Android background execution path. Report phone and tag reachability separately, along with Bluetooth permission and service state. Handle process death and OS background restrictions as observable states with bounded retries. [Android BLE background guidance](https://developer.android.com/develop/connectivity/bluetooth/ble/background)
- **Home Assistant integration.** Use the stock OpenDisplay integration’s standard discovery, `opendisplay.upload_image`, and `opendisplay.drawcustom` actions. Its normal upload result describes the virtual tag’s refresh and completes independently of the phone. Show physical delivery status in the bridge administration surface. If Home Assistant needs that status for automations, expose it as separate telemetry without changing the OpenDisplay device integration or wire behavior. Validate an automation with the phone on a separate network, including offline queuing and delivery of the most recent unexpired frame after reconnect. [Upstream OpenDisplay Home Assistant integration](https://github.com/OpenDisplay/Home_Assistant_Integration)
