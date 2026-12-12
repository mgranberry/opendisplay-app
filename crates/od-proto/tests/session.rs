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
