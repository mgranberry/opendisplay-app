//! Externalized pure-Rust cryptography trait (`no_std`, zero primitive dependencies).

/// AEAD / MAC tag length in bytes.
pub const CRYPTO_TAG_LEN: usize = 16;
/// AEAD nonce length in bytes.
pub const CRYPTO_NONCE_LEN: usize = 12;
/// Symmetric key length in bytes.
pub const CRYPTO_KEY_LEN: usize = 16;

/// Caller-owned key slot selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeySlot(pub u8);

/// Explicit session outcome for cryptographic operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryptoSessionOutcome<E> {
    Accepted,
    AuthenticationFailed,
    BackendError(E),
}

/// Externalized cryptography boundary injected by `no_std` or host callers.
pub trait CryptoBackend {
    type Error: core::fmt::Debug;

    /// Fills `dest` with random bytes (or deterministic test bytes).
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error>;

    /// Computes a 16-byte transcript MAC for `aad` under `slot`.
    fn transcript_mac(
        &mut self,
        slot: KeySlot,
        aad: &[u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error>;

    /// Encrypts `buf` in place under `slot`, `nonce`, and `aad`, writing the 16-byte tag.
    fn seal_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error>;

    /// Decrypts and authenticates `buf` in place under `slot`, `nonce`, `aad`, and `tag`.
    fn open_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error>;
}

/// Deterministic stub backend for session tests and Quint ITF trace replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeterministicStubCrypto {
    seed: u64,
    pub fail_rng: bool,
    pub fail_open: bool,
}

/// Error returned by `DeterministicStubCrypto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubCryptoError {
    RngUnavailable,
    AuthenticationFailed,
}

impl DeterministicStubCrypto {
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            fail_rng: false,
            fail_open: false,
        }
    }

    fn next_byte(&mut self) -> u8 {
        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.seed >> 56) as u8
    }

    fn compute_tag(
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &[u8],
    ) -> [u8; CRYPTO_TAG_LEN] {
        let mut tag = [slot.0; CRYPTO_TAG_LEN];
        for (i, &b) in nonce.iter().enumerate() {
            tag[i % CRYPTO_TAG_LEN] ^= b;
        }
        for (i, &b) in aad.iter().enumerate() {
            tag[i % CRYPTO_TAG_LEN] = tag[i % CRYPTO_TAG_LEN].wrapping_add(b);
        }
        for (i, &b) in buf.iter().enumerate() {
            tag[i % CRYPTO_TAG_LEN] ^= b;
        }
        tag
    }
}

impl CryptoBackend for DeterministicStubCrypto {
    type Error = StubCryptoError;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        if self.fail_rng {
            return Err(StubCryptoError::RngUnavailable);
        }
        for b in dest.iter_mut() {
            *b = self.next_byte();
        }
        Ok(())
    }

    fn transcript_mac(
        &mut self,
        slot: KeySlot,
        aad: &[u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error> {
        *out_tag = Self::compute_tag(slot, &[0u8; CRYPTO_NONCE_LEN], aad, &[]);
        Ok(())
    }

    fn seal_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b ^= nonce[i % CRYPTO_NONCE_LEN] ^ slot.0;
        }
        *out_tag = Self::compute_tag(slot, nonce, aad, buf);
        Ok(())
    }

    fn open_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error> {
        if self.fail_open {
            return Err(StubCryptoError::AuthenticationFailed);
        }
        let expected = Self::compute_tag(slot, nonce, aad, buf);
        if expected != *tag {
            return Err(StubCryptoError::AuthenticationFailed);
        }
        for (i, b) in buf.iter_mut().enumerate() {
            *b ^= nonce[i % CRYPTO_NONCE_LEN] ^ slot.0;
        }
        Ok(())
    }
}
