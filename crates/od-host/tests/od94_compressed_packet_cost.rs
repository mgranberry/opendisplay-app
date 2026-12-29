//! Integration tests for `OD-94`: compressed packet-cost partial update planner.

use od_host::coordinator::types::DriveModeSummary;
use od_host::update::{
    execute_cost_plan, plan_partial_update_cost, CostPlanPolicy, DirectSecurity,
    FullFrameFallbackPolicy, IndexedFrame, MultiRefreshPolicy, PacketCostModel, PartialRect,
    StepRepresentation, StrategyKind, UpdateError,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_proto::direct::TransferCapabilities;
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadRequest, RandomAccessSourceState, UploadPoll,
};
use od_proto::pipe_sender::PIPE_DATA_HEADER_WIRE_LEN;
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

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

/// Counts outbound application frames actually emitted by `od_proto::image_upload::ImageUpload`
/// for a loss-free Direct partial transfer.
fn count_real_direct_partial_frames(
    encoded_bytes: &[u8],
    max_frame: usize,
    compressed: bool,
) -> u32 {
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    let req = ImageUploadRequest {
        kind: UpdateKind::Partial,
        width: 16,
        height: 8,
        partial_rect: Some(rect),
        baseline: UploadBaseline::Verified { etag: 1 },
        proposed_etag: Some(2),
        compression: if compressed {
            CompressionPolicy::PreferCompressed
        } else {
            CompressionPolicy::ForceUncompressed
        },
        uncompressed_size: 32,
    };
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_partial: true,
        supports_compression: true,
        is_1bpp: true,
    };
    let ctx = ImageUploadContext::new(caps, false, max_frame, DirectSecurity::Plaintext, 4);
    let mut upload = ImageUpload::new(req, ctx).unwrap();
    let mut state = RandomAccessSourceState::default();
    let mut tx_buf = vec![0u8; upload.required_scratch_len().max(max_frame)];
    let mut emitted = 0u32;

    loop {
        let poll = {
            let raw_dummy = [0u8; 32];
            let mut bound = state.bind_slices(Some(&raw_dummy), Some(encoded_bytes));
            upload.poll_transmit(&mut bound, &mut tx_buf).unwrap()
        };
        match poll {
            UploadPoll::Transmit { token, len, .. } => {
                emitted += 1;
                let opcode = u16::from_be_bytes([tx_buf[0], tx_buf[1]]);
                let raw_dummy = [0u8; 32];
                let mut bound = state.bind_slices(Some(&raw_dummy), Some(encoded_bytes));
                upload.on_write_completed(token, &mut bound);
                if opcode == 0x0076 && len >= 2 {
                    upload.on_notification(&[0x00, 0x76], &mut bound).unwrap();
                } else if opcode == 0x0071 {
                    upload.on_notification(&[0x00, 0x71], &mut bound).unwrap();
                } else if opcode == 0x0072 {
                    upload.on_notification(&[0x00, 0x72], &mut bound).unwrap();
                    upload.on_notification(&[0x00, 0x73], &mut bound).unwrap();
                }
            }
            UploadPoll::Complete(_) | UploadPoll::Done => break,
            UploadPoll::Wait(_) => panic!("unexpected Wait in loss-free Direct partial trace"),
        }
    }
    emitted
}

/// Counts outbound application frames actually emitted by `od_proto::image_upload::ImageUpload`
/// for a loss-free Pipe partial transfer.
fn count_real_pipe_partial_frames(encoded_bytes: &[u8], max_frame: u16, compressed: bool) -> u32 {
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    let req = ImageUploadRequest {
        kind: UpdateKind::Partial,
        width: 16,
        height: 8,
        partial_rect: Some(rect),
        baseline: UploadBaseline::Verified { etag: 1 },
        proposed_etag: Some(2),
        compression: if compressed {
            CompressionPolicy::PreferCompressed
        } else {
            CompressionPolicy::ForceUncompressed
        },
        uncompressed_size: 32,
    };
    let caps = TransferCapabilities {
        supports_pipe: true,
        supports_partial: true,
        supports_compression: true,
        is_1bpp: true,
    };
    let mut ctx = ImageUploadContext::new(
        caps,
        false,
        usize::from(max_frame),
        DirectSecurity::Plaintext,
        8,
    );
    ctx.pipe_req_window = 8;
    ctx.pipe_req_ack_every = 1;
    let mut upload = ImageUpload::new(req, ctx).unwrap();
    let mut state = RandomAccessSourceState::default();
    let mut tx_buf = vec![0u8; upload.required_scratch_len().max(usize::from(max_frame))];
    let mut emitted = 0u32;

    loop {
        let poll = {
            let raw_dummy = [0u8; 32];
            let mut bound = state.bind_slices(Some(&raw_dummy), Some(encoded_bytes));
            upload.poll_transmit(&mut bound, &mut tx_buf).unwrap()
        };
        match poll {
            UploadPoll::Transmit { token, .. } => {
                emitted += 1;
                let opcode = u16::from_be_bytes([tx_buf[0], tx_buf[1]]);
                let raw_dummy = [0u8; 32];
                let mut bound = state.bind_slices(Some(&raw_dummy), Some(encoded_bytes));
                upload.on_write_completed(token, &mut bound);
                match opcode {
                    0x0080 => {
                        let mf = max_frame.to_le_bytes();
                        upload
                            .on_notification(
                                &[
                                    0x00,
                                    0x80,
                                    0x01,
                                    8,
                                    1,
                                    mf[0],
                                    mf[1],
                                    od_proto::generated::wire_constants::PIPE_RESP_FLAG_PARTIAL_ACCEPTED
                                        as u8,
                                ],
                                &mut bound,
                            )
                            .unwrap();
                    }
                    0x0081 => {
                        let mut sack_buf = [0u8; 16];
                        let n = od_proto::response::ResponseEncoder::encode_pipe_data_ack(
                            tx_buf[2],
                            0,
                            &mut sack_buf,
                        )
                        .unwrap();
                        upload.on_notification(&sack_buf[..n], &mut bound).unwrap();
                    }
                    0x0082 => {
                        upload.on_notification(&[0x00, 0x82], &mut bound).unwrap();
                        upload.on_notification(&[0x00, 0x73], &mut bound).unwrap();
                    }
                    _ => {}
                }
            }
            UploadPoll::Complete(_) | UploadPoll::Done => break,
            UploadPoll::Wait(_) => panic!("unexpected Wait in loss-free Pipe partial trace"),
        }
    }
    emitted
}

#[test]
fn packet_cost_matches_real_image_upload_emitted_frames_at_exact_and_plus_one_boundaries() {
    // BLE ATT MTU 247 -> max_frame = 244, Pipe DATA payload cap = 244 - 3 = 241.
    let pipe_model = PacketCostModel::ble_pipe(247, 0, true);
    assert_eq!(
        pipe_model.data_payload_cap().unwrap(),
        244 - PIPE_DATA_HEADER_WIRE_LEN
    );

    for len in [1usize, 240, 241, 242, 482, 483] {
        let payload = vec![0xAAu8; len];
        let est = pipe_model
            .estimate_transfer_cost(len, len, true, true)
            .unwrap();
        let actual = count_real_pipe_partial_frames(&payload, 244, true);
        assert_eq!(
            est.outbound_frames, actual,
            "Pipe partial mismatch at len={len}"
        );
    }

    // Direct partial on BLE (max_frame = 244): Direct opcode overhead = 2 -> payload cap = 242.
    let direct_model = PacketCostModel::direct(244, DirectSecurity::Plaintext, 0, true);
    assert_eq!(direct_model.data_payload_cap().unwrap(), 242);

    for len in [1usize, 241, 242, 243, 484, 485] {
        let payload = vec![0x55u8; len];
        let est = direct_model
            .estimate_transfer_cost(len, len, true, true)
            .unwrap();
        let actual = count_real_direct_partial_frames(&payload, 244, true);
        assert_eq!(
            est.outbound_frames, actual,
            "Direct partial mismatch at len={len}"
        );
    }

    // SEC2 16-byte overhead shrinks BLE Pipe usable frame from 244 to 228 -> payload cap 225.
    let sec2_pipe = PacketCostModel::ble_pipe(247, 16, true);
    assert_eq!(sec2_pipe.data_payload_cap().unwrap(), 225);
    assert_eq!(
        sec2_pipe
            .estimate_transfer_cost(225, 225, true, true)
            .unwrap()
            .outbound_frames,
        3
    );
    assert_eq!(
        sec2_pipe
            .estimate_transfer_cost(226, 226, true, true)
            .unwrap()
            .outbound_frames,
        4
    );
}

#[test]
fn identical_frames_and_empty_rects_cost_zero_packets() {
    let before = make_frame(64, 64, ColorScheme::Mono1Bpp, 0);
    let after = before.clone();
    let model = PacketCostModel::ble_pipe(185, 0, true);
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

    let model = PacketCostModel::ble_pipe(64, 0, true);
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
    let model = PacketCostModel::ble_pipe(64, 0, true);
    let opt_in_policy = CostPlanPolicy {
        multi_refresh: MultiRefreshPolicy::OptInMultiRefresh {
            max_steps: 4,
            refresh_penalty_packets: 2,
        },
        ..CostPlanPolicy::default()
    };

    // Case A: High-entropy background between the two widgets -> split wins.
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

    // Case B: Flat-fill background between the two widgets -> single merged wins.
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
fn side_by_side_widgets_on_shared_rows_split_horizontally_under_opt_in_multi_refresh() {
    // Left clock (x=0..16, y=0..32) and right battery (x=112..128, y=0..32) on the
    // exact same rows, separated by noisy background (x=16..112).
    let mut before = make_frame(128, 32, ColorScheme::Mono1Bpp, 0);
    fill_high_entropy(&mut before, 1);
    let mut after = before.clone();
    paint_rect(
        &mut after,
        PartialRect {
            x: 0,
            y: 0,
            w: 16,
            h: 32,
        },
        1,
    );
    paint_rect(
        &mut after,
        PartialRect {
            x: 112,
            y: 0,
            w: 16,
            h: 32,
        },
        0,
    );

    let model = PacketCostModel::ble_pipe(40, 0, true);
    let policy = CostPlanPolicy {
        multi_refresh: MultiRefreshPolicy::OptInMultiRefresh {
            max_steps: 4,
            refresh_penalty_packets: 1,
        },
        ..CostPlanPolicy::default()
    };
    // requested_rects = None -> automatic 2D diff clustering must split horizontally!
    let plan = plan_partial_update_cost(&before, &after, None, &model, &policy).unwrap();
    assert_eq!(plan.selected_strategy, StrategyKind::SplitMultiRefresh);
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].rect.x, 0);
    assert_eq!(plan.steps[0].rect.w, 16);
    assert_eq!(plan.steps[1].rect.x, 112);
    assert_eq!(plan.steps[1].rect.w, 16);
}

#[test]
fn sparse_diagonal_hold_code_mode_wins_over_noisy_background() {
    let mut before = make_frame(64, 64, ColorScheme::Bwry2Bpp, 0);
    fill_high_entropy(&mut before, 3);
    let mut after = before.clone();
    for i in 0..4 {
        let p = i * 16 + 2;
        let idx = p * 64 + p;
        after.pixels[idx] = (before.pixels[idx] + 1) % 4;
    }

    let model = PacketCostModel::ble_pipe(128, 0, true);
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
        // Even with OptInMultiRefresh enabled, full-frame-only hold mode must not error.
        multi_refresh: MultiRefreshPolicy::OptInMultiRefresh {
            max_steps: 4,
            refresh_penalty_packets: 1,
        },
        ..CostPlanPolicy::default()
    };

    let plan = plan_partial_update_cost(&before, &after, None, &model, &policy).unwrap();
    assert_eq!(plan.selected_strategy, StrategyKind::FullFrameHoldCode);
    assert_eq!(plan.refresh_count, 1);
    assert_eq!(plan.steps.len(), 1);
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

    // Large LAN TCP Pipe frame fits both full and partial in START + 1 DATA + END = 3 frames.
    let model = PacketCostModel::lan_tcp(od_proto::pipe::PIPE_MAX_FRAME_IP, 0, true);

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
    after.pixels[5 * 64 + 10] = 1;

    let model = PacketCostModel::ble_pipe(185, 0, true);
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
    assert_eq!(
        plan.steps[0].compression_override,
        CompressionPolicy::ForceUncompressed
    );
}

#[test]
fn execute_cost_plan_stops_on_intermediate_failure_and_flags_uncertainty() {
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
    let mut before = make_frame(128, 128, ColorScheme::Mono1Bpp, 0);
    fill_high_entropy(&mut before, 1);
    let mut after = before.clone();
    paint_rect(&mut after, top_widget, 1);
    paint_rect(&mut after, bot_widget, 0);

    let model = PacketCostModel::ble_pipe(64, 0, true);
    let policy = CostPlanPolicy {
        multi_refresh: MultiRefreshPolicy::OptInMultiRefresh {
            max_steps: 4,
            refresh_penalty_packets: 2,
        },
        ..CostPlanPolicy::default()
    };
    let plan = plan_partial_update_cost(
        &before,
        &after,
        Some(&[top_widget, bot_widget]),
        &model,
        &policy,
    )
    .unwrap();
    assert_eq!(plan.steps.len(), 2);

    // Step 0 succeeds, step 1 fails with StaleBaseline -> stops immediately,
    // reports completed_steps=1, total_steps=2, outcome_uncertain=true.
    let err = execute_cost_plan(&plan, |idx, _step| {
        if idx == 0 {
            Ok(())
        } else {
            Err(UpdateError::StaleBaseline)
        }
    })
    .unwrap_err();
    assert_eq!(err.completed_steps, 1);
    assert_eq!(err.total_steps, 2);
    assert_eq!(err.stopped_at_step, 1);
    assert!(err.outcome_uncertain);
    assert_eq!(err.error, UpdateError::StaleBaseline);
}
