//! Live FW 3.x SEC2 (`0x0055` claiming / `0x0056` auth) session wrapper backed by
//! real P-256 ECDH ([`od_crypto_rust::sec2::ecdh::EphemeralKeyPair`]) and durable
//! [`commit_claimed_security_config`] persistence (`OD-29` / `A1` / `A12` / `A13`).
//!
//! Gated behind the `sec2-ecdh` feature so targets that do not enable SEC2 pay
//! zero code-size or stack cost.

use od_crypto_rust::handshake::{
    decode_sec2_key_request, encode_sec2_fragments, encode_sec2_key_ack, encode_sec2_key_nack,
    Sec2ClaimOutcome, Sec2KeyDevice, Sec2KeyRequest, SEC2_FRAG_HDR_LEN, SEC2_KEY_REPLY_MAX_LEN,
    SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::ProviderEphemeralKeyPair;
use od_crypto_rust::sec2::{POINT_LEN, UID_LEN};
use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, RandomSource};
use od_proto::crypto::{open_sec2_h2d_with, seal_sec2_d2h_with, Sec2RecordError, CRYPTO_KEY_LEN};
use od_proto::generated::wire_constants as wire;

use super::sec2_dispatch::{
    commit_claimed_security_config, commit_unclaimed_security_config, volatile_zeroize,
    Sec2CommitError, Sec2DispatchOutcome, Sec2SessionDispatcher, ZeroizeBytes,
};
use super::v1::{is_always_plaintext_opcode, DeviceSecurityConfig};
use crate::control::BoardCrypto;
use crate::control::{BlockCipher128, DeviceControl};

const SINGLE_REPLY_CAP: usize = SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN;

/// Returns `true` when `frame` is a SEC2 control/handshake command:
/// `0x0054` (`CMD_SEC_STATUS`), `0x0055` (`CMD_SEC_CLAIM`), or `0x0056` (`CMD_SEC_AUTH`).
#[inline]
pub fn is_sec2_frame(frame: &[u8]) -> bool {
    frame.len() >= 2
        && frame[0] == 0x00
        && matches!(
            u32::from(frame[1]),
            wire::CMD_SEC_STATUS | wire::CMD_SEC_CLAIM | wire::CMD_SEC_AUTH
        )
}

/// Returns `true` when `frame` is a `CMD_SEC_KEY` (`0x0057`) application frame.
#[inline]
pub fn is_sec2_key_frame(frame: &[u8]) -> bool {
    frame.len() >= 2 && frame[0] == 0x00 && u32::from(frame[1]) == wire::CMD_SEC_KEY
}

/// Outcome of handling one decrypted `CMD_SEC_KEY` (`0x0057`) frame inside a live SEC2 session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveSec2KeyOutcome {
    /// Sealed reply (`ROTATE` ACK or NACK) was transmitted; session remains active.
    Replied,
    /// `ROTATE_CONFIRM` persisted the new key, sent sealed ACK under old session,
    /// tore down session keys, and updated `Sec2AuthDevice` to `K_new`.
    Rotated,
    /// `UNCLAIM` scrubbed secrets & persisted unclaimed config, sent sealed ACK under
    /// old session, tore down session keys, and cleared `Sec2AuthDevice`.
    Unclaimed,
}

#[inline]
fn is_sec2_handshake_frame(frame: &[u8]) -> bool {
    frame.len() >= 2
        && frame[0] == 0x00
        && matches!(
            u32::from(frame[1]),
            wire::CMD_SEC_CLAIM | wire::CMD_SEC_AUTH
        )
}

/// Encodes a 19-byte `CMD_SEC_STATUS` (`0x0054`) reply (`SECURITY_V2.md § 5.1`):
/// `[0x00, 0x54, sec_ver, state, flags, window_s:2 LE, uid:8, timeout_s:2 LE, dflags, renders_left]`.
pub fn encode_sec_status_reply<C: DeviceControl>(
    control: &C,
    session_active: bool,
    out: &mut [u8; wire::OD_SEC2_STATUS_LEN as usize],
) -> usize {
    let sec_cfg = DeviceSecurityConfig::from_blob(control.current_config());
    let state = if sec_cfg.is_locked() {
        wire::OD_SEC2_STATE_CLAIMED as u8
    } else {
        wire::OD_SEC2_STATE_UNCLAIMED as u8
    };
    let crypto = control.board_crypto();
    let mut flags = 0u8;
    if crypto.sec2_claim_mode() {
        flags |= wire::OD_SEC2_SFLAG_CLAIM_MODE as u8;
    }
    if session_active {
        flags |= wire::OD_SEC2_SFLAG_SESSION_ACTIVE as u8;
    }
    if sec_cfg.is_locked() && !sec_cfg.rewrite_allowed() {
        flags |= wire::OD_SEC2_SFLAG_CONFIG_LOCKED as u8;
    }
    let window_s = if crypto.sec2_claim_mode() {
        crypto.sec2_claim_window_s()
    } else {
        0
    };
    let timeout_s = (sec_cfg.session_timeout_ms() / 1000).min(u16::MAX as u64) as u16;
    out[0] = wire::RESP_ACK as u8;
    out[1] = wire::CMD_SEC_STATUS as u8;
    out[2] = wire::OD_SEC2_VERSION as u8;
    out[3] = state;
    out[4] = flags;
    out[5..7].copy_from_slice(&window_s.to_le_bytes());
    out[7..15].copy_from_slice(&crypto.sec2_uid());
    out[15..17].copy_from_slice(&timeout_s.to_le_bytes());
    out[17] = crypto.sec2_dflags();
    out[18] = 0;
    wire::OD_SEC2_STATUS_LEN as usize
}

/// Adapter exposing a `FnMut(&mut [u8]) -> bool` board TRNG callback as a [`RandomSource`].
pub struct FnRandomSource<F>(pub F);

impl<F: FnMut(&mut [u8]) -> bool> RandomSource for FnRandomSource<F> {
    type Error = ();

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        if (self.0)(dest) {
            Ok(())
        } else {
            Err(())
        }
    }
}

/// Outcome of dispatching one live SEC2 wire fragment with real P-256 ECDH.
#[derive(Debug)]
pub enum LiveSec2Outcome {
    /// Frame was not a SEC2 `0x0055` / `0x0056` fragment.
    Unhandled,
    /// Fragment buffered; awaiting remaining fragments.
    NeedMoreFragments,
    /// Handshake step succeeded and emitted D->H fragments.
    Replied,
    /// Claim handshake completed and durably committed to config storage.
    Claimed {
        session_timeout_s: u16,
        k_h2d: [u8; CRYPTO_KEY_LEN],
        k_d2h: [u8; CRYPTO_KEY_LEN],
    },
    /// Mutual auth completed with derived H->D / D->H session keys.
    Authenticated {
        session_timeout_s: u16,
        k_h2d: [u8; CRYPTO_KEY_LEN],
        k_d2h: [u8; CRYPTO_KEY_LEN],
        sid: [u8; CRYPTO_KEY_LEN],
    },
    /// Handshake or fragment error (wire error code).
    Error(u8),
    /// Claim succeeded on the wire, but durable config commit failed (`A6`/`A7`).
    CommitFailed(Sec2CommitError),
    /// Hardware TRNG failed; handshake fails closed.
    RngUnavailable,
}

/// Single logical SEC2 reply staged before durable commit and streamed out at
/// the live negotiated `frag_max` (`A12`, zero multi-slot fragment array).
pub struct Sec2LogicalReply {
    cmd_lo: u8,
    sub_op: u8,
    body_len: u16,
    body: [u8; SEC2_MAX_BODY_LEN],
}

impl Sec2LogicalReply {
    /// Streams this logical reply as one or more wire fragments capped at `frag_max`.
    pub fn stream_fragments<E>(
        &self,
        frag_max: usize,
        mut emit: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<usize, od_crypto_rust::handshake::HandshakeError<E>> {
        let clamped = frag_max.min(SINGLE_REPLY_CAP);
        encode_sec2_fragments(
            self.cmd_lo,
            self.sub_op,
            &self.body[..usize::from(self.body_len)],
            clamped,
            &mut emit,
        )
    }

    /// Streams this logical reply asynchronously one fragment at a time, stopping
    /// immediately on the first send error (no multi-slot fragment buffer, `A12`).
    pub async fn send_fragments_async<E>(
        &self,
        frag_max: usize,
        mut send: impl core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let clamped = frag_max.min(SINGLE_REPLY_CAP);
        let chunk_max = clamped.saturating_sub(SEC2_FRAG_HDR_LEN);
        if chunk_max == 0 {
            return Ok(());
        }
        let body = &self.body[..usize::from(self.body_len)];
        let total_frags = if body.is_empty() {
            1
        } else {
            body.len().div_ceil(chunk_max)
        };
        let mut frag_buf = [0u8; SINGLE_REPLY_CAP];
        for idx in 0..total_frags {
            let start = idx * chunk_max;
            let end = (start + chunk_max).min(body.len());
            let slice = &body[start..end];
            let is_last = idx + 1 == total_frags;
            frag_buf[0] = 0x00;
            frag_buf[1] = self.cmd_lo;
            frag_buf[2] = self.sub_op;
            frag_buf[3] = (idx as u8)
                | if is_last {
                    wire::OD_SEC2_FRAG_LAST as u8
                } else {
                    0
                };
            frag_buf[SEC2_FRAG_HDR_LEN..SEC2_FRAG_HDR_LEN + slice.len()].copy_from_slice(slice);
            send(&frag_buf[..SEC2_FRAG_HDR_LEN + slice.len()]).await?;
        }
        Ok(())
    }
}

/// Outcome of attempting to unwrap an incoming SEC2 H->D sealed application record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sec2UnwrapOutcome {
    /// Frame is an always-plaintext opcode or no SEC2 session is active.
    Plaintext,
    /// Decrypted `[cmd_hi, cmd_lo, payload...]` written into `plain_out[..plain_len]`.
    Decrypted { plain_len: usize },
    /// Malformed/replay/integrity failure (`code` is `OD_SEC_NACK_*`; `teardown` on 3 bad tags).
    Rejected { code: u8, teardown: bool },
}

/// Per-connection live SEC2 session owning its fragment reassembler, claim/auth
/// state machines, pending `CMD_SEC_KEY` rotation state, and active ECDH session
/// keys (zeroized on drop / disconnect).
pub struct LiveSec2Session {
    dispatcher: Sec2SessionDispatcher,
    key_dev: Sec2KeyDevice,
    session_keys: Option<([u8; CRYPTO_KEY_LEN], [u8; CRYPTO_KEY_LEN])>,
    sid: [u8; CRYPTO_KEY_LEN],
    rx_counter: u32,
    tx_counter: u32,
    bad_tags: u8,
    pending_claim_gen: Option<crate::security::ClaimGeneration>,
}

impl Drop for LiveSec2Session {
    fn drop(&mut self) {
        self.clear_session_keys();
    }
}

impl LiveSec2Session {
    /// Creates a new live SEC2 session with the given device identity, flags,
    /// default session timeout, optional claimed device key, and fragment ceiling
    /// using an explicit [`BlockCipher128`] engine for `K_ext` derivation.
    pub fn new_with_engine(
        aes_engine: &dyn BlockCipher128,
        uid: [u8; UID_LEN],
        dflags: u8,
        session_timeout_s: u16,
        existing_k_dev: Option<&[u8; CRYPTO_KEY_LEN]>,
        frag_max: usize,
    ) -> Self {
        let clamped_frag = frag_max.min(SINGLE_REPLY_CAP);
        Self {
            dispatcher: Sec2SessionDispatcher::new_with_engine(
                aes_engine,
                uid,
                dflags,
                session_timeout_s,
                existing_k_dev,
                clamped_frag,
            ),
            key_dev: Sec2KeyDevice::new(),
            session_keys: None,
            sid: [0u8; CRYPTO_KEY_LEN],
            rx_counter: 0,
            tx_counter: 0,
            bad_tags: 0,
            pending_claim_gen: None,
        }
    }

    /// Creates an unclaimed live SEC2 session (`existing_k_dev == None`) without invoking AES.
    pub fn new_unclaimed(
        uid: [u8; UID_LEN],
        dflags: u8,
        session_timeout_s: u16,
        frag_max: usize,
    ) -> Self {
        let clamped_frag = frag_max.min(SINGLE_REPLY_CAP);
        Self {
            dispatcher: Sec2SessionDispatcher::new_unclaimed(
                uid,
                dflags,
                session_timeout_s,
                clamped_frag,
            ),
            key_dev: Sec2KeyDevice::new(),
            session_keys: None,
            sid: [0u8; CRYPTO_KEY_LEN],
            rx_counter: 0,
            tx_counter: 0,
            bad_tags: 0,
            pending_claim_gen: None,
        }
    }

    /// Creates a new live SEC2 session configured from `control`, using the board's
    /// injected [`BlockCipher128`] engine for `K_ext` derivation (`OD-184`).
    pub fn new_from_control<C: DeviceControl>(control: &C, frag_max: usize) -> Self {
        let sec_cfg = DeviceSecurityConfig::from_blob(control.current_config());
        let existing_key = sec_cfg.is_locked().then_some(&sec_cfg.encryption_key);
        let timeout_s = (sec_cfg.session_timeout_ms() / 1000).min(u16::MAX as u64) as u16;
        let crypto = control.board_crypto();
        let clamped_frag = frag_max.min(SINGLE_REPLY_CAP);
        let mut sess = Self {
            dispatcher: Sec2SessionDispatcher::new_with_engine(
                crypto.aes_engine(),
                crypto.sec2_uid(),
                crypto.sec2_dflags(),
                timeout_s,
                existing_key,
                clamped_frag,
            ),
            key_dev: Sec2KeyDevice::new(),
            session_keys: None,
            sid: [0u8; CRYPTO_KEY_LEN],
            rx_counter: 0,
            tx_counter: 0,
            bad_tags: 0,
            pending_claim_gen: None,
        };
        sess.set_claim_mode(crypto.sec2_claim_mode());
        sess
    }

    /// Returns `true` when a SEC2 session currently holds active derived keys.
    pub fn is_active(&self) -> bool {
        self.session_keys.is_some()
    }

    /// Enables or disables physical/gesture claim mode (`0x0055`).
    pub fn set_claim_mode(&mut self, active: bool) {
        self.dispatcher.set_claim_mode(active);
    }

    /// Returns the currently installed `(k_h2d, k_d2h)` session keys, if authenticated.
    pub fn session_keys(&self) -> Option<([u8; CRYPTO_KEY_LEN], [u8; CRYPTO_KEY_LEN])> {
        self.session_keys
    }

    /// Returns `true` when an `AUTH_HELLO` (`0x0056`) handshake is in flight awaiting `AUTH_FINISH`.
    pub fn has_pending_auth(&self) -> bool {
        self.dispatcher.has_pending_auth()
    }

    /// Returns `true` when a `KEY_ROTATE` (`0x0057`) candidate is staged awaiting `KEY_ROTATE_CONFIRM`.
    pub const fn has_pending_rotate(&self) -> bool {
        self.key_dev.has_pending_rotate()
    }

    /// Clears all in-flight fragments, claim state, pending auth handshake state,
    /// staged key-rotation candidates, and session keys on disconnect.
    pub fn on_disconnect(&mut self) {
        self.dispatcher.on_disconnect();
        self.pending_claim_gen = None;
        self.key_dev.clear();
        self.clear_session_keys();
    }

    fn clear_session_keys(&mut self) {
        if let Some((ref mut h2d, ref mut d2h)) = self.session_keys {
            volatile_zeroize(h2d);
            volatile_zeroize(d2h);
        }
        volatile_zeroize(&mut self.sid);
        self.key_dev.clear();
        self.session_keys = None;
        self.rx_counter = 0;
        self.tx_counter = 0;
        self.bad_tags = 0;
    }

    fn install_keys(
        &mut self,
        k_h2d: [u8; CRYPTO_KEY_LEN],
        k_d2h: [u8; CRYPTO_KEY_LEN],
        sid: [u8; CRYPTO_KEY_LEN],
    ) {
        self.key_dev.clear();
        self.session_keys = Some((k_h2d, k_d2h));
        self.sid = sid;
        self.rx_counter = 0;
        self.tx_counter = 0;
        self.bad_tags = 0;
    }

    /// Unwraps an incoming SEC2 H->D sealed application record (`SECTION 10`)
    /// via `od_proto::crypto::open_sec2_h2d_with`.
    pub fn open_record(
        &mut self,
        aes: &dyn BlockCipher128,
        frame: &[u8],
        plain_out: &mut [u8],
    ) -> Sec2UnwrapOutcome {
        self.open_record_with(frame, plain_out, |k_h2d, n, aad, buf, tag| {
            ccm_open_in_place(aes, k_h2d, n, aad, buf, tag)
        })
    }

    pub(crate) fn open_record_with<E>(
        &mut self,
        frame: &[u8],
        plain_out: &mut [u8],
        open_in_place: impl FnOnce(
            &[u8; CRYPTO_KEY_LEN],
            &[u8; od_proto::crypto::CRYPTO_NONCE_LEN],
            &[u8],
            &mut [u8],
            &[u8; od_proto::crypto::CRYPTO_TAG_LEN],
        ) -> Result<(), od_proto::crypto::CryptoOpenError<E>>,
    ) -> Sec2UnwrapOutcome {
        let Some((k_h2d, _)) = self.session_keys else {
            return Sec2UnwrapOutcome::Plaintext;
        };
        if frame.len() < 2 {
            return Sec2UnwrapOutcome::Plaintext;
        }
        let opcode = u16::from_be_bytes([frame[0], frame[1]]);
        if is_always_plaintext_opcode(opcode) {
            return Sec2UnwrapOutcome::Plaintext;
        }
        match open_sec2_h2d_with(
            frame,
            plain_out,
            &mut self.rx_counter,
            |n, aad, buf, tag| open_in_place(&k_h2d, n, aad, buf, tag),
        ) {
            Ok(plain_len) => {
                self.bad_tags = 0;
                Sec2UnwrapOutcome::Decrypted { plain_len }
            }
            Err(Sec2RecordError::ReplayCounter) => Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_REPLAY as u8,
                teardown: false,
            },
            Err(Sec2RecordError::AuthenticationFailed) => {
                self.bad_tags = self.bad_tags.saturating_add(1);
                let teardown = self.bad_tags >= 3;
                if teardown {
                    self.clear_session_keys();
                }
                Sec2UnwrapOutcome::Rejected {
                    code: wire::OD_SEC_NACK_INTEGRITY as u8,
                    teardown,
                }
            }
            Err(Sec2RecordError::InvalidFrame | Sec2RecordError::Backend(_)) => {
                Sec2UnwrapOutcome::Rejected {
                    code: wire::OD_SEC_NACK_RECORD as u8,
                    teardown: false,
                }
            }
        }
    }

    /// Seals a D->H application response frame (`SECTION 10`) via
    /// `od_proto::crypto::seal_sec2_d2h_with`.
    pub fn seal_reply(
        &mut self,
        aes: &dyn BlockCipher128,
        plain_reply: &[u8],
        out: &mut [u8],
    ) -> Option<usize> {
        let (_, k_d2h) = self.session_keys?;
        seal_sec2_d2h_with(
            plain_reply,
            out,
            &mut self.tx_counter,
            |n, aad, buf, tag| ccm_seal_in_place(aes, &k_d2h, n, aad, buf, tag),
        )
        .ok()
    }

    /// Processes one incoming SEC2 fragment, returning an optional staged logical
    /// reply (`<= 96 B` body) ONLY after durable claim persistence succeeds (`A1`).
    ///
    /// Rejects `CMD_SEC_CLAIM` with `OD_SEC_ERR_BAD_STATE` before touching
    /// `config_scratch` when `busy_for_commit` is true (active upload/OTA/config write, `A13`).
    pub async fn step_fragment<C: DeviceControl>(
        &mut self,
        frame: &[u8],
        busy_for_commit: bool,
        control: &mut C,
        config_scratch: &mut [u8],
    ) -> (LiveSec2Outcome, Option<Sec2LogicalReply>) {
        if !is_sec2_handshake_frame(frame) {
            return (LiveSec2Outcome::Unhandled, None);
        }
        let is_claim = u32::from(frame[1]) == wire::CMD_SEC_CLAIM;
        if is_claim {
            if busy_for_commit {
                return (
                    LiveSec2Outcome::Error(wire::OD_SEC_ERR_BAD_STATE as u8),
                    None,
                );
            }
            let sub_op = frame.get(2).copied().map(u32::from);
            match sub_op {
                Some(wire::OD_SEC2_CLAIM_ABORT | wire::OD_SEC2_CLAIM_EXIT) => {
                    self.pending_claim_gen = None;
                }
                Some(wire::OD_SEC2_CLAIM_BEGIN) => {
                    let Some(live_gen) = control.board_crypto().sec2_claim_generation() else {
                        self.pending_claim_gen = None;
                        self.dispatcher.abort_pending_claim();
                        return (
                            LiveSec2Outcome::Error(wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8),
                            None,
                        );
                    };
                    self.pending_claim_gen = Some(live_gen);
                }
                Some(wire::OD_SEC2_CLAIM_NONCE | wire::OD_SEC2_CLAIM_CONFIRM) => {
                    let live_gen = control.board_crypto().sec2_claim_generation();
                    if live_gen.is_none() || self.pending_claim_gen != live_gen {
                        self.pending_claim_gen = None;
                        self.dispatcher.abort_pending_claim();
                        return (
                            LiveSec2Outcome::Error(wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8),
                            None,
                        );
                    }
                }
                _ => {}
            }
        }
        // Only sample TRNG nonces and run P-256 ephemeral scalar multiplication (`Qd = d * G`)
        // on the final fragment of `CLAIM_BEGIN` or `AUTH_HELLO` — intermediate fragments and
        // `CLAIM_NONCE` / `CLAIM_CONFIRM` / `AUTH_FINISH` never consume `qd`, `nd`, or `k_new`.
        let needs_ephemeral = frame.len() >= SEC2_FRAG_HDR_LEN
            && (frame[3] & (wire::OD_SEC2_FRAG_LAST as u8)) != 0
            && matches!(
                (u32::from(frame[1]), u32::from(frame[2])),
                (wire::CMD_SEC_CLAIM, wire::OD_SEC2_CLAIM_BEGIN)
                    | (wire::CMD_SEC_AUTH, wire::OD_SEC2_AUTH_HELLO)
            );
        let mut keypair_slot = None;
        let mut qd = [0u8; POINT_LEN];
        let mut nd = ZeroizeBytes::<16>::zeroed();
        let mut k_new = ZeroizeBytes::<CRYPTO_KEY_LEN>::zeroed();
        if needs_ephemeral {
            for _ in 0..16 {
                let mut candidate = ZeroizeBytes::<32>::zeroed();
                if !control
                    .board_crypto_mut()
                    .fill_auth_random(candidate.as_mut_array())
                {
                    return (LiveSec2Outcome::RngUnavailable, None);
                }
                if let Ok(kp) = ProviderEphemeralKeyPair::from_scalar_candidate(
                    candidate.as_mut_array(),
                    control.board_crypto().p256_engine(),
                ) {
                    qd = kp.public_xy();
                    keypair_slot = Some(kp);
                    break;
                }
            }
            if keypair_slot.is_none() {
                return (LiveSec2Outcome::RngUnavailable, None);
            }
            if !control
                .board_crypto_mut()
                .fill_auth_random(nd.as_mut_array())
                || (is_claim
                    && !control
                        .board_crypto_mut()
                        .fill_auth_random(k_new.as_mut_array()))
            {
                return (LiveSec2Outcome::RngUnavailable, None);
            }
        }
        let aes_engine = control.board_crypto().aes_engine();
        let p256_engine = control.board_crypto().p256_engine();
        // Stage one unfragmented logical reply (`SINGLE_REPLY_CAP`), then stream at the
        // live negotiated `frag_max` so MTU 23 (20 B -> 6 fragments) works cleanly (`A12`).
        self.dispatcher.set_frag_max(SINGLE_REPLY_CAP);
        let mut staged: Option<Sec2LogicalReply> = None;
        let mut ecdh_cb = |peer_xy: &[u8; POINT_LEN]| {
            keypair_slot
                .take()
                .ok_or(())
                .and_then(|kp| kp.agree(p256_engine, peer_xy).map_err(|_| ()))
        };
        let mut emit_cb = |frag: &[u8]| {
            if frag.len() < SEC2_FRAG_HDR_LEN || frag.len() - SEC2_FRAG_HDR_LEN > SEC2_MAX_BODY_LEN
            {
                return Err(());
            }
            let body_len = frag.len() - SEC2_FRAG_HDR_LEN;
            let reply = staged.insert(Sec2LogicalReply {
                cmd_lo: frag[1],
                sub_op: frag[2],
                body_len: body_len as u16,
                body: [0u8; SEC2_MAX_BODY_LEN],
            });
            reply.body[..body_len].copy_from_slice(&frag[SEC2_FRAG_HDR_LEN..]);
            Ok(())
        };
        let outcome = self.dispatcher.handle_fragment_with_engine(
            aes_engine,
            frame,
            &qd,
            nd.as_array(),
            k_new.as_array(),
            &mut ecdh_cb,
            &mut emit_cb,
        );
        match outcome {
            Sec2DispatchOutcome::Unhandled => (LiveSec2Outcome::Unhandled, None),
            Sec2DispatchOutcome::NeedMoreFragments => (LiveSec2Outcome::NeedMoreFragments, None),
            Sec2DispatchOutcome::Replied => (LiveSec2Outcome::Replied, staged),
            Sec2DispatchOutcome::Error(code) => (LiveSec2Outcome::Error(code), None),
            Sec2DispatchOutcome::Claimed(Sec2ClaimOutcome {
                k_new: claimed_key,
                session_keys,
                session_timeout_s,
                ..
            }) => {
                let claimed_key = ZeroizeBytes::new(claimed_key);
                let Some(claim_gen) = self.pending_claim_gen else {
                    self.dispatcher.abort_pending_claim();
                    return (
                        LiveSec2Outcome::Error(wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8),
                        None,
                    );
                };
                let Some(claim_token) =
                    control.board_crypto_mut().try_reserve_sec2_claim(claim_gen)
                else {
                    let err_code =
                        if control.board_crypto().sec2_claim_generation() == Some(claim_gen) {
                            wire::OD_SEC_ERR_BUSY as u8
                        } else {
                            wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
                        };
                    self.pending_claim_gen = None;
                    self.dispatcher.abort_pending_claim();
                    return (LiveSec2Outcome::Error(err_code), None);
                };
                if let Err(err) = commit_claimed_security_config(
                    control,
                    claimed_key.as_array(),
                    session_timeout_s,
                    config_scratch,
                )
                .await
                {
                    // Release reservation on failure only if still current, and discard
                    // confirmation reply so client cannot accept an unpersisted claim.
                    control
                        .board_crypto_mut()
                        .release_sec2_claim_reservation(claim_token);
                    self.pending_claim_gen = None;
                    self.dispatcher.abort_pending_claim();
                    return (LiveSec2Outcome::CommitFailed(err), None);
                }
                control
                    .board_crypto_mut()
                    .consume_sec2_claim_reservation(claim_token);
                self.pending_claim_gen = None;
                self.dispatcher.set_claim_mode(false);
                self.dispatcher.set_auth_key(
                    control.board_crypto().aes_engine(),
                    Some(claimed_key.as_array()),
                    session_timeout_s,
                );
                self.install_keys(session_keys.k_h2d, session_keys.k_d2h, session_keys.sid);
                (
                    LiveSec2Outcome::Claimed {
                        session_timeout_s,
                        k_h2d: session_keys.k_h2d,
                        k_d2h: session_keys.k_d2h,
                    },
                    staged,
                )
            }
            Sec2DispatchOutcome::Authenticated {
                session_timeout_s,
                k_h2d,
                k_d2h,
                sid,
            } => {
                self.install_keys(k_h2d, k_d2h, sid);
                (
                    LiveSec2Outcome::Authenticated {
                        session_timeout_s,
                        k_h2d,
                        k_d2h,
                        sid,
                    },
                    staged,
                )
            }
        }
    }

    /// Handles a decrypted `CMD_SEC_KEY` (`0x0057`) frame inside a live SEC2 session
    /// (`SECURITY_V2.md` §11: `KEY_ROTATE`, `KEY_ROTATE_CONFIRM`, `KEY_UNCLAIM`).
    ///
    /// Persists config changes BEFORE sealing and sending the ACK under the CURRENT
    /// session, then tears down the active session keys on `ROTATE_CONFIRM` or `UNCLAIM`.
    pub async fn handle_key_command<C, E, SendFn>(
        &mut self,
        plain_frame: &[u8],
        busy_for_commit: bool,
        control: &mut C,
        config_scratch: &mut [u8],
        mut send_reply: SendFn,
    ) -> Result<LiveSec2KeyOutcome, E>
    where
        C: DeviceControl,
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
    {
        let sub = plain_frame.get(2).copied().unwrap_or(0);
        let sec_cfg = DeviceSecurityConfig::from_blob(control.current_config());
        let timeout_s = (sec_cfg.session_timeout_ms() / 1000).min(u16::MAX as u64) as u16;

        let mut sealed_buf = [0u8; 48];
        if !sec_cfg.is_locked() || !self.is_active() {
            let mut nack = [0u8; 4];
            let n = encode_sec2_key_nack(sub, wire::OD_SEC_ERR_NOT_CLAIMED as u8, &mut nack);
            if let Some(sn) = self.seal_reply(
                control.board_crypto().aes_engine(),
                &nack[..n],
                &mut sealed_buf,
            ) {
                send_reply(&sealed_buf[..sn]).await?;
            }
            return Ok(LiveSec2KeyOutcome::Replied);
        }

        let req = match decode_sec2_key_request(plain_frame) {
            Ok(req) => req,
            Err((bad_sub, err)) => {
                let mut nack = [0u8; 4];
                let n = encode_sec2_key_nack(bad_sub, err, &mut nack);
                if let Some(sn) = self.seal_reply(
                    control.board_crypto().aes_engine(),
                    &nack[..n],
                    &mut sealed_buf,
                ) {
                    send_reply(&sealed_buf[..sn]).await?;
                }
                return Ok(LiveSec2KeyOutcome::Replied);
            }
        };

        match req {
            Sec2KeyRequest::Rotate => {
                let mut k_new = ZeroizeBytes::<CRYPTO_KEY_LEN>::zeroed();
                if !control
                    .board_crypto_mut()
                    .fill_auth_random(k_new.as_mut_array())
                {
                    let mut nack = [0u8; 4];
                    let n = encode_sec2_key_nack(
                        wire::OD_SEC2_KEY_ROTATE as u8,
                        wire::OD_SEC_ERR_CRYPTO_ERROR as u8,
                        &mut nack,
                    );
                    if let Some(sn) = self.seal_reply(
                        control.board_crypto().aes_engine(),
                        &nack[..n],
                        &mut sealed_buf,
                    ) {
                        send_reply(&sealed_buf[..sn]).await?;
                    }
                    return Ok(LiveSec2KeyOutcome::Replied);
                }
                let mut reply_plain = ZeroizeBytes::<SEC2_KEY_REPLY_MAX_LEN>::zeroed();
                let rn = self
                    .key_dev
                    .stage_rotate(*k_new.as_array(), reply_plain.as_mut_array());
                drop(k_new);
                let sn = self.seal_reply(
                    control.board_crypto().aes_engine(),
                    &reply_plain.as_slice()[..rn],
                    &mut sealed_buf,
                );
                drop(reply_plain);
                if let Some(sn) = sn {
                    send_reply(&sealed_buf[..sn]).await?;
                }
                Ok(LiveSec2KeyOutcome::Replied)
            }
            Sec2KeyRequest::RotateConfirm { tag } => {
                if busy_for_commit {
                    self.key_dev.clear();
                    let mut nack = [0u8; 4];
                    let n = encode_sec2_key_nack(
                        wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
                        wire::OD_SEC_ERR_BUSY as u8,
                        &mut nack,
                    );
                    if let Some(sn) = self.seal_reply(
                        control.board_crypto().aes_engine(),
                        &nack[..n],
                        &mut sealed_buf,
                    ) {
                        send_reply(&sealed_buf[..sn]).await?;
                    }
                    return Ok(LiveSec2KeyOutcome::Replied);
                }
                let uid = self.dispatcher.uid();
                let k_new = match self.key_dev.verify_rotate_confirm_with_engine(
                    control.board_crypto().aes_engine(),
                    &uid,
                    &self.sid,
                    &tag,
                ) {
                    Ok(k) => ZeroizeBytes::new(k),
                    Err(err) => {
                        let mut nack = [0u8; 4];
                        let n = encode_sec2_key_nack(
                            wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
                            err,
                            &mut nack,
                        );
                        if let Some(sn) = self.seal_reply(
                            control.board_crypto().aes_engine(),
                            &nack[..n],
                            &mut sealed_buf,
                        ) {
                            send_reply(&sealed_buf[..sn]).await?;
                        }
                        return Ok(LiveSec2KeyOutcome::Replied);
                    }
                };
                if commit_claimed_security_config(
                    control,
                    k_new.as_array(),
                    timeout_s,
                    config_scratch,
                )
                .await
                .is_err()
                {
                    drop(k_new);
                    let mut nack = [0u8; 4];
                    let n = encode_sec2_key_nack(
                        wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
                        wire::OD_SEC_ERR_STORAGE_ERROR as u8,
                        &mut nack,
                    );
                    if let Some(sn) = self.seal_reply(
                        control.board_crypto().aes_engine(),
                        &nack[..n],
                        &mut sealed_buf,
                    ) {
                        send_reply(&sealed_buf[..sn]).await?;
                    }
                    return Ok(LiveSec2KeyOutcome::Replied);
                }
                // Seal ACK under the CURRENT session BEFORE tearing down session keys.
                let mut ack = [0u8; 3];
                let an = encode_sec2_key_ack(wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8, &mut ack);
                let sn = self.seal_reply(
                    control.board_crypto().aes_engine(),
                    &ack[..an],
                    &mut sealed_buf,
                );
                // Update auth key and tear down current session before awaiting send so
                // even a dropped/failed send leaves the device in the committed post-rotate state.
                self.dispatcher.set_auth_key(
                    control.board_crypto().aes_engine(),
                    Some(k_new.as_array()),
                    timeout_s,
                );
                drop(k_new);
                self.clear_session_keys();
                if let Some(sn) = sn {
                    send_reply(&sealed_buf[..sn]).await?;
                }
                Ok(LiveSec2KeyOutcome::Rotated)
            }
            Sec2KeyRequest::Unclaim => {
                if busy_for_commit {
                    let mut nack = [0u8; 4];
                    let n = encode_sec2_key_nack(
                        wire::OD_SEC2_KEY_UNCLAIM as u8,
                        wire::OD_SEC_ERR_BUSY as u8,
                        &mut nack,
                    );
                    if let Some(sn) = self.seal_reply(
                        control.board_crypto().aes_engine(),
                        &nack[..n],
                        &mut sealed_buf,
                    ) {
                        send_reply(&sealed_buf[..sn]).await?;
                    }
                    return Ok(LiveSec2KeyOutcome::Replied);
                }
                if commit_unclaimed_security_config(control, config_scratch)
                    .await
                    .is_err()
                {
                    let mut nack = [0u8; 4];
                    let n = encode_sec2_key_nack(
                        wire::OD_SEC2_KEY_UNCLAIM as u8,
                        wire::OD_SEC_ERR_STORAGE_ERROR as u8,
                        &mut nack,
                    );
                    if let Some(sn) = self.seal_reply(
                        control.board_crypto().aes_engine(),
                        &nack[..n],
                        &mut sealed_buf,
                    ) {
                        send_reply(&sealed_buf[..sn]).await?;
                    }
                    return Ok(LiveSec2KeyOutcome::Replied);
                }
                // Seal ACK under the CURRENT session BEFORE tearing down session keys.
                let mut ack = [0u8; 3];
                let an = encode_sec2_key_ack(wire::OD_SEC2_KEY_UNCLAIM as u8, &mut ack);
                let sn = self.seal_reply(
                    control.board_crypto().aes_engine(),
                    &ack[..an],
                    &mut sealed_buf,
                );
                self.dispatcher
                    .set_auth_key(control.board_crypto().aes_engine(), None, timeout_s);
                self.dispatcher.set_claim_mode(false);
                self.clear_session_keys();
                if let Some(sn) = sn {
                    send_reply(&sealed_buf[..sn]).await?;
                }
                Ok(LiveSec2KeyOutcome::Unclaimed)
            }
        }
    }

    /// Convenience synchronous-emit wrapper over [`Self::step_fragment`], streaming
    /// the staged logical reply at `frag_max` (handles MTU 23 / 20 B cleanly, `A12`).
    pub async fn handle_fragment<C: DeviceControl, E>(
        &mut self,
        frame: &[u8],
        frag_max: usize,
        busy_for_commit: bool,
        control: &mut C,
        config_scratch: &mut [u8],
        emit: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> LiveSec2Outcome {
        let (outcome, reply) = self
            .step_fragment(frame, busy_for_commit, control, config_scratch)
            .await;
        if let Some(logical) = reply {
            if logical.stream_fragments(frag_max, emit).is_err() {
                return LiveSec2Outcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
            }
        }
        outcome
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use od_proto::crypto::CryptoOpenError;

    /// Fast bounded model check proving that consecutive SEC2 tag-verification failures
    /// do not advance `rx_counter`, reset `bad_tags` on a valid tag, and on the 3rd
    /// mismatched tag trigger teardown and explicitly wipe/zero `session_keys` and counters.
    #[kani::proof]
    #[kani::unwind(18)]
    fn proof_sec2_mismatched_tags_explicitly_zero_session_keys() {
        let uid: [u8; UID_LEN] = kani::any();
        let k_h2d: [u8; CRYPTO_KEY_LEN] = kani::any();
        let k_d2h: [u8; CRYPTO_KEY_LEN] = kani::any();
        kani::assume(k_h2d[0] != 0 || k_d2h[0] != 0);

        let mut sess = LiveSec2Session::new_unclaimed(uid, 0, 60, 64);
        sess.install_keys(k_h2d, k_d2h, [0x5Au8; CRYPTO_KEY_LEN]);
        sess.tx_counter = kani::any();
        assert!(sess.is_active());

        // Sealed H->D frame for CMD_DIRECT_WRITE_START (0x0070, not always-plaintext):
        // [0x00, 0x70][counter:4 LE][payload:2][tag:12] = 20 B.
        let mut frame = [0u8; 20];
        frame[0] = 0x00;
        frame[1] = wire::CMD_DIRECT_WRITE_START as u8;
        frame[2..6].copy_from_slice(&1u32.to_le_bytes());
        let mut plain_out = [0u8; 8];

        // 1st and 2nd mismatched tags: reject without teardown or counter advance; keys stay active.
        let r1 = sess.open_record_with(&frame, &mut plain_out, |_, _, _, _, _| {
            Err::<(), CryptoOpenError<()>>(CryptoOpenError::AuthenticationFailed)
        });
        assert!(
            r1 == Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_INTEGRITY as u8,
                teardown: false,
            }
        );
        assert!(sess.is_active() && sess.bad_tags == 1 && sess.rx_counter == 0);

        let r2 = sess.open_record_with(&frame, &mut plain_out, |_, _, _, _, _| {
            Err::<(), CryptoOpenError<()>>(CryptoOpenError::AuthenticationFailed)
        });
        assert!(
            r2 == Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_INTEGRITY as u8,
                teardown: false,
            }
        );
        assert!(sess.is_active() && sess.bad_tags == 2 && sess.rx_counter == 0);

        // Valid tag resets bad_tags to 0 and advances rx_counter to 1.
        let r_ok = sess.open_record_with(&frame, &mut plain_out, |_, _, _, _, _| {
            Ok::<(), CryptoOpenError<()>>(())
        });
        assert!(r_ok == Sec2UnwrapOutcome::Decrypted { plain_len: 4 });
        assert!(sess.is_active() && sess.bad_tags == 0 && sess.rx_counter == 1);

        // 3 consecutive mismatched tags at counter 2 -> 3rd triggers teardown and wipes keys & counters.
        frame[2..6].copy_from_slice(&2u32.to_le_bytes());
        for expected_bad in 1u8..=2u8 {
            let r = sess.open_record_with(&frame, &mut plain_out, |_, _, _, _, _| {
                Err::<(), CryptoOpenError<()>>(CryptoOpenError::AuthenticationFailed)
            });
            assert!(
                r == Sec2UnwrapOutcome::Rejected {
                    code: wire::OD_SEC_NACK_INTEGRITY as u8,
                    teardown: false,
                }
            );
            assert!(sess.is_active() && sess.bad_tags == expected_bad && sess.rx_counter == 1);
        }

        let r3 = sess.open_record_with(&frame, &mut plain_out, |_, _, _, _, _| {
            Err::<(), CryptoOpenError<()>>(CryptoOpenError::AuthenticationFailed)
        });
        assert!(
            r3 == Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_INTEGRITY as u8,
                teardown: true,
            }
        );
        assert!(!sess.is_active());
        assert!(sess.session_keys().is_none());
        assert!(sess.rx_counter == 0 && sess.tx_counter == 0 && sess.bad_tags == 0);

        // Once wiped, no further sealed record can be decrypted.
        let r_after = sess.open_record_with(&frame, &mut plain_out, |_, _, _, _, _| {
            Ok::<(), CryptoOpenError<()>>(())
        });
        assert!(r_after == Sec2UnwrapOutcome::Plaintext);
        kani::cover!(true, "sec2_mismatched_tags_zero_keys");
    }

    /// Proves `G22` (`R05`): `LiveSec2Session::on_disconnect()` retires and zeroizes both
    /// pending `0x0056` `AUTH_HELLO` handshake state and staged `0x0057` `KEY_ROTATE`
    /// candidates so a delayed `AUTH_FINISH` (even carrying the exact pre-disconnect `tag_c`)
    /// is rejected with `OD_SEC_ERR_BAD_STATE` (`0x02`) while persistent `k_ext` remains
    /// installed for a subsequent reconnect.
    #[kani::proof]
    #[kani::unwind(18)]
    fn proof_sec2_disconnect_retires_pending_auth_and_rotate() {
        struct UnreachableAes;
        impl BlockCipher128 for UnreachableAes {
            fn encrypt_block(&self, _key: &[u8; CRYPTO_KEY_LEN], _block: &mut [u8; 16]) {
                panic!("stale AUTH_FINISH after disconnect must fail before invoking AES");
            }
        }

        let uid: [u8; UID_LEN] = kani::any();
        let k_ext: [u8; CRYPTO_KEY_LEN] = kani::any();
        let k_h2d: [u8; CRYPTO_KEY_LEN] = kani::any();
        let k_d2h: [u8; CRYPTO_KEY_LEN] = kani::any();
        let sid: [u8; CRYPTO_KEY_LEN] = kani::any();
        let tag_c: [u8; 16] = kani::any();
        let tag_d: [u8; 16] = kani::any();
        let k_new: [u8; CRYPTO_KEY_LEN] = kani::any();

        let mut sess = LiveSec2Session::new_unclaimed(uid, 0, 60, 100);
        let mut auth_dev =
            od_crypto_rust::handshake::Sec2AuthDevice::kani_new_with_k_ext(uid, 0, k_ext, 60);
        auth_dev.kani_seed_pending(
            od_crypto_rust::sec2::SessionKeys { k_h2d, k_d2h, sid },
            tag_c,
            tag_d,
        );
        sess.dispatcher.kani_set_auth_device(auth_dev);
        assert!(sess.has_pending_auth());

        // Also stage a 0x0057 KEY_ROTATE candidate.
        let mut rotate_reply = [0u8; SEC2_KEY_REPLY_MAX_LEN];
        let _ = sess.key_dev.stage_rotate(k_new, &mut rotate_reply);
        assert!(sess.has_pending_rotate());

        // Disconnect must retire BOTH pending auth and staged rotation state.
        sess.on_disconnect();
        assert!(!sess.has_pending_auth());
        assert!(!sess.has_pending_rotate());
        assert!(!sess.is_active());
        assert!(sess.session_keys().is_none());

        // Delayed AUTH_FINISH carrying the EXACT pre-disconnect tag_c must be rejected with
        // exact OD_SEC_ERR_BAD_STATE (0x02) (NOT OD_SEC_ERR_NOT_CLAIMED = 0x06) before AES.
        let mut finish_frame = [0u8; 4 + 16];
        finish_frame[0] = 0x00;
        finish_frame[1] = 0x56;
        finish_frame[2] = 0x02;
        finish_frame[3] = 0x80;
        finish_frame[4..20].copy_from_slice(&tag_c);
        let qd = [0u8; POINT_LEN];
        let nd = [0u8; 16];
        let stale = sess.dispatcher.handle_fragment_with_engine(
            &UnreachableAes,
            &finish_frame,
            &qd,
            &nd,
            &k_new,
            &mut |_| Ok([0u8; 32]),
            &mut |_| Ok(()),
        );
        assert!(matches!(stale, Sec2DispatchOutcome::Error(0x02)));
        assert!(!sess.has_pending_auth());
        assert!(!sess.is_active());
        kani::cover!(true, "delayed_auth_finish_rejected_bad_state");
    }
}
