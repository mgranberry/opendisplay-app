//! Integration tests for `OD-94`: compressed packet-cost partial update planner.

use od_host::coordinator::types::DriveModeSummary;
use od_host::update::{
    plan_partial_update_cost, CostPlanPolicy, FullFrameFallbackPolicy, IndexedFrame,
    MultiRefreshPolicy, PacketCostModel, PartialRect, StepRepresentation, StrategyKind,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_proto::upload_policy::CompressionPolicy;

fn make_frame(width: u16, height: u16, scheme: ColorScheme, fill: u8) -> IndexedFrame {
    IndexedFrame {
        width,
        height,
        scheme,
        layout: FrameLayout::default(),
        pixels: vec![fill; usize::from(width) * usize::from(height)],
    }
}

/// Deterministic pseudo-random high-entropy pattern (incompressible under 512 B zlib).
fn fill_high_entropy(frame: &mut IndexedFrame, max_val: u8) {
    let mut state: u32 = 0x1234_5678;
    for px in &mut frame.pixels {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *px = (state as u8) % (max_val + 1);
    }
}

fn paint_rect(frame: &mut IndexedFrame, rect: PartialRect, value: u8) {
    let w = usize::from(frame.width);
    for dy in 0..usize::from(rect.h) {
        let y = usize::from(rect.y) + dy;
        for dx in 0..usize::from(rect.w) {
            let x = usize::from(rect.x) + dx;
            frame.pixels[y * w + x] = value;
        }
    }
}

#[test]
fn mtu_packet_count_exact_and_plus_one_boundaries() {
    // BLE ATT MTU 247 -> effective_mtu = 244.
    // Plaintext: start_inline = 244 - 16 = 228, data_payload = 244 - 4 = 240.
    let model = PacketCostModel::ble_pipe(247, 0);
    assert_eq!(model.capacities().unwrap(), (228, 240));

    // 0 bytes -> START + END = 2 frames, 0 DATA.
    let c0 = model.estimate_transfer_cost(0, 0, false).unwrap();
    assert_eq!(c0.outbound_frames, 2);
    assert_eq!(c0.data_frames, 0);
    assert_eq!(c0.start_inline_bytes, 0);

    // Exact start_inline boundary (228 bytes) -> START + END = 2 frames, 0 DATA.
    let c_exact_start = model.estimate_transfer_cost(228, 228, false).unwrap();
    assert_eq!(c_exact_start.outbound_frames, 2);
    assert_eq!(c_exact_start.data_frames, 0);
    assert_eq!(c_exact_start.start_inline_bytes, 228);

    // +1 byte over start_inline (229 bytes) -> START + 1 DATA + END = 3 frames.
    let c_over_start = model.estimate_transfer_cost(229, 229, false).unwrap();
    assert_eq!(c_over_start.outbound_frames, 3);
    assert_eq!(c_over_start.data_frames, 1);

    // Exact 1 DATA boundary (228 + 240 = 468 bytes) -> 3 frames.
    let c_exact_data1 = model.estimate_transfer_cost(468, 468, false).unwrap();
    assert_eq!(c_exact_data1.outbound_frames, 3);
    assert_eq!(c_exact_data1.data_frames, 1);

    // +1 byte over 1 DATA (469 bytes) -> START + 2 DATA + END = 4 frames.
    let c_over_data1 = model.estimate_transfer_cost(469, 469, false).unwrap();
    assert_eq!(c_over_data1.outbound_frames, 4);
    assert_eq!(c_over_data1.data_frames, 2);

    // With SEC2 16-byte overhead: usable = 244 - 16 = 228 -> start_inline = 212, data = 224.
    let sec2_model = PacketCostModel::ble_pipe(247, 16);
    assert_eq!(sec2_model.capacities().unwrap(), (212, 224));
    let c_sec2 = sec2_model.estimate_transfer_cost(228, 228, false).unwrap();
    assert_eq!(c_sec2.outbound_frames, 3);
    assert_eq!(c_sec2.data_frames, 1);
}

#[test]
fn identical_frames_and_empty_rects_cost_zero_packets() {
    let before = make_frame(64, 64, ColorScheme::Mono1Bpp, 0);
    let after = before.clone();
    let model = PacketCostModel::ble_pipe(185, 0);
    let policy = CostPlanPolicy::default();

    let plan = plan_partial_update_cost(&before, &after, None, &model, &policy).unwrap();
    assert_eq!(plan.selected_strategy, StrategyKind::NoOp);
    assert!(plan.steps.is_empty());
    assert_eq!(plan.total_outbound_frames, 0);
    assert_eq!(plan.refresh_count, 0);

    let plan_empty = plan_partial_update_cost(&before, &after, Some(&[]), &model, &policy).unwrap();
    assert_eq!(plan_empty.selected_strategy, StrategyKind::NoOp);
    assert_eq!(plan_empty.total_outbound_frames, 0);
}

#[test]
fn default_policy_never_silently_emits_multi_refresh() {
    let mut before = make_frame(128, 128, ColorScheme::Mono1Bpp, 0);
    fill_high_entropy(&mut before, 1);
    let mut after = before.clone();
    paint_rect(
        &mut after,
        PartialRect {
            x: 0,
            y: 0,
            w: 16,
            h: 8,
        },
        1,
    );
    paint_rect(
        &mut after,
        PartialRect {
            x: 112,
            y: 120,
            w: 16,
            h: 8,
        },
        0,
    );

    let model = PacketCostModel::ble_pipe(64, 0);
    let policy = CostPlanPolicy::default();
    let plan = plan_partial_update_cost(&before, &after, None, &model, &policy).unwrap();

    assert_eq!(plan.selected_strategy, StrategyKind::SingleMergedRect);
    assert_eq!(plan.refresh_count, 1);
    assert_eq!(plan.steps.len(), 1);
}

#[test]
fn high_entropy_vs_flat_fill_flips_winner_for_far_apart_widgets() {
    let top_widget = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    let bot_widget = PartialRect {
        x: 112,
        y: 120,
        w: 16,
        h: 8,
    };
    let model = PacketCostModel::ble_pipe(64, 0);
    let opt_in_policy = CostPlanPolicy {
        multi_refresh: MultiRefreshPolicy::OptInMultiRefresh {
            max_steps: 4,
            refresh_penalty_packets: 2,
        },
        ..CostPlanPolicy::default()
    };

    // Case A: High-entropy background between the two widgets.
    // Sending the full 128x128 merged box carries ~4 KB of incompressible noise,
    // whereas two small 16x8 widgets cost only a handful of packets even with the
    // multi-refresh penalty.
    let mut noisy_before = make_frame(128, 128, ColorScheme::Mono1Bpp, 0);
    fill_high_entropy(&mut noisy_before, 1);
    let mut noisy_after = noisy_before.clone();
    paint_rect(&mut noisy_after, top_widget, 1);
    paint_rect(&mut noisy_after, bot_widget, 0);

    let noisy_plan = plan_partial_update_cost(
        &noisy_before,
        &noisy_after,
        Some(&[top_widget, bot_widget]),
        &model,
        &opt_in_policy,
    )
    .unwrap();
    assert_eq!(
        noisy_plan.selected_strategy,
        StrategyKind::SplitMultiRefresh
    );
    assert_eq!(noisy_plan.steps.len(), 2);
    assert_eq!(noisy_plan.refresh_count, 2);

    // Case B: Flat-fill background between the two widgets.
    // The 128x128 merged box compresses dramatically with 512 B zlib, so a single
    // merged refresh beats two separate refreshes (which pay START+END+penalty twice).
    let flat_before = make_frame(128, 128, ColorScheme::Mono1Bpp, 0);
    let mut flat_after = flat_before.clone();
    paint_rect(&mut flat_after, top_widget, 1);
    paint_rect(&mut flat_after, bot_widget, 1);

    let flat_policy = CostPlanPolicy {
        multi_refresh: MultiRefreshPolicy::OptInMultiRefresh {
            max_steps: 4,
            refresh_penalty_packets: 4,
        },
        ..CostPlanPolicy::default()
    };
    let flat_plan = plan_partial_update_cost(
        &flat_before,
        &flat_after,
        Some(&[top_widget, bot_widget]),
        &model,
        &flat_policy,
    )
    .unwrap();
    assert_eq!(flat_plan.selected_strategy, StrategyKind::SingleMergedRect);
    assert_eq!(flat_plan.refresh_count, 1);
    assert_eq!(flat_plan.steps.len(), 1);
}

#[test]
fn sparse_diagonal_hold_code_mode_wins_over_noisy_background() {
    // 64x64 Bwry2Bpp with high-entropy background and 4 sparse diagonal pixels changed.
    let mut before = make_frame(64, 64, ColorScheme::Bwry2Bpp, 0);
    fill_high_entropy(&mut before, 3);
    let mut after = before.clone();
    for i in 0..4 {
        let p = i * 16 + 2;
        let idx = p * 64 + p;
        after.pixels[idx] = (before.pixels[idx] + 1) % 4;
    }

    let model = PacketCostModel::ble_pipe(128, 0);

    // Mode with OD-118 hold code enabled (flags bit 0x10 = hold_code_supported, hold_code = 0x03).
    let hold_mode = DriveModeSummary {
        mode_index: 2,
        name: "bwry-hold".to_string(),
        color_scheme: ColorScheme::Bwry2Bpp as u8,
        passes: 1,
        requires_old_and_new_planes: false,
        supports_rectangle: false,
        rectangle_requires_full_frame: true,
        rectangle_alignment: 8,
        hold_code_mask: None,
        held_k_code: None,
        single_pass_hold_code: Some(0x03),
        single_pass_held_k_code: None,
    };
    let policy = CostPlanPolicy {
        drive_mode: Some(hold_mode),
        ..CostPlanPolicy::default()
    };

    let plan = plan_partial_update_cost(&before, &after, None, &model, &policy).unwrap();
    assert_eq!(plan.refresh_count, 1);
    assert_eq!(plan.steps.len(), 1);
    // In a hold-code mode, all unchanged noisy pixels become uniform hold codes,
    // which zlib compresses to a tiny fraction of raw size.
    assert_eq!(
        plan.steps[0].representation,
        StepRepresentation::HoldCodeRaster
    );
    assert!(plan.total_encoded_bytes < plan.total_raw_bytes / 4);
}

#[test]
fn full_frame_fallback_prefers_full_on_equal_packets_and_respects_strict_partial() {
    let before = make_frame(32, 32, ColorScheme::Mono1Bpp, 0);
    let mut after = before.clone();
    paint_rect(
        &mut after,
        PartialRect {
            x: 0,
            y: 0,
            w: 32,
            h: 32,
        },
        1,
    );

    // Large LAN TCP frame fits both full and partial in 1 START + 1 END = 2 frames.
    let model = PacketCostModel::lan_tcp(4094, 0);

    let strict = CostPlanPolicy {
        full_frame_policy: FullFrameFallbackPolicy::StrictPartial,
        ..CostPlanPolicy::default()
    };
    let strict_plan = plan_partial_update_cost(&before, &after, None, &model, &strict).unwrap();
    assert_eq!(
        strict_plan.selected_strategy,
        StrategyKind::SingleMergedRect
    );

    let allow_full = CostPlanPolicy {
        full_frame_policy: FullFrameFallbackPolicy::AllowFullFrame,
        ..CostPlanPolicy::default()
    };
    let full_plan = plan_partial_update_cost(&before, &after, None, &model, &allow_full).unwrap();
    assert_eq!(full_plan.selected_strategy, StrategyKind::FullFrame);
    assert_eq!(
        full_plan.steps[0].representation,
        StepRepresentation::FullFrame
    );
}

#[test]
fn respects_custom_rectangle_alignment_and_compression_policies() {
    let before = make_frame(64, 32, ColorScheme::Mono1Bpp, 0);
    let mut after = before.clone();
    // Change a single pixel at x = 10, y = 5.
    after.pixels[5 * 64 + 10] = 1;

    let model = PacketCostModel::ble_pipe(185, 0);
    let policy = CostPlanPolicy {
        alignment: 16,
        compression: CompressionPolicy::ForceUncompressed,
        ..CostPlanPolicy::default()
    };
    let plan = plan_partial_update_cost(&before, &after, None, &model, &policy).unwrap();
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].rect.x % 16, 0);
    assert_eq!(plan.steps[0].rect.w % 16, 0);
    assert!(!plan.steps[0].cost.used_compression);
}
