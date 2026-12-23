# `od-photo` Architecture

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry) and [crate AGENTS.md](AGENTS.md).

`od-photo` is a host-only (`std`) photo-dithering and image-normalization adapter (`OD-122`) over `epaper-dithering-core`. Its primary architectural boundary is isolation: it keeps `epaper-dithering-core`, `rayon` parallelism, floating-point color math (`OKLab`, `CIELAB` D50→D65 Bradford adaptation), SHA-256 provenance hashing, and optional `image` decoding (`feature = "decode"`) out of the `no_std` embedded crates (`od-proto`, `od-imaging`). All public types belong to `od-photo` or `od-imaging`; no third-party crate types are exposed in the public API.

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Built-in, JSON & calibrated palette loading and canonical ink mapping | [src/lib.rs](src/lib.rs#L20-L31), [src/lib.rs](src/lib.rs#L351-L751) (`DisplayPalette`, `PaletteProvenance`, `CalibrationEntry`, `canonical_index_for_ink`, `canonical_index_for_panel_code`, `expected_palette_inks`) | Immutable `DisplayPalette` owning `PaletteProvenance`, `epaper_dithering_core::palette::Palette`, `entry_to_canonical: Vec<u8>`, and `canonical_preview_srgb: Vec<[u8; 3]>` | Constructed once via `from_json`, `builtin`, `builtin_by_name`, or `from_calibration` | Embeds 12 pinned JSON palettes from `palettes/` via `include_str!`; maps any JSON entry order or `0xB0` panel code to `od_imaging::ColorScheme` canonical indices; Bradford-adapts D50 calibration Lab to D65 |
| Dithering algorithm & render setting validation | [src/lib.rs](src/lib.rs#L35-L349) (`DitherAlgorithm`, `RenderSettings`) | Immutable value types | Caller constructs/mutates; `RenderSettings::validate` checks finite non-negative `f64` fields | CLI and Flutter/FFI host callers; `to_core` translates to `epaper_dithering_core::{DitherOptions, DitherMode, DbsParams}` |
| Perceptual OKLab tone adjustment | [src/lib.rs](src/lib.rs#L912-L1044) (`apply_tone_adjustments`, `linear_srgb_to_oklab`, `oklab_to_gamut_linear_srgb`) | Stateless pure functions | None | Invoked by `dither_rgb` when `auto_contrast` is enabled or `contrast != 1.0`; stretches 2%–98% OKLab `L` histogram and preserves hue via inward chroma gamut clamping |
| RGB/RGBA dithering, preview generation & fingerprinting | [src/lib.rs](src/lib.rs#L753-L910), [src/lib.rs](src/lib.rs#L1046-L1086) (`dither_rgb`, `dither_rgba`, `RenderResult`, `compute_fingerprint`) | Stateless functions returning immutable `RenderResult` (`canonical_pixels`, `preview_rgb`, SHA-256 `fingerprint`) | None | Single source of truth ensuring displayed preview (`preview_rgb` / `preview_rgba`) and wire upload (`pack_with_layout` → `od_imaging::Framebuffer`) derive from the same `canonical_pixels` |
| Bounded image decoding, EXIF orientation, alpha compositing & fitting (`decode` feature) | [src/lib.rs](src/lib.rs#L118-L270), [src/lib.rs](src/lib.rs#L1088-L1281) (`FitMode`, `Rotation`, `SourceTransform`, `DecodeLimits`, `NormalizedImage`, `decode_and_fit_bytes`, `decode_and_fit_image_with`, `decode_and_fit_image`, `dither_image_bytes`, `dither_image_file_with`, `dither_image_file`) | Stateless functions returning immutable `NormalizedImage` (`rgb`, SHA-256) | None (reads file paths for `*_image_file*` helpers) | Enforces `DecodeLimits` (`max_width`, `max_height`, `max_alloc_bytes`) on `image::ImageReader`; applies EXIF orientation, composites alpha over `background_rgb`, composes `device_rotation + user_rotation`, crops before resize in `Cover` |
| Smart saliency framing, radial rotation, flip H/V & exact-size panel crop (`OD-56`) | [src/crop.rs](src/crop.rs) (`CropRect`, `AspectPreset`, `SaliencyFocus`, `SmartCropTransform`, `analyze_saliency_rgb`, `smart_crop_rgb`, `smart_crop_and_dither_rgb`, and `decode`-gated `decode_and_smart_crop_bytes`, `dither_smart_crop_bytes`) | Stateless geometry & saliency functions returning immutable `SaliencyFocus` / `NormalizedImage` / `(NormalizedImage, RenderResult)` | None | Computes downsampled Sobel + luminance/chroma saliency summed-area table for subject-centered `Cover` crops; applies EXIF orientation, device 90° steps, flip H/V, arbitrary `-180°..+180°` radial rotation, aspect/manual crop, and exact `target_width × target_height` resampling before `dither_rgb` |
| Unified error boundary | [src/lib.rs](src/lib.rs#L1283-L1364) (`PhotoError`) | Stateless error enum | None | Converts `od_imaging::{FramebufferError, FrameLayoutError}` and wraps third-party palette/dither/decode errors as strings |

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
    Tone["apply_tone_adjustments (OKLab auto_contrast + contrast)"]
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
```

## Lifecycle & Statefulness

`od-photo` is a purely functional, stateless transformation pipeline with no mutable globals, background threads of its own (thread-pool execution is delegated to `epaper-dithering-core`), persistent caches, or session state. Callers own `DisplayPalette`, `NormalizedImage`, and `RenderResult` values and invalidate caches via `RenderResult.fingerprint` and `NormalizedImage.sha256`.

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Public API never exposes `epaper-dithering-core` or `image` types | Private fields/helpers; `PhotoError` wraps external errors | [src/lib.rs](src/lib.rs#L35-L445), [src/lib.rs](src/lib.rs#L1283-L1364) |
| Palette entry order does not affect canonical pixels, preview, or packed wire bytes | `entry_to_canonical` remapping validated for exact ink count, no duplicates, and full coverage | [src/lib.rs](src/lib.rs#L1419-L1447) (`reordered_palette_produces_identical_canonical_pixels_preview_and_packed_bytes`) |
| Determinism & cache invalidation across algorithm, settings, palette, and dimensions | Canonicalized `f64` bit hashing (`-0.0` → `+0.0`) in `compute_fingerprint` | [src/lib.rs](src/lib.rs#L1449-L1501) (`repeated_runs_are_deterministic_and_fingerprints_invalidate_on_changes`) |
| Every built-in palette × every `DitherAlgorithm` emits only in-range canonical indices and valid `od-imaging` frames | Runtime bounds check + `od_imaging::Framebuffer::set_pixel` | [src/lib.rs](src/lib.rs#L1399-L1417), [src/lib.rs](src/lib.rs#L1661-L1707) (`golden_matrix_covers_every_palette_and_every_algorithm`) |
| `0xB0` calibration panel codes map to canonical indices and adapt D50→D65 | `canonical_index_for_panel_code` + `relative_to_d65` | [src/lib.rs](src/lib.rs#L1709-L1774), [src/lib.rs](src/lib.rs#L1895-L1954) |
| OKLab tone adjustments preserve neutral gray and chromatic hue | Perceptual OKLab `L`-only stretch + inward chroma clamping | [src/lib.rs](src/lib.rs#L1776-L1817) (`oklab_tone_adjustments_preserve_hue_and_neutral_gray`) |
| Decompression-bomb limits, EXIF orientation, alpha compositing, and extreme-aspect `Cover` crop-before-resize | `build_image_limits`, `decode_oriented_image`, `normalize_and_fit_dynamic` (`feature = "decode"`) | [src/lib.rs](src/lib.rs#L1630-L1659), [src/lib.rs](src/lib.rs#L1819-L1893), [src/lib.rs](src/lib.rs#L1956-L2044) |
| Smart saliency framing, radial rotation (`-180°..+180°`), flip H/V, and exact panel dimensions across portrait/wide/rotated/low-res inputs | `SmartCropTransform::validate`, `analyze_saliency_rgb`, `smart_crop_rgb`, `smart_crop_and_dither_rgb`, `dither_smart_crop_bytes` | [src/crop.rs](src/crop.rs) (`smart_crop_portrait_wide_rotated_and_low_res_return_exact_panel_dimensions`, `flip_and_manual_crop_produce_exact_expected_pixels`, `rejects_invalid_rotation_and_crop_bounds`, `decode_and_smart_crop_bytes_applies_exif_and_radial_rotation_before_dither`) |

### Known Gaps & Follow-Ups
- **Feature-gated decode tests**: `decode` is not in `default` features in [Cargo.toml](Cargo.toml#L8-L10), so `cargo test -p od-photo` without `--features decode` does not run the decode/EXIF/OOM tests.
- **Multi-pass calibration**: `DisplayPalette::from_multipass_calibration` models arbitrary `2..=256`-entry multi-pass `0xB0` palettes (such as 3-pass Spectra 6 `colour24` and `BWRY16`), with per-pass wire packing delegated to `od_imaging::ScanlinePacker::new_raw` / `unpack_pass_code`.
- **No Kani proofs**: Host-only floating-point adapter over third-party `epaper-dithering-core`; correctness is verified via unit/golden-matrix tests rather than symbolic proofs.
