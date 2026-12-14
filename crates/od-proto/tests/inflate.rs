use core::mem::size_of;
use od_proto::direct_receiver::{DirectInflater, InflateError};
use od_proto::inflate::BoundedZlibInflater;

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

fn zlib_header(cmf: u8, flg_base: u8) -> [u8; 2] {
    let base = (u16::from(cmf) << 8) | u16::from(flg_base & 0xE0);
    let rem = base % 31;
    let fcheck = if rem == 0 { 0 } else { (31 - rem) as u8 };
    [cmf, (flg_base & 0xE0) | fcheck]
}

struct BitWriter {
    buf: Vec<u8>,
    bit_buf: u32,
    bit_count: u8,
}

impl BitWriter {
    fn new(cmf: u8) -> Self {
        let hdr = zlib_header(cmf, 0x80);
        Self {
            buf: vec![hdr[0], hdr[1]],
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn write_bits_lsb(&mut self, val: u32, bits: u8) {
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

    fn write_stored_block(&mut self, data: &[u8], bfinal: bool) {
        self.write_bits_lsb(u32::from(bfinal), 1);
        self.write_bits_lsb(0, 2);
        self.align_byte();
        let len = data.len() as u16;
        let nlen = !len;
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(&nlen.to_le_bytes());
        self.buf.extend_from_slice(data);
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

    fn write_fixed_dist(&mut self, dist_sym: u8) {
        self.write_bits_msb(u16::from(dist_sym), 5);
    }

    fn finish(mut self, raw: &[u8]) -> Vec<u8> {
        self.align_byte();
        self.buf.extend_from_slice(&adler32(raw).to_be_bytes());
        self.buf
    }
}

fn inflate_all_chunked(
    stream: &[u8],
    expected_len: u32,
    in_chunk: usize,
    out_chunk: usize,
) -> Result<Vec<u8>, InflateError> {
    let mut inf = BoundedZlibInflater::new();
    inf.begin(expected_len)?;
    let mut out = Vec::new();
    let mut out_buf = vec![0u8; out_chunk];
    for piece in stream.chunks(in_chunk) {
        let mut rem = piece;
        loop {
            let step = inf.push_chunk(rem, &mut out_buf)?;
            out.extend_from_slice(&out_buf[..step.produced]);
            rem = &rem[step.consumed..];
            if step.consumed == 0 && step.produced == 0 {
                break;
            }
            if rem.is_empty() && step.produced < out_buf.len() {
                break;
            }
        }
    }
    loop {
        let n = inf.finish_chunk(&mut out_buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&out_buf[..n]);
    }
    Ok(out)
}

#[test]
fn inflater_size_within_budget() {
    let sz = size_of::<BoundedZlibInflater>();
    #[cfg(feature = "inflate-compact")]
    assert!(sz <= 1600, "compact size {sz} > 1600");
    #[cfg(not(feature = "inflate-compact"))]
    assert!(sz <= 2560, "balanced size {sz} > 2560");
}

#[test]
fn stored_and_mixed_blocks_round_trip() {
    let part1 = b"Hello, ";
    let part2 = b"OpenDisplay!";
    let mut raw = Vec::new();
    raw.extend_from_slice(part1);
    raw.extend_from_slice(part2);

    let mut w = BitWriter::new(0x18); // CM=8, CINFO=1 (512B window)
    w.write_stored_block(part1, false);
    w.write_bits_lsb(1, 1); // bfinal
    w.write_bits_lsb(1, 2); // fixed
    for &b in part2 {
        w.write_fixed_literal(u16::from(b));
    }
    w.write_fixed_literal(256); // EOB
    let stream = w.finish(&raw);

    for (ic, oc) in [(64, 64), (1, 1), (7, 13), (3, 1)] {
        let got = inflate_all_chunked(&stream, raw.len() as u32, ic, oc).unwrap();
        assert_eq!(got, raw);
    }
}

#[test]
fn fixed_block_distances_and_overlapping_rle() {
    // Emit 512 distinct-ish bytes then test distances 1, 256, 257, 511, 512.
    let mut raw = Vec::new();
    for i in 0..512u32 {
        raw.push(((i * 37 + 11) & 0xFF) as u8);
    }

    let mut w = BitWriter::new(0x18);
    w.write_bits_lsb(1, 1); // bfinal
    w.write_bits_lsb(1, 2); // fixed
    for &b in &raw {
        w.write_fixed_literal(u16::from(b));
    }

    // Distance 1, length 10 (overlapping RLE)
    let last = *raw.last().unwrap();
    raw.resize(raw.len() + 10, last);
    w.write_fixed_literal(264); // len 10
    w.write_fixed_dist(0); // dist 1

    // Distance 256 (sym=15, extra=6, base=193 + 63 = 256), len 4
    let base_idx = raw.len();
    for k in 0..4 {
        raw.push(raw[base_idx - 256 + k]);
    }
    w.write_fixed_literal(258); // len 4
    w.write_fixed_dist(15);
    w.write_bits_lsb(63, 6);

    // Distance 257 (sym=16, extra=7, base=257 + 0 = 257), len 3
    let base_idx = raw.len();
    for k in 0..3 {
        raw.push(raw[base_idx - 257 + k]);
    }
    w.write_fixed_literal(257); // len 3
    w.write_fixed_dist(16);
    w.write_bits_lsb(0, 7);

    // Distance 511 (sym=17, extra=7, base=385 + 126 = 511), len 3
    let base_idx = raw.len();
    for k in 0..3 {
        raw.push(raw[base_idx - 511 + k]);
    }
    w.write_fixed_literal(257); // len 3
    w.write_fixed_dist(17);
    w.write_bits_lsb(126, 7);

    // Distance 512 (sym=17, extra=7, base=385 + 127 = 512), len 5
    let base_idx = raw.len();
    for k in 0..5 {
        raw.push(raw[base_idx - 512 + k]);
    }
    w.write_fixed_literal(259); // len 5
    w.write_fixed_dist(17);
    w.write_bits_lsb(127, 7);

    w.write_fixed_literal(256); // EOB
    let stream = w.finish(&raw);

    for (ic, oc) in [(256, 256), (1, 1), (5, 19), (17, 64)] {
        let got = inflate_all_chunked(&stream, raw.len() as u32, ic, oc).unwrap();
        assert_eq!(got, raw);
    }

    // Now test distance 513 (sym=18, extra=8, base=513 + 0) -> must fail!
    let mut w_bad = BitWriter::new(0x18);
    w_bad.write_bits_lsb(1, 1);
    w_bad.write_bits_lsb(1, 2);
    for i in 0..515u32 {
        w_bad.write_fixed_literal((i & 0xFF) as u16);
    }
    w_bad.write_fixed_literal(257);
    w_bad.write_fixed_dist(18);
    w_bad.write_bits_lsb(0, 8);
    w_bad.write_fixed_literal(256);
    let bad_stream = w_bad.finish(&vec![0u8; 518]);
    assert_eq!(
        inflate_all_chunked(&bad_stream, 518, 64, 64),
        Err(InflateError::CorruptStream)
    );
}

#[test]
fn cinfo_limits_and_rejected_headers() {
    // CINFO=2 (0x28) must be rejected.
    let bad_cinfo = zlib_header(0x28, 0x00);
    assert_eq!(
        inflate_all_chunked(&bad_cinfo, 0, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // CM != 8 (0x19) must be rejected.
    let bad_cm = zlib_header(0x19, 0x00);
    assert_eq!(
        inflate_all_chunked(&bad_cm, 0, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // FDICT = 1 (0x20) must be rejected.
    let bad_fdict = zlib_header(0x18, 0x20);
    assert_eq!(
        inflate_all_chunked(&bad_fdict, 0, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // Bad FCHECK must be rejected.
    let mut bad_fcheck = zlib_header(0x18, 0x00);
    bad_fcheck[1] ^= 1;
    assert_eq!(
        inflate_all_chunked(&bad_fcheck, 0, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // CINFO=0 (0x08, 256B window): distance 256 works, 257 fails.
    let mut w_ok = BitWriter::new(0x08);
    w_ok.write_bits_lsb(1, 1);
    w_ok.write_bits_lsb(1, 2);
    let mut raw_ok = vec![0xAAu8; 256];
    for &b in &raw_ok {
        w_ok.write_fixed_literal(u16::from(b));
    }
    raw_ok.extend_from_slice(&[0xAA; 3]);
    w_ok.write_fixed_literal(257); // len 3
    w_ok.write_fixed_dist(15);
    w_ok.write_bits_lsb(63, 6); // dist 256
    w_ok.write_fixed_literal(256);
    let stream_ok = w_ok.finish(&raw_ok);
    assert_eq!(
        inflate_all_chunked(&stream_ok, raw_ok.len() as u32, 32, 32).unwrap(),
        raw_ok
    );

    let mut w_bad = BitWriter::new(0x08);
    w_bad.write_bits_lsb(1, 1);
    w_bad.write_bits_lsb(1, 2);
    for _ in 0..260 {
        w_bad.write_fixed_literal(0xAA);
    }
    w_bad.write_fixed_literal(257);
    w_bad.write_fixed_dist(16);
    w_bad.write_bits_lsb(0, 7); // dist 257 > 256
    w_bad.write_fixed_literal(256);
    let stream_bad = w_bad.finish(&vec![0xAA; 263]);
    assert_eq!(
        inflate_all_chunked(&stream_bad, 263, 32, 32),
        Err(InflateError::CorruptStream)
    );
}

#[test]
fn dynamic_block_with_rle_and_degenerate_trees() {
    // Build a minimal dynamic block:
    // HLIT = 257 (only EOB=256 has len=1, rest=0)
    // HDIST = 1 (dist 0 has len=0 -> empty dist tree)
    // HCLEN = 4 (cl_order: 16,17,18,0 -> symbol 18 len=1, symbol 0 len=1 -> wait: 18 needs 7 bits to repeat 0..=138)
    // Simpler: cl_order[0..4] = [16, 17, 18, 0]. Give sym 18 len=2, sym 0 len=2, sym 8 len=1 (hclen=5 -> 16,17,18,0,8).
    // Lengths: 0..256 = 0 (256 zeros: 18 with 138 + 18 with 118), 256 = 1 (sym 1? Wait: sym 1 is at cl_order[17]!).
    // Even simpler: hclen=18 (all except 15) or hclen=19, give sym 0 len=2, sym 1 len=2, sym 18 len=1 (total weight: 1/4+1/4+1/2 = 1!).
    let mut w = BitWriter::new(0x18);
    w.write_bits_lsb(1, 1); // bfinal
    w.write_bits_lsb(2, 2); // dynamic
    w.write_bits_lsb(0, 5); // HLIT = 257
    w.write_bits_lsb(0, 5); // HDIST = 1
    w.write_bits_lsb(15, 4); // HCLEN = 19

    // CL_ORDER: [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15]
    // Give 18 -> len 1 (code 0), 0 -> len 2 (code 10), 1 -> len 2 (code 11)
    let cl_lens = [0u8, 0, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0];
    for &l in &cl_lens {
        w.write_bits_lsb(u32::from(l), 3);
    }
    // Emit 256 zeros: sym 18 (code 0, 1 bit) + 138 (127 in 7 bits) + sym 18 (code 0, 1 bit) + 118 (107 in 7 bits)
    w.write_bits_msb(0, 1);
    w.write_bits_lsb(127, 7);
    w.write_bits_msb(0, 1);
    w.write_bits_lsb(107, 7);
    // Emit sym 256 len=1: cl sym 1 (code 11, 2 bits)
    w.write_bits_msb(0b11, 2);
    // Emit dist 0 len=0: cl sym 0 (code 10, 2 bits)
    w.write_bits_msb(0b10, 2);
    // Emit EOB (sym 256, code 0, 1 bit)
    w.write_bits_msb(0, 1);
    let stream = w.finish(&[]);

    let got = inflate_all_chunked(&stream, 0, 1, 8).unwrap();
    assert!(got.is_empty());
}

#[test]
fn negative_cases_bad_nlen_btype3_adler_trailing_overflow_and_abort_restart() {
    // 1. BTYPE=3
    let mut w = BitWriter::new(0x18);
    w.write_bits_lsb(1, 1);
    w.write_bits_lsb(3, 2);
    let s = w.finish(&[]);
    assert_eq!(
        inflate_all_chunked(&s, 0, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // 2. Bad NLEN
    let mut bad_nlen = vec![0x18, 0x19, 0x01, 0x04, 0x00, 0x00, 0x00];
    bad_nlen.extend_from_slice(&adler32(&[]).to_be_bytes());
    assert_eq!(
        inflate_all_chunked(&bad_nlen, 0, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // 3. Bad Adler-32
    let mut w = BitWriter::new(0x18);
    w.write_stored_block(b"abc", true);
    let mut bad_adler = w.finish(b"abc");
    let last = bad_adler.len() - 1;
    bad_adler[last] ^= 0xFF;
    assert_eq!(
        inflate_all_chunked(&bad_adler, 3, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // 4. Trailing bytes after trailer
    let mut w = BitWriter::new(0x18);
    w.write_stored_block(b"abc", true);
    let mut trailing = w.finish(b"abc");
    trailing.push(0x00);
    assert_eq!(
        inflate_all_chunked(&trailing, 3, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // 5. Output overflow
    let mut w = BitWriter::new(0x18);
    w.write_stored_block(b"abcd", true);
    let overflow = w.finish(b"abcd");
    assert_eq!(
        inflate_all_chunked(&overflow, 3, 8, 8),
        Err(InflateError::OutputOverflow)
    );

    // 6. Truncated stream
    let trunc = &overflow[..overflow.len() - 2];
    assert_eq!(
        inflate_all_chunked(trunc, 4, 8, 8),
        Err(InflateError::CorruptStream)
    );

    // 7. Abort mid-stream then restart cleanly with no state leakage
    let mut inf = BoundedZlibInflater::new();
    inf.begin(10).unwrap();
    let mut out = [0u8; 8];
    let _ = inf.push_chunk(&overflow[..4], &mut out);
    inf.reset();

    let mut w2 = BitWriter::new(0x18);
    w2.write_stored_block(b"clean", true);
    let clean = w2.finish(b"clean");
    inf.begin(5).unwrap();
    let step = inf.push_chunk(&clean, &mut out).unwrap();
    assert_eq!(&out[..step.produced], b"clean");
    assert_eq!(inf.finish_chunk(&mut out).unwrap(), 0);
}
