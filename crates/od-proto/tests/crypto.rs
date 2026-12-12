use od_proto::crypto::{
    CryptoBackend, DeterministicStubCrypto, KeySlot, StubCryptoError, CRYPTO_NONCE_LEN,
    CRYPTO_TAG_LEN,
};

#[test]
fn deterministic_stub_random_seal_open_and_error_propagation() {
    let mut a = DeterministicStubCrypto::new(0x1234_5678);
    let mut b = DeterministicStubCrypto::new(0x1234_5678);
    let mut r1 = [0u8; 16];
    let mut r2 = [0u8; 16];
    a.fill_random(&mut r1).unwrap();
    b.fill_random(&mut r2).unwrap();
    assert_eq!(r1, r2);

    let nonce = [0x01u8; CRYPTO_NONCE_LEN];
    let aad = b"session-aad";
    let mut buf = *b"hello opendisplay";
    let mut tag = [0u8; CRYPTO_TAG_LEN];

    a.seal_in_place(KeySlot(2), &nonce, aad, &mut buf, &mut tag)
        .unwrap();
    assert_ne!(&buf, b"hello opendisplay");

    // Tampered tag fails authentication.
    let mut bad_tag = tag;
    bad_tag[0] ^= 1;
    assert_eq!(
        a.open_in_place(KeySlot(2), &nonce, aad, &mut buf, &bad_tag),
        Err(StubCryptoError::AuthenticationFailed)
    );

    // Valid tag decrypts in place.
    a.open_in_place(KeySlot(2), &nonce, aad, &mut buf, &tag)
        .unwrap();
    assert_eq!(&buf, b"hello opendisplay");

    // RNG failure propagates.
    a.fail_rng = true;
    assert_eq!(a.fill_random(&mut r1), Err(StubCryptoError::RngUnavailable));
}
