//! Matrix & edge-case tests for `PipeSender` (`OD-113`):
//! windows 1, 4, 16, 32, Selective Repeat vs Go-Back-N rewind, overlapping SACK
//! plans with partial dispatch (`[1, 0]` FIFO order), rollover past 256 with holes,
//! delayed write completion across slot reuse, SACK retiring queued retries,
//! `ReplayFull` / `ReplayUnavailable` preflight, credit gating, tail-probe escalation,
//! budget exhaustion, and RAM footprint bounds.

use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{PipeError, PipeEvent, PipeRefreshMode, PipeStartConfig};
use od_proto::pipe_sender::{
    AckTimerEffect, PipePayloadSource, PipeSendStep, PipeSender, PipeSenderError, PipeSourceError,
    PipeWaitReason, PullChunk, SlicePayloadSource, TxId,
};
use od_proto::sack::{FrameIndex, SackError, MAX_SACK_WINDOW};

fn start_ack(max_window: u8, max_ack_every: u8, max_frame: u16, flags: u8) -> [u8; 8] {
    let f = max_frame.to_le_bytes();
    [0, 0x80, 1, max_window, max_ack_every, f[0], f[1], flags]
}

fn sack_reply(highest_seen: u8, ack_mask: u32) -> [u8; 7] {
    let m = ack_mask.to_le_bytes();
    [0, 0x81, highest_seen, m[0], m[1], m[2], m[3]]
}

#[allow(clippy::too_many_arguments)]
fn setup_with_source<S: PipePayloadSource>(
    window: u8,
    ack_every: u8,
    total_size: u32,
    flags: u8,
    selective_repeat: bool,
    max_credits: u8,
    payload_cap: u16,
    src: &mut S,
) -> PipeSender
where
    S::Error: core::fmt::Debug,
{
    let max_frame = 3 + payload_cap;
    let mut s = PipeSender::new(max_credits);
    s.set_end_params(PipeRefreshMode::Fast, None);
    let mut tx = [0u8; 64];
    s.start_with_replay_cap::<S::Error>(
        PipeStartConfig {
            flags,
            req_window: window,
            req_ack_every: ack_every,
            client_max_frame: max_frame,
            total_size,
            partial: None,
        },
        src.replay_capacity_frames(),
        &mut tx,
    )
    .expect("start");
    let resp_flags = if selective_repeat { 1 } else { 0 };
    let (ev, _) = s
        .on_frame(&start_ack(window, ack_every, max_frame, resp_flags), src)
        .expect("negotiated");
    assert!(matches!(ev, PipeEvent::Negotiated(_)));
    s
}

#[test]
fn od113_matrix_windows_1_4_16_32_sr_and_gbn_hole_recovery() {
    let raw: Vec<u8> = (0..128u8).collect();
    for &window in &[1u8, 4, 16, 32] {
        for &sr in &[true, false] {
            let total = (u32::from(window) * 2) as usize;
            let mut src = SlicePayloadSource::new(&raw[..total]);
            let mut sender = setup_with_source(
                window,
                window.clamp(1, 4),
                total as u32,
                wire::PIPE_FLAG_COMPRESSED as u8,
                sr,
                window,
                1, // 1 byte per packet so each packet == 1 logical index
                &mut src,
            );
            let mut tx_buf = [0u8; 64];
            let mut sent: Vec<(TxId, FrameIndex)> = Vec::new();

            for i in 0..u32::from(window) {
                let p = sender.poll_tx(&mut src, &mut tx_buf).expect("send new");
                let PipeSendStep::TransmitData {
                    tx_id,
                    frame,
                    is_retry: false,
                    ..
                } = p.step
                else {
                    panic!("window={window} sr={sr} frame={i}: expected TransmitData, got {p:?}");
                };
                assert_eq!(frame.logical(), i);
                sent.push((tx_id, frame));
            }

            assert_eq!(
                sender
                    .poll_tx(&mut src, &mut tx_buf)
                    .expect("window full")
                    .step,
                PipeSendStep::Wait(PipeWaitReason::WindowFull)
            );

            for (tx_id, _) in &sent {
                assert!(sender.on_tx_completed(*tx_id).matched);
            }

            if window >= 4 {
                let (_, timer) = sender
                    .on_frame(&sack_reply(2, 0b1), &mut src)
                    .expect("hole sack");
                assert_eq!(timer, AckTimerEffect::ArmPto);
                assert!(sender.pending_retries() >= 1);

                let retry = sender.poll_tx(&mut src, &mut tx_buf).expect("poll retry");
                let PipeSendStep::TransmitData {
                    frame: rf,
                    is_retry: true,
                    tx_id: rtx,
                    ..
                } = retry.step
                else {
                    panic!("window={window} sr={sr}: expected retry, got {retry:?}");
                };
                assert_eq!(rf.logical(), 0);
                // Submitting retry for base frame 0 cancels ACK timer until rtx completes!
                assert_eq!(retry.timer, AckTimerEffect::Cancel);
                assert!(sender.on_tx_completed(rtx).matched);
                if sr {
                    assert_eq!(sender.pending_retries(), 0);
                } else {
                    assert!(sender.pending_retries() >= 1);
                }
            }
        }
    }
}

#[test]
fn od113_overlapping_sack_plans_with_partial_dispatch_preserve_fifo_order_without_starvation() {
    let raw = [0u8, 1, 2, 3, 4, 5, 6, 7];
    let mut src = SlicePayloadSource::new(&raw);
    let mut sender = setup_with_source(
        8,
        4,
        8,
        wire::PIPE_FLAG_COMPRESSED as u8,
        true,
        8,
        1,
        &mut src,
    );
    let mut tx_buf = [0u8; 64];

    // Send frames 0..=5 and complete their local writes.
    for _ in 0..6 {
        let PipeSendStep::TransmitData { tx_id, .. } =
            sender.poll_tx(&mut src, &mut tx_buf).expect("send").step
        else {
            panic!("send");
        };
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    // Frame 2 arrives first -> SACK reports holes [0, 1].
    let _ = sender
        .on_frame(&sack_reply(2, 0), &mut src)
        .expect("sack 2");
    assert_eq!(sender.pending_retries(), 2);
    let budget_after_first_hole = sender.retry_budget_charged();
    assert_eq!(budget_after_first_hole, 2);

    // Partial dispatch: 1 write credit sends retry 0; [1] stays in queue.
    let PipeSendStep::TransmitData {
        tx_id: rtx0,
        frame: rf0,
        is_retry: true,
        ..
    } = sender.poll_tx(&mut src, &mut tx_buf).expect("retry 0").step
    else {
        panic!("retry 0");
    };
    assert_eq!(rf0.logical(), 0);
    assert!(sender.on_tx_completed(rtx0).matched);
    assert_eq!(sender.pending_retries(), 1);

    // Spacing ACKs (3, 4, 5) arrive before retry 0 reaches receiver -> after PIPE_RETX_ACK_SPACING,
    // SACK re-schedules [0, 1]! Because [1] is ALREADY in RetryQueue, FIFO order must be [1, 0]
    // so frame 1 is NOT starved behind a second resend of frame 0!
    let _ = sender
        .on_frame(&sack_reply(3, 0b1), &mut src)
        .expect("sack 3");
    let _ = sender
        .on_frame(&sack_reply(4, 0b11), &mut src)
        .expect("sack 4");
    let _ = sender
        .on_frame(&sack_reply(5, 0b111), &mut src)
        .expect("sack 5");

    let PipeSendStep::TransmitData {
        frame: next_rf,
        is_retry: true,
        ..
    } = sender
        .poll_tx(&mut src, &mut tx_buf)
        .expect("next retry must be 1")
        .step
    else {
        panic!("expected retry 1");
    };
    assert_eq!(
        next_rf.logical(),
        1,
        "FIFO RetryQueue must dispatch waiting frame 1 before re-queued frame 0"
    );
}

#[test]
fn od113_tail_probe_escalates_to_full_window_and_exhausts_budget() {
    let raw = *b"ab";
    let mut src = SlicePayloadSource::new(&raw);
    let mut sender = setup_with_source(
        4,
        4,
        2,
        wire::PIPE_FLAG_COMPRESSED as u8,
        true,
        4,
        1,
        &mut src,
    );
    let mut tx_buf = [0u8; 64];

    let p0 = sender.poll_tx(&mut src, &mut tx_buf).expect("f0");
    let PipeSendStep::TransmitData { tx_id: tx0, .. } = p0.step else {
        panic!("f0");
    };
    assert_eq!(p0.timer, AckTimerEffect::Unchanged);

    // f1 is the final chunk -> input_finished becomes true, timer stays Unchanged until write completes!
    let p1 = sender.poll_tx(&mut src, &mut tx_buf).expect("f1");
    let PipeSendStep::TransmitData { tx_id: tx1, .. } = p1.step else {
        panic!("f1");
    };
    assert_eq!(p1.timer, AckTimerEffect::Unchanged);

    let c0 = sender.on_tx_completed(tx0);
    assert!(c0.matched);
    assert_eq!(c0.timer, AckTimerEffect::ArmTailProbe);
    let c1 = sender.on_tx_completed(tx1);
    assert!(c1.matched);
    assert_eq!(c1.timer, AckTimerEffect::ClampTailProbe);

    // First tail timeout queues 1-frame probe (frame 0 only) and cancels timer until probe write completes.
    assert_eq!(
        sender
            .on_ack_timeout::<core::convert::Infallible>(true)
            .expect("probe 1"),
        AckTimerEffect::Cancel
    );
    assert_eq!(sender.pending_retries(), 1);

    // Repeated timeout BEFORE probe write completes is suppressed (no double-charge!).
    let charged_before = sender.retry_budget_charged();
    assert_eq!(
        sender
            .on_ack_timeout::<core::convert::Infallible>(true)
            .expect("suppressed while queued"),
        AckTimerEffect::Unchanged
    );
    assert_eq!(sender.retry_budget_charged(), charged_before);

    let PipeSendStep::TransmitData {
        tx_id: ptx,
        frame: pf,
        is_retry: true,
        ..
    } = sender
        .poll_tx(&mut src, &mut tx_buf)
        .expect("poll probe")
        .step
    else {
        panic!("probe");
    };
    assert_eq!(pf.logical(), 0);
    assert_eq!(
        sender.on_tx_completed(ptx).timer,
        AckTimerEffect::ArmTailProbe
    );

    // Second timeout at same base escalates to full-window unacked retry (frames 0 and 1).
    assert_eq!(
        sender
            .on_ack_timeout::<core::convert::Infallible>(true)
            .expect("escalate"),
        AckTimerEffect::Cancel
    );
    assert_eq!(sender.pending_retries(), 2);
    for expected in [0u32, 1] {
        let PipeSendStep::TransmitData {
            tx_id,
            frame,
            is_retry: true,
            ..
        } = sender
            .poll_tx(&mut src, &mut tx_buf)
            .expect("poll escalated")
            .step
        else {
            panic!("expected escalated retry {expected}");
        };
        assert_eq!(frame.logical(), expected);
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    // Keep timing out & transmitting retries until retry budget is exhausted.
    let mut exhausted = false;
    for _ in 0..64 {
        match sender.on_ack_timeout::<core::convert::Infallible>(true) {
            Ok(_) => {
                while let PipeSendStep::TransmitData { tx_id, .. } = sender
                    .poll_tx(&mut src, &mut tx_buf)
                    .expect("drain retry")
                    .step
                {
                    assert!(sender.on_tx_completed(tx_id).matched);
                }
            }
            Err(PipeSenderError::Pipe(PipeError::Sack(SackError::RetryBudgetExceeded))) => {
                exhausted = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert!(exhausted, "retry budget must eventually exhaust");
    assert_eq!(sender.pending_retries(), 0);
}

#[test]
fn od113_uncompressed_full_frame_skips_explicit_end_and_defers_complete() {
    let raw = *b"xy";
    let mut src = SlicePayloadSource::new(&raw);
    let mut sender = setup_with_source(4, 4, 2, 0, true, 4, 2, &mut src);
    let mut tx_buf = [0u8; 64];

    let PipeSendStep::TransmitData { tx_id: tx0, .. } =
        sender.poll_tx(&mut src, &mut tx_buf).expect("f0").step
    else {
        panic!("f0");
    };
    assert!(sender.is_outcome_uncertain());

    // Device sends automatic END ACK + Complete BEFORE tx0 local write finishes!
    let _ = sender.on_frame(&[0, 0x82], &mut src).expect("auto end ack");
    let (cev, ctimer) = sender
        .on_frame(&[0, 0x73], &mut src)
        .expect("refresh complete");
    assert!(matches!(cev, PipeEvent::Complete { new_etag: None }));
    assert_eq!(ctimer, AckTimerEffect::Cancel);

    // Must NOT report Complete until tx0 drains!
    assert_eq!(
        sender
            .poll_tx(&mut src, &mut tx_buf)
            .expect("await drain")
            .step,
        PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain)
    );

    let done = sender.on_tx_completed(tx0);
    assert!(done.matched);
    assert_eq!(done.completed, Some(None));
    assert_eq!(
        sender
            .poll_tx(&mut src, &mut tx_buf)
            .expect("complete")
            .step,
        PipeSendStep::Complete { etag: None }
    );
}

#[test]
fn od113_rollover_past_256_with_hole_and_retransmit() {
    let raw: Vec<u8> = (0..300u32).map(|i| (i & 0xFF) as u8).collect();
    let mut src = SlicePayloadSource::new(&raw);
    let mut sender = setup_with_source(
        32,
        4,
        300,
        wire::PIPE_FLAG_COMPRESSED as u8,
        true,
        32,
        1,
        &mut src,
    );
    let mut tx_buf = [0u8; 64];

    for i in 0..253u32 {
        let PipeSendStep::TransmitData { tx_id, frame, .. } =
            sender.poll_tx(&mut src, &mut tx_buf).expect("advance").step
        else {
            panic!("frame {i}");
        };
        assert_eq!(frame.logical(), i);
        let _ = sender
            .on_frame(&sack_reply((i & 0xFF) as u8, 0), &mut src)
            .expect("ack");
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    let mut txs = Vec::new();
    for i in 253..=257u32 {
        let PipeSendStep::TransmitData { tx_id, frame, .. } = sender
            .poll_tx(&mut src, &mut tx_buf)
            .expect("rollover")
            .step
        else {
            panic!("frame {i}");
        };
        assert_eq!(frame.logical(), i);
        assert_eq!(tx_buf[2], (i & 0xFF) as u8);
        txs.push(tx_id);
    }
    for tx_id in txs {
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    let (ev, timer) = sender
        .on_frame(&sack_reply(1, 0b1011), &mut src)
        .expect("rollover hole sack");
    assert!(matches!(ev, PipeEvent::Acked(_)));
    assert_eq!(timer, AckTimerEffect::ArmPto);
    assert_eq!(sender.pending_retries(), 1);

    let PipeSendStep::TransmitData {
        frame: rf,
        is_retry: true,
        tx_id: rtx,
        ..
    } = sender
        .poll_tx(&mut src, &mut tx_buf)
        .expect("retry 254")
        .step
    else {
        panic!("retry 254");
    };
    assert_eq!(rf.logical(), 254);
    assert_eq!(tx_buf[2], 254u8);
    assert_eq!(tx_buf[3], 254u8);
    assert!(sender.on_tx_completed(rtx).matched);
}

#[test]
fn od113_delayed_write_completion_after_slot_reuse_never_arms_premature_timeout() {
    let raw: Vec<u8> = (0..64u8).collect();
    let mut tx_buf = [0u8; 64];

    // Use a 32-frame source that allows reading ahead while tx0 is held in flight
    // so physical slot 0 % 32 in PipeTransfer is reused at logical frame 32.
    struct UnlimitedSlice<'a>(&'a [u8], usize);
    impl PipePayloadSource for UnlimitedSlice<'_> {
        type Error = core::convert::Infallible;
        fn replay_capacity_frames(&self) -> u8 {
            32
        }
        fn pull_next(
            &mut self,
            _idx: FrameIndex,
            _cap: usize,
            out: &mut [u8],
        ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
            if self.1 >= self.0.len() {
                return Ok(PullChunk::Eof);
            }
            out[0] = self.0[self.1];
            self.1 += 1;
            Ok(PullChunk::Chunk {
                len: 1,
                final_chunk: self.1 == self.0.len(),
            })
        }
        fn read_retained(
            &mut self,
            idx: FrameIndex,
            out: &mut [u8],
        ) -> Result<usize, PipeSourceError<Self::Error>> {
            out[0] = self.0[idx.logical() as usize];
            Ok(1)
        }
    }

    let mut usrc = UnlimitedSlice(&raw, 0);
    let mut sender = setup_with_source(
        32,
        1,
        64,
        wire::PIPE_FLAG_COMPRESSED as u8,
        true,
        32,
        1,
        &mut usrc,
    );

    let PipeSendStep::TransmitData {
        tx_id: stale_tx0,
        frame: f0,
        ..
    } = sender.poll_tx(&mut usrc, &mut tx_buf).expect("f0").step
    else {
        panic!("f0");
    };
    assert_eq!(f0.logical(), 0);
    let _ = sender
        .on_frame(&sack_reply(0, 0), &mut usrc)
        .expect("ack 0");

    for i in 1..32u32 {
        let PipeSendStep::TransmitData { tx_id, .. } = sender
            .poll_tx(&mut usrc, &mut tx_buf)
            .expect("advance")
            .step
        else {
            panic!("f{i}");
        };
        let _ = sender
            .on_frame(&sack_reply(i as u8, 0), &mut usrc)
            .expect("ack");
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    // Frame 32 reuses physical slot 0 % 32; its local write is still in flight!
    let PipeSendStep::TransmitData {
        tx_id: live_tx32,
        frame: f32,
        ..
    } = sender.poll_tx(&mut usrc, &mut tx_buf).expect("f32").step
    else {
        panic!("f32");
    };
    assert_eq!(f32.logical(), 32);

    let stale = sender.on_tx_completed(stale_tx0);
    assert!(stale.matched);
    assert_eq!(stale.timer, AckTimerEffect::Unchanged);
    assert!(!sender.is_base_write_drained());
    assert_eq!(
        sender
            .on_ack_timeout::<core::convert::Infallible>(false)
            .expect("suppressed"),
        AckTimerEffect::Unchanged
    );

    let live = sender.on_tx_completed(live_tx32);
    assert!(live.matched);
    assert_eq!(live.timer, AckTimerEffect::ArmPto);
}

#[test]
fn od113_replay_full_replay_unavailable_and_credit_gating_preserve_sender_invariants() {
    struct FaultySource {
        full: bool,
        data: [u8; 4],
        pos: usize,
    }
    impl PipePayloadSource for FaultySource {
        type Error = core::convert::Infallible;
        fn replay_capacity_frames(&self) -> u8 {
            16
        }
        fn pull_next(
            &mut self,
            _idx: FrameIndex,
            _cap: usize,
            out: &mut [u8],
        ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
            if self.full {
                return Err(PipeSourceError::ReplayFull);
            }
            if self.pos >= self.data.len() {
                return Ok(PullChunk::Eof);
            }
            out[0] = self.data[self.pos];
            self.pos += 1;
            Ok(PullChunk::Chunk {
                len: 1,
                final_chunk: self.pos == self.data.len(),
            })
        }
        fn read_retained(
            &mut self,
            idx: FrameIndex,
            _out: &mut [u8],
        ) -> Result<usize, PipeSourceError<Self::Error>> {
            Err(PipeSourceError::ReplayUnavailable(idx))
        }
    }

    let mut src = FaultySource {
        full: true,
        data: [10, 20, 30, 40],
        pos: 0,
    };
    // max_credits = 2 while window = 16 -> tests credit gating AND ReplayFull/ReplayUnavailable!
    let mut sender = setup_with_source(
        16,
        4,
        4,
        wire::PIPE_FLAG_COMPRESSED as u8,
        true,
        2,
        1,
        &mut src,
    );
    let mut tx_buf = [0u8; 64];

    // 1. ReplayFull preflight leaves window & in_flight_writes untouched.
    assert_eq!(
        sender.poll_tx(&mut src, &mut tx_buf),
        Err(PipeSenderError::ReplayFull)
    );
    assert_eq!(sender.in_flight_writes(), 0);
    assert!(sender.transfer().all_acked());

    // 2. Unblock source -> credit cap (2) stops poll_tx at 2 frames even though window is 16!
    src.full = false;
    let PipeSendStep::TransmitData {
        tx_id: tx0,
        frame: f0,
        ..
    } = sender.poll_tx(&mut src, &mut tx_buf).expect("f0").step
    else {
        panic!("f0");
    };
    assert_eq!(f0.logical(), 0);
    let PipeSendStep::TransmitData { tx_id: tx1, .. } =
        sender.poll_tx(&mut src, &mut tx_buf).expect("f1").step
    else {
        panic!("f1");
    };
    assert_eq!(
        sender
            .poll_tx(&mut src, &mut tx_buf)
            .expect("credits full")
            .step,
        PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull)
    );

    // Free 1 credit, send frame 2, drain all writes, then trigger hole at frame 0 -> ReplayUnavailable!
    assert!(sender.on_tx_completed(tx0).matched);
    let PipeSendStep::TransmitData { tx_id: tx2, .. } =
        sender.poll_tx(&mut src, &mut tx_buf).expect("f2").step
    else {
        panic!("f2");
    };
    assert!(sender.on_tx_completed(tx1).matched);
    assert!(sender.on_tx_completed(tx2).matched);

    let _ = sender
        .on_frame(&sack_reply(2, 0b01), &mut src)
        .expect("hole at 0");
    assert_eq!(sender.pending_retries(), 1);
    assert_eq!(
        sender.poll_tx(&mut src, &mut tx_buf),
        Err(PipeSenderError::ReplayUnavailable(f0))
    );
    // Retry remains queued and no write was reserved!
    assert_eq!(sender.pending_retries(), 1);
    assert_eq!(sender.in_flight_writes(), 0);
}

#[test]
fn od113_sack_retires_queued_retry_and_ram_footprint_under_800_bytes() {
    // Compact NonZeroU32 TxId + [u32; 32] circular RetryQueue + 4-byte eligible_mask
    // keeps PipeSender well under 800 bytes on 64-bit and even smaller on Cortex-M4!
    let sz = core::mem::size_of::<PipeSender>();
    assert!(sz <= 800, "PipeSender size {sz} B exceeded 800 B budget");
    assert_eq!(MAX_SACK_WINDOW, 32);

    let raw = [0u8, 1, 2, 3];
    let mut src = SlicePayloadSource::new(&raw);
    let mut sender = setup_with_source(
        4,
        4,
        4,
        wire::PIPE_FLAG_COMPRESSED as u8,
        true,
        4,
        1,
        &mut src,
    );
    let mut tx_buf = [0u8; 64];

    for _ in 0..3 {
        let PipeSendStep::TransmitData { tx_id, .. } =
            sender.poll_tx(&mut src, &mut tx_buf).expect("send").step
        else {
            panic!("send");
        };
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    let _ = sender
        .on_frame(&sack_reply(2, 0b01), &mut src)
        .expect("hole at 0");
    assert_eq!(sender.pending_retries(), 1);

    let (_, timer) = sender
        .on_frame(&sack_reply(2, 0b11), &mut src)
        .expect("cumulative ack");
    assert_eq!(timer, AckTimerEffect::Cancel);
    assert_eq!(sender.pending_retries(), 0);
}
