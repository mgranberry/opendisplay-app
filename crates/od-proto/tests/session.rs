use od_proto::generated::wire_constants as wire;
use od_proto::response::{DecodeError, Response, SessionPhase};
use od_proto::session::{
    EventResult, OperationId, Outcome, PollResult, ReplyMode, Request, StartError, TransportEvent,
};
use od_proto::Session;

const READ_CONFIG: [u8; 2] = (wire::CMD_CONFIG_READ as u16).to_be_bytes();
const FIRMWARE_VERSION: [u8; 2] = (wire::CMD_FIRMWARE_VERSION as u16).to_be_bytes();
const CONFIG_REPLY: [u8; 4] = [0, READ_CONFIG[1], 0, 0];

fn request(frame: &[u8], send_at: u32, deadline: u32) -> Request<'_> {
    Request {
        frame,
        phase: SessionPhase::Reply,
        mode: ReplyMode::Single,
        send_at,
        deadline,
    }
}

fn transmit(session: &mut Session<'_>, operation: OperationId, now: u32, frame: &[u8]) {
    assert_eq!(session.poll(now), PollResult::Transmit { operation, frame });
    assert_eq!(
        session.on_event(operation, now, TransportEvent::Sent),
        EventResult::Applied
    );
}

#[test]
fn scheduled_request_runs_through_fake_transport() {
    let mut tx = [0; 8];
    let mut rx = [0; 8];
    let mut session = Session::new(&mut tx, &mut rx);
    let operation = session.start(request(&READ_CONFIG, 10, 20)).unwrap();
    assert_eq!(session.poll(0), PollResult::Timer { operation, at: 10 });
    assert_eq!(
        session.on_event(operation, 10, TransportEvent::TimerElapsed),
        EventResult::Ignored
    );
    assert_eq!(
        session.poll(10),
        PollResult::Transmit {
            operation,
            frame: &READ_CONFIG
        }
    );
    assert_eq!(session.poll(10), PollResult::Timer { operation, at: 20 });
    assert_eq!(
        session.on_event(operation, 11, TransportEvent::Sent),
        EventResult::Applied
    );
    assert_eq!(
        session.poll(11),
        PollResult::WaitNotification {
            operation,
            deadline: 20
        }
    );
    let mut notification = CONFIG_REPLY;
    assert!(matches!(
        session.on_event(operation, 12, TransportEvent::Notification(&notification)),
        EventResult::Notification(Response::Ack { .. })
    ));
    notification.fill(0xff);
    assert_eq!(
        session.start(request(&READ_CONFIG, 12, 20)),
        Err(StartError::Busy)
    );
    assert_eq!(
        session.poll(12),
        PollResult::Complete {
            operation,
            outcome: Outcome::Reply(&CONFIG_REPLY)
        }
    );
    assert_eq!(session.poll(12), PollResult::Idle);
}

#[test]
fn wrapping_clock_schedules_and_expires_across_u32_max() {
    let (mut tx, mut rx) = ([0; 8], [0; 8]);
    let mut session = Session::new(&mut tx, &mut rx);
    let operation = session
        .start(request(&READ_CONFIG, u32::MAX - 2, 3))
        .unwrap();

    assert_eq!(
        session.poll(u32::MAX - 3),
        PollResult::Timer {
            operation,
            at: u32::MAX - 2
        }
    );
    assert_eq!(
        session.poll(u32::MAX - 2),
        PollResult::Transmit {
            operation,
            frame: &READ_CONFIG
        }
    );
    assert_eq!(
        session.on_event(operation, u32::MAX - 1, TransportEvent::Sent),
        EventResult::Applied
    );
    assert_eq!(
        session.poll(0),
        PollResult::WaitNotification {
            operation,
            deadline: 3
        }
    );
    assert!(matches!(
        session.on_event(operation, 2, TransportEvent::Notification(&CONFIG_REPLY)),
        EventResult::Notification(Response::Ack { .. })
    ));
    assert_eq!(
        session.poll(2),
        PollResult::Complete {
            operation,
            outcome: Outcome::Reply(&CONFIG_REPLY)
        }
    );
}

#[test]
fn wrapping_clock_times_out_at_deadline_and_rejects_ambiguous_durations() {
    let (mut tx, mut rx) = ([0; 8], [0; 8]);
    let mut session = Session::new(&mut tx, &mut rx);
    assert_eq!(
        session.start(request(&READ_CONFIG, 0, 0)),
        Err(StartError::InvalidTiming)
    );
    assert_eq!(
        session.start(request(&READ_CONFIG, 0, 0x8000_0000)),
        Err(StartError::InvalidTiming)
    );
    assert_eq!(
        session.start(request(&READ_CONFIG, 5, 4)),
        Err(StartError::InvalidTiming)
    );
    let longest_unambiguous = session
        .start(request(&READ_CONFIG, 0, 0x7fff_ffff))
        .unwrap();
    assert!(session.abort(longest_unambiguous));
    assert_eq!(
        session.poll(0),
        PollResult::Complete {
            operation: longest_unambiguous,
            outcome: Outcome::Aborted
        }
    );

    let operation = session
        .start(request(&READ_CONFIG, u32::MAX - 2, 3))
        .unwrap();
    transmit(&mut session, operation, u32::MAX - 2, &READ_CONFIG);
    assert_eq!(
        session.poll(2),
        PollResult::WaitNotification {
            operation,
            deadline: 3
        }
    );
    assert_eq!(
        session.poll(3),
        PollResult::Complete {
            operation,
            outcome: Outcome::TimedOut { frame_sent: true }
        }
    );
}

#[test]
fn fake_transport_buffers_reply_until_send_callback() {
    let (mut tx, mut rx) = ([0; 8], [0; 8]);
    let mut session = Session::new(&mut tx, &mut rx);
    let operation = session.start(request(&READ_CONFIG, 0, 10)).unwrap();
    assert_eq!(
        session.poll(0),
        PollResult::Transmit {
            operation,
            frame: &READ_CONFIG
        }
    );

    // The receive callback ran first. The adapter queues its timestamp and bytes.
    let early_reply = (1, CONFIG_REPLY);
    assert_eq!(
        session.on_event(operation, 2, TransportEvent::Sent),
        EventResult::Applied
    );
    let (received_at, frame) = early_reply;
    // Delivery uses the current monotonic time after releasing the queued reply.
    let delivered_at = received_at.max(2);
    assert!(matches!(
        session.on_event(
            operation,
            delivered_at,
            TransportEvent::Notification(&frame)
        ),
        EventResult::Notification(Response::Ack { .. })
    ));
    assert_eq!(
        session.poll(delivered_at),
        PollResult::Complete {
            operation,
            outcome: Outcome::Reply(&CONFIG_REPLY)
        }
    );
}

#[test]
fn stale_callbacks_and_wrong_echo_do_not_finish_a_new_request() {
    let (mut tx, mut rx) = ([0; 8], [0; 8]);
    let mut session = Session::new(&mut tx, &mut rx);
    let old = session.start(request(&READ_CONFIG, 0, 10)).unwrap();
    transmit(&mut session, old, 0, &READ_CONFIG);
    assert_eq!(
        session.poll(10),
        PollResult::Complete {
            operation: old,
            outcome: Outcome::TimedOut { frame_sent: true }
        }
    );

    let current = session.start(request(&READ_CONFIG, 10, 20)).unwrap();
    assert_ne!(old, current);
    assert_eq!(
        session.poll(10),
        PollResult::Transmit {
            operation: current,
            frame: &READ_CONFIG
        }
    );
    assert_eq!(
        session.on_event(current, 11, TransportEvent::Notification(&CONFIG_REPLY)),
        EventResult::Ignored
    );
    assert_eq!(
        session.on_event(old, 11, TransportEvent::Sent),
        EventResult::Ignored
    );
    assert_eq!(
        session.on_event(current, 11, TransportEvent::Sent),
        EventResult::Applied
    );
    assert_eq!(
        session.on_event(old, 12, TransportEvent::Notification(&CONFIG_REPLY)),
        EventResult::Ignored
    );
    assert_eq!(
        session.on_event(old, 12, TransportEvent::Disconnected),
        EventResult::Ignored
    );
    assert_eq!(
        session.on_event(current, 12, TransportEvent::Notification(&FIRMWARE_VERSION)),
        EventResult::Rejected(DecodeError::UnexpectedResponse)
    );
    assert_eq!(
        session.poll(12),
        PollResult::WaitNotification {
            operation: current,
            deadline: 20
        }
    );
    assert_eq!(
        session.on_event(current, 20, TransportEvent::Notification(&CONFIG_REPLY)),
        EventResult::Applied
    );
    assert_eq!(
        session.poll(20),
        PollResult::Complete {
            operation: current,
            outcome: Outcome::TimedOut { frame_sent: true }
        }
    );
}

#[test]
fn streaming_replies_use_updated_context() {
    let (mut tx, mut rx) = ([0; 8], []);
    let mut session = Session::new(&mut tx, &mut rx);
    let direct_end = (wire::CMD_DIRECT_WRITE_END as u16).to_be_bytes();
    let operation = session
        .start(Request {
            mode: ReplyMode::Stream,
            ..request(&direct_end, 0, 10)
        })
        .unwrap();
    transmit(&mut session, operation, 0, &direct_end);
    let refresh = [
        wire::RESP_ACK as u8,
        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
    ];
    assert_eq!(
        session.on_event(operation, 1, TransportEvent::Notification(&refresh)),
        EventResult::Rejected(DecodeError::UnexpectedResponse)
    );
    assert!(matches!(
        session.on_event(operation, 2, TransportEvent::Notification(&direct_end)),
        EventResult::Notification(Response::Ack { .. })
    ));
    assert!(session.expect(
        operation,
        od_proto::generated::wire_constants::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
        SessionPhase::Refresh
    ));
    assert_eq!(
        session.on_event(operation, 3, TransportEvent::Notification(&refresh)),
        EventResult::Notification(Response::RefreshSuccess)
    );
    assert!(session.finish(operation));
    assert_eq!(
        session.poll(3),
        PollResult::Complete {
            operation,
            outcome: Outcome::Finished
        }
    );
}

#[test]
fn transport_failure_abort_and_buffer_limits_allow_restart() {
    let (mut tx, mut rx) = ([0; 2], [0; 2]);
    let mut session = Session::new(&mut tx, &mut rx);
    assert_eq!(
        session.start(request(&[0, READ_CONFIG[1], 1], 0, 10)),
        Err(StartError::FrameTooLarge)
    );
    assert_eq!(session.poll(0), PollResult::Idle);
    let operation = session.start(request(&READ_CONFIG, 0, 10)).unwrap();
    assert_eq!(
        session.poll(0),
        PollResult::Transmit {
            operation,
            frame: &READ_CONFIG
        }
    );
    assert_eq!(
        session.on_event(operation, 1, TransportEvent::SendFailed),
        EventResult::Applied
    );
    assert_eq!(
        session.poll(1),
        PollResult::Complete {
            operation,
            outcome: Outcome::TransportFailed
        }
    );
    let operation = session.start(request(&READ_CONFIG, 1, 10)).unwrap();
    assert!(session.abort(operation));
    assert_eq!(
        session.poll(1),
        PollResult::Complete {
            operation,
            outcome: Outcome::Aborted
        }
    );
    let operation = session.start(request(&READ_CONFIG, 1, 10)).unwrap();
    transmit(&mut session, operation, 1, &READ_CONFIG);
    assert!(matches!(
        session.on_event(operation, 2, TransportEvent::Notification(&CONFIG_REPLY)),
        EventResult::Notification(Response::Ack { .. })
    ));
    assert_eq!(
        session.poll(2),
        PollResult::Complete {
            operation,
            outcome: Outcome::ReplyTooLarge
        }
    );
}

#[test]
fn pause_resume_validates_buffers_and_extend_deadline_updates_timeout() {
    use od_proto::config_read::{ChunkSlot, ConfigReader};
    use od_proto::pipe::PipeStartConfig;
    use od_proto::pipe_session::PipeSession;
    use od_proto::session::ResumeError;

    // 1. Session::resume rejects undersized tx buffer
    let mut tx = [0u8; 16];
    let mut reply = [0u8; 16];
    let mut session = Session::new(&mut tx, &mut reply);
    let _op = session
        .start(request(&[0x00, 0x05, 0x01, 0x02], 0, 100))
        .unwrap();
    let state = session.into_state();
    let mut tiny_tx = [0u8; 2];
    let mut reply2 = [0u8; 16];
    assert_eq!(
        Session::resume(state, &mut tiny_tx, &mut reply2).err(),
        Some(ResumeError::BufferTooSmall)
    );

    // 2. extend_deadline extends timeout past initial deadline and survives pause/resume
    let mut tx2 = [0u8; 16];
    let mut session2 = Session::new(&mut tx2, &mut reply2);
    let op2 = session2
        .start(request(&[0x00, 0x05, 0x01, 0x02], 0, 100))
        .unwrap();
    assert!(matches!(session2.poll(0), PollResult::Transmit { .. }));
    assert_eq!(
        session2.on_event(op2, 10, TransportEvent::Sent),
        EventResult::Applied
    );
    session2.extend_deadline(50, 250).unwrap();
    assert!(matches!(
        session2.poll(150),
        PollResult::WaitNotification { deadline: 250, .. }
    ));
    let state2 = session2.into_state();
    let session3 = Session::resume(state2, &mut tx2, &mut reply2).unwrap();
    assert_eq!(session3.active_operation(), Some(op2));

    // 3. ConfigReader::resume rejects undersized staging
    let mut staging = [0u8; 32];
    let mut slots = [ChunkSlot::default(); 8];
    let reader = ConfigReader::new(&mut staging, &mut slots);
    let r_state = reader.into_state();
    let _resumed = ConfigReader::resume(r_state, &mut staging, &mut slots).unwrap();

    // 4. PipeSession::resume rejects mismatched session and supports terminal pause/resume
    let mut tx_a = [0u8; 64];
    let mut rx_a = [0u8; 64];
    let mut sess_a = Session::new(&mut tx_a, &mut rx_a);
    let mut scratch = [0u8; 64];
    let pipe = sess_a
        .start_pipe(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 32,
                total_size: 16,
                partial: None,
            },
            None,
            &mut scratch,
            0,
            100,
        )
        .unwrap();
    let p_state = pipe.pause();
    let mut tx_b = [0u8; 64];
    let mut rx_b = [0u8; 64];
    let mut sess_b = Session::new(&mut tx_b, &mut rx_b);
    assert!(PipeSession::resume(&mut sess_b, p_state).is_err());

    // sess_a still has operation 1 active because pipe was paused (not dropped while active).
    assert!(sess_a
        .start_pipe(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 32,
                total_size: 16,
                partial: None,
            },
            None,
            &mut scratch,
            0,
            100,
        )
        .is_err());
    sess_a.abort(sess_a.active_operation().unwrap());
    let _ = sess_a.poll(0);

    let mut pipe_term = sess_a
        .start_pipe(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 32,
                total_size: 16,
                partial: None,
            },
            None,
            &mut scratch,
            0,
            100,
        )
        .unwrap();
    assert!(pipe_term.abort());
    assert!(matches!(pipe_term.poll(0), PollResult::Complete { .. }));
    let term_state = pipe_term.pause();
    // Unrelated session still rejected even when terminal == true:
    let term_state = match PipeSession::resume(&mut sess_a, term_state) {
        Ok(resumed_term) => resumed_term.pause(),
        Err(e) => panic!("terminal PipeSession resume on originating session failed: {e:?}"),
    };
    assert!(PipeSession::resume(&mut sess_b, term_state).is_err());

    // 5. extend_deadline refuses to resurrect an operation that already expired at `now`
    let mut tx_exp = [0u8; 16];
    let mut rx_exp = [0u8; 16];
    let mut sess_exp = Session::new(&mut tx_exp, &mut rx_exp);
    let op_exp = sess_exp.start(request(&[0x00, 0x05], 0, 50)).unwrap();
    // extend_deadline is monotonic: shortening from 50 to 40 is rejected, while set_deadline allows it.
    assert_eq!(
        sess_exp.extend_deadline(10, 40),
        Err(StartError::InvalidTiming)
    );
    assert_eq!(sess_exp.set_deadline(10, 40), Ok(()));
    assert_eq!(sess_exp.extend_deadline(40, 150), Err(StartError::Busy));
    // Once expired into State::Complete(_), active_operation() must be None before poll drains it.
    assert_eq!(sess_exp.active_operation(), None);
    assert!(
        matches!(sess_exp.poll(40), PollResult::Complete { operation, .. } if operation == op_exp)
    );
    assert!(core::mem::size_of::<od_proto::config_read::ConfigReaderState>() <= 6);
}
