//! OD-104: Bridged BLE GATT adapter (`universal_ble` <-> `od_host::ble::contract`).
//!
//! Keeps queueing, retries, timeouts, protocol framing, and image encoding in Rust.
//! Flutter/Android only executes opaque platform GATT commands emitted on
//! [`BleBridgeCommand`] and forwards raw callbacks tagged with explicit IDs.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use od_host::ble::contract::{
    discover_opendisplay_characteristic, BleAdapterSession, BleAdvertisementInput,
    BleCharacteristicCandidate, BleCharacteristicProps, BleConnectionId, BleDeviceKey,
    BleGattDiscoveryResult, BleManufacturerPayload, BleMtuLimits, BleScanTracker, BleSessionEvent,
    BleWriteMode, BleWriteToken, ScanGeneration, OPENDISPLAY_CHAR_UUID_16,
    OPENDISPLAY_SERVICE_UUID_16,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CalibrationSummary, CallerId, CallerPermissions, ConnectionGeneration, ConnectionHandle,
    CoordinatorConfig, CoordinatorEffect, CoordinatorEvent, DeviceId, FailureReason, JobSpec,
    RouteCapabilities, RouteKind, RouteSelection, TerminalOutcome, TimeoutPhase, WriteId,
};
use od_host::coordinator::Coordinator;
use od_host::report::{opcode_label, CommandTimingEvent, TransportMetrics};
use od_host::scripted::load_named_fixture;
use od_host::update::{
    AsyncClock, AsyncTransport, Diff, Display, IndexedFrame, UpdateError, UpdateKind, UpdateOptions,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{
    dither_image_bytes, dither_rgba, CalibrationEntry, DecodeLimits, DisplayPalette,
    DitherAlgorithm, FitMode, Rotation, SourceTransform,
};
use od_proto::generated::wire_constants as wire;

use crate::frb_generated::StreamSink;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleMsdEntry {
    pub company_id: u16,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleAdvInput {
    pub scan_generation: u64,
    pub device_key: String,
    pub local_name: Option<String>,
    pub service_uuids_16: Vec<u16>,
    pub manufacturer_entries: Vec<BleMsdEntry>,
    pub mac_hint: Option<Vec<u8>>,
    pub rssi: Option<i16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredDisplay {
    pub device_key: String,
    pub scan_generation: u64,
    pub local_name: Option<String>,
    pub rssi: Option<i16>,
    pub has_msd: bool,
    pub battery_mv: Option<u16>,
    pub temperature_c: Option<i8>,
    pub msd_error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleIngestResult {
    pub accepted: bool,
    pub status: String,
    pub tag: Option<DiscoveredDisplay>,
}

/// Single source of truth for Rust coordinator and Dart GATT timeout budgets.
///
/// Compile-time assertions guarantee every platform GATT call times out strictly
/// before the enclosing Rust coordinator timer fires, preventing hung Android
/// GATT callbacks from trapping `_cmdQueue` or racing coordinator timeouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransportTimeoutBudget {
    pub connect_timeout_ms: u64,
    pub upload_inactivity_timeout_ms: u64,
    pub refresh_timeout_ms: u64,
    pub gatt_connect_ms: u64,
    pub gatt_discover_ms: u64,
    pub gatt_mtu_ms: u64,
    pub gatt_subscribe_ms: u64,
    pub gatt_write_ms: u64,
    pub gatt_disconnect_ms: u64,
    pub cmd_queue_drain_ms: u64,
}

pub const BLE_TIMEOUT_BUDGET: TransportTimeoutBudget = TransportTimeoutBudget {
    connect_timeout_ms: 15_000,
    upload_inactivity_timeout_ms: 30_000,
    refresh_timeout_ms: 60_000,
    gatt_connect_ms: 12_000,
    gatt_discover_ms: 8_000,
    gatt_mtu_ms: 3_000,
    gatt_subscribe_ms: 3_000,
    gatt_write_ms: 8_000,
    gatt_disconnect_ms: 3_000,
    cmd_queue_drain_ms: 4_000,
};

const _: () = {
    assert!(BLE_TIMEOUT_BUDGET.gatt_connect_ms < BLE_TIMEOUT_BUDGET.connect_timeout_ms);
    assert!(
        BLE_TIMEOUT_BUDGET.gatt_discover_ms
            + BLE_TIMEOUT_BUDGET.gatt_mtu_ms
            + BLE_TIMEOUT_BUDGET.gatt_subscribe_ms
            < BLE_TIMEOUT_BUDGET.connect_timeout_ms
    );
    assert!(BLE_TIMEOUT_BUDGET.gatt_write_ms < BLE_TIMEOUT_BUDGET.upload_inactivity_timeout_ms);
    assert!(BLE_TIMEOUT_BUDGET.gatt_disconnect_ms < BLE_TIMEOUT_BUDGET.cmd_queue_drain_ms);
};

impl TransportTimeoutBudget {
    pub fn coordinator_config(self) -> CoordinatorConfig {
        CoordinatorConfig {
            connect_timeout_ms: self.connect_timeout_ms,
            refresh_timeout_ms: self.refresh_timeout_ms,
            upload_inactivity_timeout_ms: self.upload_inactivity_timeout_ms,
            ..CoordinatorConfig::default()
        }
    }
}

pub fn ble_timeout_budget() -> TransportTimeoutBudget {
    BLE_TIMEOUT_BUDGET
}

/// Outbound GATT write command emitted by a single [`BleLinkHandle`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleTxCommand {
    pub write_token: u64,
    pub with_response: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct BleUploadSessionRequest {
    pub job_id: u64,
    pub device_key: String,
    pub simulated: bool,
    pub fixture_name: Option<String>,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub drive_mode: Option<u8>,
    pub rgba: Vec<u8>,
    pub encoded_image: Vec<u8>,
    pub rotation_deg: u16,
    pub fit_mode: String,
    pub contrast: f64,
    pub auto_contrast: bool,
    pub algorithm: String,
    pub refresh_mode: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransferSessionReport {
    pub job_id: u64,
    pub connection_id: u64,
    pub device_key: String,
    pub simulated: bool,
    pub att_mtu: Option<u32>,
    pub max_write_value: u32,
    pub max_write_nr_value: u32,
    pub config_read_ok: bool,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
    pub compressed_upload: bool,
    pub outcome: String,
    pub writes: u64,
    pub retransmissions: u64,
    pub raw_bytes: u64,
    pub encoded_bytes: u64,
    pub transfer_us: u64,
    pub refresh_us: u64,
    pub e2e_us: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayDriveMode {
    pub mode_index: u8,
    pub name: String,
    pub color_scheme_wire: u8,
    pub passes: u8,
    pub supported: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbedDisplayConfig {
    pub device_key: String,
    pub config_read_ok: bool,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
    pub has_calibration: bool,
    pub drive_modes: Vec<DisplayDriveMode>,
    pub friendly_name: Option<String>,
    pub model_name: Option<String>,
    pub manufacturer_name: Option<String>,
    pub device_location: Option<String>,
    pub active_width_mm: u16,
    pub active_height_mm: u16,
    pub screen_diagonal_tenths_inch: u16,
    pub display_count: u8,
}

use crate::progress::{UPLOAD_PROGRESS_END, UPLOAD_PROGRESS_SPAN, UPLOAD_PROGRESS_START};

#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgressEvent {
    pub job_id: u64,
    pub stage: String,
    pub fraction: f64,
    pub bytes_sent: u64,
    pub bytes_acked: u64,
    pub total_bytes: u64,
    pub writes: u64,
    pub elapsed_ms: u64,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
}

#[derive(Default)]
struct ScanRegistry {
    tracker: BleScanTracker,
    active: bool,
}

fn scan_registry() -> &'static Mutex<ScanRegistry> {
    static REG: OnceLock<Mutex<ScanRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(ScanRegistry::default()))
}

pub fn ble_scan_start() -> u64 {
    let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.active = true;
    reg.tracker.start_scan().0
}

pub fn ble_scan_stop(scan_gen: u64) {
    let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    if reg.tracker.current_generation().0 == scan_gen {
        reg.active = false;
    }
}

pub fn ble_list_discovered_tags() -> Vec<DiscoveredDisplay> {
    let reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.tracker
        .devices()
        .map(|d| DiscoveredDisplay {
            device_key: d.device_key.0.clone(),
            scan_generation: d.scan_generation.0,
            local_name: d.local_name.clone(),
            rssi: d.rssi,
            has_msd: d.msd.is_some(),
            battery_mv: d.msd.map(|m| m.battery_mv),
            temperature_c: d
                .msd
                .map(|m| i8::try_from(m.temperature_half_c / 2).unwrap_or(i8::MAX)),
            msd_error: d.msd_error.map(|e| format!("{e:?}")),
        })
        .collect()
}

pub fn ble_ingest_advertisement(input: BleAdvInput) -> BleIngestResult {
    let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    if !reg.active || reg.tracker.current_generation().0 != input.scan_generation {
        return BleIngestResult {
            accepted: false,
            status: "stale_generation".to_owned(),
            tag: None,
        };
    }

    let mac_hint = input.mac_hint.as_ref().and_then(|bytes| {
        if bytes.len() == 6 {
            Some([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]])
        } else {
            None
        }
    });
    let msd_entries: Vec<BleManufacturerPayload<'_>> = input
        .manufacturer_entries
        .iter()
        .map(|e| BleManufacturerPayload::Separated {
            company_id: e.company_id,
            payload: e.payload.as_slice(),
        })
        .collect();
    let adv_input = BleAdvertisementInput {
        device_key: BleDeviceKey(input.device_key.clone()),
        scan_generation: ScanGeneration(input.scan_generation),
        local_name: input.local_name.clone(),
        service_uuids_16: &input.service_uuids_16,
        manufacturer_data: &msd_entries,
        mac_hint,
        rssi: input.rssi,
    };

    match reg.tracker.ingest(&adv_input) {
        Ok(true) => {
            let discovered = reg
                .tracker
                .devices()
                .find(|d| d.device_key.0 == input.device_key);
            if let Some(d) = discovered {
                if let Some(msd) = d.msd {
                    if matches!(
                        msd.format,
                        od_proto::identity::MsdFormat::V1 { flags, .. } if flags.reboot_flag()
                    ) {
                        device_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .invalidate_for_reboot(&input.device_key);
                    }
                }
            }
            let tag = discovered.map(|d| DiscoveredDisplay {
                device_key: d.device_key.0.clone(),
                scan_generation: d.scan_generation.0,
                local_name: d.local_name.clone(),
                rssi: d.rssi,
                has_msd: d.msd.is_some(),
                battery_mv: d.msd.map(|m| m.battery_mv),
                temperature_c: d
                    .msd
                    .map(|m| i8::try_from(m.temperature_half_c / 2).unwrap_or(i8::MAX)),
                msd_error: d.msd_error.map(|e| format!("{e:?}")),
            });
            BleIngestResult {
                accepted: true,
                status: "ok".to_owned(),
                tag,
            }
        }
        Ok(false) => BleIngestResult {
            accepted: false,
            status: "stale_generation".to_owned(),
            tag: None,
        },
        Err(err) => BleIngestResult {
            accepted: false,
            status: format!("{err:?}"),
            tag: None,
        },
    }
}

pub(crate) struct PreparedUploadFrame {
    pub(crate) device_key: String,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) scheme: ColorScheme,
    pub(crate) drive_mode: Option<u8>,
    pub(crate) config_generation: u64,
    pub(crate) palette_sha256: [u8; 32],
    pub(crate) gray4_code_map: Option<[u8; 4]>,
    pub(crate) frame: IndexedFrame,
}

impl PreparedUploadFrame {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn matches(
        &self,
        device_key: &str,
        width: u16,
        height: u16,
        scheme: ColorScheme,
        drive_mode: Option<u8>,
        config_generation: u64,
        palette_sha256: [u8; 32],
        gray4_code_map: Option<[u8; 4]>,
    ) -> bool {
        self.device_key == device_key
            && self.width == width
            && self.height == height
            && self.scheme == scheme
            && self.drive_mode == drive_mode
            && self.config_generation == config_generation
            && self.palette_sha256 == palette_sha256
            && self.gray4_code_map == gray4_code_map
    }
}

/// Pure read-mostly cross-session cache of probed tag metadata, palettes,
/// pre-dithered upload frames, and verified mono partial baselines shared
/// between BLE and LAN uploads.
///
/// Holds NO connections, NO sessions, NO sinks, and NO wakers.
#[derive(Default)]
pub(crate) struct DeviceCache {
    pub(crate) known_panels: HashMap<String, (u16, u16, ColorScheme)>,
    pub(crate) known_palettes: HashMap<(String, u8, Option<u8>), DisplayPalette>,
    pub(crate) known_configs: HashMap<String, ProbedDisplayConfig>,
    pub(crate) known_snapshots: HashMap<String, od_host::coordinator::types::DeviceSnapshot>,
    pub(crate) known_baselines: HashMap<String, (u32, IndexedFrame)>,
    pub(crate) prepared_frames: HashMap<u64, PreparedUploadFrame>,
    pub(crate) device_generations: HashMap<String, u64>,
    pub(crate) cache_file_path: Option<std::path::PathBuf>,
}

const MAX_PREPARED_FRAMES: usize = 8;

impl DeviceCache {
    fn persist_snapshots_best_effort(&self) {
        let Some(path) = self.cache_file_path.as_ref() else {
            return;
        };
        let mut map = std::collections::BTreeMap::new();
        for (key, snap) in &self.known_snapshots {
            if let Some(cached) =
                od_host::coordinator::types::CachedTagSnapshot::from_device_snapshot(snap)
            {
                map.insert(key.clone(), cached);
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

    fn load_snapshots_from_disk(&mut self) {
        let Some(path) = self.cache_file_path.as_ref() else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(map) = serde_json::from_slice::<
            std::collections::BTreeMap<String, od_host::coordinator::types::CachedTagSnapshot>,
        >(&bytes) else {
            return;
        };
        for (key, cached) in map {
            let snap = cached.into_device_snapshot(DeviceId(0));
            let Some((panel_w, panel_h)) = snap.panel else {
                continue;
            };
            let probed_scheme = resolve_probed_scheme(&snap, 0xFF);
            let probed_cfg =
                build_probed_tag_config(&key, true, panel_w, panel_h, probed_scheme, &snap);
            self.known_panels
                .entry(key.clone())
                .or_insert((panel_w, panel_h, probed_scheme));
            self.known_configs.entry(key.clone()).or_insert(probed_cfg);
            self.known_snapshots.entry(key).or_insert(snap);
        }
    }
    pub(crate) fn lookup_partial_baseline(
        &self,
        device_key: &str,
        frame: &IndexedFrame,
    ) -> Option<(u32, IndexedFrame)> {
        if frame.scheme != ColorScheme::Mono1Bpp {
            return None;
        }
        self.known_baselines
            .get(device_key)
            .filter(|(_, prev)| {
                prev.width == frame.width
                    && prev.height == frame.height
                    && prev.scheme == ColorScheme::Mono1Bpp
            })
            .cloned()
    }

    pub(crate) fn config_generation(&self, device_key: &str) -> u64 {
        self.device_generations
            .get(device_key)
            .copied()
            .unwrap_or(0)
    }

    fn bump_config_generation(&mut self, device_key: &str) -> u64 {
        let entry = self
            .device_generations
            .entry(device_key.to_owned())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub(crate) fn invalidate_baseline(&mut self, device_key: &str) {
        self.known_baselines.remove(device_key);
    }

    /// Invalidates partial baseline, prepared upload frames, and cached display
    /// config/snapshot when a tag advertises `reboot_flag` (a reboot may reflect
    /// changed Flex display parameters such as gray4 <-> mono or a new gray4
    /// code map, `OD-154` / `B3`).
    pub(crate) fn invalidate_for_reboot(&mut self, device_key: &str) {
        self.bump_config_generation(device_key);
        self.prepared_frames
            .retain(|_, p| p.device_key != device_key);
        self.known_baselines.remove(device_key);
        let removed_snap = self.known_snapshots.remove(device_key).is_some();
        self.known_panels.remove(device_key);
        self.known_configs.remove(device_key);
        self.known_palettes.retain(|(k, _, _), _| k != device_key);
        if removed_snap {
            self.persist_snapshots_best_effort();
        }
    }

    pub(crate) fn record_upload_outcome(
        &mut self,
        device_key: &str,
        frame: &IndexedFrame,
        out: &od_host::update::UpdateOutcome,
    ) {
        if frame.scheme == ColorScheme::Mono1Bpp {
            if let Some(new_etag) = out.committed_etag {
                self.known_baselines
                    .insert(device_key.to_owned(), (new_etag, frame.clone()));
            } else if !out.unchanged {
                self.known_baselines.remove(device_key);
            }
        } else {
            self.known_baselines.remove(device_key);
        }
    }
}

pub(crate) fn device_cache() -> &'static Mutex<DeviceCache> {
    static CACHE: OnceLock<Mutex<DeviceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DeviceCache::default()))
}

/// Initializes persistent tag snapshot caching in the same directory as the
/// mirror state store (shared across foreground Flutter and Android headless
/// background engines, `OD-154`).
pub(crate) fn init_tag_cache_from_store_path(store_path: &str) {
    let p = std::path::Path::new(store_path);
    let cache_path = p
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("tag_config_cache_v1.json"))
        .unwrap_or_else(|| std::path::PathBuf::from("tag_config_cache_v1.json"));
    let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.cache_file_path.as_ref() != Some(&cache_path) {
        cache.cache_file_path = Some(cache_path);
        cache.load_snapshots_from_disk();
    }
}

/// Discards any pre-dithered frame associated with `job_id` when the job is
/// released or cancelled before `run_upload` consumes it.
pub(crate) fn discard_prepared_upload_frame(job_id: u64) {
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .prepared_frames
        .remove(&job_id);
}

/// Pre-dithers an upload frame *before* opening a BLE connection whenever the
/// tag's [`DeviceSnapshot`] is already cached (`OD-154`). Returns `Ok(true)` if
/// a frame was prepared and cached for `req.job_id`, or `Ok(false)` on cache miss.
pub fn ble_prepare_upload_frame(req: BleUploadSessionRequest) -> Result<bool, String> {
    if req.fixture_name.is_some() || (req.rgba.is_empty() && req.encoded_image.is_empty()) {
        return Ok(false);
    }
    let (snap, config_generation) = {
        let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        let snap = cache
            .known_snapshots
            .get(&req.device_key)
            .filter(|s| s.panel.is_some())
            .cloned();
        let gen = cache.config_generation(&req.device_key);
        (snap, gen)
    };
    let Some(snap) = snap else {
        return Ok(false);
    };
    let (panel_w, panel_h) = snap.panel.unwrap_or((req.width, req.height));
    if panel_w == 0 || panel_h == 0 {
        return Ok(false);
    }
    let probed_scheme = resolve_probed_scheme(&snap, req.color_scheme_wire);
    let (scheme, resolved_drive_mode) = resolve_upload_scheme_and_mode(
        Some(&snap),
        probed_scheme,
        req.color_scheme_wire,
        req.drive_mode,
    )?;
    let palette = resolve_device_palette(
        &req.device_key,
        scheme,
        resolved_drive_mode,
        &snap.calibrations,
    )?;
    let palette_sha256 = palette.provenance().sha256;
    let gray4_code_map = snap.gray4_code_map;
    let mut frame = dither_upload_input(
        panel_w,
        panel_h,
        scheme,
        &palette,
        &DitherInput {
            rgba: req.rgba,
            encoded_image: req.encoded_image,
            rotation_deg: req.rotation_deg,
            fit_mode: req.fit_mode,
            contrast: req.contrast,
            auto_contrast: req.auto_contrast,
            algorithm: req.algorithm,
        },
    )?;
    if frame.scheme == ColorScheme::Gray4Bpp2 {
        if let Some(target_map) = gray4_code_map {
            remap_gray4_pixels(&mut frame.pixels, target_map);
        }
    }
    let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.config_generation(&req.device_key) != config_generation {
        return Ok(false);
    }
    cache
        .known_panels
        .insert(req.device_key.clone(), (panel_w, panel_h, probed_scheme));
    cache.known_palettes.insert(
        (req.device_key.clone(), scheme as u8, resolved_drive_mode),
        palette,
    );
    if cache.prepared_frames.len() >= MAX_PREPARED_FRAMES {
        if let Some(evict_id) = cache.prepared_frames.keys().next().copied() {
            cache.prepared_frames.remove(&evict_id);
        }
    }
    cache.prepared_frames.insert(
        req.job_id,
        PreparedUploadFrame {
            device_key: req.device_key,
            width: panel_w,
            height: panel_h,
            scheme,
            drive_mode: resolved_drive_mode,
            config_generation,
            palette_sha256,
            gray4_code_map,
            frame,
        },
    );
    Ok(true)
}

fn next_owner_counter() -> &'static AtomicU64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    &COUNTER
}

fn next_connection_generation() -> u64 {
    static GEN: AtomicU64 = AtomicU64::new(1);
    GEN.fetch_add(1, Ordering::Relaxed)
}

pub fn ble_allocate_owner_id() -> u64 {
    next_owner_counter().fetch_add(1, Ordering::Relaxed)
}

/// Result of attempting to acquire the process-wide exclusive target lease (`OD-149`).
///
/// This narrow exclusivity boundary delegates transport execution and protocol state to
/// `od-host` (`OD-30`) while enforcing ONE active operation per canonical target across
/// both BLE and LAN coordinators and across competing Flutter engines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetLeaseGrant {
    pub acquired: bool,
    pub canonical_target_id: String,
    pub owner_id: u64,
    pub attempt_id: u64,
    pub connection_generation: u64,
    pub holder_owner_id: Option<u64>,
    pub holder_route: Option<String>,
    pub holder_retiring: bool,
}

impl From<od_host::target_lease::TargetLeaseOutcome> for TargetLeaseGrant {
    fn from(o: od_host::target_lease::TargetLeaseOutcome) -> Self {
        Self {
            acquired: o.acquired,
            canonical_target_id: o.canonical_target_id,
            owner_id: o.owner_id,
            attempt_id: o.attempt_id,
            connection_generation: o.connection_generation,
            holder_owner_id: o.holder_owner_id,
            holder_route: o.holder_route,
            holder_retiring: o.holder_retiring,
        }
    }
}

#[derive(Default)]
struct TargetLeaseRegistry {
    leases: od_host::target_lease::TargetLeaseTable,
    active_links: HashMap<(u64, u64), Weak<Mutex<BleLinkInner>>>,
}

fn target_lease_registry() -> &'static Mutex<TargetLeaseRegistry> {
    static REGISTRY: OnceLock<Mutex<TargetLeaseRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(TargetLeaseRegistry::default()))
}

/// Acquires the process-wide exclusive lease for `canonical_target_id` across both
/// BLE and LAN routes. Distinct canonical targets never block each other.
pub fn transport_try_acquire_target_lease(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    job_id: u64,
    route_kind: String,
) -> TargetLeaseGrant {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.leases
        .try_acquire(
            canonical_target_id,
            owner_id,
            attempt_id,
            job_id,
            route_kind,
            next_connection_generation,
        )
        .into()
}

/// Marks an active lease as retiring while keeping the target reservation HELD
/// until cleanup/disconnect completes (`OD-149`).
pub fn transport_mark_lease_retiring(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.leases.mark_retiring(
        &canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    )
}

/// Releases the target lease iff `(owner_id, attempt_id, connection_generation)`
/// all match. Must only be called AFTER disconnect/cleanup completes (`OD-149`).
pub fn transport_release_target_lease(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(removed) = reg.leases.release(
        &canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    ) {
        reg.active_links.remove(&(removed.owner_id, removed.job_id));
        true
    } else {
        false
    }
}

/// Forcibly retires all target leases owned by `owner_id` (used by engine-independent
/// Android detach hooks when a headless Flutter engine is destroyed before Dart
/// cleanup can run). Cancels active jobs and disconnects live `BleLink` handles
/// outside the lease lock before returning the number of retired leases.
pub fn transport_retire_owner_leases(owner_id: u64) -> u32 {
    let (retired_jobs, links_to_disconnect) = {
        let mut reg = target_lease_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let jobs = reg.leases.retire_owner(owner_id);
        let mut links = Vec::new();
        reg.active_links.retain(|(link_owner, _), weak| {
            if *link_owner == owner_id {
                if let Some(arc) = weak.upgrade() {
                    links.push(arc);
                }
                false
            } else {
                weak.strong_count() > 0
            }
        });
        (jobs, links)
    };

    for job_id in &retired_jobs {
        if *job_id > 0 {
            let _ = crate::api::cancel_upload(*job_id);
        }
    }
    for link_arc in links_to_disconnect {
        let handle = BleLinkHandle { inner: link_arc };
        let _ = handle.on_disconnected("owner_engine_destroyed".to_owned());
    }
    u32::try_from(retired_jobs.len()).unwrap_or(u32::MAX)
}

/// Returns the number of currently active process-wide target leases.
pub fn transport_active_lease_count() -> u32 {
    let reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    u32::try_from(reg.leases.len()).unwrap_or(u32::MAX)
}

/// Returns `true` if `canonical_target_id` currently has an active or retiring lease.
pub fn transport_is_target_leased(canonical_target_id: String) -> bool {
    let reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.leases.is_leased(&canonical_target_id)
}

/// RAII lease guard used by direct Rust LAN entrypoints when no outer caller lease
/// is already held for `(canonical_target_id, job_id)`.
pub(crate) struct ScopedTargetLease {
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
}

impl Drop for ScopedTargetLease {
    fn drop(&mut self) {
        let _ = transport_release_target_lease(
            self.canonical_target_id.clone(),
            self.owner_id,
            self.attempt_id,
            self.connection_generation,
        );
    }
}

/// Ensures `canonical_target_id` is either already leased by `job_id` (from an outer
/// `TransportRunner` admission) or acquires a scoped RAII lease for direct Rust callers.
/// Rejects immediately if another job holds the target.
pub(crate) fn check_or_acquire_route_lease(
    canonical_target_id: &str,
    job_id: u64,
    route_kind: &str,
) -> Result<Option<ScopedTargetLease>, String> {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match reg.leases.check_or_acquire_route(
        canonical_target_id,
        job_id,
        route_kind,
        next_connection_generation,
    )? {
        None => Ok(None),
        Some(connection_generation) => Ok(Some(ScopedTargetLease {
            canonical_target_id: canonical_target_id.to_owned(),
            owner_id: 0,
            attempt_id: job_id,
            connection_generation,
        })),
    }
}

/// Acquires a process-wide per-device exclusive BLE lease for `device_key`
/// bound to `(owner_id, job_id)`. Delegates to the unified target lease registry.
pub fn ble_try_acquire_device_lease(device_key: String, owner_id: u64, job_id: u64) -> bool {
    transport_try_acquire_target_lease(device_key, owner_id, job_id, job_id, "ble".to_owned())
        .acquired
}

/// Releases the per-device BLE lease iff currently held by `(owner_id, job_id)`.
pub fn ble_release_device_lease(device_key: String, owner_id: u64, job_id: u64) -> bool {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if reg
        .leases
        .release_by_owner_job(&device_key, owner_id, job_id)
    {
        reg.active_links.remove(&(owner_id, job_id));
        true
    } else {
        false
    }
}

/// Releases all per-device leases held by `owner_id` and cancels their active jobs.
pub fn ble_release_owner_leases(owner_id: u64) -> u32 {
    transport_retire_owner_leases(owner_id)
}

/// Android JNI entrypoint invoked by `TransportOwnerNativeBridge` when a headless
/// or Activity Flutter engine is torn down before Dart cleanup can complete (`OD-149`).
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_opendisplay_opendisplay_1studio_TransportOwnerNativeBridge_nativeRetireOwnerLeases(
    _env: *mut core::ffi::c_void,
    _class: *mut core::ffi::c_void,
    owner_id: i64,
) -> i32 {
    if owner_id <= 0 {
        return 0;
    }
    let retired = transport_retire_owner_leases(owner_id as u64);
    i32::try_from(retired).unwrap_or(i32::MAX)
}

type TxSinkFn = Arc<dyn Fn(BleTxCommand) + Send + Sync>;
type ProgressSinkFn = Arc<dyn Fn(TransferProgressEvent) + Send + Sync>;

struct BleLinkInner {
    device_key: String,
    disc: BleGattDiscoveryResult,
    limits: BleMtuLimits,
    physically_disconnected: bool,
    session: Option<BleAdapterSession>,
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    session_epoch: u64,
    next_link_write_token: u64,
    pending_writes: HashMap<u64, (u64, BleWriteToken, WriteId)>,
    events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
    tx_sink: Option<TxSinkFn>,
    progress_sink: Option<ProgressSinkFn>,
    job_id: u64,
    expected_total_bytes: u64,
    wire_payload_bytes_sent: u64,
    wire_payload_bytes_acked: u64,
    last_progress_emit_ms: u64,
    last_progress_fraction: f64,
    active_panel_width: u16,
    active_panel_height: u16,
    active_color_scheme_wire: u8,
    actually_compressed: bool,
    metrics: TransportMetrics,
    start_instant: Instant,
}

impl BleLinkInner {
    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.start_instant.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn reset_wire_payload_for_start(&mut self) {
        self.wire_payload_bytes_sent = 0;
        self.wire_payload_bytes_acked = 0;
    }

    fn push_event(&mut self, ev: CoordinatorEvent) {
        self.events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }

    fn emit_progress(
        &mut self,
        stage: &str,
        fraction: f64,
        bytes_sent: u64,
        bytes_acked: u64,
        total_bytes: u64,
    ) {
        let elapsed_ms = self.elapsed_us() / 1_000;
        let clamped = fraction.clamp(0.0, 1.0);
        let clamped_sent = if total_bytes > 0 {
            bytes_sent.min(total_bytes)
        } else {
            bytes_sent
        };
        let clamped_acked = bytes_acked.min(clamped_sent);
        self.last_progress_emit_ms = elapsed_ms;
        self.last_progress_fraction = clamped;
        if let Some(sink) = &self.progress_sink {
            sink(TransferProgressEvent {
                job_id: self.job_id,
                stage: stage.to_owned(),
                fraction: clamped,
                bytes_sent: clamped_sent,
                bytes_acked: clamped_acked,
                total_bytes,
                writes: self.metrics.image_writes as u64,
                elapsed_ms,
                panel_width: self.active_panel_width,
                panel_height: self.active_panel_height,
                color_scheme_wire: self.active_color_scheme_wire,
            });
        }
    }

    fn emit_terminal_progress(&mut self, stage: &str, fallback_total: u64) {
        let total = if self.expected_total_bytes > 0 {
            self.expected_total_bytes
        } else {
            fallback_total
        };
        let (fraction, bytes_sent, bytes_acked) = if stage == "completed" {
            (1.0, total, total)
        } else {
            (
                self.last_progress_fraction.clamp(0.0, 1.0),
                self.wire_payload_bytes_sent.min(total),
                self.wire_payload_bytes_acked.min(total),
            )
        };
        self.emit_progress(stage, fraction, bytes_sent, bytes_acked, total);
    }

    fn dispatch_rx_frames(&mut self, frames: Vec<Vec<u8>>, elapsed_us: u64) {
        for frame in frames {
            let label = opcode_label("rx", &frame);
            if matches!(label, "DIRECT_END_ACK" | "PIPE_END_ACK") {
                self.metrics.end_ack_us = Some(elapsed_us);
                let total = if self.expected_total_bytes > 0 {
                    self.expected_total_bytes
                } else {
                    self.wire_payload_bytes_sent
                        .max(self.metrics.encoded_bytes as u64)
                };
                self.wire_payload_bytes_sent = total;
                self.wire_payload_bytes_acked = total;
                self.emit_progress("refreshing", UPLOAD_PROGRESS_END, total, total, total);
            } else if label == "REFRESH_COMPLETE" {
                self.metrics.refresh_us = Some(elapsed_us);
            }
            self.metrics.record_command(CommandTimingEvent {
                offset_us: elapsed_us,
                dir: "rx",
                label,
                bytes: frame.len(),
            });
            let ev = CoordinatorEvent::Notification {
                device_id: self.device_id,
                handle: self.handle,
                generation: self.generation,
                frame,
            };
            self.push_event(ev);
        }
    }
}

/// Self-contained per-connection BLE session handle owned directly by Dart.
#[derive(Clone)]
pub struct BleLinkHandle {
    inner: Arc<Mutex<BleLinkInner>>,
}

impl BleLinkHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        device_key: String,
        write: bool,
        write_without_response: bool,
        notify: bool,
        att_mtu: Option<u32>,
        max_write_override: Option<u32>,
        max_write_nr_override: Option<u32>,
    ) -> Result<Self, String> {
        let candidates = [BleCharacteristicCandidate {
            service_uuid_16: OPENDISPLAY_SERVICE_UUID_16,
            char_uuid_16: OPENDISPLAY_CHAR_UUID_16,
            props: BleCharacteristicProps {
                write,
                write_without_response,
                notify,
            },
        }];
        let disc = discover_opendisplay_characteristic(&candidates).map_err(|e| e.to_string())?;
        let limits = BleMtuLimits::from_att_mtu(
            att_mtu.map(|m| m as usize),
            max_write_override.map(|v| v as usize),
            max_write_nr_override.map(|v| v as usize),
        );
        let mut sess = BleAdapterSession::new(BleConnectionId(1), disc, limits, false, 4);
        sess.install_listener().map_err(|e| e.to_string())?;
        sess.finish_subscribe(Ok(())).map_err(|e| e.to_string())?;

        Ok(Self {
            inner: Arc::new(Mutex::new(BleLinkInner {
                device_key,
                disc,
                limits,
                physically_disconnected: false,
                session: Some(sess),
                device_id: DeviceId(0),
                handle: ConnectionHandle(1),
                generation: ConnectionGeneration(0),
                session_epoch: 1,
                next_link_write_token: 1,
                pending_writes: HashMap::new(),
                events: VecDeque::new(),
                waker: None,
                tx_sink: None,
                progress_sink: None,
                job_id: 0,
                expected_total_bytes: 0,
                wire_payload_bytes_sent: 0,
                wire_payload_bytes_acked: 0,
                last_progress_emit_ms: 0,
                last_progress_fraction: 0.0,
                active_panel_width: 0,
                active_panel_height: 0,
                active_color_scheme_wire: 0xFF,
                actually_compressed: false,
                metrics: TransportMetrics::default(),
                start_instant: Instant::now(),
            })),
        })
    }

    pub fn open_tx_stream(&self, sink: StreamSink<BleTxCommand>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tx_sink = Some(Arc::new(move |cmd| {
            let _ = sink.add(cmd);
        }));
    }

    pub fn open_progress_stream(&self, sink: StreamSink<TransferProgressEvent>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.progress_sink = Some(Arc::new(move |ev| {
            let _ = sink.add(ev);
        }));
    }

    /// Associates this link with `(owner_id, job_id)` so forced engine retirement
    /// (`transport_retire_owner_leases`) can disconnect it even if the Dart isolate
    /// is destroyed before cleanup runs (`OD-149`).
    pub fn bind_owner_job(&self, owner_id: u64, job_id: u64) {
        let mut reg = target_lease_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.active_links
            .insert((owner_id, job_id), Arc::downgrade(&self.inner));
    }

    #[cfg(test)]
    fn set_test_tx_handler(&self, handler: impl Fn(BleTxCommand) + Send + Sync + 'static) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tx_sink = Some(Arc::new(handler));
    }

    #[cfg(test)]
    fn set_test_progress_handler(
        &self,
        handler: impl Fn(TransferProgressEvent) + Send + Sync + 'static,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.progress_sink = Some(Arc::new(handler));
    }

    pub fn on_write_complete(&self, write_token: u64, error: Option<String>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_us = inner.elapsed_us();
        let Some((write_epoch, session_token, coord_write_id)) =
            inner.pending_writes.remove(&write_token)
        else {
            return false;
        };
        if write_epoch != inner.session_epoch {
            return false;
        }
        let Some(sess) = inner.session.as_mut() else {
            return false;
        };
        let accepted = match &error {
            None => sess
                .on_write_completed(BleConnectionId(1), session_token)
                .unwrap_or(false),
            Some(_) => sess.on_write_failed(BleConnectionId(1), session_token),
        };
        if !accepted {
            return false;
        }
        let mut frames = Vec::new();
        if error.is_none() {
            while let Some(ev) = sess.pop_event() {
                if let BleSessionEvent::Notification { frame, .. } = ev {
                    frames.push(frame);
                }
            }
        }
        let device_id = inner.device_id;
        let handle = inner.handle;
        let generation = inner.generation;
        if let Some(err) = error {
            inner.push_event(CoordinatorEvent::WriteFailed {
                device_id,
                handle,
                generation,
                write_id: coord_write_id,
                reason: err,
            });
        } else {
            inner.dispatch_rx_frames(frames, elapsed_us);
            inner.metrics.last_local_complete_us = Some(elapsed_us);
            inner.push_event(CoordinatorEvent::WriteCompleted {
                device_id,
                handle,
                generation,
                write_id: coord_write_id,
            });
        }
        true
    }

    pub fn on_notification(&self, data: Vec<u8>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_us = inner.elapsed_us();
        let Some(sess) = inner.session.as_mut() else {
            return false;
        };
        let ok = sess
            .on_notification(BleConnectionId(1), data)
            .unwrap_or(false);
        if !ok {
            return false;
        }
        let mut frames = Vec::new();
        while let Some(ev) = sess.pop_event() {
            if let BleSessionEvent::Notification { frame, .. } = ev {
                frames.push(frame);
            }
        }
        inner.dispatch_rx_frames(frames, elapsed_us);
        true
    }

    pub fn on_disconnected(&self, reason: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.physically_disconnected = true;
        let Some(mut sess) = inner.session.take() else {
            return false;
        };
        let _ = sess.retire(&reason);
        let ev = CoordinatorEvent::Disconnected {
            device_id: inner.device_id,
            handle: inner.handle,
            generation: inner.generation,
        };
        inner.push_event(ev);
        true
    }

    fn limits_snapshot(&self) -> (Option<u32>, u32, u32) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = inner.session.as_ref() {
            let lim = sess.limits();
            return (
                lim.negotiated_att_mtu.map(|m| m as u32),
                lim.max_write_value as u32,
                lim.max_write_nr_value as u32,
            );
        }
        (None, 20, 20)
    }

    fn metrics_snapshot(&self) -> TransportMetrics {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics
            .clone()
    }

    fn reset_attempt_metrics(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.metrics = TransportMetrics::default();
        inner.start_instant = Instant::now();
    }

    pub async fn probe(
        &self,
        job_id: u64,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<ProbedDisplayConfig, String> {
        let device_key = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job_id = job_id;
            inner.start_instant = Instant::now();
            inner.device_key.clone()
        };
        let mut transport = BleLinkTransport { link: self.clone() };
        let ProbeOutput {
            snap,
            config_read_ok,
            ..
        } = match run_probe_phase(&device_key, None, &mut transport, &cancel_flag).await? {
            ProbeResult::Completed(out) => *out,
            ProbeResult::Cancelled => return Err("probe cancelled".to_owned()),
        };

        let (panel_w, panel_h) = snap.panel.unwrap_or((0, 0));
        let probed_scheme = resolve_probed_scheme(&snap, 0xFF);
        let probed_cfg = build_probed_tag_config(
            &device_key,
            config_read_ok,
            panel_w,
            panel_h,
            probed_scheme,
            &snap,
        );

        if panel_w > 0 && panel_h > 0 {
            let palette =
                resolve_device_palette(&device_key, probed_scheme, None, &snap.calibrations)?;
            let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache
                .known_panels
                .insert(device_key.clone(), (panel_w, panel_h, probed_scheme));
            cache
                .known_palettes
                .insert((device_key.clone(), probed_scheme as u8, None), palette);
            if config_read_ok {
                cache
                    .known_snapshots
                    .insert(device_key.clone(), snap.clone());
                cache.persist_snapshots_best_effort();
            }
            cache.known_configs.insert(device_key, probed_cfg.clone());
        }

        Ok(probed_cfg)
    }

    pub async fn run_upload(
        &self,
        req: BleUploadSessionRequest,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<TransferSessionReport, String> {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job_id = req.job_id;
            inner.expected_total_bytes = 0;
            inner.reset_wire_payload_for_start();
            inner.last_progress_fraction = 0.0;
            inner.active_panel_width = 0;
            inner.active_panel_height = 0;
            inner.active_color_scheme_wire = 0xFF;
            inner.actually_compressed = false;
            inner.metrics = TransportMetrics::default();
            inner.start_instant = Instant::now();
            inner.emit_progress("probing", 0.15, 0, 0, 0);
        }

        let pre_dithered = device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prepared_frames
            .remove(&req.job_id);

        let spec_dither = if req.fixture_name.is_none() && pre_dithered.is_none() {
            let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            let dims = if req.width > 0 && req.height > 0 {
                let cached = cache.known_panels.get(&req.device_key).copied();
                let scheme = if req.color_scheme_wire == 0xFF {
                    cached.map(|c| c.2).unwrap_or(ColorScheme::Mono1Bpp)
                } else {
                    ColorScheme::from_display_config(req.color_scheme_wire)
                        .unwrap_or(ColorScheme::Mono1Bpp)
                };
                Some((req.width, req.height, scheme))
            } else {
                cache.known_panels.get(&req.device_key).copied()
            };
            dims.and_then(|(w, h, scheme)| {
                let pal = cache
                    .known_palettes
                    .get(&(req.device_key.clone(), scheme as u8, req.drive_mode))
                    .cloned()
                    .or_else(|| DisplayPalette::builtin(scheme).ok())?;
                Some((w, h, scheme, pal))
            })
        } else {
            None
        };
        let mut speculative_task = spec_dither.map(|(w, h, scheme, palette)| {
            spawn_dither_task(
                w,
                h,
                scheme,
                palette,
                DitherInput {
                    rgba: req.rgba.clone(),
                    encoded_image: req.encoded_image.clone(),
                    rotation_deg: req.rotation_deg,
                    fit_mode: req.fit_mode.clone(),
                    contrast: req.contrast,
                    auto_contrast: req.auto_contrast,
                    algorithm: req.algorithm.clone(),
                },
            )
        });

        let mut transport = BleLinkTransport { link: self.clone() };
        let panel_hint = (req.width > 0 && req.height > 0).then_some((req.width, req.height));
        let cached_snapshot = device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .known_snapshots
            .get(&req.device_key)
            .filter(|s| s.panel.is_some())
            .cloned();
        let mut was_fresh_probe = false;
        let ProbeOutput {
            coord,
            dev,
            caller,
            clock,
            snap,
            config_read_ok,
        } = if let Some(cached) = cached_snapshot {
            cached_probe_output(&req.device_key, panel_hint, cached)?
        } else {
            was_fresh_probe = true;
            match run_probe_phase(&req.device_key, panel_hint, &mut transport, &cancel_flag).await?
            {
                ProbeResult::Completed(out) => *out,
                ProbeResult::Cancelled => {
                    return Ok(cancelled_ble_report(&req, self, false, 0, 0, 0, 0));
                }
            }
        };

        let (panel_w, panel_h) = snap.panel.unwrap_or((req.width, req.height));
        let probed_scheme = resolve_probed_scheme(&snap, req.color_scheme_wire);
        let (scheme, resolved_drive_mode) = resolve_upload_scheme_and_mode(
            Some(&snap),
            probed_scheme,
            req.color_scheme_wire,
            req.drive_mode,
        )?;
        if panel_w > 0 && panel_h > 0 {
            let probed_cfg = build_probed_tag_config(
                &req.device_key,
                config_read_ok,
                panel_w,
                panel_h,
                probed_scheme,
                &snap,
            );
            {
                let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .known_configs
                    .insert(req.device_key.clone(), probed_cfg);
                if config_read_ok {
                    cache
                        .known_snapshots
                        .insert(req.device_key.clone(), snap.clone());
                    if was_fresh_probe {
                        cache.persist_snapshots_best_effort();
                    }
                }
            }
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_panel_width = panel_w;
            inner.active_panel_height = panel_h;
            inner.active_color_scheme_wire = scheme as u8;
            inner.emit_progress("probing", 0.20, 0, 0, 0);
        }
        let (att_mtu, max_write_value, max_write_nr_value) = self.limits_snapshot();

        let (mut frame, already_remapped) = if let Some(name) = req.fixture_name.as_deref() {
            (load_named_fixture(name)?, false)
        } else {
            if panel_w == 0 || panel_h == 0 {
                return Err("panel dimensions unknown after ReadConfig".to_owned());
            }
            let palette = resolve_device_palette(
                &req.device_key,
                scheme,
                resolved_drive_mode,
                &snap.calibrations,
            )?;
            let palette_sha256 = palette.provenance().sha256;
            let current_config_gen = {
                let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .known_panels
                    .insert(req.device_key.clone(), (panel_w, panel_h, probed_scheme));
                cache.known_palettes.insert(
                    (req.device_key.clone(), scheme as u8, resolved_drive_mode),
                    palette.clone(),
                );
                cache.config_generation(&req.device_key)
            };
            if let Some(prepared) = pre_dithered.filter(|p| {
                p.matches(
                    &req.device_key,
                    panel_w,
                    panel_h,
                    scheme,
                    resolved_drive_mode,
                    current_config_gen,
                    palette_sha256,
                    snap.gray4_code_map,
                )
            }) {
                (prepared.frame, true)
            } else {
                let f = match speculative_task.take() {
                    Some(task) if task.matches(panel_w, panel_h, scheme, palette_sha256) => {
                        self.inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emit_progress("dithering", 0.22, 0, 0, 0);
                        task.wait().await?
                    }
                    _ => {
                        self.inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emit_progress("dithering", 0.22, 0, 0, 0);
                        spawn_dither_task(
                            panel_w,
                            panel_h,
                            scheme,
                            palette,
                            DitherInput {
                                rgba: req.rgba.clone(),
                                encoded_image: req.encoded_image.clone(),
                                rotation_deg: req.rotation_deg,
                                fit_mode: req.fit_mode.clone(),
                                contrast: req.contrast,
                                auto_contrast: req.auto_contrast,
                                algorithm: req.algorithm.clone(),
                            },
                        )
                        .wait()
                        .await?
                    }
                };
                (f, false)
            }
        };
        if !already_remapped && frame.scheme == ColorScheme::Gray4Bpp2 {
            if let Some(target_map) = snap.gray4_code_map {
                remap_gray4_pixels(&mut frame.pixels, target_map);
            }
        }

        let raw_bytes = frame
            .scheme
            .required_len(frame.width, frame.height)
            .map_err(|e| format!("invalid frame dimensions: {e:?}"))?
            as u64;
        let kind = match req.refresh_mode.as_str() {
            "fast" => UpdateKind::Fast,
            "partial" => UpdateKind::Partial,
            _ => UpdateKind::Full,
        };

        let upload_plan = plan_bridge_upload(
            &req.device_key,
            Some(&snap),
            kind,
            &frame,
            resolved_drive_mode,
        );

        self.reset_attempt_metrics();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job_id = req.job_id;
            inner.expected_total_bytes = 0;
            inner.reset_wire_payload_for_start();
            inner.emit_progress("uploading", 0.25, 0, 0, 0);
        }

        let (display, mut driver) = Display::new(
            dev,
            caller,
            coord,
            FakeAuthenticator::always_succeed(None),
            transport.clone(),
            clock,
        );
        if let BridgeUploadPlan::PartialWithFallback {
            etag, ref before, ..
        } = upload_plan
        {
            driver.seed_verified_baseline(etag, before.clone());
        }

        let update_res = match select2(
            driver.run(),
            Some(async {
                match upload_plan {
                    BridgeUploadPlan::PartialWithFallback {
                        ref before,
                        supports_partial,
                        ..
                    } => {
                        let partial_res = match Diff::between(before, &frame) {
                            Ok(diff) => match display
                                .submit(UpdateKind::Partial, diff, UpdateOptions::default())
                                .await
                            {
                                Ok(job) => {
                                    await_ble_upload_job(self, &display, job, &cancel_flag).await
                                }
                                Err(e) => Err(e),
                            },
                            Err(e) => Err(e),
                        };
                        match partial_res {
                            Ok(out) => Ok(out),
                            Err(UpdateError::Cancelled) => Err(UpdateError::Cancelled),
                            Err(_) => {
                                device_cache()
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .invalidate_baseline(&req.device_key);
                                let job = display
                                    .submit(
                                        UpdateKind::Full,
                                        &frame,
                                        UpdateOptions {
                                            establish_baseline: supports_partial,
                                            ..UpdateOptions::default()
                                        },
                                    )
                                    .await?;
                                await_ble_upload_job(self, &display, job, &cancel_flag).await
                            }
                        }
                    }
                    BridgeUploadPlan::Single {
                        kind,
                        drive_mode,
                        establish_baseline,
                    } => {
                        let job = display
                            .submit(
                                kind,
                                &frame,
                                UpdateOptions {
                                    drive_mode,
                                    establish_baseline,
                                    ..UpdateOptions::default()
                                },
                            )
                            .await?;
                        await_ble_upload_job(self, &display, job, &cancel_flag).await
                    }
                }
            }),
        )
        .await
        {
            Select2::First(()) => Err(UpdateError::Transport("driver exited".to_owned())),
            Select2::Second(res) => res,
        };

        let actually_compressed = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actually_compressed;
        let metrics = self.metrics_snapshot();
        let transfer_us = metrics
            .first_write_us
            .zip(metrics.end_ack_us)
            .and_then(|(a, b)| b.checked_sub(a))
            .unwrap_or(0);
        let refresh_us = metrics
            .end_ack_us
            .zip(metrics.refresh_us)
            .and_then(|(a, b)| b.checked_sub(a))
            .unwrap_or(0);
        let e2e_us = metrics.refresh_us.or(metrics.end_ack_us).unwrap_or(0);

        match update_res {
            Ok(out) => {
                device_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_upload_outcome(&req.device_key, &frame, &out);
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("completed", raw_bytes);
                Ok(TransferSessionReport {
                    job_id: req.job_id,
                    connection_id: 1,
                    device_key: req.device_key,
                    simulated: req.simulated,
                    att_mtu,
                    max_write_value,
                    max_write_nr_value,
                    config_read_ok,
                    panel_width: frame.width,
                    panel_height: frame.height,
                    color_scheme_wire: frame.scheme as u8,
                    compressed_upload: actually_compressed,
                    outcome: "completed".to_owned(),
                    writes: metrics.image_writes as u64,
                    retransmissions: u64::from(out.retransmissions),
                    raw_bytes,
                    encoded_bytes: metrics.encoded_bytes as u64,
                    transfer_us,
                    refresh_us,
                    e2e_us,
                    error: None,
                })
            }
            Err(UpdateError::Cancelled) => {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("cancelled", raw_bytes);
                Ok(cancelled_ble_report(
                    &req,
                    self,
                    config_read_ok,
                    frame.width,
                    frame.height,
                    frame.scheme as u8,
                    raw_bytes,
                ))
            }
            Err(err) => {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("error", raw_bytes);
                let last_ops: Vec<String> = metrics
                    .command_trace
                    .iter()
                    .rev()
                    .take(4)
                    .rev()
                    .map(|ev| format!("{}:{}({}B)", ev.dir, ev.label, ev.bytes))
                    .collect();
                let detail = if last_ops.is_empty() {
                    format!("{err:?}")
                } else {
                    format!(
                        "{err:?} (writes={}, trace=[{}])",
                        metrics.image_writes,
                        last_ops.join(" -> ")
                    )
                };
                Ok(TransferSessionReport {
                    job_id: req.job_id,
                    connection_id: 1,
                    device_key: req.device_key,
                    simulated: req.simulated,
                    att_mtu,
                    max_write_value,
                    max_write_nr_value,
                    config_read_ok,
                    panel_width: frame.width,
                    panel_height: frame.height,
                    color_scheme_wire: frame.scheme as u8,
                    compressed_upload: actually_compressed,
                    outcome: "error".to_owned(),
                    writes: metrics.image_writes as u64,
                    retransmissions: 0,
                    raw_bytes,
                    encoded_bytes: metrics.encoded_bytes as u64,
                    transfer_us,
                    refresh_us,
                    e2e_us,
                    error: Some(detail),
                })
            }
        }
    }
}

#[derive(Clone)]
struct BleLinkTransport {
    link: BleLinkHandle,
}

impl AsyncTransport for BleLinkTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if inner.physically_disconnected {
                        inner.push_event(CoordinatorEvent::ConnectFailed {
                            device_id,
                            route_id,
                            generation,
                            kind: od_host::coordinator::types::ConnectFailureKind::Transport,
                            reason: "physical_link_disconnected".to_owned(),
                        });
                        continue;
                    }
                    if inner.session.is_none() {
                        let mut sess = BleAdapterSession::new(
                            BleConnectionId(1),
                            inner.disc,
                            inner.limits,
                            false,
                            4,
                        );
                        let _ = sess.install_listener();
                        let _ = sess.finish_subscribe(Ok(()));
                        inner.session = Some(sess);
                        inner.session_epoch = inner.session_epoch.wrapping_add(1).max(1);
                    }
                    inner.pending_writes.clear();
                    inner.device_id = device_id;
                    inner.handle = ConnectionHandle(1);
                    inner.generation = generation;
                    inner.push_event(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        handle: ConnectionHandle(1),
                        generation,
                    });
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } => {
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.session_epoch = inner.session_epoch.wrapping_add(1).max(1);
                    inner.pending_writes.clear();
                    if let Some(mut sess) = inner.session.take() {
                        let _ = sess.retire("disconnected");
                    }
                    inner.push_event(CoordinatorEvent::Disconnected {
                        device_id,
                        handle,
                        generation,
                    });
                }
                CoordinatorEffect::CancelConnect { .. } => {
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(mut sess) = inner.session.take() {
                        let _ = sess.retire("connect_cancelled");
                    }
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                    ..
                } => {
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let elapsed_us = inner.elapsed_us();
                    let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
                    let is_image_data =
                        matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA);
                    if is_write_start_op(op) {
                        inner.reset_wire_payload_for_start();
                    }
                    if op == wire::CMD_PIPE_WRITE_START && frame.len() >= 4 {
                        inner.actually_compressed =
                            (frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8)) != 0;
                    } else if op == wire::CMD_DIRECT_WRITE_START {
                        inner.actually_compressed = frame.len() >= 6;
                    }
                    if inner.metrics.first_write_us.is_none() && is_image_data {
                        inner.metrics.first_write_us = Some(elapsed_us);
                    }
                    if is_image_data {
                        let header_len = wire_data_header_len(op);
                        let payload_len =
                            u64::try_from(frame.len().saturating_sub(header_len)).unwrap_or(0);
                        inner.metrics.image_writes += 1;
                        inner.metrics.encoded_bytes += frame.len();
                        inner.wire_payload_bytes_sent =
                            inner.wire_payload_bytes_sent.saturating_add(payload_len);
                        inner.metrics.last_data_submit_us = Some(elapsed_us);
                        let now_ms = elapsed_us / 1_000;
                        if inner.expected_total_bytes > 0
                            && (inner.metrics.image_writes % 4 == 1
                                || now_ms.saturating_sub(inner.last_progress_emit_ms) >= 60)
                        {
                            let total = inner.expected_total_bytes;
                            let sent = inner.wire_payload_bytes_sent.min(total);
                            let acked = inner.wire_payload_bytes_acked.min(sent);
                            let acked_ratio = (acked as f64 / total as f64).clamp(0.0, 1.0);
                            inner.emit_progress(
                                "uploading",
                                UPLOAD_PROGRESS_START + acked_ratio * UPLOAD_PROGRESS_SPAN,
                                sent,
                                acked,
                                total,
                            );
                        }
                    }
                    inner.metrics.record_command(CommandTimingEvent {
                        offset_us: elapsed_us,
                        dir: "tx",
                        label: opcode_label("tx", &frame),
                        bytes: frame.len(),
                    });

                    let write_res = match inner.session.as_mut() {
                        Some(sess) => {
                            let mode = if is_image_data && sess.props().write_without_response {
                                BleWriteMode::WithoutResponse
                            } else if sess.props().write {
                                BleWriteMode::WithResponse
                            } else {
                                BleWriteMode::WithoutResponse
                            };
                            sess.begin_write(mode, &frame).map(|tok| (tok, mode))
                        }
                        None => {
                            inner.push_event(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason: "gatt not ready".to_owned(),
                            });
                            continue;
                        }
                    };

                    let tx_to_send = match write_res {
                        Ok((tok, mode)) => {
                            let link_tok = inner.next_link_write_token;
                            inner.next_link_write_token =
                                inner.next_link_write_token.wrapping_add(1).max(1);
                            let epoch = inner.session_epoch;
                            inner
                                .pending_writes
                                .insert(link_tok, (epoch, tok, write_id));
                            inner.tx_sink.as_ref().map(|sink| {
                                (
                                    Arc::clone(sink),
                                    BleTxCommand {
                                        write_token: link_tok,
                                        with_response: mode == BleWriteMode::WithResponse,
                                        data: frame,
                                    },
                                )
                            })
                        }
                        Err(err) => {
                            inner.push_event(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason: err.to_string(),
                            });
                            None
                        }
                    };
                    drop(inner);
                    if let Some((sink, cmd)) = tx_to_send {
                        sink(cmd);
                    }
                }
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        struct NextEv {
            inner: Arc<Mutex<BleLinkInner>>,
        }
        impl Future for NextEv {
            type Output = Option<CoordinatorEvent>;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ev) = inner.events.pop_front() {
                    Poll::Ready(Some(ev))
                } else {
                    inner.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
        NextEv {
            inner: Arc::clone(&self.link.inner),
        }
        .await
    }
}

#[derive(Clone)]
struct WallAsyncClock {
    origin: Instant,
}

impl WallAsyncClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl AsyncClock for WallAsyncClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn sleep_until(&mut self, deadline_ms: u64) {
        let now = self.now_ms();
        if deadline_ms > now {
            let dur = Duration::from_millis(deadline_ms - now);
            #[cfg(not(target_arch = "wasm32"))]
            {
                if tokio::runtime::Handle::try_current().is_ok() {
                    tokio::time::sleep(dur).await;
                    return;
                }
            }
            let done = Arc::new(AtomicBool::new(false));
            let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let done_bg = Arc::clone(&done);
            let waker_bg = Arc::clone(&waker_slot);
            std::thread::spawn(move || {
                std::thread::sleep(dur);
                done_bg.store(true, Ordering::SeqCst);
                if let Some(w) = waker_bg.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    w.wake();
                }
            });
            std::future::poll_fn(|cx| {
                if done.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    *waker_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(cx.waker().clone());
                    if done.load(Ordering::SeqCst) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }
            })
            .await;
        }
    }
}

enum Select2<A, B> {
    First(A),
    Second(B),
}

async fn select2<A, B, FA: Future<Output = A>, FB: Future<Output = B>>(
    fa: FA,
    fb: Option<FB>,
) -> Select2<A, B> {
    let mut pa = Box::pin(fa);
    match fb {
        None => Select2::First(pa.await),
        Some(fb) => {
            let mut pb = Box::pin(fb);
            std::future::poll_fn(|cx| {
                if let Poll::Ready(a) = pa.as_mut().poll(cx) {
                    return Poll::Ready(Select2::First(a));
                }
                if let Poll::Ready(b) = pb.as_mut().poll(cx) {
                    return Poll::Ready(Select2::Second(b));
                }
                Poll::Pending
            })
            .await
        }
    }
}

type DitherShared = Arc<Mutex<(Option<Result<IndexedFrame, String>>, Option<Waker>)>>;

struct DitherTask {
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette_sha256: [u8; 32],
    shared: DitherShared,
}

impl DitherTask {
    fn matches(
        &self,
        panel_w: u16,
        panel_h: u16,
        scheme: ColorScheme,
        palette_sha256: [u8; 32],
    ) -> bool {
        self.panel_w == panel_w
            && self.panel_h == panel_h
            && self.scheme == scheme
            && self.palette_sha256 == palette_sha256
    }

    async fn wait(self) -> Result<IndexedFrame, String> {
        let shared = self.shared;
        std::future::poll_fn(|cx| {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(res) = guard.0.take() {
                Poll::Ready(res)
            } else {
                guard.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

struct DitherInput {
    rgba: Vec<u8>,
    encoded_image: Vec<u8>,
    rotation_deg: u16,
    fit_mode: String,
    contrast: f64,
    auto_contrast: bool,
    algorithm: String,
}

pub(crate) fn resolve_device_palette(
    device_key: &str,
    scheme: ColorScheme,
    drive_mode: Option<u8>,
    calibrations: &[CalibrationSummary],
) -> Result<DisplayPalette, String> {
    let target_mode = drive_mode.unwrap_or(0);
    let best = calibrations
        .iter()
        .filter(|c| c.mode_index == target_mode || (drive_mode.is_none() && c.mode_index == 0xff))
        .max_by_key(|c| (u8::from(c.mode_index == target_mode), u8::from(c.measured)));

    if let Some(cal) = best {
        let entries: Vec<CalibrationEntry> = cal
            .entries
            .iter()
            .map(|e| CalibrationEntry {
                code: e.code,
                l_x100: e.lab_x100[0],
                a_x100: e.lab_x100[1],
                b_x100: e.lab_x100[2],
            })
            .collect();
        if let Ok(pal) = DisplayPalette::from_calibration(
            format!("device-0xb0:{device_key}"),
            scheme,
            cal.measured,
            &entries,
        ) {
            return Ok(pal);
        }
    }
    DisplayPalette::builtin(scheme).map_err(|e| e.to_string())
}

fn dither_upload_input(
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette: &DisplayPalette,
    input: &DitherInput,
) -> Result<IndexedFrame, String> {
    let algorithm = input
        .algorithm
        .parse::<DitherAlgorithm>()
        .unwrap_or(DitherAlgorithm::Burkes);
    let contrast = if input.contrast.is_finite() && input.contrast >= 0.0 {
        input.contrast
    } else {
        1.0
    };
    let settings = crate::api::resolve_render_settings(
        scheme,
        algorithm,
        contrast,
        1.0,
        1.0,
        input.auto_contrast,
    );
    let rendered = if !input.encoded_image.is_empty() {
        let user_rotation = match input.rotation_deg % 360 {
            90 => Rotation::Deg90,
            180 => Rotation::Deg180,
            270 => Rotation::Deg270,
            _ => Rotation::Deg0,
        };
        let fit = input.fit_mode.parse::<FitMode>().unwrap_or(FitMode::Cover);
        let transform = SourceTransform {
            device_rotation: Rotation::Deg0,
            user_rotation,
            fit,
            background_rgb: [255, 255, 255],
        };
        let (_norm, res) = dither_image_bytes(
            &input.encoded_image,
            panel_w,
            panel_h,
            transform,
            DecodeLimits::default(),
            palette,
            &settings,
        )
        .map_err(|e| format!("{e:?}"))?;
        res
    } else {
        let expected_rgba = usize::from(panel_w) * usize::from(panel_h) * 4;
        let synthetic;
        let rgba: &[u8] = if input.rgba.is_empty() {
            synthetic = synthetic_panel_rgba(panel_w, panel_h);
            &synthetic
        } else if input.rgba.len() == expected_rgba {
            &input.rgba
        } else {
            return Err(format!(
                "invalid rgba length {}, expected {expected_rgba}",
                input.rgba.len()
            ));
        };
        dither_rgba(panel_w, panel_h, rgba, palette, &settings).map_err(|e| e.to_string())?
    };
    Ok(IndexedFrame {
        width: rendered.width,
        height: rendered.height,
        scheme: rendered.scheme,
        layout: FrameLayout::default(),
        pixels: rendered.canonical_pixels,
    })
}

fn spawn_dither_task(
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette: DisplayPalette,
    input: DitherInput,
) -> DitherTask {
    let palette_sha256 = palette.provenance().sha256;
    let shared: DitherShared = Arc::new(Mutex::new((None, None)));
    let bg = Arc::clone(&shared);
    std::thread::spawn(move || {
        let res = dither_upload_input(panel_w, panel_h, scheme, &palette, &input);
        let mut guard = bg.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = Some(res);
        if let Some(w) = guard.1.take() {
            w.wake();
        }
    });
    DitherTask {
        panel_w,
        panel_h,
        scheme,
        palette_sha256,
        shared,
    }
}

struct ProbeOutput {
    coord: Coordinator<MemoryStorage>,
    dev: DeviceId,
    caller: CallerId,
    clock: WallAsyncClock,
    snap: od_host::coordinator::types::DeviceSnapshot,
    config_read_ok: bool,
}

enum ProbeResult {
    Completed(Box<ProbeOutput>),
    Cancelled,
}

fn init_ble_coordinator(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    clock: &WallAsyncClock,
) -> Result<(Coordinator<MemoryStorage>, DeviceId, CallerId), String> {
    let cfg = BLE_TIMEOUT_BUDGET.coordinator_config();
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            clock.now_ms(),
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: device_key.to_owned(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_key.to_owned()),
                hardware_key: Some(HardwareKey::Serial(device_key.to_owned())),
                target_hint: None,
                panel_hint,
                payload: DiscoveryPayload::None,
            },
        )
        .map_err(|e| format!("ble discovery failed: {e:?}"))?;
    Ok((coord, dev, CallerId::new("od-bridge-ble")))
}

/// Builds a ready-to-upload [`ProbeOutput`] from a cached [`DeviceSnapshot`],
/// skipping both `ReadIdent` and `ReadConfig` over BLE (`OD-154`).
fn cached_probe_output(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    cached_snap: od_host::coordinator::types::DeviceSnapshot,
) -> Result<ProbeOutput, String> {
    let clock = WallAsyncClock::new();
    let (mut coord, dev, caller) = init_ble_coordinator(device_key, panel_hint, &clock)?;
    coord.seed_cached_snapshot(dev, &cached_snap);
    Ok(ProbeOutput {
        coord,
        dev,
        caller,
        clock,
        snap: cached_snap,
        config_read_ok: true,
    })
}

async fn run_probe_phase(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    transport: &mut BleLinkTransport,
    cancel_flag: &AtomicBool,
) -> Result<ProbeResult, String> {
    let mut clock = WallAsyncClock::new();
    let (mut coord, dev, caller) = init_ble_coordinator(device_key, panel_hint, &clock)?;

    let mut auth = FakeAuthenticator::always_succeed(None);
    let ident_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .map_err(|e| format!("ReadIdent submit failed: {e:?}"))?;
    let cfg_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .map_err(|e| format!("ReadConfig submit failed: {e:?}"))?;

    let mut ident_done: Option<TerminalOutcome> = None;
    let mut cfg_done: Option<TerminalOutcome> = None;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = transport
                .link
                .on_disconnected("cancelled_during_probe".to_owned());
            return Ok(ProbeResult::Cancelled);
        }
        let now_ms = clock.now_ms();
        let eff = coord.poll(now_ms, &mut auth);
        if !eff.is_empty() {
            transport.dispatch(eff, now_ms).await;
        }
        if ident_done.is_none() {
            if let od_host::coordinator::types::ResultLookup::Completed(out) =
                coord.lookup_result(now_ms, &caller, ident_job)
            {
                let connect_failed = matches!(
                    out,
                    TerminalOutcome::TimedOut {
                        phase: TimeoutPhase::Connect,
                        ..
                    } | TerminalOutcome::Failed {
                        reason: FailureReason::Transport(_),
                        ..
                    }
                );
                if connect_failed {
                    let _ = coord.cancel_job(now_ms, &caller, cfg_job);
                    return Err(format!("BLE connect failed: {out:?}"));
                }
                ident_done = Some(out);
            }
        }
        if cfg_done.is_none() {
            if let od_host::coordinator::types::ResultLookup::Completed(out) =
                coord.lookup_result(now_ms, &caller, cfg_job)
            {
                cfg_done = Some(out);
            }
        }
        if let (Some(_), Some(_)) = (&ident_done, &cfg_done) {
            break;
        }
        let deadline = coord.next_deadline();
        match select2(
            transport.next_event(),
            deadline.map(|d| clock.sleep_until(d)),
        )
        .await
        {
            Select2::First(Some(ev)) => {
                let ev_ms = clock.now_ms();
                let more = coord.handle_event(ev_ms, ev, &mut auth);
                if !more.is_empty() {
                    transport.dispatch(more, ev_ms).await;
                }
            }
            Select2::First(None) => return Err("BLE transport closed during probe".to_owned()),
            Select2::Second(()) => {}
        }
    }

    let snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .ok_or_else(|| "probed device missing from coordinator".to_string())?;
    let config_read_ok = matches!(cfg_done, Some(TerminalOutcome::Completed(_)));
    Ok(ProbeResult::Completed(Box::new(ProbeOutput {
        coord,
        dev,
        caller,
        clock,
        snap,
        config_read_ok,
    })))
}

pub(crate) fn is_write_start_op(op: u32) -> bool {
    matches!(
        op,
        wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_PIPE_WRITE_START
            | wire::CMD_DRIVE_WRITE_START
    )
}

pub(crate) fn wire_data_header_len(op: u32) -> usize {
    match op {
        // Pipe data frame: [0x00, CMD_PIPE_WRITE_DATA (0x81), seq, payload...]
        wire::CMD_PIPE_WRITE_DATA => 3,
        // Direct data frame: [0x00, CMD_DIRECT_WRITE_DATA (0x71), payload...]
        wire::CMD_DIRECT_WRITE_DATA => 2,
        _ => 0,
    }
}

pub(crate) fn resolve_probed_scheme(
    snap: &od_host::coordinator::types::DeviceSnapshot,
    fallback_wire: u8,
) -> ColorScheme {
    snap.drive_capabilities
        .as_ref()
        .and_then(|d| ColorScheme::from_display_config(d.color_scheme()))
        .unwrap_or_else(|| {
            if snap.transfer_capabilities.is_1bpp {
                ColorScheme::Mono1Bpp
            } else {
                ColorScheme::from_display_config(fallback_wire).unwrap_or(ColorScheme::Mono1Bpp)
            }
        })
}

pub(crate) fn mode_requires_old_and_new_planes(
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    drive_mode: Option<u8>,
) -> bool {
    let Some(mode_idx) = drive_mode else {
        return false;
    };
    snap_opt.is_some_and(|snap| {
        snap.drive_modes
            .iter()
            .any(|m| m.mode_index == mode_idx && m.requires_old_and_new_planes)
    })
}

async fn await_ble_upload_job(
    link: &BleLinkHandle,
    display: &Display,
    job: od_host::update::UpdateJob,
    cancel_flag: &AtomicBool,
) -> Result<od_host::update::UpdateOutcome, UpdateError> {
    loop {
        let new_events = display.drain_events();
        if !new_events.is_empty() {
            let mut latest_progress: Option<(u64, u64)> = None;
            for ev in &new_events {
                if let od_host::update::UpdateEventKind::Progress {
                    completed,
                    total: Some(total_bytes),
                    ..
                } = ev.kind
                {
                    if total_bytes > 0 {
                        latest_progress = Some((completed, total_bytes));
                    }
                }
            }
            if let Some((completed, total_bytes)) = latest_progress {
                let mut inner = link.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.expected_total_bytes = total_bytes;
                if inner.metrics.end_ack_us.is_none() {
                    let acked = inner
                        .wire_payload_bytes_acked
                        .max(completed)
                        .min(total_bytes);
                    inner.wire_payload_bytes_acked = acked;
                    let sent = inner.wire_payload_bytes_sent.max(acked).min(total_bytes);
                    let acked_ratio = (acked as f64 / total_bytes as f64).clamp(0.0, 1.0);
                    inner.emit_progress(
                        "uploading",
                        UPLOAD_PROGRESS_START + acked_ratio * UPLOAD_PROGRESS_SPAN,
                        sent,
                        acked,
                        total_bytes,
                    );
                }
            }
        }
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = display.cancel(job).await;
            return Err(UpdateError::Cancelled);
        }
        match select2(
            display.wait_outcome(job),
            Some(WallAsyncClock::new().sleep_until(60)),
        )
        .await
        {
            Select2::First(out) => return out,
            Select2::Second(()) => {}
        }
    }
}

pub(crate) enum BridgeUploadPlan {
    PartialWithFallback {
        etag: u32,
        before: IndexedFrame,
        supports_partial: bool,
    },
    Single {
        kind: UpdateKind,
        drive_mode: Option<u8>,
        establish_baseline: bool,
    },
}

pub(crate) fn plan_bridge_upload(
    device_key: &str,
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    kind: UpdateKind,
    frame: &IndexedFrame,
    resolved_drive_mode: Option<u8>,
) -> BridgeUploadPlan {
    let is_diff_partial_mode = mode_requires_old_and_new_planes(snap_opt, resolved_drive_mode);
    let wants_partial = is_diff_partial_mode || kind == UpdateKind::Partial;
    let supports_partial = snap_opt.is_some_and(|s| s.transfer_capabilities.supports_partial);

    if wants_partial {
        if supports_partial {
            let baseline = device_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lookup_partial_baseline(device_key, frame);
            if let Some((etag, before)) = baseline {
                return BridgeUploadPlan::PartialWithFallback {
                    etag,
                    before,
                    supports_partial,
                };
            }
        }
        return BridgeUploadPlan::Single {
            kind: UpdateKind::Full,
            drive_mode: None,
            establish_baseline: supports_partial && frame.scheme == ColorScheme::Mono1Bpp,
        };
    }

    BridgeUploadPlan::Single {
        kind,
        drive_mode: resolved_drive_mode,
        establish_baseline: kind == UpdateKind::Full
            && resolved_drive_mode.is_none()
            && frame.scheme == ColorScheme::Mono1Bpp
            && supports_partial,
    }
}

pub(crate) fn resolve_upload_scheme_and_mode(
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    probed_scheme: ColorScheme,
    requested_color_scheme_wire: u8,
    requested_drive_mode: Option<u8>,
) -> Result<(ColorScheme, Option<u8>), String> {
    if let Some(mode_idx) = requested_drive_mode {
        if let Some(snap) = snap_opt {
            let mode = snap
                .drive_modes
                .iter()
                .find(|m| m.mode_index == mode_idx)
                .ok_or_else(|| format!("drive mode {mode_idx} not advertised by tag"))?;
            if mode.passes > 1 {
                return Err(format!(
                    "multi-pass drive mode '{}' ({} passes) is not yet supported",
                    mode.name, mode.passes
                ));
            }
            let mode_scheme =
                ColorScheme::from_display_config(mode.color_scheme).ok_or_else(|| {
                    format!(
                        "drive mode '{}' uses unsupported color scheme {}",
                        mode.name, mode.color_scheme
                    )
                })?;
            Ok((mode_scheme, Some(mode_idx)))
        } else {
            let s = ColorScheme::from_display_config(requested_color_scheme_wire)
                .unwrap_or(probed_scheme);
            Ok((s, Some(mode_idx)))
        }
    } else {
        let scheme = if requested_color_scheme_wire == 0xFF {
            probed_scheme
        } else {
            ColorScheme::from_display_config(requested_color_scheme_wire).unwrap_or(probed_scheme)
        };
        let mode_idx = if scheme != probed_scheme {
            if let Some(snap) = snap_opt {
                let found = snap
                    .drive_modes
                    .iter()
                    .find(|m| m.color_scheme == scheme as u8 && m.passes == 1)
                    .map(|m| m.mode_index);
                if found.is_none() && !snap.drive_modes.is_empty() {
                    return Err(format!(
                        "tag does not advertise a single-pass drive mode for color scheme {}",
                        scheme as u8
                    ));
                }
                found
            } else {
                None
            }
        } else {
            None
        };
        Ok((scheme, mode_idx))
    }
}

pub(crate) fn build_probed_tag_config(
    device_key: &str,
    config_read_ok: bool,
    panel_width: u16,
    panel_height: u16,
    probed_scheme: ColorScheme,
    snap: &od_host::coordinator::types::DeviceSnapshot,
) -> ProbedDisplayConfig {
    let drive_modes = snap
        .drive_modes
        .iter()
        .map(|m| DisplayDriveMode {
            mode_index: m.mode_index,
            name: m.name.clone(),
            color_scheme_wire: m.color_scheme,
            passes: m.passes,
            supported: m.passes == 1 && ColorScheme::from_display_config(m.color_scheme).is_some(),
        })
        .collect();
    let meta = snap.config_metadata.as_ref();
    ProbedDisplayConfig {
        device_key: device_key.to_owned(),
        config_read_ok,
        panel_width,
        panel_height,
        color_scheme_wire: probed_scheme as u8,
        has_calibration: !snap.calibrations.is_empty(),
        drive_modes,
        friendly_name: meta.and_then(|m| m.friendly_name.clone()),
        model_name: meta.and_then(|m| m.model_name.clone()),
        manufacturer_name: meta.and_then(|m| m.manufacturer_name.clone()),
        device_location: meta.and_then(|m| m.device_location.clone()),
        active_width_mm: meta.map_or(0, |m| m.active_width_mm),
        active_height_mm: meta.map_or(0, |m| m.active_height_mm),
        screen_diagonal_tenths_inch: meta.map_or(0, |m| m.screen_diagonal_tenths_inch),
        display_count: meta.map_or(0, |m| m.display_count),
    }
}

pub fn ble_get_cached_tag_config(device_key: String) -> Option<ProbedDisplayConfig> {
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .known_configs
        .get(&device_key)
        .cloned()
}

pub(crate) fn remap_gray4_pixels(pixels: &mut [u8], target_map: [u8; 4]) {
    const INV_DEFAULT: [u8; 4] = [3, 1, 2, 0];
    for p in pixels.iter_mut() {
        let code = target_map[usize::from(*p & 0x03)];
        *p = INV_DEFAULT[usize::from(code & 0x03)];
    }
}

fn cancelled_ble_report(
    req: &BleUploadSessionRequest,
    link: &BleLinkHandle,
    config_read_ok: bool,
    panel_width: u16,
    panel_height: u16,
    color_scheme_wire: u8,
    raw_bytes: u64,
) -> TransferSessionReport {
    let (att_mtu, max_write_value, max_write_nr_value) = link.limits_snapshot();
    let actually_compressed = link
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .actually_compressed;
    let metrics = link.metrics_snapshot();
    TransferSessionReport {
        job_id: req.job_id,
        connection_id: 1,
        device_key: req.device_key.clone(),
        simulated: req.simulated,
        att_mtu,
        max_write_value,
        max_write_nr_value,
        config_read_ok,
        panel_width,
        panel_height,
        color_scheme_wire,
        compressed_upload: actually_compressed,
        outcome: "cancelled".to_owned(),
        writes: metrics.image_writes as u64,
        retransmissions: 0,
        raw_bytes,
        encoded_bytes: metrics.encoded_bytes as u64,
        transfer_us: 0,
        refresh_us: 0,
        e2e_us: 0,
        error: None,
    }
}

fn synthetic_panel_rgba(width: u16, height: u16) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let luma = if w > 1 {
                ((x * 255) / (w - 1)) as u8
            } else {
                128
            };
            let stripe = if (x + y) % 16 < 4 { 24u8 } else { 0u8 };
            out.extend_from_slice(&[
                luma.saturating_sub(stripe),
                luma.saturating_sub(stripe / 2),
                luma,
                255,
            ]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_proto::direct_receiver::{
        DirectInflater, DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, InflateError,
    };
    use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

    #[derive(Default)]
    struct TestZlibInflater {
        expected: usize,
        buf: Vec<u8>,
    }

    impl DirectInflater for TestZlibInflater {
        fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
            self.expected = expected_uncompressed as usize;
            self.buf.clear();
            Ok(())
        }

        fn push(
            &mut self,
            compressed: &[u8],
            _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
        ) -> Result<u32, InflateError> {
            self.buf.extend_from_slice(compressed);
            Ok(0)
        }

        fn finish(
            &mut self,
            on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
        ) -> Result<u32, InflateError> {
            let mut out = vec![0u8; self.expected.max(64)];
            let (decompressed, err) =
                zlib_rs::decompress_slice(&mut out, &self.buf, zlib_rs::InflateConfig::default());
            if err != zlib_rs::ReturnCode::Ok {
                return Err(InflateError::Refused);
            }
            on_chunk(decompressed)?;
            Ok(decompressed.len() as u32)
        }

        fn reset(&mut self) {
            self.buf.clear();
        }
    }

    fn build_min_config(width: u16, height: u16, color_scheme: u8) -> Vec<u8> {
        let mut disp = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
        disp.set_pixel_width(width);
        disp.set_pixel_height(height);
        disp.set_color_scheme(color_scheme);
        disp.set_transmission_modes(0);
        let mut body = vec![0u8, 0u8, 1u8, 0u8, 0x20u8];
        body.extend_from_slice(disp.as_bytes());
        let total_len = (body.len() + 2) as u16;
        body[0..2].copy_from_slice(&total_len.to_le_bytes());
        let crc = od_proto::config::config_crc(&body).unwrap();
        body.extend_from_slice(&crc.to_le_bytes());
        let mut out = Vec::with_capacity(2 + body.len());
        out.extend_from_slice(&total_len.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn attach_sim_device(link: &BleLinkHandle, width: u16, height: u16, color_scheme: u8) {
        attach_sim_device_recording(link, width, height, color_scheme, None);
    }

    fn attach_sim_device_recording(
        link: &BleLinkHandle,
        width: u16,
        height: u16,
        color_scheme: u8,
        recorded_ops: Option<Arc<Mutex<Vec<u32>>>>,
    ) {
        let rx = Arc::new(Mutex::new(
            DirectReceiver::new(DirectReceiverConfig {
                panel_width: width,
                panel_height: height,
                expected_frame_bytes: 6,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: color_scheme == 0,
                initial_etag: None,
            })
            .unwrap(),
        ));
        let pipe_rx = Arc::new(Mutex::new(
            PipeReceiver::new(PipeReceiverConfig {
                panel_width: width,
                panel_height: height,
                expected_frame_bytes: 6,
                max_window: 8,
                max_ack_every: 1,
                max_frame: 244,
                supports_selective_repeat: true,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: color_scheme == 0,
                initial_etag: None,
            })
            .unwrap(),
        ));
        let pipe_reorder = Arc::new(Mutex::new(vec![0u8; 8 * 512]));
        let inflater = Arc::new(Mutex::new(TestZlibInflater::default()));
        let link_ref = link.clone();

        link.set_test_tx_handler(move |cmd| {
            let link = link_ref.clone();
            let rx = Arc::clone(&rx);
            let pipe_rx = Arc::clone(&pipe_rx);
            let reorder_buf = Arc::clone(&pipe_reorder);
            let inflater_ref = Arc::clone(&inflater);
            let recorded_ops = recorded_ops.clone();
            std::thread::spawn(move || {
                let op = cmd.data.get(1).copied().map(u32::from).unwrap_or(0);
                if let Some(ops) = recorded_ops.as_ref() {
                    ops.lock().unwrap().push(op);
                }
                if op == wire::CMD_READ_IDENT {
                    let ident = vec![
                        wire::RESP_ACK as u8,
                        wire::CMD_READ_IDENT as u8,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                    ];
                    assert!(link.on_notification(ident));
                    assert!(link.on_write_complete(cmd.write_token, None));
                    return;
                }
                if op == wire::CMD_CONFIG_READ {
                    let cfg = build_min_config(width, height, color_scheme);
                    let mut rsp = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
                    rsp.extend_from_slice(&cfg);
                    assert!(link.on_notification(rsp));
                    assert!(link.on_write_complete(cmd.write_token, None));
                    return;
                }
                let mut reply = [0u8; 64];
                if matches!(
                    op,
                    wire::CMD_PIPE_WRITE_START
                        | wire::CMD_PIPE_WRITE_DATA
                        | wire::CMD_PIPE_WRITE_END
                ) {
                    let mut pipe_guard = pipe_rx.lock().unwrap();
                    let mut inflater = inflater_ref.lock().unwrap();
                    let mut reorder = reorder_buf.lock().unwrap();
                    if let Ok(res) = pipe_guard.handle_frame(
                        &cmd.data,
                        &mut *inflater,
                        &mut reorder,
                        &mut reply,
                        |_, _| Ok::<(), ()>(()),
                    ) {
                        if res.reply_len > 0 {
                            assert!(link.on_notification(reply[..res.reply_len].to_vec()));
                        }
                        if matches!(
                            res.event,
                            PipeReceiveEvent::AutoCommitRefreshRequested
                                | PipeReceiveEvent::RefreshRequested { .. }
                        ) {
                            if let Ok(fin) = pipe_guard.complete_refresh(true, &mut reply) {
                                assert!(link.on_notification(reply[..fin.reply_len].to_vec()));
                            }
                        }
                    }
                } else {
                    let mut guard = rx.lock().unwrap();
                    let mut inflater = inflater_ref.lock().unwrap();
                    if let Ok(res) =
                        guard.handle_frame(&cmd.data, &mut *inflater, &mut reply, |_, _| {
                            Ok::<(), ()>(())
                        })
                    {
                        if res.reply_len > 0 {
                            assert!(link.on_notification(reply[..res.reply_len].to_vec()));
                        }
                        if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                            if let Ok(fin) = guard.complete_refresh(true, &mut reply) {
                                assert!(link.on_notification(reply[..fin.reply_len].to_vec()));
                            }
                        }
                    }
                }
                assert!(link.on_write_complete(cmd.write_token, None));
            });
        });
    }

    #[test]
    fn ble_advertisement_normalization_handles_missing_uuid_duplicates_and_stale_gen() {
        let gen = ble_scan_start();
        let res = ble_ingest_advertisement(BleAdvInput {
            scan_generation: gen,
            device_key: "AA:BB:CC:DD:EE:01".to_owned(),
            local_name: Some("Tag-1".to_owned()),
            service_uuids_16: vec![0x2446],
            manufacturer_entries: vec![],
            mac_hint: None,
            rssi: Some(-55),
        });
        assert!(res.accepted);
        let stale = ble_ingest_advertisement(BleAdvInput {
            scan_generation: gen.saturating_sub(1),
            device_key: "AA:BB:CC:DD:EE:02".to_owned(),
            local_name: None,
            service_uuids_16: vec![0x2446],
            manufacturer_entries: vec![],
            mac_hint: None,
            rssi: None,
        });
        assert!(!stale.accepted);
        ble_scan_stop(gen);
    }

    #[test]
    fn remap_gray4_pixels_matches_target_code_map() {
        let mut px = [0u8, 1, 2, 3];
        remap_gray4_pixels(&mut px, [0, 1, 2, 3]);
        assert_eq!(px, [3, 1, 2, 0]);
    }

    #[test]
    fn ble_link_probe_and_upload_emit_progress_without_globals() {
        let link = BleLinkHandle::create(
            "link-probe-x4".to_owned(),
            true,
            true,
            true,
            Some(247),
            None,
            None,
        )
        .unwrap();
        let progress = Arc::new(Mutex::new(Vec::<TransferProgressEvent>::new()));
        let pe = Arc::clone(&progress);
        link.set_test_progress_handler(move |ev| {
            pe.lock().unwrap().push(ev);
        });
        attach_sim_device(&link, 9, 3, 0);

        let cancel = Arc::new(AtomicBool::new(false));
        let probed = futures::executor::block_on(link.probe(10, Arc::clone(&cancel))).unwrap();
        assert_eq!(probed.device_key, "link-probe-x4");
        assert!(probed.config_read_ok);
        assert_eq!(probed.panel_width, 9);
        assert_eq!(probed.panel_height, 3);

        let upload_link = BleLinkHandle::create(
            "link-probe-x4".to_owned(),
            true,
            true,
            true,
            Some(247),
            None,
            None,
        )
        .unwrap();
        let pe2 = Arc::clone(&progress);
        upload_link.set_test_progress_handler(move |ev| {
            pe2.lock().unwrap().push(ev);
        });
        attach_sim_device(&upload_link, 9, 3, 0);

        let report = futures::executor::block_on(upload_link.run_upload(
            BleUploadSessionRequest {
                job_id: 11,
                device_key: "link-probe-x4".to_owned(),
                simulated: true,
                fixture_name: Some("mono_odd".to_owned()),
                width: 9,
                height: 3,
                color_scheme_wire: 0,
                drive_mode: None,
                rgba: Vec::new(),
                encoded_image: Vec::new(),
                rotation_deg: 0,
                fit_mode: "cover".to_owned(),
                contrast: 1.0,
                auto_contrast: false,
                algorithm: "ordered".to_owned(),
                refresh_mode: "full".to_owned(),
            },
            cancel,
        ))
        .unwrap();
        assert_eq!(report.outcome, "completed", "err={:?}", report.error);
        let events = progress.lock().unwrap();
        assert!(events.iter().any(|e| e.stage == "completed"));
    }

    #[test]
    fn concurrent_ble_links_upload_in_parallel_with_zero_global_locking() {
        let link_a = BleLinkHandle::create(
            "parallel-a".to_owned(),
            true,
            true,
            true,
            Some(247),
            None,
            None,
        )
        .unwrap();
        let link_b = BleLinkHandle::create(
            "parallel-b".to_owned(),
            true,
            true,
            true,
            Some(247),
            None,
            None,
        )
        .unwrap();
        attach_sim_device(&link_a, 9, 3, 0);
        attach_sim_device(&link_b, 9, 3, 0);

        let make_req = |job_id: u64, key: &str| BleUploadSessionRequest {
            job_id,
            device_key: key.to_owned(),
            simulated: true,
            fixture_name: Some("mono_odd".to_owned()),
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: Vec::new(),
            encoded_image: Vec::new(),
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            auto_contrast: false,
            algorithm: "ordered".to_owned(),
            refresh_mode: "full".to_owned(),
        };

        let t_a = std::thread::spawn(move || {
            futures::executor::block_on(link_a.run_upload(
                make_req(501, "parallel-a"),
                Arc::new(AtomicBool::new(false)),
            ))
        });
        let t_b = std::thread::spawn(move || {
            futures::executor::block_on(link_b.run_upload(
                make_req(502, "parallel-b"),
                Arc::new(AtomicBool::new(false)),
            ))
        });

        let rep_a = t_a.join().unwrap().unwrap();
        let rep_b = t_b.join().unwrap().unwrap();
        assert_eq!(rep_a.outcome, "completed", "err={:?}", rep_a.error);
        assert_eq!(rep_b.outcome, "completed", "err={:?}", rep_b.error);
        assert_eq!(rep_a.device_key, "parallel-a");
        assert_eq!(rep_b.device_key, "parallel-b");
    }

    #[test]
    fn od149_cross_route_canonical_target_lease_retire_and_generation_fencing() {
        let owner_a = ble_allocate_owner_id();
        let owner_b = ble_allocate_owner_id();
        let owner_c = ble_allocate_owner_id();
        let shared_target = "od149:canonical:shared-tag-1".to_owned();
        let independent_target = "od149:canonical:independent-tag-2".to_owned();

        // 1) Engine A acquires BLE lease on canonical target.
        let grant_a = transport_try_acquire_target_lease(
            shared_target.clone(),
            owner_a,
            101,
            1001,
            "ble".to_owned(),
        );
        assert!(grant_a.acquired);
        assert!(grant_a.connection_generation > 0);
        assert!(transport_is_target_leased(shared_target.clone()));

        // 2) Engine B attempting LAN on the same canonical target is rejected with typed holder info.
        let denied_b = transport_try_acquire_target_lease(
            shared_target.clone(),
            owner_b,
            201,
            2001,
            "lan".to_owned(),
        );
        assert!(!denied_b.acquired);
        assert_eq!(denied_b.holder_owner_id, Some(owner_a));
        assert_eq!(denied_b.holder_route.as_deref(), Some("ble"));
        assert!(!denied_b.holder_retiring);

        // 3) Direct Rust LAN probe on the same canonical target is rejected immediately with busy.
        let lan_err = crate::lan::lan_probe_tag(
            2002,
            "127.0.0.1".to_owned(),
            1,
            shared_target.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(
            lan_err.contains("device busy"),
            "expected device busy, got: {lan_err}"
        );

        // 4) Independent target C acquires and releases without waiting on shared_target.
        let grant_c = transport_try_acquire_target_lease(
            independent_target.clone(),
            owner_c,
            301,
            3001,
            "ble".to_owned(),
        );
        assert!(grant_c.acquired);
        assert!(transport_release_target_lease(
            independent_target.clone(),
            owner_c,
            301,
            grant_c.connection_generation,
        ));
        assert!(!transport_is_target_leased(independent_target));

        // 5) Marking A as retiring keeps the reservation HELD until cleanup finishes.
        assert!(transport_mark_lease_retiring(
            shared_target.clone(),
            owner_a,
            101,
            grant_a.connection_generation,
        ));
        let denied_while_retiring = transport_try_acquire_target_lease(
            shared_target.clone(),
            owner_b,
            202,
            2002,
            "lan".to_owned(),
        );
        assert!(!denied_while_retiring.acquired);
        assert!(denied_while_retiring.holder_retiring);

        // 6) Stale/wrong generation or owner release is rejected.
        assert!(!transport_release_target_lease(
            shared_target.clone(),
            owner_a,
            101,
            grant_a.connection_generation + 999,
        ));
        assert!(!transport_release_target_lease(
            shared_target.clone(),
            owner_b,
            101,
            grant_a.connection_generation,
        ));
        assert!(transport_is_target_leased(shared_target.clone()));

        // 7) Exact (owner, attempt, generation) release succeeds; successor B acquires new generation.
        assert!(transport_release_target_lease(
            shared_target.clone(),
            owner_a,
            101,
            grant_a.connection_generation,
        ));
        let grant_b = transport_try_acquire_target_lease(
            shared_target.clone(),
            owner_b,
            203,
            2003,
            "lan".to_owned(),
        );
        assert!(grant_b.acquired);
        assert!(grant_b.connection_generation > grant_a.connection_generation);

        // 8) Late duplicate release from A cannot touch B's lease.
        assert!(!transport_release_target_lease(
            shared_target.clone(),
            owner_a,
            101,
            grant_a.connection_generation,
        ));
        assert!(transport_is_target_leased(shared_target.clone()));

        // Cleanup B.
        assert!(transport_release_target_lease(
            shared_target,
            owner_b,
            203,
            grant_b.connection_generation,
        ));
    }

    #[test]
    fn od149_retire_owner_leases_cancels_jobs_disconnects_links_and_preserves_other_owners() {
        let owner_dead = ble_allocate_owner_id();
        let owner_alive = ble_allocate_owner_id();
        let target_dead = "od149:engine-loss:dead-tag".to_owned();
        let target_alive = "od149:engine-loss:alive-tag".to_owned();
        let job_dead = crate::api::allocate_job_id();
        let job_alive = crate::api::allocate_job_id();

        let grant_dead = transport_try_acquire_target_lease(
            target_dead.clone(),
            owner_dead,
            1,
            job_dead,
            "ble".to_owned(),
        );
        assert!(grant_dead.acquired);
        let grant_alive = transport_try_acquire_target_lease(
            target_alive.clone(),
            owner_alive,
            1,
            job_alive,
            "ble".to_owned(),
        );
        assert!(grant_alive.acquired);

        let link_dead =
            BleLinkHandle::create(target_dead.clone(), true, true, true, Some(247), None, None)
                .unwrap();
        link_dead.bind_owner_job(owner_dead, job_dead);

        // Simulate forced headless engine teardown via owner retirement.
        let retired = transport_retire_owner_leases(owner_dead);
        assert_eq!(retired, 1);
        assert!(crate::api::is_job_cancelled(job_dead));
        assert!(!crate::api::is_job_cancelled(job_alive));
        assert!(!transport_is_target_leased(target_dead.clone()));
        assert!(transport_is_target_leased(target_alive.clone()));
        // Link bound to dead owner was disconnected; subsequent notifications are rejected.
        assert!(!link_dead.on_notification(vec![0x00, 0x46]));

        // Surviving engine can immediately acquire the retired target.
        let reacquired = transport_try_acquire_target_lease(
            target_dead.clone(),
            owner_alive,
            2,
            crate::api::allocate_job_id(),
            "ble".to_owned(),
        );
        assert!(reacquired.acquired);
        assert!(reacquired.connection_generation > grant_dead.connection_generation);

        // Clean up.
        assert!(transport_release_target_lease(
            target_dead,
            owner_alive,
            2,
            reacquired.connection_generation,
        ));
        assert!(transport_release_target_lease(
            target_alive,
            owner_alive,
            1,
            grant_alive.connection_generation,
        ));
        crate::api::release_job_id(job_dead);
    }

    #[test]
    fn od154_cached_snapshot_skips_read_ident_and_read_config_on_upload() {
        let key = "od154-cached-skip".to_owned();
        let probe_link =
            BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
        attach_sim_device(&probe_link, 9, 3, 0);
        let cancel = Arc::new(AtomicBool::new(false));
        let probed =
            futures::executor::block_on(probe_link.probe(401, Arc::clone(&cancel))).unwrap();
        assert!(probed.config_read_ok);

        // Second link: record every outbound opcode to verify CMD_READ_IDENT
        // and CMD_CONFIG_READ are NOT sent when the snapshot is cached.
        let upload_link =
            BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
        let seen_opcodes = Arc::new(Mutex::new(Vec::<u32>::new()));
        attach_sim_device_recording(&upload_link, 9, 3, 0, Some(Arc::clone(&seen_opcodes)));

        let report = futures::executor::block_on(upload_link.run_upload(
            BleUploadSessionRequest {
                job_id: 402,
                device_key: key,
                simulated: true,
                fixture_name: Some("mono_odd".to_owned()),
                width: 9,
                height: 3,
                color_scheme_wire: 0,
                drive_mode: None,
                rgba: Vec::new(),
                encoded_image: Vec::new(),
                rotation_deg: 0,
                fit_mode: "cover".to_owned(),
                contrast: 1.0,
                auto_contrast: false,
                algorithm: "ordered".to_owned(),
                refresh_mode: "full".to_owned(),
            },
            cancel,
        ))
        .unwrap();
        assert_eq!(report.outcome, "completed", "err={:?}", report.error);
        let ops = seen_opcodes.lock().unwrap();
        assert!(
            !ops.contains(&wire::CMD_CONFIG_READ) && !ops.contains(&wire::CMD_READ_IDENT),
            "cached upload must skip ReadConfig and ReadIdent; saw {ops:#x?}"
        );
    }

    #[test]
    fn od154_reboot_flag_advertisement_invalidates_cached_partial_baseline() {
        let key = "od154-reboot-adv".to_owned();
        let frame = IndexedFrame {
            width: 8,
            height: 8,
            scheme: ColorScheme::Mono1Bpp,
            layout: od_imaging::FrameLayout::default(),
            pixels: vec![0; 64],
        };
        {
            let mut cache = device_cache().lock().unwrap();
            cache
                .known_baselines
                .insert(key.clone(), (0xDEAD_BEEF, frame.clone()));
            cache
                .known_panels
                .insert(key.clone(), (8, 8, ColorScheme::Gray4Bpp2));
            cache.known_snapshots.insert(
                key.clone(),
                od_host::coordinator::types::CachedTagSnapshot {
                    display_name: None,
                    panel_width: 8,
                    panel_height: 8,
                    supports_pipe: true,
                    supports_compression: true,
                    supports_partial: false,
                    is_1bpp: false,
                    drive_caps: None,
                    drive_modes: Vec::new(),
                    calibrations: Vec::new(),
                    gray4_code_map: None,
                    config_metadata: None,
                }
                .into_device_snapshot(DeviceId(0)),
            );
            assert!(cache.lookup_partial_baseline(&key, &frame).is_some());
            assert!(cache.known_snapshots.contains_key(&key));
        }

        let scan_gen = ble_scan_start();
        // V1 MSD (14 bytes): 11 bytes dynamic + 1 byte temp + 1 byte battery_low + 1 byte status (bit 1 = reboot_flag).
        let mut msd_v1_reboot = vec![0u8; 14];
        msd_v1_reboot[11] = 120; // 20.0 C
        msd_v1_reboot[12] = 0x3C; // battery_low
        msd_v1_reboot[13] = 1 << 1; // REBOOT_FLAG
        let res = ble_ingest_advertisement(BleAdvInput {
            device_key: key.clone(),
            scan_generation: scan_gen,
            local_name: Some("OD-Reboot".to_owned()),
            service_uuids_16: vec![0x2446],
            manufacturer_entries: vec![BleMsdEntry {
                company_id: 0x2446,
                payload: msd_v1_reboot,
            }],
            mac_hint: None,
            rssi: Some(-58),
        });
        assert!(res.accepted, "adv ingest failed: {}", res.status);
        assert!(
            res.tag.as_ref().is_some_and(|t| t.has_msd),
            "expected parsed V1 MSD in adv result"
        );
        ble_scan_stop(scan_gen);

        let cache = device_cache().lock().unwrap();
        assert!(
            cache.lookup_partial_baseline(&key, &frame).is_none(),
            "reboot_flag advertisement must invalidate cached partial baseline"
        );
        assert!(
            !cache.known_snapshots.contains_key(&key),
            "reboot_flag advertisement must invalidate cached DeviceSnapshot so ReadConfig re-runs"
        );
        assert!(
            !cache.known_panels.contains_key(&key),
            "reboot_flag advertisement must invalidate cached panel dimensions/scheme"
        );
    }

    #[test]
    fn od154_prepare_upload_frame_dithers_before_connect_and_persists_snapshot() {
        let key = "od154-predither-persist".to_owned();
        let tmp_dir = std::env::temp_dir().join(format!("od154_cache_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let store_path = tmp_dir.join("mirror_state_v1.json");
        init_tag_cache_from_store_path(store_path.to_str().unwrap());

        // 1) Probe once -> persists tag_config_cache_v1.json.
        let probe_link =
            BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
        attach_sim_device(&probe_link, 9, 3, 0);
        let cancel = Arc::new(AtomicBool::new(false));
        let probed =
            futures::executor::block_on(probe_link.probe(501, Arc::clone(&cancel))).unwrap();
        assert!(probed.config_read_ok);

        // 2) Simulate cold restart: clear in-memory maps and reload from disk.
        {
            let mut cache = device_cache().lock().unwrap();
            cache.known_snapshots.remove(&key);
            cache.known_configs.remove(&key);
            cache.known_panels.remove(&key);
            cache.load_snapshots_from_disk();
            assert!(cache.known_snapshots.contains_key(&key));
            assert!(cache.known_configs.contains_key(&key));
        }

        // 3) Pre-dither BEFORE connect using the reloaded snapshot.
        let rgba = vec![255u8; 9 * 3 * 4];
        let req = BleUploadSessionRequest {
            job_id: 502,
            device_key: key.clone(),
            simulated: true,
            fixture_name: None,
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba,
            encoded_image: Vec::new(),
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            auto_contrast: false,
            algorithm: "ordered".to_owned(),
            refresh_mode: "full".to_owned(),
        };
        assert!(ble_prepare_upload_frame(req.clone()).unwrap());

        // 4) Upload consumes the pre-dithered frame with zero "dithering" stage while connected
        // and zero ReadConfig/ReadIdent commands.
        let upload_link =
            BleLinkHandle::create(key, true, true, true, Some(247), None, None).unwrap();
        let seen_opcodes = Arc::new(Mutex::new(Vec::<u32>::new()));
        let seen_stages = Arc::new(Mutex::new(Vec::<String>::new()));
        let stages_ref = Arc::clone(&seen_stages);
        upload_link.set_test_progress_handler(move |ev| {
            stages_ref.lock().unwrap().push(ev.stage);
        });
        attach_sim_device_recording(&upload_link, 9, 3, 0, Some(Arc::clone(&seen_opcodes)));
        let report = futures::executor::block_on(upload_link.run_upload(req, cancel)).unwrap();
        assert_eq!(report.outcome, "completed", "err={:?}", report.error);
        let ops = seen_opcodes.lock().unwrap();
        assert!(!ops.contains(&wire::CMD_CONFIG_READ) && !ops.contains(&wire::CMD_READ_IDENT));
        let stages = seen_stages.lock().unwrap();
        assert!(
            !stages.iter().any(|s| s == "dithering"),
            "pre-dithered upload should not re-dither while connected; stages={stages:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn b3_prepared_frame_invalidated_on_reboot_and_gray4_map_change() {
        let key = "b3-gray4-remap-invalidate".to_owned();
        let map_a = [0u8, 1, 2, 3];
        let map_b = [3u8, 2, 1, 0];
        let make_snap = |gray4_code_map| {
            od_host::coordinator::types::CachedTagSnapshot {
                display_name: None,
                panel_width: 4,
                panel_height: 4,
                supports_pipe: true,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
                drive_caps: None,
                drive_modes: Vec::new(),
                calibrations: Vec::new(),
                gray4_code_map: Some(gray4_code_map),
                config_metadata: None,
            }
            .into_device_snapshot(DeviceId(0))
        };

        let gen_a = {
            let mut cache = device_cache().lock().unwrap();
            cache.known_snapshots.insert(key.clone(), make_snap(map_a));
            cache.config_generation(&key)
        };

        let req = BleUploadSessionRequest {
            job_id: 601,
            device_key: key.clone(),
            simulated: true,
            fixture_name: None,
            width: 4,
            height: 4,
            color_scheme_wire: ColorScheme::Gray4Bpp2 as u8,
            drive_mode: None,
            rgba: vec![128u8; 4 * 4 * 4],
            encoded_image: Vec::new(),
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            auto_contrast: false,
            algorithm: "ordered".to_owned(),
            refresh_mode: "full".to_owned(),
        };
        assert!(ble_prepare_upload_frame(req).unwrap());

        let (prepared_gen, prepared_map, prepared_sha) = {
            let cache = device_cache().lock().unwrap();
            let p = cache
                .prepared_frames
                .get(&601)
                .expect("prepared frame must exist before invalidation");
            (p.config_generation, p.gray4_code_map, p.palette_sha256)
        };
        assert_eq!(prepared_gen, gen_a);
        assert_eq!(prepared_map, Some(map_a));

        // Same geometry + scheme, different gray4_code_map must NOT match.
        {
            let cache = device_cache().lock().unwrap();
            let p = cache.prepared_frames.get(&601).unwrap();
            assert!(p.matches(
                &key,
                4,
                4,
                ColorScheme::Gray4Bpp2,
                None,
                gen_a,
                prepared_sha,
                Some(map_a),
            ));
            assert!(!p.matches(
                &key,
                4,
                4,
                ColorScheme::Gray4Bpp2,
                None,
                gen_a,
                prepared_sha,
                Some(map_b),
            ));
        }

        // Reboot invalidation bumps generation and drops prepared frames for this device.
        {
            let mut cache = device_cache().lock().unwrap();
            cache.invalidate_for_reboot(&key);
            assert!(cache.config_generation(&key) > gen_a);
            assert!(!cache.prepared_frames.contains_key(&601));
        }
    }
}
