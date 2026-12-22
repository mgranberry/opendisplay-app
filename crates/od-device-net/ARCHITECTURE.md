# `od-device-net` Architecture & Ownership Registry

**Single source of truth** — TCP and UDP share [frame dispatch](src/session.rs). Peer admission and framing vary by transport. [Device policy](../od-device/ARCHITECTURE.md) stays shared with BLE.

Allocation-free, `#![no_std]`, `#![forbid(unsafe_code)]` IP transport layer for OpenDisplay embedded boards (`OD-137` Thread `TCPlp`/UDPv6 and `OD-158` Wi-Fi `embassy-net` TCP). Shares one `u16` LE length-prefixed TCP framing codec, unified TCP/UDP frame dispatcher, UDP single-peer ownership lock, SEC2 IP session wrapper, adaptive Thread SED & Wi-Fi power-save policies, canonical DNS-SD/SRP/mDNS TXT & packet builders, token-fenced discovery scheduler, and FlexTLV Thread/Wi-Fi config codecs across `nRF52840`, `ESP32-C6`, `ESP32-C3`, and host loopback tests.

Follows the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Depends on [`od-device`](../od-device/ARCHITECTURE.md), [`od-proto`](../od-proto/ARCHITECTURE.md), `od-ota`, and `embedded-io-async`. Shares physical display/config resources with [`od-device-ble`](../od-device-ble/ARCHITECTURE.md) via `od_device::lease::SharedDisplayPool`.

## Ownership & Responsibility Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| `u16` LE length-prefixed TCP framing (`1..=4094 B`) | [`src/framing.rs`](src/framing.rs) (`encode_framed`, `read_frame`, `write_frame`, `FrameError`, `StreamFrameError`, `LAN_MAX_PAYLOAD`, `LAN_MAX_FRAME`) | Stateless wire codec | Caller-owned `Read`/`Write` streams and buffers | `session::serve_tcp_connection`; byte-for-byte compatible with `od-host` `lan/framing.rs` |
| Shared TCP/UDP session runner, frame dispatcher & UDP single-peer lock | [`src/session.rs`](src/session.rs) (`serve_tcp_connection`, `dispatch_frame`, `UdpSession`, `PeerOwnership`, `PeerDecision`, `FrameOutcome`, `NetTransferTracker`, `DEFAULT_TCP_PIPE_LIMITS`) | `PeerOwnership<P>` (`active_peer`, `last_activity_ms`), `UdpSession` (`owner`, `gen_id`, `auth`, `sec2`, `ota_rx`, `tracker`), `NetTransferTracker` | Board TCP accept loop (`serve_tcp_connection`) or UDP rx loop (`UdpSession`) | Delegates uploads to `od_device::SharedDevice`, control/OTA/v1-auth to `od-device`, and SEC2 ingress/sealing to `sec2_layer::NetSec2Layer` |
| Shared IP SEC2 handshake & SECTION 10 record layer | [`src/sec2_layer.rs`](src/sec2_layer.rs) (`NetSec2Layer`, `Sec2Ingress`, `Sec2ReplyBuffer`) | Wraps `od_device::security::LiveSec2Session` + `frag_max` (`sec2-ecdh` feature; zero-sized no-op when disabled) | `serve_tcp_connection`, `UdpSession` (`handle_ingress`, `try_stream_config_read`, `on_disconnect`) | Eliminates TCP/UDP duplication for `0x0054`–`0x0056` dispatch, H->D record opening, and D->H reply sealing |
| Thread SED / Wi-Fi adaptive radio poll cadence | [`src/cadence.rs`](src/cadence.rs) (`RadioCadence`, `RadioCadenceConfig`, `RadioCadenceState`) | `state` (`Idle`, `Active`, `Grace { until_ms }`) | `dispatch_frame`, `UdpSession`, board radio loop (`on_activity`, `on_transfer_done`, `on_disconnect`, `poll_interval_ms`) | Sets Thread SED parent poll period (`3 s` idle / `15 ms` active / `2 s` grace) |
| Wi-Fi STA power-save & 802.11ax Individual TWT policy | [`src/wifi_power.rs`](src/wifi_power.rs) (`WifiPowerPolicy`, `WifiPowerConfig`, `WifiPowerState`, `WifiTwtParams`) | `hw_supports_twt`, `ap_rejected_twt`, `last_activity_ms` | Board Wi-Fi task (`on_activity`, `on_twt_rejected`, `on_disconnected`) | Selects `HighPerformance` (USB/active/grace), `TwtSleep` (ESP32-C6 + AP support), or `ModemSleepMax` + battery TX power |
| Canonical DNS-SD / SRP / mDNS identity & SECTION 9 TXT encoder | [`src/discovery.rs`](src/discovery.rs) (`NetDeviceIdentity`, `SrpTxtMetadata`, `encode_dns_sd_txt`, `OPENDISPLAY_TCP_PORT`, `DISCOVERY_REFRESH_SECS`) | Stateless encoder / immutable formatted MAC/host/instance value type | None (pure formatting from BLE MAC & `DisplayConfiguration`) | `mdns`, Thread SRP registration (`nrf52`), Wi-Fi mDNS (`xteink-x4`); anchors cross-transport identity on BLE `mac=` |
| RFC 6762 mDNS DNS-SD packet encoder & query matcher | [`src/mdns.rs`](src/mdns.rs) (`encode_mdns_service_announcement`, `is_relevant_mdns_query`, `MDNS_MULTICAST_V4`, `MDNS_PORT`) | Stateless packet builder/filter (reuses `discovery::encode_dns_sd_txt`) | None (pure codec) | Wi-Fi mDNS responder tasks (`_opendisplay._tcp.local.` / `_opendisplay._udp.local.`) |
| Token-fenced discovery publication & retry scheduler | [`src/discovery_state.rs`](src/discovery_state.rs) (`DiscoveryPublisherState`, `DiscoveryPolicy`, `PublishToken`, `THREAD_SRP_RETRY_MS`) | `bound`, `was_bound`, `dirty`, `attempt_gen`, `dirty_gen`, `last_sent_ms`, `retry_after_ms`, `backoff_ms` | Board SRP/mDNS loop (`seed_initial_result`, `on_bind_state`, `on_endpoint_changed`, `mark_dirty`, `begin_publish`, `on_publish_ok`, `on_publish_err`) | Shared by Wi-Fi mDNS (`mdns_default`) and Thread SRP (`thread_srp_default`); preserves sleep when unbound and prevents stale completions from clearing newer dirty state |
| Private FlexTLV (`0xF0`) Thread dataset & flags codec | [`src/thread_config.rs`](src/thread_config.rs) (`ThreadDatasetTlv`, `ThreadTransportFlags`, `OtSettingsSaveResult`, `THREAD_DATASET_TLV_ID`) | Stateless borrowed TLV codec (`TlvDecode` / `TlvEncode`) | None (pure codec) | Thread board crates (`nrf52`, `xiao-nrf52`); encodes `ENABLE_THREAD`, `ENABLE_UDP_TELEMETRY`, SED poll intervals, and <= 254 B dataset |
| FlexTLV `WifiConfig` (`0x26`) STA credential extractor | [`src/wifi_config.rs`](src/wifi_config.rs) (`WifiCredentials`, `extract_wifi_config`) | Stateless extractor returning fixed-size UTF-8 `WifiCredentials` | None (pure decode) | Wi-Fi board crates (`ESP32-C3`, `ESP32-C6`) |

### Shared Policy vs. Transport Path Differences

- **TCP vs. UDP**: `serve_tcp_connection` frames messages with `u16` LE length prefixes (`framing.rs`), uses `DEFAULT_TCP_PIPE_LIMITS` (`max_window = 8`, `max_frame = 244`), and ties auth/SEC2 lifetime to the TCP connection. `UdpSession` is datagram-framed (no 2-byte length prefix), gates peers behind `PeerOwnership<P>` with inactivity expiry, uses `frag_max = 100` for SEC2 fragments, and retires `auth` + `sec2` + `SharedDevice` generation together when idle (`A2`).
- **Wi-Fi mDNS vs. Thread SRP**: Both share `NetDeviceIdentity`, `encode_dns_sd_txt`, and `DiscoveryPublisherState`, differing only in `DiscoveryPolicy` (`mdns_default`: `2 s..60 s` exponential backoff vs. `thread_srp_default`: fixed `30 s` retry floor `T4`) and wire sink (`mdns::encode_mdns_service_announcement` vs. OpenThread SRP).

## Architecture Diagram

```mermaid
flowchart TB
    Board["Board Crate (Thread nRF52 / Wi-Fi ESP32)"] --> Tcp["session::serve_tcp_connection"]
    Board --> Udp["session::UdpSession + PeerOwnership"]
    Board --> DiscSched["discovery_state::DiscoveryPublisherState"]
    Board --> Cfg["thread_config (0xF0) / wifi_config (0x26)"]
    Board --> WifiPwr["wifi_power::WifiPowerPolicy"]

    Tcp --> Framing["framing::{read_frame, write_frame}"]
    Tcp --> Sec2["sec2_layer::NetSec2Layer"]
    Udp --> Sec2
    Tcp --> Dispatch["session::dispatch_frame"]
    Udp --> Dispatch

    Dispatch --> Cadence["cadence::RadioCadence"]
    Dispatch --> OdDevice["od-device::{SharedDevice, DeviceControl, OtaReceiver, security}"]
    Sec2 --> OdDevice

    DiscSched --> Disc["discovery::{NetDeviceIdentity, encode_dns_sd_txt}"]
    Disc --> Mdns["mdns::encode_mdns_service_announcement"]
    Disc --> Srp["Board OpenThread SRP Client"]
```

## Stateful Flow Lifecycles

### `DiscoveryPublisherState` (`src/discovery_state.rs`)

| State | Legal Transitions | Stale Completion, Rebind & Backoff Behavior |
| --- | --- | --- |
| Unbound (`bound == false`) | `seed_initial_result(ok, now)` records pre-bind boot result; `on_bind_state(true)` transitions to Bound | `next_deadline_ms() == None` and `begin_publish() == None` (preserves deep sleep `R7`); `on_endpoint_changed()` marks dirty without waking |
| Bound (`bound == true`) | `begin_publish()` mints linear move-only `PublishToken(attempt_gen, dirty_gen)` -> `on_publish_ok(tok, now)` or `on_publish_err(tok, now)` | Duplicate `on_bind_state(true)` is a no-op (cannot bypass backoff); `on_publish_err` keeps `dirty = true` and doubles `backoff_ms` up to `max_backoff_ms` (`R8`/`T4`); `mark_dirty()` during in-flight send increments `dirty_gen` so `on_publish_ok` retains `dirty = true` (`D2`); superseded tokens from earlier attempts, unbind/rebind (`D1`), or `on_endpoint_changed()` are ignored |

### `UdpSession` & `PeerOwnership<P>` (`src/session.rs`)

| State | Legal Transitions | Expiry, Busy & Teardown Behavior |
| --- | --- | --- |
| `Idle` (`active_peer == None`) | `admit(peer, now)` claims peer -> allocates `SharedDevice` generation, `auth`, `sec2` -> `UdpStep::Active` | Returns `UdpStep::Idle` immediately after stateless commands when `!busy` (retiring `auth`, `sec2`, `cfg_writer`, `gen_id`, and `owner`) |
| `Active` (`active_peer == Some(p)`) | Same peer `p` refreshes `last_activity_ms`; competing peer gets `PeerDecision::Busy` until `inactivity_timeout_ms` elapses | `poll_expire(now)` or `Sec2Ingress::Teardown` / `FrameOutcome::Close` / error calls `abort_active` (aborts upload, sink, OTA, config writer, auth, SEC2) and releases `owner` |

### `RadioCadence` (`src/cadence.rs`) & `WifiPowerPolicy` (`src/wifi_power.rs`)

| Controller | States & Legal Transitions |
| --- | --- |
| `RadioCadence` | `Idle` (`idle_poll_ms`) --`on_activity(_, true)`--> `Active` (`active_poll_ms`) --`on_transfer_done`--> `Grace { until_ms }` (`active_poll_ms`) --`now >= until_ms` or `on_disconnect`--> `Idle` |
| `WifiPowerPolicy` | `HighPerformance` (USB, active session, or within `grace_ms`) -> `TwtSleep` (battery idle when `hw_supports_twt && !ap_rejected_twt`) or `ModemSleepMax` (fallback / `on_twt_rejected()`); `on_disconnected()` clears `ap_rejected_twt` |

## Invariants & Verification Evidence

| Invariant | Enforcement Mechanism | Evidence | Gaps |
| --- | --- | --- | --- |
| Zero `unsafe` and zero heap allocation | `#![no_std]`, `#![forbid(unsafe_code)]` | [`src/lib.rs`](src/lib.rs) | None |
| `encode_framed` preflight bounds & `u16` LE prefix; rejection leaves output untouched | Checked length & capacity before writing | Kani proof `proof_encode_framed_bounds_and_prefix` in [`src/framing.rs`](src/framing.rs) | Async `read_frame` / `write_frame` covered by unit/loopback tests rather than Kani |
| `DiscoveryPublisherState` unbound sleep (`R7`), rebind immediacy (`R5`/`D1`), backoff preservation (`R8`/`T4`), linear token fencing & in-flight dirty retention (`D2`) | Move-only `#[must_use]` `PublishToken` + `(attempt_gen, dirty_gen)` checks | Kani proofs `proof_discovery_latest_attempt_owns_completion`, `proof_discovery_seed_initial_and_endpoint_change_invariants`, `proof_discovery_publisher_state_invariants` in [`src/discovery_state.rs`](src/discovery_state.rs) | None |
| `PeerOwnership` single-peer mutual exclusion, wrong-peer release rejection & inactivity expiry | `PeerOwnership::admit` / `release` / `poll_expire` | Kani proof `proof_peer_ownership_mutual_exclusion_and_timeout` in [`src/session.rs`](src/session.rs) | Full `serve_tcp_connection` / `UdpSession` async dispatch verified by integration tests, not Kani |
| `RadioCadence` `Idle` <-> `Active` -> `Grace` -> `Idle` deadline transitions | Explicit `RadioCadenceState` enum | Kani proof `proof_radio_cadence_transitions` in [`src/cadence.rs`](src/cadence.rs) | None |
| `ThreadDatasetTlv` (`0xF0`) lossless encode/decode round-trip & bounds | Checked `WireReader`/`WireWriter` + `MAX_THREAD_DATASET_LEN` (`254`) | Kani proofs in [`src/thread_config.rs`](src/thread_config.rs) | None |
| `WifiCredentials` (`0x26`), `WifiPowerPolicy`, `NetDeviceIdentity`, `encode_dns_sd_txt`, and `mdns` packet encoding | Checked slice/buffer encoders and unit tests | Unit tests in [`src/wifi_config.rs`](src/wifi_config.rs), [`src/wifi_power.rs`](src/wifi_power.rs), [`src/discovery.rs`](src/discovery.rs), [`src/mdns.rs`](src/mdns.rs) | No Kani harnesses on `wifi_power.rs`, `discovery.rs`, or `mdns.rs` |
