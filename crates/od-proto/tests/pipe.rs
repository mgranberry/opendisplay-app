use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack, PipeTransfer,
};

fn base_start_config() -> PipeStartConfig {
    PipeStartConfig {
        flags: wire::PIPE_FLAG_COMPRESSED as u8,
        req_window: 2,
        req_ack_every: 1,
        client_max_frame: 64,
        total_size: 10,
        partial: None,
    }
}

fn start_ack(max_window: u8, max_ack_every: u8, max_frame: u16, resp_flags: u8) -> [u8; 8] {
    let [mf_lo, mf_hi] = max_frame.to_le_bytes();
    [
        0x00,
        0x80,
        1,
        max_window,
        max_ack_every,
        mf_lo,
        mf_hi,
        resp_flags,
    ]
}

fn sack_ack(highest_seen: u8, mask: u32) -> [u8; 7] {
    let [m0, m1, m2, m3] = mask.to_le_bytes();
    [0x00, 0x81, highest_seen, m0, m1, m2, m3]
}

#[test]
fn pipe_successful_partial_transfer_commits_etag_only_on_refresh_complete() {
    let mut pipe = PipeTransfer::new();
    let mut out = [0u8; 128];

    let mut cfg = base_start_config();
    cfg.flags |= wire::PIPE_FLAG_PARTIAL as u8;
    cfg.total_size = 192;
    cfg.partial = Some(PipePartial {
        old_etag: 0x1234_5678,
        x: 8,
        y: 16,
        w: 32,
        h: 24,
    });
    let len = pipe.start(cfg, &mut out).unwrap();
    assert_eq!(len, 24);

    let event = pipe.handle_frame(&start_ack(4, 2, 32, 0x03)).unwrap();
    let PipeEvent::Negotiated(neg) = event else {
        panic!("expected Negotiated");
    };
    assert_eq!(neg.effective_window, 2);
    assert_eq!(neg.effective_ack_every, 1);
    assert_eq!(neg.effective_max_frame, 32);
    assert_eq!(neg.effective_payload_cap, 29);

    let (idx0, l0) = pipe.next_data_frame(b"hello", &mut out).unwrap();
    assert_eq!(idx0.sequence(), 0);
    assert_eq!(&out[..l0], &[0x00, 0x81, 0, b'h', b'e', b'l', b'l', b'o']);

    let (idx1, l1) = pipe.next_data_frame(b"world", &mut out).unwrap();
    assert_eq!(idx1.sequence(), 1);
    assert_eq!(&out[..l1], &[0x00, 0x81, 1, b'w', b'o', b'r', b'l', b'd']);

    // Window is 2, so backpressure blocks a third in-flight frame.
    assert!(!pipe.can_send_new());
    assert!(pipe.next_data_frame(b"!", &mut out).is_err());

    // Cannot send END while chunks are outstanding.
    assert_eq!(
        pipe.encode_end(PipeRefreshMode::Partial, Some(0xdead_beef), &mut out),
        Err(PipeError::ChunksOutstanding)
    );

    // Ack both frames (highest_seen = 1, bit 0 = frame 0).
    let ev = pipe.handle_frame(&sack_ack(1, 0x0000_0001)).unwrap();
    assert!(matches!(ev, PipeEvent::Acked(_)));
    assert!(pipe.all_acked());

    let end_len = pipe
        .encode_end(PipeRefreshMode::Partial, Some(0xdead_beef), &mut out)
        .unwrap();
    assert_eq!(end_len, 7);
    assert_eq!(&out[..end_len], &[0x00, 0x82, 2, 0xde, 0xad, 0xbe, 0xef]);

    assert_eq!(pipe.committed_etag(), None);
    assert_eq!(
        pipe.handle_frame(&[0x00, 0x82]).unwrap(),
        PipeEvent::EndAcked
    );
    assert_eq!(pipe.committed_etag(), None);

    assert_eq!(
        pipe.handle_frame(&[0x00, 0x73]).unwrap(),
        PipeEvent::Complete {
            new_etag: Some(0xdead_beef)
        }
    );
    assert_eq!(pipe.committed_etag(), Some(0xdead_beef));
}

#[test]
fn pipe_dropped_and_reordered_frames_trigger_retransmit() {
    let mut pipe = PipeTransfer::new();
    let mut out = [0u8; 64];

    pipe.start(base_start_config(), &mut out).unwrap();
    pipe.handle_frame(&start_ack(2, 1, 64, 0x01)).unwrap();

    let (idx0, _) = pipe.next_data_frame(b"aa", &mut out).unwrap();
    let (idx1, _) = pipe.next_data_frame(b"bb", &mut out).unwrap();
    assert_eq!(idx0.sequence(), 0);
    assert_eq!(idx1.sequence(), 1);

    // Frame 0 dropped, frame 1 arrived out of order -> highest_seen = 1, mask = 0.
    let ev = pipe.handle_frame(&sack_ack(1, 0)).unwrap();
    let PipeEvent::Acked(update) = ev else {
        panic!("expected Acked");
    };
    assert!(!pipe.all_acked());
    assert_eq!(update.retransmit.len(), 1);
    let missing = update.retransmit.iter().next().unwrap();
    assert_eq!(missing.sequence(), 0);

    let rlen = pipe.retransmit_frame(missing, b"aa", &mut out).unwrap();
    assert_eq!(&out[..rlen], &[0x00, 0x81, 0, b'a', b'a']);

    // Now frame 0 arrives and completes the window.
    pipe.handle_frame(&sack_ack(1, 1)).unwrap();
    assert!(pipe.all_acked());
}

#[test]
fn pipe_partial_validation_rejects_zero_etag_or_empty_rect() {
    let mut pipe = PipeTransfer::new();
    let mut out = [0u8; 64];
    let mut cfg = base_start_config();
    cfg.flags |= wire::PIPE_FLAG_PARTIAL as u8;
    cfg.partial = Some(PipePartial {
        old_etag: 0,
        x: 0,
        y: 0,
        w: 10,
        h: 10,
    });
    assert_eq!(pipe.start(cfg, &mut out), Err(PipeError::InvalidPartial));

    cfg.partial = Some(PipePartial {
        old_etag: 1,
        x: 0,
        y: 0,
        w: 0,
        h: 10,
    });
    assert_eq!(pipe.start(cfg, &mut out), Err(PipeError::InvalidPartial));
}

#[test]
fn pipe_start_nacks_classify_retry_replan_and_terminal() {
    let cases = [
        (0x01, PipeStartNack::BadHeader, PipeDisposition::Terminal),
        (0x02, PipeStartNack::UnknownFlag, PipeDisposition::Terminal),
        (0x03, PipeStartNack::SizeMismatch, PipeDisposition::Terminal),
        (0x05, PipeStartNack::EtagMismatch, PipeDisposition::Replan),
        (
            0x06,
            PipeStartNack::PartialUnsupported,
            PipeDisposition::Replan,
        ),
        (0x07, PipeStartNack::RectInvalid, PipeDisposition::Terminal),
        (0x08, PipeStartNack::NeedsMigration, PipeDisposition::Replan),
        (0x09, PipeStartNack::PanelBusy, PipeDisposition::Retry),
    ];

    for (code, expected_nack, expected_disp) in cases {
        let mut pipe = PipeTransfer::new();
        let mut out = [0u8; 64];
        pipe.start(base_start_config(), &mut out).unwrap();
        let err = pipe.handle_frame(&[0xff, 0x80, code, 0x00]).unwrap_err();
        assert_eq!(err, PipeError::StartRejected(expected_nack, expected_disp));
    }
}

#[test]
fn pipe_refresh_timeout_does_not_commit_etag() {
    let mut pipe = PipeTransfer::new();
    let mut out = [0u8; 64];
    pipe.start(base_start_config(), &mut out).unwrap();
    pipe.handle_frame(&start_ack(2, 1, 64, 0x01)).unwrap();
    pipe.next_data_frame(b"aa", &mut out).unwrap();
    pipe.handle_frame(&sack_ack(0, 0)).unwrap();
    pipe.encode_end(PipeRefreshMode::Full, Some(0x9999_9999), &mut out)
        .unwrap();
    pipe.handle_frame(&[0x00, 0x82]).unwrap();
    assert_eq!(
        pipe.handle_frame(&[0x00, 0x74]),
        Err(PipeError::RefreshTimeout)
    );
    assert_eq!(pipe.committed_etag(), None);
}

#[test]
fn sack_retry_exhaustion_is_terminal_for_direct_pipe_users() {
    let mut pipe = PipeTransfer::new();
    let mut out = [0; 64];
    pipe.start(base_start_config(), &mut out).unwrap();
    pipe.handle_frame(&start_ack(2, 1, 64, 1)).unwrap();
    pipe.next_data_frame(b"a", &mut out).unwrap();
    pipe.next_data_frame(b"b", &mut out).unwrap();
    for _ in 0..6 {
        assert_eq!(pipe.timeout_retransmit().unwrap().len(), 1);
    }
    assert_eq!(
        pipe.handle_frame(&sack_ack(1, 0)),
        Err(PipeError::Sack(
            od_proto::sack::SackError::RetryBudgetExceeded
        ))
    );
    assert_eq!(
        pipe.next_data_frame(b"c", &mut out),
        Err(PipeError::WrongPhase)
    );
    assert_eq!(pipe.timeout_retransmit(), Err(PipeError::WrongPhase));
}
