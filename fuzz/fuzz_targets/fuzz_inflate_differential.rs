#![no_main]

use libfuzzer_sys::fuzz_target;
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
        let p = enc.encode(rem, &mut scratch, true).expect("zlib-rs encode");
        out.extend_from_slice(&scratch[..p.written]);
        rem = &rem[p.consumed..];
        if p.status == EncodeStatus::Finished {
            break;
        }
    }
    out
}

fuzz_target!(|data: &[u8]| {
    // 1. Untrusted malformed zlib & raw-DEFLATE panic/bounds freedom.
    let mut raw_inf = BoundedZlibInflater::new();
    let mut raw_out = [0u8; 256];
    let _ = raw_inf.inflate_raw(data, &mut raw_out);

    let mut untrusted_inf = BoundedZlibInflater::new();
    if untrusted_inf.begin(256).is_ok() {
        let mut out_buf = [0u8; 32];
        for chunk in data.chunks(7) {
            if let Ok(step) = untrusted_inf.push_chunk(chunk, &mut out_buf) {
                assert!(step.consumed <= chunk.len());
                assert!(step.produced <= out_buf.len());
            } else {
                break;
            }
        }
        let _ = untrusted_inf.finish_chunk(&mut out_buf);
    }

    // 2. Differential oracle: ZlibRsEncoder (CINFO=1) -> BoundedZlibInflater with
    //    arbitrary input/output chunk splits derived from the fuzz prefix.
    if data.len() < 2 {
        return;
    }
    let in_chunk = (usize::from(data[0]) % 64) + 1;
    let out_chunk = (usize::from(data[1]) % 128) + 1;
    let payload = &data[2..data.len().min(8194)];

    let compressed = encode_512(payload);
    let mut inf = BoundedZlibInflater::new();
    inf.begin(payload.len() as u32).expect("begin");
    let mut decoded = Vec::with_capacity(payload.len());
    let mut out_buf = vec![0u8; out_chunk];

    for piece in compressed.chunks(in_chunk) {
        let mut rem = piece;
        loop {
            let step = inf.push_chunk(rem, &mut out_buf).expect("push_chunk");
            assert!(step.consumed <= rem.len());
            assert!(step.produced <= out_buf.len());
            decoded.extend_from_slice(&out_buf[..step.produced]);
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
        let n = inf.finish_chunk(&mut out_buf).expect("finish_chunk");
        if n == 0 {
            break;
        }
        decoded.extend_from_slice(&out_buf[..n]);
    }
    assert_eq!(decoded, payload);
});
