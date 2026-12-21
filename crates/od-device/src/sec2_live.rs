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
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use od_proto::crypto::CRYPTO_KEY_LEN;
use od_proto::generated::wire_constants as wire;

use crate::control::DeviceControl;
use crate::sec2_dispatch::{
    commit_claimed_security_config, Sec2CommitError, Sec2DispatchOutcome, Sec2SessionDispatcher,
};
use crate::security::DeviceSecurityConfig;

const SINGLE_REPLY_CAP: usize = SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN;

/// Returns `true` when `frame` is a SEC2 `0x0055` (`CMD_SEC_CLAIM`) or `0x0056`
/// (`CMD_SEC_AUTH`) wire fragment.
#[inline]
pub fn is_sec2_frame(frame: &[u8]) -> bool {
    frame.len() >= 2
        && frame[0] == 0x00
        && matches!(
            u32::from(frame[1]),
            wire::CMD_SEC_CLAIM | wire::CMD_SEC_AUTH
        )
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
            frag_buf[0] = 0x00;
            frag_buf[1] = self.cmd_lo;
            frag_buf[2] = self.sub_op;
            let mut flags = (idx as u8) & 0x3F;
            if idx + 1 < total_frags {
                flags |= 0x80; // MORE
            }
            frag_buf[3] = flags;
            frag_buf[4..4 + slice.len()].copy_from_slice(slice);
            send(&frag_buf[..4 + slice.len()]).await?;
        }
        Ok(())
    }
}

/// Per-connection live SEC2 session owning its fragment reassembler, claim/auth
/// state machines, and active ECDH session keys (zeroized on drop / disconnect).
pub struct LiveSec2Session {
    dispatcher: Sec2SessionDispatcher,
    session_keys: Option<([u8; CRYPTO_KEY_LEN], [u8; CRYPTO_KEY_LEN])>,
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
        self.clear_session_keys();
    }

    fn clear_session_keys(&mut self) {
        if let Some((mut h2d, mut d2h)) = self.session_keys.take() {
            h2d.fill(0);
            d2h.fill(0);
        }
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
        if !is_sec2_frame(frame) {
            return (LiveSec2Outcome::Unhandled, None);
        }
        if busy_for_commit && u32::from(frame[1]) == wire::CMD_SEC_CLAIM {
            return (
                LiveSec2Outcome::Error(wire::OD_SEC_ERR_BAD_STATE as u8),
                None,
            );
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
                if let Err(err) = commit_claimed_security_config(
                    control,
                    &claimed_key,
                    session_timeout_s,
                    config_scratch,
                )
                .await
                {
                    // Discard confirmation reply so client cannot accept an unpersisted claim.
                    return (LiveSec2Outcome::CommitFailed(err), None);
                }
                self.session_keys = Some((session_keys.k_h2d, session_keys.k_d2h));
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
                self.session_keys = Some((k_h2d, k_d2h));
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
