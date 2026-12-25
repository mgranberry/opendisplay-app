//! Real vault-backed [`Authenticator`] and v1 (`0x0050`) / SEC2 (`0x0056`)
//! handshake driver (`OD-33`).
//!
//! Replaces `FakeAuthenticator::always_succeed(None)` in production callers
//! (`od` CLI and `od-bridge`), resolving per-device credentials from
//! [`crate::vault::SharedDeviceVault`] (or an explicit CLI override key),
//! issuing monotonic non-zero `session_tag` values, and enforcing session
//! expiry (`expires_at`).

mod transport;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use od_crypto_rust::handshake::{V1AuthClient, V1SessionState};
use od_proto::crypto::CRYPTO_KEY_LEN;

use crate::coordinator::ports::{AuthOutcome, Authenticator};
use crate::coordinator::types::{AuthRequestId, ConnectionGeneration, DeviceId};
use crate::sec2_client::Sec2FrameLink;
use crate::vault::{AuthProtocol, KeyMaterial};
#[cfg(not(target_arch = "wasm32"))]
use crate::vault::{ClaimState, KeyKind, KeySlot, SharedDeviceVault};

pub use transport::VaultAuthTransport;

/// Default authenticated session lifetime (15 minutes) enforced via
/// `AuthOutcome::Authenticated { expires_at: Some(now_ms + ttl), .. }` when a
/// claimed device has no custom TTL stored in the vault.
pub const DEFAULT_AUTH_SESSION_TTL_MS: u64 = 15 * 60 * 1000;

/// Pending wire-level handshake specification consumed by [`VaultAuthTransport`]
/// when `CoordinatorEffect::StartAuth` is dispatched.
pub struct PendingAuthSpec {
    pub protocol: AuthProtocol,
    pub key: KeyMaterial,
    pub session_ttl_ms: Option<u64>,
    pub session_tag: u64,
    pub started_at_ms: u64,
}

impl fmt::Debug for PendingAuthSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingAuthSpec")
            .field("protocol", &self.protocol)
            .field("key", &self.key)
            .field("session_ttl_ms", &self.session_ttl_ms)
            .field("session_tag", &self.session_tag)
            .field("started_at_ms", &self.started_at_ms)
            .finish()
    }
}

impl PendingAuthSpec {
    pub fn expires_at(&self, completed_at_ms: u64) -> Option<u64> {
        let base = completed_at_ms.max(self.started_at_ms);
        self.session_ttl_ms.map(|ttl| base.saturating_add(ttl))
    }
}

type PendingKey = (DeviceId, ConnectionGeneration, AuthRequestId);

/// Cloneable handle shared between [`VaultAuthenticator`] and
/// [`VaultAuthTransport`] so `StartAuth` effects resolve the exact pending
/// handshake spec without duplicating credential lookup policy.
#[derive(Clone, Default)]
pub struct VaultAuthHandle {
    pending: Arc<Mutex<HashMap<PendingKey, PendingAuthSpec>>>,
}

impl fmt::Debug for VaultAuthHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VaultAuthHandle(..)")
    }
}

impl VaultAuthHandle {
    pub(crate) fn insert(&self, key: PendingKey, spec: PendingAuthSpec) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, spec);
    }

    pub(crate) fn take(&self, key: PendingKey) -> Option<PendingAuthSpec> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
    }
}

struct OverrideCredential {
    protocol: AuthProtocol,
    key: KeyMaterial,
    session_ttl_ms: Option<u64>,
}

/// Real [`Authenticator`] backed by [`SharedDeviceVault`] and/or an explicit
/// session credential override.
pub struct VaultAuthenticator {
    #[cfg(not(target_arch = "wasm32"))]
    vault: Option<SharedDeviceVault>,
    device_keys: HashMap<DeviceId, String>,
    override_cred: Option<OverrideCredential>,
    next_session_tag: Arc<AtomicU64>,
    handle: VaultAuthHandle,
}

impl fmt::Debug for VaultAuthenticator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultAuthenticator")
            .field("bound_devices", &self.device_keys.len())
            .field("has_override", &self.override_cred.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for VaultAuthenticator {
    fn default() -> Self {
        Self::unclaimed_only()
    }
}

impl VaultAuthenticator {
    /// Creates an authenticator with no vault (treats unknown devices as
    /// unclaimed unless an explicit key override is configured).
    pub fn unclaimed_only() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            vault: None,
            device_keys: HashMap::new(),
            override_cred: None,
            next_session_tag: Arc::new(AtomicU64::new(1)),
            handle: VaultAuthHandle::default(),
        }
    }

    /// Creates a vault-backed authenticator reading device claim state and
    /// slot-indexed keys from `vault`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_vault(vault: SharedDeviceVault) -> Self {
        Self {
            vault: Some(vault),
            device_keys: HashMap::new(),
            override_cred: None,
            next_session_tag: Arc::new(AtomicU64::new(1)),
            handle: VaultAuthHandle::default(),
        }
    }

    /// Configures an explicit key override (e.g. CLI `--encryption-key` or
    /// `OD_ENCRYPTION_KEY`) using the given protocol and optional session TTL.
    pub fn with_override_key(
        mut self,
        protocol: AuthProtocol,
        key: KeyMaterial,
        session_ttl_ms: Option<u64>,
    ) -> Self {
        self.override_cred = Some(OverrideCredential {
            protocol,
            key,
            session_ttl_ms: Some(session_ttl_ms.unwrap_or(DEFAULT_AUTH_SESSION_TTL_MS)),
        });
        self
    }

    /// Binds a coordinator [`DeviceId`] to its canonical hardware/route key in
    /// the vault.
    pub fn bind_device(&mut self, device_id: DeviceId, hardware_or_route_key: impl Into<String>) {
        self.device_keys
            .insert(device_id, hardware_or_route_key.into());
    }

    /// Returns the cloneable handle to pass into [`VaultAuthTransport`].
    pub fn auth_handle(&self) -> VaultAuthHandle {
        self.handle.clone()
    }

    /// Returns `true` if `device_id` requires wire authentication (explicit key
    /// override or claimed/locked record in the vault).
    pub fn device_requires_auth(&self, device_id: DeviceId) -> bool {
        let _ = device_id;
        if self.override_cred.is_some() {
            return true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((claim_state, protocol, has_key, _)) = self.lookup_vault_auth(device_id) {
            return claim_state != ClaimState::Unclaimed
                || protocol != AuthProtocol::None
                || has_key;
        }
        false
    }

    /// Resolves the active SEC2 key for `device_id` if one is configured via
    /// override or stored in the vault.
    pub fn resolve_sec2_key(&self, device_id: DeviceId) -> Option<KeyMaterial> {
        let _ = device_id;
        if let Some(ov) = &self.override_cred {
            if ov.protocol == AuthProtocol::Sec2Ecdh {
                return Some(ov.key.clone());
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((_, AuthProtocol::Sec2Ecdh, _, Some(key))) =
            self.lookup_vault_auth_with_key(device_id)
        {
            return Some(key);
        }
        None
    }

    /// Returns the worst-case record-protection overhead configured for
    /// `device_id` (via explicit override or persistent SQLite vault) prior to
    /// running `StartAuth` (`OD-165` / `OD-33`).
    pub fn configured_protection_overhead(
        &self,
        device_id: DeviceId,
    ) -> od_proto::budget::ProtectionOverhead {
        if self.resolve_sec2_key(device_id).is_some() {
            return od_proto::budget::ProtectionOverhead::Sec2H2d;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((claim_state, protocol, _, _)) = self.lookup_vault_auth(device_id) {
            if claim_state == ClaimState::Claimed && protocol == AuthProtocol::Sec2Ecdh {
                return od_proto::budget::ProtectionOverhead::Sec2H2d;
            }
        }
        od_proto::budget::ProtectionOverhead::Plain
    }

    /// Resolves a stored SEC2 master/backup key for `raw_target` (hardware key
    /// or `ble:`/`lan:` route alias) directly from `vault`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn lookup_sec2_key_for_target(
        vault: &SharedDeviceVault,
        raw_target: &str,
    ) -> Option<KeyMaterial> {
        vault.with_vault(|v| {
            let hw = Self::resolve_canonical_hardware_key(v, raw_target);
            let dev = v.get_device(&hw).ok().flatten();
            let primary = v.get_key(&hw, KeySlot::PRIMARY).ok().flatten()?;
            let proto = dev.map_or(AuthProtocol::None, |d| d.auth_protocol);
            let (kind, mat, _) = primary;
            let is_sec2 = proto == AuthProtocol::Sec2Ecdh
                || (proto == AuthProtocol::None
                    && matches!(kind, KeyKind::Sec2Master | KeyKind::Sec2Backup));
            is_sec2.then_some(mat)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn resolve_canonical_hardware_key(v: &crate::vault::DeviceVault, raw_key: &str) -> String {
        if let Some(hw) = v.resolve_hardware_key(raw_key).ok().flatten() {
            return hw;
        }
        let lan_alias = format!("lan:{raw_key}");
        if let Some(hw) = v.resolve_hardware_key(&lan_alias).ok().flatten() {
            return hw;
        }
        let ble_alias = format!("ble:{raw_key}");
        if let Some(hw) = v.resolve_hardware_key(&ble_alias).ok().flatten() {
            return hw;
        }
        let lower = raw_key.to_ascii_lowercase();
        if lower != raw_key
            && (v.get_device(&lower).ok().flatten().is_some()
                || !v.list_key_slots(&lower).ok().unwrap_or_default().is_empty())
        {
            return lower;
        }
        raw_key.to_string()
    }

    fn alloc_session_tag(&self) -> u64 {
        let tag = self.next_session_tag.fetch_add(1, Ordering::Relaxed);
        if tag == 0 {
            self.next_session_tag.fetch_add(1, Ordering::Relaxed).max(1)
        } else {
            tag
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn lookup_vault_auth(
        &self,
        device_id: DeviceId,
    ) -> Option<(ClaimState, AuthProtocol, bool, Option<u64>)> {
        let vault = self.vault.as_ref()?;
        let raw_key = self.device_keys.get(&device_id)?;
        vault.with_vault(|v| {
            let hw = Self::resolve_canonical_hardware_key(v, raw_key);
            let dev = v.get_device(&hw).ok().flatten();
            let slots = v.list_key_slots(&hw).ok().unwrap_or_default();
            let has_key = !slots.is_empty();
            let (claim, proto, ttl) = match dev {
                Some(d) => (d.claim_state, d.auth_protocol, d.session_ttl_ms),
                None => (ClaimState::Unclaimed, AuthProtocol::None, None),
            };
            Some((claim, proto, has_key, ttl))
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn lookup_vault_auth_with_key(
        &self,
        device_id: DeviceId,
    ) -> Option<(ClaimState, AuthProtocol, Option<u64>, Option<KeyMaterial>)> {
        let vault = self.vault.as_ref()?;
        let raw_key = self.device_keys.get(&device_id)?;
        vault.with_vault(|v| {
            let hw = Self::resolve_canonical_hardware_key(v, raw_key);
            let dev = v.get_device(&hw).ok().flatten();
            let primary = v.get_key(&hw, KeySlot::PRIMARY).ok().flatten();
            let (claim, mut proto, ttl) = match dev {
                Some(d) => (d.claim_state, d.auth_protocol, d.session_ttl_ms),
                None => (ClaimState::Unclaimed, AuthProtocol::None, None),
            };
            let key = primary.map(|(kind, mat, _)| {
                if proto == AuthProtocol::None {
                    proto = match kind {
                        KeyKind::V1Psk => AuthProtocol::V1Challenge,
                        KeyKind::Sec2Master | KeyKind::Sec2Backup => AuthProtocol::Sec2Ecdh,
                    };
                }
                mat
            });
            Some((claim, proto, ttl, key))
        })
    }
}

impl Authenticator for VaultAuthenticator {
    fn begin_auth(
        &mut self,
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
        now_ms: u64,
    ) -> Option<AuthOutcome> {
        let session_tag = self.alloc_session_tag();

        // 1. Explicit override key (CLI --encryption-key / OD_ENCRYPTION_KEY).
        if let Some(ov) = &self.override_cred {
            self.handle.insert(
                (device_id, generation, request_id),
                PendingAuthSpec {
                    protocol: ov.protocol,
                    key: ov.key.clone(),
                    session_ttl_ms: ov.session_ttl_ms,
                    session_tag,
                    started_at_ms: now_ms,
                },
            );
            return None;
        }

        // 2. Persistent SQLite vault lookup.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((claim_state, protocol, ttl, maybe_key)) =
            self.lookup_vault_auth_with_key(device_id)
        {
            match claim_state {
                ClaimState::Locked => {
                    return Some(AuthOutcome::Failed(
                        "device is locked in vault; factory reset or unlock required".into(),
                    ));
                }
                ClaimState::Claimed => {
                    let Some(key) = maybe_key else {
                        return Some(AuthOutcome::Failed(
                            "device is claimed but no key is stored in vault".into(),
                        ));
                    };
                    let effective_proto = if protocol == AuthProtocol::None {
                        AuthProtocol::Sec2Ecdh
                    } else {
                        protocol
                    };
                    self.handle.insert(
                        (device_id, generation, request_id),
                        PendingAuthSpec {
                            protocol: effective_proto,
                            key,
                            session_ttl_ms: Some(ttl.unwrap_or(DEFAULT_AUTH_SESSION_TTL_MS)),
                            session_tag,
                            started_at_ms: now_ms,
                        },
                    );
                    return None;
                }
                ClaimState::Unclaimed => {
                    if let Some(key) = maybe_key {
                        let effective_proto = if protocol == AuthProtocol::None {
                            AuthProtocol::Sec2Ecdh
                        } else {
                            protocol
                        };
                        self.handle.insert(
                            (device_id, generation, request_id),
                            PendingAuthSpec {
                                protocol: effective_proto,
                                key,
                                session_ttl_ms: Some(ttl.unwrap_or(DEFAULT_AUTH_SESSION_TTL_MS)),
                                session_tag,
                                started_at_ms: now_ms,
                            },
                        );
                        return None;
                    }
                    return Some(AuthOutcome::Authenticated {
                        expires_at: ttl.map(|t| now_ms.saturating_add(t)),
                        session_tag,
                    });
                }
            }
        }

        // 3. Unclaimed / open device with no vault record or key.
        Some(AuthOutcome::Authenticated {
            expires_at: None,
            session_tag,
        })
    }
}

/// Runs a live legacy v1 (`0x0050`) two-step challenge/response mutual-auth
/// handshake over `link` using [`V1AuthClient`].
pub async fn v1_authenticate_async<L: Sec2FrameLink>(
    key: &[u8; CRYPTO_KEY_LEN],
    link: &mut L,
) -> Result<V1SessionState, String> {
    let mut client = V1AuthClient::new(*key);

    // Step 1: send [0x00, 0x50] challenge request.
    let mut step1_req = [0u8; 2];
    let n1 = V1AuthClient::encode_challenge_request(&mut step1_req)
        .map_err(|e| format!("encode v1 challenge request failed: {e:?}"))?;
    link.send_frame(&step1_req[..n1]).await?;
    let challenge_reply = link.recv_frame().await?;

    // Step 2: compute response with fresh 16-byte client nonce.
    let client_nonce = random_v1_nonce()?;
    let mut step2_req = [0u8; 34];
    let n2 = client
        .handle_challenge_with_nonce::<()>(client_nonce, &challenge_reply, &mut step2_req)
        .map_err(|e| format!("v1 challenge rejected: {e:?}"))?;
    link.send_frame(&step2_req[..n2]).await?;

    // Step 3: verify device mutual-auth proof.
    let proof_reply = link.recv_frame().await?;
    client
        .verify_proof::<()>(&proof_reply)
        .map_err(|e| format!("v1 mutual-auth verification failed: {e:?}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn random_v1_nonce() -> Result<[u8; 16], String> {
    use od_crypto_rust::RandomSource;
    let mut nonce = [0u8; 16];
    let mut rng = crate::sec2_client::OsRandomSource;
    rng.fill_random(&mut nonce)?;
    Ok(nonce)
}

#[cfg(target_arch = "wasm32")]
fn random_v1_nonce() -> Result<[u8; 16], String> {
    Err("v1 OS CSPRNG unavailable on wasm32".into())
}
