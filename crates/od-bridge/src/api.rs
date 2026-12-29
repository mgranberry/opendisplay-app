//! Public `flutter_rust_bridge` v2 API exported to Flutter Studio.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use od_host::scripted::{
    build_scripted_display, drive_with_clock, find_scripted_device, load_named_fixture,
    scripted_devices,
};
use od_host::update::{AsyncClock, IndexedFrame, UpdateKind};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{
    analyze_saliency_ratio_rgb, cover_crop_fraction, dither_image_bytes, dither_rgba,
    dither_smart_crop_bytes, prepare_oriented_rgb, smart_crop_rgb, AspectPreset, CropRect,
    DecodeLimits, DisplayPalette, DitherAlgorithm, FitMode, RenderSettings, Rotation,
    SmartCropTransform, SourceTransform,
};

use crate::frb_generated::StreamSink;

pub use crate::ble::{
    BleAdvInput, BleIngestResult, BleLinkHandle, BleMsdEntry, BleTxCommand,
    BleUploadSessionRequest, DiscoveredDisplay, DisplayDriveMode, ProbedDisplayConfig,
    TargetLeaseGrant, TransferProgressEvent, TransferSessionReport, TransportTimeoutBudget,
};
pub use crate::fleet::{
    DeviceTelemetrySnapshot, FleetClaimActionResult, FleetCompatibilityInfo, FleetDeviceAliasInfo,
    FleetKeySlotInfo, FleetVaultDeviceSummary, FleetVaultSummary, TelemetrySample,
};
pub use crate::lan::{LanDiscoveredTag, LanUploadRequest};
pub use crate::prefs::StudioAppPrefs;
pub use crate::preview_store::{
    LastSentPreviewMeta, LastSentPreviewRecord, SaveLastSentPreviewRequest,
};

/// FRB DTO for one named Studio tone preset (`od-photo` SSOT).
#[derive(Clone, Debug, PartialEq)]
pub struct StudioTonePresetInfo {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub exposure: f64,
    pub contrast: f64,
    pub auto_contrast: bool,
    pub saturation: f64,
    pub gamma: f64,
    pub shadow_boost: f64,
    pub highlight_compress: f64,
    pub vibrance: f64,
    pub sharpen: f64,
    pub matte_px: u16,
}

/// Optional Guy-Sie-grade OKLab tone overrides threaded identically across
/// preview and upload requests so preview == uploaded pixels byte-for-byte.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ToneOverrides {
    pub(crate) gamma: Option<f64>,
    pub(crate) shadow_boost: Option<f64>,
    pub(crate) highlight_compress: Option<f64>,
    pub(crate) vibrance: Option<f64>,
    pub(crate) sharpen: Option<f64>,
    pub(crate) matte_px: Option<u16>,
}

/// Returns all named Studio tone presets from `od-photo` SSOT.
#[flutter_rust_bridge::frb(sync)]
pub fn list_tone_presets() -> Vec<StudioTonePresetInfo> {
    od_photo::all_tone_presets()
        .iter()
        .map(|p| StudioTonePresetInfo {
            id: p.id.to_owned(),
            name: p.name.to_owned(),
            summary: p.summary.to_owned(),
            exposure: p.exposure,
            contrast: p.contrast,
            auto_contrast: p.auto_contrast,
            saturation: p.saturation,
            gamma: p.gamma,
            shadow_boost: p.shadow_boost,
            highlight_compress: p.highlight_compress,
            vibrance: p.vibrance,
            sharpen: p.sharpen,
            matte_px: p.matte_px,
        })
        .collect()
}

/// Persists the latest sent preview RGBA + metadata to SQLite + disk and warms
/// the in-memory LRU and `PreviewSourceCache`.
pub fn save_last_sent_preview(
    req: SaveLastSentPreviewRequest,
) -> Result<LastSentPreviewMeta, String> {
    crate::preview_store::save_last_sent_preview(req)
}

/// Loads the latest sent preview for `device_key` (hot from LRU or disk+SQLite).
pub fn load_last_sent_preview(device_key: String) -> Result<Option<LastSentPreviewRecord>, String> {
    crate::preview_store::load_last_sent_preview(device_key)
}

/// Lists metadata for all persisted last-sent previews ordered by `sent_at_ms DESC`.
pub fn list_last_sent_previews() -> Result<Vec<LastSentPreviewMeta>, String> {
    crate::preview_store::list_last_sent_previews()
}

/// Loads persisted OpenDisplay Studio app preferences from SQLite `app_prefs`.
pub fn get_app_prefs() -> Result<StudioAppPrefs, String> {
    crate::prefs::get_app_prefs()
}

/// Validates and persists OpenDisplay Studio app preferences to SQLite `app_prefs`.
pub fn set_app_prefs(prefs: StudioAppPrefs) -> Result<StudioAppPrefs, String> {
    crate::prefs::set_app_prefs(prefs)
}

/// Device summary returned by Rust discovery (`OD-42`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BridgeDeviceInfo {
    pub id: String,
    pub label: String,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub supports_pipe: bool,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub supports_fast_refresh: bool,
}

/// Request to render a live e-paper preview from an RGBA8888 buffer decoded by Flutter.
#[derive(Clone, Debug)]
pub struct PreviewRequest {
    /// Monotonic caller-supplied generation token used by Flutter to drop stale previews.
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
    pub color_scheme_wire: u8,
    pub palette_name: Option<String>,
    pub device_key: Option<String>,
    pub drive_mode: Option<u8>,
    pub algorithm: String,
    pub contrast: f64,
    pub exposure: f64,
    pub saturation: f64,
    pub auto_contrast: bool,
    /// Optional tone-map knee (`od_photo::RenderSettings::tone`, `>= 0.0`).
    /// When `None`, uses the per-scheme default.
    pub tone_map_knee: Option<f64>,
    pub gamma: Option<f64>,
    pub shadow_boost: Option<f64>,
    pub highlight_compress: Option<f64>,
    pub vibrance: Option<f64>,
    pub sharpen: Option<f64>,
    pub matte_px: Option<u16>,
    /// Optional DBS iterative refinement override (`od_photo::RenderSettings::refine_dithering`).
    /// When `Some(false)`, skips slow iterative DBS refinement for fast interactive previews.
    /// When `Some(true)` or `None` on color panels, runs full DBS refinement.
    pub refine_dithering: Option<bool>,
    /// Optional upper bound on DBS refinement passes (`DbsParams::max_passes`).
    /// Interactive loupe previews pass `Some(2)`; final uploads leave `None` (`10`).
    pub dbs_max_passes: Option<u32>,
    /// Optional Rust-cached decoded RGBA source handle returned by a prior
    /// [`render_preview_encoded`], [`render_preview_rgba`], or
    /// [`register_preview_source_rgba`] call. When `rgba` is empty and
    /// `source_handle` is valid, Rust renders directly from the cached buffer
    /// without re-copying megabytes of pixels across FFI.
    pub source_handle: Option<u64>,
    /// Optional Android `ANativeWindow` / `SurfaceProducer` texture ID. When
    /// set, Rust writes RGBA8888 directly into the locked GPU surface and
    /// returns empty `preview_rgba`/`canonical_pixels` (zero FFI pixel copies).
    pub target_surface_id: Option<u64>,
}

/// Request to decode and dither encoded image bytes (`PNG`, `JPEG`, `WebP`, `BMP`)
/// in Rust under explicit dimension and allocation bounds (`OD-51`).
#[derive(Clone, Debug)]
pub struct EncodedPreviewRequest {
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub bytes: Vec<u8>,
    pub color_scheme_wire: u8,
    pub palette_name: Option<String>,
    pub device_key: Option<String>,
    pub drive_mode: Option<u8>,
    pub algorithm: String,
    pub rotation_deg: u16,
    pub fit_mode: String,
    pub contrast: f64,
    pub exposure: f64,
    pub saturation: f64,
    pub auto_contrast: bool,
    /// Optional tone-map knee (`od_photo::RenderSettings::tone`, `>= 0.0`).
    /// When `None`, uses the per-scheme default.
    pub tone_map_knee: Option<f64>,
    pub gamma: Option<f64>,
    pub shadow_boost: Option<f64>,
    pub highlight_compress: Option<f64>,
    pub vibrance: Option<f64>,
    pub sharpen: Option<f64>,
    pub matte_px: Option<u16>,
    /// Optional DBS iterative refinement override (`od_photo::RenderSettings::refine_dithering`).
    /// When `Some(false)`, skips slow iterative DBS refinement for fast interactive previews.
    /// When `Some(true)` or `None` on color panels, runs full DBS refinement.
    pub refine_dithering: Option<bool>,
    /// Optional upper bound on DBS refinement passes (`DbsParams::max_passes`).
    /// Interactive loupe previews pass `Some(2)`; final uploads leave `None` (`10`).
    pub dbs_max_passes: Option<u32>,
    /// Optional Android `ANativeWindow` / `SurfaceProducer` texture ID for
    /// zero-copy GPU preview writes.
    pub target_surface_id: Option<u64>,
}

/// Preview and canonical pixel result returned by [`render_preview_rgba`] and
/// [`render_preview_encoded`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreviewResponse {
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub palette_id: String,
    pub preview_rgba: Vec<u8>,
    pub canonical_pixels: Vec<u8>,
    pub fingerprint_hex: String,
    /// Optional normalized, rotated, and fitted RGBA8888 source frame matching
    /// `preview_rgba` pixel-for-pixel (populated by [`render_preview_encoded`]
    /// for synchronized split-curtain comparison).
    pub source_rgba: Option<Vec<u8>>,
    /// Opaque handle referencing the Rust-cached normalized RGBA source buffer
    /// (bounded 4-entry LRU) so subsequent loupe slider renders avoid copying
    /// `source_rgba` back across FFI.
    pub source_handle: Option<u64>,
}

/// Request to execute an upload against a scripted Rust device (`OD-42` A1 shell).
#[derive(Clone, Debug)]
pub struct ScriptedUploadRequest {
    pub job_id: u64,
    pub device_id: String,
    /// Either a named A1 fixture (e.g. `"mono_odd"`, `"aligned_24x8_zero"`) or `None` when
    /// `canonical_pixels` is provided directly from [`PreviewResponse`].
    pub fixture_name: Option<String>,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub canonical_pixels: Vec<u8>,
    pub refresh_mode: String,
}

/// Incremental upload progress emitted from Rust to Flutter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadProgressEvent {
    pub job_id: u64,
    pub stage: String,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
}

/// Terminal upload result and Rust timing report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadSummary {
    pub job_id: u64,
    pub device_id: String,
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

fn next_job_counter() -> &'static AtomicU64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    &COUNTER
}

type CancelState = (
    HashMap<u64, Arc<AtomicBool>>,
    std::collections::HashSet<u64>,
);

fn cancel_state() -> &'static Mutex<CancelState> {
    static STATE: OnceLock<Mutex<CancelState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new((HashMap::new(), std::collections::HashSet::new())))
}

struct JobGuard {
    job_id: u64,
    cancelled: Arc<AtomicBool>,
}

impl JobGuard {
    fn register(job_id: u64) -> Self {
        let mut st = cancel_state().lock().unwrap_or_else(|e| e.into_inner());
        let already_cancelled = st.1.remove(&job_id);
        let flag = Arc::new(AtomicBool::new(already_cancelled));
        st.0.insert(job_id, Arc::clone(&flag));
        Self {
            job_id,
            cancelled: flag,
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let mut st = cancel_state().lock().unwrap_or_else(|e| e.into_inner());
        st.0.remove(&self.job_id);
        st.1.remove(&self.job_id);
    }
}

/// Allocate a fresh monotonic job identifier for Flutter upload requests.
#[flutter_rust_bridge::frb(sync)]
pub fn allocate_job_id() -> u64 {
    next_job_counter().fetch_add(1, Ordering::Relaxed)
}

/// Request cancellation of a job. Returns `true` if the job was already active
/// inside Rust, and atomically retains early cancellation if still in setup.
#[flutter_rust_bridge::frb(sync)]
pub fn cancel_upload(job_id: u64) -> bool {
    let mut st = cancel_state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(flag) = st.0.get(&job_id) {
        flag.store(true, Ordering::SeqCst);
        return true;
    }
    st.1.insert(job_id);
    false
}

/// Returns `true` if cancellation was requested for `job_id`.
#[flutter_rust_bridge::frb(sync)]
pub fn is_job_cancelled(job_id: u64) -> bool {
    let st = cancel_state().lock().unwrap_or_else(|e| e.into_inner());
    if st.1.contains(&job_id) {
        return true;
    }
    if let Some(flag) = st.0.get(&job_id) {
        return flag.load(Ordering::SeqCst);
    }
    false
}

/// Releases any early-cancellation marker when a job exits before entering Rust.
#[flutter_rust_bridge::frb(sync)]
pub fn release_job_id(job_id: u64) {
    crate::ble::discard_prepared_upload_frame(job_id);
    crate::progress::clear_job_progress(job_id);
    let mut st = cancel_state().lock().unwrap_or_else(|e| e.into_inner());
    st.1.remove(&job_id);
}

/// Allocates a unique controller/engine owner ID for per-device BLE leases.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_allocate_owner_id() -> u64 {
    crate::ble::ble_allocate_owner_id()
}

/// Acquires the process-wide per-device exclusive BLE lease for `device_key`.
/// Returns `false` if another controller or engine already holds the lease.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_try_acquire_device_lease(device_key: String, owner_id: u64, job_id: u64) -> bool {
    crate::ble::ble_try_acquire_device_lease(device_key, owner_id, job_id)
}

/// Releases the process-wide per-device BLE lease iff held by `(owner_id, job_id)`.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_release_device_lease(device_key: String, owner_id: u64, job_id: u64) -> bool {
    crate::ble::ble_release_device_lease(device_key, owner_id, job_id)
}

/// Releases all per-device BLE leases held by `owner_id` (e.g., on controller
/// disposal or forced engine retirement). Returns the number of leases freed.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_release_owner_leases(owner_id: u64) -> u32 {
    crate::ble::ble_release_owner_leases(owner_id)
}

/// Acquires the process-wide exclusive lease for `canonical_target_id` across
/// both BLE and LAN routes (`OD-149`). Returns a typed grant with a monotonic
/// `connection_generation` on success or contention details on failure.
#[flutter_rust_bridge::frb(sync)]
pub fn transport_try_acquire_target_lease(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    job_id: u64,
    route_kind: String,
) -> TargetLeaseGrant {
    crate::ble::transport_try_acquire_target_lease(
        canonical_target_id,
        owner_id,
        attempt_id,
        job_id,
        route_kind,
    )
}

/// Marks an active target lease as retiring while keeping the reservation held
/// until disconnect/cleanup completes (`OD-149`).
#[flutter_rust_bridge::frb(sync)]
pub fn transport_mark_lease_retiring(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    crate::ble::transport_mark_lease_retiring(
        canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    )
}

/// Releases the target lease iff `(owner_id, attempt_id, connection_generation)`
/// all match. Must only be called after disconnect/cleanup finishes (`OD-149`).
#[flutter_rust_bridge::frb(sync)]
pub fn transport_release_target_lease(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    crate::ble::transport_release_target_lease(
        canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    )
}

/// Forcibly retires all leases held by `owner_id` (cancelling active jobs and
/// disconnecting live `BleLink` handles) when an engine is destroyed (`OD-149`).
#[flutter_rust_bridge::frb(sync)]
pub fn transport_retire_owner_leases(owner_id: u64) -> u32 {
    crate::ble::transport_retire_owner_leases(owner_id)
}

/// Returns the number of active process-wide transport target leases.
#[flutter_rust_bridge::frb(sync)]
pub fn transport_active_lease_count() -> u32 {
    crate::ble::transport_active_lease_count()
}

/// Returns `true` if `canonical_target_id` is currently leased or retiring.
#[flutter_rust_bridge::frb(sync)]
pub fn transport_is_target_leased(canonical_target_id: String) -> bool {
    crate::ble::transport_is_target_leased(canonical_target_id)
}

/// List built-in scripted Rust devices for the `OD-42` A1 Studio shell and tests.
#[flutter_rust_bridge::frb(sync)]
pub fn list_scripted_devices() -> Vec<BridgeDeviceInfo> {
    scripted_devices()
        .iter()
        .map(|d| BridgeDeviceInfo {
            id: d.id.to_owned(),
            label: format!("{} ({}×{})", d.id, d.width, d.height),
            width: d.width,
            height: d.height,
            color_scheme_wire: if d.caps.is_1bpp { 0 } else { 1 },
            supports_pipe: d.caps.supports_pipe,
            supports_compression: d.caps.supports_compression,
            supports_partial: d.caps.supports_partial,
            supports_fast_refresh: d.supports_fast_refresh,
        })
        .collect()
}

/// Resolve per-scheme rendering settings: color panels use measured palette +
/// DBS refinement (`refine_dithering: true`) without mono/grayscale contrast stretch
/// or black-point lift (`tone: 0.0, gamut: 0.0`), matching Home Assistant defaults.
pub(crate) fn resolve_render_settings(
    scheme: ColorScheme,
    algorithm: DitherAlgorithm,
    contrast: f64,
    exposure: f64,
    saturation: f64,
    auto_contrast: bool,
) -> RenderSettings {
    let is_color = matches!(
        scheme,
        ColorScheme::Spectra6Nibble
            | ColorScheme::SevenColor
            | ColorScheme::Bwry2Bpp
            | ColorScheme::BwrDualPlane
            | ColorScheme::BwyDualPlane
    );
    if is_color {
        RenderSettings {
            algorithm,
            contrast: 1.0,
            exposure,
            saturation,
            auto_contrast: false,
            tone: 0.0,
            gamut: 0.0,
            refine_dithering: true,
            ..RenderSettings::default()
        }
    } else {
        RenderSettings {
            algorithm,
            contrast,
            exposure,
            saturation,
            auto_contrast,
            ..RenderSettings::default()
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_preview_render_settings(
    scheme: ColorScheme,
    algorithm: DitherAlgorithm,
    contrast: f64,
    exposure: f64,
    saturation: f64,
    tone_map_knee: Option<f64>,
    auto_contrast: bool,
    refine_dithering: Option<bool>,
    dbs_max_passes: Option<u32>,
) -> RenderSettings {
    resolve_preview_render_settings_with_tone(
        scheme,
        algorithm,
        contrast,
        exposure,
        saturation,
        tone_map_knee,
        auto_contrast,
        refine_dithering,
        dbs_max_passes,
        ToneOverrides::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_preview_render_settings_with_tone(
    scheme: ColorScheme,
    algorithm: DitherAlgorithm,
    contrast: f64,
    exposure: f64,
    saturation: f64,
    tone_map_knee: Option<f64>,
    auto_contrast: bool,
    refine_dithering: Option<bool>,
    dbs_max_passes: Option<u32>,
    tone_overrides: ToneOverrides,
) -> RenderSettings {
    let mut settings = resolve_render_settings(
        scheme,
        algorithm,
        contrast,
        exposure,
        saturation,
        auto_contrast,
    );
    // Preview requests explicitly honor the caller's auto_contrast toggle on
    // both mono and color panels.
    settings.auto_contrast = auto_contrast;
    if let Some(refine) = refine_dithering {
        settings.refine_dithering = refine;
    }
    if let Some(max_passes) = dbs_max_passes {
        settings.dbs_max_passes = Some(max_passes);
    }
    if let Some(tone) = tone_map_knee {
        settings.tone = tone;
    }
    if (contrast - 1.0).abs() > f64::EPSILON {
        settings.contrast = contrast;
    }
    if let Some(gamma) = tone_overrides.gamma {
        settings.gamma = gamma;
    }
    if let Some(shadow_boost) = tone_overrides.shadow_boost {
        settings.shadow_boost = shadow_boost;
    }
    if let Some(highlight_compress) = tone_overrides.highlight_compress {
        settings.highlight_compress = highlight_compress;
    }
    if let Some(vibrance) = tone_overrides.vibrance {
        settings.vibrance = vibrance;
    }
    if let Some(sharpen) = tone_overrides.sharpen {
        settings.sharpen = sharpen;
    }
    if let Some(matte_px) = tone_overrides.matte_px {
        settings.matte_px = matte_px;
    }
    settings
}

const PREVIEW_SOURCE_CACHE_CAP: usize = 4;

struct CachedPreviewSource {
    handle: u64,
    width: u16,
    height: u16,
    rgba: Arc<Vec<u8>>,
}

struct PreviewSourceCache {
    next_handle: u64,
    /// Ordered oldest-used first, most-recently-used last (bounded to 4 entries).
    entries: Vec<CachedPreviewSource>,
}

impl PreviewSourceCache {
    fn new() -> Self {
        Self {
            next_handle: 1,
            entries: Vec::with_capacity(PREVIEW_SOURCE_CACHE_CAP),
        }
    }

    fn insert(&mut self, width: u16, height: u16, rgba: Vec<u8>) -> u64 {
        let handle = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        if self.entries.len() >= PREVIEW_SOURCE_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push(CachedPreviewSource {
            handle,
            width,
            height,
            rgba: Arc::new(rgba),
        });
        handle
    }

    fn get(&mut self, handle: u64) -> Option<(u16, u16, Arc<Vec<u8>>)> {
        let idx = self.entries.iter().position(|e| e.handle == handle)?;
        let entry = self.entries.remove(idx);
        let result = (entry.width, entry.height, Arc::clone(&entry.rgba));
        self.entries.push(entry);
        Some(result)
    }
}

fn preview_source_cache() -> &'static Mutex<PreviewSourceCache> {
    static CACHE: OnceLock<Mutex<PreviewSourceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PreviewSourceCache::new()))
}

/// Registered preview source handle and resolved dimensions.
pub struct PreviewSourceHandleInfo {
    pub handle: u64,
    pub width: u16,
    pub height: u16,
}

/// Decodes encoded image bytes (JPEG/PNG/WebP/etc.) in Rust, normalizes and
/// fits them to exact `target_width × target_height` with `rotation_deg` and
/// `fit_mode` via `od_photo::decode_and_fit_bytes`, and registers the resulting
/// RGBA8888 buffer in [`PreviewSourceCache`] so Flutter can render multiple
/// algorithm cards without re-copying multi-MB bytes over FRB.
pub fn register_preview_source_encoded(
    bytes: Vec<u8>,
    target_width: u16,
    target_height: u16,
    rotation_deg: u16,
    fit_mode: String,
) -> Result<PreviewSourceHandleInfo, String> {
    if bytes.is_empty() {
        return Err("encoded image bytes are empty".to_owned());
    }
    if target_width == 0 || target_height == 0 {
        return Err(format!(
            "invalid target dimensions {target_width}x{target_height}"
        ));
    }
    let user_rotation = match rotation_deg % 360 {
        0 => Rotation::Deg0,
        90 => Rotation::Deg90,
        180 => Rotation::Deg180,
        270 => Rotation::Deg270,
        other => return Err(format!("unsupported rotation_deg {other}")),
    };
    let fit = if fit_mode.is_empty() {
        FitMode::Cover
    } else {
        fit_mode.parse::<FitMode>().map_err(|e| format!("{e:?}"))?
    };
    let transform = SourceTransform {
        device_rotation: Rotation::Deg0,
        user_rotation,
        fit,
        background_rgb: [255, 255, 255],
    };
    let norm = od_photo::decode_and_fit_bytes(
        &bytes,
        target_width,
        target_height,
        transform,
        DecodeLimits::default(),
    )
    .map_err(|e| format!("{e:?}"))?;
    let rgba = rgb_to_rgba(&norm.rgb);
    let handle = register_preview_source_rgba(norm.width, norm.height, rgba)?;
    Ok(PreviewSourceHandleInfo {
        handle,
        width: norm.width,
        height: norm.height,
    })
}

/// Registers an RGBA8888 source buffer in the bounded 4-entry Rust preview
/// source LRU cache and returns its opaque handle for zero-copy slider ticks.
pub fn register_preview_source_rgba(width: u16, height: u16, rgba: Vec<u8>) -> Result<u64, String> {
    let expected = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "preview source dimensions overflow".to_owned())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(format!(
            "invalid preview RGBA length: expected {expected} bytes for {width}x{height}, got {}",
            rgba.len()
        ));
    }
    let mut cache = preview_source_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Ok(cache.insert(width, height, rgba))
}

pub(crate) fn rgb_to_rgba(rgb: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((rgb.len() / 3) * 4);
    for px in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    rgba
}

/// Dither an RGBA8888 buffer in Rust (`od-photo`) and return both the preview RGBA
/// and canonical pixel indices tagged with `req.generation` for stale-preview suppression.
///
fn resolve_preview_scheme_and_palette(
    color_scheme_wire: u8,
    palette_name: Option<&str>,
    device_key: Option<&str>,
    drive_mode: Option<u8>,
) -> Result<(ColorScheme, DisplayPalette), String> {
    let is_bwry16 =
        color_scheme_wire == od_proto::generated::wire_constants::ColorScheme::Bwry16 as u8;
    let fallback_scheme = if is_bwry16 {
        ColorScheme::Bwry2Bpp
    } else {
        ColorScheme::from_display_config(color_scheme_wire)
            .ok_or_else(|| format!("unsupported color_scheme_wire {color_scheme_wire}"))?
    };
    if let Some(name) = palette_name {
        let pal = DisplayPalette::builtin_by_name(name).map_err(|e| e.to_string())?;
        return Ok((fallback_scheme, pal));
    }
    if let Some(key) = device_key.filter(|k| !k.is_empty()) {
        let target =
            crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(key));
        let snap = crate::cache::device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_snapshot(&target);
        if let Some(snap) = snap {
            let probed_scheme = crate::ble::resolve_probed_scheme(&snap, color_scheme_wire);
            let (scheme, resolved_mode) = crate::ble::resolve_upload_scheme_and_mode(
                Some(&snap),
                probed_scheme,
                color_scheme_wire,
                drive_mode,
            )
            .unwrap_or((fallback_scheme, drive_mode));
            let pal = crate::ble::resolve_device_palette_for_mode(
                target.as_str(),
                Some(&snap),
                scheme,
                resolved_mode,
            )?;
            return Ok((scheme, pal));
        }
    }
    let pal = DisplayPalette::builtin(fallback_scheme).map_err(|e| e.to_string())?;
    Ok((fallback_scheme, pal))
}

/// Single source of truth for finalizing a rendered preview: either writes
/// directly into an Android `ANativeWindow` surface (returning empty byte
/// buffers across FFI) or expands `preview_rgba` for fallback callers.
fn build_preview_response(
    generation: u64,
    rendered: od_photo::RenderResult,
    target_surface_id: Option<u64>,
    source_rgba: Option<Vec<u8>>,
    source_handle: Option<u64>,
) -> Result<PreviewResponse, String> {
    let fingerprint_hex = hex_encode(&rendered.fingerprint);
    let (preview_rgba, canonical_pixels) = if let Some(surface_id) = target_surface_id {
        crate::preview_surface::write_rgb_to_surface(
            surface_id,
            rendered.width,
            rendered.height,
            &rendered.preview_rgb,
        )?;
        (Vec::new(), Vec::new())
    } else {
        (rendered.preview_rgba(), rendered.canonical_pixels)
    };
    Ok(PreviewResponse {
        generation,
        width: rendered.width,
        height: rendered.height,
        color_scheme_wire: rendered.scheme as u8,
        palette_id: rendered.palette_id,
        preview_rgba,
        canonical_pixels,
        fingerprint_hex,
        source_rgba,
        source_handle,
    })
}

/// Renders an e-paper preview from raw `RGBA8888` bytes or a cached source handle.
///
/// When `req.rgba` is empty and `req.source_handle` is provided, renders directly
/// from the bounded 4-entry Rust preview source LRU cache without re-copying the
/// source buffer across FFI.
pub fn render_preview_rgba(req: PreviewRequest) -> Result<PreviewResponse, String> {
    let (scheme, palette) = resolve_preview_scheme_and_palette(
        req.color_scheme_wire,
        req.palette_name.as_deref(),
        req.device_key.as_deref(),
        req.drive_mode,
    )?;
    let algorithm = req
        .algorithm
        .parse::<DitherAlgorithm>()
        .map_err(|e| e.to_string())?;
    let settings = resolve_preview_render_settings_with_tone(
        scheme,
        algorithm,
        req.contrast,
        req.exposure,
        req.saturation,
        req.tone_map_knee,
        req.auto_contrast,
        req.refine_dithering,
        req.dbs_max_passes,
        ToneOverrides {
            gamma: req.gamma,
            shadow_boost: req.shadow_boost,
            highlight_compress: req.highlight_compress,
            vibrance: req.vibrance,
            sharpen: req.sharpen,
            matte_px: req.matte_px,
        },
    );

    let (cached_arc, out_handle): (Option<Arc<Vec<u8>>>, Option<u64>) = if req.rgba.is_empty() {
        let handle = req
            .source_handle
            .ok_or_else(|| "preview request has empty rgba and no source_handle".to_owned())?;
        let mut cache = preview_source_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (cw, ch, buf) = cache
            .get(handle)
            .ok_or_else(|| format!("preview source handle {handle} expired or not found"))?;
        if cw != req.width || ch != req.height {
            return Err(format!(
                "preview source handle {handle} dimensions {cw}x{ch} do not match requested {}x{}",
                req.width, req.height
            ));
        }
        (Some(buf), Some(handle))
    } else {
        let handle = match req.source_handle {
            Some(existing) => Some(existing),
            None => {
                let expected = usize::from(req.width)
                    .saturating_mul(usize::from(req.height))
                    .saturating_mul(4);
                if req.width > 0 && req.height > 0 && req.rgba.len() == expected {
                    let mut cache = preview_source_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    Some(cache.insert(req.width, req.height, req.rgba.clone()))
                } else {
                    None
                }
            }
        };
        (None, handle)
    };

    let rgba_slice: &[u8] = match cached_arc.as_deref() {
        Some(buf) => buf.as_slice(),
        None => req.rgba.as_slice(),
    };

    let rendered = dither_rgba(req.width, req.height, rgba_slice, &palette, &settings)
        .map_err(|e| e.to_string())?;
    build_preview_response(
        req.generation,
        rendered,
        req.target_surface_id,
        None,
        out_handle,
    )
}

/// Decode encoded image bytes (`PNG`, `JPEG`, `WebP`, `BMP`) under bounded limits,
/// apply rotation + framing + OKLab tone adjustments, and dither in Rust (`OD-51`).
pub fn render_preview_encoded(req: EncodedPreviewRequest) -> Result<PreviewResponse, String> {
    let (scheme, palette) = resolve_preview_scheme_and_palette(
        req.color_scheme_wire,
        req.palette_name.as_deref(),
        req.device_key.as_deref(),
        req.drive_mode,
    )?;
    let algorithm = req
        .algorithm
        .parse::<DitherAlgorithm>()
        .map_err(|e| e.to_string())?;
    let user_rotation = match req.rotation_deg % 360 {
        0 => Rotation::Deg0,
        90 => Rotation::Deg90,
        180 => Rotation::Deg180,
        270 => Rotation::Deg270,
        other => return Err(format!("unsupported rotation_deg {other}")),
    };
    let fit = if req.fit_mode.is_empty() {
        FitMode::Cover
    } else {
        req.fit_mode
            .parse::<FitMode>()
            .map_err(|e| format!("{e:?}"))?
    };
    let transform = SourceTransform {
        device_rotation: Rotation::Deg0,
        user_rotation,
        fit,
        background_rgb: [255, 255, 255],
    };
    let settings = resolve_preview_render_settings_with_tone(
        scheme,
        algorithm,
        req.contrast,
        req.exposure,
        req.saturation,
        req.tone_map_knee,
        req.auto_contrast,
        req.refine_dithering,
        req.dbs_max_passes,
        ToneOverrides {
            gamma: req.gamma,
            shadow_boost: req.shadow_boost,
            highlight_compress: req.highlight_compress,
            vibrance: req.vibrance,
            sharpen: req.sharpen,
            matte_px: req.matte_px,
        },
    );
    let (norm, rendered) = dither_image_bytes(
        &req.bytes,
        req.width,
        req.height,
        transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .map_err(|e| format!("{e:?}"))?;
    let decoded_rgba = rgb_to_rgba(&norm.rgb);
    let source_handle = {
        let mut cache = preview_source_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some(cache.insert(rendered.width, rendered.height, decoded_rgba.clone()))
    };
    build_preview_response(
        req.generation,
        rendered,
        req.target_surface_id,
        Some(decoded_rgba),
        source_handle,
    )
}

/// Execute an upload against a scripted Rust device, streaming progress events and
/// returning a terminal [`UploadSummary`]. Respects [`cancel_upload`].
pub fn run_scripted_upload(
    req: ScriptedUploadRequest,
    sink: StreamSink<UploadProgressEvent>,
) -> Result<UploadSummary, String> {
    let guard = JobGuard::register(req.job_id);
    execute_scripted_upload_inner(req, &guard, |ev| {
        let _ = sink.add(ev);
    })
}

/// Synchronous single-call variant of [`run_scripted_upload`] without a progress stream.
pub fn run_scripted_upload_once(req: ScriptedUploadRequest) -> Result<UploadSummary, String> {
    let guard = JobGuard::register(req.job_id);
    execute_scripted_upload_inner(req, &guard, |_| {})
}

fn execute_scripted_upload_inner(
    req: ScriptedUploadRequest,
    guard: &JobGuard,
    mut on_progress: impl FnMut(UploadProgressEvent),
) -> Result<UploadSummary, String> {
    let profile = find_scripted_device(&req.device_id)
        .ok_or_else(|| format!("unknown scripted device '{}'", req.device_id))?;
    let kind = match req.refresh_mode.as_str() {
        "full" | "" => UpdateKind::Full,
        "fast" => UpdateKind::Fast,
        "partial" => UpdateKind::Partial,
        other => return Err(format!("unknown refresh_mode '{other}'")),
    };

    let frame = if let Some(name) = req.fixture_name.as_deref() {
        load_named_fixture(name)?
    } else {
        let scheme = ColorScheme::from_display_config(req.color_scheme_wire)
            .ok_or_else(|| format!("unsupported color_scheme_wire {}", req.color_scheme_wire))?;
        IndexedFrame {
            width: req.width,
            height: req.height,
            scheme,
            layout: FrameLayout::default(),
            pixels: req.canonical_pixels,
        }
    };
    let raw_bytes = frame
        .scheme
        .required_len(frame.width, frame.height)
        .map_err(|e| format!("invalid frame dimensions: {e:?}"))? as u64;

    if guard.is_cancelled() {
        return Ok(cancelled_summary(req.job_id, req.device_id, raw_bytes));
    }

    on_progress(UploadProgressEvent {
        job_id: req.job_id,
        stage: "connecting".to_owned(),
        bytes_sent: 0,
        total_bytes: raw_bytes,
        elapsed_ms: 0,
    });

    let (display, driver, transport, clock) = build_scripted_display(profile, Some(5_000));
    let start_ms = clock.now_ms();
    let result = drive_with_clock(driver, &clock, async {
        if guard.is_cancelled() {
            return Err(od_host::update::UpdateError::Cancelled);
        }
        display.update(kind, &frame).await
    });
    let elapsed_ms = clock.now_ms().saturating_sub(start_ms);
    let metrics = transport.metrics_snapshot();

    if guard.is_cancelled() {
        return Ok(cancelled_summary(req.job_id, req.device_id, raw_bytes));
    }

    match result {
        Ok(outcome) => {
            on_progress(UploadProgressEvent {
                job_id: req.job_id,
                stage: "completed".to_owned(),
                bytes_sent: raw_bytes,
                total_bytes: raw_bytes,
                elapsed_ms,
            });
            Ok(UploadSummary {
                job_id: req.job_id,
                device_id: req.device_id,
                outcome: "completed".to_owned(),
                writes: metrics.image_writes as u64,
                retransmissions: u64::from(outcome.retransmissions),
                raw_bytes,
                encoded_bytes: metrics.encoded_bytes as u64,
                transfer_us: elapsed_ms.saturating_mul(1_000),
                refresh_us: 0,
                e2e_us: elapsed_ms.saturating_mul(1_000),
                error: None,
            })
        }
        Err(od_host::update::UpdateError::Cancelled) => {
            Ok(cancelled_summary(req.job_id, req.device_id, raw_bytes))
        }
        Err(err) => Ok(UploadSummary {
            job_id: req.job_id,
            device_id: req.device_id,
            outcome: "error".to_owned(),
            writes: metrics.image_writes as u64,
            retransmissions: 0,
            raw_bytes,
            encoded_bytes: metrics.encoded_bytes as u64,
            transfer_us: 0,
            refresh_us: 0,
            e2e_us: elapsed_ms.saturating_mul(1_000),
            error: Some(format!("{err:?}")),
        }),
    }
}

fn cancelled_summary(job_id: u64, device_id: String, raw_bytes: u64) -> UploadSummary {
    UploadSummary {
        job_id,
        device_id,
        outcome: "cancelled".to_owned(),
        writes: 0,
        retransmissions: 0,
        raw_bytes,
        encoded_bytes: 0,
        transfer_us: 0,
        refresh_us: 0,
        e2e_us: 0,
        error: None,
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0F)] as char);
    }
    out
}

/// Start a new BLE scan generation in Rust (`OD-104`).
#[flutter_rust_bridge::frb(sync)]
pub fn ble_scan_start() -> u64 {
    crate::ble::ble_scan_start()
}

/// Retire an active BLE scan generation so late advertisements are ignored.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_scan_stop(scan_gen: u64) {
    crate::ble::ble_scan_stop(scan_gen);
}

/// Normalize and ingest one BLE advertisement (`OD-31` / `OD-104`).
#[flutter_rust_bridge::frb(sync)]
pub fn ble_ingest_advertisement(input: BleAdvInput) -> BleIngestResult {
    let res = crate::ble::ble_ingest_advertisement(input);
    if res.accepted {
        if let Some(ref tag) = res.tag {
            crate::fleet::record_telemetry_from_adv(tag);
        }
    }
    res
}

/// List deduplicated OpenDisplay BLE tags for the current scan generation.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_list_discovered_tags() -> Vec<DiscoveredDisplay> {
    crate::ble::ble_list_discovered_tags()
}

/// Returns the single-source-of-truth timeout budget shared between Rust's
/// coordinator and Flutter's GATT driver.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_timeout_budget() -> TransportTimeoutBudget {
    crate::ble::ble_timeout_budget()
}

/// Return the cached probed configuration (including advertised drive modes)
/// for a BLE device key if already probed or uploaded in this session.
#[flutter_rust_bridge::frb(sync)]
pub fn ble_get_cached_tag_config(device_key: String) -> Option<ProbedDisplayConfig> {
    crate::ble::ble_get_cached_tag_config(device_key)
}

/// Pre-dithers an upload frame *before* opening a BLE connection whenever the
/// tag's config snapshot is already cached (`OD-154`).
pub fn ble_prepare_upload_frame(req: BleUploadSessionRequest) -> Result<bool, String> {
    crate::ble::ble_prepare_upload_frame(req)
}

/// Self-contained per-connection BLE session handle owned directly by Dart.
///
/// Each connected BLE tag creates its own `BleLink` with isolated TX/progress
/// streams and protocol state — no process-global session lock or shared sinks.
#[flutter_rust_bridge::frb(opaque)]
pub struct BleLink {
    inner: BleLinkHandle,
}

impl BleLink {
    /// Creates a new per-connection BLE link after GATT discovery & notification
    /// subscription succeed on the platform driver.
    #[flutter_rust_bridge::frb(sync)]
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        device_key: String,
        write: bool,
        write_without_response: bool,
        notify: bool,
        att_mtu: Option<u32>,
        max_write_override: Option<u32>,
        max_write_nr_override: Option<u32>,
    ) -> Result<BleLink, String> {
        let inner = BleLinkHandle::create(
            device_key,
            write,
            write_without_response,
            notify,
            att_mtu,
            max_write_override,
            max_write_nr_override,
        )?;
        Ok(BleLink { inner })
    }

    /// Open this link's outbound GATT write command stream.
    pub fn open_tx_stream(&self, sink: StreamSink<BleTxCommand>) {
        self.inner.open_tx_stream(sink);
    }

    /// Open this link's live upload progress stream.
    pub fn open_progress_stream(&self, sink: StreamSink<TransferProgressEvent>) {
        self.inner.open_progress_stream(sink);
    }

    /// Binds this link to `(owner_id, job_id)` so forced owner retirement can
    /// disconnect it even if the Dart isolate dies before cleanup (`OD-149`).
    #[flutter_rust_bridge::frb(sync)]
    pub fn bind_owner_job(&self, owner_id: u64, job_id: u64) {
        self.inner.bind_owner_job(owner_id, job_id);
    }

    /// Notify this link that a GATT write completed or failed locally.
    #[flutter_rust_bridge::frb(sync)]
    pub fn on_write_complete(&self, write_token: u64, error: Option<String>) -> bool {
        self.inner.on_write_complete(write_token, error)
    }

    /// Forward an incoming GATT notification to this link.
    #[flutter_rust_bridge::frb(sync)]
    pub fn on_notification(&self, data: Vec<u8>) -> bool {
        self.inner.on_notification(data)
    }

    /// Notify this link that the platform BLE connection dropped.
    #[flutter_rust_bridge::frb(sync)]
    pub fn on_disconnected(&self, reason: String) -> bool {
        self.inner.on_disconnected(reason)
    }

    /// Run `ReadIdent` + `ReadConfig` over this link and cache tag metadata.
    pub async fn probe(&self, job_id: u64) -> Result<ProbedDisplayConfig, String> {
        let guard = JobGuard::register(job_id);
        self.inner.probe(job_id, Arc::clone(&guard.cancelled)).await
    }

    /// Run a full `OD-31` upload (`ReadIdent`, `ReadConfig`, dither/encode,
    /// upload, refresh confirmation) over this link.
    pub async fn run_upload(
        &self,
        req: BleUploadSessionRequest,
    ) -> Result<TransferSessionReport, String> {
        let guard = JobGuard::register(req.job_id);
        self.inner
            .run_upload(req, Arc::clone(&guard.cancelled))
            .await
    }

    /// Run a live FW 3.0 SEC2 P-256 ECDH claim (`0x0054`/`0x0055`) over this
    /// connected BLE link and persist the device-committed 16-byte master key
    /// into the `OD-33` SQLite vault only after the device confirms commit.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_sec2(
        &self,
        display_name: Option<String>,
        firmware_version: Option<String>,
        session_ttl_ms: Option<u64>,
        job_id: u64,
        now_ms: u64,
    ) -> Result<FleetClaimActionResult, String> {
        let guard = JobGuard::register(job_id);
        self.inner
            .claim_sec2(
                display_name,
                firmware_version,
                session_ttl_ms,
                job_id,
                now_ms,
                Arc::clone(&guard.cancelled),
            )
            .await
    }
}

/// Discover OpenDisplay LAN endpoints via mDNS (`_opendisplay._tcp.local.`).
pub fn lan_discover_tags(timeout_ms: u64) -> Result<Vec<LanDiscoveredTag>, String> {
    crate::lan::lan_discover_tags(timeout_ms)
}

/// Connect to a LAN OpenDisplay endpoint over framed TCP, run `ReadIdent` +
/// `ReadConfig`, cache panel & calibration metadata, and return `ProbedDisplayConfig`.
pub fn lan_probe_tag(
    job_id: u64,
    host: String,
    port: u16,
    device_key: String,
) -> Result<ProbedDisplayConfig, String> {
    let guard = JobGuard::register(job_id);
    crate::lan::lan_probe_tag(job_id, host, port, device_key, Arc::clone(&guard.cancelled))
}

/// Opens a live progress event stream for any transport upload job (`job_id`).
/// Call before invoking `lan_run_upload_session` (or another job runner) with the same `job_id`.
pub fn open_job_progress_stream(job_id: u64, sink: StreamSink<TransferProgressEvent>) {
    crate::progress::open_job_progress_stream(job_id, sink);
}

/// Run a full LAN upload session (`ReadIdent`, `ReadConfig`, dither, framed TCP upload).
pub fn lan_run_upload_session(req: LanUploadRequest) -> Result<TransferSessionReport, String> {
    let guard = JobGuard::register(req.job_id);
    crate::lan::lan_run_upload_session(req, Arc::clone(&guard.cancelled))
}

/// Connect to a LAN OpenDisplay endpoint over framed TCP, run the live FW 3.0
/// SEC2 P-256 ECDH claim handshake (`0x0054`/`0x0055`), and persist the
/// device-committed 16-byte master key into the `OD-33` SQLite vault.
#[allow(clippy::too_many_arguments)]
pub fn lan_claim_device_sec2(
    job_id: u64,
    host: String,
    port: u16,
    device_key: String,
    display_name: Option<String>,
    firmware_version: Option<String>,
    route_kind: String,
    session_ttl_ms: Option<u64>,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let guard = JobGuard::register(job_id);
    crate::lan::lan_claim_device_sec2(
        job_id,
        host,
        port,
        device_key,
        display_name,
        firmware_version,
        route_kind,
        session_ttl_ms,
        now_ms,
        Arc::clone(&guard.cancelled),
    )
}

/// Lazily initializes the single-writer mirror state store at `store_path` off
/// the Flutter UI thread (`OD-145`). Safe under simultaneous startup.
pub fn mirror_store_init(
    store_path: String,
    legacy_rules_json: Option<String>,
    legacy_policy_json: Option<String>,
    legacy_layouts_json: Option<String>,
    now_ms: i64,
) -> Result<String, String> {
    crate::ble::init_tag_cache_from_store_path(&store_path);
    let doc = crate::mirror_store::mirror_store_init(
        std::path::Path::new(&store_path),
        legacy_rules_json.as_deref(),
        legacy_policy_json.as_deref(),
        legacy_layouts_json.as_deref(),
        now_ms,
    )?;
    serde_json::to_string(&doc).map_err(|e| e.to_string())
}

/// Returns the latest committed mirror state document and fresh wake plan at
/// `now_ms`, executed off the Flutter UI thread (`OD-145`).
pub fn mirror_store_snapshot(store_path: String, now_ms: i64) -> Result<String, String> {
    let doc =
        crate::mirror_store::mirror_store_snapshot(std::path::Path::new(&store_path), now_ms)?;
    serde_json::to_string(&doc).map_err(|e| e.to_string())
}

/// Estimate battery state of charge (`0..=100`) from an idle open-circuit voltage (`battery_mv`)
/// and a wire `PowerOption.capacity_estimator` value (`1..=5`, defaulting `0`/unknown to `LiIon`).
#[flutter_rust_bridge::frb(sync)]
pub fn battery_soc_percent(capacity_estimator_wire: u8, battery_mv: u16) -> u8 {
    od_proto::battery::battery_soc_percent_or_default(capacity_estimator_wire, battery_mv)
}

/// Minimum safe battery voltage (mV) for flash/config/image writes for the given wire
/// `PowerOption.capacity_estimator` (`1..=5`, defaulting to `LiIon`) and `PowerOption.power_mode`
/// (`1 = Battery`, `2 = Usb` -> `0`, `3 = Solar`, defaulting to `Battery`).
#[flutter_rust_bridge::frb(sync)]
pub fn battery_min_safe_write_mv(capacity_estimator_wire: u8, power_mode_wire: u8) -> u16 {
    let estimator = od_proto::battery::capacity_estimator_or_default(capacity_estimator_wire);
    let mode = od_proto::battery::power_mode_or_default(power_mode_wire);
    od_proto::battery::min_safe_write_mv(estimator, mode)
}

/// Applies one tagged [`crate::mirror_store::MirrorOp`] atomically under the
/// single-writer lock, commits the versioned state + wake-plan document to disk,
/// and returns the serialized [`crate::mirror_store::MirrorStoreResult`] (`OD-145`).
pub fn mirror_store_mutate(
    store_path: String,
    op_json: String,
    now_ms: i64,
) -> Result<String, String> {
    let op: crate::mirror_store::MirrorOp =
        serde_json::from_str(&op_json).map_err(|e| format!("invalid MirrorOp JSON: {e}"))?;
    let res =
        crate::mirror_store::mirror_store_mutate(std::path::Path::new(&store_path), op, now_ms)?;
    serde_json::to_string(&res).map_err(|e| e.to_string())
}

// ── Fleet Vault, FW 3.0 SEC2 Claiming & Telemetry History (OD-50) ───────────

/// Initializes the shared SQLite device/key vault (`OD-33`) in the directory of
/// `store_path` and returns the redacted fleet vault summary (zero secrets).
pub fn fleet_vault_init(store_path: String) -> Result<FleetVaultSummary, String> {
    crate::fleet::fleet_vault_init(store_path)
}

/// Returns the redacted fleet-wide vault summary (zero secret key bytes).
pub fn fleet_vault_summary() -> Result<FleetVaultSummary, String> {
    crate::fleet::fleet_vault_summary()
}

/// Returns the redacted vault summary for a single device (resolved by canonical
/// hardware key or route alias, zero secret key bytes).
pub fn fleet_device_vault_summary(
    device_key: String,
) -> Result<Option<FleetVaultDeviceSummary>, String> {
    crate::fleet::fleet_device_vault_summary(device_key)
}

/// Executes a protected host FW 3.0 SEC2 claim in Rust using the `OD-33` SQLite
/// vault. Secret key material is generated and wrapped strictly inside Rust and
/// never returned to Flutter.
#[allow(clippy::too_many_arguments)]
pub fn fleet_claim_device_sec2(
    device_key: String,
    display_name: Option<String>,
    firmware_version: Option<String>,
    route_kind: String,
    session_ttl_ms: Option<u64>,
    job_id: Option<u64>,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    crate::fleet::fleet_claim_device_sec2(
        device_key,
        display_name,
        firmware_version,
        route_kind,
        session_ttl_ms,
        job_id,
        now_ms,
    )
}

/// Marks a device as locked out in the vault while preserving its canonical
/// identity and route aliases for reconnect.
pub fn fleet_mark_device_locked(
    device_key: String,
    display_name: Option<String>,
    firmware_version: Option<String>,
    route_kind: String,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    crate::fleet::fleet_mark_device_locked(
        device_key,
        display_name,
        firmware_version,
        route_kind,
        now_ms,
    )
}

/// Fail-closed transport-less unclaim guard (`OD-50`).
/// Never mutates local SQLite without an active authenticated device session.
pub fn fleet_unclaim_device(
    device_key: String,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    crate::fleet::fleet_unclaim_device(device_key, now_ms)
}

/// Fail-closed transport-less key rotation guard (`OD-50`).
/// Never mutates local SQLite without an active authenticated device session.
pub fn fleet_rotate_device_key(
    device_key: String,
    slot: u8,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    crate::fleet::fleet_rotate_device_key(device_key, slot, now_ms)
}

/// Explicitly removes local vault credentials for `device_key` without
/// contacting the physical device, preserving canonical identity and aliases.
pub fn fleet_forget_local_key(
    device_key: String,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    crate::fleet::fleet_forget_local_key(device_key, now_ms)
}

/// Exports redacted vault metadata JSON (strictly zero secret key bytes).
pub fn fleet_export_redacted_vault_json() -> Result<String, String> {
    crate::fleet::fleet_export_redacted_vault_json()
}

/// Explicitly exports a stored 16-byte device key as a lowercase 32-char hex
/// string for user-initiated copy-paste into Home Assistant. Never logged.
pub fn fleet_export_device_key_hex(hardware_id: String, slot: u8) -> Result<String, String> {
    crate::fleet::fleet_export_device_key_hex(hardware_id, slot)
}

/// Canonicalizes any route alias or hardware identifier (`ble:...`, `lan:...`,
/// `proxy:...`, mixed case, surrounding whitespace) into the Rust SSOT
/// [`crate::cache::PhysicalTargetId`] string.
#[flutter_rust_bridge::frb(sync)]
pub fn canonicalize_physical_target_id(raw: String) -> String {
    crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(raw))
        .as_str()
        .to_owned()
}

fn route_override_table() -> &'static Mutex<od_host::route_policy::RouteOverrideTable> {
    static TABLE: OnceLock<Mutex<od_host::route_policy::RouteOverrideTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(od_host::route_policy::RouteOverrideTable::new()))
}

/// Unified Rust transport route availability & selection decision exposed to
/// Flutter via FRB (`OD-183`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportRouteDecision {
    pub ble_configured: bool,
    pub ble_available: bool,
    pub ble_rssi: Option<i16>,
    pub ble_strong_signal: bool,
    pub lan_configured: bool,
    pub lan_available: bool,
    pub lan_in_cooldown: bool,
    pub lan_is_thread: bool,
    pub temporary_override: Option<String>,
    pub preferred_auto_route: Option<String>,
    pub selected_route: Option<String>,
}

/// Evaluates transport route availability and auto/override route selection
/// using the single Rust policy owner (`od_host::route_policy`, `OD-183`).
#[allow(clippy::too_many_arguments)]
#[flutter_rust_bridge::frb(sync)]
pub fn evaluate_transport_route(
    target_id: String,
    ble_configured: bool,
    ble_reachable: bool,
    ble_rssi: Option<i16>,
    lan_host: Option<String>,
    lan_link_class: Option<String>,
    lan_reachable: bool,
    lan_in_cooldown: bool,
    preference: String,
    now_ms: u64,
) -> TransportRouteDecision {
    let canonical =
        crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(target_id));
    let active_override = route_override_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .active_at(canonical.as_str(), now_ms);
    let parsed_class = lan_link_class
        .as_deref()
        .and_then(od_host::lan::discovery::LanLinkClass::parse);
    let pref = od_host::route_policy::RoutePreference::parse(&preference);
    let decision = od_host::route_policy::evaluate_route_policy(
        ble_configured,
        ble_reachable,
        ble_rssi,
        lan_host.as_deref(),
        parsed_class,
        lan_reachable,
        lan_in_cooldown,
        active_override,
        pref,
    );
    TransportRouteDecision {
        ble_configured: decision.ble_configured,
        ble_available: decision.ble_available,
        ble_rssi: decision.ble_rssi,
        ble_strong_signal: decision.ble_strong_signal,
        lan_configured: decision.lan_configured,
        lan_available: decision.lan_available,
        lan_in_cooldown: decision.lan_in_cooldown,
        lan_is_thread: decision.lan_is_thread,
        temporary_override: decision.temporary_override.map(|k| k.as_str().to_owned()),
        preferred_auto_route: decision.preferred_auto_route.map(|k| k.as_str().to_owned()),
        selected_route: decision.selected_route.map(|k| k.as_str().to_owned()),
    }
}

/// Toggles a temporary (15 min) soft route preference for `target_id` in Rust
/// (`OD-183`). Tapping the already-active route clears back to `Auto` (`None`).
#[flutter_rust_bridge::frb(sync)]
pub fn toggle_transport_route_override(
    target_id: String,
    route_kind: String,
    now_ms: u64,
) -> Option<String> {
    let canonical =
        crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(target_id));
    let mut table = route_override_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(kind) = od_host::route_policy::SelectedRouteKind::parse(&route_kind) else {
        table.clear(canonical.as_str());
        return None;
    };
    table
        .toggle(canonical.as_str().to_owned(), kind, now_ms)
        .map(|k| k.as_str().to_owned())
}

/// Notifies the Rust route-override table that a live send or probe fell back
/// to `fallback_route`, updating any active override so the UI reflects the
/// route that actually took over (`OD-183`).
#[flutter_rust_bridge::frb(sync)]
pub fn notify_transport_route_fallback(
    target_id: String,
    fallback_route: String,
    now_ms: u64,
) -> Option<String> {
    let canonical =
        crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(target_id));
    let kind = od_host::route_policy::SelectedRouteKind::parse(&fallback_route)?;
    route_override_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_route_fallback(canonical.as_str(), kind, now_ms)
        .map(|k| k.as_str().to_owned())
}

/// Classifies whether a LAN host + optional `net=` TXT link class is a Thread
/// 6LoWPAN link using the single Rust owner (`od_host::route_policy`, `OD-183`).
#[flutter_rust_bridge::frb(sync)]
pub fn is_lan_thread_link(host: String, link_class: Option<String>) -> bool {
    let parsed_class = link_class
        .as_deref()
        .and_then(od_host::lan::discovery::LanLinkClass::parse);
    od_host::route_policy::is_thread_link(&host, parsed_class)
}

/// Validates a user-supplied device key input (32-char hex, 16-byte base64,
/// or `opendisplay.org/l/?...` boot QR URL) using Rust's single parser.
/// Returns `None` when valid, or `Some(error_message)` when invalid.
#[flutter_rust_bridge::frb(sync)]
pub fn fleet_validate_key_input(raw: String) -> Option<String> {
    crate::fleet::fleet_validate_key_input(raw)
}

/// Imports a user-supplied 32-char hex device key (ignoring optional whitespace,
/// colons, and leading `0x`) into the `OD-33` SQLite vault via
/// `AeadKeyProtector`, marks the device claimed/keyed, and returns the redacted
/// [`FleetVaultDeviceSummary`]. Never logged.
pub fn fleet_import_device_key_hex(
    hardware_id: String,
    slot: u8,
    key_hex: String,
    display_name: Option<String>,
) -> Result<FleetVaultDeviceSummary, String> {
    crate::fleet::fleet_import_device_key_hex(hardware_id, slot, key_hex, display_name)
}

/// Records a telemetry observation for `device_key` into the bounded per-device
/// ring buffer and returns the updated telemetry snapshot.
#[flutter_rust_bridge::frb(sync)]
pub fn fleet_record_telemetry(
    device_key: String,
    timestamp_ms: u64,
    battery_mv: Option<u16>,
    capacity_estimator_wire: u8,
    temperature_c: Option<i8>,
    rssi: Option<i16>,
    route_kind: String,
) -> DeviceTelemetrySnapshot {
    crate::fleet::fleet_record_telemetry(
        device_key,
        timestamp_ms,
        battery_mv,
        capacity_estimator_wire,
        temperature_c,
        rssi,
        route_kind,
    )
}

/// Returns the bounded telemetry history snapshot for a single device.
#[flutter_rust_bridge::frb(sync)]
pub fn fleet_telemetry_snapshot(device_key: String) -> DeviceTelemetrySnapshot {
    crate::fleet::fleet_telemetry_snapshot(device_key)
}

/// Returns telemetry history snapshots for all devices observed in this process.
#[flutter_rust_bridge::frb(sync)]
pub fn fleet_telemetry_snapshots() -> Vec<DeviceTelemetrySnapshot> {
    crate::fleet::fleet_telemetry_snapshots()
}

// ── Smart Crop, Saliency & Arbitrary Rotation (OD-56 SSOT over od-photo::crop) ──

/// Normalized crop rectangle in `[0.0, 1.0]` coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmartCropRectDto {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl From<CropRect> for SmartCropRectDto {
    fn from(r: CropRect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

impl From<SmartCropRectDto> for CropRect {
    fn from(r: SmartCropRectDto) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

/// Request to apply EXIF orientation, device 90-deg rotation, flip H/V, and
/// arbitrary radial rotation (`-180..+180` deg CW) to an RGBA8888 buffer.
#[derive(Clone, Debug)]
pub struct SmartCropOrientRequest {
    pub src_width: u32,
    pub src_height: u32,
    pub src_rgba: Vec<u8>,
    pub exif_orientation: u8,
    pub device_rotation_deg: u16,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    pub user_rotation_deg: f64,
    pub background_r: u8,
    pub background_g: u8,
    pub background_b: u8,
}

/// RGBA8888 output from Rust smart-crop / orientation operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SmartCropRgbaResult {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Request to run visual saliency framing on an oriented RGBA8888 image.
#[derive(Clone, Debug)]
pub struct SmartCropSaliencyRequest {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub target_aspect_ratio: f64,
}

/// Saliency focus center and suggested normalized crop rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmartCropSaliencyResult {
    pub center_x: f64,
    pub center_y: f64,
    pub suggested_crop: SmartCropRectDto,
    pub score: f64,
}

/// Request to crop, transform, and resample an RGBA8888 image to exact panel
/// dimensions using `od_photo::crop::smart_crop_rgb`.
#[derive(Clone, Debug)]
pub struct SmartCropRgbaRequest {
    pub src_width: u32,
    pub src_height: u32,
    pub src_rgba: Vec<u8>,
    pub target_width: u16,
    pub target_height: u16,
    pub device_rotation_deg: u16,
    pub user_rotation_deg: f64,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    pub fit_mode: String,
    pub aspect_preset: String,
    pub manual_crop: Option<SmartCropRectDto>,
    pub saliency_framing: bool,
    pub background_r: u8,
    pub background_g: u8,
    pub background_b: u8,
}

/// Request to decode encoded image bytes, apply full [`SmartCropTransform`],
/// and dither into canonical palette pixels in one Rust call (`OD-56`).
#[derive(Clone, Debug)]
pub struct SmartCropEncodedPreviewRequest {
    pub generation: u64,
    pub bytes: Vec<u8>,
    pub target_width: u16,
    pub target_height: u16,
    pub color_scheme_wire: u8,
    pub palette_name: Option<String>,
    pub device_key: Option<String>,
    pub drive_mode: Option<u8>,
    pub algorithm: String,
    pub device_rotation_deg: u16,
    pub user_rotation_deg: f64,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    pub fit_mode: String,
    pub aspect_preset: String,
    pub manual_crop: Option<SmartCropRectDto>,
    pub saliency_framing: bool,
    pub contrast: f64,
    pub exposure: f64,
    pub saturation: f64,
    pub auto_contrast: bool,
    pub tone_map_knee: Option<f64>,
    pub gamma: Option<f64>,
    pub shadow_boost: Option<f64>,
    pub highlight_compress: Option<f64>,
    pub vibrance: Option<f64>,
    pub sharpen: Option<f64>,
    pub matte_px: Option<u16>,
    pub refine_dithering: Option<bool>,
    pub dbs_max_passes: Option<u32>,
    pub target_surface_id: Option<u64>,
}

fn rgba_to_rgb_over_bg(rgba: &[u8], bg: [u8; 3]) -> Result<Vec<u8>, String> {
    if !rgba.len().is_multiple_of(4) {
        return Err(format!(
            "RGBA buffer length {} is not a multiple of 4",
            rgba.len()
        ));
    }
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3];
        if a == 255 {
            rgb.extend_from_slice(&[px[0], px[1], px[2]]);
        } else if a == 0 {
            rgb.extend_from_slice(&bg);
        } else {
            let af = u16::from(a);
            let inv = 255 - af;
            let r = ((u16::from(px[0]) * af + u16::from(bg[0]) * inv + 127) / 255) as u8;
            let g = ((u16::from(px[1]) * af + u16::from(bg[1]) * inv + 127) / 255) as u8;
            let b = ((u16::from(px[2]) * af + u16::from(bg[2]) * inv + 127) / 255) as u8;
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    Ok(rgb)
}

fn parse_device_rotation(deg: u16) -> Rotation {
    match deg % 360 {
        90 => Rotation::Deg90,
        180 => Rotation::Deg180,
        270 => Rotation::Deg270,
        _ => Rotation::Deg0,
    }
}

fn parse_aspect_preset(raw: &str) -> AspectPreset {
    match raw.trim().to_ascii_lowercase().as_str() {
        "4:3" | "ratio4x3" => AspectPreset::Ratio4x3,
        "16:9" | "ratio16x9" => AspectPreset::Ratio16x9,
        "1:1" | "ratio1x1" => AspectPreset::Ratio1x1,
        "free" => AspectPreset::Free,
        _ => AspectPreset::Panel,
    }
}

/// Computes the centered Cover-mode normalized crop rectangle for
/// `src_width × src_height` targeting `target_ratio` (`width / height`).
#[flutter_rust_bridge::frb(sync)]
pub fn smart_crop_cover_fraction(
    src_width: u32,
    src_height: u32,
    target_ratio: f64,
) -> SmartCropRectDto {
    let (w, h) = cover_crop_fraction(src_width, src_height, target_ratio);
    SmartCropRectDto {
        x: (1.0 - w) * 0.5,
        y: (1.0 - h) * 0.5,
        width: w,
        height: h,
    }
}

/// Clamps an arbitrary normalized crop rectangle into `[0.0, 1.0]` with at
/// least `min_extent` width and height.
#[flutter_rust_bridge::frb(sync)]
pub fn smart_crop_clamp_rect(rect: SmartCropRectDto, min_extent: f64) -> SmartCropRectDto {
    CropRect::from(rect).clamped(min_extent).into()
}

/// Applies EXIF orientation, device 90-degree rotation, flip H/V, and arbitrary
/// radial rotation (`-180..+180` deg CW) to RGBA8888 pixels via `od-photo::crop`.
pub fn smart_crop_prepare_oriented_rgba(
    req: SmartCropOrientRequest,
) -> Result<SmartCropRgbaResult, String> {
    let bg = [req.background_r, req.background_g, req.background_b];
    let rgb = rgba_to_rgb_over_bg(&req.src_rgba, bg)?;
    let (w, h, out_rgb) = prepare_oriented_rgb(
        req.src_width,
        req.src_height,
        &rgb,
        req.exif_orientation,
        parse_device_rotation(req.device_rotation_deg),
        req.flip_horizontal,
        req.flip_vertical,
        req.user_rotation_deg,
        bg,
    )
    .map_err(|e| e.to_string())?;
    Ok(SmartCropRgbaResult {
        width: w,
        height: h,
        rgba: rgb_to_rgba(&out_rgb),
    })
}

/// Analyzes visual saliency on an oriented RGBA8888 image via `od-photo::crop`
/// and returns the focal center and optimal aspect-matched crop rectangle.
pub fn smart_crop_analyze_saliency_rgba(
    req: SmartCropSaliencyRequest,
) -> Result<SmartCropSaliencyResult, String> {
    let rgb = rgba_to_rgb_over_bg(&req.rgba, [255, 255, 255])?;
    let focus = analyze_saliency_ratio_rgb(req.width, req.height, &rgb, req.target_aspect_ratio)
        .map_err(|e| e.to_string())?;
    Ok(SmartCropSaliencyResult {
        center_x: focus.center_x,
        center_y: focus.center_y,
        suggested_crop: focus.suggested_crop.into(),
        score: focus.score,
    })
}

/// Result of orienting an RGBA8888 buffer and registering it in Rust's
/// `PreviewSourceCache` so subsequent saliency and preview calls avoid
/// re-copying the full RGBA buffer back across FRB.
pub struct SmartCropOrientedResult {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub source_handle: u64,
}

/// Applies EXIF orientation, device 90-degree rotation, flip H/V, and arbitrary
/// radial rotation, registers the oriented RGBA8888 buffer in Rust's preview
/// source cache, and returns both the pixels (for UI display) and handle.
pub fn smart_crop_prepare_oriented_and_register(
    req: SmartCropOrientRequest,
) -> Result<SmartCropOrientedResult, String> {
    let oriented = smart_crop_prepare_oriented_rgba(req)?;
    let w16 = u16::try_from(oriented.width)
        .map_err(|_| format!("oriented width {} exceeds u16::MAX", oriented.width))?;
    let h16 = u16::try_from(oriented.height)
        .map_err(|_| format!("oriented height {} exceeds u16::MAX", oriented.height))?;
    let source_handle = register_preview_source_rgba(w16, h16, oriented.rgba.clone())?;
    Ok(SmartCropOrientedResult {
        width: oriented.width,
        height: oriented.height,
        rgba: oriented.rgba,
        source_handle,
    })
}

/// Analyzes visual saliency on an oriented RGBA8888 image already registered
/// in Rust's `PreviewSourceCache` via `source_handle`, avoiding a full RGBA
/// copy across FRB.
pub fn smart_crop_analyze_saliency_handle(
    source_handle: u64,
    target_aspect_ratio: f64,
) -> Result<SmartCropSaliencyResult, String> {
    let (width, height, rgba) = {
        let mut cache = preview_source_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache
            .get(source_handle)
            .ok_or_else(|| format!("preview source handle {source_handle} not found or evicted"))?
    };
    let rgb = rgba_to_rgb_over_bg(&rgba, [255, 255, 255])?;
    let focus = analyze_saliency_ratio_rgb(
        u32::from(width),
        u32::from(height),
        &rgb,
        target_aspect_ratio,
    )
    .map_err(|e| e.to_string())?;
    Ok(SmartCropSaliencyResult {
        center_x: focus.center_x,
        center_y: focus.center_y,
        suggested_crop: focus.suggested_crop.into(),
        score: focus.score,
    })
}

/// Applies smart crop / manual crop, rotation, flip, and exact panel resampling
/// to RGBA8888 pixels via `od-photo::crop::smart_crop_rgb`.
pub fn smart_crop_rgba(req: SmartCropRgbaRequest) -> Result<SmartCropRgbaResult, String> {
    let bg = [req.background_r, req.background_g, req.background_b];
    let rgb = rgba_to_rgb_over_bg(&req.src_rgba, bg)?;
    let fit = if req.fit_mode.is_empty() {
        FitMode::Cover
    } else {
        req.fit_mode
            .parse::<FitMode>()
            .map_err(|e| format!("{e:?}"))?
    };
    let transform = SmartCropTransform {
        device_rotation: parse_device_rotation(req.device_rotation_deg),
        user_rotation_deg: req.user_rotation_deg,
        flip_horizontal: req.flip_horizontal,
        flip_vertical: req.flip_vertical,
        fit,
        aspect: parse_aspect_preset(&req.aspect_preset),
        manual_crop: req.manual_crop.map(CropRect::from),
        saliency_framing: req.saliency_framing,
        background_rgb: bg,
    };
    let norm = smart_crop_rgb(
        req.src_width,
        req.src_height,
        &rgb,
        req.target_width,
        req.target_height,
        &transform,
    )
    .map_err(|e| e.to_string())?;
    Ok(SmartCropRgbaResult {
        width: u32::from(norm.width),
        height: u32::from(norm.height),
        rgba: rgb_to_rgba(&norm.rgb),
    })
}

/// Decodes encoded image bytes, applies full [`SmartCropTransform`] (EXIF,
/// rotation, flip, saliency/manual crop, exact panel resample), and dithers
/// into canonical palette pixels in one Rust call (`OD-56`).
pub fn smart_crop_render_encoded(
    req: SmartCropEncodedPreviewRequest,
) -> Result<PreviewResponse, String> {
    let (scheme, palette) = resolve_preview_scheme_and_palette(
        req.color_scheme_wire,
        req.palette_name.as_deref(),
        req.device_key.as_deref(),
        req.drive_mode,
    )?;
    let algorithm = req
        .algorithm
        .parse::<DitherAlgorithm>()
        .map_err(|e| e.to_string())?;
    let fit = if req.fit_mode.is_empty() {
        FitMode::Cover
    } else {
        req.fit_mode
            .parse::<FitMode>()
            .map_err(|e| format!("{e:?}"))?
    };
    let transform = SmartCropTransform {
        device_rotation: parse_device_rotation(req.device_rotation_deg),
        user_rotation_deg: req.user_rotation_deg,
        flip_horizontal: req.flip_horizontal,
        flip_vertical: req.flip_vertical,
        fit,
        aspect: parse_aspect_preset(&req.aspect_preset),
        manual_crop: req.manual_crop.map(CropRect::from),
        saliency_framing: req.saliency_framing,
        background_rgb: [255, 255, 255],
    };
    let settings = resolve_preview_render_settings_with_tone(
        scheme,
        algorithm,
        req.contrast,
        req.exposure,
        req.saturation,
        req.tone_map_knee,
        req.auto_contrast,
        req.refine_dithering,
        req.dbs_max_passes,
        ToneOverrides {
            gamma: req.gamma,
            shadow_boost: req.shadow_boost,
            highlight_compress: req.highlight_compress,
            vibrance: req.vibrance,
            sharpen: req.sharpen,
            matte_px: req.matte_px,
        },
    );
    let (norm, rendered) = dither_smart_crop_bytes(
        &req.bytes,
        req.target_width,
        req.target_height,
        &transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .map_err(|e| e.to_string())?;
    let decoded_rgba = rgb_to_rgba(&norm.rgb);
    let source_handle = {
        let mut cache = preview_source_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some(cache.insert(rendered.width, rendered.height, decoded_rgba.clone()))
    };
    build_preview_response(
        req.generation,
        rendered,
        req.target_surface_id,
        Some(decoded_rgba),
        source_handle,
    )
}

/// Decodes encoded image bytes (`PNG`, `JPEG`, `WebP`, `BMP`) in Rust into
/// bounded RGBA8888 pixels for interactive Studio framing (`OD-56`).
pub fn decode_image_to_rgba(bytes: Vec<u8>) -> Result<SmartCropRgbaResult, String> {
    let limits = DecodeLimits::default();
    let max_alloc = limits.max_alloc_bytes;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_alloc {
        return Err(format!(
            "encoded image exceeds {} byte limit",
            limits.max_alloc_bytes
        ));
    }
    let dyn_img =
        image::load_from_memory(&bytes).map_err(|e| format!("image decode failed: {e}"))?;
    let w = dyn_img.width();
    let h = dyn_img.height();
    if w == 0 || h == 0 || w > limits.max_width || h > limits.max_height {
        return Err(format!("invalid image dimensions {w}x{h}"));
    }
    if u64::from(w) * u64::from(h) * 4 > max_alloc {
        return Err(format!("image allocation {w}x{h} exceeds limit"));
    }
    let rgba = dyn_img.into_rgba8().into_raw();
    Ok(SmartCropRgbaResult {
        width: w,
        height: h,
        rgba,
    })
}

/// Losslessly encodes an exact-panel RGBA8888 buffer into PNG bytes in Rust so
/// pre-cropped `OD-56` frames traverse BLE/LAN upload pipelines bit-identically.
/// Runs asynchronously on FRB's worker pool so it never blocks the Flutter UI isolate.
pub fn encode_rgba_to_png(width: u16, height: u16, rgba: Vec<u8>) -> Result<Vec<u8>, String> {
    use image::ImageEncoder as _;
    let expected = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "RGBA dimensions overflow".to_owned())?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(format!(
            "RGBA length mismatch for {width}x{height}: expected {expected}, got {}",
            rgba.len()
        ));
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(
            &rgba,
            u32::from(width),
            u32::from(height),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

pub use crate::odl_preview::{OdlPreviewElement, OdlPreviewRequest, OdlPreviewResponse};

/// Renders a Home Assistant / Studio ODL scene into pixel-exact panel-quantized
/// `RGBA8888` pixels via `od-imaging::odl::OdlScene::render_to_rgba8888` (`FE-3`).
pub fn render_odl_preview_rgba(req: OdlPreviewRequest) -> Result<OdlPreviewResponse, String> {
    crate::odl_preview::render_odl_preview_rgba(req)
}

#[cfg(test)]
mod tests;
