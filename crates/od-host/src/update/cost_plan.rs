//! Compressed packet-cost partial update planner (`OD-94`).
//!
//! Evaluates legal partial-update strategies against the real deterministic
//! packer (`od-imaging`) and 9-bit / 512-byte window streaming zlib encoder
//! (`ZlibRsEncoder`) using a zero-allocation counting sink, then selects the
//! lowest outbound application packet count under the caller's policy.
//!
//! # Guarantees
//! - **Single refresh by default**: [`MultiRefreshPolicy::SingleRefreshOnly`]
//!   never silently emits multiple physical refreshes.
//! - **Opt-in multi-refresh**: [`MultiRefreshPolicy::OptInMultiRefresh`] only
//!   selects a split multi-rectangle sequence when its total outbound packets
//!   plus `(steps - 1) * refresh_penalty_packets` is strictly lower than the
//!   best single-refresh candidate.
//! - **Mode-gated hold codes (`OD-118`)**: hold-code candidates are only
//!   generated when the configured [`DriveModeSummary`] declares a supported
//!   [`HoldCodeSpec`](od_proto::drive_modes::HoldCodeSpec).
//! - **Gap preservation**: when explicit `requested_rects` are supplied, all
//!   intervening gap pixels retain the confirmed `before` baseline.
//! - **No-op**: identical `before` and `after` frames produce zero steps and
//!   zero outbound frames.

use od_imaging::DisplayRect;
use od_proto::compress::{EncodeStatus, ZlibEncoder};
use od_proto::drive_modes::PartialRect;
use od_proto::upload_policy::CompressionPolicy;

use crate::coordinator::types::DriveModeSummary;
use crate::update::{
    map_drive_mode_error, map_plan_error, pack_configured_drive_partial,
    pack_two_plane_partial_aligned, patch_frame_rect, validate_frame_scheme_for_mode,
    validate_matching_frame, IndexedFrame, UpdateError,
};
use crate::zlib::ZlibRsEncoder;

/// Default maximum number of candidate strategies evaluated per planning call.
pub const DEFAULT_MAX_CANDIDATES: usize = 16;

/// Default maximum number of disjoint clusters considered for opt-in multi-refresh.
pub const DEFAULT_MAX_SPLIT_STEPS: usize = 4;

/// BLE ATT notification/write header overhead subtracted from ATT MTU.
const BLE_ATT_HEADER_BYTES: usize = 3;
/// Pipe START header bytes (opcode + flags + geometry/metadata).
const PIPE_START_HEADER_BYTES: usize = 16;
/// Pipe DATA header bytes (opcode + sequence/chunk header).
const PIPE_DATA_HEADER_BYTES: usize = 4;
/// Direct partial START header bytes (opcode + geometry + flags).
const DIRECT_PARTIAL_START_HEADER_BYTES: usize = 12;
/// Direct DATA header bytes (opcode + chunk header).
const DIRECT_DATA_HEADER_BYTES: usize = 2;

/// Transport framing and overhead model used to compute exact outbound
/// application command frame counts on a loss-free trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketCostModel {
    /// Maximum outbound application frame size in bytes before security overhead.
    pub effective_mtu: usize,
    /// Per-frame security record overhead (e.g. `16` for SEC2 CCM, `0` for plaintext).
    pub security_overhead_bytes: usize,
    /// Header bytes consumed by the START command in the first frame.
    pub start_header_bytes: usize,
    /// Header bytes consumed by each subsequent DATA command frame.
    pub data_header_bytes: usize,
    /// Whether an explicit END command frame is transmitted after DATA.
    pub explicit_end_frame: bool,
    /// Fixed per-transaction control/probe frames (e.g. tail ACK probe).
    pub control_overhead_frames: u32,
}

impl PacketCostModel {
    /// Preset for BLE Pipe transfers (`att_mtu - 3` usable ATT payload).
    pub const fn ble_pipe(att_mtu: usize, security_overhead_bytes: usize) -> Self {
        Self {
            effective_mtu: att_mtu.saturating_sub(BLE_ATT_HEADER_BYTES),
            security_overhead_bytes,
            start_header_bytes: PIPE_START_HEADER_BYTES,
            data_header_bytes: PIPE_DATA_HEADER_BYTES,
            explicit_end_frame: true,
            control_overhead_frames: 0,
        }
    }

    /// Preset for LAN TCP framed transfers (up to 4094 B application frame).
    pub const fn lan_tcp(max_frame_bytes: usize, security_overhead_bytes: usize) -> Self {
        Self {
            effective_mtu: max_frame_bytes,
            security_overhead_bytes,
            start_header_bytes: PIPE_START_HEADER_BYTES,
            data_header_bytes: PIPE_DATA_HEADER_BYTES,
            explicit_end_frame: true,
            control_overhead_frames: 0,
        }
    }

    /// Preset for Direct partial (`0x0076`) transfers.
    pub const fn direct_partial(effective_mtu: usize, security_overhead_bytes: usize) -> Self {
        Self {
            effective_mtu,
            security_overhead_bytes,
            start_header_bytes: DIRECT_PARTIAL_START_HEADER_BYTES,
            data_header_bytes: DIRECT_DATA_HEADER_BYTES,
            explicit_end_frame: true,
            control_overhead_frames: 0,
        }
    }

    /// Validates framing capacities and returns `(start_inline_cap, data_payload_cap)`.
    pub fn capacities(&self) -> Result<(usize, usize), UpdateError> {
        let usable = self
            .effective_mtu
            .saturating_sub(self.security_overhead_bytes);
        if usable <= self.data_header_bytes {
            return Err(UpdateError::InvalidSource(format!(
                "usable frame size {usable} must exceed data header ({})",
                self.data_header_bytes
            )));
        }
        if usable < self.start_header_bytes {
            return Err(UpdateError::InvalidSource(format!(
                "usable frame size {usable} is smaller than start header ({})",
                self.start_header_bytes
            )));
        }
        let start_inline = usable - self.start_header_bytes;
        let data_payload = usable - self.data_header_bytes;
        Ok((start_inline, data_payload))
    }

    /// Computes the exact outbound application frame breakdown for a payload.
    pub fn estimate_transfer_cost(
        &self,
        raw_bytes: usize,
        encoded_bytes: usize,
        used_compression: bool,
    ) -> Result<TransferPacketCost, UpdateError> {
        let (start_inline_cap, data_payload_cap) = self.capacities()?;
        let start_inline_bytes = encoded_bytes.min(start_inline_cap);
        let remaining = encoded_bytes - start_inline_bytes;
        let data_frames_usize = if remaining == 0 {
            0
        } else {
            remaining.div_ceil(data_payload_cap)
        };
        let data_frames = u32::try_from(data_frames_usize)
            .map_err(|_| UpdateError::InvalidSource("packet count overflow".into()))?;
        let end_frames = u32::from(self.explicit_end_frame);
        let outbound_frames = 1u32
            .checked_add(data_frames)
            .and_then(|v| v.checked_add(end_frames))
            .and_then(|v| v.checked_add(self.control_overhead_frames))
            .ok_or_else(|| UpdateError::InvalidSource("outbound frame count overflow".into()))?;
        Ok(TransferPacketCost {
            raw_bytes,
            encoded_bytes,
            used_compression,
            outbound_frames,
            start_inline_bytes,
            data_frames,
            end_frames,
            control_frames: self.control_overhead_frames,
        })
    }
}

/// Exact outbound packet-cost breakdown for one upload transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferPacketCost {
    /// Uncompressed wire payload size in bytes.
    pub raw_bytes: usize,
    /// Actual wire payload size in bytes after applying [`CompressionPolicy`].
    pub encoded_bytes: usize,
    /// Whether zlib compression was selected over raw payload.
    pub used_compression: bool,
    /// Total outbound application command frames (`START + DATA + END + control`).
    pub outbound_frames: u32,
    /// Payload bytes carried inline in the `START` frame.
    pub start_inline_bytes: usize,
    /// Number of `DATA` command frames following `START`.
    pub data_frames: u32,
    /// Number of `END` command frames (`0` or `1`).
    pub end_frames: u32,
    /// Number of fixed control/probe frames.
    pub control_frames: u32,
}

/// Policy controlling whether the planner may emit multiple sequential partial
/// refresh transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MultiRefreshPolicy {
    /// Default: always emit at most one physical refresh transaction.
    #[default]
    SingleRefreshOnly,
    /// Opt-in: allow up to `max_steps` sequential disjoint partial refreshes
    /// only when `sum(outbound_frames) + (steps - 1) * refresh_penalty_packets`
    /// is strictly smaller than the best single-refresh candidate.
    OptInMultiRefresh {
        max_steps: usize,
        refresh_penalty_packets: u32,
    },
}

/// Policy controlling whether a full-frame update may be considered alongside
/// partial candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FullFrameFallbackPolicy {
    /// Never promote to a full-frame update; stay Partial.
    #[default]
    StrictPartial,
    /// Compare a full-frame update and prefer Full on equal packet count.
    AllowFullFrame,
}

/// Configuration for [`plan_partial_update_cost`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CostPlanPolicy {
    /// Horizontal alignment in pixels (overridden by `drive_mode.rectangle_alignment`
    /// when a configured drive mode is supplied).
    pub alignment: u16,
    /// Compression policy used for dry-run costing.
    pub compression: CompressionPolicy,
    /// Single-refresh vs. opt-in multi-refresh policy.
    pub multi_refresh: MultiRefreshPolicy,
    /// Strict partial vs. full-frame comparison policy.
    pub full_frame_policy: FullFrameFallbackPolicy,
    /// Maximum number of candidate strategies evaluated.
    pub max_candidates: usize,
    /// Optional configured drive mode governing alignment, plane count, and
    /// `OD-118` hold-code eligibility.
    pub drive_mode: Option<DriveModeSummary>,
}

impl Default for CostPlanPolicy {
    fn default() -> Self {
        Self {
            alignment: 8,
            compression: CompressionPolicy::Auto,
            multi_refresh: MultiRefreshPolicy::SingleRefreshOnly,
            full_frame_policy: FullFrameFallbackPolicy::StrictPartial,
            max_candidates: DEFAULT_MAX_CANDIDATES,
            drive_mode: None,
        }
    }
}

/// High-level strategy family selected by the planner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrategyKind {
    /// No differing pixels; zero writes required.
    NoOp,
    /// One aligned bounding rectangle covering all changed pixels.
    SingleMergedRect,
    /// Full-frame single-pass hold-code raster (`OD-118`).
    FullFrameHoldCode,
    /// Full-frame update (only when [`FullFrameFallbackPolicy::AllowFullFrame`]).
    FullFrame,
    /// Opt-in sequence of disjoint aligned partial rectangles.
    SplitMultiRefresh,
}

/// Wire representation of one planned step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepRepresentation {
    /// Two-plane differential partial (`old + new`) or mode-configured partial rect.
    PartialRect,
    /// Single-pass hold-code raster (`OD-118`).
    HoldCodeRaster,
    /// Full-frame raster.
    FullFrame,
}

/// One legal upload transaction within a [`CostPlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlannedStep {
    pub rect: PartialRect,
    pub representation: StepRepresentation,
    pub cost: TransferPacketCost,
}

/// Audit summary for one evaluated candidate strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateSummary {
    pub strategy: StrategyKind,
    pub step_count: usize,
    pub total_raw_bytes: usize,
    pub total_encoded_bytes: usize,
    pub total_outbound_frames: u32,
    pub refresh_count: u32,
    pub effective_cost_packets: u32,
}

/// Selected partial-update plan and audit trail of evaluated candidates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CostPlan {
    pub selected_strategy: StrategyKind,
    pub steps: Vec<PlannedStep>,
    pub total_raw_bytes: usize,
    pub total_encoded_bytes: usize,
    pub total_outbound_frames: u32,
    pub refresh_count: u32,
    pub effective_cost_packets: u32,
    pub evaluated_candidates: Vec<CandidateSummary>,
}

impl CostPlan {
    fn no_op() -> Self {
        Self {
            selected_strategy: StrategyKind::NoOp,
            steps: Vec::new(),
            total_raw_bytes: 0,
            total_encoded_bytes: 0,
            total_outbound_frames: 0,
            refresh_count: 0,
            effective_cost_packets: 0,
            evaluated_candidates: vec![CandidateSummary {
                strategy: StrategyKind::NoOp,
                step_count: 0,
                total_raw_bytes: 0,
                total_encoded_bytes: 0,
                total_outbound_frames: 0,
                refresh_count: 0,
                effective_cost_packets: 0,
            }],
        }
    }
}

/// Dry-runs the real 9-bit / 512-byte window [`ZlibRsEncoder`] into a fixed
/// stack counting sink and returns `(encoded_bytes, used_compression)`.
pub fn dry_run_compress_len(
    raw: &[u8],
    policy: CompressionPolicy,
) -> Result<(usize, bool), UpdateError> {
    if policy == CompressionPolicy::ForceUncompressed {
        return Ok((raw.len(), false));
    }
    let mut encoder = ZlibRsEncoder::new();
    let mut scratch = [0u8; 512];
    let mut consumed = 0usize;
    let mut compressed_len = 0usize;
    loop {
        let progress = encoder
            .encode(&raw[consumed..], &mut scratch, true)
            .map_err(|e| UpdateError::InvalidSource(format!("zlib dry-run encode error: {e:?}")))?;
        consumed += progress.consumed;
        compressed_len = compressed_len
            .checked_add(progress.written)
            .ok_or_else(|| UpdateError::InvalidSource("compressed byte count overflow".into()))?;
        if progress.status == EncodeStatus::Finished {
            break;
        }
        if progress.consumed == 0 && progress.written == 0 {
            return Err(UpdateError::InvalidSource(
                "zlib dry-run encoder stalled without progress".into(),
            ));
        }
    }
    match policy {
        CompressionPolicy::PreferCompressed => Ok((compressed_len, true)),
        CompressionPolicy::Auto => {
            if compressed_len < raw.len() {
                Ok((compressed_len, true))
            } else {
                Ok((raw.len(), false))
            }
        }
        CompressionPolicy::ForceUncompressed => unreachable!(),
    }
}

/// Plans the lowest-packet-cost legal update from `before` to `after` under
/// `model` and `policy`.
///
/// If `requested_rects` is `Some`, only pixels inside `requested_rects` are
/// patched onto `before` (preserving all intervening gap pixels). If `None`,
/// all differing pixels between `before` and `after` are considered.
pub fn plan_partial_update_cost(
    before: &IndexedFrame,
    after: &IndexedFrame,
    requested_rects: Option<&[PartialRect]>,
    model: &PacketCostModel,
    policy: &CostPlanPolicy,
) -> Result<CostPlan, UpdateError> {
    validate_matching_frame(before, after)?;
    model.capacities()?;
    if let Some(mode) = &policy.drive_mode {
        validate_frame_scheme_for_mode(after, mode, false)?;
    }
    let alignment = effective_alignment(policy)?;

    // Build gap-preserving target composite when explicit regions are supplied.
    let composite_owned = if let Some(rects) = requested_rects {
        if rects.is_empty() {
            return Ok(CostPlan::no_op());
        }
        let mut composite = before.clone();
        for &r in rects {
            DisplayRect::checked_aligned(r.x, r.y, r.w, r.h, 1, before.width, before.height)
                .map_err(map_plan_error)?;
            patch_frame_rect(&mut composite, after, r)?;
        }
        Some(composite)
    } else {
        None
    };
    let target = composite_owned.as_ref().unwrap_or(after);

    // Collect changed pixel bounds; if no pixels differ, return NoOp (0 packets).
    let Some(raw_bounds) = diff_pixel_bounds(before, target) else {
        return Ok(CostPlan::no_op());
    };
    let merged_aligned = raw_bounds
        .align_horizontal(alignment, before.width)
        .map_err(map_plan_error)?;
    let merged_rect = PartialRect::from(merged_aligned);

    let max_candidates = policy.max_candidates.max(1);
    let mut evaluated = Vec::new();
    let mut best: Option<EvaluatedCandidate> = None;

    // 1. Single merged aligned bounding rectangle (skipped if drive_mode requires full-frame).
    let single_rect_allowed = policy
        .drive_mode
        .as_ref()
        .is_none_or(|m| !m.rectangle_requires_full_frame);
    if single_rect_allowed {
        let single_step = cost_partial_step(
            before,
            target,
            merged_rect,
            alignment,
            policy.drive_mode.as_ref(),
            model,
            policy.compression,
        )?;
        record_candidate(
            EvaluatedCandidate::single(StrategyKind::SingleMergedRect, single_step),
            &mut evaluated,
            &mut best,
        );
    }

    // 2. Full-frame hold-code raster (only when drive_mode declares HoldCodeSpec).
    if evaluated.len() < max_candidates {
        if let Some(mode) = &policy.drive_mode {
            if mode.hold_spec().is_some() {
                let full_rect = PartialRect {
                    x: 0,
                    y: 0,
                    w: before.width,
                    h: before.height,
                };
                if let Ok(validated) = mode.validate_partial(
                    target.scheme as u8,
                    target.width,
                    target.height,
                    full_rect,
                ) {
                    if let Ok(raw) = pack_configured_drive_partial(before, target, validated) {
                        let (encoded_bytes, used_compression) =
                            dry_run_compress_len(&raw, policy.compression)?;
                        let cost = model.estimate_transfer_cost(
                            raw.len(),
                            encoded_bytes,
                            used_compression,
                        )?;
                        let step = PlannedStep {
                            rect: full_rect,
                            representation: StepRepresentation::HoldCodeRaster,
                            cost,
                        };
                        record_candidate(
                            EvaluatedCandidate::single(StrategyKind::FullFrameHoldCode, step),
                            &mut evaluated,
                            &mut best,
                        );
                    }
                }
            }
        }
    }

    // 3. Full-frame candidate (only when AllowFullFrame).
    if evaluated.len() < max_candidates
        && policy.full_frame_policy == FullFrameFallbackPolicy::AllowFullFrame
    {
        let raw = target.pack_full()?;
        let (encoded_bytes, used_compression) = dry_run_compress_len(&raw, policy.compression)?;
        let cost = model.estimate_transfer_cost(raw.len(), encoded_bytes, used_compression)?;
        let step = PlannedStep {
            rect: PartialRect {
                x: 0,
                y: 0,
                w: target.width,
                h: target.height,
            },
            representation: StepRepresentation::FullFrame,
            cost,
        };
        record_candidate(
            EvaluatedCandidate::single(StrategyKind::FullFrame, step),
            &mut evaluated,
            &mut best,
        );
    }

    // 4. Opt-in multi-refresh split disjoint sub-rectangles.
    if let MultiRefreshPolicy::OptInMultiRefresh {
        max_steps,
        refresh_penalty_packets,
    } = policy.multi_refresh
    {
        if max_steps >= 2 && evaluated.len() < max_candidates {
            let clusters =
                derive_disjoint_clusters(before, target, requested_rects, alignment, max_steps)?;
            if clusters.len() >= 2 {
                let candidate = cost_split_sequence(
                    before,
                    target,
                    &clusters,
                    alignment,
                    policy.drive_mode.as_ref(),
                    model,
                    policy.compression,
                    refresh_penalty_packets,
                )?;
                record_candidate(candidate, &mut evaluated, &mut best);
            }
        }
    }

    let winner = best.ok_or_else(|| {
        UpdateError::Unsupported("no legal partial-update candidate available".into())
    })?;
    Ok(CostPlan {
        selected_strategy: winner.strategy,
        steps: winner.steps,
        total_raw_bytes: winner.total_raw_bytes,
        total_encoded_bytes: winner.total_encoded_bytes,
        total_outbound_frames: winner.total_outbound_frames,
        refresh_count: winner.refresh_count,
        effective_cost_packets: winner.effective_cost_packets,
        evaluated_candidates: evaluated,
    })
}

struct EvaluatedCandidate {
    strategy: StrategyKind,
    steps: Vec<PlannedStep>,
    total_raw_bytes: usize,
    total_encoded_bytes: usize,
    total_outbound_frames: u32,
    refresh_count: u32,
    effective_cost_packets: u32,
}

impl EvaluatedCandidate {
    fn single(strategy: StrategyKind, step: PlannedStep) -> Self {
        Self {
            strategy,
            total_raw_bytes: step.cost.raw_bytes,
            total_encoded_bytes: step.cost.encoded_bytes,
            total_outbound_frames: step.cost.outbound_frames,
            refresh_count: 1,
            effective_cost_packets: step.cost.outbound_frames,
            steps: vec![step],
        }
    }

    fn summary(&self) -> CandidateSummary {
        CandidateSummary {
            strategy: self.strategy,
            step_count: self.steps.len(),
            total_raw_bytes: self.total_raw_bytes,
            total_encoded_bytes: self.total_encoded_bytes,
            total_outbound_frames: self.total_outbound_frames,
            refresh_count: self.refresh_count,
            effective_cost_packets: self.effective_cost_packets,
        }
    }
}

fn record_candidate(
    candidate: EvaluatedCandidate,
    evaluated: &mut Vec<CandidateSummary>,
    best: &mut Option<EvaluatedCandidate>,
) {
    evaluated.push(candidate.summary());
    let replace = match best {
        None => true,
        Some(current) => is_better_candidate(&candidate, current),
    };
    if replace {
        *best = Some(candidate);
    }
}

/// Deterministic tie-breaking:
/// 1. Strictly lower `effective_cost_packets` wins.
/// 2. On equal `effective_cost_packets`, prefer `FullFrame` over partial (per `OD-94`),
///    otherwise prefer fewer refreshes, then fewer encoded bytes.
fn is_better_candidate(cand: &EvaluatedCandidate, current: &EvaluatedCandidate) -> bool {
    if cand.effective_cost_packets != current.effective_cost_packets {
        return cand.effective_cost_packets < current.effective_cost_packets;
    }
    if cand.strategy == StrategyKind::FullFrame && current.strategy != StrategyKind::FullFrame {
        return true;
    }
    if current.strategy == StrategyKind::FullFrame && cand.strategy != StrategyKind::FullFrame {
        return false;
    }
    if cand.refresh_count != current.refresh_count {
        return cand.refresh_count < current.refresh_count;
    }
    cand.total_encoded_bytes < current.total_encoded_bytes
}

fn effective_alignment(policy: &CostPlanPolicy) -> Result<u16, UpdateError> {
    let raw = policy
        .drive_mode
        .as_ref()
        .map(|m| u16::from(m.rectangle_alignment.max(1)))
        .unwrap_or(policy.alignment);
    if raw == 0 {
        return Err(UpdateError::InvalidRect(
            "partial rectangle alignment must be nonzero".into(),
        ));
    }
    Ok(raw)
}

fn cost_partial_step(
    before: &IndexedFrame,
    target: &IndexedFrame,
    rect: PartialRect,
    alignment: u16,
    drive_mode: Option<&DriveModeSummary>,
    model: &PacketCostModel,
    compression: CompressionPolicy,
) -> Result<PlannedStep, UpdateError> {
    let (raw, representation) = if let Some(mode) = drive_mode {
        let validated = mode
            .validate_partial(target.scheme as u8, target.width, target.height, rect)
            .map_err(map_drive_mode_error)?;
        let repr = if validated.hold_spec().is_some() {
            StepRepresentation::HoldCodeRaster
        } else {
            StepRepresentation::PartialRect
        };
        let bytes = pack_configured_drive_partial(before, target, validated)?;
        (bytes, repr)
    } else {
        let bytes = pack_two_plane_partial_aligned(before, target, rect, alignment)?;
        (bytes, StepRepresentation::PartialRect)
    };
    let (encoded_bytes, used_compression) = dry_run_compress_len(&raw, compression)?;
    let cost = model.estimate_transfer_cost(raw.len(), encoded_bytes, used_compression)?;
    Ok(PlannedStep {
        rect,
        representation,
        cost,
    })
}

#[allow(clippy::too_many_arguments)]
fn cost_split_sequence(
    before: &IndexedFrame,
    target: &IndexedFrame,
    rects: &[PartialRect],
    alignment: u16,
    drive_mode: Option<&DriveModeSummary>,
    model: &PacketCostModel,
    compression: CompressionPolicy,
    refresh_penalty_packets: u32,
) -> Result<EvaluatedCandidate, UpdateError> {
    let mut progressive_base = before.clone();
    let mut steps = Vec::with_capacity(rects.len());
    let mut total_raw_bytes = 0usize;
    let mut total_encoded_bytes = 0usize;
    let mut total_outbound_frames = 0u32;

    for &rect in rects {
        let mut next_target = progressive_base.clone();
        patch_frame_rect(&mut next_target, target, rect)?;
        let step = cost_partial_step(
            &progressive_base,
            &next_target,
            rect,
            alignment,
            drive_mode,
            model,
            compression,
        )?;
        total_raw_bytes = total_raw_bytes
            .checked_add(step.cost.raw_bytes)
            .ok_or_else(|| UpdateError::InvalidSource("raw byte count overflow".into()))?;
        total_encoded_bytes = total_encoded_bytes
            .checked_add(step.cost.encoded_bytes)
            .ok_or_else(|| UpdateError::InvalidSource("encoded byte count overflow".into()))?;
        total_outbound_frames = total_outbound_frames
            .checked_add(step.cost.outbound_frames)
            .ok_or_else(|| UpdateError::InvalidSource("outbound frame count overflow".into()))?;
        steps.push(step);
        progressive_base = next_target;
    }

    let refresh_count = u32::try_from(steps.len())
        .map_err(|_| UpdateError::InvalidSource("refresh count overflow".into()))?;
    let extra_refreshes = refresh_count.saturating_sub(1);
    let penalty = extra_refreshes
        .checked_mul(refresh_penalty_packets)
        .ok_or_else(|| UpdateError::InvalidSource("refresh penalty overflow".into()))?;
    let effective_cost_packets = total_outbound_frames
        .checked_add(penalty)
        .ok_or_else(|| UpdateError::InvalidSource("effective cost overflow".into()))?;

    Ok(EvaluatedCandidate {
        strategy: StrategyKind::SplitMultiRefresh,
        steps,
        total_raw_bytes,
        total_encoded_bytes,
        total_outbound_frames,
        refresh_count,
        effective_cost_packets,
    })
}

/// Computes the exact pixel bounding box of all differing pixels between `a` and `b`.
fn diff_pixel_bounds(a: &IndexedFrame, b: &IndexedFrame) -> Option<DisplayRect> {
    let w = usize::from(a.width);
    let h = usize::from(a.height);
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;

    for y in 0..h {
        let row_start = y * w;
        let row_a = &a.pixels[row_start..row_start + w];
        let row_b = &b.pixels[row_start..row_start + w];
        if row_a == row_b {
            continue;
        }
        for x in 0..w {
            if row_a[x] != row_b[x] {
                if !found {
                    min_x = x;
                    max_x = x;
                    min_y = y;
                    max_y = y;
                    found = true;
                } else {
                    if x < min_x {
                        min_x = x;
                    }
                    if x > max_x {
                        max_x = x;
                    }
                    if y > max_y {
                        max_y = y;
                    }
                }
            }
        }
    }
    if !found {
        return None;
    }
    Some(DisplayRect {
        x: min_x as u16,
        y: min_y as u16,
        w: (max_x - min_x + 1) as u16,
        h: (max_y - min_y + 1) as u16,
    })
}

/// Derives up to `max_steps` disjoint aligned rectangles covering all changes.
fn derive_disjoint_clusters(
    before: &IndexedFrame,
    target: &IndexedFrame,
    requested_rects: Option<&[PartialRect]>,
    alignment: u16,
    max_steps: usize,
) -> Result<Vec<PartialRect>, UpdateError> {
    let mut rects: Vec<DisplayRect> = if let Some(req) = requested_rects {
        let mut out = Vec::with_capacity(req.len());
        for &r in req {
            let aligned = DisplayRect::from(r)
                .align_horizontal(alignment, before.width)
                .map_err(map_plan_error)?;
            out.push(aligned);
        }
        out
    } else {
        derive_row_band_clusters(before, target, alignment)?
    };

    // Merge overlapping rectangles to guarantee disjointness.
    merge_overlapping_rects(&mut rects);

    // If more clusters than `max_steps`, greedily merge the closest pair by
    // bounding-box area increase until `rects.len() <= max_steps`.
    while rects.len() > max_steps {
        let mut best_pair = (0usize, 1usize);
        let mut best_waste = u64::MAX;
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let u = union_rect(rects[i], rects[j]);
                let waste = rect_area(u)
                    .saturating_sub(rect_area(rects[i]))
                    .saturating_sub(rect_area(rects[j]));
                if waste < best_waste {
                    best_waste = waste;
                    best_pair = (i, j);
                }
            }
        }
        let merged = union_rect(rects[best_pair.0], rects[best_pair.1]);
        rects[best_pair.0] = merged;
        rects.remove(best_pair.1);
        merge_overlapping_rects(&mut rects);
    }

    // Deterministic top-to-bottom, left-to-right ordering.
    rects.sort_by_key(|r| (r.y, r.x, r.w, r.h));
    Ok(rects.into_iter().map(PartialRect::from).collect())
}

/// Splits differing pixels into contiguous vertical bands of changed rows,
/// aligning each band horizontally to `alignment`.
fn derive_row_band_clusters(
    before: &IndexedFrame,
    target: &IndexedFrame,
    alignment: u16,
) -> Result<Vec<DisplayRect>, UpdateError> {
    let w = usize::from(before.width);
    let h = usize::from(before.height);
    let mut bands: Vec<DisplayRect> = Vec::new();
    let mut active: Option<(usize, usize, usize, usize)> = None; // (min_x, max_x, start_y, end_y)

    for y in 0..h {
        let row_start = y * w;
        let row_a = &before.pixels[row_start..row_start + w];
        let row_b = &target.pixels[row_start..row_start + w];
        let mut row_min_x = None;
        let mut row_max_x = 0usize;
        if row_a != row_b {
            for x in 0..w {
                if row_a[x] != row_b[x] {
                    if row_min_x.is_none() {
                        row_min_x = Some(x);
                    }
                    row_max_x = x;
                }
            }
        }
        match (active, row_min_x) {
            (Some((min_x, max_x, start_y, _)), Some(rx0)) => {
                active = Some((min_x.min(rx0), max_x.max(row_max_x), start_y, y));
            }
            (None, Some(rx0)) => {
                active = Some((rx0, row_max_x, y, y));
            }
            (Some((min_x, max_x, start_y, end_y)), None) => {
                let raw = DisplayRect {
                    x: min_x as u16,
                    y: start_y as u16,
                    w: (max_x - min_x + 1) as u16,
                    h: (end_y - start_y + 1) as u16,
                };
                bands.push(
                    raw.align_horizontal(alignment, before.width)
                        .map_err(map_plan_error)?,
                );
                active = None;
            }
            (None, None) => {}
        }
    }
    if let Some((min_x, max_x, start_y, end_y)) = active {
        let raw = DisplayRect {
            x: min_x as u16,
            y: start_y as u16,
            w: (max_x - min_x + 1) as u16,
            h: (end_y - start_y + 1) as u16,
        };
        bands.push(
            raw.align_horizontal(alignment, before.width)
                .map_err(map_plan_error)?,
        );
    }
    Ok(bands)
}

fn rects_overlap(a: DisplayRect, b: DisplayRect) -> bool {
    let ax2 = u32::from(a.x) + u32::from(a.w);
    let ay2 = u32::from(a.y) + u32::from(a.h);
    let bx2 = u32::from(b.x) + u32::from(b.w);
    let by2 = u32::from(b.y) + u32::from(b.h);
    u32::from(a.x) < bx2 && u32::from(b.x) < ax2 && u32::from(a.y) < by2 && u32::from(b.y) < ay2
}

fn union_rect(a: DisplayRect, b: DisplayRect) -> DisplayRect {
    let x1 = a.x.min(b.x);
    let y1 = a.y.min(b.y);
    let x2 = (u32::from(a.x) + u32::from(a.w)).max(u32::from(b.x) + u32::from(b.w));
    let y2 = (u32::from(a.y) + u32::from(a.h)).max(u32::from(b.y) + u32::from(b.h));
    DisplayRect {
        x: x1,
        y: y1,
        w: (x2 - u32::from(x1)) as u16,
        h: (y2 - u32::from(y1)) as u16,
    }
}

fn rect_area(r: DisplayRect) -> u64 {
    u64::from(r.w) * u64::from(r.h)
}

fn merge_overlapping_rects(rects: &mut Vec<DisplayRect>) {
    let mut changed = true;
    while changed {
        changed = false;
        'outer: for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                if rects_overlap(rects[i], rects[j]) {
                    let merged = union_rect(rects[i], rects[j]);
                    rects[i] = merged;
                    rects.remove(j);
                    changed = true;
                    break 'outer;
                }
            }
        }
    }
}
