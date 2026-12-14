use od_host::zlib::ZlibRsEncoder;
use od_proto::compress::{EncodeStatus, ZlibEncoder};
use od_proto::direct_receiver::DirectInflater;
use od_proto::inflate::BoundedZlibInflater;

fn encode_512(raw: &[u8]) -> Vec<u8> {
    let mut enc = ZlibRsEncoder::new();
    let mut out = Vec::new();
    let mut scratch = [0u8; 4096];
    let mut rem = raw;
    loop {
        let p = enc.encode(rem, &mut scratch, true).unwrap();
        out.extend_from_slice(&scratch[..p.written]);
        rem = &rem[p.consumed..];
        if p.status == EncodeStatus::Finished {
            break;
        }
    }
    out
}

fn decode_chunked(
    compressed: &[u8],
    expected: usize,
    in_chunk: usize,
    out_chunk: usize,
) -> Vec<u8> {
    let mut inf = BoundedZlibInflater::new();
    inf.begin(expected as u32).unwrap();
    let mut out = Vec::with_capacity(expected);
    let mut out_buf = vec![0u8; out_chunk];
    for piece in compressed.chunks(in_chunk) {
        let mut rem = piece;
        loop {
            let step = inf.push_chunk(rem, &mut out_buf).unwrap();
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
        let n = inf.finish_chunk(&mut out_buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&out_buf[..n]);
    }
    out
}

#[test]
fn differential_against_zlib_rs_512_encoder() {
    let len = 48_000usize;
    let blank = vec![0xFFu8; len];
    let checker: Vec<u8> = (0..len)
        .map(|i| if (i / 100) % 2 == 0 { 0xAA } else { 0x55 })
        .collect();
    let bars: Vec<u8> = (0..len).map(|i| ((i % 100) / 10) as u8 * 25).collect();
    let mut rng_state = 0x1234_5678u32;
    let pseudo_random: Vec<u8> = (0..len)
        .map(|_| {
            rng_state = rng_state.wrapping_mul(1664525).wrapping_add(1013904223);
            (rng_state >> 24) as u8
        })
        .collect();

    for (name, raw) in [
        ("blank", blank),
        ("checker", checker),
        ("bars", bars),
        ("pseudo_random", pseudo_random),
    ] {
        let compressed = encode_512(&raw);
        for (ic, oc) in [(241, 2560), (7, 13), (1, 1), (compressed.len(), 64)] {
            let got = decode_chunked(&compressed, raw.len(), ic, oc);
            assert_eq!(got, raw, "mismatch for {name} (ic={ic}, oc={oc})");
        }

        // Also test push() + finish() callback API
        let mut inf = BoundedZlibInflater::new();
        inf.begin(raw.len() as u32).unwrap();
        let mut got_cb = Vec::with_capacity(raw.len());
        for piece in compressed.chunks(241) {
            inf.push(piece, &mut |chunk| {
                got_cb.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
        }
        inf.finish(&mut |chunk| {
            got_cb.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert_eq!(got_cb, raw, "callback mismatch for {name}");
    }
}
