//! Hardware-only (`--no-default-features`) integration test proving that `od-crypto-rust`
//! compiles and executes `*_with_engine` handshakes, `RustCryptoBackend::with_aes_engine`,
//! `BlockCipher128`, `P256Provider`, and `Sha256Hasher` with zero `sw-*` features enabled
//! (`OD-194`).

use std::sync::atomic::{AtomicUsize, Ordering};

use od_crypto_rust::handshake::{
    Sec2AuthClient, Sec2AuthDevice, Sec2ClaimClient, Sec2ClaimDevice, V1AuthClient, H2D_KEY_SLOT,
};
use od_crypto_rust::sec2::ecdh::{EcdhError, P256Provider};
use od_crypto_rust::sec2::POINT_LEN;
use od_crypto_rust::sha256::{Sha256Hasher, SHA256_LEN};
use od_crypto_rust::{v1, BlockCipher128, RandomSource, RustCryptoBackend};
use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN,
};
use od_proto::generated::wire_constants as wire;

/// Deterministic non-cryptographic test `BlockCipher128` that counts block invocations so we
/// prove `*_with_engine` routes every AES-128 block operation through the injected engine.
struct CountingTestBlockCipher {
    calls: AtomicUsize,
}

impl CountingTestBlockCipher {
    const fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

impl BlockCipher128 for CountingTestBlockCipher {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        // Simple deterministic mixing (test-only; never used for real security).
        for round in 0..4u8 {
            let mut acc = round.wrapping_mul(0x9E);
            for i in 0..16 {
                let b = block[i] ^ key[(i + usize::from(round)) & 15] ^ acc;
                let mixed = b.rotate_left(3).wrapping_add(key[(15 - i) & 15]);
                block[i] = mixed;
                acc = acc.wrapping_add(mixed);
            }
        }
    }
}

struct SharedCipher<'a>(&'a CountingTestBlockCipher);

impl BlockCipher128 for SharedCipher<'_> {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.0.encrypt_block(key, block);
    }
}

struct DetRandom(u64);

impl RandomSource for DetRandom {
    type Error = core::convert::Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (self.0 >> 32) as u8;
        }
        Ok(())
    }
}

struct MockHwP256;

impl P256Provider for MockHwP256 {
    fn is_valid_point(&self, pub_xy: &[u8; POINT_LEN]) -> bool {
        pub_xy.iter().any(|&b| b != 0)
    }

    fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError> {
        if scalar.iter().all(|&b| b == 0) {
            return Err(EcdhError::InvalidScalar);
        }
        let mut out = [0u8; POINT_LEN];
        out[..32].copy_from_slice(scalar);
        for i in 0..32 {
            out[32 + i] = scalar[i] ^ 0xA5;
        }
        Ok(out)
    }

    fn agree_with_scalar(
        &self,
        scalar: &[u8; 32],
        peer_xy: &[u8; POINT_LEN],
    ) -> Result<[u8; 32], EcdhError> {
        if scalar.iter().all(|&b| b == 0) {
            return Err(EcdhError::InvalidScalar);
        }
        if !self.is_valid_point(peer_xy) {
            return Err(EcdhError::BadPoint);
        }
        // Symmetric in (scalar, peer_scalar) for mock test points derived by public_from_scalar.
        let mut z = [0u8; 32];
        for i in 0..32 {
            z[i] = scalar[i].wrapping_add(peer_xy[i]);
        }
        Ok(z)
    }
}

struct MockHwSha256 {
    state: [u8; SHA256_LEN],
    len: u64,
}

impl MockHwSha256 {
    const fn new() -> Self {
        Self {
            state: [0x5A; SHA256_LEN],
            len: 0,
        }
    }
}

impl Sha256Hasher for MockHwSha256 {
    fn reset(&mut self) {
        self.state = [0x5A; SHA256_LEN];
        self.len = 0;
    }

    fn update(&mut self, data: &[u8]) {
        for &b in data {
            let idx = (self.len as usize) % SHA256_LEN;
            self.state[idx] = self.state[idx].rotate_left(1) ^ b ^ (self.len as u8);
            self.len += 1;
        }
    }

    fn finalize(&mut self) -> [u8; SHA256_LEN] {
        self.state
    }
}

#[test]
fn hw_engine_aead_and_v1_handshake_compile_and_pass_without_sw_features() {
    let engine = CountingTestBlockCipher::new();
    let master_key = [0x42u8; CRYPTO_KEY_LEN];
    let mut backend =
        RustCryptoBackend::<_, 2, _>::with_aes_engine(DetRandom(7), SharedCipher(&engine));
    backend
        .set_key::<core::convert::Infallible>(H2D_KEY_SLOT, master_key)
        .unwrap();

    // AEAD seal + open + tamper rejection through injected BlockCipher128.
    let nonce = [0x11u8; CRYPTO_NONCE_LEN];
    let aad = [0x00u8, 0x70u8];
    let mut buf = *b"hello-hw";
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    backend
        .seal_in_place(H2D_KEY_SLOT, &nonce, &aad, &mut buf, &mut tag)
        .unwrap();
    assert_ne!(&buf, b"hello-hw");
    backend
        .open_in_place(H2D_KEY_SLOT, &nonce, &aad, &mut buf, &tag)
        .unwrap();
    assert_eq!(&buf, b"hello-hw");

    let mut bad_tag = tag;
    bad_tag[0] ^= 0x01;
    assert_eq!(
        backend.open_in_place(H2D_KEY_SLOT, &nonce, &aad, &mut buf, &bad_tag),
        Err(CryptoOpenError::AuthenticationFailed)
    );

    // V1 client handshake through *_with_engine.
    let server_nonce = [0x22u8; 16];
    let dev_id = [0x33u8; 4];
    let mut challenge_reply = [0u8; 23];
    challenge_reply[0] = wire::RESP_ACK as u8;
    challenge_reply[1] = wire::CMD_AUTHENTICATE as u8;
    challenge_reply[2] = wire::AUTH_STATUS_CHALLENGE as u8;
    challenge_reply[3..19].copy_from_slice(&server_nonce);
    challenge_reply[19..23].copy_from_slice(&dev_id);

    let mut client = V1AuthClient::new(master_key);
    let mut resp_buf = [0u8; 64];
    let resp_len = client
        .handle_challenge_with_engine(&mut backend, &engine, &challenge_reply, &mut resp_buf)
        .unwrap();
    assert_eq!(resp_len, 34);
    let client_nonce: [u8; 16] = resp_buf[2..18].try_into().unwrap();
    let sk = v1::derive_session_key_with_engine(
        &engine,
        &master_key,
        &client_nonce,
        &server_nonce,
        &dev_id,
    );
    let sid = v1::derive_session_id_with_engine(&engine, &sk, &client_nonce, &server_nonce);
    let proof = v1::server_proof_with_engine(&engine, &sk, &server_nonce, &client_nonce, &dev_id);

    let mut proof_reply = [0u8; 19];
    proof_reply[0] = wire::RESP_ACK as u8;
    proof_reply[1] = wire::CMD_AUTHENTICATE as u8;
    proof_reply[2] = wire::AUTH_STATUS_SUCCESS as u8;
    proof_reply[3..19].copy_from_slice(&proof);

    let session = client
        .verify_proof_with_engine::<()>(&engine, &proof_reply)
        .unwrap();
    assert_eq!(session.session_key, sk);
    assert_eq!(session.session_id, sid);
    assert!(
        engine.calls() > 0,
        "expected injected BlockCipher128 to be invoked"
    );
}

#[test]
fn hw_engine_sec2_claim_and_auth_compile_and_pass_without_sw_features() {
    let engine = CountingTestBlockCipher::new();
    let p256_impl = MockHwP256;
    let p256: &dyn P256Provider = &p256_impl;

    let uid = [0xABu8; 8];
    let d_client = [0x12u8; 32];
    let d_device = [0x34u8; 32];
    let qc = p256.public_from_scalar(&d_client).unwrap();
    let qd = p256.public_from_scalar(&d_device).unwrap();
    assert!(p256.is_valid_point(&qc));
    assert!(p256.is_valid_point(&qd));
    let z_client = p256.agree_with_scalar(&d_client, &qd).unwrap();
    let z_device = p256.agree_with_scalar(&d_device, &qc).unwrap();
    assert_eq!(z_client, z_device);

    // SEC2 claim flow using *_with_engine.
    let nc = [0x55u8; 16];
    let nd = [0x66u8; 16];
    let k_new = [0x77u8; 16];
    let mut claim_dev = Sec2ClaimDevice::new(uid, 0, 60);
    let mut claim_cli = Sec2ClaimClient::new(uid, qc, nc);

    let mut begin_body = [0u8; 96];
    let begin_len = claim_cli.encode_begin_body(240, &mut begin_body).unwrap();
    let mut begin_reply = [0u8; 128];
    assert_eq!(
        claim_dev.handle_begin_with_engine(
            &engine,
            &begin_body[..begin_len],
            qd,
            nd,
            k_new,
            |_| Ok::<_, ()>(z_device),
            &mut begin_reply,
        ),
        Err(od_crypto_rust::handshake::HandshakeError::Rejected(
            wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
        ))
    );
    claim_dev.set_claim_mode(true);
    let begin_reply_len = claim_dev
        .handle_begin_with_engine(
            &engine,
            &begin_body[..begin_len],
            qd,
            nd,
            k_new,
            |_| Ok::<_, ()>(z_device),
            &mut begin_reply,
        )
        .unwrap();

    let mut nonce_body = [0u8; 32];
    let nonce_len = claim_cli
        .handle_begin_reply(
            &begin_reply[..begin_reply_len],
            |_| Ok::<_, ()>(z_client),
            &mut nonce_body,
        )
        .unwrap();
    let mut nonce_reply = [0u8; 128];
    let (nonce_reply_len, dev_code) = claim_dev
        .handle_nonce_with_engine::<()>(&engine, &nonce_body[..nonce_len], &mut nonce_reply)
        .unwrap();

    let mut confirm_body = [0u8; 32];
    let (confirm_len, cli_code) = claim_cli
        .handle_nonce_reply_with_engine::<()>(
            &engine,
            &nonce_reply[..nonce_reply_len],
            &mut confirm_body,
        )
        .unwrap();
    assert_eq!(dev_code, cli_code);

    let mut confirm_reply = [0u8; 64];
    let (confirm_reply_len, dev_claimed) = claim_dev
        .handle_confirm::<()>(&confirm_body[..confirm_len], &mut confirm_reply)
        .unwrap();
    let cli_claimed = claim_cli
        .handle_confirm_reply::<()>(&confirm_reply[..confirm_reply_len])
        .unwrap();
    assert_eq!(dev_claimed.k_new, k_new);
    assert_eq!(cli_claimed.k_new, k_new);
    assert_eq!(
        dev_claimed.session_keys.k_h2d,
        cli_claimed.session_keys.k_h2d
    );
    assert_eq!(
        dev_claimed.session_keys.k_d2h,
        cli_claimed.session_keys.k_d2h
    );
    assert_eq!(dev_claimed.session_keys.sid, cli_claimed.session_keys.sid);

    // SEC2 auth flow using *_with_engine.
    let mut auth_dev = Sec2AuthDevice::new_with_engine(&engine, uid, 0, &k_new, 60);
    let mut auth_cli = Sec2AuthClient::new_with_engine(&engine, uid, &k_new, qc, nc);
    let mut hello_body = [0u8; 96];
    let hello_len = auth_cli.encode_hello_body(240, &mut hello_body).unwrap();
    let mut hello_reply = [0u8; 128];
    let hello_reply_len = auth_dev
        .handle_hello_with_engine(
            &engine,
            &hello_body[..hello_len],
            qd,
            nd,
            |_| Ok::<_, ()>(z_device),
            &mut hello_reply,
        )
        .unwrap();
    let mut finish_body = [0u8; 32];
    let finish_len = auth_cli
        .handle_hello_reply_with_engine(
            &engine,
            &hello_reply[..hello_reply_len],
            |_| Ok::<_, ()>(z_client),
            &mut finish_body,
        )
        .unwrap();
    let mut finish_reply = [0u8; 64];
    let (finish_reply_len, dev_session) = auth_dev
        .handle_finish::<()>(&finish_body[..finish_len], &mut finish_reply)
        .unwrap();
    let cli_session = auth_cli
        .handle_finish_reply::<()>(&finish_reply[..finish_reply_len])
        .unwrap();
    assert_eq!(
        dev_session.session_keys.k_h2d,
        cli_session.session_keys.k_h2d
    );
    assert_eq!(
        dev_session.session_keys.k_d2h,
        cli_session.session_keys.k_d2h
    );
    assert_eq!(dev_session.session_keys.sid, cli_session.session_keys.sid);
}

#[test]
fn hw_sha256_trait_supports_reset_and_streaming_without_sw_features() {
    let mut h = MockHwSha256::new();
    h.update(b"part1");
    h.update(b"part2");
    let d1 = h.finalize();

    let mut h2 = MockHwSha256::new();
    h2.update(b"garbage");
    h2.reset();
    h2.update(b"part1part2");
    let d2 = h2.finalize();
    assert_eq!(d1, d2);
}
