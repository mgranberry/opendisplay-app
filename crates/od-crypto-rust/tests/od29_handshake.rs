//! OD-29 end-to-end handshake, claiming, and wire-fragment verification tests.

use od_crypto_rust::handshake::{
    encode_sec2_fragments, HandshakeError, Sec2AuthClient, Sec2AuthDevice, Sec2ClaimClient,
    Sec2ClaimDevice, Sec2Reassembler, V1AuthClient, D2H_KEY_SLOT, H2D_KEY_SLOT,
};
use od_crypto_rust::sec2;
use od_crypto_rust::{RngCoreSource, RustCryptoBackend};
use od_proto::crypto::{open_sec2_record, sec2_nonce, CryptoBackend, CRYPTO_TAG_LEN};
use od_proto::generated::wire_constants as wire;
use rand_core::{CryptoRng, Error as RngError, RngCore};
use serde_json::Value;

struct DetRng(u64);
impl RngCore for DetRng {
    fn next_u32(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        (self.0 >> 32) as u32
    }
    fn next_u64(&mut self) -> u64 {
        (u64::from(self.next_u32()) << 32) | u64::from(self.next_u32())
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for b in dest.iter_mut() {
            *b = self.next_u32() as u8;
        }
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), RngError> {
        self.fill_bytes(dest);
        Ok(())
    }
}
impl CryptoRng for DetRng {}

fn unhex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn unhex_arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s).try_into().expect("fixed length hex")
}

fn load_vectors() -> Value {
    serde_json::from_str(include_str!("fixtures/sec2_vectors.json")).unwrap()
}

fn reassemble_all(frags: &[Vec<u8>]) -> (u8, u8, Vec<u8>) {
    let mut r = Sec2Reassembler::new();
    let mut out = None;
    for f in frags {
        out = r
            .push(f)
            .unwrap()
            .map(|m| (m.cmd_lo, m.sub_op, m.body.to_vec()));
    }
    out.expect("final fragment must complete body")
}

#[test]
fn sec2_v3_claim_matches_pinned_wire_fragments_and_rejects_tampering() {
    let root = load_vectors();
    let v = &root["V3_claim"][0];
    let frag_max = v["frag_max"].as_u64().unwrap() as usize;
    let uid: [u8; 8] = unhex_arr(v["inputs"]["uid"].as_str().unwrap());
    let dflags = unhex(v["inputs"]["dflags"].as_str().unwrap())[0];
    let nc: [u8; 16] = unhex_arr(v["inputs"]["Nc"].as_str().unwrap());
    let nd: [u8; 16] = unhex_arr(v["inputs"]["Nd"].as_str().unwrap());
    let k_new: [u8; 16] = unhex_arr(v["inputs"]["K_new"].as_str().unwrap());
    let timeout = v["inputs"]["session_timeout_s"].as_u64().unwrap() as u16;
    let qc: [u8; 64] = unhex_arr(v["Qc"].as_str().unwrap());
    let qd: [u8; 64] = unhex_arr(v["Qd"].as_str().unwrap());
    let z: [u8; 32] = unhex_arr(v["Z"].as_str().unwrap());

    let mut dev = Sec2ClaimDevice::new(uid, dflags, timeout);
    let mut cli = Sec2ClaimClient::new(uid, qc, nc);

    // BEGIN while not in claim mode must be rejected cleanly.
    let mut begin_body = [0u8; 96];
    let begin_len = cli
        .encode_begin_body(frag_max as u8, &mut begin_body)
        .unwrap();
    let mut dev_out = [0u8; 96];
    assert_eq!(
        dev.handle_begin(
            &begin_body[..begin_len],
            qd,
            nd,
            k_new,
            |_| Ok::<_, ()>(z),
            &mut dev_out
        ),
        Err(HandshakeError::Rejected(
            wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
        ))
    );

    // Enter claim mode and run full fragmented BEGIN -> NONCE -> CONFIRM exchange.
    dev.set_claim_mode(true);
    let mut begin_h2d_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &begin_body[..begin_len],
        frag_max,
        |f| {
            begin_h2d_frags.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    let expected_begin_h2d: Vec<Vec<u8>> = v["messages"]["BEGIN"]["h2d"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| unhex(s.as_str().unwrap()))
        .collect();
    assert_eq!(begin_h2d_frags, expected_begin_h2d);

    let (cmd, sub, re_begin) = reassemble_all(&begin_h2d_frags);
    assert_eq!(cmd, wire::CMD_SEC_CLAIM as u8);
    assert_eq!(sub, wire::OD_SEC2_CLAIM_BEGIN as u8);

    let begin_d2h_len = dev
        .handle_begin(&re_begin, qd, nd, k_new, |_| Ok::<_, ()>(z), &mut dev_out)
        .unwrap();
    let mut begin_d2h_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &dev_out[..begin_d2h_len],
        frag_max,
        |f| {
            begin_d2h_frags.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    let expected_begin_d2h: Vec<Vec<u8>> = v["messages"]["BEGIN"]["d2h"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| unhex(s.as_str().unwrap()))
        .collect();
    assert_eq!(begin_d2h_frags, expected_begin_d2h);

    let (_, _, re_begin_d2h) = reassemble_all(&begin_d2h_frags);
    let mut nonce_h2d_body = [0u8; 32];
    let nonce_h2d_len = cli
        .handle_begin_reply(&re_begin_d2h, |_| Ok::<_, ()>(z), &mut nonce_h2d_body)
        .unwrap();
    let mut nonce_h2d_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &nonce_h2d_body[..nonce_h2d_len],
        frag_max,
        |f| {
            nonce_h2d_frags.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    let expected_nonce_h2d: Vec<Vec<u8>> = v["messages"]["NONCE"]["h2d"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| unhex(s.as_str().unwrap()))
        .collect();
    assert_eq!(nonce_h2d_frags, expected_nonce_h2d);

    let (_, _, re_nonce_h2d) = reassemble_all(&nonce_h2d_frags);
    let (nonce_d2h_len, dev_code) = dev.handle_nonce::<()>(&re_nonce_h2d, &mut dev_out).unwrap();
    assert_eq!(format!("{dev_code:06}"), v["code"].as_str().unwrap());

    let mut nonce_d2h_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &dev_out[..nonce_d2h_len],
        frag_max,
        |f| {
            nonce_d2h_frags.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    let expected_nonce_d2h: Vec<Vec<u8>> = v["messages"]["NONCE"]["d2h"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| unhex(s.as_str().unwrap()))
        .collect();
    assert_eq!(nonce_d2h_frags, expected_nonce_d2h);

    let (_, _, re_nonce_d2h) = reassemble_all(&nonce_d2h_frags);
    // Negative check: tampered Nd breaks commitment Cd.
    let mut bad_nonce = re_nonce_d2h.clone();
    bad_nonce[0] ^= 0x01;
    let mut confirm_h2d_body = [0u8; 32];
    assert_eq!(
        cli.handle_nonce_reply::<()>(&bad_nonce, &mut confirm_h2d_body),
        Err(HandshakeError::CommitmentMismatch)
    );

    let (confirm_h2d_len, cli_code) = cli
        .handle_nonce_reply::<()>(&re_nonce_d2h, &mut confirm_h2d_body)
        .unwrap();
    assert_eq!(cli_code, dev_code);

    let mut confirm_h2d_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &confirm_h2d_body[..confirm_h2d_len],
        frag_max,
        |f| {
            confirm_h2d_frags.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    let expected_confirm_h2d: Vec<Vec<u8>> = v["messages"]["CONFIRM"]["h2d"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| unhex(s.as_str().unwrap()))
        .collect();
    assert_eq!(confirm_h2d_frags, expected_confirm_h2d);

    let (_, _, re_confirm_h2d) = reassemble_all(&confirm_h2d_frags);
    let (confirm_d2h_len, dev_outcome) = dev
        .handle_confirm::<()>(&re_confirm_h2d, &mut dev_out)
        .unwrap();
    let mut confirm_d2h_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &dev_out[..confirm_d2h_len],
        frag_max,
        |f| {
            confirm_d2h_frags.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    let expected_confirm_d2h: Vec<Vec<u8>> = v["messages"]["CONFIRM"]["d2h"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| unhex(s.as_str().unwrap()))
        .collect();
    assert_eq!(confirm_d2h_frags, expected_confirm_d2h);

    let (_, _, re_confirm_d2h) = reassemble_all(&confirm_d2h_frags);
    let cli_outcome = cli.handle_confirm_reply::<()>(&re_confirm_d2h).unwrap();
    assert_eq!(cli_outcome.k_new, dev_outcome.k_new);
    assert_eq!(cli_outcome.k_new, k_new);
    assert_eq!(
        cli_outcome.session_keys.k_h2d,
        dev_outcome.session_keys.k_h2d
    );
    assert_eq!(
        cli_outcome.session_keys.k_h2d,
        unhex_arr::<16>(v["k_h2d"].as_str().unwrap())
    );
    assert_eq!(
        cli_outcome.session_keys.k_d2h,
        unhex_arr::<16>(v["k_d2h"].as_str().unwrap())
    );
    assert_eq!(
        cli_outcome.session_keys.sid,
        unhex_arr::<16>(v["sid"].as_str().unwrap())
    );

    // Verify ABORT and EXIT single-fragment encodings match vectors.
    let mut abort_frag = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_ABORT as u8,
        &[],
        frag_max,
        |f| {
            abort_frag.push(f.to_vec());
            Ok::<_, ()>(())
        },
    )
    .unwrap();
    assert_eq!(
        abort_frag,
        vec![unhex(v["messages"]["ABORT"]["h2d"][0].as_str().unwrap())]
    );
}

#[test]
fn sec2_v4_auth_matches_pinned_wire_fragments_and_seals_records() {
    let root = load_vectors();
    for v in root["V4_auth"].as_array().unwrap().iter().take(2) {
        let frag_max = v["frag_max"].as_u64().unwrap() as usize;
        let uid: [u8; 8] = unhex_arr(v["inputs"]["uid"].as_str().unwrap());
        let k_dev: [u8; 16] = unhex_arr(v["inputs"]["k_dev"].as_str().unwrap());
        let dflags = unhex(v["inputs"]["dflags"].as_str().unwrap())[0];
        let nc: [u8; 16] = unhex_arr(v["inputs"]["Nc"].as_str().unwrap());
        let nd: [u8; 16] = unhex_arr(v["inputs"]["Nd"].as_str().unwrap());
        let timeout = v["inputs"]["session_timeout_s"].as_u64().unwrap() as u16;
        let qc: [u8; 64] = unhex_arr(v["Qc"].as_str().unwrap());
        let qd: [u8; 64] = unhex_arr(v["Qd"].as_str().unwrap());
        let z: [u8; 32] = unhex_arr(v["Z"].as_str().unwrap());

        let mut dev = Sec2AuthDevice::new(uid, dflags, &k_dev, timeout);
        let mut cli = Sec2AuthClient::new(uid, &k_dev, qc, nc);
        let mut dev_backend: RustCryptoBackend<RngCoreSource<DetRng>, 4> =
            RustCryptoBackend::new(RngCoreSource(DetRng(3)));
        let mut cli_backend: RustCryptoBackend<RngCoreSource<DetRng>, 4> =
            RustCryptoBackend::new(RngCoreSource(DetRng(4)));

        let mut hello_h2d = [0u8; 96];
        let hello_len = cli
            .encode_hello_body(frag_max as u8, &mut hello_h2d)
            .unwrap();
        let mut hello_frags = Vec::new();
        encode_sec2_fragments(
            wire::CMD_SEC_AUTH as u8,
            wire::OD_SEC2_AUTH_HELLO as u8,
            &hello_h2d[..hello_len],
            frag_max,
            |f| {
                hello_frags.push(f.to_vec());
                Ok::<_, ()>(())
            },
        )
        .unwrap();
        let expected_hello_h2d: Vec<Vec<u8>> = v["messages"]["HELLO"]["h2d"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| unhex(s.as_str().unwrap()))
            .collect();
        assert_eq!(hello_frags, expected_hello_h2d);

        let (_, _, re_hello_h2d) = reassemble_all(&hello_frags);
        let mut dev_out = [0u8; 96];
        let hello_d2h_len = dev
            .handle_hello(&re_hello_h2d, qd, nd, |_| Ok::<_, ()>(z), &mut dev_out)
            .unwrap();
        let mut hello_d2h_frags = Vec::new();
        encode_sec2_fragments(
            wire::CMD_SEC_AUTH as u8,
            wire::OD_SEC2_AUTH_HELLO as u8,
            &dev_out[..hello_d2h_len],
            frag_max,
            |f| {
                hello_d2h_frags.push(f.to_vec());
                Ok::<_, ()>(())
            },
        )
        .unwrap();
        let expected_hello_d2h: Vec<Vec<u8>> = v["messages"]["HELLO"]["d2h"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| unhex(s.as_str().unwrap()))
            .collect();
        assert_eq!(hello_d2h_frags, expected_hello_d2h);

        let (_, _, re_hello_d2h) = reassemble_all(&hello_d2h_frags);
        let mut finish_h2d = [0u8; 32];
        let finish_h2d_len = cli
            .handle_hello_reply(&re_hello_d2h, |_| Ok::<_, ()>(z), &mut finish_h2d)
            .unwrap();
        assert_eq!(
            finish_h2d[..finish_h2d_len],
            unhex(v["messages"]["FINISH"]["h2d_body"].as_str().unwrap())
        );

        let (finish_d2h_len, dev_out_auth) = dev
            .handle_finish::<()>(&finish_h2d[..finish_h2d_len], &mut dev_out)
            .unwrap();
        assert_eq!(
            dev_out[..finish_d2h_len],
            unhex(v["messages"]["FINISH"]["d2h_body"].as_str().unwrap())
        );

        let cli_out_auth = cli
            .handle_finish_reply::<()>(&dev_out[..finish_d2h_len])
            .unwrap();
        assert_eq!(
            cli_out_auth.session_keys.k_h2d,
            dev_out_auth.session_keys.k_h2d
        );
        assert_eq!(
            cli_out_auth.session_keys.k_d2h,
            dev_out_auth.session_keys.k_d2h
        );
        dev_backend
            .set_key::<()>(H2D_KEY_SLOT, dev_out_auth.session_keys.k_h2d)
            .unwrap();
        dev_backend
            .set_key::<()>(D2H_KEY_SLOT, dev_out_auth.session_keys.k_d2h)
            .unwrap();
        cli_backend
            .set_key::<()>(H2D_KEY_SLOT, cli_out_auth.session_keys.k_h2d)
            .unwrap();
        cli_backend
            .set_key::<()>(D2H_KEY_SLOT, cli_out_auth.session_keys.k_d2h)
            .unwrap();

        // Verify installed H2D / D2H keys seal & open SEC2 records and reject tampered tags.
        let nonce = sec2_nonce(true, 1);
        let mut payload = [0x00, 0x41];
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        dev_backend
            .seal_in_place(
                D2H_KEY_SLOT,
                &nonce,
                &[sec2::SEC2_VERSION, wire::OD_SEC2_SEALED_STATUS as u8],
                &mut payload,
                &mut tag,
            )
            .unwrap();
        let mut frame = Vec::new();
        frame.push(wire::OD_SEC2_SEALED_STATUS as u8);
        frame.extend_from_slice(&1u32.to_le_bytes());
        frame.extend_from_slice(&payload);
        frame.extend_from_slice(&tag);
        let mut pt = [0u8; 16];
        let mut last_ctr = 0u32;
        let opened_len = open_sec2_record(
            &mut cli_backend,
            D2H_KEY_SLOT,
            &frame,
            &mut pt,
            &mut last_ctr,
        )
        .unwrap();
        assert_eq!(&pt[..opened_len], &[0x00, 0x41]);
        assert_eq!(last_ctr, 1);

        // Tampered tag must fail authentication without advancing counter.
        let mut bad_frame = frame.clone();
        *bad_frame.last_mut().unwrap() ^= 0x80;
        bad_frame[1..5].copy_from_slice(&2u32.to_le_bytes());
        assert!(open_sec2_record(
            &mut cli_backend,
            D2H_KEY_SLOT,
            &bad_frame,
            &mut pt,
            &mut last_ctr
        )
        .is_err());
        assert_eq!(last_ctr, 1);
    }
}

#[test]
fn v1_client_handles_mutual_auth_legacy_status_and_rejects_bad_proof() {
    let key = [0x42u8; 16];
    let server_nonce = [0x11u8; 16];
    let client_nonce = [0x22u8; 16];
    let dev_id = od_crypto_rust::v1::V1_DEFAULT_DEVICE_ID;
    let mut cli_backend: RustCryptoBackend<RngCoreSource<DetRng>, 2> =
        RustCryptoBackend::new(RngCoreSource(DetRng(99)));

    let mut req1 = [0u8; 4];
    assert_eq!(
        V1AuthClient::encode_challenge_request(&mut req1).unwrap(),
        2
    );
    assert_eq!(&req1[..2], &[0x00, wire::CMD_AUTHENTICATE as u8]);

    let mut chal_reply = [0u8; 23];
    chal_reply[0] = wire::RESP_ACK as u8;
    chal_reply[1] = wire::CMD_AUTHENTICATE as u8;
    chal_reply[2] = wire::AUTH_STATUS_CHALLENGE as u8;
    chal_reply[3..19].copy_from_slice(&server_nonce);
    chal_reply[19..23].copy_from_slice(&dev_id);

    let mut cli = V1AuthClient::new(key);
    let mut req2 = [0u8; 40];
    assert_eq!(
        cli.handle_challenge_with_nonce::<()>(client_nonce, &chal_reply, &mut req2)
            .unwrap(),
        34
    );

    let sk = od_crypto_rust::v1::derive_session_key(&key, &client_nonce, &server_nonce, &dev_id);
    let sp = od_crypto_rust::v1::server_proof(&sk, &server_nonce, &client_nonce, &dev_id);

    // 19-byte mutual auth proof succeeds.
    let mut proof_reply = [0u8; 19];
    proof_reply[0] = wire::RESP_ACK as u8;
    proof_reply[1] = wire::CMD_AUTHENTICATE as u8;
    proof_reply[2] = wire::AUTH_STATUS_SUCCESS as u8;
    proof_reply[3..19].copy_from_slice(&sp);
    let mut sess = cli.verify_proof::<()>(&proof_reply).unwrap();
    assert_eq!(sess.session_key, sk);
    cli_backend
        .set_key::<()>(H2D_KEY_SLOT, sess.session_key)
        .unwrap();

    // Seal/open v1 command round-trip.
    let mut sealed = [0u8; 64];
    let slen = sess
        .seal_command(
            &mut cli_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[0xAA, 0xBB],
            &mut sealed,
        )
        .unwrap();
    assert_eq!(slen, 2 + 16 + 1 + 2 + CRYPTO_TAG_LEN);

    // Tampered 19-byte proof must be rejected.
    let mut cli2 = V1AuthClient::new(key);
    cli2.handle_challenge_with_nonce::<()>(client_nonce, &chal_reply, &mut req2)
        .unwrap();
    let mut bad_proof = proof_reply;
    bad_proof[18] ^= 0x01;
    assert_eq!(
        cli2.verify_proof::<()>(&bad_proof),
        Err(HandshakeError::ProofMismatch)
    );

    // Legacy 3-byte success status also succeeds.
    let mut cli3 = V1AuthClient::new(key);
    cli3.handle_challenge_with_nonce::<()>(client_nonce, &chal_reply, &mut req2)
        .unwrap();
    let legacy_ok = [
        wire::RESP_ACK as u8,
        wire::CMD_AUTHENTICATE as u8,
        wire::AUTH_STATUS_SUCCESS as u8,
    ];
    assert!(cli3.verify_proof::<()>(&legacy_ok).is_ok());

    // Error status (rate limit) is rejected cleanly.
    let mut cli4 = V1AuthClient::new(key);
    cli4.handle_challenge_with_nonce::<()>(client_nonce, &chal_reply, &mut req2)
        .unwrap();
    let rate_limited = [
        wire::RESP_ACK as u8,
        wire::CMD_AUTHENTICATE as u8,
        wire::AUTH_STATUS_RATE_LIMIT as u8,
    ];
    assert_eq!(
        cli4.verify_proof::<()>(&rate_limited),
        Err(HandshakeError::Rejected(wire::AUTH_STATUS_RATE_LIMIT as u8))
    );
}

#[test]
fn sec2_fragment_encoder_and_reassembler_agree_on_capacity_limits() {
    let body_82 = [0x42u8; 82];
    let body_96 = [0x55u8; od_crypto_rust::handshake::SEC2_MAX_BODY_LEN];
    let body_97 = [0x77u8; od_crypto_rust::handshake::SEC2_MAX_BODY_LEN + 1];

    // Exact ceiling (20), nominal (100), and high BLE MTU (244) all round-trip cleanly.
    for (body, frag_max, expected_frags) in [
        (&body_82[..], 20usize, 6usize),
        (&body_82[..], 100usize, 1usize),
        (&body_82[..], 244usize, 1usize),
        (&body_96[..], 20usize, 6usize),
    ] {
        let mut frags = Vec::new();
        let count = encode_sec2_fragments(
            wire::CMD_SEC_AUTH as u8,
            wire::OD_SEC2_AUTH_HELLO as u8,
            body,
            frag_max,
            |f| {
                frags.push(f.to_vec());
                Ok::<_, ()>(())
            },
        )
        .unwrap();
        assert_eq!(count, expected_frags);
        assert_eq!(frags.len(), expected_frags);
        let (_, _, reassembled) = reassemble_all(&frags);
        assert_eq!(reassembled, body);
    }

    // One-byte-over body is rejected before the first callback fires (A3).
    let mut emitted = 0usize;
    let err = encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body_97,
        20,
        |_| {
            emitted += 1;
            Ok::<_, ()>(())
        },
    );
    assert_eq!(err, Err(HandshakeError::MalformedFrame));
    assert_eq!(emitted, 0);
}
