//! Device-side authentication, session authorization, and `SecurityConfig` (`0x27`) policy (`OD-29`).
//!
//! Pure `no_std`, allocation-free state machine shared across BLE, TCP, and UDP transports:
//! - Parses `SecurityConfig` (`0x27`) flags (`REWRITE_ALLOWED`, `SHOW_KEY_ON_SCREEN`,
//!   `NO_RESET_PATTERN`) and session timeout.
//! - Implements v1 `0x0050` two-step challenge/response mutual authentication using
//!   [`od_crypto_rust::v1`] and [`od_proto::crypto::CryptoBackend`].
//! - Enforces the plaintext allow-list (`0x0043` `READ_IDENT`, `0x0044` `READ_MSD`,
//!   `0x0050` `AUTHENTICATE`, `0x0055`/`0x0056` SEC2 handshake, plus `rewrite_allowed`
//!   recovery config writes), rejects unauthorized mutations with `RESP_AUTH_REQUIRED` (`0xFE`),
//!   and isolates authorization strictly per connection via [`DeviceAuthSession::on_disconnect`].

use core::fmt;

use od_crypto_rust::{ct_eq, v1, BlockCipher128, SoftwareAes128};
use od_proto::config::FlexEnvelope;
use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, KeySlot, CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN,
};
use od_proto::generated::tlv_schema::SecurityConfig;
use od_proto::generated::wire_constants as wire;

/// `SecurityConfig.flags` bit 0: allow plaintext `CMD_WRITE_CONFIG` recovery writes while locked.
pub const SECURITY_FLAG_REWRITE_ALLOWED: u8 = 1 << 0;
/// `SecurityConfig.flags` bit 1: display device key on normal boot screen and `/l/` QR payload.
pub const SECURITY_FLAG_SHOW_KEY_ON_SCREEN: u8 = 1 << 1;
/// `SecurityConfig.flags` bit 6: disable 5-power-cycle factory reset pattern.
pub const SECURITY_FLAG_NO_RESET_PATTERN: u8 = 1 << 6;

/// Default session timeout when `SecurityConfig.session_timeout_seconds == 0` (10 minutes).
pub const DEFAULT_SESSION_TIMEOUT_SECS: u16 = 600;
/// Minimum enforced session timeout (60 seconds per `SECURITY_V2.md`).
pub const MIN_SESSION_TIMEOUT_SECS: u16 = 60;
/// Maximum consecutive failed auth attempts before returning `AUTH_STATUS_RATE_LIMIT`.
pub const MAX_AUTH_FAILURES: u8 = 5;
/// Rate-limit cooldown window in milliseconds (30 seconds).
pub const AUTH_RATE_LIMIT_WINDOW_MS: u64 = 30_000;
/// Challenge validity window in milliseconds (30 seconds).
pub const AUTH_CHALLENGE_TTL_MS: u64 = 30_000;

/// Key slot holding the active v1 session key inside [`CryptoBackend`].
pub const V1_SESSION_KEY_SLOT: KeySlot = KeySlot(0);

/// Parsed `SecurityConfig` (`0x27`) policy extracted from the device TLV blob.
#[derive(Clone)]
pub struct DeviceSecurityConfig {
    pub encryption_enabled: bool,
    pub encryption_key: [u8; CRYPTO_KEY_LEN],
    pub session_timeout_seconds: u16,
    pub flags: u8,
    pub reset_pin: u8,
}

impl fmt::Debug for DeviceSecurityConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceSecurityConfig")
            .field("encryption_enabled", &self.encryption_enabled)
            .field("encryption_key", &"<redacted>")
            .field("session_timeout_seconds", &self.session_timeout_seconds)
            .field("flags", &self.flags)
            .field("reset_pin", &self.reset_pin)
            .finish()
    }
}

impl Default for DeviceSecurityConfig {
    fn default() -> Self {
        Self {
            encryption_enabled: false,
            encryption_key: [0u8; CRYPTO_KEY_LEN],
            session_timeout_seconds: DEFAULT_SESSION_TIMEOUT_SECS,
            flags: 0,
            reset_pin: 0xFF,
        }
    }
}

impl DeviceSecurityConfig {
    /// Extracts `SecurityConfig` (`0x27`) from a Flex TLV config blob, or returns defaults if absent.
    pub fn from_blob(blob: &[u8]) -> Self {
        let Ok(env) = FlexEnvelope::parse(blob) else {
            return Self::default();
        };
        let Ok(Some(sec)) = env.tlvs().get::<SecurityConfig>() else {
            return Self::default();
        };
        let raw_timeout = sec.session_timeout_seconds();
        let session_timeout_seconds = if raw_timeout == 0 {
            DEFAULT_SESSION_TIMEOUT_SECS
        } else {
            raw_timeout.max(MIN_SESSION_TIMEOUT_SECS)
        };
        Self {
            encryption_enabled: sec.encryption_enabled() != 0,
            encryption_key: *sec.encryption_key(),
            session_timeout_seconds,
            flags: sec.flags(),
            reset_pin: sec.reset_pin(),
        }
    }

    /// Returns `true` when encryption is active and a non-zero key is configured.
    pub fn is_locked(&self) -> bool {
        self.encryption_enabled && self.encryption_key.iter().any(|&b| b != 0)
    }

    /// Returns `true` when plaintext recovery config writes are permitted (`flags` bit 0).
    pub const fn rewrite_allowed(&self) -> bool {
        (self.flags & SECURITY_FLAG_REWRITE_ALLOWED) != 0
    }

    /// Returns `true` when `SHOW_KEY_ON_SCREEN` (`flags` bit 1) is set.
    pub const fn show_key_on_screen(&self) -> bool {
        (self.flags & SECURITY_FLAG_SHOW_KEY_ON_SCREEN) != 0
    }

    /// Returns the 16-byte key to display on the boot screen / `/l/` QR code and dump
    /// over serial when locked with `SHOW_KEY_ON_SCREEN` enabled.
    pub fn boot_display_key(&self) -> Option<[u8; CRYPTO_KEY_LEN]> {
        if self.is_locked() && self.show_key_on_screen() {
            Some(self.encryption_key)
        } else {
            None
        }
    }

    /// Session timeout duration in milliseconds (enforcing [`MIN_SESSION_TIMEOUT_SECS`]).
    pub const fn session_timeout_ms(&self) -> u64 {
        let secs = if self.session_timeout_seconds < MIN_SESSION_TIMEOUT_SECS {
            MIN_SESSION_TIMEOUT_SECS
        } else {
            self.session_timeout_seconds
        };
        (secs as u64) * 1000
    }
}

/// Outcome of handling an incoming `CMD_AUTHENTICATE` (`0x0050`) frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthStepOutcome {
    /// Step 1 issued a challenge; reply written to `out[..len]`.
    ChallengeIssued(usize),
    /// Step 2 succeeded; session is now authenticated and `session_key` must be installed
    /// into [`V1_SESSION_KEY_SLOT`]; reply written to `out[..len]`.
    Authenticated {
        reply_len: usize,
        session_key: [u8; CRYPTO_KEY_LEN],
    },
    /// Auth was rejected (not configured, bad MAC, rate-limited, or malformed); reply written.
    Rejected(usize),
}

/// Result of checking whether a plaintext command opcode is authorized right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandAuthGate {
    /// Command is allowed to execute.
    Allowed,
    /// Command is blocked; caller must reply with `RESP_AUTH_REQUIRED` (`0xFE`).
    AuthRequired,
}

/// Errors returned when unwrapping a v1 encrypted command frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncryptedFrameError<E> {
    NotAuthenticated,
    MalformedFrame,
    ReplayCounter,
    IntegrityFailure,
    Backend(E),
}

#[derive(Clone, Copy)]
struct PendingChallenge {
    server_nonce: [u8; 16],
    issued_ms: u64,
}

/// Per-connection authentication and replay-protection state (`OD-29`, `OD-102`).
pub struct DeviceAuthSession {
    config: DeviceSecurityConfig,
    device_id: [u8; 4],
    pending: Option<PendingChallenge>,
    authenticated: bool,
    session_id: [u8; 8],
    v1_session_key: Option<[u8; CRYPTO_KEY_LEN]>,
    expires_ms: u64,
    last_rx_counter: u64,
    tx_counter: u64,
    failed_attempts: u8,
    rate_limit_until_ms: u64,
}

pub use od_proto::crypto::is_always_plaintext_opcode;

impl DeviceAuthSession {
    /// Creates a new unauthenticated session bound to `config`.
    pub fn new(config: DeviceSecurityConfig) -> Self {
        Self {
            config,
            device_id: v1::V1_DEFAULT_DEVICE_ID,
            pending: None,
            authenticated: false,
            session_id: [0u8; 8],
            v1_session_key: None,
            expires_ms: 0,
            last_rx_counter: 0,
            tx_counter: 0,
            failed_attempts: 0,
            rate_limit_until_ms: 0,
        }
    }

    /// Returns the active [`DeviceSecurityConfig`].
    pub fn config(&self) -> &DeviceSecurityConfig {
        &self.config
    }

    /// Replaces the security config (e.g. after a config write) and drops any live session.
    pub fn set_config(&mut self, config: DeviceSecurityConfig) {
        self.config = config;
        self.on_disconnect();
    }

    /// Marks this connection as authenticated by an active SEC2 (`0x0055`/`0x0056`)
    /// session so decrypted SEC2 application commands pass the v1 plaintext gate.
    pub fn mark_sec2_authenticated(&mut self, now_ms: u64) {
        self.authenticated = true;
        self.v1_session_key = None;
        self.expires_ms = now_ms.saturating_add(self.config.session_timeout_ms());
    }

    /// Returns `true` while authentication attempts are blocked by the 30 s cooldown window.
    #[inline]
    pub fn is_rate_limited(&self, now_ms: u64) -> bool {
        now_ms < self.rate_limit_until_ms
    }

    /// Records one failed authentication attempt at `now_ms`, returning `true` when the
    /// 5-failure cooldown window (`AUTH_RATE_LIMIT_WINDOW_MS`) trips.
    pub(crate) fn record_auth_failure(&mut self, now_ms: u64) -> bool {
        self.failed_attempts = self.failed_attempts.saturating_add(1);
        if self.failed_attempts >= MAX_AUTH_FAILURES {
            self.failed_attempts = 0;
            self.rate_limit_until_ms = now_ms.saturating_add(AUTH_RATE_LIMIT_WINDOW_MS);
            true
        } else {
            false
        }
    }

    /// Revokes session authorization on transport disconnect so the next connection
    /// generation never inherits prior auth state (`OD-102`).
    pub fn on_disconnect(&mut self) {
        self.pending = None;
        self.authenticated = false;
        self.session_id = [0u8; 8];
        self.v1_session_key = None;
        self.expires_ms = 0;
        self.last_rx_counter = 0;
        self.tx_counter = 0;
    }

    /// Returns `true` iff this connection currently holds a non-expired authenticated session.
    pub fn is_authenticated(&mut self, now_ms: u64) -> bool {
        if self.authenticated && now_ms >= self.expires_ms {
            self.authenticated = false;
            self.session_id = [0u8; 8];
            self.v1_session_key = None;
            self.last_rx_counter = 0;
            self.tx_counter = 0;
        }
        self.authenticated
    }

    /// Returns the active v1 session key when authenticated and not expired.
    pub fn v1_session_key(&mut self, now_ms: u64) -> Option<[u8; CRYPTO_KEY_LEN]> {
        if self.is_authenticated(now_ms) {
            self.v1_session_key
        } else {
            None
        }
    }

    /// Returns `true` while either an authenticated session or a non-expired pending
    /// challenge is active on this connection (`A2`).
    pub fn is_active(&mut self, now_ms: u64) -> bool {
        if let Some(pending) = self.pending {
            if now_ms.saturating_sub(pending.issued_ms) > AUTH_CHALLENGE_TTL_MS {
                self.pending = None;
            }
        }
        self.is_authenticated(now_ms) || self.pending.is_some()
    }

    /// Checks whether a plaintext command with 16-bit `opcode` is permitted at `now_ms`.
    pub fn check_plaintext_command(&mut self, opcode: u16, now_ms: u64) -> CommandAuthGate {
        if !self.config.is_locked() {
            return CommandAuthGate::Allowed;
        }
        // Always-plaintext discovery, version, telemetry, and authentication opcodes.
        if is_always_plaintext_opcode(opcode) {
            return CommandAuthGate::Allowed;
        }
        // Recovery config write bypass when `rewrite_allowed` (0x27 flags bit 0) is set.
        if self.config.rewrite_allowed()
            && matches!(
                u32::from(opcode),
                wire::CMD_CONFIG_WRITE | wire::CMD_CONFIG_CHUNK
            )
        {
            return CommandAuthGate::Allowed;
        }
        if self.is_authenticated(now_ms) {
            CommandAuthGate::Allowed
        } else {
            CommandAuthGate::AuthRequired
        }
    }

    /// Gates an incoming plaintext command frame (`[cmd_hi, cmd_lo, ...]`).
    ///
    /// Returns `None` if the command is allowed to proceed, or `Some(3)` after writing
    /// `[RESP_ACK (0x00), cmd_lo, RESP_AUTH_REQUIRED (0xFE)]` into `reply_out` (matching
    /// upstream OpenDisplay / `py-opendisplay` and `specs/opendisplay.qnt`, decoded by
    /// `od_proto::response::ResponseDecoder` as `Response::AuthRequired`).
    pub fn check_frame_plaintext(
        &mut self,
        frame: &[u8],
        now_ms: u64,
        reply_out: &mut [u8; 3],
    ) -> Option<usize> {
        if !self.config.is_locked() || frame.len() < 2 {
            return None;
        }
        let opcode = u16::from_be_bytes([frame[0], frame[1]]);
        match self.check_plaintext_command(opcode, now_ms) {
            CommandAuthGate::Allowed => None,
            CommandAuthGate::AuthRequired => {
                reply_out[0] = wire::RESP_ACK as u8;
                reply_out[1] = frame[1];
                reply_out[2] = wire::RESP_AUTH_REQUIRED as u8;
                Some(3)
            }
        }
    }

    /// Encodes a 3-byte `[RESP_ACK (0x00), cmd_lo, 0xFF]` integrity-failure reply
    /// (decoded by `od_proto::response::ResponseDecoder` as `Response::IntegrityFailure`).
    pub const fn encode_integrity_failure(opcode: u16, out: &mut [u8; 3]) -> usize {
        out[0] = wire::RESP_ACK as u8;
        out[1] = (opcode & 0xFF) as u8;
        out[2] = 0xFF;
        3
    }

    /// Dispatches a `CMD_AUTHENTICATE` (`0x0050`) frame through the shared session
    /// handler using the board's injected [`crate::control::BoardCrypto`] (hardware TRNG
    /// + hardware AES-128 when available) (`OD-184`).
    pub fn dispatch_auth_frame_with_crypto<C: crate::control::BoardCrypto + ?Sized>(
        &mut self,
        frame: &[u8],
        now_ms: u64,
        crypto: &mut C,
        out: &mut [u8; 23],
    ) -> Option<usize> {
        if frame.len() < 2
            || frame[0] != (wire::CMD_AUTHENTICATE >> 8) as u8
            || frame[1] != (wire::CMD_AUTHENTICATE & 0xFF) as u8
        {
            return None;
        }
        let payload = &frame[2..];
        let outcome = if payload.is_empty() {
            // Step 1: only needs hardware TRNG, never AES.
            self.handle_authenticate_with_rng_and_engine(
                &SoftwareAes128,
                |dest| crypto.fill_auth_random(dest),
                payload,
                now_ms,
                out,
            )
        } else {
            // Step 2: executes v1 KDF / CMAC / ECB over the board's BlockCipher128.
            self.handle_authenticate_with_rng_and_engine(
                crypto.aes_engine(),
                |_| false,
                payload,
                now_ms,
                out,
            )
        };
        match outcome {
            AuthStepOutcome::ChallengeIssued(n)
            | AuthStepOutcome::Rejected(n)
            | AuthStepOutcome::Authenticated { reply_len: n, .. } => Some(n),
        }
    }

    /// Dispatches a `CMD_AUTHENTICATE` (`0x0050`) frame through the shared session
    /// handler used by BLE, TCP, and UDP (`A1`).
    ///
    /// Returns `Some(reply_len)` when `frame` is an auth command and a reply was
    /// written into `out`, or `None` if `frame` should proceed to normal dispatch.
    pub fn dispatch_auth_frame(
        &mut self,
        frame: &[u8],
        now_ms: u64,
        fill_random: impl FnOnce(&mut [u8]) -> bool,
        out: &mut [u8; 23],
    ) -> Option<usize> {
        if frame.len() < 2
            || frame[0] != (wire::CMD_AUTHENTICATE >> 8) as u8
            || frame[1] != (wire::CMD_AUTHENTICATE & 0xFF) as u8
        {
            return None;
        }
        let outcome = self.handle_authenticate_with_rng_and_engine(
            &SoftwareAes128,
            fill_random,
            &frame[2..],
            now_ms,
            out,
        );
        match outcome {
            AuthStepOutcome::ChallengeIssued(n)
            | AuthStepOutcome::Rejected(n)
            | AuthStepOutcome::Authenticated { reply_len: n, .. } => Some(n),
        }
    }

    /// Handles a `CMD_AUTHENTICATE` (`0x0050`) payload using the supplied [`BlockCipher128`].
    pub fn handle_authenticate_with_engine<B: CryptoBackend, A: BlockCipher128 + ?Sized>(
        &mut self,
        backend: &mut B,
        engine: &A,
        payload: &[u8],
        now_ms: u64,
        out: &mut [u8],
    ) -> Result<AuthStepOutcome, B::Error> {
        let mut rng_err = None;
        let outcome = self.handle_authenticate_with_rng_and_engine(
            engine,
            |dest| match backend.fill_random(dest) {
                Ok(()) => true,
                Err(e) => {
                    rng_err = Some(e);
                    false
                }
            },
            payload,
            now_ms,
            out,
        );
        if let Some(e) = rng_err {
            return Err(e);
        }
        Ok(outcome)
    }

    /// Handles a `CMD_AUTHENTICATE` (`0x0050`) payload (everything after the 2-byte opcode).
    ///
    /// - Empty payload (`len == 0`): Step 1 — issues a 16-byte random server nonce + 4-byte device ID.
    /// - 32-byte payload (`client_nonce[16] || challenge_response[16]`): Step 2 — verifies MAC,
    ///   derives session key + session ID, and returns the 16-byte mutual-auth server proof.
    pub fn handle_authenticate<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        payload: &[u8],
        now_ms: u64,
        out: &mut [u8],
    ) -> Result<AuthStepOutcome, B::Error> {
        self.handle_authenticate_with_engine(backend, &SoftwareAes128, payload, now_ms, out)
    }

    fn handle_authenticate_with_rng_and_engine<A: BlockCipher128 + ?Sized>(
        &mut self,
        engine: &A,
        fill_random: impl FnOnce(&mut [u8]) -> bool,
        payload: &[u8],
        now_ms: u64,
        out: &mut [u8],
    ) -> AuthStepOutcome {
        let cmd_hi = (wire::CMD_AUTHENTICATE >> 8) as u8;
        let cmd_lo = (wire::CMD_AUTHENTICATE & 0xFF) as u8;

        if !self.config.is_locked() {
            return AuthStepOutcome::Rejected(write_auth_status(
                out,
                cmd_hi,
                cmd_lo,
                wire::AUTH_STATUS_NOT_CONFIG as u8,
            ));
        }

        if now_ms < self.rate_limit_until_ms {
            return AuthStepOutcome::Rejected(write_auth_status(
                out,
                cmd_hi,
                cmd_lo,
                wire::AUTH_STATUS_RATE_LIMIT as u8,
            ));
        }

        // Step 1: Challenge request (empty payload).
        if payload.is_empty() {
            if out.len() < 23 {
                return AuthStepOutcome::Rejected(write_auth_status(
                    out,
                    cmd_hi,
                    cmd_lo,
                    wire::AUTH_STATUS_ERROR as u8,
                ));
            }
            let mut server_nonce = [0u8; 16];
            if !fill_random(&mut server_nonce) {
                return AuthStepOutcome::Rejected(write_auth_status(
                    out,
                    cmd_hi,
                    cmd_lo,
                    wire::AUTH_STATUS_ERROR as u8,
                ));
            }
            self.pending = Some(PendingChallenge {
                server_nonce,
                issued_ms: now_ms,
            });
            out[0] = cmd_hi;
            out[1] = cmd_lo;
            out[2] = wire::AUTH_STATUS_CHALLENGE as u8;
            out[3..19].copy_from_slice(&server_nonce);
            out[19..23].copy_from_slice(&self.device_id);
            return AuthStepOutcome::ChallengeIssued(23);
        }

        // Step 2: Challenge response (`client_nonce[16] || mac[16]`).
        if payload.len() != 32 || out.len() < 19 {
            self.pending = None;
            return AuthStepOutcome::Rejected(write_auth_status(
                out,
                cmd_hi,
                cmd_lo,
                wire::AUTH_STATUS_FAILED as u8,
            ));
        }

        let Some(pending) = self.pending.take() else {
            return AuthStepOutcome::Rejected(write_auth_status(
                out,
                cmd_hi,
                cmd_lo,
                wire::AUTH_STATUS_FAILED as u8,
            ));
        };

        if now_ms.saturating_sub(pending.issued_ms) > AUTH_CHALLENGE_TTL_MS {
            return AuthStepOutcome::Rejected(write_auth_status(
                out,
                cmd_hi,
                cmd_lo,
                wire::AUTH_STATUS_FAILED as u8,
            ));
        }

        let client_nonce: [u8; 16] = payload[0..16].try_into().expect("16-byte client nonce");
        let received_mac = &payload[16..32];
        let expected_mac = v1::challenge_response_with_engine(
            engine,
            &self.config.encryption_key,
            &pending.server_nonce,
            &client_nonce,
            &self.device_id,
        );

        if !ct_eq(received_mac, &expected_mac) {
            let status = if self.record_auth_failure(now_ms) {
                wire::AUTH_STATUS_RATE_LIMIT as u8
            } else {
                wire::AUTH_STATUS_FAILED as u8
            };
            return AuthStepOutcome::Rejected(write_auth_status(out, cmd_hi, cmd_lo, status));
        }

        let session_key = v1::derive_session_key_with_engine(
            engine,
            &self.config.encryption_key,
            &client_nonce,
            &pending.server_nonce,
            &self.device_id,
        );
        let session_id = v1::derive_session_id_with_engine(
            engine,
            &session_key,
            &client_nonce,
            &pending.server_nonce,
        );
        let server_proof = v1::server_proof_with_engine(
            engine,
            &session_key,
            &pending.server_nonce,
            &client_nonce,
            &self.device_id,
        );

        self.failed_attempts = 0;
        self.authenticated = true;
        self.session_id = session_id;
        self.v1_session_key = Some(session_key);
        self.expires_ms = now_ms.saturating_add(self.config.session_timeout_ms());
        self.last_rx_counter = 0;
        self.tx_counter = 0;

        out[0] = cmd_hi;
        out[1] = cmd_lo;
        out[2] = wire::AUTH_STATUS_SUCCESS as u8;
        out[3..19].copy_from_slice(&server_proof);
        AuthStepOutcome::Authenticated {
            reply_len: 19,
            session_key,
        }
    }

    /// Decrypts and authenticates a v1 encrypted command frame:
    /// `[cmd:2][nonce_full:16][ciphertext][tag:12]` where plaintext is `[len:1][payload]`.
    ///
    /// Returns `(opcode, payload_len)` with decrypted payload written into `out_payload[..payload_len]`.
    pub fn open_v1_command<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        frame: &[u8],
        now_ms: u64,
        out_payload: &mut [u8],
    ) -> Result<(u16, usize), EncryptedFrameError<B::Error>> {
        if !self.is_authenticated(now_ms) {
            return Err(EncryptedFrameError::NotAuthenticated);
        }
        let min_len = 2 + 16 + 1 + CRYPTO_TAG_LEN;
        if frame.len() < min_len {
            return Err(EncryptedFrameError::MalformedFrame);
        }
        let nonce_full = &frame[2..18];
        if !ct_eq(&nonce_full[0..8], &self.session_id) {
            return Err(EncryptedFrameError::IntegrityFailure);
        }
        let counter = u64::from_be_bytes(nonce_full[8..16].try_into().expect("8-byte counter"));
        if counter == 0 || counter <= self.last_rx_counter {
            return Err(EncryptedFrameError::ReplayCounter);
        }

        let ct_len = frame.len() - 18 - CRYPTO_TAG_LEN;
        if ct_len > out_payload.len() {
            return Err(EncryptedFrameError::MalformedFrame);
        }
        let buf = &mut out_payload[..ct_len];
        buf.copy_from_slice(&frame[18..18 + ct_len]);
        let ccm_nonce: [u8; CRYPTO_NONCE_LEN] =
            nonce_full[3..16].try_into().expect("13-byte nonce");
        let tag: [u8; CRYPTO_TAG_LEN] = frame[frame.len() - CRYPTO_TAG_LEN..]
            .try_into()
            .expect("12-byte tag");
        let aad = &frame[0..2];

        match backend.open_in_place(V1_SESSION_KEY_SLOT, &ccm_nonce, aad, buf, &tag) {
            Ok(()) => {}
            Err(CryptoOpenError::AuthenticationFailed) => {
                return Err(EncryptedFrameError::IntegrityFailure);
            }
            Err(CryptoOpenError::Backend(e)) => {
                return Err(EncryptedFrameError::Backend(e));
            }
        }

        let payload_len = usize::from(buf[0]);
        if 1 + payload_len > ct_len {
            return Err(EncryptedFrameError::MalformedFrame);
        }
        // Shift payload down by 1 byte to strip the leading length prefix.
        out_payload.copy_within(1..1 + payload_len, 0);
        self.last_rx_counter = counter;
        let opcode = u16::from_be_bytes([frame[0], frame[1]]);
        Ok((opcode, payload_len))
    }

    /// Encrypts a v1 response payload into `out`:
    /// `[cmd:2][nonce_full:16][ciphertext([len:1][payload])][tag:12]`.
    pub fn seal_v1_response<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        opcode: u16,
        payload: &[u8],
        now_ms: u64,
        out: &mut [u8],
    ) -> Result<usize, EncryptedFrameError<B::Error>> {
        if !self.is_authenticated(now_ms) {
            return Err(EncryptedFrameError::NotAuthenticated);
        }
        if payload.len() > u8::MAX as usize {
            return Err(EncryptedFrameError::MalformedFrame);
        }
        let total_len = 2 + 16 + 1 + payload.len() + CRYPTO_TAG_LEN;
        if out.len() < total_len {
            return Err(EncryptedFrameError::MalformedFrame);
        }
        let next_ctr = self
            .tx_counter
            .checked_add(1)
            .ok_or(EncryptedFrameError::ReplayCounter)?;

        let cmd_bytes = opcode.to_be_bytes();
        out[0..2].copy_from_slice(&cmd_bytes);
        out[2..10].copy_from_slice(&self.session_id);
        out[10..18].copy_from_slice(&next_ctr.to_be_bytes());
        out[18] = payload.len() as u8;
        out[19..19 + payload.len()].copy_from_slice(payload);

        let ccm_nonce: [u8; CRYPTO_NONCE_LEN] = out[5..18].try_into().expect("13-byte nonce");
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        backend
            .seal_in_place(
                V1_SESSION_KEY_SLOT,
                &ccm_nonce,
                &cmd_bytes,
                &mut out[18..19 + payload.len()],
                &mut tag,
            )
            .map_err(EncryptedFrameError::Backend)?;
        out[19 + payload.len()..total_len].copy_from_slice(&tag);
        self.tx_counter = next_ctr;
        Ok(total_len)
    }
}

fn write_auth_status(out: &mut [u8], cmd_hi: u8, cmd_lo: u8, status: u8) -> usize {
    if out.len() < 3 {
        return 0;
    }
    out[0] = cmd_hi;
    out[1] = cmd_lo;
    out[2] = status;
    3
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_crypto_rust::{RandomSource, RustCryptoBackend};

    struct SeqRng(u8);
    impl RandomSource for SeqRng {
        type Error = ();
        fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
            for b in dest.iter_mut() {
                *b = self.0;
                self.0 = self.0.wrapping_add(1);
            }
            Ok(())
        }
    }

    fn locked_config(flags: u8, timeout_s: u16) -> DeviceSecurityConfig {
        DeviceSecurityConfig {
            encryption_enabled: true,
            encryption_key: [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ],
            session_timeout_seconds: timeout_s,
            flags,
            reset_pin: 0xFF,
        }
    }

    #[test]
    fn locked_tag_blocks_mutations_allows_bypass_and_rewrite_recovery() {
        let mut sess = DeviceAuthSession::new(locked_config(0, 120));
        assert_eq!(
            sess.check_plaintext_command(wire::CMD_READ_IDENT as u16, 10),
            CommandAuthGate::Allowed
        );
        assert_eq!(
            sess.check_plaintext_command(wire::CMD_AUTHENTICATE as u16, 10),
            CommandAuthGate::Allowed
        );
        assert_eq!(
            sess.check_plaintext_command(wire::CMD_DIRECT_WRITE_START as u16, 10),
            CommandAuthGate::AuthRequired
        );
        assert_eq!(
            sess.check_plaintext_command(wire::CMD_CONFIG_WRITE as u16, 10),
            CommandAuthGate::AuthRequired
        );

        // With `rewrite_allowed` (bit 0), plaintext recovery config write is permitted.
        let mut rec = DeviceAuthSession::new(locked_config(SECURITY_FLAG_REWRITE_ALLOWED, 120));
        assert_eq!(
            rec.check_plaintext_command(wire::CMD_CONFIG_WRITE as u16, 10),
            CommandAuthGate::Allowed
        );
        assert_eq!(
            rec.check_plaintext_command(wire::CMD_DIRECT_WRITE_START as u16, 10),
            CommandAuthGate::AuthRequired
        );
    }

    #[test]
    fn two_step_auth_succeeds_rejects_bad_mac_expires_and_isolates_disconnect() {
        let cfg = locked_config(SECURITY_FLAG_SHOW_KEY_ON_SCREEN, 60);
        assert_eq!(cfg.boot_display_key(), Some(cfg.encryption_key));
        let key = cfg.encryption_key;

        let mut sess = DeviceAuthSession::new(cfg);
        let mut backend = RustCryptoBackend::<_, 2>::new(SeqRng(0xA0));
        let mut out = [0u8; 64];

        // Step 1: Challenge.
        let AuthStepOutcome::ChallengeIssued(len) = sess
            .handle_authenticate(&mut backend, &[], 1_000, &mut out)
            .unwrap()
        else {
            panic!("expected challenge");
        };
        assert_eq!(len, 23);
        let server_nonce: [u8; 16] = out[3..19].try_into().unwrap();
        let dev_id: [u8; 4] = out[19..23].try_into().unwrap();

        // Step 2 with bad MAC must fail and keep session locked.
        let client_nonce = [0x55u8; 16];
        let mut bad_payload = [0u8; 32];
        bad_payload[..16].copy_from_slice(&client_nonce);
        bad_payload[16..].fill(0xFF);
        let AuthStepOutcome::Rejected(rlen) = sess
            .handle_authenticate(&mut backend, &bad_payload, 1_100, &mut out)
            .unwrap()
        else {
            panic!("expected rejection");
        };
        assert_eq!(rlen, 3);
        assert_eq!(out[2], wire::AUTH_STATUS_FAILED as u8);
        assert!(!sess.is_authenticated(1_100));

        // Re-issue Step 1 and complete Step 2 with valid MAC.
        let AuthStepOutcome::ChallengeIssued(_) = sess
            .handle_authenticate(&mut backend, &[], 2_000, &mut out)
            .unwrap()
        else {
            panic!("expected challenge");
        };
        let server_nonce2: [u8; 16] = out[3..19].try_into().unwrap();
        assert_ne!(server_nonce, server_nonce2);
        let mac = v1::challenge_response(&key, &server_nonce2, &client_nonce, &dev_id);
        let mut good_payload = [0u8; 32];
        good_payload[..16].copy_from_slice(&client_nonce);
        good_payload[16..].copy_from_slice(&mac);

        let AuthStepOutcome::Authenticated {
            reply_len,
            session_key,
        } = sess
            .handle_authenticate(&mut backend, &good_payload, 2_100, &mut out)
            .unwrap()
        else {
            panic!("expected authenticated");
        };
        assert_eq!(reply_len, 19);
        assert_eq!(out[2], wire::AUTH_STATUS_SUCCESS as u8);
        let expected_proof = v1::server_proof(&session_key, &server_nonce2, &client_nonce, &dev_id);
        assert_eq!(&out[3..19], &expected_proof);
        assert!(sess.is_authenticated(2_100));
        backend
            .set_key::<()>(V1_SESSION_KEY_SLOT, session_key)
            .unwrap();

        // Encrypted command round-trip + replay rejection.
        let mut wire_frame = [0u8; 64];
        let flen = sess
            .seal_v1_response(&mut backend, 0x0070, b"ok", 2_200, &mut wire_frame)
            .unwrap();
        let mut plain = [0u8; 32];
        let (op, plen) = sess
            .open_v1_command(&mut backend, &wire_frame[..flen], 2_200, &mut plain)
            .unwrap();
        assert_eq!(op, 0x0070);
        assert_eq!(&plain[..plen], b"ok");
        assert_eq!(
            sess.open_v1_command(&mut backend, &wire_frame[..flen], 2_200, &mut plain),
            Err(EncryptedFrameError::ReplayCounter)
        );

        // Expiry revokes session.
        assert!(!sess.is_authenticated(2_100 + 60_000));

        // Disconnect revokes session immediately.
        sess.on_disconnect();
        assert!(!sess.is_authenticated(2_200));
    }

    #[test]
    fn quint_authorization_transcript_replay_and_v1_client_roundtrip() {
        use od_crypto_rust::handshake::{V1AuthClient, V1SessionState};
        use od_proto::generated::wire_constants::CommandOpcode;
        use od_proto::response::{Response, ResponseDecoder, SessionPhase};

        let cfg = locked_config(0, 60);
        let key = cfg.encryption_key;
        let mut dev_session = DeviceAuthSession::new(cfg);
        let mut dev_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x30));
        let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x80));

        // 1. Locked tag rejects unauthenticated pipe start with [0x00, cmd_lo, 0xFE] AuthRequired.
        let pipe_start = [0x00, wire::CMD_PIPE_WRITE_START as u8, 0, 0];
        let mut gate_reply = [0u8; 3];
        let n = dev_session
            .check_frame_plaintext(&pipe_start, 1_000, &mut gate_reply)
            .expect("locked tag must reject unauthenticated pipe start");
        assert_eq!(
            &gate_reply[..n],
            &[
                wire::RESP_ACK as u8,
                wire::CMD_PIPE_WRITE_START as u8,
                wire::RESP_AUTH_REQUIRED as u8
            ]
        );
        assert_eq!(
            ResponseDecoder::decode(
                CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
                SessionPhase::Reply,
                &gate_reply[..n],
            ),
            Ok(Response::AuthRequired {
                opcode: CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
            })
        );

        // Distinct from 0xFF IntegrityFailure.
        let mut integrity_reply = [0u8; 3];
        let in_len = DeviceAuthSession::encode_integrity_failure(
            wire::CMD_PIPE_WRITE_START as u16,
            &mut integrity_reply,
        );
        assert_eq!(
            ResponseDecoder::decode(
                CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
                SessionPhase::Reply,
                &integrity_reply[..in_len],
            ),
            Ok(Response::IntegrityFailure {
                opcode: CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
            })
        );

        // 2. Quint `challenge` + `finishAuth(wrong)` leaves session unauthenticated.
        let mut req1 = [0u8; 4];
        let req1_len = V1AuthClient::encode_challenge_request(&mut req1).unwrap();
        let mut chal_reply = [0u8; 32];
        let AuthStepOutcome::ChallengeIssued(chal_len) = dev_session
            .handle_authenticate(&mut dev_backend, &req1[2..req1_len], 1_000, &mut chal_reply)
            .unwrap()
        else {
            panic!("expected challenge");
        };

        let mut bad_cli = V1AuthClient::new([0xFFu8; 16]);
        let mut bad_req2 = [0u8; 40];
        let bad_req2_len = bad_cli
            .handle_challenge(&mut cli_backend, &chal_reply[..chal_len], &mut bad_req2)
            .unwrap();
        let mut reject_reply = [0u8; 32];
        let AuthStepOutcome::Rejected(rej_len) = dev_session
            .handle_authenticate(
                &mut dev_backend,
                &bad_req2[2..bad_req2_len],
                1_100,
                &mut reject_reply,
            )
            .unwrap()
        else {
            panic!("wrong key must be rejected");
        };
        assert_eq!(
            ResponseDecoder::decode(
                CommandOpcode(wire::CMD_AUTHENTICATE as u16),
                SessionPhase::AuthProof,
                &reject_reply[..rej_len],
            ),
            Ok(Response::AuthStatus(wire::AUTH_STATUS_FAILED as u8))
        );
        assert!(dev_session
            .check_frame_plaintext(&pipe_start, 1_101, &mut gate_reply)
            .is_some());

        // 3. Quint `challenge` + `finishAuth(right)` authorizes pipe start.
        let AuthStepOutcome::ChallengeIssued(chal_len) = dev_session
            .handle_authenticate(&mut dev_backend, &[], 2_000, &mut chal_reply)
            .unwrap()
        else {
            panic!("expected challenge");
        };
        let mut cli = V1AuthClient::new(key);
        let mut req2 = [0u8; 40];
        let req2_len = cli
            .handle_challenge(&mut cli_backend, &chal_reply[..chal_len], &mut req2)
            .unwrap();
        let mut proof_reply = [0u8; 32];
        let AuthStepOutcome::Authenticated {
            reply_len,
            session_key,
        } = dev_session
            .handle_authenticate(
                &mut dev_backend,
                &req2[2..req2_len],
                2_100,
                &mut proof_reply,
            )
            .unwrap()
        else {
            panic!("expected mutual auth success");
        };
        dev_backend
            .set_key::<()>(V1_SESSION_KEY_SLOT, session_key)
            .unwrap();
        let mut cli_sess: V1SessionState =
            cli.verify_proof::<()>(&proof_reply[..reply_len]).unwrap();
        cli_backend
            .set_key::<()>(V1_SESSION_KEY_SLOT, cli_sess.session_key)
            .unwrap();

        // Authorized before expiry: pipe start allowed and encrypted command round-trips.
        assert_eq!(
            dev_session.check_frame_plaintext(&pipe_start, 2_200, &mut gate_reply),
            None
        );
        let mut sealed_cmd = [0u8; 64];
        let sealed_len = cli_sess
            .seal_command(
                &mut cli_backend,
                wire::CMD_DIRECT_WRITE_START as u16,
                &[0x01, 0x02],
                &mut sealed_cmd,
            )
            .unwrap();
        let mut plain_cmd = [0u8; 64];
        let (op, plen) = dev_session
            .open_v1_command(
                &mut dev_backend,
                &sealed_cmd[..sealed_len],
                2_300,
                &mut plain_cmd,
            )
            .unwrap();
        assert_eq!(op, wire::CMD_DIRECT_WRITE_START as u16);
        assert_eq!(&plain_cmd[..plen], &[0x01, 0x02]);

        let mut sealed_resp = [0u8; 64];
        let rlen = dev_session
            .seal_v1_response(&mut dev_backend, op, &[0xAA], 2_301, &mut sealed_resp)
            .unwrap();
        let mut plain_resp = [0u8; 64];
        let (rop, rplen) = cli_sess
            .open_response(&mut cli_backend, &sealed_resp[..rlen], &mut plain_resp)
            .unwrap();
        assert_eq!(rop, op);
        assert_eq!(&plain_resp[..rplen], &[0xAA]);

        // 4. Quint `expire` + `deniedEnd`: after 60s timeout, CMD_PIPE_WRITE_END is denied with AuthRequired.
        let pipe_end = [0x00, wire::CMD_PIPE_WRITE_END as u8];
        let n_exp = dev_session
            .check_frame_plaintext(&pipe_end, 2_100 + 60_000, &mut gate_reply)
            .expect("expired session must deny pipe end");
        assert_eq!(
            ResponseDecoder::decode(
                CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
                SessionPhase::PipeEnd,
                &gate_reply[..n_exp],
            ),
            Ok(Response::AuthRequired {
                opcode: CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            })
        );
    }
}
