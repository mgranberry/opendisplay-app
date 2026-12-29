# `od-imaging` Architecture

**Single source of truth** — [Scheme definitions](src/scheme.rs) own canonical ink codes. Callers that supply a palette must preserve its mapping through packing.

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry) and [crate AGENTS.md](AGENTS.md).

`od-imaging` is an allocation-free, `no_std` (under `not(test)`), `#![forbid(unsafe_code)]` crate providing OpenDisplay framebuffer packing, panel wire-layout transforms, display color/calibration profile resolution, pull-based scanline encoding, streaming zlib upload bridging, and partial-update diff/patch/baseline planning. It depends only on `od-proto`, `embedded-graphics-core = "=0.4.1"`, and `qrcodegen-no-heap = "1.8"`.

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Color scheme metadata & canonical palette-to-plane codes | [src/scheme.rs](src/scheme.rs#L7-L249) (`ColorScheme`, `planes`, `bits_per_pixel`, `row_bytes`, `plane_code`, `pack_row_plane`, `pack_row_plane_by`, `palette_plane_code`, `palette_panel_code`, `spectra6_panel_code`, `GRAY4_DEFAULT_CODE_MAP`) | Stateless (`ColorScheme` value enum) | None | `framebuffer`, `profile`, `scanline`, `od-photo`, `od-device::boot_screen`, firmware/host callers; excludes retired wire scheme `8` and mode-only `10` (`BWRY16`) |
| Panel frame-layout validation & wire packing | [src/layout.rs](src/layout.rs#L9-L376) (`FrameLayout`, `FrameGeometry`, `PlanePackOptions`, `resolve_layout`, `pack_plane`, `pack_plane_by`, `map_layout_cell`, `pack_code_byte`) | Stateless; caller owns input/output slices | Caller slice written only after all preflight checks pass | `framebuffer::pack_layout`, `scanline::ScanlinePacker`, direct plane packers; aligns `part_stride * bits % 8 == 0` to match Python and `Firmware_Unified` rather than `cell_bits` in prose/JS |
| Display mode color & calibration profile resolution | [src/profile.rs](src/profile.rs) (`ColorProfile<'a>`, `CalibrationPalette<'a>`, `CalibrationEntry`, `multipass_code_bits`, `unpack_pass_code`) | Immutable zero-copy borrow over `od_proto::config::FlexEnvelope<'a>` | None (constructed via `ColorProfile::from_flex`) | `Framebuffer::new_for_profile`, `Framebuffer::draw_profile_target`, `Framebuffer::pack_profile_layout`, `ScanlinePacker::new_for_profile`, `ScanlinePacker::new_raw`, `od-host::update` multi-pass unpacking; always emits final panel codes (`uses_raw_panel_codes() == true`) |
| Row-padded plane-major framebuffer & `DrawTarget` | [src/framebuffer.rs](src/framebuffer.rs#L38-L391) (`Framebuffer<'a>`, `FramebufferDrawTarget`) | Mutable borrow `&'a mut [u8]`, geometry, `raw_panel_codes`, `raw_white_code` | `Framebuffer::new`, `new_for_profile`, `set_pixel`, `as_bytes_mut`, `FramebufferDrawTarget::draw_iter` | `embedded-graphics` renderers, `od-photo::RenderResult::pack_with_layout`; delegates layout packing to `layout::pack_plane_by` |
| Pull-based scanline packing | [src/scanline.rs](src/scanline.rs#L9-L466) (`ScanlinePlan`, `ScanlineRequest`, `ScanlineShape`, `ScanlineSource`, `ScanlinePacker<'a>`) | `ScanlinePacker` owns monotonic byte cursor `cursor: usize` (`0..=total_bytes`), `plan`, optional `ColorProfile<'a>` + `profile_pass`; caller owns pixel scratch and output buffers | `ScanlinePacker::write_next`, `ScanlinePacker::reset` | `CompressedFrameStream`, `ScanlineUploadGenerator`, firmware/host pull renderers; invokes `ScanlineSource::render_block` in sequential wire order (plane 0 before plane 1) |
| Streaming zlib compression & upload-source adapter | [src/stream.rs](src/stream.rs#L37-L369) (`CompressedFrameStream`, `ScanlineUploadGenerator`, `NoZlibEncoder`) | `CompressedFrameStream` owns `ScanlinePacker`, caller-borrowed `raw: &'a mut [u8]`, `consumed`/`available`, sticky `finished`/`failed`; `ScanlineUploadGenerator` owns `mode: Option<GeneratorMode>`, `source`, `pixel_scratch`, `allow_raw_fallback` | `CompressedFrameStream::next_payload`, `ScanlineUploadGenerator::pull_bytes`, `reset_to_raw` | Implements `od_proto::image_upload::NonSeekableUploadGenerator` for `od-proto` upload pipelines (`OD-114` / `OD-117`); delegates compression to pluggable `od_proto::compress::ZlibEncoder` |
| Allocation-free embedded pull-source upload adapter (`OD-116` / `OD-117`) | [src/embedded_adapter.rs](src/embedded_adapter.rs) (`EmbeddedUploadAdapter`, `FlashScanlineSource`, `EmbeddedUploadFootprint`, `AdapterPoll`, `AdapterTxFrame`) | `ImageUpload`, `SequentialUploadSource<ScanlineUploadGenerator<...>, SLOTS, MAX_PAYLOAD>`, `[u8; TX_CAP]`, `max_write_credits`, `in_flight_writes` | `EmbeddedUploadAdapter::{poll_next_frame, on_write_completed, on_notification, on_ack_timeout, on_phase_timeout, cancel, on_disconnect}` | `#![no_std]` zero-alloc Thumb-verified embedded upload driver with height-independent RAM; verified in [tests/od116_embedded_adapter.rs](tests/od116_embedded_adapter.rs) |
| Scene baseline revision & in-flight attempt tracking | [src/update.rs](src/update.rs#L276-L407) (`SceneBaseline`) | `etag`, `revision`, `active_attempt`, monotonic non-zero `next_attempt`, `flags` (`BASELINE_HAS_REVISION`, `BASELINE_HAS_PRIOR_PIXELS`) | `begin_update`, `abort_refresh`, `invalidate`, `commit_refresh` | Partial-refresh callers deciding whether prior-scene pixels and ETag/revision remain valid across reconnects, aborts, and stale completions |
| Partial-update scopes, rect alignment, two-plane packing, diffing & stripe replay | [src/update.rs](src/update.rs#L21-L274), [src/update.rs](src/update.rs#L409-L1150) (`DisplayRect`, `checked_aligned`, `align_horizontal`, `enclosing_aligned`, `plane_bytes`, `pack_two_plane_partial`, `RegionScope<'a>`, `PatchOriginSource`, `ComposedPatchSource`, `PatchedScanlineSource`, `diff_scanline_sources`, `ClippedStripeTarget`, `ReplayDrawTargetSource`) | Mostly stateless / caller-owned scratch (`RegionScope`, `PatchedScanlineSource`, `ClippedStripeTarget`); `ReplayDrawTargetSource` owns `replay_count: usize` and wraps a deterministic draw closure | `RegionScope::normalize` (caller rect slice), `pack_two_plane_partial` (caller output slice), `PatchedScanlineSource` / `ComposedPatchSource` / `ReplayDrawTargetSource::render_block`, `ClippedStripeTarget` (`DrawTarget`) | Feeds `ScanlinePacker` / `ScanlineUploadGenerator` and `od-host::update` without full-frame allocation; `diff_scanline_sources` compares two `ScanlineSource`s into caller-owned `hints` |
| Streaming ODL scene model, color/coord resolution, QR rasterization, spatial culling & WYSIWYG preview | [src/odl/mod.rs](src/odl/mod.rs), [src/odl/coords.rs](src/odl/coords.rs), [src/odl/color.rs](src/odl/color.rs), [src/odl/types.rs](src/odl/types.rs), [src/odl/draw_qr.rs](src/odl/draw_qr.rs), [src/odl/render.rs](src/odl/render.rs) (`OdlScene`, `OdlElement`, `OdlQrCode`, `OdlQrEcc`, `OdlColor`, `OdlCoord`, `OdlAnchor`, `OdlScanlineSource`, `OdlPixelColor`, `OdlRenderLimits`, `OdlBuiltinIcon`) | Immutable borrow `&[OdlElement]` + `OdlRenderLimits`; `OdlScanlineSource` tracks `culled_elements` / `drawn_elements` counters; `draw_qr.rs` encodes ISO/IEC 18004 QR v1–v10 via `qrcodegen-no-heap` in stack-local buffers | `OdlScanlineSource::render_block`, `OdlScene::render_to_framebuffer`, `render_to_profile_framebuffer`, `render_to_rgba8888`, `dirty_regions` | Feeds `ScanlinePacker` / `CompressedFrameStream` (with per-stripe bounding-box culling across all `FrameLayout` quirks), `Framebuffer`, and Studio/WASM `RGBA8888` WYSIWYG previews; zero heap allocation, zero I/O |
| Post-dither crisp text, icon & badge compositing (`OD-35`, `OD-36`) | [src/odl/composite.rs](src/odl/composite.rs), [src/odl/color.rs](src/odl/color.rs) (`OdlBackdrop`, `OdlOverlayOptions`, `OdlPostDitherOverlay`, `OdlPostDitherScanlineSource`, `OdlColor::to_crisp_palette_index`) | Immutable borrows `&[u8]` backdrop + `&[OdlElement]` + `OdlRenderLimits` + `OdlOverlayOptions`; `OdlPostDitherScanlineSource` tracks `culled_elements` / `drawn_elements` | `composite_onto_canonical`, `composite_onto_framebuffer`, `composite_onto_profile_framebuffer`, `composite_onto_rgba8888`, `render_backdrop_with_overlay_rgba8888`, `OdlPostDitherScanlineSource::render_block`, `dirty_regions` | Composites crisp solid-ink overlays onto pre-dithered canonical photo buffers, `Framebuffer`s, `RGBA8888` previews (with optional measured palette LUT), and streaming `ScanlinePacker` without halftone speckling or photo re-dithering |
| Sparse single-pass hold-code raster encoding (`OD-118`) | [src/hold.rs](src/hold.rs) (`substitute_hold_pixel`, `pack_hold_code_rect`, `HoldCodeError`, `BLACK_PIXEL_CODE`), [src/scheme.rs](src/scheme.rs) (`PaletteIndex`, `validate_palette_index`, `single_plane_panel_code`) | Stateless; caller owns bounded row scratch (`prior_row`, `current_row`) and output slice; enforces `PanelCode` vs `PaletteIndex` domain separation (with `compile_fail` doctest) and configured `alignment` | `pack_hold_code_rect` writes transient hold-coded wire bytes into caller `out`; never mutates `prior`/`current` composite sources | `od-host::update` (`pack_configured_drive_partial`) for proven single-pass multi-bit hold modes (`Bwry2Bpp`, `Gray16Bpp4`, `Spectra6Nibble`, `SevenColor`) |

## Architecture Diagram

```mermaid
flowchart LR
    Proto["od-proto (FlexEnvelope, ZlibEncoder, NonSeekableUploadGenerator)"]
    EG["embedded-graphics-core (DrawTarget, PixelColor)"]

    Scheme["scheme.rs (ColorScheme, palette maps, pack_row_plane)"]
    Layout["layout.rs (FrameLayout, resolve_layout, pack_plane)"]
    Profile["profile.rs (ColorProfile, CalibrationPalette, unpack_pass_code)"]
    FB["framebuffer.rs (Framebuffer, FramebufferDrawTarget)"]
    Scanline["scanline.rs (ScanlinePacker, ScanlinePlan, ScanlineSource)"]
    Stream["stream.rs (CompressedFrameStream, ScanlineUploadGenerator)"]
    Update["update.rs (DisplayRect, SceneBaseline, RegionScope, Patched/Replay sources, diff)"]
    Odl["odl/ (OdlScene, OdlScanlineSource, RGBA8888 preview, dirty_regions)"]
    Boot["od-device::boot_screen (external caller)"]
    HostUpdate["od-host::update (external caller)"]

    Proto -->|"FlexEnvelope TLVs"| Profile
    Scheme --> Profile
    Layout --> Profile
    Scheme --> FB
    Layout --> FB
    Profile --> FB
    EG --> FB

    Scheme --> Scanline
    Layout --> Scanline
    Profile --> Scanline
    Update -->|"ScanlineSource impls"| Scanline
    Odl -->|"OdlScanlineSource (culled)"| Scanline
    Odl -->|"render_to_framebuffer"| FB
    Odl -->|"enclosing_aligned"| Update
    EG -->|"ClippedStripeTarget"| Update

    Scheme -->|"8-scheme row packing"| Boot
    Update -->|"8-px rect align, diff, 2-plane partial"| HostUpdate
    Profile -->|"multi-pass unpack"| HostUpdate

    Scanline --> Stream
    Proto -->|"ZlibEncoder"| Stream
    Stream -->|"NonSeekableUploadGenerator"| Proto
```

## Stateful Lifecycles

### `SceneBaseline` ([src/update.rs](src/update.rs#L276-L407))

| Current State | Trigger | Guard / Condition | Next State | Effect / Stale-Completion Rule |
| --- | --- | --- | --- | --- |
| Any (`empty` or `confirmed`) | `begin_update()` | Always legal (supersedes any prior active attempt) | In-flight (`active_attempt = id`) | Advances `next_attempt` (wrapping skips `0`); confirmed `etag`/`revision`/`flags` stay untouched |
| In-flight | `commit_refresh(id, new_etag, new_rev, outside_matches, prior_available)` | `id != 0 && id == active_attempt` | Idle (`active_attempt = 0`) | Updates `etag`; advances `revision` iff `outside_matches`; sets `has_prior_pixels` iff `outside_matches && prior_available` |
| Any | `commit_refresh(id, ...)` | `id == 0 \|\| id != active_attempt` | Unchanged | Returns `false`; stale completion after abort, invalidation, or superseding `begin_update` is ignored |
| In-flight | `abort_refresh(id)` | `id != 0 && id == active_attempt` | Idle (`active_attempt = 0`) | Returns `true`; preserves last confirmed `etag`, `revision`, and `flags` |
| Any | `abort_refresh(id)` | `id == 0 \|\| id != active_attempt` | Unchanged | Returns `false`; stale abort ignored |
| Any | `invalidate()` | Always legal | Cleared idle (`etag = 0`, `revision = 0`, `active_attempt = 0`, `flags = 0`) | Preserves `next_attempt` so older in-flight IDs stay unmatchable |

### `ScanlinePacker`, `CompressedFrameStream` & `ScanlineUploadGenerator` ([src/scanline.rs](src/scanline.rs#L179-L466), [src/stream.rs](src/stream.rs#L37-L369))

| Owner | State | Trigger | Next State / Behavior |
| --- | --- | --- | --- |
| `ScanlinePacker` | `cursor < total_bytes` | `write_next(...)` | Pulls contiguous `ScanlineRequest` blocks; on source or invalid-index error returns `ScanlineWriteError { written, error }` with `cursor` advanced only by valid prefix bytes (retryable) |
| `ScanlinePacker` | Any | `reset()` | Rewinds `cursor = 0` for deterministic replay |
| `CompressedFrameStream` | Active (`!finished && !failed`) | `next_payload(...)` | Pulls into `raw` scratch and feeds `ZlibEncoder`; on `EncodeStatus::Finished` sets `finished = true`; on render/encoder/contract violation sets sticky `failed = true` (subsequent calls return `Err(Failed)`) |
| `ScanlineUploadGenerator` | `Compressed` | `reset_to_raw()` | If `allow_raw_fallback`, drops encoder, recovers and resets `ScanlinePacker` to `0`, switches to `Raw`; otherwise returns `Err(Failed)` |

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Zero heap allocation, `no_std`, no `unsafe` | `#![cfg_attr(not(test), no_std)]`, `#![forbid(unsafe_code)]`, caller-owned slices | [src/lib.rs](src/lib.rs#L2-L3) |
| Invalid layout, short output, or out-of-range codes leave output untouched | Preflight validation in `resolve_layout` and `pack_plane_by` before first write; `Framebuffer::new` checks length before zeroing | [src/lib.rs](src/lib.rs#L118-L135) (`gray_formats_and_invalid_storage_are_checked`), [src/lib.rs](src/lib.rs#L291-L367) (`invalid_layout_and_short_output_leave_storage_unchanged`) |
| `Framebuffer` + `pack_layout`, `ScanlinePacker` (across 1-row, odd-row, prime-stripe, and full-plane `ScanlineShape` sweeps), `ReplayDrawTargetSource`, and `PatchedScanlineSource` produce byte-identical wire streams matching pinned `py-opendisplay` across all 8 schemes, single/dual planes, odd dimensions, split padding, and `0x0028` Gray4 v2 profiles | Shared `layout::resolve_layout`, `map_layout_cell`, `pack_code_byte`, and `ColorProfile::pixel_code`, verified in CI by `tools/od-imaging/{check_python_layout_fixtures,generate_python_dual_plane}.py` | [src/lib.rs](src/lib.rs#L180-L289), [tests/scanline_stream.rs](tests/scanline_stream.rs#L100-L315), [tests/python_render_fixtures.rs](tests/python_render_fixtures.rs) (11 single-plane + 6 dual-plane pinned Python fixtures × 6 `ScanlineShape` stripe boundaries + illegal-layout rejection parity) |
| Raw panel-code profiles cannot be bypassed via `Framebuffer::set_pixel` and apply panel/calibration maps exactly once | `raw_panel_codes` flag checked in `set_pixel` (`ProfileDrawTargetRequired`) and `draw_profile_target` (`CodeModeMismatch`) | [src/profile/tests.rs](src/profile/tests.rs) |
| Scanline source/index errors preserve valid output prefix and leave failing byte pending | `cursor` and `written` advance per packed byte after validation | [tests/scanline_stream.rs](tests/scanline_stream.rs#L422-L538) |
| `DisplayRect::align_horizontal` preserves coverage (`aligned.contains_rect(raw)`), panel bounds, 8-px alignment, and overflow-free `plane_bytes` across all 8 `ColorScheme`s | Checked `u32` alignment math + `checked_aligned` + `plane_bytes` | Kani proof `update::kani_proofs::proof_display_rect_align_horizontal_invariants` ([src/update.rs](src/update.rs), 4/4 cover properties satisfied, `< 10 s` at `-j10`) |
| `OdlScanlineSource` produces byte-identical wire streams to `Framebuffer::pack_layout` across all 8 `ColorScheme`s, non-trivial `FrameLayout` quirks (`FRAME_SPLIT_HALVES`, `COLUMN_MAJOR`, `MIRROR_X/Y`, `PIXEL_PACK_NIBBLE`, `ROW_ORDER_FOLD/INTERLEAVE`, `plane_invert`), and `0x0028` `ColorProfile` while spatially culling off-stripe elements | Shared `resolve_element` + `draw_element` + `OdlRenderLimits` | [tests/odl_renderer.rs](tests/odl_renderer.rs), [tests/odl_qrcode.rs](tests/odl_qrcode.rs) |
| `OdlPostDitherOverlay` & `OdlPostDitherScanlineSource` preserve untouched dithered backdrop pixels bit-for-bit, eliminate halftone speckling via `to_crisp_palette_index`, allow zero-redither label updates with isolated `dirty_regions`, and produce byte-identical wire/RGBA streams across all 8 `ColorScheme`s, `FrameLayout` quirks, and `ColorProfile` raw codes (`OD-35`, `OD-36`) | Fail-closed `OdlBackdrop::new` bounds/index validation + shared `resolve_element` / `draw_element` + `OdlOverlayOptions::crisp_ink_only` | [tests/odl_post_dither.rs](tests/odl_post_dither.rs) |
| Only matched write completions return upload credits. Terminal polls bypass credit gating. | `ImageUpload::on_write_completed` owns token matching | [duplicate completions during loss and replay](tests/od116_embedded_adapter.rs) |
| Changing render limits invalidates the full scene and overlay even with identical element bounds | Both `dirty_regions` entry points compare limits | [stroke limit regression](tests/odl_post_dither.rs) |

### Known Gaps & Follow-Ups
- **Remaining Kani harnesses in `od-imaging`**: `SceneBaseline` attempt correlation/stale-completion invariants, `RegionScope::normalize` fixed-point merge bounds, `CompressedFrameStream` sticky failure/encoder-progress validation, and `ScanlineUploadGenerator::reset_to_raw` are not yet backed by Kani proofs.
- **Integration-test coverage for `stream.rs` and `update.rs`**: `src/stream.rs` and `src/update.rs` are exercised through crate integration suites ([tests/image_upload_bridge.rs](tests/image_upload_bridge.rs) and [tests/partial_update_source.rs](tests/partial_update_source.rs)) rather than inline `#[cfg(test)]` modules.
