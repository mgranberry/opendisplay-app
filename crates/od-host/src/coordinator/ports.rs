//! Portable ports (clock, storage, authenticator) and in-memory fakes for
//! testing and WASM/native decoupling.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use od_proto::drive_modes::PartialState;

use super::identity::HardwareKey;
pub use super::types::AuthOutcome;
use super::types::{AuthRequestId, ConnectionGeneration, DeviceId, JobId, RouteId, RouteKind};

/// Monotonic millisecond clock interface.
pub trait Clock {
    fn now_ms(&self) -> u64;
}

/// Deterministic fake clock for tests.
#[derive(Clone, Debug, Default)]
pub struct FakeClock {
    now: u64,
}

impl FakeClock {
    pub fn new(initial_ms: u64) -> Self {
        Self { now: initial_ms }
    }

    pub fn set(&mut self, now_ms: u64) {
        self.now = now_ms;
    }

    pub fn advance(&mut self, delta_ms: u64) -> u64 {
        self.now = self.now.saturating_add(delta_ms);
        self.now
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now
    }
}

/// Thread-safe, clonable fake clock for async adapters and deterministic tests (WASM-safe).
#[derive(Clone, Debug, Default)]
pub struct SharedFakeClock {
    now: Arc<AtomicU64>,
}

impl SharedFakeClock {
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now: Arc::new(AtomicU64::new(initial_ms)),
        }
    }

    pub fn set(&self, now_ms: u64) {
        self.now.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: u64) -> u64 {
        let mut cur = self.now.load(Ordering::SeqCst);
        loop {
            let next = cur.saturating_add(delta_ms);
            match self
                .now
                .compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Clock for SharedFakeClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Monotonic wall-clock backed by `std::time::Instant` on non-WASM targets.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
pub struct SystemClock {
    base: std::time::Instant,
}

#[cfg(not(target_arch = "wasm32"))]
impl SystemClock {
    pub fn new() -> Self {
        Self {
            base: std::time::Instant::now(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Stable storage key: prefers verified [`HardwareKey`] so persisted ETag and
/// recovery records survive rediscovery in arbitrary order across restarts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StorageKey {
    Hardware(HardwareKey),
    Provisional(DeviceId),
}

/// Specific recovery obligation required before resuming unsafe mutations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecoveryObligation {
    /// Device configuration/state must be reconciled via a valid non-empty `ReconcileState`.
    ValidateConfiguration,
    /// Display baseline is uncertain after a possible commit; partial updates are blocked
    /// until a confirmed full-frame refresh completes.
    ConfirmDisplayBaseline,
}

/// Persisted recovery record when an uncertain commit or failed step occurs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryRecord {
    pub job_id: JobId,
    pub key: StorageKey,
    pub step_index: usize,
    pub obligation: RecoveryObligation,
    pub reason: String,
    pub recorded_at_ms: u64,
}

/// Persistence port (implemented by OD-33 SQLite vault in production).
pub trait Storage {
    fn save_partial_state(&mut self, key: &StorageKey, state: PartialState);
    fn load_partial_state(&self, key: &StorageKey) -> Option<PartialState>;
    fn save_recovery_record(&mut self, record: RecoveryRecord);
    fn load_recovery_records(&self, key: &StorageKey) -> Vec<RecoveryRecord>;
    fn clear_recovery_records(&mut self, key: &StorageKey);
    fn clear_recovery_obligation(&mut self, key: &StorageKey, obligation: RecoveryObligation);
    fn save_verified_alias(&mut self, key: &StorageKey, route_id: RouteId, kind: RouteKind);
}

/// In-memory storage fake for host tests and WASM.
#[derive(Clone, Debug, Default)]
pub struct MemoryStorage {
    pub partial_states: HashMap<StorageKey, PartialState>,
    pub recovery_records: HashMap<StorageKey, Vec<RecoveryRecord>>,
    pub verified_aliases: HashMap<StorageKey, Vec<(RouteId, RouteKind)>>,
    pub alias_save_calls: usize,
}

impl Storage for MemoryStorage {
    fn save_partial_state(&mut self, key: &StorageKey, state: PartialState) {
        self.partial_states.insert(key.clone(), state);
    }

    fn load_partial_state(&self, key: &StorageKey) -> Option<PartialState> {
        self.partial_states.get(key).copied()
    }

    fn save_recovery_record(&mut self, record: RecoveryRecord) {
        self.recovery_records
            .entry(record.key.clone())
            .or_default()
            .push(record);
    }

    fn load_recovery_records(&self, key: &StorageKey) -> Vec<RecoveryRecord> {
        self.recovery_records.get(key).cloned().unwrap_or_default()
    }

    fn clear_recovery_records(&mut self, key: &StorageKey) {
        self.recovery_records.remove(key);
    }

    fn clear_recovery_obligation(&mut self, key: &StorageKey, obligation: RecoveryObligation) {
        if let Some(records) = self.recovery_records.get_mut(key) {
            records.retain(|r| r.obligation != obligation);
            if records.is_empty() {
                self.recovery_records.remove(key);
            }
        }
    }

    fn save_verified_alias(&mut self, key: &StorageKey, route_id: RouteId, kind: RouteKind) {
        self.alias_save_calls = self.alias_save_calls.saturating_add(1);
        let entries = self.verified_aliases.entry(key.clone()).or_default();
        if let Some(existing) = entries.iter_mut().find(|(id, _)| *id == route_id) {
            existing.1 = kind;
        } else {
            entries.push((route_id, kind));
        }
    }
}

/// Authenticator port (OD-29 supplies real 0x0050/SEC2 implementation).
pub trait Authenticator {
    fn begin_auth(
        &mut self,
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
        now_ms: u64,
    ) -> Option<AuthOutcome>;
}

/// Fake authenticator for OD-30 tests (supports immediate or deferred scripted outcomes).
#[derive(Clone, Debug, Default)]
pub struct FakeAuthenticator {
    pub immediate_outcome: Option<AuthOutcome>,
    pub started_requests: Vec<(DeviceId, ConnectionGeneration, AuthRequestId, u64)>,
}

impl FakeAuthenticator {
    pub fn always_succeed(expires_at: Option<u64>) -> Self {
        Self {
            immediate_outcome: Some(AuthOutcome::Authenticated {
                expires_at,
                session_tag: 1,
            }),
            started_requests: Vec::new(),
        }
    }

    pub fn deferred() -> Self {
        Self {
            immediate_outcome: None,
            started_requests: Vec::new(),
        }
    }
}

impl Authenticator for FakeAuthenticator {
    fn begin_auth(
        &mut self,
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
        now_ms: u64,
    ) -> Option<AuthOutcome> {
        self.started_requests
            .push((device_id, generation, request_id, now_ms));
        self.immediate_outcome.clone()
    }
}
