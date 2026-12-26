//! Deterministic corpus replay, malformed wire input rejection, and PRNG fuzz-style
//! stress tests for `od-proto` (`OD-25`).
//!
//! Replays every seeded fixture under `fuzz/corpus/` directly inside `cargo test`
//! so regressions in wire aliases, FlexTLV/config, Pipe/SACK, Direct fallback,
//! SEC2 record framing, Flex drive sequences, and bounded inflate are caught without
//! requiring `cargo-fuzz` to be installed.

use std::fs;
use std::path::PathBuf;

use od_proto::command::CommandDecoder;
use od_proto::config::{
    decode_config, decode_config_clear_reply, ConfigError, ConfigWriter, FlexEnvelope,
    PacketReader, WriteProgress,
};
use od_proto::config_read::{ChunkSlot, ConfigReader, ReadProgress};
use od_proto::crypto::{
    classify_sec2_d2h_frame, is_always_plaintext_opcode, open_sec2_d2h_with, open_sec2_h2d_with,
    open_sec2_record, seal_sec2_d2h_with, seal_sec2_h2d_with, CryptoBackend, CryptoOpenError,
    DeterministicStubCrypto, KeySlot, Sec2D2hFrameClass, Sec2RecordError,
};
use od_proto::direct::{DirectSecurity, DirectTransfer, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, InflateError,
};
use od_proto::drive_modes::sequence::{
    summarize_sequence, FlexSeqCursor, WindowGeometry, WindowGeometrySelector,
};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::image_upload::{
    EarlyBufferPushError, EarlyNotificationBuffer, ImageUpload, ImageUploadContext,
    ImageUploadRequest, RandomAccessUploadSource, SliceRandomAccess,
};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::lifecycle::{decode_lifecycle_command, decode_lifecycle_reply, LifecycleCommand};
use od_proto::pipe::PipeTransfer;
use od_proto::pipe_receiver::{
    contiguous_sack_mask, PipeReceiveEvent, PipeReceivePhase, PipeReceiver, PipeReceiverConfig,
};
use od_proto::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use od_proto::sack::{acked_indexes, recommended_retry_budget, SackWindow};
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

const ALL_PHASES: [SessionPhase; 6] = [
    SessionPhase::Reply,
    SessionPhase::AuthChallenge,
    SessionPhase::AuthProof,
    SessionPhase::Refresh,
    SessionPhase::FinalDirectData,
    SessionPhase::PipeEnd,
];

const KEY_OPCODES: [u16; 16] = [
    wire::CMD_CONFIG_READ as u16,
    wire::CMD_CONFIG_WRITE as u16,
    wire::CMD_CONFIG_CLEAR as u16,
    wire::CMD_READ_IDENT as u16,
    wire::CMD_READ_MSD as u16,
    wire::CMD_AUTHENTICATE as u16,
    wire::CMD_DIRECT_WRITE_START as u16,
    wire::CMD_DIRECT_WRITE_DATA as u16,
    wire::CMD_DIRECT_WRITE_END as u16,
    wire::CMD_LED_ACTIVATE as u16,
    wire::CMD_PARTIAL_WRITE_START as u16,
    wire::CMD_DRIVE_WRITE_START as u16,
    wire::CMD_PIPE_WRITE_START as u16,
    wire::CMD_PIPE_WRITE_DATA as u16,
    wire::CMD_PIPE_WRITE_END as u16,
    wire::CMD_ACTION_FIRE as u16,
];

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 24) as u8
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = self.next_u8();
        }
    }
}

fn corpus_files(target: &str) -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(target);
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("missing corpus directory {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    assert!(
        !paths.is_empty(),
        "corpus directory {} must not be empty",
        dir.display()
    );
    paths
        .into_iter()
        .map(|p| {
            let name = p
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned();
            let bytes = fs::read(&p).expect("read corpus file");
            (name, bytes)
        })
        .collect()
}

fn split_delimited_frames(mut data: &[u8]) -> Vec<&[u8]> {
    let mut frames = Vec::new();
    while !data.is_empty() && frames.len() < 64 {
        let len = usize::from(data[0]).min(data.len() - 1);
        frames.push(&data[1..1 + len]);
        data = &data[1 + len..];
    }
    frames
}

#[test]
fn replay_corpus_response_aliases_and_exact_assertions() {
    let seeds = corpus_files("fuzz_response_aliases");
    assert!(seeds.len() >= 10);

    for (name, data) in &seeds {
        // Panic-freedom across all decoders, phases, and opcodes.
        let _ = CommandDecoder::decode(data);
        let _ = CommandDecoder::decode_direct(data);
        let _ = CommandDecoder::decode_pipe(data);
        let _ = decode_lifecycle_command(data);
        let _ = decode_config_clear_reply(data);
        let _ = classify_sec2_d2h_frame(data);

        for &phase in &ALL_PHASES {
            for &opcode in &KEY_OPCODES {
                let _ = ResponseDecoder::decode(CommandOpcode(opcode), phase, data);
            }
        }

        // Exact positive & negative semantic assertions for each named seed.
        match name.as_str() {
            "01_ack_73_reply.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x73), SessionPhase::Reply, data),
                    Ok(Response::Ack {
                        opcode: CommandOpcode(0x73),
                        data: &[],
                    })
                );
            }
            "02_refresh_73_success.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x72), SessionPhase::Refresh, data),
                    Ok(Response::RefreshSuccess)
                );
            }
            "03_refresh_74_timeout.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x72), SessionPhase::Refresh, data),
                    Ok(Response::RefreshTimeout)
                );
            }
            "04_auth_required_fe.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x72), SessionPhase::Reply, data),
                    Ok(Response::AuthRequired {
                        opcode: CommandOpcode(0x72),
                    })
                );
                assert_eq!(
                    classify_sec2_d2h_frame(data),
                    Sec2D2hFrameClass::AllowedPlaintext
                );
            }
            "05_nack_frame_too_large_fe.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x72), SessionPhase::Reply, data),
                    Ok(Response::Nack {
                        opcode: CommandOpcode(0x72),
                        data: &[0xFE],
                    })
                );
            }
            "06_integrity_failure_ff.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x72), SessionPhase::Reply, data),
                    Ok(Response::IntegrityFailure {
                        opcode: CommandOpcode(0x72),
                    })
                );
            }
            "07_pipe_data_ack_81.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x82), SessionPhase::PipeEnd, data),
                    Ok(Response::PipeDataAck {
                        highest: 7,
                        mask: 0x1234_5678,
                    })
                );
            }
            "08_auth_challenge_50.bin" => {
                assert!(matches!(
                    ResponseDecoder::decode(CommandOpcode(0x50), SessionPhase::AuthChallenge, data),
                    Ok(Response::AuthChallenge { .. })
                ));
                assert_eq!(
                    ResponseDecoder::decode(CommandOpcode(0x50), SessionPhase::AuthProof, data),
                    Err(DecodeError::InvalidFrame)
                );
            }
            "09_ambiguous_action_fire_fe.bin" => {
                assert_eq!(
                    ResponseDecoder::decode(
                        CommandOpcode(wire::CMD_ACTION_FIRE as u16),
                        SessionPhase::Reply,
                        data,
                    ),
                    Ok(Response::AmbiguousGateOrAck {
                        opcode: CommandOpcode(wire::CMD_ACTION_FIRE as u16),
                        value: 0xFE,
                    })
                );
            }
            "10_sec2_sealed_and_truncated.bin" => {
                assert_eq!(
                    classify_sec2_d2h_frame(data),
                    Sec2D2hFrameClass::Sealed {
                        counter: 1,
                        payload_len: 0,
                    }
                );
                assert_eq!(
                    classify_sec2_d2h_frame(&data[..data.len() - 1]),
                    Sec2D2hFrameClass::TruncatedSealed
                );
            }
            _ => {}
        }
    }
}

#[test]
fn replay_corpus_config_tlv_and_exact_assertions() {
    let seeds = corpus_files("fuzz_config_tlv");
    assert!(seeds.len() >= 6);

    for (name, data) in &seeds {
        let parsed = FlexEnvelope::parse(data);
        let validated = FlexEnvelope::parse_validated(data);
        let _ = decode_config(data);

        let mut staging = [0u8; 4096];
        let mut slots = [ChunkSlot::default(); 64];
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        let mut last_progress = None;
        for frame in split_delimited_frames(data) {
            if let Ok(p) = reader.push(frame) {
                last_progress = Some(p);
            }
        }

        if let Ok(mut writer) = ConfigWriter::new(data) {
            let mut out = [0u8; 256];
            while let Ok(Some(_)) = writer.next_frame(&mut out) {
                let _ = writer.accept_response(&[0x00, wire::CMD_CONFIG_WRITE as u8]);
            }
        }

        match name.as_str() {
            "01_minimal_valid_flex.bin" => {
                let _env = parsed.expect("minimal valid config must parse");
                let mut iter = PacketReader::new(decode_config(data).expect("decode_config"));
                assert_eq!(iter.next_packet(), Ok(None));
            }
            "02_multi_chunk_read.bin" => {
                assert!(
                    matches!(last_progress, Some(ReadProgress::Complete)),
                    "valid single-chunk config read must complete, got {last_progress:?}"
                );
            }
            "03_bad_crc.bin" => {
                assert_eq!(parsed, Err(ConfigError::InvalidCrc));
                assert_eq!(validated, Err(ConfigError::InvalidCrc));
            }
            "04_reserved_bits_version.bin" => {
                assert_eq!(parsed, Err(ConfigError::UnsupportedVersion));
            }
            "05_extended_tlv_record.bin" => {
                let _env = parsed.expect("unknown extended TLV must parse forward-compatibly");
                let mut iter = PacketReader::new(decode_config(data).expect("decode_config"));
                assert!(iter.next_packet().expect("first packet").is_some());
                assert_eq!(iter.next_packet(), Ok(None));
            }
            "06_truncated_tlv.bin" => {
                assert!(parsed.is_err(), "truncated TLV must be rejected");
            }
            _ => {}
        }
    }
}

#[test]
fn replay_corpus_pipe_sack_and_exact_assertions() {
    let seeds = corpus_files("fuzz_pipe_sack");
    assert!(seeds.len() >= 6);

    for (name, data) in &seeds {
        let cfg = PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 16,
            max_window: 8,
            max_ack_every: 4,
            max_frame: 244,
            supports_selective_repeat: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: Some(0x1122_3344),
        };
        let mut rx = PipeReceiver::new(cfg).expect("valid pipe config");
        let mut inflater = BoundedZlibInflater::new();
        let mut reorder = [0u8; 8 * 244];
        let mut reply = [0u8; 64];
        let mut written = Vec::new();
        let mut last_event = None;
        let mut saw_refresh = false;

        for frame in split_delimited_frames(data) {
            if let Ok(outcome) = rx.handle_frame::<_, ()>(
                frame,
                &mut inflater,
                &mut reorder,
                &mut reply,
                |offset, chunk| {
                    let end = offset as usize + chunk.len();
                    if written.len() < end {
                        written.resize(end, 0);
                    }
                    written[offset as usize..end].copy_from_slice(chunk);
                    Ok(())
                },
            ) {
                if matches!(
                    outcome.event,
                    PipeReceiveEvent::RefreshRequested { .. }
                        | PipeReceiveEvent::AutoCommitRefreshRequested
                ) {
                    saw_refresh = true;
                }
                last_event = Some(outcome.event);
            }
        }

        let mut tx = PipeTransfer::new();
        let _ = tx.handle_frame(data);

        match name.as_str() {
            "01_pipe_start_valid.bin" => {
                assert_eq!(rx.phase(), PipeReceivePhase::Receiving);
                assert!(matches!(last_event, Some(PipeReceiveEvent::Started { .. })));
            }
            "02_pipe_data_sequence.bin" | "03_pipe_data_ooo_sr.bin" => {
                assert_eq!(written, b"ABCDEFGHIJKLMNOP");
                assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);
                assert!(saw_refresh, "expected refresh transition for {name}");
            }
            "04_pipe_sack_rollover_bytes.bin" => {
                let highest = data[0];
                let mask = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                let acked: Vec<_> = acked_indexes(highest, mask, 254).collect();
                assert!(!acked.is_empty());
            }
            "06_malformed_pipe_header.bin" => {
                assert_eq!(rx.phase(), PipeReceivePhase::Idle);
            }
            _ => {}
        }
    }
}

#[test]
fn replay_corpus_direct_fallback_and_exact_assertions() {
    let seeds = corpus_files("fuzz_direct_fallback");
    assert!(seeds.len() >= 6);

    for (name, data) in &seeds {
        let cfg = DirectReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 32,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: Some(0xA5A5_5A5A),
        };
        let mut rx = DirectReceiver::new(cfg).expect("valid direct config");
        let mut inflater = BoundedZlibInflater::new();
        let mut reply = [0u8; 64];
        let mut written = Vec::new();
        let mut last_event = None;

        for frame in split_delimited_frames(data) {
            if let Ok(outcome) =
                rx.handle_frame::<_, ()>(frame, &mut inflater, &mut reply, |offset, chunk| {
                    let end = offset as usize + chunk.len();
                    if written.len() < end {
                        written.resize(end, 0);
                    }
                    written[offset as usize..end].copy_from_slice(chunk);
                    Ok(())
                })
            {
                last_event = Some(outcome.event);
            }
        }

        let mut direct = DirectTransfer::new();
        let _ = direct.handle_frame(data);

        let raw_payload = [0xAAu8; 512];
        let mut source = RandomAccessUploadSource::new(SliceRandomAccess {
            raw: Some(&raw_payload),
            compressed: None,
        });
        let req = ImageUploadRequest {
            kind: UpdateKind::Full,
            width: 64,
            height: 64,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: Some(0x0102_0304),
            compression: CompressionPolicy::PreferCompressed,
            uncompressed_size: 512,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: true,
                is_1bpp: true,
            },
            true,
            244,
            DirectSecurity::Plaintext,
            4,
        );
        let mut upload = ImageUpload::new(req, ctx).expect("valid image upload");
        let mut early = EarlyNotificationBuffer::<8, 32>::new();
        for frame in split_delimited_frames(data) {
            let _ = early.push(od_proto::obligations::TransferGen::new(0), frame);
            let _ = upload.on_notification(frame, &mut source);
        }

        if name == "01_direct_start_uncompressed.bin" {
            assert_eq!(written, vec![0x55u8; 32]);
            assert!(matches!(
                last_event,
                Some(DirectReceiveEvent::RefreshRequested { .. })
            ));
        }
    }
}

#[test]
fn prng_fuzz_wire_decoders_config_pipe_direct_and_inflate() {
    let mut rng = Rng::new(0x0D25_F022_C049_1234);
    let mut buf = [0u8; 128];

    // 1. Wire command/response/lifecycle/SEC2 classification fuzzing.
    for iter in 0..512usize {
        let len = (rng.next_u64() as usize) % (buf.len() + 1);
        rng.fill(&mut buf[..len]);
        let frame = &buf[..len];

        let _ = CommandDecoder::decode(frame);
        let _ = decode_lifecycle_command(frame);
        let _ = decode_config_clear_reply(frame);
        let _ = classify_sec2_d2h_frame(frame);
        let phase = ALL_PHASES[iter % ALL_PHASES.len()];
        let opcode = CommandOpcode(KEY_OPCODES[iter % KEY_OPCODES.len()]);
        let _ = ResponseDecoder::decode(opcode, phase, frame);
        let _ = decode_lifecycle_reply(LifecycleCommand::Reboot, frame);
        let _ = FlexEnvelope::parse(frame);
        let _ = FlexEnvelope::parse_validated(frame);
        let _ = summarize_sequence(frame);
    }

    // 2. SACK window & rollover fuzzing.
    for iter in 0..256usize {
        let highest = rng.next_u8();
        let mask = rng.next_u64() as u32;
        let base = 240u32 + u32::from(rng.next_u8() % 32);
        let count = acked_indexes(highest, mask, base).count();
        assert!(count <= 33);

        let window_limit = (rng.next_u8() % 32).max(1);
        let retry_budget = recommended_retry_budget(64, window_limit).unwrap_or(8);
        let mut win = SackWindow::new(window_limit, retry_budget).expect("valid sack window");
        let _ = win.apply_sack(highest, mask, iter % 2 == 0);
    }
    assert_eq!(contiguous_sack_mask(0), 0);
    assert_eq!(contiguous_sack_mask(1), 0);
    assert_eq!(contiguous_sack_mask(2), 1);
    assert_eq!(contiguous_sack_mask(33), u32::MAX);
    assert_eq!(contiguous_sack_mask(64), u32::MAX);

    // 3. Untrusted BoundedZlibInflater (push_chunk + inflate_raw) fuzzing.
    let mut inf = BoundedZlibInflater::new();
    let mut out = [0u8; 64];
    for _ in 0..256 {
        let len = (rng.next_u64() as usize) % 64;
        rng.fill(&mut buf[..len]);
        let _ = inf.inflate_raw(&buf[..len], &mut out);

        inf.begin(64).expect("begin");
        assert!(inf.is_active());
        for c in buf[..len].chunks(5) {
            match inf.push_chunk(c, &mut out) {
                Ok(step) => {
                    assert!(step.consumed <= c.len());
                    assert!(step.produced <= out.len());
                }
                Err(_) => break,
            }
        }
        let _ = inf.finish_chunk(&mut out);
    }

    // Explicit malformed RFC 1950 / RFC 1951 negative cases.
    // BTYPE == 0b11 (reserved) after valid CINFO=1 header (0x18, 0x19).
    let btype3 = [0x18u8, 0x19, 0x07, 0x00, 0x00, 0x00, 0x00, 0x01];
    inf.begin(16).expect("begin");
    assert_eq!(
        inf.push_chunk(&btype3, &mut out),
        Err(InflateError::CorruptStream)
    );

    // Stored block with LEN != !NLEN.
    let bad_nlen = [0x18u8, 0x19, 0x01, 0x02, 0x00, 0x00, 0x00, 0xAA, 0xBB];
    inf.begin(2).expect("begin");
    assert_eq!(
        inf.push_chunk(&bad_nlen, &mut out),
        Err(InflateError::CorruptStream)
    );
}

#[test]
fn sec2_record_layer_roundtrip_replay_and_error_paths() {
    let mut crypto = DeterministicStubCrypto::new(0x0D25_5EC2_0001);
    let mut tx_h2d = 0u32;
    let mut rx_h2d = 0u32;
    let mut sealed = [0u8; 64];
    let mut opened = [0u8; 64];

    // H2D round-trip + replay rejection + tag tampering + backend error.
    let cmd = [0x00u8, wire::CMD_DIRECT_WRITE_END as u8, 0x01, 0x02, 0x03];
    let n = seal_sec2_h2d_with(&cmd, &mut sealed, &mut tx_h2d, |nonce, aad, buf, tag| {
        crypto.seal_in_place(KeySlot(0), nonce, aad, buf, tag)
    })
    .expect("seal h2d");
    assert_eq!(tx_h2d, 1);

    // Tampered tag must fail authentication without advancing rx_h2d.
    let mut tampered = sealed;
    tampered[n - 1] ^= 0xFF;
    assert_eq!(
        open_sec2_h2d_with(
            &tampered[..n],
            &mut opened,
            &mut rx_h2d,
            |nonce, aad, buf, tag| crypto.open_in_place(KeySlot(0), nonce, aad, buf, tag)
        ),
        Err(Sec2RecordError::AuthenticationFailed)
    );
    assert_eq!(rx_h2d, 0);

    // Valid open succeeds and advances rx_h2d.
    let m = open_sec2_h2d_with(
        &sealed[..n],
        &mut opened,
        &mut rx_h2d,
        |nonce, aad, buf, tag| crypto.open_in_place(KeySlot(0), nonce, aad, buf, tag),
    )
    .expect("open h2d");
    assert_eq!(&opened[..m], &cmd);
    assert_eq!(rx_h2d, 1);

    // Replaying same counter must fail with ReplayCounter before touching crypto.
    assert_eq!(
        open_sec2_h2d_with::<()>(&sealed[..n], &mut opened, &mut rx_h2d, |_, _, _, _| {
            panic!("backend must not be called on replay")
        }),
        Err(Sec2RecordError::ReplayCounter)
    );

    // Short frame and u32::MAX counter exhaustion.
    assert_eq!(
        seal_sec2_h2d_with(&[0x00], &mut sealed, &mut tx_h2d, |_, _, _, _| {
            Ok::<(), ()>(())
        }),
        Err(Sec2RecordError::InvalidFrame)
    );
    let mut maxed = u32::MAX - 1;
    assert_eq!(
        seal_sec2_h2d_with(&cmd, &mut sealed, &mut maxed, |_, _, _, _| Ok::<(), ()>(())),
        Err(Sec2RecordError::ReplayCounter)
    );

    // D2H round-trip via seal_sec2_d2h_with + open_sec2_record + backend error propagation.
    let mut tx_d2h = 0u32;
    let mut rx_d2h = 0u32;
    let reply = [0x00u8, 0x72, 0xAA];
    let dn = seal_sec2_d2h_with(&reply, &mut sealed, &mut tx_d2h, |nonce, aad, buf, tag| {
        crypto.seal_in_place(KeySlot(1), nonce, aad, buf, tag)
    })
    .expect("seal d2h");
    assert_eq!(tx_d2h, 1);
    assert_eq!(
        classify_sec2_d2h_frame(&sealed[..dn]),
        Sec2D2hFrameClass::Sealed {
            counter: 1,
            payload_len: reply.len(),
        }
    );

    let dm = open_sec2_record(
        &mut crypto,
        KeySlot(1),
        &sealed[..dn],
        &mut opened,
        &mut rx_d2h,
    )
    .expect("open d2h");
    assert_eq!(&opened[..dm], &reply);
    assert_eq!(rx_d2h, 1);

    assert_eq!(
        open_sec2_d2h_with(&sealed[..dn], &mut opened, &mut 0u32, |_, _, _, _| {
            Err(CryptoOpenError::Backend(42u8))
        }),
        Err(Sec2RecordError::Backend(42u8))
    );

    // Always-plaintext allow-list & frame classification boundaries.
    assert!(is_always_plaintext_opcode(wire::CMD_READ_IDENT as u16));
    assert!(is_always_plaintext_opcode(wire::CMD_SEC_AUTH as u16));
    assert!(!is_always_plaintext_opcode(
        wire::CMD_DIRECT_WRITE_START as u16
    ));
    assert_eq!(
        classify_sec2_d2h_frame(&[]),
        Sec2D2hFrameClass::UnexpectedUnsealed
    );
    assert_eq!(
        classify_sec2_d2h_frame(&[0x00, wire::CMD_READ_IDENT as u8]),
        Sec2D2hFrameClass::AllowedPlaintext
    );
    assert_eq!(
        classify_sec2_d2h_frame(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]),
        Sec2D2hFrameClass::UnexpectedUnsealed
    );
}

#[test]
fn drive_mode_sequence_and_early_notification_buffer_coverage() {
    // Exercise all 8 WindowGeometry selectors across div8/mirror/hi_byte combinations.
    let rect = PartialRect {
        x: 16,
        y: 24,
        w: 128,
        h: 96,
    };
    let selectors = [
        WindowGeometrySelector::RectX,
        WindowGeometrySelector::RectXEnd,
        WindowGeometrySelector::RectY,
        WindowGeometrySelector::RectYEnd,
        WindowGeometrySelector::DisplayWidthMinus1,
        WindowGeometrySelector::DisplayHeightMinus1,
        WindowGeometrySelector::RectWidth,
        WindowGeometrySelector::RectHeight,
    ];
    for selector in selectors {
        for div8 in [false, true] {
            for mirror in [false, true] {
                for hi_byte in [false, true] {
                    let g = WindowGeometry {
                        selector,
                        div8,
                        mirror,
                        hi_byte,
                    };
                    let _ = g.eval(400, 300, rect);
                }
            }
        }
    }

    // Exercise FlexSeqCursor over simple command bytes and empty slice.
    let mut empty = FlexSeqCursor::new(&[]);
    assert_eq!(empty.next_step(), Ok(None));
    assert!(empty.remaining().is_empty());

    // Exercise EarlyNotificationBuffer capacity, oversized frame, and epoch pruning.
    let mut early = EarlyNotificationBuffer::<2, 8>::new();
    let e1 = od_proto::obligations::TransferGen::new(1);
    let e2 = od_proto::obligations::TransferGen::new(2);
    assert_eq!(
        early.push(e1, &[0u8; 9]),
        Err(EarlyBufferPushError::FrameTooLarge)
    );
    assert_eq!(early.push(e1, &[0x00, 0x80]), Ok(()));
    assert_eq!(early.push(e2, &[0x00, 0x81]), Ok(()));
    assert_eq!(
        early.push(e2, &[0x00, 0x82]),
        Err(EarlyBufferPushError::QueueFull)
    );
    assert_eq!(early.len(), 2);
    early.prune_stale_epochs(e2);
    assert_eq!(early.len(), 1);
    early.clear();
    assert!(early.is_empty());

    // Exercise decode_config_clear_reply positive & negative branches.
    assert_eq!(
        decode_config_clear_reply(&[0x00, wire::CMD_CONFIG_CLEAR as u8]),
        Ok(WriteProgress::Complete)
    );
    assert_eq!(
        decode_config_clear_reply(&[0x00, wire::CMD_CONFIG_CLEAR as u8, 0xFE]),
        Ok(WriteProgress::AuthenticationRequired)
    );
    assert_eq!(
        decode_config_clear_reply(&[0x00, wire::CMD_CONFIG_CLEAR as u8, 0xFF]),
        Ok(WriteProgress::IntegrityFailure)
    );
    assert_eq!(
        decode_config_clear_reply(&[0xFF, wire::CMD_CONFIG_CLEAR as u8, 0x05]),
        Ok(WriteProgress::Rejected {
            opcode: wire::CMD_CONFIG_CLEAR as u16,
            details: &[0x05],
        })
    );
}
