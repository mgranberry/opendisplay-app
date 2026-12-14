use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveEvent, DirectReceiveReject, DirectReceiver, DirectReceiverConfig,
    InflateChunkResult, InflateError, NoInflater,
};
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{PipeEvent, PipeRefreshMode, PipeStartConfig, PipeTransfer};
use od_proto::pipe_receiver::{
    PipeReceiveEvent, PipeReceiveReject, PipeReceiver, PipeReceiverConfig,
};

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
            return val;
        }
    }
}

/// Simple `[count, byte]` RLE inflater supporting pull-stepped `push_chunk` + `finish_chunk`.
struct PullRleInflater {
    expected: u32,
    produced: u32,
    pending_count: Option<u8>,
    tail_byte: Option<u8>,
    active: bool,
}

impl PullRleInflater {
    const fn new() -> Self {
        Self {
            expected: 0,
            produced: 0,
            pending_count: None,
            tail_byte: None,
            active: false,
        }
    }
}

impl DirectInflater for PullRleInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.expected = expected_uncompressed;
        self.produced = 0;
        self.pending_count = None;
        self.tail_byte = Some(0xAA);
        self.active = true;
        Ok(())
    }

    fn push(
        &mut self,
        _compressed: &[u8],
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        Err(InflateError::Refused)
    }

    fn push_chunk(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        if !self.active || out.is_empty() {
            return Err(InflateError::CorruptStream);
        }
        let mut consumed = 0usize;
        let mut produced = 0usize;
        for &b in compressed {
            if produced == out.len() {
                break;
            }
            consumed += 1;
            match self.pending_count {
                None => self.pending_count = Some(b),
                Some(count) => {
                    self.pending_count = None;
                    let n = usize::from(count);
                    if produced + n > out.len() {
                        return Err(InflateError::OutputOverflow);
                    }
                    let next_total = self
                        .produced
                        .checked_add(n as u32)
                        .ok_or(InflateError::OutputOverflow)?;
                    if next_total > self.expected {
                        return Err(InflateError::OutputOverflow);
                    }
                    out[produced..produced + n].fill(b);
                    produced += n;
                    self.produced = next_total;
                }
            }
        }
        Ok(InflateChunkResult { consumed, produced })
    }

    fn finish(
        &mut self,
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        Err(InflateError::Refused)
    }

    fn finish_chunk(&mut self, out: &mut [u8]) -> Result<usize, InflateError> {
        if !self.active {
            return Err(InflateError::CorruptStream);
        }
        if let Some(b) = self.tail_byte.take() {
            if out.is_empty() {
                return Err(InflateError::OutputOverflow);
            }
            let next_total = self
                .produced
                .checked_add(1)
                .ok_or(InflateError::OutputOverflow)?;
            if next_total > self.expected {
                return Err(InflateError::OutputOverflow);
            }
            out[0] = b;
            self.produced = next_total;
            return Ok(1);
        }
        Ok(0)
    }

    fn reset(&mut self) {
        self.active = false;
        self.pending_count = None;
        self.tail_byte = None;
    }
}

#[test]
fn pipe_async_compressed_multi_chunk_and_flush() {
    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 8,
        panel_height: 8,
        expected_frame_bytes: 5,
        max_window: 8,
        max_ack_every: 4,
        max_frame: 64,
        supports_selective_repeat: false,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = PullRleInflater::new();
    let mut out = [0u8; 32];
    let mut chunk_buf = [0u8; 2];
    let mut received = Vec::new();

    let mut host = PipeTransfer::new();
    let mut tx_buf = [0u8; 64];
    let n = host
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 2,
                client_max_frame: 64,
                total_size: 5,
                partial: None,
            },
            &mut tx_buf,
        )
        .unwrap();
    let start_res = block_on(rx.handle_frame_async(
        &tx_buf[..n],
        &mut inflater,
        &mut [],
        &mut out,
        &mut chunk_buf,
        async |_off, _data| Ok::<(), ()>(()),
    ))
    .unwrap();
    assert!(matches!(
        start_res.event,
        PipeReceiveEvent::Started {
            compressed: true,
            ..
        }
    ));
    let PipeEvent::Negotiated(_) = host.handle_frame(&out[..start_res.reply_len]).unwrap() else {
        panic!("expected Negotiated");
    };

    // Send RLE: [2, 0x11, 2, 0x22] => 4 bytes across 2 push_chunk steps, plus 1 tail byte on END.
    let payload = [2u8, 0x11, 2, 0x22];
    let (_idx, data_len) = host.next_data_frame(&payload, &mut tx_buf).unwrap();
    let data_res = block_on(rx.handle_frame_async(
        &tx_buf[..data_len],
        &mut inflater,
        &mut [],
        &mut out,
        &mut chunk_buf,
        async |off, bytes| {
            let expected_off = received.len() as u32;
            received.extend_from_slice(bytes);
            assert_eq!(off, expected_off);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(
        data_res.event,
        PipeReceiveEvent::DataAccepted {
            delivered_bytes: 4,
            ..
        }
    ));
    if data_res.reply_len > 0 {
        let _ = host.handle_frame(&out[..data_res.reply_len]).unwrap();
    }

    let end_len = host
        .encode_end(PipeRefreshMode::Full, None, &mut tx_buf)
        .unwrap();
    let end_res = block_on(rx.handle_frame_async(
        &tx_buf[..end_len],
        &mut inflater,
        &mut [],
        &mut out,
        &mut chunk_buf,
        async |off, bytes| {
            let expected_off = received.len() as u32;
            received.extend_from_slice(bytes);
            assert_eq!(off, expected_off);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(
        end_res.event,
        PipeReceiveEvent::RefreshRequested { .. }
    ));
    assert_eq!(received, vec![0x11, 0x11, 0x22, 0x22, 0xAA]);
}

#[test]
fn direct_async_uncompressed_and_sink_failure() {
    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 8,
        panel_height: 8,
        expected_frame_bytes: 4,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = NoInflater;
    let mut out = [0u8; 16];
    let mut chunk_buf = [0u8; 8];

    let start_frame = [0u8, wire::CMD_DIRECT_WRITE_START as u8];
    let start_res = block_on(rx.handle_frame_async(
        &start_frame,
        &mut inflater,
        &mut out,
        &mut chunk_buf,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    assert!(matches!(
        start_res.event,
        DirectReceiveEvent::Started {
            expected_bytes: 4,
            ..
        }
    ));

    let data_frame = [0u8, wire::CMD_DIRECT_WRITE_DATA as u8, 1, 2, 3, 4];
    let fail_res = block_on(rx.handle_frame_async(
        &data_frame,
        &mut inflater,
        &mut out,
        &mut chunk_buf,
        async |_, _| Err::<(), ()>(()),
    ))
    .unwrap();
    assert!(matches!(
        fail_res.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::SinkFailed
        }
    ));

    // Also verify Pipe sink failure mapping.
    let mut prx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 8,
        panel_height: 8,
        expected_frame_bytes: 4,
        max_window: 8,
        max_ack_every: 4,
        max_frame: 64,
        supports_selective_repeat: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut host = PipeTransfer::new();
    let mut tx_buf = [0u8; 64];
    let n = host
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 2,
                client_max_frame: 64,
                total_size: 4,
                partial: None,
            },
            &mut tx_buf,
        )
        .unwrap();
    let pstart = block_on(prx.handle_frame_async(
        &tx_buf[..n],
        &mut inflater,
        &mut [],
        &mut out,
        &mut chunk_buf,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    let PipeEvent::Negotiated(_) = host.handle_frame(&out[..pstart.reply_len]).unwrap() else {
        panic!("expected Negotiated");
    };
    let (_idx, dn) = host.next_data_frame(&[9, 8, 7, 6], &mut tx_buf).unwrap();
    let pfail = block_on(prx.handle_frame_async(
        &tx_buf[..dn],
        &mut inflater,
        &mut [],
        &mut out,
        &mut chunk_buf,
        async |_, _| Err::<(), ()>(()),
    ))
    .unwrap();
    assert!(matches!(
        pfail.event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::SinkFailed
        }
    ));
}

#[test]
fn begin_start_header_defers_inline_initial_data_until_feed_for_0x0070_and_0x0075() {
    // 1) Compressed 0x0070 with inline initial_zlib bytes:
    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 5,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(1),
    })
    .unwrap();
    let mut inflater = PullRleInflater::new();
    let mut out = [0u8; 32];
    // [0x00, 0x70, uncompressed_size=5 (LE u32), initial_zlib=(2, 0x11, 2, 0x22)]
    let mut frame = [0u8; 10];
    frame[0] = 0x00;
    frame[1] = wire::CMD_DIRECT_WRITE_START as u8;
    frame[2..6].copy_from_slice(&5u32.to_le_bytes());
    frame[6..10].copy_from_slice(&[2, 0x11, 2, 0x22]);

    let (start_outcome, initial_offset) = rx
        .begin_start_header(&frame, &mut inflater, &mut out)
        .unwrap();
    assert!(matches!(
        start_outcome.event,
        DirectReceiveEvent::Started {
            expected_bytes: 5,
            ..
        }
    ));
    assert_eq!(initial_offset, 6);

    let mut chunk_buf = [0u8; 2];
    let mut received = [0u8; 5];
    let mut first_offset = None;
    block_on(rx.feed_initial_drive_data_async(
        &frame[initial_offset..],
        &mut inflater,
        &mut chunk_buf,
        async |offset, data| {
            first_offset.get_or_insert(offset);
            let start = offset as usize;
            received[start..start + data.len()].copy_from_slice(data);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert_eq!(first_offset, Some(0));
    assert_eq!(&received[..4], &[0x11, 0x11, 0x22, 0x22]);

    // 2) Partial 0x0075 with inline uncompressed initial_stream bytes:
    let mut prx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(7),
    })
    .unwrap();
    let mut pframe = [0u8; 22];
    pframe[0] = 0x00;
    pframe[1] = wire::CMD_PARTIAL_WRITE_START as u8;
    pframe[2] = 0; // flags (uncompressed)
    pframe[3..7].copy_from_slice(&7u32.to_be_bytes()); // old_etag
    pframe[7..11].copy_from_slice(&8u32.to_be_bytes()); // new_etag
    pframe[11..13].copy_from_slice(&0u16.to_be_bytes()); // x
    pframe[13..15].copy_from_slice(&0u16.to_be_bytes()); // y
    pframe[15..17].copy_from_slice(&8u16.to_be_bytes()); // w=8
    pframe[17..19].copy_from_slice(&2u16.to_be_bytes()); // h=2 -> 2 planes * 2B = 4B
    pframe[19..22].copy_from_slice(&[0xAA, 0xBB, 0xCC]);

    let (p_outcome, p_offset) = prx
        .begin_start_header(&pframe, &mut NoInflater, &mut out)
        .unwrap();
    assert!(matches!(
        p_outcome.event,
        DirectReceiveEvent::Started {
            expected_bytes: 4,
            ..
        }
    ));
    assert_eq!(p_offset, 19);

    let mut preceived = [0u8; 4];
    let mut p_first_offset = None;
    block_on(prx.feed_initial_drive_data_async(
        &pframe[p_offset..],
        &mut NoInflater,
        &mut chunk_buf,
        async |offset, data| {
            p_first_offset.get_or_insert(offset);
            let start = offset as usize;
            preceived[start..start + data.len()].copy_from_slice(data);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert_eq!(p_first_offset, Some(0));
    assert_eq!(&preceived[..3], &[0xAA, 0xBB, 0xCC]);
}
