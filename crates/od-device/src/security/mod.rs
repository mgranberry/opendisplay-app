//! Unified device-side security subsystem (`OD-29`):
//! - [`v1`]: `0x27` `SecurityConfig` policy, `0x0050` two-step mutual auth, rate limiting,
//!   disconnect isolation, and v1 AES-128-CCM-12 record open/seal.
//! - [`sec2_dispatch`]: v1 session helpers (`try_open_v1_command_session`,
//!   `seal_v1_reply_session`, payload budget helpers), FW 3.x SEC2 fragment dispatcher,
//!   and durable `build_claimed_security_config` / `commit_claimed_security_config`.
//! - [`sec2_live`] (`sec2-ecdh` feature): live P-256 ECDH `LiveSec2Session` and
//!   SECTION 10 application record open/seal.
//! - [`transport`]: transport-neutral encrypted `CMD_CONFIG_READ` streaming and
//!   live SEC2 fragment dispatch shared by IP and BLE.

pub mod claim_window;
pub mod connection;
pub mod ot_plat_crypto;
pub mod sec2_dispatch;
#[cfg(feature = "sec2-ecdh")]
pub mod sec2_live;
pub mod transport;
pub mod v1;

pub use claim_window::{
    BoardClaimWindow, ClaimGeneration, ClaimToken, ClaimWindow, DEFAULT_CLAIM_WINDOW_SECS,
};
pub use connection::{
    ConnectionIngress, ConnectionSecurity, ReplyProtection, SealedReply, SealedReplyStaging,
};
pub use sec2_dispatch::{
    build_claimed_security_config, build_unclaimed_security_config, commit_claimed_security_config,
    commit_unclaimed_security_config, seal_v1_reply, seal_v1_reply_session, try_open_v1_command,
    try_open_v1_command_session, v1_plaintext_budget, v1_sealed_fits, Sec2CommitError,
    Sec2DispatchOutcome, Sec2SessionDispatcher, V1UnwrapOutcome, V1_MIN_ENCRYPTED_FRAME_LEN,
};
#[cfg(feature = "sec2-ecdh")]
pub use sec2_live::{
    encode_sec_status_reply, is_sec2_frame, is_sec2_key_frame, FnRandomSource, LiveSec2KeyOutcome,
    LiveSec2Outcome, LiveSec2Session, Sec2LogicalReply, Sec2UnwrapOutcome,
};
#[cfg(feature = "sec2-ecdh")]
pub use transport::dispatch_sec2_transport_frame;
pub use transport::{
    stream_encrypted_config_read, stream_sealed_config_read, EncryptedConfigReadError,
};
pub use v1::{
    AuthStepOutcome, DeviceAuthSession, DeviceSecurityConfig, EncryptedFrameError,
    V1_SESSION_KEY_SLOT,
};
