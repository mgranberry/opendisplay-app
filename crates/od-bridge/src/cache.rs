//! Read-mostly cross-session cache of probed tag metadata, palettes,
//! pre-dithered upload frames, and verified mono partial baselines shared
//! between BLE, LAN, and future OpenDisplay transports (`OD-154` / `OD-170`).
//!
//! ## Compile-time boundary (`OD-170`)
//!
//! - Physical identity ([`PhysicalTargetId`]) is distinct from a transport
//!   [`RouteAlias`] (`ble:...`, `lan:...`, `proxy:...`).
//! - Cache storage and mutation methods are private to this module; callers use
//!   the narrow lookup, `begin_preparation` -> `publish_if_current`, and
//!   invalidation API.
//! - [`PreparationTicket`] is move-only (non-`Clone`, non-`Copy`) and consumed
//!   by [`PreparedFrameCache::publish_if_current`], making double publication a
//!   compile-time error.
//! - Constructing a [`SendRequest`] requires a freshly resolved [`RouteBudget`].
//!
//! ### Negative compile fixtures
//!
//! Passing a [`RouteAlias`] where [`PhysicalTargetId`] is required fails:
//!
//! ```compile_fail
//! use od_bridge::cache::{PreparedFrameCache, RouteAlias};
//!
//! let cache = PreparedFrameCache::new();
//! let alias = RouteAlias::new("ble:AA:BB:CC:DD:EE:FF");
//! let _rev = cache.config_revision(&alias);
//! ```
//!
//! Mutating prepared-frame storage directly from outside `cache.rs` fails:
//!
//! ```compile_fail
//! use od_bridge::cache::PreparedFrameCache;
//!
//! let mut cache = PreparedFrameCache::new();
//! let _ = cache.table.len();
//! ```
//!
//! Publishing twice with one [`PreparationTicket`] fails (moved value):
//!
//! ```compile_fail
//! use od_bridge::cache::{
//!     CompatibilityKey, ImageSettingsKey, LayoutKey, PhysicalTargetId, PreparedFrameCache,
//!     RouteAlias,
//! };
//! use od_host::update::IndexedFrame;
//! use od_imaging::{ColorScheme, FrameLayout};
//!
//! let mut cache = PreparedFrameCache::new();
//! let target = PhysicalTargetId::canonicalize(&RouteAlias::new("ble:AA:BB:CC"));
//! let key = CompatibilityKey {
//!     width: 8,
//!     height: 8,
//!     scheme_wire: ColorScheme::Mono1Bpp as u8,
//!     drive_mode: None,
//!     config_revision: 0,
//!     palette_digest: [0u8; 32],
//!     gray4_code_map: None,
//!     layout: LayoutKey::default(),
//!     image_settings: ImageSettingsKey::default(),
//! };
//! let ticket = cache.begin_preparation(1, target, key);
//! let frame = IndexedFrame {
//!     width: 8,
//!     height: 8,
//!     scheme: ColorScheme::Mono1Bpp,
//!     layout: FrameLayout::default(),
//!     pixels: vec![0; 64],
//! };
//! let _ = cache.publish_if_current(ticket, frame.clone());
//! let _ = cache.publish_if_current(ticket, frame);
//! ```
//!
//! ### Compiling twin
//!
//! Canonicalizing a route alias to a [`PhysicalTargetId`], minting a single-use
//! [`PreparationTicket`], publishing conditionally, preserving the prepared
//! frame across a BLE -> LAN transport switch, and binding a live
//! [`RouteBudget`] into a [`SendRequest`] compiles and succeeds:
//!
//! ```
//! use od_bridge::cache::{
//!     CompatibilityKey, ImageSettingsKey, LayoutKey, PhysicalTargetId, PreparedFrameCache,
//!     PublishOutcome, RouteAlias, RouteBudget, RouteKindTag, SendRequest,
//! };
//! use od_host::update::IndexedFrame;
//! use od_imaging::{ColorScheme, FrameLayout};
//!
//! let mut cache = PreparedFrameCache::new();
//! let ble_target = PhysicalTargetId::canonicalize(&RouteAlias::new("ble:AA:BB:CC:DD:EE:FF"));
//! let lan_target = PhysicalTargetId::canonicalize(&RouteAlias::new("lan:aa:bb:cc:dd:ee:ff"));
//! assert_eq!(ble_target, lan_target);
//!
//! let key = CompatibilityKey {
//!     width: 8,
//!     height: 8,
//!     scheme_wire: ColorScheme::Mono1Bpp as u8,
//!     drive_mode: None,
//!     config_revision: cache.config_revision(&ble_target),
//!     palette_digest: [7u8; 32],
//!     gray4_code_map: None,
//!     layout: LayoutKey::default(),
//!     image_settings: ImageSettingsKey::default(),
//! };
//! let ticket = cache.begin_preparation(42, ble_target, key);
//! let frame = IndexedFrame {
//!     width: 8,
//!     height: 8,
//!     scheme: ColorScheme::Mono1Bpp,
//!     layout: FrameLayout::default(),
//!     pixels: vec![0; 64],
//! };
//! assert_eq!(cache.publish_if_current(ticket, frame), PublishOutcome::Inserted);
//!
//! // Switch transport to LAN: same PhysicalTargetId hits the prepared frame.
//! let prepared = cache
//!     .take_prepared(42, &lan_target, &key)
//!     .expect("compatible prepared frame survives BLE -> LAN switch");
//! let live_budget = RouteBudget::resolve(RouteKindTag::LanTcp, 1024).unwrap();
//! let send = SendRequest::bind_route(lan_target, prepared, live_budget);
//! assert_eq!(send.route_budget().max_payload_bytes(), 1024);
//! ```
//!
//! Holds NO connections, NO sessions, NO sinks, and NO wakers.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use od_host::auth::VaultAuthenticator;
use od_host::coordinator::types::{CachedTagSnapshot, DeviceId, DeviceSnapshot};
use od_host::update::{IndexedFrame, UpdateError};
#[cfg(not(target_arch = "wasm32"))]
use od_host::vault::{CachedDeviceConfig, SharedDeviceVault};
use od_imaging::ColorScheme;
use od_photo::DisplayPalette;

use crate::ble::{build_probed_tag_config, resolve_probed_scheme, ProbedDisplayConfig};
use crate::cache_policy::PreparedPolicyTable;
pub use crate::cache_policy::{CompatibilityKey, ImageSettingsKey, LayoutKey, PublishOutcome};

pub(crate) const MAX_PREPARED_FRAMES: usize = 8;

/// Transport-specific address or route alias (e.g., `"ble:AA:BB:CC"`,
/// `"lan:aa:bb:cc"`, `"proxy:living-room"`).
///
/// Distinct from [`PhysicalTargetId`] at compile time so callers cannot mix
/// uncanonicalized route aliases into physical cache operations.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct RouteAlias(String);

impl RouteAlias {
    pub fn new(alias: impl Into<String>) -> Self {
        Self(alias.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Canonical physical tag identity shared across BLE, LAN, and proxy routes.
///
/// Constructed exclusively via [`PhysicalTargetId::canonicalize`] so route
/// prefixes (`ble:`, `lan:`, `proxy:`) and ASCII case differences resolve to
/// one physical identity.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct PhysicalTargetId(String);

impl PhysicalTargetId {
    /// Canonicalizes a [`RouteAlias`] into its physical tag identity.
    pub fn canonicalize(alias: &RouteAlias) -> Self {
        let trimmed = alias.as_str().trim();
        let lower = trimmed.to_ascii_lowercase();
        let stripped = lower
            .strip_prefix("ble:")
            .or_else(|| lower.strip_prefix("lan:"))
            .or_else(|| lower.strip_prefix("proxy:"))
            .unwrap_or(&lower);
        Self(stripped.to_owned())
    }

    pub(crate) fn from_raw_key(raw: &str) -> Self {
        Self::canonicalize(&RouteAlias::new(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Transport route classification for live send-time budget resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteKindTag {
    Ble,
    LanTcp,
    LanUdp,
    Proxy,
}

/// Checked live route payload budget resolved at send time (`OD-170`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteBudget {
    route_kind: RouteKindTag,
    max_payload_bytes: usize,
}

impl RouteBudget {
    /// Resolves a live route budget, rejecting zero-byte capacities.
    pub fn resolve(route_kind: RouteKindTag, max_payload_bytes: usize) -> Result<Self, String> {
        if max_payload_bytes == 0 {
            return Err(format!("route budget for {route_kind:?} must be non-zero"));
        }
        Ok(Self {
            route_kind,
            max_payload_bytes,
        })
    }

    pub const fn route_kind(&self) -> RouteKindTag {
        self.route_kind
    }

    pub const fn max_payload_bytes(&self) -> usize {
        self.max_payload_bytes
    }
}

/// Send-ready binding of an immutable prepared frame/request to a live
/// [`RouteBudget`] resolved at send time.
#[derive(Clone, Debug)]
pub struct SendRequest<T> {
    target_id: PhysicalTargetId,
    prepared: T,
    route_budget: RouteBudget,
}

impl<T> SendRequest<T> {
    /// Binds an immutable prepared payload to a freshly resolved [`RouteBudget`].
    pub fn bind_route(target_id: PhysicalTargetId, prepared: T, route_budget: RouteBudget) -> Self {
        Self {
            target_id,
            prepared,
            route_budget,
        }
    }

    pub fn target_id(&self) -> &PhysicalTargetId {
        &self.target_id
    }

    pub fn prepared(&self) -> &T {
        &self.prepared
    }

    pub fn into_prepared(self) -> T {
        self.prepared
    }

    pub const fn route_budget(&self) -> RouteBudget {
        self.route_budget
    }
}

/// Single-use, move-only ticket minted before off-lock image preparation and
/// consumed by [`DeviceCache::publish_if_current`] or
/// [`PreparedFrameCache::publish_if_current`].
#[must_use = "consume a PreparationTicket via publish_if_current to commit prepared data"]
#[derive(Debug)]
pub struct PreparationTicket {
    job_id: u64,
    target_id: PhysicalTargetId,
    key: CompatibilityKey,
}

impl PreparationTicket {
    pub fn job_id(&self) -> u64 {
        self.job_id
    }

    pub fn target_id(&self) -> &PhysicalTargetId {
        &self.target_id
    }

    pub fn key(&self) -> &CompatibilityKey {
        &self.key
    }

    pub fn config_revision(&self) -> u64 {
        self.key.config_revision
    }
}

/// Standalone prepared-frame cache enforcing the narrow public API boundary.
#[derive(Default)]
pub struct PreparedFrameCache {
    table:
        PreparedPolicyTable<PhysicalTargetId, CompatibilityKey, IndexedFrame, MAX_PREPARED_FRAMES>,
    revisions: HashMap<PhysicalTargetId, u64>,
}

impl PreparedFrameCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn config_revision(&self, target: &PhysicalTargetId) -> u64 {
        self.revisions.get(target).copied().unwrap_or(0)
    }

    pub fn begin_preparation(
        &self,
        job_id: u64,
        target_id: PhysicalTargetId,
        mut key: CompatibilityKey,
    ) -> PreparationTicket {
        key.config_revision = self.config_revision(&target_id);
        PreparationTicket {
            job_id,
            target_id,
            key,
        }
    }

    pub fn publish_if_current(
        &mut self,
        ticket: PreparationTicket,
        frame: IndexedFrame,
    ) -> PublishOutcome {
        let current_rev = self.config_revision(&ticket.target_id);
        self.table.publish_if_current(
            ticket.job_id,
            ticket.target_id,
            ticket.key,
            current_rev,
            frame,
        )
    }

    pub fn lookup_prepared(
        &self,
        job_id: u64,
        target: &PhysicalTargetId,
        expected: &CompatibilityKey,
    ) -> Option<&IndexedFrame> {
        self.table.lookup_matching(job_id, target, expected)
    }

    pub fn take_prepared(
        &mut self,
        job_id: u64,
        target: &PhysicalTargetId,
        expected: &CompatibilityKey,
    ) -> Option<IndexedFrame> {
        self.table.take_matching(job_id, target, expected)
    }

    pub fn invalidate_config(&mut self, target: &PhysicalTargetId) -> u64 {
        let rev = self.bump_revision(target);
        self.table.invalidate_target(target);
        rev
    }

    pub fn invalidate_for_reboot(&mut self, target: &PhysicalTargetId) -> u64 {
        let rev = self.bump_revision(target);
        self.table.invalidate_target(target);
        rev
    }

    pub fn invalidate_job(&mut self, job_id: u64) -> bool {
        self.table.invalidate_job(job_id)
    }

    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.len() == 0
    }

    fn bump_revision(&mut self, target: &PhysicalTargetId) -> u64 {
        let entry = self.revisions.entry(target.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }
}

pub(crate) struct PreparedUploadFrame {
    pub(crate) frame: IndexedFrame,
}

/// Pure read-mostly cross-session cache shared between BLE, LAN, and proxy
/// uploads. All internal maps and prepared-frame storage are strictly private
/// to `cache.rs`; callers interact solely through the narrow lookup,
/// `begin_preparation` / `publish_if_current`, and invalidation API.
#[derive(Default)]
pub(crate) struct DeviceCache {
    known_panels: HashMap<PhysicalTargetId, (u16, u16, ColorScheme)>,
    known_palettes: HashMap<(PhysicalTargetId, u8, Option<u8>), DisplayPalette>,
    known_configs: HashMap<PhysicalTargetId, ProbedDisplayConfig>,
    known_snapshots: HashMap<PhysicalTargetId, DeviceSnapshot>,
    known_baselines: HashMap<PhysicalTargetId, (u32, IndexedFrame)>,
    prepared_frames: PreparedPolicyTable<
        PhysicalTargetId,
        CompatibilityKey,
        PreparedUploadFrame,
        MAX_PREPARED_FRAMES,
    >,
    device_generations: HashMap<PhysicalTargetId, u64>,
    cache_file_path: Option<PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    vault: Option<SharedDeviceVault>,
}

impl DeviceCache {
    pub(crate) fn persist_snapshots_best_effort(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(vault) = self.vault.as_ref() {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            for (key, snap) in &self.known_snapshots {
                if let Some(cached) = CachedTagSnapshot::from_device_snapshot(snap) {
                    let rev = self.config_revision(key);
                    let _ = vault.with_vault(|v| {
                        v.save_config_cache(&CachedDeviceConfig {
                            hardware_key: key.as_str().to_owned(),
                            snapshot: cached,
                            raw_config: None,
                            config_revision: rev,
                            validated_at_ms: now_ms,
                            needs_reboot_after_write: false,
                        })
                    });
                }
            }
        }
        let Some(path) = self.cache_file_path.as_ref() else {
            return;
        };
        let mut map = BTreeMap::new();
        for (key, snap) in &self.known_snapshots {
            if let Some(cached) = CachedTagSnapshot::from_device_snapshot(snap) {
                map.insert(key.as_str().to_owned(), cached);
            }
        }
        let Ok(bytes) = serde_json::to_vec(&map) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    pub(crate) fn load_snapshots_from_disk(&mut self) {
        // 1. Prefer durable SQLite vault config cache when available (`OD-33`).
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(vault) = self.vault.as_ref() {
            if let Ok(entries) = vault.with_vault(|v| v.list_config_caches()) {
                for entry in entries {
                    if entry.needs_reboot_after_write {
                        continue;
                    }
                    self.ingest_loaded_cached_snapshot(entry.hardware_key, entry.snapshot);
                }
            }
        }
        // 2. Fallback/migration from legacy JSON snapshot file if present.
        let Some(path) = self.cache_file_path.as_ref() else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(map) = serde_json::from_slice::<BTreeMap<String, CachedTagSnapshot>>(&bytes) else {
            return;
        };
        for (raw_key, cached) in map {
            self.ingest_loaded_cached_snapshot(raw_key, cached);
        }
    }

    fn ingest_loaded_cached_snapshot(&mut self, raw_key: String, cached: CachedTagSnapshot) {
        let target = PhysicalTargetId::from_raw_key(&raw_key);
        let snap = cached.into_device_snapshot(DeviceId(0));
        let Some((panel_w, panel_h)) = snap.panel else {
            return;
        };
        let probed_scheme = resolve_probed_scheme(&snap, 0xFF);
        let probed_cfg = build_probed_tag_config(
            target.as_str(),
            true,
            panel_w,
            panel_h,
            probed_scheme,
            &snap,
        );
        self.known_panels
            .entry(target.clone())
            .or_insert((panel_w, panel_h, probed_scheme));
        self.known_configs
            .entry(target.clone())
            .or_insert(probed_cfg);
        self.known_snapshots.entry(target).or_insert(snap);
    }

    // ── Narrow lookup API ────────────────────────────────────────────────

    pub(crate) fn lookup_snapshot(&self, target: &PhysicalTargetId) -> Option<DeviceSnapshot> {
        self.known_snapshots
            .get(target)
            .filter(|s| s.panel.is_some())
            .cloned()
    }

    pub(crate) fn lookup_panel(
        &self,
        target: &PhysicalTargetId,
    ) -> Option<(u16, u16, ColorScheme)> {
        self.known_panels.get(target).copied()
    }

    pub(crate) fn lookup_palette(
        &self,
        target: &PhysicalTargetId,
        scheme: ColorScheme,
        drive_mode: Option<u8>,
    ) -> Option<DisplayPalette> {
        self.known_palettes
            .get(&(target.clone(), scheme as u8, drive_mode))
            .cloned()
    }

    pub(crate) fn lookup_config(&self, target: &PhysicalTargetId) -> Option<ProbedDisplayConfig> {
        self.known_configs.get(target).cloned()
    }

    pub(crate) fn lookup_partial_baseline(
        &self,
        target: &PhysicalTargetId,
        frame: &IndexedFrame,
    ) -> Option<(u32, IndexedFrame)> {
        if frame.scheme != ColorScheme::Mono1Bpp {
            return None;
        }
        self.known_baselines
            .get(target)
            .filter(|(_, prev)| {
                prev.width == frame.width
                    && prev.height == frame.height
                    && prev.scheme == ColorScheme::Mono1Bpp
            })
            .cloned()
    }

    pub(crate) fn config_revision(&self, target: &PhysicalTargetId) -> u64 {
        self.device_generations.get(target).copied().unwrap_or(0)
    }

    pub(crate) fn has_prepared_job(&self, job_id: u64) -> bool {
        self.prepared_frames.contains_job(job_id)
    }

    pub(crate) fn take_prepared_frame(
        &mut self,
        job_id: u64,
        target: &PhysicalTargetId,
        expected: &CompatibilityKey,
    ) -> Option<IndexedFrame> {
        self.prepared_frames
            .take_matching(job_id, target, expected)
            .map(|p| p.frame)
    }

    // ── Ticket minting & conditional publication ─────────────────────────

    pub(crate) fn begin_preparation(
        &self,
        job_id: u64,
        target_id: PhysicalTargetId,
        mut key: CompatibilityKey,
    ) -> PreparationTicket {
        key.config_revision = self.config_revision(&target_id);
        PreparationTicket {
            job_id,
            target_id,
            key,
        }
    }

    pub(crate) fn publish_if_current(
        &mut self,
        ticket: PreparationTicket,
        frame: IndexedFrame,
        panel: Option<(u16, u16, ColorScheme)>,
        palette: Option<(ColorScheme, Option<u8>, DisplayPalette)>,
    ) -> PublishOutcome {
        let current_rev = self.config_revision(&ticket.target_id);
        let target_clone = ticket.target_id.clone();
        let outcome = self.prepared_frames.publish_if_current(
            ticket.job_id,
            ticket.target_id,
            ticket.key,
            current_rev,
            PreparedUploadFrame { frame },
        );
        if outcome.is_published() {
            if let Some(p) = panel {
                self.known_panels.insert(target_clone.clone(), p);
            }
            if let Some((scheme, drive_mode, pal)) = palette {
                self.known_palettes
                    .insert((target_clone, scheme as u8, drive_mode), pal);
            }
        }
        outcome
    }

    // ── Converged probe-result commit ────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_probe_result(
        &mut self,
        target: &PhysicalTargetId,
        config_read_ok: bool,
        panel: (u16, u16),
        probed_scheme: ColorScheme,
        snap: &DeviceSnapshot,
        palette: Option<DisplayPalette>,
        probed_cfg: ProbedDisplayConfig,
        persist: bool,
    ) {
        if panel.0 == 0 || panel.1 == 0 {
            return;
        }
        // Detect compatibility-breaking config changes against the prior snapshot:
        // bump config_revision and drop incompatible prepared frames while
        // preserving physical identity.
        let compat_changed = self.known_snapshots.get(target).is_some_and(|prev| {
            prev.panel != snap.panel
                || prev.gray4_code_map != snap.gray4_code_map
                || prev.calibrations != snap.calibrations
                || prev.drive_capabilities != snap.drive_capabilities
        });
        if compat_changed {
            self.bump_config_revision(target);
            self.prepared_frames.invalidate_target(target);
            if self
                .known_snapshots
                .get(target)
                .is_some_and(|prev| prev.panel != snap.panel)
            {
                self.known_baselines.remove(target);
            }
        }

        self.known_panels
            .insert(target.clone(), (panel.0, panel.1, probed_scheme));
        if let Some(pal) = palette {
            self.known_palettes
                .insert((target.clone(), probed_scheme as u8, None), pal);
        }
        self.known_configs.insert(target.clone(), probed_cfg);
        if config_read_ok {
            self.known_snapshots.insert(target.clone(), snap.clone());
            if persist {
                self.persist_snapshots_best_effort();
            }
        }
    }

    pub(crate) fn cache_resolved_palette(
        &mut self,
        target: &PhysicalTargetId,
        panel: (u16, u16, ColorScheme),
        scheme: ColorScheme,
        drive_mode: Option<u8>,
        palette: DisplayPalette,
    ) -> u64 {
        self.known_panels.insert(target.clone(), panel);
        self.known_palettes
            .insert((target.clone(), scheme as u8, drive_mode), palette);
        self.config_revision(target)
    }

    // ── Narrow invalidation API ──────────────────────────────────────────

    fn bump_config_revision(&mut self, target: &PhysicalTargetId) -> u64 {
        let entry = self.device_generations.entry(target.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub(crate) fn invalidate_baseline(&mut self, target: &PhysicalTargetId) {
        self.known_baselines.remove(target);
    }

    /// Invalidates partial baseline, prepared upload frames, and cached display
    /// config/snapshot when a tag advertises `reboot_flag` (a reboot may reflect
    /// changed Flex display parameters such as gray4 <-> mono or a new gray4
    /// code map, `OD-154` / `B3`).
    pub(crate) fn invalidate_for_reboot(&mut self, target: &PhysicalTargetId) {
        self.bump_config_revision(target);
        self.prepared_frames.invalidate_target(target);
        self.known_baselines.remove(target);
        let removed_snap = self.known_snapshots.remove(target).is_some();
        self.known_panels.remove(target);
        self.known_configs.remove(target);
        self.known_palettes.retain(|(k, _, _), _| k != target);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(vault) = self.vault.as_ref() {
            let _ = vault.with_vault(|v| v.invalidate_config_cache(target.as_str()));
        }
        if removed_snap {
            self.persist_snapshots_best_effort();
        }
    }

    pub(crate) fn invalidate_prepared_job(&mut self, job_id: u64) -> bool {
        self.prepared_frames.invalidate_job(job_id)
    }

    pub(crate) fn record_upload_outcome(
        &mut self,
        target: &PhysicalTargetId,
        frame: &IndexedFrame,
        out: &od_host::update::UpdateOutcome,
    ) {
        if frame.scheme == ColorScheme::Mono1Bpp {
            if let Some(new_etag) = out.committed_etag {
                self.known_baselines
                    .insert(target.clone(), (new_etag, frame.clone()));
            } else if !out.unchanged {
                self.known_baselines.remove(target);
            }
        } else {
            self.known_baselines.remove(target);
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_in_memory_for_target(&mut self, target: &PhysicalTargetId) {
        self.known_snapshots.remove(target);
        self.known_configs.remove(target);
        self.known_panels.remove(target);
    }

    #[cfg(test)]
    pub(crate) fn seed_snapshot_for_test(
        &mut self,
        target: &PhysicalTargetId,
        snap: DeviceSnapshot,
    ) {
        self.known_snapshots.insert(target.clone(), snap);
    }

    #[cfg(test)]
    pub(crate) fn seed_config_for_test(
        &mut self,
        target: &PhysicalTargetId,
        cfg: ProbedDisplayConfig,
    ) {
        self.known_configs.insert(target.clone(), cfg);
    }

    #[cfg(test)]
    pub(crate) fn seed_baseline_for_test(
        &mut self,
        target: &PhysicalTargetId,
        etag: u32,
        frame: IndexedFrame,
    ) {
        self.known_baselines.insert(target.clone(), (etag, frame));
    }

    #[cfg(test)]
    pub(crate) fn seed_panel_for_test(
        &mut self,
        target: &PhysicalTargetId,
        panel: (u16, u16, ColorScheme),
    ) {
        self.known_panels.insert(target.clone(), panel);
    }
}

pub(crate) fn device_cache() -> &'static Mutex<DeviceCache> {
    static CACHE: OnceLock<Mutex<DeviceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DeviceCache::default()))
}

/// Initializes persistent tag snapshot caching and the SQLite device/key vault
/// in the same directory as the mirror state store (shared across foreground
/// Flutter and Android headless background engines, `OD-33` / `OD-154`).
pub fn init_tag_cache_from_store_path(store_path: &str) {
    let p = std::path::Path::new(store_path);
    let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
    let cache_path = dir
        .map(|d| d.join("tag_config_cache_v1.json"))
        .unwrap_or_else(|| PathBuf::from("tag_config_cache_v1.json"));
    #[cfg(not(target_arch = "wasm32"))]
    let vault_path = dir
        .map(|d| d.join("device_vault.sqlite3"))
        .unwrap_or_else(|| PathBuf::from("device_vault.sqlite3"));

    let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    let path_changed = cache.cache_file_path.as_ref() != Some(&cache_path);
    #[cfg(not(target_arch = "wasm32"))]
    if path_changed || cache.vault.is_none() {
        cache.vault = SharedDeviceVault::open_protected(&vault_path).ok();
    }
    if path_changed {
        cache.cache_file_path = Some(cache_path);
        cache.load_snapshots_from_disk();
    }
    drop(cache);
    crate::studio_db::init_studio_db_from_store_path(store_path);
}

/// Returns the active bridge [`SharedDeviceVault`] if initialized via
/// [`init_tag_cache_from_store_path`].
#[cfg(not(target_arch = "wasm32"))]
pub fn active_bridge_vault() -> Option<SharedDeviceVault> {
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .vault
        .clone()
}

/// Builds a real vault-backed [`VaultAuthenticator`] for a bridge session,
/// binding `dev` to the canonical physical target identity of `device_key`.
pub(crate) fn build_bridge_authenticator(dev: DeviceId, device_key: &str) -> VaultAuthenticator {
    let target = PhysicalTargetId::canonicalize(&RouteAlias::new(device_key));
    #[cfg(not(target_arch = "wasm32"))]
    let mut auth = match active_bridge_vault() {
        Some(vault) => VaultAuthenticator::with_vault(vault),
        None => VaultAuthenticator::unclaimed_only(),
    };
    #[cfg(target_arch = "wasm32")]
    let mut auth = VaultAuthenticator::unclaimed_only();
    auth.bind_device(dev, target.as_str());
    auth
}

/// Returns `true` when an upload error indicates a stale cached device config
/// (e.g., `START` `SizeMismatch`, `CompressionUnsupported`, or `RawSizeMismatch`)
/// that requires invalidating the cached config and forcing a fresh `CONFIG_READ`.
pub(crate) fn should_invalidate_cache_for_upload_error(err: &UpdateError) -> bool {
    let text = format!("{err:?}");
    text.contains("SizeMismatch")
        || text.contains("CompressionUnsupported")
        || text.contains("RawSizeMismatch")
}

/// Discards any pre-dithered frame associated with `job_id` when the job is
/// released or cancelled before `run_upload` consumes it.
pub(crate) fn discard_prepared_upload_frame(job_id: u64) {
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate_prepared_job(job_id);
}
