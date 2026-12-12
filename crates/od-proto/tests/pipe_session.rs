use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack,
};
use od_proto::pipe_session::{PipePanel, PipeSessionError, PipeSessionEvent};
use od_proto::session::{Outcome, PollResult, Session, StartError, TransportEvent};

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
fn one_session_operation_handles_gaps_retry_and_refresh() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(config(), None, &mut frame, 0, 1000)
        .unwrap();
    let id = pipe.operation();
    assert!(
        matches!(pipe.poll(0), PollResult::Transmit { operation, frame: [0, 0x80, ..] } if operation == id)
    );
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    let event = pipe
        .on_event(
            id,
            1,
            TransportEvent::Notification(&[0, 0x80, 1, 2, 4, 64, 0, 1]),
        )
        .unwrap();
    let PipeSessionEvent::Pipe(PipeEvent::Negotiated(neg)) = event else {
        panic!("START ACK");
    };
    assert_eq!(neg.effective_window, 2);
    assert_eq!(neg.effective_ack_every, 2);
    assert_eq!(pipe.queue_data(2, b"aa", &mut frame).unwrap().logical(), 0);
    assert!(
        matches!(pipe.poll(2), PollResult::Transmit { operation, frame: [0, 0x81, 0, b'a', b'a'] } if operation == id)
    );
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    assert_eq!(pipe.queue_data(3, b"bb", &mut frame).unwrap().logical(), 1);
    assert!(matches!(
        pipe.poll(3),
        PollResult::Transmit {
            frame: [0, 0x81, 1, b'b', b'b'],
            ..
        }
    ));
    pipe.on_event(id, 3, TransportEvent::Sent).unwrap();
    let event = pipe
        .on_event(
            id,
            4,
            TransportEvent::Notification(&[0, 0x81, 1, 0, 0, 0, 0]),
        )
        .unwrap();
    let PipeSessionEvent::Pipe(PipeEvent::Acked(update)) = event else {
        panic!("SACK");
    };
    assert!(!pipe.pipe().can_send_new());
    assert_eq!(
        pipe.queue_data(4, b"cc", &mut frame),
        Err(PipeSessionError::Pipe(PipeError::WindowFull))
    );
    let missing = update.retransmit.iter().next().unwrap();
    pipe.queue_retransmit(5, missing, b"aa", &mut frame)
        .unwrap();
    assert!(matches!(
        pipe.poll(5),
        PollResult::Transmit {
            frame: [0, 0x81, 0, b'a', b'a'],
            ..
        }
    ));
    pipe.on_event(id, 5, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        6,
        TransportEvent::Notification(&[0, 0x81, 1, 1, 0, 0, 0]),
    )
    .unwrap();
    assert_eq!(
        pipe.queue_end(6, PipeRefreshMode::Full, Some(42), &mut frame),
        Err(PipeSessionError::InputNotFinished)
    );
    pipe.finish_input();
    pipe.queue_end(7, PipeRefreshMode::Full, Some(42), &mut frame)
        .unwrap();
    assert!(matches!(
        pipe.poll(7),
        PollResult::Transmit {
            frame: [0, 0x82, 0, 0, 0, 0, 42],
            ..
        }
    ));
    pipe.on_event(id, 7, TransportEvent::Sent).unwrap();
    assert_eq!(
        pipe.on_event(id, 8, TransportEvent::Notification(&[0, 0x82]))
            .unwrap(),
        PipeSessionEvent::Pipe(PipeEvent::EndAcked)
    );
    assert_eq!(pipe.pipe().committed_etag(), None);
    assert_eq!(
        pipe.on_event(id, 9, TransportEvent::Notification(&[0, 0x73]))
            .unwrap(),
        PipeSessionEvent::Pipe(PipeEvent::Complete { new_etag: Some(42) })
    );
    assert_eq!(
        pipe.poll(9),
        PollResult::Complete {
            operation: id,
            outcome: Outcome::Finished
        }
    );
}

#[test]
fn short_tail_requests_a_timed_probe() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(config(), None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 4, 3, 64, 0, 1]),
    )
    .unwrap();
    pipe.queue_data(2, b"last", &mut frame).unwrap();
    pipe.poll(2);
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    pipe.finish_input();
    assert!(pipe.tail_probe_needed());
    let retry = pipe.timeout_retransmit().unwrap().iter().next().unwrap();
    assert_eq!(retry.logical(), 0);
    pipe.queue_retransmit(3, retry, b"last", &mut frame)
        .unwrap();
    pipe.poll(3);
    pipe.on_event(id, 3, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        4,
        TransportEvent::Notification(&[0, 0x81, 0, 0, 0, 0, 0]),
    )
    .unwrap();
    assert!(!pipe.tail_probe_needed());
}

#[test]
fn short_tail_probe_recovers_lost_or_unacknowledged_final_data() {
    for delivered_without_ack in [false, true] {
        let mut tx = [0; 64];
        let mut reply = [0; 64];
        let mut frame = [0; 64];
        let mut session = Session::new(&mut tx, &mut reply);
        let mut request = config();
        request.req_ack_every = 4;
        request.total_size = 4;
        let mut pipe = session
            .start_pipe(request, None, &mut frame, 0, 100)
            .unwrap();
        let id = pipe.operation();
        pipe.poll(0);
        pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
        pipe.on_event(
            id,
            1,
            TransportEvent::Notification(&[0, 0x80, 1, 4, 4, 64, 0, 1]),
        )
        .unwrap();
        pipe.queue_data(2, b"last", &mut frame).unwrap();
        pipe.poll(2);
        pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
        // With a four-frame cadence, one tail frame has not elicited a SACK.
        let mut receiver_frame_count = u8::from(delivered_without_ack);
        pipe.finish_input();
        assert!(pipe.tail_probe_needed());
        let mut now = 3;
        let mut probe_count = 0u8;
        while pipe.tail_probe_needed() {
            let retry = pipe.timeout_retransmit().unwrap().iter().next().unwrap();
            pipe.queue_retransmit(now, retry, b"last", &mut frame)
                .unwrap();
            assert!(matches!(
                pipe.poll(now),
                PollResult::Transmit {
                    frame: [0, 0x81, 0, b'l', b'a', b's', b't'],
                    ..
                }
            ));
            pipe.on_event(id, now, TransportEvent::Sent).unwrap();
            probe_count += 1;
            receiver_frame_count += 1;
            now += 1;
            if receiver_frame_count == 4 {
                // The simulated receiver emits a SACK on its negotiated four-frame cadence.
                pipe.on_event(
                    id,
                    now,
                    TransportEvent::Notification(&[0, 0x81, 0, 0, 0, 0, 0]),
                )
                .unwrap();
            }
        }
        assert_eq!(receiver_frame_count, 4);
        assert_eq!(probe_count, if delivered_without_ack { 3 } else { 4 });
        assert!(!pipe.tail_probe_needed());
        pipe.queue_end(now, PipeRefreshMode::Full, None, &mut frame)
            .unwrap();
        assert!(matches!(
            pipe.poll(now),
            PollResult::Transmit {
                frame: [0, 0x82, ..],
                ..
            }
        ));
    }
}

#[test]
fn partial_panel_bounds_and_session_capacity_are_preflighted() {
    let mut tx = [0; 8];
    let mut reply = [0; 8];
    let mut frame = [0xa5; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    assert!(matches!(
        session.start_pipe(config(), None, &mut frame, 0, 100),
        Err(PipeSessionError::Session(StartError::FrameTooLarge))
    ));
    assert_eq!(frame, [0xa5; 64]);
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
    assert_eq!(
        PipePanel {
            width: 16,
            height: 8
        }
        .width,
        16
    );
}

#[test]
fn start_nacks_propagate_their_disposition() {
    for (code, reason, disposition) in [
        (5, PipeStartNack::EtagMismatch, PipeDisposition::Replan),
        (8, PipeStartNack::NeedsMigration, PipeDisposition::Replan),
        (9, PipeStartNack::PanelBusy, PipeDisposition::Retry),
    ] {
        let mut tx = [0; 64];
        let mut reply = [0; 64];
        let mut frame = [0; 64];
        let mut session = Session::new(&mut tx, &mut reply);
        let mut pipe = session
            .start_pipe(config(), None, &mut frame, 0, 100)
            .unwrap();
        let id = pipe.operation();
        pipe.poll(0);
        pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
        assert_eq!(
            pipe.on_event(id, 1, TransportEvent::Notification(&[0xff, 0x80, code, 0])),
            Err(PipeSessionError::Pipe(PipeError::StartRejected(
                reason,
                disposition
            )))
        );
        assert_eq!(
            pipe.poll(1),
            PollResult::Complete {
                operation: id,
                outcome: Outcome::Aborted
            }
        );
    }
}

#[test]
fn uncompressed_full_frame_accepts_automatic_end_ack() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut request = config();
    request.flags = 0;
    request.total_size = 2;
    let mut pipe = session
        .start_pipe(request, None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 4, 1, 64, 0, 1]),
    )
    .unwrap();
    pipe.queue_data(2, b"ok", &mut frame).unwrap();
    pipe.poll(2);
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    assert_eq!(
        pipe.on_event(id, 3, TransportEvent::Notification(&[0, 0x82]))
            .unwrap(),
        PipeSessionEvent::Pipe(PipeEvent::EndAcked)
    );
    assert_eq!(
        pipe.on_event(id, 4, TransportEvent::Notification(&[0, 0x73]))
            .unwrap(),
        PipeSessionEvent::Pipe(PipeEvent::Complete { new_etag: None })
    );
    assert_eq!(
        pipe.poll(4),
        PollResult::Complete {
            operation: id,
            outcome: Outcome::Finished
        }
    );
}

#[test]
fn incomplete_uncompressed_transfer_rejects_automatic_end_ack() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut request = config();
    request.flags = 0;
    request.total_size = 2;
    let mut pipe = session
        .start_pipe(request, None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 4, 1, 64, 0, 1]),
    )
    .unwrap();
    pipe.queue_data(2, b"x", &mut frame).unwrap();
    pipe.poll(2);
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        3,
        TransportEvent::Notification(&[0, 0x81, 0, 0, 0, 0, 0]),
    )
    .unwrap();
    assert!(!matches!(
        pipe.on_event(id, 4, TransportEvent::Notification(&[0, 0x82])),
        Ok(PipeSessionEvent::Pipe(PipeEvent::EndAcked))
    ));
    assert!(pipe.pipe().can_send_new());
    pipe.finish_input();
    assert_eq!(
        pipe.queue_end(5, PipeRefreshMode::Full, None, &mut frame),
        Err(PipeSessionError::Pipe(PipeError::InvalidConfig))
    );
    assert!(!matches!(
        pipe.poll(5),
        PollResult::Complete {
            outcome: Outcome::Finished,
            ..
        }
    ));
}

#[test]
fn start_limits_advertised_frame_to_session_transmit_storage() {
    let mut tx = [0; 12];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(config(), None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    {
        let PollResult::Transmit { frame, .. } = pipe.poll(0) else {
            panic!("expected START");
        };
        assert_eq!(u16::from_le_bytes([frame[6], frame[7]]), 12);
    }
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    let PipeSessionEvent::Pipe(PipeEvent::Negotiated(negotiated)) = pipe
        .on_event(
            id,
            1,
            TransportEvent::Notification(&[0, 0x80, 1, 4, 3, 64, 0, 1]),
        )
        .unwrap()
    else {
        panic!("expected negotiated limits");
    };
    assert_eq!(negotiated.effective_payload_cap, 9);
    pipe.queue_data(2, b"123456789", &mut frame).unwrap();
    {
        let PollResult::Transmit { frame, .. } = pipe.poll(2) else {
            panic!("expected a payload at the negotiated local limit");
        };
        assert_eq!(frame.len(), 12);
        assert_eq!(frame[2], 0);
        assert_eq!(&frame[3..], b"123456789");
    }
}

#[test]
fn partial_must_be_confirmed_by_start_and_have_a_new_etag() {
    let mut request = config();
    request.flags |= wire::PIPE_FLAG_PARTIAL as u8;
    request.total_size = 8;
    request.partial = Some(PipePartial {
        old_etag: 7,
        x: 8,
        y: 4,
        w: 8,
        h: 4,
    });
    let panel = Some(PipePanel {
        width: 16,
        height: 8,
    });
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(request, panel, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    assert_eq!(
        pipe.on_event(
            id,
            1,
            TransportEvent::Notification(&[0, 0x80, 1, 4, 1, 64, 0, 1])
        ),
        Err(PipeSessionError::Pipe(PipeError::StartRejected(
            PipeStartNack::PartialUnsupported,
            PipeDisposition::Replan
        )))
    );

    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(request, panel, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 4, 1, 64, 0, 3]),
    )
    .unwrap();
    pipe.finish_input();
    assert_eq!(
        pipe.queue_end(2, PipeRefreshMode::Partial, None, &mut frame),
        Err(PipeSessionError::Pipe(PipeError::InvalidConfig))
    );
    assert_eq!(
        pipe.queue_end(2, PipeRefreshMode::Partial, Some(0), &mut frame),
        Err(PipeSessionError::Pipe(PipeError::InvalidConfig))
    );
}

#[test]
fn dropping_a_live_pipe_operation_aborts_the_session() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let operation;
    {
        let pipe = session
            .start_pipe(config(), None, &mut frame, 0, 100)
            .unwrap();
        operation = pipe.operation();
    }
    assert_eq!(
        session.poll(0),
        PollResult::Complete {
            operation,
            outcome: Outcome::Aborted
        }
    );
    assert_eq!(session.poll(0), PollResult::Idle);
}

#[test]
fn retry_budget_exhaustion_aborts_operation() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut request = config();
    request.req_window = 1;
    request.req_ack_every = 1;
    request.total_size = 1;
    let mut pipe = session
        .start_pipe(request, None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 1, 1, 64, 0, 1]),
    )
    .unwrap();
    pipe.queue_data(2, b"x", &mut frame).unwrap();
    pipe.poll(2);
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    for _ in 0..3 {
        assert_eq!(pipe.timeout_retransmit().unwrap().len(), 1);
    }
    assert!(matches!(
        pipe.timeout_retransmit(),
        Err(PipeSessionError::Pipe(PipeError::Sack(
            od_proto::sack::SackError::RetryBudgetExceeded
        )))
    ));
    assert_eq!(
        pipe.poll(3),
        PollResult::Complete {
            operation: id,
            outcome: Outcome::Aborted
        }
    );
}

#[test]
fn retired_frame_cannot_be_retransmitted() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(config(), None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 4, 1, 64, 0, 1]),
    )
    .unwrap();
    let index = pipe.queue_data(2, b"x", &mut frame).unwrap();
    pipe.poll(2);
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        3,
        TransportEvent::Notification(&[0, 0x81, 0, 0, 0, 0, 0]),
    )
    .unwrap();
    assert_eq!(
        pipe.queue_retransmit(4, index, b"x", &mut frame),
        Err(PipeSessionError::Pipe(PipeError::InvalidConfig))
    );
}

#[test]
fn rewind_plan_includes_an_acked_but_unretired_payload() {
    let mut tx = [0; 64];
    let mut reply = [0; 64];
    let mut frame = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut pipe = session
        .start_pipe(config(), None, &mut frame, 0, 100)
        .unwrap();
    let id = pipe.operation();
    pipe.poll(0);
    pipe.on_event(id, 0, TransportEvent::Sent).unwrap();
    pipe.on_event(
        id,
        1,
        TransportEvent::Notification(&[0, 0x80, 1, 2, 1, 64, 0, 0]),
    )
    .unwrap();
    pipe.queue_data(2, b"a", &mut frame).unwrap();
    pipe.poll(2);
    pipe.on_event(id, 2, TransportEvent::Sent).unwrap();
    pipe.queue_data(3, b"b", &mut frame).unwrap();
    pipe.poll(3);
    pipe.on_event(id, 3, TransportEvent::Sent).unwrap();
    let event = pipe
        .on_event(
            id,
            4,
            TransportEvent::Notification(&[0, 0x81, 1, 0, 0, 0, 0]),
        )
        .unwrap();
    let PipeSessionEvent::Pipe(PipeEvent::Acked(update)) = event else {
        panic!("SACK");
    };
    assert_eq!(update.window_base.logical(), 0);
    let resend: Vec<_> = update
        .retransmit
        .iter()
        .map(|index| index.logical())
        .collect();
    assert_eq!(resend, [0, 1]);
}
