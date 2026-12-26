use super::*;

#[test]
fn unconditional_wide_and_default_lut_helpers_agree_across_fixed_tables_and_invalid_codes() {
    let (ll_counts, ll_syms) = build_fixed_litlen_canonical();
    let wide_ll = build_wide_litlen_fast(&ll_counts, &ll_syms);
    let def_ll = build_default_litlen_fast(&ll_counts, &ll_syms);

    // Sweep every 10-bit pattern and check Default (<=8b) vs Wide (<=9b for fixed Huffman).
    for pattern in 0..(1u64 << WIDE_LITLEN_FAST_BITS) {
        assert_eq!(
            lookup_wide_litlen_fast(&wide_ll, pattern, 0),
            Ok(FastLookup::Miss)
        );
        assert_eq!(
            lookup_default_litlen_fast(&def_ll, pattern, 0),
            Ok(FastLookup::Miss)
        );

        let wide_10 = lookup_wide_litlen_fast(&wide_ll, pattern, 10);
        let def_10 = lookup_default_litlen_fast(&def_ll, pattern, 10);
        match (def_10, wide_10) {
            (
                Ok(FastLookup::Hit {
                    len: d_len,
                    token: d_tok,
                }),
                Ok(FastLookup::Hit {
                    len: w_len,
                    token: w_tok,
                }),
            ) => {
                assert_eq!(d_len, w_len);
                assert_eq!(d_tok, w_tok);
                // One bit short of required code length must miss cleanly.
                assert_eq!(
                    lookup_wide_litlen_fast(&wide_ll, pattern, w_len - 1),
                    Ok(FastLookup::Miss)
                );
                assert_eq!(
                    lookup_default_litlen_fast(&def_ll, pattern, d_len - 1),
                    Ok(FastLookup::Miss)
                );
            }
            (Ok(FastLookup::Miss), Ok(FastLookup::Hit { len: 9, token })) => {
                // 9-bit fixed literals 144..=255 miss the 8-bit default LUT and hit the 10-bit wide LUT.
                assert!(matches!(token, LitLenToken::Literal(144..=255)));
            }
            (Err(InflateError::CorruptStream), Ok(FastLookup::Miss)) => {
                // Reserved 8-bit fixed codes 286..=287 reject directly in 8-bit default LUT
                // and pack to 0 (Miss -> canonical decode -> CorruptStream) in 10-bit wide LUT.
            }
            other => {
                panic!("unexpected fixed litlen LUT disagreement for {pattern:#x}: {other:?}")
            }
        }
    }

    // Invalid symbols 286..=287 and dist 30..=31 must pack to 0 (miss) and fail token conversion.
    assert_eq!(pack_litlen_fast(286, 8), 0);
    assert_eq!(pack_litlen_fast(287, 8), 0);
    assert_eq!(litlen_token_from_sym(286), Err(InflateError::CorruptStream));
    assert_eq!(pack_dist_fast(30, 5), 0);
    assert_eq!(pack_dist_fast(31, 5), 0);
    assert_eq!(dist_token_from_sym(30), Err(InflateError::CorruptStream));

    // Corrupt wide-LUT kind nibble is rejected fail-closed.
    let mut corrupt_wide = [0u32; WIDE_LITLEN_FAST_SIZE];
    corrupt_wide[0] = 1 | (7 << FAST_KIND_SHIFT);
    assert_eq!(
        lookup_wide_litlen_fast(&corrupt_wide, 0, 8),
        Err(InflateError::CorruptStream)
    );

    let (dist_counts, dist_syms) = build_fixed_dist_canonical();
    let wide_dist = build_wide_dist_fast(&dist_counts, &dist_syms);
    let def_dist = build_default_dist_fast(&dist_counts, &dist_syms);
    for pattern in 0..(1u64 << WIDE_DIST_FAST_BITS) {
        assert_eq!(
            lookup_wide_dist_fast(&wide_dist, pattern, 0),
            FastLookup::Miss
        );
        assert_eq!(
            lookup_default_dist_fast(&def_dist, pattern, 0),
            Ok(FastLookup::Miss)
        );
        let w = lookup_wide_dist_fast(&wide_dist, pattern, 8);
        let d = lookup_default_dist_fast(&def_dist, pattern, 8);
        match (d, w) {
            (
                Ok(FastLookup::Hit { len: dl, token: dt }),
                FastLookup::Hit { len: wl, token: wt },
            ) => {
                assert_eq!(dl, wl);
                assert_eq!(dt, wt);
                assert_eq!(
                    lookup_wide_dist_fast(&wide_dist, pattern, wl - 1),
                    FastLookup::Miss
                );
                assert_eq!(
                    lookup_default_dist_fast(&def_dist, pattern, dl - 1),
                    Ok(FastLookup::Miss)
                );
            }
            (Err(InflateError::CorruptStream), FastLookup::Miss) => {
                // Default 7-bit LUT packs raw symbol 30/31 and rejects via dist_token_from_sym,
                // whereas Wide 8-bit LUT packs 0 -> Miss -> canonical decode -> dist_token_from_sym error.
            }
            other => panic!("unexpected fixed dist LUT result for {pattern:#x}: {other:?}"),
        }
    }
}

#[test]
fn commit_output_skips_dead_history_copies_on_final_chunk_and_raw_mode() {
    // 1. Single-chunk zlib stream (stored block "OpenDisplay" + Adler-32):
    // reaches Phase::Trailer/Finished in one call, so self.ring is never touched!
    let payload = b"OpenDisplay";
    let len = payload.len() as u16;
    let nlen = !len;
    let (s1, s2) = adler32_update_chunked(1, 0, payload);
    let adler = ((u32::from(s2) << 16) | u32::from(s1)).to_be_bytes();

    let mut stream = [0u8; 2 + 5 + 11 + 4];
    stream[0] = 0x18; // CM=8, CINFO=1
    stream[1] = 0x19; // FCHECK: (0x18 << 8 | 0x19) = 6169 = 199 * 31
    stream[2] = 0x01; // BFINAL=1, BTYPE=0 (stored)
    stream[3..5].copy_from_slice(&len.to_le_bytes());
    stream[5..7].copy_from_slice(&nlen.to_le_bytes());
    stream[7..18].copy_from_slice(payload);
    stream[18..22].copy_from_slice(&adler);

    let mut inf = BoundedZlibInflater::default();
    assert!(!inf.is_active());
    inf.begin(payload.len() as u32).unwrap();
    assert!(inf.is_active());
    let mut out = [0u8; 32];
    let step = inf.push_chunk(&stream, &mut out).unwrap();
    assert_eq!(step.consumed, stream.len());
    assert_eq!(step.produced, payload.len());
    assert_eq!(&out[..step.produced], payload);
    assert_eq!(
        inf.ring_pos, 0,
        "final chunk must not copy dead history into ring"
    );
    assert_eq!(inf.ring, [0u8; WINDOW_SIZE]);

    // 2. Multi-chunk output buffer (4 B at a time): intermediate chunks populate ring,
    // final chunk reaching Trailer does not advance ring_pos further.
    inf.begin(payload.len() as u32).unwrap();
    let mut small_out = [0u8; 4];
    let s1 = inf.push_chunk(&stream, &mut small_out).unwrap();
    assert_eq!(s1.produced, 4);
    assert_eq!(inf.ring_pos, 4);
    let s2 = inf
        .push_chunk(&stream[s1.consumed..], &mut small_out)
        .unwrap();
    assert_eq!(s2.produced, 4);
    assert_eq!(inf.ring_pos, 8);
    let s3 = inf
        .push_chunk(&stream[s1.consumed + s2.consumed..], &mut small_out)
        .unwrap();
    assert_eq!(s3.produced, 3);
    assert_eq!(
        inf.ring_pos, 8,
        "final 3-byte chunk entering Trailer must skip dead ring copy"
    );
    assert_eq!(inf.finish_chunk(&mut small_out), Ok(0));

    // 3. Raw DEFLATE (`OD-95` `inflate_raw`) skips both Adler-32 and ring copy.
    let raw_deflate = &stream[2..18];
    let mut inf_raw = BoundedZlibInflater::new();
    let mut raw_out = [0u8; 16];
    let written = inf_raw.inflate_raw(raw_deflate, &mut raw_out).unwrap();
    assert_eq!(written, payload.len());
    assert_eq!(&raw_out[..written], payload);
    assert_eq!(inf_raw.ring_pos, 0);
    assert_eq!(inf_raw.ring, [0u8; WINDOW_SIZE]);
}
