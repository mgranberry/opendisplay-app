//! Allocation-free `no_std` authentication and claiming handshakes (`OD-29`).
//!
//! Provides:
//! - Legacy v1 (`0x0050`) host-side two-step mutual-auth client (`V1AuthClient`)
//!   compatible with both 19-byte mutual-auth (`Response::AuthProof`) and legacy
//!   3-byte (`Response::AuthStatus(0)`) replies.
//! - FW 3.x SEC2 (`SECURITY_V2.md`) fragmentation/reassembly (`encode_sec2_fragments`,
//!   `Sec2Reassembler`), `0x0055` claiming (`Sec2ClaimClient` / `Sec2ClaimDevice`),
//!   and `0x0056` session authentication (`Sec2AuthClient` / `Sec2AuthDevice`).

use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, KeySlot, CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN,
};
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::response::{DecodeError, Response, ResponseDecoder, SessionPhase};

use crate::sec2::{self, SessionKeys, POINT_LEN, UID_LEN};
#[cfg(feature = "sw-aes")]
use crate::SoftwareAes128;
use crate::{ct_eq, v1, BlockCipher128};

/// Key slot holding the active v1 session key or SEC2 H->D directional key.
pub const H2D_KEY_SLOT: KeySlot = KeySlot(0);
/// Key slot holding the active SEC2 D->H directional key.
pub const D2H_KEY_SLOT: KeySlot = KeySlot(1);

/// Wire header size for SEC2 `0x0055` / `0x0056` fragments: `[0x00, cmd_lo, sub_op, frag_seq]`.
pub const SEC2_FRAG_HDR_LEN: usize = 4;
/// Maximum SEC2 handshake body size (HELLO H->D is 82 B; BEGIN/HELLO D->H is 81 B).
pub const SEC2_MAX_BODY_LEN: usize = 96;
/// Wrapped master key length in `CLAIM_NONCE` (`K_new[16] || tag[12]`).
pub const SEC2_WRAPPED_KEY_LEN: usize = CRYPTO_KEY_LEN + CRYPTO_TAG_LEN;

/// Errors returned by v1 and SEC2 handshake drivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandshakeError<E> {
    InvalidState,
    BufferTooSmall,
    MalformedFrame,
    Decode(DecodeError),
    Rejected(u8),
    ProofMismatch,
    CommitmentMismatch,
    UnwrapFailed,
    ReplayCounter,
    IntegrityFailure,
    Backend(E),
}

// =============================================================================
// Legacy v1 (`0x0050`) host-side client
// =============================================================================

/// Established v1 session material to install into [`H2D_KEY_SLOT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V1SessionState {
    pub session_key: [u8; CRYPTO_KEY_LEN],
    pub session_id: [u8; 8],
    pub tx_counter: u64,
    pub last_rx_counter: u64,
}

impl V1SessionState {
    /// Seals a v1 encrypted command `[cmd:2][session_id:8][counter:8][ct([len:1][payload])][tag:12]`.
    pub fn seal_command<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        opcode: u16,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<B::Error>> {
        if payload.len() > u8::MAX as usize {
            return Err(HandshakeError::MalformedFrame);
        }
        let total = 2 + 16 + 1 + payload.len() + CRYPTO_TAG_LEN;
        if out.len() < total {
            return Err(HandshakeError::BufferTooSmall);
        }
        let next_ctr = self
            .tx_counter
            .checked_add(1)
            .ok_or(HandshakeError::ReplayCounter)?;
        out[0..2].copy_from_slice(&opcode.to_be_bytes());
        out[2..10].copy_from_slice(&self.session_id);
        out[10..18].copy_from_slice(&next_ctr.to_be_bytes());
        out[18] = payload.len() as u8;
        out[19..19 + payload.len()].copy_from_slice(payload);

        let nonce: [u8; CRYPTO_NONCE_LEN] =
            crate::take_array(out, 5).ok_or(HandshakeError::BufferTooSmall)?;
        let aad = opcode.to_be_bytes();
        let pt_end = 19 + payload.len();
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        backend
            .seal_in_place(H2D_KEY_SLOT, &nonce, &aad, &mut out[18..pt_end], &mut tag)
            .map_err(HandshakeError::Backend)?;
        out[pt_end..pt_end + CRYPTO_TAG_LEN].copy_from_slice(&tag);
        self.tx_counter = next_ctr;
        Ok(total)
    }

    /// Opens a v1 encrypted response `[cmd:2][session_id:8][counter:8][ct([len:1][payload])][tag:12]`.
    pub fn open_response<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        frame: &[u8],
        out_payload: &mut [u8],
    ) -> Result<(u16, usize), HandshakeError<B::Error>> {
        let min_len = 2 + 16 + 1 + CRYPTO_TAG_LEN;
        if frame.len() < min_len {
            return Err(HandshakeError::MalformedFrame);
        }
        let nonce_full = &frame[2..18];
        if !ct_eq(&nonce_full[0..8], &self.session_id) {
            return Err(HandshakeError::IntegrityFailure);
        }
        let counter = u64::from_be_bytes(
            crate::take_array(nonce_full, 8).ok_or(HandshakeError::MalformedFrame)?,
        );
        if counter == 0 || counter <= self.last_rx_counter {
            return Err(HandshakeError::ReplayCounter);
        }
        let ct_len = frame.len() - 18 - CRYPTO_TAG_LEN;
        if ct_len > out_payload.len() {
            return Err(HandshakeError::BufferTooSmall);
        }
        let buf = &mut out_payload[..ct_len];
        buf.copy_from_slice(&frame[18..18 + ct_len]);
        let nonce: [u8; CRYPTO_NONCE_LEN] =
            crate::take_array(nonce_full, 3).ok_or(HandshakeError::MalformedFrame)?;
        let tag: [u8; CRYPTO_TAG_LEN] = crate::take_array(frame, frame.len() - CRYPTO_TAG_LEN)
            .ok_or(HandshakeError::MalformedFrame)?;
        match backend.open_in_place(H2D_KEY_SLOT, &nonce, &frame[0..2], buf, &tag) {
            Ok(()) => {}
            Err(CryptoOpenError::AuthenticationFailed) => {
                return Err(HandshakeError::IntegrityFailure);
            }
            Err(CryptoOpenError::Backend(e)) => return Err(HandshakeError::Backend(e)),
        }
        let payload_len = usize::from(buf[0]);
        if 1 + payload_len > ct_len {
            return Err(HandshakeError::MalformedFrame);
        }
        out_payload.copy_within(1..1 + payload_len, 0);
        self.last_rx_counter = counter;
        Ok((u16::from_be_bytes([frame[0], frame[1]]), payload_len))
    }
}

/// Host-side v1 (`0x0050`) two-step challenge/response client.
pub struct V1AuthClient {
    key: [u8; CRYPTO_KEY_LEN],
    pending: Option<V1Pending>,
}

#[derive(Clone, Copy)]
struct V1Pending {
    server_nonce: [u8; 16],
    client_nonce: [u8; 16],
    device_id: [u8; 4],
}

impl V1AuthClient {
    pub const fn new(key: [u8; CRYPTO_KEY_LEN]) -> Self {
        Self { key, pending: None }
    }

    /// Step 1: encodes the 2-byte `CMD_AUTHENTICATE` challenge request (`[0x00, 0x50]`).
    pub fn encode_challenge_request(out: &mut [u8]) -> Result<usize, HandshakeError<()>> {
        if out.len() < 2 {
            return Err(HandshakeError::BufferTooSmall);
        }
        out[0] = (wire::CMD_AUTHENTICATE >> 8) as u8;
        out[1] = (wire::CMD_AUTHENTICATE & 0xFF) as u8;
        Ok(2)
    }

    /// Processes the Step 1 challenge reply and encodes the 34-byte Step 2 request
    /// using the supplied [`BlockCipher128`] (e.g. hardware AES-128).
    pub fn handle_challenge_with_engine<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        engine: &dyn BlockCipher128,
        reply: &[u8],
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<B::Error>> {
        let mut client_nonce = [0u8; 16];
        backend
            .fill_random(&mut client_nonce)
            .map_err(HandshakeError::Backend)?;
        self.handle_challenge_with_nonce_and_engine(engine, client_nonce, reply, out)
    }

    /// Processes the Step 1 challenge reply and encodes the 34-byte Step 2 request.
    #[cfg(feature = "sw-aes")]
    pub fn handle_challenge<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        reply: &[u8],
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<B::Error>> {
        self.handle_challenge_with_engine(backend, &SoftwareAes128, reply, out)
    }

    /// Deterministic variant of [`Self::handle_challenge_with_engine`] using the supplied
    /// [`BlockCipher128`].
    pub fn handle_challenge_with_nonce_and_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        client_nonce: [u8; 16],
        reply: &[u8],
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        if out.len() < 34 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let decoded = ResponseDecoder::decode(
            CommandOpcode(wire::CMD_AUTHENTICATE as u16),
            SessionPhase::AuthChallenge,
            reply,
        )
        .map_err(HandshakeError::Decode)?;
        let (server_nonce, device_id) = match decoded {
            Response::AuthChallenge { nonce, device_id } => (*nonce, *device_id),
            Response::AuthStatus(code) => return Err(HandshakeError::Rejected(code)),
            _ => return Err(HandshakeError::MalformedFrame),
        };
        let mac = v1::challenge_response_with_engine(
            engine,
            &self.key,
            &server_nonce,
            &client_nonce,
            &device_id,
        );
        self.pending = Some(V1Pending {
            server_nonce,
            client_nonce,
            device_id,
        });
        out[0] = (wire::CMD_AUTHENTICATE >> 8) as u8;
        out[1] = (wire::CMD_AUTHENTICATE & 0xFF) as u8;
        out[2..18].copy_from_slice(&client_nonce);
        out[18..34].copy_from_slice(&mac);
        Ok(34)
    }

    /// Deterministic variant of [`Self::handle_challenge`] for vector and replay tests.
    #[cfg(feature = "sw-aes")]
    pub fn handle_challenge_with_nonce<E>(
        &mut self,
        client_nonce: [u8; 16],
        reply: &[u8],
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        self.handle_challenge_with_nonce_and_engine(&SoftwareAes128, client_nonce, reply, out)
    }

    /// Processes the Step 2 reply using the supplied [`BlockCipher128`], verifies mutual-auth
    /// proof when present, and returns the derived [`V1SessionState`].
    pub fn verify_proof_with_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        reply: &[u8],
    ) -> Result<V1SessionState, HandshakeError<E>> {
        let pending = self.pending.take().ok_or(HandshakeError::InvalidState)?;
        let decoded = ResponseDecoder::decode(
            CommandOpcode(wire::CMD_AUTHENTICATE as u16),
            SessionPhase::AuthProof,
            reply,
        )
        .map_err(HandshakeError::Decode)?;

        let session_key = v1::derive_session_key_with_engine(
            engine,
            &self.key,
            &pending.client_nonce,
            &pending.server_nonce,
            &pending.device_id,
        );
        let session_id = v1::derive_session_id_with_engine(
            engine,
            &session_key,
            &pending.client_nonce,
            &pending.server_nonce,
        );

        match decoded {
            Response::AuthProof { server_proof } => {
                let expected = v1::server_proof_with_engine(
                    engine,
                    &session_key,
                    &pending.server_nonce,
                    &pending.client_nonce,
                    &pending.device_id,
                );
                if !ct_eq(server_proof, &expected) {
                    return Err(HandshakeError::ProofMismatch);
                }
            }
            Response::AuthStatus(code) if u32::from(code) == wire::AUTH_STATUS_SUCCESS => {}
            Response::AuthStatus(code) => return Err(HandshakeError::Rejected(code)),
            _ => return Err(HandshakeError::MalformedFrame),
        }

        Ok(V1SessionState {
            session_key,
            session_id,
            tx_counter: 0,
            last_rx_counter: 0,
        })
    }

    /// Processes the Step 2 reply, verifies mutual-auth proof when present, and returns
    /// the derived [`V1SessionState`] (caller installs `session_key` into [`H2D_KEY_SLOT`]).
    #[cfg(feature = "sw-aes")]
    pub fn verify_proof<E>(&mut self, reply: &[u8]) -> Result<V1SessionState, HandshakeError<E>> {
        self.verify_proof_with_engine(&SoftwareAes128, reply)
    }
}

// =============================================================================
// SEC2 (`0x0055` / `0x0056`) fragmentation & reassembly
// =============================================================================

/// Splits a SEC2 handshake `body` into wire fragments (`<= frag_max` bytes each)
/// invoking `emit(fragment)` for each fragment in order.
pub fn encode_sec2_fragments<E>(
    cmd_lo: u8,
    sub_op: u8,
    body: &[u8],
    frag_max: usize,
    mut emit: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<usize, HandshakeError<E>> {
    // Reject oversized bodies and too-small ceilings before invoking `emit` (A3).
    // High transport ceilings (e.g. BLE MTU 244) are clamped locally to what the
    // paired `Sec2Reassembler` buffer can represent.
    if body.len() > SEC2_MAX_BODY_LEN || frag_max <= SEC2_FRAG_HDR_LEN {
        return Err(HandshakeError::MalformedFrame);
    }
    let effective_max = frag_max.min(SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN);
    let chunk_cap = effective_max - SEC2_FRAG_HDR_LEN;
    let mut frame = [0u8; SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN];
    if body.is_empty() {
        frame[0] = 0x00;
        frame[1] = cmd_lo;
        frame[2] = sub_op;
        frame[3] = wire::OD_SEC2_FRAG_LAST as u8;
        emit(&frame[..SEC2_FRAG_HDR_LEN]).map_err(HandshakeError::Backend)?;
        return Ok(1);
    }
    let total_frags = body.len().div_ceil(chunk_cap);
    if total_frags > 0x7F {
        return Err(HandshakeError::MalformedFrame);
    }
    for (idx, chunk) in body.chunks(chunk_cap).enumerate() {
        let is_last = idx + 1 == total_frags;
        frame[0] = 0x00;
        frame[1] = cmd_lo;
        frame[2] = sub_op;
        frame[3] = (idx as u8)
            | if is_last {
                wire::OD_SEC2_FRAG_LAST as u8
            } else {
                0
            };
        frame[SEC2_FRAG_HDR_LEN..SEC2_FRAG_HDR_LEN + chunk.len()].copy_from_slice(chunk);
        emit(&frame[..SEC2_FRAG_HDR_LEN + chunk.len()]).map_err(HandshakeError::Backend)?;
    }
    Ok(total_frags)
}

/// Reassembled SEC2 handshake message (`cmd_lo`, `sub_op`, and contiguous `body`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sec2Message<'a> {
    pub cmd_lo: u8,
    pub sub_op: u8,
    pub body: &'a [u8],
}

/// Reassembles incoming SEC2 `0x0055` / `0x0056` fragments into a contiguous body.
pub struct Sec2Reassembler {
    cmd_lo: u8,
    sub_op: u8,
    next_seq: u8,
    len: usize,
    buf: [u8; SEC2_MAX_BODY_LEN],
}

impl Default for Sec2Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sec2Reassembler {
    pub const fn new() -> Self {
        Self {
            cmd_lo: 0,
            sub_op: 0,
            next_seq: 0,
            len: 0,
            buf: [0u8; SEC2_MAX_BODY_LEN],
        }
    }

    pub fn reset(&mut self) {
        self.cmd_lo = 0;
        self.sub_op = 0;
        self.next_seq = 0;
        self.len = 0;
    }

    /// Feeds one wire fragment. Returns `Ok(Some(Sec2Message))` when the
    /// `OD_SEC2_FRAG_LAST` fragment completes the message.
    pub fn push(&mut self, frame: &[u8]) -> Result<Option<Sec2Message<'_>>, HandshakeError<()>> {
        if frame.len() < SEC2_FRAG_HDR_LEN || frame[0] != 0x00 {
            self.reset();
            return Err(HandshakeError::MalformedFrame);
        }
        let cmd_lo = frame[1];
        let sub_op = frame[2];
        let seq_byte = frame[3];
        let is_last = (seq_byte & (wire::OD_SEC2_FRAG_LAST as u8)) != 0;
        let seq = seq_byte & !(wire::OD_SEC2_FRAG_LAST as u8);
        let chunk = &frame[SEC2_FRAG_HDR_LEN..];

        if seq == 0 {
            self.cmd_lo = cmd_lo;
            self.sub_op = sub_op;
            self.next_seq = 0;
            self.len = 0;
        } else if cmd_lo != self.cmd_lo || sub_op != self.sub_op || seq != self.next_seq {
            self.reset();
            return Err(HandshakeError::MalformedFrame);
        }
        if self.len + chunk.len() > SEC2_MAX_BODY_LEN {
            self.reset();
            return Err(HandshakeError::BufferTooSmall);
        }
        self.buf[self.len..self.len + chunk.len()].copy_from_slice(chunk);
        self.len += chunk.len();
        self.next_seq = self.next_seq.saturating_add(1);
        if is_last {
            let body_len = self.len;
            let c = self.cmd_lo;
            let s = self.sub_op;
            self.next_seq = 0;
            self.len = 0;
            Ok(Some(Sec2Message {
                cmd_lo: c,
                sub_op: s,
                body: &self.buf[..body_len],
            }))
        } else {
            Ok(None)
        }
    }
}

// =============================================================================
// FW 3.x SEC2 `0x0055` Claiming (Client & Device)
// =============================================================================

/// Result of a completed SEC2 claim (`0x0055`) handshake.
#[derive(Debug)]
pub struct Sec2ClaimOutcome {
    pub k_new: [u8; CRYPTO_KEY_LEN],
    pub session_keys: SessionKeys,
    pub verification_code: u32,
    pub session_timeout_s: u16,
}

/// Device-side SEC2 `0x0055` (`CMD_SEC_CLAIM`) state machine.
pub struct Sec2ClaimDevice {
    uid: [u8; UID_LEN],
    dflags: u8,
    session_timeout_s: u16,
    claim_mode: bool,
    state: ClaimDevState,
}

enum ClaimDevState {
    Idle,
    AwaitNonce {
        qc: [u8; POINT_LEN],
        qd: [u8; POINT_LEN],
        nd: [u8; 16],
        z: [u8; 32],
        k_new: [u8; CRYPTO_KEY_LEN],
    },
    AwaitConfirm {
        k_new: [u8; CRYPTO_KEY_LEN],
        tag_c: [u8; 16],
        tag_d: [u8; 16],
        session_keys: SessionKeys,
        code: u32,
    },
}

impl Drop for Sec2ClaimDevice {
    fn drop(&mut self) {
        self.abort();
    }
}

impl Sec2ClaimDevice {
    pub const fn new(uid: [u8; UID_LEN], dflags: u8, session_timeout_s: u16) -> Self {
        Self {
            uid,
            dflags,
            session_timeout_s,
            claim_mode: false,
            state: ClaimDevState::Idle,
        }
    }

    /// Returns the 8-byte device UID bound to this claim state machine.
    pub const fn uid(&self) -> [u8; UID_LEN] {
        self.uid
    }

    /// Returns the device capability flags byte (`dflags`).
    pub const fn dflags(&self) -> u8 {
        self.dflags
    }

    /// Returns `true` when a `0x0055` claim handshake is currently in progress.
    pub const fn has_pending(&self) -> bool {
        !matches!(self.state, ClaimDevState::Idle)
    }

    pub fn set_claim_mode(&mut self, active: bool) {
        self.claim_mode = active;
        if !active {
            self.abort();
        }
    }

    /// Handles `CLAIM_BEGIN` (`sub_op = 0x01`) using the supplied [`BlockCipher128`].
    #[allow(clippy::too_many_arguments)]
    pub fn handle_begin_with_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        body: &[u8],
        qd: [u8; POINT_LEN],
        nd: [u8; 16],
        k_new: [u8; CRYPTO_KEY_LEN],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        if !self.claim_mode {
            return Err(HandshakeError::Rejected(
                wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8,
            ));
        }
        if body.len() != 2 + POINT_LEN || body[0] != sec2::SEC2_VERSION {
            return Err(HandshakeError::MalformedFrame);
        }
        if out.len() < 1 + POINT_LEN + 16 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let qc: [u8; POINT_LEN] =
            crate::take_array(body, 2).ok_or(HandshakeError::MalformedFrame)?;
        let z = ecdh_z(&qc).map_err(HandshakeError::Backend)?;
        let cd = sec2::commitment_with_engine(engine, &nd, &self.uid, &qd, &qc);
        self.state = ClaimDevState::AwaitNonce {
            qc,
            qd,
            nd,
            z,
            k_new,
        };
        out[0] = self.dflags;
        out[1..1 + POINT_LEN].copy_from_slice(&qd);
        out[1 + POINT_LEN..1 + POINT_LEN + 16].copy_from_slice(&cd);
        Ok(1 + POINT_LEN + 16)
    }

    /// Handles `CLAIM_BEGIN` (`sub_op = 0x01`) body `[version:1][frag_max:1][Qc:64]`.
    /// Writes 81-byte D->H body `[dflags:1][Qd:64][Cd:16]` into `out`.
    #[cfg(feature = "sw-aes")]
    pub fn handle_begin<E>(
        &mut self,
        body: &[u8],
        qd: [u8; POINT_LEN],
        nd: [u8; 16],
        k_new: [u8; CRYPTO_KEY_LEN],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        self.handle_begin_with_engine(&SoftwareAes128, body, qd, nd, k_new, ecdh_z, out)
    }

    /// Handles `CLAIM_NONCE` (`sub_op = 0x02`) using the supplied [`BlockCipher128`].
    pub fn handle_nonce_with_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        body: &[u8],
        out: &mut [u8],
    ) -> Result<(usize, u32), HandshakeError<E>> {
        if body.len() != 16 {
            self.state = ClaimDevState::Idle;
            return Err(HandshakeError::MalformedFrame);
        }
        if out.len() < 16 + SEC2_WRAPPED_KEY_LEN {
            return Err(HandshakeError::BufferTooSmall);
        }
        let ClaimDevState::AwaitNonce {
            qc,
            qd,
            nd,
            z,
            k_new,
        } = core::mem::replace(&mut self.state, ClaimDevState::Idle)
        else {
            return Err(HandshakeError::InvalidState);
        };
        let nc: [u8; 16] = crate::take_array(body, 0).ok_or(HandshakeError::MalformedFrame)?;
        let tc = sec2::claim_transcript(self.dflags, &self.uid, &qc, &qd, &nc, &nd);
        let prk = sec2::extract_with_engine(engine, None, &z);
        let k_wrap = sec2::kdf_with_engine(engine, &prk, "OD2/wrap", &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let wrapped = sec2::wrap_claim_key_with_engine(engine, &k_wrap, &self.uid, &k_new);
        let code = sec2::code_from_raw(&sec2::code_raw_with_engine(
            engine, &nc, &self.uid, &qc, &qd, &nd,
        ));
        let kh = sec2::key_hierarchy_with_engine(engine, &k_new, &self.uid);
        let tag_c = sec2::kdf_with_engine(engine, &kh.k_conf, "OD2/claim-c", &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let tag_d = sec2::kdf_with_engine(engine, &kh.k_conf, "OD2/claim-d", &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let keys = sec2::session_keys_with_engine(engine, &prk, &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;

        out[..16].copy_from_slice(&nd);
        out[16..16 + SEC2_WRAPPED_KEY_LEN].copy_from_slice(&wrapped);
        self.state = ClaimDevState::AwaitConfirm {
            k_new,
            tag_c,
            tag_d,
            session_keys: keys,
            code,
        };
        Ok((16 + SEC2_WRAPPED_KEY_LEN, code))
    }

    /// Handles `CLAIM_NONCE` (`sub_op = 0x02`) body `[Nc:16]`.
    /// Writes 44-byte D->H body `[Nd:16][W:28]` into `out` and returns the 6-digit display code.
    #[cfg(feature = "sw-aes")]
    pub fn handle_nonce<E>(
        &mut self,
        body: &[u8],
        out: &mut [u8],
    ) -> Result<(usize, u32), HandshakeError<E>> {
        self.handle_nonce_with_engine(&SoftwareAes128, body, out)
    }

    /// Handles `CLAIM_CONFIRM` (`sub_op = 0x03`) body `[tag_c:16]`.
    /// Writes 18-byte D->H body `[tag_d:16][session_timeout_s:2 LE]` into `out`.
    pub fn handle_confirm<E>(
        &mut self,
        body: &[u8],
        out: &mut [u8],
    ) -> Result<(usize, Sec2ClaimOutcome), HandshakeError<E>> {
        if body.len() != 16 {
            self.state = ClaimDevState::Idle;
            return Err(HandshakeError::MalformedFrame);
        }
        if out.len() < 18 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let ClaimDevState::AwaitConfirm {
            k_new,
            tag_c,
            tag_d,
            session_keys,
            code,
        } = core::mem::replace(&mut self.state, ClaimDevState::Idle)
        else {
            return Err(HandshakeError::InvalidState);
        };
        if !ct_eq(body, &tag_c) {
            return Err(HandshakeError::ProofMismatch);
        }
        self.claim_mode = false;
        out[..16].copy_from_slice(&tag_d);
        out[16..18].copy_from_slice(&self.session_timeout_s.to_le_bytes());
        Ok((
            18,
            Sec2ClaimOutcome {
                k_new,
                session_keys,
                verification_code: code,
                session_timeout_s: self.session_timeout_s,
            },
        ))
    }

    pub fn abort(&mut self) {
        match &mut self.state {
            ClaimDevState::Idle => {}
            ClaimDevState::AwaitNonce { nd, z, k_new, .. } => {
                zeroize::Zeroize::zeroize(nd);
                zeroize::Zeroize::zeroize(z);
                zeroize::Zeroize::zeroize(k_new);
            }
            ClaimDevState::AwaitConfirm {
                k_new,
                tag_c,
                tag_d,
                session_keys,
                ..
            } => {
                zeroize::Zeroize::zeroize(k_new);
                zeroize::Zeroize::zeroize(tag_c);
                zeroize::Zeroize::zeroize(tag_d);
                zeroize::Zeroize::zeroize(&mut session_keys.k_h2d);
                zeroize::Zeroize::zeroize(&mut session_keys.k_d2h);
                zeroize::Zeroize::zeroize(&mut session_keys.sid);
            }
        }
        self.state = ClaimDevState::Idle;
    }
}

/// Host-side SEC2 `0x0055` (`CMD_SEC_CLAIM`) client.
pub struct Sec2ClaimClient {
    uid: [u8; UID_LEN],
    qc: [u8; POINT_LEN],
    nc: [u8; 16],
    dflags: u8,
    qd: [u8; POINT_LEN],
    cd: [u8; 16],
    z: [u8; 32],
    k_new: [u8; CRYPTO_KEY_LEN],
    pending_confirm: Option<(SessionKeys, [u8; 16])>,
    code: u32,
}

impl Sec2ClaimClient {
    pub const fn new(uid: [u8; UID_LEN], qc: [u8; POINT_LEN], nc: [u8; 16]) -> Self {
        Self {
            uid,
            qc,
            nc,
            dflags: 0,
            qd: [0u8; POINT_LEN],
            cd: [0u8; 16],
            z: [0u8; 32],
            k_new: [0u8; CRYPTO_KEY_LEN],
            pending_confirm: None,
            code: 0,
        }
    }

    /// Encodes `CLAIM_BEGIN` H->D body (66 B): `[version:1][frag_max:1][Qc:64]`.
    pub fn encode_begin_body(
        &self,
        frag_max: u8,
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<()>> {
        if out.len() < 2 + POINT_LEN {
            return Err(HandshakeError::BufferTooSmall);
        }
        out[0] = sec2::SEC2_VERSION;
        out[1] = frag_max;
        out[2..2 + POINT_LEN].copy_from_slice(&self.qc);
        Ok(2 + POINT_LEN)
    }

    /// Processes `CLAIM_BEGIN` D->H body (81 B) and encodes `CLAIM_NONCE` H->D body (16 B).
    pub fn handle_begin_reply<E>(
        &mut self,
        reply_body: &[u8],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out_nonce_body: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        if reply_body.len() != 1 + POINT_LEN + 16 {
            return Err(HandshakeError::MalformedFrame);
        }
        if out_nonce_body.len() < 16 {
            return Err(HandshakeError::BufferTooSmall);
        }
        self.dflags = reply_body[0];
        self.qd.copy_from_slice(&reply_body[1..1 + POINT_LEN]);
        self.cd
            .copy_from_slice(&reply_body[1 + POINT_LEN..1 + POINT_LEN + 16]);
        self.z = ecdh_z(&self.qd).map_err(HandshakeError::Backend)?;
        out_nonce_body[..16].copy_from_slice(&self.nc);
        Ok(16)
    }

    /// Processes `CLAIM_NONCE` D->H body (44 B) using the supplied [`BlockCipher128`].
    pub fn handle_nonce_reply_with_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        reply_body: &[u8],
        out_confirm_body: &mut [u8],
    ) -> Result<(usize, u32), HandshakeError<E>> {
        if reply_body.len() != 16 + SEC2_WRAPPED_KEY_LEN {
            return Err(HandshakeError::MalformedFrame);
        }
        if out_confirm_body.len() < 16 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let nd: [u8; 16] =
            crate::take_array(reply_body, 0).ok_or(HandshakeError::MalformedFrame)?;
        let expected_cd = sec2::commitment_with_engine(engine, &nd, &self.uid, &self.qd, &self.qc);
        if !ct_eq(&self.cd, &expected_cd) {
            return Err(HandshakeError::CommitmentMismatch);
        }
        let tc = sec2::claim_transcript(self.dflags, &self.uid, &self.qc, &self.qd, &self.nc, &nd);
        let prk = sec2::extract_with_engine(engine, None, &self.z);
        let k_wrap = sec2::kdf_with_engine(engine, &prk, "OD2/wrap", &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let wrapped: [u8; SEC2_WRAPPED_KEY_LEN] =
            crate::take_array(reply_body, 16).ok_or(HandshakeError::MalformedFrame)?;
        self.k_new = sec2::unwrap_claim_key_with_engine(engine, &k_wrap, &self.uid, &wrapped)
            .ok_or(HandshakeError::UnwrapFailed)?;
        self.code = sec2::code_from_raw(&sec2::code_raw_with_engine(
            engine, &self.nc, &self.uid, &self.qc, &self.qd, &nd,
        ));
        let kh = sec2::key_hierarchy_with_engine(engine, &self.k_new, &self.uid);
        let tag_c = sec2::kdf_with_engine(engine, &kh.k_conf, "OD2/claim-c", &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let tag_d = sec2::kdf_with_engine(engine, &kh.k_conf, "OD2/claim-d", &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let keys = sec2::session_keys_with_engine(engine, &prk, &tc)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        out_confirm_body[..16].copy_from_slice(&tag_c);
        self.pending_confirm = Some((keys, tag_d));
        Ok((16, self.code))
    }

    /// Processes `CLAIM_NONCE` D->H body (44 B), verifies `Cd`, unwraps `K_new`,
    /// encodes `CLAIM_CONFIRM` H->D body (16 B = `tag_c`), and returns `(len, code)`.
    #[cfg(feature = "sw-aes")]
    pub fn handle_nonce_reply<E>(
        &mut self,
        reply_body: &[u8],
        out_confirm_body: &mut [u8],
    ) -> Result<(usize, u32), HandshakeError<E>> {
        self.handle_nonce_reply_with_engine(&SoftwareAes128, reply_body, out_confirm_body)
    }

    /// Processes `CLAIM_CONFIRM` D->H body (18 B) and verifies `tag_d`.
    pub fn handle_confirm_reply<E>(
        &mut self,
        reply_body: &[u8],
    ) -> Result<Sec2ClaimOutcome, HandshakeError<E>> {
        if reply_body.len() != 18 {
            return Err(HandshakeError::MalformedFrame);
        }
        let (keys, tag_d) = self
            .pending_confirm
            .take()
            .ok_or(HandshakeError::InvalidState)?;
        if !ct_eq(&reply_body[..16], &tag_d) {
            return Err(HandshakeError::ProofMismatch);
        }
        let session_timeout_s = u16::from_le_bytes([reply_body[16], reply_body[17]]);
        Ok(Sec2ClaimOutcome {
            k_new: self.k_new,
            session_keys: keys,
            verification_code: self.code,
            session_timeout_s,
        })
    }
}

// =============================================================================
// FW 3.x SEC2 `0x0056` Session Auth (Client & Device)
// =============================================================================

/// Result of a completed SEC2 auth (`0x0056`) handshake.
#[derive(Debug)]
pub struct Sec2AuthOutcome {
    pub session_keys: SessionKeys,
    pub session_timeout_s: u16,
}

/// Device-side SEC2 `0x0056` (`CMD_SEC_AUTH`) state machine.
pub struct Sec2AuthDevice {
    uid: [u8; UID_LEN],
    dflags: u8,
    k_ext: [u8; CRYPTO_KEY_LEN],
    session_timeout_s: u16,
    pending: Option<(SessionKeys, [u8; 16], [u8; 16])>,
}

impl Drop for Sec2AuthDevice {
    fn drop(&mut self) {
        self.abort();
        zeroize::Zeroize::zeroize(&mut self.k_ext);
    }
}

impl Sec2AuthDevice {
    pub fn new_with_engine(
        engine: &dyn BlockCipher128,
        uid: [u8; UID_LEN],
        dflags: u8,
        k_dev: &[u8; CRYPTO_KEY_LEN],
        session_timeout_s: u16,
    ) -> Self {
        let kh = sec2::key_hierarchy_with_engine(engine, k_dev, &uid);
        Self {
            uid,
            dflags,
            k_ext: kh.k_ext,
            session_timeout_s,
            pending: None,
        }
    }

    #[cfg(feature = "sw-aes")]
    pub fn new(
        uid: [u8; UID_LEN],
        dflags: u8,
        k_dev: &[u8; CRYPTO_KEY_LEN],
        session_timeout_s: u16,
    ) -> Self {
        Self::new_with_engine(&SoftwareAes128, uid, dflags, k_dev, session_timeout_s)
    }

    /// Returns `true` when an `AUTH_HELLO` handshake is in progress awaiting `AUTH_FINISH`.
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Constructs a `Sec2AuthDevice` with a symbolic `k_ext` directly for bounded
    /// Kani proofs without unwinding CMAC key-hierarchy derivation.
    #[cfg(kani)]
    pub const fn kani_new_with_k_ext(
        uid: [u8; UID_LEN],
        dflags: u8,
        k_ext: [u8; CRYPTO_KEY_LEN],
        session_timeout_s: u16,
    ) -> Self {
        Self {
            uid,
            dflags,
            k_ext,
            session_timeout_s,
            pending: None,
        }
    }

    /// Installs symbolic pending auth state directly for bounded Kani proofs of
    /// disconnect/abort/finish transitions without unwinding CMAC internals.
    #[cfg(kani)]
    pub fn kani_seed_pending(&mut self, keys: SessionKeys, tag_c: [u8; 16], tag_d: [u8; 16]) {
        self.pending = Some((keys, tag_c, tag_d));
    }

    /// Zeroizes and discards any pending `AUTH_HELLO` handshake state while retaining
    /// the persistent `k_ext` credential so a subsequent reconnect can initiate a fresh
    /// `AUTH_HELLO`.
    pub fn abort(&mut self) {
        if let Some((ref mut keys, ref mut tag_c, ref mut tag_d)) = self.pending {
            zeroize::Zeroize::zeroize(&mut keys.k_h2d);
            zeroize::Zeroize::zeroize(&mut keys.k_d2h);
            zeroize::Zeroize::zeroize(&mut keys.sid);
            zeroize::Zeroize::zeroize(tag_c);
            zeroize::Zeroize::zeroize(tag_d);
        }
        self.pending = None;
    }

    /// Handles `AUTH_HELLO` (`sub_op = 0x01`) using the supplied [`BlockCipher128`].
    #[allow(clippy::too_many_arguments)]
    pub fn handle_hello_with_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        body: &[u8],
        qd: [u8; POINT_LEN],
        nd: [u8; 16],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        self.abort();
        if body.len() != 2 + POINT_LEN + 16 || body[0] != sec2::SEC2_VERSION {
            return Err(HandshakeError::MalformedFrame);
        }
        if out.len() < 1 + POINT_LEN + 16 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let qc: [u8; POINT_LEN] =
            crate::take_array(body, 2).ok_or(HandshakeError::MalformedFrame)?;
        let nc: [u8; 16] =
            crate::take_array(body, 2 + POINT_LEN).ok_or(HandshakeError::MalformedFrame)?;
        let mut z = ecdh_z(&qc).map_err(HandshakeError::Backend)?;
        let ta = sec2::auth_transcript(self.dflags, &self.uid, &qc, &qd, &nc, &nd);
        let mut prk = sec2::extract_with_engine(engine, Some(&self.k_ext), &z);
        zeroize::Zeroize::zeroize(&mut z);
        let tag_c = sec2::kdf_with_engine(engine, &prk, "OD2/auth-c", &ta);
        let tag_d = sec2::kdf_with_engine(engine, &prk, "OD2/auth-d", &ta);
        let keys = sec2::session_keys_with_engine(engine, &prk, &ta);
        zeroize::Zeroize::zeroize(&mut prk);
        let tag_c = tag_c.map_err(|_| HandshakeError::MalformedFrame)?;
        let tag_d = tag_d.map_err(|_| HandshakeError::MalformedFrame)?;
        let keys = keys.map_err(|_| HandshakeError::MalformedFrame)?;
        self.pending = Some((keys, tag_c, tag_d));

        out[0] = self.dflags;
        out[1..1 + POINT_LEN].copy_from_slice(&qd);
        out[1 + POINT_LEN..1 + POINT_LEN + 16].copy_from_slice(&nd);
        Ok(1 + POINT_LEN + 16)
    }

    /// Handles `AUTH_HELLO` (`sub_op = 0x01`) body (82 B): `[version:1][frag_max:1][Qc:64][Nc:16]`.
    /// Writes 81-byte D->H body `[dflags:1][Qd:64][Nd:16]` into `out`.
    #[cfg(feature = "sw-aes")]
    pub fn handle_hello<E>(
        &mut self,
        body: &[u8],
        qd: [u8; POINT_LEN],
        nd: [u8; 16],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        self.handle_hello_with_engine(&SoftwareAes128, body, qd, nd, ecdh_z, out)
    }

    /// Handles `AUTH_FINISH` (`sub_op = 0x02`) body (16 B = `tag_c`).
    /// Writes 18-byte D->H body `[tag_d:16][session_timeout_s:2 LE]` into `out`.
    pub fn handle_finish<E>(
        &mut self,
        body: &[u8],
        out: &mut [u8],
    ) -> Result<(usize, Sec2AuthOutcome), HandshakeError<E>> {
        if body.len() != 16 {
            self.abort();
            return Err(HandshakeError::MalformedFrame);
        }
        if out.len() < 18 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let (keys, mut tag_c, mut tag_d) =
            self.pending.take().ok_or(HandshakeError::InvalidState)?;
        let ok = ct_eq(body, &tag_c);
        zeroize::Zeroize::zeroize(&mut tag_c);
        if !ok {
            zeroize::Zeroize::zeroize(&mut tag_d);
            return Err(HandshakeError::ProofMismatch);
        }
        out[..16].copy_from_slice(&tag_d);
        zeroize::Zeroize::zeroize(&mut tag_d);
        out[16..18].copy_from_slice(&self.session_timeout_s.to_le_bytes());
        Ok((
            18,
            Sec2AuthOutcome {
                session_keys: keys,
                session_timeout_s: self.session_timeout_s,
            },
        ))
    }
}

/// Host-side SEC2 `0x0056` (`CMD_SEC_AUTH`) client.
pub struct Sec2AuthClient {
    uid: [u8; UID_LEN],
    k_ext: [u8; CRYPTO_KEY_LEN],
    qc: [u8; POINT_LEN],
    nc: [u8; 16],
    pending: Option<(SessionKeys, [u8; 16])>,
}

impl Drop for Sec2AuthClient {
    fn drop(&mut self) {
        self.abort();
        zeroize::Zeroize::zeroize(&mut self.k_ext);
        zeroize::Zeroize::zeroize(&mut self.nc);
    }
}

impl Sec2AuthClient {
    /// Zeroizes and discards any pending `AUTH_HELLO` reply state.
    pub fn abort(&mut self) {
        if let Some((ref mut keys, ref mut tag_d)) = self.pending {
            zeroize::Zeroize::zeroize(&mut keys.k_h2d);
            zeroize::Zeroize::zeroize(&mut keys.k_d2h);
            zeroize::Zeroize::zeroize(&mut keys.sid);
            zeroize::Zeroize::zeroize(tag_d);
        }
        self.pending = None;
    }
    pub fn new_with_engine(
        engine: &dyn BlockCipher128,
        uid: [u8; UID_LEN],
        k_dev: &[u8; CRYPTO_KEY_LEN],
        qc: [u8; POINT_LEN],
        nc: [u8; 16],
    ) -> Self {
        let kh = sec2::key_hierarchy_with_engine(engine, k_dev, &uid);
        Self {
            uid,
            k_ext: kh.k_ext,
            qc,
            nc,
            pending: None,
        }
    }

    #[cfg(feature = "sw-aes")]
    pub fn new(
        uid: [u8; UID_LEN],
        k_dev: &[u8; CRYPTO_KEY_LEN],
        qc: [u8; POINT_LEN],
        nc: [u8; 16],
    ) -> Self {
        Self::new_with_engine(&SoftwareAes128, uid, k_dev, qc, nc)
    }

    /// Encodes `AUTH_HELLO` H->D body (82 B): `[version:1][frag_max:1][Qc:64][Nc:16]`.
    pub fn encode_hello_body(
        &self,
        frag_max: u8,
        out: &mut [u8],
    ) -> Result<usize, HandshakeError<()>> {
        if out.len() < 2 + POINT_LEN + 16 {
            return Err(HandshakeError::BufferTooSmall);
        }
        out[0] = sec2::SEC2_VERSION;
        out[1] = frag_max;
        out[2..2 + POINT_LEN].copy_from_slice(&self.qc);
        out[2 + POINT_LEN..2 + POINT_LEN + 16].copy_from_slice(&self.nc);
        Ok(2 + POINT_LEN + 16)
    }

    /// Processes `AUTH_HELLO` D->H body (81 B) using the supplied [`BlockCipher128`].
    pub fn handle_hello_reply_with_engine<E>(
        &mut self,
        engine: &dyn BlockCipher128,
        reply_body: &[u8],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out_finish_body: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        if reply_body.len() != 1 + POINT_LEN + 16 {
            return Err(HandshakeError::MalformedFrame);
        }
        if out_finish_body.len() < 16 {
            return Err(HandshakeError::BufferTooSmall);
        }
        let dflags = reply_body[0];
        let qd: [u8; POINT_LEN] =
            crate::take_array(reply_body, 1).ok_or(HandshakeError::MalformedFrame)?;
        let nd: [u8; 16] =
            crate::take_array(reply_body, 1 + POINT_LEN).ok_or(HandshakeError::MalformedFrame)?;
        let z = ecdh_z(&qd).map_err(HandshakeError::Backend)?;
        let ta = sec2::auth_transcript(dflags, &self.uid, &self.qc, &qd, &self.nc, &nd);
        let prk = sec2::extract_with_engine(engine, Some(&self.k_ext), &z);
        let tag_c = sec2::kdf_with_engine(engine, &prk, "OD2/auth-c", &ta)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let tag_d = sec2::kdf_with_engine(engine, &prk, "OD2/auth-d", &ta)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        let keys = sec2::session_keys_with_engine(engine, &prk, &ta)
            .map_err(|_| HandshakeError::MalformedFrame)?;
        out_finish_body[..16].copy_from_slice(&tag_c);
        self.pending = Some((keys, tag_d));
        Ok(16)
    }

    /// Processes `AUTH_HELLO` D->H body (81 B) and encodes `AUTH_FINISH` H->D body (16 B = `tag_c`).
    #[cfg(feature = "sw-aes")]
    pub fn handle_hello_reply<E>(
        &mut self,
        reply_body: &[u8],
        ecdh_z: impl FnOnce(&[u8; POINT_LEN]) -> Result<[u8; 32], E>,
        out_finish_body: &mut [u8],
    ) -> Result<usize, HandshakeError<E>> {
        self.handle_hello_reply_with_engine(&SoftwareAes128, reply_body, ecdh_z, out_finish_body)
    }

    /// Processes `AUTH_FINISH` D->H body (18 B) and verifies `tag_d`.
    pub fn handle_finish_reply<E>(
        &mut self,
        reply_body: &[u8],
    ) -> Result<Sec2AuthOutcome, HandshakeError<E>> {
        if reply_body.len() != 18 {
            return Err(HandshakeError::MalformedFrame);
        }
        let (keys, tag_d) = self.pending.take().ok_or(HandshakeError::InvalidState)?;
        if !ct_eq(&reply_body[..16], &tag_d) {
            return Err(HandshakeError::ProofMismatch);
        }
        let session_timeout_s = u16::from_le_bytes([reply_body[16], reply_body[17]]);
        Ok(Sec2AuthOutcome {
            session_keys: keys,
            session_timeout_s,
        })
    }
}

// =============================================================================
// FW 3.x SEC2 `0x0057` Key Lifecycle (`KEY_ROTATE`, `KEY_ROTATE_CONFIRM`, `KEY_UNCLAIM`)
// =============================================================================

/// Guard bytes required in `CMD_SEC_KEY` `KEY_UNCLAIM` (`0x03`) requests (`SECURITY_V2.md` §11).
pub const SEC2_KEY_UNCLAIM_GUARD: [u8; 2] = [0xA5, 0x5A];

/// Maximum plaintext reply length for `CMD_SEC_KEY`: `[0x00, 0x57, 0x01, K_new:16]`.
pub const SEC2_KEY_REPLY_MAX_LEN: usize = 3 + CRYPTO_KEY_LEN;

/// Plaintext request length for `KEY_ROTATE` (`[0x00, 0x57, 0x01]`).
pub const SEC2_KEY_ROTATE_REQ_LEN: usize = 3;

/// Plaintext request length for `KEY_ROTATE_CONFIRM` (`[0x00, 0x57, 0x02, tag:16]`).
pub const SEC2_KEY_CONFIRM_REQ_LEN: usize = 3 + 16;

/// Plaintext request length for `KEY_UNCLAIM` (`[0x00, 0x57, 0x03, 0xA5, 0x5A]`).
pub const SEC2_KEY_UNCLAIM_REQ_LEN: usize = 3 + SEC2_KEY_UNCLAIM_GUARD.len();

/// Decoded plaintext `CMD_SEC_KEY` (`0x0057`) H->D request (`SECURITY_V2.md` §11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sec2KeyRequest {
    /// `0x01` `KEY_ROTATE`: request a fresh device-generated candidate `K_new`.
    Rotate,
    /// `0x02` `KEY_ROTATE_CONFIRM`: confirm `K_new` bound to `(uid || sid)`.
    RotateConfirm { tag: [u8; 16] },
    /// `0x03` `KEY_UNCLAIM`: scrub secrets and return device to unclaimed state.
    Unclaim,
}

/// Decodes a decrypted plaintext `CMD_SEC_KEY` (`0x0057`) frame (`[0x00, 0x57, sub, body...]`).
///
/// On error returns `(sub_byte, OD_SEC_ERR_MALFORMED)` for constructing the sealed NACK
/// `[0xFF, 0x57, sub, err]`.
pub fn decode_sec2_key_request(frame: &[u8]) -> Result<Sec2KeyRequest, (u8, u8)> {
    if frame.len() < 3 || frame[0] != 0x00 || u32::from(frame[1]) != wire::CMD_SEC_KEY {
        let sub = frame.get(2).copied().unwrap_or(0);
        return Err((sub, wire::OD_SEC_ERR_MALFORMED as u8));
    }
    let sub = frame[2];
    match u32::from(sub) {
        wire::OD_SEC2_KEY_ROTATE if frame.len() == SEC2_KEY_ROTATE_REQ_LEN => {
            Ok(Sec2KeyRequest::Rotate)
        }
        wire::OD_SEC2_KEY_ROTATE_CONFIRM if frame.len() == SEC2_KEY_CONFIRM_REQ_LEN => {
            let Some(tag) = crate::take_array::<16>(frame, 3) else {
                return Err((sub, wire::OD_SEC_ERR_MALFORMED as u8));
            };
            Ok(Sec2KeyRequest::RotateConfirm { tag })
        }
        wire::OD_SEC2_KEY_UNCLAIM
            if frame.len() == SEC2_KEY_UNCLAIM_REQ_LEN
                && frame[3] == SEC2_KEY_UNCLAIM_GUARD[0]
                && frame[4] == SEC2_KEY_UNCLAIM_GUARD[1] =>
        {
            Ok(Sec2KeyRequest::Unclaim)
        }
        _ => Err((sub, wire::OD_SEC_ERR_MALFORMED as u8)),
    }
}

/// Encodes an empty `CMD_SEC_KEY` plaintext ACK (`[0x00, 0x57, sub]`).
pub fn encode_sec2_key_ack(sub: u8, out: &mut [u8; 3]) -> usize {
    out[0] = wire::RESP_ACK as u8;
    out[1] = wire::CMD_SEC_KEY as u8;
    out[2] = sub;
    3
}

/// Encodes a `CMD_SEC_KEY` plaintext NACK (`[0xFF, 0x57, sub, err]`).
pub fn encode_sec2_key_nack(sub: u8, err: u8, out: &mut [u8; 4]) -> usize {
    out[0] = wire::RESP_NACK as u8;
    out[1] = wire::CMD_SEC_KEY as u8;
    out[2] = sub;
    out[3] = err;
    4
}

/// Device-side `CMD_SEC_KEY` (`0x0057`) two-phase key-rotation state machine.
///
/// Holds at most one pending candidate `K_new` in RAM until `KEY_ROTATE_CONFIRM`
/// consumes it (one-shot) or the session tears down / drops (zeroizing `K_new`).
pub struct Sec2KeyDevice {
    pending_k_new: Option<[u8; CRYPTO_KEY_LEN]>,
}

impl Default for Sec2KeyDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Sec2KeyDevice {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Sec2KeyDevice {
    /// Creates an idle key-rotation state machine with no pending key.
    pub const fn new() -> Self {
        Self {
            pending_k_new: None,
        }
    }

    /// Returns `true` when a `KEY_ROTATE` candidate is staged awaiting `KEY_ROTATE_CONFIRM`.
    pub const fn has_pending_rotate(&self) -> bool {
        self.pending_k_new.is_some()
    }

    /// Zeroizes and discards any pending rotation candidate.
    pub fn clear(&mut self) {
        if let Some(ref mut key) = self.pending_k_new {
            zeroize::Zeroize::zeroize(key);
        }
        self.pending_k_new = None;
    }

    /// Stages a freshly generated `k_new` (replacing and zeroizing any prior pending key)
    /// and writes the 19-byte plaintext `KEY_ROTATE` ACK `[0x00, 0x57, 0x01, K_new:16]`.
    pub fn stage_rotate(
        &mut self,
        k_new: [u8; CRYPTO_KEY_LEN],
        reply_out: &mut [u8; SEC2_KEY_REPLY_MAX_LEN],
    ) -> usize {
        self.clear();
        self.pending_k_new = Some(k_new);
        reply_out[0] = wire::RESP_ACK as u8;
        reply_out[1] = wire::CMD_SEC_KEY as u8;
        reply_out[2] = wire::OD_SEC2_KEY_ROTATE as u8;
        reply_out[3..3 + CRYPTO_KEY_LEN].copy_from_slice(&k_new);
        SEC2_KEY_REPLY_MAX_LEN
    }

    /// Verifies `KEY_ROTATE_CONFIRM` against the staged candidate key and `(uid || sid)`
    /// using the supplied [`BlockCipher128`].
    ///
    /// Always consumes (and zeroizes on mismatch) the pending key so a failed confirmation
    /// cannot be retried without starting a fresh `KEY_ROTATE`.
    pub fn verify_rotate_confirm_with_engine(
        &mut self,
        engine: &dyn BlockCipher128,
        uid: &[u8; UID_LEN],
        sid: &[u8; CRYPTO_KEY_LEN],
        tag: &[u8; 16],
    ) -> Result<[u8; CRYPTO_KEY_LEN], u8> {
        let Some(mut k_new) = self.pending_k_new.take() else {
            return Err(wire::OD_SEC_ERR_BAD_STATE as u8);
        };
        let expected = sec2::rotate_confirm_tag_with_engine(engine, &k_new, uid, sid);
        if !ct_eq(&expected, tag) {
            zeroize::Zeroize::zeroize(&mut k_new);
            return Err(wire::OD_SEC_ERR_AUTH_FAILED as u8);
        }
        Ok(k_new)
    }

    /// Verifies `KEY_ROTATE_CONFIRM` using [`SoftwareAes128`].
    #[cfg(feature = "sw-aes")]
    pub fn verify_rotate_confirm(
        &mut self,
        uid: &[u8; UID_LEN],
        sid: &[u8; CRYPTO_KEY_LEN],
        tag: &[u8; 16],
    ) -> Result<[u8; CRYPTO_KEY_LEN], u8> {
        self.verify_rotate_confirm_with_engine(&SoftwareAes128, uid, sid, tag)
    }
}

/// Encodes a plaintext `CMD_SEC_KEY` `KEY_ROTATE` request (`[0x00, 0x57, 0x01]`).
pub const fn encode_sec2_key_rotate_req() -> [u8; SEC2_KEY_ROTATE_REQ_LEN] {
    [
        0x00,
        wire::CMD_SEC_KEY as u8,
        wire::OD_SEC2_KEY_ROTATE as u8,
    ]
}

/// Decodes a decrypted plaintext `CMD_SEC_KEY` `KEY_ROTATE` reply (`[0x00, 0x57, 0x01, K_new:16]`).
pub fn decode_sec2_key_rotate_reply(
    reply: &[u8],
) -> Result<[u8; CRYPTO_KEY_LEN], HandshakeError<()>> {
    if reply.len() == 4
        && reply[0] == wire::RESP_NACK as u8
        && u32::from(reply[1]) == wire::CMD_SEC_KEY
    {
        return Err(HandshakeError::Rejected(reply[3]));
    }
    if reply.len() != SEC2_KEY_REPLY_MAX_LEN
        || reply[0] != wire::RESP_ACK as u8
        || u32::from(reply[1]) != wire::CMD_SEC_KEY
        || u32::from(reply[2]) != wire::OD_SEC2_KEY_ROTATE
    {
        return Err(HandshakeError::MalformedFrame);
    }
    crate::take_array::<CRYPTO_KEY_LEN>(reply, 3).ok_or(HandshakeError::MalformedFrame)
}

/// Encodes a plaintext `CMD_SEC_KEY` `KEY_ROTATE_CONFIRM` request (`[0x00, 0x57, 0x02, tag:16]`)
/// using the supplied [`BlockCipher128`].
pub fn encode_sec2_key_rotate_confirm_req_with_engine(
    engine: &dyn BlockCipher128,
    k_new: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    sid: &[u8; CRYPTO_KEY_LEN],
) -> [u8; SEC2_KEY_CONFIRM_REQ_LEN] {
    let tag = sec2::rotate_confirm_tag_with_engine(engine, k_new, uid, sid);
    let mut out = [0u8; SEC2_KEY_CONFIRM_REQ_LEN];
    out[0] = 0x00;
    out[1] = wire::CMD_SEC_KEY as u8;
    out[2] = wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8;
    out[3..19].copy_from_slice(&tag);
    out
}

/// Encodes a plaintext `CMD_SEC_KEY` `KEY_ROTATE_CONFIRM` request using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn encode_sec2_key_rotate_confirm_req(
    k_new: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    sid: &[u8; CRYPTO_KEY_LEN],
) -> [u8; SEC2_KEY_CONFIRM_REQ_LEN] {
    encode_sec2_key_rotate_confirm_req_with_engine(&SoftwareAes128, k_new, uid, sid)
}

/// Encodes a plaintext `CMD_SEC_KEY` `KEY_UNCLAIM` request (`[0x00, 0x57, 0x03, 0xA5, 0x5A]`).
pub const fn encode_sec2_key_unclaim_req() -> [u8; SEC2_KEY_UNCLAIM_REQ_LEN] {
    [
        0x00,
        wire::CMD_SEC_KEY as u8,
        wire::OD_SEC2_KEY_UNCLAIM as u8,
        SEC2_KEY_UNCLAIM_GUARD[0],
        SEC2_KEY_UNCLAIM_GUARD[1],
    ]
}

/// Decodes a decrypted plaintext empty `CMD_SEC_KEY` ACK (`[0x00, 0x57, expected_sub]`)
/// or NACK (`[0xFF, 0x57, sub, err]`).
pub fn decode_sec2_key_empty_ack(expected_sub: u8, reply: &[u8]) -> Result<(), HandshakeError<()>> {
    if reply.len() == 4
        && reply[0] == wire::RESP_NACK as u8
        && u32::from(reply[1]) == wire::CMD_SEC_KEY
    {
        return Err(HandshakeError::Rejected(reply[3]));
    }
    if reply.len() == 3
        && reply[0] == wire::RESP_ACK as u8
        && u32::from(reply[1]) == wire::CMD_SEC_KEY
        && reply[2] == expected_sub
    {
        return Ok(());
    }
    Err(HandshakeError::MalformedFrame)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    struct InjectiveStubCrypto {
        open_calls: u8,
        seal_calls: u8,
        force_auth_fail: bool,
        corrupt_inner_len: bool,
    }

    impl InjectiveStubCrypto {
        const fn new() -> Self {
            Self {
                open_calls: 0,
                seal_calls: 0,
                force_auth_fail: false,
                corrupt_inner_len: false,
            }
        }
    }

    impl CryptoBackend for InjectiveStubCrypto {
        type Error = ();

        fn fill_random(&mut self, buf: &mut [u8]) -> Result<(), ()> {
            for b in buf.iter_mut() {
                *b = 0x5A;
            }
            Ok(())
        }

        fn seal_in_place(
            &mut self,
            slot: od_proto::crypto::KeySlot,
            nonce: &[u8; CRYPTO_NONCE_LEN],
            aad: &[u8],
            in_out: &mut [u8],
            tag_out: &mut [u8; CRYPTO_TAG_LEN],
        ) -> Result<(), ()> {
            self.seal_calls = self.seal_calls.saturating_add(1);
            let mask = nonce[12] ^ slot.0 ^ aad.first().copied().unwrap_or(0);
            for b in in_out.iter_mut() {
                *b ^= mask;
            }
            tag_out[0] = mask;
            tag_out[1] = nonce[11];
            Ok(())
        }

        fn open_in_place(
            &mut self,
            slot: od_proto::crypto::KeySlot,
            nonce: &[u8; CRYPTO_NONCE_LEN],
            aad: &[u8],
            in_out: &mut [u8],
            tag: &[u8; CRYPTO_TAG_LEN],
        ) -> Result<(), CryptoOpenError<()>> {
            self.open_calls = self.open_calls.saturating_add(1);
            let mask = nonce[12] ^ slot.0 ^ aad.first().copied().unwrap_or(0);
            if self.force_auth_fail || tag[0] != mask || tag[1] != nonce[11] {
                return Err(CryptoOpenError::AuthenticationFailed);
            }
            for b in in_out.iter_mut() {
                *b ^= mask;
            }
            if self.corrupt_inner_len && !in_out.is_empty() {
                in_out[0] = u8::MAX;
            }
            Ok(())
        }

        fn transcript_mac(
            &mut self,
            slot: od_proto::crypto::KeySlot,
            transcript: &[u8],
            mac_out: &mut [u8; CRYPTO_KEY_LEN],
        ) -> Result<(), ()> {
            mac_out[0] = slot.0 ^ transcript.first().copied().unwrap_or(0);
            Ok(())
        }
    }

    /// Proves `V1SessionState` round-trip, strict counter monotonicity on `Ok` only,
    /// `u64::MAX` exhaustion rejection, reject-before-crypto for wrong `session_id` and
    /// replay counters (`<= last_rx_counter`), and fail-closed `inner_len` mismatch.
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_v1_session_state_counters_and_reject_before_crypto() {
        let sid: [u8; 8] = kani::any();
        let initial_tx: u64 = kani::any();
        let initial_rx: u64 = kani::any();
        kani::assume(initial_tx < u64::MAX);
        kani::assume(initial_rx < initial_tx.saturating_add(1));

        let mut sess = V1SessionState {
            session_key: [0x11; CRYPTO_KEY_LEN],
            session_id: sid,
            tx_counter: initial_tx,
            last_rx_counter: initial_rx,
        };
        let mut backend = InjectiveStubCrypto::new();
        let opcode: u16 = kani::any();
        let payload: [u8; 4] = kani::any();
        let mut wire = [0u8; 2 + 16 + 1 + 4 + CRYPTO_TAG_LEN];

        let Ok(len) = sess.seal_command(&mut backend, opcode, &payload, &mut wire) else {
            panic!("seal_command must succeed when tx_counter < u64::MAX");
        };
        assert!(len == wire.len());
        assert!(sess.tx_counter == initial_tx + 1);
        assert!(backend.seal_calls == 1);

        // 1. Wrong session_id must reject BEFORE backend.open_in_place.
        let mut bad_sid_wire = wire;
        bad_sid_wire[2] ^= 0x01;
        let mut out = [0u8; 8];
        let res_sid = sess.open_response(&mut backend, &bad_sid_wire, &mut out);
        assert!(res_sid == Err(HandshakeError::IntegrityFailure));
        assert!(backend.open_calls == 0);
        assert!(sess.last_rx_counter == initial_rx);

        // 2. Replay counter (<= last_rx_counter) or 0 must reject BEFORE backend.open_in_place.
        let replay_ctr: u64 = kani::any();
        kani::assume(replay_ctr == 0 || replay_ctr <= initial_rx);
        let mut replay_wire = wire;
        replay_wire[10..18].copy_from_slice(&replay_ctr.to_be_bytes());
        let res_replay = sess.open_response(&mut backend, &replay_wire, &mut out);
        assert!(res_replay == Err(HandshakeError::ReplayCounter));
        assert!(backend.open_calls == 0);
        assert!(sess.last_rx_counter == initial_rx);

        // 3. Tag/auth failure must fail closed without advancing last_rx_counter.
        backend.force_auth_fail = true;
        let res_tag = sess.open_response(&mut backend, &wire, &mut out);
        assert!(res_tag == Err(HandshakeError::IntegrityFailure));
        assert!(backend.open_calls == 1);
        assert!(sess.last_rx_counter == initial_rx);
        backend.force_auth_fail = false;

        // 4. Inner-length mismatch must fail closed without advancing last_rx_counter.
        backend.corrupt_inner_len = true;
        let res_len = sess.open_response(&mut backend, &wire, &mut out);
        assert!(res_len == Err(HandshakeError::MalformedFrame));
        assert!(sess.last_rx_counter == initial_rx);
        backend.corrupt_inner_len = false;

        // 5. Valid open succeeds and advances last_rx_counter to tx_counter.
        let Ok((dec_op, dec_len)) = sess.open_response(&mut backend, &wire, &mut out) else {
            panic!("valid sealed response must open");
        };
        assert!(dec_op == opcode && dec_len == 4);
        assert!(out[0] == payload[0] && out[3] == payload[3]);
        assert!(sess.last_rx_counter == initial_tx + 1);

        // 6. u64::MAX exhaustion rejects without calling seal_in_place.
        sess.tx_counter = u64::MAX;
        let calls_before = backend.seal_calls;
        let res_max = sess.seal_command(&mut backend, opcode, &payload, &mut wire);
        assert!(res_max == Err(HandshakeError::ReplayCounter));
        assert!(backend.seal_calls == calls_before);
        assert!(sess.tx_counter == u64::MAX);
        kani::cover!(true, "v1_session_all_paths");
    }

    /// Proves `encode_sec2_fragments` <-> `Sec2Reassembler` bijection and clean reset on
    /// out-of-order `frag_seq`, changed `sub_op`, and `> SEC2_MAX_BODY_LEN` overflow.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_sec2_reassembler_bijection_and_malformed_rejection() {
        let cmd_lo: u8 = kani::any();
        let sub_op: u8 = kani::any();
        let body: [u8; 12] = kani::any();

        // Constant frag_max = 8 -> 3 fragments of 4 bytes each (exercises seq 0, 1, 2|LAST).
        let mut rx = Sec2Reassembler::new();
        let mut completed = false;
        let mut got_len = 0usize;
        let mut got_b0 = 0u8;
        let mut got_b11 = 0u8;

        let res = encode_sec2_fragments(cmd_lo, sub_op, &body, 8, |frag| {
            let Ok(maybe_msg) = rx.push(frag) else {
                return Err(());
            };
            if let Some(msg) = maybe_msg {
                assert!(!completed);
                assert!(msg.cmd_lo == cmd_lo && msg.sub_op == sub_op);
                completed = true;
                got_len = msg.body.len();
                got_b0 = msg.body[0];
                got_b11 = msg.body[11];
            }
            Ok(())
        });
        assert!(
            res.is_ok() && completed && got_len == 12 && got_b0 == body[0] && got_b11 == body[11]
        );

        // Negative 1: out-of-order seq (seq=2 after seq=0) must fail and reset.
        let mut rx_neg = Sec2Reassembler::new();
        let f0 = [0x00, cmd_lo, sub_op, 0x00, 1, 2];
        assert!(rx_neg.push(&f0).is_ok());
        let f_ooo = [0x00, cmd_lo, sub_op, 0x82, 3, 4];
        assert!(rx_neg.push(&f_ooo) == Err(HandshakeError::MalformedFrame));

        // Negative 2: changed sub_op mid-stream must fail and reset.
        assert!(rx_neg.push(&f0).is_ok());
        let f_sub = [0x00, cmd_lo, sub_op.wrapping_add(1), 0x81, 3, 4];
        assert!(rx_neg.push(&f_sub) == Err(HandshakeError::MalformedFrame));

        // Negative 3: > 96 B overflow must fail cleanly with BufferTooSmall.
        let mut big = [0u8; 4 + 50];
        big[1] = cmd_lo;
        big[2] = sub_op;
        big[3] = 0x00;
        assert!(rx_neg.push(&big).is_ok());
        big[3] = 0x81; // 50 + 50 = 100 > 96
        assert!(rx_neg.push(&big) == Err(HandshakeError::BufferTooSmall));

        kani::cover!(true, "sec2_reassembler_bijection_and_rejections");
    }

    /// Proves directional key-slot separation (`H2D != D2H`), claim-mode admission gate,
    /// and fail-closed state machine rejection before hello/begin (without invoking AES).
    #[kani::proof]
    fn proof_sec2_key_slot_separation_and_fail_closed_gates() {
        struct UnreachableAes;
        impl BlockCipher128 for UnreachableAes {
            fn encrypt_block(&self, _key: &[u8; CRYPTO_KEY_LEN], _block: &mut [u8; 16]) {
                panic!("fail-closed handshake gates must reject before invoking AES");
            }
        }

        assert!(H2D_KEY_SLOT.0 == 0);
        assert!(D2H_KEY_SLOT.0 == 1);
        assert!(H2D_KEY_SLOT != D2H_KEY_SLOT);

        // ClaimDevice with claim_mode == false rejects begin without leaving Idle.
        let uid: [u8; 8] = kani::any();
        let mut claim_dev = Sec2ClaimDevice::new(uid, 0, 30);
        let begin_body = [0x02u8; 65];
        let mut reply_out = [0u8; 96];
        let res = claim_dev.handle_begin_with_engine(
            &UnreachableAes,
            &begin_body,
            [0u8; 64],
            [0u8; 16],
            [0u8; 16],
            |_| Ok::<[u8; 32], ()>([0u8; 32]),
            &mut reply_out,
        );
        assert!(matches!(
            res,
            Err(HandshakeError::Rejected(code)) if code == wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
        ));

        // ClaimDevice rejects handle_nonce and handle_confirm while Idle.
        assert!(matches!(
            claim_dev.handle_nonce_with_engine::<()>(&UnreachableAes, &[0u8; 16], &mut reply_out),
            Err(HandshakeError::InvalidState)
        ));
        assert!(matches!(
            claim_dev.handle_confirm::<()>(&[0u8; 16], &mut reply_out),
            Err(HandshakeError::InvalidState)
        ));

        // V1AuthClient rejects verify_proof before handle_challenge.
        let mut v1_client = V1AuthClient::new([0xAA; 16]);
        let proof_reply = [0x00u8, 0x50, 0x00];
        assert!(matches!(
            v1_client.verify_proof_with_engine::<()>(&UnreachableAes, &proof_reply),
            Err(HandshakeError::InvalidState)
        ));
        kani::cover!(true, "sec2_slot_and_gates");
    }
}
