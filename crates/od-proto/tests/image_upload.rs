//! Route-independent integration, source-contract, and boundary tests for `ImageUpload` (`OD-114`).
//!
//! Note: `run_client` drives every transfer path (raw Direct, compressed Direct with refusal,
//! Direct 1-bpp partial, Pipe full automatic commit, Pipe compressed under GBN and SR, and
//! Pipe 1-bpp partial) without importing `UploadPath` or branching on protocol opcodes.

use od_proto::command::{Command, CommandDecoder};
use od_proto::direct::{DirectSecurity, PartialNack, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceivePhase, DirectReceiver, DirectReceiverConfig,
};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants as wire;
use od_proto::image_upload::{
    EarlyNotificationBuffer, ImageUpload, ImageUploadContext, ImageUploadError, ImageUploadFailure,
    ImageUploadInitError, ImageUploadRequest, NonSeekableUploadGenerator, NotificationGate,
    PhaseTimerEffect, RandomAccessBytes, RandomAccessSourceState, RandomAccessUploadSource,
    SequentialUploadSource, SliceUploadSource, UploadCompletion, UploadPoll, UploadSource,
    UploadSourceError, UploadTimeoutKind, UploadWait,
};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{
    PipeReceiveEvent, PipeReceivePhase, PipeReceiver, PipeReceiverConfig,
};
use od_proto::pipe_sender::PullChunk;
use od_proto::upload_policy::{
    CompressionPolicy, UpdateKind, UploadBaseline, UploadEncoding, UploadPolicyError,
};

/// Build a valid `CINFO = 1` (512-byte window, `CMF = 0x18`, `FLG = 0x19`) stored-block zlib
/// payload accepted by `BoundedZlibInflater` without external compression crates.
fn zlib_stored_cinfo1(raw: &[u8]) -> Vec<u8> {
    assert!(raw.len() <= u16::MAX as usize);
    let len = raw.len() as u16;
    let nlen = !len;
    let mut out = Vec::with_capacity(2 + 5 + raw.len() + 4);
    out.push(0x18);
    out.push(0x19); // (0x18 << 8 | 0x19) = 6169 = 199 * 31
    out.push(0x01); // BFINAL=1, BTYPE=00 (stored)
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&nlen.to_le_bytes());
    out.extend_from_slice(raw);

    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in raw {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    let adler = (s2 << 16) | s1;
    out.extend_from_slice(&adler.to_be_bytes());
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DecodedWireCmd {
    DirectStart {
        compressed: bool,
    },
    PartialStart {
        compressed: bool,
        rect: PartialRect,
        old_etag: u32,
        new_etag: u32,
    },
    DirectData {
        len: usize,
    },
    DirectEnd {
        refresh: u8,
        etag: Option<u32>,
    },
    PipeStart {
        flags: u8,
        total_size: u32,
        partial: bool,
    },
    PipeData {
        seq: u8,
        len: usize,
    },
    PipeEnd {
        refresh: u8,
        etag: Option<u32>,
    },
}

/// Real device endpoint pairing `DirectReceiver` + `PipeReceiver` + `BoundedZlibInflater`
/// with a simulated loss/refusal/early-reply transport schedule.
struct DevicePeer {
    direct: DirectReceiver,
    pipe: PipeReceiver,
    inflater: BoundedZlibInflater,
    reorder: Vec<u8>,
    sink: Vec<u8>,
    wire_log: Vec<DecodedWireCmd>,
    /// Drop the N-th `CMD_PIPE_WRITE_DATA` packet arriving on the wire (0-indexed arrival count).
    drop_pipe_data_arrivals: Vec<usize>,
    pipe_data_arrivals: usize,
    /// Force legacy `[0xFF, 0xFF]` refusal on the first compressed Direct START.
    inject_legacy_refusal_once: bool,
    /// Deliver device notifications *before* the host's local write completion callback!
    deliver_replies_before_write_complete: bool,
}

impl DevicePeer {
    #[allow(clippy::too_many_arguments)]
    fn new(
        width: u16,
        height: u16,
        frame_bytes: u32,
        supports_pipe: bool,
        supports_compression: bool,
        supports_partial: bool,
        is_1bpp: bool,
        selective_repeat: bool,
        max_frame: u16,
        initial_etag: Option<u32>,
    ) -> Self {
        let direct = DirectReceiver::new(DirectReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes: frame_bytes,
            supports_compression,
            supports_partial,
            is_1bpp,
            initial_etag,
        })
        .expect("direct rx");
        let pipe = PipeReceiver::new(PipeReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes: frame_bytes,
            max_window: 8,
            max_ack_every: 4,
            max_frame,
            supports_selective_repeat: selective_repeat,
            supports_compression,
            supports_partial,
            is_1bpp,
            initial_etag,
        })
        .expect("pipe rx");
        let _ = supports_pipe;
        Self {
            direct,
            pipe,
            inflater: BoundedZlibInflater::new(),
            reorder: vec![0u8; 32 * usize::from(max_frame)],
            sink: Vec::new(),
            wire_log: Vec::new(),
            drop_pipe_data_arrivals: Vec::new(),
            pipe_data_arrivals: 0,
            inject_legacy_refusal_once: false,
            deliver_replies_before_write_complete: false,
        }
    }

    fn reset_for_next_transfer(&mut self) {
        self.direct.reset();
        self.pipe.reset();
        self.sink.clear();
        self.wire_log.clear();
        self.pipe_data_arrivals = 0;
    }

    fn record_decoded_cmd(&mut self, frame: &[u8]) {
        assert!(frame.len() >= 2 && frame[0] == 0x00);
        match u32::from(frame[1]) {
            wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_DIRECT_WRITE_DATA
            | wire::CMD_DIRECT_WRITE_END => {
                match CommandDecoder::decode_direct(frame).expect("valid direct cmd") {
                    Command::DirectWriteStart(s) => {
                        let compressed = !matches!(s, od_proto::command::DirectStart::Bare);
                        self.wire_log
                            .push(DecodedWireCmd::DirectStart { compressed });
                    }
                    Command::PartialWriteStart { config, .. } => {
                        self.wire_log.push(DecodedWireCmd::PartialStart {
                            compressed: (config.flags & 0x01) != 0,
                            rect: PartialRect {
                                x: config.x,
                                y: config.y,
                                w: config.w,
                                h: config.h,
                            },
                            old_etag: config.old_etag,
                            new_etag: config.new_etag,
                        });
                    }
                    Command::DirectWriteData(chunk) => {
                        self.wire_log
                            .push(DecodedWireCmd::DirectData { len: chunk.len() });
                    }
                    Command::DirectWriteEnd(end) => {
                        self.wire_log.push(DecodedWireCmd::DirectEnd {
                            refresh: end.refresh as u8,
                            etag: end.new_etag,
                        });
                    }
                    other => panic!("unexpected direct command {other:?}"),
                }
            }
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END => {
                match CommandDecoder::decode_pipe(frame).expect("valid pipe cmd") {
                    Command::PipeWriteStart(cfg) => {
                        self.wire_log.push(DecodedWireCmd::PipeStart {
                            flags: cfg.flags,
                            total_size: cfg.total_size,
                            partial: cfg.partial.is_some(),
                        });
                    }
                    Command::PipeWriteData { seq, data } => {
                        self.wire_log.push(DecodedWireCmd::PipeData {
                            seq,
                            len: data.len(),
                        });
                    }
                    Command::PipeWriteEnd { refresh, new_etag } => {
                        self.wire_log.push(DecodedWireCmd::PipeEnd {
                            refresh: refresh as u8,
                            etag: new_etag,
                        });
                    }
                    other => panic!("unexpected pipe command {other:?}"),
                }
            }
            other => panic!("unexpected opcode 0x{other:02x}"),
        }
    }

    fn receive_frame(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        self.record_decoded_cmd(frame);
        let op = u32::from(frame[1]);
        let mut replies = Vec::new();

        if matches!(
            op,
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END
        ) {
            if op == wire::CMD_PIPE_WRITE_DATA {
                let arrival = self.pipe_data_arrivals;
                self.pipe_data_arrivals += 1;
                if self.drop_pipe_data_arrivals.contains(&arrival) {
                    return replies;
                }
            }
            if op == wire::CMD_PIPE_WRITE_START
                && matches!(
                    self.pipe.phase(),
                    PipeReceivePhase::Complete | PipeReceivePhase::Failed
                )
            {
                self.pipe.reset();
            }
            let mut out = [0u8; 32];
            let sink = &mut self.sink;
            let outcome = self
                .pipe
                .handle_frame(
                    frame,
                    &mut self.inflater,
                    &mut self.reorder,
                    &mut out,
                    |off, bytes| {
                        let start = off as usize;
                        let end = start + bytes.len();
                        if sink.len() < end {
                            sink.resize(end, 0);
                        }
                        sink[start..end].copy_from_slice(bytes);
                        Ok::<(), ()>(())
                    },
                )
                .expect("pipe handle_frame");
            if outcome.reply_len > 0 {
                replies.push(out[..outcome.reply_len].to_vec());
            }
            if matches!(
                outcome.event,
                PipeReceiveEvent::RefreshRequested { .. }
                    | PipeReceiveEvent::AutoCommitRefreshRequested
            ) {
                let mut ref_buf = [0u8; 8];
                let ref_out = self
                    .pipe
                    .complete_refresh(true, &mut ref_buf)
                    .expect("pipe complete_refresh");
                if let PipeReceiveEvent::Complete { committed_etag } = ref_out.event {
                    self.direct.set_committed_etag(committed_etag);
                }
                replies.push(ref_buf[..ref_out.reply_len].to_vec());
            }
        } else {
            if op == wire::CMD_DIRECT_WRITE_START
                && frame.len() > 2
                && self.inject_legacy_refusal_once
            {
                self.inject_legacy_refusal_once = false;
                replies.push(vec![0xFF, 0xFF]);
                return replies;
            }
            if matches!(
                op,
                wire::CMD_DIRECT_WRITE_START | wire::CMD_PARTIAL_WRITE_START
            ) && matches!(
                self.direct.phase(),
                DirectReceivePhase::Complete | DirectReceivePhase::Failed
            ) {
                self.direct.reset();
                self.sink.clear();
            }
            let mut out = [0u8; 32];
            let sink = &mut self.sink;
            let outcome = self
                .direct
                .handle_frame(frame, &mut self.inflater, &mut out, |off, bytes| {
                    let start = off as usize;
                    let end = start + bytes.len();
                    if sink.len() < end {
                        sink.resize(end, 0);
                    }
                    sink[start..end].copy_from_slice(bytes);
                    Ok::<(), ()>(())
                })
                .expect("direct handle_frame");
            if outcome.reply_len > 0 {
                replies.push(out[..outcome.reply_len].to_vec());
            }
            if matches!(outcome.event, DirectReceiveEvent::RefreshRequested { .. }) {
                let mut ref_buf = [0u8; 8];
                let ref_out = self
                    .direct
                    .complete_refresh(true, &mut ref_buf)
                    .expect("direct complete_refresh");
                if let DirectReceiveEvent::Complete { committed_etag } = ref_out.event {
                    self.pipe.set_committed_etag(committed_etag);
                }
                replies.push(ref_buf[..ref_out.reply_len].to_vec());
            }
        }

        replies
    }
}

/// Route-blind client loop (`OD-114` Checkbox 8).
///
/// Notice: zero `UploadPath` or wire-opcode checks anywhere in this client!
fn run_route_blind_client<S: UploadSource>(
    engine: &mut ImageUpload,
    source: &mut S,
    peer: &mut DevicePeer,
) -> Result<UploadCompletion, ImageUploadFailure<S::Error>>
where
    S::Error: core::fmt::Debug,
{
    let mut early: EarlyNotificationBuffer<8, 32> = EarlyNotificationBuffer::new();
    let mut scratch = vec![0u8; engine.required_scratch_len()];
    let mut pending_writes = Vec::new();
    let mut ack_timer_armed = false;
    let mut event_completions = Vec::new();

    for _step in 0..512 {
        // 1. Poll up to `available_write_credits()` outbound frames.
        while engine.available_write_credits() > 0 {
            match engine.poll_transmit(source, &mut scratch)? {
                UploadPoll::Transmit {
                    token, len, timers, ..
                } => {
                    update_ack_timer_flag(&mut ack_timer_armed, timers.ack);
                    pending_writes.push((token, scratch[..len].to_vec()));
                }
                UploadPoll::Wait(_) => break,
                UploadPoll::Complete(done) => {
                    assert_eq!(
                        engine.poll_transmit(source, &mut scratch)?,
                        UploadPoll::Done
                    );
                    return Ok(done);
                }
                UploadPoll::Done => unreachable!("Complete must precede Done"),
            }
        }

        // With 0 credits remaining while active, polling again must return `Wait(WriteCreditsFull)`.
        if !engine.is_terminal() && engine.available_write_credits() == 0 {
            assert_eq!(
                engine.poll_transmit(source, &mut scratch)?,
                UploadPoll::Wait(UploadWait::WriteCreditsFull)
            );
        }

        // 2. Dispatch pending transport writes and deliver replies (either early before
        //    local write completion, or after local write completion).
        if !pending_writes.is_empty() {
            let batch = core::mem::take(&mut pending_writes);
            for (token, wire_frame) in batch {
                let replies = peer.receive_frame(&wire_frame);
                if peer.deliver_replies_before_write_complete {
                    for reply in replies {
                        let ev = engine.on_notification_buffered(&reply, source, &mut early)?;
                        update_ack_timer_flag(&mut ack_timer_armed, ev.timers.ack);
                        if let Some(c) = ev.completed {
                            event_completions.push(c);
                        }
                    }
                    let wc = engine.on_write_completed_buffered(token, source, &mut early)?;
                    update_ack_timer_flag(&mut ack_timer_armed, wc.timers.ack);
                    if let Some(c) = wc.completed {
                        event_completions.push(c);
                    }
                } else {
                    let wc = engine.on_write_completed_buffered(token, source, &mut early)?;
                    update_ack_timer_flag(&mut ack_timer_armed, wc.timers.ack);
                    if let Some(c) = wc.completed {
                        event_completions.push(c);
                    }
                    for reply in replies {
                        let ev = engine.on_notification_buffered(&reply, source, &mut early)?;
                        update_ack_timer_flag(&mut ack_timer_armed, ev.timers.ack);
                        if let Some(c) = ev.completed {
                            event_completions.push(c);
                        }
                    }
                }
            }
            if let Some(&done) = event_completions.first() {
                assert_eq!(event_completions.len(), 1, "exactly-once event completion");
                assert_eq!(
                    engine.poll_transmit(source, &mut scratch)?,
                    UploadPoll::Complete(done)
                );
                assert_eq!(
                    engine.poll_transmit(source, &mut scratch)?,
                    UploadPoll::Done
                );
                return Ok(done);
            }
            continue;
        }

        // 3. No writes in flight and still waiting: fire armed ACK/tail timer!
        if ack_timer_armed {
            ack_timer_armed = false;
            let t = engine.on_ack_timeout()?;
            update_ack_timer_flag(&mut ack_timer_armed, t.ack);
            continue;
        }

        match engine.poll_transmit(source, &mut scratch)? {
            UploadPoll::Complete(done) => {
                assert_eq!(
                    engine.poll_transmit(source, &mut scratch)?,
                    UploadPoll::Done
                );
                return Ok(done);
            }
            other => panic!("client stalled at {other:?}"),
        }
    }

    panic!("exceeded 512 client iterations");
}

fn update_ack_timer_flag(armed: &mut bool, eff: od_proto::pipe_sender::AckTimerEffect) {
    use od_proto::pipe_sender::AckTimerEffect;
    match eff {
        AckTimerEffect::Unchanged => {}
        AckTimerEffect::Cancel => *armed = false,
        AckTimerEffect::ArmPto | AckTimerEffect::ArmTailProbe | AckTimerEffect::ClampTailProbe => {
            *armed = true
        }
    }
}

#[test]
fn od114_same_route_blind_client_drives_all_six_paths_and_both_pipe_recovery_modes() {
    const WIDTH: u16 = 16;
    const HEIGHT: u16 = 16;
    const FULL_BYTES: usize = 32; // 16x16 @ 1bpp = 32 bytes
    let raw_full: [u8; FULL_BYTES] = core::array::from_fn(|i| (i as u8).wrapping_mul(13) ^ 0x5A);
    let comp_full = zlib_stored_cinfo1(&raw_full);

    let partial_rect = PartialRect {
        x: 8,
        y: 2,
        w: 8,
        h: 6,
    };
    // 1bpp partial = 2 planes * (8/8 * 6) = 12 bytes
    let raw_partial: [u8; 12] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, // old plane
        0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, // new plane
    ];
    let comp_partial = zlib_stored_cinfo1(&raw_partial);

    // -------------------------------------------------------------------------
    // 1. Raw Direct (Fast + committed ETag, plus early DATA_ACK before write drain!)
    // -------------------------------------------------------------------------
    {
        let mut peer =
            DevicePeer::new(WIDTH, HEIGHT, 32, false, false, true, true, false, 20, None);
        peer.deliver_replies_before_write_complete = true;
        let mut src = SliceUploadSource::raw(&raw_full);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Fast,
                width: WIDTH,
                height: HEIGHT,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0x1001),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 32,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: true,
                    is_1bpp: true,
                },
                true,
                12, // 10-byte DATA chunks -> 4 DATA frames (10, 10, 10, 2)
                DirectSecurity::Plaintext,
                4,
            ),
        )
        .unwrap();
        assert_eq!(engine.max_in_flight_writes(), 1);
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert_eq!(
            done,
            UploadCompletion {
                confirmed_kind: UpdateKind::Fast,
                affected_bounds: None,
                committed_etag: Some(0x1001),
                compression_downgraded: false,
                retries: 0,
            }
        );
        assert_eq!(peer.sink, raw_full);
        assert_eq!(
            peer.wire_log.first(),
            Some(&DecodedWireCmd::DirectStart { compressed: false })
        );
        assert_eq!(
            peer.wire_log.last(),
            Some(&DecodedWireCmd::DirectEnd {
                refresh: 1,
                etag: Some(0x1001),
            })
        );
    }

    // -------------------------------------------------------------------------
    // 2. Compressed Direct with refusal (device NACKs compression -> bare START + raw bytes)
    //    AND legacy `[0xFF, 0xFF]` refusal with early notification delivery!
    // -------------------------------------------------------------------------
    for legacy_refusal in [false, true] {
        let mut peer = DevicePeer::new(
            WIDTH,
            HEIGHT,
            32,
            false,
            legacy_refusal, // when false, DirectReceiver rejects compressed START with NACK!
            true,
            true,
            false,
            20,
            None,
        );
        peer.inject_legacy_refusal_once = legacy_refusal;
        peer.deliver_replies_before_write_complete = true;

        let mut src = SliceUploadSource::prepared(&raw_full, &comp_full);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: WIDTH,
                height: HEIGHT,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0x2002),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 32,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: true, // optimistic cached capability -> triggers refusal!
                    supports_partial: true,
                    is_1bpp: true,
                },
                true,
                16,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert!(done.compression_downgraded);
        assert_eq!(done.committed_etag, Some(0x2002));
        assert_eq!(engine.control_epoch(), 1);
        assert_eq!(peer.sink, raw_full);
        assert_eq!(
            &peer.wire_log[..2],
            &[
                DecodedWireCmd::DirectStart { compressed: true },
                DecodedWireCmd::DirectStart { compressed: false },
            ]
        );

        // ---------------------------------------------------------------------
        // 3. Direct 1-bpp Partial on the same peer using committed baseline 0x2002!
        // ---------------------------------------------------------------------
        peer.reset_for_next_transfer();
        let mut p_src = SliceUploadSource::prepared(&raw_partial, &comp_partial);
        let mut p_engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Partial,
                width: WIDTH,
                height: HEIGHT,
                partial_rect: Some(partial_rect),
                baseline: UploadBaseline::Verified { etag: 0x2002 },
                proposed_etag: Some(0x2003),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 12,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: true,
                    supports_partial: true,
                    is_1bpp: true,
                },
                true,
                24,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();
        let p_done = run_route_blind_client(&mut p_engine, &mut p_src, &mut peer).unwrap();
        assert_eq!(p_done.confirmed_kind, UpdateKind::Partial);
        assert_eq!(p_done.affected_bounds, Some(partial_rect));
        assert_eq!(p_done.committed_etag, Some(0x2003));
        // When `!legacy_refusal`, `peer.direct` had `supports_compression: false`, so Partial
        // compressed START (`0x0076` flags=1) ALSO recovered via `PartialNack::Flags` downgrade!
        assert_eq!(p_done.compression_downgraded, !legacy_refusal);
        assert_eq!(peer.sink, raw_partial);
    }

    // -------------------------------------------------------------------------
    // 4. Pipe Full Automatic Commit (uncompressed full Pipe -> zero 0x0082 END frame,
    //    no committed ETag promised or manufactured!)
    // -------------------------------------------------------------------------
    {
        let mut peer = DevicePeer::new(WIDTH, HEIGHT, 32, true, false, true, true, false, 11, None);
        let mut src = SliceUploadSource::raw(&raw_full);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: WIDTH,
                height: HEIGHT,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 32,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: true,
                    supports_compression: false,
                    supports_partial: true,
                    is_1bpp: true,
                },
                true,
                16,
                DirectSecurity::Plaintext,
                4,
            ),
        )
        .unwrap();
        assert_eq!(engine.max_in_flight_writes(), 4);
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert_eq!(done.confirmed_kind, UpdateKind::Full);
        assert_eq!(done.committed_etag, None);
        assert_eq!(peer.sink, raw_full);
        assert!(peer.wire_log.iter().any(|c| matches!(
            c,
            DecodedWireCmd::PipeStart {
                flags: 0,
                total_size: 32,
                partial: false
            }
        )));
        assert!(
            !peer
                .wire_log
                .iter()
                .any(|c| matches!(c, DecodedWireCmd::PipeEnd { .. })),
            "uncompressed full Pipe must use automatic commit without 0x0082 END"
        );
    }

    // -------------------------------------------------------------------------
    // 5 & 6. Pipe Compressed (under BOTH Go-Back-N and Selective-Repeat packet loss!)
    //        followed by Pipe 1-bpp Partial using the committed ETag!
    // -------------------------------------------------------------------------
    for selective_repeat in [false, true] {
        let mut peer = DevicePeer::new(
            WIDTH,
            HEIGHT,
            32,
            true,
            true,
            true,
            true,
            selective_repeat,
            11, // payload_cap = 8 -> 6 frames for 43-byte stored zlib stream
            None,
        );
        peer.deliver_replies_before_write_complete = true;
        // Drop arrival #1 (frame seq 1) and arrival #4 so GBN rewinds while SR selectively
        // retransmits only the dropped holes!
        peer.drop_pipe_data_arrivals = vec![1, 4];

        let mut src = SliceUploadSource::prepared(&raw_full, &comp_full);
        let mut ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: true,
                is_1bpp: true,
            },
            true,
            24,
            DirectSecurity::Plaintext,
            4,
        );
        ctx.pipe_req_window = 6;
        ctx.pipe_req_ack_every = 2;

        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Fast,
                width: WIDTH,
                height: HEIGHT,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0x5001),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 32,
            },
            ctx,
        )
        .unwrap();
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert_eq!(done.confirmed_kind, UpdateKind::Fast);
        assert_eq!(done.committed_etag, Some(0x5001));
        assert!(
            done.retries >= 2,
            "sr={selective_repeat}: expected retries > 0"
        );
        assert_eq!(peer.sink, raw_full);
        assert_eq!(
            peer.wire_log.last(),
            Some(&DecodedWireCmd::PipeEnd {
                refresh: 1,
                etag: Some(0x5001),
            })
        );

        // 6. Pipe 1-bpp Partial on the same peer (with tail packet drop -> 250ms tail probe!)
        peer.reset_for_next_transfer();
        peer.drop_pipe_data_arrivals = vec![2]; // drop the final short-tail chunk!
        let mut p_src = SliceUploadSource::prepared(&raw_partial, &comp_partial);
        let mut p_engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Partial,
                width: WIDTH,
                height: HEIGHT,
                partial_rect: Some(partial_rect),
                baseline: UploadBaseline::Verified { etag: 0x5001 },
                proposed_etag: Some(0x5002),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 12,
            },
            ctx,
        )
        .unwrap();
        let p_done = run_route_blind_client(&mut p_engine, &mut p_src, &mut peer).unwrap();
        assert_eq!(p_done.confirmed_kind, UpdateKind::Partial);
        assert_eq!(p_done.affected_bounds, Some(partial_rect));
        assert_eq!(p_done.committed_etag, Some(0x5002));
        assert!(p_done.retries >= 1);
        assert_eq!(peer.sink, raw_partial);
        assert!(matches!(
            peer.wire_log.first(),
            Some(DecodedWireCmd::PipeStart { partial: true, .. })
        ));
    }
}

#[test]
fn od114_one_byte_short_buffers_leave_state_unchanged_across_direct_and_pipe() {
    let raw = [0x42u8; 10];
    let comp = zlib_stored_cinfo1(&raw);

    // Direct: 6-byte compressed START, 12-byte DATA (2 + 10), 7-byte END (with ETag).
    {
        let mut src = SliceUploadSource::prepared(&raw, &comp);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 8,
                height: 10,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0x77),
                compression: CompressionPolicy::ForceUncompressed,
                uncompressed_size: 10,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                32,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();

        // Bare START is 2 bytes: 1-byte buffer fails without reserving token or mutating buffer.
        let mut short_start = [0xEEu8; 1];
        assert_eq!(
            engine
                .poll_transmit(&mut src, &mut short_start)
                .unwrap_err()
                .error,
            ImageUploadError::OutputTooSmall
        );
        assert_eq!(short_start, [0xEE]);
        assert_eq!(engine.in_flight_writes(), 0);

        let mut buf = [0u8; 32];
        let UploadPoll::Transmit { token: t0, len, .. } =
            engine.poll_transmit(&mut src, &mut buf).unwrap()
        else {
            panic!("expected START");
        };
        assert_eq!(len, 2);
        assert_eq!(t0.raw(), 1, "rejected preflight must not consume TxId 1");
        engine.on_write_completed(t0, &mut src);
        engine.on_notification(&[0x00, 0x70], &mut src).unwrap();

        // DATA is 2 + 10 = 12 bytes: 11-byte buffer fails without advancing source cursor!
        let mut short_data = [0xDDu8; 11];
        assert_eq!(
            engine
                .poll_transmit(&mut src, &mut short_data)
                .unwrap_err()
                .error,
            ImageUploadError::OutputTooSmall
        );
        assert_eq!(short_data, [0xDDu8; 11]);
        assert_eq!(src.cursor(), 0);

        let UploadPoll::Transmit {
            token: t1,
            len: dlen,
            ..
        } = engine.poll_transmit(&mut src, &mut buf).unwrap()
        else {
            panic!("expected DATA");
        };
        assert_eq!(dlen, 12);
        assert_eq!(t1.raw(), 2);
        engine.on_write_completed(t1, &mut src);
        engine.on_notification(&[0x00, 0x71], &mut src).unwrap();

        // END with ETag is 7 bytes: 6-byte buffer fails without entering uncertain commit phase!
        let mut short_end = [0xCCu8; 6];
        assert_eq!(
            engine
                .poll_transmit(&mut src, &mut short_end)
                .unwrap_err()
                .error,
            ImageUploadError::OutputTooSmall
        );
        assert_eq!(short_end, [0xCCu8; 6]);
        assert!(!engine.is_outcome_uncertain());

        let mut exact_end = [0u8; 7];
        let UploadPoll::Transmit {
            token: t2,
            len: elen,
            ..
        } = engine.poll_transmit(&mut src, &mut exact_end).unwrap()
        else {
            panic!("expected END");
        };
        assert_eq!(elen, 7);
        assert_eq!(t2.raw(), 3);
        assert!(engine.is_outcome_uncertain());
    }

    // Pipe: 11-byte START -> 10-byte buffer rejected cleanly, then succeeds on 11-byte buffer!
    {
        let mut src = SliceUploadSource::prepared(&raw, &comp);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 8,
                height: 10,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::PreferCompressed,
                uncompressed_size: 10,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: true,
                    supports_compression: true,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                24,
                DirectSecurity::Plaintext,
                2,
            ),
        )
        .unwrap();

        let mut short_pipe_start = [0xAAu8; 11];
        assert_eq!(
            engine
                .poll_transmit(&mut src, &mut short_pipe_start)
                .unwrap_err()
                .error,
            ImageUploadError::OutputTooSmall
        );
        assert_eq!(short_pipe_start, [0xAAu8; 11]);

        let mut exact_pipe_start = [0u8; 12];
        let UploadPoll::Transmit { token, len, .. } = engine
            .poll_transmit(&mut src, &mut exact_pipe_start)
            .unwrap()
        else {
            panic!("expected 12-byte Pipe START");
        };
        assert_eq!(len, 12);
        assert_eq!(token.raw(), 1);
    }
}

#[test]
fn od114_flash_random_access_checks_length_changes_short_reads_final_offset_retry_and_no_raw_fallback(
) {
    struct MockExternalFlash {
        raw: Option<Vec<u8>>,
        compressed: Vec<u8>,
        advertised_comp_len: u32,
        inject_short_read: bool,
    }

    impl RandomAccessBytes for MockExternalFlash {
        type Error = &'static str;

        fn byte_len(&self, encoding: UploadEncoding) -> Option<u32> {
            match encoding {
                UploadEncoding::Uncompressed => self.raw.as_ref().map(|v| v.len() as u32),
                UploadEncoding::Compressed => Some(self.advertised_comp_len),
            }
        }

        fn read_at(
            &mut self,
            encoding: UploadEncoding,
            offset: u32,
            out: &mut [u8],
        ) -> Result<usize, Self::Error> {
            let data = match encoding {
                UploadEncoding::Uncompressed => self.raw.as_deref().ok_or("no raw")?,
                UploadEncoding::Compressed => &self.compressed,
            };
            let start = offset as usize;
            let avail = data.len().saturating_sub(start).min(out.len());
            let n = if self.inject_short_read && avail > 0 {
                avail - 1
            } else {
                avail
            };
            out[..n].copy_from_slice(&data[start..start + n]);
            Ok(n)
        }
    }

    let raw = [0x33u8; 16];
    let comp = zlib_stored_cinfo1(&raw);

    // 1. Prepared compressed-only flash source on Direct refusal -> CompressionRefusedNoRawFallback!
    {
        let mut peer = DevicePeer::new(16, 8, 16, false, false, false, true, false, 20, None);
        let flash = MockExternalFlash {
            raw: None,
            advertised_comp_len: comp.len() as u32,
            compressed: comp.clone(),
            inject_short_read: false,
        };
        let mut src = RandomAccessUploadSource::new(flash);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: true,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                20,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();
        let err = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap_err();
        assert_eq!(err.error, ImageUploadError::CompressionRefusedNoRawFallback);
        assert!(!err.outcome_uncertain);
        // Zero DirectData commands were ever transmitted!
        assert!(!peer
            .wire_log
            .iter()
            .any(|c| matches!(c, DecodedWireCmd::DirectData { .. })));
    }

    // 2. ChangedLength mid-transfer is caught immediately.
    {
        let flash = MockExternalFlash {
            raw: None,
            advertised_comp_len: comp.len() as u32,
            compressed: comp.clone(),
            inject_short_read: false,
        };
        let mut src = RandomAccessUploadSource::new(flash);
        src.select_encoding(UploadEncoding::Compressed).unwrap();
        src.reader_mut().advertised_comp_len += 1;
        let mut buf = [0u8; 8];
        assert_eq!(
            src.pull_direct_chunk(8, &mut buf),
            Err(UploadSourceError::ChangedLength {
                initial: comp.len() as u32,
                observed: (comp.len() as u32) + 1,
            })
        );
    }

    // 3. ShortRead is caught immediately.
    {
        let flash = MockExternalFlash {
            raw: None,
            advertised_comp_len: comp.len() as u32,
            compressed: comp.clone(),
            inject_short_read: true,
        };
        let mut src = RandomAccessUploadSource::new(flash);
        src.select_encoding(UploadEncoding::Compressed).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(
            src.pull_direct_chunk(8, &mut buf),
            Err(UploadSourceError::ShortRead {
                expected: 8,
                actual: 7,
            })
        );
    }

    // 4. Retransmission at the FINAL offset over external flash (zero full-frame RAM copy!).
    {
        let mut peer = DevicePeer::new(16, 8, 16, true, true, false, true, true, 11, None);
        // comp.len() = 27 bytes; at payload_cap = 8 (max_frame = 11), chunks are 8, 8, 8, 3 (4 frames: 0, 1, 2, 3).
        // Drop arrival #3 (the 3-byte final-offset chunk!) and ensure flash re-reads offset 24..27!
        peer.drop_pipe_data_arrivals = vec![3];
        let flash = MockExternalFlash {
            raw: None,
            advertised_comp_len: comp.len() as u32,
            compressed: comp.clone(),
            inject_short_read: false,
        };
        let mut src = RandomAccessUploadSource::new(flash);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0x9001),
                compression: CompressionPolicy::PreferCompressed,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: true,
                    supports_compression: true,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                20,
                DirectSecurity::Plaintext,
                4,
            ),
        )
        .unwrap();
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert_eq!(done.committed_etag, Some(0x9001));
        assert!(done.retries >= 1);
        assert_eq!(peer.sink, raw);
    }
}

#[test]
fn od114_non_seekable_generator_drives_pipe_replay_and_direct_refusal_restart() {
    /// Procedural generator with NO seek method: generates raw or stored-zlib bytes on the fly.
    struct ProceduralNoSeekGen {
        raw: [u8; 16],
        comp: Vec<u8>,
        pos: usize,
        encoding: UploadEncoding,
        can_fallback: bool,
        resets: usize,
    }

    impl NonSeekableUploadGenerator for ProceduralNoSeekGen {
        type Error = ();

        fn active_encoding(&self) -> UploadEncoding {
            self.encoding
        }

        fn supports_raw_fallback(&self) -> bool {
            self.can_fallback
        }

        fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
            match encoding {
                UploadEncoding::Uncompressed if self.can_fallback => Some(self.raw.len() as u32),
                _ => None, // unknown compressed stream length!
            }
        }

        fn reset_to_raw(&mut self) -> Result<(), ()> {
            if !self.can_fallback {
                return Err(());
            }
            self.encoding = UploadEncoding::Uncompressed;
            self.pos = 0;
            self.resets += 1;
            Ok(())
        }

        fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, ()> {
            let active: &[u8] = match self.encoding {
                UploadEncoding::Uncompressed => &self.raw,
                UploadEncoding::Compressed => &self.comp,
            };
            if self.pos >= active.len() {
                return Ok(PullChunk::Eof);
            }
            // Emit at most 5 bytes per pull to test variable-sized sequential pulls!
            let n = (active.len() - self.pos).min(out.len()).min(5);
            out[..n].copy_from_slice(&active[self.pos..self.pos + n]);
            self.pos += n;
            Ok(PullChunk::Chunk {
                len: n,
                final_chunk: self.pos == active.len(),
            })
        }
    }

    let raw: [u8; 16] = core::array::from_fn(|i| (i as u8) * 7 + 3);
    let comp = zlib_stored_cinfo1(&raw);

    // 1. Pipe with only 3 replay slots (`SequentialUploadSource<_, 3, 12>`) clamps window to 3
    //    and recovers from packet loss without seeking the generator!
    {
        let mut peer = DevicePeer::new(16, 8, 16, true, true, false, true, false, 15, None);
        peer.drop_pipe_data_arrivals = vec![1, 3];
        let gen = ProceduralNoSeekGen {
            raw,
            comp: comp.clone(),
            pos: 0,
            encoding: UploadEncoding::Compressed,
            can_fallback: false,
            resets: 0,
        };
        let mut src: SequentialUploadSource<_, 3, 12> = SequentialUploadSource::new(gen);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0xA001),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: true,
                    supports_compression: true,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                20,
                DirectSecurity::Plaintext,
                4,
            ),
        )
        .unwrap();
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert_eq!(done.committed_etag, Some(0xA001));
        assert!(done.retries >= 2);
        assert_eq!(
            src.inner().resets,
            0,
            "Pipe replay must never rewind generator"
        );
        assert_eq!(peer.sink, raw);
    }

    // 2. Direct compression refusal with `can_fallback = true` calls `reset_to_raw` once and
    //    streams raw bytes cleanly!
    {
        let mut peer = DevicePeer::new(16, 8, 16, false, false, false, true, false, 15, None);
        let gen = ProceduralNoSeekGen {
            raw,
            comp: comp.clone(),
            pos: 0,
            encoding: UploadEncoding::Compressed,
            can_fallback: true,
            resets: 0,
        };
        let mut src: SequentialUploadSource<_, 2, 12> = SequentialUploadSource::new(gen);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: Some(0xA002),
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: true,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                20,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();
        let done = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap();
        assert!(done.compression_downgraded);
        assert_eq!(done.committed_etag, Some(0xA002));
        assert_eq!(src.inner().resets, 1);
        assert_eq!(peer.sink, raw);
    }
}

#[test]
fn od114_negative_validation_early_overflow_and_footprint_report() {
    // Invalid partial size rejected before any write.
    let bad_partial = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Partial,
            width: 16,
            height: 16,
            partial_rect: Some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 8,
            }),
            baseline: UploadBaseline::Verified { etag: 1 },
            proposed_etag: Some(2),
            compression: CompressionPolicy::Auto,
            uncompressed_size: 15, // expected 2 * (8/8) * 8 = 16!
        },
        ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: true,
                is_1bpp: true,
            },
            true,
            32,
            DirectSecurity::Plaintext,
            2,
        ),
    );
    assert_eq!(
        bad_partial.unwrap_err(),
        ImageUploadInitError::PartialSizeMismatch {
            expected: 16,
            actual: 15,
        }
    );

    // Unsupported Fast rejected before any write.
    let bad_fast = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Fast,
            width: 16,
            height: 16,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: None,
            compression: CompressionPolicy::Auto,
            uncompressed_size: 32,
        },
        ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: true,
                is_1bpp: true,
            },
            false, // supports_fast_refresh = false!
            32,
            DirectSecurity::Plaintext,
            2,
        ),
    );
    assert_eq!(
        bad_fast.unwrap_err(),
        ImageUploadInitError::Policy(UploadPolicyError::UnsupportedRefreshMode)
    );

    // Early notification overflow during gated START write fails cleanly.
    {
        let raw = [0x11u8; 4];
        let mut src = SliceUploadSource::raw(&raw);
        let mut early: EarlyNotificationBuffer<1, 8> = EarlyNotificationBuffer::new();
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 8,
                height: 4,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::ForceUncompressed,
                uncompressed_size: 4,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                true,
                16,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();
        let mut out = [0u8; 16];
        let _ = engine.poll_transmit(&mut src, &mut out).unwrap();
        assert_eq!(
            engine.notification_gate(),
            NotificationGate::GateUntilWriteComplete {
                epoch: od_proto::obligations::TransferGen::new(0)
            }
        );
        engine
            .on_notification_buffered(&[0x00, 0x70], &mut src, &mut early)
            .unwrap();
        let overflow = engine
            .on_notification_buffered(&[0x00, 0x70], &mut src, &mut early)
            .unwrap_err();
        assert_eq!(overflow.error, ImageUploadError::EarlyNotificationOverflow);
        assert_eq!(overflow.timers.phase, PhaseTimerEffect::CancelAll);
    }

    // Stale ETag NACK on Direct partial surfaces `DirectError::PartialRejected(EtagMismatch)`.
    {
        let mut peer =
            DevicePeer::new(16, 16, 32, false, false, true, true, false, 20, Some(0x999));
        let raw_partial = [0u8; 16];
        let mut src = SliceUploadSource::raw(&raw_partial);
        let mut engine = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Partial,
                width: 16,
                height: 16,
                partial_rect: Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                }),
                baseline: UploadBaseline::Verified { etag: 0x111 }, // mismatches device's 0x999!
                proposed_etag: Some(0x222),
                compression: CompressionPolicy::ForceUncompressed,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: true,
                    is_1bpp: true,
                },
                true,
                32,
                DirectSecurity::Plaintext,
                1,
            ),
        )
        .unwrap();
        let fail = run_route_blind_client(&mut engine, &mut src, &mut peer).unwrap_err();
        assert_eq!(
            fail.error,
            ImageUploadError::Direct(od_proto::direct::DirectError::PartialRejected(
                PartialNack::EtagMismatch
            ))
        );
        assert!(!fail.outcome_uncertain);
    }

    // Report and bound exact struct sizes (`OD-114` Checkbox 9).
    struct ZstGen;
    impl NonSeekableUploadGenerator for ZstGen {
        type Error = ();
        fn active_encoding(&self) -> UploadEncoding {
            UploadEncoding::Compressed
        }
        fn pull_bytes(&mut self, _out: &mut [u8]) -> Result<PullChunk, ()> {
            Ok(PullChunk::Eof)
        }
    }
    let sz_upload = core::mem::size_of::<ImageUpload>();
    let sz_ra_state = core::mem::size_of::<RandomAccessSourceState>();
    let sz_seq_4x241 = core::mem::size_of::<SequentialUploadSource<ZstGen, 4, 241>>();
    let sz_early_4x20 = core::mem::size_of::<EarlyNotificationBuffer<4, 20>>();
    let _ = UploadTimeoutKind::Refresh;
    println!(
        "ImageUpload={sz_upload}B RandomAccessSourceState={sz_ra_state}B SequentialUploadSource<4,241>={sz_seq_4x241}B EarlyNotificationBuffer<4,20>={sz_early_4x20}B"
    );
    assert!(sz_upload <= 768, "ImageUpload={sz_upload}B");
    assert!(sz_ra_state <= 432, "RandomAccessSourceState={sz_ra_state}B");
    assert!(
        sz_seq_4x241 <= 1024,
        "SequentialUploadSource<4,241>={sz_seq_4x241}B"
    );
    assert!(
        sz_early_4x20 <= 128,
        "EarlyNotificationBuffer<4,20>={sz_early_4x20}B"
    );
}

#[test]
fn pipe_progress_reports_bytes_across_negotiate_data_retry_ack_and_end() {
    // 64 bytes of raw data -> zlib stored is 75 bytes; at max_payload = 19 (cap = 16 B/frame),
    // that splits into 5 Pipe frames (4 x 16 B + 1 x 11 B = 75 B).
    let raw = [0x5Au8; 64];
    let comp = zlib_stored_cinfo1(&raw);
    let comp_len = comp.len() as u32;
    assert!(comp_len > 64, "stored zlib must exceed raw len");

    let mut src = SliceUploadSource::prepared(&raw, &comp);
    let mut ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        19,
        DirectSecurity::Plaintext,
        4,
    );
    ctx.pipe_req_window = 4;
    ctx.pipe_req_ack_every = 2;

    let mut engine = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Full,
            width: 8,
            height: 64,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: Some(0xABCD_1234),
            compression: CompressionPolicy::Auto,
            uncompressed_size: raw.len() as u32,
        },
        ctx,
    )
    .unwrap();

    let mut peer = DevicePeer::new(8, 64, 64, true, true, false, true, true, 19, None);
    peer.drop_pipe_data_arrivals = vec![1]; // Drop second frame to verify retry does not double-count bytes.

    let mut buf = [0u8; 64];
    let mut snapshots = Vec::new();
    let mut completed = None;

    for _ in 0..128 {
        match engine.poll_transmit(&mut src, &mut buf).unwrap() {
            UploadPoll::Transmit {
                token,
                len,
                progress,
                ..
            } => {
                if let Some(p) = progress {
                    snapshots.push(p);
                }
                let frame = buf[..len].to_vec();
                let write_ev = engine.on_write_completed(token, &mut src);
                if let Some(done) = write_ev.completed {
                    completed = Some(done);
                    break;
                }
                let replies = peer.receive_frame(&frame);
                for reply in replies {
                    let ev = engine.on_notification(&reply, &mut src).unwrap();
                    if let Some(p) = ev.progress {
                        snapshots.push(p);
                    }
                    if let Some(done) = ev.completed {
                        completed = Some(done);
                        break;
                    }
                }
                if completed.is_some() {
                    break;
                }
            }
            UploadPoll::Wait(_) => {
                engine.on_ack_timeout::<()>().unwrap();
            }
            UploadPoll::Complete(done) => {
                completed = Some(done);
                break;
            }
            UploadPoll::Done => break,
        }
    }

    let done = completed.expect("pipe upload must complete");
    assert!(done.retries >= 1, "expected at least one retransmission");
    assert!(!snapshots.is_empty(), "expected progress snapshots");

    let mut prev_sent = 0u32;
    let mut prev_acked = 0u32;
    for snap in &snapshots {
        assert_eq!(
            snap.units,
            od_proto::image_upload::UploadProgressUnits::Bytes,
            "pipe progress must report Bytes, got {snap:?}"
        );
        assert_eq!(
            snap.total,
            Some(comp_len),
            "pipe progress total must be encoded byte length ({comp_len}), not frame count: {snap:?}"
        );
        assert!(
            snap.sent >= prev_sent && snap.sent <= comp_len,
            "sent must be monotonic and <= total (prev={prev_sent}, cur={}): {snap:?}",
            snap.sent
        );
        assert!(
            snap.acknowledged >= prev_acked && snap.acknowledged <= snap.sent,
            "acknowledged must be monotonic and <= sent (prev={prev_acked}, cur={}): {snap:?}",
            snap.acknowledged
        );
        prev_sent = snap.sent;
        prev_acked = snap.acknowledged;
    }

    let last = snapshots.last().unwrap();
    assert!(
        last.awaiting_refresh,
        "final progress should be awaiting_refresh"
    );
    assert_eq!(last.sent, comp_len);
    assert_eq!(last.acknowledged, comp_len);
}

#[test]
fn configured_partial_wire_density_alignment_and_validated_witness() {
    use od_proto::drive_modes::{DriveModeError, PartialWireLayout, ValidatedConfiguredPartial};
    use od_proto::generated::wire_constants as wire;

    let rect_8x4 = PartialRect {
        x: 8,
        y: 2,
        w: 8,
        h: 4,
    };

    // 1. Gray16 4bpp single-plane 8x4 RECT -> 16 bytes (NOT legacy 2-plane 1bpp 8 bytes!).
    let gray16 = ValidatedConfiguredPartial::validate_mode_contract(
        2,
        wire::ColorScheme::Gray16 as u8,
        wire::ColorScheme::Gray16 as u8,
        32,
        16,
        rect_8x4,
        true,
        false,
        8,
        false,
        None,
    )
    .expect("valid Gray16 8x4 RECT");
    assert_eq!(gray16.expected_wire_bytes(), 16);
    assert_eq!(
        gray16.wire_layout(),
        PartialWireLayout {
            bits_per_pixel: 4,
            plane_count: 1,
        }
    );

    let caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let base_req = ImageUploadRequest {
        kind: UpdateKind::Partial,
        width: 32,
        height: 16,
        partial_rect: Some(rect_8x4),
        baseline: UploadBaseline::Verified { etag: 1 },
        proposed_etag: Some(2),
        compression: CompressionPolicy::ForceUncompressed,
        uncompressed_size: 16,
    };
    let ctx = ImageUploadContext::new(caps, true, 244, DirectSecurity::Plaintext, 2);

    // Exact 16-byte Gray16 RECT succeeds.
    assert!(ImageUpload::new_with_validated_partial(base_req, gray16, false, ctx).is_ok());

    // Legacy 8-byte size for Gray16 8x4 RECT fails with exact expected: 16, actual: 8.
    let mut wrong_size_req = base_req;
    wrong_size_req.uncompressed_size = 8;
    assert_eq!(
        ImageUpload::new_with_validated_partial(wrong_size_req, gray16, false, ctx).unwrap_err(),
        ImageUploadInitError::PartialSizeMismatch {
            expected: 16,
            actual: 8,
        }
    );

    // 2. BWRY 2bpp single-plane 8x4 RECT -> 8 bytes; Mono 1bpp single-plane -> 4 bytes.
    let bwry = ValidatedConfiguredPartial::validate_mode_contract(
        3,
        wire::ColorScheme::Bwry as u8,
        wire::ColorScheme::Bwry as u8,
        32,
        16,
        rect_8x4,
        true,
        false,
        8,
        false,
        None,
    )
    .expect("valid BWRY 8x4 RECT");
    assert_eq!(bwry.expected_wire_bytes(), 8);

    let mono_single = ValidatedConfiguredPartial::validate_mode_contract(
        4,
        wire::ColorScheme::Mono as u8,
        wire::ColorScheme::Mono as u8,
        32,
        16,
        rect_8x4,
        true,
        false,
        8,
        false,
        None,
    )
    .expect("valid Mono single-plane 8x4 RECT");
    assert_eq!(mono_single.expected_wire_bytes(), 4);

    // 3. Scheme mismatch (BWRY frame vs Gray16 mode) -> ColorSchemeMismatch.
    assert_eq!(
        ValidatedConfiguredPartial::validate_mode_contract(
            2,
            wire::ColorScheme::Gray16 as u8,
            wire::ColorScheme::Bwry as u8,
            32,
            16,
            rect_8x4,
            true,
            false,
            8,
            false,
            None,
        ),
        Err(DriveModeError::ColorSchemeMismatch)
    );

    // 4. Non-default 16-px alignment rejects 8-px RECT in both witness and ImageUploadContext.
    assert_eq!(
        ValidatedConfiguredPartial::validate_mode_contract(
            2,
            wire::ColorScheme::Gray16 as u8,
            wire::ColorScheme::Gray16 as u8,
            32,
            16,
            rect_8x4,
            true,
            false,
            16,
            false,
            None,
        ),
        Err(DriveModeError::RectUnaligned)
    );
    let mut ctx_16 = ctx;
    ctx_16.partial_wire_layout = gray16.wire_layout();
    ctx_16.partial_rect_alignment = 16;
    assert_eq!(
        ImageUpload::new_with_drive_mode(base_req, 2, true, ctx_16).unwrap_err(),
        ImageUploadInitError::Policy(UploadPolicyError::InvalidPartialRect)
    );
}

#[test]
fn drive_start_inline_lut_and_reserved_preflight_parity_across_receivers() {
    use od_proto::direct::{DirectRefreshMode, DriveStartConfig, DRIVE_WRITE_FLAG_INLINE_LUT};
    use od_proto::direct_receiver::{
        DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, NoInflater,
    };
    use od_proto::generated::wire_constants as wire;
    use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

    let make_cfg = |flags: u8, reserved: u16| DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Full,
        flags,
        reserved,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };

    // DirectReceiver: 4-quadrant (INLINE_LUT, reserved) table
    let mut direct_rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inf = NoInflater;
    let mut reply = [0u8; 32];

    for (flags, reserved, expected_err) in [
        (
            DRIVE_WRITE_FLAG_INLINE_LUT,
            0u16,
            wire::OD_ERR_DRIVE_BAD_ARGS as u8,
        ),
        (
            DRIVE_WRITE_FLAG_INLINE_LUT,
            12u16,
            wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
        ),
        (0u8, 12u16, wire::OD_ERR_DRIVE_BAD_ARGS as u8),
    ] {
        let out = direct_rx
            .begin_drive_write(make_cfg(flags, reserved), 1, 16, 20, &mut inf, &mut reply)
            .unwrap();
        assert!(matches!(out.event, DirectReceiveEvent::Rejected { .. }));
        assert_eq!(
            reply[2], expected_err,
            "DirectReceiver mismatch for flags={flags:#x} rsv={reserved}"
        );
    }

    // PipeReceiver: exact same 4-quadrant table with PIPELINED set
    let mut pipe_rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        max_window: 8,
        max_ack_every: 1,
        max_frame: 244,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let pip = wire::DRIVE_WRITE_FLAG_PIPELINED as u8;
    for (flags, reserved, expected_err) in [
        (
            pip | DRIVE_WRITE_FLAG_INLINE_LUT,
            0u16,
            wire::OD_ERR_DRIVE_BAD_ARGS as u8,
        ),
        (
            pip | DRIVE_WRITE_FLAG_INLINE_LUT,
            12u16,
            wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
        ),
        (pip, 12u16, wire::OD_ERR_DRIVE_BAD_ARGS as u8),
    ] {
        let out = pipe_rx
            .begin_drive_pipelined(make_cfg(flags, reserved), 1, 16, 20, &mut inf, &mut reply)
            .unwrap();
        assert!(matches!(out.event, PipeReceiveEvent::Rejected { .. }));
        assert_eq!(
            reply[2], expected_err,
            "PipeReceiver mismatch for flags={flags:#x} rsv={reserved}"
        );
    }
}
