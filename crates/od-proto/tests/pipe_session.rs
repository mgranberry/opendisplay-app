//! Protocol lifecycle tests migrated from the retired `PipeSession` wrapper onto
//! the single authoritative `PipeSender` (`OD-113`), preserving every wire, cadence,
//! partial-validation, start-NACK, incomplete-uncompressed, and GBN-rewind assertion.

use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack,
};
use od_proto::pipe_sender::{
    AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError, PipeWaitReason, SlicePayloadSource,
};
use od_proto::sack::SackError;

fn config() -> PipeStartConfig {
    PipeStartConfig {
        flags: wire::PIPE_FLAG_COMPRESSED as u8,
        req_window: 4,
        req_ack_every: 3,
        client_max_frame: 64,
        total_size: 10,
        partial: None,
    }
}

#[test]
fn one_sender_operation_handles_gaps_retry_and_refresh() {
    let mut frame = [0u8; 64];
    let mut req = config();
    // Payload "aabb" split at max_frame=5 (payload_cap=2) -> "aa" (seq 0) and "bb" (seq 1).
    req.client_max_frame = 5;
    let mut sender = PipeSender::new_pipe(req, PipeRefreshMode::Full, Some(42), 4);
    let mut src = SlicePayloadSource::new(b"aabbcc");

    let PipeSendStep::TransmitStart { tx_id: stx, len } =
        sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("expected START");
    };
    assert_eq!(&frame[..2], &[0, 0x80]);
    assert!(len >= 12);
    assert!(sender.on_tx_completed(stx).matched);

    let (ev, _) = sender
        .on_frame(&[0, 0x80, 1, 2, 4, 5, 0, 1], &mut src)
        .unwrap();
    let PipeEvent::Negotiated(neg) = ev else {
        panic!("START ACK");
    };
    assert_eq!(neg.effective_window, 2);
    assert_eq!(neg.effective_ack_every, 2);
    assert_eq!(neg.effective_payload_cap, 2);

    // Send "aa" (seq 0) and "bb" (seq 1).
    let PipeSendStep::TransmitData {
        tx_id: tx0,
        frame: f0,
        len: l0,
        is_retry: false,
    } = sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("f0");
    };
    assert_eq!(f0.logical(), 0);
    assert_eq!(&frame[..l0], &[0, 0x81, 0, b'a', b'a']);
    assert!(sender.on_tx_completed(tx0).matched);

    let PipeSendStep::TransmitData {
        tx_id: tx1,
        frame: f1,
        len: l1,
        is_retry: false,
    } = sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("f1");
    };
    assert_eq!(f1.logical(), 1);
    assert_eq!(&frame[..l1], &[0, 0x81, 1, b'b', b'b']);
    assert!(sender.on_tx_completed(tx1).matched);

    // Window of 2 is full before SACK!
    assert_eq!(
        sender.poll_tx(&mut src, &mut frame).unwrap().step,
        PipeSendStep::Wait(PipeWaitReason::WindowFull)
    );

    // SACK highest=1, mask=0 -> acks 1, missing 0!
    let (ev, _) = sender
        .on_frame(&[0, 0x81, 1, 0, 0, 0, 0], &mut src)
        .unwrap();
    assert!(matches!(ev, PipeEvent::Acked(_)));
    assert!(!sender.transfer().can_send_new());

    // Next poll emits retry for frame 0 ("aa").
    let PipeSendStep::TransmitData {
        tx_id: rtx0,
        len: rl0,
        is_retry: true,
        ..
    } = sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("retry 0");
    };
    assert_eq!(&frame[..rl0], &[0, 0x81, 0, b'a', b'a']);
    assert!(sender.on_tx_completed(rtx0).matched);

    // Cumulative SACK for 0 & 1 opens window; finish input after 2 frames ("aabb") and send END(42).
    sender
        .on_frame(&[0, 0x81, 1, 1, 0, 0, 0], &mut src)
        .unwrap();
    sender.finish_input();

    let PipeSendStep::TransmitEnd {
        tx_id: etx,
        len: elen,
    } = sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("END");
    };
    assert_eq!(&frame[..elen], &[0, 0x82, 0, 0, 0, 0, 42]);
    assert!(sender.on_tx_completed(etx).matched);

    assert_eq!(
        sender.on_frame(&[0, 0x82], &mut src).unwrap().0,
        PipeEvent::EndAcked
    );
    assert_eq!(sender.transfer().committed_etag(), None);
    assert_eq!(
        sender.on_frame(&[0, 0x73], &mut src).unwrap().0,
        PipeEvent::Complete { new_etag: Some(42) }
    );
    assert_eq!(
        sender.poll_tx(&mut src, &mut frame).unwrap().step,
        PipeSendStep::Complete { etag: Some(42) }
    );
}

#[test]
fn short_tail_probe_recovers_lost_or_unacknowledged_final_data() {
    for delivered_without_ack in [false, true] {
        let mut frame = [0u8; 64];
        let mut req = config();
        req.req_ack_every = 4;
        req.total_size = 4;
        let mut sender = PipeSender::new_pipe(req, PipeRefreshMode::Full, None, 4);
        let mut src = SlicePayloadSource::new(b"last");

        let PipeSendStep::TransmitStart { tx_id: stx, .. } =
            sender.poll_tx(&mut src, &mut frame).unwrap().step
        else {
            panic!("start");
        };
        assert!(sender.on_tx_completed(stx).matched);
        sender
            .on_frame(&[0, 0x80, 1, 4, 4, 64, 0, 1], &mut src)
            .unwrap();

        let PipeSendStep::TransmitData {
            tx_id: dtx, len, ..
        } = sender.poll_tx(&mut src, &mut frame).unwrap().step
        else {
            panic!("data");
        };
        assert_eq!(&frame[..len], &[0, 0x81, 0, b'l', b'a', b's', b't']);
        assert_eq!(
            sender.on_tx_completed(dtx).timer,
            AckTimerEffect::ArmTailProbe
        );
        assert!(sender.transfer().tail_probe_needed(sender.input_finished()));

        let mut receiver_frame_count = u8::from(delivered_without_ack);
        let mut probe_count = 0u8;
        while sender.transfer().tail_probe_needed(sender.input_finished()) {
            sender
                .on_ack_timeout::<core::convert::Infallible>(true)
                .unwrap();
            let PipeSendStep::TransmitData {
                tx_id: rtx,
                len: rlen,
                is_retry: true,
                ..
            } = sender.poll_tx(&mut src, &mut frame).unwrap().step
            else {
                panic!("probe");
            };
            assert_eq!(&frame[..rlen], &[0, 0x81, 0, b'l', b'a', b's', b't']);
            assert!(sender.on_tx_completed(rtx).matched);
            probe_count += 1;
            receiver_frame_count += 1;
            if receiver_frame_count == 4 {
                sender
                    .on_frame(&[0, 0x81, 0, 0, 0, 0, 0], &mut src)
                    .unwrap();
            }
        }
        assert_eq!(receiver_frame_count, 4);
        assert_eq!(probe_count, if delivered_without_ack { 3 } else { 4 });
        assert!(!sender.transfer().tail_probe_needed(sender.input_finished()));

        let PipeSendStep::TransmitEnd { len: elen, .. } =
            sender.poll_tx(&mut src, &mut frame).unwrap().step
        else {
            panic!("END");
        };
        assert_eq!(&frame[..2], &[0, 0x82]);
        assert_eq!(elen, 3);
    }
}

#[test]
fn partial_panel_bounds_and_short_start_storage_are_preflighted() {
    let mut tiny = [0xa5u8; 8];
    let mut sender = PipeSender::new_pipe(config(), PipeRefreshMode::Full, None, 4);
    let mut src = SlicePayloadSource::new(b"hi");
    assert_eq!(
        sender.poll_tx(&mut src, &mut tiny),
        Err(PipeSenderError::OutputTooSmall)
    );
    assert_eq!(tiny, [0xa5u8; 8]);

    let partial = PipePartial {
        old_etag: 1,
        x: 8,
        y: 4,
        w: 8,
        h: 4,
    };
    assert!(partial.validate_for_panel(16, 8, 8));
    assert!(!partial.validate_for_panel(15, 8, 8));
    assert!(!partial.validate_for_panel(16, 7, 8));
    assert!(!partial.validate_for_panel(16, 8, 4));
    assert!(!PipePartial { x: 1, ..partial }.validate_for_panel(16, 8, 8));
}

#[test]
fn start_nacks_propagate_their_disposition() {
    for (code, reason, disposition) in [
        (5, PipeStartNack::EtagMismatch, PipeDisposition::Replan),
        (8, PipeStartNack::NeedsMigration, PipeDisposition::Replan),
        (9, PipeStartNack::PanelBusy, PipeDisposition::Retry),
    ] {
        let mut frame = [0u8; 64];
        let mut sender = PipeSender::new_pipe(config(), PipeRefreshMode::Full, None, 4);
        let mut src = SlicePayloadSource::new(b"hi");
        let PipeSendStep::TransmitStart { tx_id, .. } =
            sender.poll_tx(&mut src, &mut frame).unwrap().step
        else {
            panic!("start");
        };
        assert!(sender.on_tx_completed(tx_id).matched);
        assert_eq!(
            sender.on_frame(&[0xff, 0x80, code, 0], &mut src),
            Err(PipeSenderError::Pipe(PipeError::StartRejected(
                reason,
                disposition
            )))
        );
        assert!(sender.is_terminal());
    }
}

#[test]
fn incomplete_uncompressed_transfer_rejects_automatic_end_ack_and_explicit_end() {
    let mut frame = [0u8; 64];
    let mut req = config();
    req.flags = 0;
    req.total_size = 2;
    let mut sender = PipeSender::new_pipe(req, PipeRefreshMode::Full, None, 4);
    // Only 1 byte provided when total_size promised 2!
    let mut src = SlicePayloadSource::new(b"x");

    let PipeSendStep::TransmitStart { tx_id: stx, .. } =
        sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("start");
    };
    assert!(sender.on_tx_completed(stx).matched);
    sender
        .on_frame(&[0, 0x80, 1, 4, 1, 64, 0, 1], &mut src)
        .unwrap();

    let PipeSendStep::TransmitData { tx_id: dtx, .. } =
        sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("data");
    };
    assert!(sender.on_tx_completed(dtx).matched);
    sender
        .on_frame(&[0, 0x81, 0, 0, 0, 0, 0], &mut src)
        .unwrap();

    // Premature END must fail with InvalidConfig because only 1 of 2 uncompressed bytes were sent!
    assert_eq!(
        sender.poll_tx(&mut src, &mut frame),
        Err(PipeSenderError::Pipe(PipeError::InvalidConfig))
    );
}

#[test]
fn start_limits_advertised_frame_and_fragments_at_negotiated_local_limit() {
    let mut frame = [0u8; 64];
    let mut req = config();
    req.client_max_frame = 12; // payload_cap = 9
    let mut sender = PipeSender::new_pipe(req, PipeRefreshMode::Full, None, 4);
    let mut src = SlicePayloadSource::new(b"123456789Z");

    let PipeSendStep::TransmitStart { tx_id: stx, .. } =
        sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("start");
    };
    assert_eq!(u16::from_le_bytes([frame[6], frame[7]]), 12);
    assert!(sender.on_tx_completed(stx).matched);

    let (PipeEvent::Negotiated(neg), _) = sender
        .on_frame(&[0, 0x80, 1, 4, 3, 64, 0, 1], &mut src)
        .unwrap()
    else {
        panic!("negotiated");
    };
    assert_eq!(neg.effective_payload_cap, 9);

    let PipeSendStep::TransmitData { len, .. } = sender.poll_tx(&mut src, &mut frame).unwrap().step
    else {
        panic!("data");
    };
    assert_eq!(len, 12);
    assert_eq!(frame[2], 0);
    assert_eq!(&frame[3..12], b"123456789");
}

#[test]
fn partial_must_be_confirmed_by_start_and_have_nonzero_new_etag() {
    let mut req = config();
    req.flags |= wire::PIPE_FLAG_PARTIAL as u8;
    req.total_size = 8;
    req.partial = Some(PipePartial {
        old_etag: 7,
        x: 8,
        y: 4,
        w: 8,
        h: 4,
    });
    let mut frame = [0u8; 64];

    // 1. Device START ACK missing partial confirmation flag (bit 1 clear) -> PartialUnsupported!
    let mut s1 = PipeSender::new_pipe(req, PipeRefreshMode::Partial, Some(9), 4);
    let mut src1 = SlicePayloadSource::new(&[]);
    let PipeSendStep::TransmitStart { tx_id, .. } = s1.poll_tx(&mut src1, &mut frame).unwrap().step
    else {
        panic!("start");
    };
    assert!(s1.on_tx_completed(tx_id).matched);
    assert_eq!(
        s1.on_frame(&[0, 0x80, 1, 4, 1, 64, 0, 1], &mut src1),
        Err(PipeSenderError::Pipe(PipeError::StartRejected(
            PipeStartNack::PartialUnsupported,
            PipeDisposition::Replan
        )))
    );

    // 2. Partial END without ETag or with zero ETag is rejected with InvalidConfig!
    for bad_etag in [None, Some(0)] {
        let mut s2 = PipeSender::new_pipe(req, PipeRefreshMode::Partial, bad_etag, 4);
        let mut src2 = SlicePayloadSource::new(&[]);
        let PipeSendStep::TransmitStart { tx_id, .. } =
            s2.poll_tx(&mut src2, &mut frame).unwrap().step
        else {
            panic!("start");
        };
        assert!(s2.on_tx_completed(tx_id).matched);
        s2.on_frame(&[0, 0x80, 1, 4, 1, 64, 0, 3], &mut src2)
            .unwrap();
        assert_eq!(
            s2.poll_tx(&mut src2, &mut frame),
            Err(PipeSenderError::Pipe(PipeError::InvalidConfig))
        );
    }
}

#[test]
fn retry_budget_exhaustion_and_gbn_rewind_include_acked_unretired_payload() {
    // 1. Window=1 exhausts after 3 retries on the 4th timeout.
    let mut frame = [0u8; 64];
    let mut req = config();
    req.req_window = 1;
    req.req_ack_every = 1;
    req.total_size = 1;
    let mut s1 = PipeSender::new_pipe(req, PipeRefreshMode::Full, None, 4);
    let mut src1 = SlicePayloadSource::new(b"x");
    let PipeSendStep::TransmitStart { tx_id: stx, .. } =
        s1.poll_tx(&mut src1, &mut frame).unwrap().step
    else {
        panic!("start");
    };
    assert!(s1.on_tx_completed(stx).matched);
    s1.on_frame(&[0, 0x80, 1, 1, 1, 64, 0, 1], &mut src1)
        .unwrap();
    let PipeSendStep::TransmitData { tx_id: dtx, .. } =
        s1.poll_tx(&mut src1, &mut frame).unwrap().step
    else {
        panic!("data");
    };
    assert!(s1.on_tx_completed(dtx).matched);
    for _ in 0..3 {
        s1.on_ack_timeout::<core::convert::Infallible>(false)
            .unwrap();
        let PipeSendStep::TransmitData {
            tx_id: rtx,
            is_retry: true,
            ..
        } = s1.poll_tx(&mut src1, &mut frame).unwrap().step
        else {
            panic!("retry");
        };
        assert!(s1.on_tx_completed(rtx).matched);
    }
    assert_eq!(
        s1.on_ack_timeout::<core::convert::Infallible>(false),
        Err(PipeSenderError::Pipe(PipeError::Sack(
            SackError::RetryBudgetExceeded
        )))
    );
    assert!(s1.is_terminal());

    // 2. GBN rewind (resp_flags = 0) includes selectively ACKed frame 1 alongside missing frame 0.
    let mut req2 = config();
    req2.client_max_frame = 4; // payload_cap = 1
    let mut s2 = PipeSender::new_pipe(req2, PipeRefreshMode::Full, None, 4);
    let mut src2 = SlicePayloadSource::new(b"ab");
    let PipeSendStep::TransmitStart { tx_id: stx2, .. } =
        s2.poll_tx(&mut src2, &mut frame).unwrap().step
    else {
        panic!("start");
    };
    assert!(s2.on_tx_completed(stx2).matched);
    s2.on_frame(&[0, 0x80, 1, 2, 1, 4, 0, 0], &mut src2)
        .unwrap();
    for _ in 0..2 {
        let PipeSendStep::TransmitData { tx_id, .. } =
            s2.poll_tx(&mut src2, &mut frame).unwrap().step
        else {
            panic!("data");
        };
        assert!(s2.on_tx_completed(tx_id).matched);
    }
    let (PipeEvent::Acked(update), _) = s2.on_frame(&[0, 0x81, 1, 0, 0, 0, 0], &mut src2).unwrap()
    else {
        panic!("sack");
    };
    assert_eq!(update.window_base.logical(), 0);
    let resend: Vec<_> = update.retransmit.iter().map(|i| i.logical()).collect();
    assert_eq!(resend, [0, 1]);
}
