//! OD-29 transport contracts. No cryptographic operations are under test.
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
