//! Known-answer tests against pinned OpenDisplay SEC2 (`sec2_vectors.json`) and v1 vectors,
//! plus `CryptoBackend` failure-mode and redaction invariants (`OD-27`).

use od_crypto_rust::sec2::{
    self, auth_transcript, claim_transcript, code_from_raw, code_raw, commitment, extract,
    k_v1_at_rest, kdf, kdf_input, key_hierarchy, session_keys, unwrap_claim_key, wrap_claim_key,
    KdfError,
};
use od_crypto_rust::v1;
use od_crypto_rust::{ct_eq, RandomSource, RustCryptoBackend, RustCryptoError};
use od_proto::crypto::{
    open_sec2_record, sec2_nonce, CryptoBackend, CryptoOpenError, KeySlot, Sec2RecordError,
    CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN, TRANSCRIPT_MAC_LEN,
};
use serde::Deserialize;

const SEC2_VECTORS_JSON: &str = include_str!("fixtures/sec2_vectors.json");

fn unhex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0, "odd hex length: {s}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
        .collect()
}

fn unhex_arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s).try_into().expect("exact array length")
}

#[derive(Deserialize)]
struct VectorsFile {
    #[serde(rename = "V1_kdf")]
    v1_kdf: Vec<V1KdfRow>,
    #[serde(rename = "V2_key_hierarchy")]
    v2_key_hierarchy: Vec<V2KeyHierarchyRow>,
    #[serde(rename = "V3_claim")]
    v3_claim: Vec<V3ClaimRow>,
    #[serde(rename = "V4_auth")]
    v4_auth: Vec<V4AuthRow>,
    #[serde(rename = "V8_code")]
    v8_code: Vec<V8CodeRow>,
}

#[derive(Deserialize)]
struct V1KdfRow {
    label: String,
    k_in: String,
    context: String,
    cmac_input: String,
    out: String,
}

#[derive(Deserialize)]
struct V2KeyHierarchyRow {
    origin: String,
    k_dev: String,
    uid: String,
    k_ext: String,
    k_conf: String,
    k_lan: String,
    k_v1_derived: String,
    k_v1_at_rest: String,
}

#[derive(Deserialize)]
struct V3ClaimInputs {
    uid: String,
    dflags: String,
    dc: String,
    dd: String,
    #[serde(rename = "Nc")]
    nc: String,
    #[serde(rename = "Nd")]
    nd: String,
    #[serde(rename = "K_new")]
    k_new: String,
}

#[derive(Deserialize)]
struct V3ClaimRow {
    inputs: V3ClaimInputs,
    #[serde(rename = "Qc")]
    qc: String,
    #[serde(rename = "Qd")]
    qd: String,
    #[serde(rename = "Cd")]
    cd: String,
    #[serde(rename = "Tc")]
    tc: String,
    #[serde(rename = "Z")]
    z: String,
    #[serde(rename = "PRK")]
    prk: String,
    k_wrap: String,
    #[serde(rename = "W")]
    w: String,
    code_raw: String,
    code: String,
    #[serde(rename = "K_conf")]
    k_conf: String,
    tag_c: String,
    tag_d: String,
    k_h2d: String,
    k_d2h: String,
    sid: String,
}

#[derive(Deserialize)]
struct V4AuthInputs {
    uid: String,
    dflags: String,
    k_dev: String,
    dc: String,
    dd: String,
    #[serde(rename = "Nc")]
    nc: String,
    #[serde(rename = "Nd")]
    nd: String,
}

#[derive(Deserialize)]
struct V4AuthRow {
    inputs: V4AuthInputs,
    #[serde(rename = "K_ext")]
    k_ext: String,
    #[serde(rename = "Qc")]
    qc: String,
    #[serde(rename = "Qd")]
    qd: String,
    #[serde(rename = "Ta")]
    ta: String,
    #[serde(rename = "Z")]
    z: String,
    #[serde(rename = "PRK")]
    prk: String,
    tag_c: String,
    tag_d: String,
    k_h2d: String,
    k_d2h: String,
    sid: String,
}

#[derive(Deserialize)]
struct V8CodeRow {
    code_raw: String,
    code: String,
}

struct StubRng {
    next: u8,
    fail: bool,
}

impl RandomSource for StubRng {
    type Error = &'static str;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        if self.fail {
            return Err("rng fault");
        }
        for b in dest.iter_mut() {
            *b = self.next;
            self.next = self.next.wrapping_add(1);
        }
        Ok(())
    }
}

#[test]
fn sec2_v1_kdf_and_v2_hierarchy_and_v8_code_vectors() {
    let vecs: VectorsFile = serde_json::from_str(SEC2_VECTORS_JSON).expect("parse vectors");
    assert!(!vecs.v1_kdf.is_empty());
    for row in &vecs.v1_kdf {
        let mut buf = [0u8; 199];
        let ctx = unhex(&row.context);
        let len = kdf_input(&row.label, &ctx, &mut buf).expect("valid KDF input");
        assert_eq!(&buf[..len], unhex(&row.cmac_input).as_slice());
        let out = kdf(&unhex_arr(&row.k_in), &row.label, &ctx).expect("kdf");
        assert_eq!(out, unhex_arr::<16>(&row.out));
    }

    assert_eq!(
        kdf(&[0u8; 16], "OD2/nope", &[0u8; 8]),
        Err(KdfError::UnknownLabel)
    );
    assert_eq!(
        kdf(&[0u8; 16], "OD2/k-ext", &[0u8; 9]),
        Err(KdfError::InvalidContextLength)
    );

    for row in &vecs.v2_key_hierarchy {
        let k_dev = unhex_arr::<16>(&row.k_dev);
        let uid = unhex_arr::<8>(&row.uid);
        let h = key_hierarchy(&k_dev, &uid);
        assert_eq!(h.k_ext, unhex_arr::<16>(&row.k_ext));
        assert_eq!(h.k_conf, unhex_arr::<16>(&row.k_conf));
        assert_eq!(h.k_lan, unhex_arr::<16>(&row.k_lan));
        assert_eq!(h.k_v1_derived, unhex_arr::<16>(&row.k_v1_derived));
        let legacy_unrotated = row.origin == "LEGACY";
        assert_eq!(
            k_v1_at_rest(&k_dev, &uid, legacy_unrotated),
            unhex_arr::<16>(&row.k_v1_at_rest)
        );
        // Debug redaction check: key bytes must not leak into Debug output.
        let dbg = format!("{h:?}");
        assert!(!dbg.contains(&row.k_ext) && dbg.contains("redacted"));
    }

    for row in &vecs.v8_code {
        let raw = unhex_arr::<16>(&row.code_raw);
        let expected: u32 = row.code.parse().expect("6-digit code");
        assert_eq!(code_from_raw(&raw), expected);
    }
}

#[test]
fn sec2_v3_claim_and_v4_auth_vectors() {
    let vecs: VectorsFile = serde_json::from_str(SEC2_VECTORS_JSON).expect("parse vectors");
    assert!(!vecs.v3_claim.is_empty());
    assert!(!vecs.v4_auth.is_empty());

    for row in &vecs.v3_claim {
        let uid = unhex_arr::<8>(&row.inputs.uid);
        let dflags = u8::from_str_radix(row.inputs.dflags.trim_start_matches("0x"), 16).unwrap();
        let qc = unhex_arr::<64>(&row.qc);
        let qd = unhex_arr::<64>(&row.qd);
        let nc = unhex_arr::<16>(&row.inputs.nc);
        let nd = unhex_arr::<16>(&row.inputs.nd);
        let k_new = unhex_arr::<16>(&row.inputs.k_new);
        let z = unhex_arr::<32>(&row.z);

        #[cfg(feature = "ecdh")]
        {
            let dc = unhex_arr::<32>(&row.inputs.dc);
            let dd = unhex_arr::<32>(&row.inputs.dd);
            assert_eq!(sec2::ecdh::public_from_scalar(&dc).unwrap(), qc);
            assert_eq!(sec2::ecdh::public_from_scalar(&dd).unwrap(), qd);
            assert!(sec2::ecdh::is_valid_point(&qc));
            assert!(sec2::ecdh::is_valid_point(&qd));
            assert_eq!(sec2::ecdh::agree_with_scalar(&dc, &qd).unwrap(), z);
            assert_eq!(sec2::ecdh::agree_with_scalar(&dd, &qc).unwrap(), z);
        }
        let _ = (&row.inputs.dc, &row.inputs.dd);

        assert_eq!(commitment(&nd, &uid, &qd, &qc), unhex_arr::<16>(&row.cd));
        let tc = claim_transcript(dflags, &uid, &qc, &qd, &nc, &nd);
        assert_eq!(tc, unhex_arr::<179>(&row.tc));

        let prk = extract(None, &z);
        assert_eq!(prk, unhex_arr::<16>(&row.prk));
        let k_wrap = kdf(&prk, "OD2/wrap", &tc).unwrap();
        assert_eq!(k_wrap, unhex_arr::<16>(&row.k_wrap));

        let wrapped = wrap_claim_key(&k_wrap, &uid, &k_new);
        assert_eq!(wrapped, unhex_arr::<28>(&row.w));
        assert_eq!(unwrap_claim_key(&k_wrap, &uid, &wrapped), Some(k_new));
        let mut tampered_w = wrapped;
        tampered_w[0] ^= 0x01;
        assert_eq!(unwrap_claim_key(&k_wrap, &uid, &tampered_w), None);

        let cr = code_raw(&nc, &uid, &qc, &qd, &nd);
        assert_eq!(cr, unhex_arr::<16>(&row.code_raw));
        let expected_code: u32 = row.code.parse().unwrap();
        assert_eq!(code_from_raw(&cr), expected_code);

        let kh = key_hierarchy(&k_new, &uid);
        assert_eq!(kh.k_conf, unhex_arr::<16>(&row.k_conf));
        assert_eq!(
            kdf(&kh.k_conf, "OD2/claim-c", &tc).unwrap(),
            unhex_arr::<16>(&row.tag_c)
        );
        assert_eq!(
            kdf(&kh.k_conf, "OD2/claim-d", &tc).unwrap(),
            unhex_arr::<16>(&row.tag_d)
        );

        let sk = session_keys(&prk, &tc).unwrap();
        assert_eq!(sk.k_h2d, unhex_arr::<16>(&row.k_h2d));
        assert_eq!(sk.k_d2h, unhex_arr::<16>(&row.k_d2h));
        assert_eq!(sk.sid, unhex_arr::<16>(&row.sid));
    }

    for row in &vecs.v4_auth {
        let uid = unhex_arr::<8>(&row.inputs.uid);
        let dflags = u8::from_str_radix(row.inputs.dflags.trim_start_matches("0x"), 16).unwrap();
        let k_dev = unhex_arr::<16>(&row.inputs.k_dev);
        let qc = unhex_arr::<64>(&row.qc);
        let qd = unhex_arr::<64>(&row.qd);
        let nc = unhex_arr::<16>(&row.inputs.nc);
        let nd = unhex_arr::<16>(&row.inputs.nd);
        let z = unhex_arr::<32>(&row.z);

        #[cfg(feature = "ecdh")]
        {
            let dc = unhex_arr::<32>(&row.inputs.dc);
            let dd = unhex_arr::<32>(&row.inputs.dd);
            assert_eq!(sec2::ecdh::public_from_scalar(&dc).unwrap(), qc);
            assert_eq!(sec2::ecdh::public_from_scalar(&dd).unwrap(), qd);
            assert_eq!(sec2::ecdh::agree_with_scalar(&dc, &qd).unwrap(), z);
        }
        let _ = (&row.inputs.dc, &row.inputs.dd);

        let k_ext = key_hierarchy(&k_dev, &uid).k_ext;
        assert_eq!(k_ext, unhex_arr::<16>(&row.k_ext));
        let ta = auth_transcript(dflags, &uid, &qc, &qd, &nc, &nd);
        assert_eq!(ta, unhex_arr::<178>(&row.ta));

        let prk = extract(Some(&k_ext), &z);
        assert_eq!(prk, unhex_arr::<16>(&row.prk));
        assert_eq!(
            kdf(&prk, "OD2/auth-c", &ta).unwrap(),
            unhex_arr::<16>(&row.tag_c)
        );
        assert_eq!(
            kdf(&prk, "OD2/auth-d", &ta).unwrap(),
            unhex_arr::<16>(&row.tag_d)
        );

        let sk = session_keys(&prk, &ta).unwrap();
        assert_eq!(sk.k_h2d, unhex_arr::<16>(&row.k_h2d));
        assert_eq!(sk.k_d2h, unhex_arr::<16>(&row.k_d2h));
        assert_eq!(sk.sid, unhex_arr::<16>(&row.sid));
    }
}

#[test]
fn v1_kdf_and_ccm_match_python_reference_vector() {
    let mk = unhex_arr::<16>("00112233445566778899aabbccddeeff");
    let cn = unhex_arr::<16>("0102030405060708090a0b0c0d0e0f10");
    let sn = unhex_arr::<16>("f1e2d3c4b5a69788796a5b4c3d2e1f00");

    let sk = v1::derive_session_key(&mk, &cn, &sn, &v1::V1_DEFAULT_DEVICE_ID);
    assert_eq!(sk, unhex_arr::<16>("39f16831c2607ab59ec869dea54187d0"));
    let sid = v1::derive_session_id(&sk, &cn, &sn);
    assert_eq!(sid, unhex_arr::<8>("f47c64a117346d13"));
    let cr = v1::challenge_response(&mk, &sn, &cn, &v1::V1_DEFAULT_DEVICE_ID);
    assert_eq!(cr, unhex_arr::<16>("fb031998872c2e30d2072f17d55c4321"));
    let sp = v1::server_proof(&sk, &sn, &cn, &v1::V1_DEFAULT_DEVICE_ID);
    assert_eq!(sp, unhex_arr::<16>("6da96932855a286c4aa1506a75c9615a"));

    // Verify CryptoBackend::seal_in_place matches py-opendisplay encrypt_command(sk, sid, 7, 0070, deadbeef).
    let expected_wire =
        unhex("0070f47c64a117346d13000000000000000705c4a6352ddd2e3c34c8dcf05da1d2c338");
    let mut backend = RustCryptoBackend::<_, 2>::new(StubRng {
        next: 1,
        fail: false,
    });
    backend.set_key::<&'static str>(KeySlot(0), sk).unwrap();
    let nonce_full: [u8; 16] = expected_wire[2..18].try_into().unwrap();
    let ccm_nonce: [u8; CRYPTO_NONCE_LEN] = nonce_full[3..16].try_into().unwrap();
    let mut buf = [0x04, 0xde, 0xad, 0xbe, 0xef];
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    backend
        .seal_in_place(KeySlot(0), &ccm_nonce, &[0x00, 0x70], &mut buf, &mut tag)
        .unwrap();
    assert_eq!(&buf[..], &expected_wire[18..23]);
    assert_eq!(&tag[..], &expected_wire[23..35]);

    backend
        .open_in_place(KeySlot(0), &ccm_nonce, &[0x00, 0x70], &mut buf, &tag)
        .unwrap();
    assert_eq!(buf, [0x04, 0xde, 0xad, 0xbe, 0xef]);
}

#[test]
fn backend_failure_modes_wipe_plaintext_and_open_sec2_record_roundtrip() {
    let mut backend = RustCryptoBackend::<_, 2>::new(StubRng {
        next: 0x10,
        fail: false,
    });
    let key = [0x42u8; CRYPTO_KEY_LEN];
    let slot = KeySlot(1);

    // Invalid / empty slot errors are backend errors, not auth failures.
    assert_eq!(
        backend.set_key::<&'static str>(KeySlot(2), key),
        Err(RustCryptoError::InvalidSlot(2))
    );
    let sealed_status = od_proto::generated::wire_constants::OD_SEC2_SEALED_STATUS as u8;
    let aad = [
        od_proto::generated::wire_constants::OD_SEC2_VERSION as u8,
        sealed_status,
    ];
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    let mut buf = *b"hello sec2!";
    let nonce = sec2_nonce(true, 1);
    assert_eq!(
        backend.seal_in_place(slot, &nonce, &aad, &mut buf, &mut tag),
        Err(RustCryptoError::EmptySlot(1))
    );
    assert_eq!(
        backend.open_in_place(slot, &nonce, &aad, &mut buf, &tag),
        Err(CryptoOpenError::Backend(RustCryptoError::EmptySlot(1)))
    );

    // Install key, seal a D->H SEC2 record, and verify open_sec2_record round-trip + replay rejection.
    backend.set_key::<&'static str>(slot, key).unwrap();
    assert!(backend.has_key(slot));
    assert!(!format!("{backend:?}").contains("66"));

    backend
        .seal_in_place(slot, &nonce, &aad, &mut buf, &mut tag)
        .unwrap();
    let mut frame = Vec::new();
    frame.push(sealed_status);
    frame.extend_from_slice(&1u32.to_le_bytes());
    frame.extend_from_slice(&buf);
    frame.extend_from_slice(&tag);

    let mut plain = [0u8; 32];
    let mut last_ctr = 0u32;
    let n = open_sec2_record(&mut backend, slot, &frame, &mut plain, &mut last_ctr).unwrap();
    assert_eq!(&plain[..n], b"hello sec2!");
    assert_eq!(last_ctr, 1);

    // Replayed counter rejected without mutating watermark.
    assert_eq!(
        open_sec2_record(&mut backend, slot, &frame, &mut plain, &mut last_ctr),
        Err(Sec2RecordError::ReplayCounter)
    );

    // Bad tag returns AuthenticationFailed AND wipes output buffer.
    let mut bad_buf = buf;
    let mut bad_tag = tag;
    bad_tag[0] ^= 0x80;
    assert_eq!(
        backend.open_in_place(slot, &nonce, &aad, &mut bad_buf, &bad_tag),
        Err(CryptoOpenError::AuthenticationFailed)
    );
    assert_eq!(bad_buf, [0u8; 11]);

    // Mutated AAD returns AuthenticationFailed AND wipes output buffer.
    let mut bad_aad_buf = buf;
    assert_eq!(
        backend.open_in_place(
            slot,
            &nonce,
            &[aad[0], aad[1] ^ 0x01],
            &mut bad_aad_buf,
            &tag
        ),
        Err(CryptoOpenError::AuthenticationFailed)
    );
    assert_eq!(bad_aad_buf, [0u8; 11]);

    // Empty plaintext seal/open works.
    let mut empty = [];
    let mut empty_tag = [0u8; CRYPTO_TAG_LEN];
    backend
        .seal_in_place(slot, &nonce, &aad, &mut empty, &mut empty_tag)
        .unwrap();
    backend
        .open_in_place(slot, &nonce, &aad, &mut empty, &empty_tag)
        .unwrap();

    // Transcript MAC + ct_eq.
    let mut mac = [0u8; TRANSCRIPT_MAC_LEN];
    backend
        .transcript_mac(slot, b"transcript", &mut mac)
        .unwrap();
    assert!(ct_eq(&mac, &sec2::aes128_cmac(&key, b"transcript")));

    // RNG fault surfaces as RustCryptoError::Rng.
    backend.rng_mut().fail = true;
    let mut rnd = [0u8; 16];
    assert_eq!(
        backend.fill_random(&mut rnd),
        Err(RustCryptoError::Rng("rng fault"))
    );

    // Clear key leaves slot empty again.
    backend.clear_key(slot);
    assert!(!backend.has_key(slot));
}

#[cfg(feature = "ecdh")]
#[test]
fn ecdh_rejects_bad_points_and_ephemeral_keypair_agrees() {
    assert!(!sec2::ecdh::is_valid_point(&[0u8; 64]));
    assert!(!sec2::ecdh::is_valid_point(&[0xFFu8; 64]));

    let mut rng = StubRng {
        next: 7,
        fail: false,
    };
    let a = sec2::ecdh::EphemeralKeyPair::generate(&mut rng).unwrap();
    let b = sec2::ecdh::EphemeralKeyPair::generate(&mut rng).unwrap();
    let pub_a = a.public_xy();
    let pub_b = b.public_xy();
    let z_ab = a.agree(&pub_b).unwrap();
    let z_ba = b.agree(&pub_a).unwrap();
    assert_eq!(z_ab, z_ba);
}

#[cfg(feature = "sw-p256")]
#[test]
fn od193_provider_ephemeral_keypair_routes_through_p256_provider_and_scrubs_candidate() {
    use core::cell::Cell;
    use od_crypto_rust::sec2::ecdh::{
        EcdhError, P256Provider, ProviderEphemeralKeyPair, SoftwareP256,
    };

    struct CountingP256 {
        pubs: Cell<usize>,
        agrees: Cell<usize>,
    }

    impl P256Provider for CountingP256 {
        fn is_valid_point(&self, pub_xy: &[u8; 64]) -> bool {
            SoftwareP256.is_valid_point(pub_xy)
        }
        fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; 64], EcdhError> {
            self.pubs.set(self.pubs.get() + 1);
            SoftwareP256.public_from_scalar(scalar)
        }
        fn agree_with_scalar(
            &self,
            scalar: &[u8; 32],
            peer_xy: &[u8; 64],
        ) -> Result<[u8; 32], EcdhError> {
            self.agrees.set(self.agrees.get() + 1);
            SoftwareP256.agree_with_scalar(scalar, peer_xy)
        }
    }

    let provider = CountingP256 {
        pubs: Cell::new(0),
        agrees: Cell::new(0),
    };

    // Zero scalar candidate must be rejected with InvalidScalar and scrubbed in place.
    let mut bad_candidate = [0u8; 32];
    assert_eq!(
        ProviderEphemeralKeyPair::from_scalar_candidate(&mut bad_candidate, &provider).unwrap_err(),
        EcdhError::InvalidScalar
    );
    assert_eq!(provider.pubs.get(), 1);

    // Valid scalar candidate must be scrubbed from caller stack while agreeing identically.
    let mut cand_a = [0x42u8; 32];
    let kp_a = ProviderEphemeralKeyPair::from_scalar_candidate(&mut cand_a, &provider).unwrap();
    assert_eq!(
        cand_a, [0u8; 32],
        "caller candidate buffer must be scrubbed"
    );

    let mut rng = StubRng {
        next: 19,
        fail: false,
    };
    let kp_b = ProviderEphemeralKeyPair::generate(&provider, &mut rng).unwrap();
    let pub_a = kp_a.public_xy();
    let pub_b = kp_b.public_xy();
    let z_ab = kp_a.agree(&provider, &pub_b).unwrap();
    let z_ba = kp_b.agree(&provider, &pub_a).unwrap();
    assert_eq!(z_ab, z_ba);
    assert_eq!(provider.pubs.get(), 3);
    assert_eq!(provider.agrees.get(), 2);
}

#[test]
fn kdf_and_key_wrap_route_through_custom_block_cipher128() {
    use core::cell::Cell;
    use od_crypto_rust::{BlockCipher128, SoftwareAes128};

    struct CountingAes {
        blocks: Cell<usize>,
    }

    impl BlockCipher128 for CountingAes {
        fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
            self.blocks.set(self.blocks.get() + 1);
            SoftwareAes128.encrypt_block(key, block);
        }
    }

    let engine = CountingAes {
        blocks: Cell::new(0),
    };
    let dyn_engine: &dyn BlockCipher128 = &engine;

    let key = [0x11u8; 16];
    let uid = [0x22u8; 8];
    let cn = [0x33u8; 16];
    let sn = [0x44u8; 16];
    let z = [0x55u8; 32];
    let qc = [0x66u8; 64];
    let qd = [0x77u8; 64];

    // v1 KDF helpers
    let sk_hw =
        v1::derive_session_key_with_engine(dyn_engine, &key, &cn, &sn, &v1::V1_DEFAULT_DEVICE_ID);
    assert_eq!(
        sk_hw,
        v1::derive_session_key(&key, &cn, &sn, &v1::V1_DEFAULT_DEVICE_ID)
    );
    assert_eq!(
        v1::derive_session_id_with_engine(dyn_engine, &sk_hw, &cn, &sn),
        v1::derive_session_id(&sk_hw, &cn, &sn)
    );
    assert_eq!(
        v1::challenge_response_with_engine(dyn_engine, &key, &sn, &cn, &v1::V1_DEFAULT_DEVICE_ID),
        v1::challenge_response(&key, &sn, &cn, &v1::V1_DEFAULT_DEVICE_ID)
    );
    assert_eq!(
        v1::server_proof_with_engine(dyn_engine, &sk_hw, &sn, &cn, &v1::V1_DEFAULT_DEVICE_ID),
        v1::server_proof(&sk_hw, &sn, &cn, &v1::V1_DEFAULT_DEVICE_ID)
    );
    let v1_blocks = engine.blocks.get();
    assert!(v1_blocks > 0, "v1 helpers must invoke BlockCipher128");

    // SEC2 KDF + commitment + code + key-wrap helpers
    let prk = sec2::extract_with_engine(dyn_engine, Some(&key), &z);
    assert_eq!(prk, sec2::extract(Some(&key), &z));

    let tc = sec2::claim_transcript(0, &uid, &qc, &qd, &cn, &sn);
    let kh_hw = sec2::key_hierarchy_with_engine(dyn_engine, &key, &uid);
    let kh_sw = sec2::key_hierarchy(&key, &uid);
    assert_eq!(kh_hw.k_ext, kh_sw.k_ext);
    assert_eq!(kh_hw.k_conf, kh_sw.k_conf);
    assert_eq!(kh_hw.k_lan, kh_sw.k_lan);
    assert_eq!(kh_hw.k_v1_derived, kh_sw.k_v1_derived);
    assert_eq!(
        sec2::k_v1_at_rest_with_engine(dyn_engine, &key, &uid, false),
        sec2::k_v1_at_rest(&key, &uid, false)
    );

    let sks_hw = sec2::session_keys_with_engine(dyn_engine, &prk, &tc).unwrap();
    let sks_sw = sec2::session_keys(&prk, &tc).unwrap();
    assert_eq!(sks_hw.k_h2d, sks_sw.k_h2d);
    assert_eq!(sks_hw.k_d2h, sks_sw.k_d2h);
    assert_eq!(sks_hw.sid, sks_sw.sid);

    assert_eq!(
        sec2::commitment_with_engine(dyn_engine, &sn, &uid, &qd, &qc),
        sec2::commitment(&sn, &uid, &qd, &qc)
    );
    assert_eq!(
        sec2::code_raw_with_engine(dyn_engine, &cn, &uid, &qc, &qd, &sn),
        sec2::code_raw(&cn, &uid, &qc, &qd, &sn)
    );

    let k_new = [0x99u8; 16];
    let wrapped = sec2::wrap_claim_key_with_engine(dyn_engine, &key, &uid, &k_new);
    assert_eq!(wrapped, sec2::wrap_claim_key(&key, &uid, &k_new));
    assert_eq!(
        sec2::unwrap_claim_key_with_engine(dyn_engine, &key, &uid, &wrapped),
        Some(k_new)
    );
    let mut tampered = wrapped;
    tampered[0] ^= 0x01;
    assert_eq!(
        sec2::unwrap_claim_key_with_engine(dyn_engine, &key, &uid, &tampered),
        None
    );
    assert!(
        engine.blocks.get() > v1_blocks,
        "SEC2 helpers must invoke BlockCipher128"
    );
}

#[test]
fn od184_verify_block_cipher128_matches_software_accepts_good_and_rejects_bad() {
    use od_crypto_rust::{BlockCipher128, SoftwareAes128};
    struct CorruptAes;
    impl BlockCipher128 for CorruptAes {
        fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
            SoftwareAes128.encrypt_block(key, block);
            block[0] ^= 0x01;
        }
    }

    assert!(od_crypto_rust::verify_block_cipher128_matches_software(
        &SoftwareAes128
    ));
    assert!(!od_crypto_rust::verify_block_cipher128_matches_software(
        &CorruptAes
    ));
}

#[test]
fn od184_handshakes_execute_injected_block_cipher128() {
    use core::cell::Cell;
    use od_crypto_rust::handshake::{
        Sec2AuthClient, Sec2AuthDevice, Sec2ClaimClient, Sec2ClaimDevice, V1AuthClient,
    };
    use od_crypto_rust::{BlockCipher128, SoftwareAes128};

    struct CountingAes {
        blocks: Cell<usize>,
    }
    impl BlockCipher128 for CountingAes {
        fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
            self.blocks.set(self.blocks.get() + 1);
            SoftwareAes128.encrypt_block(key, block);
        }
    }

    let engine = CountingAes {
        blocks: Cell::new(0),
    };
    let key = [0x21u8; 16];
    let uid = [0x32u8; 8];
    let nc = [0x43u8; 16];
    let nd = [0x54u8; 16];
    let qc = [0x65u8; 64];
    let qd = [0x76u8; 64];
    let z = [0x87u8; 32];
    let k_new = [0x98u8; 16];

    // 1. V1AuthClient uses injected engine for challenge MAC + session key/id + server proof.
    let mut v1_cli = V1AuthClient::new(key);
    let mut challenge_reply = [0u8; 23];
    challenge_reply[0] = 0x00;
    challenge_reply[1] = 0x50;
    challenge_reply[2] = od_proto::generated::wire_constants::AUTH_STATUS_CHALLENGE as u8;
    challenge_reply[3..19].copy_from_slice(&nd);
    challenge_reply[19..23].copy_from_slice(&v1::V1_DEFAULT_DEVICE_ID);
    let mut step2 = [0u8; 34];
    let n = v1_cli
        .handle_challenge_with_nonce_and_engine::<()>(&engine, nc, &challenge_reply, &mut step2)
        .unwrap();
    assert_eq!(n, 34);
    let expected_sk = v1::derive_session_key(&key, &nc, &nd, &v1::V1_DEFAULT_DEVICE_ID);
    let expected_proof = v1::server_proof(&expected_sk, &nd, &nc, &v1::V1_DEFAULT_DEVICE_ID);
    let mut proof_reply = [0u8; 19];
    proof_reply[0] = 0x00;
    proof_reply[1] = 0x50;
    proof_reply[2] = 0x00;
    proof_reply[3..19].copy_from_slice(&expected_proof);
    let sess = v1_cli
        .verify_proof_with_engine::<()>(&engine, &proof_reply)
        .unwrap();
    assert_eq!(sess.session_key, expected_sk);
    let after_v1 = engine.blocks.get();
    assert!(after_v1 > 0);

    // 2. SEC2 claim device + client execute injected engine end-to-end.
    let mut claim_dev = Sec2ClaimDevice::new(uid, 0, 120);
    claim_dev.set_claim_mode(true);
    let mut claim_cli = Sec2ClaimClient::new(uid, qc, nc);
    let mut begin_body = [0u8; 66];
    let bl = claim_cli.encode_begin_body(80, &mut begin_body).unwrap();
    let mut begin_reply = [0u8; 81];
    let brl = claim_dev
        .handle_begin_with_engine(
            &engine,
            &begin_body[..bl],
            qd,
            nd,
            k_new,
            |_| Ok::<_, ()>(z),
            &mut begin_reply,
        )
        .unwrap();
    let mut nonce_body = [0u8; 16];
    let nl = claim_cli
        .handle_begin_reply(&begin_reply[..brl], |_| Ok::<_, ()>(z), &mut nonce_body)
        .unwrap();
    let mut nonce_reply = [0u8; 44];
    let (nrl, dev_code) = claim_dev
        .handle_nonce_with_engine::<()>(&engine, &nonce_body[..nl], &mut nonce_reply)
        .unwrap();
    let mut confirm_body = [0u8; 16];
    let (cl, cli_code) = claim_cli
        .handle_nonce_reply_with_engine::<()>(&engine, &nonce_reply[..nrl], &mut confirm_body)
        .unwrap();
    assert_eq!(dev_code, cli_code);
    let mut confirm_reply = [0u8; 18];
    let (crl, dev_out) = claim_dev
        .handle_confirm::<()>(&confirm_body[..cl], &mut confirm_reply)
        .unwrap();
    let cli_out = claim_cli
        .handle_confirm_reply::<()>(&confirm_reply[..crl])
        .unwrap();
    assert_eq!(dev_out.k_new, k_new);
    assert_eq!(cli_out.k_new, k_new);
    let after_claim = engine.blocks.get();
    assert!(after_claim > after_v1);

    // 3. SEC2 auth device + client execute injected engine end-to-end.
    let mut auth_dev = Sec2AuthDevice::new_with_engine(&engine, uid, 0, &k_new, 120);
    let mut auth_cli = Sec2AuthClient::new_with_engine(&engine, uid, &k_new, qc, nc);
    let mut hello_body = [0u8; 82];
    let hl = auth_cli.encode_hello_body(80, &mut hello_body).unwrap();
    let mut hello_reply = [0u8; 81];
    let hrl = auth_dev
        .handle_hello_with_engine(
            &engine,
            &hello_body[..hl],
            qd,
            nd,
            |_| Ok::<_, ()>(z),
            &mut hello_reply,
        )
        .unwrap();
    let mut fin_body = [0u8; 16];
    let fl = auth_cli
        .handle_hello_reply_with_engine(
            &engine,
            &hello_reply[..hrl],
            |_| Ok::<_, ()>(z),
            &mut fin_body,
        )
        .unwrap();
    let mut fin_reply = [0u8; 18];
    let (frl, dev_auth) = auth_dev
        .handle_finish::<()>(&fin_body[..fl], &mut fin_reply)
        .unwrap();
    let cli_auth = auth_cli
        .handle_finish_reply::<()>(&fin_reply[..frl])
        .unwrap();
    assert_eq!(dev_auth.session_keys.k_h2d, cli_auth.session_keys.k_h2d);
    assert_eq!(dev_auth.session_keys.k_d2h, cli_auth.session_keys.k_d2h);
    assert!(engine.blocks.get() > after_claim);
}

#[test]
fn v6_rotation_vectors_and_sealed_wire_frames() {
    use od_crypto_rust::handshake::{
        decode_sec2_key_empty_ack, decode_sec2_key_request, decode_sec2_key_rotate_reply,
        encode_sec2_key_ack, encode_sec2_key_nack, encode_sec2_key_rotate_confirm_req,
        encode_sec2_key_rotate_req, encode_sec2_key_unclaim_req, HandshakeError, Sec2KeyDevice,
        Sec2KeyRequest, SEC2_KEY_REPLY_MAX_LEN,
    };
    use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, SoftwareAes128};
    use od_proto::crypto::{
        open_sec2_d2h_with, open_sec2_h2d_with, seal_sec2_d2h_with, seal_sec2_h2d_with,
    };
    use od_proto::generated::wire_constants as wire;

    let v: serde_json::Value = serde_json::from_str(SEC2_VECTORS_JSON).unwrap();
    let v6 = &v["V6_rotation"];
    let uid: [u8; 8] = unhex(v6["uid"].as_str().unwrap()).try_into().unwrap();
    let sid: [u8; 16] = unhex(v6["sid"].as_str().unwrap()).try_into().unwrap();
    let k_new: [u8; 16] = unhex(v6["K_new"].as_str().unwrap()).try_into().unwrap();
    let expected_k_conf: [u8; 16] = unhex(v6["K_conf_new"].as_str().unwrap())
        .try_into()
        .unwrap();
    let expected_tag: [u8; 16] = unhex(v6["rotate_tag"].as_str().unwrap())
        .try_into()
        .unwrap();
    let expected_k_v1_at_rest: [u8; 16] = unhex(v6["K_v1_new_at_rest"].as_str().unwrap())
        .try_into()
        .unwrap();

    assert_eq!(sec2::key_hierarchy(&k_new, &uid).k_conf, expected_k_conf);
    assert_eq!(sec2::rotate_confirm_tag(&k_new, &uid, &sid), expected_tag);
    assert_eq!(
        sec2::k_v1_at_rest(&k_new, &uid, false),
        expected_k_v1_at_rest
    );

    let sealed = &v6["sealed"];
    let k_h2d: [u8; 16] = unhex(sealed["k_h2d"].as_str().unwrap()).try_into().unwrap();
    let k_d2h: [u8; 16] = unhex(sealed["k_d2h"].as_str().unwrap()).try_into().unwrap();

    let mut h2d_tx = 0u32;
    let mut h2d_rx = 0u32;
    let mut d2h_tx = 0u32;
    let mut d2h_rx = 0u32;

    // 1. ROTATE request (ctr 1) -> device stages K_new -> ROTATE reply (ctr 1).
    let rot_req_plain = encode_sec2_key_rotate_req();
    let mut wire_buf = [0u8; 64];
    let n = seal_sec2_h2d_with(
        &rot_req_plain,
        &mut wire_buf,
        &mut h2d_tx,
        |n, aad, b, t| ccm_seal_in_place(&SoftwareAes128, &k_h2d, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        &wire_buf[..n],
        unhex(sealed["ROTATE_request_ctr1"].as_str().unwrap()).as_slice()
    );

    let mut plain_buf = [0u8; 64];
    let pn = open_sec2_h2d_with(
        &wire_buf[..n],
        &mut plain_buf,
        &mut h2d_rx,
        |n, aad, b, t| ccm_open_in_place(&SoftwareAes128, &k_h2d, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        decode_sec2_key_request(&plain_buf[..pn]),
        Ok(Sec2KeyRequest::Rotate)
    );

    let mut dev = Sec2KeyDevice::new();
    let mut reply_plain = [0u8; SEC2_KEY_REPLY_MAX_LEN];
    let rn = dev.stage_rotate(k_new, &mut reply_plain);
    assert!(dev.has_pending_rotate());

    let n = seal_sec2_d2h_with(
        &reply_plain[..rn],
        &mut wire_buf,
        &mut d2h_tx,
        |n, aad, b, t| ccm_seal_in_place(&SoftwareAes128, &k_d2h, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        &wire_buf[..n],
        unhex(sealed["ROTATE_reply_ctr1"].as_str().unwrap()).as_slice()
    );

    let pn = open_sec2_d2h_with(
        &wire_buf[..n],
        &mut plain_buf,
        &mut d2h_rx,
        |n, aad, b, t| ccm_open_in_place(&SoftwareAes128, &k_d2h, n, aad, b, t),
    )
    .unwrap();
    let decoded_k_new = decode_sec2_key_rotate_reply(&plain_buf[..pn]).unwrap();
    assert_eq!(decoded_k_new, k_new);

    // 2. ROTATE_CONFIRM request (ctr 2) -> device verifies tag -> ROTATE_CONFIRM reply (ctr 2).
    let confirm_req_plain = encode_sec2_key_rotate_confirm_req(&decoded_k_new, &uid, &sid);
    let n = seal_sec2_h2d_with(
        &confirm_req_plain,
        &mut wire_buf,
        &mut h2d_tx,
        |n, aad, b, t| ccm_seal_in_place(&SoftwareAes128, &k_h2d, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        &wire_buf[..n],
        unhex(sealed["ROTATE_CONFIRM_request_ctr2"].as_str().unwrap()).as_slice()
    );

    let pn = open_sec2_h2d_with(
        &wire_buf[..n],
        &mut plain_buf,
        &mut h2d_rx,
        |n, aad, b, t| ccm_open_in_place(&SoftwareAes128, &k_h2d, n, aad, b, t),
    )
    .unwrap();
    let Sec2KeyRequest::RotateConfirm { tag } = decode_sec2_key_request(&plain_buf[..pn]).unwrap()
    else {
        panic!("expected RotateConfirm");
    };
    assert_eq!(tag, expected_tag);
    assert_eq!(dev.verify_rotate_confirm(&uid, &sid, &tag), Ok(k_new));
    assert!(!dev.has_pending_rotate());

    let mut ack_plain = [0u8; 3];
    let an = encode_sec2_key_ack(wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8, &mut ack_plain);
    let n = seal_sec2_d2h_with(
        &ack_plain[..an],
        &mut wire_buf,
        &mut d2h_tx,
        |n, aad, b, t| ccm_seal_in_place(&SoftwareAes128, &k_d2h, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        &wire_buf[..n],
        unhex(sealed["ROTATE_CONFIRM_reply_ctr2"].as_str().unwrap()).as_slice()
    );
    let pn = open_sec2_d2h_with(
        &wire_buf[..n],
        &mut plain_buf,
        &mut d2h_rx,
        |n, aad, b, t| ccm_open_in_place(&SoftwareAes128, &k_d2h, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        decode_sec2_key_empty_ack(wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8, &plain_buf[..pn]),
        Ok(())
    );

    // 3. UNCLAIM request (ctr 3) matches official vector byte-for-byte.
    let unclaim_req_plain = encode_sec2_key_unclaim_req();
    let n = seal_sec2_h2d_with(
        &unclaim_req_plain,
        &mut wire_buf,
        &mut h2d_tx,
        |n, aad, b, t| ccm_seal_in_place(&SoftwareAes128, &k_h2d, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        &wire_buf[..n],
        unhex(sealed["UNCLAIM_request_ctr3"].as_str().unwrap()).as_slice()
    );
    let pn = open_sec2_h2d_with(
        &wire_buf[..n],
        &mut plain_buf,
        &mut h2d_rx,
        |n, aad, b, t| ccm_open_in_place(&SoftwareAes128, &k_h2d, n, aad, b, t),
    )
    .unwrap();
    assert_eq!(
        decode_sec2_key_request(&plain_buf[..pn]),
        Ok(Sec2KeyRequest::Unclaim)
    );

    // 4. Negative / boundary checks: confirm without pending, wrong tag clears pending,
    // bad unclaim guard, wrong lengths, NACK decoding.
    assert_eq!(
        dev.verify_rotate_confirm(&uid, &sid, &expected_tag),
        Err(wire::OD_SEC_ERR_BAD_STATE as u8)
    );
    dev.stage_rotate(k_new, &mut reply_plain);
    let mut bad_tag = expected_tag;
    bad_tag[0] ^= 0x01;
    assert_eq!(
        dev.verify_rotate_confirm(&uid, &sid, &bad_tag),
        Err(wire::OD_SEC_ERR_AUTH_FAILED as u8)
    );
    assert!(
        !dev.has_pending_rotate(),
        "failed confirm must drop pending K_new"
    );
    assert_eq!(
        decode_sec2_key_request(&[0x00, 0x57, 0x03, 0xA5, 0x5B]),
        Err((0x03, wire::OD_SEC_ERR_MALFORMED as u8))
    );
    assert_eq!(
        decode_sec2_key_request(&[0x00, 0x57, 0x01, 0x00]),
        Err((0x01, wire::OD_SEC_ERR_MALFORMED as u8))
    );
    let mut nack = [0u8; 4];
    let nn = encode_sec2_key_nack(0x02, wire::OD_SEC_ERR_STORAGE_ERROR as u8, &mut nack);
    assert_eq!(
        decode_sec2_key_empty_ack(0x02, &nack[..nn]),
        Err(HandshakeError::Rejected(
            wire::OD_SEC_ERR_STORAGE_ERROR as u8
        ))
    );
}
