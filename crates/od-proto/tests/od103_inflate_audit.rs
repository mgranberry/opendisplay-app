use core::future::Future;
use core::mem::size_of;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::time::Instant;

use od_proto::config::{encode_config, FlexEnvelope};
use od_proto::direct::{DirectEvent, DirectRefreshMode, DirectTransfer};
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveEvent, DirectReceivePhase, DirectReceiveReject, DirectReceiver,
    DirectReceiverConfig, InflateChunkResult, InflateError,
};
use od_proto::drive_modes::{
    ConfiguredDriveMode, PartialOutcome, PartialRect, PartialState, RectangleModeSupport,
};
use od_proto::generated::tlv_schema::{DisplayConfig, DisplayMode};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe::{PipeEvent, PipeRefreshMode, PipeStartConfig, PipeTransfer};
use od_proto::pipe_receiver::{
    PipeReceiveEvent, PipeReceivePhase, PipeReceiver, PipeReceiverConfig,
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

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

struct DeflateBuilder {
    buf: Vec<u8>,
    bit_buf: u32,
    bit_count: u8,
}

impl DeflateBuilder {
    fn new_zlib_512() -> Self {
        // CM=8, CINFO=1 (512-byte window), FCHECK=0x19 ((0x18 << 8 | 0x19) % 31 == 0)
        Self {
            buf: vec![0x18, 0x19],
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn new_raw() -> Self {
        Self {
            buf: Vec::new(),
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn write_bits_lsb(&mut self, val: u32, bits: u8) {
        if bits == 0 {
            return;
        }
        self.bit_buf |= (val & ((1u32 << bits) - 1)) << self.bit_count;
        self.bit_count += bits;
        while self.bit_count >= 8 {
            self.buf.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    fn write_bits_msb(&mut self, code: u16, bits: u8) {
        for i in (0..bits).rev() {
            self.write_bits_lsb(u32::from((code >> i) & 1), 1);
        }
    }

    fn align_byte(&mut self) {
        if self.bit_count > 0 {
            self.buf.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf = 0;
            self.bit_count = 0;
        }
    }

    fn write_fixed_literal(&mut self, sym: u16) {
        if sym <= 143 {
            self.write_bits_msb(0b0011_0000 + sym, 8);
        } else if sym <= 255 {
            self.write_bits_msb(0b1_1001_0000 + (sym - 144), 9);
        } else if sym <= 279 {
            self.write_bits_msb(sym - 256, 7);
        } else {
            self.write_bits_msb(0b1100_0000 + (sym - 280), 8);
        }
    }

    fn write_fixed_match(&mut self, len: u16, dist: u16) {
        const LEN_BASE: [u16; 29] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99,
            115, 131, 163, 195, 227, 258,
        ];
        const LEN_EXTRA: [u8; 29] = [
            0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
        ];
        const DIST_BASE: [u16; 30] = [
            1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025,
            1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
        ];
        const DIST_EXTRA: [u8; 30] = [
            0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12,
            12, 13, 13,
        ];

        let mut len_idx = 0usize;
        for i in (0..LEN_BASE.len()).rev() {
            if len >= LEN_BASE[i] {
                len_idx = i;
                break;
            }
        }
        self.write_fixed_literal(257 + len_idx as u16);
        self.write_bits_lsb(u32::from(len - LEN_BASE[len_idx]), LEN_EXTRA[len_idx]);

        let mut dist_idx = 0usize;
        for i in (0..DIST_BASE.len()).rev() {
            if dist >= DIST_BASE[i] {
                dist_idx = i;
                break;
            }
        }
        self.write_bits_msb(dist_idx as u16, 5);
        self.write_bits_lsb(u32::from(dist - DIST_BASE[dist_idx]), DIST_EXTRA[dist_idx]);
    }

    fn finish_zlib(mut self, raw: &[u8]) -> Vec<u8> {
        self.align_byte();
        self.buf.extend_from_slice(&adler32(raw).to_be_bytes());
        self.buf
    }

    fn finish_raw(mut self) -> Vec<u8> {
        self.align_byte();
        self.buf
    }
}

/// Greedy fixed-Huffman compressor constrained to `max_window` (`<= 512` for image zlib,
/// `<= 1024` for raw Flex drive sequences) so `od-proto` tests stay self-contained.
fn encode_fixed_deflate(raw: &[u8], max_window: usize, zlib_wrap: bool) -> Vec<u8> {
    let mut b = if zlib_wrap {
        DeflateBuilder::new_zlib_512()
    } else {
        DeflateBuilder::new_raw()
    };
    b.write_bits_lsb(1, 1); // BFINAL = 1
    b.write_bits_lsb(1, 2); // BTYPE = Fixed Huffman
    let mut pos = 0usize;
    while pos < raw.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let max_len = (raw.len() - pos).min(258);
        let min_start = pos.saturating_sub(max_window);
        if max_len >= 3 {
            for cand in (min_start..pos).rev() {
                let mut m = 0usize;
                while m < max_len && raw[cand + m] == raw[pos + m] {
                    m += 1;
                }
                if m >= 3 && m > best_len {
                    best_len = m;
                    best_dist = pos - cand;
                    if best_len == max_len {
                        break;
                    }
                }
            }
        }
        if best_len >= 3 {
            b.write_fixed_match(best_len as u16, best_dist as u16);
            pos += best_len;
        } else {
            b.write_fixed_literal(u16::from(raw[pos]));
            pos += 1;
        }
    }
    b.write_fixed_literal(256); // EOB
    if zlib_wrap {
        b.finish_zlib(raw)
    } else {
        b.finish_raw()
    }
}

/// Counting wrapper around [`BoundedZlibInflater`] recording exact input bytes consumed,
/// output bytes produced into DMA/stripe slices, and `push_chunk` call count.
struct CountingInflater {
    inner: BoundedZlibInflater,
    push_calls: usize,
    compressed_bytes_borrowed: usize,
    stripe_bytes_emitted: usize,
    resets: usize,
}

impl CountingInflater {
    const fn new() -> Self {
        Self {
            inner: BoundedZlibInflater::new(),
            push_calls: 0,
            compressed_bytes_borrowed: 0,
            stripe_bytes_emitted: 0,
            resets: 0,
        }
    }
}

impl DirectInflater for CountingInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.inner.begin(expected_uncompressed)
    }

    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        self.inner.push(compressed, on_chunk)
    }

    fn push_chunk(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        self.push_calls += 1;
        let res = self.inner.push_chunk(compressed, out)?;
        self.compressed_bytes_borrowed += res.consumed;
        self.stripe_bytes_emitted += res.produced;
        Ok(res)
    }

    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        self.inner.finish(on_chunk)
    }

    fn finish_chunk(&mut self, out: &mut [u8]) -> Result<usize, InflateError> {
        let n = self.inner.finish_chunk(out)?;
        self.stripe_bytes_emitted += n;
        Ok(n)
    }

    fn reset(&mut self) {
        self.resets += 1;
        self.inner.reset();
    }
}

#[test]
fn od103_od95_raw_deflate_1024b_window_reuses_inflater_without_growing_512b_ring() {
    // Verify BoundedZlibInflater RAM budget stays pinned to the 512 B ring even while
    // resolving 1024-byte backreferences in-place inside caller-supplied raw-DEFLATE scratch.
    let sz = size_of::<BoundedZlibInflater>();
    #[cfg(feature = "inflate-wide-lut")]
    assert!(
        sz <= 6656,
        "wide-lut BoundedZlibInflater grew beyond 6.5 KiB: {sz}"
    );
    #[cfg(all(feature = "inflate-compact", not(feature = "inflate-wide-lut")))]
    assert!(
        sz <= 1312,
        "compact BoundedZlibInflater grew beyond 1.28 KiB: {sz}"
    );
    #[cfg(all(not(feature = "inflate-compact"), not(feature = "inflate-wide-lut")))]
    assert!(
        sz <= 1920,
        "balanced BoundedZlibInflater grew beyond 1.9 KiB: {sz}"
    );

    // Build a 1012-byte valid Flex drive sequence containing a geometry Window escape before Image
    // and repeating SPI command blocks separated by > 512 B (forcing a 768 B backreference
    // in raw DEFLATE!).
    let mut seq = Vec::new();
    // Geometry Window escape (count=1, kind=1 geometry, selector=0 RectX) -> 5 bytes
    seq.extend_from_slice(&[0x00, wire::DriveSeqEscape::Window as u8, 1, 1, 0]);
    // Pad with valid 3-byte SPI commands `[2, cmd, arg]` up to offset 768:
    while seq.len() + 3 <= 768 {
        let idx = (seq.len() / 3) as u8;
        seq.extend_from_slice(&[2, 0x10 | (idx & 0x0F), idx.wrapping_mul(17)]);
    }
    // At offset 767 (`5 + 254 * 3`), copy an exact step-aligned prefix (`5 + 78 * 3 = 239` bytes,
    // forcing a 767-byte backreference > 512 B in raw DEFLATE!):
    let prefix_copy = seq[..239].to_vec();
    seq.extend_from_slice(&prefix_copy);
    // Append two Image escapes + Busy escape (6 B total -> <= 1024 B MODE_SEQUENCE_OUTPUT_MAX):
    seq.extend_from_slice(&[
        0x00,
        wire::DriveSeqEscape::Image as u8,
        0x00,
        wire::DriveSeqEscape::Image as u8,
        0x00,
        wire::DriveSeqEscape::Busy as u8,
    ]);
    assert!(seq.len() <= od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX);

    let compressed_seq = encode_fixed_deflate(&seq, 1024, false);
    assert!(
        compressed_seq.len() < seq.len(),
        "768-byte distance match must compress sequence ({} -> {})",
        seq.len(),
        compressed_seq.len()
    );

    // Verify distance 1024 succeeds while distance 1025 is rejected fail-closed.
    let mut max_win_builder = DeflateBuilder::new_raw();
    max_win_builder.write_bits_lsb(1, 1);
    max_win_builder.write_bits_lsb(1, 2);
    let mut raw_1027 = Vec::with_capacity(1027);
    for i in 0..1024u32 {
        let b = ((i * 29 + 7) & 0xFF) as u8;
        raw_1027.push(b);
        max_win_builder.write_fixed_literal(u16::from(b));
    }
    for i in 0..3 {
        raw_1027.push(raw_1027[i]);
    }
    max_win_builder.write_fixed_match(3, 1024);
    max_win_builder.write_fixed_literal(256);
    let stream_1024 = max_win_builder.finish_raw();

    let mut inf = BoundedZlibInflater::new();
    let mut out_1027 = [0u8; 1027];
    let n_ok = inf.inflate_raw(&stream_1024, &mut out_1027).unwrap();
    assert_eq!(n_ok, 1027);
    assert_eq!(&out_1027[..], raw_1027.as_slice());

    let mut over_win_builder = DeflateBuilder::new_raw();
    over_win_builder.write_bits_lsb(1, 1);
    over_win_builder.write_bits_lsb(1, 2);
    for i in 0..1025u32 {
        over_win_builder.write_fixed_literal(((i * 29 + 7) & 0xFF) as u16);
    }
    over_win_builder.write_fixed_match(3, 1025);
    over_win_builder.write_fixed_literal(256);
    let stream_1025 = over_win_builder.finish_raw();
    let mut out_1028 = [0u8; 1028];
    assert_eq!(
        inf.inflate_raw(&stream_1025, &mut out_1028),
        Err(InflateError::CorruptStream)
    );

    // Pack the 768 B-distance compressed Flex drive sequence into a real FlexTLV envelope
    // with OD_MODE_SEQ_COMPRESSED (0x8000) and resolve it through ConfiguredDriveMode
    // and PartialState using the exact same shared BoundedZlibInflater!
    const CONFIG_ID: u8 = DisplayConfig::<[u8; 46]>::ID;
    const MODE_ID: u8 = DisplayMode::<'static>::ID;
    const DISPLAY_BODY_LEN: usize = DisplayConfig::<[u8; 46]>::HEAD_LEN;
    const MODE_HEAD_LEN: usize = DisplayMode::<'static>::HEAD_LEN;

    let mut packets =
        vec![0u8; 2 + DISPLAY_BODY_LEN + 4 + MODE_HEAD_LEN + compressed_seq.len() + 7];
    let mut cursor = 0usize;
    packets[cursor] = 0; // packet_number
    packets[cursor + 1] = CONFIG_ID;
    let disp = DisplayConfig::zeroed_in(
        (&mut packets[cursor + 2..cursor + 2 + DISPLAY_BODY_LEN])
            .try_into()
            .unwrap(),
    );
    let mut disp = disp;
    disp.set_instance_number(0);
    disp.set_pixel_width(200);
    disp.set_pixel_height(200);
    disp.set_partial_update_support(1);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    cursor += 2 + DISPLAY_BODY_LEN;

    let body_len = MODE_HEAD_LEN + compressed_seq.len() + 7;
    packets[cursor] = 0;
    packets[cursor + 1] = MODE_ID;
    packets[cursor + 2..cursor + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
    let body = cursor + 4;
    packets[body] = 0; // instance_number
    packets[body + 1] = 1; // mode_index = 1
    packets[body + 2..body + 8].copy_from_slice(b"part_z");
    packets[body + 14] = wire::ColorScheme::Mono as u8;
    packets[body + 15] = 1; // passes = 1
    let seq_len_flagged = (compressed_seq.len() as u16) | (wire::OD_MODE_SEQ_COMPRESSED as u16);
    packets[body + 35..body + 37].copy_from_slice(&seq_len_flagged.to_le_bytes());
    packets[body + MODE_HEAD_LEN..body + MODE_HEAD_LEN + compressed_seq.len()]
        .copy_from_slice(&compressed_seq);
    let ext = body + MODE_HEAD_LEN + compressed_seq.len();
    packets[ext] = 1; // v1 extension
    packets[ext + 1] = wire::OD_DRIVE_MODE_FLAG_AREA as u8;
    packets[ext + 6] = 8; // 8-pixel rectangle alignment
    cursor += 4 + body_len;

    let mut cfg_buf = vec![0u8; cursor + 16];
    let cfg_len = encode_config(&packets[..cursor], &mut cfg_buf).unwrap();
    let env = FlexEnvelope::parse_validated(&cfg_buf[..cfg_len]).unwrap();

    // Without scratch (`None`), compressed sequence stays explicitly uninspected without error.
    let uninspected = ConfiguredDriveMode::from_flex_with_decoder(&env, 0, 1, &mut inf, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        uninspected.rectangle_support(),
        RectangleModeSupport::CompressedSequenceUninspected
    );

    // With 1024 B scratch, BoundedZlibInflater decodes the >512 B-distance sequence cleanly!
    let mut seq_scratch = [0u8; 1024];
    let resolved =
        ConfiguredDriveMode::from_flex_with_decoder(&env, 0, 1, &mut inf, Some(&mut seq_scratch))
            .unwrap()
            .unwrap();
    assert_eq!(
        resolved.rectangle_support(),
        RectangleModeSupport::Supported
    );
    assert!(resolved.sequence_has_window());
    assert_eq!(resolved.image_count(), 2);
    assert!(resolved.requires_old_and_new_planes());
    assert_eq!(resolved.rectangle_alignment(), 8);

    let mut pstate = PartialState::new();
    pstate.record_full_refresh(Some(0xCAFE_BABE));
    let outcome = pstate
        .plan_rectangle_with_decoder(
            &env,
            0,
            1,
            rect(16, 8, 64, 32),
            &mut inf,
            Some(&mut seq_scratch),
        )
        .unwrap();
    assert_eq!(
        outcome,
        PartialOutcome::RectangleSupported {
            old_etag: 0xCAFE_BABE,
            mode_index: 1,
        }
    );

    // Immediately reuse the SAME BoundedZlibInflater for a 512 B-window zlib image upload
    // and confirm CINFO=1 enforcement (dist=513 rejected) was NOT weakened by raw_mode!
    let img = [0x5Au8; 600];
    let z_img = encode_fixed_deflate(&img, 512, true);
    inf.begin(img.len() as u32).unwrap();
    let mut img_out = [0u8; 600];
    let step = inf.push_chunk(&z_img, &mut img_out).unwrap();
    assert_eq!(step.produced, 600);
    assert_eq!(&img_out[..], &img[..]);
    assert_eq!(inf.finish_chunk(&mut img_out), Ok(0));
}

const fn rect(x: u16, y: u16, w: u16, h: u16) -> PartialRect {
    PartialRect { x, y, w, h }
}

#[test]
fn od103_copy_accounting_ring_wrap_and_cross_connection_isolation_direct_and_pipe() {
    // 6 rows of 400-byte Spectra-6 packed data (2,400 B) so 400 B DMA stripes wrap the 512 B ring!
    let mut expected_frame = vec![0u8; 2400];
    for (i, slot) in expected_frame.iter_mut().enumerate() {
        *slot = ((i * 53 + (i / 400) * 19 + 7) & 0xFF) as u8;
    }
    let compressed = encode_fixed_deflate(&expected_frame, 512, true);

    // --- 1. Direct async path: inline START payload + DATA chunks + 400 B Spectra-6 stripe ---
    let mut drx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 800,
        panel_height: 6,
        expected_frame_bytes: expected_frame.len() as u32,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: false,
        initial_etag: Some(0x1111_2222),
    })
    .unwrap();
    let mut dinf = CountingInflater::new();
    let mut reply_buf = [0u8; 32];
    let mut dma_stripe = [0u8; 400]; // One 800px Spectra-6 row (400 B), wrapping the 512 B ring!

    let mut host_direct = DirectTransfer::new();
    let mut tx_frame = [0u8; 244];
    let inline_consumed = compressed.len().min(180);
    let start_len = host_direct
        .start_direct(
            Some(expected_frame.len() as u32),
            &compressed[..inline_consumed],
            &mut tx_frame,
        )
        .unwrap();

    let mut delivered_direct = Vec::with_capacity(expected_frame.len());
    let (start_out, init_off) = drx
        .begin_start_header(&tx_frame[..start_len], &mut dinf, &mut reply_buf)
        .unwrap();
    assert!(matches!(
        start_out.event,
        DirectReceiveEvent::Started {
            expected_bytes: 2400,
            ..
        }
    ));
    block_on(drx.feed_initial_drive_data_async(
        &tx_frame[init_off..start_len],
        &mut dinf,
        &mut dma_stripe,
        async |offset, span| {
            assert_eq!(offset as usize, delivered_direct.len());
            assert!(span.len() <= 400);
            delivered_direct.extend_from_slice(span);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert_eq!(
        host_direct
            .handle_frame(&reply_buf[..start_out.reply_len])
            .unwrap(),
        DirectEvent::Started
    );

    let mut cursor = inline_consumed;
    while cursor < compressed.len() {
        let end = (cursor + 180).min(compressed.len());
        let data_len = host_direct
            .encode_data(&compressed[cursor..end], &mut tx_frame)
            .unwrap();
        let out = block_on(drx.handle_frame_async(
            &tx_frame[..data_len],
            &mut dinf,
            &mut reply_buf,
            &mut dma_stripe,
            async |offset, span| {
                assert_eq!(offset as usize, delivered_direct.len());
                assert!(span.len() <= 400);
                delivered_direct.extend_from_slice(span);
                Ok::<(), ()>(())
            },
        ))
        .unwrap();
        assert!(matches!(out.event, DirectReceiveEvent::DataWritten { .. }));
        assert_eq!(
            host_direct
                .handle_frame(&reply_buf[..out.reply_len])
                .unwrap(),
            DirectEvent::DataAcked
        );
        cursor = end;
    }

    let end_len = host_direct
        .encode_end(DirectRefreshMode::Full, Some(0x3333_4444), &mut tx_frame)
        .unwrap();
    let end_out = block_on(drx.handle_frame_async(
        &tx_frame[..end_len],
        &mut dinf,
        &mut reply_buf,
        &mut dma_stripe,
        async |offset, span| {
            assert_eq!(offset as usize, delivered_direct.len());
            delivered_direct.extend_from_slice(span);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(
        end_out.event,
        DirectReceiveEvent::RefreshRequested {
            pending_etag: Some(0x3333_4444),
            ..
        }
    ));
    assert_eq!(delivered_direct, expected_frame);
    // Zero extra ingress copies: exact compressed byte count borrowed once, exact decoded bytes emitted!
    assert_eq!(dinf.compressed_bytes_borrowed, compressed.len());
    assert_eq!(dinf.stripe_bytes_emitted, expected_frame.len());
    drx.complete_refresh(true, &mut reply_buf).unwrap();
    assert_eq!(drx.committed_etag(), Some(0x3333_4444));

    // --- 2. Corrupt Adler-32 trailer invalidates staged RAM, prevents refresh, preserves ETag,
    //        and reset() isolates subsequent connection (`OD-102` / `OD-103`) ---
    drx.reset();
    dinf.reset();
    assert_eq!(drx.phase(), DirectReceivePhase::Idle);
    assert_eq!(drx.committed_etag(), Some(0x3333_4444));

    let mut bad_zlib = compressed.clone();
    let last_idx = bad_zlib.len() - 1;
    bad_zlib[last_idx] ^= 0x01;

    let mut bad_host = DirectTransfer::new();
    let b_inline = bad_zlib.len().min(180);
    let b_start_len = bad_host
        .start_direct(
            Some(expected_frame.len() as u32),
            &bad_zlib[..b_inline],
            &mut tx_frame,
        )
        .unwrap();
    let b_s = block_on(drx.handle_frame_async(
        &tx_frame[..b_start_len],
        &mut dinf,
        &mut reply_buf,
        &mut dma_stripe,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    let mut saw_corrupt_reject = matches!(
        b_s.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::InflateFailed
        }
    );
    if !saw_corrupt_reject {
        assert_eq!(
            bad_host.handle_frame(&reply_buf[..b_s.reply_len]).unwrap(),
            DirectEvent::Started
        );
        let mut b_cur = b_inline;
        while b_cur < bad_zlib.len() {
            let end = (b_cur + 180).min(bad_zlib.len());
            let d_len = bad_host
                .encode_data(&bad_zlib[b_cur..end], &mut tx_frame)
                .unwrap();
            let res = block_on(drx.handle_frame_async(
                &tx_frame[..d_len],
                &mut dinf,
                &mut reply_buf,
                &mut dma_stripe,
                async |_, _| Ok::<(), ()>(()),
            ))
            .unwrap();
            if let DirectReceiveEvent::Rejected { reason } = res.event {
                assert_eq!(reason, DirectReceiveReject::InflateFailed);
                saw_corrupt_reject = true;
                break;
            }
            assert_eq!(
                bad_host.handle_frame(&reply_buf[..res.reply_len]).unwrap(),
                DirectEvent::DataAcked
            );
            b_cur = end;
        }
    }
    assert!(
        saw_corrupt_reject,
        "bad Adler-32 trailer must reject before refresh"
    );
    assert_eq!(drx.phase(), DirectReceivePhase::Failed);
    assert_eq!(
        drx.committed_etag(),
        None,
        "failed checksum after admitted START must invalidate prior baseline (OD-203 R02)"
    );

    // --- 3. Pipe Selective-Repeat out-of-order + duplicate deduplication + abort/reset isolation ---
    let mut prx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 800,
        panel_height: 6,
        expected_frame_bytes: expected_frame.len() as u32,
        max_window: 4,
        max_ack_every: 2,
        max_frame: 128,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: false,
        initial_etag: Some(0x3333_4444),
    })
    .unwrap();
    let mut pinf = CountingInflater::new();
    // 4-slot Selective Repeat reorder ring (`max_window=4 * (max_frame=128 - 3) = 500 B`).
    let mut sr_reorder = vec![0u8; 4 * (128 - 3)];

    // Connection A starts, delivers 1 packet, then aborts mid-stream (simulating disconnect).
    let mut host_a = PipeTransfer::new();
    let a_start_n = host_a
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 2,
                client_max_frame: 128,
                total_size: expected_frame.len() as u32,
                partial: None,
            },
            &mut tx_frame,
        )
        .unwrap();
    let a_s = block_on(prx.handle_frame_async(
        &tx_frame[..a_start_n],
        &mut pinf,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    let PipeEvent::Negotiated(_) = host_a.handle_frame(&reply_buf[..a_s.reply_len]).unwrap() else {
        panic!("expected Negotiated");
    };
    let (_, a_d0) = host_a
        .next_data_frame(&compressed[..32], &mut tx_frame)
        .unwrap();
    let _ = block_on(prx.handle_frame_async(
        &tx_frame[..a_d0],
        &mut pinf,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    assert!(pinf.inner.is_active());

    // Disconnect / generation bump resets receiver and inflater cleanly and invalidates baseline (`OD-203` `R02`):
    prx.reset();
    pinf.reset();
    assert_eq!(prx.phase(), PipeReceivePhase::Idle);
    assert!(!pinf.inner.is_active());
    assert_eq!(prx.committed_etag(), None);

    // Connection B transfers the full compressed frame with out-of-order + duplicate packets!
    let mut pinf_b = CountingInflater::new();
    let mut host_b = PipeTransfer::new();
    let b_start_n = host_b
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 2,
                client_max_frame: 128,
                total_size: expected_frame.len() as u32,
                partial: None,
            },
            &mut tx_frame,
        )
        .unwrap();
    let b_s = block_on(prx.handle_frame_async(
        &tx_frame[..b_start_n],
        &mut pinf_b,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    let PipeEvent::Negotiated(neg) = host_b.handle_frame(&reply_buf[..b_s.reply_len]).unwrap()
    else {
        panic!("expected Negotiated");
    };
    // Ensure multi-packet streaming so OOO + duplicate delivery exercises SR slots:
    let max_data = ((neg.max_frame as usize) - 3).min(48);

    let mut first_window = Vec::new();
    for chunk in compressed.chunks(max_data).take(neg.max_window as usize) {
        let mut pkt = vec![0u8; chunk.len() + 3];
        let (_idx, len) = host_b.next_data_frame(chunk, &mut pkt).unwrap();
        pkt.truncate(len);
        first_window.push(pkt);
    }
    assert!(first_window.len() >= 3);

    let mut delivered_pipe = Vec::with_capacity(expected_frame.len());

    // Out-of-order pkt 1 -> buffered once in SR ring, 0 bytes fed to inflater yet!
    let r1 = block_on(prx.handle_frame_async(
        &first_window[1],
        &mut pinf_b,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |_, span| {
            delivered_pipe.extend_from_slice(span);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(
        r1.event,
        PipeReceiveEvent::DataAccepted {
            delivered_bytes: 0,
            buffered_ooo: true,
            ..
        }
    ));
    assert_eq!(pinf_b.compressed_bytes_borrowed, 0);

    // Duplicate pkt 1 -> deduplicated, 0 bytes fed to inflater!
    let r1_dup = block_on(prx.handle_frame_async(
        &first_window[1],
        &mut pinf_b,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |_, span| {
            delivered_pipe.extend_from_slice(span);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(
        r1_dup.event,
        PipeReceiveEvent::DataAccepted {
            delivered_bytes: 0,
            duplicate_or_stale: true,
            ..
        }
    ));
    assert_eq!(pinf_b.compressed_bytes_borrowed, 0);

    // Hole-fill pkt 0 -> drains pkt 0 (zero-copy from ingress) AND pkt 1 (from SR slot) contiguously once!
    let r0 = block_on(prx.handle_frame_async(
        &first_window[0],
        &mut pinf_b,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |off, span| {
            assert_eq!(off as usize, delivered_pipe.len());
            delivered_pipe.extend_from_slice(span);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    if r0.reply_len > 0 {
        let _ = host_b.handle_frame(&reply_buf[..r0.reply_len]).unwrap();
    }
    for pkt in &first_window[2..] {
        let rk = block_on(prx.handle_frame_async(
            pkt,
            &mut pinf_b,
            &mut sr_reorder,
            &mut reply_buf,
            &mut dma_stripe,
            async |off, span| {
                assert_eq!(off as usize, delivered_pipe.len());
                delivered_pipe.extend_from_slice(span);
                Ok::<(), ()>(())
            },
        ))
        .unwrap();
        if rk.reply_len > 0 {
            let _ = host_b.handle_frame(&reply_buf[..rk.reply_len]).unwrap();
        }
    }

    let already_sent = first_window.len() * max_data;
    if already_sent < compressed.len() {
        for chunk in compressed[already_sent..].chunks(max_data) {
            let (_idx, len) = host_b.next_data_frame(chunk, &mut tx_frame).unwrap();
            let out = block_on(prx.handle_frame_async(
                &tx_frame[..len],
                &mut pinf_b,
                &mut sr_reorder,
                &mut reply_buf,
                &mut dma_stripe,
                async |off, span| {
                    assert_eq!(off as usize, delivered_pipe.len());
                    delivered_pipe.extend_from_slice(span);
                    Ok::<(), ()>(())
                },
            ))
            .unwrap();
            if out.reply_len > 0 {
                let _ = host_b.handle_frame(&reply_buf[..out.reply_len]).unwrap();
            }
        }
    }

    let p_end_len = host_b
        .encode_end(PipeRefreshMode::Full, Some(0x7777_8888), &mut tx_frame)
        .unwrap();
    let p_end = block_on(prx.handle_frame_async(
        &tx_frame[..p_end_len],
        &mut pinf_b,
        &mut sr_reorder,
        &mut reply_buf,
        &mut dma_stripe,
        async |off, span| {
            assert_eq!(off as usize, delivered_pipe.len());
            delivered_pipe.extend_from_slice(span);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(
        p_end.event,
        PipeReceiveEvent::RefreshRequested {
            pending_etag: Some(0x7777_8888),
            ..
        }
    ));
    assert_eq!(delivered_pipe, expected_frame);
    // Every compressed byte was fed to BoundedZlibInflater EXACTLY once despite OOO + duplicate!
    assert_eq!(pinf_b.compressed_bytes_borrowed, compressed.len());
    assert_eq!(pinf_b.stripe_bytes_emitted, expected_frame.len());
}

#[test]
fn od103_adversarial_tiny_blocks_dist1_expansion_linear_scaling_and_corpus_benchmarks() {
    // 1. Adversarial stream: alternating empty stored blocks, tiny fixed blocks, and max 258-byte
    //    distance-1 RLE expansions delivered 1 byte of input into a 1-byte stalled output sink.
    fn build_adversarial_stream(blocks: usize) -> (Vec<u8>, Vec<u8>) {
        let mut raw = Vec::with_capacity(blocks * 259);
        let mut b = DeflateBuilder::new_zlib_512();
        for idx in 0..blocks {
            // Empty stored block:
            b.write_bits_lsb(0, 1); // BFINAL = 0
            b.write_bits_lsb(0, 2); // Stored
            b.align_byte();
            b.buf.extend_from_slice(&0u16.to_le_bytes());
            b.buf.extend_from_slice(&(!0u16).to_le_bytes());

            // Tiny fixed block emitting 1 seed literal + 258-byte distance-1 RLE expansion:
            let is_last = idx + 1 == blocks;
            b.write_bits_lsb(u32::from(is_last), 1);
            b.write_bits_lsb(1, 2); // Fixed
            let seed = ((idx * 41 + 0x3C) & 0xFF) as u8;
            b.write_fixed_literal(u16::from(seed));
            b.write_fixed_match(258, 1);
            b.write_fixed_literal(256); // EOB
            raw.resize(raw.len() + 259, seed);
        }
        (b.finish_zlib(&raw), raw)
    }

    let mut poll_counts = [0usize; 3];
    for (scale_idx, &blocks) in [4usize, 8, 16].iter().enumerate() {
        let (stream, expected) = build_adversarial_stream(blocks);
        let mut inf = BoundedZlibInflater::new();
        inf.begin(expected.len() as u32).unwrap();
        let mut produced = Vec::with_capacity(expected.len());
        let mut one_out = [0u8; 1];
        let mut polls = 0usize;

        for &in_byte in &stream {
            let mut slice: &[u8] = core::slice::from_ref(&in_byte);
            loop {
                polls += 1;
                let step = inf.push_chunk(slice, &mut one_out).unwrap();
                if !slice.is_empty() {
                    assert!(
                        step.consumed > 0 || step.produced > 0,
                        "non-empty input with non-empty output must make progress"
                    );
                }
                if step.produced > 0 {
                    produced.push(one_out[0]);
                }
                slice = &slice[step.consumed..];
                if step.consumed == 0 && step.produced == 0 {
                    break;
                }
            }
        }
        loop {
            polls += 1;
            let n = inf.finish_chunk(&mut one_out).unwrap();
            if n == 0 {
                break;
            }
            produced.push(one_out[0]);
        }
        assert_eq!(produced, expected);
        // Polls bounded strictly by `2 * input.len() + output.len() + 4` (linear O(in + out))!
        assert!(
            polls <= 2 * stream.len() + expected.len() + 4,
            "non-linear poll growth: {polls} for in={} out={}",
            stream.len(),
            expected.len()
        );
        poll_counts[scale_idx] = polls;
    }
    // Confirm linear scaling: 2x blocks -> ~2x polls (within 2.05x), 4x blocks -> ~4x polls (within 4.10x).
    assert!(
        poll_counts[1] * 100 <= poll_counts[0] * 205,
        "2x adversarial stream scaled superlinearly: {:?}",
        poll_counts
    );
    assert!(
        poll_counts[2] * 100 <= poll_counts[0] * 410,
        "4x adversarial stream scaled superlinearly: {:?}",
        poll_counts
    );

    // 2. Host decode benchmark across the 5 OD-103 data classes (blank, text, dithered,
    //    pseudo-random, photographic gradient) with 400 B Spectra-6 stripe output buffer.
    let len = 8192usize;
    let blank = vec![0xFFu8; len];
    let text: Vec<u8> = b"OpenDisplay 800x480 e-paper tag telemetry: 4150 mV, 22 C, Pipe W=16\n"
        .iter()
        .copied()
        .cycle()
        .take(len)
        .collect();
    let dithered: Vec<u8> = (0..len)
        .map(|i| if (i + (i / 100)) % 2 == 0 { 0xA5 } else { 0x5A })
        .collect();
    let mut rng = 0x9E37_79B9u32;
    let random: Vec<u8> = (0..len)
        .map(|_| {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            (rng & 0xFF) as u8
        })
        .collect();
    let photo: Vec<u8> = (0..len)
        .map(|i| {
            let x = (i % 128) as u32;
            let y = (i / 128) as u32;
            (((x * 3 + y * 5) ^ ((x >> 2) * 7)) & 0xFF) as u8
        })
        .collect();

    for (label, raw) in [
        ("blank", &blank),
        ("text", &text),
        ("dithered", &dithered),
        ("random", &random),
        ("photo", &photo),
    ] {
        let z = encode_fixed_deflate(raw, 512, true);
        let mut inf = BoundedZlibInflater::new();
        let mut stripe = [0u8; 400];
        let mut decoded = Vec::with_capacity(raw.len());
        let t0 = Instant::now();
        inf.begin(raw.len() as u32).unwrap();
        let mut rem = z.as_slice();
        while !rem.is_empty() {
            let step = inf.push_chunk(rem, &mut stripe).unwrap();
            decoded.extend_from_slice(&stripe[..step.produced]);
            rem = &rem[step.consumed..];
            if step.consumed == 0 && step.produced == 0 {
                break;
            }
        }
        loop {
            let n = inf.finish_chunk(&mut stripe).unwrap();
            if n == 0 {
                break;
            }
            decoded.extend_from_slice(&stripe[..n]);
        }
        let elapsed = t0.elapsed();
        assert_eq!(&decoded, raw, "{label}: decoded bytes mismatch");
        assert!(
            elapsed.as_secs() < 2,
            "{label}: decode took unexpectedly long ({elapsed:?})"
        );
    }
}
