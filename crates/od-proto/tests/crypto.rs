use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, DeterministicStubCrypto, KeySlot, StubCryptoError,
    CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN, TRANSCRIPT_MAC_LEN,
};

#[test]
fn deterministic_stub_random_seal_open_and_error_propagation() {
    let mut a = DeterministicStubCrypto::new(0x1234_5678);
    let mut b = DeterministicStubCrypto::new(0x1234_5678);
    let mut r1 = [0u8; 16];
    let mut r2 = [0u8; 16];
    a.fill_random(&mut r1).unwrap();
    b.fill_random(&mut r2).unwrap();
    assert_eq!(r1, r2);
    let mut mac1 = [0; TRANSCRIPT_MAC_LEN];
    let mut mac2 = [0; TRANSCRIPT_MAC_LEN];
    a.transcript_mac(KeySlot(2), b"fixed transcript", &mut mac1)
        .unwrap();
    b.transcript_mac(KeySlot(2), b"fixed transcript", &mut mac2)
        .unwrap();
    assert_eq!(mac1, mac2);

    let nonce = [0x01u8; CRYPTO_NONCE_LEN];
    let aad = b"session-aad";
    let mut buf = *b"hello opendisplay";
    let mut tag = [0u8; CRYPTO_TAG_LEN];

    a.seal_in_place(KeySlot(2), &nonce, aad, &mut buf, &mut tag)
        .unwrap();
    assert_ne!(&buf, b"hello opendisplay");

    // Tampered tag fails authentication.
    let mut bad_tag = tag;
    bad_tag[0] ^= 1;
    assert_eq!(
        a.open_in_place(KeySlot(2), &nonce, aad, &mut buf, &bad_tag),
        Err(CryptoOpenError::AuthenticationFailed)
    );

    // Valid tag decrypts in place.
    a.open_in_place(KeySlot(2), &nonce, aad, &mut buf, &tag)
        .unwrap();
    assert_eq!(&buf, b"hello opendisplay");

    // RNG failure propagates.
    a.fail_rng = true;
    assert_eq!(a.fill_random(&mut r1), Err(StubCryptoError::RngUnavailable));
}

#[test]
fn session_seals_requests_and_reports_secure_reply_outcomes() {
    use od_proto::crypto::{CryptoSessionOutcome, SecureNotificationResult};
    use od_proto::generated::wire_constants as wire;
    use od_proto::response::SessionPhase;
    use od_proto::session::{
        PollResult, ReplyMode, Request, Sec2Notification, SecureStartError, Session, TransportEvent,
    };

    let mut tx = [0; 32];
    let mut reply = [0; 32];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut crypto = DeterministicStubCrypto::new(5);
    let key_slot = KeySlot(3);
    let request_frame = [0, wire::CMD_CONFIG_CLEAR as u8, 0xaa];
    let request = Request {
        frame: &request_frame,
        phase: SessionPhase::Reply,
        mode: ReplyMode::Single,
        send_at: 0,
        deadline: 100,
    };
    crypto.fail_seal = true;
    assert_eq!(
        session.start_sec2(&mut crypto, key_slot, 7, request),
        Err(SecureStartError::Backend(
            StubCryptoError::BackendUnavailable
        ))
    );
    assert_eq!(session.poll(0), PollResult::Idle);
    crypto.fail_seal = false;
    // Counter 7 is retired because seal_in_place was attempted, even though the
    // stub reports an engine error. Use counter 8 for the retry.
    let operation = session
        .start_sec2(&mut crypto, key_slot, 8, request)
        .unwrap();
    let sealed = match session.poll(0) {
        PollResult::Transmit { frame, .. } => frame.to_vec(),
        other => panic!("expected transmit, got {other:?}"),
    };
    let mut expected_ciphertext = [0xaa];
    let mut expected_tag = [0; CRYPTO_TAG_LEN];
    let mut independent_backend = DeterministicStubCrypto::new(99);
    independent_backend
        .seal_in_place(
            key_slot,
            &[0x48, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[2, 0, wire::CMD_CONFIG_CLEAR as u8],
            &mut expected_ciphertext,
            &mut expected_tag,
        )
        .unwrap();
    let mut expected_frame = vec![0, wire::CMD_CONFIG_CLEAR as u8, 8, 0, 0, 0];
    expected_frame.extend_from_slice(&expected_ciphertext);
    expected_frame.extend_from_slice(&expected_tag);
    assert_eq!(sealed, expected_frame);
    session.on_event(operation, 1, TransportEvent::Sent);
    assert_eq!(
        session.on_event(
            operation,
            1,
            TransportEvent::Notification(&[0, wire::CMD_CONFIG_CLEAR as u8, 0x42])
        ),
        od_proto::session::EventResult::Rejected(
            od_proto::response::DecodeError::UnexpectedResponse
        )
    );

    let plaintext = [wire::RESP_ACK as u8, wire::CMD_CONFIG_CLEAR as u8, 0x42];
    let counter = 9u32;
    let nonce = [0x44, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let aad = [2, 0xe5];
    let mut ciphertext = plaintext;
    let mut tag = [0; CRYPTO_TAG_LEN];
    crypto
        .seal_in_place(key_slot, &nonce, &aad, &mut ciphertext, &mut tag)
        .unwrap();
    let mut notification = vec![wire::OD_SEC2_SEALED_STATUS as u8];
    notification.extend_from_slice(&counter.to_le_bytes());
    notification.extend_from_slice(&ciphertext);
    notification.extend_from_slice(&tag);
    let mut receive_counter = 0;
    let mut plaintext_scratch = [0; 32];
    assert!(matches!(
        session.on_sec2_notification(
            &mut crypto,
            operation,
            2,
            Sec2Notification {
                key_slot,
                frame: &notification,
                plaintext_scratch: &mut plaintext_scratch,
                last_accepted_counter: &mut receive_counter,
            }
        ),
        SecureNotificationResult::Notification(_)
    ));
    assert_eq!(receive_counter, 9);
    assert_eq!(
        session.on_sec2_notification(
            &mut crypto,
            operation,
            3,
            Sec2Notification {
                key_slot,
                frame: &notification,
                plaintext_scratch: &mut plaintext_scratch,
                last_accepted_counter: &mut receive_counter,
            }
        ),
        SecureNotificationResult::Rejected(od_proto::response::DecodeError::ReplayCounter)
    );
    let mut second_bad_record = notification.clone();
    second_bad_record[1] = 10;
    let last_tag_byte = second_bad_record.len() - 1;
    second_bad_record[last_tag_byte] ^= 1;
    assert_eq!(
        session.on_sec2_notification(
            &mut crypto,
            operation,
            3,
            Sec2Notification {
                key_slot,
                frame: &second_bad_record,
                plaintext_scratch: &mut plaintext_scratch,
                last_accepted_counter: &mut receive_counter,
            }
        ),
        SecureNotificationResult::Crypto(CryptoSessionOutcome::AuthenticationFailed)
    );
    assert_eq!(receive_counter, 9);
    let late_plaintext = [wire::RESP_NACK as u8, wire::CMD_CONFIG_CLEAR as u8, 0x77];
    let mut late_ciphertext = late_plaintext;
    let mut late_tag = [0; CRYPTO_TAG_LEN];
    crypto
        .seal_in_place(
            key_slot,
            &[0x44, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[2, 0xe5],
            &mut late_ciphertext,
            &mut late_tag,
        )
        .unwrap();
    let mut late_record = vec![0xe5, 10, 0, 0, 0];
    late_record.extend_from_slice(&late_ciphertext);
    late_record.extend_from_slice(&late_tag);
    assert_eq!(
        session.on_sec2_notification(
            &mut crypto,
            operation,
            3,
            Sec2Notification {
                key_slot,
                frame: &late_record,
                plaintext_scratch: &mut plaintext_scratch,
                last_accepted_counter: &mut receive_counter,
            }
        ),
        SecureNotificationResult::Ignored
    );
    assert_eq!(receive_counter, 10);
    assert_eq!(
        session.poll(3),
        PollResult::Complete {
            operation,
            outcome: od_proto::session::Outcome::Reply(&plaintext)
        }
    );

    // Failed authentication and engine faults remain explicit and do not become
    // ordinary protocol replies or false device rejections.
    let retry = session
        .start_sec2(
            &mut crypto,
            key_slot,
            9,
            Request {
                send_at: 3,
                ..request
            },
        )
        .unwrap();
    let _ = session.poll(3);
    session.on_event(retry, 4, TransportEvent::Sent);
    let invalid = [
        wire::OD_SEC2_SEALED_STATUS as u8,
        10,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    crypto.fail_open = true;
    assert_eq!(
        session.on_sec2_notification(
            &mut crypto,
            retry,
            5,
            Sec2Notification {
                key_slot,
                frame: &invalid,
                plaintext_scratch: &mut plaintext_scratch,
                last_accepted_counter: &mut 9,
            }
        ),
        SecureNotificationResult::Crypto(CryptoSessionOutcome::AuthenticationFailed)
    );
    crypto.fail_open = false;
    crypto.fail_backend = true;
    assert_eq!(
        session.on_sec2_notification(
            &mut crypto,
            retry,
            6,
            Sec2Notification {
                key_slot,
                frame: &invalid,
                plaintext_scratch: &mut plaintext_scratch,
                last_accepted_counter: &mut 9,
            }
        ),
        SecureNotificationResult::Crypto(CryptoSessionOutcome::BackendError(
            StubCryptoError::BackendUnavailable
        ))
    );
    assert_eq!(
        session.on_event(
            retry,
            7,
            TransportEvent::Notification(&[0, wire::CMD_CONFIG_CLEAR as u8, 0xfe])
        ),
        od_proto::session::EventResult::Applied
    );
    assert_eq!(
        session.poll(7),
        PollResult::Complete {
            operation: retry,
            outcome: od_proto::session::Outcome::SecureSessionGone
        }
    );
    let oversize = session
        .start_sec2(
            &mut crypto,
            key_slot,
            10,
            Request {
                send_at: 8,
                ..request
            },
        )
        .unwrap();
    let _ = session.poll(8);
    session.on_event(oversize, 9, TransportEvent::Sent);
    assert_eq!(
        session.on_event(
            oversize,
            10,
            TransportEvent::Notification(&[
                wire::RESP_NACK as u8,
                wire::CMD_CONFIG_CLEAR as u8,
                wire::RESP_AUTH_REQUIRED as u8
            ])
        ),
        od_proto::session::EventResult::Applied
    );
    assert_eq!(
        session.poll(10),
        PollResult::Complete {
            operation: oversize,
            outcome: od_proto::session::Outcome::SecureFailure(
                od_proto::session::SecureFailure::Oversize
            )
        }
    );
    let engine_failure = session
        .start_sec2(
            &mut crypto,
            key_slot,
            11,
            Request {
                send_at: 11,
                ..request
            },
        )
        .unwrap();
    let _ = session.poll(11);
    session.on_event(engine_failure, 12, TransportEvent::Sent);
    assert_eq!(
        session.on_event(
            engine_failure,
            13,
            TransportEvent::Notification(&[
                wire::RESP_NACK as u8,
                wire::CMD_CONFIG_CLEAR as u8,
                0,
                0
            ])
        ),
        od_proto::session::EventResult::Applied
    );
    assert_eq!(
        session.poll(13),
        PollResult::Complete {
            operation: engine_failure,
            outcome: od_proto::session::Outcome::SecureFailure(
                od_proto::session::SecureFailure::CryptoEngine
            )
        }
    );
    assert_eq!(TRANSCRIPT_MAC_LEN, 16);
}
