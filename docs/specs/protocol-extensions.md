# Rodie OpenDisplay Protocol Extensions Registry

Single source of truth for **rodie-originated wire extensions** and **versioned on-device flash formats** built on top of the upstream OpenDisplay protocol (`0x0001..=0x008F`).

Upstream protocol bugs, ambiguities, and cross-implementation inconsistencies are tracked separately in `OpenDisplay Protocol Issues.md` (Obsidian vault). This document tracks only **intentional extensions created in this repository**.

> **Opcode space allocation**: Upstream `opendisplay_protocol.h` (v2.9) occupies `0x000F`, `0x0040..=0x0057`, and `0x0070..=0x0085`, and does not define a formal private/vendor opcode block (`0x00FE`/`0x00FF` are response/status prefixes). Rodie allocates custom opcodes in **`0x00A0..=0x00AF`** (currently `0x00A0..=0x00A5`), well clear of upstream's `0x008F` ceiling and response sentinels.

---

## Summary Table

| Extension | Opcode / Wire Surface | Scope | Feature / Capability Gate | Authoritative Source | Upstream Status |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Unified Compressed OTA | `0x00A0..=0x00A3` | BLE `0x2446`, LAN TCP, Thread TCP/UDP | Feature `ota-rodie` (ON by default) across `od-ota`/`od-device`/`od-device-ble`/boards; board provides `OtaSink` | [od-ota/src/wire.rs](../../crates/od-ota/src/wire.rs) | Rodie extension (reserved outside `0x0001..=0x008F`) |
| MCUmgr SMP OTA (Upstream Interop) | BLE GATT `8D53DC1D-1DB7-4CD3-868B-8A527460AA84` / `DA2E7828-FBCE-4E01-AE9E-261174997C48` | BLE (SMP v1/v2, `MGMT_GROUP_ID_IMAGE=1`, `MGMT_GROUP_ID_OS=0`) | Feature `ota-smp` (OFF by default); coexists with `ota-rodie` behind shared `OtaSlotLease` | [od-ota/src/smp.rs](../../crates/od-ota/src/smp.rs), [od-device/src/smp_ota.rs](../../crates/od-device/src/smp_ota.rs) | Standard MCUmgr SMP (upstream `py-opendisplay` compatible) |
| BLE Sleep-Trace Diagnostics | `0x00A4` (`CMD_SLEEP_TRACE`) | BLE `0x2446` (encrypted + bonded only) | `od-device-ble` feature `sleep-trace` (implies `bonding`) | [od-device-ble/src/lib.rs](../../crates/od-device-ble/src/lib.rs#L58) | Diagnostic-only, opt-in |
| Thread UDPv6 Unframed Transport | `_opendisplay._udp` port `2446` | Thread IPv6 (6LoWPAN) | `devices/nrf52` `thread` feature; host `UdpTransport` | [od-device-net/src/session.rs](../../crates/od-device-net/src/session.rs), [od-host/src/lan/udp.rs](../../crates/od-host/src/lan/udp.rs) | Rodie extension (supplements SECTION 9 TCP) |
| Thread Unicast UDP Telemetry Push | `0x00A5` (`CMD_TELEMETRY_PUSH`) | Thread UDPv6 port `2446` | `ENABLE_UDP_TELEMETRY` flag in FlexTLV `0xF0` | [od-device-net/src/telemetry_push.rs](../../crates/od-device-net/src/telemetry_push.rs), [od-host/src/lan/udp.rs](../../crates/od-host/src/lan/udp.rs) | Rodie extension (reliable button/telemetry push) |
| Thread UDP Upload Abort | `0x00A6` (`CMD_UPLOAD_ABORT`) | Thread UDPv6 port `2446` | Active UDP peer only (`UdpSession::handle_datagram`) | [od-device-net/src/session.rs](../../crates/od-device-net/src/session.rs), [od-host/src/lan/udp.rs](../../crates/od-host/src/lan/udp.rs) | Rodie extension (immediate lease release on UDP cancel) |
| IP Pipe Frame Ceiling | `PIPE_MAX_FRAME_IP = 600` (`0x0080`/`0x0081`) | LAN TCP, Thread TCP/UDP | Negotiated via `CMD_PIPE_WRITE_START` `client_max_frame` | [od-proto/src/pipe.rs](../../crates/od-proto/src/pipe.rs#L13) | Backward-compatible negotiation (`<= 244 B` on BLE) |
| Drive-Mode (`0x0085`) Pipelined & Partial Semantics | `0x0085` + `DRIVE_WRITE_FLAG_PIPELINED`/`RECT`/`ETAG` | BLE, LAN TCP, Thread | Advertised via FlexTLV drive modes; Direct fallback on `OD_ERR_DRIVE_UNSUPPORTED` | [od-proto/src/image_upload.rs](../../crates/od-proto/src/image_upload.rs), [od-device/src/lib.rs](../../crates/od-device/src/lib.rs#L931-L1035) | Extends upstream FW 3.x `0x0085` |
| Full-Frame Partial Policy | `PartialUpdateSupport::FullFrame (2)` on `0x0076`/`0x0080`/`0x0085` | BLE, LAN TCP, Thread | Declared in `DisplayConfig.partial_update_support` | [od-proto/src/upload_policy.rs](../../crates/od-proto/src/upload_policy.rs), [od-device/src/lib.rs](../../crates/od-device/src/lib.rs#L153-L162) | Clarifies upstream `FullFrame` enum value |
| DNS-SD/SRP `net=` Link-Class TXT Key | Optional TXT key `net=wifi` / `net=thread` on `_opendisplay._tcp` / `_opendisplay._udp` | Wi-Fi mDNS & Thread 1.3 SRP | Optional TXT key (RFC 6763 unknown-key ignore) | [od-device-net/src/discovery.rs](../../crates/od-device-net/src/discovery.rs), [od-host/src/lan/discovery.rs](../../crates/od-host/src/lan/discovery.rs) | Backward-compatible RFC 6763 extension (ignored by upstream/HA) |
| On-Device Flash Formats | `ODCF` / `ODB1` / `ODBN` / `ODB2` / `OTST` | Internal NVMC / QSPI NOR (non-wire) | Board storage drivers | [od-device/src/storage.rs](../../crates/od-device/src/storage.rs), [od-device-ble/src/bond.rs](../../crates/od-device-ble/src/bond.rs), [xiao-nrf52/src/ota.rs](../../devices/xiao-nrf52/src/ota.rs) | Local firmware storage |

---

## 1. Unified Compressed OTA (`0x00A0..=0x00A3`)

- **Purpose**: Transport-agnostic, pipelined, SACK-recovered, SHA-256-verified firmware OTA over BLE (`0x2446`), LAN TCP, and Thread TCP/UDP, supporting 512 B-window RFC 1950 zlib compression (`CINFO <= 1`, identical to display image compression).
- **Source**: [crates/od-ota/src/wire.rs](../../crates/od-ota/src/wire.rs), [crates/od-ota/src/receiver.rs](../../crates/od-ota/src/receiver.rs), [crates/od-host/src/bin/od/ota.rs](../../crates/od-host/src/bin/od/ota.rs).
- **Wire Version**: `OTA_WIRE_VERSION = 1`.
- **Commands (Host → Device, 2-byte big-endian opcode + little-endian fields)**:
  - `CMD_OTA_START` (`0x00A0`, **40 bytes**): `[0x00, 0xA0][total_len: u32 LE][sha256: 32 B][flags: u8][target: u8]`
    - `flags`: bit 0 = `OTA_FLAG_ZLIB (0x01)` (compressed stream).
    - `target`: `1 = Nrf52840`, `2 = Esp32C3`, `3 = Esp32S3`, `4 = Esp32C6`, `5 = Nrf54L15` (rejects cross-target flashes with `TargetMismatch`).
  - `CMD_OTA_DATA` (`0x00A1`, **3 + N bytes**): `[0x00, 0xA1][seq: u8][payload...]`
  - `CMD_OTA_FINISH` (`0x00A2`, **2 bytes**): `[0x00, 0xA2]` — verifies SHA-256 & `total_len`, marks staging slot boot-pending, and reboots.
  - `CMD_OTA_ABORT` (`0x00A3`, **2 bytes**): `[0x00, 0xA3]` — aborts in-progress OTA and releases the `OtaSlotLease`.
- **Replies (Device → Host)**:
  - `OtaReply::Ready` (**12 bytes**): `[0x00, 0xA0][version: u8][max_window: u8][max_ack_every: u8][max_frame: u16 LE][slot_size: u32 LE][flags: u8]`
  - `OtaReply::DataAck` (**7 bytes**): `[0x00, 0xA1][highest_seq: u8][ack_mask: u32 LE]` (same modulo-256 SACK convention as `0x0081`).
  - `OtaReply::FinishOk` (**2 bytes**): `[0x00, 0xA2]`
  - `OtaReply::AbortOk` (**2 bytes**): `[0x00, 0xA3]`
  - `OtaReply::Error` (**3 bytes**): `[0xFF, op_lo, code]` where `code` is `1=Unsupported`, `2=LowBattery`, `3=ImageTooLarge`, `4=TargetMismatch`, `5=Busy`, `6=FlashError`, `7=BadState`, `8=DecompressError`, `9=HashMismatch`, `10=LengthMismatch`.
- **Security**: Subject to active SEC2 session sealing when device authentication is enabled.

---

## 2. BLE Sleep-Trace Diagnostics (`0x00A4`)

- **Purpose**: On-demand read of power/sleep diagnostic telemetry (`OD-139`) over BLE without a physical serial console.
- **Source**: [crates/od-device-ble/src/lib.rs](../../crates/od-device-ble/src/lib.rs#L58) (`CMD_SLEEP_TRACE = 0xA4`), lines 2172–2215.
- **Feature Gate**: `od-device-ble` `sleep-trace` feature (implies `bonding`, disabled in production default builds).
- **Wire Format**:
  - Request: `[0x00, 0xA4][sub-request bytes...]`
  - Reply: Board-formatted diagnostic payload truncated to `min(ATT_MTU - 3, plaintext_budget)`.
  - Rejection (**5 bytes**): `[RESP_AUTH_REQUIRED (0xFE) | RESP_NACK (0xFF), 0xA4, limit: u8, busy: u8, is_bonded_peer: u8]`.
- **Security**: Requires an **encrypted, bonded** BLE link (`security_level().encrypted() == true`) and an idle device (`!upload_active && !ota_active`). If an unencrypted bonded peer requests it while idle, the device initiates `request_security()` and returns `0xFE`.

---

## 3. Thread UDPv6 Transport & DNS-SD/SRP Discovery (`OD-137`)

- **Purpose**: Low-overhead OpenDisplay transport over IEEE 802.15.4 / Thread 1.3 Sleepy End Devices (SEDs) where TCP handshake/ACK round-trips inflate 6LoWPAN latency.
- **Source**: [crates/od-device-net/src/udp.rs](../../crates/od-device-net/src/udp.rs), [crates/od-device-net/src/discovery.rs](../../crates/od-device-net/src/discovery.rs), [crates/od-host/src/lan/udp.rs](../../crates/od-host/src/lan/udp.rs), [crates/od-host/src/lan/discovery.rs](../../crates/od-host/src/lan/discovery.rs).
- **Framing**:
  - **TCP (`_opendisplay._tcp`, port `2446`)**: Standard SECTION 9 `u16 LE` length-prefixed frames (`OD_LAN_MAX_PAYLOAD = 4094 B`, `OD_LAN_MAX_FRAME = 4096 B`).
  - **UDP (`_opendisplay._udp`, port `2446`)**: **Raw unprefixed** OpenDisplay frames (one protocol frame per UDP datagram; no `u16` length prefix).
  - **Payload Cap**: Host caps Thread UDP datagrams to `UDP_THREAD_MAX_PAYLOAD = 244 B` (`wire::PIPE_MAX_FRAME`) with `10 ms` inter-datagram pacing (`UDP_THREAD_PACE_DELAY`) to avoid 6LoWPAN multi-fragment reassembly loss; `PipeReceiver` supports up to `PIPE_MAX_FRAME_IP = 600 B` when negotiated.
  - **Session Arbitration & Abort (`0x00A6`)**: Single active UDP peer at a time; competing TCP accepts are rejected while `UdpSession::is_busy()`, and idle UDP sessions expire after `UDP_PEER_TIMEOUT_MS`. On client cancel, the host sends `[0x00, 0xA6]` (`CMD_UPLOAD_ABORT`) best-effort 2× (15 ms apart) from the active bound UDP socket before closing; `UdpSession` honors `[0x00, 0xA6]` only from the active peer, immediately tearing down the upload/display lease and echoing `[0x00, 0xA6]` (~20 ms release instead of waiting 15 s). Foreign peers receive `RESP_NACK` and cannot abort an active transfer.
- **Unicast Button & Telemetry Push (`0x00A5`)**:
  - **Subscribe / Unsubscribe** (`Host <-> Device`, 3 bytes): `[0x00, 0xA5, action]` (`1 = subscribe`, `0 = unsubscribe`; device echoes 3-byte ACK).
  - **Event Push** (`Device -> Subscriber`, 26 bytes): `[0x00, 0xA5, version=1, seq: u16 LE, reason: u8, mac: 6 B, msd: 14 B]` where `reason` bits are `0x01=BUTTON_EDGE`, `0x02=BATTERY_THRESHOLD`, `0x04=TEMP_THRESHOLD`, `0x08=PERIODIC`, and `msd` is the canonical 14-byte MSD telemetry payload.
  - **Event ACK** (`Subscriber -> Device`, 4 bytes): `[0x00, 0xA5, seq: u16 LE]`. Device retries with exponential backoff up to `max_attempts = 3` and clears its timer on matching ACK or exhaustion to preserve SED deep sleep.
- **DNS-SD / Thread SRP TXT Keys**:
  - Canonical hostname `od-<last6hex>.local`, instance `OD-<LAST6HEX>`, port `2446`.
  - TXT keys: `mac`, `tls`, `fw`, `pv`, `cm`, `msd` (14-byte hex MSD payload), `id`, `w`, `h`, `cs`, `pipe`, `batt`, and optional `net` (`wifi` or `thread`, `OD-183`).
  - **`net=` Link-Class Hint (`OD-183`)**: Optional key advertising the physical IP link class (`net=wifi` for Wi-Fi LAN, `net=thread` for 802.15.4 / Thread 6LoWPAN). Clients that recognize `net=` use it to rank reachable routes (`Wi-Fi LAN` > strong-RSSI `BLE` > `Thread LAN` > weak-RSSI `BLE`), falling back to IPv6 ULA (`fd00::/8`) / link-local (`fe80::/10`) heuristics only when `net=` is absent on older firmware. Per RFC 6763 Sections 6.4–6.5, unknown TXT keys and unrecognized `net=` values are silently ignored by upstream `py-opendisplay`, Home Assistant (`ha-opendisplay`), and older clients.
  - Refresh cadence: Wi-Fi mDNS `DISCOVERY_REFRESH_SECS = 240 s` periodic, Thread SRP `THREAD_SRP_REFRESH_SECS = 480 s` (8 min, inside HA's 10 min freshness budget) periodic, `DISCOVERY_MIN_REPUBLISH_MS = 2 s` event-driven debounce.

---

## 4. IP Pipe Frame Ceiling (`PIPE_MAX_FRAME_IP = 600`)

- **Purpose**: Allow larger Pipe DATA frames over IP transports (TCP/UDP) than BLE's 244-byte GATT ceiling while preserving full backwards compatibility with BLE peers.
- **Source**: [crates/od-proto/src/pipe.rs](../../crates/od-proto/src/pipe.rs#L13) (`PIPE_MAX_FRAME_IP = 600`), [crates/od-proto/src/pipe_receiver.rs](../../crates/od-proto/src/pipe_receiver.rs).
- **Negotiation**:
  - `PipeLimits` injects the per-transport ceiling (`244 B` on BLE, `600 B` on IP).
  - Effective frame size is `min(req.client_max_frame, device.max_frame, PIPE_MAX_FRAME_IP)`.
  - Selective Repeat (`pipe-sr` feature on `od-device`) is opt-in per build (`PIPE_FLAG_SELECTIVE_REPEAT`); default builds use 0-RAM Go-Back-N.

---

## 5. Drive-Mode (`0x0085`) Pipelined, Partial & Full-Frame Semantics

- **Purpose**: Combine FW 3.x configured drive modes (`CMD_DRIVE_WRITE_START = 0x0085`) with pipelined Pipe streaming and 1-bpp partial updates on multi-color primary panels (e.g., Solum Newton 2.6" BWRY running a 1-bpp mono partial mode).
- **Source**: [crates/od-proto/src/pipe.rs](../../crates/od-proto/src/pipe.rs#L14-L18), [crates/od-proto/src/image_upload.rs](../../crates/od-proto/src/image_upload.rs#L565-L645), [crates/od-device/src/lib.rs](../../crates/od-device/src/lib.rs#L931-L1035).
- **Extensions & Clarifications**:
  - **Pipelined `0x0085`**: When `DRIVE_WRITE_FLAG_PIPELINED (0x02)` is set, `PipeReceiver::begin_drive_pipelined` runs with fixed defaults `DRIVE_PIPELINED_DEFAULT_WINDOW = 16` and `DRIVE_PIPELINED_DEFAULT_ACK_EVERY = 4`, streams `CMD_PIPE_WRITE_DATA (0x0081)` + SACKs, and terminates with explicit `CMD_DIRECT_WRITE_END (0x0072)` (carrying refresh mode + optional 4-byte BE ETag). If a device rejects `DRIVE_WRITE_FLAG_PIPELINED` with `OD_ERR_DRIVE_UNSUPPORTED`, `ImageUploadDriver` automatically falls back to stop-and-wait Direct `0x0085` for the connection.
  - **1-bpp Partial Modes on Non-1bpp Panels**: Both Pipe and Direct `0x0085` encode `DRIVE_WRITE_FLAG_ETAG` + `old_etag` alongside `DRIVE_WRITE_FLAG_RECT` + `rect` when the selected drive mode declares rectangle (`AREA`/`FAST` + `WINDOW`) support; when `!mode.supports_rectangle`, full-frame `0x0085` partials omit `DRIVE_WRITE_FLAG_RECT` while keeping `DRIVE_WRITE_FLAG_ETAG` + 2-plane OLD+NEW payload for full compatibility with upstream `Firmware_Unified` (`od_drive_rect.c`). On `od-device`, 1-plane opendisplay.org web-UI uploads (`rect == None && old_etag == None && (uncompressed_size == Some(base_bytes) || uncompressed_size == None)`) remain supported alongside 2-plane differential uploads.
  - **`PartialUpdateSupport::FullFrame (2)`**: Both host (`upload_policy::plan_upload`) and device (`od-device::DisplayProfile::from_envelope`) accept full-frame `(0, 0, w, h)` partial updates over `0x0076`, Pipe partial, and `0x0085`, while rejecting sub-rectangles on `FullFrame`-only panels.

---

## 6. Versioned On-Device Flash Formats (Non-Wire)

Documented here so flash upgrades and recovery tools share one canonical reference:

| Magic | Size / Layout | CRC | Location | Authoritative Source |
| :--- | :--- | :--- | :--- | :--- |
| `ODCF` | 2 ping-pong 4 KiB config slots: `[magic: 4][seq: u32][len: u16][crc: u16][FlexTLV blob...]` | CRC-16 (`config_crc`) | Nordic `0xE4000..0xE6000`; ESP32 sectors `0..2` | [od-device/src/storage.rs](../../crates/od-device/src/storage.rs#L51) |
| `ODB1` | 1 × 4 KiB boot-health & rollback log: `[magic: 4][append-only boot entries...]` | Per-entry state bits | Nordic `0xE6000..0xE7000`; ESP32 sector `2` | [od-device/src/storage.rs](../../crates/od-device/src/storage.rs#L57) |
| `ODBN` | 48-byte BLE bond record: `[magic: 4][ltk: 16][addr_kind: 1][addr: 6][has_irk: 1][irk: 16][sec_level: 1][is_bonded: 1][crc: 2]` | CRC-16 (`config_crc`) | Inside `ODB2` (Nordic) or `OfflineEraseFlash` (ESP32) | [od-device-ble/src/bond.rs](../../crates/od-device-ble/src/bond.rs#L26) |
| `ODB2` | 2 × 4 KiB A/B copy-forward bond journal: `[magic: 4][gen: u32 LE][res: 2][crc: 2]["DONE": 4]` + `85 × 48 B` `ODBN` slots (`= 4,096 B` exact, max `8` live peers, LRU eviction) | CRC-16 + 2-phase `"DONE"` commit marker | Nordic `0xE7000..0xE9000` | [od-device-ble/src/bond.rs](../../crates/od-device-ble/src/bond.rs#L27-L28) |
| `OTST` | 1 × 4 KiB OpenThread settings snapshot: `[magic: 4][len: u16 LE][crc: u16 LE][0..=512 B settings]` | CRC-16-CCITT-FALSE | XIAO QSPI NOR `0x1FF000..0x200000` | [xiao-nrf52/src/ota.rs](../../devices/xiao-nrf52/src/ota.rs#L63) |

---

## 7. Upstream `Firmware_Unified` Interoperability & Verified Differences

Verified against `Firmware_Unified` (`shared/core/od_cmd_drive.c`, `od_drive_rect.c`, `od_epd.h`) and `upstream/opendisplay-protocol/src/opendisplay_protocol.h`:

- **`DRIVE_WRITE_FLAG_PIPELINED (0x02)`**: Not in `DRIVE_WRITE_FLAG_RESERVED (0xE0)`. Upstream `Firmware_Unified` refuses it with `OD_ERR_DRIVE_UNSUPPORTED`, which our `ImageUploadDriver` handles by falling back to stop-and-wait Direct `0x0085` for the session.
- **`DRIVE_WRITE_FLAG_RECT (0x10)` + `DRIVE_WRITE_FLAG_ETAG (0x08)`**: Upstream `od_cmd_drive.c` requires `DRIVE_WRITE_FLAG_ETAG` (`prior_claimed == true`) whenever `RECT` is set, and `od_drive_rect.c` + `od_epd.h` require `(mode_flags & (AREA | FAST)) != 0` plus a `WINDOW` step in the drive sequence (otherwise returning `OD_ERR_DRIVE_UNSUPPORTED`). To interoperate seamlessly with both stock `Firmware_Unified` and `od-device`, our host omits `DRIVE_WRITE_FLAG_RECT` on full-frame `0x0085` partials when `!mode.supports_rectangle`, sending `DRIVE_WRITE_FLAG_ETAG` + 2-plane OLD+NEW payload instead.
- **1-plane vs. 2-plane full-frame `0x0085`**: `od-device` preserves opendisplay.org web-UI 1-plane full-frame `0x0085` (`rect == None && old_etag == None && (uncompressed_size == Some(base_bytes) || uncompressed_size == None)`) while treating `old_etag.is_some()` or `rect.is_some()` or `uncompressed_size == Some(2 * base_bytes)` as a 2-plane OLD+NEW differential write.
- **HA / `py-opendisplay` discovery & transport**: Firmware advertises canonical SECTION 9 `_opendisplay._tcp` (port `2446`) with standard TXT keys refreshed every 4 min (inside HA's 10-min freshness window), and `PIPE_MAX_FRAME_IP = 600` is strictly negotiated down to `<= 244 B` for stock clients.
- **Cross-flashing**: Local flash formats (`ODCF`, `ODB1`, `ODBN`, `ODB2`, `OTST`) are firmware-internal and never appear on the wire; cross-flashing between stock C firmware and rodie firmware ignores the other's magic and boots with defaults until reconfigured.

