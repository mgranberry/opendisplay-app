//! Modular FW 3.x SEC2 (`0x0055` claiming / `0x0056` auth) per-connection
//! dispatcher (`OD-29`).
//!
//! Kept separate from [`crate::security`] so v1 policy/session code and SEC2
//! fragment/ECDH orchestration stay small and independently testable.

use od_crypto_rust::handshake::{
    encode_sec2_fragments, HandshakeError, Sec2AuthDevice, Sec2ClaimDevice, Sec2ClaimOutcome,
    Sec2Message, Sec2Reassembler, D2H_KEY_SLOT, H2D_KEY_SLOT, SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::{POINT_LEN, UID_LEN};
use od_crypto_rust::{
    ccm_open_in_place, ccm_seal_in_place, cmac_transcript, BlockCipher128, RandomSource,
    RustCryptoBackend,
};
use od_proto::config::{
    FlexBuilder, FlexEnvelope, PacketReader, TlvEncode, LENGTH_PREFIXED_PACKET_ID,
};
use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, KeySlot, CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN,
    TRANSCRIPT_MAC_LEN,
};
use od_proto::generated::tlv_schema::{FindMyConfig, SecurityConfig, WifiConfig};
use od_proto::generated::wire_constants as wire;

use core::sync::atomic::{compiler_fence, Ordering};

use super::v1::is_always_plaintext_opcode;
use crate::security::{DeviceAuthSession, EncryptedFrameError, V1_SESSION_KEY_SLOT};

/// Volatile-zeroizes every byte in `buf` with a `SeqCst` compiler fence so the
/// compiler cannot dead-store-eliminate secret scrubbing on drop or return.
#[inline]
pub(crate) fn volatile_zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, initialized mutable reference into `buf`.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Fixed-size secret byte buffer that volatile-zeroizes its storage on [`Drop`],
/// guaranteeing cleanup across normal returns, early `?` errors, and future cancellation.
#[repr(transparent)]
pub(crate) struct ZeroizeBytes<const N: usize>([u8; N]);

impl<const N: usize> ZeroizeBytes<N> {
    #[inline]
    pub(crate) const fn zeroed() -> Self {
        Self([0u8; N])
    }

    #[cfg(feature = "sec2-ecdh")]
    #[inline]
    pub(crate) const fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    #[cfg(feature = "sec2-ecdh")]
    #[inline]
    pub(crate) fn as_array(&self) -> &[u8; N] {
        &self.0
    }

    #[inline]
    pub(crate) fn as_mut_array(&mut self) -> &mut [u8; N] {
        &mut self.0
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl<const N: usize> Drop for ZeroizeBytes<N> {
    fn drop(&mut self) {
        volatile_zeroize(&mut self.0);
    }
}

/// RAII guard that volatile-zeroizes a borrowed scratch slice on [`Drop`],
/// ensuring secret-bearing config copies are scrubbed on success, error, and
/// async future cancellation.
struct ZeroizeSliceGuard<'a>(&'a mut [u8]);

impl<'a> ZeroizeSliceGuard<'a> {
    #[inline]
    fn new(buf: &'a mut [u8]) -> Self {
        Self(buf)
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0
    }
}

impl Drop for ZeroizeSliceGuard<'_> {
    fn drop(&mut self) {
        volatile_zeroize(self.0);
    }
}

/// Minimum length of a v1 encrypted frame: `[cmd:2][nonce_full:16][len:1][tag:12]`.
pub const V1_MIN_ENCRYPTED_FRAME_LEN: usize = 2 + 16 + 1 + 12;

/// Maximum plaintext payload length that fits inside `wire_cap` bytes after adding
/// the v1 encrypted envelope overhead (`A10`).
pub const fn v1_plaintext_budget(wire_cap: usize) -> usize {
    wire_cap.saturating_sub(V1_MIN_ENCRYPTED_FRAME_LEN)
}

/// Returns `true` when `plain_len` fits inside `wire_cap` bytes after adding the
/// v1 encrypted envelope overhead (`A10`).
pub const fn v1_sealed_fits(plain_len: usize, wire_cap: usize) -> bool {
    match plain_len.checked_add(V1_MIN_ENCRYPTED_FRAME_LEN) {
        Some(total) => total <= wire_cap,
        None => false,
    }
}

/// Result of attempting to unwrap an incoming v1 encrypted frame before dispatch.
pub enum V1UnwrapOutcome {
    /// Frame should be dispatched normally as plaintext.
    Plaintext,
    /// Frame was decrypted into `plain_out[..len]` with header `[cmd_hi, cmd_lo]`.
    Decrypted { opcode: u16, plain_len: usize },
    /// Frame failed decryption/auth/replay; send `error_reply[..reply_len]` and stop.
    Rejected { reply_len: usize },
}

/// Attempts to open a v1 encrypted command frame when `auth` holds an active session
/// and `frame` is neither an always-plaintext opcode nor shorter than the v1 envelope.
///
/// On success writes `[cmd_hi, cmd_lo, payload...]` into `plain_out` and returns
/// `V1UnwrapOutcome::Decrypted`. On failure writes `[RESP_ACK, cmd_lo, 0xFF]` for
/// integrity errors or `[RESP_NACK, cmd_lo, OD_SEC_NACK_REPLAY]` for replays.
pub fn try_open_v1_command<R: RandomSource, A: BlockCipher128>(
    auth: &mut DeviceAuthSession,
    backend: &mut RustCryptoBackend<R, 4, A>,
    session_key: &[u8; CRYPTO_KEY_LEN],
    frame: &[u8],
    now_ms: u64,
    plain_out: &mut [u8],
    error_reply: &mut [u8; 3],
) -> V1UnwrapOutcome {
    if !auth.is_authenticated(now_ms) || frame.len() < V1_MIN_ENCRYPTED_FRAME_LEN {
        return V1UnwrapOutcome::Plaintext;
    }
    let opcode = u16::from_be_bytes([frame[0], frame[1]]);
    if is_always_plaintext_opcode(opcode) {
        return V1UnwrapOutcome::Plaintext;
    }
    if plain_out.len() < 2 {
        return V1UnwrapOutcome::Rejected {
            reply_len: DeviceAuthSession::encode_integrity_failure(opcode, error_reply),
        };
    }
    let _ = backend.set_key::<()>(V1_SESSION_KEY_SLOT, *session_key);
    match auth.open_v1_command(backend, frame, now_ms, &mut plain_out[2..]) {
        Ok((op, payload_len)) => {
            let cmd_bytes = op.to_be_bytes();
            plain_out[0] = cmd_bytes[0];
            plain_out[1] = cmd_bytes[1];
            V1UnwrapOutcome::Decrypted {
                opcode: op,
                plain_len: 2 + payload_len,
            }
        }
        Err(EncryptedFrameError::ReplayCounter) => {
            error_reply[0] = wire::RESP_NACK as u8;
            error_reply[1] = (opcode & 0xFF) as u8;
            error_reply[2] = wire::OD_SEC_NACK_REPLAY as u8;
            V1UnwrapOutcome::Rejected { reply_len: 3 }
        }
        Err(_) => V1UnwrapOutcome::Rejected {
            reply_len: DeviceAuthSession::encode_integrity_failure(opcode, error_reply),
        },
    }
}

/// Seals a plaintext response payload (`reply[2..]` for opcode `opcode`) into a v1
/// encrypted response frame inside `out`.
pub fn seal_v1_reply<R: RandomSource, A: BlockCipher128>(
    auth: &mut DeviceAuthSession,
    backend: &mut RustCryptoBackend<R, 4, A>,
    session_key: &[u8; CRYPTO_KEY_LEN],
    opcode: u16,
    plain_reply: &[u8],
    now_ms: u64,
    out: &mut [u8],
) -> Result<usize, EncryptedFrameError<<RustCryptoBackend<R, 4, A> as CryptoBackend>::Error>> {
    let _ = backend.set_key::<()>(V1_SESSION_KEY_SLOT, *session_key);
    auth.seal_v1_response(backend, opcode, plain_reply, now_ms, out)
}

/// Lightweight single-key [`CryptoBackend`] delegating directly to the board's
/// [`BlockCipher128`] (hardware AES peripheral when available, software AES-128 otherwise)
/// with no RNG stub or key-slot table.
struct KeyedAesBackend<'a> {
    engine: &'a dyn BlockCipher128,
    key: [u8; CRYPTO_KEY_LEN],
}

impl Drop for KeyedAesBackend<'_> {
    fn drop(&mut self) {
        volatile_zeroize(&mut self.key);
    }
}

impl CryptoBackend for KeyedAesBackend<'_> {
    type Error = od_crypto_rust::CcmError;

    fn fill_random(&mut self, _dest: &mut [u8]) -> Result<(), Self::Error> {
        Err(od_crypto_rust::CcmError::Aead)
    }

    fn transcript_mac(
        &mut self,
        _slot: KeySlot,
        transcript: &[u8],
        out_tag: &mut [u8; TRANSCRIPT_MAC_LEN],
    ) -> Result<(), Self::Error> {
        cmac_transcript(self.engine, &self.key, transcript, out_tag);
        Ok(())
    }

    fn seal_in_place(
        &mut self,
        _slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error> {
        ccm_seal_in_place(self.engine, &self.key, nonce, aad, buf, out_tag)
    }

    fn open_in_place(
        &mut self,
        _slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<Self::Error>> {
        ccm_open_in_place(self.engine, &self.key, nonce, aad, buf, tag)
    }
}

/// Unwraps a v1 encrypted frame directly using the session key stored on `auth`
/// and the board's injected [`BlockCipher128`] engine.
pub fn try_open_v1_command_session(
    auth: &mut DeviceAuthSession,
    aes: &dyn BlockCipher128,
    frame: &[u8],
    now_ms: u64,
    plain_out: &mut [u8],
    error_reply: &mut [u8; 3],
) -> V1UnwrapOutcome {
    if !auth.is_authenticated(now_ms) || frame.len() < V1_MIN_ENCRYPTED_FRAME_LEN {
        return V1UnwrapOutcome::Plaintext;
    }
    let opcode = u16::from_be_bytes([frame[0], frame[1]]);
    if is_always_plaintext_opcode(opcode) {
        return V1UnwrapOutcome::Plaintext;
    }
    let Some(session_key) = auth.v1_session_key(now_ms) else {
        return V1UnwrapOutcome::Plaintext;
    };
    if plain_out.len() < 2 {
        return V1UnwrapOutcome::Rejected {
            reply_len: DeviceAuthSession::encode_integrity_failure(opcode, error_reply),
        };
    }
    let mut backend = KeyedAesBackend {
        engine: aes,
        key: session_key,
    };
    match auth.open_v1_command(&mut backend, frame, now_ms, &mut plain_out[2..]) {
        Ok((op, payload_len)) => {
            let cmd_bytes = op.to_be_bytes();
            plain_out[0] = cmd_bytes[0];
            plain_out[1] = cmd_bytes[1];
            V1UnwrapOutcome::Decrypted {
                opcode: op,
                plain_len: 2 + payload_len,
            }
        }
        Err(EncryptedFrameError::ReplayCounter) => {
            error_reply[0] = wire::RESP_NACK as u8;
            error_reply[1] = (opcode & 0xFF) as u8;
            error_reply[2] = wire::OD_SEC_NACK_REPLAY as u8;
            V1UnwrapOutcome::Rejected { reply_len: 3 }
        }
        Err(_) => V1UnwrapOutcome::Rejected {
            reply_len: DeviceAuthSession::encode_integrity_failure(opcode, error_reply),
        },
    }
}

/// Seals a v1 response directly using the session key stored on `auth`
/// and the board's injected [`BlockCipher128`] engine.
pub fn seal_v1_reply_session(
    auth: &mut DeviceAuthSession,
    aes: &dyn BlockCipher128,
    opcode: u16,
    plain_reply: &[u8],
    now_ms: u64,
    out: &mut [u8],
) -> Option<usize> {
    let session_key = auth.v1_session_key(now_ms)?;
    let mut backend = KeyedAesBackend {
        engine: aes,
        key: session_key,
    };
    auth.seal_v1_response(&mut backend, opcode, plain_reply, now_ms, out)
        .ok()
}

/// Outcome of handling one incoming SEC2 (`0x0055` / `0x0056`) wire fragment.
#[derive(Debug)]
pub enum Sec2DispatchOutcome {
    /// Fragment was not a SEC2 `0x0055` / `0x0056` frame.
    Unhandled,
    /// Fragment buffered; waiting for more fragments.
    NeedMoreFragments,
    /// Handshake step succeeded and emitted D->H fragments.
    Replied,
    /// Claim handshake completed; caller should persist `outcome.k_new` via
    /// [`build_claimed_security_config`] and commit it to flash.
    Claimed(Sec2ClaimOutcome),
    /// Auth handshake completed; session keys have been installed into `backend`.
    Authenticated {
        session_timeout_s: u16,
        k_h2d: [u8; CRYPTO_KEY_LEN],
        k_d2h: [u8; CRYPTO_KEY_LEN],
        sid: [u8; CRYPTO_KEY_LEN],
    },
    /// Fragment or handshake failed; caller receives the exact error code.
    Error(u8),
}

/// Borrowed P-256 ECDH shared-secret callback (`peer_xy -> Z`).
pub type Sec2EcdhFn<'a> = &'a mut dyn FnMut(&[u8; POINT_LEN]) -> Result<[u8; 32], ()>;

/// Borrowed SEC2 outbound fragment emitter callback.
pub type Sec2EmitFn<'a> = &'a mut dyn FnMut(&[u8]) -> Result<(), ()>;

/// Per-connection SEC2 (`0x0055` claiming / `0x0056` auth) fragment + state machine.
pub struct Sec2SessionDispatcher {
    reassembler: Sec2Reassembler,
    claim: Sec2ClaimDevice,
    auth: Option<Sec2AuthDevice>,
    frag_max: u16,
}

impl Sec2SessionDispatcher {
    /// Creates a dispatcher for a device with `uid`, `dflags`, and default timeout,
    /// deriving `K_ext` using the supplied [`BlockCipher128`] (`OD-184`).
    pub fn new_with_engine(
        engine: &dyn BlockCipher128,
        uid: [u8; UID_LEN],
        dflags: u8,
        session_timeout_s: u16,
        existing_k_dev: Option<&[u8; CRYPTO_KEY_LEN]>,
        frag_max: usize,
    ) -> Self {
        Self {
            reassembler: Sec2Reassembler::new(),
            claim: Sec2ClaimDevice::new(uid, dflags, session_timeout_s),
            auth: existing_k_dev.map(|k| {
                Sec2AuthDevice::new_with_engine(engine, uid, dflags, k, session_timeout_s)
            }),
            frag_max: frag_max.min(u16::MAX as usize) as u16,
        }
    }

    /// Creates an unclaimed dispatcher (`existing_k_dev == None`) without invoking AES.
    pub const fn new_unclaimed(
        uid: [u8; UID_LEN],
        dflags: u8,
        session_timeout_s: u16,
        frag_max: usize,
    ) -> Self {
        let frag_max = if frag_max > u16::MAX as usize {
            u16::MAX
        } else {
            frag_max as u16
        };
        Self {
            reassembler: Sec2Reassembler::new(),
            claim: Sec2ClaimDevice::new(uid, dflags, session_timeout_s),
            auth: None,
            frag_max,
        }
    }

    /// Returns the 8-byte device UID bound to this dispatcher.
    pub const fn uid(&self) -> [u8; UID_LEN] {
        self.claim.uid()
    }

    /// Updates or clears the `CMD_SEC_AUTH` device key in-place (after claim, key rotation,
    /// or unclaim).
    pub fn set_auth_key(
        &mut self,
        engine: &dyn BlockCipher128,
        new_k_dev: Option<&[u8; CRYPTO_KEY_LEN]>,
        session_timeout_s: u16,
    ) {
        let uid = self.claim.uid();
        let dflags = self.claim.dflags();
        self.auth = new_k_dev
            .map(|k| Sec2AuthDevice::new_with_engine(engine, uid, dflags, k, session_timeout_s));
    }

    /// Enables or disables physical/gesture claim mode (`0x0055`).
    pub fn set_claim_mode(&mut self, active: bool) {
        self.claim.set_claim_mode(active);
    }

    /// Updates the outbound fragment ceiling (e.g. after a BLE ATT MTU exchange, `A12`).
    pub fn set_frag_max(&mut self, frag_max: usize) {
        self.frag_max = frag_max.min(u16::MAX as usize) as u16;
    }

    /// Resets any pending claim state and partial fragments (e.g. on window expiry/replacement).
    pub fn abort_pending_claim(&mut self) {
        self.reassembler.reset();
        self.claim.abort();
    }

    /// Returns `true` when an `AUTH_HELLO` (`0x0056`) handshake is in flight awaiting `AUTH_FINISH`.
    pub fn has_pending_auth(&self) -> bool {
        self.auth.as_ref().is_some_and(Sec2AuthDevice::has_pending)
    }

    /// Installs a pre-seeded `Sec2AuthDevice` for bounded Kani proofs without unwinding CMAC.
    #[cfg(kani)]
    pub(crate) fn kani_set_auth_device(&mut self, auth: Sec2AuthDevice) {
        self.auth = Some(auth);
    }

    /// Clears all in-flight fragment, claim, and pending auth handshake state on transport
    /// disconnect while retaining persistent claimed credentials for subsequent reconnects.
    pub fn on_disconnect(&mut self) {
        self.reassembler.reset();
        self.claim.abort();
        if let Some(auth) = self.auth.as_mut() {
            auth.abort();
        }
    }

    /// Handles one incoming wire fragment without allocating a [`RustCryptoBackend`] or
    /// monomorphizing per transport/closure (`OD-193`).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_fragment_with_engine(
        &mut self,
        aes_engine: &dyn BlockCipher128,
        frame: &[u8],
        qd: &[u8; POINT_LEN],
        nd: &[u8; 16],
        k_new: &[u8; CRYPTO_KEY_LEN],
        ecdh_z: Sec2EcdhFn<'_>,
        emit: Sec2EmitFn<'_>,
    ) -> Sec2DispatchOutcome {
        if frame.len() < 2
            || frame[0] != 0x00
            || !matches!(
                u32::from(frame[1]),
                wire::CMD_SEC_CLAIM | wire::CMD_SEC_AUTH
            )
        {
            return Sec2DispatchOutcome::Unhandled;
        }
        let msg = match self.reassembler.push(frame) {
            Ok(Some(m)) => m,
            Ok(None) => return Sec2DispatchOutcome::NeedMoreFragments,
            Err(_) => return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_MALFORMED as u8),
        };
        let mut out_body = [0u8; SEC2_MAX_BODY_LEN];
        match u32::from(msg.cmd_lo) {
            wire::CMD_SEC_CLAIM => Self::dispatch_claim(
                &mut self.claim,
                usize::from(self.frag_max),
                aes_engine,
                msg,
                qd,
                nd,
                k_new,
                ecdh_z,
                &mut out_body,
                emit,
            ),
            wire::CMD_SEC_AUTH => Self::dispatch_auth(
                self.auth.as_mut(),
                usize::from(self.frag_max),
                aes_engine,
                msg,
                qd,
                nd,
                ecdh_z,
                &mut out_body,
                emit,
            ),
            _ => Sec2DispatchOutcome::Unhandled,
        }
    }

    /// Handles one incoming wire fragment, emitting zero or more D->H fragments via `emit`
    /// and installing derived session keys into `backend`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_fragment<R: RandomSource, A: BlockCipher128, E>(
        &mut self,
        backend: &mut RustCryptoBackend<R, 4, A>,
        frame: &[u8],
        qd: [u8; POINT_LEN],
        nd: [u8; 16],
        k_new: [u8; CRYPTO_KEY_LEN],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        mut emit: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Sec2DispatchOutcome {
        let mut ecdh_once = Some(ecdh_z);
        let mut ecdh_cb = |peer_xy: &[u8; POINT_LEN]| {
            ecdh_once
                .take()
                .ok_or(())
                .and_then(|f| f(peer_xy).map_err(|_| ()))
        };
        let mut emit_cb = |frag: &[u8]| emit(frag).map_err(|_| ());
        let outcome = self.handle_fragment_with_engine(
            backend.aes_engine().as_dyn(),
            frame,
            &qd,
            &nd,
            &k_new,
            &mut ecdh_cb,
            &mut emit_cb,
        );
        match &outcome {
            Sec2DispatchOutcome::Claimed(claimed) => {
                let _ = backend.set_key::<()>(H2D_KEY_SLOT, claimed.session_keys.k_h2d);
                let _ = backend.set_key::<()>(D2H_KEY_SLOT, claimed.session_keys.k_d2h);
            }
            Sec2DispatchOutcome::Authenticated { k_h2d, k_d2h, .. } => {
                let _ = backend.set_key::<()>(H2D_KEY_SLOT, *k_h2d);
                let _ = backend.set_key::<()>(D2H_KEY_SLOT, *k_d2h);
            }
            _ => {}
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn dispatch_claim(
        claim: &mut Sec2ClaimDevice,
        frag_max: usize,
        aes_engine: &dyn BlockCipher128,
        msg: Sec2Message<'_>,
        qd: &[u8; POINT_LEN],
        nd: &[u8; 16],
        k_new: &[u8; CRYPTO_KEY_LEN],
        ecdh_z: Sec2EcdhFn<'_>,
        out_body: &mut [u8; SEC2_MAX_BODY_LEN],
        emit: Sec2EmitFn<'_>,
    ) -> Sec2DispatchOutcome {
        match u32::from(msg.sub_op) {
            wire::OD_SEC2_CLAIM_BEGIN => {
                match claim.handle_begin_with_engine(
                    aes_engine,
                    msg.body,
                    *qd,
                    *nd,
                    *k_new,
                    |peer_xy| ecdh_z(peer_xy),
                    out_body,
                ) {
                    Ok(n) => {
                        if encode_sec2_fragments(
                            msg.cmd_lo,
                            msg.sub_op,
                            &out_body[..n],
                            frag_max,
                            &mut *emit,
                        )
                        .is_err()
                        {
                            return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                        }
                        Sec2DispatchOutcome::Replied
                    }
                    Err(e) => Sec2DispatchOutcome::Error(map_handshake_err(e)),
                }
            }
            wire::OD_SEC2_CLAIM_NONCE => {
                match claim.handle_nonce_with_engine::<()>(aes_engine, msg.body, out_body) {
                    Ok((n, _code)) => {
                        if encode_sec2_fragments(
                            msg.cmd_lo,
                            msg.sub_op,
                            &out_body[..n],
                            frag_max,
                            &mut *emit,
                        )
                        .is_err()
                        {
                            return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                        }
                        Sec2DispatchOutcome::Replied
                    }
                    Err(e) => Sec2DispatchOutcome::Error(map_handshake_err(e)),
                }
            }
            wire::OD_SEC2_CLAIM_CONFIRM => match claim.handle_confirm::<()>(msg.body, out_body) {
                Ok((n, outcome)) => {
                    if encode_sec2_fragments(
                        msg.cmd_lo,
                        msg.sub_op,
                        &out_body[..n],
                        frag_max,
                        &mut *emit,
                    )
                    .is_err()
                    {
                        return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                    }
                    Sec2DispatchOutcome::Claimed(outcome)
                }
                Err(e) => Sec2DispatchOutcome::Error(map_handshake_err(e)),
            },
            wire::OD_SEC2_CLAIM_ABORT | wire::OD_SEC2_CLAIM_EXIT => {
                claim.abort();
                if encode_sec2_fragments(msg.cmd_lo, msg.sub_op, &[], frag_max, &mut *emit).is_err()
                {
                    return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                }
                Sec2DispatchOutcome::Replied
            }
            _ => Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_MALFORMED as u8),
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn dispatch_auth(
        auth: Option<&mut Sec2AuthDevice>,
        frag_max: usize,
        aes_engine: &dyn BlockCipher128,
        msg: Sec2Message<'_>,
        qd: &[u8; POINT_LEN],
        nd: &[u8; 16],
        ecdh_z: Sec2EcdhFn<'_>,
        out_body: &mut [u8; SEC2_MAX_BODY_LEN],
        emit: Sec2EmitFn<'_>,
    ) -> Sec2DispatchOutcome {
        let Some(auth) = auth else {
            return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_NOT_CLAIMED as u8);
        };
        match u32::from(msg.sub_op) {
            wire::OD_SEC2_AUTH_HELLO => match auth.handle_hello_with_engine(
                aes_engine,
                msg.body,
                *qd,
                *nd,
                |peer_xy| ecdh_z(peer_xy),
                out_body,
            ) {
                Ok(n) => {
                    if encode_sec2_fragments(
                        msg.cmd_lo,
                        msg.sub_op,
                        &out_body[..n],
                        frag_max,
                        &mut *emit,
                    )
                    .is_err()
                    {
                        return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                    }
                    Sec2DispatchOutcome::Replied
                }
                Err(e) => Sec2DispatchOutcome::Error(map_handshake_err(e)),
            },
            wire::OD_SEC2_AUTH_FINISH => match auth.handle_finish::<()>(msg.body, out_body) {
                Ok((n, outcome)) => {
                    if encode_sec2_fragments(
                        msg.cmd_lo,
                        msg.sub_op,
                        &out_body[..n],
                        frag_max,
                        &mut *emit,
                    )
                    .is_err()
                    {
                        return Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                    }
                    Sec2DispatchOutcome::Authenticated {
                        session_timeout_s: outcome.session_timeout_s,
                        k_h2d: outcome.session_keys.k_h2d,
                        k_d2h: outcome.session_keys.k_d2h,
                        sid: outcome.session_keys.sid,
                    }
                }
                Err(e) => Sec2DispatchOutcome::Error(map_handshake_err(e)),
            },
            _ => Sec2DispatchOutcome::Error(wire::OD_SEC_ERR_MALFORMED as u8),
        }
    }
}

fn map_handshake_err<E>(err: HandshakeError<E>) -> u8 {
    match err {
        HandshakeError::Rejected(code) => code,
        HandshakeError::InvalidState => wire::OD_SEC_ERR_BAD_STATE as u8,
        HandshakeError::MalformedFrame | HandshakeError::BufferTooSmall => {
            wire::OD_SEC_ERR_MALFORMED as u8
        }
        HandshakeError::ProofMismatch | HandshakeError::CommitmentMismatch => {
            wire::OD_SEC_ERR_AUTH_FAILED as u8
        }
        _ => wire::OD_SEC_ERR_CRYPTO_ERROR as u8,
    }
}

/// Error returned by [`commit_claimed_security_config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sec2CommitError {
    /// Existing config was malformed or output scratch was too small (`A7`).
    Config(od_proto::config::ConfigError),
    /// Backing store rejected the commit (old config remains active).
    Commit(crate::control::ControlCommitError),
}

/// Builds the updated Flex config blob (`A6`/`A7`) for a completed SEC2 claim and
/// commits it through [`crate::control::DeviceControl::commit_config`].
///
/// Leaves stored config untouched if encoding or persistence fails, and unconditionally
/// volatile-zeroizes `scratch` (including `base_copy` and the encoded config blob) on
/// success, error, or future cancellation.
pub async fn commit_claimed_security_config<C: crate::control::DeviceControl>(
    control: &mut C,
    k_new: &[u8; CRYPTO_KEY_LEN],
    session_timeout_s: u16,
    scratch: &mut [u8],
) -> Result<(), Sec2CommitError> {
    let mut scratch_guard = ZeroizeSliceGuard::new(scratch);
    let base_len = control.current_config().len();
    if base_len > scratch_guard.as_mut_slice().len() {
        return Err(Sec2CommitError::Config(
            od_proto::config::ConfigError::BufferTooShort,
        ));
    }
    let (base_copy, out_buf) = scratch_guard.as_mut_slice().split_at_mut(base_len);
    base_copy.copy_from_slice(control.current_config());
    let committed = build_claimed_security_config(k_new, session_timeout_s, base_copy, out_buf)
        .map_err(Sec2CommitError::Config)?;
    // Scrub the copied base config immediately before awaiting flash persistence;
    // `scratch_guard` also scrubs both `base_copy` and `out_buf` on drop/cancellation.
    volatile_zeroize(base_copy);
    control
        .commit_config(committed)
        .await
        .map_err(Sec2CommitError::Commit)
}

/// Builds a Flex TLV config blob containing `SecurityConfig` (`0x27`) updated for
/// a completed SEC2 claim (`k_new`, `encryption_enabled = 1`, `session_timeout_s`,
/// `reserved[0] = OD_SEC27_AT_REST_SEC2`).
///
/// - When `base_blob` is empty, creates a fresh security-only envelope.
/// - When `base_blob` is non-empty, it must parse cleanly (bad CRC/truncation fails
///   before writing output, `A7`).
/// - Preserves all other legacy and extended TLVs in valid order, and preserves any
///   existing `SecurityConfig` `flags` (never setting `SHOW_KEY_ON_SCREEN`, `A6`),
///   `reset_pin`, and `reserved[1..]` bytes.
pub fn build_claimed_security_config<'a>(
    k_new: &[u8; CRYPTO_KEY_LEN],
    session_timeout_s: u16,
    base_blob: &[u8],
    out: &'a mut [u8],
) -> Result<&'a [u8], od_proto::config::ConfigError> {
    const SEC27_RESERVED0_OFFSET: usize = 21;

    let mut sec_raw = ZeroizeBytes::<{ <SecurityConfig>::HEAD_LEN }>::zeroed();
    let env = if base_blob.is_empty() {
        None
    } else {
        let parsed = FlexEnvelope::parse(base_blob)?;
        let mut scan = PacketReader::new(parsed.tlvs().packets());
        while let Some(pkt) = scan.next_packet()? {
            if pkt.id == <SecurityConfig as TlvEncode<u8>>::ID {
                let existing = SecurityConfig::decode(pkt.body)?;
                sec_raw.as_mut_array()[..<SecurityConfig>::HEAD_LEN]
                    .copy_from_slice(existing.as_bytes());
            }
        }
        Some(parsed)
    };

    sec_raw.as_mut_array()[SEC27_RESERVED0_OFFSET] = wire::OD_SEC27_AT_REST_SEC2 as u8;
    let mut sec = SecurityConfig::decode(sec_raw.as_slice())?;
    sec.set_encryption_enabled(1);
    sec.set_encryption_key(k_new);
    sec.set_session_timeout_seconds(session_timeout_s);

    let mut b = FlexBuilder::new(out)?;
    let mut sec_written = false;
    if let Some(env) = env {
        let mut reader = PacketReader::new(env.tlvs().packets());
        while let Some(pkt) = reader.next_packet()? {
            if pkt.id == <SecurityConfig as TlvEncode<u8>>::ID {
                continue;
            }
            if !sec_written && pkt.id >= LENGTH_PREFIXED_PACKET_ID {
                b.push(&sec)?;
                sec_written = true;
            }
            b.push_raw(pkt.id, pkt.body)?;
        }
    }
    if !sec_written {
        b.push(&sec)?;
    }
    b.finish()
}

/// Builds a Flex TLV config blob scrubbed for `CMD_SEC_KEY` `KEY_UNCLAIM` (`SECURITY_V2.md` §10.4):
/// - zeroes `0x26` `WifiConfig::password` (if present),
/// - zeroes `0x2D` `FindMyConfig::{eik, net_a_adv_key, advertisement_key}` (if present),
/// - resets `0x27` `SecurityConfig` to unclaimed (`encryption_enabled = 0`, `encryption_key = 0`,
///   `reserved[0] = 0`, `OD_SECURITY_FLAG_SHOW_KEY_ON_SCREEN` cleared), preserving
///   `session_timeout_seconds`, other `flags`, `reset_pin`, and all non-secret TLVs.
pub fn build_unclaimed_security_config<'a>(
    base_blob: &[u8],
    out: &'a mut [u8],
) -> Result<&'a [u8], od_proto::config::ConfigError> {
    const SEC27_RESERVED0_OFFSET: usize = 21;

    let mut sec_raw = ZeroizeBytes::<{ <SecurityConfig>::HEAD_LEN }>::zeroed();
    let env = if base_blob.is_empty() {
        None
    } else {
        let parsed = FlexEnvelope::parse(base_blob)?;
        let mut scan = PacketReader::new(parsed.tlvs().packets());
        while let Some(pkt) = scan.next_packet()? {
            if pkt.id == <SecurityConfig as TlvEncode<u8>>::ID {
                let existing = SecurityConfig::decode(pkt.body)?;
                sec_raw.as_mut_array()[..<SecurityConfig>::HEAD_LEN]
                    .copy_from_slice(existing.as_bytes());
            }
        }
        Some(parsed)
    };

    sec_raw.as_mut_array()[SEC27_RESERVED0_OFFSET] = 0;
    let mut sec = SecurityConfig::decode(sec_raw.as_slice())?;
    let scrubbed_flags = sec.flags() & !(wire::OD_SECURITY_FLAG_SHOW_KEY_ON_SCREEN as u8);
    sec.set_encryption_enabled(0);
    sec.set_encryption_key(&[0u8; CRYPTO_KEY_LEN]);
    sec.set_flags(scrubbed_flags);

    let mut b = FlexBuilder::new(out)?;
    let mut sec_written = false;
    if let Some(env) = env {
        let mut reader = PacketReader::new(env.tlvs().packets());
        while let Some(pkt) = reader.next_packet()? {
            if pkt.id == <SecurityConfig as TlvEncode<u8>>::ID {
                continue;
            }
            if !sec_written && pkt.id >= LENGTH_PREFIXED_PACKET_ID {
                b.push(&sec)?;
                sec_written = true;
            }
            if pkt.id == <WifiConfig as TlvEncode<u8>>::ID {
                let mut wifi = WifiConfig::decode(pkt.body)?;
                wifi.set_password(&[0u8; 32]);
                b.push(&wifi)?;
            } else if pkt.id == <FindMyConfig as TlvEncode<u8>>::ID {
                let mut fm = FindMyConfig::decode(pkt.body)?;
                fm.set_eik(&[0u8; 32]);
                fm.set_net_a_adv_key(&[0u8; 28]);
                fm.set_advertisement_key(&[0u8; 20]);
                b.push(&fm)?;
            } else {
                b.push_raw(pkt.id, pkt.body)?;
            }
        }
    }
    if !sec_written {
        b.push(&sec)?;
    }
    b.finish()
}

/// Scrubs device key material and secrets via [`build_unclaimed_security_config`] and
/// commits the resulting unclaimed config atomically through [`crate::control::DeviceControl::commit_config`].
///
/// Unconditionally volatile-zeroizes `scratch` (including `base_copy` containing the
/// previous credentials) on success, error, or async future cancellation.
pub async fn commit_unclaimed_security_config<C: crate::control::DeviceControl>(
    control: &mut C,
    scratch: &mut [u8],
) -> Result<(), Sec2CommitError> {
    let mut scratch_guard = ZeroizeSliceGuard::new(scratch);
    let base_len = control.current_config().len();
    if base_len > scratch_guard.as_mut_slice().len() {
        return Err(Sec2CommitError::Config(
            od_proto::config::ConfigError::BufferTooShort,
        ));
    }
    let (base_copy, out_buf) = scratch_guard.as_mut_slice().split_at_mut(base_len);
    base_copy.copy_from_slice(control.current_config());
    let committed =
        build_unclaimed_security_config(base_copy, out_buf).map_err(Sec2CommitError::Config)?;
    // Scrub original credentials in `base_copy` immediately before awaiting flash commit;
    // `scratch_guard` also scrubs the entire `scratch` slice on drop/cancellation.
    volatile_zeroize(base_copy);
    control
        .commit_config(committed)
        .await
        .map_err(Sec2CommitError::Commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a10_v1_payload_budget_and_mtu_boundaries() {
        // Full config chunk is 100 plain bytes -> 131 sealed bytes.
        // MTU 133 => 130 ATT value bytes (1 short). MTU 134 => 131 ATT value bytes (exact).
        assert!(!v1_sealed_fits(100, 133 - 3));
        assert!(v1_sealed_fits(100, 134 - 3));

        // X4 sleep-trace: 23 header bytes + 68 per row. At MTU 247 (244 ATT value bytes):
        // 3 rows = 227 plain bytes (258 sealed, overflows by 14); 2 rows = 159 plain bytes (fits).
        let att_cap_247 = 247 - 3;
        assert_eq!(v1_plaintext_budget(att_cap_247), 213);
        // Exact 240 B plaintext route without overhead yields 240 B.
        assert_eq!(v1_plaintext_budget(247 - 3), 213);
        assert!(!v1_sealed_fits(23 + 3 * 68, att_cap_247));
        assert!(v1_sealed_fits(23 + 2 * 68, att_cap_247));
    }

    #[test]
    fn commit_claimed_and_unclaimed_scrub_scratch_on_success_error_and_cancel() {
        use core::future::Future;
        use core::pin::Pin;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        use crate::control::{
            ControlCommitError, DeviceControl, DeviceIdentConfig, NoopBoardCrypto,
        };
        use crate::DisplayConfiguration;
        use od_proto::identity::FirmwareTarget;

        #[derive(Clone, Copy)]
        enum CommitBehavior {
            Succeed,
            Fail,
            PendingForever,
        }

        struct MockControl {
            crypto: NoopBoardCrypto,
            cfg: [u8; 256],
            cfg_len: usize,
            behavior: CommitBehavior,
        }

        impl DeviceControl for MockControl {
            type Crypto = NoopBoardCrypto;

            fn board_crypto(&self) -> &Self::Crypto {
                &self.crypto
            }

            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                &mut self.crypto
            }

            fn ident(&self) -> DeviceIdentConfig {
                DeviceIdentConfig {
                    display: DisplayConfiguration {
                        width: 800,
                        height: 480,
                        color_scheme: 0,
                        supports_partial: false,
                    },
                    target: FirmwareTarget::Nrf52840,
                    panel_ic_type: 1,
                    board: None,
                }
            }

            fn current_config(&self) -> &[u8] {
                &self.cfg[..self.cfg_len]
            }

            async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
                match self.behavior {
                    CommitBehavior::Succeed => {
                        self.cfg[..blob.len()].copy_from_slice(blob);
                        self.cfg_len = blob.len();
                        Ok(())
                    }
                    CommitBehavior::Fail => Err(ControlCommitError::Failed),
                    CommitBehavior::PendingForever => {
                        core::future::pending::<()>().await;
                        Ok(())
                    }
                }
            }

            fn reboot(&mut self) -> ! {
                unreachable!()
            }
        }

        fn noop_waker() -> Waker {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
            // SAFETY: no-op vtable with null data pointer.
            unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
        }

        fn poll_once<F: Future>(mut fut: Pin<&mut F>) -> Poll<F::Output> {
            let waker = noop_waker();
            let mut cx = Context::from_waker(&waker);
            fut.as_mut().poll(&mut cx)
        }

        let mut ctrl = MockControl {
            crypto: NoopBoardCrypto,
            cfg: [0u8; 256],
            cfg_len: 0,
            behavior: CommitBehavior::Succeed,
        };
        let key = [0xA5u8; CRYPTO_KEY_LEN];
        let mut scratch = [0xEEu8; 512];

        // 1. Claim commit succeeds -> entire scratch is zeroed.
        {
            let fut = commit_claimed_security_config(&mut ctrl, &key, 60, &mut scratch);
            futures_pin_assert_ok(fut);
        }
        assert!(scratch.iter().all(|&b| b == 0));
        assert!(ctrl.cfg_len > 0);

        // 2. Unclaim commit succeeds -> entire scratch (including base_copy with old key) is zeroed.
        scratch.fill(0xCC);
        {
            let fut = commit_unclaimed_security_config(&mut ctrl, &mut scratch);
            futures_pin_assert_ok(fut);
        }
        assert!(scratch.iter().all(|&b| b == 0));

        // 3. Re-claim then fail commit -> entire scratch is zeroed on error.
        ctrl.behavior = CommitBehavior::Fail;
        scratch.fill(0xBB);
        {
            let fut = commit_claimed_security_config(&mut ctrl, &key, 60, &mut scratch);
            let mut fut = core::pin::pin!(fut);
            assert!(matches!(
                poll_once(fut.as_mut()),
                Poll::Ready(Err(Sec2CommitError::Commit(ControlCommitError::Failed)))
            ));
        }
        assert!(scratch.iter().all(|&b| b == 0));

        // 4. Future cancelled mid-commit (Poll::Pending then drop) -> entire scratch is zeroed.
        ctrl.behavior = CommitBehavior::PendingForever;
        scratch.fill(0xDD);
        {
            let fut = commit_claimed_security_config(&mut ctrl, &key, 60, &mut scratch);
            let mut fut = core::pin::pin!(fut);
            assert!(matches!(poll_once(fut.as_mut()), Poll::Pending));
            // `fut` is dropped here without completing.
        }
        assert!(scratch.iter().all(|&b| b == 0));

        fn futures_pin_assert_ok<F: Future<Output = Result<(), Sec2CommitError>>>(fut: F) {
            let mut fut = core::pin::pin!(fut);
            assert!(matches!(poll_once(fut.as_mut()), Poll::Ready(Ok(()))));
        }
    }

    #[test]
    fn r05_sec2_dispatcher_disconnect_retires_pending_auth_and_allows_reconnect() {
        struct StubAes;
        impl BlockCipher128 for StubAes {
            fn encrypt_block(&self, key: &[u8; CRYPTO_KEY_LEN], block: &mut [u8; 16]) {
                for (b, k) in block.iter_mut().zip(key.iter()) {
                    *b ^= *k ^ 0x5A;
                }
            }
        }

        let uid = [0x11u8; UID_LEN];
        let k_dev = [0x42u8; CRYPTO_KEY_LEN];
        let mut disp =
            Sec2SessionDispatcher::new_with_engine(&StubAes, uid, 0, 60, Some(&k_dev), 100);
        assert!(!disp.has_pending_auth());

        // Construct valid 82 B AUTH_HELLO body: [version=2][frag_max=100][Qc:64][Nc:16]
        // wrapped in a single-fragment frame [0x00, 0x56, 0x01, 0x80, body...].
        let mut hello_frame = [0u8; 4 + 82];
        hello_frame[0] = 0x00;
        hello_frame[1] = wire::CMD_SEC_AUTH as u8;
        hello_frame[2] = wire::OD_SEC2_AUTH_HELLO as u8;
        hello_frame[3] = wire::OD_SEC2_FRAG_LAST as u8;
        hello_frame[4] = 0x02; // SEC2_VERSION
        hello_frame[5] = 100;
        hello_frame[6..70].fill(0xAA);
        hello_frame[70..86].fill(0xBB);

        let qd = [0xCCu8; POINT_LEN];
        let nd = [0xDDu8; 16];
        let k_new = [0u8; CRYPTO_KEY_LEN];
        let mut emitted = 0usize;
        let out = disp.handle_fragment_with_engine(
            &StubAes,
            &hello_frame,
            &qd,
            &nd,
            &k_new,
            &mut |_| Ok([0x77u8; 32]),
            &mut |_| {
                emitted += 1;
                Ok(())
            },
        );
        assert!(matches!(out, Sec2DispatchOutcome::Replied));
        assert_eq!(emitted, 1);
        assert!(disp.has_pending_auth());

        // Disconnect mid-handshake: pending auth state must be retired immediately.
        disp.on_disconnect();
        assert!(!disp.has_pending_auth());

        // Delayed AUTH_FINISH [0x00, 0x56, 0x02, 0x80, tag_c:16] must fail with BAD_STATE (0x02).
        let mut finish_frame = [0u8; 4 + 16];
        finish_frame[0] = 0x00;
        finish_frame[1] = wire::CMD_SEC_AUTH as u8;
        finish_frame[2] = wire::OD_SEC2_AUTH_FINISH as u8;
        finish_frame[3] = wire::OD_SEC2_FRAG_LAST as u8;
        finish_frame[4..20].fill(0x33);
        let stale = disp.handle_fragment_with_engine(
            &StubAes,
            &finish_frame,
            &qd,
            &nd,
            &k_new,
            &mut |_| Ok([0x77u8; 32]),
            &mut |_| Ok(()),
        );
        assert!(matches!(
            stale,
            Sec2DispatchOutcome::Error(code) if code == wire::OD_SEC_ERR_BAD_STATE as u8
        ));
        assert!(!disp.has_pending_auth());

        // Reconnect: a fresh AUTH_HELLO still works because persistent k_ext was retained.
        let reconnect = disp.handle_fragment_with_engine(
            &StubAes,
            &hello_frame,
            &qd,
            &nd,
            &k_new,
            &mut |_| Ok([0x88u8; 32]),
            &mut |_| Ok(()),
        );
        assert!(matches!(reconnect, Sec2DispatchOutcome::Replied));
        assert!(disp.has_pending_auth());
    }
}
