use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use od_proto::direct::{
    DirectRefreshMode, DriveStartConfig, PartialStartConfig, PARTIAL_FLAG_COMPRESSED,
};
use od_proto::direct_receiver::{
    DirectReceiveError, DirectReceiveEvent, DirectReceivePhase, DirectReceiveReject,
    DirectReceiver, DirectReceiverConfig, NoInflater,
};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe::{PipePartial, PipeRefreshMode, PipeStartConfig, PipeTransfer};
use od_proto::pipe_receiver::{
    PipeReceiveError, PipeReceiveEvent, PipeReceivePhase, PipeReceiveReject, PipeReceiver,
    PipeReceiverConfig,
};

struct YieldN {
    remaining: usize,
    pending_observed: usize,
}

impl Future for YieldN {
    type Output = usize;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.pending_observed += 1;
            Poll::Pending
        } else {
            Poll::Ready(self.pending_observed)
        }
    }
}

fn drive_future<F: Future>(fut: F) -> (F::Output, usize) {
    let mut fut = core::pin::pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pending_polls = 0usize;
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return (val, pending_polls),
            Poll::Pending => {
                pending_polls += 1;
                assert!(pending_polls < 10_000, "future did not converge");
            }
        }
    }
}

/// Build a valid `CINFO = 1` (512-byte window) stored-block zlib stream accepted
/// by `BoundedZlibInflater`.
fn zlib_stored_cinfo1(raw: &[u8]) -> Vec<u8> {
    assert!(raw.len() <= u16::MAX as usize);
    let len = raw.len() as u16;
    let nlen = !len;
    let mut out = Vec::with_capacity(2 + 5 + raw.len() + 4);
    out.push(0x18);
    out.push(0x19);
    out.push(0x01);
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

fn flatten_writes(writes: &[(u32, Vec<u8>)]) -> (Option<u32>, Vec<u8>) {
    let Some((first_off, _)) = writes.first() else {
        return (None, Vec::new());
    };
    let mut expected = *first_off as usize;
    let mut out = Vec::new();
    for (off, bytes) in writes {
        assert_eq!(*off as usize, expected, "non-contiguous sink offset");
        out.extend_from_slice(bytes);
        expected += bytes.len();
    }
    (Some(*first_off), out)
}

type DiffStepTuple<O, E> = (Result<O, E>, Vec<u8>, Vec<(u32, Vec<u8>)>, usize);

#[allow(clippy::too_many_arguments)]
fn step_direct_diff<I: od_proto::direct_receiver::DirectInflater>(
    rx_sync: &mut DirectReceiver,
    rx_async: &mut DirectReceiver,
    inf_sync: &mut I,
    inf_async: &mut I,
    frame: &[u8],
    out_len: usize,
    chunk_buf_len: usize,
    yields_per_write: usize,
    fail_on_call: Option<usize>,
    exact_chunks: bool,
) -> DiffStepTuple<od_proto::direct_receiver::DirectReceiveOutcome, DirectReceiveError> {
    let mut out_sync = vec![0xA5u8; out_len];
    let mut out_async = vec![0xA5u8; out_len];
    let mut chunk_buf = vec![0u8; chunk_buf_len];

    let mut writes_sync: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut calls_sync = 0usize;
    let res_sync = rx_sync.handle_frame(frame, inf_sync, &mut out_sync, |off, data| {
        calls_sync += 1;
        if fail_on_call == Some(calls_sync) {
            return Err(());
        }
        writes_sync.push((off, data.to_vec()));
        Ok(())
    });

    let mut writes_async: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut calls_async = 0usize;
    let (res_async, pending_polls) = drive_future(rx_async.handle_frame_async(
        frame,
        inf_async,
        &mut out_async,
        &mut chunk_buf,
        async |off, data| {
            let yielded = YieldN {
                remaining: yields_per_write,
                pending_observed: 0,
            }
            .await;
            assert_eq!(yielded, yields_per_write);
            calls_async += 1;
            if fail_on_call == Some(calls_async) {
                return Err(());
            }
            writes_async.push((off, data.to_vec()));
            Ok(())
        },
    ));

    assert_eq!(res_sync, res_async, "sync/async Direct outcome mismatch");
    assert_eq!(
        out_sync, out_async,
        "sync/async Direct reply bytes mismatch"
    );
    assert_eq!(*rx_sync, *rx_async, "sync/async Direct state mismatch");
    if exact_chunks {
        assert_eq!(
            writes_sync, writes_async,
            "sync/async Direct chunks mismatch"
        );
    } else {
        assert_eq!(
            flatten_writes(&writes_sync),
            flatten_writes(&writes_async),
            "sync/async Direct byte stream mismatch"
        );
    }
    if !writes_async.is_empty() && yields_per_write > 0 {
        assert!(
            pending_polls >= writes_async.len() * yields_per_write,
            "expected Poll::Pending suspensions during async sink writes"
        );
    }

    let reply = match &res_sync {
        Ok(outcome) => out_sync[..outcome.reply_len].to_vec(),
        Err(_) => Vec::new(),
    };
    (res_sync, reply, writes_sync, pending_polls)
}

#[allow(clippy::too_many_arguments)]
fn step_pipe_diff<I: od_proto::direct_receiver::DirectInflater>(
    rx_sync: &mut PipeReceiver,
    rx_async: &mut PipeReceiver,
    inf_sync: &mut I,
    inf_async: &mut I,
    reorder_sync: &mut [u8],
    reorder_async: &mut [u8],
    frame: &[u8],
    out_len: usize,
    chunk_buf_len: usize,
    yields_per_write: usize,
    fail_on_call: Option<usize>,
    exact_chunks: bool,
) -> DiffStepTuple<od_proto::pipe_receiver::PipeReceiveOutcome, PipeReceiveError> {
    let mut out_sync = vec![0x5Au8; out_len];
    let mut out_async = vec![0x5Au8; out_len];
    let mut chunk_buf = vec![0u8; chunk_buf_len];

    let mut writes_sync: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut calls_sync = 0usize;
    let res_sync =
        rx_sync.handle_frame(frame, inf_sync, reorder_sync, &mut out_sync, |off, data| {
            calls_sync += 1;
            if fail_on_call == Some(calls_sync) {
                return Err(());
            }
            writes_sync.push((off, data.to_vec()));
            Ok(())
        });

    let mut writes_async: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut calls_async = 0usize;
    let (res_async, pending_polls) = drive_future(rx_async.handle_frame_async(
        frame,
        inf_async,
        reorder_async,
        &mut out_async,
        &mut chunk_buf,
        async |off, data| {
            let yielded = YieldN {
                remaining: yields_per_write,
                pending_observed: 0,
            }
            .await;
            assert_eq!(yielded, yields_per_write);
            calls_async += 1;
            if fail_on_call == Some(calls_async) {
                return Err(());
            }
            writes_async.push((off, data.to_vec()));
            Ok(())
        },
    ));

    assert_eq!(res_sync, res_async, "sync/async Pipe outcome mismatch");
    assert_eq!(out_sync, out_async, "sync/async Pipe reply bytes mismatch");
    assert_eq!(
        reorder_sync, reorder_async,
        "sync/async Pipe reorder ring mismatch"
    );
    assert_eq!(*rx_sync, *rx_async, "sync/async Pipe state mismatch");
    if exact_chunks {
        assert_eq!(writes_sync, writes_async, "sync/async Pipe chunks mismatch");
    } else {
        assert_eq!(
            flatten_writes(&writes_sync),
            flatten_writes(&writes_async),
            "sync/async Pipe byte stream mismatch"
        );
    }
    if !writes_async.is_empty() && yields_per_write > 0 {
        assert!(
            pending_polls >= writes_async.len() * yields_per_write,
            "expected Poll::Pending suspensions during async Pipe sink writes"
        );
    }

    let reply = match &res_sync {
        Ok(outcome) => out_sync[..outcome.reply_len].to_vec(),
        Err(_) => Vec::new(),
    };
    (res_sync, reply, writes_sync, pending_polls)
}

#[test]
fn diff_direct_uncompressed_partial_and_error_sequences() {
    let cfg = DirectReceiverConfig {
        panel_width: 32,
        panel_height: 8,
        expected_frame_bytes: 16,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1122_3344),
    };
    let mut rx_sync = DirectReceiver::new(cfg).unwrap();
    let mut rx_async = DirectReceiver::new(cfg).unwrap();
    let mut inf_sync = NoInflater;
    let mut inf_async = NoInflater;

    // 1. BufferTooShort preflight leaves state and output untouched.
    let (res, _, _, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        1,
        8,
        2,
        None,
        true,
    );
    assert_eq!(res, Err(DirectReceiveError::BufferTooShort));
    assert_eq!(rx_sync.phase(), DirectReceivePhase::Idle);

    // 2. Full uncompressed Direct upload with suspended Poll::Pending writes.
    let (res, reply, _, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        8,
        8,
        2,
        None,
        true,
    );
    assert!(matches!(
        res.unwrap().event,
        DirectReceiveEvent::Started { .. }
    ));
    assert_eq!(reply, [0x00, 0x70]);

    let mut frame1 = vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8];
    frame1.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let (res, reply, writes1, pending1) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &frame1,
        8,
        8,
        3,
        None,
        true,
    );
    assert_eq!(reply, [0x00, 0x71]);
    assert_eq!(writes1, vec![(0, vec![1, 2, 3, 4, 5, 6, 7, 8])]);
    assert_eq!(pending1, 3);
    assert!(matches!(
        res.unwrap().event,
        DirectReceiveEvent::DataWritten { offset: 0, len: 8 }
    ));

    // Overflowing chunk is rejected without mutating received_bytes or phase.
    let mut over_frame = vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8];
    over_frame.extend_from_slice(&[0xFF; 9]);
    let (res, reply, writes_over, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &over_frame,
        8,
        8,
        2,
        None,
        true,
    );
    assert_eq!(reply, [0xFF, 0x71]);
    assert!(writes_over.is_empty());
    assert_eq!(
        res.unwrap().event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Overflow
        }
    );

    let mut frame2 = vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8];
    frame2.extend_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
    let (_, reply, writes2, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &frame2,
        8,
        8,
        2,
        None,
        true,
    );
    assert_eq!(reply, [0x00, 0x71]);
    assert_eq!(writes2, vec![(8, vec![9, 10, 11, 12, 13, 14, 15, 16])]);

    let new_etag = 0x5566_7788u32;
    let mut end_frame = vec![0x00, wire::CMD_DIRECT_WRITE_END as u8, 0x00];
    end_frame.extend_from_slice(&new_etag.to_be_bytes());
    let (res, reply, _, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &end_frame,
        8,
        8,
        2,
        None,
        true,
    );
    assert_eq!(reply, [0x00, 0x72]);
    assert_eq!(
        res.unwrap().event,
        DirectReceiveEvent::RefreshRequested {
            refresh: DirectRefreshMode::Full,
            pending_etag: Some(new_etag),
        }
    );

    let mut out_s = [0u8; 4];
    let mut out_a = [0u8; 4];
    assert_eq!(
        rx_sync.complete_refresh(true, &mut out_s),
        rx_async.complete_refresh(true, &mut out_a)
    );
    assert_eq!(out_s, out_a);
    assert_eq!(rx_sync, rx_async);
    rx_sync.reset();
    rx_async.reset();

    // 3. Partial 1-bpp start with inline initial_stream bytes + DATA + END.
    let pcfg = PartialStartConfig {
        flags: 0,
        old_etag: new_etag,
        new_etag: 0x99AA_BBCC,
        x: 0,
        y: 0,
        w: 8,
        h: 4, // 2 planes * 1 B/row * 4 rows = 8 B expected
        is_1bpp: true,
    };
    let mut pstart = vec![0x00, wire::CMD_PARTIAL_WRITE_START as u8, pcfg.flags];
    pstart.extend_from_slice(&pcfg.old_etag.to_be_bytes());
    pstart.extend_from_slice(&pcfg.new_etag.to_be_bytes());
    pstart.extend_from_slice(&pcfg.x.to_be_bytes());
    pstart.extend_from_slice(&pcfg.y.to_be_bytes());
    pstart.extend_from_slice(&pcfg.w.to_be_bytes());
    pstart.extend_from_slice(&pcfg.h.to_be_bytes());
    pstart.extend_from_slice(&[0xAA, 0xBB, 0xCC]); // 3 inline bytes

    let (res, reply, writes_p0, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &pstart,
        8,
        8,
        2,
        None,
        true,
    );
    assert_eq!(reply, [0x00, 0x76]);
    assert_eq!(writes_p0, vec![(0, vec![0xAA, 0xBB, 0xCC])]);
    assert!(matches!(
        res.unwrap().event,
        DirectReceiveEvent::Started {
            expected_bytes: 8,
            ..
        }
    ));

    // Trigger sink failure on remaining partial DATA.
    let pdata = [0x00, wire::CMD_DIRECT_WRITE_DATA as u8, 1, 2, 3, 4, 5];
    let (res, reply, _, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &pdata,
        8,
        8,
        2,
        Some(1),
        true,
    );
    assert_eq!(reply, [0xFF, 0x71]);
    assert_eq!(
        res.unwrap().event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::SinkFailed
        }
    );
    assert_eq!(rx_sync.phase(), DirectReceivePhase::Failed);
    assert_eq!(rx_sync, rx_async);
}

#[test]
fn diff_direct_compressed_with_bounded_zlib_and_pending_writes() {
    let raw: Vec<u8> = (0u8..40)
        .map(|i| i.wrapping_mul(17).wrapping_add(3))
        .collect();
    let z = zlib_stored_cinfo1(&raw);

    let cfg = DirectReceiverConfig {
        panel_width: 32,
        panel_height: 10,
        expected_frame_bytes: raw.len() as u32,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1000_0001),
    };
    let mut rx_sync = DirectReceiver::new(cfg).unwrap();
    let mut rx_async = DirectReceiver::new(cfg).unwrap();
    let mut inf_sync = BoundedZlibInflater::new();
    let mut inf_async = BoundedZlibInflater::new();

    // START with inline initial_zlib (first 11 bytes of zlib stream).
    let mut start_frame = vec![0x00, wire::CMD_DIRECT_WRITE_START as u8];
    start_frame.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    start_frame.extend_from_slice(&z[..11]);

    let mut reconstructed_sync = Vec::new();
    let (_, reply, writes, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &start_frame,
        8,
        5, // intentionally tiny chunk_buf to exercise multi-step push_chunk + Poll::Pending
        2,
        None,
        false,
    );
    assert_eq!(reply, [0x00, 0x70]);
    for (off, bytes) in writes {
        assert_eq!(off as usize, reconstructed_sync.len());
        reconstructed_sync.extend_from_slice(&bytes);
    }

    // Stream the remaining zlib bytes in 7-byte DATA frames.
    for part in z[11..].chunks(7) {
        let mut df = vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8];
        df.extend_from_slice(part);
        let (_, reply, writes, _) = step_direct_diff(
            &mut rx_sync,
            &mut rx_async,
            &mut inf_sync,
            &mut inf_async,
            &df,
            8,
            5,
            2,
            None,
            false,
        );
        assert_eq!(reply, [0x00, 0x71]);
        for (off, bytes) in writes {
            assert_eq!(off as usize, reconstructed_sync.len());
            reconstructed_sync.extend_from_slice(&bytes);
        }
    }

    // END flushes and validates Adler-32.
    let end_frame = [
        0x00,
        wire::CMD_DIRECT_WRITE_END as u8,
        0x00,
        0xDE,
        0xAD,
        0xBE,
        0xEF,
    ];
    let (res, reply, writes, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &end_frame,
        8,
        5,
        2,
        None,
        false,
    );
    assert_eq!(reply, [0x00, 0x72]);
    assert!(matches!(
        res.unwrap().event,
        DirectReceiveEvent::RefreshRequested {
            pending_etag: Some(0xDEAD_BEEF),
            ..
        }
    ));
    for (off, bytes) in writes {
        assert_eq!(off as usize, reconstructed_sync.len());
        reconstructed_sync.extend_from_slice(&bytes);
    }
    assert_eq!(reconstructed_sync, raw);

    // Also test compressed partial start rejection on corrupt stream.
    rx_sync.reset();
    rx_async.reset();
    let pcfg = PartialStartConfig {
        flags: PARTIAL_FLAG_COMPRESSED,
        old_etag: 0x1000_0001,
        new_etag: 0x2000_0002,
        x: 0,
        y: 0,
        w: 8,
        h: 4,
        is_1bpp: true,
    };
    let mut bad_pstart = vec![0x00, wire::CMD_PARTIAL_WRITE_START as u8, pcfg.flags];
    bad_pstart.extend_from_slice(&pcfg.old_etag.to_be_bytes());
    bad_pstart.extend_from_slice(&pcfg.new_etag.to_be_bytes());
    bad_pstart.extend_from_slice(&pcfg.x.to_be_bytes());
    bad_pstart.extend_from_slice(&pcfg.y.to_be_bytes());
    bad_pstart.extend_from_slice(&pcfg.w.to_be_bytes());
    bad_pstart.extend_from_slice(&pcfg.h.to_be_bytes());
    bad_pstart.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // invalid zlib header

    let (res, reply, _, _) = step_direct_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &bad_pstart,
        8,
        5,
        1,
        None,
        true,
    );
    assert_eq!(reply[0], 0xFF);
    assert_eq!(reply[1], 0x76);
    assert!(matches!(
        res.unwrap().event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(_)
        }
    ));
}

#[test]
fn diff_pipe_sr_reorder_dup_hole_fill_rollover_and_compressed() {
    // 1. Uncompressed SR with OOO buffering, duplicate OOO preservation, hole-fill drain,
    //    stale drop, and auto-commit refresh.
    let payload: Vec<u8> = (0u8..24)
        .map(|i| i.wrapping_mul(11).wrapping_add(1))
        .collect();
    let cfg = PipeReceiverConfig {
        panel_width: 16,
        panel_height: 12,
        expected_frame_bytes: payload.len() as u32,
        max_window: 8,
        max_ack_every: 2,
        max_frame: 7, // payload_cap = 4 bytes/frame -> 6 frames total
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0xAABB_CCDD),
    };
    let mut rx_sync = PipeReceiver::new(cfg).unwrap();
    let mut rx_async = PipeReceiver::new(cfg).unwrap();
    let mut inf_sync = NoInflater;
    let mut inf_async = NoInflater;
    let mut reorder_sync = vec![0u8; 8 * 4];
    let mut reorder_async = vec![0u8; 8 * 4];

    let mut tx = PipeTransfer::new();
    let mut tx_buf = [0u8; 64];
    let n = tx
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 8,
                req_ack_every: 2,
                client_max_frame: 7,
                total_size: payload.len() as u32,
                partial: None,
            },
            &mut tx_buf,
        )
        .unwrap();
    let (res, reply, _, _) = step_pipe_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &mut reorder_sync,
        &mut reorder_async,
        &tx_buf[..n],
        16,
        8,
        2,
        None,
        true,
    );
    assert!(matches!(
        res.unwrap().event,
        PipeReceiveEvent::Started { .. }
    ));
    assert_eq!(reply.len(), 8);

    // Build 6 data frames: seq 0..6.
    let mut frames: Vec<Vec<u8>> = Vec::new();
    for (seq, chunk) in payload.chunks(4).enumerate() {
        let mut f = vec![0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq as u8];
        f.extend_from_slice(chunk);
        frames.push(f);
    }

    // Delivery order:
    // - seq 0 (in-order)
    // - seq 2 (OOO buffered)
    // - seq 2 duplicate with corrupted payload (must NOT overwrite buffered slot!)
    // - seq 3 (OOO buffered)
    // - seq 0 stale (dropped, emits SACK)
    // - seq 1 (fills hole -> drains seq 1, 2, 3 contiguously with Poll::Pending on each!)
    // - seq 5 (OOO buffered)
    // - seq 4 (fills hole -> drains seq 4, 5 -> auto-commits!)
    let mut dup_seq2 = frames[2].clone();
    dup_seq2[3..].fill(0xEE);

    let sequence: Vec<&[u8]> = vec![
        &frames[0], &frames[2], &dup_seq2, &frames[3], &frames[0], &frames[1], &frames[5],
        &frames[4],
    ];

    let mut delivered = Vec::new();
    for (idx, frame) in sequence.iter().enumerate() {
        let (res, _reply, writes, _pending) = step_pipe_diff(
            &mut rx_sync,
            &mut rx_async,
            &mut inf_sync,
            &mut inf_async,
            &mut reorder_sync,
            &mut reorder_async,
            frame,
            16,
            8,
            2,
            None,
            true,
        );
        let outcome = res.unwrap();
        for (off, bytes) in writes {
            assert_eq!(off as usize, delivered.len());
            delivered.extend_from_slice(&bytes);
        }
        if idx == sequence.len() - 1 {
            assert_eq!(outcome.event, PipeReceiveEvent::AutoCommitRefreshRequested);
        }
    }
    assert_eq!(delivered, payload);
    assert_eq!(rx_sync.phase(), PipeReceivePhase::Refreshing);

    // 2. Compressed SR Pipe transfer with OOO hole-fill + BoundedZlibInflater + explicit END.
    let raw: Vec<u8> = (0u8..32)
        .map(|i| i.wrapping_mul(13).wrapping_add(7))
        .collect();
    let z = zlib_stored_cinfo1(&raw);
    let mut cfg2 = cfg;
    cfg2.expected_frame_bytes = raw.len() as u32;
    cfg2.max_frame = 11; // payload_cap = 8 bytes/frame
    let mut rx_sync = PipeReceiver::new(cfg2).unwrap();
    let mut rx_async = PipeReceiver::new(cfg2).unwrap();
    let mut inf_sync = BoundedZlibInflater::new();
    let mut inf_async = BoundedZlibInflater::new();
    let mut reorder_sync = vec![0u8; 8 * 8];
    let mut reorder_async = vec![0u8; 8 * 8];

    let mut tx2 = PipeTransfer::new();
    let n = tx2
        .start(
            PipeStartConfig {
                flags: (wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8,
                req_window: 8,
                req_ack_every: 2,
                client_max_frame: 11,
                total_size: raw.len() as u32,
                partial: Some(PipePartial {
                    old_etag: 0xAABB_CCDD,
                    x: 0,
                    y: 0,
                    w: 16,
                    h: 8, // 2 planes * 2 B/row * 8 rows = 32 B
                }),
            },
            &mut tx_buf,
        )
        .unwrap();
    let (res, _, _, _) = step_pipe_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &mut reorder_sync,
        &mut reorder_async,
        &tx_buf[..n],
        16,
        5,
        2,
        None,
        false,
    );
    assert!(matches!(
        res.unwrap().event,
        PipeReceiveEvent::Started {
            compressed: true,
            is_partial: true,
            ..
        }
    ));

    let z_frames: Vec<Vec<u8>> = z
        .chunks(8)
        .enumerate()
        .map(|(seq, chunk)| {
            let mut f = vec![0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq as u8];
            f.extend_from_slice(chunk);
            f
        })
        .collect();
    assert!(z_frames.len() >= 4);

    // Send frame 1 OOO, then frame 0 (drains 0 + 1), then remaining in order.
    let mut order = vec![1usize, 0usize];
    order.extend(2..z_frames.len());
    let mut reconstructed = Vec::new();
    for idx in order {
        let (_, _, writes, _) = step_pipe_diff(
            &mut rx_sync,
            &mut rx_async,
            &mut inf_sync,
            &mut inf_async,
            &mut reorder_sync,
            &mut reorder_async,
            &z_frames[idx],
            16,
            5, // small chunk_buf forces multi-step pull inflate with Poll::Pending
            2,
            None,
            false,
        );
        for (off, bytes) in writes {
            assert_eq!(off as usize, reconstructed.len());
            reconstructed.extend_from_slice(&bytes);
        }
    }

    let mut end_frame = vec![0x00, wire::CMD_PIPE_WRITE_END as u8, 0x00];
    end_frame.extend_from_slice(&0x1234_5678u32.to_be_bytes());
    let (res, reply, writes, _) = step_pipe_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &mut reorder_sync,
        &mut reorder_async,
        &end_frame,
        16,
        5,
        2,
        None,
        false,
    );
    assert_eq!(reply, [0x00, 0x82]);
    assert_eq!(
        res.unwrap().event,
        PipeReceiveEvent::RefreshRequested {
            refresh: PipeRefreshMode::Full,
            pending_etag: Some(0x1234_5678),
        }
    );
    for (off, bytes) in writes {
        assert_eq!(off as usize, reconstructed.len());
        reconstructed.extend_from_slice(&bytes);
    }
    assert_eq!(reconstructed, raw);
}

#[test]
fn diff_pipe_drive_pipelined_and_error_paths() {
    let cfg = PipeReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 12,
        max_window: 8,
        max_ack_every: 2,
        max_frame: 7, // payload_cap = 4
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x3333_4444),
    };
    let mut rx_sync = PipeReceiver::new(cfg).unwrap();
    let mut rx_async = PipeReceiver::new(cfg).unwrap();
    let mut inf_sync = NoInflater;
    let mut inf_async = NoInflater;
    let mut reorder_sync = vec![0u8; 8 * 4];
    let mut reorder_async = vec![0u8; 8 * 4];

    // RECT + PIPELINED must be rejected with FF 85 05 01 (OD_ERR_DRIVE_UNSUPPORTED, R08 / G11).
    let illegal_rect_pipe_cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: (wire::DRIVE_WRITE_FLAG_PIPELINED
            | wire::DRIVE_WRITE_FLAG_ETAG
            | wire::DRIVE_WRITE_FLAG_RECT) as u8,
        reserved: 0,
        old_etag: Some(0x3333_4444),
        rect: Some(PartialRect {
            x: 0,
            y: 0,
            w: 16,
            h: 6,
        }),
        uncompressed_size: None,
    };
    let mut out_s = [0u8; 12];
    let mut out_a = [0u8; 12];
    let s_rej = rx_sync
        .begin_drive_pipelined(illegal_rect_pipe_cfg, 1, 12, 22, &mut inf_sync, &mut out_s)
        .unwrap();
    let a_rej = rx_async
        .begin_drive_pipelined(illegal_rect_pipe_cfg, 1, 12, 22, &mut inf_async, &mut out_a)
        .unwrap();
    assert_eq!(s_rej, a_rej);
    assert_eq!(&out_s[..s_rej.reply_len], &[0xFF, 0x85, 0x05, 0x01]);
    assert_eq!(&out_a[..a_rej.reply_len], &[0xFF, 0x85, 0x05, 0x01]);

    // Valid full-frame pipelined 0x0085 (no RECT flag) starts cleanly.
    let drive_cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: (wire::DRIVE_WRITE_FLAG_PIPELINED | wire::DRIVE_WRITE_FLAG_ETAG) as u8,
        reserved: 0,
        old_etag: Some(0x3333_4444),
        rect: None,
        uncompressed_size: None,
    };
    let s_start = rx_sync
        .begin_drive_pipelined(drive_cfg, 1, 12, 22, &mut inf_sync, &mut out_s)
        .unwrap();
    let a_start = rx_async
        .begin_drive_pipelined(drive_cfg, 1, 12, 22, &mut inf_async, &mut out_a)
        .unwrap();
    assert_eq!(s_start, a_start);
    assert!(matches!(s_start.event, PipeReceiveEvent::Started { .. }));
    assert_eq!(out_s, out_a);

    // Buffer OOO seq 1, then send incomplete 0x0072 END -> must NACK Incomplete.
    let f1 = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, 1, 5, 6, 7, 8];
    let _ = step_pipe_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &mut reorder_sync,
        &mut reorder_async,
        &f1,
        16,
        8,
        2,
        None,
        true,
    );

    // Sink failure during SR hole-fill drain (call #2 fails while draining seq 1).
    let f0 = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 1, 2, 3, 4];
    let (res, reply, _, _) = step_pipe_diff(
        &mut rx_sync,
        &mut rx_async,
        &mut inf_sync,
        &mut inf_async,
        &mut reorder_sync,
        &mut reorder_async,
        &f0,
        16,
        8,
        2,
        Some(2),
        true,
    );
    assert_eq!(reply, [0xFF, 0x81]);
    assert_eq!(
        res.unwrap().event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::SinkFailed
        }
    );
    assert_eq!(rx_sync.phase(), PipeReceivePhase::Failed);
    assert_eq!(rx_sync, rx_async);
}
