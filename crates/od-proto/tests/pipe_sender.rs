//! Core unit & integration tests for the clockless `PipeSender` (`OD-113`).

use od_proto::direct::{DirectRefreshMode, DriveStartConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeError, PipeEvent, PipeRefreshMode, PipeStartConfig, PIPE_START_FRAME_LEN,
};
use od_proto::pipe_sender::{
    plan_pipe_packets, AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError,
    PipeStartWireKind, PipeWaitReason, PullChunk, SequentialByteSource, SequentialReplayBuffer,
    SlicePayloadSource, PIPE_DATA_HEADER_WIRE_LEN, PIPE_END_ETAG_WIRE_LEN, PIPE_END_WIRE_LEN,
};
use od_proto::sack::FrameIndex;

fn start_ack(max_window: u8, max_ack_every: u8, max_frame: u16, flags: u8) -> [u8; 8] {
    let f = max_frame.to_le_bytes();
    [0, 0x80, 1, max_window, max_ack_every, f[0], f[1], flags]
}

fn sack_reply(highest_seen: u8, ack_mask: u32) -> [u8; 7] {
    let m = ack_mask.to_le_bytes();
    [0, 0x81, highest_seen, m[0], m[1], m[2], m[3]]
}

#[test]
fn od113_packet_plan_matches_actual_transmitted_packets_and_wire_bytes() {
    let encoded = [0x5Au8; 25];
    let max_frame: u16 = 13; // payload_cap = 10 -> chunks of 10, 10, 5 (3 packets)
    let plan = plan_pipe_packets(
        encoded.len(),
        max_frame,
        PipeStartWireKind::Pipe { partial: false },
        true,
        true,
    )
    .expect("valid packet plan");
    assert_eq!(plan.payload_cap, 10);
    assert_eq!(plan.data_packets, 3);
    assert_eq!(plan.start_wire_bytes, PIPE_START_FRAME_LEN);
    assert_eq!(plan.data_wire_bytes, 3 * 3 + 25);
    assert_eq!(plan.end_wire_bytes, PIPE_END_ETAG_WIRE_LEN);
    assert_eq!(plan.total_wire_bytes, 12 + 34 + 7);

    // Execute the exact transfer through PipeSender and sum every reserved wire byte.
    let cfg = PipeStartConfig {
        flags: wire::PIPE_FLAG_COMPRESSED as u8,
        req_window: 4,
        req_ack_every: 2,
        client_max_frame: max_frame,
        total_size: 100, // decompressed size differs from encoded.len() (25)
        partial: None,
    };
    let mut sender = PipeSender::new_pipe(cfg, PipeRefreshMode::Fast, Some(0xCAFE_BABE), 4);
    let mut src = SlicePayloadSource::new(&encoded);
    let mut out = [0u8; 64];

    // 1. START frame
    let p_start = sender.poll_tx(&mut src, &mut out).expect("poll start");
    let PipeSendStep::TransmitStart {
        tx_id: start_tx,
        len: start_len,
    } = p_start.step
    else {
        panic!("expected TransmitStart, got {p_start:?}");
    };
    assert_eq!(start_len, plan.start_wire_bytes);
    assert!(sender.is_control_write_in_flight());

    // While START control write is in flight, poll_tx must wait before streaming DATA.
    assert_eq!(
        sender.poll_tx(&mut src, &mut out).expect("gated").step,
        PipeSendStep::Wait(PipeWaitReason::AwaitingControlWrite)
    );
    assert!(sender.on_tx_completed(start_tx).matched);
    assert!(!sender.is_control_write_in_flight());

    let (ev, timer) = sender
        .on_frame(&start_ack(4, 2, max_frame, 1), &mut src)
        .expect("start ack");
    assert!(matches!(ev, PipeEvent::Negotiated(_)));
    assert_eq!(timer, AckTimerEffect::Cancel);

    // 2. DATA frames
    let mut data_packets = 0u32;
    let mut data_wire = 0u64;
    let mut txs = Vec::new();
    loop {
        let p = sender.poll_tx(&mut src, &mut out).expect("poll data");
        match p.step {
            PipeSendStep::TransmitData {
                tx_id,
                len,
                is_retry: false,
                ..
            } => {
                data_packets += 1;
                data_wire += len as u64;
                txs.push(tx_id);
            }
            PipeSendStep::Wait(PipeWaitReason::AwaitingAcks) => break,
            other => panic!("unexpected step: {other:?}"),
        }
    }
    assert_eq!(data_packets, plan.data_packets);
    assert_eq!(data_wire, plan.data_wire_bytes);

    // Ack all 3 frames (0, 1, 2) before local writes drain -> must wait for local drain!
    let _ = sender
        .on_frame(&sack_reply(2, 0b11), &mut src)
        .expect("ack all");
    assert_eq!(
        sender.poll_tx(&mut src, &mut out).expect("drain").step,
        PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain)
    );

    for tx in txs {
        assert!(sender.on_tx_completed(tx).matched);
        assert!(!sender.on_tx_completed(tx).matched);
    }

    // 3. Explicit END frame
    let p_end = sender.poll_tx(&mut src, &mut out).expect("poll end");
    let PipeSendStep::TransmitEnd {
        tx_id: end_tx,
        len: end_len,
    } = p_end.step
    else {
        panic!("expected TransmitEnd, got {p_end:?}");
    };
    assert_eq!(end_len, plan.end_wire_bytes);
    assert_eq!(p_end.timer, AckTimerEffect::Cancel);
    assert!(sender.on_tx_completed(end_tx).matched);
    assert!(!sender.on_tx_completed(end_tx).matched);

    // Invalid packet plan rejections (max_frame <= 3 or > PIPE_MAX_FRAME_IP, or start > max_frame).
    assert_eq!(
        plan_pipe_packets(
            10,
            3,
            PipeStartWireKind::Pipe { partial: false },
            true,
            false
        ),
        Err(PipeError::InvalidConfig)
    );
    assert_eq!(
        plan_pipe_packets(
            10,
            10,
            PipeStartWireKind::Pipe { partial: false },
            true,
            false
        ),
        Err(PipeError::BufferTooShort)
    );
}

struct NonSeekableChunks<'a> {
    chunks: &'a [Option<&'a [u8]>],
    pos: usize,
    fail_at: Option<usize>,
}

impl SequentialByteSource for NonSeekableChunks<'_> {
    type Error = &'static str;

    fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, Self::Error> {
        if self.fail_at == Some(self.pos) {
            self.fail_at = None;
            // Intentionally dirty `out[0]` before failing to verify the documented contract:
            // on Source(err), `out` may be partially written while sender state stays unchanged!
            if !out.is_empty() {
                out[0] = 0xEE;
            }
            return Err("transient flash read failure");
        }
        if self.pos >= self.chunks.len() {
            return Ok(PullChunk::Eof);
        }
        let item = self.chunks[self.pos];
        self.pos += 1;
        match item {
            None => Ok(PullChunk::Pending),
            Some(bytes) => {
                let n = bytes.len();
                out[..n].copy_from_slice(bytes);
                let is_last = self.pos == self.chunks.len();
                Ok(PullChunk::Chunk {
                    len: n,
                    final_chunk: is_last,
                })
            }
        }
    }
}

#[test]
fn od113_non_seekable_sequential_replay_clamps_window_pins_pending_writes_and_recovers_source_err()
{
    // 2-slot replay ring, even though caller requested req_window = 16!
    let stream = NonSeekableChunks {
        chunks: &[Some(b"aa"), None, Some(b"bb"), Some(b"cc")],
        pos: 0,
        fail_at: Some(2),
    };
    let mut src = SequentialReplayBuffer::<_, 2, 16>::new(stream);
    let cfg = PipeStartConfig {
        flags: wire::PIPE_FLAG_COMPRESSED as u8,
        req_window: 16,
        req_ack_every: 4,
        client_max_frame: 19, // payload_cap = 16
        total_size: 6,
        partial: None,
    };
    let mut sender = PipeSender::new_pipe(cfg, PipeRefreshMode::Full, None, 8);
    let mut out = [0u8; 32];

    // START frame must clamp req_window (byte index 3 of CMD_PIPE_WRITE_START) to 2!
    let PipeSendStep::TransmitStart { tx_id: stx, .. } =
        sender.poll_tx(&mut src, &mut out).expect("start").step
    else {
        panic!("expected start");
    };
    // CMD_PIPE_WRITE_START layout: [0x00, 0x80, version=1, flags, req_window, req_ack_every, ...]
    assert_eq!(
        out[4], 2,
        "req_window must be clamped to replay_capacity_frames (2)"
    );
    assert_eq!(
        out[5], 2,
        "req_ack_every must be clamped to clamped req_window (2)"
    );
    assert!(sender.on_tx_completed(stx).matched);
    let _ = sender
        .on_frame(&start_ack(16, 4, 19, 1), &mut src)
        .expect("negotiated");
    assert_eq!(sender.negotiated().unwrap().effective_window, 2);

    // Pull frame 0 ("aa").
    let PipeSendStep::TransmitData {
        tx_id: tx0,
        frame: f0,
        ..
    } = sender.poll_tx(&mut src, &mut out).expect("f0").step
    else {
        panic!("expected f0");
    };
    assert_eq!(f0.logical(), 0);

    // Next item is None -> Pending backpressure!
    assert_eq!(
        sender.poll_tx(&mut src, &mut out).expect("pending").step,
        PipeSendStep::Wait(PipeWaitReason::AwaitingInput)
    );

    // Next item hits fail_at == 2 -> Source(err) leaves window at 1 frame and next index at 1!
    assert_eq!(
        sender.poll_tx(&mut src, &mut out),
        Err(PipeSenderError::Source("transient flash read failure"))
    );
    assert_eq!(sender.transfer().in_flight_frames(), 1);

    // Retry poll succeeds and emits frame 1 ("bb").
    let PipeSendStep::TransmitData {
        tx_id: tx1,
        frame: f1,
        ..
    } = sender.poll_tx(&mut src, &mut out).expect("f1").step
    else {
        panic!("expected f1");
    };
    assert_eq!(f1.logical(), 1);
    assert_eq!(src.occupied_slots(), 2);

    // Window (and 2-slot replay ring) is now full -> WindowFull!
    assert_eq!(
        sender
            .poll_tx(&mut src, &mut out)
            .expect("window full")
            .step,
        PipeSendStep::Wait(PipeWaitReason::WindowFull)
    );

    // Receiver ACKs frames 0 and 1 (window_base -> 2), WHILE tx0 is STILL pending locally!
    // Replay slot 0 MUST stay pinned until tx0 completes!
    assert!(sender.on_tx_completed_with_source(tx1, &mut src).matched);
    let _ = sender
        .on_frame(&sack_reply(1, 0b1), &mut src)
        .expect("ack 0 & 1");
    assert_eq!(
        sender.safe_release_bound(),
        Some(f0),
        "pending local write tx0 must pin safe_release_bound at frame 0"
    );
    assert_eq!(src.occupied_slots(), 2, "slot 0 & 1 still pinned by tx0");

    // Once tx0 completes, both slots 0 and 1 (< window_base 2) release immediately!
    let done0 = sender.on_tx_completed_with_source(tx0, &mut src);
    assert!(done0.matched);
    assert_eq!(done0.release_below.map(FrameIndex::logical), Some(2));
    assert_eq!(src.occupied_slots(), 0);

    // Now frame 2 ("cc", final_chunk = true) pulls cleanly into the reclaimed ring!
    let PipeSendStep::TransmitData {
        tx_id: tx2,
        frame: f2,
        ..
    } = sender.poll_tx(&mut src, &mut out).expect("f2").step
    else {
        panic!("expected f2");
    };
    assert_eq!(f2.logical(), 2);
    assert!(sender.on_tx_completed_with_source(tx2, &mut src).matched);
}

#[test]
fn od113_uncompressed_drive_pipelined_0x0085_clamps_to_small_replay_and_emits_explicit_0x0072_end()
{
    // 0x0085 has no wire req_window field (fixed wire window 16), so a 2-slot replay ring
    // relies on PipeSender clamping active in-flight frames to 2 AND emitting 0x0072 END
    // (never misclassifying uncompressed 0x0085 as 0x0080 auto-commit!).
    let drive_cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let raw = [0xA5u8; 30];
    let mut src = SlicePayloadSource::with_replay_capacity(&raw, 2);
    let mut sender =
        PipeSender::new_drive_pipelined(drive_cfg, 30, 13, PipeRefreshMode::Full, None, 8);
    let mut out = [0u8; 32];

    // 1. 0x0085 START
    let PipeSendStep::TransmitStart {
        tx_id: stx,
        len: slen,
    } = sender
        .poll_tx(&mut src, &mut out)
        .expect("0x0085 start")
        .step
    else {
        panic!("expected 0x0085 start");
    };
    assert_eq!(&out[..2], &[0x00, wire::CMD_DRIVE_WRITE_START as u8]);
    assert!(slen >= 7);
    assert!(sender.on_tx_completed(stx).matched);

    // 0x0085 START ACK: [0x00, 0x85, mode=2, status=1, temp=0x7f]
    let _ = sender
        .on_frame(
            &[0x00, wire::CMD_DRIVE_WRITE_START as u8, 2, 1, 0x7f],
            &mut src,
        )
        .expect("0x0085 start ack");

    // 2. Even though negotiated effective_window is 16, replay_capacity=2 stops after 2 frames!
    let PipeSendStep::TransmitData { tx_id: tx0, .. } =
        sender.poll_tx(&mut src, &mut out).expect("f0").step
    else {
        panic!("f0");
    };
    let PipeSendStep::TransmitData { tx_id: tx1, .. } =
        sender.poll_tx(&mut src, &mut out).expect("f1").step
    else {
        panic!("f1");
    };
    assert_eq!(
        sender
            .poll_tx(&mut src, &mut out)
            .expect("capped at 2")
            .step,
        PipeSendStep::Wait(PipeWaitReason::WindowFull)
    );
    assert!(sender.on_tx_completed(tx0).matched);
    assert!(sender.on_tx_completed(tx1).matched);
    let _ = sender
        .on_frame(&sack_reply(1, 0b1), &mut src)
        .expect("ack 0,1");

    // Frame 2 (final 10 bytes of 30)
    let PipeSendStep::TransmitData { tx_id: tx2, .. } =
        sender.poll_tx(&mut src, &mut out).expect("f2").step
    else {
        panic!("f2");
    };
    assert!(sender.on_tx_completed(tx2).matched);
    let _ = sender.on_frame(&sack_reply(2, 0), &mut src).expect("ack 2");

    // 3. Must emit explicit 0x0072 CMD_DIRECT_WRITE_END (NOT hang waiting for auto-commit!).
    let PipeSendStep::TransmitEnd { len: elen, .. } =
        sender.poll_tx(&mut src, &mut out).expect("0x0072 end").step
    else {
        panic!("expected explicit 0x0072 TransmitEnd");
    };
    assert_eq!(elen, PIPE_END_WIRE_LEN);
    assert_eq!(&out[..3], &[0x00, wire::CMD_DIRECT_WRITE_END as u8, 0x00]);
}

#[test]
fn od113_exact_and_one_byte_short_buffers_compressed_larger_than_raw_and_abort() {
    // Compressed stream (12 bytes) larger than decompressed total_size (4 bytes)!
    let compressed = *b"0123456789AB";
    let cfg = PipeStartConfig {
        flags: wire::PIPE_FLAG_COMPRESSED as u8,
        req_window: 4,
        req_ack_every: 4,
        client_max_frame: 11, // payload_cap = 8 -> chunks of 8 and 4
        total_size: 4,
        partial: None,
    };
    let mut sender = PipeSender::new_pipe(cfg, PipeRefreshMode::Fast, None, 4);
    let mut src = SlicePayloadSource::new(&compressed);

    // 1-byte-short START buffer (11 < 12) fails without mutating state; exact 12 succeeds!
    let mut short_start = [0u8; PIPE_START_FRAME_LEN - 1];
    assert_eq!(
        sender.poll_tx(&mut src, &mut short_start),
        Err(PipeSenderError::OutputTooSmall)
    );
    let mut exact_start = [0u8; PIPE_START_FRAME_LEN];
    let PipeSendStep::TransmitStart { tx_id: stx, len } = sender
        .poll_tx(&mut src, &mut exact_start)
        .expect("exact start")
        .step
    else {
        panic!("expected start");
    };
    assert_eq!(len, PIPE_START_FRAME_LEN);
    assert!(sender.on_tx_completed(stx).matched);
    let _ = sender
        .on_frame(&start_ack(4, 4, 11, 1), &mut src)
        .expect("start ack");

    // 1-byte-short DATA buffer for chunk 0 (needs 3 + 8 = 11; give 10) fails cleanly!
    let mut short_data = [0u8; PIPE_DATA_HEADER_WIRE_LEN + 8 - 1];
    assert_eq!(
        sender.poll_tx(&mut src, &mut short_data),
        Err(PipeSenderError::OutputTooSmall)
    );
    assert_eq!(src.cursor(), 0);
    assert_eq!(sender.in_flight_writes(), 0);

    // Exact 11-byte buffer for chunk 0 succeeds!
    let mut exact_data0 = [0u8; PIPE_DATA_HEADER_WIRE_LEN + 8];
    let PipeSendStep::TransmitData { tx_id: tx0, .. } = sender
        .poll_tx(&mut src, &mut exact_data0)
        .expect("exact d0")
        .step
    else {
        panic!("d0");
    };

    // Exact 7-byte buffer (3 + 4) for final tail chunk 1 succeeds (1-byte-short 6 fails)!
    let mut short_tail = [0u8; PIPE_DATA_HEADER_WIRE_LEN + 4 - 1];
    assert_eq!(
        sender.poll_tx(&mut src, &mut short_tail),
        Err(PipeSenderError::OutputTooSmall)
    );
    let mut exact_tail = [0u8; PIPE_DATA_HEADER_WIRE_LEN + 4];
    let PipeSendStep::TransmitData { tx_id: tx1, .. } = sender
        .poll_tx(&mut src, &mut exact_tail)
        .expect("exact d1")
        .step
    else {
        panic!("d1");
    };
    assert!(sender.on_tx_completed(tx0).matched);
    assert_eq!(
        sender.on_tx_completed(tx1).timer,
        AckTimerEffect::ClampTailProbe
    );

    // Transport failure aborts sender; stale timeout and stale write completion are inert.
    assert_eq!(sender.on_transport_failure(), AckTimerEffect::Cancel);
    assert!(sender.is_aborted());
    assert_eq!(
        sender.on_ack_timeout::<core::convert::Infallible>(true),
        Ok(AckTimerEffect::Cancel)
    );
    assert!(!sender.on_tx_completed(tx0).matched);
    assert_eq!(
        sender.poll_tx(&mut src, &mut exact_tail),
        Err(PipeSenderError::Aborted)
    );
}

#[test]
fn od113_memory_footprint_stays_within_embedded_budget() {
    struct ZstPull;
    impl SequentialByteSource for ZstPull {
        type Error = ();
        fn pull_bytes(&mut self, _out: &mut [u8]) -> Result<PullChunk, ()> {
            Ok(PullChunk::Eof)
        }
    }

    let sz_transfer = core::mem::size_of::<od_proto::pipe::PipeTransfer>();
    let sz_sender = core::mem::size_of::<PipeSender>();
    let sz_slice_state = core::mem::size_of::<od_proto::pipe_sender::SliceSourceState>();
    let sz_seq_replay_4x241 = core::mem::size_of::<SequentialReplayBuffer<ZstPull, 4, 241>>();
    println!(
        "PipeTransfer={sz_transfer}B PipeSender={sz_sender}B SliceSourceState={sz_slice_state}B SequentialReplayBuffer<4,241>={sz_seq_replay_4x241}B"
    );
    assert!(sz_transfer <= 320, "PipeTransfer={sz_transfer}B");
    assert!(sz_sender <= 800, "PipeSender={sz_sender}B");
    assert!(sz_slice_state <= 400, "SliceSourceState={sz_slice_state}B");
    assert!(
        sz_seq_replay_4x241 <= 1024,
        "SequentialReplayBuffer<4,241>={sz_seq_replay_4x241}B"
    );
}
