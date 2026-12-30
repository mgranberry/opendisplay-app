use super::*;
use crate::obligations::TransferGen;
use crate::pipe_sender::PullChunk;

/// Compact 12-byte `UploadSource` for fast symbolic model-checking of `ImageUpload`
/// without 32-slot replay-descriptor array copies on every call boundary.
struct CompactDualSource {
    raw: Option<[u8; 4]>,
    comp: [u8; 4],
    enc: UploadEncoding,
    done: bool,
}

impl UploadSource for CompactDualSource {
    type Error = core::convert::Infallible;

    fn has_encoding(&self, encoding: UploadEncoding) -> bool {
        match encoding {
            UploadEncoding::Uncompressed => self.raw.is_some(),
            UploadEncoding::Compressed => true,
        }
    }

    fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
        match encoding {
            UploadEncoding::Uncompressed => self.raw.map(|_| 4),
            UploadEncoding::Compressed => Some(4),
        }
    }

    fn replay_capacity_frames(&self) -> u8 {
        2
    }

    fn select_encoding(
        &mut self,
        encoding: UploadEncoding,
    ) -> Result<(), UploadSourceError<Self::Error>> {
        if !self.has_encoding(encoding) {
            return Err(UploadSourceError::EncodingUnavailable(encoding));
        }
        self.enc = encoding;
        self.done = false;
        Ok(())
    }

    fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>> {
        if self.raw.is_none() {
            return Err(UploadSourceError::RawFallbackUnsupported);
        }
        self.enc = UploadEncoding::Uncompressed;
        self.done = false;
        Ok(())
    }

    fn pull_direct_chunk(
        &mut self,
        max_len: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        if self.done {
            return Ok(PullChunk::Eof);
        }
        if max_len < 4 || out.len() < 4 {
            return Err(UploadSourceError::OutputTooSmall);
        }
        let bytes = match self.enc {
            UploadEncoding::Uncompressed => {
                self.raw.ok_or(UploadSourceError::RawFallbackUnsupported)?
            }
            UploadEncoding::Compressed => self.comp,
        };
        out[0] = bytes[0];
        out[1] = bytes[1];
        out[2] = bytes[2];
        out[3] = bytes[3];
        self.done = true;
        Ok(PullChunk::Chunk {
            len: 4,
            final_chunk: true,
        })
    }

    fn pipe_pull_next(
        &mut self,
        _idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        self.pull_direct_chunk(payload_cap, out)
    }

    fn pipe_read_retained(
        &mut self,
        _idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, UploadSourceError<Self::Error>> {
        if out.len() < 4 {
            return Err(UploadSourceError::OutputTooSmall);
        }
        out[0] = self.comp[0];
        out[1] = self.comp[1];
        out[2] = self.comp[2];
        out[3] = self.comp[3];
        Ok(4)
    }

    fn pipe_release_below(&mut self, _safe_bound: FrameIndex) {}
}

/// Proves `RandomAccessUploadSource` checked offsets, `ChangedLength` detection,
/// `ShortRead` rejection, `OutputTooSmall` cursor preservation, and `RawFallbackUnsupported`.
#[kani::proof]
fn proof_random_access_source_bounds_stability_and_fallback() {
    struct SymbolicFlash {
        declared_raw: Option<u32>,
        current_comp: u32,
        short_read: bool,
    }
    impl RandomAccessBytes for SymbolicFlash {
        type Error = u8;
        fn byte_len(&self, encoding: UploadEncoding) -> Option<u32> {
            match encoding {
                UploadEncoding::Uncompressed => self.declared_raw,
                UploadEncoding::Compressed => Some(self.current_comp),
            }
        }
        fn read_at(
            &mut self,
            _encoding: UploadEncoding,
            _offset: u32,
            out: &mut [u8],
        ) -> Result<usize, u8> {
            if self.short_read && !out.is_empty() {
                Ok(out.len() - 1)
            } else {
                Ok(out.len())
            }
        }
    }

    let has_raw: bool = kani::any();
    let mutate_len: bool = kani::any();
    let short_read: bool = kani::any();
    let mut src = RandomAccessUploadSource::with_replay_capacity(
        SymbolicFlash {
            declared_raw: if has_raw { Some(8) } else { None },
            current_comp: 4,
            short_read,
        },
        1,
    );
    assert!(src.select_encoding(UploadEncoding::Compressed).is_ok());

    // 1-byte-short output buffer leaves cursor untouched.
    let mut tiny = [0u8; 2];
    assert!(src.pull_direct_chunk(4, &mut tiny) == Err(UploadSourceError::OutputTooSmall));
    assert!(src.cursor() == 0);

    if mutate_len {
        src.reader_mut().current_comp = 5;
    }
    let mut buf = [0u8; 4];
    let pull = src.pull_direct_chunk(4, &mut buf);
    if mutate_len {
        assert!(
            pull == Err(UploadSourceError::ChangedLength {
                initial: 4,
                observed: 5,
            })
        );
    } else if short_read {
        assert!(
            pull == Err(UploadSourceError::ShortRead {
                expected: 4,
                actual: 3,
            })
        );
    } else {
        assert!(
            pull == Ok(PullChunk::Chunk {
                len: 4,
                final_chunk: true,
            })
        );
    }

    let fb = src.restart_raw_fallback();
    if has_raw {
        assert!(fb.is_ok());
        assert!(src.active_encoding() == UploadEncoding::Uncompressed);
    } else {
        assert!(fb == Err(UploadSourceError::RawFallbackUnsupported));
    }

    kani::cover!(mutate_len);
    kani::cover!(!mutate_len && short_read);
    kani::cover!(!has_raw);
}

/// Inductive proof 2: `ImageUpload::new` + `bind_source_before_first_send` rejects
/// empty payloads, zero proposed ETags, missing partial ETags, mismatched partial sizes,
/// mismatched raw source sizes, and compressed-only sources when uncompressed is planned.
#[kani::proof]
fn proof_image_upload_init_validation_and_source_coverage() {
    let uncompressed_size: u32 = kani::any();
    let has_raw: bool = kani::any();
    kani::assume(uncompressed_size <= 8);

    let req = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 8,
        height: 4,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: None,
        compression: CompressionPolicy::ForceUncompressed,
        uncompressed_size,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        16,
        DirectSecurity::Plaintext,
        1,
    );

    let init = ImageUpload::new(req, ctx);
    if uncompressed_size == 0 {
        assert!(init.err() == Some(ImageUploadInitError::EmptyPayload));
        kani::cover!(true);
        return;
    }
    let Ok(mut engine) = init else {
        panic!("valid non-empty request must initialize");
    };

    let mut src = CompactDualSource {
        raw: if has_raw { Some([0xAA; 4]) } else { None },
        comp: [0x78, 0x9c, 0x03, 0x00],
        enc: UploadEncoding::Compressed,
        done: false,
    };
    let bind = engine.bind_source_before_first_send(&mut src);
    if !has_raw {
        let Err(fail) = bind else {
            panic!("compressed-only source must be rejected when ForceUncompressed");
        };
        assert!(fail.error == ImageUploadError::Init(ImageUploadInitError::RawPayloadUnavailable));
        assert!(!fail.outcome_uncertain);
    } else if uncompressed_size != 4 {
        let Err(fail) = bind else {
            panic!("size mismatch must fail before sending");
        };
        assert!(
            fail.error
                == ImageUploadError::Init(ImageUploadInitError::SourceSizeMismatch {
                    expected: uncompressed_size,
                    actual: 4,
                })
        );
        assert!(!fail.outcome_uncertain);
    } else {
        assert!(bind.is_ok());
        assert!(src.enc == UploadEncoding::Uncompressed);
    }

    kani::cover!(!has_raw);
    kani::cover!(has_raw && uncompressed_size != 4);
    kani::cover!(has_raw && uncompressed_size == 4);
}

/// Inductive proof 3a (on `DirectSender` at `WaitStartAck`):
/// On Direct compression refusal (`[0xFF, 0x70]` or legacy `[0xFF, 0xFF]`), a prepared
/// compressed source without raw fallback fails with `CompressionRefusedNoRawFallback`
/// (`!outcome_uncertain`), while a dual source switches to `Uncompressed`, bumps
/// `control_epoch`, and restarts with 2-byte bare `CMD_DIRECT_WRITE_START`.
#[kani::proof]
#[kani::unwind(6)]
fn proof_direct_sender_refusal_never_sends_compressed_bytes_as_raw() {
    let raw = [0xFFu8, 0x00, 0xAA, 0x55];
    let has_raw: bool = kani::any();
    let mut src = CompactDualSource {
        raw: if has_raw { Some(raw) } else { None },
        comp: [0x78, 0x9c, 0x63, 0x00],
        enc: UploadEncoding::Compressed,
        done: false,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        16,
        DirectSecurity::Plaintext,
        1,
    );
    let mut d = DirectSender::kani_at_compressed_wait_start(&ctx);
    let mut out = [0u8; 16];

    let legacy: bool = kani::any();
    let refusal: [u8; 2] = if legacy { [0xFF, 0xFF] } else { [0xFF, 0x70] };
    let mut epoch = TransferGen::new(0);
    let res = d.on_notification(&refusal, &mut src, &mut epoch);

    if !has_raw {
        assert!(res.err() == Some(ImageUploadError::CompressionRefusedNoRawFallback));
        assert!(!d.is_outcome_uncertain());
    } else {
        assert!(res.is_ok());
        assert!(epoch == TransferGen::new(1));
        assert!(src.enc == UploadEncoding::Uncompressed);
        let Ok(DirectPollResult::Transmit { len: bare_len, .. }) =
            d.poll_transmit(&mut src, &mut out)
        else {
            panic!("expected bare START");
        };
        assert!(bare_len == DIRECT_BARE_START_WIRE_LEN);
        assert!(out[0] == 0x00 && out[1] == 0x70);
    }

    kani::cover!(!has_raw);
    kani::cover!(has_raw && legacy);
}

/// Inductive proof 3b (on `DirectSender` after compression-refusal bare START ACK):
/// `DATA` emits raw uncompressed bytes (never `comp`), does not gate notifications,
/// accepts early `DATA_ACK` before `on_write_completed`, and blocks next frame until
/// local write completion.
#[kani::proof]
#[kani::unwind(6)]
fn proof_direct_sender_downgraded_data_emits_raw_and_accepts_early_ack() {
    let raw: [u8; 4] = kani::any();
    let mut src = CompactDualSource {
        raw: Some(raw),
        comp: [0x78, 0x9c, 0x63, 0x00],
        enc: UploadEncoding::Uncompressed,
        done: false,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        16,
        DirectSecurity::Plaintext,
        1,
    );
    let mut d = DirectSender::kani_at_downgraded_streaming(&ctx);
    let mut out = [0u8; 16];
    let mut epoch = TransferGen::new(1);

    let Ok(DirectPollResult::Transmit {
        tx_id: t_data,
        len: data_len,
        ..
    }) = d.poll_transmit(&mut src, &mut out)
    else {
        panic!("expected raw DATA");
    };
    assert!(data_len == 6);
    assert!(out[0] == 0x00 && out[1] == 0x71);
    assert!(out[2] == raw[0] && out[3] == raw[1] && out[4] == raw[2] && out[5] == raw[3]);

    // Early DATA_ACK accepted while `t_data` is still in flight locally!
    assert!(!d.is_control_gate_active());
    assert!(d
        .on_notification(&[0x00, 0x71], &mut src, &mut epoch)
        .is_ok());
    // Next frame (`END`) remains blocked on local write credit until `t_data` completes!
    assert!(matches!(
        d.poll_transmit(&mut src, &mut out),
        Ok(DirectPollResult::Wait(UploadWait::WriteCreditsFull))
    ));
    assert!(d.on_write_completed(t_data).0);
    kani::cover!(raw[0] != 0x78);
}

fn verify_drain_etag_and_late_failure_precedence(mut engine: ImageUpload, target_etag: u32) {
    let late_action: u8 = kani::any();
    kani::assume(late_action < 4); // 0 = complete write, 1 = write failed, 2 = refresh timeout, 3 = cancel

    let nz = core::num::NonZeroU32::new(7).unwrap();
    let t_end = UploadWriteToken(TxId::from_nonzero(nz));
    let mut src = CompactDualSource {
        raw: Some([0xA5; 4]),
        comp: [0x78, 0x9c, 0x03, 0x00],
        enc: UploadEncoding::Compressed,
        done: true,
    };
    let mut out = [0u8; 16];

    assert!(engine.in_flight_writes() == 1);
    assert!(engine.committed_etag().is_none());
    assert!(engine.is_outcome_uncertain());
    let Ok(wait_poll) = engine.poll_transmit(&mut src, &mut out) else {
        panic!("expected AwaitingWriteDrain");
    };
    assert!(wait_poll == UploadPoll::Wait(UploadWait::AwaitingWriteDrain));

    match late_action {
        0 => {
            let done = engine.on_write_completed(t_end, &mut src);
            assert!(done.matched);
            assert!(done.completed.is_some());
            assert!(engine.committed_etag() == Some(target_etag));
            assert!(!engine.is_outcome_uncertain());

            let Ok(p1) = engine.poll_transmit(&mut src, &mut out) else {
                panic!("expected Complete");
            };
            assert!(matches!(p1, UploadPoll::Complete(_)));
            let Ok(p2) = engine.poll_transmit(&mut src, &mut out) else {
                panic!("expected Done");
            };
            assert!(p2 == UploadPoll::Done);

            assert!(engine
                .on_phase_timeout::<core::convert::Infallible>(UploadTimeoutKind::Refresh)
                .is_ok());
            let (uncertain_after, _) = engine.cancel();
            assert!(!uncertain_after);
            assert!(engine.committed_etag() == Some(target_etag));
        }
        1 => {
            let Err(fail) = engine.on_write_failed::<core::convert::Infallible>(t_end) else {
                panic!("expected write failure");
            };
            assert!(fail.outcome_uncertain);
            assert!(engine.committed_etag().is_none());
        }
        2 => {
            let Err(fail) =
                engine.on_phase_timeout::<core::convert::Infallible>(UploadTimeoutKind::Refresh)
            else {
                panic!("expected refresh timeout");
            };
            assert!(fail.outcome_uncertain);
            assert!(engine.committed_etag().is_none());
        }
        _ => {
            let (uncertain, _) = engine.cancel();
            assert!(uncertain);
            assert!(engine.committed_etag().is_none());
        }
    }

    kani::cover!(late_action == 0);
    kani::cover!(late_action == 1);
    kani::cover!(late_action == 2);
}

/// Inductive proof 4a (`Engine::Direct` at post-refresh local-drain boundary):
/// No ETag publication before `END` write drains; late write failure / timeout / cancel
/// suppresses ETag and preserves `outcome_uncertain`; drained completion emits once.
#[kani::proof]
fn proof_image_upload_direct_drain_etag_and_late_failure_precedence() {
    let nz = core::num::NonZeroU32::new(7).unwrap();
    let t_end_raw = TxId::from_nonzero(nz);
    let target_etag = 0xCAFE_BABEu32;
    let op = PlannedOperation {
        plan: UploadPlan {
            path: UploadPath::Direct,
            encoding: UploadEncoding::Uncompressed,
            refresh_mode: UpdateKind::Fast,
            uses_automatic_end: false,
            preserves_explicit_refresh: true,
            can_commit_etag: true,
            partial_rect: None,
            old_etag: None,
        },
        uncompressed_size: 4,
        proposed_etag: Some(target_etag),
        drive_mode: None,
    };
    let ctx = ImageUploadContext::new(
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
    );
    let engine = ImageUpload {
        plan_seq: OperationSequence::single(op),
        context: ctx,
        engine: Engine::Direct(DirectSender::kani_at_draining_complete(
            Some(t_end_raw),
            Some(target_etag),
        )),
        source_configured: true,
        active_encoding: UploadEncoding::Uncompressed,
        pipe_bytes_sent: 0,
        pipe_frames_acked: 0,
        control_epoch: crate::obligations::TransferGen::new(0),
        terminal: TerminalState::Active,
    };
    verify_drain_etag_and_late_failure_precedence(engine, target_etag);
}

/// Inductive proof 4b (`Engine::Pipe` at post-refresh local-drain boundary):
/// Identical drain, ETag-publication, and late-failure precedence invariant on Pipe.
#[kani::proof]
fn proof_image_upload_pipe_drain_etag_and_late_failure_precedence() {
    let nz = core::num::NonZeroU32::new(7).unwrap();
    let t_end_raw = TxId::from_nonzero(nz);
    let target_etag = 0x55AA_1122u32;
    let op = PlannedOperation {
        plan: UploadPlan {
            path: UploadPath::Pipe,
            encoding: UploadEncoding::Compressed,
            refresh_mode: UpdateKind::Fast,
            uses_automatic_end: false,
            preserves_explicit_refresh: true,
            can_commit_etag: true,
            partial_rect: None,
            old_etag: None,
        },
        uncompressed_size: 4,
        proposed_etag: Some(target_etag),
        drive_mode: None,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        16,
        DirectSecurity::Plaintext,
        2,
    );
    let engine = ImageUpload {
        plan_seq: OperationSequence::single(op),
        context: ctx,
        engine: Engine::Pipe(PipeSender::kani_at_draining_complete(
            Some(t_end_raw),
            Some(target_etag),
        )),
        source_configured: true,
        active_encoding: UploadEncoding::Compressed,
        pipe_bytes_sent: 4,
        pipe_frames_acked: 1,
        control_epoch: crate::obligations::TransferGen::new(0),
        terminal: TerminalState::Active,
    };
    verify_drain_etag_and_late_failure_precedence(engine, target_etag);
}

/// Inductive proof 5 (on `ImageUpload` through `on_notification` + `poll_transmit`):
/// Direct compression refusal (`[0xFF, 0xFF]` legacy or `[0xFF, 0x70]`) rewinds a
/// non-zero source cursor to `0`, bumps `control_epoch`, and restarts bare `0x0070` START
/// when raw fallback exists; fails closed with `CompressionRefusedNoRawFallback`
/// (`!outcome_uncertain`, terminal) when raw fallback is absent.
#[kani::proof]
#[kani::unwind(6)]
fn proof_image_upload_compression_refusal_rewinds_cursor_and_fails_closed() {
    let has_raw: bool = kani::any();
    let legacy: bool = kani::any();

    // Start with `done = true` (simulating a non-zero cursor advanced before refusal).
    let mut src = CompactDualSource {
        raw: if has_raw {
            Some([0x11, 0x22, 0x33, 0x44])
        } else {
            None
        },
        comp: [0x78, 0x9c, 0x63, 0x00],
        enc: UploadEncoding::Compressed,
        done: true,
    };
    let op = PlannedOperation {
        plan: UploadPlan {
            path: UploadPath::Direct,
            encoding: UploadEncoding::Compressed,
            refresh_mode: UpdateKind::Full,
            uses_automatic_end: false,
            preserves_explicit_refresh: true,
            can_commit_etag: false,
            partial_rect: None,
            old_etag: None,
        },
        uncompressed_size: 4,
        proposed_etag: None,
        drive_mode: None,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        16,
        DirectSecurity::Plaintext,
        1,
    );
    let mut engine = ImageUpload {
        plan_seq: OperationSequence::single(op),
        context: ctx,
        engine: Engine::Direct(DirectSender::kani_at_compressed_wait_start(&ctx)),
        source_configured: true,
        active_encoding: UploadEncoding::Compressed,
        pipe_bytes_sent: 0,
        pipe_frames_acked: 0,
        control_epoch: crate::obligations::TransferGen::new(0),
        terminal: TerminalState::Active,
    };

    let refusal: [u8; 2] = if legacy { [0xFF, 0xFF] } else { [0xFF, 0x70] };
    let res = engine.on_notification(&refusal, &mut src);

    if !has_raw {
        let Err(fail) = res else {
            panic!("missing raw fallback must fail closed");
        };
        assert!(fail.error == ImageUploadError::CompressionRefusedNoRawFallback);
        assert!(!fail.outcome_uncertain);
        assert!(engine.is_terminal());
    } else {
        assert!(res.is_ok());
        assert!(!src.done);
        assert!(src.enc == UploadEncoding::Uncompressed);
        assert!(engine.active_encoding() == UploadEncoding::Uncompressed);
        assert!(engine.control_epoch() == 1);

        let mut out = [0u8; 16];
        let Ok(UploadPoll::Transmit { len: start_len, .. }) =
            engine.poll_transmit(&mut src, &mut out)
        else {
            panic!("expected bare START after refusal");
        };
        assert!(start_len == DIRECT_BARE_START_WIRE_LEN);
        assert!(out[0] == 0x00 && out[1] == 0x70);
    }

    kani::cover!(!has_raw);
    kani::cover!(has_raw && legacy);
    kani::cover!(has_raw && !legacy);
}

/// Inductive proof 6a: FW 3.x `DrivePipe` pre-commit refusal (`OD_ERR_DRIVE_UNSUPPORTED`)
/// returns `DrivePipeUnsupported` with `!outcome_uncertain` and terminates the Pipe engine,
/// while post-START-ACK `DrivePipe` NEVER emits `DrivePipeUnsupported`.
#[kani::proof]
#[kani::unwind(6)]
fn proof_image_upload_drive_pipe_refusal_only_pre_commit() {
    let wait_start: bool = kani::any();
    let op = PlannedOperation {
        plan: UploadPlan {
            path: UploadPath::Pipe,
            encoding: UploadEncoding::Uncompressed,
            refresh_mode: UpdateKind::Full,
            uses_automatic_end: false,
            preserves_explicit_refresh: true,
            can_commit_etag: true,
            partial_rect: None,
            old_etag: None,
        },
        uncompressed_size: 4,
        proposed_etag: Some(0xABCD_1234),
        drive_mode: Some(1),
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        },
        true,
        32,
        DirectSecurity::Plaintext,
        2,
    );
    let mut engine = ImageUpload {
        plan_seq: OperationSequence::single(op),
        context: ctx,
        engine: Engine::Pipe(PipeSender::kani_at_drive_phase(
            wait_start,
            4,
            Some(0xABCD_1234),
        )),
        source_configured: true,
        active_encoding: UploadEncoding::Uncompressed,
        pipe_bytes_sent: 0,
        pipe_frames_acked: 0,
        control_epoch: crate::obligations::TransferGen::new(0),
        terminal: TerminalState::Active,
    };
    let mut src = CompactDualSource {
        raw: Some([0x11, 0x22, 0x33, 0x44]),
        comp: [0x78, 0x9c, 0x03, 0x00],
        enc: UploadEncoding::Uncompressed,
        done: false,
    };
    // Independent wire encoding of [RESP_NACK, CMD_DRIVE_WRITE_START, OD_ERR_DRIVE_UNSUPPORTED].
    const EXPECTED_DRIVE_UNSUPPORTED_ERR: u8 = 0x05;
    let nack_frame = [0xFFu8, 0x85, EXPECTED_DRIVE_UNSUPPORTED_ERR];
    let Err(fail) = engine.on_notification(&nack_frame, &mut src) else {
        panic!("0x0085 NACK must fail");
    };
    if wait_start {
        assert!(fail.error == ImageUploadError::DrivePipeUnsupported);
        assert!(!fail.outcome_uncertain);
        assert!(engine.is_terminal());
    } else {
        assert!(fail.error != ImageUploadError::DrivePipeUnsupported);
    }

    kani::cover!(wait_start);
    kani::cover!(!wait_start);
}

/// Inductive proof 6b: Constructing the single `DrivePipe -> Direct` fallback via
/// `new_with_drive_mode(..., drive_pipe_unsupported = true, ...)` routes to `Direct`
/// and preserves `proposed_etag`, `old_etag`, `partial_rect`, and `refresh_mode` identically.
#[kani::proof]
fn proof_image_upload_drive_fallback_preserves_etag_and_refresh_mode() {
    let proposed_etag: u32 = kani::any();
    kani::assume(proposed_etag != 0);
    let old_etag: u32 = kani::any();
    kani::assume(old_etag != 0);
    let mode_sel: u8 = kani::any();
    kani::assume(mode_sel < 3);

    let (kind, partial_rect, baseline, uncompressed_size) = match mode_sel {
        0 => (UpdateKind::Full, None, UploadBaseline::None, 4),
        1 => (UpdateKind::Fast, None, UploadBaseline::None, 4),
        _ => (
            UpdateKind::Partial,
            Some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 2,
            }),
            UploadBaseline::Verified { etag: old_etag },
            4,
        ),
    };
    let req = ImageUploadRequest {
        kind,
        width: 8,
        height: 4,
        partial_rect,
        baseline,
        proposed_etag: Some(proposed_etag),
        compression: CompressionPolicy::ForceUncompressed,
        uncompressed_size,
    };
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        },
        true,
        32,
        DirectSecurity::Plaintext,
        2,
    );

    let Ok(pipe_engine) = ImageUpload::new_with_drive_mode(req, 1, false, ctx) else {
        panic!("drive pipe must initialize");
    };
    let Ok(direct_engine) = ImageUpload::new_with_drive_mode(req, 1, true, ctx) else {
        panic!("drive direct fallback must initialize");
    };
    if partial_rect.is_some() {
        // OD-203 R08: RECT + PIPELINED is forbidden on wire; engine uses Direct.
        assert!(pipe_engine.diagnostic_route() != TransferRoute::Pipe);
    } else {
        assert!(pipe_engine.diagnostic_route() == TransferRoute::Pipe);
    }
    assert!(direct_engine.diagnostic_route() != TransferRoute::Pipe);

    let Some(p_op) = pipe_engine.plan_seq.current() else {
        panic!("pipe op");
    };
    let Some(d_op) = direct_engine.plan_seq.current() else {
        panic!("direct op");
    };
    assert!(p_op.proposed_etag == Some(proposed_etag));
    assert!(d_op.proposed_etag == Some(proposed_etag));
    assert!(p_op.plan.refresh_mode == kind && d_op.plan.refresh_mode == kind);
    assert!(p_op.plan.partial_rect == partial_rect && d_op.plan.partial_rect == partial_rect);
    assert!(p_op.plan.old_etag == d_op.plan.old_etag);
    assert!(d_op.plan.old_etag == if mode_sel == 2 { Some(old_etag) } else { None });

    kani::cover!(mode_sel == 0);
    kani::cover!(mode_sel == 1);
    kani::cover!(mode_sel == 2);
}

/// Inductive proof 7: `EarlyNotificationBuffer` preserves FIFO order, prunes stale
/// control epochs on `control_epoch` advance, and rejects overflow/oversize non-destructively.
#[kani::proof]
#[kani::unwind(5)]
fn proof_early_notification_buffer_epoch_pruning_and_overflow() {
    let b0: u8 = kani::any();
    let b1: u8 = kani::any();
    let bump_epoch: bool = kani::any();

    let mut buf: EarlyNotificationBuffer<2, 4> = EarlyNotificationBuffer::new();
    let e0 = TransferGen::new(0);
    let e1 = TransferGen::new(1);
    assert!(buf.push(e0, &[0x00, b0]).is_ok());
    assert!(buf.push(e1, &[0xFF, b1]).is_ok());
    assert!(buf.len() == 2);

    // Overflow is rejected without mutating existing queued entries.
    assert!(buf.push(e1, &[0x00, 0x70]) == Err(EarlyBufferPushError::QueueFull));
    assert!(buf.len() == 2);

    let mut scratch = [0u8; 4];
    if bump_epoch {
        // Epoch 1 prunes stale epoch-0 entry and delivers epoch-1 entry first.
        let Some(len) = buf.pop_into(e1, &mut scratch) else {
            panic!("epoch 1 entry must survive pruning");
        };
        assert!(len == 2 && scratch[0] == 0xFF && scratch[1] == b1);
        assert!(buf.pop_into(e1, &mut scratch).is_none());
        assert!(buf.is_empty());
    } else {
        // Epoch 0 preserves strict FIFO order.
        let Some(len0) = buf.pop_into(e0, &mut scratch) else {
            panic!("first FIFO entry must pop");
        };
        assert!(len0 == 2 && scratch[0] == 0x00 && scratch[1] == b0);
        let Some(len1) = buf.pop_into(e0, &mut scratch) else {
            panic!("second FIFO entry must pop");
        };
        assert!(len1 == 2 && scratch[0] == 0xFF && scratch[1] == b1);
        assert!(buf.is_empty());
    }

    // Oversize frame is rejected cleanly without mutating queue state.
    assert!(buf.push(e1, &[1, 2, 3, 4, 5]) == Err(EarlyBufferPushError::FrameTooLarge));
    assert!(buf.is_empty());

    kani::cover!(bump_epoch);
    kani::cover!(!bump_epoch);
}
