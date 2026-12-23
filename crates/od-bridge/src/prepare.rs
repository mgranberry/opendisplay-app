//! Converged transport-independent probe-result assembly and upload preparation
//! policy shared by BLE, LAN, and future proxy/scheduled routes (`OD-170`).
//!
//! Single source of truth for:
//! - Probe-result assembly and cache commit (`assemble_and_cache_probe_result`),
//! - Pre-connect frame preparation (`pre_prepare_upload_frame`),
//! - Immutable upload request preparation (`prepare_upload_request`),
//! - Mono partial-vs-full upload planning (`plan_bridge_upload`).
//!
//! Live route frame budgets are resolved *at send time* via
//! [`crate::cache::RouteBudget::resolve`] and [`crate::cache::SendRequest::bind_route`],
//! never baked into cached prepared frames.

use od_dither_lab::{run_experiment, LabMethod};
use od_host::coordinator::types::DeviceSnapshot;
use od_host::scripted::load_named_fixture;
use od_host::update::{IndexedFrame, UpdateKind};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{
    decode_and_fit_bytes, dither_image_bytes, dither_rgba, DecodeLimits, DisplayPalette,
    DitherAlgorithm, FitMode, Rotation, SourceTransform,
};

use crate::ble::{
    build_probed_tag_config, mode_requires_old_and_new_planes, remap_gray4_pixels,
    resolve_device_palette, resolve_probed_scheme, resolve_upload_scheme_and_mode,
    synthetic_panel_rgba, BridgeUploadPlan, ProbedDisplayConfig,
};
use crate::cache::{
    device_cache, CompatibilityKey, ImageSettingsKey, LayoutKey, PhysicalTargetId, RouteAlias,
};

/// Transport-independent image source for upload preparation.
#[derive(Clone, Debug)]
pub(crate) enum UploadImageSource {
    Fixture(String),
    Encoded(Vec<u8>),
    Rgba(Vec<u8>),
    Synthetic,
}

impl UploadImageSource {
    pub(crate) fn from_parts(
        fixture_name: Option<String>,
        rgba: Vec<u8>,
        encoded_image: Vec<u8>,
    ) -> Self {
        if let Some(name) = fixture_name {
            Self::Fixture(name)
        } else if !encoded_image.is_empty() {
            Self::Encoded(encoded_image)
        } else if !rgba.is_empty() {
            Self::Rgba(rgba)
        } else {
            Self::Synthetic
        }
    }

    pub(crate) fn is_preparable_before_connect(&self) -> bool {
        matches!(self, Self::Encoded(_) | Self::Rgba(_))
    }

    /// Deterministic non-cryptographic fingerprint `(byte_len, fnv1a_64)` for
    /// cache-key disambiguation of image sources.
    pub(crate) fn fingerprint(&self) -> (u64, u64) {
        let (tag, bytes): (u8, &[u8]) = match self {
            Self::Fixture(name) => (1, name.as_bytes()),
            Self::Encoded(data) => (2, data.as_slice()),
            Self::Rgba(data) => (3, data.as_slice()),
            Self::Synthetic => (4, &[]),
        };
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        h ^= u64::from(tag);
        h = h.wrapping_mul(0x0100_0000_01b3);
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        (bytes.len() as u64, h)
    }
}

/// Transport-independent rendering and refresh settings.
#[derive(Clone, Debug)]
pub(crate) struct UploadImageSettings {
    pub(crate) rotation_deg: u16,
    pub(crate) fit_mode: String,
    pub(crate) contrast: f64,
    pub(crate) exposure: f32,
    pub(crate) saturation: f32,
    pub(crate) tone_map_knee: f32,
    pub(crate) auto_contrast: bool,
    pub(crate) gamma: Option<f64>,
    pub(crate) shadow_boost: Option<f64>,
    pub(crate) highlight_compress: Option<f64>,
    pub(crate) vibrance: Option<f64>,
    pub(crate) sharpen: Option<f64>,
    pub(crate) matte_px: Option<u16>,
    pub(crate) algorithm: String,
    pub(crate) refresh_mode: String,
    pub(crate) lab_method: Option<String>,
    pub(crate) lab_params: Option<crate::lab::DitherLabParams>,
}

impl UploadImageSettings {
    pub(crate) fn normalized_rotation(&self) -> u16 {
        match self.rotation_deg % 360 {
            90 => 90,
            180 => 180,
            270 => 270,
            _ => 0,
        }
    }

    pub(crate) fn normalized_contrast(&self) -> f64 {
        if self.contrast.is_finite() && self.contrast >= 0.0 {
            self.contrast
        } else {
            1.0
        }
    }

    pub(crate) fn normalized_exposure(&self) -> f32 {
        if self.exposure.is_finite() && self.exposure > 0.0 {
            self.exposure
        } else {
            1.0
        }
    }

    pub(crate) fn normalized_saturation(&self) -> f32 {
        if self.saturation.is_finite() && self.saturation >= 0.0 {
            self.saturation
        } else {
            1.0
        }
    }

    pub(crate) fn normalized_tone_map_knee(&self) -> f32 {
        if self.tone_map_knee.is_finite() && self.tone_map_knee >= 0.0 {
            self.tone_map_knee
        } else {
            0.0
        }
    }

    pub(crate) fn tone_overrides(&self) -> crate::api::ToneOverrides {
        crate::api::ToneOverrides {
            gamma: self.gamma,
            shadow_boost: self.shadow_boost,
            highlight_compress: self.highlight_compress,
            vibrance: self.vibrance,
            sharpen: self.sharpen,
            matte_px: self.matte_px,
        }
    }

    pub(crate) fn parsed_fit_mode(&self) -> FitMode {
        self.fit_mode.parse::<FitMode>().unwrap_or(FitMode::Cover)
    }

    pub(crate) fn parsed_algorithm(&self) -> DitherAlgorithm {
        self.algorithm
            .parse::<DitherAlgorithm>()
            .unwrap_or(DitherAlgorithm::Burkes)
    }

    pub(crate) fn update_kind(&self) -> UpdateKind {
        match self.refresh_mode.as_str() {
            "fast" => UpdateKind::Fast,
            "partial" => UpdateKind::Partial,
            _ => UpdateKind::Full,
        }
    }

    pub(crate) fn to_key(&self, source: &UploadImageSource) -> ImageSettingsKey {
        let fit_code = match self.parsed_fit_mode() {
            FitMode::Cover => 0,
            FitMode::Contain => 1,
            FitMode::Stretch => 2,
        };
        let algo_code = match self.parsed_algorithm() {
            DitherAlgorithm::None => 0,
            DitherAlgorithm::Burkes => 1,
            DitherAlgorithm::Ordered => 2,
            DitherAlgorithm::FloydSteinberg => 3,
            DitherAlgorithm::Atkinson => 4,
            DitherAlgorithm::Stucki => 5,
            DitherAlgorithm::Sierra => 6,
            DitherAlgorithm::SierraLite => 7,
            DitherAlgorithm::JarvisJudiceNinke => 8,
            DitherAlgorithm::Dizzy => 9,
        };
        let refresh_code = match self.update_kind() {
            UpdateKind::Full => 0,
            UpdateKind::Fast => 1,
            UpdateKind::Partial => 2,
        };
        let (source_len, source_hash) = source.fingerprint();
        let lab_hash = match self.lab_method.as_deref() {
            Some(method_id) if !method_id.is_empty() => {
                let params = self.lab_params.clone().unwrap_or_default();
                params.fnv1a_hash(method_id)
            }
            _ => 0,
        };
        let tone = self.tone_overrides();
        ImageSettingsKey {
            rotation_deg: self.normalized_rotation(),
            fit_mode: fit_code,
            contrast_bits: self.normalized_contrast().to_bits(),
            exposure_bits: self.normalized_exposure().to_bits(),
            saturation_bits: self.normalized_saturation().to_bits(),
            tone_map_knee_bits: self.normalized_tone_map_knee().to_bits(),
            auto_contrast: self.auto_contrast,
            gamma_bits: tone.gamma.unwrap_or(1.0).to_bits(),
            shadow_boost_bits: tone.shadow_boost.unwrap_or(0.0).to_bits(),
            highlight_compress_bits: tone.highlight_compress.unwrap_or(0.0).to_bits(),
            vibrance_bits: tone.vibrance.unwrap_or(1.0).to_bits(),
            sharpen_bits: tone.sharpen.unwrap_or(0.0).to_bits(),
            matte_px: tone.matte_px.unwrap_or(0),
            algorithm: algo_code,
            refresh_mode: refresh_code,
            source_len,
            source_hash,
            lab_hash,
        }
    }
}

pub(crate) fn layout_to_key(layout: &FrameLayout) -> LayoutKey {
    LayoutKey {
        frame_split: layout.frame_split,
        frame_scan: layout.frame_scan,
        part_width: layout.part_width,
        part_stride: layout.part_stride,
        plane_invert: layout.plane_invert,
        pixel_pack: layout.pixel_pack,
        row_order: layout.row_order,
    }
}

/// Converged input to [`pre_prepare_upload_frame`] and [`prepare_upload_request`].
pub(crate) struct UploadPreparationInput {
    pub(crate) job_id: u64,
    pub(crate) route_alias: RouteAlias,
    pub(crate) width_hint: u16,
    pub(crate) height_hint: u16,
    pub(crate) color_scheme_wire: u8,
    pub(crate) drive_mode: Option<u8>,
    pub(crate) source: UploadImageSource,
    pub(crate) settings: UploadImageSettings,
}

/// Immutable, transport-independent prepared upload request (`OD-170`).
///
/// Captures committed physical identity, config revision, compatibility key,
/// dithered/remapped frame, and verified-baseline upload plan. Carries NO
/// transport handle and NO frame budget; callers bind a live [`RouteBudget`]
/// at send time via [`crate::cache::SendRequest::bind_route`].
pub(crate) struct PreparedUploadRequest {
    target_id: PhysicalTargetId,
    config_revision: u64,
    compatibility_key: CompatibilityKey,
    frame: IndexedFrame,
    upload_plan: BridgeUploadPlan,
    raw_bytes: u64,
    config_read_ok: bool,
    used_prepared_cache: bool,
    resolved_drive_mode: Option<u8>,
}

impl PreparedUploadRequest {
    pub(crate) fn target_id(&self) -> &PhysicalTargetId {
        &self.target_id
    }

    #[allow(dead_code)]
    pub(crate) fn config_revision(&self) -> u64 {
        self.config_revision
    }

    #[allow(dead_code)]
    pub(crate) fn compatibility_key(&self) -> &CompatibilityKey {
        &self.compatibility_key
    }

    pub(crate) fn frame(&self) -> &IndexedFrame {
        &self.frame
    }

    pub(crate) fn upload_plan(&self) -> &BridgeUploadPlan {
        &self.upload_plan
    }

    pub(crate) fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

    pub(crate) fn config_read_ok(&self) -> bool {
        self.config_read_ok
    }

    #[allow(dead_code)]
    pub(crate) fn used_prepared_cache(&self) -> bool {
        self.used_prepared_cache
    }

    #[allow(dead_code)]
    pub(crate) fn resolved_drive_mode(&self) -> Option<u8> {
        self.resolved_drive_mode
    }
}

/// Converged probe-result assembly and cache commit shared by BLE and LAN probes.
pub(crate) fn assemble_and_cache_probe_result(
    route_alias: &RouteAlias,
    config_read_ok: bool,
    snap: &DeviceSnapshot,
    persist: bool,
) -> Result<ProbedDisplayConfig, String> {
    let target = PhysicalTargetId::canonicalize(route_alias);
    let (panel_w, panel_h) = snap.panel.unwrap_or((0, 0));
    let probed_scheme = resolve_probed_scheme(snap, 0xFF);
    let probed_cfg = build_probed_tag_config(
        route_alias.as_str(),
        config_read_ok,
        panel_w,
        panel_h,
        probed_scheme,
        snap,
    );

    if panel_w > 0 && panel_h > 0 {
        let palette =
            resolve_device_palette(target.as_str(), probed_scheme, None, &snap.calibrations)?;
        let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.commit_probe_result(
            &target,
            config_read_ok,
            (panel_w, panel_h),
            probed_scheme,
            snap,
            Some(palette),
            probed_cfg.clone(),
            persist,
        );
    }

    Ok(probed_cfg)
}

/// Commits a session probe result during upload (BLE or LAN) without repeating
/// palette resolution or cache mutation logic at each transport site.
pub(crate) fn cache_session_probe_result(
    route_alias: &RouteAlias,
    config_read_ok: bool,
    panel: (u16, u16),
    probed_scheme: ColorScheme,
    snap: &DeviceSnapshot,
    persist: bool,
) {
    if panel.0 == 0 || panel.1 == 0 {
        return;
    }
    let target = PhysicalTargetId::canonicalize(route_alias);
    let probed_cfg = build_probed_tag_config(
        route_alias.as_str(),
        config_read_ok,
        panel.0,
        panel.1,
        probed_scheme,
        snap,
    );
    let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.commit_probe_result(
        &target,
        config_read_ok,
        panel,
        probed_scheme,
        snap,
        None,
        probed_cfg,
        persist,
    );
}

/// Renders an [`UploadImageSource`] with [`UploadImageSettings`] into an
/// [`IndexedFrame`] (before Gray4 code remapping).
pub(crate) fn dither_upload_source(
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette: &DisplayPalette,
    source: &UploadImageSource,
    settings: &UploadImageSettings,
) -> Result<IndexedFrame, String> {
    if let UploadImageSource::Fixture(name) = source {
        return load_named_fixture(name);
    }
    if let Some(method_id) = settings.lab_method.as_deref().filter(|s| !s.is_empty()) {
        let method = LabMethod::from_id(method_id).map_err(|e| e.to_string())?;
        let lab_params = settings
            .lab_params
            .as_ref()
            .map(crate::lab::DitherLabParams::to_lab_params)
            .unwrap_or_default();
        let owned_rgba;
        let rgba_slice: &[u8] = match source {
            UploadImageSource::Fixture(_) => unreachable!(),
            UploadImageSource::Encoded(encoded) => {
                let user_rotation = match settings.normalized_rotation() {
                    90 => Rotation::Deg90,
                    180 => Rotation::Deg180,
                    270 => Rotation::Deg270,
                    _ => Rotation::Deg0,
                };
                let transform = SourceTransform {
                    device_rotation: Rotation::Deg0,
                    user_rotation,
                    fit: settings.parsed_fit_mode(),
                    background_rgb: [255, 255, 255],
                };
                let norm = decode_and_fit_bytes(
                    encoded,
                    panel_w,
                    panel_h,
                    transform,
                    DecodeLimits::default(),
                )
                .map_err(|e| format!("{e:?}"))?;
                owned_rgba = crate::api::rgb_to_rgba(&norm.rgb);
                &owned_rgba
            }
            UploadImageSource::Rgba(rgba) => {
                let expected_rgba = usize::from(panel_w) * usize::from(panel_h) * 4;
                if rgba.len() != expected_rgba {
                    return Err(format!(
                        "invalid rgba length {}, expected {expected_rgba}",
                        rgba.len()
                    ));
                }
                rgba.as_slice()
            }
            UploadImageSource::Synthetic => {
                owned_rgba = synthetic_panel_rgba(panel_w, panel_h);
                &owned_rgba
            }
        };
        let rendered = run_experiment(panel_w, panel_h, rgba_slice, palette, method, &lab_params)
            .map_err(|e| e.to_string())?
            .result;
        return Ok(IndexedFrame {
            width: rendered.width,
            height: rendered.height,
            scheme: rendered.scheme,
            layout: FrameLayout::default(),
            pixels: rendered.canonical_pixels,
        });
    }
    let tone_knee = f64::from(settings.normalized_tone_map_knee());
    let render_settings = crate::api::resolve_preview_render_settings_with_tone(
        scheme,
        settings.parsed_algorithm(),
        settings.normalized_contrast(),
        f64::from(settings.normalized_exposure()),
        f64::from(settings.normalized_saturation()),
        Some(tone_knee),
        settings.auto_contrast,
        None,
        None,
        settings.tone_overrides(),
    );
    let rendered = match source {
        UploadImageSource::Fixture(_) => unreachable!(),
        UploadImageSource::Encoded(encoded) => {
            let user_rotation = match settings.normalized_rotation() {
                90 => Rotation::Deg90,
                180 => Rotation::Deg180,
                270 => Rotation::Deg270,
                _ => Rotation::Deg0,
            };
            let transform = SourceTransform {
                device_rotation: Rotation::Deg0,
                user_rotation,
                fit: settings.parsed_fit_mode(),
                background_rgb: [255, 255, 255],
            };
            let (_norm, res) = dither_image_bytes(
                encoded,
                panel_w,
                panel_h,
                transform,
                DecodeLimits::default(),
                palette,
                &render_settings,
            )
            .map_err(|e| format!("{e:?}"))?;
            res
        }
        UploadImageSource::Rgba(rgba) => {
            let expected_rgba = usize::from(panel_w) * usize::from(panel_h) * 4;
            if rgba.len() != expected_rgba {
                return Err(format!(
                    "invalid rgba length {}, expected {expected_rgba}",
                    rgba.len()
                ));
            }
            dither_rgba(panel_w, panel_h, rgba, palette, &render_settings)
                .map_err(|e| e.to_string())?
        }
        UploadImageSource::Synthetic => {
            let synthetic = synthetic_panel_rgba(panel_w, panel_h);
            dither_rgba(panel_w, panel_h, &synthetic, palette, &render_settings)
                .map_err(|e| e.to_string())?
        }
    };
    Ok(IndexedFrame {
        width: rendered.width,
        height: rendered.height,
        scheme: rendered.scheme,
        layout: FrameLayout::default(),
        pixels: rendered.canonical_pixels,
    })
}

/// Pre-dithers an upload frame *before* connecting whenever the tag's
/// [`DeviceSnapshot`] is already cached (`OD-154` / `OD-170`).
///
/// Mints a single-use [`crate::cache::PreparationTicket`] before releasing the
/// cache lock, dithers off-lock, and conditionally publishes via
/// `publish_if_current`. Returns `Ok(true)` iff the frame was published.
pub(crate) fn pre_prepare_upload_frame(input: UploadPreparationInput) -> Result<bool, String> {
    if !input.source.is_preparable_before_connect() {
        return Ok(false);
    }
    let target = PhysicalTargetId::canonicalize(&input.route_alias);
    let snap = {
        let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.lookup_snapshot(&target)
    };
    let Some(snap) = snap else {
        return Ok(false);
    };
    let (panel_w, panel_h) = snap.panel.unwrap_or((input.width_hint, input.height_hint));
    if panel_w == 0 || panel_h == 0 {
        return Ok(false);
    }
    let probed_scheme = resolve_probed_scheme(&snap, input.color_scheme_wire);
    let (scheme, resolved_drive_mode) = resolve_upload_scheme_and_mode(
        Some(&snap),
        probed_scheme,
        input.color_scheme_wire,
        input.drive_mode,
    )?;
    let palette = resolve_device_palette(
        target.as_str(),
        scheme,
        resolved_drive_mode,
        &snap.calibrations,
    )?;
    let palette_digest = palette.provenance().sha256;
    let gray4_code_map = snap.gray4_code_map;
    let layout_key = layout_to_key(&FrameLayout::default());
    let image_settings = input.settings.to_key(&input.source);

    let ticket = {
        let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        let key = CompatibilityKey {
            width: panel_w,
            height: panel_h,
            scheme_wire: scheme as u8,
            drive_mode: resolved_drive_mode,
            config_revision: 0, // stamped by begin_preparation
            palette_digest,
            gray4_code_map,
            layout: layout_key,
            image_settings,
        };
        cache.begin_preparation(input.job_id, target.clone(), key)
    };

    let mut frame = dither_upload_source(
        panel_w,
        panel_h,
        scheme,
        &palette,
        &input.source,
        &input.settings,
    )?;
    if frame.scheme == ColorScheme::Gray4Bpp2 {
        if let Some(target_map) = gray4_code_map {
            remap_gray4_pixels(&mut frame.pixels, target_map);
        }
    }

    let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    let outcome = cache.publish_if_current(
        ticket,
        frame,
        Some((panel_w, panel_h, probed_scheme)),
        Some((scheme, resolved_drive_mode, palette)),
    );
    Ok(outcome.is_published())
}

struct PreparedStage {
    target_id: PhysicalTargetId,
    panel: (u16, u16),
    scheme: ColorScheme,
    resolved_drive_mode: Option<u8>,
    palette: DisplayPalette,
    gray4_code_map: Option<[u8; 4]>,
    config_revision: u64,
    compat_key: CompatibilityKey,
    cached_frame: Option<IndexedFrame>,
}

fn begin_upload_prepare_stage(
    input: &UploadPreparationInput,
    snap_opt: Option<&DeviceSnapshot>,
    panel: (u16, u16),
    probed_scheme: ColorScheme,
) -> Result<PreparedStage, String> {
    let (panel_w, panel_h) = panel;
    if panel_w == 0 || panel_h == 0 {
        return Err("panel dimensions unknown after ReadConfig".to_owned());
    }
    let target_id = PhysicalTargetId::canonicalize(&input.route_alias);
    let (scheme, resolved_drive_mode) = resolve_upload_scheme_and_mode(
        snap_opt,
        probed_scheme,
        input.color_scheme_wire,
        input.drive_mode,
    )?;
    let calibrations = snap_opt.map(|s| s.calibrations.as_slice()).unwrap_or(&[]);
    let palette = resolve_device_palette(
        target_id.as_str(),
        scheme,
        resolved_drive_mode,
        calibrations,
    )?;
    let palette_digest = palette.provenance().sha256;
    let gray4_code_map = snap_opt.and_then(|s| s.gray4_code_map);
    let layout_key = layout_to_key(&FrameLayout::default());
    let image_settings = input.settings.to_key(&input.source);

    let (config_revision, compat_key, cached_frame) = {
        let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        let rev = cache.cache_resolved_palette(
            &target_id,
            (panel_w, panel_h, probed_scheme),
            scheme,
            resolved_drive_mode,
            palette.clone(),
        );
        let key = CompatibilityKey {
            width: panel_w,
            height: panel_h,
            scheme_wire: scheme as u8,
            drive_mode: resolved_drive_mode,
            config_revision: rev,
            palette_digest,
            gray4_code_map,
            layout: layout_key,
            image_settings,
        };
        let hit = if matches!(input.source, UploadImageSource::Fixture(_)) {
            None
        } else {
            cache.take_prepared_frame(input.job_id, &target_id, &key)
        };
        (rev, key, hit)
    };

    Ok(PreparedStage {
        target_id,
        panel,
        scheme,
        resolved_drive_mode,
        palette,
        gray4_code_map,
        config_revision,
        compat_key,
        cached_frame,
    })
}

fn finalize_upload_prepare_stage(
    stage: PreparedStage,
    input: &UploadPreparationInput,
    snap_opt: Option<&DeviceSnapshot>,
    config_read_ok: bool,
    mut frame: IndexedFrame,
    used_prepared_cache: bool,
) -> Result<PreparedUploadRequest, String> {
    if !used_prepared_cache && frame.scheme == ColorScheme::Gray4Bpp2 {
        if let Some(target_map) = stage.gray4_code_map {
            remap_gray4_pixels(&mut frame.pixels, target_map);
        }
    }

    let raw_bytes = frame
        .scheme
        .required_len(frame.width, frame.height)
        .map_err(|e| format!("invalid frame dimensions: {e:?}"))? as u64;
    let kind = input.settings.update_kind();
    let upload_plan = plan_bridge_upload(
        &stage.target_id,
        snap_opt,
        kind,
        &frame,
        stage.resolved_drive_mode,
    );

    Ok(PreparedUploadRequest {
        target_id: stage.target_id,
        config_revision: stage.config_revision,
        compatibility_key: stage.compat_key,
        frame,
        upload_plan,
        raw_bytes,
        config_read_ok,
        used_prepared_cache,
        resolved_drive_mode: stage.resolved_drive_mode,
    })
}

/// Converged upload preparation policy shared by LAN, proxy, and scheduled routes.
pub(crate) fn prepare_upload_request<F>(
    input: &UploadPreparationInput,
    snap_opt: Option<&DeviceSnapshot>,
    panel: (u16, u16),
    probed_scheme: ColorScheme,
    config_read_ok: bool,
    mut render_on_miss: F,
) -> Result<PreparedUploadRequest, String>
where
    F: FnMut(
        u16,
        u16,
        ColorScheme,
        DisplayPalette,
        &UploadImageSource,
        &UploadImageSettings,
    ) -> Result<IndexedFrame, String>,
{
    let mut stage = begin_upload_prepare_stage(input, snap_opt, panel, probed_scheme)?;
    let (frame, used_prepared_cache) = if let Some(prepared) = stage.cached_frame.take() {
        (prepared, true)
    } else {
        let rendered = render_on_miss(
            stage.panel.0,
            stage.panel.1,
            stage.scheme,
            stage.palette.clone(),
            &input.source,
            &input.settings,
        )?;
        (rendered, false)
    };
    finalize_upload_prepare_stage(
        stage,
        input,
        snap_opt,
        config_read_ok,
        frame,
        used_prepared_cache,
    )
}

/// Async variant of [`prepare_upload_request`] for BLE (`BleLinkHandle::run_upload`),
/// executing the exact same compatibility-key lookup, Gray4 remapping, and
/// baseline upload planning while allowing async speculative dithering on cache miss.
pub(crate) async fn prepare_upload_request_async<F, Fut>(
    input: &UploadPreparationInput,
    snap_opt: Option<&DeviceSnapshot>,
    panel: (u16, u16),
    probed_scheme: ColorScheme,
    config_read_ok: bool,
    render_on_miss: F,
) -> Result<PreparedUploadRequest, String>
where
    F: FnOnce(u16, u16, ColorScheme, DisplayPalette) -> Fut,
    Fut: core::future::Future<Output = Result<IndexedFrame, String>>,
{
    let mut stage = begin_upload_prepare_stage(input, snap_opt, panel, probed_scheme)?;
    let (frame, used_prepared_cache) = if let Some(prepared) = stage.cached_frame.take() {
        (prepared, true)
    } else {
        let rendered = render_on_miss(
            stage.panel.0,
            stage.panel.1,
            stage.scheme,
            stage.palette.clone(),
        )
        .await?;
        (rendered, false)
    };
    finalize_upload_prepare_stage(
        stage,
        input,
        snap_opt,
        config_read_ok,
        frame,
        used_prepared_cache,
    )
}

pub(crate) fn plan_bridge_upload(
    target_id: &PhysicalTargetId,
    snap_opt: Option<&DeviceSnapshot>,
    kind: UpdateKind,
    frame: &IndexedFrame,
    resolved_drive_mode: Option<u8>,
) -> BridgeUploadPlan {
    let is_diff_partial_mode = mode_requires_old_and_new_planes(snap_opt, resolved_drive_mode);
    let wants_partial = is_diff_partial_mode || kind == UpdateKind::Partial;
    let primary_is_1bpp = snap_opt.is_some_and(|s| s.transfer_capabilities.is_1bpp);
    let mode_supports_partial = resolved_drive_mode.is_some_and(|mode_idx| {
        snap_opt.is_some_and(|s| {
            s.drive_modes.iter().any(|m| {
                m.mode_index == mode_idx
                    && m.color_scheme == ColorScheme::Mono1Bpp as u8
                    && (m.requires_old_and_new_planes || m.supports_rectangle)
            })
        })
    });
    let supports_partial = if resolved_drive_mode.is_some() && !primary_is_1bpp {
        mode_supports_partial
    } else {
        snap_opt.is_some_and(|s| s.transfer_capabilities.supports_partial) || mode_supports_partial
    };
    let baseline_full_drive_mode = if primary_is_1bpp {
        None
    } else {
        snap_opt
            .and_then(|s| {
                s.drive_modes.iter().find(|m| {
                    m.color_scheme == ColorScheme::Mono1Bpp as u8
                        && m.passes == 1
                        && !m.requires_old_and_new_planes
                })
            })
            .map(|m| m.mode_index)
            .or(resolved_drive_mode)
    };
    let partial_drive_mode = if primary_is_1bpp {
        None
    } else {
        resolved_drive_mode
    };

    if wants_partial {
        if supports_partial {
            let baseline = device_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lookup_partial_baseline(target_id, frame);
            if let Some((etag, before)) = baseline {
                return BridgeUploadPlan::PartialWithFallback {
                    etag,
                    before,
                    drive_mode: partial_drive_mode,
                    fallback_drive_mode: baseline_full_drive_mode,
                    supports_partial,
                };
            }
        }
        return BridgeUploadPlan::Single {
            kind: UpdateKind::Full,
            drive_mode: baseline_full_drive_mode,
            establish_baseline: supports_partial && frame.scheme == ColorScheme::Mono1Bpp,
        };
    }

    BridgeUploadPlan::Single {
        kind,
        drive_mode: resolved_drive_mode,
        establish_baseline: kind == UpdateKind::Full
            && frame.scheme == ColorScheme::Mono1Bpp
            && supports_partial
            && (resolved_drive_mode.is_none() || !primary_is_1bpp),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use od_host::coordinator::types::{
        CachedTagSnapshot, CalibrationEntrySummary, CalibrationSummary, DeviceId, DeviceSnapshot,
        DriveModeSummary,
    };
    use od_host::update::{IndexedFrame, UpdateKind, UpdateOutcome, UpdateRunId};
    use od_imaging::{ColorScheme, FrameLayout};

    use super::*;
    use crate::cache::{
        PreparedFrameCache, PublishOutcome, RouteBudget, RouteKindTag, SendRequest,
        MAX_PREPARED_FRAMES,
    };
    use crate::lease::{
        ble_allocate_owner_id, transport_release_target_lease, transport_try_acquire_target_lease,
    };

    fn make_snapshot(
        width: u16,
        height: u16,
        is_1bpp: bool,
        supports_partial: bool,
        gray4_code_map: Option<[u8; 4]>,
        calibrations: Vec<CalibrationSummary>,
    ) -> DeviceSnapshot {
        CachedTagSnapshot {
            display_name: None,
            panel_width: width,
            panel_height: height,
            supports_pipe: true,
            supports_compression: false,
            supports_partial,
            is_1bpp,
            drive_caps: None,
            drive_modes: if supports_partial {
                vec![DriveModeSummary {
                    mode_index: 1,
                    name: "partial".to_owned(),
                    color_scheme: ColorScheme::Mono1Bpp as u8,
                    passes: 1,
                    requires_old_and_new_planes: true,
                    supports_rectangle: true,
                    rectangle_requires_full_frame: false,
                }]
            } else {
                Vec::new()
            },
            calibrations,
            gray4_code_map,
            config_metadata: None,
        }
        .into_device_snapshot(DeviceId(0))
    }

    fn independent_gradient_rgba(width: u16, height: u16) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
        for y in 0..height {
            for x in 0..width {
                let v = ((u32::from(x) * 255) / u32::from(width.max(1))) as u8;
                let g = ((u32::from(y) * 255) / u32::from(height.max(1))) as u8;
                rgba.extend_from_slice(&[v, g, v ^ g, 255]);
            }
        }
        rgba
    }

    fn default_settings() -> UploadImageSettings {
        UploadImageSettings {
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "ordered".to_owned(),
            refresh_mode: "full".to_owned(),
            lab_method: None,
            lab_params: None,
        }
    }

    /// Production trace: prepare over BLE alias, switch to LAN alias for the
    /// same physical tag -> prepared frame is preserved, live LAN route budget
    /// is resolved at send time, and output matches fresh-probe uncached output
    /// byte-for-byte.
    #[test]
    fn od170_ble_to_lan_transport_switch_preserves_prepared_frame_and_matches_fresh_probe() {
        let ble_alias = RouteAlias::new("ble:OD170-SWITCH-AA:BB:CC");
        let lan_alias = RouteAlias::new("lan:od170-switch-aa:bb:cc");
        let target = PhysicalTargetId::canonicalize(&ble_alias);
        assert_eq!(target, PhysicalTargetId::canonicalize(&lan_alias));

        let snap = make_snapshot(16, 8, true, true, None, Vec::new());
        let probed = assemble_and_cache_probe_result(&ble_alias, true, &snap, false).unwrap();
        assert!(probed.config_read_ok);

        let rgba = independent_gradient_rgba(16, 8);
        let prep_ble = UploadPreparationInput {
            job_id: 7001,
            route_alias: ble_alias.clone(),
            width_hint: 16,
            height_hint: 8,
            color_scheme_wire: ColorScheme::Mono1Bpp as u8,
            drive_mode: None,
            source: UploadImageSource::Rgba(rgba.clone()),
            settings: default_settings(),
        };
        assert!(pre_prepare_upload_frame(prep_ble).unwrap());

        // Switch transport to LAN alias and prepare the upload request:
        // must hit the prepared cache with zero re-dither callback invocations.
        let mut lan_dither_calls = 0usize;
        let prep_lan = UploadPreparationInput {
            job_id: 7001,
            route_alias: lan_alias.clone(),
            width_hint: 16,
            height_hint: 8,
            color_scheme_wire: ColorScheme::Mono1Bpp as u8,
            drive_mode: None,
            source: UploadImageSource::Rgba(rgba.clone()),
            settings: default_settings(),
        };
        let cached_req = prepare_upload_request(
            &prep_lan,
            Some(&snap),
            (16, 8),
            ColorScheme::Mono1Bpp,
            true,
            |pw, ph, scheme, pal, src, set| {
                lan_dither_calls += 1;
                dither_upload_source(pw, ph, scheme, &pal, src, set)
            },
        )
        .unwrap();
        assert!(
            cached_req.used_prepared_cache(),
            "compatible prepared frame must survive BLE -> LAN switch"
        );
        assert_eq!(lan_dither_calls, 0, "cache hit must not re-dither");

        // Bind a fresh live LAN route budget at send time.
        let lan_budget = RouteBudget::resolve(RouteKindTag::LanTcp, 1024).unwrap();
        let lan_send =
            SendRequest::bind_route(cached_req.target_id().clone(), cached_req, lan_budget);
        assert_eq!(lan_send.route_budget().route_kind(), RouteKindTag::LanTcp);
        assert_eq!(lan_send.route_budget().max_payload_bytes(), 1024);

        // Fresh uncached probe + prepare on the exact same independent fixture
        // must produce byte-identical output.
        {
            let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.invalidate_for_reboot(&target);
        }
        let mut fresh_dither_calls = 0usize;
        let fresh_req = prepare_upload_request(
            &prep_lan,
            Some(&snap),
            (16, 8),
            ColorScheme::Mono1Bpp,
            true,
            |pw, ph, scheme, pal, src, set| {
                fresh_dither_calls += 1;
                dither_upload_source(pw, ph, scheme, &pal, src, set)
            },
        )
        .unwrap();
        assert!(!fresh_req.used_prepared_cache());
        assert_eq!(fresh_dither_calls, 1);
        assert_eq!(
            lan_send.prepared().frame().pixels,
            fresh_req.frame().pixels,
            "cache-hit and fresh-probe frames must be pixel-identical"
        );
        assert_eq!(lan_send.prepared().raw_bytes(), fresh_req.raw_bytes());
    }

    /// Production trace: same physical tag across two aliases enforces one
    /// physical lease, while two distinct physical tags proceed concurrently
    /// with independent cache entries and zero cross-target invalidation.
    #[test]
    fn od170_two_aliases_share_one_physical_lease_and_distinct_tags_run_concurrently() {
        let alias_ble = RouteAlias::new("ble:OD170-DUAL-11:22:33");
        let alias_lan = RouteAlias::new("lan:od170-dual-11:22:33");
        let other_alias = RouteAlias::new("ble:OD170-OTHER-44:55:66");

        let phys_a = PhysicalTargetId::canonicalize(&alias_ble);
        let phys_a_lan = PhysicalTargetId::canonicalize(&alias_lan);
        let phys_b = PhysicalTargetId::canonicalize(&other_alias);
        assert_eq!(phys_a, phys_a_lan);
        assert_ne!(phys_a, phys_b);

        let owner_ble = ble_allocate_owner_id();
        let owner_lan = ble_allocate_owner_id();
        let owner_other = ble_allocate_owner_id();

        let grant_a = transport_try_acquire_target_lease(
            phys_a.as_str().to_owned(),
            owner_ble,
            1,
            7101,
            "ble".to_owned(),
        );
        assert!(grant_a.acquired);

        // Second alias of the SAME physical tag is rejected by the one physical lease.
        let grant_a_lan = transport_try_acquire_target_lease(
            phys_a_lan.as_str().to_owned(),
            owner_lan,
            2,
            7102,
            "lan".to_owned(),
        );
        assert!(!grant_a_lan.acquired);
        assert_eq!(grant_a_lan.holder_owner_id, Some(owner_ble));

        // Distinct physical tag acquires concurrently without contention.
        let grant_b = transport_try_acquire_target_lease(
            phys_b.as_str().to_owned(),
            owner_other,
            3,
            7103,
            "ble".to_owned(),
        );
        assert!(grant_b.acquired);

        assert!(transport_release_target_lease(
            phys_a.as_str().to_owned(),
            owner_ble,
            1,
            grant_a.connection_generation,
        ));
        assert!(transport_release_target_lease(
            phys_b.as_str().to_owned(),
            owner_other,
            3,
            grant_b.connection_generation,
        ));
    }

    /// Production trace: race preparation with config revision invalidation
    /// across real OS threads under a barrier + verify bounded eviction never
    /// allows a stale publication to replace newer data or evict unrelated entries.
    #[test]
    fn od170_concurrent_prepare_vs_invalidation_prevents_stale_publish_and_bounds_eviction() {
        let cache = Arc::new(std::sync::Mutex::new(PreparedFrameCache::new()));
        let target_raced = PhysicalTargetId::canonicalize(&RouteAlias::new("ble:OD170-RACE-TAG"));
        let frame = IndexedFrame {
            width: 8,
            height: 8,
            scheme: ColorScheme::Mono1Bpp,
            layout: FrameLayout::default(),
            pixels: vec![1u8; 64],
        };
        let make_key = |rev: u64, tag_byte: u8| CompatibilityKey {
            width: 8,
            height: 8,
            scheme_wire: ColorScheme::Mono1Bpp as u8,
            drive_mode: None,
            config_revision: rev,
            palette_digest: [tag_byte; 32],
            gray4_code_map: None,
            layout: LayoutKey::default(),
            image_settings: ImageSettingsKey::default(),
        };

        // Fill cache to exact capacity (MAX_PREPARED_FRAMES) with unrelated valid entries.
        {
            let mut c = cache.lock().unwrap();
            for i in 0..MAX_PREPARED_FRAMES {
                let t = PhysicalTargetId::canonicalize(&RouteAlias::new(format!(
                    "lan:OD170-UNRELATED-{i}"
                )));
                let tkt = c.begin_preparation(8000 + i as u64, t, make_key(0, i as u8));
                assert_eq!(
                    c.publish_if_current(tkt, frame.clone()),
                    PublishOutcome::Inserted
                );
            }
            assert_eq!(c.len(), MAX_PREPARED_FRAMES);
        }

        // Thread 1 mints a ticket at rev 0, synchronizes at barrier; Thread 2 bumps
        // config revision before Thread 1 publishes.
        let barrier_minted = Arc::new(Barrier::new(2));
        let barrier_bumped = Arc::new(Barrier::new(2));

        let c1 = Arc::clone(&cache);
        let t1 = target_raced.clone();
        let b_mint1 = Arc::clone(&barrier_minted);
        let b_bump1 = Arc::clone(&barrier_bumped);
        let f1 = frame.clone();
        let prep_thread = thread::spawn(move || {
            let ticket = {
                let c = c1.lock().unwrap();
                c.begin_preparation(9999, t1, make_key(0, 0xAA))
            };
            b_mint1.wait();
            b_bump1.wait();
            let mut c = c1.lock().unwrap();
            c.publish_if_current(ticket, f1)
        });

        let c2 = Arc::clone(&cache);
        let t2 = target_raced.clone();
        let b_mint2 = Arc::clone(&barrier_minted);
        let b_bump2 = Arc::clone(&barrier_bumped);
        let inv_thread = thread::spawn(move || {
            b_mint2.wait();
            let new_rev = {
                let mut c = c2.lock().unwrap();
                c.invalidate_config(&t2)
            };
            b_bump2.wait();
            new_rev
        });

        let pub_outcome = prep_thread.join().unwrap();
        let new_rev = inv_thread.join().unwrap();
        assert_eq!(new_rev, 1);
        assert_eq!(
            pub_outcome,
            PublishOutcome::StaleRevision,
            "in-flight preparation from rev 0 must be rejected after config bump to rev 1"
        );

        // Every single unrelated entry in the full table must survive untouched!
        let mut c = cache.lock().unwrap();
        assert_eq!(c.len(), MAX_PREPARED_FRAMES);
        for i in 0..MAX_PREPARED_FRAMES {
            let t = PhysicalTargetId::canonicalize(&RouteAlias::new(format!(
                "lan:OD170-UNRELATED-{i}"
            )));
            assert!(
                c.lookup_prepared(8000 + i as u64, &t, &make_key(0, i as u8))
                    .is_some(),
                "stale publish must never evict unrelated valid entry {i}"
            );
        }

        // Now publish a fresh current-revision entry on the full table: oldest (8000) is evicted,
        // capacity stays bounded at MAX_PREPARED_FRAMES.
        let fresh_ticket = c.begin_preparation(9001, target_raced.clone(), make_key(new_rev, 0xBB));
        assert_eq!(
            c.publish_if_current(fresh_ticket, frame),
            PublishOutcome::Evicted {
                evicted_job_id: 8000
            }
        );
        assert_eq!(c.len(), MAX_PREPARED_FRAMES);
    }

    /// Production trace: palette change, Gray4 code-map change, and expired/mismatched
    /// partial baseline each force re-preparation or full fallback cleanly.
    #[test]
    fn od170_palette_gray4_mapping_and_expired_baseline_invalidation_traces() {
        let alias = RouteAlias::new("ble:OD170-COMPAT-TRACE");
        let target = PhysicalTargetId::canonicalize(&alias);

        let cal_a = vec![CalibrationSummary {
            mode_index: 0,
            cal_flags: 0,
            measured: true,
            entries: vec![
                CalibrationEntrySummary {
                    code: 0, // black
                    lab_x100: [1000, 0, 0],
                },
                CalibrationEntrySummary {
                    code: 1, // white (normalised to panel white L*=100)
                    lab_x100: [10000, 0, 0],
                },
            ],
        }];
        let cal_b = vec![CalibrationSummary {
            mode_index: 0,
            cal_flags: 0,
            measured: true,
            entries: vec![
                CalibrationEntrySummary {
                    code: 0, // black (different calibration)
                    lab_x100: [2200, 100, -100],
                },
                CalibrationEntrySummary {
                    code: 1, // white
                    lab_x100: [10000, 0, 0],
                },
            ],
        }];
        let pal_a =
            resolve_device_palette(target.as_str(), ColorScheme::Mono1Bpp, None, &cal_a).unwrap();
        let pal_b =
            resolve_device_palette(target.as_str(), ColorScheme::Mono1Bpp, None, &cal_b).unwrap();
        assert!(
            pal_a.provenance().measured && pal_b.provenance().measured,
            "pal_a={:?} pal_b={:?}",
            pal_a.provenance(),
            pal_b.provenance()
        );
        assert_ne!(
            pal_a.provenance().sha256,
            pal_b.provenance().sha256,
            "test fixture calibrations must produce distinct palette digests"
        );

        // 1) Palette change invalidates prepared frame reuse.
        let snap_pal_a = make_snapshot(8, 8, true, false, None, cal_a);
        let snap_pal_b = make_snapshot(8, 8, true, false, None, cal_b);
        assemble_and_cache_probe_result(&alias, true, &snap_pal_a, false).unwrap();

        let rgba = independent_gradient_rgba(8, 8);
        let make_input = |job_id, scheme: ColorScheme| UploadPreparationInput {
            job_id,
            route_alias: alias.clone(),
            width_hint: 8,
            height_hint: 8,
            color_scheme_wire: scheme as u8,
            drive_mode: None,
            source: UploadImageSource::Rgba(rgba.clone()),
            settings: default_settings(),
        };
        assert!(pre_prepare_upload_frame(make_input(7201, ColorScheme::Mono1Bpp)).unwrap());

        let prep_pal_b = prepare_upload_request(
            &make_input(7201, ColorScheme::Mono1Bpp),
            Some(&snap_pal_b),
            (8, 8),
            ColorScheme::Mono1Bpp,
            true,
            |pw, ph, scheme, pal, src, set| dither_upload_source(pw, ph, scheme, &pal, src, set),
        )
        .unwrap();
        assert!(
            !prep_pal_b.used_prepared_cache(),
            "palette digest change must prevent prepared-frame reuse"
        );

        // 2) Gray4 mapping change invalidates prepared frame reuse and remaps pixels.
        let snap_map_a = make_snapshot(8, 8, false, false, Some([0, 1, 2, 3]), Vec::new());
        let snap_map_b = make_snapshot(8, 8, false, false, Some([3, 2, 1, 0]), Vec::new());
        assemble_and_cache_probe_result(&alias, true, &snap_map_a, false).unwrap();
        assert!(pre_prepare_upload_frame(make_input(7202, ColorScheme::Gray4Bpp2)).unwrap());
        let prep_map_b = prepare_upload_request(
            &make_input(7202, ColorScheme::Gray4Bpp2),
            Some(&snap_map_b),
            (8, 8),
            ColorScheme::Gray4Bpp2,
            true,
            |pw, ph, scheme, pal, src, set| dither_upload_source(pw, ph, scheme, &pal, src, set),
        )
        .unwrap();
        assert!(
            !prep_map_b.used_prepared_cache(),
            "gray4_code_map change must prevent prepared-frame reuse"
        );

        // 3) Expired / reboot-invalidated baseline forces Full + establish_baseline.
        let mono_snap = make_snapshot(8, 8, true, true, None, Vec::new());
        let mono_frame = IndexedFrame {
            width: 8,
            height: 8,
            scheme: ColorScheme::Mono1Bpp,
            layout: FrameLayout::default(),
            pixels: vec![0u8; 64],
        };
        {
            let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.record_upload_outcome(
                &target,
                &mono_frame,
                &UpdateOutcome {
                    run_id: UpdateRunId(1),
                    confirmed_kind: UpdateKind::Full,
                    affected_bounds: None,
                    committed_etag: Some(99),
                    unchanged: false,
                    retransmissions: 0,
                },
            );
        }
        assert!(matches!(
            plan_bridge_upload(
                &target,
                Some(&mono_snap),
                UpdateKind::Partial,
                &mono_frame,
                Some(1)
            ),
            BridgeUploadPlan::PartialWithFallback { etag: 99, .. }
        ));
        {
            let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.invalidate_for_reboot(&target);
        }
        assert!(matches!(
            plan_bridge_upload(
                &target,
                Some(&mono_snap),
                UpdateKind::Partial,
                &mono_frame,
                Some(1)
            ),
            BridgeUploadPlan::Single {
                kind: UpdateKind::Full,
                establish_baseline: true,
                ..
            }
        ));
    }

    /// Production trace: demonstrates a mock proxy route and a scheduled image
    /// source using the converged preparation policy without importing Android
    /// mirroring (`mirror_store`) into the planner.
    #[test]
    fn od170_mock_proxy_route_and_scheduled_image_source_without_mirror_import() {
        struct ScheduledImageSource {
            schedule_tick: u64,
            width: u16,
            height: u16,
        }
        impl ScheduledImageSource {
            fn next_upload(&self, job_id: u64, route_alias: RouteAlias) -> UploadPreparationInput {
                let mut rgba = independent_gradient_rgba(self.width, self.height);
                rgba[0] = (self.schedule_tick & 0xFF) as u8;
                UploadPreparationInput {
                    job_id,
                    route_alias,
                    width_hint: self.width,
                    height_hint: self.height,
                    color_scheme_wire: ColorScheme::Mono1Bpp as u8,
                    drive_mode: None,
                    source: UploadImageSource::Rgba(rgba),
                    settings: default_settings(),
                }
            }
        }

        struct MockProxyRoute {
            proxy_mtu: usize,
        }
        impl MockProxyRoute {
            fn resolve_budget(&self) -> Result<RouteBudget, String> {
                RouteBudget::resolve(RouteKindTag::Proxy, self.proxy_mtu)
            }
        }

        let proxy_alias = RouteAlias::new("proxy:OD170-SCHEDULED-TAG");
        let snap = make_snapshot(16, 8, true, true, None, Vec::new());
        assemble_and_cache_probe_result(&proxy_alias, true, &snap, false).unwrap();

        let scheduler = ScheduledImageSource {
            schedule_tick: 7,
            width: 16,
            height: 8,
        };
        let input = scheduler.next_upload(7301, proxy_alias.clone());
        assert!(pre_prepare_upload_frame(scheduler.next_upload(7301, proxy_alias)).unwrap());

        let prepared = prepare_upload_request(
            &input,
            Some(&snap),
            (16, 8),
            ColorScheme::Mono1Bpp,
            true,
            |pw, ph, scheme, pal, src, set| dither_upload_source(pw, ph, scheme, &pal, src, set),
        )
        .unwrap();
        assert!(prepared.used_prepared_cache());

        let proxy = MockProxyRoute { proxy_mtu: 512 };
        let send_req = SendRequest::bind_route(
            prepared.target_id().clone(),
            prepared,
            proxy.resolve_budget().unwrap(),
        );
        assert_eq!(send_req.route_budget().route_kind(), RouteKindTag::Proxy);
        assert_eq!(send_req.route_budget().max_payload_bytes(), 512);
        assert!(RouteBudget::resolve(RouteKindTag::Proxy, 0).is_err());
    }
}
