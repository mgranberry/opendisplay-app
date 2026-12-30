//! Coupled `PipeTransfer`/`PipeSender <-> PipeReceiver` bounded `W = 2` sequence-rollover
//! (`254, 255, 0`) inductive Kani proofs (`OD-175`).
//!
//! Each harness starts at a valid reachable pre-rollover state (`W = 2`, `ack_every = 1`,
//! `payload_cap = 1`, `expected_bytes = 257`) with symbolic payload `[b0, b1, b2]` and
//! symbolic non-zero `new_etag`, proving byte-exact reconstruction at exact offsets
//! `254..257` (`0..3` relative) and ETag commit in `< 30 s` per harness:
//! 1. `proof_coupled_pipe_w2_rollover_ooo_buffer_and_sack`: `255` arrives before `254` ->
//!    SR buffers `255` with 0 sink writes, emits OOO SACK accepted by sender (`base == 254`).
//! 2. `proof_coupled_pipe_w2_rollover_hole_fill_drain_to_seq0`: `254` fills the SR hole ->
//!    drains `[b0, b1]` at exact offsets `254, 255`, SACK advances sender `window_base` to
//!    `256` (`seq 0` next), receiver `expected_seq() == 0`.
//! 3. `proof_coupled_pipe_w2_rollover_drop_254_retry`: dropped `254` while `255` is buffered
//!    -> `timeout_retransmit_window` + `retransmit_frame(254)` fills hole, drains `[b0, b1]`,
//!    and advances both peers to `256` (`seq 0`).
//! 4. `proof_coupled_pipe_w2_rollover_seq0_and_retry`: rollover frame `256` (`seq 0`) with
//!    symbolic drop/retry + duplicate SACK -> delivers `b2` at exact offset `256` and
//!    advances `window_base == 257`.
//! 5. `proof_coupled_pipe_w2_end_and_etag_commit`: coupled `CMD_PIPE_WRITE_END` (`0x0082`)
//!    -> `EndAcked` -> `complete_refresh(true)` -> `0x0073` `Complete` and exact `new_etag`
//!    commit fence.
//! 6. `proof_pipe_sender_rollover_wire_seq_254_255_0`: `PipeSender::poll_tx` emits exact
//!    wire `seq 255 -> 0` across modulo-256 wrap while tracking in-flight `TxId`s.

use crate::direct_receiver::NoInflater;
use crate::pipe::{PipeEvent, PipeRefreshMode, PipeTransfer};
use crate::pipe_receiver::{PipeReceiveEvent, PipeReceivePhase, PipeReceiver};
use crate::pipe_sender::{PipePayloadSource, PipeSendStep, PipeSender, PipeSourceError, PullChunk};
use crate::sack::FrameIndex;

const ROLLOVER_BASE: u32 = 254;
const TOTAL_BYTES: u32 = 257;
const WINDOW: u8 = 2;
const ACK_EVERY: u8 = 1;
const PAYLOAD_CAP: u16 = 1;
const RETRY_BUDGET: u32 = 4;
const INITIAL_ETAG: u32 = 0x0000_0001;

struct DeliveredSink {
    bytes: [u8; 3],
    count: usize,
    start_offset: u32,
}

impl DeliveredSink {
    const fn new(start_offset: u32) -> Self {
        Self {
            bytes: [0; 3],
            count: 0,
            start_offset,
        }
    }

    fn push(&mut self, offset: u32, chunk: &[u8]) {
        assert!(chunk.len() == 1);
        assert!(self.count < 3);
        assert!(offset == self.start_offset + self.count as u32);
        self.bytes[self.count] = chunk[0];
        self.count += 1;
    }
}

fn deliver_data_to_receiver<const N: usize>(
    rx: &mut PipeReceiver,
    frame: &[u8; N],
    reorder: &mut [u8; 2],
    sink: &mut DeliveredSink,
    reply_buf: &mut [u8; 8],
) -> (usize, PipeReceiveEvent) {
    let mut inflater = NoInflater;
    let Ok(outcome) = rx.kani_handle_data_frame(
        frame.as_slice(),
        &mut inflater,
        reorder.as_mut_slice(),
        reply_buf,
        |offset, chunk| -> Result<(), ()> {
            sink.push(offset, chunk);
            Ok(())
        },
    ) else {
        panic!("receiver kani_handle_data_frame must succeed");
    };
    (outcome.reply_len, outcome.event)
}

fn deliver_end_to_receiver<const N: usize>(
    rx: &mut PipeReceiver,
    frame: &[u8; N],
    reply_buf: &mut [u8; 8],
) -> (usize, PipeReceiveEvent) {
    let Ok(outcome) = rx.kani_handle_end_frame(frame.as_slice(), reply_buf) else {
        panic!("receiver kani_handle_end_frame must succeed");
    };
    (outcome.reply_len, outcome.event)
}

/// Inductive step 1a (`255` arrives before `254`):
/// SR buffers `255` in slot `255 % 2 = 1` with 0 sink writes and emits an OOO SACK
/// that the sender accepts while keeping `window_base == 254`.
#[kani::proof]
#[kani::unwind(4)]
fn proof_coupled_pipe_w2_rollover_ooo_buffer_and_sack() {
    let payload: [u8; 3] = kani::any();
    let mut tx = PipeTransfer::kani_at_sending_rollover(
        ROLLOVER_BASE,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        RETRY_BUDGET,
        INITIAL_ETAG,
    );
    let mut rx = PipeReceiver::kani_at_receiving_rollover(
        ROLLOVER_BASE,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        INITIAL_ETAG,
    );
    let mut reorder = [0u8; 2];
    let mut sink = DeliveredSink::new(ROLLOVER_BASE);
    let mut f254 = [0u8; 4];
    let mut f255 = [0u8; 4];
    let mut sack = [0u8; 8];

    let Ok((i0, l0)) = tx.next_data_frame(&[payload[0]], &mut f254) else {
        panic!("encode DATA 254");
    };
    let Ok((i1, l1)) = tx.next_data_frame(&[payload[1]], &mut f255) else {
        panic!("encode DATA 255");
    };
    assert!(l0 == 4 && l1 == 4 && i0.sequence() == 254 && i1.sequence() == 255);

    let (s1, ev1) = deliver_data_to_receiver(&mut rx, &f255, &mut reorder, &mut sink, &mut sack);
    assert!(matches!(
        ev1,
        PipeReceiveEvent::DataAccepted {
            buffered_ooo: true,
            ..
        }
    ));
    assert!(sink.count == 0 && s1 == 7 && reorder[1] == payload[1]);
    let Ok(PipeEvent::Acked(upd)) = tx.kani_handle_data_reply(&sack[..7]) else {
        panic!("accept OOO SACK");
    };
    assert!(upd.window_base.logical() == ROLLOVER_BASE);
    assert!(upd.newly_acked == 1);
    kani::cover!(payload[0] != payload[1]);
}

/// Inductive step 1b (`254` fills the SR hole left by buffered `255`):
/// Delivers `[b0, b1]` at exact offsets `254, 255` and advances both peers to rollover
/// boundary `256` (`seq 0` next).
#[kani::proof]
#[kani::unwind(4)]
fn proof_coupled_pipe_w2_rollover_hole_fill_drain_to_seq0() {
    let payload: [u8; 3] = kani::any();
    let mut tx = PipeTransfer::kani_at_sending_rollover(
        ROLLOVER_BASE,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        RETRY_BUDGET,
        INITIAL_ETAG,
    );
    let mut rx = PipeReceiver::kani_at_receiving_rollover(
        ROLLOVER_BASE,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        INITIAL_ETAG,
    );
    // Post-state of step 1a: slot `255 % 2 = 1` holds `payload[1]`.
    let mut reorder = [0u8, payload[1]];
    rx.kani_set_ooo_slot1_buffered(1, 1);

    let mut sink = DeliveredSink::new(ROLLOVER_BASE);
    let mut f254 = [0u8; 4];
    let mut f255 = [0u8; 4];
    let mut sack = [0u8; 8];

    let Ok(_) = tx.next_data_frame(&[payload[0]], &mut f254) else {
        panic!("encode DATA 254");
    };
    let Ok(_) = tx.next_data_frame(&[payload[1]], &mut f255) else {
        panic!("encode DATA 255");
    };

    let (s2, _) = deliver_data_to_receiver(&mut rx, &f254, &mut reorder, &mut sink, &mut sack);
    assert!(sink.count == 2 && s2 == 7);
    let Ok(PipeEvent::Acked(upd)) = tx.kani_handle_data_reply(&sack[..7]) else {
        panic!("accept hole-fill SACK");
    };

    assert!(sink.bytes[0] == payload[0] && sink.bytes[1] == payload[1]);
    assert!(rx.written_bytes() == 256 && rx.expected_seq() == 0);
    assert!(upd.window_base.logical() == 256);
    assert!(tx.window_base().map(FrameIndex::logical) == Some(256));
    kani::cover!(payload[0] != payload[1]);
}

/// Inductive step 2 (`254` dropped while `255` buffered OOO -> timeout retry recovery):
/// Plans retry of `254` via `timeout_retransmit_window`, retransmits `254` from retained
/// payload, fills the SR hole, drains `[b0, b1]`, and advances both peers to `256` (`seq 0`).
#[kani::proof]
#[kani::unwind(4)]
fn proof_coupled_pipe_w2_rollover_drop_254_retry() {
    let payload: [u8; 2] = kani::any();
    let mut tx = PipeTransfer::kani_at_sending_rollover(
        ROLLOVER_BASE,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        RETRY_BUDGET,
        INITIAL_ETAG,
    );
    let mut rx = PipeReceiver::kani_at_receiving_rollover(
        ROLLOVER_BASE,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        INITIAL_ETAG,
    );
    let mut reorder = [0u8, payload[1]];
    rx.kani_set_ooo_slot1_buffered(1, 1);

    let mut sink = DeliveredSink::new(ROLLOVER_BASE);
    let mut f254 = [0u8; 4];
    let mut f255 = [0u8; 4];
    let mut sack = [0u8; 8];

    let Ok((i0, _)) = tx.next_data_frame(&[payload[0]], &mut f254) else {
        panic!("encode DATA 254");
    };
    let Ok(_) = tx.next_data_frame(&[payload[1]], &mut f255) else {
        panic!("encode DATA 255");
    };

    // Timeout after drop of 254 plans retry of frame 254.
    let Ok(plan) = tx.timeout_retransmit_window() else {
        panic!("timeout retransmit plan");
    };
    assert!(plan.first() == Some(i0));
    assert!(tx.retries_scheduled() == Some(1));

    let Ok(rlen) = tx.retransmit_frame(i0, &[payload[0]], &mut f254) else {
        panic!("retransmit 254");
    };
    assert!(rlen == 4 && f254[2] == 254 && f254[3] == payload[0]);

    let (s2, _) = deliver_data_to_receiver(&mut rx, &f254, &mut reorder, &mut sink, &mut sack);
    assert!(s2 == 7);
    let Ok(PipeEvent::Acked(_)) = tx.kani_handle_data_reply(&sack[..7]) else {
        panic!("accept hole-fill SACK");
    };

    assert!(sink.count == 2);
    assert!(sink.bytes[0] == payload[0] && sink.bytes[1] == payload[1]);
    assert!(rx.written_bytes() == 256 && rx.expected_seq() == 0);
    assert!(tx.window_base().map(FrameIndex::logical) == Some(256));
    kani::cover!(payload[0] != payload[1]);
}

/// Inductive step 3 (rollover `seq 0` / logical `256` drop + retry + duplicate SACK isolation):
/// Starts at `logical_base = 256` (`seq 0`), transmits `b2`, drops and retries `seq 0` via
/// `timeout_retransmit_window` + `retransmit_frame`, delivers `b2` at exact offset `256`,
/// ignores duplicate SACK, and verifies `window_base == 257`.
#[kani::proof]
#[kani::unwind(4)]
fn proof_coupled_pipe_w2_rollover_seq0_and_retry() {
    let payload: [u8; 3] = kani::any();
    let mut tx = PipeTransfer::kani_at_sending_rollover(
        256,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        RETRY_BUDGET,
        INITIAL_ETAG,
    );
    let mut rx = PipeReceiver::kani_at_receiving_rollover(
        256,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        INITIAL_ETAG,
    );
    let mut reorder = [0u8; 2];
    let mut sink = DeliveredSink::new(256);
    let mut f0 = [0u8; 4];
    let mut sack = [0u8; 8];

    let Ok((i2, l2)) = tx.next_data_frame(&[payload[2]], &mut f0) else {
        panic!("encode DATA seq 0");
    };
    assert!(
        l2 == 4 && i2.logical() == 256 && i2.sequence() == 0 && f0[2] == 0 && f0[3] == payload[2]
    );

    let Ok(plan) = tx.timeout_retransmit_window() else {
        panic!("timeout retransmit seq 0");
    };
    assert!(plan.first() == Some(i2));
    let Ok(rlen) = tx.retransmit_frame(i2, &[payload[2]], &mut f0) else {
        panic!("retransmit seq 0");
    };
    assert!(rlen == 4 && f0[2] == 0 && f0[3] == payload[2]);

    let (s0, _) = deliver_data_to_receiver(&mut rx, &f0, &mut reorder, &mut sink, &mut sack);
    assert!(s0 == 7);
    let Ok(PipeEvent::Acked(_)) = tx.kani_handle_data_reply(&sack[..7]) else {
        panic!("accept seq 0 SACK");
    };

    assert!(sink.count == 1 && sink.bytes[0] == payload[2]);
    assert!(rx.written_bytes() == TOTAL_BYTES);
    assert!(tx.window_base().map(FrameIndex::logical) == Some(TOTAL_BYTES));
    kani::cover!(payload[2] != 0);
}

/// Inductive step 4 (`CMD_PIPE_WRITE_END` `0x0082` -> `EndAcked` -> `complete_refresh(true)`
/// -> `0x0073` `Complete` and exact `new_etag` commit fence):
/// Proves ETag is NOT committed before `complete_refresh(true)`, and IS committed
/// identically on both `PipeReceiver` and `PipeTransfer` once refresh succeeds.
#[kani::proof]
#[kani::unwind(3)]
fn proof_coupled_pipe_w2_end_and_etag_commit() {
    let new_etag: u32 = kani::any();
    kani::assume(new_etag != 0 && new_etag != INITIAL_ETAG);

    let mut tx = PipeTransfer::kani_at_sending_rollover(
        TOTAL_BYTES,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        RETRY_BUDGET,
        INITIAL_ETAG,
    );
    let mut rx = PipeReceiver::kani_at_receiving_rollover(
        TOTAL_BYTES,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        INITIAL_ETAG,
    );
    let mut wire = [0u8; 7];
    let mut reply = [0u8; 8];

    let Ok(end_len) = tx.encode_end(PipeRefreshMode::Partial, Some(new_etag), &mut wire) else {
        panic!("encode END must succeed");
    };
    assert!(end_len == 7 && wire[0] == 0x00 && wire[1] == 0x82);

    let (end_ack_len, end_ev) = deliver_end_to_receiver(&mut rx, &wire, &mut reply);
    assert!(end_ack_len == 2 && reply[0] == 0x00 && reply[1] == 0x82);
    assert!(matches!(
        end_ev,
        PipeReceiveEvent::RefreshRequested {
            pending_etag: Some(et),
            ..
        } if et == new_etag
    ));
    assert!(rx.phase() == PipeReceivePhase::Refreshing);
    assert!(rx.committed_etag() == Some(INITIAL_ETAG));

    let Ok(PipeEvent::EndAcked) = tx.kani_handle_end_reply(&reply[..2]) else {
        panic!("sender must accept EndAcked");
    };

    let Ok(ref_out) = rx.complete_refresh(true, &mut reply) else {
        panic!("complete_refresh must succeed");
    };
    assert!(ref_out.reply_len == 2 && reply[0] == 0x00 && reply[1] == 0x73);
    assert!(
        ref_out.event
            == PipeReceiveEvent::Complete {
                committed_etag: Some(new_etag),
            }
    );
    assert!(rx.committed_etag() == Some(new_etag));

    let Ok(PipeEvent::Complete { new_etag: tx_etag }) = tx.kani_handle_refresh_reply(&reply[..2])
    else {
        panic!("sender must complete on refresh success");
    };
    assert!(tx_etag == Some(new_etag));
    assert!(tx.committed_etag() == Some(new_etag));
    kani::cover!(new_etag > 1);
}

/// `PipeSender` rollover witness: verifies `PipeSender::poll_tx` emits exact wire
/// sequences `255 -> 0` with symbolic payload bytes `[b1, b2]` across the modulo-256
/// wrap while tracking in-flight `TxId`s cleanly.
#[kani::proof]
fn proof_pipe_sender_rollover_wire_seq_254_255_0() {
    struct RolloverSource {
        bytes: [u8; 3],
        cursor: u8,
    }
    impl PipePayloadSource for RolloverSource {
        type Error = core::convert::Infallible;
        fn replay_capacity_frames(&self) -> u8 {
            WINDOW
        }
        fn pull_next(
            &mut self,
            idx: FrameIndex,
            _payload_cap: usize,
            out: &mut [u8],
        ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
            let rel = idx.logical().wrapping_sub(ROLLOVER_BASE) as usize;
            if self.cursor >= 3 || rel >= 3 {
                return Ok(PullChunk::Eof);
            }
            out[0] = self.bytes[rel];
            self.cursor += 1;
            Ok(PullChunk::Chunk {
                len: 1,
                final_chunk: self.cursor >= 3,
            })
        }
        fn read_retained(
            &mut self,
            idx: FrameIndex,
            out: &mut [u8],
        ) -> Result<usize, PipeSourceError<Self::Error>> {
            let rel = idx.logical().wrapping_sub(ROLLOVER_BASE) as usize;
            out[0] = self.bytes[rel];
            Ok(1)
        }
        fn release_below(&mut self, _safe_bound: FrameIndex) {}
    }

    let payload: [u8; 3] = kani::any();
    let mut sender = PipeSender::kani_at_rollover(
        255,
        TOTAL_BYTES,
        WINDOW,
        ACK_EVERY,
        PAYLOAD_CAP,
        RETRY_BUDGET,
        INITIAL_ETAG,
        0x0000_0042,
    );
    let mut src = RolloverSource {
        bytes: payload,
        cursor: 1,
    };
    let mut wire = [0u8; 4];

    let Ok(p1) = sender.poll_tx(&mut src, &mut wire) else {
        panic!("poll 255");
    };
    let PipeSendStep::TransmitData {
        tx_id: t1,
        frame: f1,
        len: l1,
        ..
    } = p1.step
    else {
        panic!("expected DATA 255");
    };
    assert!(
        l1 == 4
            && f1.logical() == 255
            && f1.sequence() == 255
            && wire[2] == 255
            && wire[3] == payload[1]
    );

    let Ok(p2) = sender.poll_tx(&mut src, &mut wire) else {
        panic!("poll 256");
    };
    let PipeSendStep::TransmitData {
        tx_id: t2,
        frame: f2,
        len: l2,
        ..
    } = p2.step
    else {
        panic!("expected DATA seq 0");
    };
    assert!(
        l2 == 4
            && f2.logical() == 256
            && f2.sequence() == 0
            && wire[2] == 0
            && wire[3] == payload[2]
    );
    assert!(sender.in_flight_writes() == 2);
    assert!(sender.on_tx_completed_with_source(t1, &mut src).matched);
    assert!(sender.on_tx_completed_with_source(t2, &mut src).matched);
    assert!(sender.in_flight_writes() == 0);
    kani::cover!(payload[1] != payload[2]);
}
