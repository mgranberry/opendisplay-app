//! Unified per-connection device security state machine (`OD-172` / `Refactor R2`).
//!
//! Single authoritative owner for per-connection v1 (`0x0050`) and FW 3.x SEC2
//! (`0x0054`–`0x0056` + SECTION 10) authorization, plaintext allow-list enforcement,
//! ingress unwrapping, egress reply sealing, negotiated payload budgets, and
//! unconditional disconnect zeroization across BLE, TCP, and UDP.
//!
//! # Compile-time boundary
//!
//! Callers cannot forge a [`SealedReply`] from a raw plaintext slice:
//!
//! ```compile_fail
//! use od_device::security::{ReplyProtection, SealedReply};
//!
//! let plain = [0x00u8, 0x70];
//! let _forged = SealedReply {
//!     bytes: &plain,
//!     protection: ReplyProtection::Sec2,
//! };
//! ```
//!
//! Nor can a raw plaintext slice be passed where a [`SealedReply`] is required:
//!
//! ```compile_fail
//! use od_device::security::SealedReply;
//!
//! fn send_protected(_reply: SealedReply<'_>) {}
//!
//! let raw_plain = [0x00u8, 0x70];
//! send_protected(&raw_plain);
//! ```
//!
//! Compiling twin (minting [`SealedReply`] via [`ConnectionSecurity::seal_reply`]):
//!
//! ```
//! use od_device::control::{BoardCrypto, NoopBoardCrypto};
//! use od_device::security::{
//!     ConnectionSecurity, DeviceSecurityConfig, ReplyProtection, SealedReply,
//! };
//!
//! fn send_protected(reply: SealedReply<'_>) -> &[u8] {
//!     reply.as_bytes()
//! }
//!
//! let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
//! let mut out = [0u8; 16];
//! let sealed = sec
//!     .seal_reply(
//!         NoopBoardCrypto.aes_engine(),
//!         ReplyProtection::Plain,
//!         &[0x00, 0x70],
//!         0,
//!         &mut out,
//!     )
//!     .expect("plain seal fits");
//! assert_eq!(send_protected(sealed), &[0x00, 0x70]);
//! ```

use od_proto::budget::ProtectionOverhead;
use od_proto::generated::wire_constants as wire;
#[cfg(feature = "sec2-ecdh")]
use od_proto::response::ResponseEncoder;

use crate::command_dispatch::PreparedReply;
use crate::control::{BlockCipher128, BoardCrypto, DeviceControl};

use super::sec2_dispatch::{
    seal_v1_reply_session, try_open_v1_command_session, v1_plaintext_budget, v1_sealed_fits,
    V1UnwrapOutcome,
};
#[cfg(feature = "sec2-ecdh")]
use super::sec2_live::{
    is_sec2_frame, is_sec2_key_frame, LiveSec2KeyOutcome, LiveSec2Outcome, LiveSec2Session,
    Sec2UnwrapOutcome,
};
#[cfg(feature = "sec2-ecdh")]
use super::transport::dispatch_sec2_transport_frame;
use super::transport::{stream_sealed_config_read, EncryptedConfigReadError};
use super::v1::{CommandAuthGate, DeviceAuthSession, DeviceSecurityConfig};

/// Outbound reply protection mode matching the inbound command's security wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyProtection {
    Plain,
    V1(u16),
    Sec2,
}

impl ReplyProtection {
    /// Returns `true` when the outbound reply must be sealed before transmission.
    #[inline]
    pub const fn is_protected(self) -> bool {
        !matches!(self, Self::Plain)
    }

    /// Wire overhead (in bytes) added to a D->H reply under this protection mode.
    #[inline]
    pub const fn d2h_overhead(self) -> usize {
        match self {
            Self::Plain => 0,
            Self::V1(_) => 31, // 2B cmd + 8B sid + 8B ctr + 1B inner_len + 12B tag
            Self::Sec2 => wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize,
        }
    }

    /// Wire overhead (in bytes) added to an H->D command under this protection mode.
    #[inline]
    pub const fn h2d_overhead(self) -> usize {
        match self {
            Self::Plain => 0,
            Self::V1(_) => 31,
            Self::Sec2 => wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize,
        }
    }

    /// Maximum D->H plaintext bytes that fit inside `wire_cap` after applying this wrapper.
    #[inline]
    pub fn plaintext_budget(self, wire_cap: usize) -> usize {
        match self {
            Self::Plain => wire_cap,
            Self::V1(_) => v1_plaintext_budget(wire_cap),
            Self::Sec2 => wire_cap.saturating_sub(self.d2h_overhead()),
        }
    }

    /// Maximum H->D plaintext bytes that fit inside `wire_cap` after applying this wrapper.
    #[inline]
    pub fn h2d_plaintext_budget(self, wire_cap: usize) -> usize {
        match self {
            Self::Plain => wire_cap,
            Self::V1(_) => v1_plaintext_budget(wire_cap),
            Self::Sec2 => wire_cap.saturating_sub(self.h2d_overhead()),
        }
    }

    /// Returns `true` when sealing `plain_len` D->H bytes under this wrapper fits in `wire_cap`.
    #[inline]
    pub fn sealed_fits(self, plain_len: usize, wire_cap: usize) -> bool {
        match self {
            Self::Plain => plain_len <= wire_cap,
            Self::V1(_) => v1_sealed_fits(plain_len, wire_cap),
            Self::Sec2 => plain_len
                .checked_add(self.d2h_overhead())
                .is_some_and(|n| n <= wire_cap),
        }
    }

    /// Maps this reply protection mode to the checked `od-proto` [`ProtectionOverhead`].
    #[inline]
    pub const fn protection_overhead(self) -> ProtectionOverhead {
        match self {
            Self::Plain => ProtectionOverhead::Plain,
            Self::V1(_) => ProtectionOverhead::Custom(31),
            Self::Sec2 => ProtectionOverhead::Sec2D2h,
        }
    }
}

/// Proof-carrying egress reply slice produced exclusively by [`ConnectionSecurity::seal_reply`].
///
/// The inner slice is private so transport code cannot pass an unsealed plaintext buffer
/// where a protected [`SealedReply`] is required.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SealedReply<'a> {
    bytes: &'a [u8],
    protection: ReplyProtection,
}

impl<'a> SealedReply<'a> {
    /// Returns the wire bytes ready to transmit.
    #[inline]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Returns the protection wrapper applied to this reply.
    #[inline]
    pub const fn protection(&self) -> ReplyProtection {
        self.protection
    }

    /// Returns the wire length in bytes.
    #[inline]
    pub const fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns `true` if the wire slice is empty.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Result of feeding one incoming transport frame through [`ConnectionSecurity::handle_sec2_ingress`].
pub enum ConnectionIngress<'a> {
    /// Frame was a SEC2 handshake fragment or rejected record (already replied to).
    Consumed,
    /// Security violation (e.g. 3 bad tags) requires tearing down the session.
    Teardown,
    /// Frame should be dispatched to the OpenDisplay command handler with `protection`.
    Forward {
        slice: &'a [u8],
        protection: ReplyProtection,
    },
}

/// Unified per-connection security owner combining legacy v1 (`0x0050`) and FW 3.x SEC2
/// (`0x0054`–`0x0056` + SECTION 10) behind one lifecycle boundary.
pub struct ConnectionSecurity {
    auth: DeviceAuthSession,
    #[cfg(feature = "sec2-ecdh")]
    sec2: LiveSec2Session,
    #[cfg(feature = "sec2-ecdh")]
    frag_max: u16,
    #[cfg(feature = "sec2-ecdh")]
    sec2_in_flight: bool,
}

impl ConnectionSecurity {
    /// Creates an unclaimed / v1 connection security instance (used in unit/Kani tests
    /// and transports without an initial claimed SEC2 device key; production transports
    /// initialize from [`Self::new_from_control`] or [`Self::new_with_sec2_params_and_engine`]).
    pub fn new(cfg: DeviceSecurityConfig) -> Self {
        Self {
            auth: DeviceAuthSession::new(cfg),
            #[cfg(feature = "sec2-ecdh")]
            sec2: LiveSec2Session::new_unclaimed([0u8; 8], 0, 30, 100),
            #[cfg(feature = "sec2-ecdh")]
            frag_max: 100,
            #[cfg(feature = "sec2-ecdh")]
            sec2_in_flight: false,
        }
    }

    /// Creates a connection security instance initialized from the active board config
    /// and [`BoardCrypto`] metadata.
    pub fn new_from_control<C: DeviceControl>(control: &C, frag_max: usize) -> Self {
        let cfg = DeviceSecurityConfig::from_blob(control.current_config());
        #[cfg(not(feature = "sec2-ecdh"))]
        let _ = frag_max;
        Self {
            auth: DeviceAuthSession::new(cfg),
            #[cfg(feature = "sec2-ecdh")]
            sec2: LiveSec2Session::new_from_control(control, frag_max),
            #[cfg(feature = "sec2-ecdh")]
            frag_max: frag_max.min(u16::MAX as usize) as u16,
            #[cfg(feature = "sec2-ecdh")]
            sec2_in_flight: false,
        }
    }

    /// Creates a connection security instance with explicit SEC2 parameters constructed
    /// in place (avoiding an extra stack copy of `LiveSec2Session` in async futures)
    /// using an explicit [`BlockCipher128`] engine.
    #[cfg(feature = "sec2-ecdh")]
    pub fn new_with_sec2_params_and_engine(
        aes_engine: &dyn crate::control::BlockCipher128,
        cfg: DeviceSecurityConfig,
        uid: [u8; 8],
        dflags: u8,
        claim_mode: bool,
        frag_max: usize,
    ) -> Self {
        let existing_key = cfg.is_locked().then_some(&cfg.encryption_key);
        let timeout_s = (cfg.session_timeout_ms() / 1000).min(u16::MAX as u64) as u16;
        let mut sec2 = LiveSec2Session::new_with_engine(
            aes_engine,
            uid,
            dflags,
            timeout_s,
            existing_key,
            frag_max,
        );
        sec2.set_claim_mode(claim_mode);
        Self {
            auth: DeviceAuthSession::new(cfg),
            sec2,
            frag_max: frag_max.min(u16::MAX as usize) as u16,
            sec2_in_flight: false,
        }
    }

    /// Returns `true` when device security requires authentication before protected commands.
    #[inline]
    pub fn is_locked(&self) -> bool {
        self.auth.config().is_locked()
    }

    /// Returns `true` when the connection is currently authenticated (v1 or SEC2) and not expired.
    #[inline]
    pub fn is_authenticated(&mut self, now_ms: u64) -> bool {
        self.auth.is_authenticated(now_ms)
    }

    /// Returns `true` when an active SEC2 SECTION 10 session is established.
    #[inline]
    pub fn is_sec2_active(&self) -> bool {
        #[cfg(feature = "sec2-ecdh")]
        {
            self.sec2.is_active()
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            false
        }
    }

    /// Returns `true` when an `AUTH_HELLO` (`0x0056`) handshake is awaiting `AUTH_FINISH`.
    #[inline]
    pub fn has_pending_sec2_auth(&self) -> bool {
        #[cfg(feature = "sec2-ecdh")]
        {
            self.sec2.has_pending_auth()
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            false
        }
    }

    /// Returns `true` when a `KEY_ROTATE` (`0x0057`) candidate is staged awaiting confirmation.
    #[inline]
    pub fn has_pending_sec2_rotate(&self) -> bool {
        #[cfg(feature = "sec2-ecdh")]
        {
            self.sec2.has_pending_rotate()
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            false
        }
    }

    /// Returns `true` if `opcode` is permitted to execute at `now_ms` (either unlocked,
    /// on the plaintext allow-list, or authenticated within TTL).
    #[inline]
    pub fn is_command_allowed(&mut self, opcode: u16, now_ms: u64) -> bool {
        self.auth.check_plaintext_command(opcode, now_ms) == CommandAuthGate::Allowed
    }

    /// Returns `true` when v1 auth, SEC2 keys, or a multi-step SEC2 handshake
    /// is currently active and must be kept alive across datagrams (e.g. UDP).
    #[inline]
    pub fn is_session_busy(&mut self, now_ms: u64) -> bool {
        #[cfg(feature = "sec2-ecdh")]
        let sec2_busy = self.sec2.is_active() || self.sec2_in_flight;
        #[cfg(not(feature = "sec2-ecdh"))]
        let sec2_busy = false;
        self.auth.is_active(now_ms) || sec2_busy
    }

    /// Unconditionally wipes v1 authorization, pending challenges, counters, and any
    /// active SEC2 keys or fragment reassembly buffers on transport disconnect.
    #[inline]
    pub fn on_disconnect(&mut self) {
        self.auth.on_disconnect();
        #[cfg(feature = "sec2-ecdh")]
        {
            self.sec2.on_disconnect();
            self.sec2_in_flight = false;
        }
    }

    /// Accesses the underlying v1 [`DeviceAuthSession`] for `0x0050` challenge/response
    /// and v1 record unwrapping.
    #[inline]
    pub fn auth(&self) -> &DeviceAuthSession {
        &self.auth
    }

    /// Mutably accesses the underlying v1 [`DeviceAuthSession`].
    #[inline]
    pub fn auth_mut(&mut self) -> &mut DeviceAuthSession {
        &mut self.auth
    }

    /// Updates the live SEC2 fragment ceiling (e.g. after BLE ATT MTU negotiation).
    #[inline]
    pub fn set_frag_max(&mut self, frag_max: usize) {
        #[cfg(feature = "sec2-ecdh")]
        {
            self.frag_max = frag_max.min(u16::MAX as usize) as u16;
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = frag_max;
        }
    }

    /// Marks the connection as authenticated via SEC2 at `now_ms`.
    #[inline]
    pub fn mark_sec2_authenticated(&mut self, now_ms: u64) {
        self.auth.mark_sec2_authenticated(now_ms);
    }

    /// Seals `plain_reply` into `out` according to `protection`, returning a typed
    /// [`SealedReply`] or `None` on overflow / crypto / inactive-session error.
    #[inline(never)]
    pub fn seal_reply<'a>(
        &mut self,
        aes: &dyn BlockCipher128,
        protection: ReplyProtection,
        plain_reply: &[u8],
        now_ms: u64,
        out: &'a mut [u8],
    ) -> Option<SealedReply<'a>> {
        let len = match protection {
            ReplyProtection::Plain => {
                if plain_reply.len() > out.len() {
                    return None;
                }
                out[..plain_reply.len()].copy_from_slice(plain_reply);
                plain_reply.len()
            }
            ReplyProtection::V1(op) => {
                seal_v1_reply_session(&mut self.auth, aes, op, plain_reply, now_ms, out)?
            }
            ReplyProtection::Sec2 => {
                #[cfg(feature = "sec2-ecdh")]
                {
                    self.sec2.seal_reply(aes, plain_reply, out)?
                }
                #[cfg(not(feature = "sec2-ecdh"))]
                {
                    let _ = (aes, plain_reply, now_ms, out);
                    return None;
                }
            }
        };
        Some(SealedReply {
            bytes: &out[..len],
            protection,
        })
    }

    /// Seals a [`PreparedReply`] into `out` according to `protection`, enforcing
    /// the distinct prepared -> sealed reply boundary (`OD-169`).
    #[inline]
    pub fn seal_prepared_reply<'a>(
        &mut self,
        aes: &dyn BlockCipher128,
        protection: ReplyProtection,
        prepared: PreparedReply<'_>,
        now_ms: u64,
        out: &'a mut [u8],
    ) -> Option<SealedReply<'a>> {
        self.seal_reply(aes, protection, prepared.as_bytes(), now_ms, out)
    }

    /// Unified per-connection security ingress across BLE, TCP, and UDP (`OD-169` / `OD-172`):
    /// handles SEC2 (`0x0054`–`0x0056` + SECTION 10), v1 auth (`0x0050`), v1 record
    /// unwrapping, and locked-device plaintext allow-list gating in one path.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_ingress<'a, C, E, SendFn>(
        &mut self,
        frame: &'a [u8],
        t_rx: u64,
        busy: bool,
        control: &mut C,
        config_scratch: &mut [u8],
        plain_out: &'a mut [u8; 256],
        mut send_reply: SendFn,
    ) -> Result<ConnectionIngress<'a>, E>
    where
        C: DeviceControl,
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
    {
        let sec2_len: Option<usize> = match self
            .handle_sec2_ingress(
                frame,
                t_rx,
                busy,
                control,
                config_scratch,
                plain_out,
                &mut send_reply,
            )
            .await?
        {
            ConnectionIngress::Consumed => return Ok(ConnectionIngress::Consumed),
            ConnectionIngress::Teardown => return Ok(ConnectionIngress::Teardown),
            ConnectionIngress::Forward {
                slice,
                protection: ReplyProtection::Sec2,
            } => Some(slice.len()),
            ConnectionIngress::Forward { .. } => None,
        };
        if let Some(len) = sec2_len {
            return Ok(ConnectionIngress::Forward {
                slice: &plain_out[..len],
                protection: ReplyProtection::Sec2,
            });
        }

        // Plaintext / v1 auth path (`0x0050` handshake, v1 unwrap, plaintext gate).
        let mut auth_buf = [0u8; 23];
        if let Some(n) = self.auth.dispatch_auth_frame_with_crypto(
            frame,
            t_rx,
            control.board_crypto_mut(),
            &mut auth_buf,
        ) {
            send_reply(&auth_buf[..n]).await?;
            return Ok(ConnectionIngress::Consumed);
        }

        let mut enc_err = [0u8; 3];
        match try_open_v1_command_session(
            &mut self.auth,
            BoardCrypto::aes_engine(control.board_crypto()),
            frame,
            t_rx,
            plain_out,
            &mut enc_err,
        ) {
            V1UnwrapOutcome::Plaintext => {
                let mut auth_reply = [0u8; 3];
                if let Some(n) = self
                    .auth
                    .check_frame_plaintext(frame, t_rx, &mut auth_reply)
                {
                    send_reply(&auth_reply[..n]).await?;
                    return Ok(ConnectionIngress::Consumed);
                }
                if frame.len() >= 2 && frame[0] == 0x00 && u32::from(frame[1]) == wire::CMD_SEC_KEY
                {
                    let sub = frame.get(2).copied().unwrap_or(0);
                    let mut nack = [0u8; 4];
                    let n = od_crypto_rust::handshake::encode_sec2_key_nack(
                        sub,
                        wire::OD_SEC_ERR_NOT_CLAIMED as u8,
                        &mut nack,
                    );
                    send_reply(&nack[..n]).await?;
                    return Ok(ConnectionIngress::Consumed);
                }
                Ok(ConnectionIngress::Forward {
                    slice: frame,
                    protection: ReplyProtection::Plain,
                })
            }
            V1UnwrapOutcome::Decrypted { opcode, plain_len } => {
                if u32::from(opcode) == wire::CMD_SEC_KEY {
                    let sub = plain_out.get(2).copied().unwrap_or(0);
                    let mut nack = [0u8; 4];
                    let n = od_crypto_rust::handshake::encode_sec2_key_nack(
                        sub,
                        wire::OD_SEC_ERR_NOT_CLAIMED as u8,
                        &mut nack,
                    );
                    let mut sealed_nack = [0u8; 48];
                    if let Some(sealed) = self.seal_reply(
                        BoardCrypto::aes_engine(control.board_crypto()),
                        ReplyProtection::V1(opcode),
                        &nack[..n],
                        t_rx,
                        &mut sealed_nack,
                    ) {
                        send_reply(sealed.as_bytes()).await?;
                    }
                    return Ok(ConnectionIngress::Consumed);
                }
                Ok(ConnectionIngress::Forward {
                    slice: &plain_out[..plain_len],
                    protection: ReplyProtection::V1(opcode),
                })
            }
            V1UnwrapOutcome::Rejected { reply_len } => {
                send_reply(&enc_err[..reply_len]).await?;
                Ok(ConnectionIngress::Consumed)
            }
        }
    }

    /// Processes an incoming transport frame for SEC2 (`0x0054`–`0x0056` handshakes and
    /// SECTION 10 record opening), forwarding plaintext or decrypted application frames.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_sec2_ingress<'a, C, E, SendFn>(
        &mut self,
        frame: &'a [u8],
        t_rx: u64,
        busy: bool,
        control: &mut C,
        config_scratch: &mut [u8],
        plain_out: &'a mut [u8; 256],
        mut send_reply: SendFn,
    ) -> Result<ConnectionIngress<'a>, E>
    where
        C: DeviceControl,
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
    {
        #[cfg(feature = "sec2-ecdh")]
        {
            if is_sec2_frame(frame) {
                let outcome = dispatch_sec2_transport_frame(
                    &mut self.sec2,
                    frame,
                    usize::from(self.frag_max),
                    busy,
                    control,
                    config_scratch,
                    send_reply,
                )
                .await?;
                match outcome {
                    LiveSec2Outcome::Claimed { .. } => {
                        self.sec2_in_flight = false;
                        self.auth
                            .set_config(DeviceSecurityConfig::from_blob(control.current_config()));
                        self.auth.mark_sec2_authenticated(t_rx);
                    }
                    LiveSec2Outcome::Authenticated { .. } => {
                        self.sec2_in_flight = false;
                        self.auth.mark_sec2_authenticated(t_rx);
                    }
                    LiveSec2Outcome::NeedMoreFragments | LiveSec2Outcome::Replied => {
                        self.sec2_in_flight = true;
                    }
                    _ => {
                        self.sec2_in_flight = false;
                    }
                }
                return Ok(ConnectionIngress::Consumed);
            }
            if self.sec2.is_active() {
                return match self.sec2.open_record(
                    BoardCrypto::aes_engine(control.board_crypto()),
                    frame,
                    plain_out,
                ) {
                    Sec2UnwrapOutcome::Plaintext => Ok(ConnectionIngress::Forward {
                        slice: frame,
                        protection: ReplyProtection::Plain,
                    }),
                    Sec2UnwrapOutcome::Decrypted { plain_len } => {
                        if is_sec2_key_frame(&plain_out[..plain_len]) {
                            let key_outcome = self
                                .sec2
                                .handle_key_command(
                                    &plain_out[..plain_len],
                                    busy,
                                    control,
                                    config_scratch,
                                    &mut send_reply,
                                )
                                .await?;
                            if matches!(
                                key_outcome,
                                LiveSec2KeyOutcome::Rotated | LiveSec2KeyOutcome::Unclaimed
                            ) {
                                self.auth.set_config(DeviceSecurityConfig::from_blob(
                                    control.current_config(),
                                ));
                                self.sec2_in_flight = false;
                            }
                            return Ok(ConnectionIngress::Consumed);
                        }
                        Ok(ConnectionIngress::Forward {
                            slice: &plain_out[..plain_len],
                            protection: ReplyProtection::Sec2,
                        })
                    }
                    Sec2UnwrapOutcome::Rejected { code, teardown } => {
                        let mut nack = [0u8; 3];
                        let nack_len = ResponseEncoder::encode_nack(
                            wire::CommandOpcode(u16::from(frame.get(1).copied().unwrap_or(0))),
                            &[code],
                            &mut nack,
                        )
                        .unwrap_or(0);
                        let mut sealed_nack = [0u8; 32];
                        if let Some(sn) = self.sec2.seal_reply(
                            BoardCrypto::aes_engine(control.board_crypto()),
                            &nack[..nack_len],
                            &mut sealed_nack,
                        ) {
                            send_reply(&sealed_nack[..sn]).await?;
                        }
                        if teardown {
                            Ok(ConnectionIngress::Teardown)
                        } else {
                            Ok(ConnectionIngress::Consumed)
                        }
                    }
                };
            }
            Ok(ConnectionIngress::Forward {
                slice: frame,
                protection: ReplyProtection::Plain,
            })
        }
        #[cfg(not(feature = "sec2-ecdh"))]
        {
            let _ = (
                t_rx,
                busy,
                control,
                config_scratch,
                plain_out,
                &mut send_reply,
            );
            Ok(ConnectionIngress::Forward {
                slice: frame,
                protection: ReplyProtection::Plain,
            })
        }
    }

    /// Streams multi-chunk `CMD_CONFIG_READ` (`0x0040`) replies across ALL
    /// protection modes (`Plain`, `V1`, `Sec2`), preflighting `wire_cap` for every
    /// chunk before sending any byte and clearing `reboot_flag` ONLY after every
    /// chunk is accepted (`OD-169` / `A9` / `A10`).
    ///
    /// Returns `Ok(Some(chunks_sent))` if `frame` was `CMD_CONFIG_READ`, or
    /// `Ok(None)` for all other commands.
    #[allow(clippy::too_many_arguments)]
    pub async fn try_stream_config_read<C, E, SendFn>(
        &mut self,
        protection: ReplyProtection,
        wire_cap: usize,
        frame: &[u8],
        t_rx: u64,
        control: &mut C,
        send_reply: SendFn,
    ) -> Result<Option<u16>, EncryptedConfigReadError<E>>
    where
        C: DeviceControl,
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
    {
        if frame.len() != 2 || frame[0] != 0x00 || u32::from(frame[1]) != wire::CMD_CONFIG_READ {
            return Ok(None);
        }
        let blob = control.current_config();
        let aes = BoardCrypto::aes_engine(control.board_crypto());
        let chunks_sent = stream_sealed_config_read(
            blob,
            |plain_len| protection.sealed_fits(plain_len, wire_cap),
            |plain, sealed_buf| {
                self.seal_reply(aes, protection, plain, t_rx, sealed_buf)
                    .map(|s| s.len())
            },
            send_reply,
        )
        .await?;
        control.clear_reboot_flag();
        Ok(Some(chunks_sent))
    }
}

/// Bounded reply staging buffer used while a synchronous/borrowed dispatcher holds
/// `&mut control` (<= 2 replies of <= 64 B each) for protected (`V1` or `Sec2`) sessions.
pub struct SealedReplyStaging {
    slots: [[u8; 64]; 2],
    lens: [usize; 2],
    count: usize,
}

impl Default for SealedReplyStaging {
    fn default() -> Self {
        Self::new()
    }
}

impl SealedReplyStaging {
    #[inline]
    pub const fn new() -> Self {
        Self {
            slots: [[0u8; 64]; 2],
            lens: [0; 2],
            count: 0,
        }
    }

    /// Stages one plaintext reply (`<= 64 B`). Returns `false` if slots or length exceeded.
    #[inline]
    pub fn push(&mut self, reply: &[u8]) -> bool {
        if self.count >= self.slots.len() || reply.len() > self.slots[0].len() {
            return false;
        }
        self.slots[self.count][..reply.len()].copy_from_slice(reply);
        self.lens[self.count] = reply.len();
        self.count += 1;
        true
    }

    /// Seals and sends every staged reply under `protection` (`V1` or `Sec2`).
    #[inline(never)]
    pub async fn flush_protected<E, SendFn>(
        &self,
        sec: &mut ConnectionSecurity,
        aes: &dyn BlockCipher128,
        protection: ReplyProtection,
        now_ms: u64,
        mut send_reply: SendFn,
    ) -> Result<(), EncryptedConfigReadError<E>>
    where
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), E>,
    {
        // Staged replies are capped at 64 B; 64 + 31 B max v1 overhead = 95 B <= 96 B.
        let mut sealed_buf = [0u8; 96];
        for i in 0..self.count {
            let plain = &self.slots[i][..self.lens[i]];
            let Some(sealed) = sec.seal_reply(aes, protection, plain, now_ms, &mut sealed_buf)
            else {
                return Err(EncryptedConfigReadError::CapacityOrSeal);
            };
            send_reply(sealed.as_bytes())
                .await
                .map_err(EncryptedConfigReadError::Send)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_reply_staging_enforces_slot_and_length_limits() {
        let mut buf = SealedReplyStaging::new();
        assert!(buf.push(&[0x00, 0x70]));
        assert!(buf.push(&[0xAA; 64]));
        #[cfg(feature = "sec2-ecdh")]
        {
            assert!(!buf.push(&[0x01]));
            let mut buf2 = SealedReplyStaging::new();
            assert!(!buf2.push(&[0xBB; 65]));
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves `ConnectionSecurity` plaintext allow-list enforcement while locked,
    /// uniform `session_timeout_seconds.max(60)` TTL expiry, 5-failure 30 s rate-limit
    /// cooldown without `u8` wraparound bypass, and unconditional `on_disconnect()` wipe.
    #[kani::proof]
    fn proof_connection_security_allowlist_ttl_ratelimit_and_disconnect() {
        let rewrite_allowed: bool = kani::any();
        let timeout_cfg: u16 = kani::any();
        let flags = if rewrite_allowed { 0x01 } else { 0x00 };
        let cfg = DeviceSecurityConfig {
            encryption_enabled: true,
            encryption_key: [0x42; 16],
            session_timeout_seconds: timeout_cfg,
            flags,
            reset_pin: 0xFF,
        };
        let mut sec = ConnectionSecurity::new(cfg);
        assert!(sec.is_locked());

        // 1. Plaintext allow-list while unauthenticated.
        let opcode: u16 = kani::any();
        let now_ms: u64 = kani::any();
        kani::assume(now_ms < u64::MAX - 100_000_000);
        let expected_allowed = super::super::v1::is_always_plaintext_opcode(opcode)
            || (rewrite_allowed
                && matches!(
                    u32::from(opcode),
                    wire::CMD_CONFIG_WRITE | wire::CMD_CONFIG_CHUNK
                ));
        assert!(sec.is_command_allowed(opcode, now_ms) == expected_allowed);

        // 2. Uniform TTL expiry (`session_timeout_ms()`) after SEC2 auth.
        let effective_ttl_ms = sec.auth().config().session_timeout_ms();
        sec.mark_sec2_authenticated(now_ms);
        assert!(sec.is_authenticated(now_ms));
        assert!(sec.is_command_allowed(opcode, now_ms));
        assert!(sec.is_authenticated(now_ms + effective_ttl_ms - 1));
        assert!(!sec.is_authenticated(now_ms + effective_ttl_ms));

        // 3. Unconditional wipe on disconnect.
        sec.mark_sec2_authenticated(now_ms);
        assert!(sec.is_authenticated(now_ms));
        sec.on_disconnect();
        assert!(!sec.is_authenticated(now_ms));
        assert!(sec.is_command_allowed(opcode, now_ms) == expected_allowed);

        // 4. Rate-limit saturation: 5 failures enforce 30_000 ms cooldown without u8 wraparound.
        for _ in 0..4 {
            assert!(!sec.auth_mut().record_auth_failure(now_ms));
        }
        assert!(sec.auth_mut().record_auth_failure(now_ms));
        assert!(sec.auth().is_rate_limited(now_ms));
        assert!(sec.auth().is_rate_limited(now_ms + 29_999));
        assert!(!sec.auth().is_rate_limited(now_ms + 30_000));
        // Additional failure during lockout must not clear rate limit.
        let _ = sec.auth_mut().record_auth_failure(now_ms + 1_000);
        assert!(sec.auth().is_rate_limited(now_ms + 1_000));

        kani::cover!(rewrite_allowed && expected_allowed);
        kani::cover!(!rewrite_allowed && !expected_allowed);
    }

    /// Proves negotiated `FrameBudget` / `ReplyProtection` conservation: sealed H2D and D2H
    /// frames never exceed `wire_cap` across `Plain`, `V1`, and `Sec2`.
    #[kani::proof]
    fn proof_connection_security_frame_budget_conservation() {
        let mode: u8 = kani::any();
        kani::assume(mode < 3);
        let prot = match mode {
            0 => ReplyProtection::Plain,
            1 => ReplyProtection::V1(kani::any()),
            _ => ReplyProtection::Sec2,
        };
        let wire_cap: usize = kani::any();
        kani::assume(wire_cap <= 4094);

        let d2h_plain = prot.plaintext_budget(wire_cap);
        let h2d_plain = prot.h2d_plaintext_budget(wire_cap);

        if wire_cap >= prot.d2h_overhead() {
            assert!(d2h_plain + prot.d2h_overhead() == wire_cap);
            assert!(prot.sealed_fits(d2h_plain, wire_cap));
            assert!(!prot.sealed_fits(d2h_plain + 1, wire_cap));
        } else {
            assert!(d2h_plain == 0);
            assert!(!prot.sealed_fits(0, wire_cap));
        }

        if wire_cap >= prot.h2d_overhead() {
            assert!(h2d_plain + prot.h2d_overhead() == wire_cap);
        } else {
            assert!(h2d_plain == 0);
        }

        kani::cover!(mode == 0 && wire_cap == 244);
        kani::cover!(mode == 1 && wire_cap == 244);
        kani::cover!(mode == 2 && wire_cap == 244);
    }
}
