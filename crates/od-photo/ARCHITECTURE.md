# `od-photo` Architecture

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry) and [crate AGENTS.md](AGENTS.md).

`od-photo` is a host-only (`std`) photo-dithering and image-normalization adapter (`OD-122`) over `epaper-dithering-core`. Its primary architectural boundary is isolation: it keeps `epaper-dithering-core`, `rayon` parallelism, floating-point color math (`OKLab`, `CIELAB` D50→D65 Bradford adaptation), SHA-256 provenance hashing, and optional `image` decoding (`feature = "decode"`) out of the `no_std` embedded crates (`od-proto`, `od-imaging`). All public types belong to `od-photo` or `od-imaging`; no third-party crate types are exposed in the public API.

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Built-in, JSON & calibrated palette loading and canonical ink mapping | [src/lib.rs](src/lib.rs#L33-L47), [src/lib.rs](src/lib.rs#L422-L890) (`DisplayPalette`, `PaletteProvenance`, `CalibrationEntry`, `canonical_index_for_ink`, `canonical_index_for_panel_code`, `expected_palette_inks`) | Immutable `DisplayPalette` owning `PaletteProvenance`, `epaper_dithering_core::palette::Palette`, `entry_to_canonical: Vec<u8>`, and `canonical_preview_srgb: Vec<[u8; 3]>` | Constructed once via `from_json`, `builtin`, `builtin_by_name`, `builtin_for_panel`, `from_calibration`, or `from_multipass_calibration` | Embeds 13 pinned JSON palettes from `palettes/` via `include_str!` (including measured Spectra 6 and `ep397yr_bwry`); maps any JSON entry order or `0xB0` single/multi-pass panel code to `od_imaging::ColorScheme` canonical indices; Bradford-adapts D50 calibration Lab to D65 |
| Dithering algorithm & render setting validation | [src/lib.rs](src/lib.rs#L48-L420) (`DitherAlgorithm`, `RenderSettings`) | Immutable value types | Caller constructs/mutates; `RenderSettings::validate` checks finite bounded `f64` fields (`exposure`, `contrast`, `saturation`, `shadows`, `highlights`, `tone`, `gamut`, `vibrance`, `gamma > 0`, `shadow_boost`, `highlight_compress`, `sharpen`) | CLI and Flutter/FFI host callers; `to_core` translates to `epaper_dithering_core::{DitherOptions, DitherMode, DbsParams}` |
| Perceptual OKLab tone pipeline, sharpening, gallery matte & Studio presets | [src/tone.rs](src/tone.rs) (`StudioTonePreset`, `TonePresetInfo`, `all_tone_presets`, `ToneParams`, `apply_studio_tone_rgb`, `srgb_u8_to_linear_lut`, `linear_srgb_to_oklab`, `oklab_to_gamut_linear_srgb`) | Stateless pure functions & static `TONE_PRESETS` table | None | Single source of truth shared with `od-bridge` (including `"natural"` / `"crisp"` / `"crisp_mono"` `FromStr` aliases and `recommended_for_scheme`); invoked by `dither_rgb` when `!ToneParams::is_identity()` to apply 2%–98% OKLab `L` stretch, contrast, gamma, shadow/highlight S-curves, skin-safe vibrance, 5-tap unsharp mask, inward chroma gamut clamping, and paper-white gallery matte |
| Physical e-paper reflectance, ambient illuminant & viewing-distance PSF preview (`OD-190`) | [src/preview.rs](src/preview.rs) (`PreviewIlluminant`, `PreviewViewMode`, `PhysicalPreviewOptions`, `render_physical_preview_rgb`, `render_physical_preview_rgba`) | Stateless pure functions | None | Exposed via `RenderResult::render_physical_preview_{rgb,rgba}` to simulate unnormalized diffuse paper reflectance, charcoal black floor, ambient lighting (`DaylightD65`, `WarmIndoor2700K`, `BrightRoom`), and linear-light optical PSF (`WallView { ppi, distance_cm }`) |
| RGB/RGBA dithering, preview generation & fingerprinting | [src/lib.rs](src/lib.rs#L857-L1142) (`dither_rgb`, `dither_rgba`, `RenderResult`, `compute_fingerprint`) | Stateless functions returning immutable `RenderResult` (`canonical_pixels`, `preview_rgb`, SHA-256 `fingerprint`) | None | Single source of truth ensuring displayed preview (`preview_rgb` / `preview_rgba`) and wire upload (`pack_with_layout` → `od_imaging::Framebuffer`) derive from the same `canonical_pixels` |
| Bounded image decoding, EXIF orientation, alpha compositing & fitting (`decode` feature) | [src/lib.rs](src/lib.rs#L139-L291), [src/lib.rs](src/lib.rs#L1144-L1360) (`FitMode`, `Rotation`, `SourceTransform`, `DecodeLimits`, `NormalizedImage`, `decode_and_fit_bytes`, `decode_and_fit_image_with`, `decode_and_fit_image`, `dither_image_bytes`, `dither_image_file_with`, `dither_image_file`) | Stateless functions returning immutable `NormalizedImage` (`rgb`, SHA-256) | None (reads file paths for `*_image_file*` helpers) | Enforces `DecodeLimits` (`max_width`, `max_height`, `max_alloc_bytes`) on `image::ImageReader`; applies EXIF orientation, composites alpha over `background_rgb`, composes `device_rotation + user_rotation`, crops before resize in `Cover` |
| Smart saliency framing, radial rotation, flip H/V, unscaled center-crop & exact-size panel crop (`OD-56`, `OD-100`) | [src/crop.rs](src/crop.rs) (`CropRect`, `AspectPreset`, `SaliencyFocus`, `SmartCropTransform`, `analyze_saliency_rgb`, `analyze_saliency_ratio_rgb` via `downsample_luma_chroma` / `compute_saliency_energy` / `build_integral_image` / `search_optimal_saliency_window`, `cover_crop_fraction`, `apply_exif_orientation_rgb`, `prepare_oriented_rgb`, `smart_crop_rgb`, `smart_crop_and_dither_rgb`, `center_crop_or_pad_rgb`, and `decode`-gated `decode_and_center_crop_bytes`, `decode_and_smart_crop_bytes`, `dither_smart_crop_bytes`); tests in [src/crop_tests.rs](src/crop_tests.rs) | Stateless geometry & saliency functions returning immutable `SaliencyFocus` / `NormalizedImage` / `(NormalizedImage, RenderResult)` | None | Computes downsampled Sobel + luminance/chroma saliency summed-area table for subject-centered `Cover` crops; applies EXIF orientation, device 90° steps, flip H/V, arbitrary `-180°..+180°` radial rotation, 1:1 unscaled center-crop/pad (`py-opendisplay` `FitMode.CROP`), aspect/manual crop, and exact `target_width × target_height` resampling before `dither_rgb` |
| Unified error boundary | [src/lib.rs](src/lib.rs#L1362-L1450) (`PhotoError`) | Stateless error enum | None | Converts `od_imaging::{FramebufferError, FrameLayoutError}` and wraps third-party palette/dither/decode errors as strings |

## Architecture Diagram

```mermaid
flowchart TD
    Host["Host Callers (CLI / Flutter FFI)"]
    PalFiles["palettes/*.json (12 pinned palettes)"]
    Cal0xB0["Device 0xB0 CalibrationEntry slice"]
    ImgCrate["image crate (optional feature: decode)"]
    CoreDither["epaper-dithering-core (Palette, dither, Lab D50->D65)"]
    Imaging["od-imaging (ColorScheme, Framebuffer, FrameLayout)"]

    Palette["DisplayPalette (canonical ink map + provenance)"]
    Normalize["normalize_and_fit_dynamic (limits, EXIF, alpha, rotate, fit)"]
    SmartCrop["crop.rs (saliency, flip H/V, radial -180..+180, exact panel crop)"]
    Tone["tone.rs (StudioTonePreset, OKLab curves, vibrance, sharpen, matte)"]
    Preview["preview.rs (reflectance, illuminants, WallView PSF)"]
    Dither["dither_rgb / dither_rgba -> RenderResult"]

    PalFiles -->|"include_str!"| Palette
    Cal0xB0 -->|"from_calibration"| Palette
    Palette --> CoreDither

    Host -->|"bytes / file path"| ImgCrate
    ImgCrate --> Normalize
    ImgCrate -->|"EXIF + alpha"| SmartCrop
    Normalize -->|"NormalizedImage (RGB24)"| Dither
    SmartCrop -->|"NormalizedImage (exact panel RGB24)"| Dither
    Host -->|"raw RGB24 / RGBA8888"| Dither
    Dither --> Tone
    Tone --> CoreDither
    CoreDither -->|"raw indices"| Dither
    Palette -->|"entry_to_canonical + preview sRGB"| Dither
    Dither -->|"RenderResult::pack_with_layout"| Imaging
    Dither -->|"preview_rgb / preview_rgba / fingerprint"| Host
    Dither -->|"preview_rgb"| Preview
    Preview -->|"physical preview RGB/RGBA"| Host
```

## Lifecycle & Statefulness

`od-photo` is a purely functional, stateless transformation pipeline with no mutable globals, background threads of its own (thread-pool execution is delegated to `epaper-dithering-core`), persistent caches, or session state. Callers own `DisplayPalette`, `NormalizedImage`, and `RenderResult` values and invalidate caches via `RenderResult.fingerprint` and `NormalizedImage.sha256`.

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Public API never exposes `epaper-dithering-core` or `image` types | Private fields/helpers; `PhotoError` wraps external errors | [src/lib.rs](src/lib.rs#L35-L445), [src/lib.rs](src/lib.rs#L1390-L1499) |
| Palette entry order does not affect canonical pixels, preview, or packed wire bytes | `entry_to_canonical` remapping validated for exact ink count, no duplicates, and full coverage | [src/tests.rs](src/tests.rs#L64-L95) (`reordered_palette_produces_identical_canonical_pixels_preview_and_packed_bytes`) |
| Determinism & cache invalidation across algorithm, settings, palette, and dimensions | Canonicalized `f64` bit hashing (`-0.0` → `+0.0`) in `compute_fingerprint` | [src/tests.rs](src/tests.rs#L98-L144) (`repeated_runs_are_deterministic_and_fingerprints_invalidate_on_changes`) |
| Every built-in palette (13) × every `DitherAlgorithm` (10) emits non-degenerate in-range canonical indices, matching preview RGB, and valid `od-imaging` frames; canonical indices, preview sRGB, and multi-stripe packed wire bytes match pinned `py-opendisplay` (`epaper-dithering 7.1.0`) across PNG/RGBA/JPEG, `0/90/180/270`/combined rotations, and `contain`/`cover`/`stretch`/`crop` fits (`OD-34`, `OD-100`) | Runtime bounds check + `od_imaging::Framebuffer` + `ScanlinePacker` + CI `tools/od-imaging/generate_python_photo_fixtures.py --check` | [src/tests.rs](src/tests.rs) (`golden_matrix_covers_every_palette_and_every_algorithm`), [tests/diffusion_seam.rs](tests/diffusion_seam.rs), [tests/python_photo_shadow.rs](tests/python_photo_shadow.rs) |
| `0xB0` calibration panel codes map to canonical indices and adapt D50→D65 | `canonical_index_for_panel_code` + `d50_entry_to_d65` (`relative_to_d65`) | [src/tests.rs](src/tests.rs) (`calibration_palette_and_auto_contrast_stretch_midtones`, `calibration_spectra6_maps_panel_codes_and_adapts_d50_to_d65`) |
| OKLab tone adjustments, curves, vibrance, sharpening & matte preserve neutral gray, endpoints, and chromatic hue | Perceptual OKLab `L` pipeline + inward chroma clamping in `src/tone.rs` | [src/tests.rs](src/tests.rs) (`oklab_tone_adjustments_preserve_hue_and_neutral_gray`), [src/tone.rs](src/tone.rs) (`tone_presets_are_deterministic_and_validate_cleanly`, `presets_improve_spectra6_bwry_and_mono_deterministically_with_preview_parity`, `shadow_boost_and_gamma_pin_endpoints_and_lift_monotonically`, `highlight_compress_pins_endpoints_and_protects_bright_detail`, `vibrance_protects_skin_tones_relative_to_muted_cool_hues`, `sharpen_enhances_step_edge_contrast`, `matte_px_adds_pure_paper_white_gallery_border`) |
| Physical e-paper reflectance, illuminant shift & linear-light WallView PSF validate inputs and model optical blending deterministically (`OD-190`) | `PhysicalPreviewOptions::validate` + linear-light reflectance/Gaussian PSF in `src/preview.rs` | [src/preview.rs](src/preview.rs) (`unnormalized_reflectance_and_illuminants_behave_physically`, `wall_view_psf_blends_checkerboard_dither_in_linear_light`, `illuminant_parsing_and_validation_fail_closed`), [tests/post_dither_composite.rs](tests/post_dither_composite.rs) |
| Decompression-bomb limits, EXIF orientation, alpha compositing, and extreme-aspect `Cover` crop-before-resize | `build_image_limits`, `decode_oriented_image`, `normalize_and_fit_dynamic` (`fit_dynamic_rgb`, `fit_dynamic_cover`, `fit_dynamic_contain`) (`feature = "decode"`) | [src/tests.rs](src/tests.rs#L220-L244), [src/tests.rs](src/tests.rs#L437-L505), [src/tests.rs](src/tests.rs#L568-L646) |
| Smart saliency framing, radial rotation (`-180°..+180°`), flip H/V, and exact panel dimensions across portrait/wide/rotated/low-res inputs | `SmartCropTransform::validate`, `analyze_saliency_rgb`, `smart_crop_rgb`, `smart_crop_and_dither_rgb`, `dither_smart_crop_bytes` | [src/crop_tests.rs](src/crop_tests.rs#L23-L287) (`smart_crop_portrait_wide_rotated_and_low_res_return_exact_panel_dimensions`, `flip_and_manual_crop_produce_exact_expected_pixels`, `rejects_invalid_rotation_and_crop_bounds`, `decode_and_smart_crop_bytes_applies_exif_and_radial_rotation_before_dither`) |

### Known Gaps & Follow-Ups
- **Feature-gated decode tests**: `decode` is optional in [Cargo.toml](Cargo.toml#L8-L10) so light callers avoid `image`; `scripts/quality-gate.sh` explicitly runs `cargo test -p od-photo --features decode --locked` in `pre-push` and `ci` modes so decode, EXIF, OOM, and Python photo-shadow tests execute on every gate run.
- **Multi-pass calibration**: `DisplayPalette::from_multipass_calibration` models arbitrary `2..=256`-entry multi-pass `0xB0` palettes (such as 3-pass Spectra 6 `colour24` and `BWRY16`), with per-pass wire packing delegated to `od_imaging::ScanlinePacker::new_raw` / `unpack_pass_code`.
- **No Kani proofs**: Host-only floating-point adapter over third-party `epaper-dithering-core`; correctness is verified via unit/golden-matrix tests rather than symbolic proofs.
