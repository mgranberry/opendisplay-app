//! Pre-init Pipe wire staging during `DisplaySink::begin_frame()` (`OD-162`, `OD-178`).
//!
//! Overlaps panel rail/controller wake with incoming `CMD_PIPE_WRITE_DATA` frames on
//! unprotected (`ReplyProtection::Plain`) sessions while ensuring protected (`V1`/`Sec2`)
//! sessions never unwrap frames or emit unsealed SACKs inside the staging loop.
//!
//! # Compile-time boundary
//!
//! Callers outside `staged_rx` cannot forge a [`StagedSack`] directly to bypass
//! protection gating:
//!
//! ```compile_fail
//! use od_device::security::ReplyProtection;
//! use od_device_ble::staged_rx::StagedSack;
//!
//! let _forged = StagedSack {
//!     len: 7,
//!     protection: ReplyProtection::Sec2,
//! };
//! ```
//!
//! Nor can callers outside `gatt_reply` invoke raw `try_notify_bounded` directly to
//! emit an unsealed SACK:
//!
//! ```compile_fail
//! let _ = od_device_ble::gatt_reply::try_notify_bounded;
//! ```
//!
//! Nor can a raw `&[u8]` SACK slice be passed where `PreparedReply` is required:
//!
//! ```compile_fail
//! use od_device::command_dispatch::PreparedReply;
//! use od_device::security::ReplyProtection;
//!
//! fn emit_staged_sack(_protection: ReplyProtection, _reply: PreparedReply<'_>) {}
//!
//! let raw_sack = [0x00u8, 0x79, 0x00, 0x01, 0x00, 0x00, 0x00];
//! emit_staged_sack(ReplyProtection::Sec2, &raw_sack);
//! ```
//!
//! Compiling twin: [`StagedPipeRx::record_packet`] emits a [`StagedSack`] only for
//! unprotected `ReplyProtection::Plain` sessions and converts it into a
//! `(ReplyProtection, PreparedReply<'_>)` pair; protected sessions (`V1`/`Sec2`)
//! always park incoming frames for post-`begin_frame` `ConnectionSecurity::handle_ingress`
//! replay:
//!
//! ```
//! use od_device::command_dispatch::PreparedReply;
//! use od_device::security::ReplyProtection;
//! use od_device::{DevicePacket, MAX_DEVICE_REPLY_LEN};
//! use od_device_ble::staged_rx::{StagedPipeRx, StagedRxAction};
//! use od_proto::generated::wire_constants as wire;
//!
//! fn accept_prepared(_prot: ReplyProtection, _reply: PreparedReply<'_>) {}
//!
//! let mut buf = [0u8; 512];
//! let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
//!
//! // Unprotected session stages in-order CMD_PIPE_WRITE_DATA and yields a typed StagedSack.
//! let mut plain_rx = StagedPipeRx::new(&mut buf, Some(1), ReplyProtection::Plain);
//! let pkt = DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0x00, 0xAA]).unwrap();
//! match plain_rx.record_packet(pkt, &mut sack_buf) {
//!     StagedRxAction::SendSack(sack) => {
//!         let (prot, prepared) = sack.as_prepared(&sack_buf).unwrap();
//!         assert_eq!(prot, ReplyProtection::Plain);
//!         accept_prepared(prot, prepared);
//!         plain_rx.mark_sack_sent();
//!     }
//!     other => panic!("expected SendSack, got {other:?}"),
//! }
//!
//! // Protected session never emits an unsealed SACK; it parks the frame for replay.
//! let mut sec_rx = StagedPipeRx::new(&mut buf, Some(1), ReplyProtection::Sec2);
//! let wrapped = DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0x00, 0xBB]).unwrap();
//! assert_eq!(sec_rx.record_packet(wrapped, &mut sack_buf), StagedRxAction::Parked);
//! assert!(!sec_rx.can_rx());
//! assert!(sec_rx.take_parked().is_some());
//! ```

use od_device::command_dispatch::PreparedReply;
use od_device::security::ReplyProtection;
use od_device::{DevicePacket, MAX_DEVICE_REPLY_LEN};
use od_proto::generated::wire_constants as wire;
use od_proto::response::ResponseEncoder;

use crate::CHARACTERISTIC_CAPACITY;

/// Bounded FIFO of raw BLE command frames (`[len: u16 LE, bytes...]`) used
/// only during `DisplaySink::begin_frame()` so incoming `CMD_PIPE_WRITE_DATA`
/// packets can be buffered and SACKed live while the panel rail & controller wake.
struct WireStage<'a> {
    buf: &'a mut [u8],
    len: u16,
}

impl<'a> WireStage<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn has_room(&self) -> bool {
        self.buf
            .len()
            .min(usize::from(u16::MAX))
            .saturating_sub(usize::from(self.len))
            >= 2 + CHARACTERISTIC_CAPACITY
    }

    fn push(&mut self, frame: &[u8]) -> bool {
        let Ok(frame_len) = u16::try_from(frame.len()) else {
            return false;
        };
        let cur = usize::from(self.len);
        let Some(end) = cur.checked_add(2).and_then(|n| n.checked_add(frame.len())) else {
            return false;
        };
        if end > self.buf.len() || end > usize::from(u16::MAX) {
            return false;
        }
        self.buf[cur..cur + 2].copy_from_slice(&frame_len.to_le_bytes());
        self.buf[cur + 2..end].copy_from_slice(frame);
        self.len = end as u16;
        true
    }

    fn next_frame(&self, cursor: &mut usize) -> Option<&[u8]> {
        let len = usize::from(self.len);
        if *cursor + 2 > len {
            return None;
        }
        let n = usize::from(u16::from_le_bytes([
            self.buf[*cursor],
            self.buf[*cursor + 1],
        ]));
        let start = *cursor + 2;
        let end = start.checked_add(n)?;
        if end > len {
            return None;
        }
        *cursor = end;
        Some(&self.buf[start..end])
    }
}

/// Typed SACK payload emitted by [`StagedPipeRx::record_packet`] during an
/// unprotected `begin_frame()` window.
///
/// Fields are private so callers cannot forge a `StagedSack` or bypass
/// [`PreparedReply`] / [`ReplyProtection`] egress sealing in `gatt_reply`.
#[must_use = "seal and notify a StagedSack via as_prepared() and mark_sack_sent()"]
#[derive(Debug, PartialEq, Eq)]
pub struct StagedSack {
    protection: ReplyProtection,
    len: u16,
}

impl StagedSack {
    /// Length of the encoded SACK payload in the caller's `sack_buf`.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns `true` when the encoded SACK length is zero.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Protection mode under which this staged SACK must be sealed before
    /// GATT notification egress.
    #[inline]
    pub const fn protection(&self) -> ReplyProtection {
        self.protection
    }

    /// Wraps the encoded SACK slice as a [`PreparedReply`] paired with its
    /// [`ReplyProtection`] for `gatt_reply::seal_and_notify`.
    #[inline]
    pub fn as_prepared<'a>(
        &self,
        sack_buf: &'a [u8],
    ) -> Option<(ReplyProtection, PreparedReply<'a>)> {
        sack_buf
            .get(..usize::from(self.len))
            .map(|bytes| (self.protection, PreparedReply::new(bytes)))
    }
}

/// Outcome of admitting one incoming BLE packet during `DisplaySink::begin_frame()`.
#[derive(Debug, PartialEq, Eq)]
pub enum StagedRxAction {
    /// Protected, non-sequential, or non-pipe frame parked until `begin_frame()` completes
    /// so it replays through the full `ConnectionSecurity::handle_ingress` path.
    Parked,
    /// In-order unprotected `CMD_PIPE_WRITE_DATA` frame staged; no SACK due yet.
    Staged,
    /// In-order unprotected `CMD_PIPE_WRITE_DATA` frame staged; caller should seal/notify
    /// via [`StagedSack::as_prepared`] and call [`StagedPipeRx::mark_sack_sent`] once sent.
    SendSack(StagedSack),
}

/// Owns staged `CMD_PIPE_WRITE_DATA` buffering and SACK accounting during
/// `DisplaySink::begin_frame()` so `serve_client` stays focused on connection
/// lifetime, deadlines, and teardown ordering.
pub struct StagedPipeRx<'a> {
    stage: WireStage<'a>,
    parked_pkt: Option<DevicePacket>,
    protection: ReplyProtection,
    staged_count: u16,
    acked_count: u16,
    ack_every: Option<u8>,
    next_seq: u8,
    since_ack: u8,
}

impl<'a> StagedPipeRx<'a> {
    pub fn new(buf: &'a mut [u8], ack_every: Option<u8>, protection: ReplyProtection) -> Self {
        Self {
            stage: WireStage::new(buf),
            ack_every,
            protection,
            next_seq: 0,
            staged_count: 0,
            since_ack: 0,
            acked_count: 0,
            parked_pkt: None,
        }
    }

    pub const fn protection(&self) -> ReplyProtection {
        self.protection
    }

    pub fn can_rx(&self) -> bool {
        self.ack_every.is_some() && self.parked_pkt.is_none() && self.stage.has_room()
    }

    pub fn record_packet(
        &mut self,
        pkt: DevicePacket,
        sack_buf: &mut [u8; MAX_DEVICE_REPLY_LEN],
    ) -> StagedRxAction {
        if self.parked_pkt.is_some() {
            return StagedRxAction::Parked;
        }
        if self.protection.is_protected() {
            // Protected sessions (`V1` / `Sec2`) must never unwrap frames or emit
            // live SACKs inside `StagedPipeRx`; park the raw wrapped packet for
            // full `ConnectionSecurity::handle_ingress` replay after `begin_frame()`.
            self.parked_pkt = Some(pkt);
            return StagedRxAction::Parked;
        }
        let bytes = pkt.as_slice();
        let is_in_order_pipe_data = bytes.len() >= 4
            && bytes[0] == 0
            && u32::from(bytes[1]) == wire::CMD_PIPE_WRITE_DATA
            && bytes[2] == self.next_seq;
        if is_in_order_pipe_data && self.stage.push(bytes) {
            let seq_acked = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            self.staged_count = self.staged_count.saturating_add(1);
            self.since_ack = self.since_ack.saturating_add(1);
            if self.since_ack >= self.ack_every.unwrap_or(u8::MAX) {
                let ack_mask =
                    od_proto::pipe_receiver::contiguous_sack_mask(u32::from(self.staged_count));
                if let Ok(len) =
                    ResponseEncoder::encode_pipe_data_ack(seq_acked, ack_mask, sack_buf)
                {
                    return StagedRxAction::SendSack(StagedSack {
                        len: len as u16,
                        protection: self.protection,
                    });
                }
            }
            StagedRxAction::Staged
        } else {
            self.parked_pkt = Some(pkt);
            StagedRxAction::Parked
        }
    }

    pub fn mark_sack_sent(&mut self) {
        self.acked_count = self.staged_count;
        self.since_ack = 0;
    }

    pub fn is_already_acked(&self, is_staged_frame: bool, replay_idx: usize) -> bool {
        is_staged_frame && replay_idx < usize::from(self.acked_count)
    }

    pub fn next_frame(&self, cursor: &mut usize) -> Option<&[u8]> {
        self.stage.next_frame(cursor)
    }

    pub fn take_parked(&mut self) -> Option<DevicePacket> {
        self.parked_pkt.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn od162_item11_staged_pipe_rx_stages_sacks_and_parks_ooo_or_control() {
        let mut stage_buf = [0u8; 2 * (2 + CHARACTERISTIC_CAPACITY)];
        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        // Non-pipe mode never accepts staged rx.
        let non_pipe = StagedPipeRx::new(&mut stage_buf, None, ReplyProtection::Plain);
        assert!(!non_pipe.can_rx());

        // Pipe mode with ack_every = 2.
        let mut rx = StagedPipeRx::new(&mut stage_buf, Some(2), ReplyProtection::Plain);
        assert!(rx.can_rx());

        let p0 =
            DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0xAA]).unwrap();
        let p1 =
            DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 1, 0xBB]).unwrap();
        let p_ooo =
            DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 3, 0xDD]).unwrap();

        assert_eq!(rx.record_packet(p0, &mut sack_buf), StagedRxAction::Staged);
        assert!(!rx.is_already_acked(true, 0));
        assert!(rx.can_rx());

        let act = rx.record_packet(p1, &mut sack_buf);
        let StagedRxAction::SendSack(sack) = act else {
            panic!("expected SendSack on 2nd in-order frame, got {act:?}");
        };
        assert_eq!(sack.len(), 7);
        assert_eq!(sack.protection(), ReplyProtection::Plain);
        let (prot, prepared) = sack.as_prepared(&sack_buf).expect("prepared sack");
        assert_eq!(prot, ReplyProtection::Plain);
        assert_eq!(prepared.as_bytes()[0], wire::RESP_ACK as u8);
        assert_eq!(prepared.as_bytes()[1], wire::CMD_PIPE_WRITE_DATA as u8);
        assert_eq!(prepared.as_bytes()[2], 1); // seq_acked = 1
                                               // Until mark_sack_sent() is called, frames are NOT considered acked.
        assert!(!rx.is_already_acked(true, 0));
        rx.mark_sack_sent();
        assert!(rx.is_already_acked(true, 0));
        assert!(rx.is_already_acked(true, 1));
        assert!(!rx.is_already_acked(false, 0));

        // Small 4-byte frames still leave room for another full CHARACTERISTIC_CAPACITY frame.
        assert!(rx.can_rx());

        // Even if called directly with an OOO frame, it is parked rather than staged.
        assert_eq!(
            rx.record_packet(p_ooo, &mut sack_buf),
            StagedRxAction::Parked
        );
        // Once a packet is parked, can_rx() must be false until replay drains it.
        assert!(!rx.can_rx());
        let parked = rx.take_parked().expect("OOO frame must be parked");
        assert_eq!(
            parked.as_slice(),
            &[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 3, 0xDD]
        );
        assert!(rx.can_rx());

        // Exact-capacity boundary: 1 byte less than `2 + CHARACTERISTIC_CAPACITY` disables can_rx().
        let mut tiny_buf = [0u8; 2 + CHARACTERISTIC_CAPACITY - 1];
        let tiny_rx = StagedPipeRx::new(&mut tiny_buf, Some(1), ReplyProtection::Plain);
        assert!(!tiny_rx.can_rx());

        // Replay yields the 2 staged frames in order.
        let mut cursor = 0usize;
        assert_eq!(
            rx.next_frame(&mut cursor),
            Some(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0xAA][..])
        );
        assert_eq!(
            rx.next_frame(&mut cursor),
            Some(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 1, 0xBB][..])
        );
        assert_eq!(rx.next_frame(&mut cursor), None);
    }

    #[test]
    fn od178_protected_staged_pipe_rx_parks_without_unsealed_sack_or_fifo_mutation() {
        let mut stage_buf = [0x5Au8; 2 * (2 + CHARACTERISTIC_CAPACITY)];
        let mut sack_buf = [0xCCu8; MAX_DEVICE_REPLY_LEN];

        for protection in [
            ReplyProtection::V1(wire::CMD_PIPE_WRITE_START as u16),
            ReplyProtection::Sec2,
        ] {
            stage_buf.fill(0x5A);
            sack_buf.fill(0xCC);
            let mut rx = StagedPipeRx::new(&mut stage_buf, Some(1), protection);
            assert!(rx.can_rx());

            // Even if a packet has plaintext CMD_PIPE_WRITE_DATA bytes, a protected
            // session must park it and never emit an unsealed SACK or mutate stage_buf.
            let p0 =
                DevicePacket::copy_from(&[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0xAA]).unwrap();
            assert_eq!(rx.record_packet(p0, &mut sack_buf), StagedRxAction::Parked);
            assert!(!rx.can_rx());
            assert_eq!(sack_buf, [0xCCu8; MAX_DEVICE_REPLY_LEN]);

            let mut cursor = 0usize;
            assert_eq!(rx.next_frame(&mut cursor), None);
            let parked = rx.take_parked().expect("protected frame parked for replay");
            assert_eq!(
                parked.as_slice(),
                &[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0xAA]
            );
            assert_eq!(rx.stage.buf, &[0x5Au8; 2 * (2 + CHARACTERISTIC_CAPACITY)]);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves `StagedPipeRx` invariants across `Plain`, `V1`, and `Sec2`:
    /// - Under `V1`/`Sec2`: never emits an unsealed SACK, never mutates staged FIFO bytes
    ///   or sequence/ack counters, disables further `can_rx()`, and preserves the exact
    ///   parked frame for post-`begin_frame` `ConnectionSecurity::handle_ingress` replay.
    /// - Under `Plain`: only advances `next_seq`/`staged_count`/`since_ack` on in-order
    ///   `CMD_PIPE_WRITE_DATA`, never marks frames acked before `mark_sack_sent`, tags
    ///   `SendSack` with `ReplyProtection::Plain`, and parks subsequent OOO/control frames
    ///   without overwriting previously staged FIFO bytes.
    #[kani::proof]
    fn proof_od162_staged_pipe_rx_invariants() {
        let mut stage_buf = [0u8; 2 + CHARACTERISTIC_CAPACITY + 8];
        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let ack_every: u8 = kani::any();
        kani::assume(ack_every >= 1 && ack_every <= 4);
        let prot_mode: u8 = kani::any();
        kani::assume(prot_mode <= 2);
        let protection = match prot_mode {
            0 => ReplyProtection::Plain,
            1 => ReplyProtection::V1(0x0078),
            _ => ReplyProtection::Sec2,
        };
        let op: u8 = kani::any();
        let seq: u8 = kani::any();
        let payload: u8 = kani::any();
        let mark_sent: bool = kani::any();

        let mut rx = StagedPipeRx::new(&mut stage_buf, Some(ack_every), protection);
        rx.next_seq = kani::any();
        let start_seq = rx.next_seq;
        // Seed a sentinel byte in `stage_buf[0]` to prove parked frames never overwrite FIFO bytes.
        let sentinel: u8 = kani::any();
        rx.stage.buf[0] = sentinel;

        let frame0 = [0x00, op, seq, payload];
        let Ok(pkt) = DevicePacket::copy_from(&frame0) else {
            panic!("4-byte packet fits");
        };
        let action = rx.record_packet(pkt, &mut sack_buf);

        if protection.is_protected() {
            assert!(matches!(action, StagedRxAction::Parked));
            assert!(rx.next_seq == start_seq);
            assert!(rx.staged_count == 0);
            assert!(rx.since_ack == 0);
            assert!(rx.acked_count == 0);
            assert!(rx.stage.len == 0);
            assert!(rx.stage.buf[0] == sentinel);
            assert!(!rx.can_rx());
            let mut cursor = 0usize;
            assert!(rx.next_frame(&mut cursor).is_none());
            let Some(parked) = rx.take_parked() else {
                panic!("protected packet must be parked");
            };
            let pb = parked.as_slice();
            assert!(pb.len() == 4);
            assert!(
                pb[0] == frame0[0]
                    && pb[1] == frame0[1]
                    && pb[2] == frame0[2]
                    && pb[3] == frame0[3]
            );
            kani::cover!(matches!(protection, ReplyProtection::V1(_)));
            kani::cover!(matches!(protection, ReplyProtection::Sec2));
            kani::cover!(matches!(action, StagedRxAction::Parked));
            return;
        }

        // Independent pinned wire opcode for CMD_PIPE_WRITE_DATA (0x0081).
        const EXPECTED_PIPE_DATA_OP: u8 = 0x81;
        let is_expected = op == EXPECTED_PIPE_DATA_OP && seq == start_seq;
        kani::cover!(matches!(protection, ReplyProtection::Plain));
        if is_expected {
            assert!(rx.next_seq == start_seq.wrapping_add(1));
            assert!(rx.staged_count == 1);
            assert!(rx.since_ack == 1);
            assert!(rx.parked_pkt.is_none());
            assert!(!rx.is_already_acked(true, 0));
            if ack_every == 1 {
                let StagedRxAction::SendSack(sack) = action else {
                    panic!("expected SendSack when ack_every == 1");
                };
                assert!(sack.len() == 7);
                assert!(sack.protection() == ReplyProtection::Plain);
                kani::cover!(sack.len() == 7 && sack.protection() == ReplyProtection::Plain);
                if mark_sent {
                    rx.mark_sack_sent();
                    assert!(rx.acked_count == 1);
                    assert!(rx.since_ack == 0);
                    assert!(rx.is_already_acked(true, 0));
                    assert!(!rx.is_already_acked(false, 0));
                    kani::cover!(rx.acked_count == 1 && rx.since_ack == 0);
                }
            } else {
                assert!(matches!(action, StagedRxAction::Staged));
                kani::cover!(matches!(action, StagedRxAction::Staged));
            }
            kani::cover!(start_seq == u8::MAX && rx.next_seq == 0);
            let mut cursor = 0usize;
            let Some(replayed0) = rx.next_frame(&mut cursor) else {
                panic!("staged frame 0 preserved");
            };
            assert!(replayed0.len() == 4);
            assert!(
                replayed0[0] == frame0[0]
                    && replayed0[1] == frame0[1]
                    && replayed0[2] == frame0[2]
                    && replayed0[3] == frame0[3]
            );
            assert!(rx.next_frame(&mut cursor).is_none());
        } else {
            assert!(matches!(action, StagedRxAction::Parked));
            kani::cover!(matches!(action, StagedRxAction::Parked));
            assert!(rx.next_seq == start_seq);
            assert!(rx.staged_count == 0);
            assert!(rx.since_ack == 0);
            assert!(rx.acked_count == 0);
            assert!(rx.stage.len == 0);
            assert!(rx.stage.buf[0] == sentinel);
            assert!(!rx.can_rx());
            let Some(parked) = rx.take_parked() else {
                panic!("non-matching packet must be parked");
            };
            let pb = parked.as_slice();
            assert!(pb.len() == 4);
            assert!(
                pb[0] == frame0[0]
                    && pb[1] == frame0[1]
                    && pb[2] == frame0[2]
                    && pb[3] == frame0[3]
            );
        }
    }
}
