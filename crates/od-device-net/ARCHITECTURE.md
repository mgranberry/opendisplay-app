# `od-device-net` Architecture & Ownership Registry

**Single source of truth** — Thread and Wi-Fi IP transports share [TCP session & frame dispatch](src/session.rs). [Device policy](../od-device/ARCHITECTURE.md) stays shared with BLE.

Allocation-free, `#![no_std]`, `#![forbid(unsafe_code)]` IP transport layer for OpenDisplay embedded boards (`OD-137` Thread `TCPlp` and `OD-158` Wi-Fi `embassy-net` TCP). Shares one `u16` LE length-prefixed TCP framing codec, unified TCP frame dispatcher, adaptive Thread SED & Wi-Fi power-save policies, canonical DNS-SD/SRP/mDNS TXT & packet builders, token-fenced discovery scheduler, and FlexTLV Thread/Wi-Fi config codecs across `nRF52840`, `ESP32-C6`, `ESP32-C3`, and host loopback tests.

Follows the [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry). Depends on [`od-device`](../od-device/ARCHITECTURE.md), [`od-proto`](../od-proto/ARCHITECTURE.md), `od-ota`, and `embedded-io-async`. Shares physical display/config resources with [`od-device-ble`](../od-device-ble/ARCHITECTURE.md) via `od_device::lease::SharedDisplayPool`.

## Ownership & Responsibility Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| `u16` LE length-prefixed TCP framing (`1..=4094 B`) | [`src/framing.rs`](src/framing.rs) (`encode_framed`, `read_frame`, `read_frame_after_first_byte`, `write_frame`, `FrameError`, `StreamFrameError`, `LAN_MAX_PAYLOAD`, `LAN_MAX_FRAME`) | Stateless wire codec | Caller-owned `Read`/`Write` streams and buffers | `session::serve_tcp_connection` / `serve_tcp_connection_with_energy`; byte-for-byte compatible with `od-host` `lan/framing.rs` |
| Shared TCP session runner & frame dispatcher | [`src/session.rs`](src/session.rs) (`serve_tcp_connection`, `serve_tcp_connection_with_energy`, `dispatch_frame`, `dispatch_frame_with_energy`, `FrameOutcome`, `NetTransferTracker`, `DEFAULT_TCP_PIPE_LIMITS`, `DEFAULT_TCP_IDLE_TIMEOUT_MS`) | Per-connection `NetTransferTracker`, `OtaReceiver`, `ConfigWriteReassembler`, `ConnectionSecurity` | Board TCP accept loop (`serve_tcp_connection_with_energy`) | Delegates uploads to `od_device::SharedDevice`, OTA/control/busy decisions (including `CMD_CONFIG_CLEAR` baseline invalidation, `CMD_DEEP_SLEEP`, `CMD_ENTER_DFU` -> `FrameOutcome::EnterDfu`, and LED/buzzer feedback, `OD-199`) to `od_device::{command_dispatch, control, ota}`, radio high-energy wakelock drops (before refresh, on grace expiry, on `15 s` idle timeout, and on disconnect) to `RadioEnergyController`, and unified v1/SEC2 ingress/config-read streaming/sealing to `od_device::security::ConnectionSecurity` (`OD-169`, `OD-172`) |
| Thread SED / Wi-Fi adaptive radio poll cadence & energy controller | [`src/cadence.rs`](src/cadence.rs) (re-exports `miser::cadence::{RadioCadence, RadioCadenceConfig, RadioCadenceState, RadioEnergyController}`) | Delegated to `miser::cadence` (`state`: `Idle`, `Active`, `Grace { until_ms }`) | `dispatch_frame_with_energy`, `serve_tcp_connection_with_energy`, board radio loop (`on_activity`, `on_refresh_start`, `on_transfer_done`, `on_disconnect`, `poll_interval_ms`, `grace_deadline_ms`, `is_high_energy`) | Drives Thread/Wi-Fi high-energy wakelocks (`2 s` grace, immediate pre-refresh drop, `15 s` idle close) |
| Wi-Fi STA power-save & 802.11ax Individual TWT policy | [`src/wifi_power.rs`](src/wifi_power.rs) (`WifiPowerPolicy`, `WifiPowerConfig`, `WifiPowerState`, `WifiTwtParams`) | `hw_supports_twt`, `ap_rejected_twt`, `last_activity_ms` | Board Wi-Fi task (`on_activity`, `on_twt_rejected`, `on_disconnected`) | Selects `HighPerformance` (USB/active/grace), `TwtSleep` (ESP32-C6 + AP support), or `ModemSleepMax` + battery TX power |
| Canonical DNS-SD / SRP / mDNS identity & SECTION 9 TXT encoder | [`src/discovery.rs`](src/discovery.rs) (`NetDeviceIdentity`, `SrpTxtMetadata`, `NetLinkKind`, `FormattedTxt`, `encode_dns_sd_txt`, `OPENDISPLAY_TCP_PORT`, `DISCOVERY_REFRESH_SECS`, `MAX_TXT_ENTRIES`) | Stateless encoder / immutable formatted MAC/host/instance value type | None (pure formatting from BLE MAC & `DisplayConfiguration`) | `mdns`, Thread SRP registration (`nrf52`), Wi-Fi mDNS (`xteink-x4`); anchors cross-transport identity on BLE `mac=` and optional `net=wifi`/`net=thread` link-class hint (`OD-183`) |
| RFC 6762 mDNS DNS-SD packet encoder & query matcher | [`src/mdns.rs`](src/mdns.rs) (`encode_mdns_service_announcement`, `is_relevant_mdns_query`, `MDNS_MULTICAST_V4`, `MDNS_PORT`) | Stateless packet builder/filter (reuses `discovery::encode_dns_sd_txt`) | None (pure codec) | Wi-Fi mDNS responder tasks (`_opendisplay._tcp.local.`) |
| Token-fenced discovery publication & retry scheduler | [`src/discovery_state.rs`](src/discovery_state.rs) (`DiscoveryPublisherState`, `DiscoveryPolicy`, `PublishToken`, `THREAD_SRP_RETRY_MS`) | `bound`, `was_bound`, `dirty`, `attempt_gen`, `dirty_gen`, `last_sent_ms`, `retry_after_ms`, `backoff_ms` | Board SRP/mDNS loop (`seed_initial_result`, `on_bind_state`, `on_endpoint_changed`, `mark_dirty`, `begin_publish`, `on_publish_ok`, `on_publish_err`) | Shared by Wi-Fi mDNS (`mdns_default`) and Thread SRP (`thread_srp_default`); preserves sleep when unbound and prevents stale completions from clearing newer dirty state |
| Private FlexTLV (`0xF0`) Thread dataset & flags codec + hex/upsert helpers | [`src/thread_config.rs`](src/thread_config.rs) (`ThreadDatasetTlv`, `ThreadTransportFlags`, `OtSettingsSaveResult`, `THREAD_DATASET_TLV_ID`, `parse_thread_dataset_hex`, `upsert_thread_dataset_in_flex_config`) | Stateless borrowed TLV codec (`TlvDecode` / `TlvEncode`) & allocation-free Flex upsert helper | None (pure codec) | Thread board crates (`nrf52`, `xiao-nrf52`, USB-serial `THREAD <hex>` bring-up) and host `provision_thread`; encodes `ENABLE_THREAD`, `ENABLE_BLE_WHILE_JOINED`, SED poll intervals, and <= 254 B dataset |
| FlexTLV `WifiConfig` (`0x26`) STA credential extractor | [`src/wifi_config.rs`](src/wifi_config.rs) (`WifiCredentials`, `extract_wifi_config`) | Stateless extractor returning fixed-size UTF-8 `WifiCredentials` | None (pure decode) | Wi-Fi board crates (`ESP32-C3`, `ESP32-C6`) |

### Shared Policy vs. Transport Path Differences

- **Wi-Fi mDNS vs. Thread SRP**: Both share `NetDeviceIdentity`, `encode_dns_sd_txt`, and `DiscoveryPublisherState`, differing only in `DiscoveryPolicy` (`mdns_default`: `2 s..60 s` exponential backoff vs. `thread_srp_default`: fixed `30 s` retry floor `T4`) and wire sink (`mdns::encode_mdns_service_announcement` vs. OpenThread SRP).

## Architecture Diagram

```mermaid
flowchart TB
    Board["Board Crate (Thread nRF52 / Wi-Fi ESP32)"] --> Tcp["session::serve_tcp_connection"]
    Board --> DiscSched["discovery_state::DiscoveryPublisherState"]
    Board --> Cfg["thread_config (0xF0) / wifi_config (0x26)"]
    Board --> WifiPwr["wifi_power::WifiPowerPolicy"]

    Tcp --> Framing["framing::{read_frame, write_frame}"]
    Tcp --> Sec2["od_device::security::ConnectionSecurity"]
    Tcp --> Dispatch["session::dispatch_frame"]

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
| `DiscoveryPublisherState` unbound sleep (`R7`), rebind immediacy (`R5`/`D1`), backoff preservation (`R8`/`T4`), linear token fencing & in-flight dirty retention (`D2`) | Move-only `#[must_use]` `PublishToken` (private fields, `!Clone`/`!Copy`) + `(attempt_gen, dirty_gen)` checks | 2 `compile_fail` + 1 compiling twin doctests + 5 Kani proofs (`proof_discovery_stale_binding_completion_is_inert`, `proof_discovery_malformed_backoff_policy_normalizes`, `proof_discovery_latest_attempt_owns_completion`, `proof_discovery_seed_initial_and_endpoint_change_invariants`, `proof_discovery_publisher_state_invariants`) in [`src/discovery_state.rs`](src/discovery_state.rs) | None |
| `RadioCadence` `Idle` <-> `Active` -> `Grace` -> `Idle` deadline transitions | Explicit `RadioCadenceState` enum in `miser::cadence` (re-exported by [`src/cadence.rs`](src/cadence.rs)) | Kani proof `proof_radio_cadence_transitions` in `miser` (`0.16 s`, 2/2 covers) + [`tests/tcp_energy_and_idle.rs`](tests/tcp_energy_and_idle.rs) | None |
| `ThreadDatasetTlv` (`0xF0`) lossless encode/decode round-trip, hex decode & Flex upsert bounds | Checked `WireReader`/`WireWriter` + `MAX_THREAD_DATASET_LEN` (`254`) | Kani proofs in [`src/thread_config.rs`](src/thread_config.rs) + [`tests/net_roundtrip.rs`](tests/net_roundtrip.rs) | None |
| `WifiCredentials` (`0x26`), `WifiPowerPolicy`, `NetDeviceIdentity`, `encode_dns_sd_txt`, and `mdns` packet encoding | Checked slice/buffer encoders, unit tests, and bounded Kani proof (`proof_wifi_power_policy_states_grace_and_twt_recovery` in [`src/wifi_power.rs`](src/wifi_power.rs)) | Unit tests in [`src/wifi_config.rs`](src/wifi_config.rs), [`src/wifi_power.rs`](src/wifi_power.rs), [`src/discovery.rs`](src/discovery.rs), [`src/mdns.rs`](src/mdns.rs) + Kani proof on `wifi_power.rs` | No Kani harnesses on `discovery.rs` or `mdns.rs` |
