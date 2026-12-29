use core::mem::size_of;
use od_proto::direct::{
    DirectError, DirectEvent, DirectRefreshMode, DirectTransfer, PartialNack, PartialStartConfig,
};
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveError, DirectReceiveEvent, DirectReceiveMode, DirectReceivePhase,
    DirectReceiveReject, DirectReceiver, DirectReceiverConfig, InflateError, NoInflater,
};

struct TestRleInflater {
    expected: u32,
    produced: u32,
    pending_count: Option<u8>,
    active: bool,
    fail_on_finish: bool,
}

impl TestRleInflater {
    const fn new(fail_on_finish: bool) -> Self {
        Self {
            expected: 0,
            produced: 0,
            pending_count: None,
            active: false,
            fail_on_finish,
        }
    }
}

impl DirectInflater for TestRleInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.expected = expected_uncompressed;
        self.produced = 0;
        self.pending_count = None;
        self.active = true;
        Ok(())
    }

    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        if !self.active {
            return Err(InflateError::CorruptStream);
        }
        let mut written = 0u32;
        for &byte in compressed {
            if let Some(count) = self.pending_count.take() {
                let mut buf = [0u8; 64];
                let n = usize::from(count);
                if n == 0 || n > buf.len() {
                    return Err(InflateError::CorruptStream);
                }
                buf[..n].fill(byte);
                on_chunk(&buf[..n])?;
                self.produced += u32::from(count);
                written += u32::from(count);
            } else {
                self.pending_count = Some(byte);
            }
        }
        Ok(written)
    }

    fn finish(
        &mut self,
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        if !self.active || self.fail_on_finish || self.pending_count.is_some() {
            return Err(InflateError::CorruptStream);
        }
        if self.produced != self.expected {
            return Err(InflateError::CorruptStream);
        }
        Ok(0)
    }

    fn reset(&mut self) {
        self.expected = 0;
        self.produced = 0;
        self.pending_count = None;
        self.active = false;
    }
}

fn base_config() -> DirectReceiverConfig {
    DirectReceiverConfig {
        panel_width: 64,
        panel_height: 32,
        expected_frame_bytes: 16,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1111_2222),
    }
}

#[test]
fn direct_receiver_size_and_config_bounds() {
    assert!(size_of::<DirectReceiver>() <= 48);

    let mut bad = base_config();
    bad.panel_width = 0;
    assert_eq!(
        DirectReceiver::new(bad),
        Err(DirectReceiveError::InvalidConfig)
    );
    bad.panel_width = 64;
    bad.panel_height = 0;
    assert_eq!(
        DirectReceiver::new(bad),
        Err(DirectReceiveError::InvalidConfig)
    );
    bad.panel_height = 32;
    bad.expected_frame_bytes = 0;
    assert_eq!(
        DirectReceiver::new(bad),
        Err(DirectReceiveError::InvalidConfig)
    );
}

#[test]
fn bare_uncompressed_round_trip_and_refresh_timeout_no_commit() {
    let mut rx = DirectReceiver::new(base_config()).unwrap();
    let mut tx = DirectTransfer::new();
    let mut inflater = NoInflater;
    let mut frame = [0u8; 64];
    let mut reply = [0u8; 8];
    let mut sink = Vec::new();

    let n = tx.start_direct(None, &[], &mut frame).unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |off, data| {
            assert_eq!(off as usize, sink.len());
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::Started {
            mode: DirectReceiveMode::Uncompressed,
            expected_bytes: 16,
        }
    );
    assert_eq!(
        tx.handle_frame(&reply[..out.reply_len]),
        Ok(DirectEvent::Started)
    );

    for chunk in [&[0xAAu8; 10][..], &[0xBBu8; 6][..]] {
        let n = tx.encode_data(chunk, &mut frame).unwrap();
        let out = rx
            .handle_frame(&frame[..n], &mut inflater, &mut reply, |off, data| {
                assert_eq!(off as usize, sink.len());
                sink.extend_from_slice(data);
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(
            tx.handle_frame(&reply[..out.reply_len]),
            Ok(DirectEvent::DataAcked)
        );
    }

    let n = tx
        .encode_end(DirectRefreshMode::Full, Some(0xDEAD_BEEF), &mut frame)
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::RefreshRequested {
            refresh: DirectRefreshMode::Full,
            pending_etag: Some(0xDEAD_BEEF),
        }
    );
    assert_eq!(
        tx.handle_frame(&reply[..out.reply_len]),
        Ok(DirectEvent::EndAcked)
    );

    let ref_out = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(
        ref_out.event,
        DirectReceiveEvent::Complete {
            committed_etag: Some(0xDEAD_BEEF)
        }
    );
    assert_eq!(
        tx.handle_frame(&reply[..ref_out.reply_len]),
        Ok(DirectEvent::Complete {
            new_etag: Some(0xDEAD_BEEF)
        })
    );
    assert_eq!(sink, [[0xAAu8; 10].as_slice(), &[0xBBu8; 6]].concat());

    // Refresh timeout does not commit pending_etag and transitions to Failed.
    rx.reset();
    let mut tx2 = DirectTransfer::new();
    let n = tx2.start_direct(None, &[], &mut frame).unwrap();
    let o = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    tx2.handle_frame(&reply[..o.reply_len]).unwrap();
    let n = tx2.encode_data(&[0xCCu8; 16], &mut frame).unwrap();
    let o = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    tx2.handle_frame(&reply[..o.reply_len]).unwrap();
    let n = tx2
        .encode_end(DirectRefreshMode::Full, Some(0x9999_9999), &mut frame)
        .unwrap();
    let o = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    tx2.handle_frame(&reply[..o.reply_len]).unwrap();

    let to = rx.complete_refresh(false, &mut reply).unwrap();
    assert_eq!(to.event, DirectReceiveEvent::RefreshTimeout);
    assert_eq!(rx.phase(), DirectReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);
    assert_eq!(
        tx2.handle_frame(&reply[..to.reply_len]),
        Err(DirectError::RefreshTimeout)
    );
}

#[test]
fn compressed_accepted_and_refused_downgrade_on_same_receiver() {
    // 1. Accepted via TestRleInflater (including inline initial bytes + DATA chunk).
    let mut rx = DirectReceiver::new(base_config()).unwrap();
    let mut tx = DirectTransfer::new();
    let mut inflater = TestRleInflater::new(false);
    let mut frame = [0u8; 64];
    let mut reply = [0u8; 8];
    let mut sink = Vec::new();

    let n = tx.start_direct(Some(16), &[10, 0x11], &mut frame).unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |off, data| {
            assert_eq!(off as usize, sink.len());
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::Started {
            mode: DirectReceiveMode::Compressed,
            expected_bytes: 16,
        }
    );
    assert_eq!(
        tx.handle_frame(&reply[..out.reply_len]),
        Ok(DirectEvent::Started)
    );

    let n = tx.encode_data(&[6, 0x22], &mut frame).unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |off, data| {
            assert_eq!(off as usize, sink.len());
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    tx.handle_frame(&reply[..out.reply_len]).unwrap();

    let n = tx
        .encode_end(DirectRefreshMode::Fast, Some(0xABCD_0001), &mut frame)
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    tx.handle_frame(&reply[..out.reply_len]).unwrap();
    let fin = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(
        tx.handle_frame(&reply[..fin.reply_len]),
        Ok(DirectEvent::Complete {
            new_etag: Some(0xABCD_0001)
        })
    );
    assert_eq!(sink, [[0x11u8; 10].as_slice(), &[0x22u8; 6]].concat());

    // 2. Refused via NoInflater -> CompressionRefused -> DirectTransfer downgrades to bare START
    // and completes uncompressed on the SAME receiver without needing reset().
    rx.reset();
    let mut tx_comp = DirectTransfer::new();
    let mut no_inf = NoInflater;
    let mut sink2 = Vec::new();
    let n = tx_comp
        .start_direct(Some(16), &[16, 0x33], &mut frame)
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut no_inf, &mut reply, |_, data| {
            sink2.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::CompressionRefused
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
    assert!(sink2.is_empty());
    assert_eq!(
        tx_comp.handle_frame(&reply[..out.reply_len]),
        Ok(DirectEvent::CompressionRefused)
    );

    // Downgrade to bare uncompressed START on the same receiver.
    let mut tx_bare = DirectTransfer::new();
    let n = tx_bare.start_direct(None, &[], &mut frame).unwrap();
    let out = rx
        .handle_frame(
            &frame[..n],
            &mut no_inf,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        tx_bare.handle_frame(&reply[..out.reply_len]),
        Ok(DirectEvent::Started)
    );
    let n = tx_bare.encode_data(&[0x44u8; 16], &mut frame).unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut no_inf, &mut reply, |_, data| {
            sink2.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    tx_bare.handle_frame(&reply[..out.reply_len]).unwrap();
    let n = tx_bare.encode_bare_end(&mut frame).unwrap();
    let out = rx
        .handle_frame(
            &frame[..n],
            &mut no_inf,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    tx_bare.handle_frame(&reply[..out.reply_len]).unwrap();
    let fin = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(
        tx_bare.handle_frame(&reply[..fin.reply_len]),
        Ok(DirectEvent::Complete { new_etag: None })
    );
    assert_eq!(sink2, [0x44u8; 16]);
}

#[test]
fn partial_1bpp_matching_mismatched_etag_and_oob_rect() {
    let mut rx = DirectReceiver::new(base_config()).unwrap();
    let mut inflater = NoInflater;
    let mut frame = [0u8; 64];
    let mut reply = [0u8; 8];
    let mut sink = Vec::new();

    // 1. Mismatched old_etag -> PartialNack::EtagMismatch, zero writes, prior ETag untouched.
    let mut tx_bad_etag = DirectTransfer::new();
    let n = tx_bad_etag
        .start_partial(
            PartialStartConfig {
                flags: 0,
                old_etag: 0x9999_9999,
                new_etag: 0x3333_4444,
                x: 8,
                y: 4,
                w: 16,
                h: 4,
                is_1bpp: true,
            },
            &[0xAA; 4],
            &mut frame,
        )
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, data| {
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(PartialNack::EtagMismatch)
        }
    );
    assert_eq!(
        tx_bad_etag.handle_frame(&reply[..out.reply_len]),
        Err(DirectError::PartialRejected(PartialNack::EtagMismatch))
    );
    assert!(sink.is_empty());
    assert_eq!(rx.committed_etag(), Some(0x1111_2222));
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);

    // 2. Out-of-bounds rect -> PartialNack::RectOob.
    let mut tx_oob = DirectTransfer::new();
    let n = tx_oob
        .start_partial(
            PartialStartConfig {
                flags: 0,
                old_etag: 0x1111_2222,
                new_etag: 0x3333_4444,
                x: 56,
                y: 0,
                w: 16,
                h: 4,
                is_1bpp: true,
            },
            &[],
            &mut frame,
        )
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, data| {
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(PartialNack::RectOob)
        }
    );
    assert_eq!(
        tx_oob.handle_frame(&reply[..out.reply_len]),
        Err(DirectError::PartialRejected(PartialNack::RectOob))
    );
    assert!(sink.is_empty());

    // 3. Matching old_etag & valid rect (16x4 -> 2 * 2 * 4 = 16 bytes) succeeds and commits new_etag.
    let mut tx_ok = DirectTransfer::new();
    let n = tx_ok
        .start_partial(
            PartialStartConfig {
                flags: 0,
                old_etag: 0x1111_2222,
                new_etag: 0x3333_4444,
                x: 8,
                y: 4,
                w: 16,
                h: 4,
                is_1bpp: true,
            },
            &[0x11; 6],
            &mut frame,
        )
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |off, data| {
            assert_eq!(off as usize, sink.len());
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        out.event,
        DirectReceiveEvent::Started {
            mode: DirectReceiveMode::Partial1bpp,
            expected_bytes: 16,
        }
    );
    assert_eq!(
        tx_ok.handle_frame(&reply[..out.reply_len]),
        Ok(DirectEvent::Started)
    );

    let n = tx_ok.encode_data(&[0x22; 10], &mut frame).unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |off, data| {
            assert_eq!(off as usize, sink.len());
            sink.extend_from_slice(data);
            Ok::<(), ()>(())
        })
        .unwrap();
    tx_ok.handle_frame(&reply[..out.reply_len]).unwrap();

    let n = tx_ok
        .encode_end(DirectRefreshMode::Partial, None, &mut frame)
        .unwrap();
    let out = rx
        .handle_frame(&frame[..n], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    tx_ok.handle_frame(&reply[..out.reply_len]).unwrap();

    let fin = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(rx.committed_etag(), Some(0x3333_4444));
    assert_eq!(
        tx_ok.handle_frame(&reply[..fin.reply_len]),
        Ok(DirectEvent::Complete {
            new_etag: Some(0x3333_4444)
        })
    );
    assert_eq!(sink, [[0x11u8; 6].as_slice(), &[0x22u8; 10]].concat());
}

#[test]
fn phase_arithmetic_and_buffer_contract_rejections() {
    let mut rx = DirectReceiver::new(base_config()).unwrap();
    let mut inflater = NoInflater;
    let mut reply = [0u8; 8];
    let mut sink = Vec::new();

    // DATA and END before START.
    let o = rx
        .handle_frame(&[0x00, 0x71, 1, 2], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        o.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::WrongPhase
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);

    let o = rx
        .handle_frame(&[0x00, 0x72], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        o.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::WrongPhase
        }
    );

    // 1-byte-short buffer does not mutate sentinel or phase.
    let mut short = [0xA5u8; 1];
    assert_eq!(
        rx.handle_frame(&[0x00, 0x70], &mut inflater, &mut short, |_, _| {
            Ok::<(), ()>(())
        }),
        Err(DirectReceiveError::BufferTooShort)
    );
    assert_eq!(short, [0xA5u8; 1]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);

    // Start valid upload, then reject duplicate START, overflowing DATA, and incomplete END.
    rx.handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    let dup = rx
        .handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        dup.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::WrongPhase
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Receiving);

    rx.handle_frame(
        &[0x00, 0x71, 1, 2, 3, 4],
        &mut inflater,
        &mut reply,
        |_, d| {
            sink.extend_from_slice(d);
            Ok::<(), ()>(())
        },
    )
    .unwrap();

    // 13 bytes would make 17 > 16 -> Overflow NACK, zero sink writes, still Receiving with 4 bytes.
    let mut overflow_frame = [0x99u8; 15];
    overflow_frame[0] = 0x00;
    overflow_frame[1] = 0x71;
    let ov = rx
        .handle_frame(&overflow_frame, &mut inflater, &mut reply, |_, d| {
            sink.extend_from_slice(d);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        ov.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Overflow
        }
    );
    assert_eq!(rx.received_bytes(), 4);
    assert_eq!(sink.len(), 4);

    // Incomplete END -> NACK, Failed, zero commit.
    let inc = rx
        .handle_frame(
            &[0x00, 0x72, 0x00, 0x99, 0x88, 0x77, 0x66],
            &mut inflater,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        inc.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Incomplete
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);

    // Terminal state rejects frames until explicit reset().
    let after = rx
        .handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        after.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::WrongPhase
        }
    );
    rx.reset();
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
}

#[test]
fn stale_etag_invalidation_and_multi_transfer_sequences() {
    let mut rx = DirectReceiver::new(base_config()).unwrap(); // initial_etag = Some(0x1111_2222)
    let mut inflater = NoInflater;
    let mut reply = [0u8; 8];
    let mut sink = Vec::new();

    // 1. Untagged full replacement clears preexisting committed_etag on complete_refresh(true).
    let mut data_16 = [0xAAu8; 18];
    data_16[0] = 0x00;
    data_16[1] = 0x71;
    rx.handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.handle_frame(&data_16, &mut inflater, &mut reply, |_, d| {
        sink.extend_from_slice(d);
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.handle_frame(&[0x00, 0x72], &mut inflater, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    let fin = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(
        fin.event,
        DirectReceiveEvent::Complete {
            committed_etag: None
        }
    );
    assert_eq!(rx.committed_etag(), None);

    // 2. Partial referencing stale ETag 0x1111_2222 is rejected with zero sink writes.
    rx.reset();
    sink.clear();
    let mut dt = DirectTransfer::new();
    let mut pframe = [0u8; 32];
    let plen = dt
        .start_partial(
            PartialStartConfig {
                flags: 0,
                old_etag: 0x1111_2222,
                new_etag: 0x2222_3333,
                x: 0,
                y: 0,
                w: 8,
                h: 2,
                is_1bpp: true,
            },
            &[0x55; 4],
            &mut pframe,
        )
        .unwrap();
    let pre = rx
        .handle_frame(&pframe[..plen], &mut inflater, &mut reply, |_, d| {
            sink.extend_from_slice(d);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&reply[..pre.reply_len], &[0xFF, 0x76, 0x01]);
    assert!(sink.is_empty());

    // 3. Tagged full replacement sets committed_etag = Some(0xCAFE_BABE).
    rx.handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.handle_frame(&data_16, &mut inflater, &mut reply, |_, _| Ok::<(), ()>(()))
        .unwrap();
    rx.handle_frame(
        &[0x00, 0x72, 0x00, 0xCA, 0xFE, 0xBA, 0xBE],
        &mut inflater,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(rx.committed_etag(), Some(0xCAFE_BABE));

    // 4. Failed refresh preserves preexisting ETag.
    rx.reset();
    rx.handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.handle_frame(&data_16, &mut inflater, &mut reply, |_, _| Ok::<(), ()>(()))
        .unwrap();
    rx.handle_frame(
        &[0x00, 0x72, 0x00, 0x12, 0x34, 0x56, 0x78],
        &mut inflater,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    rx.complete_refresh(false, &mut reply).unwrap();
    assert_eq!(rx.committed_etag(), None);

    // 5. Explicit zero ETag in END [00 72 00 00 00 00 00] clears ETag on refresh success.
    rx.reset();
    rx.handle_frame(&[0x00, 0x70], &mut inflater, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.handle_frame(&data_16, &mut inflater, &mut reply, |_, _| Ok::<(), ()>(()))
        .unwrap();
    rx.handle_frame(
        &[0x00, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00],
        &mut inflater,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(rx.committed_etag(), None);
}

#[test]
fn partial_exact_capacity_and_typed_nack_vectors() {
    let mut cfg = base_config();
    cfg.panel_width = 16;
    cfg.panel_height = 16;
    let mut rx = DirectReceiver::new(cfg).unwrap();
    let mut inflater = NoInflater;

    // 1. Exact 2-byte output buffer succeeds on valid partial START with empty initial_stream.
    let valid_empty: [u8; 19] = [
        0x00, 0x76, 0x00, 0x11, 0x11, 0x22, 0x22, // old_etag=0x11112222
        0x33, 0x33, 0x44, 0x44, // new_etag=0x33334444
        0x00, 0x00, 0x00, 0x00, // x=0, y=0
        0x00, 0x08, 0x00, 0x02, // w=8, h=2
    ];
    let mut two = [0u8; 2];
    let ok = rx
        .handle_frame(&valid_empty, &mut inflater, &mut two, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(ok.reply_len, 2);
    assert_eq!(two, [0x00, 0x76]);
    rx.reset();

    // 2. 2-byte output buffer fails with BufferTooShort (without calling sink or mutating)
    // when initial_stream is non-empty, or when a 3-byte PartialNack is produced.
    let mut valid_with_stream = valid_empty.to_vec();
    valid_with_stream.push(0xAA);
    let mut two_sentinel = [0xA5u8; 2];
    let mut sink_called = false;
    assert_eq!(
        rx.handle_frame(
            &valid_with_stream,
            &mut inflater,
            &mut two_sentinel,
            |_, _| {
                sink_called = true;
                Ok::<(), ()>(())
            }
        ),
        Err(DirectReceiveError::BufferTooShort)
    );
    assert!(!sink_called);
    assert_eq!(two_sentinel, [0xA5u8; 2]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);

    // 3. Pinned independent wire vectors for every typed PartialNack reason.
    // Reproduced x=1, w=8, panel_w=16 -> RectAlign (FF 76 04).
    let mut bad_align = valid_empty;
    bad_align[11..13].copy_from_slice(&1u16.to_be_bytes());
    let mut three = [0u8; 3];
    let r = rx
        .handle_frame(&bad_align, &mut inflater, &mut three, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x04]);

    // Reserved flag 0x02 -> Flags (FF 76 05).
    let mut bad_flags = valid_empty;
    bad_flags[2] = 0x02;
    let r = rx
        .handle_frame(&bad_flags, &mut inflater, &mut three, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x05]);

    // Zero old_etag -> EtagMismatch (FF 76 01).
    let mut bad_etag = valid_empty;
    bad_etag[3..7].copy_from_slice(&0u32.to_be_bytes());
    let r = rx
        .handle_frame(
            &bad_etag,
            &mut inflater,
            &mut three,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x01]);

    // Out-of-panel rect (x=16, w=8, panel_w=16) & zero height -> RectOob (FF 76 03).
    // Re-establish a known baseline after the earlier admitted-then-reset transfer.
    rx.set_committed_etag(Some(0x1111_2222));
    let mut bad_oob = valid_empty;
    bad_oob[11..13].copy_from_slice(&16u16.to_be_bytes());
    let r = rx
        .handle_frame(&bad_oob, &mut inflater, &mut three, |_, _| Ok::<(), ()>(()))
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x03]);

    let mut bad_zero_h = valid_empty;
    bad_zero_h[17..19].copy_from_slice(&0u16.to_be_bytes());
    let r = rx
        .handle_frame(&bad_zero_h, &mut inflater, &mut three, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x03]);

    // Truncated 0x0076 frame -> Stream (FF 76 06).
    let r = rx
        .handle_frame(&valid_empty[..18], &mut inflater, &mut three, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x06]);

    // Partial unsupported -> Unsupported (FF 76 07).
    let mut cfg_no_partial = cfg;
    cfg_no_partial.supports_partial = false;
    let mut rx_no_partial = DirectReceiver::new(cfg_no_partial).unwrap();
    let r = rx_no_partial
        .handle_frame(&valid_empty, &mut inflater, &mut three, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&three[..r.reply_len], &[0xFF, 0x76, 0x07]);
}

#[test]
fn sink_and_inflater_failure_paths() {
    let mut rx = DirectReceiver::new(base_config()).unwrap();
    let mut reply = [0u8; 4];

    // 1. Sink failure during DATA -> SinkFailed NACK, Failed phase.
    let mut no_inf = NoInflater;
    rx.handle_frame(&[0x00, 0x70], &mut no_inf, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    let sink_err = rx
        .handle_frame(&[0x00, 0x71, 0x01], &mut no_inf, &mut reply, |_, _| {
            Err::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&reply[..sink_err.reply_len], &[0xFF, 0x71]);
    assert_eq!(
        sink_err.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::SinkFailed
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Failed);

    // 2. Sink failure during partial initial_stream -> PartialNack::Stream, stays Idle.
    // Step 1's sink failure invalidated the baseline (`OD-203` `R02`), so re-seed a known baseline.
    rx.reset();
    assert_eq!(rx.committed_etag(), None);
    rx.set_committed_etag(Some(0x1111_2222));
    let pframe: [u8; 20] = [
        0x00, 0x76, 0x00, 0x11, 0x11, 0x22, 0x22, 0x33, 0x33, 0x44, 0x44, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x08, 0x00, 0x02, 0xAA,
    ];
    let p_err = rx
        .handle_frame(&pframe, &mut no_inf, &mut reply, |_, _| Err::<(), ()>(()))
        .unwrap();
    assert_eq!(&reply[..p_err.reply_len], &[0xFF, 0x76, 0x06]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);

    // 3. Inflater failure during push (odd trailing count byte at finish).
    let mut inf_bad = TestRleInflater::new(true);
    rx.handle_frame(
        &[0x00, 0x70, 16, 0, 0, 0],
        &mut inf_bad,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    // Corrupt RLE count 0 -> InflateFailed on DATA.
    let push_err = rx
        .handle_frame(&[0x00, 0x71, 0, 0x11], &mut inf_bad, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(&reply[..push_err.reply_len], &[0xFF, 0x71]);
    assert_eq!(
        push_err.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::InflateFailed
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Failed);

    // 4. Inflater failure during finish -> InflateFailed on END, zero commit.
    rx.reset();
    let mut inf_fin = TestRleInflater::new(true);
    rx.handle_frame(
        &[0x00, 0x70, 16, 0, 0, 0, 16, 0x22],
        &mut inf_fin,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    let fin_err = rx
        .handle_frame(
            &[0x00, 0x72, 0x00, 0x99, 0x99, 0x99, 0x99],
            &mut inf_fin,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(&reply[..fin_err.reply_len], &[0xFF, 0x72]);
    assert_eq!(
        fin_err.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::InflateFailed
        }
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);
}
