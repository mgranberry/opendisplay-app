//! Reliable unicast UDP button & telemetry event push (`0x00A5`, `OD-137`).
//!
//! Replaces lossy passive BLE MSD advertisements on Thread Sleepy End Devices:
//! when a button edge (`BoardInputPoller`) or battery/temperature threshold
//! crossing occurs, the device sends a compact 26-byte unicast UDPv6 datagram
//! to the subscribed endpoint with exponential-backoff bounded retries until an
//! explicit 4-byte ACK (`[0x00, 0xA5, seq_lo, seq_hi]`) arrives or `max_retries`
//! attempts are exhausted.
//!
//! Wire formats (all in Rodie private opcode `0x00A5`):
//! - Subscribe / unsubscribe control (`Host <-> Device`, 3 bytes):
//!   `[0x00, 0xA5, action]` (`1 = subscribe`, `0 = unsubscribe`)
//! - Event push (`Device -> Subscriber`, 26 bytes):
//!   `[0x00, 0xA5, version=1, seq: u16 LE, reason: u8, mac: 6 B, msd: 14 B]`
//! - Event ACK (`Subscriber -> Device`, 4 bytes):
//!   `[0x00, 0xA5, seq: u16 LE]`

use od_proto::wire::{WireReader, WireWriter};

/// Rodie private opcode low byte (`0x00A5`) for unicast UDP button/telemetry push.
pub const CMD_TELEMETRY_PUSH: u8 = 0xA5;
/// Wire format version for [`TelemetryPushDatagram`].
pub const TELEMETRY_PUSH_VERSION: u8 = 1;
/// Exact wire length of a device-to-subscriber telemetry event datagram.
pub const TELEMETRY_PUSH_FRAME_LEN: usize = 26;
/// Exact wire length of a subscriber-to-device telemetry ACK datagram.
pub const TELEMETRY_PUSH_ACK_LEN: usize = 4;
/// Exact wire length of a subscribe/unsubscribe control datagram.
pub const TELEMETRY_SUBSCRIBE_LEN: usize = 3;

pub const TELEMETRY_ACTION_UNSUBSCRIBE: u8 = 0;
pub const TELEMETRY_ACTION_SUBSCRIBE: u8 = 1;

/// Bitmask explaining why a telemetry push datagram was triggered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TelemetryPushReason(pub u8);

impl TelemetryPushReason {
    pub const BUTTON_EDGE: u8 = 1 << 0;
    pub const BATTERY_THRESHOLD: u8 = 1 << 1;
    pub const TEMP_THRESHOLD: u8 = 1 << 2;
    pub const PERIODIC: u8 = 1 << 3;

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetryWireError {
    BufferTooShort,
    InvalidOpcode,
    InvalidLength,
    UnsupportedVersion,
    InvalidAction,
}

/// Decoded inbound `0x00A5` datagram received by the device on its UDPv6 socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetryDeviceControl {
    Subscribe,
    Unsubscribe,
    Ack { seq: u16 },
}

/// Compact 26-byte unicast UDP telemetry/button push datagram (`Device -> Subscriber`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelemetryPushDatagram {
    pub seq: u16,
    pub reason: TelemetryPushReason,
    pub mac: [u8; 6],
    pub msd: [u8; 14],
}

impl TelemetryPushDatagram {
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, TelemetryWireError> {
        if out.len() < TELEMETRY_PUSH_FRAME_LEN {
            return Err(TelemetryWireError::BufferTooShort);
        }
        let mut w = WireWriter::new(out);
        w.u8(0x00).map_err(|_| TelemetryWireError::BufferTooShort)?;
        w.u8(CMD_TELEMETRY_PUSH)
            .map_err(|_| TelemetryWireError::BufferTooShort)?;
        w.u8(TELEMETRY_PUSH_VERSION)
            .map_err(|_| TelemetryWireError::BufferTooShort)?;
        w.u16_le(self.seq)
            .map_err(|_| TelemetryWireError::BufferTooShort)?;
        w.u8(self.reason.0)
            .map_err(|_| TelemetryWireError::BufferTooShort)?;
        w.write(&self.mac)
            .map_err(|_| TelemetryWireError::BufferTooShort)?;
        w.write(&self.msd)
            .map_err(|_| TelemetryWireError::BufferTooShort)?;
        Ok(w.written().len())
    }

    pub fn decode(frame: &[u8]) -> Result<Self, TelemetryWireError> {
        if frame.len() < 2 || frame[0] != 0x00 || frame[1] != CMD_TELEMETRY_PUSH {
            return Err(TelemetryWireError::InvalidOpcode);
        }
        if frame.len() != TELEMETRY_PUSH_FRAME_LEN {
            return Err(TelemetryWireError::InvalidLength);
        }
        let mut r = WireReader::new(frame);
        let _ = r.take(2).map_err(|_| TelemetryWireError::InvalidLength)?;
        let version = r.u8().map_err(|_| TelemetryWireError::InvalidLength)?;
        if version != TELEMETRY_PUSH_VERSION {
            return Err(TelemetryWireError::UnsupportedVersion);
        }
        let seq = r.u16_le().map_err(|_| TelemetryWireError::InvalidLength)?;
        let reason = TelemetryPushReason(r.u8().map_err(|_| TelemetryWireError::InvalidLength)?);
        let mac_slice = r.take(6).map_err(|_| TelemetryWireError::InvalidLength)?;
        let msd_slice = r.take(14).map_err(|_| TelemetryWireError::InvalidLength)?;
        let mut mac = [0u8; 6];
        let mut msd = [0u8; 14];
        mac.copy_from_slice(mac_slice);
        msd.copy_from_slice(msd_slice);
        Ok(Self {
            seq,
            reason,
            mac,
            msd,
        })
    }
}

/// Encodes a 4-byte subscriber ACK `[0x00, 0xA5, seq_lo, seq_hi]`.
pub fn encode_telemetry_push_ack(seq: u16, out: &mut [u8]) -> Result<usize, TelemetryWireError> {
    if out.len() < TELEMETRY_PUSH_ACK_LEN {
        return Err(TelemetryWireError::BufferTooShort);
    }
    let mut w = WireWriter::new(out);
    w.u8(0x00).map_err(|_| TelemetryWireError::BufferTooShort)?;
    w.u8(CMD_TELEMETRY_PUSH)
        .map_err(|_| TelemetryWireError::BufferTooShort)?;
    w.u16_le(seq)
        .map_err(|_| TelemetryWireError::BufferTooShort)?;
    Ok(w.written().len())
}

/// Encodes a 3-byte subscribe (`true`) or unsubscribe (`false`) control datagram.
pub fn encode_telemetry_subscribe(
    subscribe: bool,
    out: &mut [u8],
) -> Result<usize, TelemetryWireError> {
    if out.len() < TELEMETRY_SUBSCRIBE_LEN {
        return Err(TelemetryWireError::BufferTooShort);
    }
    let action = if subscribe {
        TELEMETRY_ACTION_SUBSCRIBE
    } else {
        TELEMETRY_ACTION_UNSUBSCRIBE
    };
    let mut w = WireWriter::new(out);
    w.u8(0x00).map_err(|_| TelemetryWireError::BufferTooShort)?;
    w.u8(CMD_TELEMETRY_PUSH)
        .map_err(|_| TelemetryWireError::BufferTooShort)?;
    w.u8(action)
        .map_err(|_| TelemetryWireError::BufferTooShort)?;
    Ok(w.written().len())
}

/// Decodes a `0x00A5` datagram arriving at the device (`Subscribe`, `Unsubscribe`, or `Ack`).
/// Returns `Ok(None)` when `frame` is not a `0x00A5` datagram so callers can dispatch
/// it through the normal OpenDisplay session path.
pub fn decode_device_telemetry_control(
    frame: &[u8],
) -> Result<Option<TelemetryDeviceControl>, TelemetryWireError> {
    if frame.len() < 2 || frame[0] != 0x00 || frame[1] != CMD_TELEMETRY_PUSH {
        return Ok(None);
    }
    match frame.len() {
        TELEMETRY_SUBSCRIBE_LEN => match frame[2] {
            TELEMETRY_ACTION_SUBSCRIBE => Ok(Some(TelemetryDeviceControl::Subscribe)),
            TELEMETRY_ACTION_UNSUBSCRIBE => Ok(Some(TelemetryDeviceControl::Unsubscribe)),
            _ => Err(TelemetryWireError::InvalidAction),
        },
        TELEMETRY_PUSH_ACK_LEN => {
            let seq = u16::from_le_bytes([frame[2], frame[3]]);
            Ok(Some(TelemetryDeviceControl::Ack { seq }))
        }
        _ => Err(TelemetryWireError::InvalidLength),
    }
}

/// Policy thresholds and bounded retry timing for [`TelemetryPushState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelemetryPushConfig {
    /// Maximum transmissions (1 initial + `max_retries - 1` retransmissions).
    pub max_attempts: u8,
    /// Delay before first retransmission after an unacked send.
    pub initial_retry_ms: u64,
    /// Upper bound on exponential backoff between retries.
    pub max_retry_ms: u64,
    /// Battery voltage delta (mV) required to trigger a threshold push.
    pub battery_delta_mv: u16,
    /// Temperature delta (in 0.5 C units) required to trigger a threshold push.
    pub temp_delta_half_c: u8,
}

impl Default for TelemetryPushConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_retry_ms: 500,
            max_retry_ms: 4_000,
            battery_delta_mv: 100,
            temp_delta_half_c: 4, // 2.0 C
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPush {
    seq: u16,
    reason: TelemetryPushReason,
    msd: [u8; 14],
    attempts_sent: u8,
    next_retry_ms: u64,
}

/// Allocation-free single-owner state machine for reliable unicast UDP button &
/// telemetry pushes on Thread SEDs (`OD-137`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelemetryPushState<P: Copy + Eq> {
    config: TelemetryPushConfig,
    subscriber: Option<P>,
    next_seq: u16,
    in_flight: Option<PendingPush>,
    last_pushed_battery_mv: Option<u16>,
    last_pushed_temp_half_c: Option<i8>,
}

impl<P: Copy + Eq> TelemetryPushState<P> {
    pub const fn new(config: TelemetryPushConfig) -> Self {
        Self {
            config,
            subscriber: None,
            next_seq: 0,
            in_flight: None,
            last_pushed_battery_mv: None,
            last_pushed_temp_half_c: None,
        }
    }

    pub const fn subscriber(&self) -> Option<P> {
        self.subscriber
    }

    pub const fn has_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    pub const fn in_flight_seq(&self) -> Option<u16> {
        match self.in_flight {
            Some(p) => Some(p.seq),
            None => None,
        }
    }

    /// Registers or clears the unicast subscriber endpoint. Clearing or switching
    /// subscribers cancels any stale in-flight retry so we never retransmit an old
    /// event to a different peer.
    pub fn set_subscriber(&mut self, peer: Option<P>) {
        if self.subscriber != peer {
            self.subscriber = peer;
            self.in_flight = None;
        }
    }

    /// Evaluates a new button/telemetry observation and queues a unicast push if
    /// a subscriber is configured and either a button edge occurred or battery /
    /// temperature crossed its configured delta threshold.
    pub fn on_telemetry_sample(
        &mut self,
        now_ms: u64,
        button_edge: bool,
        battery_mv: u16,
        temp_half_c: i8,
        msd: [u8; 14],
    ) -> bool {
        let mut bits = 0u8;
        if button_edge {
            bits |= TelemetryPushReason::BUTTON_EDGE;
        }
        let batt_crossed = match self.last_pushed_battery_mv {
            Some(prev) => battery_mv.abs_diff(prev) >= self.config.battery_delta_mv,
            None => false,
        };
        if batt_crossed {
            bits |= TelemetryPushReason::BATTERY_THRESHOLD;
        }
        let temp_crossed = match self.last_pushed_temp_half_c {
            Some(prev) => temp_half_c.abs_diff(prev) >= self.config.temp_delta_half_c,
            None => false,
        };
        if temp_crossed {
            bits |= TelemetryPushReason::TEMP_THRESHOLD;
        }

        // Seed baseline on first observation so boot-time read does not emit a
        // spurious threshold event without an edge.
        if self.last_pushed_battery_mv.is_none() {
            self.last_pushed_battery_mv = Some(battery_mv);
        }
        if self.last_pushed_temp_half_c.is_none() {
            self.last_pushed_temp_half_c = Some(temp_half_c);
        }

        if bits == 0 || self.subscriber.is_none() || self.config.max_attempts == 0 {
            return false;
        }

        self.last_pushed_battery_mv = Some(battery_mv);
        self.last_pushed_temp_half_c = Some(temp_half_c);
        self.next_seq = self.next_seq.wrapping_add(1);
        self.in_flight = Some(PendingPush {
            seq: self.next_seq,
            reason: TelemetryPushReason(bits),
            msd,
            attempts_sent: 0,
            next_retry_ms: now_ms,
        });
        true
    }

    /// Returns the next retry deadline, or `None` when idle (preserving SED deep sleep).
    pub const fn next_deadline_ms(&self) -> Option<u64> {
        match self.in_flight {
            Some(p) if self.subscriber.is_some() => Some(p.next_retry_ms),
            _ => None,
        }
    }

    /// Encodes the next due telemetry push datagram into `out`, advancing the
    /// bounded retry counter and exponential backoff deadline.
    ///
    /// Returns `Some((peer, TELEMETRY_PUSH_FRAME_LEN))` when a datagram should be
    /// transmitted now, or `None` when idle, waiting for backoff, or retries are
    /// exhausted (which clears `in_flight`).
    pub fn poll_tx(&mut self, now_ms: u64, mac: [u8; 6], out: &mut [u8]) -> Option<(P, usize)> {
        let peer = self.subscriber?;
        let pending = self.in_flight?;
        if now_ms < pending.next_retry_ms {
            return None;
        }
        if pending.attempts_sent >= self.config.max_attempts {
            self.in_flight = None;
            return None;
        }
        let dgram = TelemetryPushDatagram {
            seq: pending.seq,
            reason: pending.reason,
            mac,
            msd: pending.msd,
        };
        let len = dgram.encode(out).ok()?;
        let new_attempts = pending.attempts_sent.saturating_add(1);
        let shift = u32::from(pending.attempts_sent.min(16));
        let delay = self
            .config
            .initial_retry_ms
            .saturating_mul(1u64 << shift)
            .min(self.config.max_retry_ms);
        self.in_flight = Some(PendingPush {
            attempts_sent: new_attempts,
            next_retry_ms: now_ms.saturating_add(delay),
            ..pending
        });
        Some((peer, len))
    }

    /// Handles an inbound ACK from `peer` for `seq`. Returns `true` iff it matched
    /// the active subscriber and current `in_flight` sequence number.
    pub fn on_ack(&mut self, peer: P, seq: u16) -> bool {
        if self.subscriber != Some(peer) {
            return false;
        }
        match self.in_flight {
            Some(p) if p.seq == seq => {
                self.in_flight = None;
                true
            }
            _ => false,
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_telemetry_push_wire_roundtrip() {
        let dgram = TelemetryPushDatagram {
            seq: kani::any(),
            reason: TelemetryPushReason(kani::any()),
            mac: kani::any(),
            msd: kani::any(),
        };
        let mut buf = [0u8; TELEMETRY_PUSH_FRAME_LEN];
        let Ok(n) = dgram.encode(&mut buf) else {
            panic!("exact-sized buffer must succeed");
        };
        assert!(n == TELEMETRY_PUSH_FRAME_LEN);

        let Ok(decoded) = TelemetryPushDatagram::decode(&buf) else {
            panic!("encoded datagram must decode");
        };
        assert!(decoded == dgram);

        // One-byte-short encode fails without touching output.
        let mut short = [0xAAu8; TELEMETRY_PUSH_FRAME_LEN - 1];
        assert!(dgram.encode(&mut short) == Err(TelemetryWireError::BufferTooShort));
        let w: usize = kani::any();
        kani::assume(w < short.len());
        assert!(short[w] == 0xAA);

        // Unsupported version is rejected.
        let mut bad_ver = buf;
        bad_ver[2] = TELEMETRY_PUSH_VERSION.wrapping_add(1);
        assert!(
            TelemetryPushDatagram::decode(&bad_ver) == Err(TelemetryWireError::UnsupportedVersion)
        );

        // ACK roundtrip via device control decoder.
        let mut ack_buf = [0u8; TELEMETRY_PUSH_ACK_LEN];
        let Ok(an) = encode_telemetry_push_ack(dgram.seq, &mut ack_buf) else {
            panic!("ack encode must succeed");
        };
        assert!(an == TELEMETRY_PUSH_ACK_LEN);
        assert!(
            decode_device_telemetry_control(&ack_buf)
                == Ok(Some(TelemetryDeviceControl::Ack { seq: dgram.seq }))
        );
        kani::cover!(true);
    }

    #[kani::proof]
    fn proof_telemetry_push_state_bounded_retry_and_ack_fencing() {
        let mut state = TelemetryPushState::<u8>::new(TelemetryPushConfig {
            max_attempts: 2,
            initial_retry_ms: 100,
            max_retry_ms: 400,
            battery_delta_mv: 50,
            temp_delta_half_c: 2,
        });
        let peer_a: u8 = 1;
        let peer_b: u8 = 2;
        state.set_subscriber(Some(peer_a));

        let msd = [0u8; 14];
        let mac = [1, 2, 3, 4, 5, 6];
        let now: u64 = kani::any();
        kani::assume(now <= u64::MAX - 2_000);

        assert!(state.on_telemetry_sample(now, true, 3800, 44, msd));
        let Some(seq) = state.in_flight_seq() else {
            panic!("in_flight_seq must be set");
        };

        let mut out = [0u8; TELEMETRY_PUSH_FRAME_LEN];
        // Attempt 1 succeeds immediately at `now`.
        let Some((dst1, n1)) = state.poll_tx(now, mac, &mut out) else {
            panic!("attempt 1 must fire");
        };
        assert!(dst1 == peer_a && n1 == TELEMETRY_PUSH_FRAME_LEN);

        // Wrong peer or wrong seq ACK cannot clear in-flight.
        assert!(!state.on_ack(peer_b, seq));
        assert!(!state.on_ack(peer_a, seq.wrapping_add(1)));
        assert!(state.has_in_flight());

        let ack_branch: bool = kani::any();
        if ack_branch {
            // Matching ACK clears in-flight and deadline (restores deep sleep).
            assert!(state.on_ack(peer_a, seq));
            assert!(!state.has_in_flight());
            assert!(state.next_deadline_ms().is_none());
        } else {
            // Attempt 2 fires at `now + 100`.
            let Some((dst2, _)) = state.poll_tx(now + 100, mac, &mut out) else {
                panic!("attempt 2 must fire");
            };
            assert!(dst2 == peer_a);
            // Retry budget (2) exhausted at `now + 300`: clears in-flight and deadline.
            assert!(state.poll_tx(now + 300, mac, &mut out).is_none());
            assert!(!state.has_in_flight());
            assert!(state.next_deadline_ms().is_none());
        }
        kani::cover!(ack_branch);
        kani::cover!(!ack_branch);
    }
}
