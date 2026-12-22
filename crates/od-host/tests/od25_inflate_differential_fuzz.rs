//! Deterministic multi-seed differential fuzzing oracle (`OD-25` / Proof Roadmap P3.5):
//! `ZlibRsEncoder` (`CINFO=1`, 512-byte window) -> `od_proto::inflate::BoundedZlibInflater`.
//!
//! Run across all four `od-proto` inflate feature modes:
//! - default (8-bit lit/len + 7-bit dist fast LUT)
//! - `--features od-proto/inflate-compact`
//! - `--features od-proto/inflate-wide-lut`
//! - `--features od-proto/inflate-fastloop`

use std::fs;
use std::path::PathBuf;

use od_host::zlib::ZlibRsEncoder;
use od_proto::compress::{EncodeStatus, ZlibEncoder};
use od_proto::direct_receiver::{DirectInflater, InflateError};
use od_proto::inflate::BoundedZlibInflater;

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 24) as u8
    }
}

fn encode_512(raw: &[u8]) -> Vec<u8> {
    let mut enc = ZlibRsEncoder::new();
    let mut out = Vec::new();
    let mut scratch = [0u8; 4096];
    let mut rem = raw;
    loop {
        let p = enc.encode(rem, &mut scratch, true).expect("zlib-rs encode");
        out.extend_from_slice(&scratch[..p.written]);
        rem = &rem[p.consumed..];
        if p.status == EncodeStatus::Finished {
            break;
        }
    }
    // Verify RFC 1950 header invariants: CM=8, CINFO<=1, FDICT=0, FCHECK%31==0.
    assert!(out.len() >= 6, "valid zlib stream must be >= 6 bytes");
    let cmf = out[0];
    let flg = out[1];
    assert_eq!(cmf & 0x0F, 8, "CM must be 8 (DEFLATE)");
    assert!((cmf >> 4) <= 1, "CINFO must be <= 1 (512-byte window)");
    assert_eq!(flg & 0x20, 0, "FDICT must be 0");
    assert_eq!(
        ((u16::from(cmf) << 8) | u16::from(flg)) % 31,
        0,
        "FCHECK must be divisible by 31"
    );
    out
}

fn decode_variable_chunks(
    compressed: &[u8],
    expected: usize,
    in_plan: &mut impl FnMut() -> usize,
    out_plan: &mut impl FnMut() -> usize,
) -> Result<Vec<u8>, InflateError> {
    let mut inf = BoundedZlibInflater::new();
    inf.begin(expected as u32)?;
    let mut out = Vec::with_capacity(expected);
    let mut pos = 0usize;

    while pos < compressed.len() {
        let step_in = in_plan().min(compressed.len() - pos);
        let mut rem = &compressed[pos..pos + step_in];
        pos += step_in;

        let mut stall_guard = 0usize;
        loop {
            let out_len = out_plan().max(1);
            let mut out_buf = vec![0u8; out_len];
            let step = inf.push_chunk(rem, &mut out_buf)?;
            assert!(step.consumed <= rem.len());
            assert!(step.produced <= out_buf.len());
            out.extend_from_slice(&out_buf[..step.produced]);
            rem = &rem[step.consumed..];
            if step.consumed == 0 && step.produced == 0 {
                break;
            }
            if rem.is_empty() && step.produced < out_buf.len() {
                break;
            }
            stall_guard += 1;
            assert!(stall_guard < 100_000, "inflater made unbounded steps");
        }
    }

    loop {
        let out_len = out_plan().max(1);
        let mut out_buf = vec![0u8; out_len];
        let n = inf.finish_chunk(&mut out_buf)?;
        assert!(n <= out_buf.len());
        if n == 0 {
            break;
        }
        out.extend_from_slice(&out_buf[..n]);
    }

    Ok(out)
}

fn decode_callback_api(
    compressed: &[u8],
    expected: usize,
    in_chunk: usize,
) -> Result<Vec<u8>, InflateError> {
    let mut inf = BoundedZlibInflater::new();
    inf.begin(expected as u32)?;
    let mut out = Vec::with_capacity(expected);
    for piece in compressed.chunks(in_chunk.max(1)) {
        inf.push(piece, &mut |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        })?;
    }
    inf.finish(&mut |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

#[test]
fn replay_seeded_inflate_fuzz_corpus() {
    let corpus_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus/fuzz_inflate_differential");
    let mut entries: Vec<PathBuf> = fs::read_dir(&corpus_dir)
        .expect("fuzz_inflate_differential corpus directory must exist")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();
    assert!(
        entries.len() >= 5,
        "expected >= 5 seeded inflate corpus files"
    );

    for path in entries {
        let data = fs::read(&path).expect("read corpus file");
        // 1. Untrusted raw bytes must never panic.
        let mut raw_inf = BoundedZlibInflater::new();
        let mut raw_out = [0u8; 256];
        let _ = raw_inf.inflate_raw(&data, &mut raw_out);

        let mut untrusted = BoundedZlibInflater::new();
        if untrusted.begin(256).is_ok() {
            let mut buf = [0u8; 32];
            for c in data.chunks(5) {
                if untrusted.push_chunk(c, &mut buf).is_err() {
                    break;
                }
            }
            let _ = untrusted.finish_chunk(&mut buf);
        }

        // 2. Differential oracle replay using [in_chunk_seed, out_chunk_seed, payload...].
        if data.len() >= 2 {
            let ic = (usize::from(data[0]) % 64) + 1;
            let oc = (usize::from(data[1]) % 128) + 1;
            let payload = &data[2..];
            let compressed = encode_512(payload);
            let got = decode_variable_chunks(&compressed, payload.len(), &mut || ic, &mut || oc)
                .expect("seeded corpus differential inflate");
            assert_eq!(got, payload, "corpus mismatch for {}", path.display());
            let got_cb = decode_callback_api(&compressed, payload.len(), ic)
                .expect("seeded corpus callback inflate");
            assert_eq!(got_cb, payload, "callback mismatch for {}", path.display());
        }
    }
}

#[test]
fn differential_window_boundaries_and_pattern_classes() {
    let lengths = [
        0usize, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 63, 64, 127, 128, 255, 256, 257, 258, 511, 512,
        513, 1023, 1024, 1025, 2048, 4096,
    ];

    for &len in &lengths {
        // Class A: all-0xFF (long overlapping RLE).
        let rle = vec![0xFFu8; len];
        // Class B: 512-byte period (exact sliding window boundary match).
        let win512: Vec<u8> = (0..len).map(|i| ((i % 512) * 37 + 11) as u8).collect();
        // Class C: 511-byte period (just inside 512-byte window).
        let win511: Vec<u8> = (0..len).map(|i| ((i % 511) * 53 + 7) as u8).collect();
        // Class D: 3-byte overlapping copy pattern.
        let overlap3: Vec<u8> = (0..len).map(|i| [0xAA, 0x55, 0xCC][i % 3]).collect();
        // Class E: incompressible PRNG (forces stored blocks / dynamic trees).
        let mut rng = Rng::new((len as u64).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A);
        let incompressible: Vec<u8> = (0..len).map(|_| rng.next_u8()).collect();

        for (name, raw) in [
            ("rle", rle),
            ("win512", win512),
            ("win511", win511),
            ("overlap3", overlap3),
            ("incompressible", incompressible),
        ] {
            let compressed = encode_512(&raw);
            for (ic, oc) in [(1usize, 1usize), (3, 7), (17, 258), (compressed.len(), 512)] {
                let got = decode_variable_chunks(&compressed, raw.len(), &mut || ic, &mut || oc)
                    .unwrap_or_else(|e| {
                        panic!("inflate failed for {name} len={len} ic={ic} oc={oc}: {e:?}")
                    });
                assert_eq!(got, raw, "mismatch for {name} len={len} ic={ic} oc={oc}");
            }
            let got_cb = decode_callback_api(&compressed, raw.len(), 19).expect("callback decode");
            assert_eq!(got_cb, raw, "callback mismatch for {name} len={len}");
        }
    }
}

#[test]
fn multi_seed_arbitrary_chunk_split_differential_fuzz() {
    for seed in 1u64..=120 {
        let mut rng = Rng::new(seed.wrapping_mul(0x517C_C1B7_2722_0A95));
        let len = match seed % 6 {
            0 => rng.next_usize(32),
            1 => 250 + rng.next_usize(32),
            2 => 500 + rng.next_usize(32),
            3 => 1000 + rng.next_usize(64),
            4 => 2048 + rng.next_usize(2048),
            _ => rng.next_usize(4096),
        };

        // Construct mixed-entropy payload: alternating compressible runs, periodic
        // patterns, and high-entropy segments to trigger stored/fixed/dynamic blocks.
        let mut raw = Vec::with_capacity(len);
        while raw.len() < len {
            let seg_len = (rng.next_usize(192) + 1).min(len - raw.len());
            match rng.next_usize(4) {
                0 => {
                    let b = rng.next_u8();
                    raw.extend(std::iter::repeat_n(b, seg_len));
                }
                1 => {
                    let period = rng.next_usize(16) + 1;
                    let pat: Vec<u8> = (0..period).map(|_| rng.next_u8()).collect();
                    for i in 0..seg_len {
                        raw.push(pat[i % period]);
                    }
                }
                2 => {
                    for _ in 0..seg_len {
                        raw.push(rng.next_u8());
                    }
                }
                _ => {
                    // Copy from earlier window (up to 512 bytes back) if available.
                    if raw.is_empty() {
                        raw.push(rng.next_u8());
                    } else {
                        let dist = (rng.next_usize(raw.len().min(512))) + 1;
                        for _ in 0..seg_len {
                            let idx = raw.len() - dist;
                            let b = raw[idx];
                            raw.push(b);
                        }
                    }
                }
            }
        }
        assert_eq!(raw.len(), len);

        let compressed = encode_512(&raw);

        // Variable input & output chunk schedule (including 0-byte input pushes).
        let mut in_rng = Rng::new(seed ^ 0xD1B5_4A32_D192_ED03);
        let mut out_rng = Rng::new(seed ^ 0x94D0_49BB_1331_11EB);
        let got = decode_variable_chunks(
            &compressed,
            raw.len(),
            &mut || {
                // Occasionally emit 0-byte input slices to test idle progress handling.
                if in_rng.next_usize(8) == 0 {
                    0
                } else {
                    in_rng.next_usize(64) + 1
                }
            },
            &mut || out_rng.next_usize(300) + 1,
        )
        .unwrap_or_else(|e| panic!("seed {seed} (len={len}) failed: {e:?}"));
        assert_eq!(got, raw, "seed {seed} mismatch (len={len})");

        // Also cross-check callback API on every 4th seed.
        if seed % 4 == 0 {
            let ic = (seed as usize % 37) + 1;
            let got_cb = decode_callback_api(&compressed, raw.len(), ic)
                .unwrap_or_else(|e| panic!("seed {seed} callback failed: {e:?}"));
            assert_eq!(got_cb, raw, "seed {seed} callback mismatch");
        }
    }
}

#[test]
fn negative_oracle_rejects_corrupted_truncated_and_wrong_length_streams() {
    let payload: Vec<u8> = (0..600)
        .map(|i| ((i * 29 + (i / 17)) & 0xFF) as u8)
        .collect();
    let compressed = encode_512(&payload);
    assert!(compressed.len() > 12);

    // 1. Corrupting any of the 4 Adler-32 trailer bytes must fail with CorruptStream.
    for offset in 1..=4 {
        let mut bad = compressed.clone();
        let idx = bad.len() - offset;
        bad[idx] ^= 0x01;
        let res = decode_variable_chunks(&bad, payload.len(), &mut || 13, &mut || 31);
        assert_eq!(
            res,
            Err(InflateError::CorruptStream),
            "Adler-32 trailer byte -{offset} corruption must fail"
        );
    }

    // 2. Rejecting oversized CINFO (> 1) with valid FCHECK.
    for cinfo in 2u8..=7 {
        let cmf = (cinfo << 4) | 8;
        let rem = (u16::from(cmf) << 8) % 31;
        let flg = ((31 - rem) % 31) as u8;
        let mut bad = compressed.clone();
        bad[0] = cmf;
        bad[1] = flg;
        let res = decode_variable_chunks(&bad, payload.len(), &mut || 7, &mut || 16);
        assert_eq!(
            res,
            Err(InflateError::CorruptStream),
            "CINFO={cinfo} (> 512 B window) must be rejected"
        );
    }

    // 3. Rejecting FDICT=1 with valid FCHECK.
    {
        let cmf = 0x18u8;
        let mut flg = 0x20u8;
        let rem = ((u16::from(cmf) << 8) | u16::from(flg)) % 31;
        flg += ((31 - rem) % 31) as u8;
        let mut bad = compressed.clone();
        bad[0] = cmf;
        bad[1] = flg;
        assert_eq!(
            decode_variable_chunks(&bad, payload.len(), &mut || 7, &mut || 16),
            Err(InflateError::CorruptStream)
        );
    }

    // 4. Truncating at any prefix length < compressed.len() must fail.
    for cut in [0usize, 1, 2, 3, compressed.len() / 2, compressed.len() - 1] {
        let res = decode_variable_chunks(&compressed[..cut], payload.len(), &mut || 5, &mut || 19);
        assert!(res.is_err(), "truncated stream at cut={cut} must fail");
    }

    // 5. Trailing garbage byte after valid stream must fail.
    let mut trailing = compressed.clone();
    trailing.push(0x00);
    assert!(
        decode_variable_chunks(&trailing, payload.len(), &mut || 11, &mut || 29).is_err(),
        "trailing garbage must fail"
    );

    // 6. Wrong expected uncompressed length (one byte short and one byte over) must fail.
    assert!(
        decode_variable_chunks(&compressed, payload.len() - 1, &mut || 11, &mut || 29).is_err(),
        "expected length too small must fail"
    );
    assert!(
        decode_variable_chunks(&compressed, payload.len() + 1, &mut || 11, &mut || 29).is_err(),
        "expected length too large must fail"
    );
}
