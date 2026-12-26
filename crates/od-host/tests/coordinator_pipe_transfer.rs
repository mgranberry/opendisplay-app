#![forbid(unsafe_code)]
#![allow(unused_imports)]

mod coordinator_support;
use coordinator_support::*;

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Waker};

use od_host::coordinator::async_adapter::{
    LocalCoordinatorDriver, NativeCoordinatorDriver, NativeJobHandle, NativeProgressStream,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{Clock, FakeAuthenticator, FakeClock, MemoryStorage, Storage};
use od_host::coordinator::types::{
    BrowserCapabilities, CallerId, CallerPermissions, CancelError, CompoundStep,
    ConnectionGeneration, ConnectionHandle, CoordinatorConfig, FailureReason, JobId, JobSpec,
    JobStage, RejectReason, ResultLookup, RouteCapabilities, RouteId, RouteKind, RouteSelection,
    StepResult, TerminalOutcome, TimeoutPhase, UploadImageSpec, UploadRefreshMode, WriteMode,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};
use od_proto::direct::{DirectSecurity, TransferCapabilities, TransferRoute};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::response::{ResponseDecoder, SessionPhase};

#[test]
fn ac2_pipe_decompressed_total_size_le_sack_and_direct_compression_refusal() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-pipe"),
            route_caps: RouteCapabilities {
                max_payload: 64,
                write_mode: WriteMode::WithResponse,
                supports_ordered_drain: true,
                supports_encryption: false,
                browser_caps: None,
            },
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("PIPE-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    let raw_image = vec![0xAA; 64]; // compresses to < 64 bytes; total_size must be 64!
    let caller = CallerId::new("studio");
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                new_etag: Some(0x1234_5678),
                ..upload_spec(raw_image.clone(), false)
            }),
        )
        .unwrap();

    let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (route_id, gen) = find_connect(&effects);
    let handle = ConnectionHandle(10);
    let effects = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (w_start, start_frame) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame[1] == wire::CMD_PIPE_WRITE_START as u8 => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    // Verify compression flag and decompressed total_size (bytes 8..12 in Pipe START, little-endian u32) == 64.
    assert_ne!(
        start_frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8),
        0,
        "Pipe START must set PIPE_FLAG_COMPRESSED when compression is enabled"
    );
    let declared_total = u32::from_le_bytes(start_frame[8..12].try_into().unwrap());
    assert_eq!(declared_total, raw_image.len() as u32);

    // Early notification before WriteCompleted.
    assert!(coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_start_ack_le(32),
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());

    let effects = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (w_data, data_frame) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame[1] == wire::CMD_PIPE_WRITE_DATA as u8 => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    let data_payload_len = data_frame.len() - (wire::PIPE_FRAME_OVERHEAD as usize);
    assert!(
        data_payload_len < raw_image.len(),
        "compressed Pipe DATA payload ({data_payload_len}) must be smaller than raw image ({})",
        raw_image.len()
    );

    coord
        .step_turn(
            4,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_end = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame[1] == wire::CMD_PIPE_WRITE_END as u8 => Some(*write_id),
            _ => None,
        })
        .unwrap();

    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_end,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Completed(res),
        } if *job_id == job && matches!(res.steps.as_slice(), [StepResult::ImageUploaded { route: TransferRoute::Pipe, etag: Some(0x1234_5678), .. }])
    )));
}

#[test]
fn ac2_pipelined_pipe_ack_retry_sack_mask_and_direct_panel_busy() {
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_concurrent_pipe_writes: 3,
            pipe_ack_retry_timeout_ms: 500,
            upload_inactivity_timeout_ms: 60_000,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("uploader");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.50"),
            route_caps: RouteCapabilities {
                max_payload: 64,
                ..RouteCapabilities::default()
            },
            display_name: Some("PipeTag".into()),
            hardware_key: Some(HardwareKey::MacAddress([1, 2, 3, 4, 5, 6])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // Large enough to require >1 frame and test pipelined writes + nonzero SACK mask + retry.
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0x5A; 200], false)
            }),
        )
        .unwrap();
    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((*route_id, *generation)),
            _ => None,
        })
        .unwrap();
    let handle = ConnectionHandle(10);
    let effects = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let start_wid = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: start_wid,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Pipelined data writes: should emit >1 Transmit up to max_concurrent_pipe_writes (3).
    let mut pending_wids: std::collections::VecDeque<_> = effects
        .iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .collect();
    assert!(
        pending_wids.len() >= 2,
        "expected pipelined pipe data transmits"
    );

    while let Some(wid) = pending_wids.pop_front() {
        let more = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle,
                    generation: gen,
                    write_id: wid,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        for e in more {
            if let CoordinatorEffect::Transmit { write_id, .. } = e {
                pending_wids.push_back(write_id);
            }
        }
    }

    // Trigger PipeAckRetry timeout at t = 5 + 500 = 505: must retransmit seq 0 without failing!
    let retry_effects = coord.poll_timers(505);
    assert!(
        retry_effects.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
                    && frame.get(2) == Some(&0)
        )),
        "PipeAckRetry timeout must retransmit oldest unacked DATA frame (seq 0), got {retry_effects:?}"
    );
    assert_eq!(
        coord.lookup_result(505, &caller, job),
        ResultLookup::Pending
    );

    // Also verify DirectUpload PanelBusy does not downgrade compression.
    let dev2 = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.51"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("DirectTag".into()),
            hardware_key: Some(HardwareKey::MacAddress([2, 2, 3, 4, 5, 6])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord.set_transfer_capabilities(
        dev2,
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: false,
        },
    );
    let job2 = coord
        .submit_job(
            600,
            CallerId::new("u2"),
            CallerPermissions::default(),
            dev2,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x11; 32], false)),
        )
        .unwrap();
    let e2 = coord.step_turn(600, None, &mut auth).effects.into_vec();
    let (r2, g2) = find_connect(&e2);
    let h2 = ConnectionHandle(20);
    let e2 = coord
        .step_turn(
            601,
            Some(CoordinatorEvent::Connected {
                device_id: dev2,
                route_id: r2,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w2 = e2
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            602,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev2,
                handle: h2,
                generation: g2,
                write_id: w2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // PanelBusy NACK on Direct START tears down and fails the job without retrying START or clearing supports_compression.
    let busy_eff = coord
        .step_turn(
            603,
            Some(CoordinatorEvent::Notification {
                device_id: dev2,
                handle: h2,
                generation: g2,
                frame: vec![
                    wire::RESP_NACK as u8,
                    wire::CMD_DIRECT_WRITE_START as u8,
                    wire::OD_ERR_PANEL_BUSY as u8,
                ],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        busy_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::RetireReceivePath {
                handle,
                generation,
                ..
            } if *handle == h2 && *generation == g2
        )),
        "PanelBusy must emit RetireReceivePath on connected link, got {busy_eff:?}"
    );
    assert!(
        busy_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Disconnect {
                handle,
                generation,
                ..
            } if *handle == h2 && *generation == g2
        )),
        "PanelBusy must emit Disconnect on connected link, got {busy_eff:?}"
    );
    assert!(
        !busy_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. } if frame.get(1) == Some(&(wire::CMD_DIRECT_WRITE_START as u8))
        )),
        "PanelBusy must not retry Direct START"
    );
    let _ = coord
        .step_turn(
            604,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev2,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        matches!(
            coord.lookup_result(604, &CallerId::new("u2"), job2),
            ResultLookup::Completed(TerminalOutcome::Failed {
                reason: FailureReason::Protocol(_),
                outcome_uncertain: false,
                ..
            })
        ),
        "expected Protocol failure on PanelBusy, got {:?}",
        coord.lookup_result(604, &CallerId::new("u2"), job2)
    );
    let snap2 = coord.snapshot();
    let d2 = snap2.devices.iter().find(|d| d.device_id == dev2).unwrap();
    assert!(
        d2.transfer_capabilities.supports_compression,
        "PanelBusy must not downgrade compression"
    );
}

#[test]
fn ac2_multichunk_out_of_order_flex_config_sequence_rollover_and_full_direct_fallback() {
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::DisplayConfig;

    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_concurrent_pipe_writes: 4,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("proto");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.2.1"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::MacAddress([2, 0, 0, 0, 0, 1])),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // 1. Multi-chunk out-of-order + duplicate FlexTLV ConfigRead updating drive_capabilities.
    let mut flex_buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut flex_buf).unwrap();
    for inst in 0..3u8 {
        let mut d = DisplayConfig::zeroed();
        d.set_instance_number(inst);
        d.set_pixel_width(296);
        d.set_pixel_height(128);
        d.set_partial_update_support(1);
        d.set_transmission_modes(
            (wire::OD_TRANSMISSION_MODE_PIPE_WRITE
                | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION) as u8,
        );
        builder.push(&d).unwrap();
    }
    let flex_bytes = builder.finish().unwrap().to_vec();
    assert!(flex_bytes.len() > 94, "must span >1 config chunk");

    let mut chunk0 = vec![0x00, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk0.extend_from_slice(&(flex_bytes.len() as u16).to_le_bytes());
    chunk0.extend_from_slice(&flex_bytes[..94]);

    let mut chunk1 = vec![0x00, wire::CMD_CONFIG_READ as u8, 1, 0];
    chunk1.extend_from_slice(&flex_bytes[94..]);

    let j_cfg = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&eff);
    let handle = ConnectionHandle(21);
    let eff = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_cfg = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Out-of-order: chunk 1, duplicate chunk 1, then chunk 0.
    coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: chunk1.clone(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: chunk1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: chunk0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(6, &caller, j_cfg),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
    let caps = coord.snapshot().devices[0]
        .drive_capabilities
        .expect("multi-chunk FlexTLV ConfigRead must populate drive_capabilities");
    assert_eq!(caps.width(), 296);
    assert_eq!(caps.height(), 128);
    assert!(caps.supports_partial_update());

    // 2. Uncompressed PipeUpload with >260 DATA frames (1-byte seq rollover) + nonzero SACK mask.
    let j_pipe = coord
        .submit_job(
            7,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0x33; 4600], false)
            }),
        )
        .unwrap();
    let eff = coord.step_turn(7, None, &mut auth).effects.into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let mut start_ack_sr = pipe_start_ack_le(20);
    start_ack_sr[7] = wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8;
    let eff = coord
        .step_turn(
            9,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: start_ack_sr,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let mut now = 10u64;
    let mut sent_seqs: Vec<u8> = Vec::new();
    let mut saw_rollover = false;
    let mut sent_selective_sack = false;
    let mut end_wid = None;
    let mut pending_tx: std::collections::VecDeque<(od_host::coordinator::types::WriteId, u8)> =
        std::collections::VecDeque::new();

    let collect_tx =
        |eff: &[CoordinatorEffect],
         pending: &mut std::collections::VecDeque<(od_host::coordinator::types::WriteId, u8)>,
         sent: &mut Vec<u8>,
         rollover: &mut bool,
         end: &mut Option<od_host::coordinator::types::WriteId>| {
            for e in eff {
                if let CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } = e
                {
                    if frame[1] == wire::CMD_PIPE_WRITE_DATA as u8 {
                        let seq = frame[2];
                        if sent.contains(&255) && seq == 0 {
                            *rollover = true;
                        }
                        sent.push(seq);
                        pending.push_back((*write_id, seq));
                    } else if frame[1] == wire::CMD_PIPE_WRITE_END as u8 {
                        *end = Some(*write_id);
                    }
                }
            }
        };

    collect_tx(
        &eff,
        &mut pending_tx,
        &mut sent_seqs,
        &mut saw_rollover,
        &mut end_wid,
    );

    for _ in 0..600 {
        if end_wid.is_some() || (saw_rollover && pending_tx.is_empty()) {
            break;
        }
        assert!(
            !pending_tx.is_empty(),
            "expected more pipe frames; sent={:?}, lookup={:?}",
            sent_seqs,
            coord.lookup_result(now, &caller, j_pipe)
        );
        let mut ack_batch = Vec::new();
        while let Some((wid, seq)) = pending_tx.pop_front() {
            ack_batch.push(seq);
            let e2 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        write_id: wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            collect_tx(
                &e2,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
        }
        if !sent_selective_sack && ack_batch.len() >= 4 {
            sent_selective_sack = true;
            let e2 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::Notification {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        frame: pipe_sack_le(ack_batch[2], 0b0010),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            let e2_seqs: Vec<u8> = e2
                .iter()
                .filter_map(|e| match e {
                    CoordinatorEffect::Transmit { frame, .. }
                        if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) =>
                    {
                        Some(frame[2])
                    }
                    _ => None,
                })
                .collect();
            collect_tx(
                &e2,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
            let e3 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::Notification {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        frame: pipe_sack_le(ack_batch[3], 0b0101),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            let e3_seqs: Vec<u8> = e3
                .iter()
                .filter_map(|e| match e {
                    CoordinatorEffect::Transmit { frame, .. }
                        if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) =>
                    {
                        Some(frame[2])
                    }
                    _ => None,
                })
                .collect();
            assert!(
                e2_seqs.contains(&ack_batch[1]),
                "selective SACK must retransmit missing gap seq {} immediately on hole detection, got e2={e2_seqs:?}, e3={e3_seqs:?}",
                ack_batch[1]
            );
            for &sacked in &[ack_batch[0], ack_batch[2], ack_batch[3]] {
                assert!(
                    !e2_seqs.contains(&sacked) && !e3_seqs.contains(&sacked),
                    "selective SACK must not retransmit already-SACKed seq {sacked} (e2={e2_seqs:?}, e3={e3_seqs:?})"
                );
            }
            collect_tx(
                &e3,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
        } else if let Some(&last_seq) = ack_batch.last() {
            let e2 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::Notification {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        frame: pipe_sack_le(last_seq, u32::MAX),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            collect_tx(
                &e2,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
        }
    }
    assert!(sent_selective_sack, "must exercise selective SACK path");
    assert!(saw_rollover, "must exercise >255 DATA sequence rollover");
    // Uncompressed full-frame Pipe auto-commits without sending an explicit CMD_PIPE_WRITE_END (A6).
    assert!(
        end_wid.is_none(),
        "uncompressed full-frame Pipe must not send explicit END"
    );
    coord
        .step_turn(
            now + 1,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            now + 2,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(now + 2, &caller, j_pipe),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 3. Full DirectUpload completion after [0xFF, 0xFF] compression refusal.
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: false,
        },
    );
    let j_dir = coord
        .submit_job(
            now + 3,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x44; 10], false)),
        )
        .unwrap();
    let eff = coord.step_turn(now + 3, None, &mut auth).effects.into_vec();
    let w0 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            now + 4,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Compression refusal [0xFF, 0xFF] -> downgrades supports_compression, rewinds, and emits bare START.
    let eff = coord
        .step_turn(
            now + 5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0xFF, 0xFF],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        !coord.snapshot().devices[0]
            .transfer_capabilities
            .supports_compression,
        "Direct compression refusal must clear supports_compression"
    );
    let (w_bare, bare_frame) = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        bare_frame,
        vec![0x00, wire::CMD_DIRECT_WRITE_START as u8],
        "Direct compression refusal must emit bare uncompressed START"
    );
    coord
        .step_turn(
            now + 6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_bare,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            now + 7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0x00, wire::CMD_DIRECT_WRITE_START as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ddata = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            now + 8,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_ddata,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            now + 9,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_dend = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            now + 10,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_dend,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            now + 11,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0x00, wire::CMD_DIRECT_WRITE_END as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            now + 12,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![
                    wire::RESP_ACK as u8,
                    wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                ],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    match coord.lookup_result(now + 12, &caller, j_dir) {
        ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
            assert!(
                matches!(
                    res.steps.as_slice(),
                    [StepResult::ImageUploaded {
                        route: TransferRoute::DirectUncompressed,
                        ..
                    }]
                ),
                "expected DirectUncompressed upload after compression fallback, got {:?}",
                res.steps
            );
        }
        other => panic!("expected Completed DirectUncompressed outcome, got {other:?}"),
    }
}

#[test]
fn r2_pipe_retry_waits_for_local_write_completion_and_handles_out_of_order_writes() {
    let cfg = CoordinatorConfig {
        pipe_ack_retry_timeout_ms: 1_500,
        write_timeout_ms: 5_000,
        upload_inactivity_timeout_ms: 30_000,
        max_concurrent_pipe_writes: 4,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("r2-caller");

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.2.1"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagR2".into()),
                hardware_key: Some(HardwareKey::Serial("HW-R2".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
        },
    );

    let _job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x33; 40], false)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(2001);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => Some(*write_id),
            _ => None,
        })
        .unwrap();

    // Hold local PipeData write completion for 2000ms (with 1500ms retry, 5000ms write timeout).
    assert!(
        coord.poll_timers(1_503).is_empty(),
        "must NOT retransmit while local write is still pending at 1500ms"
    );
    assert!(
        coord.poll_timers(1_999).is_empty(),
        "must NOT retransmit before local write completes at 2000ms"
    );

    // Complete local write at t=2000 -> retry becomes eligible at 2000 + 1500 = 3500.
    let _ = coord
        .step_turn(
            2_000,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        coord.poll_timers(3_499).is_empty(),
        "must NOT retransmit at 3499ms before 3500ms retry deadline"
    );
    let retry_eff = coord.poll_timers(3_500);
    assert!(
        retry_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "expected first eligible retransmit at 3500ms, got {retry_eff:?}"
    );

    // 2. Four PipeData writes completing out of order, an early SACK, and one stalled write:
    //    a slow later write (seq 3 stalled locally) must NOT hide an older lost frame (seq 1).
    {
        let cfg2 = CoordinatorConfig {
            pipe_ack_retry_timeout_ms: 1_500,
            write_timeout_ms: 5_000,
            upload_inactivity_timeout_ms: 30_000,
            max_concurrent_pipe_writes: 4,
            ..CoordinatorConfig::default()
        };
        let mut c2 = Coordinator::new(cfg2, MemoryStorage::default());
        let mut a2 = FakeAuthenticator::always_succeed(None);
        let d2 = c2
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.10.2.2"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("TagR2Four".into()),
                    hardware_key: Some(HardwareKey::Serial("HW-R2-FOUR".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        c2.set_transfer_capabilities(
            d2,
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let j2 = c2
            .submit_job(
                0,
                caller,
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x44; 60], false)),
            )
            .unwrap();
        let eff = c2.step_turn(0, None, &mut a2).effects.into_vec();
        let (rid2, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(2002);
        let eff = c2
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: d2,
                    route_id: rid2,
                    handle: h2,
                    generation: g2,
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        let ws = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = c2
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    write_id: ws,
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        // Negotiate payload_cap = 10 with selective repeat -> 40 bytes queues 4 frames (seq 0..=3) at t=10.
        let eff = c2
            .step_turn(
                10,
                Some(CoordinatorEvent::Notification {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    frame: pipe_start_ack_le_flags(
                        10 + wire::PIPE_FRAME_OVERHEAD as u16,
                        wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8,
                    ),
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        let data_wids: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => Some(*write_id),
                _ => None,
            })
            .collect();
        assert_eq!(data_wids.len(), 4, "must emit 4 pipelined DATA frames");

        // Out-of-order completion: seq 2 completes first at t=300 (eligible at 1800).
        let _ = c2
            .step_turn(
                300,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    write_id: data_wids[2],
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        // Early SACK for seq 0 arrives at t=500 BEFORE WriteCompleted(seq 0) -> refreshes seq 2 eligibility to 2000.
        let _ = c2
            .step_turn(
                500,
                Some(CoordinatorEvent::Notification {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    frame: pipe_sack_le(0, 0),
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        // Out-of-order completions for seq 0 and seq 1 at t=600 (seq 1 eligible at 2100); seq 3 remains STALLED!
        for &wid in &[data_wids[0], data_wids[1]] {
            let _ = c2
                .step_turn(
                    600,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d2,
                        handle: h2,
                        generation: g2,
                        write_id: wid,
                    }),
                    &mut a2,
                )
                .effects
                .into_vec();
        }
        // Seq 2 is eligible at 2000, but timeout_retransmit probes the window
        // base (seq 1), whose local write completed at 600.
        assert!(c2.poll_timers(2_000).is_empty());
        assert!(c2.poll_timers(2_099).is_empty());
        let r_eff = c2.poll_timers(2_100);
        let retx_seq = r_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) =>
                {
                    frame.get(2).copied()
                }
                _ => None,
            })
            .expect("stalled seq 3 must not hide the base retry at 2100ms");
        assert_eq!(
            retx_seq, 1,
            "timeout probe must retransmit oldest unacked seq 1"
        );

        // Stalled seq 3 write submitted at t=10 eventually hits write_timeout_ms at t=5010.
        let wt_eff = c2.poll_timers(5_010);
        assert!(wt_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
        let _ = c2
            .step_turn(
                5_011,
                Some(CoordinatorEvent::Disconnected {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        assert!(matches!(
            c2.lookup_result(5_011, &CallerId::new("r2-caller"), j2),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: od_host::coordinator::types::TimeoutPhase::Write,
                ..
            })
        ));
    }
}

#[test]
fn r7_a3_early_bare_ack_a4_stale_token_on_second_drain_a5_tie_handoff_and_a6_final_offset_hole() {
    // 1. A3: fresh ACK arriving *between* bare START transmit and WriteCompleted(w_bare_start)
    //    advances exactly once on WriteCompleted.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a3");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.3.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A3".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let _j = coord
            .submit_job(
                0,
                caller,
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    new_etag: Some(0x1234_5678),
                    ..upload_spec(vec![0x77; 16], false)
                }),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7301);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_comp = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_comp,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![0xFF, 0xFF],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_bare = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame == &vec![0x00, wire::CMD_DIRECT_WRITE_START as u8] => Some(*write_id),
                _ => None,
            })
            .unwrap();
        // Inject genuine fresh bare-START ACK *before* WriteCompleted(w_bare).
        let pre_eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(pre_eff.is_empty());
        let done_eff = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_bare,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let data_tx_count = done_eff
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    CoordinatorEffect::Transmit { frame, .. }
                        if frame.starts_with(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8])
                )
            })
            .count();
        assert_eq!(
            data_tx_count, 1,
            "must advance exactly once on WriteCompleted"
        );
    }

    // 2. A4: Drain A (T1), reuse link for B, cancel B (T2), replay T1 while B drains ->
    //    C remains queued until T2 arrives.
    {
        let caps = RouteCapabilities {
            supports_ordered_drain: true,
            ..RouteCapabilities::default()
        };
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a4");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.4.1"),
                    route_caps: caps,
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A4".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let ja = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7401);
        let _ = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let ca = coord.cancel_job(2, &caller, ja).unwrap();
        let t1 = ca
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .unwrap();
        let jb = coord
            .submit_job(
                2,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let jc = coord
            .submit_job(
                2,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let _ = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: t1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let cb = coord.cancel_job(4, &caller, jb).unwrap();
        let t2 = cb
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .unwrap();
        assert_ne!(t1, t2);
        // Replay T1 while B drains -> ignored, C stays queued (no Transmit).
        let replay = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: t1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(replay.is_empty());
        assert_eq!(coord.lookup_result(5, &caller, jc), ResultLookup::Pending);
        // Deliver T2 -> B finishes and C starts + transmits!
        let ok = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: t2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(ok
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })));
    }

    // 3. A5: tie & successor handoff after expiry.
    {
        let cfg = CoordinatorConfig {
            reservation_idle_timeout_ms: 50,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a5");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.5.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A5".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let j1 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::AwaitNextStep],
                },
            )
            .unwrap();
        let j2 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7501);
        let _ = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // 3a. Before the tie (59 < 60): resume succeeds!
        let mut c_before = Coordinator::new(
            CoordinatorConfig {
                reservation_idle_timeout_ms: 50,
                ..CoordinatorConfig::default()
            },
            MemoryStorage::default(),
        );
        let d_b = c_before
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.5.0"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A5-PRE".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let jb1 = c_before
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d_b,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::AwaitNextStep],
                },
            )
            .unwrap();
        let eff_b = c_before.step_turn(0, None, &mut auth).effects.into_vec();
        let (rb, gb) = find_connect(&eff_b);
        let hb = ConnectionHandle(7500);
        let _ = c_before
            .step_turn(
                10,
                Some(CoordinatorEvent::Connected {
                    device_id: d_b,
                    route_id: rb,
                    handle: hb,
                    generation: gb,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            c_before.resume_compound_step(59, &caller, jb1, None),
            Ok(())
        );
        let _ = c_before.step_turn(59, None, &mut auth).effects.into_vec();
        assert!(matches!(
            c_before.lookup_result(59, &caller, jb1),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 3b. At the tie (60 == 60): Expired, and successor j2 starts AND completes cleanly after disconnect.
        assert_eq!(
            coord.resume_compound_step(60, &caller, j1, None),
            Err(od_host::coordinator::types::ResumeStepError::Expired)
        );
        let _ = coord.drain_housekeeping_effects();
        let eff = coord
            .step_turn(
                61,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (rid2, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(7502);
        let eff2 = coord
            .step_turn(
                62,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid2,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_j2 = eff2
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                63,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_j2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                64,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(64, &caller, j2),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 3c. Strictly after the tie (65 > 60) without intervening poll: Expired + successor handoff.
        let j3 = coord
            .submit_job(
                70,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::AwaitNextStep],
                },
            )
            .unwrap();
        let j4 = coord
            .submit_job(
                70,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let _ = coord.step_turn(70, None, &mut auth).effects.into_vec(); // idle_deadline = 70 + 50 = 120 on reused h2/g2.
        assert_eq!(
            coord.resume_compound_step(125, &caller, j3, None),
            Err(od_host::coordinator::types::ResumeStepError::Expired)
        );
        let _ = coord.drain_housekeeping_effects();
        let eff4 = coord
            .step_turn(
                126,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff4
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));
        assert_eq!(coord.lookup_result(126, &caller, j4), ResultLookup::Pending);
    }

    // 4. A6: uncompressed full-frame Pipe final-offset SACK hole -> repair -> zero explicit END ->
    //    early PipeEvent::Complete deferred until final WriteCompleted(PipeData).
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a6");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.6.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A6".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let payload = vec![0xA6; 20];
        let j = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(payload.clone(), false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7601);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Negotiate effective_payload_cap = 10 -> 20 bytes spans 2 frames (seq 0 and seq 1).
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_start_ack_le(10 + wire::PIPE_FRAME_OVERHEAD as u16),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let data_tx: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(data_tx.len(), 2, "must queue both seq 0 and seq 1");
        for (wid, _) in &data_tx {
            let _ = coord
                .step_turn(
                    4,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle: h1,
                        generation: g1,
                        write_id: *wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
        }
        // SACK with highest = 1 and mask = 0 (seq 1 acked, seq 0 missing!) triggers retransmit of seq 0.
        let hole_eff = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let retx_tx: Vec<_> = hole_eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .collect();
        // pipe_start_ack_le negotiates resp_flags = 0 (Go-Back-N rewind), so hole recovery
        // retransmits both seq 0 and seq 1.
        assert_eq!(
            retx_tx.len(),
            2,
            "final-offset SACK hole with rewind must retransmit seq 0 and seq 1"
        );
        assert_eq!(retx_tx[0].1[2], 0, "first retransmit sequence must be 0");
        assert_eq!(&retx_tx[0].1[3..], &payload[..10]);
        assert_eq!(retx_tx[1].1[2], 1, "second retransmit sequence must be 1");
        assert_eq!(&retx_tx[1].1[3..], &payload[10..]);
        assert!(
            !hole_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Transmit { frame, .. } if frame[1] == wire::CMD_PIPE_WRITE_END as u8)),
            "uncompressed full-frame Pipe must never send explicit END"
        );
        // Deliver SACK(highest=1, mask=0b01 -> window_base=2) + automatic EndAcked + Complete BEFORE retransmits finish!
        let _ = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0b01),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                7,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_end_ack(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let early_comp = coord
            .step_turn(
                8,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_refresh_complete(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !early_comp
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::JobTerminal { .. })),
            "PipeEvent::Complete must be deferred while retransmit PipeData writes are still in flight"
        );
        let mid_eff = coord
            .step_turn(
                9,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: retx_tx[0].0,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !mid_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::JobTerminal { .. })),
            "PipeEvent::Complete must remain deferred while retx_tx[1] is still in flight"
        );
        assert_eq!(coord.lookup_result(9, &caller, j), ResultLookup::Pending);
        let final_eff = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: retx_tx[1].0,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            final_eff.iter().any(|e| matches!(
                e,
                CoordinatorEffect::JobTerminal {
                    job_id,
                    outcome: TerminalOutcome::Completed(_),
                    ..
                } if *job_id == j
            )),
            "final PipeData completion must complete the job: final_eff={final_eff:?}"
        );
        assert!(
            !final_eff.iter().any(|e| matches!(
                e,
                CoordinatorEffect::RetireReceivePath { .. } | CoordinatorEffect::Disconnect { .. }
            )),
            "healthy completion must reuse the link without tearing down: final_eff={final_eff:?}"
        );
        assert!(matches!(
            coord.lookup_result(10, &caller, j),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 4b. Selective Repeat (`PIPE_RESP_FLAG_SELECTIVE_REPEAT`) final-offset SACK hole:
        //     only the missing hole (seq 0) is retransmitted (not seq 1), zero explicit END.
        let payload_sr = vec![0xB7; 20];
        let j_sr = coord
            .submit_job(
                20,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(payload_sr.clone(), false)),
            )
            .unwrap();
        let eff = coord.step_turn(20, None, &mut auth).effects.into_vec();
        let w_sr_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                21,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_sr_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                22,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_start_ack_le_flags(
                        10 + wire::PIPE_FRAME_OVERHEAD as u16,
                        wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8,
                    ),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let sr_data: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .collect();
        assert_eq!(sr_data.len(), 2);
        for wid in sr_data {
            let _ = coord
                .step_turn(
                    23,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle: h1,
                        generation: g1,
                        write_id: wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
        }
        let sr_hole = coord
            .step_turn(
                24,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let sr_retx: Vec<_> = sr_hole
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            sr_retx.len(),
            1,
            "selective-repeat SACK hole must retransmit ONLY missing seq 0"
        );
        assert_eq!(sr_retx[0].1[2], 0);
        assert_eq!(&sr_retx[0].1[3..], &payload_sr[..10]);
        let _ = coord
            .step_turn(
                25,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0b01),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                26,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_end_ack(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                27,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_refresh_complete(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            coord.lookup_result(27, &caller, j_sr),
            ResultLookup::Pending
        );
        let _ = coord
            .step_turn(
                28,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: sr_retx[0].0,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(28, &caller, j_sr),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 4c. Lost final acknowledgement on uncompressed full-frame Pipe (after all bytes queued ->
        //     auto-commit possible on device) MUST preserve uncertainty & recovery barriers!
        let j_lost = coord
            .submit_job(
                30,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xC8; 10], false)),
            )
            .unwrap();
        let eff = coord.step_turn(30, None, &mut auth).effects.into_vec();
        let w_lstart = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                31,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_lstart,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                32,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_start_ack_le_flags(
                        10 + wire::PIPE_FRAME_OVERHEAD as u16,
                        wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8,
                    ),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_ldata = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                33,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_ldata,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Lose all final ACKs and expire upload_inactivity_timeout_ms (default 30_000ms -> 30_050ms).
        let _ = coord.poll_timers(30_050);
        let _ = coord
            .step_turn(
                30_051,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(30_051, &caller, j_lost),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ));
        let snap = coord.snapshot();
        assert!(
            snap.devices[0].needs_reconciliation && snap.devices[0].needs_display_baseline,
            "lost final ACK after full uncompressed Pipe payload queued must preserve uncertainty barriers"
        );
    }
}

#[test]
fn pipe_window_negotiates_more_than_four_unacked_packets_when_tag_supports_it() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("pipe-wide-window");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.20.0.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-WIDE-WIN".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
        },
    );

    let payload = vec![0x5A; 100];
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(payload, false)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(9901);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (w_start, start_frame) = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(start_frame[1], wire::CMD_PIPE_WRITE_START as u8);
    assert_eq!(
        start_frame[4], 32,
        "default CoordinatorConfig must request 32-frame Pipe window"
    );
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Tag advertises max_window = 16, max_ack_every = 4, max_frame = 10 + PIPE_FRAME_OVERHEAD.
    let max_frame = 10 + wire::PIPE_FRAME_OVERHEAD as u16;
    let mut start_ack = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        1,  // version
        16, // max_window
        4,  // max_ack_every
    ];
    start_ack.extend_from_slice(&max_frame.to_le_bytes());
    start_ack.push(wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8);

    let mut eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: start_ack,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Complete local writes in batches of 4 WITHOUT sending any SACKs:
    // all 10 DATA frames (seq 0..=9, > 4 unacked!) must be emitted before any SACK arrives.
    let mut sent_seqs = Vec::new();
    let mut t = 4;
    loop {
        let batch: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => {
                    Some((*write_id, frame[2]))
                }
                _ => None,
            })
            .collect();
        if batch.is_empty() {
            break;
        }
        let mut next_eff = Vec::new();
        for (wid, seq) in batch {
            sent_seqs.push(seq);
            next_eff.extend(
                coord
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::WriteCompleted {
                            device_id: dev,
                            handle: h1,
                            generation: g1,
                            write_id: wid,
                        }),
                        &mut auth,
                    )
                    .effects
                    .into_vec(),
            );
            t += 1;
        }
        eff = next_eff;
    }
    assert_eq!(
        sent_seqs,
        (0..10).collect::<Vec<u8>>(),
        "must send all 10 unacked packets (>4) within negotiated 16-packet window"
    );

    // Cumulative SACK(highest=9, mask=0x1ff) + automatic END ACK + REFRESH_SUCCESS completes upload.
    let _ = coord
        .step_turn(
            t,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(9, 0x01ff),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 1,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(t + 2, &caller, job),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
}

#[test]
fn pipe_delayed_write_completion_after_slot_reuse_does_not_arm_retry() {
    let cfg = CoordinatorConfig {
        pipe_req_window: 32,
        pipe_req_ack_every: 1,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("pipe-slot-reuse");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.20.0.2"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-SLOT-REUSE".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
        },
    );

    // 330 bytes at 10 bytes/frame = 33 frames (0..=32), so frame 32 reuses slot 0.
    let payload = vec![0x3C; 330];
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(payload, false)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(9902);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let max_frame = 10 + wire::PIPE_FRAME_OVERHEAD as u16;
    let mut start_ack = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        1,
        32,
        1,
    ];
    start_ack.extend_from_slice(&max_frame.to_le_bytes());
    start_ack.push(wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8);

    let mut eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: start_ack,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Hold frame 0's local write pending; complete frames 1..=31.
    let mut held_w0 = None;
    let mut emitted_count = 0usize;
    let mut t = 4u64;
    loop {
        let batch: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => {
                    Some((*write_id, frame[2]))
                }
                _ => None,
            })
            .collect();
        if batch.is_empty() {
            break;
        }
        let mut next_eff = Vec::new();
        for (wid, seq) in batch {
            emitted_count += 1;
            if seq == 0 && held_w0.is_none() {
                held_w0 = Some(wid);
                continue;
            }
            next_eff.extend(
                coord
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::WriteCompleted {
                            device_id: dev,
                            handle: h1,
                            generation: g1,
                            write_id: wid,
                        }),
                        &mut auth,
                    )
                    .effects
                    .into_vec(),
            );
            t += 1;
        }
        eff = next_eff;
    }
    assert_eq!(emitted_count, 32);
    let w0 = held_w0.unwrap();

    // SACK(highest=31, mask=u32::MAX) retires 0..32 and emits frame 32 (reusing slot 0).
    let eff = coord
        .step_turn(
            t,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(31, u32::MAX),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w32 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) && frame[2] == 32 => {
                Some(*write_id)
            }
            _ => None,
        })
        .expect("frame 32 must be emitted after SACK advances window_base to 32");

    // Delayed completion of retired w0 arrives while w32 is pending in slot 0.
    let _ = coord
        .step_turn(
            t + 1,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Polling past ack_retry_timeout_ms (1_500) must NOT retransmit frame 32 because w32 is still pending.
    let poll_eff = coord
        .step_turn(t + 2_000, None, &mut auth)
        .effects
        .into_vec();
    assert!(
        !poll_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "delayed completion of retired w0 must not arm retry deadline for reused slot 0 (frame 32)"
    );

    // Completing w32 + final SACK + END ACK + REFRESH_SUCCESS completes cleanly.
    let _ = coord
        .step_turn(
            t + 2_001,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w32,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2_002,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(32, u32::MAX),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2_003,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2_004,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(t + 2_004, &caller, job),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
}

#[test]
fn pipe_compressed_tail_probes_at_tail_flush_timeout_not_full_pto() {
    let cfg = CoordinatorConfig {
        pipe_req_window: 8,
        pipe_req_ack_every: 4,
        pipe_ack_retry_timeout_ms: 1_500,
        pipe_tail_flush_timeout_ms: 250,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("pipe-tail-flush");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.20.0.3"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-TAIL-FLUSH".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
    );

    // Random-ish 256B payload compresses to > 20B so at max_frame=24 (20B payload) it spans >= 2 frames (< ack_every=4).
    let payload: Vec<u8> = (0u8..=255)
        .map(|i| i.wrapping_mul(73).wrapping_add(19))
        .collect();
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(payload, true)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(9903);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Peer accepts window=8, ack_every=4, max_frame=200 (compressed ~260B -> 2 DATA frames, < ack_every=4).
    let max_frame = 200u16;
    let mut start_ack = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        0x01,
        8,
        4,
    ];
    start_ack.extend_from_slice(&max_frame.to_le_bytes());
    start_ack.push(0x00);
    let eff = coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: start_ack,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let data_writes: Vec<_> = eff
        .iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => Some(*write_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        data_writes.len(),
        2,
        "expected 2 compressed DATA tail chunks"
    );

    for wid in data_writes {
        let _ = coord
            .step_turn(
                20,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: wid,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
    }

    // At 269ms (before 20 + 250 = 270ms), no tail probe yet.
    let eff_early = coord.poll_timers(269);
    assert!(
        !eff_early
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
        "should not probe before tail_flush_timeout_ms"
    );

    // At 270ms (well before 20 + 1500 = 1520ms), tail probe fires!
    let eff_tail = coord.poll_timers(270);
    assert!(
        eff_tail.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "expected tail dup-probe at 250ms tail_flush_timeout_ms"
    );
    assert!(matches!(
        coord.lookup_result(270, &caller, job),
        ResultLookup::Pending
    ));
}
