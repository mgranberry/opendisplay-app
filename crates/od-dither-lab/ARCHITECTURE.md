# `od-dither-lab` Architecture and Ownership Registry

**Single source of truth** — [`all_methods()`](src/lib.rs) is the sole registry of experimental halftoning method IDs, display names, and summaries consumed by `od-bridge` and Flutter Studio. [`color::PaletteModel`](src/color.rs) is the sole owner of mapping `od_photo::DisplayPalette` canonical inks into active linear-light and opponent-color coordinates.

Crate rules: [AGENTS.md](AGENTS.md) and [repository architecture rule](../../AGENTS.md#architecture-and-ownership-registry).

`od-dither-lab` is an isolated, host-only experimental halftoning crate for A/B testing perceptual pre-processing and halftoning algorithms on real OpenDisplay panels (Spectra 6, BWRY, Mono, Gray4, SevenColor) without altering `od-photo`'s production rendering path. All algorithms are pure, deterministic functions from `(width, height, rgba, DisplayPalette, LabTuneParams)` to `LabRenderOutput` (wrapping `od_photo::RenderResult`).

## Architecture Diagram

```mermaid
flowchart TD
    Caller["od-bridge (src/lab.rs & src/prepare.rs)"] -->|"run_experiment / all_methods"| Lib["src/lib.rs (LabMethod, LabTuneParams, Dispatch, Timing)"]
    Lib -->|"tone, gamma, vibrance, sharpen, matte"| Pre["src/preprocess.rs (OKLab Perceptual Pre-Processor)"]
    Lib -->|"PaletteModel & RenderResult assembly"| Color["src/color.rs (sRGB/OKLab/YyCxCz Math & PaletteModel)"]

    Lib -->|"BaselineAtkinsonDbs"| Photo["od-photo (dither_rgba Atkinson + DBS)"]
    Lib -->|"SimplexBlueNoise"| Simplex["src/simplex.rs (Gamut Simplex + 64x64 Blue-Noise Table)"]
    Lib -->|"EdgeAlignedDiffusion"| Edge["src/edge_diffusion.rs (Structure Tensor + Edge-Steered Diffusion)"]
    Lib -->|"FisherRaoManifold"| Fisher["src/fisher_rao.rs (Entropic Mirror-Descent on Simplex)"]
    Lib -->|"FastEdgeDbs"| FastDbs["src/fast_dbs.rs (Separable c_pe + Active-Set Edge DBS)"]
    Lib -->|"SuperditherV1"| Superdither["src/superdither.rs + src/superdither/ (Sobolev + Weber-Fechner + Yule-Nielsen DBS)"]
    Lib -->|"SuperditherFinal"| SuperditherFinal["src/superdither/ (A1-A6: CAM16-UCS 3x3 + Screened-Poisson + Full Sobolev DBS)"]

    Edge -->|"local gamut simplex"| Simplex
    Fisher -->|"initial weights & blue-noise rounding"| Simplex
    FastDbs -->|"initial halftone & coherence map"| Edge
    Simplex -->|"linear opponent coords"| Color
    Edge -->|"linear opponent coords"| Color
    Fisher -->|"linear opponent coords"| Color
    FastDbs -->|"linear opponent coords"| Color
    Superdither -->|"blue-noise rank & sRGB LUT"| Color
    SuperditherFinal -->|"A1/A3/A5 helpers"| Superdither
    Pre -->|"OKLab conversions"| Color
```

## Ownership Registry

| Responsibility / Resource | Authoritative Module & Symbol | Owned State | Writers | Callers / Readers / Effects |
| --- | --- | --- | --- | --- |
| Public experiment API, method catalog SSOT, parameter validation, dispatch, and wall-clock timing | [src/lib.rs](src/lib.rs) (`LabMethod`, `LabMethodInfo`, `all_methods`, `LabTuneParams`, `LabRenderOutput`, `LabError`, `run_experiment`) | Stateless (`const METHODS: &[LabMethodInfo]`) | None | `od-bridge` (`src/lab.rs`, `src/prepare.rs`); returns `od_photo::RenderResult` with deterministic SHA-256 fingerprint |
| Color-space conversions (sRGB, linear RGB, OKLab, linear YyCxCz), active canonical ink extraction, and `RenderResult` assembly | [src/color.rs](src/color.rs) (`PaletteModel`, `srgb_u8_to_linear`, `linear_to_srgb_u8`, `linear_rgb_to_oklab`, `oklab_to_gamut_linear_rgb`, `linear_rgb_to_ycc`, `build_render_result`) | Stateless (`OnceLock<[f32; 256]>` read-only sRGB-to-linear LUT) | One-time lazy init | All algorithm modules and `preprocess.rs`; guarantees emitted indices stay within active canonical palette bounds (excluding unused slot 3 on 3-ink dual-plane schemes) |
| Shared OKLab perceptual pre-processing (auto-contrast, contrast, midtone gamma, skin-safe vibrance, separable unsharp mask, gallery matte border) | [src/preprocess.rs](src/preprocess.rs) (`preprocess_rgba`) | Stateless | None | Invoked by `run_experiment` before every method (including `BaselineAtkinsonDbs`) so A/B comparisons share identical tone preparation |
| Deterministic 64×64 void-and-cluster blue-noise rank matrix | [src/blue_noise.rs](src/blue_noise.rs) (`blue_noise_rank`) | `OnceLock<[f32; 4096]>` read-only deterministic 64×64 rank table | One-time deterministic init | `simplex.rs` and `fisher_rao.rs`; zero runtime RNG |
| Minimum-brightness-variance gamut simplex projection and O(1) thresholding | [src/simplex.rs](src/simplex.rs) (`GamutSimplices`, `dither_simplex_blue_noise`, `simplex_weight_field`) | Stateless | None | `lib.rs`, `edge_diffusion.rs`, and `fisher_rao.rs` |
| 2-D Sobel structure-tensor coherence estimation and edge-aligned serpentine error diffusion | [src/edge_diffusion.rs](src/edge_diffusion.rs) (`compute_structure_field`, `dither_edge_aligned`) | Stateless | None | `lib.rs` and `fast_dbs.rs`; steers error weights along edge tangents weighted by `edge_weight * coherence` |
| Fisher-Rao entropic mirror-descent on the ink probability simplex with separable HVS Gaussian blur | [src/fisher_rao.rs](src/fisher_rao.rs) (`dither_fisher_rao`) | Stateless | None | `lib.rs`; initializes from `simplex::simplex_weight_field` and rounds with `simplex::blue_noise_rank` |
| Fast `f32` separable-correlation Direct Binary Search with active-set dirty tracking and edge-preserving luminance weight | [src/fast_dbs.rs](src/fast_dbs.rs) (`dither_fast_edge_dbs`) | Stateless | None | `lib.rs`; initializes from `edge_diffusion::dither_edge_aligned` and refines for `params.dbs_passes` passes |
| Superdither v1: measured linear XYZ / white-balanced CIE opponent palette (`[Y, X-Y, Z-Y]`), 4-tet R–G MBVT + convex-hull triangular face boundary projection (`k >= 3`) + edge-modulated blue-noise warm-start, analytical CIE `L*a*b*` Jacobian diagonal metric tensor, exact O(1) Sobolev kernel collapse, 5-site Yule-Nielsen (`n = 1.25`) dot-gain model, and 2-phase strip-parallel DBS with Pass 2+ candidate-gated metameric pair tunneling | [src/superdither.rs](src/superdither.rs) + [src/superdither/](src/superdither/) (`dither_superdither_v1`, `SuperditherPalette`, `run_warm_start`, `SuperditherKernels`, `run_strip_parallel_dbs`) | Stateless | None | `lib.rs`; consumes `DisplayPalette`, `blue_noise::blue_noise_rank`, and `color::srgb_u8_to_linear_lut` |
| Complete Superdither (A1–A6): dim-reflective CIE CAM16-UCS (`L_A = 20 cd/m^2`) 3×3 symmetric perceptual metric tensor `G[m]` with chroma-compression compensation, reflective 9×9/11×11 CSFs with full Sobolev (`lambda_g = 0.20, lambda_l = 0.02`), highlight-damped 5-point screened-Poisson outer joint tone/gamut update with perceptual convex-hull projection (`G_panel`), 8-connected swaps, candidate-gated A5 metameric tunneling, and `< 0.05%` early-exit active-set DBS | [src/superdither.rs](src/superdither.rs), [cam16.rs](src/superdither/cam16.rs), [a4_kernels.rs](src/superdither/a4_kernels.rs), [a4_stencil.rs](src/superdither/a4_stencil.rs), [a4_sweep.rs](src/superdither/a4_sweep.rs), [poisson.rs](src/superdither/poisson.rs) (`dither_superdither_final`, `Cam16ViewingConditions`, `A4Kernels`, `PanelGamutHull`, `run_screened_poisson_update`, `run_a4_dbs_pass`) | Stateless | None | `lib.rs`; reuses `SuperditherPalette`, `run_warm_start`, `compute_stencil5`, and `evaluate_forward_model_5site` |

## Stateful Lifecycles

All algorithms in `od-dither-lab` are pure and stateless aside from two process-global immutable `OnceLock` lookup tables (`SRGB_LUT: [f32; 256]` in `src/color.rs` and `BLUE_NOISE_64: [f32; 4096]` in `src/simplex.rs`). Neither table mutates after initialization, and both are completely deterministic across runs and platforms.

## Invariants and Evidence

| Invariant | Enforcement | Evidence | Gaps / Notes |
| --- | --- | --- | --- |
| Every method is deterministic and produces canonical indices strictly within `palette.provenance().scheme` active ink bounds | `PaletteModel::active_indices` + bounds check in `color::build_render_result` | Unit tests in [src/tests.rs](src/tests.rs) and [src/superdither/final_tests.rs](src/superdither/final_tests.rs) covering all 7 methods across `spectra_7_3_6color_v2`, `ideal_bwry`, and `ideal_mono` | None |
| CAM16-UCS forward mapping is strictly monotonic along neutral axis with near-zero chroma, and per-pixel 3×3 metric tensor `G[m]` is symmetric positive-semidefinite | Gram construction `A^T A` in [src/superdither/cam16.rs](src/superdither/cam16.rs) | `cam16_ucs_monotonicity_neutral_axis_and_psd_metric_tensor` in [src/superdither/final_tests.rs](src/superdither/final_tests.rs) | None |
| O(1) 3×3 tensor + full Sobolev (`lambda_g + lambda_l`) toggle `ΔE` matches direct full evaluation to `< 1e-4` | Exact rank-3 separable Sobolev collapse + 6-pair cross-correlation in [src/superdither/a4_kernels.rs](src/superdither/a4_kernels.rs) & [src/superdither/a4_stencil.rs](src/superdither/a4_stencil.rs) | `a4_o1_tensor_and_full_sobolev_delta_matches_direct_energy` in [src/superdither/final_tests.rs](src/superdither/final_tests.rs) | None |
| Screened-Poisson outer update keeps `X_t'` inside measured linear-XYZ convex hull `G_panel` and reduces or preserves filtered residual | Analytical Voronoi closest-point-on-triangle hull projection in [src/superdither/poisson.rs](src/superdither/poisson.rs) | `screened_poisson_keeps_targets_in_hull_and_reduces_filtered_residual` in [src/superdither/final_tests.rs](src/superdither/final_tests.rs) | None |
| O(1) Sobolev gradient kernel toggle `ΔE` matches direct full evaluation of `‖p_1 * e_1‖^2 + λ_g ‖∇(p_1 * e_1)‖^2` to `< 1e-4` | Exact rank-2 separable Sobolev kernel collapse in [src/superdither/kernels.rs](src/superdither/kernels.rs) | `superdither_sobolev_o1_delta_matches_direct_energy` in [src/tests.rs](src/tests.rs) | None |
| 5-site 4-connected Yule-Nielsen (`n = 1.25`) dot-gain forward model reproduces exact solid and 2×2 checkerboard reflectances | Symmetric excess LUT `d_yn` with `α_h = α_v = 0.25` in [src/superdither/palette.rs](src/superdither/palette.rs) | `superdither_5site_dot_gain_reproduces_solid_and_checkerboard` in [src/superdither/tests.rs](src/superdither/tests.rs) | None |
| Warm skin tones (`RGB(224, 172, 140)`) on `spectra_7_3_6color_v2` use `< 2%` Blue/Green pixels and preserve warm Red/Yellow/White balance in both `SuperditherV1` and `SuperditherFinal` | White-balanced CIE opponent basis (`M_OPP`), analytical CIE `L*a*b*` / CAM16-UCS Jacobian metric tensors, convex-hull triangular face projection (`k >= 3`), and candidate-gated metameric tunneling | `skin_tone_patch_preserves_warm_balance_without_blue_green_artifacts` in [src/superdither/tests.rs](src/superdither/tests.rs) | None |
| OKLab midtone gamma pins `0.0` and `1.0` and lifts midtones monotonically for `gamma > 1.0` | Formula `L.clamp(0.0, 1.0).powf(1.0 / gamma)` in [src/preprocess.rs](src/preprocess.rs) | `gamma_pins_endpoints_and_lifts_midtones_monotonically` in [src/tests.rs](src/tests.rs) | None |
| Skin-safe vibrance boosts muted cool hues more than already-saturated reds/oranges | Hue- and chroma-attenuated boost in [src/preprocess.rs](src/preprocess.rs) | `vibrance_protects_saturated_red_more_than_muted_blue` in [src/tests.rs](src/tests.rs) | None |
| Gallery matte border produces pure paper-white pixels on all four border edges | Matte compositing after inner tone processing in [src/preprocess.rs](src/preprocess.rs) | `matte_border_produces_pure_white_frame` in [src/tests.rs](src/tests.rs) | None |
| `all_methods()` covers every `LabMethod` variant with unique stable IDs | Exhaustive `LabMethod::from_id` / `LabMethod::id` round-trip | `all_methods_round_trip_ids` in [src/tests.rs](src/tests.rs) | None |
