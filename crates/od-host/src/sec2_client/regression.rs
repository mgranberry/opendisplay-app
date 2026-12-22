//! OD-29 transport contracts. No cryptographic operations are under test.
use std::collections::VecDeque;

use super::*;
use crate::coordinator::types::{ConnectionGeneration, ConnectionHandle, DeviceId};

#[derive(Default)]
struct Recorder {
    sent: bool,
}

impl AsyncTransport for Recorder {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _: u64) {
        self.sent |= effects
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. }));
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        None
    }
}

#[test]
fn od29_a16_failed_seal_never_transmits() {
    for counter in [u32::MAX - 1, u32::MAX] {
        let mut transport = Sec2AsyncTransport::new(Recorder::default(), Some([0; 16]), 100);
        let mut session = Sec2ClientSession::new([0; 16], [0; 16]);
        session.tx_counter = counter;
        transport.session = Some(session);
        let effect = CoordinatorEffect::Transmit {
            device_id: DeviceId(1),
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            write_id: WriteId(1),
            frame: vec![0x00, 0x40], // CONFIG_READ
        };
        futures::executor::block_on(transport.dispatch(vec![effect], 0));
        assert!(
            !transport.inner.sent,
            "failed sealing must suppress transmission"
        );
        assert!(transport.session.is_none(), "retire the failed session");
    }
}

#[test]
fn od29_a17_truncated_sealed_reply_rejected() {
    let mut session = Sec2ClientSession::new([0; 16], [0; 16]);
    // Independent wire boundary: status + four counter bytes + twelve tag bytes.
    const OVERHEAD: usize = 1 + 4 + 12;
    let mut record = [0; OVERHEAD - 1];
    record[0] = 0xE5;
    for len in (1..OVERHEAD).rev() {
        assert!(
            session.open_d2h(&record[..len]).is_err(),
            "accepted {len} bytes"
        );
        assert_eq!(session.rx_counter, 0);
    }
}

#[test]
fn od29_a18_key_parser_rejects_non_ascii() {
    for ch in ['é', '€', '🦀'] {
        for offset in 0..=32 - ch.len_utf8() {
            let mut input = "0".repeat(32);
            input.replace_range(offset..offset + ch.len_utf8(), &ch.to_string());
            assert!(parse_encryption_key_hex(&input).is_err());
        }
    }
}

#[test]
fn od29_a18_only_hex_digits_in_each_pair() {
    for pos in 0..32 {
        for byte in 0u8..=127 {
            let mut bytes = [b'0'; 32];
            bytes[pos] = byte;
            let text = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(
                parse_encryption_key_hex(text).is_ok(),
                byte.is_ascii_hexdigit(),
                "unexpected result at byte {pos} for ASCII {byte}"
            );
        }
    }
}

#[test]
fn od29_a17_unsealed_application_reply_rejected_and_allowed_plaintext_accepted() {
    let mut session = Sec2ClientSession::new([0; 16], [0; 16]);
    // Unsealed application replies (CONFIG_READ, DIRECT_WRITE_START, OTA_START) are rejected.
    assert!(session.open_d2h(&[0x00, 0x40, 0x00, 0x00]).is_err());
    assert!(session.open_d2h(&[0x00, 0x70]).is_err());
    assert!(session.open_d2h(&[0x00, 0xA0, 0x00]).is_err());
    assert!(session.open_d2h(&[]).is_err());
    assert!(session.open_d2h(&[0x00]).is_err());
    // Documented plaintext exceptions inside a SEC2 session are accepted.
    assert_eq!(
        session.open_d2h(&[0x00, 0x40, 0xFE]).unwrap(),
        vec![0x00, 0x40, 0xFE]
    );
    assert_eq!(
        session.open_d2h(&[0x00, 0x43, 3, 0]).unwrap(),
        vec![0x00, 0x43, 3, 0]
    );
    assert_eq!(session.rx_counter, 0);
}

#[test]
fn od29_a16_failed_seal_in_batch_suppresses_trailing_frames_and_queues_terminal_events() {
    let mut transport = Sec2AsyncTransport::new(Recorder::default(), Some([0; 16]), 100);
    let mut session = Sec2ClientSession::new([0; 16], [0; 16]);
    session.tx_counter = u32::MAX - 1;
    transport.session = Some(session);
    let batch = vec![
        CoordinatorEffect::Transmit {
            device_id: DeviceId(1),
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            write_id: WriteId(1),
            frame: vec![0x00, 0x40], // exhausts counter -> fails
        },
        CoordinatorEffect::Transmit {
            device_id: DeviceId(1),
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            write_id: WriteId(2),
            frame: vec![0x00, 0x43], // trailing frame must NOT be transmitted
        },
    ];
    futures::executor::block_on(transport.dispatch(batch, 0));
    assert!(!transport.inner.sent);
    assert!(transport.session.is_none());
    let ev1 = futures::executor::block_on(transport.next_event());
    let ev2 = futures::executor::block_on(transport.next_event());
    assert!(matches!(
        ev1,
        Some(CoordinatorEvent::WriteFailed {
            write_id: WriteId(1),
            ..
        })
    ));
    assert!(matches!(ev2, Some(CoordinatorEvent::Disconnected { .. })));
}

#[test]
fn astra_disconnect_echo() {
    #[derive(Default)]
    struct Echo(Option<CoordinatorEvent>);
    impl AsyncTransport for Echo {
        async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _: u64) {
            for e in effects {
                if let CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } = e
                {
                    self.0 = Some(CoordinatorEvent::Disconnected {
                        device_id,
                        handle,
                        generation,
                    });
                }
            }
        }
        async fn next_event(&mut self) -> Option<CoordinatorEvent> {
            self.0.take()
        }
    }
    futures::executor::block_on(async {
        let mut t = Sec2AsyncTransport::new(Echo::default(), Some([0; 16]), 100);
        let mut s = Sec2ClientSession::new([0; 16], [0; 16]);
        s.tx_counter = u32::MAX - 1;
        t.session = Some(s);
        t.dispatch(
            vec![CoordinatorEffect::Transmit {
                device_id: DeviceId(1),
                handle: ConnectionHandle(1),
                generation: ConnectionGeneration(1),
                write_id: WriteId(1),
                frame: vec![0, 0x40],
            }],
            0,
        )
        .await;
        assert!(matches!(
            t.next_event().await,
            Some(CoordinatorEvent::WriteFailed { .. })
        ));
        assert!(matches!(
            t.next_event().await,
            Some(CoordinatorEvent::Disconnected { .. })
        ));
        assert!(
            !matches!(
                t.next_event().await,
                Some(CoordinatorEvent::Disconnected { .. })
            ),
            "duplicate disconnect"
        );
    })
}

#[test]
fn od29_a19_delayed_echo_after_reconnect_and_receive_error_echo_suppressed() {
    use crate::coordinator::types::RouteId;

    struct Scripted(VecDeque<CoordinatorEvent>);
    impl AsyncTransport for Scripted {
        async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _: u64) {
            for e in effects {
                if let CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } = e
                {
                    self.0.push_back(CoordinatorEvent::Disconnected {
                        device_id,
                        handle,
                        generation,
                    });
                }
            }
        }
        async fn next_event(&mut self) -> Option<CoordinatorEvent> {
            self.0.pop_front()
        }
    }

    // 1. Receive error (truncated sealed frame) emits Disconnected once and suppresses backend echo.
    futures::executor::block_on(async {
        let mut q = VecDeque::new();
        q.push_back(CoordinatorEvent::Notification {
            device_id: DeviceId(1),
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            frame: vec![0xE5, 0x01, 0x00],
        });
        let mut t = Sec2AsyncTransport::new(Scripted(q), Some([0; 16]), 100);
        t.session = Some(Sec2ClientSession::new([0; 16], [0; 16]));
        t.fence
            .on_connected((DeviceId(1), ConnectionHandle(1), ConnectionGeneration(1)));
        assert!(matches!(
            t.next_event().await,
            Some(CoordinatorEvent::Disconnected {
                generation: ConnectionGeneration(1),
                ..
            })
        ));
        assert!(t.next_event().await.is_none(), "echo must be suppressed");
    });

    // 2. Delayed close echo arriving AFTER reconnect to generation 2 is suppressed
    //    without clearing generation 2's active session.
    futures::executor::block_on(async {
        let mut q = VecDeque::new();
        // New plaintext connection (key = None) on generation 2, followed by delayed echo of gen 1.
        q.push_back(CoordinatorEvent::Connected {
            device_id: DeviceId(1),
            route_id: RouteId(1),
            handle: ConnectionHandle(2),
            generation: ConnectionGeneration(2),
        });
        q.push_back(CoordinatorEvent::Disconnected {
            device_id: DeviceId(1),
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
        });
        q.push_back(CoordinatorEvent::Notification {
            device_id: DeviceId(1),
            handle: ConnectionHandle(2),
            generation: ConnectionGeneration(2),
            frame: vec![0x00, 0x43, 3, 0],
        });
        let mut t = Sec2AsyncTransport::new(Scripted(q), None, 100);
        t.fence
            .retire_terminal((DeviceId(1), ConnectionHandle(1), ConnectionGeneration(1)));
        assert!(matches!(
            t.next_event().await,
            Some(CoordinatorEvent::Connected {
                generation: ConnectionGeneration(2),
                ..
            })
        ));
        // Install an active session on generation 2 and confirm delayed gen-1 echo is suppressed
        // and does NOT clear gen-2's session.
        t.session = Some(Sec2ClientSession::new([0; 16], [0; 16]));
        assert!(matches!(
            t.next_event().await,
            Some(CoordinatorEvent::Notification {
                generation: ConnectionGeneration(2),
                ..
            })
        ));
        assert!(
            t.session.is_some(),
            "delayed close echo from gen 1 must not clear gen 2 session"
        );
    });
}

struct Queue(VecDeque<CoordinatorEvent>);
impl AsyncTransport for Queue {
    async fn dispatch(&mut self, _: Vec<CoordinatorEffect>, _: u64) {}
    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        self.0.pop_front()
    }
}
#[test]
fn astra_old_notification_after_close_echo() {
    let device_id = DeviceId(1);
    let handle = ConnectionHandle(1);
    let generation = ConnectionGeneration(1);
    let mut t = Sec2AsyncTransport::new(
        Queue(VecDeque::from([
            CoordinatorEvent::Disconnected {
                device_id,
                handle,
                generation,
            },
            CoordinatorEvent::Notification {
                device_id,
                handle,
                generation,
                frame: vec![0, 0x40, 0],
            },
        ])),
        Some([0; 16]),
        100,
    );
    t.fence.retire_terminal((device_id, handle, generation));
    t.fence
        .on_connected((device_id, ConnectionHandle(2), ConnectionGeneration(2)));
    t.session = Some(Sec2ClientSession::new([0; 16], [0; 16]));
    let event = futures::executor::block_on(t.next_event());
    assert!(t.session.is_some(), "old notification cleared new session");
    assert!(event.is_none());
}

#[test]
fn od29_a20_handshake_ignores_old_callbacks_on_reused_handle() {
    use crate::coordinator::types::RouteId;
    let device_id = DeviceId(1);
    let handle = ConnectionHandle(1);
    let generation = ConnectionGeneration(3);
    let mut status = vec![0; 19];
    status[..3].copy_from_slice(&[0, 0x54, 2]);
    let q = Queue(VecDeque::from([
        CoordinatorEvent::Connected {
            device_id,
            route_id: RouteId(1),
            handle,
            generation,
        },
        CoordinatorEvent::Disconnected {
            device_id,
            handle,
            generation: ConnectionGeneration(2),
        },
        CoordinatorEvent::Notification {
            device_id,
            handle,
            generation: ConnectionGeneration(1),
            frame: vec![0],
        },
        CoordinatorEvent::Notification {
            device_id,
            handle,
            generation,
            frame: status,
        },
    ]));
    let mut t = Sec2AsyncTransport::new(q, Some([0; 16]), 100);
    for old in [1, 2] {
        t.fence
            .retire_terminal((device_id, handle, ConnectionGeneration(old)));
    }
    assert!(matches!(
        futures::executor::block_on(t.next_event()),
        Some(CoordinatorEvent::Connected {
            generation: ConnectionGeneration(3),
            ..
        })
    ));
}
