//! Allocation-free embedded pull-source adapter verification (`OD-116` / `OD-117`).
//!
//! Exercises `od_imaging::EmbeddedUploadAdapter` + `FlashScanlineSource` +
//! `ScanlineUploadGenerator` against production `DirectReceiver` and
//! `PipeReceiver` under constrained write credits, replay reads, stripe/transform
//! sweeps, sequence wrap, and fault injection.

use od_imaging::{
    AdapterPoll, ColorScheme, EmbeddedUploadAdapter, FlashReadError, FlashScanlineSource,
    FrameLayout, Framebuffer, NoZlibEncoder, ScanlinePacker, ScanlineShape,
    ScanlineUploadGenerator,
};
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceivePhase, DirectReceiver, DirectReceiverConfig,
};
use od_proto::image_upload::{
    ImageUploadContext, ImageUploadError, ImageUploadInitError, ImageUploadRequest,
    UploadCompletion,
};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

fn pattern_pixel(x: usize, y: usize) -> u8 {
    u8::from(((x * 7 + y * 13 + (x ^ y)) % 5) < 2)
}

fn oracle_frame(width: u16, height: u16, layout: FrameLayout) -> Vec<u8> {
    let row_bytes = usize::from(width).div_ceil(8);
    let total = row_bytes * usize::from(height);
    let mut fb_bytes = vec![0u8; total];
    let mut out = vec![0u8; total];
    let mut fb = Framebuffer::new(&mut fb_bytes, width, height, ColorScheme::Mono1Bpp).unwrap();
    for y in 0..height {
        for x in 0..width {
            fb.set_pixel(x, y, pattern_pixel(usize::from(x), usize::from(y)))
                .unwrap();
        }
    }
    fb.pack_layout(layout, &mut out).unwrap();
    out
}

#[allow(clippy::too_many_arguments)]
fn drive_pipe_upload<const SLOTS: usize, const MAX_PAYLOAD: usize, const TX_CAP: usize>(
    width: u16,
    height: u16,
    layout: FrameLayout,
    shape: ScanlineShape,
    max_frame: usize,
    max_window: u8,
    supports_sr: bool,
    max_credits: u8,
    drop_data_indices: &[usize],
) -> (Vec<u8>, UploadCompletion, usize, usize) {
    let oracle = oracle_frame(width, height, layout);
    let packer = ScanlinePacker::new(width, height, ColorScheme::Mono1Bpp, layout).unwrap();
    let total_bytes = packer.total_bytes() as u32;
    assert_eq!(total_bytes as usize, oracle.len());

    let mut pixel_scratch = vec![0u8; usize::from(width) * shape.rows.max(1) + 8];
    let gen = ScanlineUploadGenerator::new_raw(
        packer,
        FlashScanlineSource::new(pattern_pixel),
        shape,
        &mut pixel_scratch,
    )
    .unwrap();

    let mut adapter: EmbeddedUploadAdapter<'_, '_, _, NoZlibEncoder, SLOTS, MAX_PAYLOAD, TX_CAP> =
        EmbeddedUploadAdapter::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width,
                height,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: total_bytes,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: true,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                false,
                max_frame,
                DirectSecurity::Plaintext,
                SLOTS as u8,
            ),
            gen,
            max_credits,
        )
        .unwrap();

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: width,
        panel_height: height,
        expected_frame_bytes: total_bytes,
        max_window,
        max_ack_every: 2,
        max_frame: max_frame as u16,
        supports_selective_repeat: supports_sr,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();

    let mut inflater = BoundedZlibInflater::new();
    let mut reorder = [0u8; 256];
    let mut sink = vec![0u8; total_bytes as usize];
    let mut refresh_count = 0usize;
    let mut data_tx_index = 0usize;
    let mut reply_buf = [0u8; 64];
    let mut completion = None;
    let mut previous = None;

    for _step in 0..8000 {
        match adapter.poll_next_frame().unwrap() {
            AdapterPoll::Transmit(tx) => {
                assert_eq!(adapter.in_flight_writes(), 1);
                if let Some(stale) = previous.replace(tx.token) {
                    assert!(!adapter.on_write_completed(stale).matched);
                    assert_eq!(adapter.in_flight_writes(), 1);
                    assert_eq!(adapter.available_credits(), max_credits - 1);
                }
                let frame = adapter.tx_frame(tx.len).to_vec();
                let is_pipe_data = frame.len() >= 2 && frame[0] == 0x00 && frame[1] == 0x81;
                let drop_this = if is_pipe_data {
                    let idx = data_tx_index;
                    data_tx_index += 1;
                    drop_data_indices.contains(&idx)
                } else {
                    false
                };

                // Complete local BLE write (restoring credit).
                let ev = adapter.on_write_completed(tx.token);
                if let Some(done) = ev.completed {
                    completion = Some(done);
                    break;
                }

                if drop_this {
                    continue;
                }

                let res = rx
                    .handle_frame(
                        &frame,
                        &mut inflater,
                        &mut reorder,
                        &mut reply_buf,
                        |off, chunk| {
                            let s = off as usize;
                            sink[s..s + chunk.len()].copy_from_slice(chunk);
                            Ok::<(), ()>(())
                        },
                    )
                    .unwrap();
                if res.reply_len > 0 {
                    let ev = adapter
                        .on_notification(&reply_buf[..res.reply_len])
                        .unwrap();
                    if let Some(done) = ev.completed {
                        completion = Some(done);
                        break;
                    }
                }
                if matches!(
                    res.event,
                    PipeReceiveEvent::RefreshRequested { .. }
                        | PipeReceiveEvent::AutoCommitRefreshRequested
                ) {
                    refresh_count += 1;
                    let mut ref_reply = [0u8; 16];
                    let ref_res = rx.complete_refresh(true, &mut ref_reply).unwrap();
                    let ev = adapter
                        .on_notification(&ref_reply[..ref_res.reply_len])
                        .unwrap();
                    if let Some(done) = ev.completed {
                        completion = Some(done);
                        break;
                    }
                }
            }
            AdapterPoll::WaitingCredits => {
                panic!("credit deadlock in deterministic harness");
            }
            AdapterPoll::Wait(w) => {
                if matches!(w, od_proto::image_upload::UploadWait::AwaitingRefresh) {
                    panic!("stuck awaiting refresh; refresh_count={refresh_count}, data_tx_index={data_tx_index}");
                }
                let _ = adapter.on_ack_timeout().unwrap();
            }
            AdapterPoll::Complete(done) => {
                completion = Some(done);
                break;
            }
            AdapterPoll::Done => break,
        }
    }

    let done = completion.expect("embedded pipe upload should complete");
    assert_eq!(refresh_count, 1);
    assert_eq!(sink, oracle);
    let max_px = adapter.source().inner().source().max_block_pixels();
    (sink, done, refresh_count, max_px)
}

#[test]
fn constrained_credits_first_middle_final_loss_and_replay_reads_match_oracle() {
    // 1 write credit at a time, 4 replay slots of 12 bytes, dropping first (0), middle (2), and final (3) data packets.
    let (_sink, done, refreshes, _max_px) = drive_pipe_upload::<4, 12, 20>(
        24,
        16,
        FrameLayout::default(),
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        15,
        4,
        true,
        1,
        &[0, 2, 3],
    );
    assert_eq!(refreshes, 1);
    assert!(
        done.retries >= 3,
        "expected retries >= 3, got {}",
        done.retries
    );
    assert_eq!(done.committed_etag, None);
}

#[test]
fn stripe_and_transform_sweeps_match_framebuffer_oracle_with_height_independent_ram() {
    let layouts = [
        FrameLayout::default(),
        FrameLayout {
            frame_scan: 0x01,
            ..FrameLayout::default()
        },
        FrameLayout {
            frame_scan: 0x02,
            plane_invert: 0x01,
            ..FrameLayout::default()
        },
        FrameLayout {
            frame_scan: 0x03,
            plane_invert: 0x01,
            ..FrameLayout::default()
        },
    ];
    let shapes = [
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 3,
            rows: 3,
        },
    ];

    for layout in layouts {
        for shape in shapes {
            let (_sink, _done, refreshes, _max_px) =
                drive_pipe_upload::<4, 16, 24>(24, 16, layout, shape, 19, 4, true, 2, &[]);
            assert_eq!(refreshes, 1);
        }
    }

    // Height-independent RAM: 24x16 vs 24x128 have identical static footprint and bounded block pixels.
    let fp_small = EmbeddedUploadAdapter::<
        '_,
        '_,
        FlashScanlineSource<fn(usize, usize) -> u8>,
        NoZlibEncoder,
        4,
        16,
        24,
    >::footprint(0, 24);
    let (_sink_tall, _done_tall, _refreshes, max_px_tall) = drive_pipe_upload::<4, 16, 24>(
        24,
        128,
        FrameLayout::default(),
        ScanlineShape {
            byte_columns: 3,
            rows: 1,
        },
        19,
        4,
        true,
        2,
        &[],
    );
    assert!(
        max_px_tall <= 24,
        "peak pixel scratch must stay <= 1 row (24 px) for 24x128, got {max_px_tall}"
    );
    assert!(
        fp_small.total_bytes <= 1536,
        "embedded adapter footprint should be compact (<=1.5 KiB), got {:?}",
        fp_small
    );
}

#[test]
fn small_mtu_pipe_sequence_wrap_255_to_0_matches_oracle() {
    // 24x1040 @ 1bpp = 3120 bytes; max_frame = 15 -> 12B payload/chunk -> 260 chunks (> 256 -> wraps 255 -> 0!).
    let (sink, done, refreshes, _max_px) = drive_pipe_upload::<4, 12, 20>(
        24,
        1040,
        FrameLayout::default(),
        ScanlineShape {
            byte_columns: 3,
            rows: 1,
        },
        15,
        4,
        true,
        2,
        &[10, 255, 256],
    );
    assert_eq!(sink.len(), 3120);
    assert_eq!(refreshes, 1);
    assert!(done.retries >= 3);
}

#[test]
fn fault_injection_failed_read_missing_caps_cancel_and_disconnect_uncertainty() {
    // 1. Missing capabilities rejected at init before any writes.
    let packer = ScanlinePacker::new(16, 8, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut px = [0u8; 16];
    let gen = ScanlineUploadGenerator::new_raw(
        packer,
        FlashScanlineSource::new(pattern_pixel),
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        &mut px,
    )
    .unwrap();
    let init_err = EmbeddedUploadAdapter::<_, NoZlibEncoder, 2, 16, 24>::new(
        ImageUploadRequest {
            kind: UpdateKind::Partial,
            width: 16,
            height: 8,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: Some(1),
            compression: CompressionPolicy::Auto,
            uncompressed_size: 16,
        },
        ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: true,
            },
            false,
            24,
            DirectSecurity::Plaintext,
            2,
        ),
        gen,
        1,
    );
    assert!(matches!(init_err, Err(ImageUploadInitError::Policy(_))));

    // 2. Injected flash read failure surfaces cleanly without uncertain outcome.
    let packer = ScanlinePacker::new(16, 8, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut px = [0u8; 16];
    let gen = ScanlineUploadGenerator::new_raw(
        packer,
        FlashScanlineSource::with_injected_failure(pattern_pixel, 0),
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        &mut px,
    )
    .unwrap();
    let mut adapter: EmbeddedUploadAdapter<'_, '_, _, NoZlibEncoder, 2, 16, 24> =
        EmbeddedUploadAdapter::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                false,
                24,
                DirectSecurity::Plaintext,
                2,
            ),
            gen,
            1,
        )
        .unwrap();
    // First frame is Direct BEGIN; complete it and ACK Start, then DATA pull triggers flash read failure.
    let tx = match adapter.poll_next_frame().unwrap() {
        AdapterPoll::Transmit(tx) => tx,
        other => panic!("expected BEGIN transmit, got {other:?}"),
    };
    let _ = adapter.on_write_completed(tx.token);
    let _ = adapter.on_notification(&[0x00, 0x70]).unwrap();
    let err = adapter.poll_next_frame().unwrap_err();
    assert!(!err.outcome_uncertain);
    assert!(matches!(
        err.error,
        ImageUploadError::Source(od_proto::image_upload::UploadSourceError::Source(
            od_imaging::CompressedStreamError::Render(od_imaging::ScanlineWriteError {
                error: od_imaging::ScanlineError::Source(FlashReadError { call_index: 0 }),
                ..
            })
        ))
    ));

    // 3. Disconnect before commit -> outcome_uncertain == false;
    //    Cancel before commit -> outcome_uncertain == false;
    //    Disconnect during refresh wait -> outcome_uncertain == true.
    let packer = ScanlinePacker::new(16, 8, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut px = [0u8; 16];
    let gen = ScanlineUploadGenerator::new_raw(
        packer,
        FlashScanlineSource::new(pattern_pixel),
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        &mut px,
    )
    .unwrap();
    let mut pre_commit: EmbeddedUploadAdapter<'_, '_, _, NoZlibEncoder, 2, 16, 32> =
        EmbeddedUploadAdapter::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                false,
                32,
                DirectSecurity::Plaintext,
                2,
            ),
            gen,
            1,
        )
        .unwrap();
    let _ = pre_commit.poll_next_frame().unwrap();
    let (cancel_uncertain, _timers) = pre_commit.cancel();
    assert!(!cancel_uncertain, "pre-commit cancel must not be uncertain");

    assert!(matches!(
        pre_commit.poll_next_frame(),
        Err(od_proto::image_upload::ImageUploadFailure {
            error: ImageUploadError::Cancelled,
            outcome_uncertain: false,
            ..
        })
    ));

    // Pre-commit disconnect -> outcome_uncertain == false.
    let packer = ScanlinePacker::new(16, 8, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut px_disc = [0u8; 16];
    let gen_disc = ScanlineUploadGenerator::new_raw(
        packer,
        FlashScanlineSource::new(pattern_pixel),
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        &mut px_disc,
    )
    .unwrap();
    let mut pre_commit_disc: EmbeddedUploadAdapter<'_, '_, _, NoZlibEncoder, 2, 16, 32> =
        EmbeddedUploadAdapter::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                false,
                32,
                DirectSecurity::Plaintext,
                2,
            ),
            gen_disc,
            1,
        )
        .unwrap();
    let _ = pre_commit_disc.poll_next_frame().unwrap();
    let disc = pre_commit_disc.on_disconnect();
    assert!(!disc.outcome_uncertain);

    // Drive Direct upload up to RefreshRequested, then disconnect -> outcome_uncertain == true.
    let packer = ScanlinePacker::new(16, 8, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut px = [0u8; 16];
    let gen = ScanlineUploadGenerator::new_raw(
        packer,
        FlashScanlineSource::new(pattern_pixel),
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        &mut px,
    )
    .unwrap();
    let mut post_commit: EmbeddedUploadAdapter<'_, '_, _, NoZlibEncoder, 2, 32, 48> =
        EmbeddedUploadAdapter::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 16,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 16,
            },
            ImageUploadContext::new(
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                },
                false,
                48,
                DirectSecurity::Plaintext,
                2,
            ),
            gen,
            1,
        )
        .unwrap();
    let mut drx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = BoundedZlibInflater::new();
    let mut reply = [0u8; 32];
    let mut refresh_seen = false;
    for _ in 0..32 {
        match post_commit.poll_next_frame().unwrap() {
            AdapterPoll::Transmit(tx) => {
                let frame = post_commit.tx_frame(tx.len).to_vec();
                let _ = post_commit.on_write_completed(tx.token);
                let res = drx
                    .handle_frame(&frame, &mut inflater, &mut reply, |_, _| Ok::<(), ()>(()))
                    .unwrap();
                if res.reply_len > 0 {
                    let _ = post_commit
                        .on_notification(&reply[..res.reply_len])
                        .unwrap();
                }
                if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                    refresh_seen = true;
                    break;
                }
            }
            AdapterPoll::Wait(_) => break,
            other => panic!("unexpected poll {other:?}"),
        }
    }
    assert!(refresh_seen);
    assert_eq!(drx.phase(), DirectReceivePhase::Refreshing);
    assert!(post_commit.is_outcome_uncertain());
    let (post_cancel_uncertain, _timers) = post_commit.cancel();
    assert!(
        post_cancel_uncertain,
        "post-commit cancel during refresh must be uncertain"
    );
    let disc_after = post_commit.on_disconnect();
    assert!(disc_after.outcome_uncertain);
}
