//! Live FW 3.x SEC2 (`0x0055` claiming / `0x0056` auth) session wrapper backed by
//! real P-256 ECDH ([`od_crypto_rust::sec2::ecdh::EphemeralKeyPair`]) and durable
//! [`commit_claimed_security_config`] persistence (`OD-29` / `A1` / `A12` / `A13`).
//!
//! Gated behind the `sec2-ecdh` feature so targets that do not enable SEC2 pay
//! zero code-size or stack cost.

use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2ClaimOutcome, SEC2_FRAG_HDR_LEN, SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
use od_crypto_rust::sec2::{POINT_LEN, UID_LEN};
use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, RandomSource, RustCryptoBackend};
use od_proto::crypto::{sec2_nonce, CryptoOpenError, CRYPTO_KEY_LEN, CRYPTO_TAG_LEN};
use od_proto::generated::wire_constants as wire;

use super::sec2_dispatch::{
    commit_claimed_security_config, Sec2CommitError, Sec2DispatchOutcome, Sec2SessionDispatcher,
};
use super::v1::{is_always_plaintext_opcode, DeviceSecurityConfig};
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
    let mut flags = 0u8;
    if control.sec2_claim_mode() {
        flags |= wire::OD_SEC2_SFLAG_CLAIM_MODE as u8;
    }
    if session_active {
        flags |= wire::OD_SEC2_SFLAG_SESSION_ACTIVE as u8;
    }
    if sec_cfg.is_locked() && !sec_cfg.rewrite_allowed() {
        flags |= wire::OD_SEC2_SFLAG_CONFIG_LOCKED as u8;
    }
    let window_s = if control.sec2_claim_mode() {
        control.sec2_claim_window_s()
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
    out[7..15].copy_from_slice(&control.sec2_uid());
    out[15..17].copy_from_slice(&timeout_s.to_le_bytes());
    out[17] = control.sec2_dflags();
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
    body: [u8; SEC2_MAX_BODY_LEN],
    body_len: usize,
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
            &self.body[..self.body_len],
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
        let body = &self.body[..self.body_len];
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
/// state machines, and active ECDH session keys (zeroized on drop / disconnect).
pub struct LiveSec2Session {
    dispatcher: Sec2SessionDispatcher,
    session_keys: Option<([u8; CRYPTO_KEY_LEN], [u8; CRYPTO_KEY_LEN])>,
    rx_counter: u32,
    tx_counter: u32,
    bad_tags: u8,
    pending_claim_gen: Option<u32>,
}

impl Drop for LiveSec2Session {
    fn drop(&mut self) {
        self.clear_session_keys();
    }
}

impl LiveSec2Session {
    /// Creates a new live SEC2 session with the given device identity, flags,
    /// default session timeout, optional claimed device key, and fragment ceiling.
    pub fn new(
        uid: [u8; UID_LEN],
        dflags: u8,
        session_timeout_s: u16,
        existing_k_dev: Option<&[u8; CRYPTO_KEY_LEN]>,
        frag_max: usize,
    ) -> Self {
        let clamped_frag = frag_max.min(SINGLE_REPLY_CAP);
        Self {
            dispatcher: Sec2SessionDispatcher::new(
                uid,
                dflags,
                session_timeout_s,
                existing_k_dev,
                clamped_frag,
            ),
            session_keys: None,
            rx_counter: 0,
            tx_counter: 0,
            bad_tags: 0,
            pending_claim_gen: None,
        }
    }

    /// Creates a new live SEC2 session configured from `control`.
    pub fn new_from_control<C: DeviceControl>(control: &C, frag_max: usize) -> Self {
        let sec_cfg = DeviceSecurityConfig::from_blob(control.current_config());
        let existing_key = sec_cfg.is_locked().then_some(&sec_cfg.encryption_key);
        let timeout_s = (sec_cfg.session_timeout_ms() / 1000).min(u16::MAX as u64) as u16;
        let mut sess = Self::new(
            control.sec2_uid(),
            control.sec2_dflags(),
            timeout_s,
            existing_key,
            frag_max,
        );
        sess.set_claim_mode(control.sec2_claim_mode());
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

    /// Clears all in-flight fragments, claim state, and session keys on disconnect.
    pub fn on_disconnect(&mut self) {
        self.dispatcher.on_disconnect();
        self.pending_claim_gen = None;
        self.clear_session_keys();
    }

    fn clear_session_keys(&mut self) {
        if let Some((mut h2d, mut d2h)) = self.session_keys.take() {
            h2d.fill(0);
            d2h.fill(0);
        }
        self.rx_counter = 0;
        self.tx_counter = 0;
        self.bad_tags = 0;
    }

    fn install_keys(&mut self, k_h2d: [u8; CRYPTO_KEY_LEN], k_d2h: [u8; CRYPTO_KEY_LEN]) {
        self.session_keys = Some((k_h2d, k_d2h));
        self.rx_counter = 0;
        self.tx_counter = 0;
        self.bad_tags = 0;
    }

    /// Unwraps an incoming SEC2 H->D sealed application record (`SECTION 10`):
    /// `[cmd_hi][cmd_lo][ctr:4 LE][C][T:12]`, `aad = [0x02, cmd_hi, cmd_lo]`.
    pub fn open_record(
        &mut self,
        aes: &dyn BlockCipher128,
        frame: &[u8],
        plain_out: &mut [u8],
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
        let overhead = wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize;
        if frame.len() < overhead {
            return Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_RECORD as u8,
                teardown: false,
            };
        }
        let ctr = u32::from_le_bytes([frame[2], frame[3], frame[4], frame[5]]);
        if ctr == 0 || ctr == u32::MAX || ctr <= self.rx_counter {
            return Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_REPLAY as u8,
                teardown: false,
            };
        }
        let payload_len = frame.len() - overhead;
        if 2 + payload_len > plain_out.len() {
            return Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_RECORD as u8,
                teardown: false,
            };
        }
        plain_out[0] = frame[0];
        plain_out[1] = frame[1];
        plain_out[2..2 + payload_len].copy_from_slice(&frame[6..6 + payload_len]);
        let tag: [u8; CRYPTO_TAG_LEN] = frame[frame.len() - CRYPTO_TAG_LEN..]
            .try_into()
            .expect("12-byte tag");
        let nonce = sec2_nonce(false, ctr);
        let aad = [wire::OD_SEC2_VERSION as u8, frame[0], frame[1]];
        match ccm_open_in_place(
            &aes,
            &k_h2d,
            &nonce,
            &aad,
            &mut plain_out[2..2 + payload_len],
            &tag,
        ) {
            Ok(()) => {
                self.rx_counter = ctr;
                self.bad_tags = 0;
                Sec2UnwrapOutcome::Decrypted {
                    plain_len: 2 + payload_len,
                }
            }
            Err(CryptoOpenError::AuthenticationFailed) => {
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
            Err(CryptoOpenError::Backend(_)) => Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_RECORD as u8,
                teardown: false,
            },
        }
    }

    /// Seals a D->H application response frame (`[status][cmd_echo][data...]`) into
    /// `[0xE5][ctr:4 LE][C][T:12]`, `aad = [0x02, 0xE5]` (`SECTION 10`).
    pub fn seal_reply(
        &mut self,
        aes: &dyn BlockCipher128,
        plain_reply: &[u8],
        out: &mut [u8],
    ) -> Option<usize> {
        let (_, k_d2h) = self.session_keys?;
        let overhead = wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize;
        let total = plain_reply.len().checked_add(overhead)?;
        if out.len() < total {
            return None;
        }
        let next_ctr = self.tx_counter.checked_add(1)?;
        if next_ctr == u32::MAX {
            return None;
        }
        out[0] = wire::OD_SEC2_SEALED_STATUS as u8;
        out[1..5].copy_from_slice(&next_ctr.to_le_bytes());
        out[5..5 + plain_reply.len()].copy_from_slice(plain_reply);
        let nonce = sec2_nonce(true, next_ctr);
        let aad = [
            wire::OD_SEC2_VERSION as u8,
            wire::OD_SEC2_SEALED_STATUS as u8,
        ];
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        ccm_seal_in_place(
            &aes,
            &k_d2h,
            &nonce,
            &aad,
            &mut out[5..5 + plain_reply.len()],
            &mut tag,
        )
        .ok()?;
        out[5 + plain_reply.len()..total].copy_from_slice(&tag);
        self.tx_counter = next_ctr;
        Some(total)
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
                    let Some(live_gen) = control.sec2_claim_generation() else {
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
                    let live_gen = control.sec2_claim_generation();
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
        let mut rng = FnRandomSource(|dest: &mut [u8]| control.fill_auth_random(dest));
        let Ok(keypair) = EphemeralKeyPair::generate(&mut rng) else {
            return (LiveSec2Outcome::RngUnavailable, None);
        };
        let qd: [u8; POINT_LEN] = keypair.public_xy();
        let mut nd = [0u8; 16];
        let mut k_new = [0u8; CRYPTO_KEY_LEN];
        if rng.fill_random(&mut nd).is_err() || rng.fill_random(&mut k_new).is_err() {
            return (LiveSec2Outcome::RngUnavailable, None);
        }
        let mut key_capture =
            RustCryptoBackend::<FnRandomSource<_>, 4>::new(FnRandomSource(|dest: &mut [u8]| {
                dest.fill(0);
                false
            }));
        // Stage one unfragmented logical reply (`SINGLE_REPLY_CAP`), then stream at the
        // live negotiated `frag_max` so MTU 23 (20 B -> 6 fragments) works cleanly (`A12`).
        self.dispatcher.set_frag_max(SINGLE_REPLY_CAP);
        let mut staged: Option<Sec2LogicalReply> = None;
        let outcome = self.dispatcher.handle_fragment(
            &mut key_capture,
            frame,
            qd,
            nd,
            k_new,
            |peer_xy| keypair.agree(peer_xy).map_err(|_| ()),
            |frag| {
                if frag.len() < SEC2_FRAG_HDR_LEN
                    || frag.len() - SEC2_FRAG_HDR_LEN > SEC2_MAX_BODY_LEN
                {
                    return Err(());
                }
                let mut body = [0u8; SEC2_MAX_BODY_LEN];
                let body_len = frag.len() - SEC2_FRAG_HDR_LEN;
                body[..body_len].copy_from_slice(&frag[SEC2_FRAG_HDR_LEN..]);
                staged = Some(Sec2LogicalReply {
                    cmd_lo: frag[1],
                    sub_op: frag[2],
                    body,
                    body_len,
                });
                Ok(())
            },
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
                let Some(claim_gen) = self.pending_claim_gen else {
                    self.dispatcher.abort_pending_claim();
                    return (
                        LiveSec2Outcome::Error(wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8),
                        None,
                    );
                };
                let Some(claim_token) = control.try_reserve_sec2_claim(claim_gen) else {
                    let err_code = if control.sec2_claim_generation() == Some(claim_gen) {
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
                    &claimed_key,
                    session_timeout_s,
                    config_scratch,
                )
                .await
                {
                    // Release reservation on failure only if still current, and discard
                    // confirmation reply so client cannot accept an unpersisted claim.
                    control.release_sec2_claim_reservation(claim_token);
                    self.pending_claim_gen = None;
                    self.dispatcher.abort_pending_claim();
                    return (LiveSec2Outcome::CommitFailed(err), None);
                }
                control.consume_sec2_claim_reservation(claim_token);
                self.pending_claim_gen = None;
                self.dispatcher.set_claim_mode(false);
                self.install_keys(session_keys.k_h2d, session_keys.k_d2h);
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
            } => {
                self.install_keys(k_h2d, k_d2h);
                (
                    LiveSec2Outcome::Authenticated {
                        session_timeout_s,
                        k_h2d,
                        k_d2h,
                    },
                    staged,
                )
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
