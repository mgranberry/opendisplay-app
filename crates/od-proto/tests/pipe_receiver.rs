use od_proto::direct_receiver::{DirectInflater, InflateError, NoInflater};
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack, PipeTransfer,
};
use od_proto::pipe_receiver::{
    PipeReceiveError, PipeReceiveEvent, PipeReceivePhase, PipeReceiveReject, PipeReceiver,
    PipeReceiverConfig,
};
use od_proto::sack::FrameIndex;

struct TestRleInflater {
    expected: u32,
    produced: u32,
    pending_count: Option<u8>,
    active: bool,
}

impl TestRleInflater {
    const fn new() -> Self {
        Self {
            expected: 0,
            produced: 0,
            pending_count: None,
            active: false,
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
        if !self.active || self.pending_count.is_some() || self.produced != self.expected {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum FaultScenario {
    FirstFrameLoss,
    MiddleHoleLoss,
    BurstLoss,
    FinalFrameLoss,
    OutOfOrderAndDuplicate,
    StaleAndRollover,
}

fn non_periodic_payload(len: usize) -> Vec<u8> {
    let mut state: u32 = 0x9E37_79B9;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        out.push((state >> 24) as u8);
    }
    out
}

fn run_adversarial_uncompressed_transfer(
    total_size: usize,
    max_window: u8,
    max_ack_every: u8,
    max_frame: u16,
    selective_repeat: bool,
    scenario: FaultScenario,
) {
    let input = non_periodic_payload(total_size);
    let mut tx = PipeTransfer::new();
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 296,
        panel_height: 128,
        expected_frame_bytes: total_size as u32,
        max_window,
        max_ack_every,
        max_frame,
        supports_selective_repeat: selective_repeat,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: Some(0xDEAD_BEEF),
    })
    .unwrap();

    let mut inflater = NoInflater;
    let mut reorder = vec![0u8; usize::from(max_window) * usize::from(max_frame)];
    let mut tx_buf = [0u8; 256];
    let mut rx_reply = [0u8; 32];
    let mut sink = Vec::new();

    let start_len = tx
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: max_window,
                req_ack_every: max_ack_every,
                client_max_frame: max_frame,
                total_size: total_size as u32,
                partial: None,
            },
            &mut tx_buf,
        )
        .unwrap();
    let start_out = rx
        .handle_frame(
            &tx_buf[..start_len],
            &mut inflater,
            &mut reorder,
            &mut rx_reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    let PipeEvent::Negotiated(neg) = tx.handle_frame(&rx_reply[..start_out.reply_len]).unwrap()
    else {
        panic!("expected Negotiated");
    };
    let cap = neg.effective_payload_cap;
    let total_frames = total_size.div_ceil(cap) as u32;

    let mut offset = 0usize;
    let mut dropped_count = 0usize;
    let mut dup_count = 0usize;
    let mut ooo_count = 0usize;
    let mut stale_count = 0usize;
    let mut held_ooo_frame: Option<Vec<u8>> = None;
    let mut stale_frame: Option<Vec<u8>> = None;

    let mut pending_retransmits: std::collections::VecDeque<FrameIndex> =
        std::collections::VecDeque::new();
    let deliver_retransmits =
        |tx: &mut PipeTransfer,
         rx: &mut PipeReceiver,
         inflater: &mut NoInflater,
         reorder: &mut [u8],
         tx_buf: &mut [u8],
         rx_reply: &mut [u8],
         sink: &mut Vec<u8>,
         queue: &mut std::collections::VecDeque<FrameIndex>| {
            while let Some(idx) = queue.pop_front() {
                if rx.phase() != PipeReceivePhase::Receiving {
                    break;
                }
                if tx.window_base().is_some_and(|b| idx < b) {
                    continue;
                }
                let payload_start = (idx.logical() as usize) * cap;
                let payload_end = (payload_start + cap).min(input.len());
                let n = tx
                    .retransmit_frame(idx, &input[payload_start..payload_end], tx_buf)
                    .unwrap();
                let out = rx
                    .handle_frame(&tx_buf[..n], inflater, reorder, rx_reply, |off, d| {
                        assert_eq!(off as usize, sink.len());
                        sink.extend_from_slice(d);
                        Ok::<(), ()>(())
                    })
                    .unwrap();
                if out.reply_len > 0 {
                    match tx.handle_frame(&rx_reply[..out.reply_len]).unwrap() {
                        PipeEvent::Acked(sack) => {
                            for r in sack.retransmit.iter() {
                                if !queue.contains(&r) {
                                    queue.push_back(r);
                                }
                            }
                        }
                        PipeEvent::EndAcked => break,
                        _ => {}
                    }
                }
            }
        };

    while rx.phase() == PipeReceivePhase::Receiving {
        while tx.can_send_new() && offset < input.len() {
            let end = (offset + cap).min(input.len());
            let (idx, n) = tx
                .next_data_frame(&input[offset..end], &mut tx_buf)
                .unwrap();
            let frame = tx_buf[..n].to_vec();
            offset = end;
            let l = idx.logical();

            if l == 0 && stale_frame.is_none() {
                stale_frame = Some(frame.clone());
            }

            let should_drop = match scenario {
                FaultScenario::FirstFrameLoss => l == 0,
                FaultScenario::MiddleHoleLoss => l == total_frames / 2,
                FaultScenario::BurstLoss => {
                    assert!(total_frames >= 32, "burst loss needs >= 32 frames");
                    l == 10 || l == 11 || l == 12
                }
                FaultScenario::FinalFrameLoss => l == total_frames - 1,
                FaultScenario::OutOfOrderAndDuplicate => {
                    if l == 1 && held_ooo_frame.is_none() {
                        held_ooo_frame = Some(frame.clone());
                        true
                    } else {
                        false
                    }
                }
                FaultScenario::StaleAndRollover => {
                    assert!(total_frames > 260, "rollover needs > 260 frames");
                    l == 0 || l == 255 || l == 256
                }
            };

            if should_drop {
                dropped_count += 1;
                continue;
            }

            let out = rx
                .handle_frame(
                    &frame,
                    &mut inflater,
                    &mut reorder,
                    &mut rx_reply,
                    |off, d| {
                        assert_eq!(off as usize, sink.len());
                        sink.extend_from_slice(d);
                        Ok::<(), ()>(())
                    },
                )
                .unwrap();
            if out.reply_len > 0 {
                if let PipeEvent::Acked(sack) = tx.handle_frame(&rx_reply[..out.reply_len]).unwrap()
                {
                    for r in sack.retransmit.iter() {
                        if !pending_retransmits.contains(&r) {
                            pending_retransmits.push_back(r);
                        }
                    }
                }
            }

            // Deliver held OOO frame after a subsequent frame to exercise true OOO arrival.
            if scenario == FaultScenario::OutOfOrderAndDuplicate
                && l >= 2
                && rx.phase() == PipeReceivePhase::Receiving
            {
                if let Some(ooo) = held_ooo_frame.take() {
                    ooo_count += 1;
                    let ooo_out = rx
                        .handle_frame(
                            &ooo,
                            &mut inflater,
                            &mut reorder,
                            &mut rx_reply,
                            |off, d| {
                                assert_eq!(off as usize, sink.len());
                                sink.extend_from_slice(d);
                                Ok::<(), ()>(())
                            },
                        )
                        .unwrap();
                    if ooo_out.reply_len > 0 && rx.phase() == PipeReceivePhase::Receiving {
                        if let PipeEvent::Acked(sack) =
                            tx.handle_frame(&rx_reply[..ooo_out.reply_len]).unwrap()
                        {
                            for r in sack.retransmit.iter() {
                                if !pending_retransmits.contains(&r) {
                                    pending_retransmits.push_back(r);
                                }
                            }
                        }
                    }
                }
            }

            // Duplicate arrival must never emit duplicate sink bytes.
            if matches!(
                scenario,
                FaultScenario::OutOfOrderAndDuplicate | FaultScenario::StaleAndRollover
            ) && dup_count < 3
                && rx.phase() == PipeReceivePhase::Receiving
            {
                dup_count += 1;
                let dup_out = rx
                    .handle_frame(
                        &frame,
                        &mut inflater,
                        &mut reorder,
                        &mut rx_reply,
                        |off, d| {
                            assert_eq!(off as usize, sink.len());
                            sink.extend_from_slice(d);
                            Ok::<(), ()>(())
                        },
                    )
                    .unwrap();
                if dup_out.reply_len > 0 && rx.phase() == PipeReceivePhase::Receiving {
                    if let PipeEvent::Acked(sack) =
                        tx.handle_frame(&rx_reply[..dup_out.reply_len]).unwrap()
                    {
                        for r in sack.retransmit.iter() {
                            if !pending_retransmits.contains(&r) {
                                pending_retransmits.push_back(r);
                            }
                        }
                    }
                }
            }

            // Stale frame injection after rollover (seq=0 when logical_base > 256).
            if scenario == FaultScenario::StaleAndRollover
                && l == 260
                && stale_count == 0
                && rx.phase() == PipeReceivePhase::Receiving
            {
                if let Some(stale) = stale_frame.as_ref() {
                    stale_count += 1;
                    let stale_out = rx
                        .handle_frame(
                            stale,
                            &mut inflater,
                            &mut reorder,
                            &mut rx_reply,
                            |off, d| {
                                assert_eq!(off as usize, sink.len());
                                sink.extend_from_slice(d);
                                Ok::<(), ()>(())
                            },
                        )
                        .unwrap();
                    assert!(matches!(
                        stale_out.event,
                        PipeReceiveEvent::DataAccepted {
                            delivered_bytes: 0,
                            duplicate_or_stale: true,
                            ..
                        }
                    ));
                }
            }

            if !pending_retransmits.is_empty() {
                deliver_retransmits(
                    &mut tx,
                    &mut rx,
                    &mut inflater,
                    &mut reorder,
                    &mut tx_buf,
                    &mut rx_reply,
                    &mut sink,
                    &mut pending_retransmits,
                );
            }
        }

        if rx.phase() == PipeReceivePhase::Refreshing {
            break;
        }

        // Trigger timeout retransmit for any remaining unacked frames.
        loop {
            if rx.phase() != PipeReceivePhase::Receiving || tx.all_acked() {
                break;
            }
            let plan = tx.timeout_retransmit().unwrap_or_else(|e| {
                panic!(
                    "timeout_retransmit failed: total={total_size} win={max_window} ack={max_ack_every} sr={selective_repeat} base={:?} rx_seq={} rx_written={}: {e:?}",
                    tx.window_base(),
                    rx.expected_seq(),
                    rx.written_bytes(),
                )
            });
            if plan.is_empty() {
                break;
            }
            let mut plan_indices: Vec<_> = plan.iter().collect();
            if selective_repeat {
                plan_indices.reverse();
            }
            for idx in plan_indices {
                if !pending_retransmits.contains(&idx) {
                    pending_retransmits.push_back(idx);
                }
            }
            deliver_retransmits(
                &mut tx,
                &mut rx,
                &mut inflater,
                &mut reorder,
                &mut tx_buf,
                &mut rx_reply,
                &mut sink,
                &mut pending_retransmits,
            );
            if selective_repeat {
                break;
            }
        }
    }

    match scenario {
        FaultScenario::FirstFrameLoss
        | FaultScenario::MiddleHoleLoss
        | FaultScenario::FinalFrameLoss => assert_eq!(dropped_count, 1),
        FaultScenario::BurstLoss => assert_eq!(dropped_count, 3),
        FaultScenario::OutOfOrderAndDuplicate => {
            assert_eq!(dropped_count, 1);
            assert_eq!(ooo_count, 1);
            assert!(dup_count >= 1);
        }
        FaultScenario::StaleAndRollover => {
            assert_eq!(dropped_count, 3);
            assert!(dup_count >= 1);
            assert_eq!(stale_count, 1);
        }
    }

    // Uncompressed full-frame auto-commits at exact total_size with zero CMD_PIPE_WRITE_END.
    assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);
    assert_eq!(sink, input);
    let fin = rx.complete_refresh(true, &mut rx_reply).unwrap();
    assert_eq!(
        tx.handle_frame(&rx_reply[..fin.reply_len]).unwrap(),
        PipeEvent::Complete { new_etag: None }
    );
    assert_eq!(rx.committed_etag(), None);
}

#[test]
fn adversarial_gbn_and_sr_matrix_with_loss_ooo_dups_and_rollover() {
    for sr in [false, true] {
        for win in [1u8, 4, 16, 32] {
            let ack_every = (win / 2).max(1);
            for scenario in [
                FaultScenario::FirstFrameLoss,
                FaultScenario::MiddleHoleLoss,
                FaultScenario::BurstLoss,
                FaultScenario::FinalFrameLoss,
                FaultScenario::OutOfOrderAndDuplicate,
            ] {
                // max_frame=19 => payload_cap=16; 768 bytes => 48 frames (burst loss always >= 32 frames).
                run_adversarial_uncompressed_transfer(768, win, ack_every, 19, sr, scenario);
            }
        }
        // Modulo-256 rollover (> 260 frames) with non-power-of-2 window=3 and window=16.
        run_adversarial_uncompressed_transfer(
            270 * 7,
            3,
            2,
            10,
            sr,
            FaultScenario::StaleAndRollover,
        );
        run_adversarial_uncompressed_transfer(
            270 * 7,
            16,
            4,
            10,
            sr,
            FaultScenario::StaleAndRollover,
        );
    }
}

#[test]
fn compressed_and_partial_pipe_require_explicit_end_and_validate_etags() {
    // 1. Compressed transfer requires explicit CMD_PIPE_WRITE_END and rejects premature END.
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 32,
        expected_frame_bytes: 16,
        max_window: 8,
        max_ack_every: 2,
        max_frame: 64,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1111_2222),
    })
    .unwrap();
    let mut inflater = TestRleInflater::new();
    let mut reorder = [0u8; 8 * 64];
    let mut tx_buf = [0u8; 64];
    let mut reply = [0u8; 16];
    let mut sink = Vec::new();

    let mut tx = PipeTransfer::new();
    let n = tx
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 8,
                req_ack_every: 2,
                client_max_frame: 64,
                total_size: 16,
                partial: None,
            },
            &mut tx_buf,
        )
        .unwrap();
    let o = rx
        .handle_frame(
            &tx_buf[..n],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    tx.handle_frame(&reply[..o.reply_len]).unwrap();

    // Send 10 bytes (RLE [10, 0xAA]), then premature END -> InflateFailed NACK, zero commit.
    let (_, dn) = tx.next_data_frame(&[10, 0xAA], &mut tx_buf).unwrap();
    let o = rx
        .handle_frame(
            &tx_buf[..dn],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, d| {
                sink.extend_from_slice(d);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
    if o.reply_len > 0 {
        tx.handle_frame(&reply[..o.reply_len]).unwrap();
    }
    let inc = rx
        .handle_frame(
            &[0x00, 0x82, 0x00, 0x99, 0x88, 0x77, 0x66],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        inc.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::InflateFailed
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);

    // 2. Partial Pipe transfer with matching old_etag succeeds and updates ETag; mismatched ETag fails.
    rx.reset();
    rx.set_committed_etag(Some(0x1111_2222));
    sink.clear();
    let mut tx_bad = PipeTransfer::new();
    let n = tx_bad
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_PARTIAL as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 8,
                partial: Some(PipePartial {
                    old_etag: 0x9999_9999,
                    x: 8,
                    y: 0,
                    w: 8,
                    h: 4,
                }),
            },
            &mut tx_buf,
        )
        .unwrap();
    let o = rx
        .handle_frame(
            &tx_buf[..n],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        tx_bad.handle_frame(&reply[..o.reply_len]),
        Err(PipeError::StartRejected(
            PipeStartNack::EtagMismatch,
            PipeDisposition::Replan
        ))
    );

    let mut tx_p = PipeTransfer::new();
    let n = tx_p
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_PARTIAL as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 8,
                partial: Some(PipePartial {
                    old_etag: 0x1111_2222,
                    x: 8,
                    y: 0,
                    w: 8,
                    h: 4,
                }),
            },
            &mut tx_buf,
        )
        .unwrap();
    let o = rx
        .handle_frame(
            &tx_buf[..n],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    tx_p.handle_frame(&reply[..o.reply_len]).unwrap();
    let (_, dn) = tx_p.next_data_frame(&[0x55; 8], &mut tx_buf).unwrap();
    let o = rx
        .handle_frame(
            &tx_buf[..dn],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, d| {
                sink.extend_from_slice(d);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
    tx_p.handle_frame(&reply[..o.reply_len]).unwrap();
    // Partial does NOT auto-commit without explicit END!
    assert_eq!(rx.phase(), PipeReceivePhase::Receiving);
    let en = tx_p
        .encode_end(PipeRefreshMode::Partial, Some(0x3333_4444), &mut tx_buf)
        .unwrap();
    let o = rx
        .handle_frame(
            &tx_buf[..en],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    tx_p.handle_frame(&reply[..o.reply_len]).unwrap();
    let fin = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(
        tx_p.handle_frame(&reply[..fin.reply_len]).unwrap(),
        PipeEvent::Complete {
            new_etag: Some(0x3333_4444)
        }
    );
    assert_eq!(rx.committed_etag(), Some(0x3333_4444));
    assert_eq!(sink, [0x55; 8]);
}

#[test]
fn pipe_receiver_boundary_and_buffer_rejections() {
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 16,
        expected_frame_bytes: 16,
        max_window: 4,
        max_ack_every: 2,
        max_frame: 12, // payload_cap = 9
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = NoInflater;
    let mut reorder = [0u8; 4 * 9];
    let mut reply = [0xA5u8; 8];

    // 1-byte-short buffer on START leaves sentinel untouched and phase Idle.
    let start_frame: [u8; 12] = [0x00, 0x80, 0x01, 0x00, 0x04, 0x02, 0x0c, 0x00, 16, 0, 0, 0];
    assert_eq!(
        rx.handle_frame(
            &start_frame,
            &mut inflater,
            &mut reorder,
            &mut reply[..7],
            |_, _| Ok::<(), ()>(())
        ),
        Err(PipeReceiveError::BufferTooShort)
    );
    assert_eq!(reply, [0xA5u8; 8]);
    assert_eq!(rx.phase(), PipeReceivePhase::Idle);

    // PartialUnsupported NACK leaves state Idle (valid 8x8 -> 1*8*2 = 16 bytes).
    let partial_frame: [u8; 24] = [
        0x00, 0x80, 0x01, 0x02, 0x04, 0x02, 0x0c, 0x00, 16, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 8, 0,
        8, 0,
    ];
    let p_nack = rx
        .handle_frame(
            &partial_frame,
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        p_nack.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::Start(PipeStartNack::PartialUnsupported)
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Idle);

    // Start valid, then test short reorder buffer on OOO frame and oversized DATA frame.
    rx.handle_frame(
        &start_frame,
        &mut inflater,
        &mut reorder,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    assert_eq!(
        rx.handle_frame(
            &[0x00, 0x81, 0x01, 0xaa],
            &mut inflater,
            &mut reorder[..1],
            &mut reply,
            |_, _| Ok::<(), ()>(())
        ),
        Err(PipeReceiveError::ReorderBufferTooShort)
    );
    let ov = rx
        .handle_frame(
            &[0x00, 0x81, 0x00, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        ov.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::Overflow
        }
    );
}

#[test]
fn compressed_streaming_failures_are_terminal_and_preserve_prior_etag() {
    // 1. Exact reproducer: compressed overflow after partial sink callback is terminal.
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 16,
        expected_frame_bytes: 2,
        max_window: 4,
        max_ack_every: 1,
        max_frame: 64,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: Some(1),
    })
    .unwrap();
    let mut inflater = TestRleInflater::new();
    let mut reorder = [0u8; 4 * 64];
    let mut reply = [0u8; 16];
    let mut sink = Vec::new();

    let start = [
        0x00, 0x80, 0x01, 0x01, 0x04, 0x01, 0x40, 0x00, 0x02, 0x00, 0x00, 0x00,
    ];
    rx.handle_frame(&start, &mut inflater, &mut reorder, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();

    // Writes 0xAA, then 0xBB 0xBB overflows expected_frame_bytes=2.
    let data1 = [0x00, 0x81, 0x00, 0x01, 0xAA, 0x02, 0xBB];
    let o1 = rx
        .handle_frame(&data1, &mut inflater, &mut reorder, &mut reply, |_, d| {
            sink.extend_from_slice(d);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        o1.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::Overflow
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Failed);
    assert_eq!(sink, [0xAA]);

    // Subsequent DATA reusing seq=0, END, and complete_refresh cannot commit.
    let data2 = [0x00, 0x81, 0x00, 0x01, 0xCC];
    let o2 = rx
        .handle_frame(&data2, &mut inflater, &mut reorder, &mut reply, |_, d| {
            sink.extend_from_slice(d);
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        o2.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::WrongPhase
        }
    );
    assert_eq!(sink, [0xAA]);

    let end = [0x00, 0x82, 0x00, 0x00, 0x00, 0x00, 0x02];
    let o_end = rx
        .handle_frame(&end, &mut inflater, &mut reorder, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(
        o_end.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::WrongPhase
        }
    );
    assert_eq!(
        rx.complete_refresh(true, &mut reply),
        Err(PipeReceiveError::WrongPhase)
    );
    assert_eq!(rx.committed_etag(), None);

    // Explicit reset permits a clean subsequent transfer.
    rx.reset();
    sink.clear();
    rx.handle_frame(&start, &mut inflater, &mut reorder, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.handle_frame(
        &[0x00, 0x81, 0x00, 0x02, 0x55],
        &mut inflater,
        &mut reorder,
        &mut reply,
        |_, d| {
            sink.extend_from_slice(d);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    rx.handle_frame(&end, &mut inflater, &mut reorder, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(rx.committed_etag(), Some(2));
    assert_eq!(sink, [0x55, 0x55]);

    // 2. Overflow during buffered SR drain is terminal and preserves ETag=2.
    rx.reset();
    sink.clear();
    rx.handle_frame(&start, &mut inflater, &mut reorder, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    // Buffer seq=1 OOO (1 byte 0x11, then 2 bytes 0x22 -> overflows).
    rx.handle_frame(
        &[0x00, 0x81, 0x01, 0x01, 0x11, 0x02, 0x22],
        &mut inflater,
        &mut reorder,
        &mut reply,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    // Deliver seq=0 (1 byte 0x00) -> hole fill drains seq=1 and overflows.
    let o_sr = rx
        .handle_frame(
            &[0x00, 0x81, 0x00, 0x01, 0x00],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, d| {
                sink.extend_from_slice(d);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
    assert_eq!(
        o_sr.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::Overflow
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);

    // 3. Sink failure after an earlier successful callback is terminal and invalidates baseline (`OD-203` `R02`).
    rx.reset();
    rx.handle_frame(&start, &mut inflater, &mut reorder, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    let mut calls = 0usize;
    let o_sink = rx
        .handle_frame(
            &[0x00, 0x81, 0x00, 0x01, 0xAA, 0x01, 0xBB],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| {
                calls += 1;
                if calls == 2 {
                    Err(())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();
    assert_eq!(
        o_sink.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::SinkFailed
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);

    // 4. Corrupt stream after partial output is terminal and invalidates baseline (`OD-203` `R02`).
    rx.reset();
    rx.handle_frame(&start, &mut inflater, &mut reorder, &mut reply, |_, _| {
        Ok::<(), ()>(())
    })
    .unwrap();
    // 0x01 0xAA writes 1 byte, then 0x00 0xFF triggers CorruptStream (count == 0).
    let o_corrupt = rx
        .handle_frame(
            &[0x00, 0x81, 0x00, 0x01, 0xAA, 0x00, 0xFF],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        o_corrupt.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::InflateFailed
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Failed);
    assert_eq!(rx.committed_etag(), None);
}

#[test]
fn compressed_multi_frame_pipe_round_trip_gbn_and_sr_and_failure_paths() {
    // 7 RLE pairs = 14 compressed bytes => 36 decompressed bytes across 6 DATA frames (payload_cap=3, odd!),
    // splitting RLE records across DATA frame boundaries!
    let compressed: Vec<u8> = vec![
        5, 0x11, // 5
        6, 0x22, // 11
        7, 0x33, // 18
        4, 0x44, // 22
        8, 0x55, // 30
        3, 0x66, // 33
        3, 0x77, // 36
    ];
    let expected_decompressed: Vec<u8> = [
        vec![0x11; 5],
        vec![0x22; 6],
        vec![0x33; 7],
        vec![0x44; 4],
        vec![0x55; 8],
        vec![0x66; 3],
        vec![0x77; 3],
    ]
    .concat();

    for sr in [false, true] {
        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 32,
            expected_frame_bytes: expected_decompressed.len() as u32,
            max_window: 8,
            max_ack_every: 3, // ACK cadence > 1 with final short burst
            max_frame: 6,     // payload_cap = 3
            supports_selective_repeat: sr,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: Some(0x1111_2222),
        })
        .unwrap();
        let mut tx = PipeTransfer::new();
        let mut inflater = TestRleInflater::new();
        let mut reorder = [0u8; 8 * 6];
        let mut tx_buf = [0u8; 32];
        let mut reply = [0u8; 16];
        let mut sink = Vec::new();

        let sn = tx
            .start(
                PipeStartConfig {
                    flags: wire::PIPE_FLAG_COMPRESSED as u8,
                    req_window: 8,
                    req_ack_every: 3,
                    client_max_frame: 6,
                    total_size: expected_decompressed.len() as u32,
                    partial: None,
                },
                &mut tx_buf,
            )
            .unwrap();
        let so = rx
            .handle_frame(
                &tx_buf[..sn],
                &mut inflater,
                &mut reorder,
                &mut reply,
                |_, _| Ok::<(), ()>(()),
            )
            .unwrap();
        tx.handle_frame(&reply[..so.reply_len]).unwrap();

        let mut frames = Vec::new();
        for chunk in compressed.chunks(3) {
            let (idx, dn) = tx.next_data_frame(chunk, &mut tx_buf).unwrap();
            frames.push((idx, tx_buf[..dn].to_vec()));
        }
        assert!(frames.len() >= 5);

        if sr {
            // Deliver frame 2 OOO, duplicate frame 2, then frame 0, frame 1 (drains 0..=2),
            // then remaining frames.
            let o2 = rx
                .handle_frame(
                    &frames[2].1,
                    &mut inflater,
                    &mut reorder,
                    &mut reply,
                    |_, d| {
                        sink.extend_from_slice(d);
                        Ok::<(), ()>(())
                    },
                )
                .unwrap();
            assert_eq!(
                o2.event,
                PipeReceiveEvent::DataAccepted {
                    delivered_bytes: 0,
                    buffered_ooo: true,
                    duplicate_or_stale: false,
                    sack_emitted: true,
                }
            );
            tx.handle_frame(&reply[..o2.reply_len]).unwrap();

            let o2_dup = rx
                .handle_frame(
                    &frames[2].1,
                    &mut inflater,
                    &mut reorder,
                    &mut reply,
                    |_, d| {
                        sink.extend_from_slice(d);
                        Ok::<(), ()>(())
                    },
                )
                .unwrap();
            assert_eq!(
                o2_dup.event,
                PipeReceiveEvent::DataAccepted {
                    delivered_bytes: 0,
                    buffered_ooo: false,
                    duplicate_or_stale: true,
                    sack_emitted: true,
                }
            );
            tx.handle_frame(&reply[..o2_dup.reply_len]).unwrap();

            for idx in [0usize, 1, 3, 4] {
                let o = rx
                    .handle_frame(
                        &frames[idx].1,
                        &mut inflater,
                        &mut reorder,
                        &mut reply,
                        |_, d| {
                            sink.extend_from_slice(d);
                            Ok::<(), ()>(())
                        },
                    )
                    .unwrap();
                if o.reply_len > 0 {
                    tx.handle_frame(&reply[..o.reply_len]).unwrap();
                }
            }
        } else {
            for (_, f) in &frames {
                let o = rx
                    .handle_frame(f, &mut inflater, &mut reorder, &mut reply, |_, d| {
                        sink.extend_from_slice(d);
                        Ok::<(), ()>(())
                    })
                    .unwrap();
                if o.reply_len > 0 {
                    tx.handle_frame(&reply[..o.reply_len]).unwrap();
                }
            }
        }

        // Reaching decompressed expected_bytes must NOT auto-commit without explicit END.
        assert_eq!(rx.phase(), PipeReceivePhase::Receiving);
        assert_eq!(sink, expected_decompressed);

        // Final short burst (< ack_every=3) leaves tail unacked until timeout_retransmit elicits SACK.
        while !tx.all_acked() {
            let plan = tx.timeout_retransmit().unwrap();
            for idx in plan.iter() {
                let start = (idx.logical() as usize) * 3;
                let end = (start + 3).min(compressed.len());
                let rn = tx
                    .retransmit_frame(idx, &compressed[start..end], &mut tx_buf)
                    .unwrap();
                let ro = rx
                    .handle_frame(
                        &tx_buf[..rn],
                        &mut inflater,
                        &mut reorder,
                        &mut reply,
                        |_, d| {
                            sink.extend_from_slice(d);
                            Ok::<(), ()>(())
                        },
                    )
                    .unwrap();
                if ro.reply_len > 0 {
                    tx.handle_frame(&reply[..ro.reply_len]).unwrap();
                }
            }
        }
        assert_eq!(sink, expected_decompressed);

        let en = tx
            .encode_end(PipeRefreshMode::Full, Some(0xABCD_0001), &mut tx_buf)
            .unwrap();
        let eo = rx
            .handle_frame(
                &tx_buf[..en],
                &mut inflater,
                &mut reorder,
                &mut reply,
                |_, d| {
                    sink.extend_from_slice(d);
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
        assert_eq!(
            tx.handle_frame(&reply[..eo.reply_len]).unwrap(),
            PipeEvent::EndAcked
        );
        let fin = rx.complete_refresh(true, &mut reply).unwrap();
        assert_eq!(
            tx.handle_frame(&reply[..fin.reply_len]).unwrap(),
            PipeEvent::Complete {
                new_etag: Some(0xABCD_0001)
            }
        );
        assert_eq!(rx.committed_etag(), Some(0xABCD_0001));

        // Refresh failure (and timeout/reset while Refreshing) must preserve prior ETag.
        rx.reset();
        sink.clear();
        let mut tx_fail = PipeTransfer::new();
        let sn = tx_fail
            .start(
                PipeStartConfig {
                    flags: wire::PIPE_FLAG_COMPRESSED as u8,
                    req_window: 4,
                    req_ack_every: 2,
                    client_max_frame: 6,
                    total_size: expected_decompressed.len() as u32,
                    partial: None,
                },
                &mut tx_buf,
            )
            .unwrap();
        let so = rx
            .handle_frame(
                &tx_buf[..sn],
                &mut inflater,
                &mut reorder,
                &mut reply,
                |_, _| Ok::<(), ()>(()),
            )
            .unwrap();
        tx_fail.handle_frame(&reply[..so.reply_len]).unwrap();
        for chunk in compressed.chunks(3) {
            let (_, dn) = tx_fail.next_data_frame(chunk, &mut tx_buf).unwrap();
            let o = rx
                .handle_frame(
                    &tx_buf[..dn],
                    &mut inflater,
                    &mut reorder,
                    &mut reply,
                    |_, d| {
                        sink.extend_from_slice(d);
                        Ok::<(), ()>(())
                    },
                )
                .unwrap();
            if o.reply_len > 0 {
                tx_fail.handle_frame(&reply[..o.reply_len]).unwrap();
            }
        }
        while !tx_fail.all_acked() {
            let plan = tx_fail.timeout_retransmit().unwrap();
            for idx in plan.iter() {
                let start = (idx.logical() as usize) * 3;
                let end = (start + 3).min(compressed.len());
                let rn = tx_fail
                    .retransmit_frame(idx, &compressed[start..end], &mut tx_buf)
                    .unwrap();
                let ro = rx
                    .handle_frame(
                        &tx_buf[..rn],
                        &mut inflater,
                        &mut reorder,
                        &mut reply,
                        |_, d| {
                            sink.extend_from_slice(d);
                            Ok::<(), ()>(())
                        },
                    )
                    .unwrap();
                if ro.reply_len > 0 {
                    tx_fail.handle_frame(&reply[..ro.reply_len]).unwrap();
                }
            }
        }
        let en = tx_fail
            .encode_end(PipeRefreshMode::Full, Some(0xDEAD_9999), &mut tx_buf)
            .unwrap();
        rx.handle_frame(
            &tx_buf[..en],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
        assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);
        rx.complete_refresh(false, &mut reply).unwrap();
        assert_eq!(rx.committed_etag(), None);
    }
}

#[test]
fn pipe_transfer_slot_reuse_and_retransmit_eligibility() {
    use od_proto::pipe_sender::{
        AckTimerEffect, PipePayloadSource, PipeSendStep, PipeSender, PipeSourceError, PullChunk,
    };

    struct FixedTenBytes(u32);
    impl PipePayloadSource for FixedTenBytes {
        type Error = core::convert::Infallible;
        fn replay_capacity_frames(&self) -> u8 {
            32
        }
        fn pull_next(
            &mut self,
            _idx: FrameIndex,
            _cap: usize,
            out: &mut [u8],
        ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
            if self.0 >= 40 {
                return Ok(PullChunk::Eof);
            }
            out[..10].fill(0xAA);
            self.0 += 1;
            Ok(PullChunk::Chunk {
                len: 10,
                final_chunk: self.0 == 40,
            })
        }
        fn read_retained(
            &mut self,
            _idx: FrameIndex,
            out: &mut [u8],
        ) -> Result<usize, PipeSourceError<Self::Error>> {
            out[..10].fill(0xAA);
            Ok(10)
        }
    }

    let mut sender = PipeSender::new(32);
    let mut buf = [0u8; 64];
    let mut src = FixedTenBytes(0);
    sender
        .start::<core::convert::Infallible>(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 32,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 400,
                partial: None,
            },
            &mut buf,
        )
        .unwrap();
    sender
        .on_frame(&[0x00, 0x80, 0x01, 32, 1, 16, 0, 0x01], &mut src)
        .unwrap();

    // Submit frame 0, then SACK retires 0..32 before frame 0's local write completes.
    let PipeSendStep::TransmitData {
        tx_id: tx0,
        frame: f0,
        ..
    } = sender.poll_tx(&mut src, &mut buf).unwrap().step
    else {
        panic!("f0");
    };
    assert_eq!(f0.logical(), 0);
    assert!(!sender.is_base_write_drained());
    for _ in 1..32 {
        let PipeSendStep::TransmitData { tx_id, .. } =
            sender.poll_tx(&mut src, &mut buf).unwrap().step
        else {
            panic!("fi");
        };
        assert!(sender.on_tx_completed(tx_id).matched);
    }
    // Cumulative SACK up to frame 31 advances window_base to 32 while f0 is still pending!
    sender
        .on_frame(&[0x00, 0x81, 31, 0xFF, 0xFF, 0xFF, 0xFF], &mut src)
        .unwrap();
    assert_eq!(
        sender.transfer().window_base().map(FrameIndex::logical),
        Some(32)
    );

    // Frame 32 reuses slot 0 and is submitted.
    let PipeSendStep::TransmitData {
        tx_id: tx32_a,
        frame: f32,
        ..
    } = sender.poll_tx(&mut src, &mut buf).unwrap().step
    else {
        panic!("f32");
    };
    assert_eq!(f32.logical(), 32);
    assert!(!sender.is_base_write_drained());

    // Delayed completion of retired f0 must NOT clear or arm slot 0 for f32.
    let r0 = sender.on_tx_completed(tx0);
    assert!(r0.matched);
    assert_eq!(r0.timer, AckTimerEffect::Unchanged);
    assert!(!sender.is_base_write_drained());
    assert_eq!(sender.data_writes_in_flight(), 1);

    // Completing f32 drains slot 0 and makes base retry-eligible.
    let r32 = sender.on_tx_completed(tx32_a);
    assert!(r32.matched);
    assert_eq!(r32.timer, AckTimerEffect::ArmPto);
    assert!(sender.is_base_write_drained());
    assert_eq!(sender.data_writes_in_flight(), 0);

    // Retransmitting base while a retry write is already in flight requires BOTH completions!
    assert_eq!(
        sender
            .on_ack_timeout::<core::convert::Infallible>(false)
            .unwrap(),
        AckTimerEffect::Cancel
    );
    let PipeSendStep::TransmitData {
        tx_id: tx32_r1,
        is_retry: true,
        ..
    } = sender.poll_tx(&mut src, &mut buf).unwrap().step
    else {
        panic!("retry 1");
    };
    // Queue a second retry via SACK hole at 32 (send 33, complete 33, SACK highest=33 mask=0 -> hole at 32)
    // while tx32_r1 is STILL pending locally!
    let PipeSendStep::TransmitData { tx_id: tx33, .. } =
        sender.poll_tx(&mut src, &mut buf).unwrap().step
    else {
        panic!("f33");
    };
    assert!(sender.on_tx_completed(tx33).matched);
    sender
        .on_frame(&[0x00, 0x81, 33, 0, 0, 0, 0], &mut src)
        .unwrap();
    let PipeSendStep::TransmitData {
        tx_id: tx32_r2,
        frame: rf32,
        is_retry: true,
        ..
    } = sender.poll_tx(&mut src, &mut buf).unwrap().step
    else {
        panic!("retry 2");
    };
    assert_eq!(rf32.logical(), 32);
    assert!(!sender.is_base_write_drained());
    let first_done = sender.on_tx_completed(tx32_r1);
    assert!(first_done.matched);
    assert_eq!(first_done.timer, AckTimerEffect::Unchanged);
    assert!(!sender.is_base_write_drained());
    let second_done = sender.on_tx_completed(tx32_r2);
    assert!(second_done.matched);
    assert_eq!(second_done.timer, AckTimerEffect::ArmPto);
    assert!(sender.is_base_write_drained());
}

#[test]
fn late_duplicate_data_after_auto_commit_does_not_fail_refresh() {
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 16,
        expected_frame_bytes: 1,
        max_window: 4,
        max_ack_every: 1,
        max_frame: 16,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: Some(0x1234_5678),
    })
    .unwrap();
    let mut tx = PipeTransfer::new();
    let mut inflater = NoInflater;
    let mut reorder = [0u8; 4 * 16];
    let mut tx_buf = [0u8; 32];
    let mut reply = [0u8; 16];
    let mut sink = Vec::new();

    let sn = tx
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 1,
                partial: None,
            },
            &mut tx_buf,
        )
        .unwrap();
    let so = rx
        .handle_frame(
            &tx_buf[..sn],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    tx.handle_frame(&reply[..so.reply_len]).unwrap();

    // Final 1-byte DATA auto-commits (`00 82` -> EndAcked, rx enters Refreshing).
    let (_, dn) = tx.next_data_frame(&[0x5A], &mut tx_buf).unwrap();
    let data_frame = tx_buf[..dn].to_vec();
    let o1 = rx
        .handle_frame(
            &data_frame,
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, d| {
                sink.extend_from_slice(d);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
    assert_eq!(o1.event, PipeReceiveEvent::AutoCommitRefreshRequested);
    assert_eq!(&reply[..o1.reply_len], &[0x00, 0x82]);
    assert_eq!(
        tx.handle_frame(&reply[..o1.reply_len]).unwrap(),
        PipeEvent::EndAcked
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);

    // Late duplicate DATA while Refreshing must be ignored harmlessly (0-byte reply, no NACK).
    let sentinel = [0xA5u8; 16];
    let mut dup_reply = sentinel;
    let o_dup = rx
        .handle_frame(
            &data_frame,
            &mut inflater,
            &mut reorder,
            &mut dup_reply,
            |_, d| {
                sink.extend_from_slice(d);
                Ok::<(), ()>(())
            },
        )
        .unwrap();
    assert_eq!(o_dup.reply_len, 0);
    assert_eq!(dup_reply, sentinel);
    assert_eq!(
        o_dup.event,
        PipeReceiveEvent::DataAccepted {
            delivered_bytes: 0,
            buffered_ooo: false,
            duplicate_or_stale: true,
            sack_emitted: false,
        }
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);
    assert_eq!(sink, [0x5A]);

    // Refresh completes cleanly and host finishes.
    let fin = rx.complete_refresh(true, &mut reply).unwrap();
    assert_eq!(
        tx.handle_frame(&reply[..fin.reply_len]).unwrap(),
        PipeEvent::Complete { new_etag: None }
    );
    assert_eq!(rx.committed_etag(), None);
}

#[test]
fn partial_pipe_start_emits_specific_wire_nacks() {
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 16,
        expected_frame_bytes: 64,
        max_window: 4,
        max_ack_every: 1,
        max_frame: 32,
        supports_selective_repeat: true,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1111_2222),
    })
    .unwrap();
    let mut inflater = NoInflater;
    let mut reorder = [0u8; 4 * 32];
    let mut reply = [0u8; 16];

    let build_partial_start = |old_etag: u32, x: u16, y: u16, w: u16, h: u16, total_size: u32| {
        let mut frame = vec![0x00, wire::CMD_PIPE_WRITE_START as u8, 0x01, 0x02, 4, 1];
        frame.extend_from_slice(&32u16.to_le_bytes());
        frame.extend_from_slice(&total_size.to_le_bytes());
        frame.extend_from_slice(&old_etag.to_le_bytes());
        frame.extend_from_slice(&x.to_le_bytes());
        frame.extend_from_slice(&y.to_le_bytes());
        frame.extend_from_slice(&w.to_le_bytes());
        frame.extend_from_slice(&h.to_le_bytes());
        frame
    };

    // 1. old_etag == 0 -> PipeStartNack::EtagMismatch
    let zero_etag = build_partial_start(0, 0, 0, 8, 8, 16);
    let o_etag = rx
        .handle_frame(
            &zero_etag,
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        &reply[..o_etag.reply_len],
        &[0xFF, 0x80, PipeStartNack::EtagMismatch.to_wire(), 0x00]
    );
    assert_eq!(
        o_etag.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::Start(PipeStartNack::EtagMismatch)
        }
    );

    // 2. Misaligned x=3 -> PipeStartNack::RectInvalid
    let bad_align = build_partial_start(0x1111_2222, 3, 0, 8, 8, 16);
    let o_align = rx
        .handle_frame(
            &bad_align,
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        &reply[..o_align.reply_len],
        &[0xFF, 0x80, PipeStartNack::RectInvalid.to_wire(), 0x00]
    );

    // 3. Out-of-panel rect (x=8, w=16 on panel_width=16) -> PipeStartNack::RectInvalid
    let oob_rect = build_partial_start(0x1111_2222, 8, 0, 16, 8, 32);
    let o_oob = rx
        .handle_frame(
            &oob_rect,
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        &reply[..o_oob.reply_len],
        &[0xFF, 0x80, PipeStartNack::RectInvalid.to_wire(), 0x00]
    );

    // 4. Wrong total_size (15 instead of 16 for 8x8 1bpp) -> PipeStartNack::SizeMismatch
    let bad_size = build_partial_start(0x1111_2222, 0, 0, 8, 8, 15);
    let o_size = rx
        .handle_frame(
            &bad_size,
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(
        &reply[..o_size.reply_len],
        &[0xFF, 0x80, PipeStartNack::SizeMismatch.to_wire(), 0x00]
    );
    assert_eq!(rx.phase(), PipeReceivePhase::Idle);
}

#[test]
fn idle_sack_flushes_pending_tail_and_preserves_state_on_short_buffer() {
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        max_window: 8,
        max_ack_every: 4,
        max_frame: 244,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = NoInflater;
    let mut reorder = vec![0u8; 8 * 244];
    let mut reply = [0u8; 16];

    // Idle before START -> Ok(0), no mutation
    let mut sentinel = [0xAAu8; 8];
    assert!(!rx.has_pending_sack());
    assert_eq!(rx.encode_idle_sack(&mut sentinel), Ok(0));
    assert_eq!(sentinel, [0xAAu8; 8]);

    // START uncompressed (proto=1, flags=0, window=8, ack_every=4, max_frame=244, total_size=16)
    let start = [0x00, 0x80, 0x01, 0x00, 0x08, 0x04, 244, 0, 16, 0, 0, 0];
    let out_start = rx
        .handle_frame(&start, &mut inflater, &mut reorder, &mut reply, |_, _| {
            Ok::<(), ()>(())
        })
        .unwrap();
    assert_eq!(out_start.reply_len, 8);
    assert!(!rx.has_pending_sack());

    // Frame 0 emits an immediate SACK; subsequent frames < ack_every=4 defer SACK.
    let o0 = rx
        .handle_frame(
            &[0x00, 0x81, 0u8, 0x11],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(o0.reply_len, 7);
    assert!(!rx.has_pending_sack());

    let o1 = rx
        .handle_frame(
            &[0x00, 0x81, 1u8, 0x11],
            &mut inflater,
            &mut reorder,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(o1.reply_len, 0);
    assert!(rx.has_pending_sack());

    // One-byte-short buffer (6 bytes) -> BufferTooShort, preserves sentinel and pending flag
    let mut short_buf = [0xBBu8; 6];
    assert_eq!(
        rx.encode_idle_sack(&mut short_buf),
        Err(od_proto::pipe_receiver::PipeReceiveError::BufferTooShort)
    );
    assert_eq!(short_buf, [0xBBu8; 6]);
    assert!(rx.has_pending_sack());

    // Exact 7-byte buffer -> emits SACK for highest=1, mask=0b01, clears pending flag
    let mut exact_buf = [0u8; 7];
    assert_eq!(rx.encode_idle_sack(&mut exact_buf), Ok(7));
    assert_eq!(exact_buf, [0x00, 0x81, 0x01, 0x01, 0x00, 0x00, 0x00]);
    assert!(!rx.has_pending_sack());

    // Subsequent call returns Ok(0)
    assert_eq!(rx.encode_idle_sack(&mut exact_buf), Ok(0));
}
