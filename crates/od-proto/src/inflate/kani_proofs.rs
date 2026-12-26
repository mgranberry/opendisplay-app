use super::*;

pub(super) fn adler32_update_bytewise(mut s1: u32, mut s2: u32, data: &[u8]) -> (u16, u16) {
    for &b in data {
        s1 += u32::from(b);
        if s1 >= ADLER_MOD {
            s1 -= ADLER_MOD;
        }
        s2 += s1;
        if s2 >= ADLER_MOD {
            s2 -= ADLER_MOD;
        }
    }
    (s1 as u16, s2 as u16)
}

/// Prove that [`copy_in_out`] (including `dist == 1` RLE, non-overlapping `dist >= len`,
/// and doubling overlapping copies `1 < dist < len`) matches byte-by-byte LZ77 semantics
/// and never modifies bytes outside `pos..pos + len`.
#[kani::proof]
#[kani::unwind(10)]
fn prove_copy_in_out_matches_bytewise_lz77_reference() {
    let initial: [u8; 8] = kani::any();
    let pos: usize = kani::any();
    let dist: usize = kani::any();
    let len: usize = kani::any();
    kani::assume(pos >= 1 && pos < initial.len());
    kani::assume(dist >= 1 && dist <= pos);
    kani::assume(len <= initial.len() - pos);

    let mut actual = initial;
    copy_in_out(&mut actual, pos, dist, len);

    let mut expected = initial;
    for i in 0..len {
        expected[pos + i] = expected[pos + i - dist];
    }

    assert_eq!(actual, expected);
    kani::cover!(dist == 1 && len >= 3);
    kani::cover!(dist >= 2 && dist < len);
    kani::cover!(dist >= 2 && dist >= len && len >= 2);
}

/// Prove that [`copy_from_ring_buf`] wraps cleanly across the 512-byte ring boundary
/// for all symbolic `(ring_pos, dist_from_ring_end, dst_len, probe_idx)`.
#[kani::proof]
#[kani::unwind(6)]
fn prove_copy_from_ring_buf_matches_wraparound_reference() {
    let ring_pos: u16 = kani::any();
    let dist: usize = kani::any();
    let dst_len: usize = kani::any();
    kani::assume(usize::from(ring_pos) < WINDOW_SIZE);
    kani::assume(dist >= 1 && dist <= WINDOW_SIZE);
    kani::assume(dst_len >= 1 && dst_len <= 4 && dst_len <= dist);

    let probe_idx: usize = kani::any();
    kani::assume(probe_idx < dst_len);

    let expected_src = (usize::from(ring_pos) + WINDOW_SIZE - dist + probe_idx) & WINDOW_MASK;
    let marker: u8 = kani::any();
    let mut ring = [0u8; WINDOW_SIZE];
    ring[expected_src] = marker;

    let mut dst = [0xAAu8; 4];
    copy_from_ring_buf(&ring, ring_pos, dist, &mut dst[..dst_len]);

    assert_eq!(dst[probe_idx], marker);
    for &untouched in &dst[dst_len..] {
        assert_eq!(untouched, 0xAA);
    }
    let ring_start = (usize::from(ring_pos) + WINDOW_SIZE - dist) & WINDOW_MASK;
    kani::cover!(ring_start + dst_len > WINDOW_SIZE);
    kani::cover!(ring_start + dst_len <= WINDOW_SIZE);
}

/// Prove that [`BitReader`] extracts exact LSB-first bitfields across multiple refills
/// (including unaligned non-zero `self.count`, `ensure() == false`, and byte-aligned reads
/// from both buffered bits and direct input) without losing or shifting bits.
#[kani::proof]
#[kani::unwind(12)]
fn prove_bit_reader_refill_peek_consume_and_align() {
    let bytes: [u8; 7] = kani::any();
    let n1: u8 = kani::any();
    let n2: u8 = kani::any();
    kani::assume((1..=15).contains(&n1));
    kani::assume((1..=15).contains(&n2));

    let mut reader = BitReader::new();
    let mut chunk1: &[u8] = &bytes[..2];
    assert!(reader.ensure(n1, &mut chunk1));
    let v1 = reader.peek(n1);
    reader.consume(n1);

    let had_enough_in_chunk1 = reader.ensure(n2, &mut chunk1);
    let mut chunk2: &[u8] = &bytes[2..];
    let v2 = if !had_enough_in_chunk1 {
        assert!(reader.ensure(n2, &mut chunk2));
        let v = reader.peek(n2);
        reader.consume(n2);
        v
    } else {
        let v = reader.peek(n2);
        reader.consume(n2);
        v
    };
    reader.align_to_byte();
    let next_byte = reader
        .read_aligned_byte(&mut chunk2)
        .expect("at least 1 aligned byte must remain in 7-byte input");

    let mut word = 0u64;
    for (i, &b) in bytes.iter().enumerate() {
        word |= u64::from(b) << (i * 8);
    }
    assert_eq!(u64::from(v1), word & ((1u64 << n1) - 1));
    assert_eq!(u64::from(v2), (word >> n1) & ((1u64 << n2) - 1));
    let aligned_byte_idx = (usize::from(n1) + usize::from(n2)).div_ceil(8);
    assert_eq!(next_byte, bytes[aligned_byte_idx]);

    kani::cover!(!had_enough_in_chunk1 && n1 % 8 != 0);
    kani::cover!(had_enough_in_chunk1 && usize::from(n1) + usize::from(n2) == 16);
}

/// Prove that [`push_ring_buf_sized`] handles empty chunks, wrapping partial chunks
/// (preserving all untouched ring slots), and `data.len() >= N` full-overwrite chunks
/// with exact modular slot placement.
#[kani::proof]
#[kani::unwind(12)]
fn prove_push_ring_buf_writes_exact_wrapped_slot() {
    const N: usize = 8;
    let initial_ring: [u8; N] = kani::any();
    let initial_pos: u16 = kani::any();
    kani::assume(usize::from(initial_pos) < N);
    let chunk: [u8; 10] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= chunk.len());

    let mut ring = initial_ring;
    let mut ring_pos = initial_pos;
    push_ring_buf_sized::<N>(&mut ring, &mut ring_pos, &chunk[..len]);

    if len == 0 {
        assert_eq!(ring_pos, initial_pos);
        assert_eq!(ring, initial_ring);
    } else if len >= N {
        assert_eq!(ring_pos, 0);
        let probe_idx: usize = kani::any();
        kani::assume(probe_idx < N);
        assert_eq!(ring[probe_idx], chunk[len - N + probe_idx]);
    } else {
        let expected_pos = ((usize::from(initial_pos) + len) & (N - 1)) as u16;
        assert_eq!(ring_pos, expected_pos);
        let probe_idx: usize = kani::any();
        kani::assume(probe_idx < N);
        let slot = (usize::from(initial_pos) + probe_idx) & (N - 1);
        if probe_idx < len {
            assert_eq!(ring[slot], chunk[probe_idx]);
        } else {
            assert_eq!(ring[slot], initial_ring[slot]);
        }
    }
    kani::cover!(len == 0);
    kani::cover!(len >= N);
    kani::cover!(len > 0 && len < N && usize::from(initial_pos) + len > N);
}

const FIXED_LITLEN_CANONICAL: ([u16; MAX_BITS + 1], [u16; NUM_LITLEN_SYMS]) =
    build_fixed_litlen_canonical();
const FIXED_LITLEN_DEFAULT_FAST: [u16; DEFAULT_LITLEN_FAST_SIZE] =
    build_default_litlen_fast(&FIXED_LITLEN_CANONICAL.0, &FIXED_LITLEN_CANONICAL.1);
const FIXED_LITLEN_WIDE_FAST: [u32; WIDE_LITLEN_FAST_SIZE] =
    build_wide_litlen_fast(&FIXED_LITLEN_CANONICAL.0, &FIXED_LITLEN_CANONICAL.1);

const FIXED_DIST_CANONICAL: ([u16; MAX_BITS + 1], [u8; NUM_DIST_SYMS]) =
    build_fixed_dist_canonical();
const FIXED_DIST_DEFAULT_FAST: [u8; DEFAULT_DIST_FAST_SIZE] =
    build_default_dist_fast(&FIXED_DIST_CANONICAL.0, &FIXED_DIST_CANONICAL.1);
const FIXED_DIST_WIDE_FAST: [u32; WIDE_DIST_FAST_SIZE] =
    build_wide_dist_fast(&FIXED_DIST_CANONICAL.0, &FIXED_DIST_CANONICAL.1);

/// Independent RFC 1950 Adler-32 reference for small fixed-size payloads in Kani harnesses.
fn ref_adler32<const N: usize>(data: &[u8; N]) -> [u8; 4] {
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    let mut i = 0usize;
    while i < N {
        s1 += u32::from(data[i]);
        if s1 >= 65521 {
            s1 -= 65521;
        }
        s2 += s1;
        if s2 >= 65521 {
            s2 -= 65521;
        }
        i += 1;
    }
    ((s2 << 16) | s1).to_be_bytes()
}

/// Prove RFC 1950 header admission: `(cmf, flg)` is accepted iff
/// `CM == 8 && CINFO <= 1 && FDICT == 0 && ((cmf << 8) | flg) % 31 == 0`,
/// rejecting > 512 B windows up front and setting `max_window == 256 << CINFO`.
#[kani::proof]
#[kani::unwind(6)]
fn prove_rfc1950_header_window_gate() {
    let cmf: u8 = kani::any();
    let flg: u8 = kani::any();

    let cm = cmf & 0x0F;
    let cinfo = cmf >> 4;
    let fdict = flg & 0x20;
    let fcheck_ok = (((u16::from(cmf) << 8) | u16::from(flg)) % 31) == 0;
    let expected_valid = cm == 8 && cinfo <= 1 && fdict == 0 && fcheck_ok;

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(0) else {
        panic!("begin(0) must succeed");
    };
    let hdr = [cmf, flg];
    let res = inf.push_chunk(&hdr, &mut []);

    if expected_valid {
        let Ok(step) = res else {
            panic!("valid RFC 1950 header with CINFO <= 1 must be accepted");
        };
        assert!(step.consumed == 2);
        assert!(step.produced == 0);
        assert!(inf.phase == Phase::BlockHeader);
        assert!(inf.max_window == (256u16 << cinfo));
    } else {
        assert!(matches!(res, Err(InflateError::CorruptStream)));
        assert!(inf.phase == Phase::Uninitialized);
    }

    kani::cover!(expected_valid && cinfo == 0);
    kani::cover!(expected_valid && cinfo == 1);
    kani::cover!(!expected_valid && cm == 8 && cinfo == 2 && fdict == 0 && fcheck_ok);
    kani::cover!(!expected_valid && cm == 8 && cinfo <= 1 && fdict != 0 && fcheck_ok);
    kani::cover!(!expected_valid && cm != 8);
}

/// Prove that any single-bit or multi-byte difference in the 4-byte big-endian
/// Adler-32 trailer is rejected with `CorruptStream` (never `Finished`), while
/// the exact Adler-32 trailer completes cleanly.
#[kani::proof]
#[kani::unwind(10)]
fn prove_adler32_trailer_mismatch_rejected() {
    let payload: [u8; 3] = kani::any();
    let flip_mask: [u8; 4] = kani::any();
    let adler = ref_adler32(&payload);

    let header: [u8; 7] = [
        0x18, 0x19, // CM=8, CINFO=1, FDICT=0, FCHECK=25 (0x1819 % 31 == 0)
        0x01, // BFINAL=1, BTYPE=00 (stored)
        0x03, 0x00, // LEN = 3
        0xFC, 0xFF, // NLEN = !3
    ];
    let body_and_trailer: [u8; 7] = [
        payload[0],
        payload[1],
        payload[2],
        adler[0] ^ flip_mask[0],
        adler[1] ^ flip_mask[1],
        adler[2] ^ flip_mask[2],
        adler[3] ^ flip_mask[3],
    ];

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(3) else {
        panic!("begin(3) must succeed");
    };
    let mut out = [0u8; 3];
    let Ok(hdr_step) = inf.push_chunk(&header, &mut out) else {
        panic!("valid stored-block header must succeed");
    };
    assert!(hdr_step.consumed == 7 && hdr_step.produced == 0);

    let res = inf.push_chunk(&body_and_trailer, &mut out);

    let is_exact = flip_mask[0] == 0 && flip_mask[1] == 0 && flip_mask[2] == 0 && flip_mask[3] == 0;
    if is_exact {
        let Ok(step) = res else {
            panic!("matching Adler-32 trailer must succeed");
        };
        assert!(step.consumed == 7);
        assert!(step.produced == 3);
        assert!(inf.phase == Phase::Finished);
        assert!(out == payload);
        let Ok(rem) = inf.finish_chunk(&mut out) else {
            panic!("finish_chunk after Finished must succeed");
        };
        assert!(rem == 0);
    } else {
        assert!(matches!(res, Err(InflateError::CorruptStream)));
        assert!(inf.phase == Phase::Uninitialized);
    }

    kani::cover!(is_exact);
    kani::cover!(flip_mask[0] == 0 && flip_mask[1] == 0 && flip_mask[2] == 0 && flip_mask[3] == 1);
}

/// Prove 10-bit lookahead equivalence across all 3 literal/length LUT modes
/// (compact canonical-only, default 8-bit `u16` LUT + fallback, wide 10-bit `u32` LUT + fallback)
/// for all `lookahead in 0..1024`, including rejection of illegal fixed codes `286..=287`.
#[kani::proof]
#[kani::unwind(18)]
fn prove_fixed_litlen_10bit_lut_equivalence_all_modes() {
    let lookahead: u16 = kani::any();
    kani::assume(lookahead < WIDE_LITLEN_FAST_SIZE as u16);

    let decode_compact = |val: u16| -> Result<(u8, LitLenToken), InflateError> {
        let mut bits = BitReader {
            buf: u64::from(val),
            count: WIDE_LITLEN_FAST_BITS as u8,
        };
        let mut empty: &[u8] = &[];
        match bits.decode_canonical_u16(
            &FIXED_LITLEN_CANONICAL.0,
            &FIXED_LITLEN_CANONICAL.1,
            &mut empty,
        )? {
            Some(sym) => {
                let len = (WIDE_LITLEN_FAST_BITS as u8) - bits.count;
                Ok((len, litlen_token_from_sym(sym)?))
            }
            None => panic!("10 bits always suffice for fixed litlen codes (max 9 bits)"),
        }
    };

    let decode_default = |val: u16| -> Result<(u8, LitLenToken), InflateError> {
        match lookup_default_litlen_fast(
            &FIXED_LITLEN_DEFAULT_FAST,
            u64::from(val),
            WIDE_LITLEN_FAST_BITS as u8,
        )? {
            FastLookup::Hit { len, token } => Ok((len, token)),
            FastLookup::Miss => decode_compact(val),
        }
    };

    let decode_wide = |val: u16| -> Result<(u8, LitLenToken), InflateError> {
        match lookup_wide_litlen_fast(
            &FIXED_LITLEN_WIDE_FAST,
            u64::from(val),
            WIDE_LITLEN_FAST_BITS as u8,
        )? {
            FastLookup::Hit { len, token } => Ok((len, token)),
            FastLookup::Miss => decode_compact(val),
        }
    };

    let compact_res = decode_compact(lookahead);
    let default_res = decode_default(lookahead);
    let wide_res = decode_wide(lookahead);

    assert!(compact_res == default_res);
    assert!(compact_res == wide_res);

    // Fixed codes 286 (0b1100_0110 -> LSB 0x63) and 287 (0b1100_0111 -> LSB 0xE3) must fail.
    let low8 = (lookahead & 0xFF) as u8;
    if low8 == 0x63 || low8 == 0xE3 {
        assert!(matches!(compact_res, Err(InflateError::CorruptStream)));
        assert!(matches!(default_res, Err(InflateError::CorruptStream)));
        assert!(matches!(wide_res, Err(InflateError::CorruptStream)));
    }

    kani::cover!(matches!(compact_res, Ok((7, LitLenToken::Eob))));
    kani::cover!(matches!(compact_res, Ok((8, LitLenToken::Literal(_)))));
    kani::cover!(matches!(compact_res, Ok((9, LitLenToken::Literal(_)))));
    kani::cover!(matches!(compact_res, Ok((_, LitLenToken::Length { .. }))));
    kani::cover!(low8 == 0x63);
    kani::cover!(low8 == 0xE3);
}

/// Prove 8-bit lookahead equivalence across all 3 distance LUT modes
/// (compact canonical-only, default 7-bit `u8` LUT + fallback, wide 8-bit `u32` LUT + fallback)
/// for all `lookahead in 0..256`, including rejection of illegal fixed distance codes `30..=31`.
#[kani::proof]
#[kani::unwind(18)]
fn prove_fixed_dist_8bit_lut_equivalence_all_modes() {
    let lookahead: u16 = kani::any();
    kani::assume(lookahead < WIDE_DIST_FAST_SIZE as u16);

    let decode_compact = |val: u16| -> Result<(u8, DistToken), InflateError> {
        let mut bits = BitReader {
            buf: u64::from(val),
            count: WIDE_DIST_FAST_BITS as u8,
        };
        let mut empty: &[u8] = &[];
        match bits.decode_canonical_u8(
            &FIXED_DIST_CANONICAL.0,
            &FIXED_DIST_CANONICAL.1,
            MAX_BITS as u8,
            &mut empty,
        )? {
            Some(sym) => {
                let len = (WIDE_DIST_FAST_BITS as u8) - bits.count;
                Ok((len, dist_token_from_sym(sym)?))
            }
            None => panic!("8 bits always suffice for fixed distance codes (5 bits)"),
        }
    };

    let decode_default = |val: u16| -> Result<(u8, DistToken), InflateError> {
        match lookup_default_dist_fast(
            &FIXED_DIST_DEFAULT_FAST,
            u64::from(val),
            WIDE_DIST_FAST_BITS as u8,
        )? {
            FastLookup::Hit { len, token } => Ok((len, token)),
            FastLookup::Miss => decode_compact(val),
        }
    };

    let decode_wide = |val: u16| -> Result<(u8, DistToken), InflateError> {
        match lookup_wide_dist_fast(
            &FIXED_DIST_WIDE_FAST,
            u64::from(val),
            WIDE_DIST_FAST_BITS as u8,
        ) {
            FastLookup::Hit { len, token } => Ok((len, token)),
            FastLookup::Miss => decode_compact(val),
        }
    };

    let compact_res = decode_compact(lookahead);
    let default_res = decode_default(lookahead);
    let wide_res = decode_wide(lookahead);

    assert!(compact_res == default_res);
    assert!(compact_res == wide_res);

    // Fixed distance codes 30 (0b11110 -> LSB 0b01111 = 0x0F) and 31 (0b11111 -> LSB 0x1F) must fail.
    let low5 = (lookahead & 0x1F) as u8;
    if low5 == 0x0F || low5 == 0x1F {
        assert!(matches!(compact_res, Err(InflateError::CorruptStream)));
        assert!(matches!(default_res, Err(InflateError::CorruptStream)));
        assert!(matches!(wide_res, Err(InflateError::CorruptStream)));
    }

    kani::cover!(matches!(
        compact_res,
        Ok((
            5,
            DistToken {
                base: 1,
                extra_bits: 0
            }
        ))
    ));
    kani::cover!(low5 == 0x0F);
    kani::cover!(low5 == 0x1F);
}

fn verify_stored_split<const BODY_CUT: usize>(payload: [u8; 6]) {
    let header: [u8; 7] = [
        0x18, 0x19, // CM=8, CINFO=1, FCHECK valid
        0x01, // BFINAL=1, BTYPE=00
        0x06, 0x00, // LEN = 6
        0xF9, 0xFF, // NLEN = !6
    ];
    let adler = ref_adler32(&payload);
    let body_and_trailer: [u8; 10] = [
        payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], adler[0], adler[1],
        adler[2], adler[3],
    ];

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(6) else {
        panic!("begin(6) must succeed");
    };
    let mut out = [0u8; 6];

    // Split header mid-LEN/NLEN (bytes 0..4 and 4..7) to prove header reassembly.
    let Ok(h1) = inf.push_chunk(&header[..4], &mut out) else {
        panic!("first header chunk must succeed");
    };
    assert!(h1.consumed == 4 && h1.produced == 0);
    let Ok(h2) = inf.push_chunk(&header[4..], &mut out) else {
        panic!("second header chunk must succeed");
    };
    assert!(h2.consumed == 3 && h2.produced == 0);
    assert!(inf.phase == Phase::StoredData);

    let Ok(b1) = inf.push_chunk(&body_and_trailer[..BODY_CUT], &mut out) else {
        panic!("first body/trailer chunk must succeed");
    };
    assert!(b1.consumed == BODY_CUT && b1.produced <= 6);

    let Ok(b2) = inf.push_chunk(&body_and_trailer[BODY_CUT..], &mut out[b1.produced..]) else {
        panic!("second body/trailer chunk must succeed");
    };
    assert!(b2.consumed == 10 - BODY_CUT);
    assert!(b1.produced + b2.produced == 6);
    assert!(inf.phase == Phase::Finished);
    assert!(out == payload);

    let Ok(rem) = inf.finish_chunk(&mut out) else {
        panic!("finish_chunk after Finished must succeed");
    };
    assert!(rem == 0);
}

/// Prove that a valid `BFINAL=1, BTYPE=00` stored block over symbolic `[u8; 6]`
/// split mid-header (`4 + 3`) and mid-payload (`3 + 7`) recovers exact payload bytes.
#[kani::proof]
#[kani::unwind(8)]
fn prove_stored_block_split_mid_payload_round_trip() {
    let payload: [u8; 6] = kani::any();
    verify_stored_split::<3>(payload);
    kani::cover!(payload[0] == 0 && payload[5] == 0);
    kani::cover!(payload[0] != payload[5]);
}

/// Prove that a valid `BFINAL=1, BTYPE=00` stored block over symbolic `[u8; 6]`
/// split mid-header (`4 + 3`) and mid-Adler-32 trailer (`8 + 2`) recovers exact payload bytes.
#[kani::proof]
#[kani::unwind(8)]
fn prove_stored_block_split_mid_trailer_round_trip() {
    let payload: [u8; 6] = kani::any();
    verify_stored_split::<8>(payload);
    kani::cover!(payload[0] == 0 && payload[5] == 0);
    kani::cover!(payload[0] != payload[5]);
}

/// Prove that any stored block (`BTYPE=00`) with `LEN != !NLEN` fails closed
/// with `CorruptStream`.
#[kani::proof]
#[kani::unwind(2)]
fn prove_stored_block_bad_nlen_rejected() {
    let len: u16 = kani::any();
    let nlen: u16 = kani::any();
    kani::assume(len != !nlen);
    let len_le = len.to_le_bytes();
    let nlen_le = nlen.to_le_bytes();

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(16) else {
        panic!("begin(16) must succeed");
    };
    inf.phase = Phase::StoredHeader;
    let mut out = [0u8; 8];

    let res = inf.push_chunk(&[len_le[0], len_le[1], nlen_le[0], nlen_le[1]], &mut out);
    assert!(matches!(res, Err(InflateError::CorruptStream)));
    assert!(inf.phase == Phase::Uninitialized);
    kani::cover!(len == 0 && nlen == 0);
    kani::cover!(len == u16::MAX && nlen == u16::MAX);
    kani::cover!(len != 0 && nlen == ((!len) ^ 1));
}

/// Prove that reserved `BTYPE == 0b11` after a valid zlib header is unconditionally
/// rejected with `CorruptStream`.
#[kani::proof]
#[kani::unwind(4)]
fn prove_btype3_rejected() {
    let bfinal: bool = kani::any();
    let pad_hi: u8 = kani::any();
    let btype3_byte = u8::from(bfinal) | (0b11 << 1) | (pad_hi & 0xF8);

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(8) else {
        panic!("begin(8) must succeed");
    };
    let mut out = [0u8; 8];
    let res = inf.push_chunk(&[0x18, 0x19, btype3_byte], &mut out);
    assert!(matches!(res, Err(InflateError::CorruptStream)));
    assert!(inf.phase == Phase::Uninitialized);
    kani::cover!(bfinal);
    kani::cover!(!bfinal);
}

fn verify_invalid_distance(dist_sym: u8, emitted: u32, expected: u32) {
    // Loop-free 5-bit reversal so tight unwind(3) covers DecodeDist -> DecodeDistExtra.
    let d = u32::from(dist_sym);
    let dist_rev = ((d & 1) << 4) | ((d & 2) << 2) | (d & 4) | ((d & 8) >> 2) | ((d & 16) >> 4);
    // 4 bytes so BitReader::refill takes a single 32-bit word iteration.
    let dw = dist_rev.to_le_bytes();

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(expected) else {
        panic!("begin must succeed");
    };
    inf.phase = Phase::DecodeDist;
    inf.tables = BlockTables::Fixed;
    inf.max_window = WINDOW_SIZE as u16;
    inf.pending_match_len = 3;
    inf.emitted = emitted;
    let mut out = [0u8; 8];

    let res = inf.push_chunk(&dw, &mut out);
    assert!(matches!(res, Err(InflateError::CorruptStream)));
    assert!(inf.phase == Phase::Uninitialized);
}

/// Prove that any valid distance symbol (`0..30`) when `total_out == 0` (`dist > total_out`)
/// is unconditionally rejected with `CorruptStream`.
#[kani::proof]
#[kani::unwind(3)]
fn prove_dist_exceeds_total_out_rejected() {
    let dist_sym: u8 = kani::any();
    kani::assume(dist_sym < 30);
    verify_invalid_distance(dist_sym, 0, 8);
    kani::cover!(dist_sym == 0);
    kani::cover!(dist_sym == 29);
}

/// Prove that any distance symbol with `DIST_BASE > 512` (`18..30`) is unconditionally
/// rejected with `CorruptStream` under `CINFO=1` even when `emitted >= 512`.
#[kani::proof]
#[kani::unwind(3)]
fn prove_dist_exceeds_512_window_rejected() {
    let dist_sym: u8 = kani::any();
    kani::assume((18..30).contains(&dist_sym));
    verify_invalid_distance(dist_sym, 512, 600);
    kani::cover!(dist_sym == 18);
    kani::cover!(dist_sym == 29);
}

/// Prove bounded malformed-stream total-function safety: arbitrary symbolic
/// `[u8; 3]` input (header + stored/dynamic/reserved block header) and symbolic
/// output slice length `0..=8` never panic or index out of bounds, and any `Ok`
/// result satisfies `consumed <= input.len()` and `produced <= out_len`.
#[kani::proof]
#[kani::unwind(4)]
fn prove_malformed_stream_bounded_no_panic_or_oob() {
    let input: [u8; 3] = kani::any();
    // Fixed-Huffman bit-by-bit decode on arbitrary bytes is proved separately in
    // `prove_malformed_fixed_decode_no_panic_or_oob` (which needs unwind(17) for 15-bit canonical loop).
    kani::assume(((input[2] >> 1) & 3) != BTYPE_FIXED);
    let out_len: usize = kani::any();
    kani::assume(out_len <= 8);
    let expected: u32 = kani::any();
    kani::assume(expected <= 16);

    let mut inf = BoundedZlibInflater::new();
    let Ok(()) = inf.begin(expected) else {
        panic!("begin must succeed");
    };
    let mut out = [0u8; 8];
    let res = inf.push_chunk(&input, &mut out[..out_len]);
    if let Ok(step) = res {
        assert!(step.consumed <= input.len());
        assert!(step.produced <= out_len);
    }
    kani::cover!(res.is_ok());
    kani::cover!(matches!(res, Err(InflateError::CorruptStream)));
}

/// Prove that fixed-Huffman literal/length and distance decoding never panics or
/// indexes out of bounds on arbitrary symbolic input bytes (both 1-byte truncated
/// and 2-byte complete slices).
#[kani::proof]
#[kani::unwind(17)]
fn prove_malformed_fixed_decode_no_panic_or_oob() {
    let raw: [u8; 2] = kani::any();
    let mut input: &[u8] = &raw;
    let mut bits = BitReader::new();
    let litlen_res = decode_litlen_from_table(&FIXED_LITLEN, &mut bits, &mut input);
    assert!(input.len() <= 2);

    let mut short: &[u8] = &raw[..1];
    let mut bits_short = BitReader::new();
    let short_res = decode_litlen_from_table(&FIXED_LITLEN, &mut bits_short, &mut short);
    assert!(short.len() <= 1);

    let mut input2: &[u8] = &raw;
    let mut bits2 = BitReader::new();
    let dist_res = decode_dist_from_table(&FIXED_DIST, &mut bits2, &mut input2);
    assert!(input2.len() <= 2);

    kani::cover!(matches!(litlen_res, Ok(Some(LitLenToken::Eob))));
    kani::cover!(matches!(litlen_res, Err(InflateError::CorruptStream)));
    kani::cover!(matches!(short_res, Ok(None)));
    kani::cover!(matches!(dist_res, Ok(Some(_))));
    kani::cover!(matches!(dist_res, Err(InflateError::CorruptStream)));
}

/// Prove that `validate_tree_lengths` never panics or overflows on arbitrary
/// symbolic code-length slices (covering over-subscribed, incomplete, and > MAX_BITS).
#[kani::proof]
#[kani::unwind(12)]
fn prove_malformed_tree_lengths_no_panic_or_oob() {
    let lengths: [u8; 8] = kani::any();
    let allow_empty: bool = kani::any();
    let res = validate_tree_lengths(&lengths, MAX_CL_BITS, allow_empty);
    if let Ok(used) = res {
        assert!(usize::from(used) <= lengths.len());
    }
    kani::cover!(res.is_ok());
    kani::cover!(matches!(res, Err(InflateError::CorruptStream)));
}

/// Prove that the production 16x-unrolled `adler32_update_chunked` matches
/// exact bytewise RFC 1950 Adler-32 across a 16-byte block + 2 remainder bytes.
#[kani::proof]
#[kani::unwind(20)]
fn prove_adler32_chunked_matches_bytewise() {
    let data: [u8; 18] = kani::any();
    let chunked = adler32_update_chunked(1, 0, &data);
    let bytewise = adler32_update_bytewise(1, 0, &data);
    assert!(chunked == bytewise);
    kani::cover!(data[0] == 0 && data[17] == 0);
    kani::cover!(data[0] == 0xFF && data[17] == 0xFF);
}
