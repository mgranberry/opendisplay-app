//! Focused integration tests for the clockless `PipeSender` (`OD-113`).

use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{PipeEvent, PipeRefreshMode, PipeStartConfig};
use od_proto::pipe_sender::{
    AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError, PipeWaitReason, ReplayStore,
};
use od_proto::sack::{FrameIndex, MAX_SACK_WINDOW};

struct VecReplay {
    frames: Vec<(FrameIndex, Vec<u8>)>,
    released_below: Option<FrameIndex>,
}

impl VecReplay {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            released_below: None,
        }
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
            .map(|(_, bytes)| bytes.as_slice())
    }

    fn release_below(&mut self, new_window_base: FrameIndex) {
        self.released_below = Some(new_window_base);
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

fn start_sender(sender: &mut PipeSender, total_size: u32, window: u8, ack_every: u8, flags: u8) {
    let mut tx_buf = [0u8; 64];
    let mut replay = VecReplay::new();
    let _len = sender
        .start(
            PipeStartConfig {
                flags,
                req_window: window,
                req_ack_every: ack_every,
                client_max_frame: 64,
                total_size,
                partial: None,
            },
            &mut tx_buf,
        )
        .expect("sender start");
    let ack = start_ack(window, ack_every, 64, 1);
    let (ev, timer) = sender.on_frame(&ack, &mut replay).expect("negotiated");
    assert!(matches!(ev, PipeEvent::Negotiated(_)));
    assert_eq!(timer, AckTimerEffect::Cancel);
}

#[test]
fn od113_sender_round_trip_with_explicit_end_and_deferred_local_drain() {
    let mut sender = PipeSender::new(4);
    let mut replay = VecReplay::new();
    start_sender(&mut sender, 4, 4, 2, wire::PIPE_FLAG_COMPRESSED as u8);

    let mut tx_buf = [0u8; 64];

    // Send frames 0 and 1.
    let PipeSendStep::TransmitData {
        tx_id: tx0,
        frame: f0,
        is_retry: false,
        ..
    } = sender
        .poll_tx(
            Some(b"ab"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tx_buf,
        )
        .expect("poll frame 0")
    else {
        panic!("expected TransmitData for frame 0");
    };
    assert_eq!(f0.logical(), 0);

    let PipeSendStep::TransmitData {
        tx_id: tx1,
        frame: f1,
        is_retry: false,
        ..
    } = sender
        .poll_tx(
            Some(b"cd"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tx_buf,
        )
        .expect("poll frame 1")
    else {
        panic!("expected TransmitData for frame 1");
    };
    assert_eq!(f1.logical(), 1);
    assert_ne!(tx0, tx1);

    // SACK highest=1, bit0=1 (acks 0 and 1) before local writes complete.
    let (ev, timer) = sender
        .on_frame(&sack_reply(1, 0b1), &mut replay)
        .expect("sack");
    assert!(matches!(ev, PipeEvent::Acked(_)));
    assert_eq!(timer, AckTimerEffect::Cancel);
    assert_eq!(replay.released_below.map(FrameIndex::logical), Some(2));

    // Input finished, but local writes still in flight -> must wait for local drain before END.
    sender.finish_input();
    assert_eq!(
        sender
            .poll_tx(None, &mut replay, PipeRefreshMode::Fast, None, &mut tx_buf)
            .expect("wait drain"),
        PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain)
    );

    // Complete tx0 once; duplicate tx0 completion must be inert.
    assert!(sender.on_tx_completed(tx0).matched);
    assert!(!sender.on_tx_completed(tx0).matched);
    assert_eq!(sender.in_flight_writes(), 1);

    // Complete tx1 -> now explicit END is emitted.
    assert!(sender.on_tx_completed(tx1).matched);
    assert_eq!(sender.in_flight_writes(), 0);

    let end_step = sender
        .poll_tx(
            None,
            &mut replay,
            PipeRefreshMode::Fast,
            Some(0x1234_5678),
            &mut tx_buf,
        )
        .expect("emit END");
    let PipeSendStep::TransmitEnd { tx_id: end_tx, .. } = end_step else {
        panic!("expected TransmitEnd, got {end_step:?}");
    };
    assert!(sender.on_tx_completed(end_tx).matched);
    assert!(!sender.on_tx_completed(end_tx).matched);

    let (end_ev, _) = sender
        .on_frame(&[0, 0x82, 0x00], &mut replay)
        .expect("end ack");
    assert!(matches!(
        end_ev,
        PipeEvent::EndAcked | PipeEvent::Complete { .. }
    ));
}

#[test]
fn od113_timeout_suppressed_while_base_local_write_pending_and_tail_probe_fires_after_drain() {
    let mut sender = PipeSender::new(4);
    let mut replay = VecReplay::new();
    start_sender(&mut sender, 2, 4, 4, wire::PIPE_FLAG_COMPRESSED as u8);

    let mut tx_buf = [0u8; 64];
    let PipeSendStep::TransmitData { tx_id, frame, .. } = sender
        .poll_tx(
            Some(b"hi"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tx_buf,
        )
        .expect("poll frame 0")
    else {
        panic!("expected TransmitData");
    };
    sender.finish_input();

    // While local write for base frame 0 is still pending, timeout MUST be suppressed.
    assert_eq!(
        sender.on_ack_timeout(true).expect("timeout suppressed"),
        AckTimerEffect::Unchanged
    );
    assert_eq!(sender.retries_charged(), 0);
    assert_eq!(sender.pending_retries(), 0);

    // Once local write finishes, short tail triggers ArmTailProbe.
    let done = sender.on_tx_completed(tx_id);
    assert!(done.matched);
    assert_eq!(done.timer, AckTimerEffect::ArmTailProbe);

    // Tail probe timeout queues frame 0 for retry once and assigns a NEW TxId.
    let _ = sender.on_ack_timeout(true).expect("tail probe timeout");
    assert_eq!(sender.retries_charged(), 1);
    assert_eq!(sender.pending_retries(), 1);

    let PipeSendStep::TransmitData {
        tx_id: retry_tx_id,
        frame: retry_frame,
        is_retry: true,
        ..
    } = sender
        .poll_tx(None, &mut replay, PipeRefreshMode::Fast, None, &mut tx_buf)
        .expect("poll retry")
    else {
        panic!("expected retry TransmitData");
    };
    assert_eq!(retry_frame, frame);
    assert_ne!(retry_tx_id, tx_id);
    assert_eq!(sender.pending_retries(), 0);
}

#[test]
fn od113_short_output_buffer_fails_before_consuming_tx_id_or_replay() {
    let mut sender = PipeSender::new(4);
    let mut replay = VecReplay::new();
    start_sender(&mut sender, 4, 4, 2, wire::PIPE_FLAG_COMPRESSED as u8);

    let mut tiny = [0u8; 2];
    let err = sender
        .poll_tx(
            Some(b"abcd"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut tiny,
        )
        .expect_err("tiny buffer must fail");
    assert!(matches!(err, PipeSenderError::Pipe(_)));
    assert_eq!(sender.in_flight_writes(), 0);
    assert!(replay.frames.is_empty());

    // Subsequent poll with adequate buffer still starts cleanly at frame 0.
    let mut ok_buf = [0u8; 64];
    let step = sender
        .poll_tx(
            Some(b"abcd"),
            &mut replay,
            PipeRefreshMode::Fast,
            None,
            &mut ok_buf,
        )
        .expect("adequate buffer succeeds");
    assert!(matches!(
        step,
        PipeSendStep::TransmitData {
            frame,
            is_retry: false,
            ..
        } if frame.logical() == 0
    ));
}

#[test]
fn od113_rollover_past_256_preserves_wire_order_and_ignores_stale_tx_id() {
    let mut sender = PipeSender::new(MAX_SACK_WINDOW as u8);
    let mut replay = VecReplay::new();
    start_sender(&mut sender, 300, 4, 1, wire::PIPE_FLAG_COMPRESSED as u8);

    let mut tx_buf = [0u8; 64];
    let mut prev_tx = None;

    for i in 0u32..270 {
        let payload = [(i & 0xFF) as u8];
        let PipeSendStep::TransmitData { tx_id, frame, .. } = sender
            .poll_tx(
                Some(&payload),
                &mut replay,
                PipeRefreshMode::Fast,
                None,
                &mut tx_buf,
            )
            .expect("poll frame")
        else {
            panic!("frame {i}: expected TransmitData");
        };
        assert_eq!(frame.logical(), i);
        assert_eq!(tx_buf[2], (i & 0xFF) as u8, "wire seq wraps mod 256");
        if let Some(p) = prev_tx {
            assert_ne!(p, tx_id, "TxId must remain unique across rollover");
        }
        prev_tx = Some(tx_id);

        let ack = sack_reply((i & 0xFF) as u8, 0);
        sender.on_frame(&ack, &mut replay).expect("sender ack");
        assert!(sender.on_tx_completed(tx_id).matched);
        // Replaying the same completed TxId after rollover must be inert.
        assert!(!sender.on_tx_completed(tx_id).matched);
    }
}
