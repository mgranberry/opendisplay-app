//! Externalized pure-Rust cryptography trait (`no_std`, zero primitive dependencies).

/// SEC2 transcript MAC length in bytes.
pub const TRANSCRIPT_MAC_LEN: usize = 16;
/// SEC2 AES-CCM record tag length, from `ENCRYPTION_TAG_SIZE`.
pub const CRYPTO_TAG_LEN: usize = crate::generated::wire_constants::ENCRYPTION_TAG_SIZE as usize;
/// SEC2 AES-CCM nonce length derived from direction, counter, and eight zero bytes.
pub const CRYPTO_NONCE_LEN: usize = 13;
/// Symmetric key length in bytes.
pub const CRYPTO_KEY_LEN: usize = 16;
/// FIPS 180-4 SHA-256 digest length in bytes.
pub const SHA256_LEN: usize = 32;

/// Object-safe streaming SHA-256 engine trait for software or hardware digesting.
pub trait Sha256Hasher {
    /// Resets the hasher to the initial FIPS 180-4 state for a new stream.
    fn reset(&mut self);

    /// Absorbs `data` into the running SHA-256 digest.
    fn update(&mut self, data: &[u8]);

    /// Completes the SHA-256 digest, returns the 32-byte output, and resets internal state
    /// for subsequent streams.
    fn finalize(&mut self) -> [u8; SHA256_LEN];
}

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

/// Seals a H→D SEC2 SECTION 10 record (`[cmd_hi][cmd_lo][ctr:4 LE][C][T:12]`,
/// `aad = [0x02, cmd_hi, cmd_lo]`), advancing `tx_counter` only on success.
pub fn seal_sec2_h2d_with<E>(
    frame: &[u8],
    out: &mut [u8],
    tx_counter: &mut u32,
    seal_in_place: impl FnOnce(
        &[u8; CRYPTO_NONCE_LEN],
        &[u8],
        &mut [u8],
        &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), E>,
) -> Result<usize, Sec2RecordError<E>> {
    use crate::generated::wire_constants as wire;
    if frame.len() < 2 {
        return Err(Sec2RecordError::InvalidFrame);
    }
    let payload_len = frame.len() - 2;
    let total = payload_len
        .checked_add(wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize)
        .ok_or(Sec2RecordError::InvalidFrame)?;
    let dst = out.get_mut(..total).ok_or(Sec2RecordError::InvalidFrame)?;
    let next_ctr = tx_counter
        .checked_add(1)
        .filter(|&c| c < u32::MAX)
        .ok_or(Sec2RecordError::ReplayCounter)?;
    dst[0] = frame[0];
    dst[1] = frame[1];
    dst[2..6].copy_from_slice(&next_ctr.to_le_bytes());
    dst[6..6 + payload_len].copy_from_slice(&frame[2..]);
    let nonce = sec2_nonce(false, next_ctr);
    let aad = [wire::OD_SEC2_VERSION as u8, frame[0], frame[1]];
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    seal_in_place(&nonce, &aad, &mut dst[6..6 + payload_len], &mut tag)
        .map_err(Sec2RecordError::Backend)?;
    dst[6 + payload_len..total].copy_from_slice(&tag);
    *tx_counter = next_ctr;
    Ok(total)
}

/// Opens a H→D SEC2 SECTION 10 record into `out` (`[cmd_hi, cmd_lo, plaintext...]`),
/// advancing `last_accepted_counter` only after tag verification succeeds.
pub fn open_sec2_h2d_with<E>(
    frame: &[u8],
    out: &mut [u8],
    last_accepted_counter: &mut u32,
    open_in_place: impl FnOnce(
        &[u8; CRYPTO_NONCE_LEN],
        &[u8],
        &mut [u8],
        &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<E>>,
) -> Result<usize, Sec2RecordError<E>> {
    use crate::generated::wire_constants as wire;
    let overhead = wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize;
    if frame.len() < overhead {
        return Err(Sec2RecordError::InvalidFrame);
    }
    let counter = u32::from_le_bytes([frame[2], frame[3], frame[4], frame[5]]);
    if counter == 0 || counter == u32::MAX || counter <= *last_accepted_counter {
        return Err(Sec2RecordError::ReplayCounter);
    }
    let payload_len = frame.len() - overhead;
    let dst = out
        .get_mut(..2 + payload_len)
        .ok_or(Sec2RecordError::InvalidFrame)?;
    dst[0] = frame[0];
    dst[1] = frame[1];
    dst[2..2 + payload_len].copy_from_slice(&frame[6..6 + payload_len]);
    let tag: &[u8; CRYPTO_TAG_LEN] = frame[frame.len() - CRYPTO_TAG_LEN..]
        .try_into()
        .expect("12-byte tag");
    let nonce = sec2_nonce(false, counter);
    let aad = [wire::OD_SEC2_VERSION as u8, frame[0], frame[1]];
    match open_in_place(&nonce, &aad, &mut dst[2..2 + payload_len], tag) {
        Ok(()) => {
            *last_accepted_counter = counter;
            Ok(2 + payload_len)
        }
        Err(CryptoOpenError::AuthenticationFailed) => Err(Sec2RecordError::AuthenticationFailed),
        Err(CryptoOpenError::Backend(error)) => Err(Sec2RecordError::Backend(error)),
    }
}

/// Seals a D→H SEC2 SECTION 10 record (`[0xE5][ctr:4 LE][C][T:12]`,
/// `aad = [0x02, 0xE5]`), advancing `tx_counter` only on success.
pub fn seal_sec2_d2h_with<E>(
    plain_reply: &[u8],
    out: &mut [u8],
    tx_counter: &mut u32,
    seal_in_place: impl FnOnce(
        &[u8; CRYPTO_NONCE_LEN],
        &[u8],
        &mut [u8],
        &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), E>,
) -> Result<usize, Sec2RecordError<E>> {
    use crate::generated::wire_constants as wire;
    let overhead = wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize;
    let total = plain_reply
        .len()
        .checked_add(overhead)
        .ok_or(Sec2RecordError::InvalidFrame)?;
    let dst = out.get_mut(..total).ok_or(Sec2RecordError::InvalidFrame)?;
    let next_ctr = tx_counter
        .checked_add(1)
        .filter(|&c| c < u32::MAX)
        .ok_or(Sec2RecordError::ReplayCounter)?;
    dst[0] = wire::OD_SEC2_SEALED_STATUS as u8;
    dst[1..5].copy_from_slice(&next_ctr.to_le_bytes());
    dst[5..5 + plain_reply.len()].copy_from_slice(plain_reply);
    let nonce = sec2_nonce(true, next_ctr);
    let aad = [
        wire::OD_SEC2_VERSION as u8,
        wire::OD_SEC2_SEALED_STATUS as u8,
    ];
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    seal_in_place(&nonce, &aad, &mut dst[5..5 + plain_reply.len()], &mut tag)
        .map_err(Sec2RecordError::Backend)?;
    dst[5 + plain_reply.len()..total].copy_from_slice(&tag);
    *tx_counter = next_ctr;
    Ok(total)
}

/// Opens a D→H SEC2 SECTION 10 record into `plaintext`, advancing
/// `last_accepted_counter` only after tag verification succeeds.
pub fn open_sec2_d2h_with<E>(
    frame: &[u8],
    plaintext: &mut [u8],
    last_accepted_counter: &mut u32,
    open_in_place: impl FnOnce(
        &[u8; CRYPTO_NONCE_LEN],
        &[u8],
        &mut [u8],
        &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<E>>,
) -> Result<usize, Sec2RecordError<E>> {
    use crate::generated::wire_constants as wire;
    let minimum_len = wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize;
    if frame.len() < minimum_len || frame[0] != wire::OD_SEC2_SEALED_STATUS as u8 {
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
        wire::OD_SEC2_VERSION as u8,
        wire::OD_SEC2_SEALED_STATUS as u8,
    ];
    match open_in_place(&nonce, &aad, output, tag) {
        Ok(()) => {
            *last_accepted_counter = counter;
            Ok(plaintext_len)
        }
        Err(CryptoOpenError::AuthenticationFailed) => Err(Sec2RecordError::AuthenticationFailed),
        Err(CryptoOpenError::Backend(error)) => Err(Sec2RecordError::Backend(error)),
    }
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
    open_sec2_d2h_with(
        frame,
        plaintext,
        last_accepted_counter,
        |n, aad, buf, tag| backend.open_in_place(key_slot, n, aad, buf, tag),
    )
}

/// Single-source-of-truth allow-list of opcodes that always travel in plaintext
/// even on a locked device or inside an active v1/SEC2 session
/// (`SECURITY_V2.md § 6`).
#[inline]
pub const fn is_always_plaintext_opcode(opcode: u16) -> bool {
    use crate::generated::wire_constants as wire;
    matches!(
        opcode as u32,
        wire::CMD_READ_IDENT
            | wire::CMD_READ_MSD
            | wire::CMD_FIRMWARE_VERSION
            | wire::CMD_AUTHENTICATE
            | wire::CMD_SEC_STATUS
            | wire::CMD_SEC_CLAIM
            | wire::CMD_SEC_AUTH
    )
}

/// Wire classification of an incoming D->H frame inside an active SEC2 session
/// (`SECURITY_V2.md § 9.5`, `OD-29` / `A17`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sec2D2hFrameClass {
    /// Complete `0xE5`-prefixed sealed record (`>= 17 B`).
    Sealed { counter: u32, payload_len: usize },
    /// Truncated `0xE5`-prefixed sealed envelope (`< 17 B`); must be rejected.
    TruncatedSealed,
    /// Explicitly permitted plaintext frame (`[0x00, cmd_lo, 0xFE]` or plaintext-set opcode).
    AllowedPlaintext,
    /// Unexpected unsealed frame (or empty/1-byte garbage); must be rejected.
    UnexpectedUnsealed,
}

/// Classifies an incoming D->H frame inside an active SEC2 session (`A17`).
pub fn classify_sec2_d2h_frame(frame: &[u8]) -> Sec2D2hFrameClass {
    use crate::generated::wire_constants as wire;
    if frame.is_empty() {
        return Sec2D2hFrameClass::UnexpectedUnsealed;
    }
    if frame[0] == wire::OD_SEC2_SEALED_STATUS as u8 {
        let overhead = wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize;
        if frame.len() < overhead {
            return Sec2D2hFrameClass::TruncatedSealed;
        }
        let counter = u32::from_le_bytes([frame[1], frame[2], frame[3], frame[4]]);
        return Sec2D2hFrameClass::Sealed {
            counter,
            payload_len: frame.len() - overhead,
        };
    }
    if frame.len() == 3
        && frame[0] == wire::RESP_ACK as u8
        && frame[2] == wire::RESP_AUTH_REQUIRED as u8
    {
        return Sec2D2hFrameClass::AllowedPlaintext;
    }
    if frame.len() >= 2
        && (frame[0] == wire::RESP_ACK as u8 || frame[0] == wire::RESP_NACK as u8)
        && is_always_plaintext_opcode(u16::from(frame[1]))
    {
        return Sec2D2hFrameClass::AllowedPlaintext;
    }
    Sec2D2hFrameClass::UnexpectedUnsealed
}

#[cfg(kani)]
mod kani_sec2_proofs {
    use super::*;

    fn xor_stub_seal(
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &mut [u8; CRYPTO_TAG_LEN],
    ) {
        let mut acc = nonce[0] ^ nonce[1] ^ nonce[2] ^ nonce[3] ^ nonce[4];
        let mut i = 0;
        while i < aad.len() {
            acc ^= aad[i];
            i += 1;
        }
        let mut j = 0;
        while j < buf.len() {
            buf[j] ^= nonce[j];
            acc ^= buf[j];
            j += 1;
        }
        *tag = [acc; CRYPTO_TAG_LEN];
    }

    fn xor_stub_open(
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<u8>> {
        let mut acc = nonce[0] ^ nonce[1] ^ nonce[2] ^ nonce[3] ^ nonce[4];
        let mut i = 0;
        while i < aad.len() {
            acc ^= aad[i];
            i += 1;
        }
        let mut j = 0;
        while j < buf.len() {
            acc ^= buf[j];
            j += 1;
        }
        if *tag != [acc; CRYPTO_TAG_LEN] {
            return Err(CryptoOpenError::AuthenticationFailed);
        }
        let mut m = 0;
        while m < buf.len() {
            buf[m] ^= nonce[m];
            m += 1;
        }
        Ok(())
    }

    #[kani::proof]
    fn proof_od29_a17_classify_sec2_d2h_frame() {
        let buf: [u8; 20] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let frame = &buf[..len];
        let class = classify_sec2_d2h_frame(frame);

        if len == 0 {
            assert!(class == Sec2D2hFrameClass::UnexpectedUnsealed);
        } else if buf[0] == 0xE5 {
            if len < 17 {
                assert!(class == Sec2D2hFrameClass::TruncatedSealed);
            } else {
                let expected_ctr = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
                assert!(
                    class
                        == Sec2D2hFrameClass::Sealed {
                            counter: expected_ctr,
                            payload_len: len - 17,
                        }
                );
            }
        } else {
            let is_session_gone = len == 3 && buf[0] == 0x00 && buf[2] == 0xFE;
            let is_plain_op = len >= 2
                && (buf[0] == 0x00 || buf[0] == 0xFF)
                && matches!(buf[1], 0x43 | 0x44 | 0x46 | 0x50 | 0x54 | 0x55 | 0x56);
            if is_session_gone || is_plain_op {
                assert!(class == Sec2D2hFrameClass::AllowedPlaintext);
            } else {
                assert!(class == Sec2D2hFrameClass::UnexpectedUnsealed);
            }
        }
        kani::cover!(
            class == Sec2D2hFrameClass::TruncatedSealed,
            "truncated 0xE5"
        );
        kani::cover!(
            matches!(class, Sec2D2hFrameClass::Sealed { .. }),
            "complete 0xE5"
        );
        kani::cover!(
            class == Sec2D2hFrameClass::AllowedPlaintext,
            "allowed plain"
        );
        kani::cover!(
            class == Sec2D2hFrameClass::UnexpectedUnsealed,
            "rejected plain"
        );
    }

    #[kani::proof]
    fn proof_od29_sec2_preflight_rejections_leave_state_unchanged() {
        let frame: [u8; 6] = kani::any();
        let initial_tx: u32 = kani::any();

        // H2D: one-byte-short output buffer leaves tx_counter and output untouched.
        let mut h2d_short = [0xA5u8; 21];
        let mut tx = initial_tx;
        assert!(
            seal_sec2_h2d_with::<u8>(&frame, &mut h2d_short, &mut tx, |_, _, _, _| {
                unreachable!("short H2D buffer rejected before backend")
            }) == Err(Sec2RecordError::InvalidFrame)
        );
        assert!(tx == initial_tx && h2d_short[0] == 0xA5);

        // D2H: one-byte-short output buffer leaves tx_counter and output untouched.
        let mut d2h_short = [0xA5u8; 20];
        assert!(
            seal_sec2_d2h_with::<u8>(&frame[..4], &mut d2h_short, &mut tx, |_, _, _, _| {
                unreachable!("short D2H buffer rejected before backend")
            }) == Err(Sec2RecordError::InvalidFrame)
        );
        assert!(tx == initial_tx && d2h_short[0] == 0xA5);

        // Counter exhaustion (u32::MAX - 1 or u32::MAX) leaves state untouched for both directions.
        let exhausted: u32 = if kani::any() { u32::MAX - 1 } else { u32::MAX };
        let mut tx_ex = exhausted;
        let mut h2d_out = [0x5Au8; 22];
        assert!(
            seal_sec2_h2d_with::<u8>(&frame, &mut h2d_out, &mut tx_ex, |_, _, _, _| {
                unreachable!("exhausted H2D counter rejected before backend")
            }) == Err(Sec2RecordError::ReplayCounter)
        );
        assert!(tx_ex == exhausted && h2d_out[0] == 0x5A);

        let mut d2h_out = [0x5Au8; 21];
        assert!(
            seal_sec2_d2h_with::<u8>(&frame[..4], &mut d2h_out, &mut tx_ex, |_, _, _, _| {
                unreachable!("exhausted D2H counter rejected before backend")
            }) == Err(Sec2RecordError::ReplayCounter)
        );
        assert!(tx_ex == exhausted && d2h_out[0] == 0x5A);

        // Non-0xE5 D2H header rejected before crypto without advancing rx_counter.
        let bad_first: u8 = kani::any();
        kani::assume(bad_first != 0xE5);
        let mut bad_d2h = [0u8; 17];
        bad_d2h[0] = bad_first;
        bad_d2h[1] = 1;
        let mut rx = 0u32;
        let mut plain = [0u8; 0];
        assert!(
            open_sec2_d2h_with::<u8>(&bad_d2h, &mut plain, &mut rx, |_, _, _, _| {
                unreachable!("non-0xE5 frame rejected before backend")
            }) == Err(Sec2RecordError::InvalidFrame)
        );
        assert!(rx == 0);
    }

    #[kani::proof]
    fn proof_od29_sec2_h2d_seal_open_roundtrip_and_invariants() {
        let frame: [u8; 6] = kani::any();
        let initial_tx: u32 = kani::any();
        kani::assume(initial_tx < u32::MAX - 1);

        let mut out = [0u8; 22];
        let mut tx = initial_tx;
        if kani::any() {
            assert!(
                seal_sec2_h2d_with::<u8>(&frame, &mut out, &mut tx, |_, _, _, _| Err(7))
                    == Err(Sec2RecordError::Backend(7))
            );
            assert!(tx == initial_tx);
            return;
        }

        let sealed_len = seal_sec2_h2d_with::<u8>(&frame, &mut out, &mut tx, |n, aad, buf, tag| {
            assert!(n[0] == 0x48);
            assert!(aad == [0x02, frame[0], frame[1]]);
            xor_stub_seal(n, aad, buf, tag);
            Ok(())
        })
        .expect("valid H2D seal");
        assert!(sealed_len == 22 && tx == initial_tx + 1);

        let mut tampered = out;
        tampered[21] ^= 0x01;
        let mut rx = initial_tx;
        let mut plain = [0u8; 6];
        assert!(
            open_sec2_h2d_with(&tampered, &mut plain, &mut rx, xor_stub_open)
                == Err(Sec2RecordError::AuthenticationFailed)
        );
        assert!(rx == initial_tx);

        let open_len =
            open_sec2_h2d_with(&out, &mut plain, &mut rx, xor_stub_open).expect("valid H2D open");
        assert!(open_len == 6 && plain == frame && rx == tx);

        assert!(
            open_sec2_h2d_with(&out, &mut plain, &mut rx, xor_stub_open)
                == Err(Sec2RecordError::ReplayCounter)
        );
        assert!(rx == tx);
    }

    #[kani::proof]
    fn proof_od29_sec2_d2h_seal_open_roundtrip_and_invariants() {
        let plain_reply: [u8; 4] = kani::any();
        let initial_tx: u32 = kani::any();
        kani::assume(initial_tx < u32::MAX - 1);

        let mut out = [0u8; 21];
        let mut tx = initial_tx;
        if kani::any() {
            assert!(
                seal_sec2_d2h_with::<u8>(&plain_reply, &mut out, &mut tx, |_, _, _, _| Err(9))
                    == Err(Sec2RecordError::Backend(9))
            );
            assert!(tx == initial_tx);
            return;
        }

        let sealed_len =
            seal_sec2_d2h_with::<u8>(&plain_reply, &mut out, &mut tx, |n, aad, buf, tag| {
                assert!(n[0] == 0x44);
                assert!(aad == [0x02, 0xE5]);
                xor_stub_seal(n, aad, buf, tag);
                Ok(())
            })
            .expect("valid D2H seal");
        assert!(sealed_len == 21 && out[0] == 0xE5 && tx == initial_tx + 1);

        let mut tampered = out;
        tampered[20] ^= 0x01;
        let mut rx = initial_tx;
        let mut plain = [0u8; 4];
        assert!(
            open_sec2_d2h_with(&tampered, &mut plain, &mut rx, xor_stub_open)
                == Err(Sec2RecordError::AuthenticationFailed)
        );
        assert!(rx == initial_tx);

        let open_len =
            open_sec2_d2h_with(&out, &mut plain, &mut rx, xor_stub_open).expect("valid D2H open");
        assert!(open_len == 4 && plain == plain_reply && rx == tx);

        assert!(
            open_sec2_d2h_with(&out, &mut plain, &mut rx, xor_stub_open)
                == Err(Sec2RecordError::ReplayCounter)
        );
        assert!(rx == tx);
    }

    #[kani::proof]
    fn proof_od29_sec2_open_rejects_zero_max_and_stale_counters_before_crypto() {
        let last: u32 = kani::any();
        let ctr: u32 = kani::any();
        kani::assume(ctr == 0 || ctr == u32::MAX || ctr <= last);

        let mut h2d = [0u8; 18];
        h2d[2..6].copy_from_slice(&ctr.to_le_bytes());
        let mut h2d_last = last;
        let mut h2d_out = [0u8; 2];
        let r1 = open_sec2_h2d_with::<u8>(&h2d, &mut h2d_out, &mut h2d_last, |_, _, _, _| {
            unreachable!("invalid H2D counter must be rejected before crypto");
        });
        assert!(r1 == Err(Sec2RecordError::ReplayCounter));
        assert!(h2d_last == last);

        let mut d2h = [0u8; 17];
        d2h[0] = 0xE5;
        d2h[1..5].copy_from_slice(&ctr.to_le_bytes());
        let mut d2h_last = last;
        let mut d2h_out = [0u8; 0];
        let r2 = open_sec2_d2h_with::<u8>(&d2h, &mut d2h_out, &mut d2h_last, |_, _, _, _| {
            unreachable!("invalid D2H counter must be rejected before crypto");
        });
        assert!(r2 == Err(Sec2RecordError::ReplayCounter));
        assert!(d2h_last == last);
    }
}
