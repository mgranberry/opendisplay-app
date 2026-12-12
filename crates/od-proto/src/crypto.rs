//! Externalized pure-Rust cryptography trait (`no_std`, zero primitive dependencies).

/// SEC2 transcript MAC length in bytes.
pub const TRANSCRIPT_MAC_LEN: usize = 16;
/// SEC2 AES-CCM record tag length, from `ENCRYPTION_TAG_SIZE`.
pub const CRYPTO_TAG_LEN: usize = crate::generated::wire_constants::ENCRYPTION_TAG_SIZE as usize;
/// SEC2 AES-CCM nonce length derived from direction, counter, and eight zero bytes.
pub const CRYPTO_NONCE_LEN: usize = 13;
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

/// Separates a peer's invalid authenticator from a local crypto engine failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryptoOpenError<E> {
    AuthenticationFailed,
    Backend(E),
}

/// Result of an authenticated notification attempt in a protocol session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureNotificationResult<'a, E> {
    Ignored,
    Rejected(crate::response::DecodeError),
    Crypto(CryptoSessionOutcome<E>),
    Notification(crate::response::Response<'a>),
}

/// Failure while reading a SEC2 record, independent of operation routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sec2RecordError<E> {
    InvalidFrame,
    ReplayCounter,
    AuthenticationFailed,
    Backend(E),
}

/// Externalized cryptography boundary injected by `no_std` or host callers.
pub trait CryptoBackend {
    type Error: core::fmt::Debug;

    /// Fills `dest` with random bytes (or deterministic test bytes).
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error>;

    /// Computes a 16-byte transcript MAC for `transcript` under `slot`.
    fn transcript_mac(
        &mut self,
        slot: KeySlot,
        transcript: &[u8],
        out_tag: &mut [u8; TRANSCRIPT_MAC_LEN],
    ) -> Result<(), Self::Error>;

    /// Encrypts `buf` in place under caller-selected key slot, nonce and AAD,
    /// writing the SEC2 12-byte record tag. The protocol session owns record
    /// formatting; key material remains inside the backend.
    fn seal_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error>;

    /// Decrypts and authenticates in place. Authentication failure is distinct
    /// from a local backend fault so callers can choose the correct session action.
    fn open_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<Self::Error>>;
}

/// Deterministic stub backend for session tests and Quint ITF trace replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeterministicStubCrypto {
    seed: u64,
    pub fail_rng: bool,
    pub fail_seal: bool,
    pub fail_open: bool,
    pub fail_backend: bool,
}

/// Error returned by `DeterministicStubCrypto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubCryptoError {
    RngUnavailable,
    AuthenticationFailed,
    BackendUnavailable,
}

impl DeterministicStubCrypto {
    pub const fn new(seed: u64) -> Self {
        Self {
            seed,
            fail_rng: false,
            fail_seal: false,
            fail_open: false,
            fail_backend: false,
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
    ) -> [u8; TRANSCRIPT_MAC_LEN] {
        let mut tag = [slot.0; TRANSCRIPT_MAC_LEN];
        for (i, &b) in nonce.iter().enumerate() {
            tag[i % TRANSCRIPT_MAC_LEN] ^= b;
        }
        for (i, &b) in aad.iter().enumerate() {
            tag[i % TRANSCRIPT_MAC_LEN] = tag[i % TRANSCRIPT_MAC_LEN].wrapping_add(b);
        }
        for (i, &b) in buf.iter().enumerate() {
            tag[i % TRANSCRIPT_MAC_LEN] ^= b;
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
        transcript: &[u8],
        out_tag: &mut [u8; TRANSCRIPT_MAC_LEN],
    ) -> Result<(), Self::Error> {
        let record_tag = Self::compute_tag(slot, &[0u8; CRYPTO_NONCE_LEN], transcript, &[]);
        out_tag.copy_from_slice(&record_tag[..TRANSCRIPT_MAC_LEN]);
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
        if self.fail_seal {
            return Err(StubCryptoError::BackendUnavailable);
        }
        for (i, b) in buf.iter_mut().enumerate() {
            *b ^= nonce[i % CRYPTO_NONCE_LEN] ^ slot.0;
        }
        let full_tag = Self::compute_tag(slot, nonce, aad, buf);
        out_tag.copy_from_slice(&full_tag[..CRYPTO_TAG_LEN]);
        Ok(())
    }

    fn open_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<Self::Error>> {
        if self.fail_open {
            return Err(CryptoOpenError::AuthenticationFailed);
        }
        if self.fail_backend {
            return Err(CryptoOpenError::Backend(
                StubCryptoError::BackendUnavailable,
            ));
        }
        let full_tag = Self::compute_tag(slot, nonce, aad, buf);
        let mut expected = [0; CRYPTO_TAG_LEN];
        expected.copy_from_slice(&full_tag[..CRYPTO_TAG_LEN]);
        if expected != *tag {
            return Err(CryptoOpenError::AuthenticationFailed);
        }
        for (i, b) in buf.iter_mut().enumerate() {
            *b ^= nonce[i % CRYPTO_NONCE_LEN] ^ slot.0;
        }
        Ok(())
    }
}

/// Fixed 13-byte SEC2 nonce: direction byte, little-endian counter, then zeros.
pub const fn sec2_nonce(device_to_host: bool, counter: u32) -> [u8; CRYPTO_NONCE_LEN] {
    let mut nonce = [0; CRYPTO_NONCE_LEN];
    nonce[0] = if device_to_host { 0x44 } else { 0x48 };
    let counter_bytes = counter.to_le_bytes();
    nonce[1] = counter_bytes[0];
    nonce[2] = counter_bytes[1];
    nonce[3] = counter_bytes[2];
    nonce[4] = counter_bytes[3];
    nonce
}

/// Authenticate a D→H SEC2 record into caller-owned scratch, advancing the
/// connection-wide receive watermark only after successful authentication.
/// Initialize `last_accepted_counter` to zero for each fresh SEC2 key pair,
/// including re-authentication on an existing transport. Scratch contents are
/// unspecified on error and are authenticated plaintext only on success.
pub fn open_sec2_record<B: CryptoBackend>(
    backend: &mut B,
    key_slot: KeySlot,
    frame: &[u8],
    plaintext: &mut [u8],
    last_accepted_counter: &mut u32,
) -> Result<usize, Sec2RecordError<B::Error>> {
    let minimum_len = 1 + 4 + CRYPTO_TAG_LEN;
    if frame.len() < minimum_len
        || frame[0] != crate::generated::wire_constants::OD_SEC2_SEALED_STATUS as u8
    {
        return Err(Sec2RecordError::InvalidFrame);
    }
    let counter = u32::from_le_bytes([frame[1], frame[2], frame[3], frame[4]]);
    if counter == 0 || counter == u32::MAX || counter <= *last_accepted_counter {
        return Err(Sec2RecordError::ReplayCounter);
    }
    let plaintext_len = frame.len() - minimum_len;
    let output = plaintext
        .get_mut(..plaintext_len)
        .ok_or(Sec2RecordError::InvalidFrame)?;
    let ciphertext_end = frame.len() - CRYPTO_TAG_LEN;
    output.copy_from_slice(&frame[5..ciphertext_end]);
    let tag: &[u8; CRYPTO_TAG_LEN] = frame[ciphertext_end..]
        .try_into()
        .expect("tag length is fixed by the checked frame layout");
    let nonce = sec2_nonce(true, counter);
    let aad = [
        crate::generated::wire_constants::OD_SEC2_VERSION as u8,
        crate::generated::wire_constants::OD_SEC2_SEALED_STATUS as u8,
    ];
    match backend.open_in_place(key_slot, &nonce, &aad, output, tag) {
        Ok(()) => {
            *last_accepted_counter = counter;
            Ok(plaintext_len)
        }
        Err(CryptoOpenError::AuthenticationFailed) => Err(Sec2RecordError::AuthenticationFailed),
        Err(CryptoOpenError::Backend(error)) => Err(Sec2RecordError::Backend(error)),
    }
}
