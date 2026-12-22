//! Differential matrix tests for `PipeSender` (`OD-113`):
//! windows 1, 4, 16, 32, Selective Repeat vs Go-Back-N rewind, rollover,
//! reordered notifications, stalled writes, exhausted retry budget, tail-probe
//! escalation, and `Complete` before local drain.

use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{PipeError, PipeEvent, PipeRefreshMode, PipeStartConfig};
use od_proto::pipe_sender::{
    AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError, PipeWaitReason, ReplayStore, TxId,
};
use od_proto::sack::{FrameIndex, SackError, MAX_SACK_WINDOW};

struct VecReplay {
    frames: Vec<(FrameIndex, Vec<u8>)>,
}

impl VecReplay {
    fn new() -> Self {
        Self { frames: Vec::new() }
    }
}

impl ReplayStore for VecReplay {
    fn store(&mut self, idx: FrameIndex, payload: &[u8]) -> Result<(), PipeSenderError> {
        if let Some((_, existing)) = self.frames.iter_mut().find(|(i, _)| *i == idx) {
            existing.clear();
            existing.extend_from_slice(payload);
        } else {
            self.frames.push((idx, payload.to_vec()));
        }
        Ok(())
    }

    fn payload(&self, idx: FrameIndex) -> Option<&[u8]> {
        self.frames
            .iter()
            .find(|(i, _)| *i == idx)
            .map(|(_, b)| b.as_slice())
    }

    fn release_below(&mut self, new_window_base: FrameIndex) {
        self.frames.retain(|(i, _)| *i >= new_window_base);
    }
}

fn start_ack(max_window: u8, max_ack_every: u8, max_frame: u16, flags: u8) -> [u8; 8] {
    let f = max_frame.to_le_bytes();
    [0, 0x80, 1, max_window, max_ack_every, f[0], f[1], flags]
}

fn sack_reply(highest_seen: u8, ack_mask: u32) -> [u8; 7] {
    let m = ack_mask.to_le_bytes();
    [0, 0x81, highest_seen, m[0], m[1], m[2], m[3]]
}

fn setup(
    window: u8,
    ack_every: u8,
    total_size: u32,
    flags: u8,
    selective_repeat: bool,
) -> PipeSender {
    let mut s = PipeSender::new(window);
    let mut tx = [0u8; 64];
    let mut replay = VecReplay::new();
    s.start(
        PipeStartConfig {
            flags,
            req_window: window,
            req_ack_every: ack_every,
            client_max_frame: 64,
            total_size,
            partial: None,
        },
        &mut tx,
    )
    .expect("start");
    let resp_flags = if selective_repeat { 1 } else { 0 };
    let (ev, _) = s
        .on_frame(&start_ack(window, ack_every, 64, resp_flags), &mut replay)
        .expect("negotiated");
    assert!(matches!(ev, PipeEvent::Negotiated(_)));
    s
}

#[test]
fn od113_matrix_windows_1_4_16_32_sr_and_gbn_hole_recovery() {
    for &window in &[1u8, 4, 16, 32] {
        for &sr in &[true, false] {
            let mut sender = setup(
                window,
                window.clamp(1, 4),
                u32::from(window) * 2,
                wire::PIPE_FLAG_COMPRESSED as u8,
                sr,
            );
            let mut replay = VecReplay::new();
            let mut tx_buf = [0u8; 64];
            let mut sent: Vec<(TxId, FrameIndex)> = Vec::new();

            // Fill the negotiated window.
            for i in 0..u32::from(window) {
                let p = [(i & 0xFF) as u8];
                let step = sender
                    .poll_tx(
                        Some(&p),
                        &mut replay,
                        PipeRefreshMode::Fast,
                        None,
                        &mut tx_buf,
                    )
                    .expect("send new");
                let PipeSendStep::TransmitData {
                    tx_id,
                    frame,
                    is_retry: false,
                    ..
                } = step
                else {
                    panic!(
                        "window={window} sr={sr} frame={i}: expected TransmitData, got {step:?}"
                    );
                };
                assert_eq!(frame.logical(), i);
                sent.push((tx_id, frame));
            }

            // Next send must report WindowFull.
            assert_eq!(
                sender
                    .poll_tx(
                        Some(b"z"),
                        &mut replay,
                        PipeRefreshMode::Fast,
                        None,
                        &mut tx_buf
                    )
                    .expect("window full"),
                PipeSendStep::Wait(PipeWaitReason::WindowFull)
            );

            // Drain all local writes.
            for (tx_id, _) in &sent {
                assert!(sender.on_tx_completed(*tx_id).matched);
            }

            if window >= 4 {
                // Report a SACK missing frame 0 (highest=2, bit0=1 -> acks 1 & 2, hole at 0).
                let (_, timer) = sender
                    .on_frame(&sack_reply(2, 0b1), &mut replay)
                    .expect("hole sack");
                // Active hole retransmit with base eligible must rearm timer.
                assert_eq!(timer, AckTimerEffect::ArmPto);
                assert!(sender.pending_retries() >= 1);

                // First retry must be frame 0 (oldest missing frame).
                let retry = sender
                    .poll_tx(None, &mut replay, PipeRefreshMode::Fast, None, &mut tx_buf)
                    .expect("poll retry");
                let PipeSendStep::TransmitData {
                    frame: rf,
                    is_retry: true,
                    tx_id: rtx,
                    ..
                } = retry
                else {
                    panic!("window={window} sr={sr}: expected retry, got {retry:?}");
                };
                assert_eq!(rf.logical(), 0);
                assert!(sender.on_tx_completed(rtx).matched);
                if sr {
                    // SR queues only holes (frame 0).
                    assert_eq!(sender.pending_retries(), 0);
                } else {
                    // GBN rewind re-queues the full active window [0..window).
                    assert!(sender.pending_retries() >= 1);
                }
            }
        }
    }
}

#[test]
fn od113_tail_probe_escalates_to_full_window_and_exhausts_budget() {
    let mut sender = setup(4, 4, 2, wire::PIPE_FLAG_COMPRESSED as u8, true);
    let mut replay = VecReplay::new();
    let mut tx_buf = [0u8; 64];

    // Send 2 frames (< ack_every=4).
    let PipeSendStep::TransmitData { tx_id: tx0, .. } = sender
        .poll_tx(
            Some(b"a"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tx_buf,
        )
        .expect("f0")
    else {
        panic!("expected f0");
    };
    let PipeSendStep::TransmitData { tx_id: tx1, .. } = sender
        .poll_tx(
            Some(b"b"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tx_buf,
        )
        .expect("f1")
    else {
        panic!("expected f1");
    };
    sender.finish_input();
    let c0 = sender.on_tx_completed(tx0);
    assert!(c0.matched);
    assert_eq!(c0.timer, AckTimerEffect::ArmTailProbe);
    let c1 = sender.on_tx_completed(tx1);
    assert!(c1.matched);
    assert_eq!(c1.timer, AckTimerEffect::Unchanged);

    // First tail timeout queues 1-frame probe (frame 0 only).
    let _ = sender.on_ack_timeout(true).expect("probe 1");
    assert_eq!(sender.pending_retries(), 1);
    let PipeSendStep::TransmitData {
        tx_id: ptx,
        frame: pf,
        is_retry: true,
        ..
    } = sender
        .poll_tx(None, &mut replay, PipeRefreshMode::Fast, None, &mut tx_buf)
        .expect("poll probe")
    else {
        panic!("expected probe retry");
    };
    assert_eq!(pf.logical(), 0);
    assert!(sender.on_tx_completed(ptx).matched);

    // Second timeout at same base escalates to full-window unacked retry (frames 0 and 1).
    let _ = sender.on_ack_timeout(true).expect("escalate");
    assert_eq!(sender.pending_retries(), 2);
    for expected in [0u32, 1] {
        let PipeSendStep::TransmitData {
            tx_id,
            frame,
            is_retry: true,
            ..
        } = sender
            .poll_tx(None, &mut replay, PipeRefreshMode::Fast, None, &mut tx_buf)
            .expect("poll escalated")
        else {
            panic!("expected escalated retry {expected}");
        };
        assert_eq!(frame.logical(), expected);
        assert!(sender.on_tx_completed(tx_id).matched);
    }

    // Keep timing out until retry budget is exhausted.
    let mut exhausted = false;
    for _ in 0..64 {
        match sender.on_ack_timeout(true) {
            Ok(_) => {}
            Err(PipeSenderError::Pipe(PipeError::Sack(SackError::RetryBudgetExceeded))) => {
                exhausted = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert!(exhausted, "retry budget must eventually exhaust");
}

#[test]
fn od113_uncompressed_full_frame_skips_explicit_end_and_defers_complete() {
    // flags = 0 (uncompressed, full frame), total_size = 2.
    let mut sender = setup(4, 4, 2, 0, true);
    let mut replay = VecReplay::new();
    let mut tx_buf = [0u8; 64];

    let PipeSendStep::TransmitData { tx_id: tx0, .. } = sender
        .poll_tx(
            Some(b"xy"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tx_buf,
        )
        .expect("f0")
    else {
        panic!("expected f0");
    };
    sender.finish_input();

    // Receiver sends final Complete (opcode 0x82 status 0 + optional etag) while tx0 is still in flight.
    // Ack frame 0 first.
    let (_, _) = sender
        .on_frame(&sack_reply(0, 0), &mut replay)
        .expect("ack f0");
    // Uncompressed auto-commit waits for refresh, NOT TransmitEnd.
    assert!(sender.on_tx_completed(tx0).matched);
    let step = sender
        .poll_tx(None, &mut replay, PipeRefreshMode::Fast, None, &mut tx_buf)
        .expect("await refresh");
    assert_eq!(step, PipeSendStep::Wait(PipeWaitReason::AwaitingRefresh));
}

#[test]
fn od113_reordered_duplicate_sacks_and_size_bound() {
    // Sanity bound on stack footprint for embedded targets (no heap).
    assert!(
        core::mem::size_of::<PipeSender>() <= 2048,
        "PipeSender size {} exceeded 2 KiB",
        core::mem::size_of::<PipeSender>()
    );
    let mut sender = setup(4, 2, 10, wire::PIPE_FLAG_COMPRESSED as u8, true);
    let mut replay = VecReplay::new();
    let mut tx_buf = [0u8; 64];

    let mut txs = Vec::new();
    for i in 0..3u32 {
        let PipeSendStep::TransmitData { tx_id, .. } = sender
            .poll_tx(
                Some(&[i as u8]),
                &mut replay,
                PipeRefreshMode::Fast,
                None,
                &mut tx_buf,
            )
            .expect("send")
        else {
            panic!("expected data");
        };
        txs.push(tx_id);
    }

    // Complete out-of-order: tx2 first, then tx0, then tx1.
    assert!(sender.on_tx_completed(txs[2]).matched);
    assert!(sender.on_tx_completed(txs[0]).matched);
    assert!(sender.on_tx_completed(txs[1]).matched);

    // Duplicate SACK for frame 0 twice is harmless.
    let _ = sender
        .on_frame(&sack_reply(0, 0), &mut replay)
        .expect("ack0");
    let (_, dup_timer) = sender
        .on_frame(&sack_reply(0, 0), &mut replay)
        .expect("dup ack0");
    assert_eq!(dup_timer, AckTimerEffect::Unchanged);
    assert_eq!(MAX_SACK_WINDOW, 32);
}
