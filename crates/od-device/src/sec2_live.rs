//! Live FW 3.x SEC2 (`0x0055` claiming / `0x0056` auth) session wrapper backed by
//! real P-256 ECDH ([`od_crypto_rust::sec2::ecdh::EphemeralKeyPair`]) and durable
//! [`commit_claimed_security_config`] persistence (`OD-29` / `A1`).
//!
//! Gated behind the `sec2-ecdh` feature so targets that do not enable SEC2 pay
//! zero code-size or stack cost.

use od_crypto_rust::handshake::{Sec2ClaimOutcome, SEC2_FRAG_HDR_LEN, SEC2_MAX_BODY_LEN};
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
        let clamped_frag = frag_max.min(SEC2_FRAG_HDR_LEN + SEC2_MAX_BODY_LEN);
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

    /// Handles one incoming SEC2 (`0x0055` / `0x0056`) wire fragment using live
    /// P-256 ECDH via [`EphemeralKeyPair`] and commits completed claims durably
    /// through [`commit_claimed_security_config`].
    pub async fn handle_fragment<C: DeviceControl, E>(
        &mut self,
        frame: &[u8],
        control: &mut C,
        config_scratch: &mut [u8],
        mut emit: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> LiveSec2Outcome {
        if !is_sec2_frame(frame) {
            return LiveSec2Outcome::Unhandled;
        }
        let mut rng = FnRandomSource(|dest: &mut [u8]| control.fill_auth_random(dest));
        let Ok(keypair) = EphemeralKeyPair::generate(&mut rng) else {
            return LiveSec2Outcome::RngUnavailable;
        };
        let qd: [u8; POINT_LEN] = keypair.public_xy();
        let mut nd = [0u8; 16];
        let mut k_new = [0u8; CRYPTO_KEY_LEN];
        if rng.fill_random(&mut nd).is_err() || rng.fill_random(&mut k_new).is_err() {
            return LiveSec2Outcome::RngUnavailable;
        }
        // Keep derived keys in a small local backend purely to reuse Sec2SessionDispatcher.
        let mut key_capture =
            RustCryptoBackend::<FnRandomSource<_>, 4>::new(FnRandomSource(|dest: &mut [u8]| {
                dest.fill(0);
                false
            }));
        // Buffer outbound fragments so a failed durable claim commit discards the
        // CONFIRM success reply instead of letting the client accept it (A1).
        let mut out_bufs = [[0u8; 102]; 4];
        let mut out_lens = [0usize; 4];
        let mut out_count = 0usize;
        let outcome = self.dispatcher.handle_fragment(
            &mut key_capture,
            frame,
            qd,
            nd,
            k_new,
            |peer_xy| keypair.agree(peer_xy).map_err(|_| ()),
            |frag| {
                if out_count >= out_bufs.len() || frag.len() > out_bufs[0].len() {
                    return Err(());
                }
                out_bufs[out_count][..frag.len()].copy_from_slice(frag);
                out_lens[out_count] = frag.len();
                out_count += 1;
                Ok(())
            },
        );
        match outcome {
            Sec2DispatchOutcome::Unhandled => LiveSec2Outcome::Unhandled,
            Sec2DispatchOutcome::NeedMoreFragments => LiveSec2Outcome::NeedMoreFragments,
            Sec2DispatchOutcome::Replied => {
                for i in 0..out_count {
                    if emit(&out_bufs[i][..out_lens[i]]).is_err() {
                        return LiveSec2Outcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                    }
                }
                LiveSec2Outcome::Replied
            }
            Sec2DispatchOutcome::Error(code) => LiveSec2Outcome::Error(code),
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
                    // Discard confirmation fragments so client cannot accept an unpersisted claim.
                    return LiveSec2Outcome::CommitFailed(err);
                }
                for i in 0..out_count {
                    if emit(&out_bufs[i][..out_lens[i]]).is_err() {
                        return LiveSec2Outcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                    }
                }
                self.session_keys = Some((session_keys.k_h2d, session_keys.k_d2h));
                LiveSec2Outcome::Claimed {
                    session_timeout_s,
                    k_h2d: session_keys.k_h2d,
                    k_d2h: session_keys.k_d2h,
                }
            }
            Sec2DispatchOutcome::Authenticated {
                session_timeout_s,
                k_h2d,
                k_d2h,
            } => {
                for i in 0..out_count {
                    if emit(&out_bufs[i][..out_lens[i]]).is_err() {
                        return LiveSec2Outcome::Error(wire::OD_SEC_ERR_CRYPTO_ERROR as u8);
                    }
                }
                self.session_keys = Some((k_h2d, k_d2h));
                LiveSec2Outcome::Authenticated {
                    session_timeout_s,
                    k_h2d,
                    k_d2h,
                }
            }
        }
    }
}
