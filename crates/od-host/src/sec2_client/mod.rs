//! Host-side FW 3.x SEC2 (`0x0054` status + `0x0056` P-256 ECDH + SECTION 10
//! AES-CCM record layer) client session and [`AsyncTransport`] wrapper.
//!
//! Used by the `od` CLI (`info`, `upload`, `config`, `ota`) when
//! `--encryption-key <HEX32>` or `OD_ENCRYPTION_KEY` is provided.

pub(crate) mod fence;
mod transport;

#[cfg(test)]
mod regression;

use od_crypto_rust::handshake::{
    decode_sec2_key_empty_ack, decode_sec2_key_rotate_reply, encode_sec2_fragments,
    encode_sec2_key_rotate_confirm_req, encode_sec2_key_rotate_req, encode_sec2_key_unclaim_req,
    HandshakeError, Sec2AuthClient, Sec2ClaimClient, Sec2Reassembler, SEC2_FRAG_HDR_LEN,
    SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
use od_crypto_rust::sec2::UID_LEN;
use od_crypto_rust::{
    ccm_open_in_place, ccm_seal_in_place, zeroize_bytes, RandomSource, SoftwareAes128,
};
pub use od_proto::crypto::is_always_plaintext_opcode;
use od_proto::crypto::{
    classify_sec2_d2h_frame, open_sec2_d2h_with, seal_sec2_h2d_with, CryptoOpenError,
    Sec2D2hFrameClass, Sec2RecordError, CRYPTO_KEY_LEN,
};
use od_proto::generated::wire_constants as wire;

pub use od_crypto_rust::handshake::Sec2ClaimOutcome;
pub use transport::Sec2AsyncTransport;

#[cfg(test)]
use crate::coordinator::types::{CoordinatorEffect, CoordinatorEvent, WriteId};
#[cfg(test)]
use crate::update::AsyncTransport;

/// RAII key buffer that volatile-zeroizes its key material on [`Drop`], ensuring
/// host staging failures, confirm failures, and future cancellations never leave
/// temporary rotation keys unzeroized.
struct ZeroizingKey([u8; CRYPTO_KEY_LEN]);

impl ZeroizingKey {
    #[inline]
    fn new(key: [u8; CRYPTO_KEY_LEN]) -> Self {
        Self(key)
    }

    #[inline]
    fn as_array(&self) -> &[u8; CRYPTO_KEY_LEN] {
        &self.0
    }

    /// Extracts the key on successful completion and scrubs the guard's slot.
    #[inline]
    fn take(mut self) -> [u8; CRYPTO_KEY_LEN] {
        let out = self.0;
        zeroize_bytes(&mut self.0);
        out
    }
}

impl Drop for ZeroizingKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// RAII wrapper that volatile-zeroizes a heap `Vec<u8>` buffer on [`Drop`].
struct ZeroizingVec(Vec<u8>);

impl ZeroizingVec {
    #[inline]
    fn new(buf: Vec<u8>) -> Self {
        Self(buf)
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingVec {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Per-frame H->D SEC2 sealing overhead (`2B opcode + 4B ctr + 12B tag`).
pub const SEC2_H2D_OVERHEAD: usize = wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize;

/// Pure ASCII-hex byte-array decoder (`A18`, panic-free and Kani-provable).
pub(crate) fn decode_hex_key_bytes(bytes: &[u8]) -> Result<[u8; CRYPTO_KEY_LEN], usize> {
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_hexdigit() {
            return Err(i);
        }
        i += 1;
    }
    if bytes.len() != CRYPTO_KEY_LEN * 2 {
        return Err(bytes.len());
    }
    let hex_val = |b: u8| -> u8 {
        match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => unreachable!("validated ascii hexdigit"),
        }
    };
    let mut key = [0u8; CRYPTO_KEY_LEN];
    let (pairs, _) = bytes.as_chunks::<2>();
    let mut j = 0;
    while j < CRYPTO_KEY_LEN {
        key[j] = (hex_val(pairs[j][0]) << 4) | hex_val(pairs[j][1]);
        j += 1;
    }
    Ok(key)
}

/// Parses a 32-hex-character (16-byte) encryption key, allowing optional `0x` prefix.
///
/// Validates ASCII hex bytes without slicing on UTF-8 boundaries (`A18`) and
/// never echoes supplied key material in error messages.
pub fn parse_encryption_key_hex(input: &str) -> Result<[u8; CRYPTO_KEY_LEN], String> {
    let trimmed = input.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let bytes = hex.as_bytes();
    decode_hex_key_bytes(bytes).map_err(|pos| {
        if pos < bytes.len() {
            format!("invalid non-hex character at byte offset {pos} in encryption key")
        } else {
            format!(
                "encryption key must be {} hex characters (16 bytes), got {}",
                CRYPTO_KEY_LEN * 2,
                bytes.len()
            )
        }
    })
}

/// Portable OS CSPRNG backed by `getrandom` (fails closed if unavailable).
pub struct OsRandomSource;

impl RandomSource for OsRandomSource {
    type Error = String;

    #[cfg(not(target_arch = "wasm32"))]
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        getrandom::fill(dest).map_err(|e| format!("OS CSPRNG failed: {e}"))
    }

    #[cfg(target_arch = "wasm32")]
    fn fill_random(&mut self, _dest: &mut [u8]) -> Result<(), Self::Error> {
        Err("OS CSPRNG unavailable on wasm32".to_owned())
    }
}

/// Active per-connection SEC2 SECTION 10 record-layer state (zeroized on drop).
pub struct Sec2ClientSession {
    k_h2d: [u8; CRYPTO_KEY_LEN],
    k_d2h: [u8; CRYPTO_KEY_LEN],
    uid: Option<[u8; UID_LEN]>,
    sid: Option<[u8; CRYPTO_KEY_LEN]>,
    tx_counter: u32,
    rx_counter: u32,
}

impl Drop for Sec2ClientSession {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.k_h2d);
        zeroize_bytes(&mut self.k_d2h);
        if let Some(ref mut uid) = self.uid {
            zeroize_bytes(uid);
        }
        if let Some(ref mut sid) = self.sid {
            zeroize_bytes(sid);
        }
        self.tx_counter = 0;
        self.rx_counter = 0;
    }
}

impl Sec2ClientSession {
    pub fn new(k_h2d: [u8; CRYPTO_KEY_LEN], k_d2h: [u8; CRYPTO_KEY_LEN]) -> Self {
        Self {
            k_h2d,
            k_d2h,
            uid: None,
            sid: None,
            tx_counter: 0,
            rx_counter: 0,
        }
    }

    /// Creates a SEC2 session bound to the peer's 8-byte `uid` and 16-byte `sid`
    /// (required for `CMD_SEC_KEY` `KEY_ROTATE_CONFIRM` tag derivation).
    pub fn with_session_info(
        k_h2d: [u8; CRYPTO_KEY_LEN],
        k_d2h: [u8; CRYPTO_KEY_LEN],
        uid: [u8; UID_LEN],
        sid: [u8; CRYPTO_KEY_LEN],
    ) -> Self {
        Self {
            k_h2d,
            k_d2h,
            uid: Some(uid),
            sid: Some(sid),
            tx_counter: 0,
            rx_counter: 0,
        }
    }

    /// Returns the 8-byte device UID bound to this session, if known.
    pub fn uid(&self) -> Option<[u8; UID_LEN]> {
        self.uid
    }

    /// Returns the 16-byte session ID (`sid`) derived from the auth/claim transcript, if known.
    pub fn sid(&self) -> Option<[u8; CRYPTO_KEY_LEN]> {
        self.sid
    }

    /// Seals an outgoing H->D command frame (`[cmd_hi, cmd_lo, payload...]`),
    /// leaving always-plaintext opcodes untouched.
    pub fn seal_h2d(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        if frame.len() < 2 {
            return Ok(frame.to_vec());
        }
        let opcode = u16::from_be_bytes([frame[0], frame[1]]);
        if is_always_plaintext_opcode(opcode) {
            return Ok(frame.to_vec());
        }
        let total_len = frame
            .len()
            .checked_add(SEC2_H2D_OVERHEAD - 2)
            .ok_or_else(|| "SEC2 frame length overflow".to_string())?;
        let mut out = vec![0u8; total_len];
        let k_h2d = &self.k_h2d;
        let written =
            seal_sec2_h2d_with(frame, &mut out, &mut self.tx_counter, |n, aad, buf, tag| {
                ccm_seal_in_place(&SoftwareAes128, k_h2d, n, aad, buf, tag)
            })
            .map_err(|err| match err {
                Sec2RecordError::ReplayCounter => "SEC2 TX counter exhausted".to_string(),
                Sec2RecordError::InvalidFrame => "invalid H->D frame for SEC2 seal".to_string(),
                Sec2RecordError::Backend(e) => format!("SEC2 seal failed: {e:?}"),
                Sec2RecordError::AuthenticationFailed => {
                    "SEC2 seal authentication error".to_string()
                }
            })?;
        out.truncate(written);
        Ok(out)
    }

    /// Opens an incoming D->H frame inside an active SEC2 session (`A17`) using
    /// `od_proto::crypto::{classify_sec2_d2h_frame, open_sec2_d2h_with}` as SSOT.
    pub fn open_d2h(&mut self, frame: &[u8]) -> Result<Vec<u8>, String> {
        match classify_sec2_d2h_frame(frame) {
            Sec2D2hFrameClass::Sealed { payload_len, .. } => {
                let mut plain = vec![0u8; payload_len];
                let k_d2h = &self.k_d2h;
                let written = open_sec2_d2h_with(
                    frame,
                    &mut plain,
                    &mut self.rx_counter,
                    |n, aad, buf, tag| {
                        ccm_open_in_place(&SoftwareAes128, k_d2h, n, aad, buf, tag)
                            .map_err(|_| CryptoOpenError::<()>::AuthenticationFailed)
                    },
                )
                .map_err(|err| match err {
                    Sec2RecordError::ReplayCounter => {
                        format!("SEC2 replay/invalid counter (last={})", self.rx_counter)
                    }
                    Sec2RecordError::AuthenticationFailed => {
                        "SEC2 D->H integrity verification failed".to_string()
                    }
                    Sec2RecordError::InvalidFrame | Sec2RecordError::Backend(()) => {
                        "invalid SEC2 D->H frame".to_string()
                    }
                })?;
                plain.truncate(written);
                Ok(plain)
            }
            Sec2D2hFrameClass::TruncatedSealed => Err(format!(
                "truncated SEC2 sealed frame ({} B < {} B)",
                frame.len(),
                wire::OD_SEC2_SEALED_OVERHEAD_D2H
            )),
            Sec2D2hFrameClass::AllowedPlaintext => Ok(frame.to_vec()),
            Sec2D2hFrameClass::UnexpectedUnsealed => Err(format!(
                "unexpected unsealed D->H frame ({} B) inside active SEC2 session",
                frame.len()
            )),
        }
    }
}

/// Minimal frame send/receive link used by [`sec2_authenticate_async`].
#[allow(async_fn_in_trait)]
pub trait Sec2FrameLink {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String>;
    async fn recv_frame(&mut self) -> Result<Vec<u8>, String>;
}

/// Runs `CMD_SEC_STATUS` (`0x0054`) and, if the device is claimed, completes a
/// live P-256 ECDH `CMD_SEC_AUTH` (`0x0056` HELLO/FINISH) handshake.
///
/// Returns `Ok(None)` when the device reports `UNCLAIMED` (open).
pub async fn sec2_authenticate_async<L: Sec2FrameLink>(
    key: &[u8; CRYPTO_KEY_LEN],
    frag_max: usize,
    link: &mut L,
) -> Result<Option<Sec2ClientSession>, String> {
    let frag_cap = frag_max.clamp(20, SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN);

    // 1. Query CMD_SEC_STATUS (0x0054).
    link.send_frame(&[0x00, wire::CMD_SEC_STATUS as u8]).await?;
    let status = link.recv_frame().await?;
    if status.len() < wire::OD_SEC2_STATUS_LEN as usize
        || status[0] != wire::RESP_ACK as u8
        || status[1] != wire::CMD_SEC_STATUS as u8
    {
        return Err(format!(
            "unexpected CMD_SEC_STATUS reply ({} B): {:02x?}",
            status.len(),
            &status[..status.len().min(8)]
        ));
    }
    let state = u32::from(status[3]);
    if state == wire::OD_SEC2_STATE_UNCLAIMED {
        return Ok(None);
    }
    if state == wire::OD_SEC2_STATE_LOCKED {
        return Err("device is locked out; factory reset required".into());
    }
    if state != wire::OD_SEC2_STATE_CLAIMED {
        return Err(format!("device is not claimed (sec_status state={state})"));
    }
    let uid: [u8; UID_LEN] = status[7..15].try_into().expect("8-byte uid");

    // 2. Generate ephemeral P-256 keypair + 16-byte client nonce.
    let mut rng = OsRandomSource;
    let kp = EphemeralKeyPair::generate(&mut rng)
        .map_err(|e| format!("ECDH keypair generation failed: {e:?}"))?;
    let mut nc = [0u8; 16];
    rng.fill_random(&mut nc)?;
    let mut cli = Sec2AuthClient::new(uid, key, kp.public_xy(), nc);

    // 3. Send HELLO fragments and reassemble HELLO reply.
    let mut body_buf = [0u8; SEC2_MAX_BODY_LEN];
    let hello_len = cli
        .encode_hello_body(frag_cap as u8, &mut body_buf)
        .map_err(|e| format!("encode SEC2 HELLO failed: {e:?}"))?;
    let mut hello_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body_buf[..hello_len],
        frag_cap,
        |f| {
            hello_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .map_err(|e| format!("fragment SEC2 HELLO failed: {e:?}"))?;
    for f in &hello_frags {
        link.send_frame(f).await?;
    }
    let hello_reply = recv_sec2_message(link, wire::CMD_SEC_AUTH as u8).await?;

    // 4. Derive session keys, send FINISH fragments, and verify device proof.
    let finish_len = cli
        .handle_hello_reply(&hello_reply, |peer| kp.agree(peer), &mut body_buf)
        .map_err(|e| format!("SEC2 HELLO verification failed: {e:?}"))?;
    let mut finish_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &body_buf[..finish_len],
        frag_cap,
        |f| {
            finish_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .map_err(|e| format!("fragment SEC2 FINISH failed: {e:?}"))?;
    for f in &finish_frags {
        link.send_frame(f).await?;
    }
    let finish_reply = recv_sec2_message(link, wire::CMD_SEC_AUTH as u8).await?;
    let auth = cli
        .handle_finish_reply::<()>(&finish_reply)
        .map_err(|e| format!("SEC2 FINISH mutual-auth failed (wrong key?): {e:?}"))?;

    Ok(Some(Sec2ClientSession::with_session_info(
        auth.session_keys.k_h2d,
        auth.session_keys.k_d2h,
        uid,
        auth.session_keys.sid,
    )))
}

/// Typed error returned by [`sec2_claim_async`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Sec2ClaimError {
    /// Device reported `OD_SEC2_STATE_LOCKED` or NACKed with `LOCKED`/`ATTEMPTS_EXHAUSTED`.
    Locked,
    /// Device reported `OD_SEC2_STATE_CLAIMED` or NACKed with `ALREADY_CLAIMED`.
    AlreadyClaimed,
    /// Device NACKed with `OD_SEC_ERR_NOT_IN_CLAIM_MODE`.
    NotInClaimMode,
    /// Device NACKed with `OD_SEC_ERR_RATE_LIMITED`.
    RateLimited,
    /// Device NACKed with `OD_SEC_ERR_BAD_STATE` or `OD_SEC_ERR_BUSY`.
    Busy,
    /// Device rejected the claim handshake or returned an invalid protocol frame.
    Rejected(String),
    /// Transport I/O, disconnect, or timeout error before the device committed the key.
    Transport(String),
}

impl std::fmt::Display for Sec2ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked => write!(f, "Device is locked out; factory reset required."),
            Self::AlreadyClaimed => write!(
                f,
                "Device is already claimed. Import its existing key or factory-reset the tag to re-claim."
            ),
            Self::NotInClaimMode => write!(
                f,
                "Device is not in claim mode. Put the tag into claim mode and try again."
            ),
            Self::RateLimited => write!(f, "Device rate-limited claiming; wait briefly and retry."),
            Self::Busy => write!(f, "Device is busy (active transfer or OTA); try again shortly."),
            Self::Rejected(msg) => write!(f, "{msg}"),
            Self::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for Sec2ClaimError {}

fn map_claim_nack_code(code: u8) -> Sec2ClaimError {
    match u32::from(code) {
        wire::OD_SEC_ERR_LOCKED | wire::OD_SEC_ERR_ATTEMPTS_EXHAUSTED => Sec2ClaimError::Locked,
        wire::OD_SEC_ERR_ALREADY_CLAIMED => Sec2ClaimError::AlreadyClaimed,
        wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE => Sec2ClaimError::NotInClaimMode,
        wire::OD_SEC_ERR_RATE_LIMITED => Sec2ClaimError::RateLimited,
        wire::OD_SEC_ERR_BAD_STATE | wire::OD_SEC_ERR_BUSY => Sec2ClaimError::Busy,
        wire::OD_SEC_ERR_STORAGE_ERROR => {
            Sec2ClaimError::Rejected("Device failed to commit claim key to flash storage.".into())
        }
        wire::OD_SEC_ERR_WRONG_TRANSPORT => Sec2ClaimError::Rejected(
            "Device rejected claim on this transport (wrong transport).".into(),
        ),
        _ => Sec2ClaimError::Rejected(format!(
            "Device rejected SEC2 claim (error code 0x{code:02x})."
        )),
    }
}

/// Runs a live FW 3.x SEC2 claim (`0x0054` `CMD_SEC_STATUS` + `0x0055`
/// `CMD_SEC_CLAIM` BEGIN / NONCE / CONFIRM) over any [`Sec2FrameLink`].
///
/// Returns `Ok(Sec2ClaimOutcome)` **only after** the device commits `k_new` to
/// persistent storage and returns a verified `tag_d` confirmation proof.
pub async fn sec2_claim_async<L: Sec2FrameLink>(
    frag_max: usize,
    link: &mut L,
) -> Result<Sec2ClaimOutcome, Sec2ClaimError> {
    let frag_cap = frag_max.clamp(20, SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN);

    // 1. Query CMD_SEC_STATUS (0x0054) to verify claimable state and read 8-byte UID.
    link.send_frame(&[0x00, wire::CMD_SEC_STATUS as u8])
        .await
        .map_err(Sec2ClaimError::Transport)?;
    let status = link.recv_frame().await.map_err(Sec2ClaimError::Transport)?;
    if status.len() >= 2 && status[0] == wire::RESP_NACK as u8 {
        return Err(Sec2ClaimError::Rejected(
            "Device does not support FW 3.0 SEC2 (CMD_SEC_STATUS NACK).".into(),
        ));
    }
    if status.len() < wire::OD_SEC2_STATUS_LEN as usize
        || status[0] != wire::RESP_ACK as u8
        || status[1] != wire::CMD_SEC_STATUS as u8
    {
        return Err(Sec2ClaimError::Rejected(format!(
            "Unexpected CMD_SEC_STATUS reply ({} B): {:02x?}",
            status.len(),
            &status[..status.len().min(8)]
        )));
    }
    let state = u32::from(status[3]);
    match state {
        wire::OD_SEC2_STATE_LOCKED => return Err(Sec2ClaimError::Locked),
        wire::OD_SEC2_STATE_CLAIMED => return Err(Sec2ClaimError::AlreadyClaimed),
        wire::OD_SEC2_STATE_UNCLAIMED | wire::OD_SEC2_STATE_CLAIM_PENDING => {}
        other => {
            return Err(Sec2ClaimError::Rejected(format!(
                "Device is not claimable (sec_status state={other})."
            )));
        }
    }
    let uid: [u8; UID_LEN] = status[7..15].try_into().expect("8-byte uid");

    // 2. Generate ephemeral P-256 keypair + 16-byte client nonce.
    let mut rng = OsRandomSource;
    let kp = EphemeralKeyPair::generate(&mut rng)
        .map_err(|e| Sec2ClaimError::Rejected(format!("ECDH keypair generation failed: {e:?}")))?;
    let mut nc = [0u8; 16];
    rng.fill_random(&mut nc).map_err(Sec2ClaimError::Rejected)?;
    let mut cli = Sec2ClaimClient::new(uid, kp.public_xy(), nc);

    // 3. CLAIM_BEGIN: send Qc, receive Qd + commitment Cd, compute ECDH shared secret Z.
    let mut body_buf = [0u8; SEC2_MAX_BODY_LEN];
    let begin_len = cli
        .encode_begin_body(frag_cap as u8, &mut body_buf)
        .map_err(|e| Sec2ClaimError::Rejected(format!("encode CLAIM_BEGIN failed: {e:?}")))?;
    send_sec2_claim_fragments(
        link,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &body_buf[..begin_len],
        frag_cap,
    )
    .await?;
    let begin_reply = recv_sec2_claim_message(link).await?;
    let nonce_len = cli
        .handle_begin_reply(&begin_reply, |peer| kp.agree(peer), &mut body_buf)
        .map_err(|e| Sec2ClaimError::Rejected(format!("SEC2 CLAIM_BEGIN failed: {e:?}")))?;

    // 4. CLAIM_NONCE: send Nc, receive Nd + wrapped K_new, verify Cd & unwrap K_new.
    send_sec2_claim_fragments(
        link,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &body_buf[..nonce_len],
        frag_cap,
    )
    .await?;
    let nonce_reply = recv_sec2_claim_message(link).await?;
    let (confirm_len, _code) = cli
        .handle_nonce_reply::<()>(&nonce_reply, &mut body_buf)
        .map_err(|e| Sec2ClaimError::Rejected(format!("SEC2 CLAIM_NONCE failed: {e:?}")))?;

    // 5. CLAIM_CONFIRM: send tag_c, receive device commit proof tag_d + session_timeout_s.
    send_sec2_claim_fragments(
        link,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &body_buf[..confirm_len],
        frag_cap,
    )
    .await?;
    let confirm_reply = recv_sec2_claim_message(link).await?;
    cli.handle_confirm_reply::<()>(&confirm_reply)
        .map_err(|e| Sec2ClaimError::Rejected(format!("SEC2 CLAIM_CONFIRM failed: {e:?}")))
}

/// Typed error returned by `CMD_SEC_KEY` (`0x0057`) key-rotation and unclaim helpers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Sec2KeyError {
    /// Active `Sec2ClientSession` does not carry `uid`/`sid` session binding.
    MissingSessionBinding,
    /// Device returned a sealed `CMD_SEC_KEY` NACK (`[0xFF, 0x57, sub_op, code]`).
    DeviceRejected { sub_op: u8, code: u8 },
    /// Device returned an unexpected or malformed reply frame.
    InvalidResponse(String),
    /// Caller's durable pre-confirm staging callback failed (`ROTATE_CONFIRM` was not sent).
    StageFailed(String),
    /// Transport I/O, disconnect, or timeout error.
    Transport(String),
    /// Record sealing or opening error.
    Crypto(String),
}

impl std::fmt::Display for Sec2KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingSessionBinding => write!(
                f,
                "SEC2 session is missing uid/sid binding required for key rotation"
            ),
            Self::DeviceRejected { sub_op, code } => write!(
                f,
                "device rejected CMD_SEC_KEY sub-op 0x{sub_op:02x} with error 0x{code:02x}"
            ),
            Self::InvalidResponse(msg) => write!(f, "invalid CMD_SEC_KEY response: {msg}"),
            Self::StageFailed(msg) => write!(f, "failed to stage candidate key: {msg}"),
            Self::Transport(msg) => write!(f, "CMD_SEC_KEY transport error: {msg}"),
            Self::Crypto(msg) => write!(f, "CMD_SEC_KEY record crypto error: {msg}"),
        }
    }
}

impl std::error::Error for Sec2KeyError {}

async fn send_sealed_sec2_key<L: Sec2FrameLink>(
    session: &mut Sec2ClientSession,
    link: &mut L,
    plain_req: &[u8],
) -> Result<Vec<u8>, Sec2KeyError> {
    let sealed = session.seal_h2d(plain_req).map_err(Sec2KeyError::Crypto)?;
    link.send_frame(&sealed)
        .await
        .map_err(Sec2KeyError::Transport)?;
    let reply_wire = link.recv_frame().await.map_err(Sec2KeyError::Transport)?;
    session.open_d2h(&reply_wire).map_err(Sec2KeyError::Crypto)
}

/// Phase 1 of two-phase key rotation (`CMD_SEC_KEY` `0x01` `KEY_ROTATE`):
/// requests a freshly generated 16-byte candidate `K_new` over an active SEC2 session.
///
/// The old key remains active on the device until [`sec2_rotate_key_confirm_async`]
/// succeeds. If the connection drops before confirm, the device discards `K_new`.
pub async fn sec2_rotate_key_begin_async<L: Sec2FrameLink>(
    session: &mut Sec2ClientSession,
    link: &mut L,
) -> Result<[u8; CRYPTO_KEY_LEN], Sec2KeyError> {
    let req = encode_sec2_key_rotate_req();
    let plain_reply = ZeroizingVec::new(send_sealed_sec2_key(session, link, &req).await?);
    decode_sec2_key_rotate_reply(plain_reply.as_slice()).map_err(|err| match err {
        HandshakeError::Rejected(code) => Sec2KeyError::DeviceRejected {
            sub_op: wire::OD_SEC2_KEY_ROTATE as u8,
            code,
        },
        other => Sec2KeyError::InvalidResponse(format!("{other:?}")),
    })
}

/// Phase 2 of two-phase key rotation (`CMD_SEC_KEY` `0x02` `KEY_ROTATE_CONFIRM`):
/// sends `KDF(K_conf_new, "OD2/rotate-c", uid || sid)` to commit `k_new` atomically.
///
/// On success, the device has persisted `k_new`, replied under the old session, and
/// torn down the old session; the caller should discard `session` and re-authenticate
/// using `k_new`.
pub async fn sec2_rotate_key_confirm_async<L: Sec2FrameLink>(
    session: &mut Sec2ClientSession,
    k_new: &[u8; CRYPTO_KEY_LEN],
    link: &mut L,
) -> Result<(), Sec2KeyError> {
    let (Some(uid), Some(sid)) = (session.uid(), session.sid()) else {
        return Err(Sec2KeyError::MissingSessionBinding);
    };
    let req = encode_sec2_key_rotate_confirm_req(k_new, &uid, &sid);
    let plain_reply = send_sealed_sec2_key(session, link, &req).await?;
    decode_sec2_key_empty_ack(wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8, &plain_reply).map_err(|err| {
        match err {
            HandshakeError::Rejected(code) => Sec2KeyError::DeviceRejected {
                sub_op: wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
                code,
            },
            other => Sec2KeyError::InvalidResponse(format!("{other:?}")),
        }
    })
}

/// Runs the full two-phase `CMD_SEC_KEY` rotation (`KEY_ROTATE` -> `on_staged(K_new)` ->
/// `KEY_ROTATE_CONFIRM`) over an active SEC2 session.
///
/// `on_staged` is invoked after receiving `K_new` and BEFORE sending `KEY_ROTATE_CONFIRM`
/// so callers can durably persist `K_new` as a candidate key (`SECURITY_V2.md` §11).
/// If `on_staged` returns `Err`, `KEY_ROTATE_CONFIRM` is NOT sent and the old key remains active.
pub async fn sec2_rotate_key_async<L: Sec2FrameLink>(
    session: &mut Sec2ClientSession,
    link: &mut L,
    on_staged: impl FnOnce(&[u8; CRYPTO_KEY_LEN]) -> Result<(), String>,
) -> Result<[u8; CRYPTO_KEY_LEN], Sec2KeyError> {
    if session.uid().is_none() || session.sid().is_none() {
        return Err(Sec2KeyError::MissingSessionBinding);
    }
    let k_new = ZeroizingKey::new(sec2_rotate_key_begin_async(session, link).await?);
    on_staged(k_new.as_array()).map_err(Sec2KeyError::StageFailed)?;
    sec2_rotate_key_confirm_async(session, k_new.as_array(), link).await?;
    Ok(k_new.take())
}

/// Executes `CMD_SEC_KEY` `0x03` `KEY_UNCLAIM` (with guard bytes `[0xA5, 0x5A]`) over an
/// active SEC2 session, scrubbing device key material & secrets and returning the device
/// to the unclaimed state.
///
/// On success, the device has committed the unclaimed config and torn down the session.
pub async fn sec2_unclaim_async<L: Sec2FrameLink>(
    session: &mut Sec2ClientSession,
    link: &mut L,
) -> Result<(), Sec2KeyError> {
    let req = encode_sec2_key_unclaim_req();
    let plain_reply = send_sealed_sec2_key(session, link, &req).await?;
    decode_sec2_key_empty_ack(wire::OD_SEC2_KEY_UNCLAIM as u8, &plain_reply).map_err(
        |err| match err {
            HandshakeError::Rejected(code) => Sec2KeyError::DeviceRejected {
                sub_op: wire::OD_SEC2_KEY_UNCLAIM as u8,
                code,
            },
            other => Sec2KeyError::InvalidResponse(format!("{other:?}")),
        },
    )
}

async fn send_sec2_claim_fragments<L: Sec2FrameLink>(
    link: &mut L,
    sub_op: u8,
    body: &[u8],
    frag_cap: usize,
) -> Result<(), Sec2ClaimError> {
    let mut frags = Vec::new();
    encode_sec2_fragments(wire::CMD_SEC_CLAIM as u8, sub_op, body, frag_cap, |f| {
        frags.push(f.to_vec());
        Ok::<(), ()>(())
    })
    .map_err(|e| Sec2ClaimError::Rejected(format!("fragment SEC2 claim failed: {e:?}")))?;
    for f in &frags {
        link.send_frame(f)
            .await
            .map_err(Sec2ClaimError::Transport)?;
    }
    Ok(())
}

async fn recv_sec2_claim_message<L: Sec2FrameLink>(
    link: &mut L,
) -> Result<Vec<u8>, Sec2ClaimError> {
    let mut reasm = Sec2Reassembler::new();
    loop {
        let frame = link.recv_frame().await.map_err(Sec2ClaimError::Transport)?;
        if frame.len() >= 2
            && frame[0] == wire::RESP_NACK as u8
            && frame[1] == wire::CMD_SEC_CLAIM as u8
        {
            let code = frame.get(2).copied().unwrap_or(0);
            return Err(map_claim_nack_code(code));
        }
        match reasm.push(&frame) {
            Ok(Some(msg)) => return Ok(msg.body.to_vec()),
            Ok(None) => continue,
            Err(e) => {
                return Err(Sec2ClaimError::Rejected(format!(
                    "malformed SEC2 claim reply fragment: {e:?}"
                )));
            }
        }
    }
}

async fn recv_sec2_message<L: Sec2FrameLink>(
    link: &mut L,
    expected_cmd_lo: u8,
) -> Result<Vec<u8>, String> {
    let mut reasm = Sec2Reassembler::new();
    loop {
        let frame = link.recv_frame().await?;
        if frame.len() >= 2 && frame[0] == wire::RESP_NACK as u8 && frame[1] == expected_cmd_lo {
            let code = frame.get(2).copied().unwrap_or(0);
            return Err(format!(
                "device rejected SEC2 command 0x{expected_cmd_lo:02x} with error 0x{code:02x}"
            ));
        }
        match reasm.push(&frame) {
            Ok(Some(msg)) => return Ok(msg.body.to_vec()),
            Ok(None) => continue,
            Err(e) => return Err(format!("malformed SEC2 reply fragment: {e:?}")),
        }
    }
}

#[cfg(kani)]
mod kani_hex_proofs {
    use super::*;

    fn check_decode_fixed<const N: usize>() {
        let buf: [u8; N] = kani::any();
        let res = decode_hex_key_bytes(&buf);
        let mut all_hex = true;
        let mut i = 0;
        while i < N {
            if !buf[i].is_ascii_hexdigit() {
                all_hex = false;
            }
            i += 1;
        }
        assert!(res.is_ok() == (N == 32 && all_hex));
    }

    #[kani::proof]
    fn proof_od29_a18_decode_hex_key_bytes_total_and_exact() {
        check_decode_fixed::<32>();
        check_decode_fixed::<31>();
        check_decode_fixed::<33>();
        check_decode_fixed::<0>();
    }
}
